//! Reproducible, ignored multi-process benchmark harness for optimization,
//! distributed ranked search, and recovery drills.
//!
//! Run explicitly via:
//! `FSS_BENCH=1 FSS_BENCH_REPEATS=1 bash scripts/test_index_store.sh`
//! (or omit `FSS_BENCH_REPEATS` for the default 10 warm repeats).
//!
//! Always uses guarded synthetic deterministic datasets, ephemeral loopback
//! mTLS, the disposable PostgreSQL 14 Unix-socket harness, and test-owned child
//! processes only. Emits machine-readable JSONL lines prefixed with
//! `FSS_BENCH_META ` and `FSS_BENCH_RESULT ` containing no secrets or machine
//! paths.

use std::collections::BTreeSet;
use std::io::{self, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use serde::Serialize;

use super::{
    cert_der_sha256, connection_string, db_client, make_indexed, make_scout_player,
    pin_revision_from_db, reset_scheduler_tables, run_publish_cli, run_status_cli, run_submit_cli,
    search_role_spec, spawn_coordinator_server, spawn_coordinator_server_at, spawn_worker,
    tls::{self, TestCerts},
    ChildGuard, JOB_TIMEOUT, SHUTDOWN_TIMEOUT,
};
use foxy_scout::compute_rpc;
use foxy_scout::distributed_search::{self, Mode, SearchPlan};
use foxy_scout::index_store::{self, IndexedPlayer};
use foxy_scout::optimizer::{self, Candidate, Problem};
use foxy_scout::ranked_search;
use foxy_scout::scheduler::Scheduler;

const SCHEMA_VERSION: u32 = 1;
const DEFAULT_REPEATS: usize = 10;
const MIN_REPEATS: usize = 1;
const MAX_REPEATS: usize = 50;
const BENCH_SEED: u64 = 13_001;
const WORKER_COUNTS: [usize; 4] = [0, 1, 2, 4];
const BENCH_LEASE_MS: u64 = 1_000;
const BENCH_MAX_ATTEMPTS: u32 = 4;
const POLL_INTERVAL: Duration = Duration::from_millis(15);
const SEARCH_PLAYERS: usize = 12_288;
const SEARCH_TOP_K: usize = 10;
const SEARCH_USD_PER_UNIT_MICROS: u64 = 1_250_000;
const SEARCH_DEADLINE_MS: u64 = 60_000;
const HEDGE_DELAY_MS: u64 = 400;
const DRILL_JOB_TIMEOUT: Duration = Duration::from_secs(60);

const OPT_MISSING_SERIAL: &[&str] = &[
    "os_cpu_time",
    "worker_utilization",
    "tls_wire_bytes",
    "coordinator_pg_bytes",
];
const OPT_MISSING_CLUSTER: &[&str] = &[
    "os_cpu_time",
    "coordinator_pg_bytes",
    "submit_status_cli_bytes",
];
const SEARCH_MISSING_SERIAL: &[&str] = &[
    "os_cpu_time",
    "worker_utilization",
    "tls_wire_bytes",
    "coordinator_pg_bytes",
];
const SEARCH_MISSING_CLUSTER: &[&str] = &[
    "os_cpu_time",
    "coordinator_pg_bytes",
    "publish_bytes_excluded",
];
const DRILL_HEDGE_MISSING: &[&str] = &[
    "os_cpu_time",
    "slow_primary_wire_bytes_in_process",
    "coordinator_pg_bytes",
];

#[derive(Serialize)]
struct BenchMeta {
    schema_version: u32,
    seed: u64,
    repeats: usize,
    worker_counts: Vec<usize>,
    expected_workloads: Vec<&'static str>,
    expected_drills: Vec<&'static str>,
    lease_ms: u64,
    poll_interval_ms: u64,
    cpu_count: usize,
    os: &'static str,
    arch: &'static str,
    opt_fixture: OptDatasetInfo,
    search_fixture: SearchDatasetInfo,
}

#[derive(Clone, Serialize)]
struct OptDatasetInfo {
    slots: usize,
    candidates: usize,
    fee_cap: u64,
    weekly_cap: u64,
    min_club: usize,
    min_association: usize,
}

#[derive(Clone, Serialize)]
struct SearchDatasetInfo {
    players: usize,
    nonempty_shards: usize,
    top_k: usize,
    usd_per_unit_micros: u64,
}

#[derive(Serialize)]
struct BenchResult<D: Serialize, T: Serialize> {
    schema_version: u32,
    kind: &'static str,
    workload: &'static str,
    seed: u64,
    dataset: D,
    worker_count: usize,
    trial: usize,
    phase: &'static str,
    startup_included: bool,
    wall_ms: f64,
    nodes_explored: u64,
    busy_worker_seconds: Option<f64>,
    available_worker_seconds: Option<f64>,
    utilization: Option<f64>,
    utilization_method: &'static str,
    bytes_worker_to_coord: Option<u64>,
    bytes_coord_to_worker: Option<u64>,
    bytes_total: Option<u64>,
    tcp_connections_delta: Option<u64>,
    bytes_boundary: &'static str,
    participating_workers: Vec<String>,
    participating_worker_count: usize,
    correctness_verified: bool,
    missing_metrics: Vec<&'static str>,
    details: T,
}

#[derive(Serialize)]
struct OptDetails {
    expected_score: Option<i64>,
    achieved_score: Option<i64>,
    pruned: u64,
    tasks_done: u64,
    simultaneous_peak_workers: usize,
    serial_nodes_ref: u64,
    serial_pruned_ref: u64,
}

#[derive(Serialize)]
struct SearchDetails {
    matched: u64,
    hits_count: usize,
    top_hit_id: Option<u64>,
    top_hit_score: Option<i32>,
    hedges: usize,
    complete: bool,
    missing_shards: usize,
    nonempty_shards: usize,
}

#[derive(Serialize)]
struct RecoveryDrillDetails {
    serial_ms: f64,
    kill_to_handoff_ms: f64,
    handoff_metric: &'static str,
    kill_to_resumed_progress_ms: f64,
    saved_gen: i64,
    resumed_gen: i64,
    saved_nodes: i64,
    first_resumed_nodes: i64,
    final_nodes: u64,
    final_pruned: u64,
}

#[derive(Serialize)]
struct HedgeDrillDetails {
    hedge_delay_ms: u64,
    hedge_to_complete_ms: f64,
    hedges: usize,
    saw_cancel_directive: bool,
    excluded_worker_verified: bool,
    top_hit_id: Option<u64>,
    top_hit_score: Option<i32>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct WireSnapshot {
    worker_to_coord: u64,
    coord_to_worker: u64,
    connections: u64,
}

impl WireSnapshot {
    fn delta_since(self, before: Self) -> Self {
        Self {
            worker_to_coord: self.worker_to_coord.saturating_sub(before.worker_to_coord),
            coord_to_worker: self.coord_to_worker.saturating_sub(before.coord_to_worker),
            connections: self.connections.saturating_sub(before.connections),
        }
    }

    fn total_bytes(self) -> u64 {
        self.worker_to_coord.saturating_add(self.coord_to_worker)
    }
}

/// Transparent loopback TCP counting proxy that forwards raw TLS bytes between
/// workers and the coordinator without decrypting or altering certificates.
struct CountingProxy {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    worker_to_coord: Arc<AtomicU64>,
    coord_to_worker: Arc<AtomicU64>,
    connections: Arc<AtomicU64>,
    accept_thread: Option<JoinHandle<()>>,
}

impl CountingProxy {
    fn start(upstream: SocketAddr) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind counting TCP proxy");
        let addr = listener.local_addr().expect("counting proxy local addr");
        listener
            .set_nonblocking(true)
            .expect("set counting proxy listener nonblocking");

        let stop = Arc::new(AtomicBool::new(false));
        let worker_to_coord = Arc::new(AtomicU64::new(0));
        let coord_to_worker = Arc::new(AtomicU64::new(0));
        let connections = Arc::new(AtomicU64::new(0));

        let stop_bg = Arc::clone(&stop);
        let w2c_bg = Arc::clone(&worker_to_coord);
        let c2w_bg = Arc::clone(&coord_to_worker);
        let conn_bg = Arc::clone(&connections);

        let accept_thread = thread::spawn(move || {
            let mut relay_handles: Vec<JoinHandle<()>> = Vec::new();
            while !stop_bg.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((client, _)) => {
                        conn_bg.fetch_add(1, Ordering::Relaxed);
                        let _ = client.set_nodelay(true);
                        let _ = client.set_read_timeout(Some(Duration::from_millis(200)));
                        let _ = client.set_write_timeout(Some(Duration::from_secs(5)));
                        let upstream_stream = match TcpStream::connect_timeout(
                            &upstream,
                            Duration::from_secs(5),
                        ) {
                            Ok(s) => s,
                            Err(_) => continue,
                        };
                        let _ = upstream_stream.set_nodelay(true);
                        let _ = upstream_stream.set_read_timeout(Some(Duration::from_millis(200)));
                        let _ = upstream_stream.set_write_timeout(Some(Duration::from_secs(5)));

                        let (Ok(client_r), Ok(client_w), Ok(up_r), Ok(up_w)) = (
                            client.try_clone(),
                            client.try_clone(),
                            upstream_stream.try_clone(),
                            upstream_stream.try_clone(),
                        ) else {
                            continue;
                        };
                        let stop_a = Arc::clone(&stop_bg);
                        let stop_b = Arc::clone(&stop_bg);
                        let w2c = Arc::clone(&w2c_bg);
                        let c2w = Arc::clone(&c2w_bg);

                        relay_handles.push(thread::spawn(move || {
                            copy_counted(client_r, up_w, w2c, stop_a);
                        }));
                        relay_handles.push(thread::spawn(move || {
                            copy_counted(up_r, client_w, c2w, stop_b);
                        }));
                    }
                    Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
            for handle in relay_handles {
                let _ = handle.join();
            }
        });

        Self {
            addr,
            stop,
            worker_to_coord,
            coord_to_worker,
            connections,
            accept_thread: Some(accept_thread),
        }
    }

    fn addr(&self) -> SocketAddr {
        self.addr
    }

    fn snapshot(&self) -> WireSnapshot {
        WireSnapshot {
            worker_to_coord: self.worker_to_coord.load(Ordering::Acquire),
            coord_to_worker: self.coord_to_worker.load(Ordering::Acquire),
            connections: self.connections.load(Ordering::Acquire),
        }
    }

    fn shutdown(mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(handle) = self.accept_thread.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for CountingProxy {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(handle) = self.accept_thread.take() {
            let _ = handle.join();
        }
    }
}

fn copy_counted(
    mut reader: TcpStream,
    mut writer: TcpStream,
    counter: Arc<AtomicU64>,
    stop: Arc<AtomicBool>,
) {
    let mut buf = [0u8; 16 * 1024];
    loop {
        if stop.load(Ordering::Relaxed) {
            break;
        }
        match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                counter.fetch_add(n as u64, Ordering::Release);
                if writer.write_all(&buf[..n]).is_err() {
                    break;
                }
            }
            Err(err)
                if err.kind() == io::ErrorKind::WouldBlock
                    || err.kind() == io::ErrorKind::TimedOut
                    || err.kind() == io::ErrorKind::Interrupted =>
            {
                continue;
            }
            Err(_) => break,
        }
    }
    let _ = writer.shutdown(Shutdown::Write);
}

