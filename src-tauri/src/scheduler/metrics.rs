//! Consistent read-only cluster observability snapshot for workers and jobs.

use std::collections::{BTreeMap, BTreeSet};
use std::time::SystemTime;

use postgres::IsolationLevel;
use serde::{Deserialize, Serialize};

use crate::compute_rpc::proto;

use super::{
    db_error, ms_to_interval_secs, Scheduler, STATUS_CANCELLED, STATUS_DONE, STATUS_FAILED,
    STATUS_LEASED, STATUS_QUEUED, STATUS_RUNNING,
};

const SUMMARY_OPTIMAL: &str = "optimal";
const SUMMARY_INFEASIBLE: &str = "infeasible";

/// Maximum number of most-recent jobs returned by [`Scheduler::metrics`].
pub const MAX_METRICS_JOBS: i64 = 50;
/// Maximum number of chronological incumbent history points returned per job.
pub const MAX_METRICS_HISTORY: i64 = 32;

/// Consistent read-only cluster metrics snapshot.
///
/// Contains aggregate counts, active worker sessions, and the most recent
/// [`MAX_METRICS_JOBS`] jobs without raw payloads, paths, session IDs,
/// certificate fingerprints, error text, or credentials.
///
/// # `desired_extra_workers` formula
///
/// Computed per `score_version` from live worker spare slots
/// (`max(0, capacity - leased)`) and ready queued tasks
/// (`status = 'queued'`, parent job `queued` or `running`,
/// `available_at <= snapshot_ts`):
///
/// ```text
/// rem_opt    = max(0, ready_opt    - spare_opt_only)
/// rem_search = max(0, ready_search - spare_search_only)
/// deficit    = max(0, rem_opt + rem_search - spare_dual) + ready_other
/// desired_extra_workers = sum over score_version of deficit
/// ```
///
/// Each dual-capability spare slot can absorb at most one remaining
/// optimization or search task and is never double-counted. Tasks waiting in
/// retry backoff (`available_at > snapshot_ts`) appear in `queued` but not in
/// the ready backlog. Per-job `excluded_worker_id` constraints on hedged search
/// tasks are not modelled in this aggregate count.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClusterMetrics {
    pub at_ms: i64,
    pub workers: Vec<WorkerMetrics>,
    pub jobs: Vec<JobMetrics>,
    pub queued: u64,
    pub leased: u64,
    pub capacity: u64,
    pub available: u64,
    pub desired_extra_workers: u64,
}

/// Active worker session metrics without session IDs or certificate fingerprints.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkerMetrics {
    pub worker_id: String,
    pub heartbeat_age_ms: i64,
    pub live: bool,
    pub capacity: u64,
    pub leased: u64,
    pub capabilities: Vec<String>,
}

/// One committed incumbent score transition ordered chronologically by `seq`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct IncumbentPoint {
    pub seq: i64,
    pub at_ms: i64,
    pub score: i64,
}

/// Per-job metrics consistent with `Scheduler::summary` (optimization) and
/// `Scheduler::search_status` (search).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobMetrics {
    pub job_id: String,
    pub operation: String,
    pub status: String,
    pub queued: u64,
    pub leased: u64,
    pub done: u64,
    pub retries: u64,
    pub expiries: u64,
    pub checkpoints: u64,
    pub nodes: u64,
    pub pruned: u64,
    pub incumbent_score: Option<i64>,
    pub upper_bound: Option<i64>,
    pub elapsed_ms: i64,
    pub history: Vec<IncumbentPoint>,
}

#[derive(Default)]
struct SpareBuckets {
    opt_only: u64,
    search_only: u64,
    dual: u64,
}

#[derive(Default)]
struct ReadyBuckets {
    opt: u64,
    search: u64,
    other: u64,
}

fn operation_label(op: i32) -> &'static str {
    if op == proto::Operation::Optimization as i32 {
        "optimization"
    } else if op == proto::Operation::Search as i32 {
        "search"
    } else {
        "unknown"
    }
}

fn capability_labels(caps: &[i32]) -> Vec<String> {
    caps.iter()
        .copied()
        .map(operation_label)
        .collect::<BTreeSet<_>>()
        .into_iter()
        .map(str::to_string)
        .collect()
}

fn parse_u64_sum(raw: &str, label: &str) -> Result<u64, String> {
    raw.parse::<u64>()
        .map_err(|_| format!("invalid summed {label}: {raw}"))
}

