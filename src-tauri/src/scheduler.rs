//! Durable PostgreSQL lease scheduler for distributed optimization tasks.
//!
//! Compiled only when both `cluster-store` and `cluster-rpc` features are
//! enabled. Tracks its own schema version in
//! `foxy_scout.scheduler_schema_version` independently of `index_store`.
//!
//! # Guarantees
//! - Every database mutation uses parameterized SQL in the `foxy_scout` schema.
//! - Lock order across all transactions is strictly
//!   `scheduler_worker (worker_id ASC)` -> `scheduler_session (session_id ASC)`
//!   -> `scheduler_job (job_id ASC)` -> `scheduler_task (task_id ASC)`.
//! - Worker identities are bound permanently to their first client certificate
//!   SHA-256 fingerprint; re-registration fences all prior active sessions and
//!   requeues (or fails, if retries are exhausted) their leased tasks.
//! - Lease expiry, heartbeat renewal, retry backoff, and chunk guards are
//!   evaluated against the PostgreSQL server wall clock (`clock_timestamp()`).
//! - Task expiry never implies completion or optimality; exhausted attempts
//!   transition both task and job to `failed`.
//! - No raw Football Manager saves, secrets, or database credentials are stored
//!   or returned, and no long transaction spans solving or engine preparation.

use std::collections::{BTreeMap, BTreeSet};

use postgres::{Client, Transaction};

use crate::compute_rpc::{
    self, proto, MAX_HEARTBEAT_INTERVAL_MS, MAX_LEASE_TTL_MS, MIN_HEARTBEAT_INTERVAL_MS,
    MIN_LEASE_TTL_MS, PROTOCOL_VERSION,
};
use crate::optimizer::{Engine, Problem};

mod metrics;
mod reports;
mod search;
pub use self::metrics::{ClusterMetrics, IncumbentPoint, JobMetrics, WorkerMetrics};
pub use self::reports::JobSummary;
pub use self::search::SearchStatus;

/// Current schema version for the scheduler tables.
pub const SCHEDULER_SCHEMA_VERSION: i32 = 5;
/// Score specification version supported by this scheduler build.
pub const SCORE_VERSION: u32 = 1;
/// Seconds a queued task waits to gain +1 effective priority point.
pub const AGING_SECONDS_PER_PRIORITY: i64 = 60;
/// Initial exponential retry backoff after a lease expires (milliseconds).
pub const BASE_RETRY_BACKOFF_MS: u64 = 100;
/// Maximum capped exponential retry backoff (milliseconds).
pub const MAX_RETRY_BACKOFF_MS: u64 = 30_000;
/// Backoff returned by `acquire` when no eligible task is immediately available.
pub const IDLE_BACKOFF_MS: u64 = 250;
/// Maximum number of idle split requests permitted per task.
pub const MAX_SPLIT_REQUESTS_PER_TASK: i32 = 3;
/// Minimum cooldown between successive idle split requests for the same task.
pub const SPLIT_REQUEST_COOLDOWN_MS: u64 = 5_000;

const MIGRATION_SQL: &str = include_str!("../migrations/002_scheduler.sql");
/// Distinct advisory lock key (`"foxyschd"`) separate from `index_store`.
const SCHEDULER_MIGRATION_LOCK: i64 = 0x666f_7879_7363_6864;
const MAX_ACQUIRE_CANDIDATES: i64 = 16;

const STATUS_QUEUED: &str = "queued";
const STATUS_RUNNING: &str = "running";
const STATUS_LEASED: &str = "leased";
const STATUS_DONE: &str = "done";
const STATUS_CANCELLED: &str = "cancelled";
const STATUS_FAILED: &str = "failed";

const ERROR_MAX_ATTEMPTS: &str = "max_attempts_exhausted";
const ERROR_MAX_ATTEMPTS_MSG: &str = "task lease expired after exhausting retry attempts";

fn db_error(context: &str, failure: postgres::Error) -> String {
    format!("{context}: {failure}")
}

fn heartbeat_interval_ms(ttl_ms: u64) -> u64 {
    (ttl_ms / 3).clamp(MIN_HEARTBEAT_INTERVAL_MS, ttl_ms.min(MAX_HEARTBEAT_INTERVAL_MS))
}

fn retry_backoff_ms(attempts: u32) -> u64 {
    let exp = attempts.saturating_sub(1).min(20);
    let factor = 1u64.checked_shl(exp).unwrap_or(u64::MAX);
    BASE_RETRY_BACKOFF_MS
        .saturating_mul(factor)
        .min(MAX_RETRY_BACKOFF_MS)
}

fn ms_to_interval_secs(ms: u64) -> f64 {
    (ms as f64) / 1000.0
}

fn validate_peer(peer: &str) -> Result<(), String> {
    compute_rpc::validate_sha256_hex(peer).map_err(|err| format!("invalid peer certificate: {err}"))
}

fn protocol_err(context: &str, err: compute_rpc::ProtocolError) -> String {
    format!("{context}: {err}")
}

/// Applies the scheduler schema migration transactionally and idempotently.
///
/// Uses a dedicated version table (`foxy_scout.scheduler_schema_version`) and
/// advisory lock so it evolves independently of `index_store::migrate`.
/// Rejects databases migrated by a newer build without downgrading.
pub fn migrate(db: &mut Client) -> Result<(), String> {
    let mut tx = db
        .transaction()
        .map_err(|failure| db_error("begin scheduler migration", failure))?;
    tx.execute(
        "SELECT pg_advisory_xact_lock($1)",
        &[&SCHEDULER_MIGRATION_LOCK],
    )
    .map_err(|failure| db_error("lock scheduler migration", failure))?;
    tx.batch_execute(
        "CREATE SCHEMA IF NOT EXISTS foxy_scout;
         CREATE TABLE IF NOT EXISTS foxy_scout.scheduler_schema_version (
             version integer PRIMARY KEY,
             applied_at timestamptz NOT NULL DEFAULT now()
         );",
    )
    .map_err(|failure| db_error("prepare scheduler migration bookkeeping", failure))?;

    let current: Option<i32> = tx
        .query_one(
            "SELECT max(version) FROM foxy_scout.scheduler_schema_version",
            &[],
        )
        .map_err(|failure| db_error("read scheduler schema version", failure))?
        .get(0);
    if let Some(version) = current {
        if version > SCHEDULER_SCHEMA_VERSION {
            return Err(format!(
                "scheduler schema version {version} is newer than supported version {SCHEDULER_SCHEMA_VERSION}"
            ));
        }
    }
    if current != Some(SCHEDULER_SCHEMA_VERSION) {
        tx.batch_execute(MIGRATION_SQL)
            .map_err(|failure| db_error("apply scheduler migration", failure))?;
        tx.execute(
            "INSERT INTO foxy_scout.scheduler_schema_version (version)
             VALUES ($1)
             ON CONFLICT (version) DO NOTHING",
            &[&SCHEDULER_SCHEMA_VERSION],
        )
        .map_err(|failure| db_error("record scheduler schema version", failure))?;
    }

    tx.commit()
        .map_err(|failure| db_error("commit scheduler migration", failure))
}

/// Durable PostgreSQL-backed optimization lease scheduler.
pub struct Scheduler {
    client: Client,
    ttl_ms: u64,
    max_attempts: u32,
}

struct AuthenticatedSession {
    capabilities: Vec<i32>,
    capacity: i32,
    score_version: i32,
}

struct ExistingJob {
    revision: String,
    operation: i32,
    score_version: i32,
    priority: i32,
    input_digest: String,
    input_length: i64,
    excluded_worker_id: Option<String>,
}

impl Scheduler {
    /// Creates a new scheduler owning `client` with validated lease TTL and
    /// maximum attempt count.
    pub fn new(client: Client, ttl_ms: u64, max_attempts: u32) -> Result<Self, String> {
        if !(MIN_LEASE_TTL_MS..=MAX_LEASE_TTL_MS).contains(&ttl_ms) {
            return Err(format!(
                "ttl_ms {ttl_ms} must be in [{MIN_LEASE_TTL_MS}, {MAX_LEASE_TTL_MS}]"
            ));
        }
        if max_attempts == 0 || max_attempts > i32::MAX as u32 {
            return Err(format!(
                "max_attempts {max_attempts} must be in [1, {}]",
                i32::MAX
            ));
        }
        Ok(Self {
            client,
            ttl_ms,
            max_attempts,
        })
    }