fn bench_repeats() -> usize {
    match std::env::var("FSS_BENCH_REPEATS") {
        Ok(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                panic!("FSS_BENCH_REPEATS must not be empty when set");
            }
            let parsed: usize = trimmed
                .parse()
                .unwrap_or_else(|_| panic!("FSS_BENCH_REPEATS must be an integer, got {raw:?}"));
            if !(MIN_REPEATS..=MAX_REPEATS).contains(&parsed) {
                panic!(
                    "FSS_BENCH_REPEATS must be in [{MIN_REPEATS}, {MAX_REPEATS}], got {parsed}"
                );
            }
            parsed
        }
        Err(std::env::VarError::NotPresent) => DEFAULT_REPEATS,
        Err(std::env::VarError::NotUnicode(_)) => {
            panic!("FSS_BENCH_REPEATS must be valid UTF-8")
        }
    }
}

fn emit_meta(meta: &BenchMeta) {
    let line = serde_json::to_string(meta).expect("serialize BenchMeta");
    // Leading newline separates meta JSONL from Rust test harness's
    // non-terminated "test <name> ... " prefix line.
    println!("\nFSS_BENCH_META {line}");
}

fn emit_result<D: Serialize, T: Serialize>(result: &BenchResult<D, T>) {
    let line = serde_json::to_string(result).expect("serialize BenchResult");
    println!("FSS_BENCH_RESULT {line}");
}

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1000.0
}

/// Deterministic non-trivial optimization fixture calibrated for release mode
/// so branch-and-bound runs long enough for multi-worker splitting and
/// mid-search checkpoint recovery drills while keeping full benchmarks fast.
fn bench_optimization_problem(seed: u64) -> Problem {
    let slots = 7;
    let pairs = 13usize; // 26 candidates with exact optimal ties
    let mut candidates = Vec::with_capacity(pairs * 2);
    for p in 0..pairs {
        let tier = ((p as u64 + (seed % 3)) % 7) as u64;
        let fee = 1_000_000 + tier * 250_000;
        let weekly = 25_000 + tier * 6_000;
        let club = p % 4 == 0;
        let assoc = p % 2 == 0;
        let scores: Vec<Option<i32>> = (0..slots)
            .map(|s| {
                let base = 70 + (tier as i32) * 3;
                let spread = (((p * 11 + s * 17 + (seed as usize)) % 5) as i32) - 2;
                Some(base + spread)
            })
            .collect();
        for copy in 0..2u64 {
            candidates.push(Candidate {
                id: 5000 + (p as u64) * 10 + copy,
                fee_cents: Some(fee),
                weekly_cents: Some(weekly),
                club_trained: Some(club),
                association_trained: Some(assoc),
                scores: scores.clone(),
            });
        }
    }
    Problem {
        slots,
        candidates,
        fee_cap: (slots as u64) * 1_650_000,
        weekly_cap: (slots as u64) * 41_000,
        min_club: 1,
        min_association: 2,
    }
}

fn opt_dataset_info(problem: &Problem) -> OptDatasetInfo {
    OptDatasetInfo {
        slots: problem.slots,
        candidates: problem.candidates.len(),
        fee_cap: problem.fee_cap,
        weekly_cap: problem.weekly_cap,
        min_club: problem.min_club,
        min_association: problem.min_association,
    }
}

/// Deterministic seeded dataset >= 4096 players spread across all 64 shards,
/// with explicit tie pairs and strict/inclusive currency cutoff boundaries.
fn bench_search_dataset(seed: u64, total_players: usize) -> Vec<IndexedPlayer> {
    assert!(total_players >= 4_100);
    let mut rows = Vec::with_capacity(total_players);
    rows.push(make_indexed(make_scout_player(
        900_001,
        Some(22),
        Some(12_000_000),
        Some(125_000),
        Some(20),
        Some(19),
        Some(18),
        Some(17),
    )));
    rows.push(make_indexed(make_scout_player(
        900_002,
        Some(23),
        Some(12_499_999),
        Some(120_000),
        Some(18),
        Some(17),
        Some(18),
        Some(18),
    )));
    rows.push(make_indexed(make_scout_player(
        900_003,
        Some(24),
        Some(10_000_000),
        Some(110_000),
        Some(16),
        Some(18),
        Some(16),
        Some(19),
    )));
    // Boundary exclusions (rate 1_250_000 micros: £10M == $12.5M, £100k == $125k).
    rows.push(make_indexed(make_scout_player(
        900_004,
        Some(21),
        Some(12_500_000),
        Some(50_000),
        Some(20),
        Some(20),
        Some(20),
        Some(20),
    )));
    rows.push(make_indexed(make_scout_player(
        900_005,
        Some(21),
        Some(5_000_000),
        Some(125_001),
        Some(20),
        Some(20),
        Some(20),
        Some(20),
    )));
    rows.push(make_indexed(make_scout_player(
        900_006,
        None,
        Some(1_000_000),
        Some(10_000),
        Some(20),
        Some(20),
        Some(20),
        Some(20),
    )));

    let mut state = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
    let mut next_u64 = || {
        state = state
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        state >> 16
    };
    let remaining = total_players - rows.len();
    for i in 1u64..=(remaining as u64) {
        let r = next_u64();
        let age = Some((18 + (r % 10)) as u8);
        let market = Some(1_000_000 + ((r >> 4) % 20) * 800_000);
        let weekly = Some(20_000 + ((r >> 9) % 15) * 9_000);
        let fam = Some((12 + ((r >> 13) % 9)) as u8);
        let fin = Some((6 + ((r >> 17) % 11)) as u8);
        let otb = Some((6 + ((r >> 21) % 11)) as u8);
        let pac = Some((6 + ((r >> 25) % 11)) as u8);
        rows.push(make_indexed(make_scout_player(
            i, age, market, weekly, fam, fin, otb, pac,
        )));
    }
    rows
}

