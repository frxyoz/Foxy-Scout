//! Scatter-gather ranked scouting search over immutable pinned revisions.
//!
//! Compiled only when both `cluster-store` and `cluster-rpc` features are
//! enabled. Dispatches nonempty shards as durable `OPERATION_SEARCH` jobs,
//! counts empty shards locally, hedges slow leased shards once on another
//! compatible worker, cancels losing or timed-out attempts, and merges one
//! validated response per shard via [`ranked_search::merge`].

use std::collections::{BTreeMap, BTreeSet};
use std::thread;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::compute_rpc::{self, proto};
use crate::index_store;
use crate::ranked_search::{self, Ranking, ShardResult};
use crate::replica::PinnedRevision;
use crate::scheduler::{self, Scheduler, SearchStatus};
use crate::scouting::ScoutPlayer;

/// Minimum player count before [`Mode::Auto`] chooses distributed execution.
pub const AUTO_DISTRIBUTED_MIN_PLAYERS: usize = 4_096;
/// Maximum permitted search deadline or hedge delay in milliseconds.
pub const MAX_DEADLINE_MS: u64 = 3_600_000;

const JOB_ID_DOMAIN: &[u8] = b"foxy-scout-distributed-search-job\0";
const INITIAL_POLL_BACKOFF_MS: u64 = 10;
const MAX_POLL_BACKOFF_MS: u64 = 200;
const STATUS_RUNNING: &str = "running";
const STATUS_DONE: &str = "done";
const STATUS_FAILED: &str = "failed";
const STATUS_CANCELLED: &str = "cancelled";

/// Execution mode for a distributed ranked search request.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    Auto,
    Local,
    Distributed,
}

/// Serializable request plan for [`execute`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchPlan {
    pub request_id: String,
    pub query: ranked_search::Query,
    pub mode: Mode,
    pub priority: i32,
    pub deadline_ms: u64,
    pub hedge_ms: u64,
}

/// Outcome returned by [`execute`], including completeness and worker metadata.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchOutcome {
    pub ranking: Ranking,
    pub mode: Mode,
    pub hedges: usize,
    pub workers: Vec<String>,
    pub elapsed_ms: u64,
}

struct PendingShard {
    players: Option<Vec<ScoutPlayer>>,
    primary_job_id: String,
    primary_owner: Option<String>,
    primary_leased_since: Option<Instant>,
    primary_failed: bool,
    hedge_job_id: Option<String>,
    hedge_failed: bool,
}

/// Executes a ranked search over an immutable [`PinnedRevision`].
///
/// [`Mode::Auto`] runs locally for small inputs (`< 4096` players), when no
/// live compatible search worker is registered, or when `query.k` exceeds the
/// wire cap (`compute_rpc::MAX_SEARCH_K`). [`Mode::Distributed`] never falls
/// back silently to local execution.
///
/// Incomplete rankings carry explicit missing shard IDs and `complete = false`
/// and must never be used as an untruncated full export.
pub fn execute(
    scheduler: &mut Scheduler,
    pinned: &PinnedRevision,
    plan: &SearchPlan,
) -> Result<SearchOutcome, String> {
    let started = Instant::now();
    let (query_digest, total_players) = validate_inputs(pinned, plan)?;

    let resolved_mode = match plan.mode {
        Mode::Local => Mode::Local,
        Mode::Distributed => {
            if plan.query.k > compute_rpc::MAX_SEARCH_K {
                return Err(format!(
                    "search k {} exceeds wire limit {}",
                    plan.query.k,
                    compute_rpc::MAX_SEARCH_K
                ));
            }
            Mode::Distributed
        }
        Mode::Auto => {
            if total_players < AUTO_DISTRIBUTED_MIN_PLAYERS
                || plan.query.k > compute_rpc::MAX_SEARCH_K
            {
                Mode::Local
            } else {
                let live = scheduler.live_compatible_worker_count(
                    proto::Operation::Search,
                    scheduler::SCORE_VERSION,
                    None,
                )?;
                if live == 0 {
                    Mode::Local
                } else {
                    Mode::Distributed
                }
            }
        }
    };

    if resolved_mode == Mode::Local {
        return execute_local(pinned, plan, total_players, started);
    }

    execute_distributed(scheduler, pinned, plan, &query_digest, started)
}

