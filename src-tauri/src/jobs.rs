//! Durable SQLite journal for recruitment optimization jobs.
//!
//! The journal separates two concerns:
//!
//! - an **immutable submission** (request, prepared solver input, priority,
//!   currency and pinned conversion rate) written exactly once per request ID;
//! - a **small mutable row** holding status, monotonically increasing sequence,
//!   latest progress, checkpoint bytes and cumulative elapsed time.
//!
//! Every mutation is a short `IMMEDIATE` transaction that increments the
//! sequence, so a stale writer that lost its job to a pause, cancel, or
//! recovery is rejected instead of overwriting newer state. Solving never holds
//! the write lock: callers claim a job, run the engine outside the store, then
//! commit a checkpoint with [`JobStore::save`].
//!
//! Only projected solver inputs are persisted. Raw save files, player rows and
//! database credentials never enter this journal.

use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::optimizer::{Engine, Progress};
use crate::recruitment;

/// Current on-disk schema version, tracked through `PRAGMA user_version`.
const SCHEMA_VERSION: i64 = 1;

/// How long a writer waits for another connection's transaction before failing.
const BUSY_TIMEOUT_MS: u64 = 5_000;

const SCHEMA_V1: &str = r#"
CREATE TABLE IF NOT EXISTS submissions (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    request_id TEXT NOT NULL UNIQUE,
    payload TEXT NOT NULL,
    digest TEXT NOT NULL,
    problem_digest TEXT NOT NULL,
    priority INTEGER NOT NULL,
    created_ms INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS jobs (
    id INTEGER PRIMARY KEY,
    status TEXT NOT NULL,
    sequence INTEGER NOT NULL,
    progress TEXT NOT NULL,
    checkpoint BLOB NOT NULL,
    elapsed_ms INTEGER NOT NULL,
    run_base_ms INTEGER NOT NULL,
    run_elapsed_ms INTEGER NOT NULL,
    error TEXT,
    updated_ms INTEGER NOT NULL,
    FOREIGN KEY (id) REFERENCES submissions (id) ON DELETE CASCADE
);
CREATE INDEX IF NOT EXISTS jobs_queue ON jobs (status, id);
"#;

/// Lifecycle of a journaled job.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Queued,
    Running,
    Paused,
    Cancelled,
    Failed,
    Optimal,
    Infeasible,
}

impl Status {
    pub fn as_str(self) -> &'static str {
        match self {
            Status::Queued => "queued",
            Status::Running => "running",
            Status::Paused => "paused",
            Status::Cancelled => "cancelled",
            Status::Failed => "failed",
            Status::Optimal => "optimal",
            Status::Infeasible => "infeasible",
        }
    }

    /// Terminal statuses never transition again.
    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            Status::Cancelled | Status::Failed | Status::Optimal | Status::Infeasible
        )
    }

    fn parse(value: &str) -> Result<Self, String> {
        Ok(match value {
            "queued" => Status::Queued,
            "running" => Status::Running,
            "paused" => Status::Paused,
            "cancelled" => Status::Cancelled,
            "failed" => Status::Failed,
            "optimal" => Status::Optimal,
            "infeasible" => Status::Infeasible,
            other => return Err(format!("unknown job status '{other}'")),
        })
    }
}

/// One submitted job: immutable inputs plus its pinned conversion context.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Submission {
    pub request_id: String,
    pub request: recruitment::Request,
    pub prepared: recruitment::Prepared,
    pub priority: i32,
    pub currency: String,
    pub usd_per_unit_micros: u64,
    pub time_limit_ms: Option<u64>,
}

/// Public, solver-free snapshot of a job.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobView {
    pub id: i64,
    pub request_id: String,
    pub status: Status,
    pub sequence: u64,
    pub progress: Progress,
    pub elapsed_ms: u64,
    pub error: Option<String>,
}

/// Everything a worker needs to resume a claimed job.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Claim {
    pub view: JobView,
    pub submission: Submission,
    pub checkpoint: Vec<u8>,
}

