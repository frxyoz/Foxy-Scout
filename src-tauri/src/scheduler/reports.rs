//! Transactional worker report processing and consistent job summaries.

use postgres::{IsolationLevel, Transaction};
use serde::{Deserialize, Serialize};

use crate::compute_rpc::{self, proto, PROTOCOL_VERSION};
use crate::optimizer::{self, Problem, Progress, Solution};

use super::search::{self, VerifiedSearchResult};
use super::{
    authenticate_session_by_id, db_error, fail_job_and_siblings_with_error, ms_to_interval_secs,
    protocol_err, recompute_running_job_status, retry_backoff_ms, validate_peer, Scheduler,
    STATUS_CANCELLED, STATUS_DONE, STATUS_FAILED, STATUS_LEASED, STATUS_QUEUED, STATUS_RUNNING,
};

const SUMMARY_OPTIMAL: &str = "optimal";
const SUMMARY_INFEASIBLE: &str = "infeasible";

/// Consistent read snapshot summarizing a durable optimization job.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobSummary {
    pub job_id: String,
    pub status: String,
    pub best: Option<Solution>,
    pub nodes: u64,
    pub pruned: u64,
    pub queued: u64,
    pub leased: u64,
    pub done: u64,
    pub upper_bound: Option<i64>,
}

struct EncodedSolution {
    solution: Solution,
    bytes: Vec<u8>,
    digest: String,
}

struct VerifiedCheckpoint {
    bytes: Vec<u8>,
    digest: String,
    progress: Progress,
    nodes_i64: i64,
    pruned_i64: i64,
    best: Option<EncodedSolution>,
}

enum PreparedReport {
    Checkpoint {
        cp: VerifiedCheckpoint,
        explicit_best: Option<EncodedSolution>,
    },
    Improve {
        explicit_best: EncodedSolution,
        cp: Option<VerifiedCheckpoint>,
    },
    Split {
        retained: VerifiedCheckpoint,
        sibling: VerifiedCheckpoint,
        explicit_best: Option<EncodedSolution>,
    },
    Complete {
        cp: VerifiedCheckpoint,
        explicit_best: Option<EncodedSolution>,
    },
    SearchComplete(VerifiedSearchResult),
    Failure {
        code: String,
        message: String,
    },
}

struct TaskSnapshot {
    job_status: String,
    task_status: String,
    task_session: Option<String>,
    generation: i64,
    attempts: i32,
    unexpired: bool,
    report_seq: i64,
    last_report_digest: Option<String>,
    last_report_session_id: Option<String>,
    checkpoint: Option<Vec<u8>>,
    checkpoint_digest: Option<String>,
    checkpoint_nodes: i64,
    checkpoint_pruned: i64,
}

pub(super) struct JobPayload {
    pub(super) input_bytes: Vec<u8>,
    pub(super) input_digest: String,
    pub(super) input_length: i64,
}

enum SeqCheck {
    ExactRetry,
    Next,
}

