//! Durable ranked-search shard validation and status queries.

use std::collections::{HashMap, HashSet};

use postgres::IsolationLevel;
use serde::{Deserialize, Serialize};

use crate::compute_rpc::{self, proto};
use crate::ranked_search::{self, ShardResult};
use crate::scouting::{self, ScoutPlayer};

use super::reports::JobPayload;
use super::{
    db_error, ms_to_interval_secs, protocol_err, Scheduler, STATUS_CANCELLED, STATUS_DONE,
    STATUS_FAILED, STATUS_QUEUED, STATUS_RUNNING,
};

/// Consistent read snapshot summarizing a durable ranked-search shard job.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchStatus {
    pub status: String,
    pub result: Option<ShardResult>,
    pub worker_id: Option<String>,
}

pub(super) struct VerifiedSearchResult {
    pub bytes: Vec<u8>,
    pub digest: String,
    pub nodes_i64: i64,
}

impl Scheduler {
    /// Reads a consistent snapshot of a durable ranked-search shard job.
    ///
    /// Rejects optimization or unknown-operation jobs, verifies stored result
    /// digest before decoding, and never returns a `done` status without a
    /// verified stored [`ShardResult`].
    pub fn search_status(&mut self, job_id: &str) -> Result<SearchStatus, String> {
        compute_rpc::validate_identifier("job_id", job_id)
            .map_err(|err| protocol_err("invalid job_id", err))?;

        let search_op = proto::Operation::Search as i32;
        let mut tx = self
            .client
            .build_transaction()
            .isolation_level(IsolationLevel::RepeatableRead)
            .read_only(true)
            .start()
            .map_err(|failure| db_error("begin search_status transaction", failure))?;

        let Some(job_row) = tx
            .query_opt(
                "SELECT operation, status, search_result, search_result_digest
                 FROM foxy_scout.scheduler_job
                 WHERE job_id = $1",
                &[&job_id],
            )
            .map_err(|failure| db_error("load search job status", failure))?
        else {
            return Err(format!("job {job_id} not found"));
        };
        let job_op: i32 = job_row.get(0);
        if job_op != search_op {
            return Err(format!(
                "search_status rejected: job {job_id} has operation {job_op}, expected search"
            ));
        }

        let status: String = job_row.get(1);
        let result_bytes: Option<Vec<u8>> = job_row.get(2);
        let result_digest: Option<String> = job_row.get(3);

        let worker_id: Option<String> = tx
            .query_opt(
                "SELECT CASE
                            WHEN t.status = 'leased' THEN s.worker_id
                            WHEN t.status IN ('done', 'failed') THEN ls.worker_id
                            ELSE NULL
                        END
                 FROM foxy_scout.scheduler_task t
                 LEFT JOIN foxy_scout.scheduler_session s ON s.session_id = t.session_id
                 LEFT JOIN foxy_scout.scheduler_session ls ON ls.session_id = t.last_report_session_id
                 WHERE t.job_id = $1
                 ORDER BY t.seq ASC
                 LIMIT 1",
                &[&job_id],
            )
            .map_err(|failure| db_error("load search task worker", failure))?
            .and_then(|row| row.get(0));

        tx.commit()
            .map_err(|failure| db_error("commit search_status transaction", failure))?;

        match status.as_str() {
            STATUS_QUEUED | STATUS_RUNNING | STATUS_DONE | STATUS_FAILED | STATUS_CANCELLED => {}
            other => return Err(format!("unknown job status: {other}")),
        }

        let result = match (result_bytes.as_deref(), result_digest.as_deref()) {
            (Some(bytes), Some(digest)) => {
                compute_rpc::verify_digest(bytes, digest)
                    .map_err(|err| protocol_err("stored search_result digest mismatch", err))?;
                let decoded = compute_rpc::decode_search_result(bytes)
                    .map_err(|err| protocol_err("decode stored search_result", err))?;
                Some(decoded)
            }
            (None, None) => None,
            _ => return Err("stored job search_result metadata is inconsistent".to_string()),
        };

        if status == STATUS_DONE && result.is_none() {
            return Err("completed search job is missing stored search_result".to_string());
        }
        if status != STATUS_DONE && result.is_some() {
            return Err(format!(
                "search job in status {status} has unexpected stored search_result"
            ));
        }

        Ok(SearchStatus {
            status,
            result,
            worker_id,
        })
    }

    /// Counts distinct active worker sessions that support `operation` and
    /// `score_version`, refreshed within the scheduler lease TTL against the
    /// PostgreSQL server clock, optionally excluding one worker ID for hedge
    /// placement.
    pub fn live_compatible_worker_count(
        &mut self,
        operation: proto::Operation,
        score_version: u32,
        exclude_worker_id: Option<&str>,
    ) -> Result<usize, String> {
        let op = operation as i32;
        if op <= 0 {
            return Err("invalid worker operation".to_string());
        }
        let score_version_i32 = i32::try_from(score_version)
            .map_err(|_| "score_version overflows i32".to_string())?;
        if let Some(excluded) = exclude_worker_id {
            compute_rpc::validate_identifier("exclude_worker_id", excluded)
                .map_err(|err| protocol_err("invalid exclude_worker_id", err))?;
        }
        let ttl_secs = ms_to_interval_secs(self.ttl_ms);
        let count: i64 = self
            .client
            .query_one(
                "SELECT count(DISTINCT worker_id)
                 FROM foxy_scout.scheduler_session
                 WHERE active = true
                   AND $1 = ANY(capabilities)
                   AND score_version = $2
                   AND last_heartbeat_at + ($3::double precision * interval '1 second') > clock_timestamp()
                   AND ($4::text IS NULL OR worker_id <> $4)",
                &[&op, &score_version_i32, &ttl_secs, &exclude_worker_id],
            )
            .map_err(|failure| db_error("count live compatible workers", failure))?
            .get(0);
        usize::try_from(count).map_err(|_| "live worker count overflows usize".to_string())
    }
}

