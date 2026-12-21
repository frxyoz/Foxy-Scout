//! Opt-in desktop gateway to the local PostgreSQL coordinator, revision index,
//! and distributed ranked scouting search.
//!
//! Compiled only when both `cluster-store` and `cluster-rpc` features are
//! enabled. Ordinary standalone desktop usage requires no server, no DSN, and
//! no database connection: nothing touches PostgreSQL until the caller
//! explicitly opts into a cluster job operation or distributed search.
//!
//! # Security and data boundaries
//! - Operator configuration (`FSS_DATABASE_URL`, `FSS_LEASE_MS`,
//!   `FSS_MAX_ATTEMPTS`) stays strictly in the backend and is never exposed to
//!   the frontend, errors, or logs.
//! - PostgreSQL access uses [`coordinator::validate_local_pg_url`] and
//!   [`coordinator::connect_local_pg`] (Unix socket or loopback IP only).
//! - Cluster optimization job IDs are scoped to `planner-<lowercase UUID>`.
//! - Raw save paths and raw save contents are never written to PostgreSQL.
//! - Local ranked search always executes offline with zero database writes.
//! - Distributed ranked search publishes only complete projected
//!   [`IndexedPlayer`] rows, rejects partial reader warnings or malformed
//!   exclusions, preserves unknown fields as `None`, reuses an existing
//!   revision only after exact content verification, and never rolls back a
//!   newer head.
//! - No cluster or distributed failure silently falls back to local execution.

use std::collections::{BTreeMap, HashSet};
use std::env;
use std::path::Path;
use std::time::Instant;

use postgres::Client;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::compute_rpc::{self, proto, MAX_LEASE_TTL_MS, MIN_LEASE_TTL_MS};
use crate::coordinator::{self, DEFAULT_LEASE_MS, DEFAULT_MAX_ATTEMPTS};
use crate::distributed_search::{self, Mode, SearchOutcome, SearchPlan, MAX_DEADLINE_MS};
use crate::index_store::{self, IndexedPlayer};
use crate::planner::{self, PlanInput};
use crate::ranked_search::{self, Ranking};
use crate::replica::Replica;
use crate::scheduler::{self, ClusterMetrics, JobSummary, Scheduler};
use crate::scouting::{self, ScoutPlayer};
use crate::storage;

const PLANNER_ID_PREFIX: &str = "planner-";
const STALE_SAVE: &str = "This save has changed since the search was prepared (stale revision). Reload the save and try again.";

/// Typed ranked search request crossing the desktop command boundary.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RankedInput {
    pub path: String,
    pub career: String,
    pub plan: SearchPlan,
    pub export_all: bool,
}

/// Ranked search result paired with the count of excluded malformed rows.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RankedOutput {
    pub outcome: SearchOutcome,
    pub excluded: usize,
}

struct SchedulerSettings {
    database_url: String,
    lease_ms: u64,
    max_attempts: u32,
}

/// Returns `true` when `FSS_DATABASE_URL` is present and non-empty.
///
/// Checks configuration presence only: never parses, logs, exposes, or connects
/// to PostgreSQL.
pub fn configured() -> bool {
    env::var_os("FSS_DATABASE_URL")
        .and_then(|value| value.into_string().ok())
        .is_some_and(|value| !value.trim().is_empty())
}

fn required_env(name: &str) -> Result<String, String> {
    match env::var(name) {
        Ok(value) if !value.trim().is_empty() => Ok(value),
        Ok(_) => Err(format!("Cluster configuration {name} must not be empty.")),
        Err(env::VarError::NotPresent) => {
            Err(format!("Cluster mode is not configured ({name} is not set)."))
        }
        Err(env::VarError::NotUnicode(_)) => {
            Err(format!("Cluster configuration {name} must be valid UTF-8."))
        }
    }
}