impl Scheduler {
    /// Applies a worker report transactionally.
    ///
    /// Performs session/peer authentication, protocol validation, exact lease
    /// ownership/generation/server-clock checks, consecutive generation-scoped
    /// `report_seq` checks with exact-last-retry idempotency, independent
    /// incumbent evaluation, checkpoint restoration and counter/bound checks,
    /// deterministic split validation, and terminal completion under strict
    /// lock order (`worker` -> `session` -> `job` -> `task`). Expensive
    /// decoding and verification run outside any database lock, and all fences
    /// are rechecked at commit time.
    pub fn report(
        &mut self,
        peer: &str,
        req: proto::ReportRequest,
    ) -> Result<proto::ReportResponse, String> {
        validate_peer(peer)?;
        compute_rpc::validate_report_request(&req, None)
            .map_err(|err| protocol_err("invalid report request", err))?;

        let wire_bytes = compute_rpc::encode_wire_message(&req)
            .map_err(|err| protocol_err("encode report request", err))?;
        let report_digest = compute_rpc::sha256_hex(&wire_bytes);

        let lease = req.lease.as_ref().expect("validated");
        let counters = req.counters.as_ref().expect("validated");
        let kind = compute_rpc::validate_report_kind(req.kind)
            .map_err(|err| protocol_err("invalid report kind", err))?;

        let generation = i64::try_from(lease.generation)
            .map_err(|_| "lease generation overflows i64".to_string())?;
        let report_seq_i64 = i64::try_from(req.report_seq)
            .map_err(|_| "report_seq overflows i64".to_string())?;
        let req_nodes_i64 = i64::try_from(counters.nodes)
            .map_err(|_| "counters.nodes overflows i64".to_string())?;
        let req_pruned_i64 = i64::try_from(counters.pruned)
            .map_err(|_| "counters.pruned overflows i64".to_string())?;
        let opt_op = proto::Operation::Optimization as i32;
        let search_op = proto::Operation::Search as i32;

        // Step 1: short read transaction to authenticate, check retry/fences,
        // and fetch immutable problem/search input + last acknowledged checkpoint.
        let (job_op, job_revision, job_score_version, snap, payload_opt) = {
            let mut tx = self
                .client
                .transaction()
                .map_err(|failure| db_error("begin report pre-read transaction", failure))?;

            let _worker_id = authenticate_session_by_id(&mut tx, peer, &lease.session_id)?;
            let job_row = tx
                .query_opt(
                    "SELECT status, operation, score_version, revision,
                            input_bytes, input_digest, input_length
                     FROM foxy_scout.scheduler_job
                     WHERE job_id = $1",
                    &[&lease.job_id],
                )
                .map_err(|failure| db_error("load report job", failure))?;
            let Some(job_row) = job_row else {
                return Err(format!("job {} not found", lease.job_id));
            };
            let job_status: String = job_row.get(0);
            let job_op: i32 = job_row.get(1);
            let job_score_version: i32 = job_row.get(2);
            let job_revision: String = job_row.get(3);
            validate_report_shape_for_operation(job_op, opt_op, search_op, kind, &req, &lease.job_id)?;
            let sess_score_version: i32 = tx
                .query_one(
                    "SELECT score_version FROM foxy_scout.scheduler_session WHERE session_id = $1",
                    &[&lease.session_id],
                )
                .map_err(|failure| db_error("read session score_version", failure))?
                .get(0);
            if job_score_version != sess_score_version {
                return Err("report rejected: session score_version mismatch".to_string());
            }

            let task_row = tx
                .query_opt(
                    "SELECT status, session_id, generation, attempts,
                            (lease_expires_at IS NOT NULL AND lease_expires_at > clock_timestamp()) AS unexpired,
                            report_seq, last_report_digest, last_report_session_id,
                            checkpoint, checkpoint_digest, checkpoint_nodes, checkpoint_pruned
                     FROM foxy_scout.scheduler_task
                     WHERE task_id = $1 AND job_id = $2",
                    &[&lease.task_id, &lease.job_id],
                )
                .map_err(|failure| db_error("load report task", failure))?;
            let Some(task_row) = task_row else {
                return Err(format!(
                    "task {} not found for job {}",
                    lease.task_id, lease.job_id
                ));
            };
            let snap = TaskSnapshot {
                job_status,
                task_status: task_row.get(0),
                task_session: task_row.get(1),
                generation: task_row.get(2),
                attempts: task_row.get(3),
                unexpired: task_row.get(4),
                report_seq: task_row.get(5),
                last_report_digest: task_row.get(6),
                last_report_session_id: task_row.get(7),
                checkpoint: task_row.get(8),
                checkpoint_digest: task_row.get(9),
                checkpoint_nodes: task_row.get(10),
                checkpoint_pruned: task_row.get(11),
            };

            let seq_check = check_report_fences(
                &snap,
                lease,
                generation,
                req.report_seq,
                &report_digest,
                kind,
            )?;

            if matches!(seq_check, SeqCheck::ExactRetry) {
                tx.commit()
                    .map_err(|failure| db_error("commit report retry ack", failure))?;
                return build_report_ack(lease.clone(), req.report_seq);
            }

            let payload_opt = if matches!(kind, proto::ReportKind::Failure) {
                None
            } else {
                Some(JobPayload {
                    input_bytes: job_row.get(4),
                    input_digest: job_row.get(5),
                    input_length: job_row.get(6),
                })
            };

            tx.commit()
                .map_err(|failure| db_error("commit report pre-read transaction", failure))?;
            (job_op, job_revision, job_score_version, snap, payload_opt)
        };

        // Step 2: decode and verify problem/search input, incumbent, checkpoints,
        // split, or search result completely outside any database lock.
        let prepared = if job_op == search_op {
            if kind == proto::ReportKind::Failure {
                let err = req.error.as_ref().expect("validated");
                PreparedReport::Failure {
                    code: err.code.clone(),
                    message: err.message.clone(),
                }
            } else {
                let payload = payload_opt.as_ref().expect("search complete loads input");
                let result_bytes = req.search_result.as_deref().expect("validated");
                PreparedReport::SearchComplete(search::verify_search_complete(
                    payload,
                    &job_revision,
                    job_score_version,
                    result_bytes,
                    counters,
                )?)
            }
        } else {
            prepare_report(kind, &req, counters, &snap, payload_opt.as_ref())?
        };

        // Step 3: short commit transaction acquiring locks in strict order
        // (worker -> session -> job -> task) and rechecking all fences.
        let max_attempts = self.max_attempts;
        let mut tx = self
            .client
            .transaction()
            .map_err(|failure| db_error("begin report commit transaction", failure))?;

        // Lock order levels 1 -> 2.
        let _worker_id = authenticate_session_by_id(&mut tx, peer, &lease.session_id)?;
        let sess_score_version: i32 = tx
            .query_one(
                "SELECT score_version FROM foxy_scout.scheduler_session WHERE session_id = $1",
                &[&lease.session_id],
            )
            .map_err(|failure| db_error("read session score_version at commit", failure))?
            .get(0);

        // Lock order level 3: job.
        let Some(job_row) = tx
            .query_opt(
                "SELECT status, operation, score_version, revision, incumbent, incumbent_digest, incumbent_score
                 FROM foxy_scout.scheduler_job
                 WHERE job_id = $1
                 FOR UPDATE",
                &[&lease.job_id],
            )
            .map_err(|failure| db_error("lock report job at commit", failure))?
        else {
            return Err(format!("job {} not found", lease.job_id));
        };
        let job_status: String = job_row.get(0);
        let commit_job_op: i32 = job_row.get(1);
        let commit_job_score_version: i32 = job_row.get(2);
        let commit_job_revision: String = job_row.get(3);
        let existing_inc_bytes: Option<Vec<u8>> = job_row.get(4);
        let existing_inc_digest: Option<String> = job_row.get(5);
        let existing_inc_score: Option<i64> = job_row.get(6);
        if commit_job_op != job_op
            || commit_job_score_version != job_score_version
            || commit_job_revision != job_revision
        {
            return Err(format!(
                "report rejected: job {} metadata changed before commit",
                lease.job_id
            ));
        }
        validate_report_shape_for_operation(commit_job_op, opt_op, search_op, kind, &req, &lease.job_id)?;
        if commit_job_score_version != sess_score_version {
            return Err("report rejected: session score_version mismatch".to_string());
        }

        // Lock order level 4: task.
        let Some(task_row) = tx
            .query_opt(
                "SELECT status, session_id, generation, attempts,
                        report_seq, last_report_digest, last_report_session_id,
                        checkpoint, checkpoint_digest, checkpoint_nodes, checkpoint_pruned
                 FROM foxy_scout.scheduler_task
                 WHERE task_id = $1 AND job_id = $2
                 FOR UPDATE",
                &[&lease.task_id, &lease.job_id],
            )
            .map_err(|failure| db_error("lock report task at commit", failure))?
        else {
            return Err(format!(
                "task {} not found for job {}",
                lease.task_id, lease.job_id
            ));
        };
        // Recheck lease expiry strictly AFTER acquiring job and task locks so a
        // wait cannot use a pre-lock or transaction-start timestamp.
        let unexpired: bool = tx
            .query_one(
                "SELECT (lease_expires_at IS NOT NULL AND lease_expires_at > clock_timestamp())
                 FROM foxy_scout.scheduler_task
                 WHERE task_id = $1 AND job_id = $2",
                &[&lease.task_id, &lease.job_id],
            )
            .map_err(|failure| db_error("recheck report lease expiry after lock", failure))?
            .get(0);
        let current = TaskSnapshot {
            job_status,
            task_status: task_row.get(0),
            task_session: task_row.get(1),
            generation: task_row.get(2),
            attempts: task_row.get(3),
            unexpired,
            report_seq: task_row.get(4),
            last_report_digest: task_row.get(5),
            last_report_session_id: task_row.get(6),
            checkpoint: task_row.get(7),
            checkpoint_digest: task_row.get(8),
            checkpoint_nodes: task_row.get(9),
            checkpoint_pruned: task_row.get(10),
        };

        let seq_check = check_report_fences(
            &current,
            lease,
            generation,
            req.report_seq,
            &report_digest,
            kind,
        )?;
        if matches!(seq_check, SeqCheck::ExactRetry) {
            tx.commit()
                .map_err(|failure| db_error("commit concurrent report retry ack", failure))?;
            return build_report_ack(lease.clone(), req.report_seq);
        }

        // Recheck durable counter monotonicity against the locked row.
        match &prepared {
            PreparedReport::Checkpoint { cp, .. }
            | PreparedReport::Split { retained: cp, .. }
            | PreparedReport::Complete { cp, .. } => {
                if cp.nodes_i64 < current.checkpoint_nodes
                    || cp.pruned_i64 < current.checkpoint_pruned
                {
                    return Err(
                        "report rejected: checkpoint counters regress below last durable checkpoint"
                            .to_string(),
                    );
                }
            }
            PreparedReport::Improve { cp, .. } => {
                if let Some(cp) = cp {
                    if cp.nodes_i64 < current.checkpoint_nodes
                        || cp.pruned_i64 < current.checkpoint_pruned
                    {
                        return Err(
                            "report rejected: checkpoint counters regress below last durable checkpoint"
                                .to_string(),
                        );
                    }
                } else if req_nodes_i64 < current.checkpoint_nodes
                    || req_pruned_i64 < current.checkpoint_pruned
                {
                    return Err(
                        "report rejected: counters regress below last durable checkpoint"
                            .to_string(),
                    );
                }
            }
            PreparedReport::SearchComplete(_) | PreparedReport::Failure { .. } => {}
        }

        match prepared {
            PreparedReport::Checkpoint { cp, explicit_best } => {
                let updated = tx
                    .execute(
                        "UPDATE foxy_scout.scheduler_task
                         SET checkpoint = $2,
                             checkpoint_digest = $3,
                             checkpoint_nodes = $4,
                             checkpoint_pruned = $5,
                             checkpoint_count = checkpoint_count + 1,
                             nodes = GREATEST(nodes, $4),
                             pruned = GREATEST(pruned, $5),
                             upper_bound = $6,
                             report_seq = $7,
                             last_report_digest = $8,
                             last_report_session_id = $9,
                             updated_at = clock_timestamp()
                         WHERE task_id = $1
                           AND status = $10
                           AND session_id = $9
                           AND generation = $11
                           AND lease_expires_at IS NOT NULL
                           AND lease_expires_at > clock_timestamp()",
                        &[
                            &lease.task_id,
                            &cp.bytes,
                            &cp.digest,
                            &cp.nodes_i64,
                            &cp.pruned_i64,
                            &cp.progress.upper_bound,
                            &report_seq_i64,
                            &report_digest,
                            &lease.session_id,
                            &STATUS_LEASED,
                            &generation,
                        ],
                    )
                    .map_err(|failure| db_error("persist checkpoint report", failure))?;
                if updated != 1 {
                    return Err("report rejected: lease expired before checkpoint update".to_string());
                }

                let best = pick_best([explicit_best, cp.best]);
                if let Some(candidate) = best {
                    reconcile_job_incumbent(
                        &mut tx,
                        &lease.job_id,
                        &candidate,
                        existing_inc_bytes.as_deref(),
                        existing_inc_digest.as_deref(),
                        existing_inc_score,
                    )?;
                }
            }
            PreparedReport::Improve { explicit_best, cp } => {
                let cp_best = if let Some(cp) = cp {
                    let updated = tx
                        .execute(
                            "UPDATE foxy_scout.scheduler_task
                             SET checkpoint = $2,
                                 checkpoint_digest = $3,
                                 checkpoint_nodes = $4,
                                 checkpoint_pruned = $5,
                                 checkpoint_count = checkpoint_count + 1,
                                 nodes = GREATEST(nodes, $4),
                                 pruned = GREATEST(pruned, $5),
                                 upper_bound = $6,
                                 report_seq = $7,
                                 last_report_digest = $8,
                                 last_report_session_id = $9,
                                 updated_at = clock_timestamp()
                             WHERE task_id = $1
                               AND status = $10
                               AND session_id = $9
                               AND generation = $11
                               AND lease_expires_at IS NOT NULL
                               AND lease_expires_at > clock_timestamp()",
                            &[
                                &lease.task_id,
                                &cp.bytes,
                                &cp.digest,
                                &cp.nodes_i64,
                                &cp.pruned_i64,
                                &cp.progress.upper_bound,
                                &report_seq_i64,
                                &report_digest,
                                &lease.session_id,
                                &STATUS_LEASED,
                                &generation,
                            ],
                        )
                        .map_err(|failure| db_error("persist improve checkpoint", failure))?;
                    if updated != 1 {
                        return Err("report rejected: lease expired before improve update".to_string());
                    }
                    cp.best
                } else {
                    let updated = tx
                        .execute(
                            "UPDATE foxy_scout.scheduler_task
                             SET report_seq = $2,
                                 last_report_digest = $3,
                                 last_report_session_id = $4,
                                 updated_at = clock_timestamp()
                             WHERE task_id = $1
                               AND status = $5
                               AND session_id = $4
                               AND generation = $6
                               AND lease_expires_at IS NOT NULL
                               AND lease_expires_at > clock_timestamp()",
                            &[
                                &lease.task_id,
                                &report_seq_i64,
                                &report_digest,
                                &lease.session_id,
                                &STATUS_LEASED,
                                &generation,
                            ],
                        )
                        .map_err(|failure| db_error("persist improve report seq", failure))?;
                    if updated != 1 {
                        return Err("report rejected: lease expired before improve update".to_string());
                    }
                    None
                };

                let best = pick_best([Some(explicit_best), cp_best])
                    .expect("improve report carries explicit_best");
                reconcile_job_incumbent(
                    &mut tx,
                    &lease.job_id,
                    &best,
                    existing_inc_bytes.as_deref(),
                    existing_inc_digest.as_deref(),
                    existing_inc_score,
                )?;
            }
            PreparedReport::Split {
                retained,
                sibling,
                explicit_best,
            } => {
                // Ensure the acknowledged checkpoint we validated against has
                // not changed between pre-read and commit.
                if current.checkpoint_digest != snap.checkpoint_digest
                    || current.checkpoint != snap.checkpoint
                {
                    return Err(
                        "split rejected: base checkpoint changed before commit".to_string(),
                    );
                }

                let updated = tx
                    .execute(
                        "UPDATE foxy_scout.scheduler_task
                         SET checkpoint = $2,
                             checkpoint_digest = $3,
                             checkpoint_nodes = $4,
                             checkpoint_pruned = $5,
                             checkpoint_count = checkpoint_count + 1,
                             nodes = GREATEST(nodes, $4),
                             pruned = GREATEST(pruned, $5),
                             upper_bound = $6,
                             report_seq = $7,
                             last_report_digest = $8,
                             last_report_session_id = $9,
                             split_requested = false,
                             split_requested_at = NULL,
                             updated_at = clock_timestamp()
                         WHERE task_id = $1
                           AND status = $10
                           AND session_id = $9
                           AND generation = $11
                           AND lease_expires_at IS NOT NULL
                           AND lease_expires_at > clock_timestamp()",
                        &[
                            &lease.task_id,
                            &retained.bytes,
                            &retained.digest,
                            &retained.nodes_i64,
                            &retained.pruned_i64,
                            &retained.progress.upper_bound,
                            &report_seq_i64,
                            &report_digest,
                            &lease.session_id,
                            &STATUS_LEASED,
                            &generation,
                        ],
                    )
                    .map_err(|failure| db_error("update retained split task", failure))?;
                if updated != 1 {
                    return Err("split rejected: lease expired before split update".to_string());
                }

                let sibling_id: String = tx
                    .query_one(
                        "SELECT 't-' || replace(gen_random_uuid()::text, '-', '')",
                        &[],
                    )
                    .map_err(|failure| db_error("generate split sibling task id", failure))?
                    .get(0);
                tx.execute(
                    "INSERT INTO foxy_scout.scheduler_task (
                         task_id, job_id, status, generation,
                         session_id, lease_expires_at, available_at,
                         checkpoint, checkpoint_digest,
                         nodes, pruned, checkpoint_nodes, checkpoint_pruned,
                         upper_bound, attempts, report_seq,
                         last_report_digest, last_report_session_id,
                         split_requested, split_request_count, split_requested_at
                     )
                     VALUES (
                         $1, $2, $3, 0,
                         NULL, NULL, clock_timestamp(),
                         $4, $5,
                         0, 0, 0, 0,
                         $6, 0, 0,
                         NULL, NULL,
                         false, 0, NULL
                     )",
                    &[
                        &sibling_id,
                        &lease.job_id,
                        &STATUS_QUEUED,
                        &sibling.bytes,
                        &sibling.digest,
                        &sibling.progress.upper_bound,
                    ],
                )
                .map_err(|failure| db_error("insert split sibling task", failure))?;

                let best = pick_best([explicit_best, retained.best, sibling.best]);
                if let Some(candidate) = best {
                    reconcile_job_incumbent(
                        &mut tx,
                        &lease.job_id,
                        &candidate,
                        existing_inc_bytes.as_deref(),
                        existing_inc_digest.as_deref(),
                        existing_inc_score,
                    )?;
                }
            }
            PreparedReport::Complete { cp, explicit_best } => {
                let best = pick_best([explicit_best, cp.best]);
                if let Some(candidate) = best {
                    reconcile_job_incumbent(
                        &mut tx,
                        &lease.job_id,
                        &candidate,
                        existing_inc_bytes.as_deref(),
                        existing_inc_digest.as_deref(),
                        existing_inc_score,
                    )?;
                }

                let updated = tx
                    .execute(
                        "UPDATE foxy_scout.scheduler_task
                         SET status = $2,
                             session_id = NULL,
                             lease_expires_at = NULL,
                             checkpoint = $3,
                             checkpoint_digest = $4,
                             checkpoint_nodes = $5,
                             checkpoint_pruned = $6,
                             checkpoint_count = checkpoint_count + 1,
                             nodes = GREATEST(nodes, $5),
                             pruned = GREATEST(pruned, $6),
                             upper_bound = $7,
                             report_seq = $8,
                             last_report_digest = $9,
                             last_report_session_id = $10,
                             split_requested = false,
                             split_requested_at = NULL,
                             updated_at = clock_timestamp()
                         WHERE task_id = $1
                           AND status = $11
                           AND session_id = $10
                           AND generation = $12
                           AND lease_expires_at IS NOT NULL
                           AND lease_expires_at > clock_timestamp()",
                        &[
                            &lease.task_id,
                            &STATUS_DONE,
                            &cp.bytes,
                            &cp.digest,
                            &cp.nodes_i64,
                            &cp.pruned_i64,
                            &cp.progress.upper_bound,
                            &report_seq_i64,
                            &report_digest,
                            &lease.session_id,
                            &STATUS_LEASED,
                            &generation,
                        ],
                    )
                    .map_err(|failure| db_error("complete task", failure))?;
                if updated != 1 {
                    return Err("complete rejected: lease expired before completion update".to_string());
                }

                // Terminal done only under job lock when zero unfinished or failed tasks remain.
                let counts = tx
                    .query_one(
                        "SELECT count(*) FILTER (WHERE status IN ($2, $3)),
                                count(*) FILTER (WHERE status = $4)
                         FROM foxy_scout.scheduler_task
                         WHERE job_id = $1",
                        &[&lease.job_id, &STATUS_QUEUED, &STATUS_LEASED, &STATUS_FAILED],
                    )
                    .map_err(|failure| db_error("count remaining job tasks", failure))?;
                let open_count: i64 = counts.get(0);
                let failed_count: i64 = counts.get(1);
                if open_count == 0 && failed_count == 0 {
                    tx.execute(
                        "UPDATE foxy_scout.scheduler_job
                         SET status = $2, updated_at = clock_timestamp()
                         WHERE job_id = $1 AND status = $3",
                        &[&lease.job_id, &STATUS_DONE, &STATUS_RUNNING],
                    )
                    .map_err(|failure| db_error("mark job done", failure))?;
                }
            }
            PreparedReport::SearchComplete(verified) => {
                let updated_task = tx
                    .execute(
                        "UPDATE foxy_scout.scheduler_task
                         SET status = $2,
                             session_id = NULL,
                             lease_expires_at = NULL,
                             nodes = GREATEST(nodes, $3),
                             report_seq = $4,
                             last_report_digest = $5,
                             last_report_session_id = $6,
                             split_requested = false,
                             split_requested_at = NULL,
                             updated_at = clock_timestamp()
                         WHERE task_id = $1
                           AND status = $7
                           AND session_id = $6
                           AND generation = $8
                           AND lease_expires_at IS NOT NULL
                           AND lease_expires_at > clock_timestamp()",
                        &[
                            &lease.task_id,
                            &STATUS_DONE,
                            &verified.nodes_i64,
                            &report_seq_i64,
                            &report_digest,
                            &lease.session_id,
                            &STATUS_LEASED,
                            &generation,
                        ],
                    )
                    .map_err(|failure| db_error("complete search task", failure))?;
                if updated_task != 1 {
                    return Err(
                        "search complete rejected: lease expired before completion update"
                            .to_string(),
                    );
                }

                let updated_job = tx
                    .execute(
                        "UPDATE foxy_scout.scheduler_job
                         SET status = $2,
                             search_result = $3,
                             search_result_digest = $4,
                             updated_at = clock_timestamp()
                         WHERE job_id = $1
                           AND status = $5
                           AND operation = $6
                           AND search_result IS NULL
                           AND search_result_digest IS NULL",
                        &[
                            &lease.job_id,
                            &STATUS_DONE,
                            &verified.bytes,
                            &verified.digest,
                            &STATUS_RUNNING,
                            &search_op,
                        ],
                    )
                    .map_err(|failure| db_error("store search result and complete job", failure))?;
                if updated_job != 1 {
                    return Err(
                        "search complete rejected: job is not running or already has a stored result"
                            .to_string(),
                    );
                }
            }
            PreparedReport::Failure { code, message } => {
                if current.attempts >= max_attempts as i32 {
                    let updated = tx
                        .execute(
                            "UPDATE foxy_scout.scheduler_task
                             SET status = $2,
                                 session_id = NULL,
                                 lease_expires_at = NULL,
                                 report_seq = $3,
                                 last_report_digest = $4,
                                 last_report_session_id = $5,
                                 split_requested = false,
                                 split_requested_at = NULL,
                                 updated_at = clock_timestamp()
                             WHERE task_id = $1
                               AND status = $6
                               AND session_id = $5
                               AND generation = $7
                               AND lease_expires_at IS NOT NULL
                               AND lease_expires_at > clock_timestamp()",
                            &[
                                &lease.task_id,
                                &STATUS_FAILED,
                                &report_seq_i64,
                                &report_digest,
                                &lease.session_id,
                                &STATUS_LEASED,
                                &generation,
                            ],
                        )
                        .map_err(|failure| db_error("fail task after failure report", failure))?;
                    if updated != 1 {
                        return Err("failure rejected: lease expired before failure update".to_string());
                    }
                    fail_job_and_siblings_with_error(&mut tx, &lease.job_id, &code, &message)?;
                } else {
                    let backoff_secs =
                        ms_to_interval_secs(retry_backoff_ms(current.attempts.max(1) as u32));
                    let updated = tx
                        .execute(
                            "UPDATE foxy_scout.scheduler_task
                             SET status = $2,
                                 session_id = NULL,
                                 lease_expires_at = NULL,
                                 available_at = clock_timestamp() + ($3::double precision * interval '1 second'),
                                 report_seq = $4,
                                 last_report_digest = $5,
                                 last_report_session_id = $6,
                                 split_requested = false,
                                 split_requested_at = NULL,
                                 updated_at = clock_timestamp()
                             WHERE task_id = $1
                               AND status = $7
                               AND session_id = $6
                               AND generation = $8
                               AND lease_expires_at IS NOT NULL
                               AND lease_expires_at > clock_timestamp()",
                            &[
                                &lease.task_id,
                                &STATUS_QUEUED,
                                &backoff_secs,
                                &report_seq_i64,
                                &report_digest,
                                &lease.session_id,
                                &STATUS_LEASED,
                                &generation,
                            ],
                        )
                        .map_err(|failure| db_error("requeue failed task with backoff", failure))?;
                    if updated != 1 {
                        return Err("failure rejected: lease expired before requeue update".to_string());
                    }
                    recompute_running_job_status(&mut tx, &lease.job_id)?;
                }
            }
        }