fn validate_inputs(pinned: &PinnedRevision, plan: &SearchPlan) -> Result<(String, usize), String> {
    compute_rpc::validate_identifier("request_id", &plan.request_id)
        .map_err(|err| format!("invalid request_id: {}", err.message))?;
    if plan.deadline_ms == 0 || plan.deadline_ms > MAX_DEADLINE_MS {
        return Err(format!(
            "deadline_ms {} must be in [1, {MAX_DEADLINE_MS}]",
            plan.deadline_ms
        ));
    }
    if plan.hedge_ms > MAX_DEADLINE_MS {
        return Err(format!(
            "hedge_ms {} must be in [0, {MAX_DEADLINE_MS}]",
            plan.hedge_ms
        ));
    }

    let query_digest = ranked_search::query_digest(&plan.query)?;
    if u32::from(plan.query.role.version) != scheduler::SCORE_VERSION {
        return Err(format!(
            "unsupported score_version {}; expected {}",
            plan.query.role.version,
            scheduler::SCORE_VERSION
        ));
    }

    if pinned.manifest.career.trim().is_empty() {
        return Err("pinned career scope must not be blank".to_string());
    }
    compute_rpc::validate_identifier("revision", &pinned.manifest.revision)
        .map_err(|err| format!("invalid pinned revision: {}", err.message))?;
    if pinned.manifest.revision != plan.query.revision {
        return Err(format!(
            "query revision '{}' does not match pinned revision '{}'",
            plan.query.revision, pinned.manifest.revision
        ));
    }
    if pinned.manifest.partitions.len() != usize::from(index_store::PARTITION_COUNT) {
        return Err(format!(
            "pinned revision references {} partitions instead of {}",
            pinned.manifest.partitions.len(),
            index_store::PARTITION_COUNT
        ));
    }

    let mut total_players: usize = 0;
    for (index, partition) in pinned.manifest.partitions.iter().enumerate() {
        let shard_id = index as u16;
        if partition.shard != shard_id {
            return Err("pinned manifest partitions are not ordered by shard".to_string());
        }
        let rows = pinned.shard(shard_id)?;
        if rows.len() as u64 != partition.count {
            return Err(format!(
                "pinned shard {shard_id} holds {} players but manifest claims {}",
                rows.len(),
                partition.count
            ));
        }
        total_players = total_players
            .checked_add(rows.len())
            .ok_or_else(|| "total player count overflows usize".to_string())?;
    }

    Ok((query_digest, total_players))
}

fn execute_local(
    pinned: &PinnedRevision,
    plan: &SearchPlan,
    total_players: usize,
    started: Instant,
) -> Result<SearchOutcome, String> {
    let mut players = Vec::with_capacity(total_players);
    for shard_id in 0..index_store::PARTITION_COUNT {
        for row in pinned.shard(shard_id)? {
            players.push(row.player.clone());
        }
    }

    let all_hits = ranked_search::full_scan(&plan.query, &players)?;
    let matched = u64::try_from(all_hits.len())
        .map_err(|_| "matched count overflows u64".to_string())?;
    let scanned = u64::try_from(players.len())
        .map_err(|_| "scanned count overflows u64".to_string())?;
    let hits = all_hits.into_iter().take(plan.query.k).collect();

    Ok(SearchOutcome {
        ranking: Ranking {
            hits,
            missing: Vec::new(),
            matched,
            scanned,
            complete: true,
        },
        mode: Mode::Local,
        hedges: 0,
        workers: Vec::new(),
        elapsed_ms: elapsed_ms(started),
    })
}