    /// Submits an optimization job durably.
    ///
    /// Encodes `problem` via `compute_rpc::encode_problem`, builds the initial
    /// `Engine` checkpoint outside any DB transaction, and inserts the job and
    /// its initial queued task atomically. Repeating the exact same `job_id`,
    /// `revision`, `priority`, and problem payload is idempotent; any mismatch
    /// returns an explicit conflict error.
    pub fn submit(
        &mut self,
        job_id: &str,
        revision: &str,
        priority: i32,
        problem: &Problem,
    ) -> Result<(), String> {
        compute_rpc::validate_identifier("job_id", job_id)
            .map_err(|err| protocol_err("invalid job_id", err))?;
        compute_rpc::validate_identifier("revision", revision)
            .map_err(|err| protocol_err("invalid revision", err))?;

        let (input_bytes, input_ref) = compute_rpc::encode_problem(problem)
            .map_err(|err| protocol_err("encode problem", err))?;
        let input_length = i64::try_from(input_ref.length_bytes)
            .map_err(|_| "encoded problem length overflows i64".to_string())?;
        let operation = proto::Operation::Optimization as i32;
        let score_version = SCORE_VERSION as i32;

        // Fast idempotency/conflict check before constructing Engine.
        if let Some(existing) = self.load_existing_job(job_id)? {
            return check_job_idempotency(
                job_id,
                &existing,
                revision,
                operation,
                score_version,
                priority,
                &input_ref.sha256_hex,
                input_length,
                None,
            );
        }

        // Build Engine and initial checkpoint outside any database transaction.
        let engine = Engine::new(problem).map_err(|err| format!("prepare problem: {err}"))?;
        let progress = engine
            .progress()
            .map_err(|err| format!("read initial progress: {err}"))?;
        let (checkpoint_bytes, checkpoint_digest) = compute_rpc::encode_checkpoint(&engine)
            .map_err(|err| protocol_err("encode initial checkpoint", err))?;
        let (incumbent_bytes, incumbent_digest, incumbent_score) = match progress.best {
            Some(ref best) => {
                let (bytes, digest) = compute_rpc::encode_solution(best)
                    .map_err(|err| protocol_err("encode initial incumbent", err))?;
                (Some(bytes), Some(digest), Some(best.score))
            }
            None => (None, None, None),
        };
        let nodes = i64::try_from(progress.nodes).unwrap_or(i64::MAX);
        let pruned = i64::try_from(progress.pruned).unwrap_or(i64::MAX);

        let mut tx = self
            .client
            .transaction()
            .map_err(|failure| db_error("begin submit transaction", failure))?;

        let inserted = tx
            .execute(
                "INSERT INTO foxy_scout.scheduler_job (
                     job_id, revision, operation, score_version, priority, status,
                     input_bytes, input_digest, input_length,
                     incumbent, incumbent_digest, incumbent_score
                 )
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12)
                 ON CONFLICT (job_id) DO NOTHING",
                &[
                    &job_id,
                    &revision,
                    &operation,
                    &score_version,
                    &priority,
                    &STATUS_QUEUED,
                    &input_bytes,
                    &input_ref.sha256_hex,
                    &input_length,
                    &incumbent_bytes,
                    &incumbent_digest,
                    &incumbent_score,
                ],
            )
            .map_err(|failure| db_error("insert scheduler job", failure))?;

        if inserted == 0 {
            let row = tx
                .query_one(
                    "SELECT revision, operation, score_version, priority, input_digest, input_length, excluded_worker_id
                     FROM foxy_scout.scheduler_job
                     WHERE job_id = $1
                     FOR UPDATE",
                    &[&job_id],
                )
                .map_err(|failure| db_error("load conflicting scheduler job", failure))?;
            let existing = ExistingJob {
                revision: row.get(0),
                operation: row.get(1),
                score_version: row.get(2),
                priority: row.get(3),
                input_digest: row.get(4),
                input_length: row.get(5),
                excluded_worker_id: row.get(6),
            };
            check_job_idempotency(
                job_id,
                &existing,
                revision,
                operation,
                score_version,
                priority,
                &input_ref.sha256_hex,
                input_length,
                None,
            )?;
            tx.commit()
                .map_err(|failure| db_error("commit idempotent submit", failure))?;
            return Ok(());
        }

        let task_id: String = tx
            .query_one(
                "SELECT 't-' || replace(gen_random_uuid()::text, '-', '')",
                &[],
            )
            .map_err(|failure| db_error("generate task id", failure))?
            .get(0);

        tx.execute(
            "INSERT INTO foxy_scout.scheduler_task (
                 task_id, job_id, status, checkpoint, checkpoint_digest,
                 nodes, pruned, checkpoint_nodes, checkpoint_pruned, upper_bound
             )
             VALUES ($1, $2, $3, $4, $5, $6, $7, $6, $7, $8)",
            &[
                &task_id,
                &job_id,
                &STATUS_QUEUED,
                &checkpoint_bytes,
                &checkpoint_digest,
                &nodes,
                &pruned,
                &progress.upper_bound,
            ],
        )
        .map_err(|failure| db_error("insert initial scheduler task", failure))?;

        tx.commit()
            .map_err(|failure| db_error("commit submit transaction", failure))
    }

    /// Submits one durable ranked-search shard job with a single queued task
    /// and no checkpoint or incumbent.
    ///
    /// Repeating the exact same `job_id`, `priority`, and encoded
    /// [`compute_rpc::SearchInput`] is idempotent; any mismatch in scope,
    /// operation, priority, or payload digest returns an explicit conflict.
    pub fn submit_search(
        &mut self,
        job_id: &str,
        priority: i32,
        input: &compute_rpc::SearchInput,
    ) -> Result<(), String> {
        self.submit_search_excluding(job_id, priority, input, None)
    }

    /// Submits one durable ranked-search shard job optionally excluding a
    /// worker ID from claiming the task (used to place hedge attempts on a
    /// distinct compatible worker).
    ///
    /// Repeating the exact same `job_id`, `priority`, `exclude_worker_id`, and
    /// encoded [`compute_rpc::SearchInput`] is idempotent; any mismatch
    /// returns an explicit conflict.
    pub fn submit_search_excluding(
        &mut self,
        job_id: &str,
        priority: i32,
        input: &compute_rpc::SearchInput,
        exclude_worker_id: Option<&str>,
    ) -> Result<(), String> {
        compute_rpc::validate_identifier("job_id", job_id)
            .map_err(|err| protocol_err("invalid job_id", err))?;
        let revision = input.query.revision.as_str();
        compute_rpc::validate_identifier("revision", revision)
            .map_err(|err| protocol_err("invalid revision", err))?;
        if let Some(excluded) = exclude_worker_id {
            compute_rpc::validate_identifier("exclude_worker_id", excluded)
                .map_err(|err| protocol_err("invalid exclude_worker_id", err))?;
        }
        if u32::from(input.query.role.version) != SCORE_VERSION {
            return Err(format!(
                "unsupported score_version {}; expected {SCORE_VERSION}",
                input.query.role.version
            ));
        }

        let (input_bytes, input_ref) = compute_rpc::encode_search_input(input)
            .map_err(|err| protocol_err("encode search input", err))?;
        let input_length = i64::try_from(input_ref.length_bytes)
            .map_err(|_| "encoded search input length overflows i64".to_string())?;
        let operation = proto::Operation::Search as i32;
        let score_version = SCORE_VERSION as i32;

        if let Some(existing) = self.load_existing_job(job_id)? {
            return check_job_idempotency(
                job_id,
                &existing,
                revision,
                operation,
                score_version,
                priority,
                &input_ref.sha256_hex,
                input_length,
                exclude_worker_id,
            );
        }

        let mut tx = self
            .client
            .transaction()
            .map_err(|failure| db_error("begin submit_search transaction", failure))?;

        let inserted = tx
            .execute(
                "INSERT INTO foxy_scout.scheduler_job (
                     job_id, revision, operation, score_version, priority, status,
                     input_bytes, input_digest, input_length,
                     incumbent, incumbent_digest, incumbent_score,
                     search_result, search_result_digest, excluded_worker_id
                 )
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, NULL, NULL, NULL, NULL, NULL, $10)
                 ON CONFLICT (job_id) DO NOTHING",
                &[
                    &job_id,
                    &revision,
                    &operation,
                    &score_version,
                    &priority,
                    &STATUS_QUEUED,
                    &input_bytes,
                    &input_ref.sha256_hex,
                    &input_length,
                    &exclude_worker_id,
                ],
            )
            .map_err(|failure| db_error("insert search scheduler job", failure))?;

        if inserted == 0 {
            let row = tx
                .query_one(
                    "SELECT revision, operation, score_version, priority, input_digest, input_length, excluded_worker_id
                     FROM foxy_scout.scheduler_job
                     WHERE job_id = $1
                     FOR UPDATE",
                    &[&job_id],
                )
                .map_err(|failure| db_error("load conflicting search job", failure))?;
            let existing = ExistingJob {
                revision: row.get(0),
                operation: row.get(1),
                score_version: row.get(2),
                priority: row.get(3),
                input_digest: row.get(4),
                input_length: row.get(5),
                excluded_worker_id: row.get(6),
            };
            check_job_idempotency(
                job_id,
                &existing,
                revision,
                operation,
                score_version,
                priority,
                &input_ref.sha256_hex,
                input_length,
                exclude_worker_id,
            )?;
            tx.commit()
                .map_err(|failure| db_error("commit idempotent submit_search", failure))?;
            return Ok(());
        }

        let task_id: String = tx
            .query_one(
                "SELECT 't-' || replace(gen_random_uuid()::text, '-', '')",
                &[],
            )
            .map_err(|failure| db_error("generate search task id", failure))?
            .get(0);

        tx.execute(
            "INSERT INTO foxy_scout.scheduler_task (
                 task_id, job_id, status, checkpoint, checkpoint_digest,
                 nodes, pruned, checkpoint_nodes, checkpoint_pruned, upper_bound
             )
             VALUES ($1, $2, $3, NULL, NULL, 0, 0, 0, 0, NULL)",
            &[&task_id, &job_id, &STATUS_QUEUED],
        )
        .map_err(|failure| db_error("insert initial search task", failure))?;

        tx.commit()
            .map_err(|failure| db_error("commit submit_search transaction", failure))
    }

    /// Registers a worker session, binding `worker_id` permanently to its first
    /// certificate fingerprint and fencing any previously active session.
    pub fn register(
        &mut self,
        peer: &str,
        req: proto::RegisterRequest,
    ) -> Result<proto::RegisterResponse, String> {
        validate_peer(peer)?;
        compute_rpc::validate_register_request(&req)
            .map_err(|err| protocol_err("invalid register request", err))?;
        if req.score_version != SCORE_VERSION {
            return Err(format!(
                "unsupported score_version {}; expected {SCORE_VERSION}",
                req.score_version
            ));
        }

        let capacity = i32::try_from(req.capacity)
            .map_err(|_| "worker capacity overflows i32".to_string())?;
        let score_version = i32::try_from(req.score_version)
            .map_err(|_| "score_version overflows i32".to_string())?;
        let accepted_capabilities = req.capabilities.clone();

        let mut tx = self
            .client
            .transaction()
            .map_err(|failure| db_error("begin register transaction", failure))?;

        // Lock order level 1: scheduler_worker.
        tx.execute(
            "INSERT INTO foxy_scout.scheduler_worker (worker_id, cert_fingerprint)
             VALUES ($1, $2)
             ON CONFLICT (worker_id) DO NOTHING",
            &[&req.worker_id, &peer],
        )
        .map_err(|failure| db_error("upsert scheduler worker", failure))?;
        let bound_cert: String = tx
            .query_one(
                "SELECT cert_fingerprint
                 FROM foxy_scout.scheduler_worker
                 WHERE worker_id = $1
                 FOR UPDATE",
                &[&req.worker_id],
            )
            .map_err(|failure| db_error("lock scheduler worker", failure))?
            .get(0);
        if bound_cert != peer {
            return Err(format!(
                "worker {} is bound to a different certificate fingerprint",
                req.worker_id
            ));
        }

        // Lock order level 2: active scheduler_session rows for this worker.
        let old_sessions: Vec<String> = tx
            .query(
                "SELECT session_id
                 FROM foxy_scout.scheduler_session
                 WHERE worker_id = $1 AND active = true
                 ORDER BY session_id ASC
                 FOR UPDATE",
                &[&req.worker_id],
            )
            .map_err(|failure| db_error("lock active worker sessions", failure))?
            .into_iter()
            .map(|row| row.get(0))
            .collect();

        if !old_sessions.is_empty() {
            // Lock order level 3: affected scheduler_job rows.
            let affected_jobs: Vec<String> = tx
                .query(
                    "SELECT DISTINCT job_id
                     FROM foxy_scout.scheduler_task
                     WHERE session_id = ANY($1) AND status = $2
                     ORDER BY job_id ASC",
                    &[&old_sessions, &STATUS_LEASED],
                )
                .map_err(|failure| db_error("find fenced jobs", failure))?
                .into_iter()
                .map(|row| row.get(0))
                .collect();

            if !affected_jobs.is_empty() {
                let job_statuses: BTreeMap<String, String> = tx
                    .query(
                        "SELECT job_id, status
                         FROM foxy_scout.scheduler_job
                         WHERE job_id = ANY($1)
                         ORDER BY job_id ASC
                         FOR UPDATE",
                        &[&affected_jobs],
                    )
                    .map_err(|failure| db_error("lock fenced jobs", failure))?
                    .into_iter()
                    .map(|row| (row.get(0), row.get(1)))
                    .collect();

                // Lock order level 4: all tasks belonging to affected jobs in task_id order.
                let task_rows = tx
                    .query(
                        "SELECT task_id, job_id, status, session_id, attempts
                         FROM foxy_scout.scheduler_task
                         WHERE job_id = ANY($1)
                         ORDER BY task_id ASC
                         FOR UPDATE",
                        &[&affected_jobs],
                    )
                    .map_err(|failure| db_error("lock fenced tasks", failure))?;

                let mut failed_jobs: BTreeSet<String> = BTreeSet::new();
                for row in &task_rows {
                    let task_id: String = row.get(0);
                    let job_id: String = row.get(1);
                    let status: String = row.get(2);
                    let sess: Option<String> = row.get(3);
                    let attempts: i32 = row.get(4);

                    if status != STATUS_LEASED {
                        continue;
                    }
                    let Some(sess_id) = sess else {
                        continue;
                    };
                    if !old_sessions.iter().any(|s| s == &sess_id) {
                        continue;
                    }

                    let job_status = job_statuses.get(&job_id).map(String::as_str).unwrap_or("");
                    if job_status != STATUS_RUNNING && job_status != STATUS_QUEUED {
                        tx.execute(
                            "UPDATE foxy_scout.scheduler_task
                             SET status = $2,
                                 session_id = NULL,
                                 lease_expires_at = NULL,
                                 split_requested = false,
                                 split_requested_at = NULL,
                                 updated_at = clock_timestamp()
                             WHERE task_id = $1",
                            &[&task_id, &STATUS_CANCELLED],
                        )
                        .map_err(|failure| db_error("cancel fenced task", failure))?;
                    } else if attempts >= self.max_attempts as i32 {
                        failed_jobs.insert(job_id.clone());
                        tx.execute(
                            "UPDATE foxy_scout.scheduler_task
                             SET status = $2,
                                 session_id = NULL,
                                 lease_expires_at = NULL,
                                 split_requested = false,
                                 split_requested_at = NULL,
                                 updated_at = clock_timestamp()
                             WHERE task_id = $1",
                            &[&task_id, &STATUS_FAILED],
                        )
                        .map_err(|failure| db_error("fail fenced task", failure))?;
                    } else {
                        tx.execute(
                            "UPDATE foxy_scout.scheduler_task
                             SET status = $2,
                                 session_id = NULL,
                                 lease_expires_at = NULL,
                                 available_at = clock_timestamp(),
                                 split_requested = false,
                                 split_requested_at = NULL,
                                 updated_at = clock_timestamp()
                             WHERE task_id = $1",
                            &[&task_id, &STATUS_QUEUED],
                        )
                        .map_err(|failure| db_error("requeue fenced task", failure))?;
                    }
                }

                for job_id in &failed_jobs {
                    fail_job_and_siblings(&mut tx, job_id)?;
                }

                for job_id in &affected_jobs {
                    if failed_jobs.contains(job_id) {
                        continue;
                    }
                    let job_status = job_statuses.get(job_id).map(String::as_str).unwrap_or("");
                    if job_status == STATUS_RUNNING {
                        recompute_running_job_status(&mut tx, job_id)?;
                    }
                }
            }

            tx.execute(
                "UPDATE foxy_scout.scheduler_session
                 SET active = false
                 WHERE session_id = ANY($1)",
                &[&old_sessions],
            )
            .map_err(|failure| db_error("fence prior worker sessions", failure))?;
        }

        // Opaque session ID derived from PostgreSQL CSPRNG (`gen_random_uuid`).
        let session_id: String = tx
            .query_one(
                "SELECT 's-' || replace(gen_random_uuid()::text, '-', '')
                        || replace(gen_random_uuid()::text, '-', '')",
                &[],
            )
            .map_err(|failure| db_error("generate opaque session id", failure))?
            .get(0);

        tx.execute(
            "INSERT INTO foxy_scout.scheduler_session (
                 session_id, worker_id, cert_fingerprint, capabilities,
                 capacity, score_version, active, last_heartbeat_at
             )
             VALUES ($1, $2, $3, $4, $5, $6, true, clock_timestamp())",
            &[
                &session_id,
                &req.worker_id,
                &peer,
                &accepted_capabilities,
                &capacity,
                &score_version,
            ],
        )
        .map_err(|failure| db_error("insert worker session", failure))?;

        tx.commit()
            .map_err(|failure| db_error("commit register transaction", failure))?;

        let resp = proto::RegisterResponse {
            protocol_version: PROTOCOL_VERSION,
            session_id,
            heartbeat_interval_ms: heartbeat_interval_ms(self.ttl_ms),
            accepted_capabilities,
        };
        compute_rpc::validate_register_response(&resp)
            .map_err(|err| protocol_err("invalid register response", err))?;
        Ok(resp)
    }

    /// Renews matching unexpired active leases using the PostgreSQL server
    /// clock and emits cancellation directives for stale, expired, or cancelled
    /// leases.
    pub fn heartbeat(
        &mut self,
        peer: &str,
        req: proto::HeartbeatRequest,
    ) -> Result<proto::HeartbeatResponse, String> {
        validate_peer(peer)?;
        compute_rpc::validate_heartbeat_request(&req)
            .map_err(|err| protocol_err("invalid heartbeat request", err))?;

        let ttl_secs = ms_to_interval_secs(self.ttl_ms);
        let mut tx = self
            .client
            .transaction()
            .map_err(|failure| db_error("begin heartbeat transaction", failure))?;

        // Lock order levels 1 -> 2.
        let _session = authenticate_session_for_worker(
            &mut tx,
            peer,
            &req.worker_id,
            &req.session_id,
            false,
        )?;
        tx.execute(
            "UPDATE foxy_scout.scheduler_session
             SET last_heartbeat_at = clock_timestamp()
             WHERE session_id = $1",
            &[&req.session_id],
        )
        .map_err(|failure| db_error("update session heartbeat", failure))?;

        // Lock order level 3: distinct job_ids in ascending order.
        let mut job_ids: Vec<String> = req
            .leases
            .iter()
            .map(|status| status.lease.as_ref().expect("validated").job_id.clone())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        job_ids.sort();

        let jobs: BTreeMap<String, (String, i32, Option<Vec<u8>>)> = if job_ids.is_empty() {
            BTreeMap::new()
        } else {
            tx.query(
                "SELECT job_id, status, operation, incumbent
                 FROM foxy_scout.scheduler_job
                 WHERE job_id = ANY($1)
                 ORDER BY job_id ASC
                 FOR UPDATE",
                &[&job_ids],
            )
            .map_err(|failure| db_error("lock heartbeat jobs", failure))?
            .into_iter()
            .map(|row| (row.get(0), (row.get(1), row.get(2), row.get(3))))
            .collect()
        };

        let opt_op = proto::Operation::Optimization as i32;

        // Lock order level 4: tasks in ascending task_id order.
        let mut indexed: Vec<(usize, &proto::LeaseStatus)> =
            req.leases.iter().enumerate().collect();
        indexed.sort_by(|a, b| {
            let la = a.1.lease.as_ref().expect("validated");
            let lb = b.1.lease.as_ref().expect("validated");
            la.task_id.cmp(&lb.task_id)
        });

        let mut directives: Vec<Option<proto::LeaseDirective>> = vec![None; req.leases.len()];
        for (idx, status) in indexed {
            let lease = status.lease.as_ref().expect("validated");
            let counters = status.counters.as_ref().expect("validated");
            let nodes = i64::try_from(counters.nodes).unwrap_or(i64::MAX);
            let pruned = i64::try_from(counters.pruned).unwrap_or(i64::MAX);

            let Some((job_status, job_op, incumbent)) = jobs.get(&lease.job_id) else {
                directives[idx] = Some(cancel_directive(lease.clone(), self.ttl_ms));
                continue;
            };
            if job_status != STATUS_RUNNING {
                directives[idx] = Some(cancel_directive(lease.clone(), self.ttl_ms));
                continue;
            }

            let task_row = tx
                .query_opt(
                    "SELECT status, session_id, generation, split_requested
                     FROM foxy_scout.scheduler_task
                     WHERE task_id = $1 AND job_id = $2
                     FOR UPDATE",
                    &[&lease.task_id, &lease.job_id],
                )
                .map_err(|failure| db_error("lock heartbeat task", failure))?;

            let Some(row) = task_row else {
                directives[idx] = Some(cancel_directive(lease.clone(), self.ttl_ms));
                continue;
            };
            let task_status: String = row.get(0);
            let task_session: Option<String> = row.get(1);
            let task_generation: i64 = row.get(2);
            let split_requested: bool = row.get(3);

            // Recheck lease expiry strictly AFTER acquiring job and task locks.
            let unexpired: bool = tx
                .query_one(
                    "SELECT (lease_expires_at IS NOT NULL AND lease_expires_at > clock_timestamp())
                     FROM foxy_scout.scheduler_task
                     WHERE task_id = $1 AND job_id = $2",
                    &[&lease.task_id, &lease.job_id],
                )
                .map_err(|failure| db_error("recheck heartbeat lease expiry after lock", failure))?
                .get(0);

            let matches = task_status == STATUS_LEASED
                && task_session.as_deref() == Some(req.session_id.as_str())
                && task_generation == lease.generation as i64
                && unexpired;

            if !matches {
                directives[idx] = Some(cancel_directive(lease.clone(), self.ttl_ms));
                continue;
            }

            let updated = tx
                .execute(
                    "UPDATE foxy_scout.scheduler_task
                     SET lease_expires_at = clock_timestamp() + ($2::double precision * interval '1 second'),
                         nodes = GREATEST(nodes, $3),
                         pruned = GREATEST(pruned, $4),
                         split_requested = false,
                         updated_at = clock_timestamp()
                     WHERE task_id = $1
                       AND status = $5
                       AND session_id = $6
                       AND generation = $7
                       AND lease_expires_at IS NOT NULL
                       AND lease_expires_at > clock_timestamp()",
                    &[
                        &lease.task_id,
                        &ttl_secs,
                        &nodes,
                        &pruned,
                        &STATUS_LEASED,
                        &req.session_id,
                        &(lease.generation as i64),
                    ],
                )
                .map_err(|failure| db_error("renew task lease", failure))?;
            if updated != 1 {
                directives[idx] = Some(cancel_directive(lease.clone(), self.ttl_ms));
                continue;
            }

            directives[idx] = Some(proto::LeaseDirective {
                lease: Some(lease.clone()),
                lease_ttl_ms: self.ttl_ms,
                cancel: false,
                split: *job_op == opt_op && split_requested,
                incumbent: if *job_op == opt_op {
                    incumbent.clone()
                } else {
                    None
                },
            });
        }

        tx.commit()
            .map_err(|failure| db_error("commit heartbeat transaction", failure))?;

        let resp = proto::HeartbeatResponse {
            protocol_version: PROTOCOL_VERSION,
            heartbeat_interval_ms: heartbeat_interval_ms(self.ttl_ms),
            directives: directives.into_iter().map(|d| d.expect("filled")).collect(),
        };
        compute_rpc::validate_heartbeat_response(&resp)
            .map_err(|err| protocol_err("invalid heartbeat response", err))?;
        Ok(resp)
    }

    /// Acquires the highest-effective-priority queued optimization task if the
    /// authenticated worker is capable and has remaining capacity.
    ///
    /// When an idle optimization-capable worker finds no queued task, requests
    /// a bounded split directive on one compatible busy task.
    pub fn acquire(
        &mut self,
        peer: &str,
        req: proto::AcquireRequest,
    ) -> Result<proto::AcquireResponse, String> {
        validate_peer(peer)?;
        compute_rpc::validate_acquire_request(&req)
            .map_err(|err| protocol_err("invalid acquire request", err))?;

        let ttl_secs = ms_to_interval_secs(self.ttl_ms);
        let opt_op = proto::Operation::Optimization as i32;
        let search_op = proto::Operation::Search as i32;
        let aging_secs = AGING_SECONDS_PER_PRIORITY;
        let cooldown_secs = ms_to_interval_secs(SPLIT_REQUEST_COOLDOWN_MS);

        let max_attempts = self.max_attempts;
        let mut tx = self
            .client
            .transaction()
            .map_err(|failure| db_error("begin acquire transaction", failure))?;

        // Lock order levels 1 -> 2 (worker FOR UPDATE serializes capacity across connections).
        let session = authenticate_session_for_worker(
            &mut tx,
            peer,
            &req.worker_id,
            &req.session_id,
            true,
        )?;
        if req.available_capacity > session.capacity as u32 {
            return Err(format!(
                "available_capacity {} exceeds registered capacity {}",
                req.available_capacity, session.capacity
            ));
        }

        tx.execute(
            "UPDATE foxy_scout.scheduler_session
             SET last_heartbeat_at = clock_timestamp()
             WHERE session_id = $1",
            &[&req.session_id],
        )
        .map_err(|failure| db_error("update session activity on acquire", failure))?;

        // Reap expired leases before counting active capacity (lock order levels 3 -> 4).
        let _reaped = reap_in_tx(&mut tx, max_attempts)?;

        let active_leased: i64 = tx
            .query_one(
                "SELECT count(*)
                 FROM foxy_scout.scheduler_task
                 WHERE session_id = $1
                   AND status = $2
                   AND lease_expires_at IS NOT NULL
                   AND lease_expires_at > clock_timestamp()",
                &[&req.session_id, &STATUS_LEASED],
            )
            .map_err(|failure| db_error("count active leases", failure))?
            .get(0);

        let allowed_ops: Vec<i32> = session
            .capabilities
            .iter()
            .copied()
            .filter(|&op| op == opt_op || op == search_op)
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();

        if active_leased >= i64::from(session.capacity) || allowed_ops.is_empty() {
            tx.commit()
                .map_err(|failure| db_error("commit idle acquire", failure))?;
            return Ok(idle_response());
        }

        let candidates = tx
            .query(
                "SELECT t.task_id, t.job_id
                 FROM foxy_scout.scheduler_task t
                 JOIN foxy_scout.scheduler_job j ON j.job_id = t.job_id
                 WHERE t.status = $1
                   AND j.status IN ($2, $3)
                   AND j.operation = ANY($4)
                   AND j.score_version = $5
                   AND (j.excluded_worker_id IS NULL OR j.excluded_worker_id <> $8)
                   AND t.available_at <= clock_timestamp()
                 ORDER BY
                   (j.priority::bigint + GREATEST(floor(EXTRACT(EPOCH FROM (clock_timestamp() - t.available_at)) / $6::double precision)::bigint, 0)) DESC,
                   j.created_at ASC,
                   j.seq ASC,
                   t.created_at ASC,
                   t.seq ASC
                 LIMIT $7",
                &[
                    &STATUS_QUEUED,
                    &STATUS_QUEUED,
                    &STATUS_RUNNING,
                    &allowed_ops,
                    &session.score_version,
                    &(aging_secs as f64),
                    &MAX_ACQUIRE_CANDIDATES,
                    &req.worker_id,
                ],
            )
            .map_err(|failure| db_error("query queued task candidates", failure))?;

        for cand in candidates {
            let task_id: String = cand.get(0);
            let job_id: String = cand.get(1);

            // Lock order level 3 -> 4.
            let Some(job_row) = tx
                .query_opt(
                    "SELECT status, operation, score_version, revision,
                            input_digest, input_length, incumbent, excluded_worker_id
                     FROM foxy_scout.scheduler_job
                     WHERE job_id = $1
                     FOR UPDATE",
                    &[&job_id],
                )
                .map_err(|failure| db_error("lock candidate job", failure))?
            else {
                continue;
            };
            let job_status: String = job_row.get(0);
            let job_op: i32 = job_row.get(1);
            let job_score_version: i32 = job_row.get(2);
            let excluded_worker_id: Option<String> = job_row.get(7);
            if (job_status != STATUS_QUEUED && job_status != STATUS_RUNNING)
                || !allowed_ops.contains(&job_op)
                || job_score_version != session.score_version
                || excluded_worker_id.as_deref() == Some(req.worker_id.as_str())
            {
                continue;
            }

            let Some(task_row) = tx
                .query_opt(
                    "SELECT generation, attempts, checkpoint
                     FROM foxy_scout.scheduler_task
                     WHERE task_id = $1
                       AND job_id = $2
                       AND status = $3
                     FOR UPDATE SKIP LOCKED",
                    &[&task_id, &job_id, &STATUS_QUEUED],
                )
                .map_err(|failure| db_error("lock candidate task", failure))?
            else {
                continue;
            };

            let available: bool = tx
                .query_one(
                    "SELECT (available_at <= clock_timestamp())
                     FROM foxy_scout.scheduler_task
                     WHERE task_id = $1 AND job_id = $2",
                    &[&task_id, &job_id],
                )
                .map_err(|failure| db_error("recheck task availability after lock", failure))?
                .get(0);
            if !available {
                continue;
            }

            let prev_gen: i64 = task_row.get(0);
            let prev_attempts: i32 = task_row.get(1);
            let checkpoint: Option<Vec<u8>> = task_row.get(2);
            let next_gen = prev_gen
                .checked_add(1)
                .ok_or_else(|| "task generation overflow".to_string())?;
            let next_attempts = prev_attempts
                .checked_add(1)
                .ok_or_else(|| "task attempts overflow".to_string())?;

            tx.execute(
                "UPDATE foxy_scout.scheduler_task
                 SET status = $2,
                     generation = $3,
                     attempts = $4,
                     session_id = $5,
                     lease_expires_at = clock_timestamp() + ($6::double precision * interval '1 second'),
                     report_seq = 0,
                     last_report_digest = NULL,
                     last_report_session_id = NULL,
                     split_requested = false,
                     split_requested_at = NULL,
                     updated_at = clock_timestamp()
                 WHERE task_id = $1",
                &[
                    &task_id,
                    &STATUS_LEASED,
                    &next_gen,
                    &next_attempts,
                    &req.session_id,
                    &ttl_secs,
                ],
            )
            .map_err(|failure| db_error("claim task lease", failure))?;

            if job_status == STATUS_QUEUED {
                tx.execute(
                    "UPDATE foxy_scout.scheduler_job
                     SET status = $2, updated_at = clock_timestamp()
                     WHERE job_id = $1",
                    &[&job_id, &STATUS_RUNNING],
                )
                .map_err(|failure| db_error("mark job running", failure))?;
            }

            let revision: String = job_row.get(3);
            let input_digest: String = job_row.get(4);
            let input_length: i64 = job_row.get(5);
            let incumbent: Option<Vec<u8>> = job_row.get(6);
            if job_op == search_op && (checkpoint.is_some() || incumbent.is_some()) {
                return Err(format!(
                    "search task {task_id} for job {job_id} must not carry checkpoint or incumbent"
                ));
            }

            tx.commit()
                .map_err(|failure| db_error("commit task acquisition", failure))?;

            let resp = proto::AcquireResponse {
                protocol_version: PROTOCOL_VERSION,
                outcome: Some(proto::acquire_response::Outcome::Task(proto::Task {
                    lease: Some(proto::Lease {
                        job_id,
                        task_id,
                        generation: next_gen as u64,
                        session_id: req.session_id,
                    }),
                    lease_ttl_ms: self.ttl_ms,
                    operation: job_op,
                    revision,
                    score_version: job_score_version as u32,
                    input: Some(proto::InputRef {
                        sha256_hex: input_digest,
                        length_bytes: input_length as u64,
                    }),
                    checkpoint,
                    incumbent,
                })),
            };
            compute_rpc::validate_acquire_response(&resp)
                .map_err(|err| protocol_err("invalid acquire response", err))?;
            return Ok(resp);
        }

        // No queued task available: an idle optimization-capable worker requests
        // a bounded split directive on one compatible busy optimization task.
        // Search-only workers never trigger splits on optimization jobs, and
        // search jobs are never split.
        if active_leased == 0 && session.capabilities.contains(&opt_op) {
            let split_candidate = tx
                .query_opt(
                    "SELECT t.task_id, t.job_id
                     FROM foxy_scout.scheduler_task t
                     JOIN foxy_scout.scheduler_job j ON j.job_id = t.job_id
                     WHERE t.status = $1
                       AND t.lease_expires_at IS NOT NULL
                       AND t.lease_expires_at > clock_timestamp()
                       AND t.session_id <> $2
                       AND t.split_requested = false
                       AND t.split_request_count < $3
                       AND (t.split_requested_at IS NULL
                            OR t.split_requested_at + ($4::double precision * interval '1 second') <= clock_timestamp())
                       AND j.status = $5
                       AND j.operation = $6
                       AND j.score_version = $7
                     ORDER BY
                       (j.priority::bigint + GREATEST(floor(EXTRACT(EPOCH FROM (clock_timestamp() - t.available_at)) / $8::double precision)::bigint, 0)) DESC,
                       j.created_at ASC,
                       j.seq ASC,
                       t.created_at ASC,
                       t.seq ASC
                     LIMIT 1",
                    &[
                        &STATUS_LEASED,
                        &req.session_id,
                        &MAX_SPLIT_REQUESTS_PER_TASK,
                        &cooldown_secs,
                        &STATUS_RUNNING,
                        &opt_op,
                        &session.score_version,
                        &(aging_secs as f64),
                    ],
                )
                .map_err(|failure| db_error("find split demand candidate", failure))?;

            if let Some(row) = split_candidate {
                let task_id: String = row.get(0);
                let job_id: String = row.get(1);
                let locked_job = tx
                    .query_opt(
                        "SELECT status FROM foxy_scout.scheduler_job WHERE job_id = $1 FOR UPDATE",
                        &[&job_id],
                    )
                    .map_err(|failure| db_error("lock split demand job", failure))?;
                if locked_job
                    .map(|r| r.get::<_, String>(0) == STATUS_RUNNING)
                    .unwrap_or(false)
                {
                    let locked_task = tx
                        .query_opt(
                            "SELECT task_id
                             FROM foxy_scout.scheduler_task
                             WHERE task_id = $1 AND job_id = $2
                             FOR UPDATE SKIP LOCKED",
                            &[&task_id, &job_id],
                        )
                        .map_err(|failure| db_error("lock split demand task", failure))?;
                    if locked_task.is_some() {
                        tx.execute(
                            "UPDATE foxy_scout.scheduler_task
                             SET split_requested = true,
                                 split_request_count = split_request_count + 1,
                                 split_requested_at = clock_timestamp(),
                                 updated_at = clock_timestamp()
                             WHERE task_id = $1
                               AND job_id = $2
                               AND status = $3
                               AND lease_expires_at IS NOT NULL
                               AND lease_expires_at > clock_timestamp()
                               AND split_requested = false
                               AND split_request_count < $4
                               AND (split_requested_at IS NULL
                                    OR split_requested_at + ($5::double precision * interval '1 second') <= clock_timestamp())",
                            &[
                                &task_id,
                                &job_id,
                                &STATUS_LEASED,
                                &MAX_SPLIT_REQUESTS_PER_TASK,
                                &cooldown_secs,
                            ],
                        )
                        .map_err(|failure| db_error("record split demand", failure))?;
                    }
                }
            }
        }

        tx.commit()
            .map_err(|failure| db_error("commit idle acquire", failure))?;
        Ok(idle_response())
    }

    /// Streams one bounded chunk of a job's immutable encoded input using SQL
    /// `substring`, guarded by active authenticated session, matching
    /// unexpired lease, generation, running job status, and input digest.
    pub fn fetch(
        &mut self,
        peer: &str,
        req: proto::FetchChunkRequest,
    ) -> Result<proto::FetchChunkResponse, String> {
        validate_peer(peer)?;
        compute_rpc::validate_fetch_chunk_request(&req)
            .map_err(|err| protocol_err("invalid fetch chunk request", err))?;

        let lease = req.lease.as_ref().expect("validated");
        let start_1based = lease_chunk_start(req.offset)?;
        let max_len = i32::try_from(req.max_bytes)
            .map_err(|_| "chunk max_bytes overflows i32".to_string())?;
        let generation = i64::try_from(lease.generation)
            .map_err(|_| "lease generation overflows i64".to_string())?;

        let mut tx = self
            .client
            .transaction()
            .map_err(|failure| db_error("begin fetch transaction", failure))?;

        authenticate_session_by_id(&mut tx, peer, &lease.session_id)?;

        let row = tx
            .query_opt(
                "SELECT j.input_length,
                        octet_length(j.input_bytes)::bigint,
                        substring(j.input_bytes FROM $1::integer FOR $2::integer)
                 FROM foxy_scout.scheduler_task t
                 JOIN foxy_scout.scheduler_job j ON j.job_id = t.job_id
                 WHERE t.task_id = $3
                   AND t.job_id = $4
                   AND t.status = $5
                   AND j.status = $6
                   AND t.session_id = $7
                   AND t.generation = $8
                   AND t.lease_expires_at IS NOT NULL
                   AND t.lease_expires_at > clock_timestamp()
                   AND j.input_digest = $9",
                &[
                    &start_1based,
                    &max_len,
                    &lease.task_id,
                    &lease.job_id,
                    &STATUS_LEASED,
                    &STATUS_RUNNING,
                    &lease.session_id,
                    &generation,
                    &req.sha256_hex,
                ],
            )
            .map_err(|failure| db_error("fetch input chunk", failure))?;

        let Some(row) = row else {
            return Err(
                "chunk fetch denied: lease is missing, stale, expired, cancelled, or digest does not match"
                    .to_string(),
            );
        };
        let total_length_i64: i64 = row.get(0);
        let actual_length_i64: i64 = row.get(1);
        let data: Vec<u8> = row.get(2);
        if total_length_i64 <= 0 || total_length_i64 != actual_length_i64 {
            return Err("stored job input length metadata is inconsistent".to_string());
        }
        let total_length = total_length_i64 as u64;
        if req.offset >= total_length {
            return Err("chunk offset is at or beyond total_length".to_string());
        }
        let end = req
            .offset
            .checked_add(data.len() as u64)
            .ok_or_else(|| "chunk end offset overflows u64".to_string())?;
        let eof = end == total_length;

        tx.commit()
            .map_err(|failure| db_error("commit fetch transaction", failure))?;

        let resp = proto::FetchChunkResponse {
            protocol_version: PROTOCOL_VERSION,
            sha256_hex: req.sha256_hex.clone(),
            offset: req.offset,
            total_length,
            data,
            eof,
        };
        compute_rpc::validate_fetch_chunk_response(&resp, &req)
            .map_err(|err| protocol_err("invalid fetch chunk response", err))?;
        Ok(resp)
    }

    /// Cancels a queued or running job and revokes all non-terminal tasks.
    /// Repeating cancellation on an already-cancelled job is idempotent.
    pub fn cancel(&mut self, job_id: &str) -> Result<(), String> {
        compute_rpc::validate_identifier("job_id", job_id)
            .map_err(|err| protocol_err("invalid job_id", err))?;

        let mut tx = self
            .client
            .transaction()
            .map_err(|failure| db_error("begin cancel transaction", failure))?;

        let Some(row) = tx
            .query_opt(
                "SELECT status FROM foxy_scout.scheduler_job WHERE job_id = $1 FOR UPDATE",
                &[&job_id],
            )
            .map_err(|failure| db_error("lock job for cancellation", failure))?
        else {
            return Err(format!("job {job_id} not found"));
        };
        let status: String = row.get(0);
        if status == STATUS_CANCELLED {
            tx.commit()
                .map_err(|failure| db_error("commit idempotent cancel", failure))?;
            return Ok(());
        }
        if status != STATUS_QUEUED && status != STATUS_RUNNING {
            return Err(format!(
                "cannot cancel terminal job {job_id} in status {status}"
            ));
        }

        // Lock order level 4: tasks in ascending task_id order.
        let task_ids: Vec<String> = tx
            .query(
                "SELECT task_id
                 FROM foxy_scout.scheduler_task
                 WHERE job_id = $1
                 ORDER BY task_id ASC
                 FOR UPDATE",
                &[&job_id],
            )
            .map_err(|failure| db_error("lock tasks for cancellation", failure))?
            .into_iter()
            .map(|r| r.get(0))
            .collect();

        tx.execute(
            "UPDATE foxy_scout.scheduler_job
             SET status = $2, updated_at = clock_timestamp()
             WHERE job_id = $1",
            &[&job_id, &STATUS_CANCELLED],
        )
        .map_err(|failure| db_error("mark job cancelled", failure))?;

        if !task_ids.is_empty() {
            tx.execute(
                "UPDATE foxy_scout.scheduler_task
                 SET status = $2,
                     session_id = NULL,
                     lease_expires_at = NULL,
                     split_requested = false,
                     split_requested_at = NULL,
                     updated_at = clock_timestamp()
                 WHERE task_id = ANY($1)
                   AND status IN ($3, $4)",
                &[&task_ids, &STATUS_CANCELLED, &STATUS_QUEUED, &STATUS_LEASED],
            )
            .map_err(|failure| db_error("cancel job tasks", failure))?;
        }

        tx.commit()
            .map_err(|failure| db_error("commit cancel transaction", failure))
    }

    /// Reaps expired leased tasks using the PostgreSQL server clock.
    ///
    /// Expired tasks with remaining attempts are requeued with capped
    /// exponential backoff and retain their latest checkpoint, counters, and
    /// bound. Tasks that have exhausted `max_attempts` fail both the task and
    /// its job (expiry never implies optimality).
    pub fn reap(&mut self) -> Result<u64, String> {
        let max_attempts = self.max_attempts;
        let mut tx = self
            .client
            .transaction()
            .map_err(|failure| db_error("begin reap transaction", failure))?;
        let reaped = reap_in_tx(&mut tx, max_attempts)?;
        tx.commit()
            .map_err(|failure| db_error("commit reap transaction", failure))?;
        Ok(reaped)
    }

    fn load_existing_job(&mut self, job_id: &str) -> Result<Option<ExistingJob>, String> {
        let row = self
            .client
            .query_opt(
                "SELECT revision, operation, score_version, priority, input_digest, input_length, excluded_worker_id
                 FROM foxy_scout.scheduler_job
                 WHERE job_id = $1",
                &[&job_id],
            )
            .map_err(|failure| db_error("query existing scheduler job", failure))?;
        Ok(row.map(|r| ExistingJob {
            revision: r.get(0),
            operation: r.get(1),
            score_version: r.get(2),
            priority: r.get(3),
            input_digest: r.get(4),
            input_length: r.get(5),
            excluded_worker_id: r.get(6),
        }))
    }
}