        tx.commit()
            .map_err(|failure| db_error("commit report transaction", failure))?;

        build_report_ack(lease.clone(), req.report_seq)
    }

    /// Reads a consistent snapshot summarizing a job's status, best verified
    /// incumbent, durable checkpoint counts, task state counts, and
    /// conservative upper bound across all open tasks (including delayed
    /// retries). Returns `upper_bound: None` whenever the true bound is unknown.
    pub fn summary(&mut self, job_id: &str) -> Result<JobSummary, String> {
        compute_rpc::validate_identifier("job_id", job_id)
            .map_err(|err| protocol_err("invalid job_id", err))?;

        let mut tx = self
            .client
            .build_transaction()
            .isolation_level(IsolationLevel::RepeatableRead)
            .read_only(true)
            .start()
            .map_err(|failure| db_error("begin summary transaction", failure))?;

        let Some(job_row) = tx
            .query_opt(
                "SELECT operation, status, incumbent, incumbent_digest
                 FROM foxy_scout.scheduler_job
                 WHERE job_id = $1",
                &[&job_id],
            )
            .map_err(|failure| db_error("load job summary", failure))?
        else {
            return Err(format!("job {job_id} not found"));
        };
        let job_op: i32 = job_row.get(0);
        if job_op != proto::Operation::Optimization as i32 {
            return Err(format!(
                "summary rejected: job {job_id} has operation {job_op}, expected optimization"
            ));
        }
        let raw_status: String = job_row.get(1);
        let inc_bytes: Option<Vec<u8>> = job_row.get(2);
        let inc_digest: Option<String> = job_row.get(3);

        let best = match (inc_bytes.as_deref(), inc_digest.as_deref()) {
            (Some(bytes), Some(digest)) => Some(
                compute_rpc::decode_solution(bytes, digest)
                    .map_err(|err| protocol_err("decode job summary incumbent", err))?,
            ),
            (None, None) => None,
            _ => return Err("stored job incumbent metadata is inconsistent".to_string()),
        };

        let agg = tx
            .query_one(
                "SELECT COALESCE(sum(checkpoint_nodes), 0)::text,
                        COALESCE(sum(checkpoint_pruned), 0)::text,
                        count(*) FILTER (WHERE status = $2),
                        count(*) FILTER (WHERE status = $3),
                        count(*) FILTER (WHERE status = $4),
                        count(*) FILTER (WHERE status IN ($2, $3)),
                        count(*) FILTER (WHERE status IN ($2, $3) AND upper_bound IS NULL),
                        max(upper_bound) FILTER (WHERE status IN ($2, $3))
                 FROM foxy_scout.scheduler_task
                 WHERE job_id = $1",
                &[&job_id, &STATUS_QUEUED, &STATUS_LEASED, &STATUS_DONE],
            )
            .map_err(|failure| db_error("aggregate job task summary", failure))?;

        tx.commit()
            .map_err(|failure| db_error("commit summary transaction", failure))?;

        let nodes_str: String = agg.get(0);
        let pruned_str: String = agg.get(1);
        let nodes = nodes_str
            .parse::<u64>()
            .map_err(|_| format!("invalid summed checkpoint_nodes: {nodes_str}"))?;
        let pruned = pruned_str
            .parse::<u64>()
            .map_err(|_| format!("invalid summed checkpoint_pruned: {pruned_str}"))?;
        let queued: i64 = agg.get(2);
        let leased: i64 = agg.get(3);
        let done: i64 = agg.get(4);
        let open_count: i64 = agg.get(5);
        let open_unknown_ub: i64 = agg.get(6);
        let open_max_ub: Option<i64> = agg.get(7);

        let status = match raw_status.as_str() {
            STATUS_QUEUED => STATUS_QUEUED,
            STATUS_RUNNING => STATUS_RUNNING,
            STATUS_DONE => {
                if best.is_some() {
                    SUMMARY_OPTIMAL
                } else {
                    SUMMARY_INFEASIBLE
                }
            }
            STATUS_CANCELLED => STATUS_CANCELLED,
            STATUS_FAILED => STATUS_FAILED,
            other => return Err(format!("unknown job status: {other}")),
        };

        let upper_bound = match status {
            SUMMARY_OPTIMAL => best.as_ref().map(|s| s.score),
            SUMMARY_INFEASIBLE | STATUS_CANCELLED | STATUS_FAILED => None,
            STATUS_QUEUED | STATUS_RUNNING => {
                if open_count == 0 || open_unknown_ub > 0 {
                    None
                } else {
                    match (open_max_ub, best.as_ref().map(|s| s.score)) {
                        (Some(open_ub), Some(best_score)) => Some(open_ub.max(best_score)),
                        (Some(open_ub), None) => Some(open_ub),
                        (None, _) => None,
                    }
                }
            }
            _ => None,
        };

        Ok(JobSummary {
            job_id: job_id.to_string(),
            status: status.to_string(),
            best,
            nodes,
            pruned,
            queued: queued.max(0) as u64,
            leased: leased.max(0) as u64,
            done: done.max(0) as u64,
            upper_bound,
        })
    }
}