fn execute_distributed(
    scheduler: &mut Scheduler,
    pinned: &PinnedRevision,
    plan: &SearchPlan,
    query_digest: &str,
    started: Instant,
) -> Result<SearchOutcome, String> {
    let deadline = started + Duration::from_millis(plan.deadline_ms);
    let expected: Vec<u16> = (0..index_store::PARTITION_COUNT).collect();
    let mut completed: BTreeMap<u16, ShardResult> = BTreeMap::new();
    let mut accepted_workers: BTreeSet<String> = BTreeSet::new();
    let mut pending: BTreeMap<u16, PendingShard> = BTreeMap::new();
    let mut owned_active_jobs: BTreeSet<String> = BTreeSet::new();

    // Dispatch all nonempty shards; count empty shards locally.
    for shard_id in 0..index_store::PARTITION_COUNT {
        let rows = pinned.shard(shard_id)?;
        if rows.is_empty() {
            completed.insert(
                shard_id,
                ShardResult {
                    revision: plan.query.revision.clone(),
                    query_digest: query_digest.to_string(),
                    shard: shard_id,
                    hits: Vec::new(),
                    matched: 0,
                    scanned: 0,
                },
            );
            continue;
        }

        let players: Vec<ScoutPlayer> = rows.iter().map(|row| row.player.clone()).collect();
        let primary_job_id = search_job_id(
            &pinned.manifest.career,
            &plan.request_id,
            query_digest,
            shard_id,
            0,
        );
        let input = compute_rpc::SearchInput {
            query: plan.query.clone(),
            shard: shard_id,
            players: players.clone(),
        };
        if let Err(err) = scheduler.submit_search_excluding(
            &primary_job_id,
            plan.priority,
            &input,
            None,
        ) {
            let _ = cancel_all_best_effort(scheduler, &owned_active_jobs);
            return Err(err);
        }
        owned_active_jobs.insert(primary_job_id.clone());
        pending.insert(
            shard_id,
            PendingShard {
                players: if plan.hedge_ms > 0 {
                    Some(players)
                } else {
                    None
                },
                primary_job_id,
                primary_owner: None,
                primary_leased_since: None,
                primary_failed: false,
                hedge_job_id: None,
                hedge_failed: false,
            },
        );
    }

    let mut hedges: usize = 0;
    let mut backoff_ms = INITIAL_POLL_BACKOFF_MS;
    let poll_result: Result<(), String> = (|| {
        while !pending.is_empty() {
            let mut finished_shards = Vec::new();
            let mut made_progress = false;
            let mut next_wake: Option<Duration> = None;
            let shard_ids: Vec<u16> = pending.keys().copied().collect();

            for shard_id in shard_ids {
                let mut accepted: Option<(ShardResult, Option<String>, Option<String>, String)> =
                    None;
                let mut hedge_to_submit: Option<(String, String, Vec<ScoutPlayer>)> = None;

                {
                    let state = pending.get_mut(&shard_id).expect("shard present");
                    let now = Instant::now();

                    if !state.primary_failed {
                        let st = scheduler.search_status(&state.primary_job_id)?;
                        match st.status.as_str() {
                            STATUS_DONE => {
                                let res = validate_winner(
                                    st,
                                    &plan.query.revision,
                                    query_digest,
                                    shard_id,
                                )?;
                                accepted = Some((
                                    res.0,
                                    res.1,
                                    state.hedge_job_id.clone(),
                                    state.primary_job_id.clone(),
                                ));
                            }
                            STATUS_FAILED | STATUS_CANCELLED => {
                                state.primary_failed = true;
                                state.primary_owner = None;
                                state.primary_leased_since = None;
                                owned_active_jobs.remove(&state.primary_job_id);
                                made_progress = true;
                            }
                            STATUS_RUNNING => {
                                if let Some(owner) = st.worker_id {
                                    if state.primary_owner.as_deref() != Some(owner.as_str()) {
                                        state.primary_owner = Some(owner);
                                        state.primary_leased_since = Some(now);
                                    }
                                } else {
                                    state.primary_owner = None;
                                    state.primary_leased_since = None;
                                }
                            }
                            _ => {
                                state.primary_owner = None;
                                state.primary_leased_since = None;
                            }
                        }
                    }

                    if accepted.is_none() && !state.hedge_failed {
                        if let Some(ref hedge_id) = state.hedge_job_id {
                            let st = scheduler.search_status(hedge_id)?;
                            match st.status.as_str() {
                                STATUS_DONE => {
                                    let res = validate_winner(
                                        st,
                                        &plan.query.revision,
                                        query_digest,
                                        shard_id,
                                    )?;
                                    let loser = if state.primary_failed {
                                        None
                                    } else {
                                        Some(state.primary_job_id.clone())
                                    };
                                    accepted = Some((res.0, res.1, loser, hedge_id.clone()));
                                }
                                STATUS_FAILED | STATUS_CANCELLED => {
                                    state.hedge_failed = true;
                                    owned_active_jobs.remove(hedge_id);
                                    made_progress = true;
                                }
                                _ => {}
                            }
                        }
                    }

                    if accepted.is_none() {
                        let hedge_still_live =
                            state.hedge_job_id.is_some() && !state.hedge_failed;
                        if state.primary_failed && !hedge_still_live {
                            finished_shards.push(shard_id);
                            made_progress = true;
                        } else if plan.hedge_ms > 0
                            && state.hedge_job_id.is_none()
                            && !state.primary_failed
                            && Instant::now() < deadline
                        {
                            if let (Some(ref owner), Some(leased_since)) =
                                (&state.primary_owner, state.primary_leased_since)
                            {
                                let hedge_delay = Duration::from_millis(plan.hedge_ms);
                                let held_for = now.saturating_duration_since(leased_since);
                                if held_for >= hedge_delay {
                                    let alt_workers = scheduler.live_compatible_worker_count(
                                        proto::Operation::Search,
                                        scheduler::SCORE_VERSION,
                                        Some(owner),
                                    )?;
                                    if alt_workers > 0 {
                                        let hedge_id = search_job_id(
                                            &pinned.manifest.career,
                                            &plan.request_id,
                                            query_digest,
                                            shard_id,
                                            1,
                                        );
                                        let players = state
                                            .players
                                            .take()
                                            .expect("players retained while hedging enabled");
                                        hedge_to_submit = Some((hedge_id, owner.clone(), players));
                                    }
                                } else {
                                    let wait = hedge_delay.saturating_sub(held_for);
                                    next_wake = Some(next_wake.map_or(wait, |prev| prev.min(wait)));
                                }
                            }
                        }
                    }
                }

                if let Some((result, worker_id, loser_job_id, winner_job_id)) = accepted {
                    owned_active_jobs.remove(&winner_job_id);
                    if let Some(loser) = loser_job_id {
                        cancel_one_best_effort(scheduler, &loser)?;
                        owned_active_jobs.remove(&loser);
                    }
                    if let Some(worker) = worker_id {
                        accepted_workers.insert(worker);
                    }
                    completed.insert(shard_id, result);
                    finished_shards.push(shard_id);
                    made_progress = true;
                } else if let Some((hedge_id, exclude_owner, players)) = hedge_to_submit {
                    let input = compute_rpc::SearchInput {
                        query: plan.query.clone(),
                        shard: shard_id,
                        players,
                    };
                    scheduler.submit_search_excluding(
                        &hedge_id,
                        plan.priority,
                        &input,
                        Some(&exclude_owner),
                    )?;
                    owned_active_jobs.insert(hedge_id.clone());
                    let state = pending.get_mut(&shard_id).expect("shard present");
                    state.hedge_job_id = Some(hedge_id);
                    hedges += 1;
                    made_progress = true;
                }
            }

            for shard_id in finished_shards {
                pending.remove(&shard_id);
            }
            if pending.is_empty() {
                break;
            }
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            if made_progress {
                backoff_ms = INITIAL_POLL_BACKOFF_MS;
            }
            let remaining = deadline.saturating_duration_since(now);
            let mut sleep_for = Duration::from_millis(backoff_ms).min(remaining);
            if let Some(wake) = next_wake {
                sleep_for = sleep_for.min(wake);
            }
            if !sleep_for.is_zero() {
                thread::sleep(sleep_for);
            }
            backoff_ms = backoff_ms.saturating_mul(2).min(MAX_POLL_BACKOFF_MS);
        }
        Ok(())
    })();

    if let Err(err) = poll_result {
        let _ = cancel_all_best_effort(scheduler, &owned_active_jobs);
        return Err(err);
    }

    // Cancel any remaining owned tasks after deadline expiry.
    cancel_all_best_effort(scheduler, &owned_active_jobs)?;

    let responses: Vec<ShardResult> = completed.into_values().collect();
    let ranking = ranked_search::merge(&plan.query, &expected, &responses)?;
    Ok(SearchOutcome {
        ranking,
        mode: Mode::Distributed,
        hedges,
        workers: accepted_workers.into_iter().collect(),
        elapsed_ms: elapsed_ms(started),
    })
}