pub(super) fn verify_search_complete(
    payload: &JobPayload,
    job_revision: &str,
    job_score_version: i32,
    result_bytes: &[u8],
    counters: &proto::Counters,
) -> Result<VerifiedSearchResult, String> {
    let actual_len = i64::try_from(payload.input_bytes.len())
        .map_err(|_| "stored input length overflows i64".to_string())?;
    if payload.input_length <= 0 || payload.input_length != actual_len {
        return Err("stored job input length metadata is inconsistent".to_string());
    }
    let input = compute_rpc::decode_search_input(&payload.input_bytes, &payload.input_digest)
        .map_err(|err| protocol_err("decode search input", err))?;

    if input.query.revision != job_revision {
        return Err(format!(
            "search input revision '{}' does not match job revision '{job_revision}'",
            input.query.revision
        ));
    }
    if i32::from(input.query.role.version) != job_score_version {
        return Err(format!(
            "search input score_version {} does not match job score_version {job_score_version}",
            input.query.role.version
        ));
    }
    let expected_digest = ranked_search::query_digest(&input.query)
        .map_err(|err| format!("invalid search query: {err}"))?;

    let result = compute_rpc::decode_search_result(result_bytes)
        .map_err(|err| protocol_err("decode search result", err))?;

    if result.revision != input.query.revision {
        return Err(format!(
            "search result revision '{}' does not match query revision '{}'",
            result.revision, input.query.revision
        ));
    }
    if result.shard != input.shard {
        return Err(format!(
            "search result shard {} does not match input shard {}",
            result.shard, input.shard
        ));
    }
    if result.query_digest != expected_digest {
        return Err(format!(
            "search result query_digest '{}' does not match expected '{expected_digest}'",
            result.query_digest
        ));
    }

    let expected_scanned = u64::try_from(input.players.len())
        .map_err(|_| "shard player count overflows u64".to_string())?;
    if result.scanned != expected_scanned {
        return Err(format!(
            "search result scanned ({}) does not match shard size ({expected_scanned})",
            result.scanned
        ));
    }
    if result.matched > result.scanned {
        return Err(format!(
            "search result matched ({}) exceeds scanned ({})",
            result.matched, result.scanned
        ));
    }
    let expected_hits_len = usize::try_from(result.matched)
        .ok()
        .map_or(input.query.k, |m| m.min(input.query.k));
    if result.hits.len() != expected_hits_len {
        return Err(format!(
            "search result hit count ({}) does not match min(matched={}, k={})",
            result.hits.len(),
            result.matched,
            input.query.k
        ));
    }

    if counters.nodes != result.scanned {
        return Err(format!(
            "search counter mismatch: reported nodes={}, expected scanned={}",
            counters.nodes, result.scanned
        ));
    }
    if counters.pruned != 0 {
        return Err(format!(
            "search counter mismatch: reported pruned={}, expected 0",
            counters.pruned
        ));
    }
    let nodes_i64 = i64::try_from(counters.nodes)
        .map_err(|_| "counters.nodes overflows i64".to_string())?;

    // Check strict hit ordering and uniqueness before scanning shard membership.
    let mut hit_ids = HashSet::with_capacity(result.hits.len());
    let mut prev: Option<(i32, u64)> = None;
    for hit in &result.hits {
        if hit.id == 0 {
            return Err("search result contains zero hit id".to_string());
        }
        if !hit_ids.insert(hit.id) {
            return Err(format!(
                "search result contains duplicate hit id {}",
                hit.id
            ));
        }
        if let Some((prev_score, prev_id)) = prev {
            let strictly_after =
                hit.score < prev_score || (hit.score == prev_score && hit.id > prev_id);
            if !strictly_after {
                return Err("search result hits are not strictly ordered".to_string());
            }
        }
        prev = Some((hit.score, hit.id));
    }

    // Verify unique shard membership and capture only the reported hit players
    // without scoring non-hit players or recomputing the full ranking.
    let mut seen_player_ids = HashSet::with_capacity(input.players.len());
    let mut hit_players: HashMap<u64, &ScoutPlayer> = HashMap::with_capacity(hit_ids.len());
    for player in &input.players {
        if player.id == 0 {
            return Err("search input contains zero player id".to_string());
        }
        if !seen_player_ids.insert(player.id) {
            return Err(format!(
                "search input contains duplicate player id {} in shard {}",
                player.id, input.shard
            ));
        }
        if hit_ids.contains(&player.id) {
            hit_players.insert(player.id, player);
        }
    }

    for hit in &result.hits {
        let Some(player) = hit_players.get(&hit.id) else {
            return Err(format!(
                "search result hit id {} does not belong to shard {}",
                hit.id, input.shard
            ));
        };
        if !ranked_search::matches_predicates(player, &input.query) {
            return Err(format!(
                "search result hit id {} does not satisfy query predicates",
                hit.id
            ));
        }
        let breakdown = scouting::score(player, &input.query.role)?.ok_or_else(|| {
            format!(
                "search result hit id {} lacks required familiarity or attributes",
                hit.id
            )
        })?;
        if breakdown.score != hit.score {
            return Err(format!(
                "search result hit id {} score mismatch: reported {}, expected {}",
                hit.id, hit.score, breakdown.score
            ));
        }
    }

    let canon_bytes = compute_rpc::encode_search_result(&result)
        .map_err(|err| protocol_err("encode canonical search result", err))?;
    let digest = compute_rpc::sha256_hex(&canon_bytes);
    Ok(VerifiedSearchResult {
        bytes: canon_bytes,
        digest,
        nodes_i64,
    })
}