fn reap_in_tx(tx: &mut Transaction<'_>, max_attempts: u32) -> Result<u64, String> {
    let job_ids: Vec<String> = tx
        .query(
            "SELECT DISTINCT job_id
             FROM foxy_scout.scheduler_task
             WHERE status = $1
               AND lease_expires_at IS NOT NULL
               AND lease_expires_at <= clock_timestamp()
             ORDER BY job_id ASC",
            &[&STATUS_LEASED],
        )
        .map_err(|failure| db_error("find jobs with expired leases", failure))?
        .into_iter()
        .map(|row| row.get(0))
        .collect();

    if job_ids.is_empty() {
        return Ok(0);
    }

    // Lock order level 3: jobs in ascending job_id order.
    let job_statuses: BTreeMap<String, String> = tx
        .query(
            "SELECT job_id, status
             FROM foxy_scout.scheduler_job
             WHERE job_id = ANY($1)
             ORDER BY job_id ASC
             FOR UPDATE",
            &[&job_ids],
        )
        .map_err(|failure| db_error("lock jobs for reaping", failure))?
        .into_iter()
        .map(|row| (row.get(0), row.get(1)))
        .collect();

    // Lock order level 4: tasks in ascending task_id order.
    let tasks = tx
        .query(
            "SELECT task_id, job_id, status, attempts
             FROM foxy_scout.scheduler_task
             WHERE job_id = ANY($1)
             ORDER BY task_id ASC
             FOR UPDATE",
            &[&job_ids],
        )
        .map_err(|failure| db_error("lock tasks for reaping", failure))?;

    // Recheck expiry strictly AFTER acquiring job and task locks.
    let locked_task_ids: Vec<String> = tasks.iter().map(|r| r.get(0)).collect();
    let expired_map: BTreeMap<String, bool> = if locked_task_ids.is_empty() {
        BTreeMap::new()
    } else {
        tx.query(
            "SELECT task_id,
                    (lease_expires_at IS NOT NULL AND lease_expires_at <= clock_timestamp()) AS expired
             FROM foxy_scout.scheduler_task
             WHERE task_id = ANY($1)",
            &[&locked_task_ids],
        )
        .map_err(|failure| db_error("recheck task expiry after lock for reaping", failure))?
        .into_iter()
        .map(|row| (row.get(0), row.get(1)))
        .collect()
    };

    let mut reaped = 0u64;
    let mut failed_jobs: BTreeSet<String> = BTreeSet::new();
    let mut touched_jobs: BTreeSet<String> = BTreeSet::new();

    for row in &tasks {
        let task_id: String = row.get(0);
        let job_id: String = row.get(1);
        let status: String = row.get(2);
        let attempts: i32 = row.get(3);
        let expired = expired_map.get(&task_id).copied().unwrap_or(false);

        if status != STATUS_LEASED || !expired {
            continue;
        }
        reaped += 1;
        touched_jobs.insert(job_id.clone());

        let job_status = job_statuses.get(&job_id).map(String::as_str).unwrap_or("");
        if job_status != STATUS_RUNNING && job_status != STATUS_QUEUED {
            tx.execute(
                "UPDATE foxy_scout.scheduler_task
                 SET status = $2,
                     session_id = NULL,
                     lease_expires_at = NULL,
                     expiry_count = expiry_count + 1,
                     split_requested = false,
                     split_requested_at = NULL,
                     updated_at = clock_timestamp()
                 WHERE task_id = $1",
                &[&task_id, &STATUS_CANCELLED],
            )
            .map_err(|failure| db_error("cancel expired task of inactive job", failure))?;
        } else if attempts >= max_attempts as i32 {
            failed_jobs.insert(job_id.clone());
            tx.execute(
                "UPDATE foxy_scout.scheduler_task
                 SET status = $2,
                     session_id = NULL,
                     lease_expires_at = NULL,
                     expiry_count = expiry_count + 1,
                     split_requested = false,
                     split_requested_at = NULL,
                     updated_at = clock_timestamp()
                 WHERE task_id = $1",
                &[&task_id, &STATUS_FAILED],
            )
            .map_err(|failure| db_error("fail exhausted task", failure))?;
        } else {
            let backoff_secs = ms_to_interval_secs(retry_backoff_ms(attempts.max(1) as u32));
            tx.execute(
                "UPDATE foxy_scout.scheduler_task
                 SET status = $2,
                     session_id = NULL,
                     lease_expires_at = NULL,
                     available_at = clock_timestamp() + ($3::double precision * interval '1 second'),
                     expiry_count = expiry_count + 1,
                     split_requested = false,
                     split_requested_at = NULL,
                     updated_at = clock_timestamp()
                 WHERE task_id = $1",
                &[&task_id, &STATUS_QUEUED, &backoff_secs],
            )
            .map_err(|failure| db_error("requeue expired task", failure))?;
        }
    }

    for job_id in &failed_jobs {
        fail_job_and_siblings(tx, job_id)?;
    }

    for job_id in &touched_jobs {
        if failed_jobs.contains(job_id) {
            continue;
        }
        let job_status = job_statuses.get(job_id).map(String::as_str).unwrap_or("");
        if job_status == STATUS_RUNNING {
            recompute_running_job_status(tx, job_id)?;
        }
    }

    Ok(reaped)
}