fn validate_winner(
    status: SearchStatus,
    expected_revision: &str,
    expected_digest: &str,
    expected_shard: u16,
) -> Result<(ShardResult, Option<String>), String> {
    let result = status
        .result
        .ok_or_else(|| format!("completed search shard {expected_shard} missing result"))?;
    if result.revision != expected_revision {
        return Err(format!(
            "search shard {expected_shard} revision mismatch: got '{}', expected '{expected_revision}'",
            result.revision
        ));
    }
    if result.query_digest != expected_digest {
        return Err(format!(
            "search shard {expected_shard} query digest mismatch"
        ));
    }
    if result.shard != expected_shard {
        return Err(format!(
            "search shard {expected_shard} returned wrong shard index {}",
            result.shard
        ));
    }
    Ok((result, status.worker_id))
}

fn cancel_one_best_effort(scheduler: &mut Scheduler, job_id: &str) -> Result<(), String> {
    match scheduler.cancel(job_id) {
        Ok(()) => Ok(()),
        Err(err) if err.to_ascii_lowercase().contains("cannot cancel terminal job") => Ok(()),
        Err(err) => Err(err),
    }
}

fn cancel_all_best_effort(scheduler: &mut Scheduler, job_ids: &BTreeSet<String>) -> Result<(), String> {
    let mut first_err = None;
    for job_id in job_ids {
        if let Err(err) = cancel_one_best_effort(scheduler, job_id) {
            if first_err.is_none() {
                first_err = Some(err);
            }
        }
    }
    match first_err {
        Some(err) => Err(err),
        None => Ok(()),
    }
}

fn search_job_id(
    career: &str,
    request_id: &str,
    query_digest: &str,
    shard: u16,
    attempt: u8,
) -> String {
    let mut hasher = Sha256::new();
    hasher.update(JOB_ID_DOMAIN);
    hasher.update((career.len() as u64).to_be_bytes());
    hasher.update(career.as_bytes());
    hasher.update((request_id.len() as u64).to_be_bytes());
    hasher.update(request_id.as_bytes());
    hasher.update((query_digest.len() as u64).to_be_bytes());
    hasher.update(query_digest.as_bytes());
    hasher.update(shard.to_be_bytes());
    hasher.update([attempt]);
    let hex = format!("{:x}", hasher.finalize());
    format!("srch-{shard:02}-{attempt}-{hex}")
}

fn elapsed_ms(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
}