fn optional_u64_env(name: &str, default: u64, min: u64, max: u64) -> Result<u64, String> {
    let raw = match env::var(name) {
        Ok(value) if value.trim().is_empty() => {
            return Err(format!(
                "Cluster configuration {name} must not be empty when set."
            ));
        }
        Ok(value) => value,
        Err(env::VarError::NotPresent) => return Ok(default),
        Err(env::VarError::NotUnicode(_)) => {
            return Err(format!("Cluster configuration {name} must be valid UTF-8."));
        }
    };
    let parsed: u64 = raw
        .trim()
        .parse()
        .map_err(|_| format!("Cluster configuration {name} must be a valid integer."))?;
    if !(min..=max).contains(&parsed) {
        return Err(format!(
            "Cluster configuration {name} must be between {min} and {max}."
        ));
    }
    Ok(parsed)
}

fn load_scheduler_settings() -> Result<SchedulerSettings, String> {
    let database_url = required_env("FSS_DATABASE_URL")?;
    coordinator::validate_local_pg_url(&database_url).map_err(|err| sanitize_error(err.to_string()))?;
    let lease_ms = optional_u64_env(
        "FSS_LEASE_MS",
        DEFAULT_LEASE_MS,
        MIN_LEASE_TTL_MS,
        MAX_LEASE_TTL_MS,
    )?;
    let max_attempts = optional_u64_env(
        "FSS_MAX_ATTEMPTS",
        u64::from(DEFAULT_MAX_ATTEMPTS),
        1,
        i32::MAX as u64,
    )? as u32;
    Ok(SchedulerSettings {
        database_url,
        lease_ms,
        max_attempts,
    })
}

fn open_migrated_scheduler(settings: &SchedulerSettings) -> Result<Scheduler, String> {
    let mut client = connect_local_pg_sanitized(&settings.database_url)?;
    scheduler::migrate(&mut client)
        .map_err(|_| "Cluster scheduler schema migration failed.".to_string())?;
    Scheduler::new(client, settings.lease_ms, settings.max_attempts).map_err(sanitize_error)
}

fn connect_local_pg_sanitized(database_url: &str) -> Result<Client, String> {
    coordinator::connect_local_pg(database_url).map_err(|err| sanitize_error(err.to_string()))
}

fn is_canonical_lowercase_uuid(value: &str) -> bool {
    if value.len() != 36 {
        return false;
    }
    value.bytes().enumerate().all(|(index, byte)| match index {
        8 | 13 | 18 | 23 => byte == b'-',
        _ => byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte),
    })
}

fn validate_planner_job_id(id: &str) -> Result<(), String> {
    let msg = "Cluster job ID must start with 'planner-' followed by a lowercase UUID.";
    let Some(rest) = id.strip_prefix(PLANNER_ID_PREFIX) else {
        return Err(msg.to_string());
    };
    if !is_canonical_lowercase_uuid(rest) {
        return Err(msg.to_string());
    }
    compute_rpc::validate_identifier("job_id", id).map_err(|_| msg.to_string())
}