fn validate_report_shape_for_operation(
    job_op: i32,
    opt_op: i32,
    search_op: i32,
    kind: proto::ReportKind,
    req: &proto::ReportRequest,
    job_id: &str,
) -> Result<(), String> {
    if job_op == opt_op {
        if req.search_result.is_some() {
            return Err("search_result reports are not supported for optimization tasks".to_string());
        }
        return Ok(());
    }
    if job_op == search_op {
        match kind {
            proto::ReportKind::Failure => {
                if req.search_result.is_some()
                    || req.checkpoint.is_some()
                    || req.incumbent.is_some()
                    || req.sibling_frontier.is_some()
                    || req.upper_bound.is_some()
                {
                    return Err(
                        "search failure report must not carry optimization or search_result fields"
                            .to_string(),
                    );
                }
                Ok(())
            }
            proto::ReportKind::Complete => {
                if req.search_result.is_none() {
                    return Err("search complete report requires search_result".to_string());
                }
                if req.checkpoint.is_some()
                    || req.incumbent.is_some()
                    || req.sibling_frontier.is_some()
                    || req.upper_bound.is_some()
                    || req.error.is_some()
                {
                    return Err(
                        "search complete report must not carry optimization or error fields"
                            .to_string(),
                    );
                }
                Ok(())
            }
            _ => Err(format!(
                "report rejected: search job {job_id} only accepts Complete or Failure reports"
            )),
        }
    } else {
        Err(format!(
            "report rejected: job {job_id} has unsupported operation {job_op}"
        ))
    }
}