struct StoredJob {
    status: Status,
    sequence: u64,
    progress: Progress,
    elapsed_ms: u64,
    run_base_ms: u64,
    run_elapsed_ms: u64,
    problem_digest: String,
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

fn validate_submission(submission: &Submission) -> Result<(), String> {
    if submission.request_id.trim().is_empty() {
        return Err("request_id must not be blank".to_string());
    }
    if submission.request.career.trim().is_empty() {
        return Err("request career must not be blank".to_string());
    }
    if submission.request.revision.trim().is_empty() {
        return Err("request revision must not be blank".to_string());
    }
    if submission.request.rule.trim().is_empty() {
        return Err("request rule must not be blank".to_string());
    }
    if submission.request.roles.is_empty() {
        return Err("request must define at least one role".to_string());
    }
    if submission.prepared.problem.slots != submission.request.roles.len() {
        return Err(format!(
            "prepared problem has {} slots but the request defines {} roles",
            submission.prepared.problem.slots,
            submission.request.roles.len()
        ));
    }

    let currency = submission.currency.trim();
    if currency.is_empty() {
        return Err("currency must not be blank".to_string());
    }
    if currency.len() > 8 || !currency.chars().all(|c| c.is_ascii_alphabetic()) {
        return Err(format!(
            "currency '{currency}' must be a short alphabetic code such as GBP"
        ));
    }
    if submission.usd_per_unit_micros == 0 {
        return Err("usd_per_unit_micros must be greater than zero".to_string());
    }
    Ok(())
}

fn load_view(conn: &Connection, id: i64) -> Result<JobView, String> {
    let row = conn
        .query_row(
            "SELECT j.id, s.request_id, j.status, j.sequence, j.progress, j.elapsed_ms, j.error \
             FROM jobs j JOIN submissions s ON s.id = j.id WHERE j.id = ?1",
            params![id],
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, i64>(3)?,
                    row.get::<_, String>(4)?,
                    row.get::<_, i64>(5)?,
                    row.get::<_, Option<String>>(6)?,
                ))
            },
        )
        .optional()
        .map_err(|error| format!("cannot read job {id}: {error}"))?;

    let Some((id, request_id, status, sequence, progress, elapsed_ms, error)) = row else {
        return Err(format!("job {id} not found"));
    };

    Ok(JobView {
        id,
        request_id,
        status: Status::parse(&status)?,
        sequence: u64::try_from(sequence)
            .map_err(|_| format!("job {id} has a negative sequence"))?,
        progress: serde_json::from_str(&progress)
            .map_err(|error| format!("job {id} progress is unreadable: {error}"))?,
        elapsed_ms: u64::try_from(elapsed_ms)
            .map_err(|_| format!("job {id} has a negative elapsed time"))?,
        error,
    })
}

fn load_stored(conn: &Connection, id: i64) -> Result<StoredJob, String> {
    let row = conn
        .query_row(
            "SELECT j.status, j.sequence, j.progress, j.elapsed_ms, j.run_base_ms, \
                    j.run_elapsed_ms, s.problem_digest \
             FROM jobs j JOIN submissions s ON s.id = j.id WHERE j.id = ?1",
            params![id],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, i64>(3)?,
                    row.get::<_, i64>(4)?,
                    row.get::<_, i64>(5)?,
                    row.get::<_, String>(6)?,
                ))
            },
        )
        .optional()
        .map_err(|error| format!("cannot read job {id}: {error}"))?;

    let Some((status, sequence, progress, elapsed_ms, run_base_ms, run_elapsed_ms, digest)) = row
    else {
        return Err(format!("job {id} not found"));
    };

    Ok(StoredJob {
        status: Status::parse(&status)?,
        sequence: u64::try_from(sequence)
            .map_err(|_| format!("job {id} has a negative sequence"))?,
        progress: serde_json::from_str(&progress)
            .map_err(|error| format!("job {id} progress is unreadable: {error}"))?,
        elapsed_ms: u64::try_from(elapsed_ms)
            .map_err(|_| format!("job {id} has a negative elapsed time"))?,
        run_base_ms: u64::try_from(run_base_ms)
            .map_err(|_| format!("job {id} has a negative run base"))?,
        run_elapsed_ms: u64::try_from(run_elapsed_ms)
            .map_err(|_| format!("job {id} has a negative run elapsed time"))?,
        problem_digest: digest,
    })
}