fn check_job_idempotency(
    job_id: &str,
    existing: &ExistingJob,
    revision: &str,
    operation: i32,
    score_version: i32,
    priority: i32,
    input_digest: &str,
    input_length: i64,
    excluded_worker_id: Option<&str>,
) -> Result<(), String> {
    if existing.revision == revision
        && existing.operation == operation
        && existing.score_version == score_version
        && existing.priority == priority
        && existing.input_digest == input_digest
        && existing.input_length == input_length
        && existing.excluded_worker_id.as_deref() == excluded_worker_id
    {
        Ok(())
    } else {
        Err(format!(
            "job conflict: job {job_id} already exists with different parameters or input digest"
        ))
    }
}

fn lease_chunk_start(offset: u64) -> Result<i32, String> {
    let one_based = offset
        .checked_add(1)
        .ok_or_else(|| "chunk offset overflows u64".to_string())?;
    i32::try_from(one_based).map_err(|_| "chunk offset exceeds PostgreSQL substring limit".to_string())
}

fn cancel_directive(lease: proto::Lease, ttl_ms: u64) -> proto::LeaseDirective {
    proto::LeaseDirective {
        lease: Some(lease),
        lease_ttl_ms: ttl_ms,
        cancel: true,
        split: false,
        incumbent: None,
    }
}