fn compute_desired_extra_workers(
    spare_by_version: &BTreeMap<i32, SpareBuckets>,
    ready_by_version: &BTreeMap<i32, ReadyBuckets>,
) -> u64 {
    let mut total = 0u64;
    for (version, ready) in ready_by_version {
        let spare = spare_by_version.get(version);
        let spare_opt_only = spare.map_or(0, |b| b.opt_only);
        let spare_search_only = spare.map_or(0, |b| b.search_only);
        let spare_dual = spare.map_or(0, |b| b.dual);

        let rem_opt = ready.opt.saturating_sub(spare_opt_only);
        let rem_search = ready.search.saturating_sub(spare_search_only);
        let deficit = rem_opt
            .saturating_add(rem_search)
            .saturating_sub(spare_dual)
            .saturating_add(ready.other);
        total = total.saturating_add(deficit);
    }
    total
}

impl Scheduler {
    /// Reads a single consistent `REPEATABLE READ READ ONLY` snapshot of
    /// active worker sessions, global queue/capacity counts, scaling demand,
    /// and the last [`MAX_METRICS_JOBS`] jobs with up to
    /// [`MAX_METRICS_HISTORY`] chronological incumbent history points each.
    ///
    /// Never reads full job payloads, checkpoints, solution bytes, session IDs,
    /// certificate fingerprints, error messages, or credentials, and executes a
    /// fixed number of SQL queries without N+1 lookups.
    pub fn metrics(&mut self) -> Result<ClusterMetrics, String> {
        let opt_op = proto::Operation::Optimization as i32;
        let search_op = proto::Operation::Search as i32;
        let ttl_secs = ms_to_interval_secs(self.ttl_ms);

        let mut tx = self
            .client
            .build_transaction()
            .isolation_level(IsolationLevel::RepeatableRead)
            .read_only(true)
            .start()
            .map_err(|failure| db_error("begin metrics transaction", failure))?;

        let clock_row = tx
            .query_one(
                "SELECT ts, floor(EXTRACT(EPOCH FROM ts) * 1000)::bigint
                 FROM (SELECT clock_timestamp() AS ts) snap",
                &[],
            )
            .map_err(|failure| db_error("read metrics snapshot clock", failure))?;
        let snapshot_ts: SystemTime = clock_row.get(0);
        let at_ms: i64 = clock_row.get(1);

        // Active sessions only; omit session_id and cert_fingerprint.
        let worker_rows = tx
            .query(
                "SELECT s.worker_id,
                        GREATEST(floor(EXTRACT(EPOCH FROM ($1::timestamptz - s.last_heartbeat_at)) * 1000)::bigint, 0) AS heartbeat_age_ms,
                        (s.last_heartbeat_at + ($2::double precision * interval '1 second') > $1::timestamptz) AS live,
                        s.capacity,
                        COALESCE(t.leased, 0) AS leased,
                        s.capabilities,
                        s.score_version
                 FROM foxy_scout.scheduler_session s
                 LEFT JOIN (
                     SELECT session_id, count(*) AS leased
                     FROM foxy_scout.scheduler_task
                     WHERE status = $3 AND session_id IS NOT NULL
                     GROUP BY session_id
                 ) t ON t.session_id = s.session_id
                 WHERE s.active = true
                 ORDER BY s.worker_id ASC",
                &[&snapshot_ts, &ttl_secs, &STATUS_LEASED],
            )
            .map_err(|failure| db_error("load active worker metrics", failure))?;

        let mut workers = Vec::with_capacity(worker_rows.len());
        let mut capacity = 0u64;
        let mut available = 0u64;
        let mut spare_by_version: BTreeMap<i32, SpareBuckets> = BTreeMap::new();

        for row in worker_rows {
            let worker_id: String = row.get(0);
            let heartbeat_age_ms: i64 = row.get(1);
            let live: bool = row.get(2);
            let raw_capacity: i32 = row.get(3);
            let raw_leased: i64 = row.get(4);
            let raw_caps: Vec<i32> = row.get(5);
            let score_version: i32 = row.get(6);

            let worker_cap = raw_capacity.max(0) as u64;
            let worker_leased = raw_leased.max(0) as u64;
            let worker_spare = worker_cap.saturating_sub(worker_leased);

            if live {
                capacity = capacity.saturating_add(worker_cap);
                available = available.saturating_add(worker_spare);
                let has_opt = raw_caps.contains(&opt_op);
                let has_search = raw_caps.contains(&search_op);
                let bucket = spare_by_version.entry(score_version).or_default();
                match (has_opt, has_search) {
                    (true, true) => bucket.dual = bucket.dual.saturating_add(worker_spare),
                    (true, false) => bucket.opt_only = bucket.opt_only.saturating_add(worker_spare),
                    (false, true) => {
                        bucket.search_only = bucket.search_only.saturating_add(worker_spare);
                    }
                    (false, false) => {}
                }
            }

            workers.push(WorkerMetrics {
                worker_id,
                heartbeat_age_ms,
                live,
                capacity: worker_cap,
                leased: worker_leased,
                capabilities: capability_labels(&raw_caps),
            });
        }

        // Global queued/leased counts across active jobs (scalar only, no payloads).
        let queue_totals = tx
            .query_one(
                "SELECT count(*) FILTER (WHERE t.status = $1),
                        count(*) FILTER (WHERE t.status = $2)
                 FROM foxy_scout.scheduler_task t
                 JOIN foxy_scout.scheduler_job j ON j.job_id = t.job_id
                 WHERE j.status IN ($1, $3)",
                &[&STATUS_QUEUED, &STATUS_LEASED, &STATUS_RUNNING],
            )
            .map_err(|failure| db_error("load cluster queue totals", failure))?;
        let queued = queue_totals.get::<_, i64>(0).max(0) as u64;
        let leased = queue_totals.get::<_, i64>(1).max(0) as u64;

        // Ready backlog grouped by score_version for exact non-double-counted scaling demand.
        let ready_rows = tx
            .query(
                "SELECT j.score_version,
                        count(*) FILTER (WHERE j.operation = $4),
                        count(*) FILTER (WHERE j.operation = $5),
                        count(*) FILTER (WHERE j.operation NOT IN ($4, $5))
                 FROM foxy_scout.scheduler_task t
                 JOIN foxy_scout.scheduler_job j ON j.job_id = t.job_id
                 WHERE j.status IN ($1, $2)
                   AND t.status = $1
                   AND t.available_at <= $3::timestamptz
                 GROUP BY j.score_version",
                &[
                    &STATUS_QUEUED,
                    &STATUS_RUNNING,
                    &snapshot_ts,
                    &opt_op,
                    &search_op,
                ],
            )
            .map_err(|failure| db_error("load ready backlog metrics", failure))?;

        let mut ready_by_version: BTreeMap<i32, ReadyBuckets> = BTreeMap::new();
        for row in ready_rows {
            let score_version: i32 = row.get(0);
            let bucket = ready_by_version.entry(score_version).or_default();
            bucket.opt = row.get::<_, i64>(1).max(0) as u64;
            bucket.search = row.get::<_, i64>(2).max(0) as u64;
            bucket.other = row.get::<_, i64>(3).max(0) as u64;
        }
        let desired_extra_workers =
            compute_desired_extra_workers(&spare_by_version, &ready_by_version);

        // Last 50 jobs with aggregated task metrics; never selects bytea payloads or error_message.
        let job_rows = tx
            .query(
                "SELECT j.job_id,
                        j.operation,
                        j.status,
                        (j.incumbent_digest IS NOT NULL AND j.incumbent_score IS NOT NULL) AS has_incumbent,
                        j.incumbent_score,
                        GREATEST(
                            floor(
                                EXTRACT(
                                    EPOCH FROM (
                                        CASE
                                            WHEN j.status IN ($1, $2) THEN $5::timestamptz
                                            ELSE j.updated_at
                                        END - j.created_at
                                    )
                                ) * 1000
                            )::bigint,
                            0
                        ) AS elapsed_ms,
                        COALESCE(t.queued, 0),
                        COALESCE(t.leased, 0),
                        COALESCE(t.done, 0),
                        COALESCE(t.retries, '0'),
                        COALESCE(t.expiries, '0'),
                        COALESCE(t.checkpoints, '0'),
                        COALESCE(t.cp_nodes, '0'),
                        COALESCE(t.cp_pruned, '0'),
                        COALESCE(t.raw_nodes, '0'),
                        COALESCE(t.raw_pruned, '0'),
                        COALESCE(t.open_count, 0),
                        COALESCE(t.open_unknown_ub, 0),
                        t.open_max_ub
                 FROM foxy_scout.scheduler_job j
                 LEFT JOIN (
                     SELECT job_id,
                            count(*) FILTER (WHERE status = $1) AS queued,
                            count(*) FILTER (WHERE status = $3) AS leased,
                            count(*) FILTER (WHERE status = $4) AS done,
                            COALESCE(sum(GREATEST(attempts - 1, 0)), 0)::text AS retries,
                            COALESCE(sum(expiry_count), 0)::text AS expiries,
                            COALESCE(sum(checkpoint_count), 0)::text AS checkpoints,
                            COALESCE(sum(checkpoint_nodes), 0)::text AS cp_nodes,
                            COALESCE(sum(checkpoint_pruned), 0)::text AS cp_pruned,
                            COALESCE(sum(nodes), 0)::text AS raw_nodes,
                            COALESCE(sum(pruned), 0)::text AS raw_pruned,
                            count(*) FILTER (WHERE status IN ($1, $3)) AS open_count,
                            count(*) FILTER (WHERE status IN ($1, $3) AND upper_bound IS NULL) AS open_unknown_ub,
                            max(upper_bound) FILTER (WHERE status IN ($1, $3)) AS open_max_ub
                     FROM foxy_scout.scheduler_task
                     GROUP BY job_id
                 ) t ON t.job_id = j.job_id
                 ORDER BY j.created_at DESC, j.seq DESC
                 LIMIT $6",
                &[
                    &STATUS_QUEUED,
                    &STATUS_RUNNING,
                    &STATUS_LEASED,
                    &STATUS_DONE,
                    &snapshot_ts,
                    &MAX_METRICS_JOBS,
                ],
            )
            .map_err(|failure| db_error("load job metrics", failure))?;

        let mut job_ids: Vec<String> = Vec::with_capacity(job_rows.len());
        let mut jobs: Vec<JobMetrics> = Vec::with_capacity(job_rows.len());
        for row in job_rows {
            let job_id: String = row.get(0);
            let job_op: i32 = row.get(1);
            let raw_status: String = row.get(2);
            let has_incumbent: bool = row.get(3);
            let incumbent_score: Option<i64> = if job_op == opt_op && has_incumbent {
                row.get(4)
            } else {
                None
            };
            let elapsed_ms: i64 = row.get(5);
            let job_queued = row.get::<_, i64>(6).max(0) as u64;
            let job_leased = row.get::<_, i64>(7).max(0) as u64;
            let job_done = row.get::<_, i64>(8).max(0) as u64;
            let retries = parse_u64_sum(&row.get::<_, String>(9), "retries")?;
            let expiries = parse_u64_sum(&row.get::<_, String>(10), "expiry_count")?;
            let checkpoints = parse_u64_sum(&row.get::<_, String>(11), "checkpoint_count")?;
            let (nodes, pruned) = if job_op == search_op {
                (
                    parse_u64_sum(&row.get::<_, String>(14), "nodes")?,
                    parse_u64_sum(&row.get::<_, String>(15), "pruned")?,
                )
            } else {
                (
                    parse_u64_sum(&row.get::<_, String>(12), "checkpoint_nodes")?,
                    parse_u64_sum(&row.get::<_, String>(13), "checkpoint_pruned")?,
                )
            };
            let open_count: i64 = row.get(16);
            let open_unknown_ub: i64 = row.get(17);
            let open_max_ub: Option<i64> = row.get(18);

            let status = if job_op == opt_op {
                match raw_status.as_str() {
                    STATUS_QUEUED => STATUS_QUEUED,
                    STATUS_RUNNING => STATUS_RUNNING,
                    STATUS_DONE => {
                        if has_incumbent {
                            SUMMARY_OPTIMAL
                        } else {
                            SUMMARY_INFEASIBLE
                        }
                    }
                    STATUS_CANCELLED => STATUS_CANCELLED,
                    STATUS_FAILED => STATUS_FAILED,
                    other => return Err(format!("unknown job status: {other}")),
                }
            } else {
                match raw_status.as_str() {
                    STATUS_QUEUED => STATUS_QUEUED,
                    STATUS_RUNNING => STATUS_RUNNING,
                    STATUS_DONE => STATUS_DONE,
                    STATUS_CANCELLED => STATUS_CANCELLED,
                    STATUS_FAILED => STATUS_FAILED,
                    other => return Err(format!("unknown job status: {other}")),
                }
            };

            let upper_bound = if job_op != opt_op {
                None
            } else {
                match status {
                    SUMMARY_OPTIMAL => incumbent_score,
                    SUMMARY_INFEASIBLE | STATUS_CANCELLED | STATUS_FAILED => None,
                    STATUS_QUEUED | STATUS_RUNNING => {
                        if open_count == 0 || open_unknown_ub > 0 {
                            None
                        } else {
                            match (open_max_ub, incumbent_score) {
                                (Some(open_ub), Some(best_score)) => Some(open_ub.max(best_score)),
                                (Some(open_ub), None) => Some(open_ub),
                                (None, _) => None,
                            }
                        }
                    }
                    _ => None,
                }
            };

            job_ids.push(job_id.clone());
            jobs.push(JobMetrics {
                job_id,
                operation: operation_label(job_op).to_string(),
                status: status.to_string(),
                queued: job_queued,
                leased: job_leased,
                done: job_done,
                retries,
                expiries,
                checkpoints,
                nodes,
                pruned,
                incumbent_score,
                upper_bound,
                elapsed_ms,
                history: Vec::new(),
            });
        }

        // Single windowed query for the last 32 incumbent history points per job.
        if !job_ids.is_empty() {
            let history_rows = tx
                .query(
                    "SELECT job_id,
                            seq,
                            floor(EXTRACT(EPOCH FROM recorded_at) * 1000)::bigint AS at_ms,
                            score
                     FROM (
                         SELECT job_id,
                                seq,
                                recorded_at,
                                score,
                                row_number() OVER (PARTITION BY job_id ORDER BY seq DESC) AS rn
                         FROM foxy_scout.scheduler_incumbent_history
                         WHERE job_id = ANY($1)
                     ) ranked
                     WHERE rn <= $2
                     ORDER BY job_id ASC, seq ASC",
                    &[&job_ids, &MAX_METRICS_HISTORY],
                )
                .map_err(|failure| db_error("load incumbent history metrics", failure))?;

            let mut history_map: BTreeMap<String, Vec<IncumbentPoint>> = BTreeMap::new();
            for row in history_rows {
                let job_id: String = row.get(0);
                history_map.entry(job_id).or_default().push(IncumbentPoint {
                    seq: row.get(1),
                    at_ms: row.get(2),
                    score: row.get(3),
                });
            }
            for job in &mut jobs {
                if let Some(points) = history_map.remove(&job.job_id) {
                    job.history = points;
                }
            }
        }

        tx.commit()
            .map_err(|failure| db_error("commit metrics transaction", failure))?;

        Ok(ClusterMetrics {
            at_ms,
            workers,
            jobs,
            queued,
            leased,
            capacity,
            available,
            desired_extra_workers,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn desired_extra_workers_does_not_double_count_dual_slots() {
        let mut spare = BTreeMap::new();
        spare.insert(
            1,
            SpareBuckets {
                opt_only: 0,
                search_only: 0,
                dual: 1,
            },
        );
        let mut ready = BTreeMap::new();
        ready.insert(
            1,
            ReadyBuckets {
                opt: 1,
                search: 1,
                other: 0,
            },
        );
        assert_eq!(compute_desired_extra_workers(&spare, &ready), 1);

        // Dedicated slots absorb their own work first, leaving dual spare for spillover.
        spare.insert(
            1,
            SpareBuckets {
                opt_only: 2,
                search_only: 0,
                dual: 1,
            },
        );
        ready.insert(
            1,
            ReadyBuckets {
                opt: 2,
                search: 1,
                other: 0,
            },
        );
        assert_eq!(compute_desired_extra_workers(&spare, &ready), 0);

        // Score version mismatch does not satisfy ready backlog.
        let mut spare_v2 = BTreeMap::new();
        spare_v2.insert(
            2,
            SpareBuckets {
                opt_only: 5,
                search_only: 5,
                dual: 5,
            },
        );
        assert_eq!(compute_desired_extra_workers(&spare_v2, &ready), 3);

        // Zero capacity and unknown operation both count toward deficit.
        ready.insert(
            1,
            ReadyBuckets {
                opt: 1,
                search: 0,
                other: 2,
            },
        );
        assert_eq!(compute_desired_extra_workers(&BTreeMap::new(), &ready), 3);
    }
}