fn check_report_fences(
    snap: &TaskSnapshot,
    lease: &proto::Lease,
    generation: i64,
    req_seq: u64,
    report_digest: &str,
    kind: proto::ReportKind,
) -> Result<SeqCheck, String> {
    if snap.job_status == STATUS_CANCELLED {
        return Err("report rejected: job has been cancelled".to_string());
    }
    if snap.generation != generation {
        return Err(format!(
            "report rejected: stale generation {generation}; current is {}",
            snap.generation
        ));
    }

    let prev_seq = u64::try_from(snap.report_seq)
        .map_err(|_| "stored report_seq is negative".to_string())?;

    // Exact last retry check (same sequence, digest, and owning session).
    if prev_seq > 0 && req_seq == prev_seq {
        let same_digest = snap.last_report_digest.as_deref() == Some(report_digest);
        let same_session =
            snap.last_report_session_id.as_deref() == Some(lease.session_id.as_str());
        if !same_digest || !same_session {
            return Err(format!(
                "report rejected: changed replay at report_seq {req_seq}"
            ));
        }
        let valid_retry_state = match snap.task_status.as_str() {
            STATUS_LEASED => {
                snap.job_status == STATUS_RUNNING
                    && snap.task_session.as_deref() == Some(lease.session_id.as_str())
                    && snap.unexpired
            }
            STATUS_DONE => {
                kind == proto::ReportKind::Complete
                    && (snap.job_status == STATUS_RUNNING || snap.job_status == STATUS_DONE)
            }
            STATUS_QUEUED => {
                kind == proto::ReportKind::Failure
                    && (snap.job_status == STATUS_QUEUED || snap.job_status == STATUS_RUNNING)
            }
            STATUS_FAILED => {
                kind == proto::ReportKind::Failure && snap.job_status == STATUS_FAILED
            }
            _ => false,
        };
        if !valid_retry_state {
            return Err(
                "report rejected: retry lease is expired, fenced, or no longer valid".to_string(),
            );
        }
        return Ok(SeqCheck::ExactRetry);
    }

    if snap.job_status != STATUS_RUNNING {
        return Err(format!(
            "report rejected: job is not running (status {})",
            snap.job_status
        ));
    }
    if snap.task_status != STATUS_LEASED
        || snap.task_session.as_deref() != Some(lease.session_id.as_str())
        || !snap.unexpired
    {
        return Err("report rejected: lease is missing, stale, or expired".to_string());
    }
    if req_seq <= prev_seq {
        return Err(format!(
            "report rejected: stale report_seq {req_seq}; last accepted was {prev_seq}"
        ));
    }
    let expected_next = prev_seq
        .checked_add(1)
        .ok_or_else(|| "report sequence space exhausted".to_string())?;
    if req_seq != expected_next {
        return Err(format!(
            "report rejected: report_seq gap (got {req_seq}, expected {expected_next})"
        ));
    }
    Ok(SeqCheck::Next)
}