fn sanitize_error(err: String) -> String {
    let lower = err.to_ascii_lowercase();
    if lower.contains("fss_database_url") {
        if lower.contains("loopback") || lower.contains("unix socket") || lower.contains("host") {
            "Cluster database configuration must specify a local Unix socket path or loopback IP address."
                .to_string()
        } else if lower.contains("sslmode") {
            "Cluster database configuration does not support sslmode=require in local NoTls mode."
                .to_string()
        } else {
            "Cluster database configuration is invalid.".to_string()
        }
    } else if lower.contains("failed to connect to local postgresql") {
        "Unable to connect to the local cluster database.".to_string()
    } else if lower.contains("job conflict") {
        "Cluster job conflict: existing job has different parameters or input.".to_string()
    } else if lower.contains("publication conflict") {
        "Published revision conflict: this revision already exists with different content."
            .to_string()
    } else if lower.contains("stale parent") {
        "Published revision conflict: the career head changed concurrently.".to_string()
    } else if lower.contains("is not published") || lower.contains("has no published revision") {
        "Requested revision is not published in the cluster index.".to_string()
    } else if lower.contains("not found") {
        "Cluster job not found.".to_string()
    } else if lower.contains("cannot cancel terminal job") {
        "Cannot cancel a cluster job that has already finished.".to_string()
    } else if lower.contains("exceeds wire limit") {
        "Search result limit k exceeds the distributed wire limit.".to_string()
    } else if lower.contains("duplicate player id") {
        "Duplicate player ID encountered; refusing ambiguous operation.".to_string()
    } else if lower.contains("player id must be positive")
        || lower.contains("player id must be a positive")
    {
        "Player ID must be a positive integer.".to_string()
    } else if lower.contains("does not match pinned revision") {
        "Query revision does not match the pinned revision.".to_string()
    } else if lower.contains("unsupported score_version") {
        "Unsupported scoring specification version.".to_string()
    } else if lower.contains("deadline_ms") || lower.contains("hedge_ms") {
        "Invalid distributed search timing bounds.".to_string()
    } else if lower.contains("schema version") && lower.contains("newer") {
        "Cluster database schema version is newer than this build supports.".to_string()
    } else if lower.contains("invalid ") || lower.contains("encode ") || lower.contains("prepare problem") {
        "Invalid cluster request or identifier.".to_string()
    } else {
        "Cluster operation failed.".to_string()
    }
}

/// Validates and submits one full-pool recruitment plan to the shared
/// PostgreSQL scheduler using `input.request_id` as the scheduler job ID.
///
/// Requires a `planner-<uuid>` job ID, rejects `time_limit_ms: Some(_)` until
/// cluster time limits are supported, validates the save revision before and
/// after loading, and never stores raw save paths or falls back locally.
pub fn submit_cluster(input: PlanInput) -> Result<JobSummary, String> {
    if input.time_limit_ms.is_some() {
        return Err(
            "Cluster optimization does not support time_limit_ms yet. Clear the time limit and try again."
                .to_string(),
        );
    }
    validate_planner_job_id(&input.request_id)?;
    let settings = load_scheduler_settings()?;
    let submission = planner::prepare_submission(input)?;

    let mut scheduler = open_migrated_scheduler(&settings)?;
    scheduler
        .submit(
            &submission.request_id,
            &submission.request.revision,
            submission.priority,
            &submission.prepared.problem,
        )
        .map_err(sanitize_error)?;
    scheduler
        .summary(&submission.request_id)
        .map_err(sanitize_error)
}

/// Returns the consistent [`JobSummary`] for an app-scoped cluster job.
pub fn cluster_status(id: &str) -> Result<JobSummary, String> {
    validate_planner_job_id(id)?;
    let settings = load_scheduler_settings()?;
    let mut scheduler = open_migrated_scheduler(&settings)?;
    scheduler.summary(id).map_err(sanitize_error)
}

/// Cancels an app-scoped queued or running cluster job idempotently.
pub fn cluster_cancel(id: &str) -> Result<(), String> {
    validate_planner_job_id(id)?;
    let settings = load_scheduler_settings()?;
    let mut scheduler = open_migrated_scheduler(&settings)?;
    scheduler.cancel(id).map_err(sanitize_error)
}

/// Returns a consistent read-only snapshot of cluster worker and job metrics.
pub fn cluster_metrics() -> Result<ClusterMetrics, String> {
    let settings = load_scheduler_settings()?;
    let mut scheduler = open_migrated_scheduler(&settings)?;
    scheduler.metrics().map_err(sanitize_error)
}