fn bench_search_query(revision: &str) -> ranked_search::Query {
    ranked_search::Query {
        revision: revision.to_string(),
        role: search_role_spec(),
        age_under: Some(26),
        market_under: Some(10_000_000),
        weekly_at_most: Some(100_000),
        usd_per_unit_micros: SEARCH_USD_PER_UNIT_MICROS,
        k: SEARCH_TOP_K,
    }
}

fn spawn_bench_worker_set(
    proxy_addr: SocketAddr,
    certs: &TestCerts,
    prefix: &str,
    count: usize,
) -> Vec<(String, ChildGuard)> {
    let mut workers = Vec::with_capacity(count);
    for idx in 1..=count {
        let worker_id = format!("{prefix}-{idx}");
        let (cert, key) = if idx == 1 {
            (certs.client_cert.clone(), certs.client_key.clone())
        } else {
            certs.issue_client_cert(&worker_id, &worker_id)
        };
        let guard = super::spawn_worker(proxy_addr, &worker_id, &certs.ca_cert, &cert, &key);
        workers.push((worker_id, guard));
    }
    workers
}

fn terminate_workers(workers: &mut Vec<(String, ChildGuard)>) {
    for (_, guard) in workers.iter_mut() {
        guard.terminate(SHUTDOWN_TIMEOUT);
    }
    workers.clear();
}

fn run_optimization_bench(
    conn: &str,
    repeats: usize,
    problem: &Problem,
    expected: &optimizer::Outcome,
    opt_info: &OptDatasetInfo,
) {
    // Worker count 0: serial in-process baseline (cold + warm repeats).
    for trial in 0..=repeats {
        let phase = if trial == 0 { "cold" } else { "warm" };
        let start = Instant::now();
        let actual = optimizer::solve(problem).expect("serial solve");
        let elapsed = start.elapsed();
        assert_eq!(actual.best, expected.best, "serial trial {trial} best mismatch");
        assert_eq!(actual.nodes, expected.nodes, "serial trial {trial} node mismatch");
        assert_eq!(actual.pruned, expected.pruned, "serial trial {trial} pruned mismatch");
        emit_result(&BenchResult {
            schema_version: SCHEMA_VERSION,
            kind: "trial",
            workload: "optimization",
            seed: BENCH_SEED,
            dataset: opt_info.clone(),
            worker_count: 0,
            trial,
            phase,
            startup_included: false,
            wall_ms: ms(elapsed),
            nodes_explored: actual.nodes,
            busy_worker_seconds: None,
            available_worker_seconds: None,
            utilization: None,
            utilization_method: "in_process_serial",
            bytes_worker_to_coord: None,
            bytes_coord_to_worker: None,
            bytes_total: None,
            tcp_connections_delta: None,
            bytes_boundary: "no_worker_tls",
            participating_workers: Vec::new(),
            participating_worker_count: 0,
            correctness_verified: true,
            missing_metrics: OPT_MISSING_SERIAL.to_vec(),
            details: OptDetails {
                expected_score: expected.best.as_ref().map(|s| s.score),
                achieved_score: actual.best.as_ref().map(|s| s.score),
                pruned: actual.pruned,
                tasks_done: 1,
                simultaneous_peak_workers: 0,
                serial_nodes_ref: expected.nodes,
                serial_pruned_ref: expected.pruned,
            },
        });
    }

    // Actual 1, 2, 4 worker child processes over loopback mTLS via counting TCP proxy.
    for worker_count in [1usize, 2, 4] {
        reset_scheduler_tables(conn);
        let certs = tls::generate_test_certs();
        let (mut coord, coord_addr) =
            spawn_coordinator_server(conn, &certs, BENCH_LEASE_MS, BENCH_MAX_ATTEMPTS);
        let proxy = CountingProxy::start(coord_addr);
        let mut workers: Vec<(String, ChildGuard)> = Vec::new();
        let mut observer = db_client(conn);

        for trial in 0..=repeats {
            let is_cold = trial == 0;
            let phase = if is_cold { "cold" } else { "warm" };
            let job_id = format!("bench-opt-w{worker_count}-t{trial}");

            let wire_before = proxy.snapshot();
            let trial_start = Instant::now();
            let mut last_sample = trial_start;
            let mut busy_worker_secs = 0.0f64;
            let mut peak_active = 0usize;
            let mut observed_workers: BTreeSet<String> = BTreeSet::new();

            if is_cold {
                workers = spawn_bench_worker_set(
                    proxy.addr(),
                    &certs,
                    &format!("bench-opt-w{worker_count}"),
                    worker_count,
                );
            }

            let (submit_status, submit_err) =
                run_submit_cli(conn, &job_id, "rev-bench", 10, problem);
            if !submit_status.success() {
                terminate_workers(&mut workers);
                coord.terminate(SHUTDOWN_TIMEOUT);
                proxy.shutdown();
                panic!("benchmark submit CLI failed for {job_id}: {submit_err}");
            }

            let deadline = Instant::now() + DRILL_JOB_TIMEOUT;
            let final_status = loop {
                let rows = observer
                    .query(
                        "SELECT s.worker_id
                         FROM foxy_scout.scheduler_task t
                         JOIN foxy_scout.scheduler_session s ON s.session_id = t.session_id
                         WHERE t.job_id = $1 AND t.status = 'leased'",
                        &[&job_id],
                    )
                    .expect("poll leased bench optimization tasks");
                let now = Instant::now();
                let dt = now.duration_since(last_sample).as_secs_f64();
                last_sample = now;
                let active_count = rows.len().min(worker_count);
                busy_worker_secs += (active_count as f64) * dt;
                if rows.len() > peak_active {
                    peak_active = rows.len();
                }
                for row in rows {
                    let wid: String = row.get(0);
                    observed_workers.insert(wid);
                }

                let status: String = observer
                    .query_one(
                        "SELECT status FROM foxy_scout.scheduler_job WHERE job_id = $1",
                        &[&job_id],
                    )
                    .expect("query bench job status")
                    .get(0);
                if matches!(status.as_str(), "done" | "failed" | "cancelled") {
                    break status;
                }
                if Instant::now() >= deadline {
                    terminate_workers(&mut workers);
                    coord.terminate(SHUTDOWN_TIMEOUT);
                    proxy.shutdown();
                    panic!("timed out waiting for bench optimization job {job_id} (status={status})");
                }
                thread::sleep(POLL_INTERVAL);
            };
            let elapsed = trial_start.elapsed();
            let wire_delta = proxy.snapshot().delta_since(wire_before);

            // Union polled leased workers with final report owners so fast tasks are captured.
            let report_rows = observer
                .query(
                    "SELECT DISTINCT s.worker_id
                     FROM foxy_scout.scheduler_task t
                     JOIN foxy_scout.scheduler_session s ON s.session_id = t.last_report_session_id
                     WHERE t.job_id = $1",
                    &[&job_id],
                )
                .expect("query participating optimization workers");
            for row in report_rows {
                let wid: String = row.get(0);
                observed_workers.insert(wid);
            }

            let summary = run_status_cli(conn, &job_id);
            if final_status != "done"
                || summary.status != "optimal"
                || summary.best != expected.best
                || summary.upper_bound != expected.best.as_ref().map(|s| s.score)
                || summary.queued != 0
                || summary.leased != 0
                || summary.done == 0
            {
                terminate_workers(&mut workers);
                coord.terminate(SHUTDOWN_TIMEOUT);
                proxy.shutdown();
                panic!(
                    "optimization correctness check failed for {job_id}: status={final_status}, summary={summary:?}"
                );
            }

            let participating: Vec<String> = observed_workers.into_iter().collect();
            let wall_s = elapsed.as_secs_f64();
            let avail_s = wall_s * (worker_count as f64);
            let utilization = if avail_s > 0.0 {
                (busy_worker_secs / avail_s).min(1.0)
            } else {
                0.0
            };

            emit_result(&BenchResult {
                schema_version: SCHEMA_VERSION,
                kind: "trial",
                workload: "optimization",
                seed: BENCH_SEED,
                dataset: opt_info.clone(),
                worker_count,
                trial,
                phase,
                startup_included: is_cold,
                wall_ms: ms(elapsed),
                nodes_explored: summary.nodes,
                busy_worker_seconds: Some(busy_worker_secs),
                available_worker_seconds: Some(avail_s),
                utilization: Some(utilization),
                utilization_method: "sampled_leased_slots_15ms",
                bytes_worker_to_coord: Some(wire_delta.worker_to_coord),
                bytes_coord_to_worker: Some(wire_delta.coord_to_worker),
                bytes_total: Some(wire_delta.total_bytes()),
                tcp_connections_delta: Some(wire_delta.connections),
                bytes_boundary: "tls_worker_to_coord_proxy_delta",
                participating_worker_count: participating.len(),
                participating_workers: participating,
                correctness_verified: true,
                missing_metrics: OPT_MISSING_CLUSTER.to_vec(),
                details: OptDetails {
                    expected_score: expected.best.as_ref().map(|s| s.score),
                    achieved_score: summary.best.as_ref().map(|s| s.score),
                    pruned: summary.pruned,
                    tasks_done: summary.done,
                    simultaneous_peak_workers: peak_active,
                    serial_nodes_ref: expected.nodes,
                    serial_pruned_ref: expected.pruned,
                },
            });
        }

        terminate_workers(&mut workers);
        coord.terminate(SHUTDOWN_TIMEOUT);
        proxy.shutdown();
    }
}