fn prepare_report(
    kind: proto::ReportKind,
    req: &proto::ReportRequest,
    counters: &proto::Counters,
    snap: &TaskSnapshot,
    payload_opt: Option<&JobPayload>,
) -> Result<PreparedReport, String> {
    if kind == proto::ReportKind::Failure {
        let err = req.error.as_ref().expect("validated");
        return Ok(PreparedReport::Failure {
            code: err.code.clone(),
            message: err.message.clone(),
        });
    }

    let payload = payload_opt.expect("non-failure loads problem payload");
    let actual_len = i64::try_from(payload.input_bytes.len())
        .map_err(|_| "stored input length overflows i64".to_string())?;
    if payload.input_length <= 0 || payload.input_length != actual_len {
        return Err("stored job input length metadata is inconsistent".to_string());
    }
    let problem = compute_rpc::decode_problem(&payload.input_bytes, &payload.input_digest)
        .map_err(|err| protocol_err("decode job problem", err))?;

    let explicit_best = match req.incumbent.as_deref() {
        Some(bytes) => Some(decode_and_validate_incumbent(&problem, bytes)?),
        None => None,
    };

    match kind {
        proto::ReportKind::Unspecified => unreachable!("validated"),
        proto::ReportKind::Failure => unreachable!("handled above"),
        proto::ReportKind::Checkpoint => {
            let cp_bytes = req.checkpoint.as_deref().expect("validated");
            let cp = verify_checkpoint(&problem, cp_bytes, counters, req.upper_bound)?;
            if cp.nodes_i64 < snap.checkpoint_nodes || cp.pruned_i64 < snap.checkpoint_pruned {
                return Err(
                    "report rejected: checkpoint counters regress below last durable checkpoint"
                        .to_string(),
                );
            }
            Ok(PreparedReport::Checkpoint { cp, explicit_best })
        }
        proto::ReportKind::Improve => {
            let explicit_best = explicit_best.expect("validated");
            let cp = match req.checkpoint.as_deref() {
                Some(bytes) => {
                    let verified = verify_checkpoint(&problem, bytes, counters, req.upper_bound)?;
                    if verified.nodes_i64 < snap.checkpoint_nodes
                        || verified.pruned_i64 < snap.checkpoint_pruned
                    {
                        return Err(
                            "report rejected: checkpoint counters regress below last durable checkpoint"
                                .to_string(),
                        );
                    }
                    Some(verified)
                }
                None => {
                    let nodes_i64 = i64::try_from(counters.nodes)
                        .map_err(|_| "counters.nodes overflows i64".to_string())?;
                    let pruned_i64 = i64::try_from(counters.pruned)
                        .map_err(|_| "counters.pruned overflows i64".to_string())?;
                    if nodes_i64 < snap.checkpoint_nodes || pruned_i64 < snap.checkpoint_pruned {
                        return Err(
                            "report rejected: counters regress below last durable checkpoint"
                                .to_string(),
                        );
                    }
                    None
                }
            };
            Ok(PreparedReport::Improve { explicit_best, cp })
        }
        proto::ReportKind::Split => {
            let before_bytes = snap.checkpoint.as_deref().ok_or_else(|| {
                "split rejected: task has no acknowledged base checkpoint".to_string()
            })?;
            if let Some(expected_digest) = snap.checkpoint_digest.as_deref() {
                compute_rpc::verify_digest(before_bytes, expected_digest)
                    .map_err(|err| protocol_err("stored base checkpoint digest mismatch", err))?;
            }
            let retained_bytes = req.checkpoint.as_deref().expect("validated");
            let sibling_bytes = req.sibling_frontier.as_deref().expect("validated");
            optimizer::validate_split(&problem, before_bytes, retained_bytes, sibling_bytes)
                .map_err(|err| format!("invalid split report: {err}"))?;

            let retained = verify_checkpoint(&problem, retained_bytes, counters, req.upper_bound)?;
            if retained.nodes_i64 < snap.checkpoint_nodes
                || retained.pruned_i64 < snap.checkpoint_pruned
            {
                return Err(
                    "split rejected: retained counters regress below last durable checkpoint"
                        .to_string(),
                );
            }
            let sibling = verify_sibling_checkpoint(&problem, sibling_bytes)?;
            Ok(PreparedReport::Split {
                retained,
                sibling,
                explicit_best,
            })
        }
        proto::ReportKind::Complete => {
            let cp_bytes = req.checkpoint.as_deref().ok_or_else(|| {
                "complete rejected: exhausted checkpoint is required".to_string()
            })?;
            let cp = verify_checkpoint(&problem, cp_bytes, counters, req.upper_bound)?;
            if !cp.progress.complete {
                return Err("complete rejected: checkpoint search is not exhausted".to_string());
            }
            if cp.nodes_i64 < snap.checkpoint_nodes || cp.pruned_i64 < snap.checkpoint_pruned {
                return Err(
                    "complete rejected: checkpoint counters regress below last durable checkpoint"
                        .to_string(),
                );
            }
            Ok(PreparedReport::Complete { cp, explicit_best })
        }
    }
}