fn validate_save_and_career(path: &Path, raw_path: &str, career: &str) -> Result<(), String> {
    if !path
        .extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("fm"))
    {
        return Err("Select a Football Manager .fm save file.".to_string());
    }
    let career_trimmed = career.trim();
    if career_trimmed.is_empty() {
        return Err("Search career must not be blank.".to_string());
    }
    let raw_trimmed = raw_path.trim();
    let canonical = path.canonicalize().ok();
    if career_trimmed == raw_trimmed
        || canonical.as_ref().is_some_and(|canonical| {
            canonical.as_path() == Path::new(career_trimmed)
                || canonical.to_string_lossy().as_ref() == career_trimmed
        })
    {
        return Err("Search career must identify the career, not the save file path.".to_string());
    }
    Ok(())
}

fn validate_local_query(query: &ranked_search::Query, export_all: bool) -> Result<(), String> {
    if query.revision.trim().is_empty() {
        return Err("query revision must not be blank".to_string());
    }
    scouting::validate_spec(&query.role)?;
    if query.usd_per_unit_micros == 0 {
        return Err("usd_per_unit_micros must be greater than zero".to_string());
    }
    if !export_all && query.k == 0 {
        return Err("k must be greater than zero".to_string());
    }
    Ok(())
}

fn validate_distributed_plan(career: &str, plan: &SearchPlan) -> Result<(), String> {
    compute_rpc::validate_identifier("career", career)
        .map_err(|_| "Invalid cluster career identifier.".to_string())?;
    compute_rpc::validate_identifier("request_id", &plan.request_id)
        .map_err(|_| "Invalid search request_id identifier.".to_string())?;
    compute_rpc::validate_identifier("revision", &plan.query.revision)
        .map_err(|_| "Invalid query revision identifier.".to_string())?;
    if plan.deadline_ms == 0 || plan.deadline_ms > MAX_DEADLINE_MS {
        return Err("Invalid distributed search timing bounds.".to_string());
    }
    if plan.hedge_ms > MAX_DEADLINE_MS {
        return Err("Invalid distributed search timing bounds.".to_string());
    }
    if u32::from(plan.query.role.version) != scheduler::SCORE_VERSION {
        return Err("Unsupported scoring specification version.".to_string());
    }
    scouting::validate_spec(&plan.query.role)?;
    if plan.query.usd_per_unit_micros == 0 {
        return Err("usd_per_unit_micros must be greater than zero".to_string());
    }
    if plan.query.k == 0 {
        return Err("k must be greater than zero".to_string());
    }
    if plan.query.k > compute_rpc::MAX_SEARCH_K {
        return Err("Search result limit k exceeds the distributed wire limit.".to_string());
    }
    Ok(())
}

fn project_snapshot_rows(raw_rows: &[Value]) -> Result<(Vec<IndexedPlayer>, usize), String> {
    let mut rows = Vec::with_capacity(raw_rows.len());
    let mut seen_ids = HashSet::with_capacity(raw_rows.len());
    let mut excluded = 0usize;

    for raw in raw_rows {
        let player = match scouting::project(raw) {
            Ok(player) => player,
            Err(_) => {
                excluded += 1;
                continue;
            }
        };
        let my_club = match raw.as_object().and_then(|obj| obj.get("MyClub")) {
            None | Some(Value::Null) => None,
            Some(Value::Bool(flag)) => Some(*flag),
            Some(_) => {
                excluded += 1;
                continue;
            }
        };
        if !seen_ids.insert(player.id) {
            return Err(format!(
                "Duplicate player UID {} found in save; refusing ambiguous ranking.",
                player.id
            ));
        }
        rows.push(IndexedPlayer { player, my_club });
    }

    Ok((rows, excluded))
}

fn validate_publish_completeness(
    rows: &[IndexedPlayer],
    excluded: usize,
    reader_warnings: &[String],
) -> Result<(), String> {
    if !reader_warnings.is_empty() {
        return Err(
            "Save reader reported warnings (possible partial coverage); refusing complete distributed publication to avoid unsafe deletes."
                .to_string(),
        );
    }
    if excluded > 0 {
        return Err(format!(
            "Save contained {excluded} malformed player row(s); refusing complete distributed publication to avoid unsafe deletes."
        ));
    }
    if rows.is_empty() {
        return Err(
            "Save contains no projectable players; refusing complete distributed publication."
                .to_string(),
        );
    }
    Ok(())
}