fn run_search_bench(
    conn: &str,
    repeats: usize,
    career: &str,
    revision: &str,
    rows: &[IndexedPlayer],
    search_info: &SearchDatasetInfo,
) {
    let query = bench_search_query(revision);
    let players: Vec<_> = rows.iter().map(|r| r.player.clone()).collect();
    let expected_all = ranked_search::full_scan(&query, &players).expect("reference full_scan");
    let expected_matched = expected_all.len() as u64;
    let expected_top_k: Vec<_> = expected_all.into_iter().take(query.k).collect();
    let scanned_expected = players.len() as u64;
    assert_eq!(expected_top_k.first().map(|h| h.id), Some(900_001));
    assert_eq!(expected_top_k.get(1).map(|h| h.id), Some(900_002));
    assert_eq!(expected_top_k.get(2).map(|h| h.id), Some(900_003));
    assert_eq!(
        expected_top_k.get(1).map(|h| h.score),
        expected_top_k.get(2).map(|h| h.score)
    );

    // Worker count 0: serial in-process full_scan baseline (cold + warm repeats).
    for trial in 0..=repeats {
        let phase = if trial == 0 { "cold" } else { "warm" };
        let start = Instant::now();
        let all_hits = ranked_search::full_scan(&query, &players).expect("serial full_scan");
        let top_k: Vec<_> = all_hits.iter().take(query.k).cloned().collect();
        let elapsed = start.elapsed();
        assert_eq!(all_hits.len() as u64, expected_matched);
        assert_eq!(top_k, expected_top_k);
        emit_result(&BenchResult {
            schema_version: SCHEMA_VERSION,
            kind: "trial",
            workload: "ranked_search",
            seed: BENCH_SEED,
            dataset: search_info.clone(),
            worker_count: 0,
            trial,
            phase,
            startup_included: false,
            wall_ms: ms(elapsed),
            nodes_explored: scanned_expected,
            busy_worker_seconds: None,
            available_worker_seconds: None,
            utilization: None,
            utilization_method: "in_process_serial",
            bytes_worker_to_coord: None,
            bytes_coord_to_worker: None,
            bytes_total: None,
            tcp_connections_delta: None,
            bytes_boundary: "no_worker_tls",
            participating_workers: Vec::new(),
            participating_worker_count: 0,
            correctness_verified: true,
            missing_metrics: SEARCH_MISSING_SERIAL.to_vec(),
            details: SearchDetails {
                matched: expected_matched,
                hits_count: top_k.len(),
                top_hit_id: top_k.first().map(|h| h.id),
                top_hit_score: top_k.first().map(|h| h.score),
                hedges: 0,
                complete: true,
                missing_shards: 0,
                nonempty_shards: search_info.nonempty_shards,
            },
        });
    }

    let pinned = pin_revision_from_db(conn, career, revision);

    for worker_count in [1usize, 2, 4] {
        reset_scheduler_tables(conn);
        let certs = tls::generate_test_certs();
        let (mut coord, coord_addr) =
            spawn_coordinator_server(conn, &certs, 5_000, 3);
        let proxy = CountingProxy::start(coord_addr);
        let mut workers: Vec<(String, ChildGuard)> = Vec::new();
        let mut observer = db_client(conn);

        for trial in 0..=repeats {
            let is_cold = trial == 0;
            let phase = if is_cold { "cold" } else { "warm" };
            let start_seq: i64 = observer
                .query_one(
                    "SELECT COALESCE(MAX(seq), 0) FROM foxy_scout.scheduler_job",
                    &[],
                )
                .expect("read max job seq")
                .get(0);

            let plan = SearchPlan {
                request_id: format!("bench-search-w{worker_count}-t{trial}"),
                query: query.clone(),
                mode: Mode::Distributed,
                priority: 10,
                deadline_ms: SEARCH_DEADLINE_MS,
                hedge_ms: 0,
            };

            let wire_before = proxy.snapshot();
            let trial_start = Instant::now();
            if is_cold {
                workers = spawn_bench_worker_set(
                    proxy.addr(),
                    &certs,
                    &format!("bench-srch-w{worker_count}"),
                    worker_count,
                );
            }

            let done = Arc::new(AtomicBool::new(false));
            let done_bg = Arc::clone(&done);
            let exec_conn = conn.to_string();
            let exec_pinned = Arc::clone(&pinned);
            let exec_plan = plan.clone();
            let exec_handle = thread::spawn(move || {
                let mut sched = Scheduler::new(db_client(&exec_conn), 5_000, 3)
                    .expect("create bench search scheduler");
                let res = distributed_search::execute(&mut sched, &exec_pinned, &exec_plan);
                done_bg.store(true, Ordering::Release);
                res
            });

            let mut last_sample = trial_start;
            let mut busy_worker_secs = 0.0f64;
            while !done.load(Ordering::Acquire) {
                let leased: i64 = observer
                    .query_one(
                        "SELECT count(*)
                         FROM foxy_scout.scheduler_task t
                         JOIN foxy_scout.scheduler_job j ON j.job_id = t.job_id
                         WHERE j.seq > $1 AND t.status = 'leased'",
                        &[&start_seq],
                    )
                    .expect("sample leased search slots")
                    .get(0);
                let now = Instant::now();
                let dt = now.duration_since(last_sample).as_secs_f64();
                last_sample = now;
                let active = (leased.max(0) as usize).min(worker_count);
                busy_worker_secs += (active as f64) * dt;
                thread::sleep(POLL_INTERVAL);
            }

            let outcome = match exec_handle.join() {
                Ok(Ok(o)) => o,
                Ok(Err(err)) => {
                    terminate_workers(&mut workers);
                    coord.terminate(SHUTDOWN_TIMEOUT);
                    proxy.shutdown();
                    panic!("distributed search bench failed ({}): {err}", plan.request_id);
                }
                Err(_) => {
                    terminate_workers(&mut workers);
                    coord.terminate(SHUTDOWN_TIMEOUT);
                    proxy.shutdown();
                    panic!("distributed search bench thread panicked ({})", plan.request_id);
                }
            };
            let elapsed = trial_start.elapsed();
            let wire_delta = proxy.snapshot().delta_since(wire_before);

            let ok = outcome.mode == Mode::Distributed
                && outcome.ranking.complete
                && outcome.ranking.missing.is_empty()
                && outcome.ranking.scanned == scanned_expected
                && outcome.ranking.matched == expected_matched
                && outcome.ranking.hits == expected_top_k
                && outcome.hedges == 0;
            if !ok {
                terminate_workers(&mut workers);
                coord.terminate(SHUTDOWN_TIMEOUT);
                proxy.shutdown();
                panic!(
                    "distributed search correctness check failed ({}): {:?}",
                    plan.request_id, outcome
                );
            }

            let wall_s = elapsed.as_secs_f64();
            let avail_s = wall_s * (worker_count as f64);
            let utilization = if avail_s > 0.0 {
                (busy_worker_secs / avail_s).min(1.0)
            } else {
                0.0
            };

            emit_result(&BenchResult {
                schema_version: SCHEMA_VERSION,
                kind: "trial",
                workload: "ranked_search",
                seed: BENCH_SEED,
                dataset: search_info.clone(),
                worker_count,
                trial,
                phase,
                startup_included: is_cold,
                wall_ms: ms(elapsed),
                nodes_explored: outcome.ranking.scanned,
                busy_worker_seconds: Some(busy_worker_secs),
                available_worker_seconds: Some(avail_s),
                utilization: Some(utilization),
                utilization_method: "sampled_leased_slots_15ms",
                bytes_worker_to_coord: Some(wire_delta.worker_to_coord),
                bytes_coord_to_worker: Some(wire_delta.coord_to_worker),
                bytes_total: Some(wire_delta.total_bytes()),
                tcp_connections_delta: Some(wire_delta.connections),
                bytes_boundary: "tls_worker_to_coord_proxy_delta",
                participating_worker_count: outcome.workers.len(),
                participating_workers: outcome.workers,
                correctness_verified: true,
                missing_metrics: SEARCH_MISSING_CLUSTER.to_vec(),
                details: SearchDetails {
                    matched: outcome.ranking.matched,
                    hits_count: outcome.ranking.hits.len(),
                    top_hit_id: outcome.ranking.hits.first().map(|h| h.id),
                    top_hit_score: outcome.ranking.hits.first().map(|h| h.score),
                    hedges: outcome.hedges,
                    complete: outcome.ranking.complete,
                    missing_shards: outcome.ranking.missing.len(),
                    nonempty_shards: search_info.nonempty_shards,
                },
            });
        }

        terminate_workers(&mut workers);
        coord.terminate(SHUTDOWN_TIMEOUT);
        proxy.shutdown();
    }
}