fn idle_response() -> proto::AcquireResponse {
    proto::AcquireResponse {
        protocol_version: PROTOCOL_VERSION,
        outcome: Some(proto::acquire_response::Outcome::IdleBackoffMs(
            IDLE_BACKOFF_MS,
        )),
    }
}

fn authenticate_session_for_worker(
    tx: &mut Transaction<'_>,
    peer: &str,
    worker_id: &str,
    session_id: &str,
    lock_worker_exclusive: bool,
) -> Result<AuthenticatedSession, String> {
    // Lock order level 1: scheduler_worker.
    let worker_query = if lock_worker_exclusive {
        "SELECT cert_fingerprint FROM foxy_scout.scheduler_worker WHERE worker_id = $1 FOR UPDATE"
    } else {
        "SELECT cert_fingerprint FROM foxy_scout.scheduler_worker WHERE worker_id = $1 FOR SHARE"
    };
    let Some(worker_row) = tx
        .query_opt(worker_query, &[&worker_id])
        .map_err(|failure| db_error("load scheduler worker", failure))?
    else {
        return Err(format!("unknown worker {worker_id}"));
    };
    let bound_cert: String = worker_row.get(0);
    if bound_cert != peer {
        return Err(format!(
            "peer certificate does not match worker {worker_id}"
        ));
    }

    // Lock order level 2: scheduler_session.
    let Some(session_row) = tx
        .query_opt(
            "SELECT worker_id, cert_fingerprint, capabilities, capacity, score_version, active
             FROM foxy_scout.scheduler_session
             WHERE session_id = $1
             FOR UPDATE",
            &[&session_id],
        )
        .map_err(|failure| db_error("load scheduler session", failure))?
    else {
        return Err("unknown worker session".to_string());
    };
    let sess_worker: String = session_row.get(0);
    let sess_cert: String = session_row.get(1);
    let capabilities: Vec<i32> = session_row.get(2);
    let capacity: i32 = session_row.get(3);
    let score_version: i32 = session_row.get(4);
    let active: bool = session_row.get(5);

    if !active {
        return Err("worker session has been fenced or deactivated".to_string());
    }
    if sess_worker != worker_id || sess_cert != peer {
        return Err("worker session does not match worker_id and peer certificate".to_string());
    }

    Ok(AuthenticatedSession {
        capabilities,
        capacity,
        score_version,
    })
}