fn decode_and_validate_incumbent(
    problem: &Problem,
    bytes: &[u8],
) -> Result<EncodedSolution, String> {
    let digest = compute_rpc::sha256_hex(bytes);
    let solution = compute_rpc::decode_solution(bytes, &digest)
        .map_err(|err| protocol_err("decode incumbent solution", err))?;
    let recomputed = optimizer::evaluate(problem, &solution.ids)
        .map_err(|err| format!("invalid incumbent solution: {err}"))?;
    if recomputed != solution {
        return Err(
            "invalid incumbent solution: reported totals do not match evaluated assignment"
                .to_string(),
        );
    }
    let (canon_bytes, canon_digest) = compute_rpc::encode_solution(&recomputed)
        .map_err(|err| protocol_err("encode validated incumbent", err))?;
    Ok(EncodedSolution {
        solution: recomputed,
        bytes: canon_bytes,
        digest: canon_digest,
    })
}

fn verify_checkpoint(
    problem: &Problem,
    bytes: &[u8],
    counters: &proto::Counters,
    reported_upper_bound: Option<i64>,
) -> Result<VerifiedCheckpoint, String> {
    let digest = compute_rpc::sha256_hex(bytes);
    let engine = compute_rpc::decode_checkpoint(problem, bytes, &digest)
        .map_err(|err| protocol_err("decode checkpoint", err))?;
    let progress = engine
        .progress()
        .map_err(|err| format!("read restored checkpoint progress: {err}"))?;
    if counters.nodes != progress.nodes || counters.pruned != progress.pruned {
        return Err(format!(
            "checkpoint counter mismatch: reported ({}, {}), checkpoint has ({}, {})",
            counters.nodes, counters.pruned, progress.nodes, progress.pruned
        ));
    }
    if reported_upper_bound != progress.upper_bound {
        return Err(format!(
            "checkpoint upper_bound mismatch: reported {reported_upper_bound:?}, checkpoint has {:?}",
            progress.upper_bound
        ));
    }
    let nodes_i64 = i64::try_from(progress.nodes)
        .map_err(|_| "checkpoint nodes overflow i64".to_string())?;
    let pruned_i64 = i64::try_from(progress.pruned)
        .map_err(|_| "checkpoint pruned overflow i64".to_string())?;
    let best = match progress.best.as_ref() {
        Some(sol) => {
            let (sol_bytes, sol_digest) = compute_rpc::encode_solution(sol)
                .map_err(|err| protocol_err("encode checkpoint incumbent", err))?;
            Some(EncodedSolution {
                solution: sol.clone(),
                bytes: sol_bytes,
                digest: sol_digest,
            })
        }
        None => None,
    };
    Ok(VerifiedCheckpoint {
        bytes: bytes.to_vec(),
        digest,
        progress,
        nodes_i64,
        pruned_i64,
        best,
    })
}