fn run_drill_worker_kill(
    conn: &str,
    problem: &Problem,
    expected: &optimizer::Outcome,
    serial_elapsed: Duration,
    opt_info: &OptDatasetInfo,
) {
    reset_scheduler_tables(conn);
    let certs = tls::generate_test_certs();
    let (worker_b_cert, worker_b_key) = certs.issue_client_cert("bench-worker-b", "bench-worker-b");
    let expected_fp_a = cert_der_sha256(&certs.client_cert);
    let expected_fp_b = cert_der_sha256(&worker_b_cert);
    assert_ne!(expected_fp_a, expected_fp_b);

    let (mut coord, coord_addr) =
        spawn_coordinator_server(conn, &certs, BENCH_LEASE_MS, BENCH_MAX_ATTEMPTS);
    let proxy = CountingProxy::start(coord_addr);
    let job_id = "bench-drill-worker-kill";
    let (submit_status, submit_err) = run_submit_cli(conn, job_id, "rev-bench", 5, problem);
    assert!(submit_status.success(), "drill submit failed: {submit_err}");

    let wire_before = proxy.snapshot();
    let drill_start = Instant::now();
    let mut worker_a = spawn_worker(
        proxy.addr(),
        "bench-worker-a",
        &certs.ca_cert,
        &certs.client_cert,
        &certs.client_key,
    );

    let mut observer = db_client(conn);
    let wait_cp_deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let row = observer
            .query_one(
                "SELECT j.status, t.status, t.checkpoint_nodes, COALESCE(s.worker_id, '')
                 FROM foxy_scout.scheduler_job j
                 JOIN foxy_scout.scheduler_task t ON t.job_id = j.job_id
                 LEFT JOIN foxy_scout.scheduler_session s ON s.session_id = t.session_id
                 WHERE j.job_id = $1 LIMIT 1",
                &[&job_id],
            )
            .expect("poll worker A checkpoint");
        let job_status: String = row.get(0);
        let task_status: String = row.get(1);
        let cp_nodes: i64 = row.get(2);
        let wid: String = row.get(3);
        if job_status == "running" && task_status == "leased" && wid == "bench-worker-a" && cp_nodes > 0 {
            break;
        }
        if matches!(job_status.as_str(), "done" | "failed" | "cancelled")
            || Instant::now() >= wait_cp_deadline
        {
            worker_a.terminate(SHUTDOWN_TIMEOUT);
            coord.terminate(SHUTDOWN_TIMEOUT);
            proxy.shutdown();
            panic!(
                "drill_worker_kill: worker A did not checkpoint before finish/timeout \
                 (job_status={job_status}, cp_nodes={cp_nodes}, serial_ms={:.1})",
                ms(serial_elapsed)
            );
        }
        thread::sleep(Duration::from_millis(10));
    }

    let kill_at = Instant::now();
    let kill_status = worker_a.kill_abruptly();
    assert!(!kill_status.success(), "abruptly killed worker A must not exit cleanly");

    let saved = observer
        .query_one(
            "SELECT j.status, t.task_id, t.status, t.generation, t.checkpoint_nodes, t.checkpoint_digest
             FROM foxy_scout.scheduler_job j
             JOIN foxy_scout.scheduler_task t ON t.job_id = j.job_id
             WHERE j.job_id = $1",
            &[&job_id],
        )
        .expect("read saved worker kill checkpoint");
    let saved_job_status: String = saved.get(0);
    let saved_task_id: String = saved.get(1);
    let saved_task_status: String = saved.get(2);
    let saved_gen: i64 = saved.get(3);
    let saved_nodes: i64 = saved.get(4);
    let saved_digest: String = saved.get(5);
    assert_eq!(saved_job_status, "running");
    assert_ne!(saved_task_status, "done");
    assert!(saved_nodes > 0);
    assert!(!saved_digest.is_empty());

    let mut worker_b = spawn_worker(
        proxy.addr(),
        "bench-worker-b",
        &certs.ca_cert,
        &worker_b_cert,
        &worker_b_key,
    );

    let mut kill_to_new_lease: Option<Duration> = None;
    let mut kill_to_resumed_progress: Option<Duration> = None;
    let mut resumed_gen = 0i64;
    let mut first_resumed_nodes = 0i64;
    let deadline = Instant::now() + JOB_TIMEOUT;
    let final_status = loop {
        let row = observer
            .query_one(
                "SELECT j.status, t.task_id, t.status, t.generation, t.checkpoint_nodes,
                        COALESCE(s.worker_id, '')
                 FROM foxy_scout.scheduler_job j
                 JOIN foxy_scout.scheduler_task t ON t.job_id = j.job_id
                 LEFT JOIN foxy_scout.scheduler_session s ON s.session_id = t.session_id
                 WHERE j.job_id = $1",
                &[&job_id],
            )
            .expect("poll worker B recovery");
        let job_status: String = row.get(0);
        let task_id: String = row.get(1);
        let task_status: String = row.get(2);
        let gen: i64 = row.get(3);
        let cp_nodes: i64 = row.get(4);
        let wid: String = row.get(5);
        assert_eq!(task_id, saved_task_id);
        assert!(cp_nodes >= saved_nodes);

        if wid == "bench-worker-b" {
            if kill_to_new_lease.is_none() && (task_status == "leased" || task_status == "done") {
                assert!(gen > saved_gen);
                kill_to_new_lease = Some(kill_at.elapsed());
                resumed_gen = gen;
            }
            if kill_to_resumed_progress.is_none() && cp_nodes > saved_nodes {
                kill_to_resumed_progress = Some(kill_at.elapsed());
                first_resumed_nodes = cp_nodes;
            }
        }
        if matches!(job_status.as_str(), "done" | "failed" | "cancelled") {
            break job_status;
        }
        if Instant::now() >= deadline {
            worker_b.terminate(SHUTDOWN_TIMEOUT);
            coord.terminate(SHUTDOWN_TIMEOUT);
            proxy.shutdown();
            panic!("timed out in drill_worker_kill");
        }
        thread::sleep(Duration::from_millis(10));
    };

    let elapsed = drill_start.elapsed();
    let wire_delta = proxy.snapshot().delta_since(wire_before);
    let summary = run_status_cli(conn, job_id);
    worker_b.terminate(SHUTDOWN_TIMEOUT);
    coord.terminate(SHUTDOWN_TIMEOUT);
    proxy.shutdown();

    assert_eq!(final_status, "done");
    assert_eq!(summary.status, "optimal");
    assert_eq!(summary.best, expected.best);
    assert_eq!(summary.nodes, expected.nodes);
    assert_eq!(summary.pruned, expected.pruned);

    let kill_to_new_lease = kill_to_new_lease.expect("must observe worker B lease");
    let kill_to_resumed_progress =
        kill_to_resumed_progress.expect("must observe worker B progress");

    emit_result(&BenchResult {
        schema_version: SCHEMA_VERSION,
        kind: "drill",
        workload: "drill_worker_kill",
        seed: BENCH_SEED,
        dataset: opt_info.clone(),
        worker_count: 1,
        trial: 0,
        phase: "drill",
        startup_included: true,
        wall_ms: ms(elapsed),
        nodes_explored: summary.nodes,
        busy_worker_seconds: None,
        available_worker_seconds: None,
        utilization: None,
        utilization_method: "not_measured",
        bytes_worker_to_coord: Some(wire_delta.worker_to_coord),
        bytes_coord_to_worker: Some(wire_delta.coord_to_worker),
        bytes_total: Some(wire_delta.total_bytes()),
        tcp_connections_delta: Some(wire_delta.connections),
        bytes_boundary: "tls_worker_to_coord_proxy_delta",
        participating_workers: vec!["bench-worker-a".to_string(), "bench-worker-b".to_string()],
        participating_worker_count: 2,
        correctness_verified: true,
        missing_metrics: OPT_MISSING_CLUSTER.to_vec(),
        details: RecoveryDrillDetails {
            serial_ms: ms(serial_elapsed),
            kill_to_handoff_ms: ms(kill_to_new_lease),
            handoff_metric: "kill_to_new_lease_ms",
            kill_to_resumed_progress_ms: ms(kill_to_resumed_progress),
            saved_gen,
            resumed_gen,
            saved_nodes,
            first_resumed_nodes,
            final_nodes: summary.nodes,
            final_pruned: summary.pruned,
        },
    });
}