fn authenticate_session_by_id(
    tx: &mut Transaction<'_>,
    peer: &str,
    session_id: &str,
) -> Result<String, String> {
    let Some(worker_row) = tx
        .query_opt(
            "SELECT worker_id FROM foxy_scout.scheduler_session WHERE session_id = $1",
            &[&session_id],
        )
        .map_err(|failure| db_error("lookup session worker", failure))?
    else {
        return Err("unknown worker session".to_string());
    };
    let worker_id: String = worker_row.get(0);
    let _ = authenticate_session_for_worker(tx, peer, &worker_id, session_id, false)?;
    Ok(worker_id)
}

fn fail_job_and_siblings(tx: &mut Transaction<'_>, job_id: &str) -> Result<(), String> {
    fail_job_and_siblings_with_error(tx, job_id, ERROR_MAX_ATTEMPTS, ERROR_MAX_ATTEMPTS_MSG)
}

fn fail_job_and_siblings_with_error(
    tx: &mut Transaction<'_>,
    job_id: &str,
    error_code: &str,
    error_message: &str,
) -> Result<(), String> {
    tx.execute(
        "UPDATE foxy_scout.scheduler_job
         SET status = $2,
             error_code = $3,
             error_message = $4,
             updated_at = clock_timestamp()
         WHERE job_id = $1",
        &[&job_id, &STATUS_FAILED, &error_code, &error_message],
    )
    .map_err(|failure| db_error("fail job after retry exhaustion", failure))?;
    tx.execute(
        "UPDATE foxy_scout.scheduler_task
         SET status = $2,
             session_id = NULL,
             lease_expires_at = NULL,
             split_requested = false,
             split_requested_at = NULL,
             updated_at = clock_timestamp()
         WHERE job_id = $1
           AND status IN ($3, $4)",
        &[&job_id, &STATUS_CANCELLED, &STATUS_QUEUED, &STATUS_LEASED],
    )
    .map_err(|failure| db_error("cancel sibling tasks of failed job", failure))?;
    Ok(())
}

fn recompute_running_job_status(tx: &mut Transaction<'_>, job_id: &str) -> Result<(), String> {
    let active_leases: i64 = tx
        .query_one(
            "SELECT count(*)
             FROM foxy_scout.scheduler_task
             WHERE job_id = $1 AND status = $2",
            &[&job_id, &STATUS_LEASED],
        )
        .map_err(|failure| db_error("count remaining job leases", failure))?
        .get(0);
    if active_leases == 0 {
        tx.execute(
            "UPDATE foxy_scout.scheduler_job
             SET status = $2, updated_at = clock_timestamp()
             WHERE job_id = $1 AND status = $3",
            &[&job_id, &STATUS_QUEUED, &STATUS_RUNNING],
        )
        .map_err(|failure| db_error("return job to queued status", failure))?;
    }
    Ok(())
}