/// Single-owner SQLite journal for durable recruitment jobs.
///
/// Open performs WAL/busy-timeout configuration and a transactional schema
/// migration. It never requeues interrupted work implicitly: call
/// [`JobStore::recover_interrupted`] explicitly once the process owns the
/// journal.
#[derive(Debug)]
pub struct JobStore {
    conn: Connection,
}

impl JobStore {
    pub fn open(path: &Path) -> Result<Self, String> {
        let conn = Connection::open(path)
            .map_err(|error| format!("cannot open job journal {}: {error}", path.display()))?;
        conn.busy_timeout(Duration::from_millis(BUSY_TIMEOUT_MS))
            .map_err(|error| format!("cannot configure the job journal busy timeout: {error}"))?;
        // WAL keeps readers available while a worker commits a checkpoint;
        // FULL synchronous makes every committed sequence durable.
        conn.pragma_update(None, "journal_mode", "WAL")
            .map_err(|error| format!("cannot enable WAL on the job journal: {error}"))?;
        conn.pragma_update(None, "synchronous", "FULL")
            .map_err(|error| format!("cannot set FULL synchronous mode: {error}"))?;
        conn.pragma_update(None, "foreign_keys", "ON")
            .map_err(|error| format!("cannot enable foreign keys: {error}"))?;

        let mut store = Self { conn };
        store.migrate()?;
        Ok(store)
    }