fn run_drill_coordinator_restart(
    conn: &str,
    problem: &Problem,
    expected: &optimizer::Outcome,
    serial_elapsed: Duration,
    opt_info: &OptDatasetInfo,
) {
    reset_scheduler_tables(conn);
    let certs = tls::generate_test_certs();
    let (mut coord1, coord_addr) =
        spawn_coordinator_server(conn, &certs, BENCH_LEASE_MS, BENCH_MAX_ATTEMPTS);
    let proxy = CountingProxy::start(coord_addr);
    let job_id = "bench-drill-coord-restart";
    let (submit_status, submit_err) = run_submit_cli(conn, job_id, "rev-bench", 5, problem);
    assert!(submit_status.success(), "drill submit failed: {submit_err}");

    let wire_before = proxy.snapshot();
    let drill_start = Instant::now();
    let mut worker = spawn_worker(
        proxy.addr(),
        "bench-worker-r1",
        &certs.ca_cert,
        &certs.client_cert,
        &certs.client_key,
    );

    let mut observer = db_client(conn);
    let wait_cp_deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let row = observer
            .query_one(
                "SELECT j.status, t.status, t.checkpoint_nodes
                 FROM foxy_scout.scheduler_job j
                 JOIN foxy_scout.scheduler_task t ON t.job_id = j.job_id
                 WHERE j.job_id = $1 LIMIT 1",
                &[&job_id],
            )
            .expect("poll checkpoint before coord kill");
        let job_status: String = row.get(0);
        let task_status: String = row.get(1);
        let cp_nodes: i64 = row.get(2);
        if job_status == "running" && task_status == "leased" && cp_nodes > 0 {
            break;
        }
        if matches!(job_status.as_str(), "done" | "failed" | "cancelled")
            || Instant::now() >= wait_cp_deadline
        {
            worker.terminate(SHUTDOWN_TIMEOUT);
            coord1.terminate(SHUTDOWN_TIMEOUT);
            proxy.shutdown();
            panic!(
                "drill_coordinator_restart: no checkpoint before finish/timeout \
                 (job_status={job_status}, cp_nodes={cp_nodes}, serial_ms={:.1})",
                ms(serial_elapsed)
            );
        }
        thread::sleep(Duration::from_millis(10));
    }

    let kill_at = Instant::now();
    let kill_status = coord1.kill_abruptly();
    assert!(!kill_status.success(), "abruptly killed coord1 must not exit cleanly");

    let saved = observer
        .query_one(
            "SELECT j.status, t.task_id, t.status, t.generation, COALESCE(t.session_id, ''), t.checkpoint_nodes
             FROM foxy_scout.scheduler_job j
             JOIN foxy_scout.scheduler_task t ON t.job_id = j.job_id
             WHERE j.job_id = $1",
            &[&job_id],
        )
        .expect("read saved coord restart checkpoint");
    let saved_job_status: String = saved.get(0);
    let saved_task_id: String = saved.get(1);
    let saved_task_status: String = saved.get(2);
    let saved_gen: i64 = saved.get(3);
    let saved_session_id: String = saved.get(4);
    let saved_nodes: i64 = saved.get(5);
    assert_eq!(saved_job_status, "running");
    assert_ne!(saved_task_status, "done");
    assert!(!saved_session_id.is_empty());
    assert!(saved_nodes > 0);

    let (mut coord2, restarted_addr) = spawn_coordinator_server_at(
        conn,
        &certs,
        coord_addr,
        BENCH_LEASE_MS,
        BENCH_MAX_ATTEMPTS,
    );
    assert_eq!(restarted_addr, coord_addr);

    let mut kill_to_new_session: Option<Duration> = None;
    let mut kill_to_resumed_progress: Option<Duration> = None;
    let mut resumed_gen = 0i64;
    let mut first_resumed_nodes = 0i64;
    let deadline = Instant::now() + JOB_TIMEOUT;
    let final_status = loop {
        let row = observer
            .query_one(
                "SELECT j.status, t.task_id, t.status, t.generation, COALESCE(t.session_id, ''),
                        t.checkpoint_nodes, COALESCE(s.worker_id, '')
                 FROM foxy_scout.scheduler_job j
                 JOIN foxy_scout.scheduler_task t ON t.job_id = j.job_id
                 LEFT JOIN foxy_scout.scheduler_session s ON s.session_id = t.session_id
                 WHERE j.job_id = $1",
                &[&job_id],
            )
            .expect("poll coord restart progress");
        let job_status: String = row.get(0);
        let task_id: String = row.get(1);
        let task_status: String = row.get(2);
        let gen: i64 = row.get(3);
        let session_id: String = row.get(4);
        let cp_nodes: i64 = row.get(5);
        let wid: String = row.get(6);
        assert_eq!(task_id, saved_task_id);
        assert!(cp_nodes >= saved_nodes);

        if wid == "bench-worker-r1" && !session_id.is_empty() && session_id != saved_session_id {
            if kill_to_new_session.is_none() && (task_status == "leased" || task_status == "done") {
                assert!(gen > saved_gen);
                kill_to_new_session = Some(kill_at.elapsed());
                resumed_gen = gen;
            }
            if kill_to_resumed_progress.is_none() && cp_nodes > saved_nodes {
                kill_to_resumed_progress = Some(kill_at.elapsed());
                first_resumed_nodes = cp_nodes;
            }
        }
        if matches!(job_status.as_str(), "done" | "failed" | "cancelled") {
            break job_status;
        }
        if Instant::now() >= deadline {
            worker.terminate(SHUTDOWN_TIMEOUT);
            coord2.terminate(SHUTDOWN_TIMEOUT);
            proxy.shutdown();
            panic!("timed out in drill_coordinator_restart");
        }
        thread::sleep(Duration::from_millis(10));
    };

    let elapsed = drill_start.elapsed();
    let wire_delta = proxy.snapshot().delta_since(wire_before);
    let summary = run_status_cli(conn, job_id);
    worker.terminate(SHUTDOWN_TIMEOUT);
    coord2.terminate(SHUTDOWN_TIMEOUT);
    proxy.shutdown();

    assert_eq!(final_status, "done");
    assert_eq!(summary.status, "optimal");
    assert_eq!(summary.best, expected.best);
    assert_eq!(summary.nodes, expected.nodes);
    assert_eq!(summary.pruned, expected.pruned);

    let kill_to_new_session = kill_to_new_session.expect("must observe reconnect session");
    let kill_to_resumed_progress =
        kill_to_resumed_progress.expect("must observe resumed progress");

    emit_result(&BenchResult {
        schema_version: SCHEMA_VERSION,
        kind: "drill",
        workload: "drill_coordinator_restart",
        seed: BENCH_SEED,
        dataset: opt_info.clone(),
        worker_count: 1,
        trial: 0,
        phase: "drill",
        startup_included: true,
        wall_ms: ms(elapsed),
        nodes_explored: summary.nodes,
        busy_worker_seconds: None,
        available_worker_seconds: None,
        utilization: None,
        utilization_method: "not_measured",
        bytes_worker_to_coord: Some(wire_delta.worker_to_coord),
        bytes_coord_to_worker: Some(wire_delta.coord_to_worker),
        bytes_total: Some(wire_delta.total_bytes()),
        tcp_connections_delta: Some(wire_delta.connections),
        bytes_boundary: "tls_worker_to_coord_proxy_delta",
        participating_workers: vec!["bench-worker-r1".to_string()],
        participating_worker_count: 1,
        correctness_verified: true,
        missing_metrics: OPT_MISSING_CLUSTER.to_vec(),
        details: RecoveryDrillDetails {
            serial_ms: ms(serial_elapsed),
            kill_to_handoff_ms: ms(kill_to_new_session),
            handoff_metric: "kill_to_new_session_ms",
            kill_to_resumed_progress_ms: ms(kill_to_resumed_progress),
            saved_gen,
            resumed_gen,
            saved_nodes,
            first_resumed_nodes,
            final_nodes: summary.nodes,
            final_pruned: summary.pruned,
        },
    });
}