fn verify_sibling_checkpoint(
    problem: &Problem,
    bytes: &[u8],
) -> Result<VerifiedCheckpoint, String> {
    let digest = compute_rpc::sha256_hex(bytes);
    let engine = compute_rpc::decode_checkpoint(problem, bytes, &digest)
        .map_err(|err| protocol_err("decode split sibling checkpoint", err))?;
    let progress = engine
        .progress()
        .map_err(|err| format!("read sibling checkpoint progress: {err}"))?;
    if progress.nodes != 0 || progress.pruned != 0 {
        return Err("split sibling checkpoint must have zero nodes and pruned counters".to_string());
    }
    let best = match progress.best.as_ref() {
        Some(sol) => {
            let (sol_bytes, sol_digest) = compute_rpc::encode_solution(sol)
                .map_err(|err| protocol_err("encode sibling incumbent", err))?;
            Some(EncodedSolution {
                solution: sol.clone(),
                bytes: sol_bytes,
                digest: sol_digest,
            })
        }
        None => None,
    };
    Ok(VerifiedCheckpoint {
        bytes: bytes.to_vec(),
        digest,
        progress,
        nodes_i64: 0,
        pruned_i64: 0,
        best,
    })
}

fn is_better_solution(candidate: &Solution, current: &Solution) -> bool {
    candidate.score > current.score
        || (candidate.score == current.score && candidate.ids < current.ids)
}

fn pick_best<I>(candidates: I) -> Option<EncodedSolution>
where
    I: IntoIterator<Item = Option<EncodedSolution>>,
{
    let mut best: Option<EncodedSolution> = None;
    for candidate in candidates.into_iter().flatten() {
        let replace = match best.as_ref() {
            None => true,
            Some(cur) => is_better_solution(&candidate.solution, &cur.solution),
        };
        if replace {
            best = Some(candidate);
        }
    }
    best
}

fn reconcile_job_incumbent(
    tx: &mut Transaction<'_>,
    job_id: &str,
    candidate: &EncodedSolution,
    existing_bytes: Option<&[u8]>,
    existing_digest: Option<&str>,
    existing_score: Option<i64>,
) -> Result<(), String> {
    let should_replace = match (existing_bytes, existing_digest, existing_score) {
        (None, _, _) => true,
        (Some(_), _, Some(score)) if candidate.solution.score > score => true,
        (Some(_), _, Some(score)) if candidate.solution.score < score => false,
        (Some(bytes), Some(digest), _) => {
            let existing = compute_rpc::decode_solution(bytes, digest)
                .map_err(|err| protocol_err("decode stored incumbent", err))?;
            is_better_solution(&candidate.solution, &existing)
        }
        _ => return Err("stored job incumbent metadata is inconsistent".to_string()),
    };

    if should_replace {
        tx.execute(
            "UPDATE foxy_scout.scheduler_job
             SET incumbent = $2,
                 incumbent_digest = $3,
                 incumbent_score = $4,
                 updated_at = clock_timestamp()
             WHERE job_id = $1",
            &[
                &job_id,
                &candidate.bytes,
                &candidate.digest,
                &candidate.solution.score,
            ],
        )
        .map_err(|failure| db_error("update job incumbent", failure))?;
        tx.execute(
            "INSERT INTO foxy_scout.scheduler_incumbent_history (job_id, recorded_at, score)
             VALUES ($1, clock_timestamp(), $2)",
            &[&job_id, &candidate.solution.score],
        )
        .map_err(|failure| db_error("record incumbent history", failure))?;
    }
    Ok(())
}

fn build_report_ack(lease: proto::Lease, accepted_seq: u64) -> Result<proto::ReportResponse, String> {
    let resp = proto::ReportResponse {
        protocol_version: PROTOCOL_VERSION,
        lease: Some(lease),
        accepted_seq,
        cancel: false,
    };
    compute_rpc::validate_report_response(&resp)
        .map_err(|err| protocol_err("invalid report response", err))?;
    Ok(resp)
}
