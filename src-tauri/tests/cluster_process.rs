//! End-to-end multi-process integration tests for `foxy-coordinator` and
//! `foxy-worker` over ephemeral loopback mTLS with the disposable PostgreSQL 14
//! Unix-socket harness.
//!
//! Compiled only when both `cluster-store` and `cluster-rpc` features are
//! enabled. Never connects to an ambient database or reads Football Manager
//! saves, and never passes `FSS_DATABASE_URL` to workers.
#![cfg(all(feature = "cluster-store", feature = "cluster-rpc"))]

use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::SocketAddr;
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use foxy_scout::compute_rpc;
use foxy_scout::optimizer::{self, Candidate, Problem};
use foxy_scout::scheduler::JobSummary;
use postgres::Client;

#[path = "support/disposable_pg.rs"]
mod disposable_pg;
#[path = "support/tls.rs"]
mod tls;
#[path = "support/bench.rs"]
mod bench;
use tls::TestCerts;

const COORDINATOR_BIN: &str = env!("CARGO_BIN_EXE_foxy-coordinator");
const WORKER_BIN: &str = env!("CARGO_BIN_EXE_foxy-worker");
const SCALER_BIN: &str = env!("CARGO_BIN_EXE_foxy-scaler");

const STARTUP_TIMEOUT: Duration = Duration::from_secs(15);
const JOB_TIMEOUT: Duration = Duration::from_secs(45);
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);

fn connection_string() -> Option<String> {
    disposable_pg::connection_string("cluster_process test")
}

fn db_client(conn: &str) -> Client {
    disposable_pg::connect(conn)
}

fn reset_scheduler_tables(conn: &str) {
    let mut client = db_client(conn);
    foxy_scout::scheduler::migrate(&mut client).expect("migrate scheduler schema");
    disposable_pg::truncate_scheduler_tables(&mut client);
}

struct ChildGuard {
    label: &'static str,
    child: Option<Child>,
}

impl ChildGuard {
    fn new(label: &'static str, child: Child) -> Self {
        Self {
            label,
            child: Some(child),
        }
    }

    fn terminate(&mut self, timeout: Duration) {
        let Some(ref mut child) = self.child else {
            return;
        };
        #[cfg(unix)]
        {
            let pid = child.id().to_string();
            let _ = Command::new("kill")
                .args(["-TERM", &pid])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
        #[cfg(not(unix))]
        {
            let _ = child.kill();
        }

        let deadline = Instant::now() + timeout;
        loop {
            match child.try_wait() {
                Ok(Some(_)) => {
                    self.child.take();
                    return;
                }
                Ok(None) if Instant::now() < deadline => {
                    thread::sleep(Duration::from_millis(20));
                }
                _ => {
                    let _ = child.kill();
                    let _ = child.wait();
                    self.child.take();
                    return;
                }
            }
        }
    }

    /// Abruptly kills the owned child process (SIGKILL on Unix) and reaps it
    /// exactly once, with no graceful shutdown signal.
    fn kill_abruptly(&mut self) -> ExitStatus {
        let mut child = self
            .child
            .take()
            .expect("owned child handle already terminated or consumed");
        child
            .kill()
            .expect("abruptly kill owned test child process");
        child
            .wait()
            .expect("wait for abruptly killed owned test child process")
    }

    fn drain_stderr(&mut self) -> String {
        let mut buf = String::new();
        if let Some(child) = self.child.as_mut() {
            if let Some(mut stderr) = child.stderr.take() {
                let _ = stderr.read_to_string(&mut buf);
            }
        }
        buf
    }

    fn label(&self) -> &'static str {
        self.label
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn spawn_coordinator_server(
    conn: &str,
    certs: &TestCerts,
    lease_ms: u64,
    max_attempts: u32,
) -> (ChildGuard, SocketAddr) {
    spawn_coordinator_server_at(
        conn,
        certs,
        "127.0.0.1:0".parse().expect("loopback ephemeral addr"),
        lease_ms,
        max_attempts,
    )
}

fn spawn_coordinator_server_at(
    conn: &str,
    certs: &TestCerts,
    listen_addr: SocketAddr,
    lease_ms: u64,
    max_attempts: u32,
) -> (ChildGuard, SocketAddr) {
    let mut child = Command::new(COORDINATOR_BIN)
        .arg("serve")
        .env("FSS_DATABASE_URL", conn)
        .env("FSS_LISTEN_ADDR", listen_addr.to_string())
        .env("FSS_CA_CERT", &certs.ca_cert)
        .env("FSS_SERVER_CERT", &certs.server_cert)
        .env("FSS_SERVER_KEY", &certs.server_key)
        .env("FSS_LEASE_MS", lease_ms.to_string())
        .env("FSS_MAX_ATTEMPTS", max_attempts.to_string())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn foxy-coordinator serve");

    let stdout = child.stdout.take().expect("coordinator stdout piped");
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let mut reader = BufReader::new(stdout);
        let mut line = String::new();
        let res = reader.read_line(&mut line).map(|_| line);
        let _ = tx.send(res);
    });

    let mut guard = ChildGuard::new("foxy-coordinator", child);
    let line = match rx.recv_timeout(STARTUP_TIMEOUT) {
        Ok(Ok(line)) if !line.trim().is_empty() => line,
        Ok(Ok(_)) => {
            guard.terminate(SHUTDOWN_TIMEOUT);
            let stderr = guard.drain_stderr();
            panic!("coordinator exited before printing bound address; stderr={stderr}");
        }
        Ok(Err(err)) => {
            guard.terminate(SHUTDOWN_TIMEOUT);
            let stderr = guard.drain_stderr();
            panic!("failed reading coordinator bound address ({err}); stderr={stderr}");
        }
        Err(_) => {
            guard.terminate(SHUTDOWN_TIMEOUT);
            let stderr = guard.drain_stderr();
            panic!("timed out waiting for coordinator bound address; stderr={stderr}");
        }
    };

    let addr: SocketAddr = line
        .trim()
        .parse()
        .unwrap_or_else(|err| panic!("invalid coordinator bound address {line:?}: {err}"));
    (guard, addr)
}

fn spawn_worker(
    addr: SocketAddr,
    worker_id: &str,
    ca_cert: &Path,
    client_cert: &Path,
    client_key: &Path,
) -> ChildGuard {
    spawn_worker_with_mode(addr, worker_id, ca_cert, client_cert, client_key, false)
}

fn spawn_worker_with_mode(
    addr: SocketAddr,
    worker_id: &str,
    ca_cert: &Path,
    client_cert: &Path,
    client_key: &Path,
    once: bool,
) -> ChildGuard {
    let mut cmd = Command::new(WORKER_BIN);
    // Clear inherited environment so FSS_DATABASE_URL, FSS_INDEX_STORE_*,
    // PG*, and any ambient credentials never reach worker processes.
    cmd.env_clear()
        .env("FSS_COORDINATOR_URL", format!("https://{addr}"))
        .env("FSS_WORKER_ID", worker_id)
        .env("FSS_CA_CERT", ca_cert)
        .env("FSS_CLIENT_CERT", client_cert)
        .env("FSS_CLIENT_KEY", client_key)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    if once {
        cmd.env("FSS_WORKER_ONCE", "1");
    }
    let child = cmd.spawn().expect("spawn foxy-worker");
    ChildGuard::new("foxy-worker", child)
}

fn run_submit_cli(conn: &str, job_id: &str, revision: &str, priority: i32, problem: &Problem) -> (ExitStatus, String) {
    let payload = serde_json::to_vec(problem).expect("serialize problem JSON");
    let mut child = Command::new(COORDINATOR_BIN)
        .args(["submit", job_id, revision, &priority.to_string()])
        .env("FSS_DATABASE_URL", conn)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn foxy-coordinator submit");
    child
        .stdin
        .take()
        .expect("stdin piped")
        .write_all(&payload)
        .expect("write problem JSON");
    let output = child.wait_with_output().expect("wait submit");
    (output.status, String::from_utf8_lossy(&output.stderr).into_owned())
}

fn run_status_cli(conn: &str, job_id: &str) -> JobSummary {
    let output = Command::new(COORDINATOR_BIN)
        .args(["status", job_id])
        .env("FSS_DATABASE_URL", conn)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("run foxy-coordinator status");
    assert!(
        output.status.success(),
        "status CLI failed ({}): {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap_or_else(|err| {
        panic!(
            "invalid status JSON ({err}): {}",
            String::from_utf8_lossy(&output.stdout)
        )
    })
}

fn run_cancel_cli(conn: &str, job_id: &str) -> (ExitStatus, String) {
    let output = Command::new(COORDINATOR_BIN)
        .args(["cancel", job_id])
        .env("FSS_DATABASE_URL", conn)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("run foxy-coordinator cancel");
    (output.status, String::from_utf8_lossy(&output.stderr).into_owned())
}