fn run_drill_hedged_straggler(conn: &str) {
    reset_scheduler_tables(conn);
    let career = "bench-career-hedge";
    let revision = "rev-hedge-1";
    let rows = vec![make_indexed(make_scout_player(
        501,
        Some(22),
        Some(3_000_000),
        Some(50_000),
        Some(20),
        Some(18),
        Some(17),
        Some(16),
    ))];
    let (pub_s, _, pub_e) = run_publish_cli(conn, career, revision, "-", &rows);
    assert!(pub_s.success(), "hedge drill publish failed: {pub_e}");
    let pinned = pin_revision_from_db(conn, career, revision);
    let query = ranked_search::Query {
        revision: revision.to_string(),
        role: search_role_spec(),
        age_under: Some(26),
        market_under: Some(10_000_000),
        weekly_at_most: Some(100_000),
        usd_per_unit_micros: 1_000_000,
        k: 3,
    };
    let expected_hits =
        ranked_search::full_scan(&query, &[rows[0].player.clone()]).expect("hedge full_scan");

    let certs = tls::generate_test_certs();
    let (mut coord, coord_addr) = spawn_coordinator_server(conn, &certs, 5_000, 3);
    let proxy = CountingProxy::start(coord_addr);

    let slow_worker_id = "bench-slow-primary";
    let slow_fp = compute_rpc::sha256_hex(b"bench-controlled-slow-worker");
    let mut slow_sched = Scheduler::new(db_client(conn), 5_000, 3).expect("slow scheduler");
    let slow_session = slow_sched
        .register(
            &slow_fp,
            compute_rpc::proto::RegisterRequest {
                protocol_version: compute_rpc::PROTOCOL_VERSION,
                worker_id: slow_worker_id.to_string(),
                capabilities: vec![compute_rpc::proto::Operation::Search as i32],
                capacity: 2,
                score_version: foxy_scout::scheduler::SCORE_VERSION,
            },
        )
        .expect("register slow worker")
        .session_id;

    let plan = SearchPlan {
        request_id: "bench-req-hedge-1".to_string(),
        query: query.clone(),
        mode: Mode::Distributed,
        priority: 10,
        deadline_ms: 15_000,
        hedge_ms: HEDGE_DELAY_MS,
    };

    let exec_conn = conn.to_string();
    let exec_pinned = Arc::clone(&pinned);
    let exec_plan = plan.clone();
    let drill_start = Instant::now();
    let exec_handle = thread::spawn(move || {
        let mut sched = Scheduler::new(db_client(&exec_conn), 5_000, 3).expect("hedge exec sched");
        distributed_search::execute(&mut sched, &exec_pinned, &exec_plan)
    });

    let acquire_deadline = Instant::now() + Duration::from_secs(10);
    let primary_lease = loop {
        let resp = slow_sched
            .acquire(
                &slow_fp,
                compute_rpc::proto::AcquireRequest {
                    protocol_version: compute_rpc::PROTOCOL_VERSION,
                    session_id: slow_session.clone(),
                    worker_id: slow_worker_id.to_string(),
                    available_capacity: 2,
                },
            )
            .expect("slow acquire primary");
        if let Some(compute_rpc::proto::acquire_response::Outcome::Task(task)) = resp.outcome {
            break task.lease.expect("primary lease");
        }
        if Instant::now() >= acquire_deadline {
            coord.terminate(SHUTDOWN_TIMEOUT);
            proxy.shutdown();
            panic!("slow worker did not acquire primary hedge task");
        }
        thread::sleep(Duration::from_millis(15));
    };

    let wire_before = proxy.snapshot();
    let mut fast_worker = spawn_worker(
        proxy.addr(),
        "bench-fast-hedge",
        &certs.ca_cert,
        &certs.client_cert,
        &certs.client_key,
    );

    let mut saw_cancel_directive = false;
    let hold_deadline = Instant::now() + Duration::from_secs(15);
    while !exec_handle.is_finished() {
        let hb = slow_sched
            .heartbeat(
                &slow_fp,
                compute_rpc::proto::HeartbeatRequest {
                    protocol_version: compute_rpc::PROTOCOL_VERSION,
                    session_id: slow_session.clone(),
                    worker_id: slow_worker_id.to_string(),
                    leases: vec![compute_rpc::proto::LeaseStatus {
                        lease: Some(primary_lease.clone()),
                        counters: Some(compute_rpc::proto::Counters {
                            nodes: 0,
                            pruned: 0,
                        }),
                    }],
                },
            )
            .expect("slow worker heartbeat");
        if hb.directives.iter().any(|d| d.cancel) {
            saw_cancel_directive = true;
        }
        if let Some(compute_rpc::proto::acquire_response::Outcome::Task(task)) = slow_sched
            .acquire(
                &slow_fp,
                compute_rpc::proto::AcquireRequest {
                    protocol_version: compute_rpc::PROTOCOL_VERSION,
                    session_id: slow_session.clone(),
                    worker_id: slow_worker_id.to_string(),
                    available_capacity: 2,
                },
            )
            .expect("slow worker probe acquire")
            .outcome
        {
            fast_worker.terminate(SHUTDOWN_TIMEOUT);
            coord.terminate(SHUTDOWN_TIMEOUT);
            proxy.shutdown();
            panic!("excluded slow worker claimed hedge task {:?}", task.lease);
        }
        if Instant::now() >= hold_deadline {
            fast_worker.terminate(SHUTDOWN_TIMEOUT);
            coord.terminate(SHUTDOWN_TIMEOUT);
            proxy.shutdown();
            panic!("timed out waiting for hedged drill completion");
        }
        thread::sleep(Duration::from_millis(80));
    }

    let outcome = exec_handle
        .join()
        .expect("hedge exec join")
        .expect("hedge exec ok");
    let elapsed = drill_start.elapsed();
    let wire_delta = proxy.snapshot().delta_since(wire_before);

    if !saw_cancel_directive {
        let hb = slow_sched
            .heartbeat(
                &slow_fp,
                compute_rpc::proto::HeartbeatRequest {
                    protocol_version: compute_rpc::PROTOCOL_VERSION,
                    session_id: slow_session.clone(),
                    worker_id: slow_worker_id.to_string(),
                    leases: vec![compute_rpc::proto::LeaseStatus {
                        lease: Some(primary_lease.clone()),
                        counters: Some(compute_rpc::proto::Counters {
                            nodes: 0,
                            pruned: 0,
                        }),
                    }],
                },
            )
            .expect("final slow heartbeat");
        saw_cancel_directive = hb.directives.iter().any(|d| d.cancel);
    }

    fast_worker.terminate(SHUTDOWN_TIMEOUT);
    coord.terminate(SHUTDOWN_TIMEOUT);
    proxy.shutdown();

    let mut observer = db_client(conn);
    let primary_status: String = observer
        .query_one(
            "SELECT status FROM foxy_scout.scheduler_job WHERE job_id = $1",
            &[&primary_lease.job_id],
        )
        .expect("read primary status")
        .get(0);
    let hedge_row = observer
        .query_one(
            "SELECT status, excluded_worker_id FROM foxy_scout.scheduler_job WHERE job_id <> $1",
            &[&primary_lease.job_id],
        )
        .expect("read hedge job");
    let hedge_status: String = hedge_row.get(0);
    let excluded: Option<String> = hedge_row.get(1);

    assert_eq!(outcome.mode, Mode::Distributed);
    assert_eq!(outcome.hedges, 1);
    assert!(outcome.ranking.complete);
    assert_eq!(outcome.workers, vec!["bench-fast-hedge".to_string()]);
    assert_eq!(outcome.ranking.hits, expected_hits);
    assert!(saw_cancel_directive);
    assert_eq!(primary_status, "cancelled");
    assert_eq!(hedge_status, "done");
    assert_eq!(excluded.as_deref(), Some(slow_worker_id));

    let hedge_to_complete_ms = (ms(elapsed) - (HEDGE_DELAY_MS as f64)).max(0.0);

    emit_result(&BenchResult {
        schema_version: SCHEMA_VERSION,
        kind: "drill",
        workload: "drill_hedged_straggler",
        seed: BENCH_SEED,
        dataset: SearchDatasetInfo {
            players: 1,
            nonempty_shards: 1,
            top_k: 3,
            usd_per_unit_micros: 1_000_000,
        },
        worker_count: 1,
        trial: 0,
        phase: "drill",
        startup_included: true,
        wall_ms: ms(elapsed),
        nodes_explored: outcome.ranking.scanned,
        busy_worker_seconds: None,
        available_worker_seconds: None,
        utilization: None,
        utilization_method: "not_measured",
        bytes_worker_to_coord: Some(wire_delta.worker_to_coord),
        bytes_coord_to_worker: Some(wire_delta.coord_to_worker),
        bytes_total: Some(wire_delta.total_bytes()),
        tcp_connections_delta: Some(wire_delta.connections),
        bytes_boundary: "fast_worker_tls_only",
        participating_workers: outcome.workers,
        participating_worker_count: 1,
        correctness_verified: true,
        missing_metrics: DRILL_HEDGE_MISSING.to_vec(),
        details: HedgeDrillDetails {
            hedge_delay_ms: HEDGE_DELAY_MS,
            hedge_to_complete_ms,
            hedges: outcome.hedges,
            saw_cancel_directive,
            excluded_worker_verified: true,
            top_hit_id: outcome.ranking.hits.first().map(|h| h.id),
            top_hit_score: outcome.ranking.hits.first().map(|h| h.score),
        },
    });
}