    /// Applies pending migrations in one transaction and refuses newer schemas.
    fn migrate(&mut self) -> Result<(), String> {
        let version: i64 = self
            .conn
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .map_err(|error| format!("cannot read the job journal schema version: {error}"))?;
        if version > SCHEMA_VERSION {
            return Err(format!(
                "job journal schema version {version} is newer than supported version {SCHEMA_VERSION}"
            ));
        }
        if version == SCHEMA_VERSION {
            return Ok(());
        }

        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| format!("cannot start the schema migration: {error}"))?;
        tx.execute_batch(SCHEMA_V1)
            .map_err(|error| format!("cannot create the job journal schema: {error}"))?;
        tx.pragma_update(None, "user_version", SCHEMA_VERSION)
            .map_err(|error| format!("cannot record the job journal schema version: {error}"))?;
        tx.commit()
            .map_err(|error| format!("cannot commit the schema migration: {error}"))
    }

    /// Stores the submission once and queues it with a freshly seeded checkpoint.
    ///
    /// Re-submitting the exact same payload returns the existing job. Reusing a
    /// request ID with any different byte is rejected as a conflict.
    pub fn submit(&mut self, submission: &Submission) -> Result<JobView, String> {
        validate_submission(submission)?;

        let payload = serde_json::to_string(submission)
            .map_err(|error| format!("cannot serialize the submission: {error}"))?;
        let digest = sha256_hex(payload.as_bytes());

        // Preparing the engine and seeding the checkpoint happens before the
        // write transaction, so no lock is held while the problem is indexed.
        let engine = Engine::new(&submission.prepared.problem)?;
        let checkpoint = engine.checkpoint()?;
        let progress_json = serde_json::to_string(&engine.progress()?)
            .map_err(|error| format!("cannot serialize initial progress: {error}"))?;
        let problem_digest = engine.digest().to_string();
        let now = now_ms();

        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| format!("cannot start the submission transaction: {error}"))?;

        let existing: Option<(i64, String)> = tx
            .query_row(
                "SELECT id, digest FROM submissions WHERE request_id = ?1",
                params![submission.request_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(|error| format!("cannot look up request id: {error}"))?;

        if let Some((id, stored_digest)) = existing {
            if stored_digest != digest {
                return Err(format!(
                    "request id '{}' already exists with a different payload",
                    submission.request_id
                ));
            }
            let view = load_view(&tx, id)?;
            tx.commit()
                .map_err(|error| format!("cannot close the submission transaction: {error}"))?;
            return Ok(view);
        }

        tx.execute(
            "INSERT INTO submissions \
             (request_id, payload, digest, problem_digest, priority, created_ms) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                submission.request_id,
                payload,
                digest,
                problem_digest,
                submission.priority,
                now
            ],
        )
        .map_err(|error| format!("cannot store the submission: {error}"))?;
        let id = tx.last_insert_rowid();

        tx.execute(
            "INSERT INTO jobs \
             (id, status, sequence, progress, checkpoint, elapsed_ms, run_base_ms, run_elapsed_ms, error, updated_ms) \
             VALUES (?1, ?2, 0, ?3, ?4, 0, 0, 0, NULL, ?5)",
            params![id, Status::Queued.as_str(), progress_json, checkpoint, now],
        )
        .map_err(|error| format!("cannot queue the job: {error}"))?;

        let view = load_view(&tx, id)?;
        tx.commit()
            .map_err(|error| format!("cannot commit the submission: {error}"))?;
        Ok(view)
    }

    pub fn get(&mut self, id: i64) -> Result<JobView, String> {
        load_view(&self.conn, id)
    }

    /// Reads the immutable submission stored once for `id`.
    ///
    /// The payload contains only the projected request and prepared solver
    /// input; raw save rows and file paths are never part of it.
    pub fn submission(&mut self, id: i64) -> Result<Submission, String> {
        let payload = self
            .conn
            .query_row(
                "SELECT payload FROM submissions WHERE id = ?1",
                params![id],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .map_err(|error| format!("cannot read submission for job {id}: {error}"))?
            .ok_or_else(|| format!("job {id} not found"))?;
        serde_json::from_str(&payload)
            .map_err(|error| format!("job {id} submission is unreadable: {error}"))
    }

    /// All jobs in submission order, without checkpoint payloads.
    pub fn list(&mut self) -> Result<Vec<JobView>, String> {
        let ids: Vec<i64> = {
            let mut stmt = self
                .conn
                .prepare("SELECT id FROM jobs ORDER BY id ASC")
                .map_err(|error| format!("cannot list jobs: {error}"))?;
            let rows = stmt
                .query_map([], |row| row.get::<_, i64>(0))
                .map_err(|error| format!("cannot list jobs: {error}"))?;
            rows.collect::<Result<Vec<_>, _>>()
                .map_err(|error| format!("cannot list jobs: {error}"))?
        };

        ids.into_iter().map(|id| load_view(&self.conn, id)).collect()
    }

    /// Claims the highest-priority queued job, breaking ties by submission order.
    ///
    /// The claim is a single `IMMEDIATE` transaction, so two connections racing
    /// for the same row produce exactly one winner.
    pub fn claim_next(&mut self) -> Result<Option<Claim>, String> {
        let now = now_ms();
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| format!("cannot start the claim transaction: {error}"))?;

        let id: Option<i64> = tx
            .query_row(
                "SELECT j.id FROM jobs j JOIN submissions s ON s.id = j.id \
                 WHERE j.status = ?1 ORDER BY s.priority DESC, j.id ASC LIMIT 1",
                params![Status::Queued.as_str()],
                |row| row.get(0),
            )
            .optional()
            .map_err(|error| format!("cannot select the next job: {error}"))?;

        let Some(id) = id else {
            tx.commit()
                .map_err(|error| format!("cannot close the claim transaction: {error}"))?;
            return Ok(None);
        };

        let updated = tx
            .execute(
                "UPDATE jobs SET status = ?2, sequence = sequence + 1, \
                        run_base_ms = elapsed_ms, run_elapsed_ms = 0, updated_ms = ?3 \
                 WHERE id = ?1 AND status = ?4",
                params![id, Status::Running.as_str(), now, Status::Queued.as_str()],
            )
            .map_err(|error| format!("cannot claim job {id}: {error}"))?;
        if updated != 1 {
            return Err(format!("job {id} could not be claimed"));
        }

        let (payload, checkpoint) = tx
            .query_row(
                "SELECT s.payload, j.checkpoint FROM jobs j JOIN submissions s ON s.id = j.id \
                 WHERE j.id = ?1",
                params![id],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, Vec<u8>>(1)?)),
            )
            .map_err(|error| format!("cannot read job {id}: {error}"))?;

        let view = load_view(&tx, id)?;
        tx.commit()
            .map_err(|error| format!("cannot commit the claim: {error}"))?;

        let submission: Submission = serde_json::from_str(&payload)
            .map_err(|error| format!("job {id} submission is unreadable: {error}"))?;
        Ok(Some(Claim {
            view,
            submission,
            checkpoint,
        }))
    }

    /// Pauses a queued or running job, keeping its latest checkpoint.
    pub fn pause(&mut self, id: i64) -> Result<JobView, String> {
        self.transition(id, Status::Paused, &[Status::Queued, Status::Running])
    }

    /// Cancels a live job. Cancellation is terminal.
    pub fn cancel(&mut self, id: i64) -> Result<JobView, String> {
        self.transition(
            id,
            Status::Cancelled,
            &[Status::Queued, Status::Running, Status::Paused],
        )
    }

    /// Requeues a paused job with a fresh per-run time allowance.
    pub fn resume(&mut self, id: i64) -> Result<JobView, String> {
        self.transition(id, Status::Queued, &[Status::Paused])
    }

    fn transition(&mut self, id: i64, target: Status, allowed: &[Status]) -> Result<JobView, String> {
        let now = now_ms();
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| format!("cannot start the status transaction: {error}"))?;

        let current = load_stored(&tx, id)?.status;
        if !allowed.contains(&current) {
            return Err(format!(
                "cannot change job {id} from {} to {}",
                current.as_str(),
                target.as_str()
            ));
        }

        let updated = tx
            .execute(
                "UPDATE jobs SET status = ?2, sequence = sequence + 1, \
                        run_base_ms = elapsed_ms, run_elapsed_ms = 0, updated_ms = ?3 \
                 WHERE id = ?1 AND status = ?4",
                params![id, target.as_str(), now, current.as_str()],
            )
            .map_err(|error| format!("cannot update job {id}: {error}"))?;
        if updated != 1 {
            return Err(format!(
                "job {id} changed from {} while it was being updated",
                current.as_str()
            ));
        }

        let view = load_view(&tx, id)?;
        tx.commit()
            .map_err(|error| format!("cannot commit the status change: {error}"))?;
        Ok(view)
    }

    /// Explicit single-owner startup recovery: requeues jobs left running.
    ///
    /// The latest saved checkpoint is preserved. Paused, cancelled, failed and
    /// terminal jobs are untouched. Returns the number of requeued jobs.
    pub fn recover_interrupted(&mut self) -> Result<usize, String> {
        let now = now_ms();
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| format!("cannot start the recovery transaction: {error}"))?;
        let requeued = tx
            .execute(
                "UPDATE jobs SET status = ?1, sequence = sequence + 1, \
                        run_base_ms = elapsed_ms, run_elapsed_ms = 0, updated_ms = ?2 \
                 WHERE status = ?3",
                params![Status::Queued.as_str(), now, Status::Running.as_str()],
            )
            .map_err(|error| format!("cannot recover interrupted jobs: {error}"))?;
        tx.commit()
            .map_err(|error| format!("cannot commit the recovery: {error}"))?;
        Ok(requeued)
    }

    /// Commits a checkpoint and progress snapshot for a running job.
    ///
    /// `elapsed_ms` is the elapsed time of the *current run*; the journal adds
    /// it to the time already spent in earlier runs. The write is a
    /// compare-and-swap on `sequence` and `running`, so a stale writer that was
    /// cancelled, paused, or reclaimed is rejected.
    pub fn save(
        &mut self,
        id: i64,
        sequence: u64,
        engine: &Engine,
        elapsed_ms: u64,
    ) -> Result<JobView, String> {
        let expected = i64::try_from(sequence)
            .map_err(|_| format!("sequence {sequence} does not fit in the journal"))?;
        let now = now_ms();

        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| format!("cannot start the save transaction: {error}"))?;

        let stored = load_stored(&tx, id)?;
        if stored.status != Status::Running {
            return Err(format!(
                "job {id} is {} and cannot be updated",
                stored.status.as_str()
            ));
        }
        if stored.sequence != sequence {
            return Err(format!(
                "stale sequence {sequence} for job {id}, current sequence is {}",
                stored.sequence
            ));
        }
        if engine.digest() != stored.problem_digest {
            return Err(format!(
                "engine problem does not match the problem submitted for job {id}"
            ));
        }

        let progress = engine.progress()?;
        if progress.nodes < stored.progress.nodes || progress.pruned < stored.progress.pruned {
            return Err(format!(
                "job {id} progress would regress from {} nodes/{} pruned to {} nodes/{} pruned",
                stored.progress.nodes,
                stored.progress.pruned,
                progress.nodes,
                progress.pruned
            ));
        }
        if elapsed_ms < stored.run_elapsed_ms {
            return Err(format!(
                "job {id} elapsed time would regress from {} ms to {elapsed_ms} ms",
                stored.run_elapsed_ms
            ));
        }
        if stored.run_base_ms.checked_add(stored.run_elapsed_ms) != Some(stored.elapsed_ms) {
            return Err(format!(
                "job {id} elapsed accounting is inconsistent: {} + {} != {}",
                stored.run_base_ms, stored.run_elapsed_ms, stored.elapsed_ms
            ));
        }

        let checkpoint = engine.checkpoint()?;
        let progress_json = serde_json::to_string(&progress)
            .map_err(|error| format!("cannot serialize job {id} progress: {error}"))?;
        let status = if progress.complete {
            if progress.best.is_some() {
                Status::Optimal
            } else {
                Status::Infeasible
            }
        } else {
            Status::Running
        };
        let cumulative = stored.run_base_ms.saturating_add(elapsed_ms);

        let updated = tx
            .execute(
                "UPDATE jobs SET status = ?2, sequence = sequence + 1, progress = ?3, \
                        checkpoint = ?4, elapsed_ms = ?5, run_elapsed_ms = ?6, updated_ms = ?7 \
                 WHERE id = ?1 AND sequence = ?8 AND status = ?9",
                params![
                    id,
                    status.as_str(),
                    progress_json,
                    checkpoint,
                    cumulative as i64,
                    elapsed_ms as i64,
                    now,
                    expected,
                    Status::Running.as_str()
                ],
            )
            .map_err(|error| format!("cannot save job {id}: {error}"))?;
        if updated != 1 {
            return Err(format!(
                "job {id} was paused, cancelled, or reclaimed before the save completed"
            ));
        }

        let view = load_view(&tx, id)?;
        tx.commit()
            .map_err(|error| format!("cannot commit job {id}: {error}"))?;
        Ok(view)
    }

    /// Atomically commits a checkpoint and pauses an unfinished running job.
    ///
    /// Used when a per-run time allowance expires. The checkpoint, progress,
    /// cumulative elapsed time and the `paused` status are written in one
    /// compare-and-swap transaction on `sequence` and `running`, so a job that
    /// was cancelled, paused elsewhere or reclaimed is never overwritten. A
    /// completed engine is rejected: finished work is committed through
    /// [`JobStore::save`] and must not be downgraded to paused.
    pub fn save_and_pause(
        &mut self,
        id: i64,
        sequence: u64,
        engine: &Engine,
        elapsed_ms: u64,
    ) -> Result<JobView, String> {
        let expected = i64::try_from(sequence)
            .map_err(|_| format!("sequence {sequence} does not fit in the journal"))?;
        let now = now_ms();

        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| format!("cannot start the pause transaction: {error}"))?;

        let stored = load_stored(&tx, id)?;
        if stored.status != Status::Running {
            return Err(format!(
                "job {id} is {} and cannot be paused",
                stored.status.as_str()
            ));
        }
        if stored.sequence != sequence {
            return Err(format!(
                "stale sequence {sequence} for job {id}, current sequence is {}",
                stored.sequence
            ));
        }
        if engine.digest() != stored.problem_digest {
            return Err(format!(
                "engine problem does not match the problem submitted for job {id}"
            ));
        }

        let progress = engine.progress()?;
        if progress.complete {
            return Err(format!(
                "job {id} is complete and cannot be paused unfinished"
            ));
        }
        if progress.nodes < stored.progress.nodes || progress.pruned < stored.progress.pruned {
            return Err(format!(
                "job {id} progress would regress from {} nodes/{} pruned to {} nodes/{} pruned",
                stored.progress.nodes,
                stored.progress.pruned,
                progress.nodes,
                progress.pruned
            ));
        }
        if elapsed_ms < stored.run_elapsed_ms {
            return Err(format!(
                "job {id} elapsed time would regress from {} ms to {elapsed_ms} ms",
                stored.run_elapsed_ms
            ));
        }
        if stored.run_base_ms.checked_add(stored.run_elapsed_ms) != Some(stored.elapsed_ms) {
            return Err(format!(
                "job {id} elapsed accounting is inconsistent: {} + {} != {}",
                stored.run_base_ms, stored.run_elapsed_ms, stored.elapsed_ms
            ));
        }

        let checkpoint = engine.checkpoint()?;
        let progress_json = serde_json::to_string(&progress)
            .map_err(|error| format!("cannot serialize job {id} progress: {error}"))?;
        let cumulative = stored.run_base_ms.saturating_add(elapsed_ms);

        let updated = tx
            .execute(
                "UPDATE jobs SET status = ?2, sequence = sequence + 1, progress = ?3, \
                        checkpoint = ?4, elapsed_ms = ?5, run_base_ms = ?6, \
                        run_elapsed_ms = 0, updated_ms = ?7 \
                 WHERE id = ?1 AND sequence = ?8 AND status = ?9",
                params![
                    id,
                    Status::Paused.as_str(),
                    progress_json,
                    checkpoint,
                    cumulative as i64,
                    cumulative as i64,
                    now,
                    expected,
                    Status::Running.as_str()
                ],
            )
            .map_err(|error| format!("cannot pause job {id}: {error}"))?;
        if updated != 1 {
            return Err(format!(
                "job {id} was paused, cancelled, or reclaimed before the pause completed"
            ));
        }

        let view = load_view(&tx, id)?;
        tx.commit()
            .map_err(|error| format!("cannot commit job {id} pause: {error}"))?;
        Ok(view)
    }

    /// Marks a running job failed with a diagnostic message. Terminal.
    pub fn fail(&mut self, id: i64, sequence: u64, message: &str) -> Result<JobView, String> {
        if message.trim().is_empty() {
            return Err("failure message must not be blank".to_string());
        }
        let expected = i64::try_from(sequence)
            .map_err(|_| format!("sequence {sequence} does not fit in the journal"))?;
        let now = now_ms();

        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| format!("cannot start the failure transaction: {error}"))?;

        let stored = load_stored(&tx, id)?;
        if stored.status != Status::Running {
            return Err(format!(
                "job {id} is {} and cannot fail",
                stored.status.as_str()
            ));
        }
        if stored.sequence != sequence {
            return Err(format!(
                "stale sequence {sequence} for job {id}, current sequence is {}",
                stored.sequence
            ));
        }

        let updated = tx
            .execute(
                "UPDATE jobs SET status = ?2, sequence = sequence + 1, error = ?3, \
                        run_base_ms = elapsed_ms, run_elapsed_ms = 0, updated_ms = ?4 \
                 WHERE id = ?1 AND sequence = ?5 AND status = ?6",
                params![
                    id,
                    Status::Failed.as_str(),
                    message,
                    now,
                    expected,
                    Status::Running.as_str()
                ],
            )
            .map_err(|error| format!("cannot fail job {id}: {error}"))?;
        if updated != 1 {
            return Err(format!(
                "job {id} was paused, cancelled, or reclaimed before the failure was recorded"
            ));
        }

        let view = load_view(&tx, id)?;
        tx.commit()
            .map_err(|error| format!("cannot commit the failure: {error}"))?;
        Ok(view)
    }
}