fn execute_local_ranked(
    query: &ranked_search::Query,
    players: &[ScoutPlayer],
    export_all: bool,
    excluded: usize,
    started: Instant,
) -> Result<RankedOutput, String> {
    let all_hits = ranked_search::full_scan(query, players)?;
    let matched = u64::try_from(all_hits.len())
        .map_err(|_| "matched count overflows u64".to_string())?;
    let scanned = u64::try_from(players.len())
        .map_err(|_| "scanned count overflows u64".to_string())?;
    let hits = if export_all {
        all_hits
    } else {
        all_hits.into_iter().take(query.k).collect()
    };
    let elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);

    Ok(RankedOutput {
        outcome: SearchOutcome {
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
            elapsed_ms,
        },
        excluded,
    })
}

fn is_not_published_error(err: &str) -> bool {
    err.to_ascii_lowercase().contains("is not published")
}

fn verify_existing_revision_matches(
    client: &mut Client,
    manifest: &index_store::Manifest,
    expected_rows: &[IndexedPlayer],
) -> Result<(), String> {
    let expected: BTreeMap<u64, &IndexedPlayer> = expected_rows
        .iter()
        .map(|row| (row.player.id, row))
        .collect();
    let mut stored_count = 0usize;

    for partition in &manifest.partitions {
        let rows = index_store::read_partition(client, partition)
            .map_err(sanitize_error)?;
        for row in rows {
            stored_count += 1;
            let Some(expected_row) = expected.get(&row.player.id) else {
                return Err(
                    "Published revision conflict: this revision already exists with different content."
                        .to_string(),
                );
            };
            if *expected_row != &row {
                return Err(
                    "Published revision conflict: this revision already exists with different content."
                        .to_string(),
                );
            }
        }
    }

    if stored_count != expected.len() {
        return Err(
            "Published revision conflict: this revision already exists with different content."
                .to_string(),
        );
    }
    Ok(())
}

fn ensure_published(
    client: &mut Client,
    career: &str,
    revision: &str,
    rows: &[IndexedPlayer],
) -> Result<(), String> {
    match index_store::manifest(client, career, revision) {
        Ok(existing) => return verify_existing_revision_matches(client, &existing, rows),
        Err(err) if is_not_published_error(&err) => {}
        Err(err) => return Err(sanitize_error(err)),
    }

    let current_head = index_store::head(client, career).map_err(sanitize_error)?;
    let expected_parent = current_head.as_ref().map(|manifest| manifest.revision.as_str());
    match index_store::publish(client, career, revision, expected_parent, rows, true) {
        Ok(_) => Ok(()),
        Err(err) => {
            // Handle concurrent publication of the same revision by verifying stored content.
            if let Ok(existing) = index_store::manifest(client, career, revision) {
                verify_existing_revision_matches(client, &existing, rows)
            } else {
                Err(sanitize_error(err))
            }
        }
    }
}

fn execute_cluster_ranked(
    settings: &SchedulerSettings,
    career: &str,
    plan: &SearchPlan,
    rows: &[IndexedPlayer],
    excluded: usize,
) -> Result<RankedOutput, String> {
    let mut client = connect_local_pg_sanitized(&settings.database_url)?;
    index_store::migrate(&mut client)
        .map_err(|_| "Cluster index store schema migration failed.".to_string())?;
    scheduler::migrate(&mut client)
        .map_err(|_| "Cluster scheduler schema migration failed.".to_string())?;

    ensure_published(&mut client, career, &plan.query.revision, rows)?;

    let mut replica = Replica::default();
    let pinned = replica
        .pin(&mut client, career, &plan.query.revision)
        .map_err(sanitize_error)?;
    let mut scheduler = Scheduler::new(client, settings.lease_ms, settings.max_attempts)
        .map_err(sanitize_error)?;
    let outcome = distributed_search::execute(&mut scheduler, &pinned, plan)
        .map_err(sanitize_error)?;
    Ok(RankedOutput { outcome, excluded })
}