#[test]
#[ignore]
fn reproducible_cluster_benchmark() {
    let Some(conn) = connection_string() else {
        return;
    };
    let repeats = bench_repeats();
    let problem = bench_optimization_problem(BENCH_SEED);
    let opt_info = opt_dataset_info(&problem);

    let serial_start = Instant::now();
    let expected = optimizer::solve(&problem).expect("reference serial solve");
    let serial_elapsed = serial_start.elapsed();
    assert!(expected.best.is_some(), "benchmark optimization problem must be feasible");

    let search_career = "bench-career-search";
    let search_revision = "rev-bench-1";
    let search_rows = bench_search_dataset(BENCH_SEED, SEARCH_PLAYERS);
    reset_scheduler_tables(&conn);
    let (pub_s, _, pub_e) =
        run_publish_cli(&conn, search_career, search_revision, "-", &search_rows);
    assert!(pub_s.success(), "benchmark search publish failed: {pub_e}");
    let pinned = pin_revision_from_db(&conn, search_career, search_revision);
    let nonempty_shards = pinned
        .manifest
        .partitions
        .iter()
        .filter(|p| p.count > 0)
        .count();
    assert_eq!(
        nonempty_shards,
        usize::from(index_store::PARTITION_COUNT),
        "benchmark search dataset must span all 64 shards"
    );
    let search_info = SearchDatasetInfo {
        players: search_rows.len(),
        nonempty_shards,
        top_k: SEARCH_TOP_K,
        usd_per_unit_micros: SEARCH_USD_PER_UNIT_MICROS,
    };

    let cpu_count = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1);
    emit_meta(&BenchMeta {
        schema_version: SCHEMA_VERSION,
        seed: BENCH_SEED,
        repeats,
        worker_counts: WORKER_COUNTS.to_vec(),
        expected_workloads: vec!["optimization", "ranked_search"],
        expected_drills: vec![
            "drill_worker_kill",
            "drill_coordinator_restart",
            "drill_hedged_straggler",
        ],
        lease_ms: BENCH_LEASE_MS,
        poll_interval_ms: POLL_INTERVAL.as_millis() as u64,
        cpu_count,
        os: std::env::consts::OS,
        arch: std::env::consts::ARCH,
        opt_fixture: opt_info.clone(),
        search_fixture: search_info.clone(),
    });

    run_optimization_bench(&conn, repeats, &problem, &expected, &opt_info);
    run_search_bench(&conn, repeats, search_career, search_revision, &search_rows, &search_info);
    run_drill_worker_kill(&conn, &problem, &expected, serial_elapsed, &opt_info);
    run_drill_coordinator_restart(&conn, &problem, &expected, serial_elapsed, &opt_info);
    run_drill_hedged_straggler(&conn);
}