fn cert_der_sha256(pem_path: &Path) -> String {
    let output = Command::new("openssl")
        .args(["x509", "-in"])
        .arg(pem_path)
        .args(["-outform", "DER"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("convert PEM cert to DER via openssl");
    assert!(
        output.status.success(),
        "openssl x509 -outform DER failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    compute_rpc::sha256_hex(&output.stdout)
}

/// Tractable problem with negatively correlated tiers (so B&B explores well
/// past multiple 333ms heartbeats at min 1000ms TTL) and symmetric tied
/// candidates (so tie-breaking on lexicographical IDs is exercised).
fn tractable_tied_problem() -> Problem {
    let slots = 7;
    let mut candidates = Vec::new();
    let pairs = 11usize;
    for p in 0..pairs {
        let tier = (p % 7) as u64;
        let fee = 1_000_000 + tier * 250_000;
        let weekly = 25_000 + tier * 6_000;
        let club = p % 4 == 0;
        let assoc = p % 2 == 0;
        let scores: Vec<Option<i32>> = (0..slots)
            .map(|s| {
                let base = 70 + (tier as i32) * 3;
                let spread = (((p * 11 + s * 17) % 5) as i32) - 2;
                Some(base + spread)
            })
            .collect();
        // Two identical candidates per pair create exact optimal ties.
        for copy in 0..2 {
            candidates.push(Candidate {
                id: 3000 + (p as u64) * 10 + copy,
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

fn hard_problem(slots: usize, candidates: usize) -> Problem {
    let cands = (0..candidates)
        .map(|i| {
            let idx = i as u64;
            let tier = idx % 7;
            Candidate {
                id: 2000 + idx,
                fee_cents: Some(1_000_000 + tier * 250_000),
                weekly_cents: Some(25_000 + tier * 6_000),
                club_trained: Some(i % 4 == 0),
                association_trained: Some(i % 2 == 0),
                scores: (0..slots)
                    .map(|s| {
                        let base = 70 + (tier as i32) * 3;
                        let spread = (((i * 11 + s * 17) % 5) as i32) - 2;
                        Some(base + spread)
                    })
                    .collect(),
            }
        })
        .collect();
    Problem {
        slots,
        candidates: cands,
        fee_cap: (slots as u64) * 1_650_000,
        weekly_cap: (slots as u64) * 41_000,
        min_club: 1.min(slots),
        min_association: 2.min(slots),
    }
}

#[test]
fn two_workers_share_tied_problem_and_match_serial_and_status_cli() {
    let Some(conn) = connection_string() else {
        return;
    };
    reset_scheduler_tables(&conn);

    let certs = tls::generate_test_certs();
    let (worker2_cert, worker2_key) = certs.issue_client_cert("worker-2", "worker2");
    let expected_fp1 = cert_der_sha256(&certs.client_cert);
    let expected_fp2 = cert_der_sha256(&worker2_cert);
    assert_ne!(expected_fp1, expected_fp2);

    let problem = tractable_tied_problem();
    let serial_start = Instant::now();
    let expected = optimizer::solve(&problem).expect("serial solve");
    let serial_elapsed = serial_start.elapsed();
    assert!(
        expected.best.is_some(),
        "tractable tied problem must be feasible"
    );
    assert!(
        serial_elapsed > Duration::from_millis(333),
        "problem solved in {serial_elapsed:?}; expected well over 333ms min-TTL heartbeat"
    );

    let (mut coord, addr) = spawn_coordinator_server(&conn, &certs, 1_000, 4);
    let job_id = "job-shared-tied";
    let (submit_status, submit_err) = run_submit_cli(&conn, job_id, "rev-0001", 5, &problem);
    assert!(
        submit_status.success(),
        "submit CLI failed ({submit_status}): {submit_err}"
    );

    // Spawn two real worker binaries with distinct mTLS certs and NO DSN.
    let mut w1 = spawn_worker(
        addr,
        "worker-1",
        &certs.ca_cert,
        &certs.client_cert,
        &certs.client_key,
    );
    let mut w2 = spawn_worker(
        addr,
        "worker-2",
        &certs.ca_cert,
        &worker2_cert,
        &worker2_key,
    );

    let mut observer = db_client(&conn);
    let mut observed_worker_sessions: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut observed_worker_tasks: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut observed_simultaneous_pair = false;

    let deadline = Instant::now() + JOB_TIMEOUT;
    let final_status = loop {
        let rows = observer
            .query(
                "SELECT t.task_id, t.session_id, s.worker_id
                 FROM foxy_scout.scheduler_task t
                 JOIN foxy_scout.scheduler_session s ON s.session_id = t.session_id
                 WHERE t.job_id = $1 AND t.status = 'leased'",
                &[&job_id],
            )
            .expect("query leased tasks");

        let mut active_workers = BTreeSet::new();
        let mut active_tasks = BTreeSet::new();
        for row in &rows {
            let task_id: String = row.get(0);
            let session_id: String = row.get(1);
            let worker_id: String = row.get(2);
            observed_worker_sessions
                .entry(worker_id.clone())
                .or_default()
                .insert(session_id);
            observed_worker_tasks
                .entry(worker_id.clone())
                .or_default()
                .insert(task_id.clone());
            active_workers.insert(worker_id);
            active_tasks.insert(task_id);
        }
        if active_workers.len() >= 2 && active_tasks.len() >= 2 {
            observed_simultaneous_pair = true;
        }

        let job_status: String = observer
            .query_one(
                "SELECT status FROM foxy_scout.scheduler_job WHERE job_id = $1",
                &[&job_id],
            )
            .expect("query job status")
            .get(0);
        if matches!(job_status.as_str(), "done" | "failed" | "cancelled") {
            break job_status;
        }

        if Instant::now() >= deadline {
            w1.terminate(SHUTDOWN_TIMEOUT);
            w2.terminate(SHUTDOWN_TIMEOUT);
            coord.terminate(SHUTDOWN_TIMEOUT);
            panic!(
                "timed out waiting for job completion (status={job_status}, \
                 workers={observed_worker_tasks:?}, coord_err={}, w1_err={}, w2_err={})",
                coord.drain_stderr(),
                w1.drain_stderr(),
                w2.drain_stderr()
            );
        }
        thread::sleep(Duration::from_millis(15));
    };

    let summary = run_status_cli(&conn, job_id);

    // Verify bound worker cert fingerprints come from actual leaf cert DER.
    let worker_fps: BTreeMap<String, String> = observer
        .query(
            "SELECT worker_id, cert_fingerprint FROM foxy_scout.scheduler_worker ORDER BY worker_id",
            &[],
        )
        .expect("query scheduler_worker")
        .into_iter()
        .map(|row| (row.get(0), row.get(1)))
        .collect();

    let done_tasks: i64 = observer
        .query_one(
            "SELECT count(*) FROM foxy_scout.scheduler_task WHERE job_id = $1 AND status = 'done'",
            &[&job_id],
        )
        .expect("count done tasks")
        .get(0);

    // Clean shutdown of all spawned processes.
    w1.terminate(SHUTDOWN_TIMEOUT);
    w2.terminate(SHUTDOWN_TIMEOUT);
    coord.terminate(SHUTDOWN_TIMEOUT);

    assert_eq!(final_status, "done", "job must complete normally");
    assert_eq!(summary.job_id, job_id);
    assert_eq!(summary.status, "optimal");
    assert_eq!(
        summary.best, expected.best,
        "cluster optimal solution (IDs and score) must match serial"
    );
    assert_eq!(summary.upper_bound, expected.best.as_ref().map(|s| s.score));
    assert!(done_tasks >= 2, "expected multiple completed split tasks, got {done_tasks}");
    assert!(summary.done >= 2, "status CLI must report >= 2 done tasks, got {}", summary.done);
    assert_eq!(summary.queued, 0);
    assert_eq!(summary.leased, 0);

    assert_eq!(
        observed_worker_tasks.len(),
        2,
        "both workers must lease branches of the same job; observed={observed_worker_tasks:?}"
    );
    assert_eq!(
        observed_worker_sessions.len(),
        2,
        "both workers must have distinct sessions; observed={observed_worker_sessions:?}"
    );
    let all_leased_tasks: BTreeSet<&String> = observed_worker_tasks
        .values()
        .flat_map(|s| s.iter())
        .collect();
    assert!(
        all_leased_tasks.len() >= 2,
        "expected >= 2 distinct leased task IDs across workers; observed={observed_worker_tasks:?}"
    );
    assert!(
        observed_simultaneous_pair,
        "expected both workers to hold leases on different branches of the same job simultaneously; observed={observed_worker_tasks:?}"
    );

    assert_eq!(worker_fps.get("worker-1"), Some(&expected_fp1));
    assert_eq!(worker_fps.get("worker-2"), Some(&expected_fp2));
}

#[test]
fn active_cancellation_stops_workers_without_premature_completion() {
    let Some(conn) = connection_string() else {
        return;
    };
    reset_scheduler_tables(&conn);

    let certs = tls::generate_test_certs();
    let (worker2_cert, worker2_key) = certs.issue_client_cert("worker-2", "worker2-cancel");
    let (mut coord, addr) = spawn_coordinator_server(&conn, &certs, 1_000, 4);

    let problem = hard_problem(8, 28);
    let job_id = "job-active-cancel";
    let (submit_status, submit_err) = run_submit_cli(&conn, job_id, "rev-0001", 1, &problem);
    assert!(
        submit_status.success(),
        "submit CLI failed ({submit_status}): {submit_err}"
    );

    let mut w1 = spawn_worker(
        addr,
        "worker-c1",
        &certs.ca_cert,
        &certs.client_cert,
        &certs.client_key,
    );
    let mut w2 = spawn_worker(
        addr,
        "worker-c2",
        &certs.ca_cert,
        &worker2_cert,
        &worker2_key,
    );

    let mut observer = db_client(&conn);
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let row = observer
            .query_one(
                "SELECT j.status,
                        count(t.task_id) FILTER (WHERE t.status = 'leased'),
                        COALESCE(max(t.nodes), 0)
                 FROM foxy_scout.scheduler_job j
                 LEFT JOIN foxy_scout.scheduler_task t ON t.job_id = j.job_id
                 WHERE j.job_id = $1
                 GROUP BY j.status",
                &[&job_id],
            )
            .expect("query active job progress");
        let status: String = row.get(0);
        let leased: i64 = row.get(1);
        let nodes: i64 = row.get(2);
        if status == "running" && leased >= 1 && nodes > 0 {
            break;
        }
        if Instant::now() >= deadline {
            w1.terminate(SHUTDOWN_TIMEOUT);
            w2.terminate(SHUTDOWN_TIMEOUT);
            coord.terminate(SHUTDOWN_TIMEOUT);
            panic!(
                "timed out waiting for active work before cancel (status={status}, leased={leased}, nodes={nodes})"
            );
        }
        thread::sleep(Duration::from_millis(25));
    }

    let (cancel_status, cancel_err) = run_cancel_cli(&conn, job_id);
    assert!(
        cancel_status.success(),
        "cancel CLI failed ({cancel_status}): {cancel_err}"
    );
    // Idempotent repeat cancel must succeed.
    let (cancel2_status, cancel2_err) = run_cancel_cli(&conn, job_id);
    assert!(
        cancel2_status.success(),
        "idempotent cancel CLI failed ({cancel2_status}): {cancel2_err}"
    );

    // Wait past two min-TTL heartbeats so workers observe cancellation.
    thread::sleep(Duration::from_millis(800));

    let summary = run_status_cli(&conn, job_id);
    let task_counts = observer
        .query_one(
            "SELECT count(*) FILTER (WHERE status = 'done'),
                    count(*) FILTER (WHERE status = 'leased'),
                    count(*) FILTER (WHERE status = 'queued'),
                    count(*) FILTER (WHERE status = 'cancelled')
             FROM foxy_scout.scheduler_task
             WHERE job_id = $1",
            &[&job_id],
        )
        .expect("query cancelled task counts");
    let done: i64 = task_counts.get(0);
    let leased: i64 = task_counts.get(1);
    let queued: i64 = task_counts.get(2);
    let cancelled: i64 = task_counts.get(3);

    w1.terminate(SHUTDOWN_TIMEOUT);
    w2.terminate(SHUTDOWN_TIMEOUT);
    coord.terminate(SHUTDOWN_TIMEOUT);

    assert_eq!(summary.status, "cancelled");
    assert_eq!(summary.upper_bound, None);
    assert_eq!(summary.done, 0);
    assert_eq!(summary.leased, 0);
    assert_eq!(summary.queued, 0);
    assert_eq!(done, 0, "cancelled job must never complete prematurely");
    assert_eq!(leased, 0);
    assert_eq!(queued, 0);
    assert!(cancelled >= 1, "expected cancelled task rows");
}

#[test]
fn cli_fails_closed_on_invalid_options_and_rejects_untrusted_worker() {
    let Some(conn) = connection_string() else {
        return;
    };
    reset_scheduler_tables(&conn);

    // Remote DSN rejected without leaking embedded password.
    let bad_dsn = Command::new(COORDINATOR_BIN)
        .args(["status", "job-1"])
        .env(
            "FSS_DATABASE_URL",
            "postgresql://user:supersecret@db.example.com:5432/postgres",
        )
        .output()
        .expect("run coordinator with remote DSN");
    assert!(!bad_dsn.status.success());
    let stderr = String::from_utf8_lossy(&bad_dsn.stderr);
    assert!(!stderr.contains("supersecret"), "stderr leaked DSN secret: {stderr}");

    // Unknown subcommand rejected.
    let bad_cmd = Command::new(COORDINATOR_BIN)
        .arg("bogus")
        .env("FSS_DATABASE_URL", &conn)
        .output()
        .expect("run coordinator with invalid subcommand");
    assert!(!bad_cmd.status.success());

    // Invalid problem JSON rejected.
    let mut bad_submit = Command::new(COORDINATOR_BIN)
        .args(["submit", "job-bad-json", "rev-1", "1"])
        .env("FSS_DATABASE_URL", &conn)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn bad submit");
    bad_submit
        .stdin
        .take()
        .unwrap()
        .write_all(b"{not-json")
        .unwrap();
    let bad_submit_out = bad_submit.wait_with_output().unwrap();
    assert!(!bad_submit_out.status.success());

    // Untrusted worker cert rejected by coordinator server (never registered).
    let certs = tls::generate_test_certs();
    let (mut coord, addr) = spawn_coordinator_server(&conn, &certs, 1_000, 4);
    let mut rogue_guard = spawn_worker_with_mode(
        addr,
        "rogue-worker",
        &certs.ca_cert,
        &certs.rogue_client_cert,
        &certs.rogue_client_key,
        true,
    );
    // Give the rogue worker a brief bounded window to fail mTLS handshake.
    let deadline = Instant::now() + Duration::from_secs(5);
    let rogue_exit = loop {
        match rogue_guard.child.as_mut().unwrap().try_wait() {
            Ok(Some(status)) => {
                rogue_guard.child.take();
                break Some(status);
            }
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(25)),
            _ => {
                rogue_guard.terminate(SHUTDOWN_TIMEOUT);
                break None;
            }
        }
    };
    let mut observer = db_client(&conn);
    let rogue_rows: i64 = observer
        .query_one(
            "SELECT count(*) FROM foxy_scout.scheduler_worker WHERE worker_id = 'rogue-worker'",
            &[],
        )
        .expect("query rogue worker")
        .get(0);

    coord.terminate(SHUTDOWN_TIMEOUT);
    assert!(
        rogue_exit.is_some_and(|s| !s.success()),
        "rogue worker must fail mTLS auth, got {rogue_exit:?} (label={})",
        rogue_guard.label()
    );
    assert_eq!(rogue_rows, 0, "rogue worker must never register");
}

#[test]
fn disposable_guard_rejects_missing_marker_and_non_ephemeral_paths() {
    let temp = tempfile::TempDir::new().expect("create temp dir");
    let fake_real = temp.path().join("data");
    std::fs::create_dir_all(&fake_real).expect("create fake data dir");
    let fake_real_str = fake_real.to_string_lossy().into_owned();

    // Missing marker rejected even with a valid temp path.
    assert!(disposable_pg::validate_disposable_inputs(None, Some(&fake_real_str)).is_err());
    assert!(disposable_pg::validate_disposable_inputs(Some("0"), Some(&fake_real_str)).is_err());
    // Missing or empty data dir rejected.
    assert!(disposable_pg::validate_disposable_inputs(Some("1"), None).is_err());
    assert!(disposable_pg::validate_disposable_inputs(Some("1"), Some("  ")).is_err());
    // Relative path rejected.
    assert!(disposable_pg::validate_disposable_inputs(Some("1"), Some("foxy-index-store.abc/data")).is_err());
    // Valid temp directory NOT created by scripts/test_index_store.sh rejected.
    assert!(disposable_pg::validate_disposable_inputs(Some("1"), Some(&fake_real_str)).is_err());

    // Canonical ephemeral path matching harness layout accepted.
    let harness_root = temp.path().join("foxy-index-store.123456");
    let harness_data = harness_root.join("data");
    std::fs::create_dir_all(&harness_data).expect("create harness data dir");
    let canonical = std::fs::canonicalize(&harness_data).expect("canonicalize harness data dir");
    let canonical_str = canonical.to_string_lossy().into_owned();
    assert_eq!(
        disposable_pg::validate_disposable_inputs(Some("1"), Some(&canonical_str)),
        Ok(canonical.clone())
    );

    // Non-canonical symlink pointing to the harness data dir rejected.
    #[cfg(unix)]
    {
        let link = temp.path().join("link-data");
        std::os::unix::fs::symlink(&canonical, &link).expect("create symlink");
        let link_str = link.to_string_lossy().into_owned();
        assert!(disposable_pg::validate_disposable_inputs(Some("1"), Some(&link_str)).is_err());
    }
}

#[test]
fn worker_abrupt_kill_recovers_checkpoint_and_matches_serial() {
    let Some(conn) = connection_string() else {
        return;
    };
    reset_scheduler_tables(&conn);

    let certs = tls::generate_test_certs();
    let (worker_b_cert, worker_b_key) = certs.issue_client_cert("worker-b", "worker-b");
    let expected_fp_a = cert_der_sha256(&certs.client_cert);
    let expected_fp_b = cert_der_sha256(&worker_b_cert);
    assert_ne!(expected_fp_a, expected_fp_b);

    let problem = tractable_tied_problem();
    let serial_start = Instant::now();
    let expected = optimizer::solve(&problem).expect("serial solve");
    let serial_elapsed = serial_start.elapsed();
    assert!(expected.best.is_some(), "tied fixture must be feasible");
    assert!(
        serial_elapsed > Duration::from_millis(500),
        "expected fixture to run long enough for incomplete durable checkpoints, got {serial_elapsed:?}"
    );

    let (mut coord, addr) = spawn_coordinator_server(&conn, &certs, 1_000, 4);
    let job_id = "job-worker-crash-recovery";
    let (submit_status, submit_err) = run_submit_cli(&conn, job_id, "rev-0001", 5, &problem);
    assert!(
        submit_status.success(),
        "submit CLI failed ({submit_status}): {submit_err}"
    );

    // Start ONLY worker A — no preexisting second worker to trigger split.
    let mut worker_a = spawn_worker(
        addr,
        "worker-a",
        &certs.ca_cert,
        &certs.client_cert,
        &certs.client_key,
    );

    let mut observer = db_client(&conn);
    let wait_cp_deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let row = observer
            .query_one(
                "SELECT j.status,
                        t.task_id,
                        t.status,
                        t.checkpoint_nodes,
                        COALESCE(s.worker_id, ''),
                        (SELECT count(*) FROM foxy_scout.scheduler_task WHERE job_id = $1)
                 FROM foxy_scout.scheduler_job j
                 JOIN foxy_scout.scheduler_task t ON t.job_id = j.job_id
                 LEFT JOIN foxy_scout.scheduler_session s ON s.session_id = t.session_id
                 WHERE j.job_id = $1
                 LIMIT 1",
                &[&job_id],
            )
            .expect("poll worker A checkpoint progress");
        let job_status: String = row.get(0);
        let task_status: String = row.get(2);
        let cp_nodes: i64 = row.get(3);
        let worker_id: String = row.get(4);
        let task_count: i64 = row.get(5);
        assert_eq!(task_count, 1, "unsplit single-worker job must have 1 task");

        if job_status == "running" && task_status == "leased" && worker_id == "worker-a" && cp_nodes > 0 {
            break;
        }
        if matches!(job_status.as_str(), "done" | "failed" | "cancelled")
            || Instant::now() >= wait_cp_deadline
        {
            worker_a.terminate(SHUTDOWN_TIMEOUT);
            coord.terminate(SHUTDOWN_TIMEOUT);
            panic!(
                "worker A did not reach nonzero incomplete checkpoint before finish/timeout \
                 (job_status={job_status}, task_status={task_status}, cp_nodes={cp_nodes}, \
                  worker_id={worker_id}, serial_elapsed={serial_elapsed:?})"
            );
        }
        thread::sleep(Duration::from_millis(10));
    }

    // Abruptly kill ONLY worker A (no graceful shutdown / no SIGTERM).
    let kill_at = Instant::now();
    let kill_status = worker_a.kill_abruptly();
    assert!(
        !kill_status.success(),
        "abruptly killed worker A must not exit cleanly, got {kill_status}"
    );

    // Capture exact frozen durable checkpoint left behind by dead worker A.
    let saved_row = observer
        .query_one(
            "SELECT j.status,
                    t.task_id,
                    t.status,
                    t.generation,
                    t.checkpoint_nodes,
                    t.checkpoint_pruned,
                    t.checkpoint_digest,
                    (SELECT count(*) FROM foxy_scout.scheduler_task WHERE job_id = $1)
             FROM foxy_scout.scheduler_job j
             JOIN foxy_scout.scheduler_task t ON t.job_id = j.job_id
             WHERE j.job_id = $1",
            &[&job_id],
        )
        .expect("read frozen checkpoint after worker A kill");
    let saved_job_status: String = saved_row.get(0);
    let saved_task_id: String = saved_row.get(1);
    let saved_task_status: String = saved_row.get(2);
    let saved_gen: i64 = saved_row.get(3);
    let saved_nodes: i64 = saved_row.get(4);
    let saved_pruned: i64 = saved_row.get(5);
    let saved_cp_digest: String = saved_row.get(6);
    let saved_task_count: i64 = saved_row.get(7);

    assert_eq!(saved_task_count, 1);
    assert_eq!(saved_job_status, "running", "job must still be running after worker A kill");
    assert_ne!(saved_task_status, "done", "task must still be incomplete after worker A kill");
    assert!(saved_nodes > 0, "saved checkpoint_nodes must be > 0");
    assert!(!saved_cp_digest.is_empty(), "saved checkpoint digest must be non-empty");

    // Start distinct worker B with a distinct mTLS certificate. No manual DB clock edits.
    let mut worker_b = spawn_worker(
        addr,
        "worker-b",
        &certs.ca_cert,
        &worker_b_cert,
        &worker_b_key,
    );

    let mut kill_to_new_lease: Option<Duration> = None;
    let mut kill_to_resumed_progress: Option<Duration> = None;
    let mut resumed_gen: Option<i64> = None;
    let mut first_resumed_nodes: Option<i64> = None;

    let deadline = Instant::now() + JOB_TIMEOUT;
    let final_status = loop {
        let row = observer
            .query_one(
                "SELECT j.status,
                        t.task_id,
                        t.status,
                        t.generation,
                        t.checkpoint_nodes,
                        t.checkpoint_pruned,
                        t.checkpoint_digest,
                        COALESCE(s.worker_id, ''),
                        (SELECT count(*) FROM foxy_scout.scheduler_task WHERE job_id = $1)
                 FROM foxy_scout.scheduler_job j
                 JOIN foxy_scout.scheduler_task t ON t.job_id = j.job_id
                 LEFT JOIN foxy_scout.scheduler_session s ON s.session_id = t.session_id
                 WHERE j.job_id = $1",
                &[&job_id],
            )
            .expect("poll recovery progress");
        let job_status: String = row.get(0);
        let task_id: String = row.get(1);
        let task_status: String = row.get(2);
        let gen: i64 = row.get(3);
        let cp_nodes: i64 = row.get(4);
        let cp_pruned: i64 = row.get(5);
        let cp_digest: String = row.get(6);
        let worker_id: String = row.get(7);
        let task_count: i64 = row.get(8);

        assert_eq!(task_count, 1, "unsplit recovery job must never split or duplicate tasks");
        assert_eq!(task_id, saved_task_id, "recovery must reassign the exact same task");
        assert!(
            cp_nodes >= saved_nodes && cp_pruned >= saved_pruned,
            "checkpoint regressed: saved=({saved_nodes}, {saved_pruned}), current=({cp_nodes}, {cp_pruned})"
        );
        if cp_nodes == saved_nodes {
            assert_eq!(
                cp_digest, saved_cp_digest,
                "checkpoint digest changed without advancing nodes"
            );
        }

        if worker_id == "worker-b" {
            if kill_to_new_lease.is_none() && (task_status == "leased" || task_status == "done") {
                assert!(
                    gen > saved_gen,
                    "reassigned task must have higher generation: saved={saved_gen}, current={gen}"
                );
                kill_to_new_lease = Some(kill_at.elapsed());
                resumed_gen = Some(gen);
            }
            if kill_to_resumed_progress.is_none() && cp_nodes > saved_nodes {
                kill_to_resumed_progress = Some(kill_at.elapsed());
                first_resumed_nodes = Some(cp_nodes);
            }
        }

        if matches!(job_status.as_str(), "done" | "failed" | "cancelled") {
            break job_status;
        }
        if Instant::now() >= deadline {
            worker_b.terminate(SHUTDOWN_TIMEOUT);
            coord.terminate(SHUTDOWN_TIMEOUT);
            panic!(
                "timed out waiting for worker B recovery completion (job_status={job_status}, \
                 task_status={task_status}, gen={gen}, cp_nodes={cp_nodes}, worker_id={worker_id}, \
                 coord_err={}, wb_err={})",
                coord.drain_stderr(),
                worker_b.drain_stderr()
            );
        }
        thread::sleep(Duration::from_millis(10));
    };

    let summary = run_status_cli(&conn, job_id);
    let worker_fps: BTreeMap<String, String> = observer
        .query(
            "SELECT worker_id, cert_fingerprint FROM foxy_scout.scheduler_worker ORDER BY worker_id",
            &[],
        )
        .expect("query scheduler_worker")
        .into_iter()
        .map(|row| (row.get(0), row.get(1)))
        .collect();

    worker_b.terminate(SHUTDOWN_TIMEOUT);
    coord.terminate(SHUTDOWN_TIMEOUT);

    let kill_to_new_lease = kill_to_new_lease.expect("must observe reassignment to worker B");
    let kill_to_resumed_progress =
        kill_to_resumed_progress.expect("must observe further durable progress from worker B");
    let resumed_gen = resumed_gen.expect("resumed generation recorded");
    let first_resumed_nodes = first_resumed_nodes.expect("first resumed nodes recorded");

    assert!(kill_to_new_lease <= kill_to_resumed_progress);
    assert!(resumed_gen > saved_gen);
    assert!(first_resumed_nodes > saved_nodes);

    assert_eq!(final_status, "done", "recovered job must complete normally");
    assert_eq!(summary.status, "optimal");
    assert_eq!(
        summary.best, expected.best,
        "recovered optimal solution must match serial"
    );
    assert_eq!(summary.upper_bound, expected.best.as_ref().map(|s| s.score));
    assert_eq!(
        summary.nodes, expected.nodes,
        "unsplit recovered node total must equal serial"
    );
    assert_eq!(
        summary.pruned, expected.pruned,
        "unsplit recovered pruned total must equal serial"
    );
    assert_eq!(summary.done, 1);
    assert_eq!(summary.queued, 0);
    assert_eq!(summary.leased, 0);
    assert_eq!(worker_fps.get("worker-a"), Some(&expected_fp_a));
    assert_eq!(worker_fps.get("worker-b"), Some(&expected_fp_b));

    println!(
        "STAGE10F_TIMING {{\"test\":\"worker_crash_recovery\",\"kill_to_new_lease_ms\":{},\"kill_to_resumed_progress_ms\":{},\"serial_ms\":{},\"saved_gen\":{saved_gen},\"resumed_gen\":{resumed_gen},\"saved_nodes\":{saved_nodes},\"first_resumed_nodes\":{first_resumed_nodes},\"final_nodes\":{},\"final_pruned\":{}}}",
        kill_to_new_lease.as_millis(),
        kill_to_resumed_progress.as_millis(),
        serial_elapsed.as_millis(),
        summary.nodes,
        summary.pruned
    );
}

#[test]
fn coordinator_abrupt_restart_preserves_progress_and_matches_serial() {
    let Some(conn) = connection_string() else {
        return;
    };
    reset_scheduler_tables(&conn);

    let certs = tls::generate_test_certs();
    let problem = tractable_tied_problem();
    let serial_start = Instant::now();
    let expected = optimizer::solve(&problem).expect("serial solve");
    let serial_elapsed = serial_start.elapsed();
    assert!(expected.best.is_some(), "tied fixture must be feasible");
    assert!(
        serial_elapsed > Duration::from_millis(500),
        "expected fixture to run long enough for coordinator restart mid-search, got {serial_elapsed:?}"
    );

    let (mut coord1, addr) = spawn_coordinator_server(&conn, &certs, 1_000, 4);
    let job_id = "job-coord-crash-recovery";
    let (submit_status, submit_err) = run_submit_cli(&conn, job_id, "rev-0001", 5, &problem);
    assert!(
        submit_status.success(),
        "submit CLI failed ({submit_status}): {submit_err}"
    );

    // Worker stays running across coordinator restart and reconnects to the SAME endpoint.
    let mut worker = spawn_worker(
        addr,
        "worker-r1",
        &certs.ca_cert,
        &certs.client_cert,
        &certs.client_key,
    );

    let mut observer = db_client(&conn);
    let wait_cp_deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let row = observer
            .query_one(
                "SELECT j.status,
                        t.status,
                        t.checkpoint_nodes,
                        (SELECT count(*) FROM foxy_scout.scheduler_task WHERE job_id = $1)
                 FROM foxy_scout.scheduler_job j
                 JOIN foxy_scout.scheduler_task t ON t.job_id = j.job_id
                 WHERE j.job_id = $1
                 LIMIT 1",
                &[&job_id],
            )
            .expect("poll durable progress before coordinator kill");
        let job_status: String = row.get(0);
        let task_status: String = row.get(1);
        let cp_nodes: i64 = row.get(2);
        let task_count: i64 = row.get(3);
        assert_eq!(task_count, 1);

        if job_status == "running" && task_status == "leased" && cp_nodes > 0 {
            break;
        }
        if matches!(job_status.as_str(), "done" | "failed" | "cancelled")
            || Instant::now() >= wait_cp_deadline
        {
            worker.terminate(SHUTDOWN_TIMEOUT);
            coord1.terminate(SHUTDOWN_TIMEOUT);
            panic!(
                "job did not reach durable incomplete progress before coordinator kill \
                 (job_status={job_status}, task_status={task_status}, cp_nodes={cp_nodes}, \
                  serial_elapsed={serial_elapsed:?})"
            );
        }
        thread::sleep(Duration::from_millis(10));
    }

    // Abruptly kill coordinator 1 (no graceful shutdown / no SIGTERM).
    let kill_at = Instant::now();
    let kill_status = coord1.kill_abruptly();
    assert!(
        !kill_status.success(),
        "abruptly killed coordinator must not exit cleanly, got {kill_status}"
    );

    // Snapshot durable DB state with no coordinator running.
    let saved_row = observer
        .query_one(
            "SELECT j.status,
                    t.task_id,
                    t.status,
                    t.generation,
                    COALESCE(t.session_id, ''),
                    t.checkpoint_nodes,
                    t.checkpoint_pruned,
                    t.checkpoint_digest,
                    (SELECT count(*) FROM foxy_scout.scheduler_task WHERE job_id = $1),
                    (SELECT count(DISTINCT task_id) FROM foxy_scout.scheduler_task WHERE job_id = $1)
             FROM foxy_scout.scheduler_job j
             JOIN foxy_scout.scheduler_task t ON t.job_id = j.job_id
             WHERE j.job_id = $1",
            &[&job_id],
        )
        .expect("read durable state after coordinator kill");
    let saved_job_status: String = saved_row.get(0);
    let saved_task_id: String = saved_row.get(1);
    let saved_task_status: String = saved_row.get(2);
    let saved_gen: i64 = saved_row.get(3);
    let saved_session_id: String = saved_row.get(4);
    let saved_nodes: i64 = saved_row.get(5);
    let saved_pruned: i64 = saved_row.get(6);
    let saved_cp_digest: String = saved_row.get(7);
    let saved_task_count: i64 = saved_row.get(8);
    let saved_distinct_tasks: i64 = saved_row.get(9);

    assert_eq!(saved_task_count, 1);
    assert_eq!(saved_distinct_tasks, 1);
    assert_eq!(saved_job_status, "running", "job must remain running across coordinator restart");
    assert_ne!(saved_task_status, "done", "job must not be marked done early");
    assert!(!saved_session_id.is_empty(), "active session must be recorded before kill");
    assert!(saved_nodes > 0, "durable checkpoint_nodes must be > 0 before restart");

    // Restart coordinator 2 on the SAME endpoint and SAME disposable PostgreSQL DB.
    // The existing worker process reconnects automatically without restarting.
    let (mut coord2, restarted_addr) = spawn_coordinator_server_at(&conn, &certs, addr, 1_000, 4);
    assert_eq!(restarted_addr, addr, "restarted coordinator must bind the same endpoint");

    let mut kill_to_new_session: Option<Duration> = None;
    let mut kill_to_resumed_progress: Option<Duration> = None;
    let mut resumed_gen: Option<i64> = None;
    let mut first_resumed_nodes: Option<i64> = None;

    let deadline = Instant::now() + JOB_TIMEOUT;
    let final_status = loop {
        let row = observer
            .query_one(
                "SELECT j.status,
                        t.task_id,
                        t.status,
                        t.generation,
                        COALESCE(t.session_id, ''),
                        t.checkpoint_nodes,
                        t.checkpoint_pruned,
                        t.checkpoint_digest,
                        COALESCE(s.worker_id, ''),
                        (SELECT count(*) FROM foxy_scout.scheduler_task WHERE job_id = $1),
                        (SELECT count(DISTINCT task_id) FROM foxy_scout.scheduler_task WHERE job_id = $1)
                 FROM foxy_scout.scheduler_job j
                 JOIN foxy_scout.scheduler_task t ON t.job_id = j.job_id
                 LEFT JOIN foxy_scout.scheduler_session s ON s.session_id = t.session_id
                 WHERE j.job_id = $1",
                &[&job_id],
            )
            .expect("poll progress after coordinator restart");
        let job_status: String = row.get(0);
        let task_id: String = row.get(1);
        let task_status: String = row.get(2);
        let gen: i64 = row.get(3);
        let session_id: String = row.get(4);
        let cp_nodes: i64 = row.get(5);
        let cp_pruned: i64 = row.get(6);
        let cp_digest: String = row.get(7);
        let worker_id: String = row.get(8);
        let task_count: i64 = row.get(9);
        let distinct_tasks: i64 = row.get(10);

        assert_eq!(task_count, 1, "no duplicate tasks allowed across coordinator restart");
        assert_eq!(distinct_tasks, 1);
        assert_eq!(task_id, saved_task_id);
        assert!(
            cp_nodes >= saved_nodes && cp_pruned >= saved_pruned,
            "durable progress lost across coordinator restart: saved=({saved_nodes}, {saved_pruned}), current=({cp_nodes}, {cp_pruned})"
        );
        if cp_nodes == saved_nodes {
            assert_eq!(
                cp_digest, saved_cp_digest,
                "checkpoint digest changed without advancing nodes"
            );
        }

        if worker_id == "worker-r1" && !session_id.is_empty() && session_id != saved_session_id {
            if kill_to_new_session.is_none() && (task_status == "leased" || task_status == "done") {
                assert!(
                    gen > saved_gen,
                    "re-acquired task after reconnect must advance generation: saved={saved_gen}, current={gen}"
                );
                kill_to_new_session = Some(kill_at.elapsed());
                resumed_gen = Some(gen);
            }
            if kill_to_resumed_progress.is_none() && cp_nodes > saved_nodes {
                kill_to_resumed_progress = Some(kill_at.elapsed());
                first_resumed_nodes = Some(cp_nodes);
            }
        }

        if matches!(job_status.as_str(), "done" | "failed" | "cancelled") {
            break job_status;
        }
        if Instant::now() >= deadline {
            worker.terminate(SHUTDOWN_TIMEOUT);
            coord2.terminate(SHUTDOWN_TIMEOUT);
            panic!(
                "timed out waiting for completion after coordinator restart \
                 (job_status={job_status}, task_status={task_status}, gen={gen}, \
                  session_id={session_id}, saved_session_id={saved_session_id}, \
                  cp_nodes={cp_nodes}, coord2_err={}, worker_err={})",
                coord2.drain_stderr(),
                worker.drain_stderr()
            );
        }
        thread::sleep(Duration::from_millis(10));
    };

    let summary = run_status_cli(&conn, job_id);
    worker.terminate(SHUTDOWN_TIMEOUT);
    coord2.terminate(SHUTDOWN_TIMEOUT);

    let kill_to_new_session =
        kill_to_new_session.expect("existing worker must reconnect and open a new session");
    let kill_to_resumed_progress =
        kill_to_resumed_progress.expect("must observe resumed durable progress after restart");
    let resumed_gen = resumed_gen.expect("resumed generation recorded");
    let first_resumed_nodes = first_resumed_nodes.expect("first resumed nodes recorded");

    assert!(kill_to_new_session <= kill_to_resumed_progress);
    assert!(resumed_gen > saved_gen);
    assert!(first_resumed_nodes > saved_nodes);

    assert_eq!(final_status, "done");
    assert_eq!(summary.status, "optimal");
    assert_eq!(summary.best, expected.best);
    assert_eq!(summary.upper_bound, expected.best.as_ref().map(|s| s.score));
    assert_eq!(summary.nodes, expected.nodes);
    assert_eq!(summary.pruned, expected.pruned);
    assert_eq!(summary.done, 1);
    assert_eq!(summary.queued, 0);
    assert_eq!(summary.leased, 0);

    println!(
        "STAGE10F_TIMING {{\"test\":\"coordinator_restart_recovery\",\"mode\":\"same_endpoint_worker_reconnect\",\"kill_to_new_session_ms\":{},\"kill_to_resumed_progress_ms\":{},\"serial_ms\":{},\"saved_gen\":{saved_gen},\"resumed_gen\":{resumed_gen},\"saved_nodes\":{saved_nodes},\"first_resumed_nodes\":{first_resumed_nodes},\"final_nodes\":{},\"final_pruned\":{}}}",
        kill_to_new_session.as_millis(),
        kill_to_resumed_progress.as_millis(),
        serial_elapsed.as_millis(),
        summary.nodes,
        summary.pruned
    );
}

#[test]
fn real_worker_and_coordinator_complete_search_shard_matching_full_scan() {
    let Some(conn) = connection_string() else {
        return;
    };
    reset_scheduler_tables(&conn);
    let certs = tls::generate_test_certs();

    let (mut coord, addr) = spawn_coordinator_server(&conn, &certs, 5_000, 3);
    let mut worker = spawn_worker(
        addr,
        "worker-search-1",
        &certs.ca_cert,
        &certs.client_cert,
        &certs.client_key,
    );

    let mut weights = BTreeMap::new();
    weights.insert("Fin".to_string(), 4);
    weights.insert("OTB".to_string(), 3);
    weights.insert("Pac".to_string(), 2);

    let query = foxy_scout::ranked_search::Query {
        revision: "rev-search-e2e".to_string(),
        role: foxy_scout::scouting::ScoreSpec {
            version: foxy_scout::scouting::SCORE_SPEC_VERSION,
            position: "ST".to_string(),
            min_familiarity: 15,
            weights,
        },
        age_under: Some(26),
        market_under: Some(10_000_000),
        weekly_at_most: Some(100_000),
        usd_per_unit_micros: 1_250_000, // GBP -> USD rate (exact u128 cross-product)
        k: 3,
    };

    let make_player = |id: u64,
                       age: Option<u8>,
                       market: Option<u64>,
                       weekly: Option<u64>,
                       fam: Option<u8>,
                       fin: Option<u8>,
                       otb: Option<u8>,
                       pac: Option<u8>| {
        let mut positions = BTreeMap::new();
        if let Some(f) = fam {
            positions.insert("ST".to_string(), f);
        }
        let mut attributes = BTreeMap::new();
        if let Some(v) = fin {
            attributes.insert("Fin".to_string(), v);
        }
        if let Some(v) = otb {
            attributes.insert("OTB".to_string(), v);
        }
        if let Some(v) = pac {
            attributes.insert("Pac".to_string(), v);
        }
        foxy_scout::scouting::ScoutPlayer {
            id,
            name: format!("Scout {id}"),
            age,
            market_cents: market,
            fee_cents: None,
            weekly_cents: weekly,
            positions,
            attributes,
            trained_clubs: None,
            trained_nations: None,
            save_local: None,
        }
    };

    let players = vec![
        // Rank 1: 18*4 + 17*3 + 16*2 = 155
        make_player(101, Some(23), Some(12_000_000), Some(125_000), Some(20), Some(18), Some(17), Some(16)),
        // Tied score 140 (sorts before 202): 16*4 + 16*3 + 14*2 = 140
        make_player(150, Some(24), Some(12_499_999), Some(120_000), Some(18), Some(16), Some(16), Some(14)),
        // Tied score 140: 14*4 + 16*3 + 18*2 = 140
        make_player(202, Some(22), Some(5_000_000), Some(80_000), Some(15), Some(14), Some(16), Some(18)),
        // Valid but outside top-3 (score 110)
        make_player(303, Some(20), Some(1_000_000), Some(50_000), Some(16), Some(12), Some(12), Some(13)),
        // Excluded: age 26 fails < 26
        make_player(401, Some(26), Some(1_000_000), Some(10_000), Some(20), Some(20), Some(20), Some(20)),
        // Excluded: market 12_500_000 USD equals 10_000_000 GBP (strict <)
        make_player(402, Some(21), Some(12_500_000), Some(10_000), Some(20), Some(20), Some(20), Some(20)),
        // Excluded: weekly 125_001 USD exceeds 100_000 GBP
        make_player(403, Some(21), Some(1_000_000), Some(125_001), Some(20), Some(20), Some(20), Some(20)),
        // Excluded: unknown age / money / attribute / low familiarity
        make_player(404, None, Some(1_000_000), Some(10_000), Some(20), Some(20), Some(20), Some(20)),
        make_player(405, Some(21), None, Some(10_000), Some(20), Some(20), Some(20), Some(20)),
        make_player(406, Some(21), Some(1_000_000), None, Some(20), Some(20), Some(20), Some(20)),
        make_player(407, Some(21), Some(1_000_000), Some(10_000), Some(14), Some(20), Some(20), Some(20)),
        make_player(408, Some(21), Some(1_000_000), Some(10_000), Some(20), Some(20), None, Some(20)),
    ];

    let full_hits = foxy_scout::ranked_search::full_scan(&query, &players).expect("full_scan");
    let expected_digest = foxy_scout::ranked_search::query_digest(&query).expect("query_digest");
    let search_input = compute_rpc::SearchInput {
        query: query.clone(),
        shard: 3,
        players: players.clone(),
    };

    let job_id = "job-search-e2e-1";
    let mut sched = foxy_scout::scheduler::Scheduler::new(db_client(&conn), 5_000, 3)
        .expect("create scheduler");
    sched
        .submit_search(job_id, 10, &search_input)
        .expect("submit search shard");

    let deadline = Instant::now() + JOB_TIMEOUT;
    let final_status = loop {
        let st = sched.search_status(job_id).expect("poll search_status");
        if matches!(st.status.as_str(), "done" | "failed" | "cancelled") {
            break st;
        }
        if Instant::now() >= deadline {
            worker.terminate(SHUTDOWN_TIMEOUT);
            coord.terminate(SHUTDOWN_TIMEOUT);
            panic!(
                "timed out waiting for search shard completion (status={}); coord_err={}, worker_err={}",
                st.status,
                coord.drain_stderr(),
                worker.drain_stderr()
            );
        }
        thread::sleep(Duration::from_millis(20));
    };

    worker.terminate(SHUTDOWN_TIMEOUT);
    coord.terminate(SHUTDOWN_TIMEOUT);

    assert_eq!(final_status.status, "done");
    assert_eq!(final_status.worker_id.as_deref(), Some("worker-search-1"));
    let result = final_status.result.expect("stored ShardResult");
    assert_eq!(result.revision, query.revision);
    assert_eq!(result.query_digest, expected_digest);
    assert_eq!(result.shard, 3);
    assert_eq!(result.scanned, players.len() as u64);
    assert_eq!(result.matched, full_hits.len() as u64);
    assert_eq!(result.hits, full_hits.into_iter().take(query.k).collect::<Vec<_>>());

    // Confirm no checkpoint/incumbent/split tasks and summary rejects search jobs.
    let mut observer = db_client(&conn);
    let row = observer
        .query_one(
            "SELECT count(*),
                    count(*) FILTER (WHERE checkpoint IS NOT NULL OR upper_bound IS NOT NULL)
             FROM foxy_scout.scheduler_task
             WHERE job_id = $1",
            &[&job_id],
        )
        .expect("inspect search task row");
    assert_eq!(row.get::<_, i64>(0), 1);
    assert_eq!(row.get::<_, i64>(1), 0);
    assert!(sched.summary(job_id).is_err());
}

fn run_publish_cli(
    conn: &str,
    career: &str,
    revision: &str,
    parent: &str,
    rows: &[foxy_scout::index_store::IndexedPlayer],
) -> (ExitStatus, String, String) {
    let payload = serde_json::to_vec(rows).expect("serialize IndexedPlayer JSON");
    let mut child = Command::new(COORDINATOR_BIN)
        .args(["publish", career, revision, parent])
        .env("FSS_DATABASE_URL", conn)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn foxy-coordinator publish");
    child
        .stdin
        .take()
        .expect("stdin piped")
        .write_all(&payload)
        .expect("write players JSON");
    let output = child.wait_with_output().expect("wait publish");
    (
        output.status,
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

fn run_search_cli(
    conn: &str,
    career: &str,
    plan: &foxy_scout::distributed_search::SearchPlan,
) -> (ExitStatus, String, String) {
    let payload = serde_json::to_vec(plan).expect("serialize SearchPlan JSON");
    let mut child = Command::new(COORDINATOR_BIN)
        .args(["search", career])
        .env("FSS_DATABASE_URL", conn)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn foxy-coordinator search");
    child
        .stdin
        .take()
        .expect("stdin piped")
        .write_all(&payload)
        .expect("write SearchPlan JSON");
    let output = child.wait_with_output().expect("wait search");
    (
        output.status,
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

fn search_role_spec() -> foxy_scout::scouting::ScoreSpec {
    let mut weights = BTreeMap::new();
    weights.insert("Fin".to_string(), 4);
    weights.insert("OTB".to_string(), 3);
    weights.insert("Pac".to_string(), 2);
    foxy_scout::scouting::ScoreSpec {
        version: foxy_scout::scouting::SCORE_SPEC_VERSION,
        position: "ST".to_string(),
        min_familiarity: 15,
        weights,
    }
}

fn make_scout_player(
    id: u64,
    age: Option<u8>,
    market: Option<u64>,
    weekly: Option<u64>,
    fam: Option<u8>,
    fin: Option<u8>,
    otb: Option<u8>,
    pac: Option<u8>,
) -> foxy_scout::scouting::ScoutPlayer {
    let mut positions = BTreeMap::new();
    if let Some(f) = fam {
        positions.insert("ST".to_string(), f);
    }
    let mut attributes = BTreeMap::new();
    if let Some(v) = fin {
        attributes.insert("Fin".to_string(), v);
    }
    if let Some(v) = otb {
        attributes.insert("OTB".to_string(), v);
    }
    if let Some(v) = pac {
        attributes.insert("Pac".to_string(), v);
    }
    foxy_scout::scouting::ScoutPlayer {
        id,
        name: format!("Player {id}"),
        age,
        market_cents: market,
        fee_cents: None,
        weekly_cents: weekly,
        positions,
        attributes,
        trained_clubs: None,
        trained_nations: None,
        save_local: None,
    }
}

fn make_indexed(player: foxy_scout::scouting::ScoutPlayer) -> foxy_scout::index_store::IndexedPlayer {
    foxy_scout::index_store::IndexedPlayer {
        player,
        my_club: Some(false),
    }
}

fn wait_for_live_search_workers(conn: &str, expected: usize) {
    let mut sched = foxy_scout::scheduler::Scheduler::new(db_client(conn), 5_000, 3)
        .expect("create observer scheduler");
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let count = sched
            .live_compatible_worker_count(
                compute_rpc::proto::Operation::Search,
                foxy_scout::scheduler::SCORE_VERSION,
                None,
            )
            .expect("count live search workers");
        if count >= expected {
            return;
        }
        if Instant::now() >= deadline {
            panic!("timed out waiting for {expected} live search workers (saw {count})");
        }
        thread::sleep(Duration::from_millis(25));
    }
}

fn pin_revision_from_db(
    conn: &str,
    career: &str,
    revision: &str,
) -> std::sync::Arc<foxy_scout::replica::PinnedRevision> {
    let mut client = db_client(conn);
    foxy_scout::index_store::migrate(&mut client).expect("migrate index store");
    let mut replica = foxy_scout::replica::Replica::default();
    replica
        .pin(&mut client, career, revision)
        .expect("pin revision")
}

#[test]
fn distributed_search_two_workers_match_full_scan_and_respect_pinned_revision() {
    let Some(conn) = connection_string() else {
        return;
    };
    reset_scheduler_tables(&conn);

    let career = "career-dist-search-1";
    // Build >4096 players spread across all 64 shards with exact ties and GBP cutoffs.
    let mut rev1_rows = Vec::with_capacity(4_300);
    // High-scoring tied players and explicit boundary cases:
    // Rate 1_250_000 micros => 10_000_000 GBP == 12_500_000 USD, 100_000 GBP == 125_000 USD.
    rev1_rows.push(make_indexed(make_scout_player(
        900_001,
        Some(22),
        Some(12_000_000),
        Some(125_000),
        Some(20),
        Some(19),
        Some(18),
        Some(17), // 76 + 54 + 34 = 164
    )));
    rev1_rows.push(make_indexed(make_scout_player(
        900_002,
        Some(23),
        Some(12_499_999),
        Some(120_000),
        Some(18),
        Some(17),
        Some(18),
        Some(18), // 68 + 54 + 36 = 158 (tie)
    )));
    rev1_rows.push(make_indexed(make_scout_player(
        900_003,
        Some(24),
        Some(10_000_000),
        Some(110_000),
        Some(16),
        Some(18),
        Some(16),
        Some(19), // 72 + 48 + 38 = 158 (tie, higher id)
    )));
    // Excluded boundary cases:
    rev1_rows.push(make_indexed(make_scout_player(
        900_004,
        Some(21),
        Some(12_500_000), // equals £10M cutoff (strict <)
        Some(50_000),
        Some(20),
        Some(20),
        Some(20),
        Some(20),
    )));
    rev1_rows.push(make_indexed(make_scout_player(
        900_005,
        Some(21),
        Some(5_000_000),
        Some(125_001), // exceeds £100k cutoff (<=)
        Some(20),
        Some(20),
        Some(20),
        Some(20),
    )));
    rev1_rows.push(make_indexed(make_scout_player(
        900_006,
        None,
        Some(1_000_000),
        Some(10_000),
        Some(20),
        Some(20),
        Some(20),
        Some(20),
    )));

    for i in 1u64..=4_294u64 {
        let age = Some((18 + (i % 10)) as u8); // mix of <26 and >=26
        let market = Some(1_000_000 + (i % 20) * 800_000);
        let weekly = Some(20_000 + (i % 15) * 9_000);
        let fam = Some((12 + (i % 9)) as u8);
        let fin = Some((6 + (i % 10)) as u8);
        let otb = Some((6 + ((i * 3) % 10)) as u8);
        let pac = Some((6 + ((i * 5) % 10)) as u8);
        rev1_rows.push(make_indexed(make_scout_player(
            i, age, market, weekly, fam, fin, otb, pac,
        )));
    }

    let (pub1_status, _pub1_out, pub1_err) =
        run_publish_cli(&conn, career, "rev-1", "-", &rev1_rows);
    assert!(
        pub1_status.success(),
        "publish rev-1 failed ({pub1_status}): {pub1_err}"
    );

    // Build rev-2 with a brand-new top scorer so pinning rev-1 proves immutability.
    let mut rev2_rows = rev1_rows.clone();
    rev2_rows.push(make_indexed(make_scout_player(
        999_999,
        Some(20),
        Some(1_000_000),
        Some(50_000),
        Some(20),
        Some(20),
        Some(20),
        Some(20), // score 180
    )));
    let (pub2_status, _pub2_out, pub2_err) =
        run_publish_cli(&conn, career, "rev-2", "rev-1", &rev2_rows);
    assert!(
        pub2_status.success(),
        "publish rev-2 failed ({pub2_status}): {pub2_err}"
    );

    // Fail-closed CLI checks.
    let (bad_parent, _, _) = run_publish_cli(&conn, career, "rev-3", "wrong-parent", &rev2_rows);
    assert!(!bad_parent.success(), "stale parent must fail");
    let (bad_career, _, _) = run_publish_cli(&conn, "../bad", "rev-3", "-", &[]);
    assert!(!bad_career.success(), "unsafe career id must fail");

    let certs = tls::generate_test_certs();
    let (w2_cert, w2_key) = certs.issue_client_cert("worker-ds-2", "worker-ds-2");
    let (mut coord, addr) = spawn_coordinator_server(&conn, &certs, 5_000, 3);
    let mut w1 = spawn_worker(
        addr,
        "worker-ds-1",
        &certs.ca_cert,
        &certs.client_cert,
        &certs.client_key,
    );
    let mut w2 = spawn_worker(addr, "worker-ds-2", &certs.ca_cert, &w2_cert, &w2_key);

    wait_for_live_search_workers(&conn, 2);

    let query_rev1 = foxy_scout::ranked_search::Query {
        revision: "rev-1".to_string(),
        role: search_role_spec(),
        age_under: Some(26),
        market_under: Some(10_000_000),
        weekly_at_most: Some(100_000),
        usd_per_unit_micros: 1_250_000,
        k: 5,
    };
    let rev1_players: Vec<_> = rev1_rows.iter().map(|r| r.player.clone()).collect();
    let expected_hits_rev1 =
        foxy_scout::ranked_search::full_scan(&query_rev1, &rev1_players).expect("full_scan rev-1");

    // Search pinned to rev-1 AFTER rev-2 is already the head; Mode::Auto selects Distributed.
    let plan = foxy_scout::distributed_search::SearchPlan {
        request_id: "req-dist-rev1".to_string(),
        query: query_rev1.clone(),
        mode: foxy_scout::distributed_search::Mode::Auto,
        priority: 10,
        deadline_ms: 30_000,
        hedge_ms: 0,
    };
    let (search_status, search_out, search_err) = run_search_cli(&conn, career, &plan);
    w1.terminate(SHUTDOWN_TIMEOUT);
    w2.terminate(SHUTDOWN_TIMEOUT);
    coord.terminate(SHUTDOWN_TIMEOUT);

    assert!(
        search_status.success(),
        "search CLI failed ({search_status}): {search_err}"
    );
    let outcome: foxy_scout::distributed_search::SearchOutcome =
        serde_json::from_str(&search_out).unwrap_or_else(|err| {
            panic!("invalid SearchOutcome JSON ({err}): {search_out}")
        });

    assert_eq!(outcome.mode, foxy_scout::distributed_search::Mode::Distributed);
    assert_eq!(outcome.hedges, 0);
    assert!(outcome.ranking.complete);
    assert!(outcome.ranking.missing.is_empty());
    assert_eq!(outcome.ranking.scanned, rev1_players.len() as u64);
    assert_eq!(outcome.ranking.matched, expected_hits_rev1.len() as u64);
    assert_eq!(
        outcome.ranking.hits,
        expected_hits_rev1
            .into_iter()
            .take(query_rev1.k)
            .collect::<Vec<_>>()
    );
    assert_eq!(outcome.ranking.hits[0].id, 900_001);
    assert_eq!(outcome.ranking.hits[1].id, 900_002);
    assert_eq!(outcome.ranking.hits[2].id, 900_003);
    assert_eq!(outcome.ranking.hits[1].score, outcome.ranking.hits[2].score);
    assert!(
        outcome.workers.contains(&"worker-ds-1".to_string())
            && outcome.workers.contains(&"worker-ds-2".to_string()),
        "both workers must contribute to distributed search; got {:?}",
        outcome.workers
    );
}

#[test]
fn distributed_search_auto_local_and_forced_distributed_rejects_oversized_k() {
    let Some(conn) = connection_string() else {
        return;
    };
    reset_scheduler_tables(&conn);

    let career = "career-auto-local";
    let small_rows: Vec<_> = (1u64..=64u64)
        .map(|i| {
            make_indexed(make_scout_player(
                i,
                Some(21),
                Some(2_000_000),
                Some(40_000),
                Some(20),
                Some((10 + (i % 10)) as u8),
                Some(15),
                Some(15),
            ))
        })
        .collect();
    let (pub_s, _, pub_e) = run_publish_cli(&conn, career, "rev-s", "-", &small_rows);
    assert!(pub_s.success(), "publish small failed: {pub_e}");

    let large_rows: Vec<_> = (1u64..=4_100u64)
        .map(|i| {
            make_indexed(make_scout_player(
                i,
                Some(21),
                Some(2_000_000),
                Some(40_000),
                Some(20),
                Some((10 + (i % 10)) as u8),
                Some(15),
                Some(15),
            ))
        })
        .collect();
    let (pub_l, _, pub_le) = run_publish_cli(&conn, career, "rev-l", "rev-s", &large_rows);
    assert!(pub_l.success(), "publish large failed: {pub_le}");

    let small_query = foxy_scout::ranked_search::Query {
        revision: "rev-s".to_string(),
        role: search_role_spec(),
        age_under: Some(26),
        market_under: Some(10_000_000),
        weekly_at_most: Some(100_000),
        usd_per_unit_micros: 1_000_000,
        k: 5,
    };
    let small_players: Vec<_> = small_rows.iter().map(|r| r.player.clone()).collect();
    let expected_small =
        foxy_scout::ranked_search::full_scan(&small_query, &small_players).unwrap();

    // 1. Auto with small input (<4096) and NO workers chooses local.
    let small_plan = foxy_scout::distributed_search::SearchPlan {
        request_id: "req-auto-small".to_string(),
        query: small_query.clone(),
        mode: foxy_scout::distributed_search::Mode::Auto,
        priority: 0,
        deadline_ms: 5_000,
        hedge_ms: 0,
    };
    let (st, out, err) = run_search_cli(&conn, career, &small_plan);
    assert!(st.success(), "auto small search failed: {err}");
    let outcome: foxy_scout::distributed_search::SearchOutcome =
        serde_json::from_str(&out).unwrap();
    assert_eq!(outcome.mode, foxy_scout::distributed_search::Mode::Local);
    assert!(outcome.workers.is_empty());
    assert!(outcome.ranking.complete);
    assert_eq!(
        outcome.ranking.hits,
        expected_small.into_iter().take(5).collect::<Vec<_>>()
    );

    // 2. Auto with large input (>=4096) and NO workers chooses local.
    let large_query = foxy_scout::ranked_search::Query {
        revision: "rev-l".to_string(),
        k: 10,
        ..small_query.clone()
    };
    let large_plan = foxy_scout::distributed_search::SearchPlan {
        request_id: "req-auto-no-worker".to_string(),
        query: large_query.clone(),
        mode: foxy_scout::distributed_search::Mode::Auto,
        priority: 0,
        deadline_ms: 5_000,
        hedge_ms: 0,
    };
    let (st2, out2, err2) = run_search_cli(&conn, career, &large_plan);
    assert!(st2.success(), "auto large no-worker failed: {err2}");
    let outcome2: foxy_scout::distributed_search::SearchOutcome =
        serde_json::from_str(&out2).unwrap();
    assert_eq!(outcome2.mode, foxy_scout::distributed_search::Mode::Local);
    assert!(outcome2.ranking.complete);
    assert_eq!(outcome2.ranking.scanned, large_rows.len() as u64);

    // 3. Auto with k above wire limit chooses local even with a live worker;
    //    Forced distributed with k above wire limit fails explicitly (no fallback).
    let over_k_query = foxy_scout::ranked_search::Query {
        revision: "rev-l".to_string(),
        k: compute_rpc::MAX_SEARCH_K + 1,
        ..small_query
    };
    let mut sched = foxy_scout::scheduler::Scheduler::new(db_client(&conn), 5_000, 3).unwrap();
    let pinned_large = pin_revision_from_db(&conn, career, "rev-l");
    let auto_over_k = foxy_scout::distributed_search::SearchPlan {
        request_id: "req-auto-over-k".to_string(),
        query: over_k_query.clone(),
        mode: foxy_scout::distributed_search::Mode::Auto,
        priority: 0,
        deadline_ms: 5_000,
        hedge_ms: 0,
    };
    let over_outcome =
        foxy_scout::distributed_search::execute(&mut sched, &pinned_large, &auto_over_k)
            .expect("auto k > MAX_SEARCH_K falls back to local");
    assert_eq!(over_outcome.mode, foxy_scout::distributed_search::Mode::Local);
    assert!(over_outcome.ranking.complete);

    let forced_over_k = foxy_scout::distributed_search::SearchPlan {
        request_id: "req-forced-over-k".to_string(),
        query: over_k_query,
        mode: foxy_scout::distributed_search::Mode::Distributed,
        priority: 0,
        deadline_ms: 5_000,
        hedge_ms: 0,
    };
    let (st3, _, err3) = run_search_cli(&conn, career, &forced_over_k);
    assert!(!st3.success(), "forced distributed with oversized k must fail");
    assert!(
        err3.contains("wire limit"),
        "expected wire limit error, got: {err3}"
    );
}

#[test]
fn distributed_search_timeout_reports_missing_shards_and_cleans_up_tasks() {
    let Some(conn) = connection_string() else {
        return;
    };
    reset_scheduler_tables(&conn);

    let career = "career-timeout";
    // Small set so some shards are nonempty and many shards are empty.
    let rows: Vec<_> = (1u64..=8u64)
        .map(|i| {
            make_indexed(make_scout_player(
                i,
                Some(21),
                Some(1_000_000),
                Some(25_000),
                Some(20),
                Some(16),
                Some(16),
                Some(16),
            ))
        })
        .collect();
    let (pub_s, _, pub_e) = run_publish_cli(&conn, career, "rev-t1", "-", &rows);
    assert!(pub_s.success(), "publish timeout fixture failed: {pub_e}");

    let pinned = pin_revision_from_db(&conn, career, "rev-t1");
    let expected_nonempty: Vec<u16> = pinned
        .manifest
        .partitions
        .iter()
        .filter(|p| p.count > 0)
        .map(|p| p.shard)
        .collect();
    assert!(!expected_nonempty.is_empty());
    assert!(expected_nonempty.len() < usize::from(foxy_scout::index_store::PARTITION_COUNT));

    let plan = foxy_scout::distributed_search::SearchPlan {
        request_id: "req-timeout".to_string(),
        query: foxy_scout::ranked_search::Query {
            revision: "rev-t1".to_string(),
            role: search_role_spec(),
            age_under: Some(26),
            market_under: Some(10_000_000),
            weekly_at_most: Some(100_000),
            usd_per_unit_micros: 1_000_000,
            k: 5,
        },
        mode: foxy_scout::distributed_search::Mode::Distributed,
        priority: 0,
        deadline_ms: 250,
        hedge_ms: 0,
    };

    let mut sched = foxy_scout::scheduler::Scheduler::new(db_client(&conn), 5_000, 3).unwrap();
    let outcome = foxy_scout::distributed_search::execute(&mut sched, &pinned, &plan)
        .expect("timeout returns incomplete ranking");

    assert_eq!(outcome.mode, foxy_scout::distributed_search::Mode::Distributed);
    assert!(!outcome.ranking.complete);
    assert_eq!(outcome.ranking.missing, expected_nonempty);
    assert_eq!(outcome.ranking.scanned, 0);
    assert_eq!(outcome.ranking.matched, 0);
    assert!(outcome.ranking.hits.is_empty());

    // All dispatched search jobs and tasks must be cancelled after timeout cleanup.
    let mut observer = db_client(&conn);
    let counts = observer
        .query_one(
            "SELECT count(*) FILTER (WHERE status IN ('queued', 'running')),
                    count(*) FILTER (WHERE status = 'cancelled')
             FROM foxy_scout.scheduler_job",
            &[],
        )
        .unwrap();
    assert_eq!(counts.get::<_, i64>(0), 0, "no active jobs may remain after timeout");
    assert_eq!(
        counts.get::<_, i64>(1),
        expected_nonempty.len() as i64,
        "all nonempty shard jobs must be cancelled"
    );
    let open_tasks: i64 = observer
        .query_one(
            "SELECT count(*) FROM foxy_scout.scheduler_task WHERE status IN ('queued', 'leased')",
            &[],
        )
        .unwrap()
        .get(0);
    assert_eq!(open_tasks, 0, "no queued or leased tasks may remain after timeout");
}

#[test]
fn distributed_search_hedge_excludes_slow_primary_and_cancels_loser() {
    let Some(conn) = connection_string() else {
        return;
    };
    reset_scheduler_tables(&conn);

    let career = "career-hedge";
    let rows = vec![
        make_indexed(make_scout_player(
            501,
            Some(22),
            Some(3_000_000),
            Some(50_000),
            Some(20),
            Some(18),
            Some(17),
            Some(16),
        )),
        make_indexed(make_scout_player(
            502,
            Some(24),
            Some(4_000_000),
            Some(60_000),
            Some(18),
            Some(15),
            Some(16),
            Some(15),
        )),
    ];
    // Keep only players landing in the same shard so exactly one shard is nonempty.
    let (pub_s, _, pub_e) = run_publish_cli(&conn, career, "rev-h1", "-", &rows[..1]);
    assert!(pub_s.success(), "publish hedge fixture failed: {pub_e}");

    let pinned = pin_revision_from_db(&conn, career, "rev-h1");
    let query = foxy_scout::ranked_search::Query {
        revision: "rev-h1".to_string(),
        role: search_role_spec(),
        age_under: Some(26),
        market_under: Some(10_000_000),
        weekly_at_most: Some(100_000),
        usd_per_unit_micros: 1_000_000,
        k: 3,
    };
    let expected_hits =
        foxy_scout::ranked_search::full_scan(&query, &[rows[0].player.clone()]).unwrap();

    let certs = tls::generate_test_certs();
    let (mut coord, addr) = spawn_coordinator_server(&conn, &certs, 5_000, 3);

    // Register controlled slow test worker with capacity=2 so ONLY excluded_worker_id
    // prevents it from claiming the hedged attempt.
    let slow_worker_id = "slow-worker-1";
    let slow_fp = compute_rpc::sha256_hex(b"controlled-slow-worker-cert");
    let mut slow_sched =
        foxy_scout::scheduler::Scheduler::new(db_client(&conn), 5_000, 3).unwrap();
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
        .unwrap()
        .session_id;

    let plan = foxy_scout::distributed_search::SearchPlan {
        request_id: "req-hedge-1".to_string(),
        query: query.clone(),
        mode: foxy_scout::distributed_search::Mode::Distributed,
        priority: 10,
        deadline_ms: 15_000,
        hedge_ms: 400,
    };

    let exec_conn = conn.clone();
    let exec_pinned = std::sync::Arc::clone(&pinned);
    let exec_plan = plan.clone();
    let exec_handle = thread::spawn(move || {
        let mut sched = foxy_scout::scheduler::Scheduler::new(db_client(&exec_conn), 5_000, 3)
            .expect("create exec scheduler");
        foxy_scout::distributed_search::execute(&mut sched, &exec_pinned, &exec_plan)
    });

    // Controlled slow worker grabs the primary task before any genuine worker starts.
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
            .expect("slow worker acquire primary");
        if let Some(compute_rpc::proto::acquire_response::Outcome::Task(task)) = resp.outcome {
            break task.lease.expect("task lease");
        }
        assert!(
            Instant::now() < acquire_deadline,
            "slow worker did not acquire primary search task"
        );
        thread::sleep(Duration::from_millis(15));
    };

    // Now start genuine worker process to claim the hedged alternate attempt.
    let mut fast_worker = spawn_worker(
        addr,
        "fast-worker-2",
        &certs.ca_cert,
        &certs.client_cert,
        &certs.client_key,
    );

    // Hold primary lease via heartbeats AND repeatedly attempt acquire with capacity=2
    // to confirm excluded_worker_id strictly blocks the slow worker from claiming the hedge.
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
        let acq = slow_sched
            .acquire(
                &slow_fp,
                compute_rpc::proto::AcquireRequest {
                    protocol_version: compute_rpc::PROTOCOL_VERSION,
                    session_id: slow_session.clone(),
                    worker_id: slow_worker_id.to_string(),
                    available_capacity: 2,
                },
            )
            .expect("slow worker probe acquire");
        if let Some(compute_rpc::proto::acquire_response::Outcome::Task(task)) = acq.outcome {
            panic!(
                "excluded slow worker unexpectedly claimed hedge task {:?}",
                task.lease
            );
        }
        assert!(
            Instant::now() < hold_deadline,
            "timed out waiting for hedged search to complete"
        );
        thread::sleep(Duration::from_millis(80));
    }

    let outcome = exec_handle
        .join()
        .expect("exec thread joined")
        .expect("hedged search succeeded");

    // Send one final heartbeat so slow worker observes cancellation of the losing primary.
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
            .expect("final slow worker heartbeat");
        saw_cancel_directive = hb.directives.iter().any(|d| d.cancel);
    }

    fast_worker.terminate(SHUTDOWN_TIMEOUT);
    coord.terminate(SHUTDOWN_TIMEOUT);

    assert_eq!(outcome.mode, foxy_scout::distributed_search::Mode::Distributed);
    assert_eq!(outcome.hedges, 1);
    assert!(outcome.ranking.complete);
    assert!(outcome.ranking.missing.is_empty());
    assert_eq!(outcome.workers, vec!["fast-worker-2".to_string()]);
    assert_eq!(outcome.ranking.scanned, 1);
    assert_eq!(outcome.ranking.matched, expected_hits.len() as u64);
    assert_eq!(outcome.ranking.hits, expected_hits);
    assert!(
        saw_cancel_directive,
        "losing slow primary worker must receive cancel directive"
    );

    let mut observer = db_client(&conn);
    let primary_status: String = observer
        .query_one(
            "SELECT status FROM foxy_scout.scheduler_job WHERE job_id = $1",
            &[&primary_lease.job_id],
        )
        .unwrap()
        .get(0);
    assert_eq!(primary_status, "cancelled");

    let hedge_row = observer
        .query_one(
            "SELECT status, excluded_worker_id FROM foxy_scout.scheduler_job WHERE job_id <> $1",
            &[&primary_lease.job_id],
        )
        .unwrap();
    assert_eq!(hedge_row.get::<_, String>(0), "done");
    assert_eq!(
        hedge_row.get::<_, Option<String>>(1).as_deref(),
        Some(slow_worker_id)
    );
}

// --- Stage 11e: Desktop compute gateway ---

const TEST_SUBPROCESS_CASE_ENV: &str = "FSS_TEST_SUBPROCESS_CASE";
const TEST_SUBPROCESS_SAVE_ENV: &str = "FSS_TEST_SUBPROCESS_SAVE";
const TEST_SUBPROCESS_FM27_ENV: &str = "FSS_TEST_SUBPROCESS_FM27";
const TEST_SUBPROCESS_REV_ENV: &str = "FSS_TEST_SUBPROCESS_REV";
const TEST_SUBPROCESS_JOB_ENV: &str = "FSS_TEST_SUBPROCESS_JOB";
const TEST_SUBPROCESS_CAREER_ENV: &str = "FSS_TEST_SUBPROCESS_CAREER";

fn dc_role() -> foxy_scout::scouting::ScoreSpec {
    foxy_scout::scouting::high_press_433()
        .into_iter()
        .find(|role| role.position == "DC")
        .expect("high_press_433 includes DC")
}

fn copy_synthetic_fixture(dir: &Path, edition: i32) -> std::path::PathBuf {
    let source = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join(format!("../tests/fixtures/fm{edition}-synthetic.fm"));
    let dest = dir.join(format!("fm{edition}-copy.fm"));
    std::fs::copy(source, &dest).expect("copy synthetic fixture");
    dest
}

fn desktop_plan_input(
    save_path: &Path,
    request_id: &str,
    revision: &str,
    time_limit_ms: Option<u64>,
) -> foxy_scout::planner::PlanInput {
    foxy_scout::planner::PlanInput {
        path: save_path.to_string_lossy().into_owned(),
        request_id: request_id.to_string(),
        request: foxy_scout::recruitment::Request {
            career: "career-desktop-test".to_string(),
            revision: revision.to_string(),
            rule: "england-hg".to_string(),
            roles: vec![dc_role()],
            fee_cap: 18_750_000_000,
            weekly_cap: 125_000_000,
            min_club: 0,
            min_association: 0,
            retained: foxy_scout::recruitment::Retained {
                ids: Vec::new(),
                weekly_cents: Some(0),
                club_count: Some(0),
                association_count: Some(0),
            },
            excluded: Vec::new(),
            evidence: Vec::new(),
        },
        priority: 5,
        currency: "GBP".to_string(),
        usd_per_unit_micros: 1_250_000,
        time_limit_ms,
    }
}

fn desktop_ranked_input(
    save_path: &Path,
    career: &str,
    request_id: &str,
    revision: &str,
    mode: foxy_scout::distributed_search::Mode,
    k: usize,
    export_all: bool,
) -> foxy_scout::desktop_compute::RankedInput {
    foxy_scout::desktop_compute::RankedInput {
        path: save_path.to_string_lossy().into_owned(),
        career: career.to_string(),
        plan: foxy_scout::distributed_search::SearchPlan {
            request_id: request_id.to_string(),
            query: foxy_scout::ranked_search::Query {
                revision: revision.to_string(),
                role: dc_role(),
                age_under: None,
                market_under: None,
                weekly_at_most: None,
                usd_per_unit_micros: 1_250_000,
                k,
            },
            mode,
            priority: 10,
            deadline_ms: 15_000,
            hedge_ms: 1_000,
        },
        export_all,
    }
}

fn run_isolated_desktop_case(
    case_name: &str,
    cache_dir: &Path,
    extra_env: &[(&str, &str)],
) -> (ExitStatus, String, String) {
    let exe = std::env::current_exe().expect("current test executable");
    let mut cmd = Command::new(exe);
    cmd.args([
        "--exact",
        "desktop_compute_subprocess_driver",
        "--ignored",
        "--nocapture",
    ]);
    cmd.env_clear();
    for key in ["PATH", "HOME", "TMPDIR", "FSS_READER_PATH"] {
        if let Some(val) = std::env::var_os(key) {
            cmd.env(key, val);
        }
    }
    cmd.env("FSS_CACHE_DIR", cache_dir);
    cmd.env(TEST_SUBPROCESS_CASE_ENV, case_name);
    for (k, v) in extra_env {
        cmd.env(k, v);
    }
    let output = cmd.output().expect("spawn isolated desktop compute subprocess");
    (
        output.status,
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

#[test]
#[ignore]
fn desktop_compute_subprocess_driver() {
    let case = std::env::var(TEST_SUBPROCESS_CASE_ENV).expect("subprocess case");
    match case.as_str() {
        "standalone_without_dsn" => {
            assert!(!foxy_scout::desktop_compute::configured());
            let save = std::path::PathBuf::from(
                std::env::var(TEST_SUBPROCESS_SAVE_ENV).expect("save env"),
            );
            let fm27 = std::path::PathBuf::from(
                std::env::var(TEST_SUBPROCESS_FM27_ENV).expect("fm27 env"),
            );
            let rev = std::env::var(TEST_SUBPROCESS_REV_ENV).expect("rev env");
            let valid_id = "planner-123e4567-e89b-12d3-a456-426614174000";

            // Wrong IDs rejected before config or DB.
            for bad_id in [
                "",
                "req-1",
                "other-123e4567-e89b-12d3-a456-426614174000",
                "planner-not-a-uuid",
                "planner-123E4567-E89B-12D3-A456-426614174000",
                "planner-123e4567-e89b-12d3-a456-426614174000x",
            ] {
                assert!(
                    foxy_scout::desktop_compute::cluster_status(bad_id).is_err(),
                    "cluster_status must reject bad id: {bad_id:?}"
                );
                assert!(
                    foxy_scout::desktop_compute::cluster_cancel(bad_id).is_err(),
                    "cluster_cancel must reject bad id: {bad_id:?}"
                );
                let err = foxy_scout::desktop_compute::submit_cluster(desktop_plan_input(
                    &save, bad_id, &rev, None,
                ))
                .expect_err("submit_cluster must reject bad id");
                assert!(err.contains("planner-"), "unexpected error: {err}");
            }

            // time_limit_ms Some is explicitly rejected.
            let tl_err = foxy_scout::desktop_compute::submit_cluster(desktop_plan_input(
                &save,
                valid_id,
                &rev,
                Some(30_000),
            ))
            .expect_err("time_limit_ms Some must be rejected");
            assert!(tl_err.contains("time_limit_ms"), "unexpected error: {tl_err}");

            // Valid cluster requests fail cleanly without DSN (no silent fallback).
            assert!(foxy_scout::desktop_compute::submit_cluster(desktop_plan_input(
                &save, valid_id, &rev, None
            ))
            .is_err());
            assert!(foxy_scout::desktop_compute::cluster_status(valid_id).is_err());
            assert!(foxy_scout::desktop_compute::cluster_cancel(valid_id).is_err());

            // Distributed ranked search without DSN fails (no silent fallback).
            assert!(foxy_scout::desktop_compute::ranked(desktop_ranked_input(
                &save,
                "career-standalone",
                "search-no-dsn",
                &rev,
                foxy_scout::distributed_search::Mode::Distributed,
                2,
                false,
            ))
            .is_err());

            // export_all is rejected in distributed mode.
            let exp_err = foxy_scout::desktop_compute::ranked(desktop_ranked_input(
                &save,
                "career-standalone",
                "search-export-dist",
                &rev,
                foxy_scout::distributed_search::Mode::Distributed,
                2,
                true,
            ))
            .expect_err("export_all must be rejected outside local mode");
            assert!(
                exp_err.to_lowercase().contains("local"),
                "unexpected export_all error: {exp_err}"
            );

            // Career matching raw save path is rejected.
            let path_career = save.to_string_lossy().into_owned();
            assert!(foxy_scout::desktop_compute::ranked(desktop_ranked_input(
                &save,
                &path_career,
                "search-path-career",
                &rev,
                foxy_scout::distributed_search::Mode::Local,
                2,
                false,
            ))
            .is_err());

            // Local top-K vs full local export.
            let top1 = foxy_scout::desktop_compute::ranked(desktop_ranked_input(
                &save,
                "career-standalone",
                "search-local-top1",
                &rev,
                foxy_scout::distributed_search::Mode::Local,
                1,
                false,
            ))
            .expect("local top-1 search");
            assert_eq!(top1.outcome.mode, foxy_scout::distributed_search::Mode::Local);
            assert!(top1.outcome.ranking.complete);
            assert!(top1.outcome.ranking.missing.is_empty());
            assert_eq!(top1.outcome.ranking.hits.len(), 1);
            assert_eq!(top1.outcome.ranking.scanned, 4);
            assert_eq!(top1.excluded, 0);
            assert!(top1.outcome.ranking.matched >= 1);

            let full = foxy_scout::desktop_compute::ranked(desktop_ranked_input(
                &save,
                "career-standalone",
                "search-local-full",
                &rev,
                foxy_scout::distributed_search::Mode::Local,
                1,
                true,
            ))
            .expect("local export_all search");
            assert_eq!(full.outcome.mode, foxy_scout::distributed_search::Mode::Local);
            assert!(full.outcome.ranking.complete);
            assert_eq!(full.outcome.ranking.hits.len() as u64, full.outcome.ranking.matched);
            assert_eq!(full.outcome.ranking.matched, top1.outcome.ranking.matched);
            assert_eq!(full.outcome.ranking.hits[0], top1.outcome.ranking.hits[0]);

            // Auto without DSN stays offline local.
            let auto_out = foxy_scout::desktop_compute::ranked(desktop_ranked_input(
                &save,
                "career-standalone",
                "search-auto-local",
                &rev,
                foxy_scout::distributed_search::Mode::Auto,
                2,
                false,
            ))
            .expect("auto search without DSN runs locally");
            assert_eq!(auto_out.outcome.mode, foxy_scout::distributed_search::Mode::Local);
            assert!(auto_out.outcome.ranking.complete);

            // Stale revision rejected cleanly before load.
            let stale_err = foxy_scout::desktop_compute::ranked(desktop_ranked_input(
                &save,
                "career-standalone",
                "search-stale",
                "0000000000000000000000000000000000000000000000000000000000000000",
                foxy_scout::distributed_search::Mode::Local,
                2,
                false,
            ))
            .expect_err("stale ranked search must fail");
            assert!(
                stale_err.to_lowercase().contains("reload"),
                "stale error should guide reload: {stale_err}"
            );

            // FM27 with reader warnings still works offline locally.
            let fm27_rev = foxy_scout::storage::fingerprint(&fm27).expect("fm27 fingerprint");
            let fm27_local = foxy_scout::desktop_compute::ranked(desktop_ranked_input(
                &fm27,
                "career-fm27",
                "search-fm27-local",
                &fm27_rev,
                foxy_scout::distributed_search::Mode::Local,
                5,
                false,
            ))
            .expect("fm27 local search succeeds offline");
            assert_eq!(fm27_local.outcome.mode, foxy_scout::distributed_search::Mode::Local);
            assert!(fm27_local.outcome.ranking.complete);
        }
        "invalid_dsn_sanitized" => {
            assert!(foxy_scout::desktop_compute::configured());
            let save = std::path::PathBuf::from(
                std::env::var(TEST_SUBPROCESS_SAVE_ENV).expect("save env"),
            );
            let rev = std::env::var(TEST_SUBPROCESS_REV_ENV).expect("rev env");
            let valid_id = "planner-123e4567-e89b-12d3-a456-426614174000";
            for err in [
                foxy_scout::desktop_compute::submit_cluster(desktop_plan_input(
                    &save, valid_id, &rev, None,
                ))
                .expect_err("invalid dsn submit"),
                foxy_scout::desktop_compute::cluster_status(valid_id)
                    .expect_err("invalid dsn status"),
                foxy_scout::desktop_compute::cluster_cancel(valid_id)
                    .expect_err("invalid dsn cancel"),
                foxy_scout::desktop_compute::ranked(desktop_ranked_input(
                    &save,
                    "career-invalid-dsn",
                    "search-invalid-dsn",
                    &rev,
                    foxy_scout::distributed_search::Mode::Distributed,
                    2,
                    false,
                ))
                .expect_err("invalid dsn ranked"),
            ] {
                assert!(!err.contains("supersecret"), "DSN secret leaked: {err}");
                assert!(!err.contains("db.example.com"), "DSN host leaked: {err}");
            }
        }
        "cluster_submit_status_cancel" => {
            assert!(foxy_scout::desktop_compute::configured());
            let save = std::path::PathBuf::from(
                std::env::var(TEST_SUBPROCESS_SAVE_ENV).expect("save env"),
            );
            let rev = std::env::var(TEST_SUBPROCESS_REV_ENV).expect("rev env");
            let job_id = std::env::var(TEST_SUBPROCESS_JOB_ENV).expect("job env");

            // Stale revision rejected before queueing.
            let stale_err = foxy_scout::desktop_compute::submit_cluster(desktop_plan_input(
                &save,
                &job_id,
                "0000000000000000000000000000000000000000000000000000000000000000",
                None,
            ))
            .expect_err("stale cluster submit must fail");
            assert!(stale_err.to_lowercase().contains("reload"), "unexpected: {stale_err}");

            // Valid submit.
            let submitted = foxy_scout::desktop_compute::submit_cluster(desktop_plan_input(
                &save, &job_id, &rev, None,
            ))
            .expect("cluster submit");
            assert_eq!(submitted.job_id, job_id);
            assert_eq!(submitted.status, "queued");

            // Idempotent resubmit.
            let resubmitted = foxy_scout::desktop_compute::submit_cluster(desktop_plan_input(
                &save, &job_id, &rev, None,
            ))
            .expect("idempotent resubmit");
            assert_eq!(resubmitted.job_id, job_id);

            // Conflict on changed priority.
            let mut changed = desktop_plan_input(&save, &job_id, &rev, None);
            changed.priority = 99;
            assert!(foxy_scout::desktop_compute::submit_cluster(changed).is_err());

            // Status matches.
            let status = foxy_scout::desktop_compute::cluster_status(&job_id)
                .expect("cluster status");
            assert_eq!(status.job_id, job_id);
            assert_eq!(status.status, "queued");

            // Unknown valid UUID errors cleanly.
            let missing_err = foxy_scout::desktop_compute::cluster_status(
                "planner-00000000-0000-4000-8000-000000000099",
            )
            .expect_err("missing cluster job");
            assert!(
                missing_err.to_lowercase().contains("not found"),
                "unexpected missing error: {missing_err}"
            );

            // Cancel and idempotent re-cancel.
            foxy_scout::desktop_compute::cluster_cancel(&job_id).expect("cluster cancel");
            let cancelled = foxy_scout::desktop_compute::cluster_status(&job_id)
                .expect("cancelled status");
            assert_eq!(cancelled.status, "cancelled");
            foxy_scout::desktop_compute::cluster_cancel(&job_id)
                .expect("idempotent cluster cancel");

            // Confirm wrong ID rejected even with DSN configured.
            assert!(foxy_scout::desktop_compute::cluster_status("not-planner-id").is_err());
            assert!(foxy_scout::desktop_compute::cluster_cancel("not-planner-id").is_err());
        }
        "distributed_ranked_local_no_db_write" => {
            let save = std::path::PathBuf::from(
                std::env::var(TEST_SUBPROCESS_SAVE_ENV).expect("save env"),
            );
            let rev = std::env::var(TEST_SUBPROCESS_REV_ENV).expect("rev env");
            let career = std::env::var(TEST_SUBPROCESS_CAREER_ENV).expect("career env");
            let out = foxy_scout::desktop_compute::ranked(desktop_ranked_input(
                &save,
                &career,
                "search-local-with-dsn",
                &rev,
                foxy_scout::distributed_search::Mode::Local,
                2,
                false,
            ))
            .expect("local ranked search with DSN configured");
            assert_eq!(out.outcome.mode, foxy_scout::distributed_search::Mode::Local);
            assert!(out.outcome.ranking.complete);
        }
        "distributed_ranked_partial_rejected" => {
            let fm27 = std::path::PathBuf::from(
                std::env::var(TEST_SUBPROCESS_FM27_ENV).expect("fm27 env"),
            );
            let career = std::env::var(TEST_SUBPROCESS_CAREER_ENV).expect("career env");
            let fm27_rev = foxy_scout::storage::fingerprint(&fm27).expect("fm27 fingerprint");
            let err = foxy_scout::desktop_compute::ranked(desktop_ranked_input(
                &fm27,
                &career,
                "search-fm27-dist",
                &fm27_rev,
                foxy_scout::distributed_search::Mode::Distributed,
                2,
                false,
            ))
            .expect_err("partial reader warning must block distributed complete publish");
            let lower = err.to_lowercase();
            assert!(
                lower.contains("warning") || lower.contains("partial") || lower.contains("incomplete"),
                "unexpected partial reader error: {err}"
            );
        }
        "distributed_ranked_execute" => {
            let save = std::path::PathBuf::from(
                std::env::var(TEST_SUBPROCESS_SAVE_ENV).expect("save env"),
            );
            let rev = std::env::var(TEST_SUBPROCESS_REV_ENV).expect("rev env");
            let career = std::env::var(TEST_SUBPROCESS_CAREER_ENV).expect("career env");
            let out = foxy_scout::desktop_compute::ranked(desktop_ranked_input(
                &save,
                &career,
                "search-dist-fm26",
                &rev,
                foxy_scout::distributed_search::Mode::Distributed,
                2,
                false,
            ))
            .expect("distributed ranked search");
            let json = serde_json::to_string(&out).expect("serialize RankedOutput");
            println!("RANKED_OUTPUT:{json}");
        }
        "distributed_ranked_conflict" => {
            let save = std::path::PathBuf::from(
                std::env::var(TEST_SUBPROCESS_SAVE_ENV).expect("save env"),
            );
            let rev = std::env::var(TEST_SUBPROCESS_REV_ENV).expect("rev env");
            let career = std::env::var(TEST_SUBPROCESS_CAREER_ENV).expect("career env");
            let err = foxy_scout::desktop_compute::ranked(desktop_ranked_input(
                &save,
                &career,
                "search-dist-conflict",
                &rev,
                foxy_scout::distributed_search::Mode::Distributed,
                2,
                false,
            ))
            .expect_err("mismatched existing revision must conflict");
            assert!(
                err.to_lowercase().contains("conflict"),
                "unexpected conflict error: {err}"
            );
        }
        other => panic!("unknown subprocess case: {other}"),
    }
}

#[test]
fn desktop_compute_standalone_without_dsn_and_local_full_vs_top_k() {
    let dir = tempfile::tempdir().unwrap();
    let cache_dir = dir.path().join("cache");
    let save = copy_synthetic_fixture(dir.path(), 26);
    let fm27 = copy_synthetic_fixture(dir.path(), 27);
    let rev = foxy_scout::storage::fingerprint(&save).expect("fm26 fingerprint");

    let (status, stdout, stderr) = run_isolated_desktop_case(
        "standalone_without_dsn",
        &cache_dir,
        &[
            (TEST_SUBPROCESS_SAVE_ENV, save.to_str().unwrap()),
            (TEST_SUBPROCESS_FM27_ENV, fm27.to_str().unwrap()),
            (TEST_SUBPROCESS_REV_ENV, &rev),
        ],
    );
    assert!(
        status.success(),
        "standalone subprocess failed ({status}):\nstdout={stdout}\nstderr={stderr}"
    );

    let (bad_status, bad_stdout, bad_stderr) = run_isolated_desktop_case(
        "invalid_dsn_sanitized",
        &cache_dir,
        &[
            (
                "FSS_DATABASE_URL",
                "postgresql://user:supersecret@db.example.com:5432/postgres",
            ),
            (TEST_SUBPROCESS_SAVE_ENV, save.to_str().unwrap()),
            (TEST_SUBPROCESS_REV_ENV, &rev),
        ],
    );
    assert!(
        bad_status.success(),
        "invalid DSN sanitization subprocess failed ({bad_status}):\nstdout={bad_stdout}\nstderr={bad_stderr}"
    );
}

#[test]
fn desktop_compute_cluster_submit_status_cancel_and_guards() {
    let Some(conn) = connection_string() else {
        return;
    };
    reset_scheduler_tables(&conn);

    let dir = tempfile::tempdir().unwrap();
    let cache_dir = dir.path().join("cache");
    let save = copy_synthetic_fixture(dir.path(), 26);
    let rev = foxy_scout::storage::fingerprint(&save).expect("fm26 fingerprint");
    let job_id = "planner-550e8400-e29b-41d4-a716-446655440000";

    let (status, stdout, stderr) = run_isolated_desktop_case(
        "cluster_submit_status_cancel",
        &cache_dir,
        &[
            ("FSS_DATABASE_URL", &conn),
            ("FSS_LEASE_MS", "5000"),
            ("FSS_MAX_ATTEMPTS", "3"),
            (TEST_SUBPROCESS_SAVE_ENV, save.to_str().unwrap()),
            (TEST_SUBPROCESS_REV_ENV, &rev),
            (TEST_SUBPROCESS_JOB_ENV, job_id),
        ],
    );
    assert!(
        status.success(),
        "cluster submit/status/cancel subprocess failed ({status}):\nstdout={stdout}\nstderr={stderr}"
    );

    // Verify no raw save path was persisted in scheduler_job.
    let mut observer = db_client(&conn);
    let row = observer
        .query_one(
            "SELECT job_id, revision, status FROM foxy_scout.scheduler_job WHERE job_id = $1",
            &[&job_id],
        )
        .expect("scheduler_job row exists");
    let stored_rev: String = row.get(1);
    let stored_status: String = row.get(2);
    assert_eq!(stored_rev, rev);
    assert_eq!(stored_status, "cancelled");
    assert!(!stored_rev.contains(".fm"));
    assert!(!stored_rev.contains('/'));

    // Also verify planner::prepare_submission preserves local validation independently.
    let local_prepared =
        foxy_scout::planner::prepare_submission(desktop_plan_input(&save, "req-local", &rev, Some(5_000)))
            .expect("prepare_submission preserves local time_limit_ms and arbitrary request_id");
    assert_eq!(local_prepared.request_id, "req-local");
    assert_eq!(local_prepared.time_limit_ms, Some(5_000));
}

#[test]
fn desktop_compute_distributed_ranked_search_publish_retry_and_partial_reject() {
    let Some(conn) = connection_string() else {
        return;
    };
    reset_scheduler_tables(&conn);
    {
        let mut client = db_client(&conn);
        foxy_scout::index_store::migrate(&mut client).expect("migrate index store");
        client
            .batch_execute(
                "TRUNCATE foxy_scout.outbox, foxy_scout.head, foxy_scout.revision, foxy_scout.player_blob
                 RESTART IDENTITY CASCADE;",
            )
            .expect("truncate index store tables");
    }

    let dir = tempfile::tempdir().unwrap();
    let cache_dir = dir.path().join("cache");
    let save = copy_synthetic_fixture(dir.path(), 26);
    let fm27 = copy_synthetic_fixture(dir.path(), 27);
    let rev = foxy_scout::storage::fingerprint(&save).expect("fm26 fingerprint");
    let career = "career-dist-11e";

    // Local mode with DSN configured must perform zero DB writes.
    let (local_status, local_stdout, local_stderr) = run_isolated_desktop_case(
        "distributed_ranked_local_no_db_write",
        &cache_dir,
        &[
            ("FSS_DATABASE_URL", &conn),
            (TEST_SUBPROCESS_SAVE_ENV, save.to_str().unwrap()),
            (TEST_SUBPROCESS_REV_ENV, &rev),
            (TEST_SUBPROCESS_CAREER_ENV, career),
        ],
    );
    assert!(
        local_status.success(),
        "local-with-dsn failed ({local_status}):\nstdout={local_stdout}\nstderr={local_stderr}"
    );
    {
        let mut observer = db_client(&conn);
        let head_count: i64 = observer
            .query_one("SELECT count(*) FROM foxy_scout.head", &[])
            .unwrap()
            .get(0);
        let job_count: i64 = observer
            .query_one("SELECT count(*) FROM foxy_scout.scheduler_job", &[])
            .unwrap()
            .get(0);
        assert_eq!(head_count, 0, "local mode must not publish to index_store");
        assert_eq!(job_count, 0, "local mode must not queue scheduler jobs");
    }

    // Partial reader failure (FM27 warnings) must block complete distributed publish.
    let (part_status, part_stdout, part_stderr) = run_isolated_desktop_case(
        "distributed_ranked_partial_rejected",
        &cache_dir,
        &[
            ("FSS_DATABASE_URL", &conn),
            (TEST_SUBPROCESS_FM27_ENV, fm27.to_str().unwrap()),
            (TEST_SUBPROCESS_CAREER_ENV, "career-dist-11e-fm27"),
        ],
    );
    assert!(
        part_status.success(),
        "partial reader reject failed ({part_status}):\nstdout={part_stdout}\nstderr={part_stderr}"
    );
    {
        let mut observer = db_client(&conn);
        let head = foxy_scout::index_store::head(&mut observer, "career-dist-11e-fm27").unwrap();
        assert!(head.is_none(), "partial reader failure must not publish head");
    }

    // Compute expected local reference ranking.
    let snapshot = foxy_scout::storage::load_save(&save, false).expect("load fm26");
    let projected: Vec<foxy_scout::scouting::ScoutPlayer> = snapshot
        .players
        .iter()
        .map(|row| foxy_scout::scouting::project(row).expect("project"))
        .collect();
    let expected_query = foxy_scout::ranked_search::Query {
        revision: rev.clone(),
        role: dc_role(),
        age_under: None,
        market_under: None,
        weekly_at_most: None,
        usd_per_unit_micros: 1_250_000,
        k: 2,
    };
    let expected_hits: Vec<foxy_scout::ranked_search::Hit> =
        foxy_scout::ranked_search::full_scan(&expected_query, &projected)
            .expect("expected full scan")
            .into_iter()
            .take(2)
            .collect();

    // Start ephemeral loopback mTLS coordinator and worker.
    let certs = tls::generate_test_certs();
    let (mut coord, coord_addr) = spawn_coordinator_server(&conn, &certs, 5_000, 3);
    let mut worker = spawn_worker(
        coord_addr,
        "desktop-search-worker-1",
        &certs.ca_cert,
        &certs.client_cert,
        &certs.client_key,
    );
    wait_for_live_search_workers(&conn, 1);

    // First distributed ranked search publishes complete projected rows and executes.
    let (dist_status, dist_stdout, dist_stderr) = run_isolated_desktop_case(
        "distributed_ranked_execute",
        &cache_dir,
        &[
            ("FSS_DATABASE_URL", &conn),
            ("FSS_LEASE_MS", "5000"),
            ("FSS_MAX_ATTEMPTS", "3"),
            (TEST_SUBPROCESS_SAVE_ENV, save.to_str().unwrap()),
            (TEST_SUBPROCESS_REV_ENV, &rev),
            (TEST_SUBPROCESS_CAREER_ENV, career),
        ],
    );
    assert!(
        dist_status.success(),
        "distributed ranked search failed ({dist_status}):\nstdout={dist_stdout}\nstderr={dist_stderr}"
    );
    let out_line = dist_stdout
        .lines()
        .find_map(|line| line.strip_prefix("RANKED_OUTPUT:"))
        .expect("RANKED_OUTPUT line present");
    let first_out: foxy_scout::desktop_compute::RankedOutput =
        serde_json::from_str(out_line).expect("decode RankedOutput");
    assert_eq!(
        first_out.outcome.mode,
        foxy_scout::distributed_search::Mode::Distributed
    );
    assert!(first_out.outcome.ranking.complete);
    assert!(first_out.outcome.ranking.missing.is_empty());
    assert_eq!(first_out.outcome.ranking.hits, expected_hits);
    assert_eq!(first_out.outcome.ranking.scanned, 4);
    assert_eq!(first_out.excluded, 0);

    // Verify published rows preserve unknown my_club values (Some(true), Some(false), None).
    {
        let mut observer = db_client(&conn);
        let head = foxy_scout::index_store::head(&mut observer, career)
            .unwrap()
            .expect("head published");
        assert_eq!(head.revision, rev);
        let mut my_clubs = Vec::new();
        for part in &head.partitions {
            for row in foxy_scout::index_store::read_partition(&mut observer, part).unwrap() {
                my_clubs.push(row.my_club);
            }
        }
        assert_eq!(my_clubs.len(), 4);
        assert!(my_clubs.contains(&Some(true)));
        assert!(my_clubs.contains(&Some(false)));
        assert!(my_clubs.contains(&None));

        // Advance head to a newer revision to verify retry never rolls back head.
        let newer_row = make_indexed(make_scout_player(
            999_999,
            Some(24),
            Some(100),
            Some(10),
            Some(18),
            Some(12),
            Some(12),
            Some(12),
        ));
        foxy_scout::index_store::publish(
            &mut observer,
            career,
            "rev-newer-head",
            Some(&rev),
            &[newer_row],
            true,
        )
        .expect("publish newer head");
    }

    // Retry with older save revision reuses validated historical revision without rolling back head.
    let (retry_status, retry_stdout, retry_stderr) = run_isolated_desktop_case(
        "distributed_ranked_execute",
        &cache_dir,
        &[
            ("FSS_DATABASE_URL", &conn),
            ("FSS_LEASE_MS", "5000"),
            ("FSS_MAX_ATTEMPTS", "3"),
            (TEST_SUBPROCESS_SAVE_ENV, save.to_str().unwrap()),
            (TEST_SUBPROCESS_REV_ENV, &rev),
            (TEST_SUBPROCESS_CAREER_ENV, career),
        ],
    );
    assert!(
        retry_status.success(),
        "retry distributed ranked search failed ({retry_status}):\nstdout={retry_stdout}\nstderr={retry_stderr}"
    );
    let retry_line = retry_stdout
        .lines()
        .find_map(|line| line.strip_prefix("RANKED_OUTPUT:"))
        .expect("retry RANKED_OUTPUT line present");
    let retry_out: foxy_scout::desktop_compute::RankedOutput =
        serde_json::from_str(retry_line).expect("decode retry RankedOutput");
    assert_eq!(retry_out.outcome.ranking.hits, expected_hits);
    {
        let mut observer = db_client(&conn);
        let head = foxy_scout::index_store::head(&mut observer, career)
            .unwrap()
            .expect("head still present");
        assert_eq!(
            head.revision, "rev-newer-head",
            "retrying older published revision must never roll back newer head"
        );
    }

    // Conflict when an already-published revision contains different content.
    let conflict_career = "career-dist-11e-conflict";
    {
        let mut observer = db_client(&conn);
        let different_row = make_indexed(make_scout_player(
            777_777,
            Some(22),
            Some(100),
            Some(10),
            Some(18),
            Some(14),
            Some(14),
            Some(14),
        ));
        foxy_scout::index_store::publish(
            &mut observer,
            conflict_career,
            &rev,
            None,
            &[different_row],
            true,
        )
        .expect("seed conflicting revision");
    }
    let (conflict_status, conflict_stdout, conflict_stderr) = run_isolated_desktop_case(
        "distributed_ranked_conflict",
        &cache_dir,
        &[
            ("FSS_DATABASE_URL", &conn),
            ("FSS_LEASE_MS", "5000"),
            ("FSS_MAX_ATTEMPTS", "3"),
            (TEST_SUBPROCESS_SAVE_ENV, save.to_str().unwrap()),
            (TEST_SUBPROCESS_REV_ENV, &rev),
            (TEST_SUBPROCESS_CAREER_ENV, conflict_career),
        ],
    );
    assert!(
        conflict_status.success(),
        "conflict check failed ({conflict_status}):\nstdout={conflict_stdout}\nstderr={conflict_stderr}"
    );

    worker.terminate(SHUTDOWN_TIMEOUT);
    coord.terminate(SHUTDOWN_TIMEOUT);
}

#[cfg(unix)]
fn direct_child_pids(parent_pid: u32) -> Vec<u32> {
    let output = Command::new("ps")
        .args(["-axo", "pid=,ppid="])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
        .expect("inspect child processes via ps");
    assert!(output.status.success(), "ps exited with {}", output.status);
    let text = String::from_utf8_lossy(&output.stdout);
    let mut children = Vec::new();
    for line in text.lines() {
        let mut parts = line.split_whitespace();
        let (Some(pid_s), Some(ppid_s)) = (parts.next(), parts.next()) else {
            continue;
        };
        if let (Ok(pid), Ok(ppid)) = (pid_s.parse::<u32>(), ppid_s.parse::<u32>()) {
            if ppid == parent_pid {
                children.push(pid);
            }
        }
    }
    children
}

#[cfg(not(unix))]
fn direct_child_pids(_parent_pid: u32) -> Vec<u32> {
    Vec::new()
}

fn spawn_scaler(
    conn: &str,
    coord_addr: SocketAddr,
    certs: &TestCerts,
    instance_id: &str,
    min_workers: usize,
    max_workers: usize,
    idle_cooldown_ms: u64,
) -> (ChildGuard, u32) {
    let mut child = Command::new(SCALER_BIN)
        .env("FSS_DATABASE_URL", conn)
        .env("FSS_COORDINATOR_URL", format!("https://{coord_addr}"))
        .env("FSS_CA_CERT", &certs.ca_cert)
        .env("FSS_CLIENT_CERT", &certs.client_cert)
        .env("FSS_CLIENT_KEY", &certs.client_key)
        .env("FSS_SCALER_ID", instance_id)
        .env("FSS_SCALER_MIN", min_workers.to_string())
        .env("FSS_SCALER_MAX", max_workers.to_string())
        .env("FSS_LEASE_MS", "2000")
        .env("FSS_MAX_ATTEMPTS", "4")
        .env("FSS_SCALER_POLL_MS", "100")
        .env("FSS_SCALER_IDLE_COOLDOWN_MS", idle_cooldown_ms.to_string())
        .env("FSS_SCALER_SCALE_UP_COOLDOWN_MS", "100")
        .env("FSS_SCALER_WARMUP_MS", "1000")
        .env("FSS_SCALER_SHUTDOWN_GRACE_MS", "3000")
        .env("FSS_SCALER_SPLIT_AFTER_MS", "250")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn foxy-scaler");

    let pid = child.id();
    let stdout = child.stdout.take().expect("scaler stdout piped");
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let mut reader = BufReader::new(stdout);
        let mut line = String::new();
        let res = reader.read_line(&mut line).map(|_| line);
        let _ = tx.send(res);
    });

    let mut guard = ChildGuard::new("foxy-scaler", child);
    let line = match rx.recv_timeout(STARTUP_TIMEOUT) {
        Ok(Ok(line)) if line.starts_with("foxy-scaler: ready") => line,
        Ok(Ok(other)) => {
            guard.terminate(SHUTDOWN_TIMEOUT);
            let stderr = guard.drain_stderr();
            panic!("scaler printed unexpected startup line {other:?}; stderr={stderr}");
        }
        Ok(Err(err)) => {
            guard.terminate(SHUTDOWN_TIMEOUT);
            let stderr = guard.drain_stderr();
            panic!("failed reading scaler startup line ({err}); stderr={stderr}");
        }
        Err(_) => {
            guard.terminate(SHUTDOWN_TIMEOUT);
            let stderr = guard.drain_stderr();
            panic!("timed out waiting for scaler ready line; stderr={stderr}");
        }
    };
    let _ = line;
    (guard, pid)
}

fn small_tied_problem() -> Problem {
    let slots = 4;
    let mut candidates = Vec::new();
    for p in 0..5 {
        let tier = (p % 4) as u64;
        let fee = 1_000_000 + tier * 200_000;
        let weekly = 20_000 + tier * 5_000;
        let club = p % 3 == 0;
        let assoc = p % 2 == 0;
        let scores: Vec<Option<i32>> = (0..slots)
            .map(|s| Some(70 + (tier as i32) * 3 + (((p * 7 + s * 13) % 3) as i32)))
            .collect();
        for copy in 0..2 {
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
        fee_cap: (slots as u64) * 1_450_000,
        weekly_cap: (slots as u64) * 32_000,
        min_club: 1,
        min_association: 1,
    }
}

#[test]
fn autoscaler_scales_from_zero_respects_cap_matches_serial_and_drains_cleanly() {
    let Some(conn) = connection_string() else {
        return;
    };
    reset_scheduler_tables(&conn);

    // Fail-closed CLI check: missing FSS_SCALER_MAX and remote DSN leak no secrets.
    let bad_scaler = Command::new(SCALER_BIN)
        .env(
            "FSS_DATABASE_URL",
            "postgresql://user:supersecret@db.example.com:5432/postgres",
        )
        .output()
        .expect("run foxy-scaler with invalid config");
    assert!(!bad_scaler.status.success());
    let bad_stderr = String::from_utf8_lossy(&bad_scaler.stderr);
    assert!(
        !bad_stderr.contains("supersecret"),
        "scaler stderr leaked DSN secret: {bad_stderr}"
    );

    let certs = tls::generate_test_certs();
    let (mut coord, coord_addr) = spawn_coordinator_server(&conn, &certs, 2_000, 4);

    let cap = foxy_scout::autoscale::hard_max_workers().min(2);
    let job_count = cap + 1;
    let problem = small_tied_problem();
    let expected = optimizer::solve(&problem).expect("serial solve");
    assert!(expected.best.is_some(), "small tied problem must be feasible");

    // Queue more jobs than cap before starting the scaler with 0 workers.
    let job_ids: Vec<String> = (0..job_count).map(|i| format!("job-scale-{i}")).collect();
    for (idx, job_id) in job_ids.iter().enumerate() {
        let (status, err) = run_submit_cli(&conn, job_id, "rev-0001", 10 - idx as i32, &problem);
        assert!(status.success(), "submit {job_id} failed ({status}): {err}");
    }

    let instance_id = "test-scaler-12c";
    let (mut scaler, scaler_pid) =
        spawn_scaler(&conn, coord_addr, &certs, instance_id, 0, cap, 500);

    let mut observer = db_client(&conn);
    let deadline = Instant::now() + JOB_TIMEOUT;
    let mut observed_workers: BTreeSet<String> = BTreeSet::new();
    let mut max_live_children = 0usize;
    let prefix = format!("{instance_id}-s");

    loop {
        let live_children = direct_child_pids(scaler_pid);
        max_live_children = max_live_children.max(live_children.len());
        if live_children.len() > cap {
            scaler.terminate(SHUTDOWN_TIMEOUT);
            coord.terminate(SHUTDOWN_TIMEOUT);
            panic!(
                "autoscaler exceeded max cap {cap}: live_children={live_children:?}"
            );
        }

        let worker_rows = observer
            .query(
                "SELECT worker_id FROM foxy_scout.scheduler_worker ORDER BY worker_id",
                &[],
            )
            .expect("query registered workers");
        for row in worker_rows {
            let wid: String = row.get(0);
            if wid.starts_with(&prefix) {
                observed_workers.insert(wid);
            }
        }

        let done_count: i64 = observer
            .query_one(
                "SELECT count(*) FROM foxy_scout.scheduler_job WHERE status = 'done'",
                &[],
            )
            .expect("count done jobs")
            .get(0);
        if done_count == job_count as i64 {
            break;
        }
        if Instant::now() >= deadline {
            let stderr = {
                scaler.terminate(SHUTDOWN_TIMEOUT);
                scaler.drain_stderr()
            };
            let coord_err = {
                coord.terminate(SHUTDOWN_TIMEOUT);
                coord.drain_stderr()
            };
            panic!(
                "timed out waiting for scaled jobs ({done_count}/{job_count} done, \
                 workers={observed_workers:?}, scaler_err={stderr}, coord_err={coord_err})"
            );
        }
        thread::sleep(Duration::from_millis(25));
    }

    // Verify all jobs completed with exact serial-equivalent optimal outcome.
    for job_id in &job_ids {
        let summary = run_status_cli(&conn, job_id);
        assert_eq!(summary.status, "optimal", "job {job_id} must be optimal");
        assert_eq!(
            summary.best, expected.best,
            "job {job_id} best solution must match serial"
        );
    }

    // Verify autoscaler scaled from zero and stayed within cap.
    assert!(
        !observed_workers.is_empty(),
        "autoscaler must spawn at least one worker from zero"
    );
    assert!(
        observed_workers.len() <= cap,
        "autoscaler spawned {} distinct workers exceeding cap {cap}: {observed_workers:?}",
        observed_workers.len()
    );

    // Wait for sustained idle cooldown and confirm owned workers drain back to zero.
    let drain_deadline = Instant::now() + Duration::from_secs(10);
    let mut drained_to_zero = false;
    while Instant::now() < drain_deadline {
        if direct_child_pids(scaler_pid).is_empty() {
            drained_to_zero = true;
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }
    let remaining_before_stop = direct_child_pids(scaler_pid);
    let alive_before_term = scaler
        .child
        .as_mut()
        .expect("scaler handle")
        .try_wait()
        .expect("poll scaler before SIGTERM");
    if alive_before_term.is_some() {
        let stderr = scaler.drain_stderr();
        coord.terminate(SHUTDOWN_TIMEOUT);
        panic!(
            "foxy-scaler exited unexpectedly before SIGTERM: {alive_before_term:?}; stderr={stderr}"
        );
    }
    // Confirm graceful SIGTERM shutdown exits cleanly and leaves no leaked children.
    let exit_status = {
        let mut child = scaler.child.take().expect("scaler handle");
        let mut stderr_pipe = child.stderr.take();
        #[cfg(unix)]
        {
            let _ = Command::new("kill")
                .args(["-TERM", &scaler_pid.to_string()])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
        #[cfg(not(unix))]
        {
            let _ = child.kill();
        }
        let stop_deadline = Instant::now() + SHUTDOWN_TIMEOUT;
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break Some(status),
                Ok(None) if Instant::now() < stop_deadline => {
                    thread::sleep(Duration::from_millis(20));
                }
                _ => {
                    let _ = child.kill();
                    let status = child.wait().ok();
                    break status;
                }
            }
        };
        let mut stderr_text = String::new();
        if let Some(ref mut s) = stderr_pipe {
            let _ = s.read_to_string(&mut stderr_text);
        }
        (status, stderr_text)
    };
    let (exit_status, scaler_stderr) = exit_status;
    let leaked_after_stop = direct_child_pids(scaler_pid);
    coord.terminate(SHUTDOWN_TIMEOUT);

    assert!(
        drained_to_zero,
        "expected autoscaler workers to drain to zero after idle cooldown; remaining={remaining_before_stop:?}, max_live={max_live_children}, stderr={scaler_stderr}"
    );
    #[cfg(unix)]
    assert!(
        exit_status.is_some_and(|s| s.success()),
        "foxy-scaler must exit cleanly on SIGTERM, got {exit_status:?}; stderr={scaler_stderr}"
    );
    assert!(
        leaked_after_stop.is_empty(),
        "no child subprocesses may remain after shutdown: {leaked_after_stop:?}"
    );
}

#[test]
fn worker_drain_file_finishes_active_lease_and_exits_without_new_work() {
    let Some(conn) = connection_string() else {
        return;
    };
    reset_scheduler_tables(&conn);

    let certs = tls::generate_test_certs();
    let (mut coord, coord_addr) = spawn_coordinator_server(&conn, &certs, 2_000, 4);

    let job1_problem = tractable_tied_problem();
    let job2_problem = small_tied_problem();
    let expected = optimizer::solve(&job1_problem).expect("serial solve");
    let drain_dir = tempfile::TempDir::new().expect("create drain temp dir");
    let drain_file = drain_dir.path().join("drain");

    // Pre-open scheduler client so job-drain-2 can be submitted immediately while
    // job-drain-1's active lease row lock is held.
    let mut submitter =
        foxy_scout::scheduler::Scheduler::new(db_client(&conn), 2_000, 4).expect("drain submitter");

    let (s1, e1) = run_submit_cli(&conn, "job-drain-1", "rev-0001", 10, &job1_problem);
    assert!(s1.success(), "submit job-drain-1 failed: {e1}");

    let mut worker_guard = ChildGuard::new(
        "foxy-worker-drain",
        Command::new(WORKER_BIN)
            .env_clear()
            .env("FSS_COORDINATOR_URL", format!("https://{coord_addr}"))
            .env("FSS_WORKER_ID", "worker-drain-test")
            .env("FSS_CA_CERT", &certs.ca_cert)
            .env("FSS_CLIENT_CERT", &certs.client_cert)
            .env("FSS_CLIENT_KEY", &certs.client_key)
            .env("FSS_DRAIN_FILE", &drain_file)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn worker with FSS_DRAIN_FILE"),
    );

    let mut observer = db_client(&conn);
    // Synchronize deterministically against the active lease row lock:
    // once job-drain-1 is actively leased (and locked FOR UPDATE so COMPLETE
    // cannot commit), write the drain marker BEFORE submitting job-drain-2.
    // Because this worker has capacity 1 and holds job-drain-1's active lease
    // continuously across both steps, no in-flight Acquire can steal job-drain-2.
    let lease_deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let mut tx = observer.transaction().expect("begin drain sync tx");
        let rows = tx
            .query(
                "SELECT status FROM foxy_scout.scheduler_task
                 WHERE job_id = 'job-drain-1'
                 ORDER BY task_id
                 FOR UPDATE",
                &[],
            )
            .expect("lock job-drain-1 tasks");
        let leased = rows.iter().filter(|r| r.get::<_, String>(0) == "leased").count();
        let done = rows.iter().filter(|r| r.get::<_, String>(0) == "done").count();
        if done > 0 && leased == 0 {
            let _ = tx.rollback();
            worker_guard.terminate(SHUTDOWN_TIMEOUT);
            coord.terminate(SHUTDOWN_TIMEOUT);
            panic!("job-drain-1 completed before drain marker could be written during active lease");
        }
        if leased > 0 && done == 0 {
            {
                use std::io::Write as _;
                let mut marker = std::fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&drain_file)
                    .expect("create drain marker");
                marker.write_all(b"drain\n").expect("write drain marker");
                marker.sync_all().expect("sync drain marker");
            }
            submitter
                .submit("job-drain-2", "rev-0001", 1, &job2_problem)
                .expect("submit job-drain-2 while job-drain-1 lease is active");
            // job-drain-1's task row lock is released here so completion commits cleanly.
            tx.rollback().expect("release drain sync tx");
            break;
        }
        let _ = tx.rollback();
        if Instant::now() >= lease_deadline {
            worker_guard.terminate(SHUTDOWN_TIMEOUT);
            coord.terminate(SHUTDOWN_TIMEOUT);
            panic!("timed out waiting for worker to lease job-drain-1");
        }
        thread::sleep(Duration::from_millis(15));
    }

    // Wait for worker to exit on its own cleanly.
    let exit_deadline = Instant::now() + JOB_TIMEOUT;
    let worker_exit = loop {
        match worker_guard.child.as_mut().unwrap().try_wait() {
            Ok(Some(status)) => {
                worker_guard.child.take();
                break Some(status);
            }
            Ok(None) if Instant::now() < exit_deadline => thread::sleep(Duration::from_millis(25)),
            _ => {
                worker_guard.terminate(SHUTDOWN_TIMEOUT);
                break None;
            }
        }
    };

    let sum1 = run_status_cli(&conn, "job-drain-1");
    let sum2 = run_status_cli(&conn, "job-drain-2");
    coord.terminate(SHUTDOWN_TIMEOUT);

    assert!(
        worker_exit.is_some_and(|s| s.success()),
        "draining worker must exit cleanly with status 0, got {worker_exit:?}"
    );
    assert_eq!(sum1.status, "optimal", "active lease must finish before exit");
    assert_eq!(sum1.best, expected.best);
    assert_eq!(
        sum2.status, "queued",
        "draining worker must not acquire new work after drain marker"
    );
    assert_eq!(sum2.queued, 1);
}