/// Executes a ranked scouting search against an on-disk save snapshot.
///
/// Validates the save fingerprint before and after loading against
/// `plan.query.revision`, projects positive unique IDs via
/// [`scouting::project`], counts malformed rows in `excluded`, and rejects
/// ambiguous duplicate IDs.
///
/// - `Mode::Local` always executes offline via [`ranked_search::full_scan`]
///   with zero database writes, returning all matches when `export_all` is
///   `true` or truncating to `k` otherwise.
/// - `Mode::Distributed` rejects `export_all`, requires a complete reader
///   snapshot without warnings or excluded rows, publishes only projected
///   [`IndexedPlayer`] rows, verifies content before reusing an existing
///   revision (without rolling back a newer head), pins the revision, and
///   executes via [`distributed_search::execute`].
/// - `Mode::Auto` runs locally offline when unconfigured, below
///   [`distributed_search::AUTO_DISTRIBUTED_MIN_PLAYERS`], above the wire `k`
///   cap, or when no live compatible search worker exists.
pub fn ranked(input: RankedInput) -> Result<RankedOutput, String> {
    let started = Instant::now();
    let path = Path::new(&input.path);
    validate_save_and_career(path, &input.path, &input.career)?;

    if input.export_all && input.plan.mode != Mode::Local {
        return Err("Full export (export_all) is only supported in local mode.".to_string());
    }

    let settings = match input.plan.mode {
        Mode::Local => {
            validate_local_query(&input.plan.query, input.export_all)?;
            None
        }
        Mode::Distributed => {
            validate_distributed_plan(&input.career, &input.plan)?;
            Some(load_scheduler_settings()?)
        }
        Mode::Auto => {
            validate_local_query(&input.plan.query, false)?;
            None
        }
    };

    let before = storage::fingerprint(path)?;
    if before != input.plan.query.revision {
        return Err(STALE_SAVE.to_string());
    }

    let snapshot = storage::load_save(path, false)?;
    if snapshot.revision != input.plan.query.revision {
        return Err(STALE_SAVE.to_string());
    }

    let after = storage::fingerprint(path)?;
    if after != input.plan.query.revision {
        return Err(STALE_SAVE.to_string());
    }

    let (rows, excluded) = project_snapshot_rows(&snapshot.players)?;

    match input.plan.mode {
        Mode::Local => {
            let players: Vec<ScoutPlayer> = rows.into_iter().map(|row| row.player).collect();
            execute_local_ranked(&input.plan.query, &players, input.export_all, excluded, started)
        }
        Mode::Distributed => {
            validate_publish_completeness(&rows, excluded, &snapshot.reader_warnings)?;
            let settings = settings.expect("distributed settings validated");
            execute_cluster_ranked(&settings, &input.career, &input.plan, &rows, excluded)
        }
        Mode::Auto => {
            if !configured()
                || rows.len() < distributed_search::AUTO_DISTRIBUTED_MIN_PLAYERS
                || input.plan.query.k > compute_rpc::MAX_SEARCH_K
            {
                let players: Vec<ScoutPlayer> = rows.into_iter().map(|row| row.player).collect();
                return execute_local_ranked(
                    &input.plan.query,
                    &players,
                    false,
                    excluded,
                    started,
                );
            }

            let settings = load_scheduler_settings()?;
            let mut probe = open_migrated_scheduler(&settings)?;
            let live = probe
                .live_compatible_worker_count(
                    proto::Operation::Search,
                    scheduler::SCORE_VERSION,
                    None,
                )
                .map_err(sanitize_error)?;
            drop(probe);

            if live == 0 {
                let players: Vec<ScoutPlayer> = rows.into_iter().map(|row| row.player).collect();
                return execute_local_ranked(
                    &input.plan.query,
                    &players,
                    false,
                    excluded,
                    started,
                );
            }

            validate_distributed_plan(&input.career, &input.plan)?;
            validate_publish_completeness(&rows, excluded, &snapshot.reader_warnings)?;
            let mut dist_plan = input.plan;
            dist_plan.mode = Mode::Distributed;
            execute_cluster_ranked(&settings, &input.career, &dist_plan, &rows, excluded)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn planner_job_id_requires_prefix_and_lowercase_uuid() {
        assert!(validate_planner_job_id("planner-123e4567-e89b-12d3-a456-426614174000").is_ok());
        for bad in [
            "",
            "req-1",
            "other-123e4567-e89b-12d3-a456-426614174000",
            "planner-",
            "planner-123e4567-e89b-12d3-a456-42661417400",
            "planner-123e4567-e89b-12d3-a456-4266141740000",
            "planner-123E4567-E89B-12D3-A456-426614174000",
            "planner-123e4567e89b12d3a456426614174000",
            "planner-123e4567-e89b-12d3-a456-42661417400g",
        ] {
            assert!(validate_planner_job_id(bad).is_err(), "must reject {bad:?}");
        }
    }

    #[test]
    fn projection_counts_malformed_preserves_unknowns_and_rejects_duplicates() {
        let raw = vec![
            json!({ "UID": 10, "Name": "Known True", "MyClub": true }),
            json!({ "UID": 11, "Name": "Unknown Club", "MyClub": null }),
            json!({ "UID": 0, "Name": "Zero UID" }),
            json!({ "UID": "bad", "Name": "Bad UID" }),
            json!({ "UID": 12, "Name": "Bad MyClub", "MyClub": "yes" }),
        ];
        let (rows, excluded) = project_snapshot_rows(&raw).expect("project rows");
        assert_eq!(rows.len(), 2);
        assert_eq!(excluded, 3);
        assert_eq!(rows[0].my_club, Some(true));
        assert_eq!(rows[1].my_club, None);
        assert_eq!(rows[1].player.age, None);
        assert_eq!(rows[1].player.fee_cents, None);
        assert_eq!(rows[1].player.weekly_cents, None);

        let dup = vec![
            json!({ "UID": 42, "Name": "First" }),
            json!({ "UID": 42, "Name": "Second" }),
        ];
        let err = project_snapshot_rows(&dup).expect_err("duplicate UID must fail");
        assert!(err.contains("42"), "unexpected duplicate error: {err}");
    }

    #[test]
    fn publish_completeness_rejects_warnings_exclusions_and_empty() {
        let (rows, _) = project_snapshot_rows(&[json!({ "UID": 1, "Name": "A" })]).unwrap();
        assert!(validate_publish_completeness(&rows, 0, &[]).is_ok());
        assert!(validate_publish_completeness(&rows, 0, &["partial".to_string()]).is_err());
        assert!(validate_publish_completeness(&rows, 1, &[]).is_err());
        assert!(validate_publish_completeness(&[], 0, &[]).is_err());
    }

    #[test]
    fn sanitize_error_strips_secrets_and_sql() {
        let cases = [
            "configuration error: FSS_DATABASE_URL TCP host must be an explicit loopback IP address",
            "database error: failed to connect to local PostgreSQL postgresql://u:supersecret@127.0.0.1/db",
            "begin transaction: FATAL password authentication failed for supersecret",
            "job conflict: existing job differs on supersecret",
        ];
        for raw in cases {
            let clean = sanitize_error(raw.to_string());
            assert!(!clean.contains("supersecret"), "leaked secret in: {clean}");
            assert!(!clean.contains("postgresql://"), "leaked DSN in: {clean}");
            assert!(!clean.contains("FATAL"), "leaked SQL error in: {clean}");
        }
    }
}
