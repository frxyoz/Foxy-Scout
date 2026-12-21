#![cfg(feature = "cluster-rpc")]

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use foxy_scout::compute_rpc::{self, proto, SearchInput, PROTOCOL_VERSION};
use foxy_scout::optimizer::{self, Candidate, Engine, Problem};
use foxy_scout::ranked_search::{self, Query};
use foxy_scout::scouting::{self, ScoreSpec, ScoutPlayer};
use foxy_scout::worker::{self, TlsFiles};
use tokio::net::TcpListener;
use tokio::sync::oneshot;
use tokio_stream::wrappers::TcpListenerStream;
use tonic::transport::Server;
use tonic::{Request, Response, Status};

#[path = "support/tls.rs"]
mod tls;
use tls::{generate_test_certs, TestCerts};

const TEST_TIMEOUT: Duration = Duration::from_secs(20);
const WORKER_BIN: &str = env!("CARGO_BIN_EXE_foxy-worker");

struct ChildGuard(Option<Child>);

impl ChildGuard {
    fn new(child: Child) -> Self {
        Self(Some(child))
    }

    fn wait_with_timeout(&mut self, timeout: Duration) -> (ExitStatus, String) {
        let deadline = Instant::now() + timeout;
        loop {
            let child = self.0.as_mut().expect("child already taken");
            match child.try_wait() {
                Ok(Some(status)) => {
                    let mut child = self.0.take().expect("child present");
                    let stderr = read_stderr(&mut child);
                    return (status, stderr);
                }
                Ok(None) => {
                    if Instant::now() >= deadline {
                        let _ = child.kill();
                        let _ = child.wait();
                        let mut child = self.0.take().expect("child present");
                        let stderr = read_stderr(&mut child);
                        panic!("worker child did not exit within {timeout:?}; stderr={stderr}");
                    }
                    std::thread::sleep(Duration::from_millis(25));
                }
                Err(err) => panic!("failed waiting on worker child: {err}"),
            }
        }
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn read_stderr(child: &mut Child) -> String {
    use std::io::Read;
    let mut buf = String::new();
    if let Some(mut stderr) = child.stderr.take() {
        let _ = stderr.read_to_string(&mut buf);
    }
    buf
}

#[derive(Clone, Default)]
struct RecordedState {
    registers: Vec<proto::RegisterRequest>,
    heartbeats: Vec<proto::HeartbeatRequest>,
    acquires: Vec<proto::AcquireRequest>,
    chunk_requests: Vec<proto::FetchChunkRequest>,
    reports: Vec<proto::ReportRequest>,
    task_dispatched: bool,
    active_heartbeats: usize,
    last_seq: Option<u64>,
    split_sent: bool,
    cancel_sent: bool,
}

#[derive(Clone)]
struct CoordinatorConfig {
    session_id: String,
    heartbeat_interval_ms: u64,
    lease_ttl_ms: u64,
    task: Option<proto::Task>,
    object_bytes: Vec<u8>,
    object_sha256: String,
    chunk_cap: usize,
    cancel_after_active_heartbeats: Option<usize>,
    send_split_on_first_active_hb: bool,
    send_split_on_first_active_hb_with_progress: bool,
    cancel_on_split_ack: bool,
    reject_split: bool,
    corrupt_split_ack_seq: bool,
    accepted_capabilities: Vec<i32>,
}

#[derive(Clone)]
struct TestCoordinator {
    cfg: Arc<CoordinatorConfig>,
    state: Arc<Mutex<RecordedState>>,
}

#[tonic::async_trait]
impl proto::coordinator_server::Coordinator for TestCoordinator {
    async fn register(
        &self,
        request: Request<proto::RegisterRequest>,
    ) -> Result<Response<proto::RegisterResponse>, Status> {
        let req = request.into_inner();
        compute_rpc::validate_register_request(&req)?;
        self.state.lock().unwrap().registers.push(req);
        Ok(Response::new(proto::RegisterResponse {
            protocol_version: PROTOCOL_VERSION,
            session_id: self.cfg.session_id.clone(),
            heartbeat_interval_ms: self.cfg.heartbeat_interval_ms,
            accepted_capabilities: self.cfg.accepted_capabilities.clone(),
        }))
    }

    async fn heartbeat(
        &self,
        request: Request<proto::HeartbeatRequest>,
    ) -> Result<Response<proto::HeartbeatResponse>, Status> {
        let req = request.into_inner();
        compute_rpc::validate_heartbeat_request(&req)?;
        let mut directives = Vec::new();
        {
            let mut st = self.state.lock().unwrap();
            let has_active = !req.leases.is_empty();
            if has_active {
                st.active_heartbeats += 1;
            }
            for ls in &req.leases {
                let lease = ls.lease.clone().unwrap();
                let cancel = self
                    .cfg
                    .cancel_after_active_heartbeats
                    .is_some_and(|n| st.active_heartbeats >= n);
                let has_progress = ls.counters.as_ref().is_some_and(|c| c.nodes > 0);
                let split = !st.split_sent
                    && (self.cfg.send_split_on_first_active_hb
                        || (self.cfg.send_split_on_first_active_hb_with_progress && has_progress));
                if split {
                    st.split_sent = true;
                }
                if cancel {
                    st.cancel_sent = true;
                }
                directives.push(proto::LeaseDirective {
                    lease: Some(lease),
                    lease_ttl_ms: self.cfg.lease_ttl_ms,
                    cancel,
                    split,
                    incumbent: None,
                });
            }
            st.heartbeats.push(req);
        }
        Ok(Response::new(proto::HeartbeatResponse {
            protocol_version: PROTOCOL_VERSION,
            heartbeat_interval_ms: self.cfg.heartbeat_interval_ms,
            directives,
        }))
    }

    async fn acquire(
        &self,
        request: Request<proto::AcquireRequest>,
    ) -> Result<Response<proto::AcquireResponse>, Status> {
        let req = request.into_inner();
        compute_rpc::validate_acquire_request(&req)?;
        let mut st = self.state.lock().unwrap();
        st.acquires.push(req);
        let outcome = if !st.task_dispatched {
            if let Some(task) = self.cfg.task.clone() {
                st.task_dispatched = true;
                proto::acquire_response::Outcome::Task(task)
            } else {
                proto::acquire_response::Outcome::IdleBackoffMs(200)
            }
        } else {
            proto::acquire_response::Outcome::IdleBackoffMs(200)
        };
        Ok(Response::new(proto::AcquireResponse {
            protocol_version: PROTOCOL_VERSION,
            outcome: Some(outcome),
        }))
    }

    async fn report(
        &self,
        request: Request<proto::ReportRequest>,
    ) -> Result<Response<proto::ReportResponse>, Status> {
        let req = request.into_inner();
        let mut st = self.state.lock().unwrap();
        compute_rpc::validate_report_request(&req, st.last_seq)?;
        let is_split = req.kind == proto::ReportKind::Split as i32;
        if is_split && self.cfg.reject_split {
            st.reports.push(req);
            return Err(Status::failed_precondition("split rejected"));
        }
        st.last_seq = Some(req.report_seq);
        let lease = req.lease.clone().unwrap();
        let accepted_seq = if is_split && self.cfg.corrupt_split_ack_seq {
            req.report_seq.saturating_add(1)
        } else {
            req.report_seq
        };
        if is_split && self.cfg.cancel_on_split_ack {
            st.cancel_sent = true;
        }
        let cancel = st.cancel_sent;
        st.reports.push(req);
        Ok(Response::new(proto::ReportResponse {
            protocol_version: PROTOCOL_VERSION,
            lease: Some(lease),
            accepted_seq,
            cancel,
        }))
    }

    async fn fetch_chunk(
        &self,
        request: Request<proto::FetchChunkRequest>,
    ) -> Result<Response<proto::FetchChunkResponse>, Status> {
        let req = request.into_inner();
        compute_rpc::validate_fetch_chunk_request(&req)?;
        if req.sha256_hex != self.cfg.object_sha256 {
            return Err(Status::not_found("unknown input object"));
        }
        let total = self.cfg.object_bytes.len() as u64;
        if req.offset >= total {
            return Err(Status::invalid_argument("offset out of range"));
        }
        let start = req.offset as usize;
        let limit = (req.max_bytes as usize).min(self.cfg.chunk_cap.max(1));
        let end = (start + limit).min(self.cfg.object_bytes.len());
        let eof = end == self.cfg.object_bytes.len();
        let data = self.cfg.object_bytes[start..end].to_vec();
        self.state.lock().unwrap().chunk_requests.push(req);
        Ok(Response::new(proto::FetchChunkResponse {
            protocol_version: PROTOCOL_VERSION,
            sha256_hex: self.cfg.object_sha256.clone(),
            offset: start as u64,
            total_length: total,
            data,
            eof,
        }))
    }
}

async fn start_coordinator(
    certs: &TestCerts,
    cfg: CoordinatorConfig,
) -> (
    SocketAddr,
    Arc<Mutex<RecordedState>>,
    oneshot::Sender<()>,
    tokio::task::JoinHandle<()>,
) {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind ephemeral loopback");
    let addr = listener.local_addr().expect("local addr");
    let server_tls = worker::load_server_tls_config(&TlsFiles {
        ca_cert_path: certs.ca_cert.clone(),
        cert_path: certs.server_cert.clone(),
        key_path: certs.server_key.clone(),
    })
    .expect("load server mTLS config");

    let state = Arc::new(Mutex::new(RecordedState::default()));
    let service = TestCoordinator {
        cfg: Arc::new(cfg),
        state: Arc::clone(&state),
    };
    let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
    let incoming = TcpListenerStream::new(listener);

    let handle = tokio::spawn(async move {
        Server::builder()
            .tls_config(server_tls)
            .expect("apply server TLS")
            .add_service(proto::coordinator_server::CoordinatorServer::new(service))
            .serve_with_incoming_shutdown(incoming, async move {
                let _ = shutdown_rx.await;
            })
            .await
            .expect("coordinator serve");
    });

    (addr, state, shutdown_tx, handle)
}

fn spawn_worker(
    addr: SocketAddr,
    worker_id: &str,
    ca_cert: &Path,
    client_cert: &Path,
    client_key: &Path,
) -> ChildGuard {
    let child = Command::new(WORKER_BIN)
        .env("FSS_COORDINATOR_URL", format!("https://{addr}"))
        .env("FSS_WORKER_ID", worker_id)
        .env("FSS_CA_CERT", ca_cert)
        .env("FSS_CLIENT_CERT", client_cert)
        .env("FSS_CLIENT_KEY", client_key)
        .env("FSS_WORKER_ONCE", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn foxy-worker binary");
    ChildGuard::new(child)
}

fn sample_problem(slots: usize, candidates: usize) -> Problem {
    let cands = (0..candidates)
        .map(|i| {
            let idx = i as u64;
            Candidate {
                id: 1000 + idx,
                fee_cents: Some(1_000_000 + (idx % 5) * 250_000),
                weekly_cents: Some(20_000 + (idx % 4) * 5_000),
                club_trained: Some(i % 3 == 0),
                association_trained: Some(i % 2 == 0),
                scores: (0..slots)
                    .map(|s| Some(60 + (((i * 7 + s * 13) % 35) as i32)))
                    .collect(),
            }
        })
        .collect();
    Problem {
        slots,
        candidates: cands,
        fee_cap: (slots as u64) * 1_600_000,
        weekly_cap: (slots as u64) * 32_000,
        min_club: 1.min(slots),
        min_association: 2.min(slots),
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

fn default_cfg(
    session_id: &str,
    heartbeat_interval_ms: u64,
    lease_ttl_ms: u64,
    task: Option<proto::Task>,
    object_bytes: Vec<u8>,
    object_sha256: String,
    chunk_cap: usize,
) -> CoordinatorConfig {
    CoordinatorConfig {
        session_id: session_id.to_string(),
        heartbeat_interval_ms,
        lease_ttl_ms,
        task,
        object_bytes,
        object_sha256,
        chunk_cap,
        cancel_after_active_heartbeats: None,
        send_split_on_first_active_hb: false,
        send_split_on_first_active_hb_with_progress: false,
        cancel_on_split_ack: false,
        reject_split: false,
        corrupt_split_ack_seq: false,
        accepted_capabilities: vec![proto::Operation::Optimization as i32],
    }
}

fn make_task(
    session_id: &str,
    job_id: &str,
    input: proto::InputRef,
    checkpoint: Option<Vec<u8>>,
    lease_ttl_ms: u64,
) -> proto::Task {
    proto::Task {
        lease: Some(proto::Lease {
            job_id: job_id.to_string(),
            task_id: "task-1".to_string(),
            generation: 1,
            session_id: session_id.to_string(),
        }),
        lease_ttl_ms,
        operation: proto::Operation::Optimization as i32,
        revision: "rev-0001".to_string(),
        score_version: 1,
        input: Some(input),
        checkpoint,
        incumbent: None,
    }
}

#[tokio::test]
async fn mtls_register_chunk_transfer_solve_matches_serial() {
    let certs = generate_test_certs();
    let problem = sample_problem(3, 10);
    let expected = optimizer::solve(&problem).expect("serial solve");
    let (prob_bytes, input_ref) = compute_rpc::encode_problem(&problem).expect("encode problem");
    assert!(prob_bytes.len() > 256, "problem should require multiple chunks");

    let cfg = default_cfg(
        "sess-1",
        150,
        5_000,
        Some(make_task(
            "sess-1",
            "job-solve",
            input_ref.clone(),
            None,
            5_000,
        )),
        prob_bytes,
        input_ref.sha256_hex,
        128,
    );
    let (addr, state, shutdown_tx, handle) = start_coordinator(&certs, cfg).await;

    let mut worker = spawn_worker(
        addr,
        "worker-alpha",
        &certs.ca_cert,
        &certs.client_cert,
        &certs.client_key,
    );
    let (status, stderr) =
        tokio::task::spawn_blocking(move || worker.wait_with_timeout(TEST_TIMEOUT))
            .await
            .expect("join wait");
    let _ = shutdown_tx.send(());
    let _ = handle.await;

    assert!(status.success(), "worker failed ({status}): {stderr}");

    let st = state.lock().unwrap();
    assert_eq!(st.registers.len(), 1);
    assert_eq!(st.registers[0].capacity, 1);
    assert_eq!(
        st.registers[0].capabilities,
        vec![
            proto::Operation::Optimization as i32,
            proto::Operation::Search as i32,
        ]
    );
    assert!(
        st.chunk_requests.len() >= 2,
        "expected multi-chunk transfer, got {}",
        st.chunk_requests.len()
    );

    let complete = st
        .reports
        .iter()
        .find(|r| r.kind == proto::ReportKind::Complete as i32)
        .expect("expected COMPLETE report");
    assert_eq!(
        complete.counters.as_ref().unwrap().nodes,
        expected.nodes
    );
    assert_eq!(
        complete.counters.as_ref().unwrap().pruned,
        expected.pruned
    );
    assert!(complete.checkpoint.is_some(), "final checkpoint required");
    let inc_bytes = complete.incumbent.as_ref().expect("best solution required");
    let inc_digest = compute_rpc::sha256_hex(inc_bytes);
    let decoded = compute_rpc::decode_solution(inc_bytes, &inc_digest).expect("decode solution");
    assert_eq!(Some(decoded), expected.best);
}

#[tokio::test]
async fn resume_from_checkpoint_and_handle_split_directive() {
    let certs = generate_test_certs();
    let problem = sample_problem(4, 14);
    let expected = optimizer::solve(&problem).expect("serial solve");
    let (prob_bytes, input_ref) = compute_rpc::encode_problem(&problem).expect("encode problem");

    let mut engine = Engine::new(&problem).expect("new engine");
    let p_mid = engine.advance(25).expect("partial advance");
    assert!(!p_mid.complete, "checkpoint must be incomplete");
    let (ckpt_bytes, _) = compute_rpc::encode_checkpoint(&engine).expect("encode checkpoint");

    let cfg = default_cfg(
        "sess-resume",
        100,
        5_000,
        Some(make_task(
            "sess-resume",
            "job-resume",
            input_ref.clone(),
            Some(ckpt_bytes),
            5_000,
        )),
        prob_bytes,
        input_ref.sha256_hex,
        1024,
    );
    let (addr, state, shutdown_tx, handle) = start_coordinator(&certs, cfg).await;

    let mut worker = spawn_worker(
        addr,
        "worker-resume",
        &certs.ca_cert,
        &certs.client_cert,
        &certs.client_key,
    );
    let (status, stderr) =
        tokio::task::spawn_blocking(move || worker.wait_with_timeout(TEST_TIMEOUT))
            .await
            .expect("join wait");
    let _ = shutdown_tx.send(());
    let _ = handle.await;

    assert!(status.success(), "worker failed ({status}): {stderr}");

    let st = state.lock().unwrap();
    assert!(
        st.reports
            .iter()
            .all(|r| r.kind != proto::ReportKind::Split as i32),
        "simple resume without split directive must not emit SPLIT report"
    );
    let complete = st
        .reports
        .iter()
        .find(|r| r.kind == proto::ReportKind::Complete as i32)
        .expect("expected COMPLETE report after resume");
    assert_eq!(complete.counters.as_ref().unwrap().nodes, expected.nodes);
    assert!(complete.counters.as_ref().unwrap().nodes > p_mid.nodes);
    let inc_bytes = complete.incumbent.as_ref().expect("best solution required");
    let inc_digest = compute_rpc::sha256_hex(inc_bytes);
    let decoded = compute_rpc::decode_solution(inc_bytes, &inc_digest).expect("decode solution");
    assert_eq!(Some(decoded), expected.best);
}

#[tokio::test]
async fn heartbeat_cancellation_on_long_job() {
    let certs = generate_test_certs();
    // Negatively correlated cost/score trade-offs keep branch-and-bound busy
    // well past multiple 100ms heartbeats without any artificial sleeps.
    let problem = hard_problem(8, 28);
    let (prob_bytes, input_ref) = compute_rpc::encode_problem(&problem).expect("encode problem");

    let mut cfg = default_cfg(
        "sess-cancel",
        100,
        5_000,
        Some(make_task(
            "sess-cancel",
            "job-cancel",
            input_ref.clone(),
            None,
            5_000,
        )),
        prob_bytes,
        input_ref.sha256_hex,
        1024,
    );
    cfg.cancel_after_active_heartbeats = Some(2);
    let (addr, state, shutdown_tx, handle) = start_coordinator(&certs, cfg).await;

    let mut worker = spawn_worker(
        addr,
        "worker-cancel",
        &certs.ca_cert,
        &certs.client_cert,
        &certs.client_key,
    );
    let (status, stderr) =
        tokio::task::spawn_blocking(move || worker.wait_with_timeout(TEST_TIMEOUT))
            .await
            .expect("join wait");
    let _ = shutdown_tx.send(());
    let _ = handle.await;

    assert!(status.success(), "worker failed ({status}): {stderr}");

    let st = state.lock().unwrap();
    assert!(
        st.active_heartbeats >= 2,
        "expected >=2 active heartbeats during solve, got {}",
        st.active_heartbeats
    );
    assert!(st.cancel_sent, "coordinator should have sent cancel directive");
    assert!(
        st.reports
            .iter()
            .all(|r| r.kind != proto::ReportKind::Complete as i32),
        "cancelled job must never send COMPLETE"
    );
}

#[tokio::test]
async fn rejects_wrong_ca_missing_cert_and_untrusted_client_cert() {
    let certs = generate_test_certs();
    let cfg = default_cfg(
        "sess-tls",
        200,
        5_000,
        None,
        Vec::new(),
        compute_rpc::sha256_hex(b"empty"),
        1024,
    );
    let (addr, state, shutdown_tx, handle) = start_coordinator(&certs, cfg).await;

    // 1. Worker trusts rogue CA instead of server CA.
    let mut wrong_ca = spawn_worker(
        addr,
        "worker-wrong-ca",
        &certs.rogue_ca_cert,
        &certs.client_cert,
        &certs.client_key,
    );
    let (s1, _) = tokio::task::spawn_blocking(move || wrong_ca.wait_with_timeout(TEST_TIMEOUT))
        .await
        .expect("join wrong ca");
    assert!(!s1.success(), "worker must reject untrusted coordinator CA");

    // 2. Worker configured with missing client certificate file.
    let missing_cert = certs.dir.path().join("does-not-exist.pem");
    let mut missing = spawn_worker(
        addr,
        "worker-missing-cert",
        &certs.ca_cert,
        &missing_cert,
        &certs.client_key,
    );
    let (s2, _) = tokio::task::spawn_blocking(move || missing.wait_with_timeout(TEST_TIMEOUT))
        .await
        .expect("join missing cert");
    assert!(!s2.success(), "worker must reject missing client cert");

    // 3. Worker presents client certificate signed by rogue CA.
    let mut rogue_client = spawn_worker(
        addr,
        "worker-rogue-client",
        &certs.ca_cert,
        &certs.rogue_client_cert,
        &certs.rogue_client_key,
    );
    let (s3, _) = tokio::task::spawn_blocking(move || rogue_client.wait_with_timeout(TEST_TIMEOUT))
        .await
        .expect("join rogue client");
    assert!(!s3.success(), "coordinator must reject untrusted client cert");

    let _ = shutdown_tx.send(());
    let _ = handle.await;

    assert!(
        state.lock().unwrap().registers.is_empty(),
        "no untrusted worker may register"
    );
}

#[tokio::test]
async fn bad_input_digest_never_completes() {
    let certs = generate_test_certs();
    let problem = sample_problem(2, 6);
    let (mut corrupt_bytes, input_ref) =
        compute_rpc::encode_problem(&problem).expect("encode problem");
    // Flip a byte while preserving declared length and SHA-256 reference.
    corrupt_bytes[0] ^= 0x01;

    let cfg = default_cfg(
        "sess-bad",
        200,
        5_000,
        Some(make_task(
            "sess-bad",
            "job-bad-digest",
            input_ref.clone(),
            None,
            5_000,
        )),
        corrupt_bytes,
        input_ref.sha256_hex,
        128,
    );
    let (addr, state, shutdown_tx, handle) = start_coordinator(&certs, cfg).await;

    let mut worker = spawn_worker(
        addr,
        "worker-bad-digest",
        &certs.ca_cert,
        &certs.client_cert,
        &certs.client_key,
    );
    let (status, stderr) =
        tokio::task::spawn_blocking(move || worker.wait_with_timeout(TEST_TIMEOUT))
            .await
            .expect("join wait");
    let _ = shutdown_tx.send(());
    let _ = handle.await;

    assert!(status.success(), "worker should handle bad input cleanly ({status}): {stderr}");

    let st = state.lock().unwrap();
    assert!(
        st.reports
            .iter()
            .all(|r| r.kind != proto::ReportKind::Complete as i32),
        "bad input digest must never produce COMPLETE"
    );
    assert!(
        st.reports
            .iter()
            .any(|r| r.kind == proto::ReportKind::Failure as i32),
        "bad input digest must report FAILURE"
    );
}

#[tokio::test]
async fn worker_emits_real_split_with_acked_predecessor_and_disjoint_frontiers() {
    let certs = generate_test_certs();
    let problem = hard_problem(8, 28);
    let (prob_bytes, input_ref) = compute_rpc::encode_problem(&problem).expect("encode problem");

    let mut cfg = default_cfg(
        "sess-real-split",
        100,
        5_000,
        Some(make_task(
            "sess-real-split",
            "job-real-split",
            input_ref.clone(),
            None,
            5_000,
        )),
        prob_bytes,
        input_ref.sha256_hex,
        1024,
    );
    cfg.send_split_on_first_active_hb_with_progress = true;
    cfg.cancel_on_split_ack = true;
    let (addr, state, shutdown_tx, handle) = start_coordinator(&certs, cfg).await;

    let mut worker = spawn_worker(
        addr,
        "worker-split",
        &certs.ca_cert,
        &certs.client_cert,
        &certs.client_key,
    );
    let (status, stderr) =
        tokio::task::spawn_blocking(move || worker.wait_with_timeout(TEST_TIMEOUT))
            .await
            .expect("join wait");
    let _ = shutdown_tx.send(());
    let _ = handle.await;

    assert!(status.success(), "worker failed ({status}): {stderr}");

    let st = state.lock().unwrap();
    assert!(st.split_sent, "coordinator must have sent split directive after progress");
    let split_idx = st
        .reports
        .iter()
        .position(|r| r.kind == proto::ReportKind::Split as i32)
        .expect("expected real SPLIT report");
    assert!(split_idx >= 1, "SPLIT report must follow an acked CHECKPOINT predecessor");

    let pred = &st.reports[split_idx - 1];
    let split = &st.reports[split_idx];
    assert_eq!(
        pred.kind,
        proto::ReportKind::Checkpoint as i32,
        "SPLIT predecessor must be a CHECKPOINT report"
    );
    assert_eq!(pred.lease, split.lease);
    assert_eq!(
        pred.report_seq + 1,
        split.report_seq,
        "SPLIT must immediately follow acked predecessor sequence"
    );

    let base_bytes = pred.checkpoint.as_deref().expect("base checkpoint required");
    let retained_bytes = split.checkpoint.as_deref().expect("retained checkpoint required");
    let sibling_bytes = split
        .sibling_frontier
        .as_deref()
        .expect("sibling_frontier required");

    optimizer::validate_split(&problem, base_bytes, retained_bytes, sibling_bytes)
        .expect("emitted split frontiers must be valid and disjoint");

    let retained_engine =
        compute_rpc::decode_checkpoint(&problem, retained_bytes, &compute_rpc::sha256_hex(retained_bytes))
            .expect("restore retained checkpoint");
    let sibling_engine =
        compute_rpc::decode_checkpoint(&problem, sibling_bytes, &compute_rpc::sha256_hex(sibling_bytes))
            .expect("restore sibling checkpoint");
    let ret_prog = retained_engine.progress().expect("retained progress");
    let sib_prog = sibling_engine.progress().expect("sibling progress");
    assert_eq!(
        split.counters.as_ref().unwrap().nodes,
        ret_prog.nodes,
        "SPLIT counters.nodes must match retained checkpoint"
    );
    assert_eq!(
        split.counters.as_ref().unwrap().pruned,
        ret_prog.pruned,
        "SPLIT counters.pruned must match retained checkpoint"
    );
    assert_eq!(split.upper_bound, ret_prog.upper_bound);
    assert_eq!(sib_prog.nodes, 0, "sibling must start with zero nodes");
    assert_eq!(sib_prog.pruned, 0, "sibling must start with zero pruned");
    assert!(
        ret_prog.nodes > 0,
        "split should occur after nonzero progress"
    );
    assert!(
        st.reports
            .iter()
            .all(|r| r.kind != proto::ReportKind::Complete as i32),
        "cancelled split job must never send COMPLETE"
    );
}

#[tokio::test]
async fn worker_stops_without_completion_on_rejected_or_ambiguous_split_ack() {
    let certs = generate_test_certs();
    let problem = hard_problem(8, 28);
    let (prob_bytes, input_ref) = compute_rpc::encode_problem(&problem).expect("encode problem");

    for (label, reject_split, corrupt_ack) in [
        ("rejected", true, false),
        ("ambiguous", false, true),
    ] {
        let session_id = format!("sess-split-{label}");
        let mut cfg = default_cfg(
            &session_id,
            100,
            5_000,
            Some(make_task(
                &session_id,
                &format!("job-split-{label}"),
                input_ref.clone(),
                None,
                5_000,
            )),
            prob_bytes.clone(),
            input_ref.sha256_hex.clone(),
            1024,
        );
        cfg.send_split_on_first_active_hb_with_progress = true;
        cfg.reject_split = reject_split;
        cfg.corrupt_split_ack_seq = corrupt_ack;
        let (addr, state, shutdown_tx, handle) = start_coordinator(&certs, cfg).await;

        let mut worker = spawn_worker(
            addr,
            &format!("worker-split-{label}"),
            &certs.ca_cert,
            &certs.client_cert,
            &certs.client_key,
        );
        let (status, stderr) =
            tokio::task::spawn_blocking(move || worker.wait_with_timeout(TEST_TIMEOUT))
                .await
                .expect("join wait");
        let _ = shutdown_tx.send(());
        let _ = handle.await;

        assert!(status.success(), "{label}: worker failed ({status}): {stderr}");

        let st = state.lock().unwrap();
        assert!(
            st.reports
                .iter()
                .any(|r| r.kind == proto::ReportKind::Split as i32),
            "{label}: expected SPLIT report attempt"
        );
        assert!(
            st.reports
                .iter()
                .all(|r| r.kind != proto::ReportKind::Complete as i32),
            "{label}: worker must never emit COMPLETE after {label} split ack"
        );
        let split_pos = st
            .reports
            .iter()
            .position(|r| r.kind == proto::ReportKind::Split as i32)
            .unwrap();
        assert_eq!(
            split_pos,
            st.reports.len() - 1,
            "{label}: worker must stop lease immediately after {label} split ack"
        );
    }
}

#[tokio::test]
async fn worker_split_restored_halves_match_serial_on_tractable_fixture() {
    let certs = generate_test_certs();
    // Rich cost/score trade-offs keep branching past the 100ms heartbeat while
    // remaining tractable to solve both split halves and compare against serial.
    let problem = hard_problem(6, 20);
    let expected = optimizer::solve(&problem).expect("serial solve");
    let (prob_bytes, input_ref) = compute_rpc::encode_problem(&problem).expect("encode problem");

    let mut cfg = default_cfg(
        "sess-split-serial",
        100,
        5_000,
        Some(make_task(
            "sess-split-serial",
            "job-split-serial",
            input_ref.clone(),
            None,
            5_000,
        )),
        prob_bytes,
        input_ref.sha256_hex,
        1024,
    );
    cfg.send_split_on_first_active_hb_with_progress = true;
    cfg.cancel_on_split_ack = true;
    let (addr, state, shutdown_tx, handle) = start_coordinator(&certs, cfg).await;

    let mut worker = spawn_worker(
        addr,
        "worker-split-serial",
        &certs.ca_cert,
        &certs.client_cert,
        &certs.client_key,
    );
    let (status, stderr) =
        tokio::task::spawn_blocking(move || worker.wait_with_timeout(TEST_TIMEOUT))
            .await
            .expect("join wait");
    let _ = shutdown_tx.send(());
    let _ = handle.await;

    assert!(status.success(), "worker failed ({status}): {stderr}");

    let st = state.lock().unwrap();
    let split_idx = st
        .reports
        .iter()
        .position(|r| r.kind == proto::ReportKind::Split as i32)
        .expect("expected split to be exercised on tractable fixture");
    assert!(split_idx >= 1, "SPLIT must have acked CHECKPOINT predecessor");
    let pred = &st.reports[split_idx - 1];
    let split = &st.reports[split_idx];
    assert_eq!(pred.kind, proto::ReportKind::Checkpoint as i32);
    assert_eq!(pred.report_seq + 1, split.report_seq);

    let base_bytes = pred.checkpoint.as_deref().unwrap();
    let ret_bytes = split.checkpoint.as_deref().unwrap();
    let sib_bytes = split.sibling_frontier.as_deref().unwrap();
    optimizer::validate_split(&problem, base_bytes, ret_bytes, sib_bytes)
        .expect("valid disjoint split");

    let mut retained = Engine::restore(&problem, ret_bytes).expect("restore retained");
    let mut sibling = Engine::restore(&problem, sib_bytes).expect("restore sibling");
    let mut r_prog = retained.progress().unwrap();
    assert!(r_prog.nodes > 0, "split must happen after nonzero progress");
    while !r_prog.complete {
        r_prog = retained.advance(64).unwrap();
    }
    let mut s_prog = sibling.progress().unwrap();
    assert_eq!(s_prog.nodes, 0, "sibling must start at zero nodes");
    while !s_prog.complete {
        s_prog = sibling.advance(64).unwrap();
    }
    let merged_best = match (r_prog.best, s_prog.best) {
        (Some(a), Some(b)) => {
            if a.score > b.score || (a.score == b.score && a.ids < b.ids) {
                Some(a)
            } else {
                Some(b)
            }
        }
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    };
    assert_eq!(merged_best, expected.best, "merged winner must match serial");
}

fn sample_search_input(revision: &str, k: usize) -> SearchInput {
    let mut weights = BTreeMap::new();
    weights.insert("Fin".to_string(), 10);
    weights.insert("Pac".to_string(), 6);
    weights.insert("WR".to_string(), 4);
    let players = (1u64..=12)
        .map(|id| {
            let mut positions = BTreeMap::new();
            positions.insert("ST".to_string(), if id % 5 == 0 { 12 } else { 18 });
            let mut attributes = BTreeMap::new();
            attributes.insert("Fin".to_string(), 10 + (id as u8 % 9));
            attributes.insert("Pac".to_string(), 11 + ((id as u8 * 3) % 8));
            attributes.insert("WR".to_string(), 12 + ((id as u8 * 5) % 7));
            ScoutPlayer {
                id,
                name: format!("Striker {id}"),
                age: Some(19 + (id as u8 % 8)),
                market_cents: Some(5_000_000 + id * 1_000_000),
                fee_cents: Some(5_000_000 + id * 1_000_000),
                weekly_cents: Some(25_000 + id * 3_000),
                positions,
                attributes,
                trained_clubs: None,
                trained_nations: None,
                save_local: None,
            }
        })
        .collect();
    SearchInput {
        query: Query {
            revision: revision.to_string(),
            role: ScoreSpec {
                version: scouting::SCORE_SPEC_VERSION,
                position: "ST".to_string(),
                min_familiarity: 15,
                weights,
            },
            age_under: Some(26),
            market_under: Some(16_000_000),
            weekly_at_most: Some(60_000),
            usd_per_unit_micros: 1_000_000,
            k,
        },
        shard: 3,
        players,
    }
}

fn make_search_task(
    session_id: &str,
    job_id: &str,
    revision: &str,
    input: proto::InputRef,
    lease_ttl_ms: u64,
) -> proto::Task {
    proto::Task {
        lease: Some(proto::Lease {
            job_id: job_id.to_string(),
            task_id: "search-task-1".to_string(),
            generation: 1,
            session_id: session_id.to_string(),
        }),
        lease_ttl_ms,
        operation: proto::Operation::Search as i32,
        revision: revision.to_string(),
        score_version: 1,
        input: Some(input),
        checkpoint: None,
        incumbent: None,
    }
}

#[tokio::test]
async fn mtls_search_only_session_matches_full_scan_first_k() {
    let certs = generate_test_certs();
    let search_input = sample_search_input("rev-search-1", 3);
    let expected_hits = ranked_search::full_scan(&search_input.query, &search_input.players)
        .expect("full scan")
        .into_iter()
        .take(search_input.query.k)
        .collect::<Vec<_>>();
    let expected_digest = ranked_search::query_digest(&search_input.query).expect("query digest");
    let (input_bytes, input_ref) =
        compute_rpc::encode_search_input(&search_input).expect("encode search input");
    assert!(input_bytes.len() > 256, "search input should require multiple chunks");

    let mut cfg = default_cfg(
        "sess-search",
        150,
        5_000,
        Some(make_search_task(
            "sess-search",
            "job-search",
            "rev-search-1",
            input_ref.clone(),
            5_000,
        )),
        input_bytes,
        input_ref.sha256_hex,
        128,
    );
    cfg.accepted_capabilities = vec![proto::Operation::Search as i32];
    let (addr, state, shutdown_tx, handle) = start_coordinator(&certs, cfg).await;

    let mut worker = spawn_worker(
        addr,
        "worker-search-only",
        &certs.ca_cert,
        &certs.client_cert,
        &certs.client_key,
    );
    let (status, stderr) =
        tokio::task::spawn_blocking(move || worker.wait_with_timeout(TEST_TIMEOUT))
            .await
            .expect("join wait");
    let _ = shutdown_tx.send(());
    let _ = handle.await;

    assert!(status.success(), "worker failed ({status}): {stderr}");

    let st = state.lock().unwrap();
    assert_eq!(st.registers.len(), 1);
    assert_eq!(
        st.registers[0].capabilities,
        vec![
            proto::Operation::Optimization as i32,
            proto::Operation::Search as i32,
        ]
    );
    assert!(
        st.chunk_requests.len() >= 2,
        "expected multi-chunk transfer, got {}",
        st.chunk_requests.len()
    );
    assert_eq!(st.reports.len(), 1, "search task should emit only COMPLETE");

    let complete = &st.reports[0];
    assert_eq!(complete.kind, proto::ReportKind::Complete as i32);
    assert!(complete.incumbent.is_none());
    assert!(complete.checkpoint.is_none());
    assert!(complete.sibling_frontier.is_none());
    assert!(complete.upper_bound.is_none());
    assert!(complete.error.is_none());

    let counters = complete.counters.as_ref().expect("counters required");
    assert_eq!(counters.nodes, search_input.players.len() as u64);
    assert_eq!(counters.pruned, 0);

    let result_bytes = complete
        .search_result
        .as_deref()
        .expect("search_result required");
    let decoded = compute_rpc::decode_search_result(result_bytes).expect("decode search_result");
    assert_eq!(decoded.revision, "rev-search-1");
    assert_eq!(decoded.query_digest, expected_digest);
    assert_eq!(decoded.shard, search_input.shard);
    assert_eq!(decoded.scanned, search_input.players.len() as u64);
    assert_eq!(decoded.hits, expected_hits);
}

#[tokio::test]
async fn mtls_worker_rejects_task_outside_accepted_capabilities() {
    let certs = generate_test_certs();
    let problem = sample_problem(2, 6);
    let (prob_bytes, prob_ref) = compute_rpc::encode_problem(&problem).expect("encode problem");
    let search_input = sample_search_input("rev-cap-1", 2);
    let (search_bytes, search_ref) =
        compute_rpc::encode_search_input(&search_input).expect("encode search input");

    for (label, accepted, task, bytes, sha256) in [
        (
            "opt-on-search-only",
            vec![proto::Operation::Search as i32],
            make_task("sess-cap-opt", "job-cap-opt", prob_ref.clone(), None, 5_000),
            prob_bytes,
            prob_ref.sha256_hex,
        ),
        (
            "search-on-opt-only",
            vec![proto::Operation::Optimization as i32],
            make_search_task(
                "sess-cap-search",
                "job-cap-search",
                "rev-cap-1",
                search_ref.clone(),
                5_000,
            ),
            search_bytes,
            search_ref.sha256_hex,
        ),
    ] {
        let session_id = task.lease.as_ref().unwrap().session_id.clone();
        let mut cfg = default_cfg(&session_id, 150, 5_000, Some(task), bytes, sha256, 1024);
        cfg.accepted_capabilities = accepted;
        let (addr, state, shutdown_tx, handle) = start_coordinator(&certs, cfg).await;

        let mut worker = spawn_worker(
            addr,
            &format!("worker-{label}"),
            &certs.ca_cert,
            &certs.client_cert,
            &certs.client_key,
        );
        let (status, stderr) =
            tokio::task::spawn_blocking(move || worker.wait_with_timeout(TEST_TIMEOUT))
                .await
                .expect("join wait");
        let _ = shutdown_tx.send(());
        let _ = handle.await;

        assert!(status.success(), "{label}: worker failed ({status}): {stderr}");
        let st = state.lock().unwrap();
        assert!(
            st.reports
                .iter()
                .all(|r| r.kind != proto::ReportKind::Complete as i32),
            "{label}: must never emit COMPLETE"
        );
        assert!(
            st.reports
                .iter()
                .any(|r| r.kind == proto::ReportKind::Failure as i32),
            "{label}: must emit FAILURE"
        );
    }
}

#[tokio::test]
async fn mtls_search_rejects_wrong_revision_digest_corruption_and_malformed_tasks() {
    let certs = generate_test_certs();

    // 1. Wrong revision between task and SearchInput.
    let wrong_rev = sample_search_input("rev-actual", 2);
    let (wrong_rev_bytes, wrong_rev_ref) =
        compute_rpc::encode_search_input(&wrong_rev).expect("encode wrong_rev");

    // 2. Corrupted bytes against expected SHA-256.
    let corrupt_src = sample_search_input("rev-corrupt", 2);
    let (mut corrupt_bytes, corrupt_ref) =
        compute_rpc::encode_search_input(&corrupt_src).expect("encode corrupt");
    corrupt_bytes[0] ^= 0x01;

    // 3. Valid envelope digest, duplicate player ID rejected by search_shard.
    let mut dup_input = sample_search_input("rev-dup", 2);
    dup_input.players[1].id = dup_input.players[0].id;
    let (dup_bytes, dup_ref) = compute_rpc::encode_search_input(&dup_input).expect("encode dup");

    for (label, task_rev, bytes, input_ref) in [
        ("wrong-rev", "rev-expected", wrong_rev_bytes, wrong_rev_ref),
        ("bad-digest", "rev-corrupt", corrupt_bytes, corrupt_ref),
        ("dup-player", "rev-dup", dup_bytes, dup_ref),
    ] {
        let session_id = format!("sess-{label}");
        let mut cfg = default_cfg(
            &session_id,
            150,
            5_000,
            Some(make_search_task(
                &session_id,
                &format!("job-{label}"),
                task_rev,
                input_ref.clone(),
                5_000,
            )),
            bytes,
            input_ref.sha256_hex,
            128,
        );
        cfg.accepted_capabilities = vec![proto::Operation::Search as i32];
        let (addr, state, shutdown_tx, handle) = start_coordinator(&certs, cfg).await;

        let mut worker = spawn_worker(
            addr,
            &format!("worker-{label}"),
            &certs.ca_cert,
            &certs.client_cert,
            &certs.client_key,
        );
        let (status, stderr) =
            tokio::task::spawn_blocking(move || worker.wait_with_timeout(TEST_TIMEOUT))
                .await
                .expect("join wait");
        let _ = shutdown_tx.send(());
        let _ = handle.await;

        assert!(status.success(), "{label}: worker failed ({status}): {stderr}");
        let st = state.lock().unwrap();
        assert!(
            st.reports
                .iter()
                .all(|r| r.kind != proto::ReportKind::Complete as i32),
            "{label}: must never emit COMPLETE"
        );
        assert!(
            st.reports
                .iter()
                .any(|r| r.kind == proto::ReportKind::Failure as i32),
            "{label}: must emit FAILURE"
        );
    }

    // 4. Malformed search task carrying checkpoint or incumbent never completes.
    let clean = sample_search_input("rev-malformed", 2);
    let (clean_bytes, clean_ref) =
        compute_rpc::encode_search_input(&clean).expect("encode clean");
    for (label, ckpt, inc) in [
        ("with-ckpt", Some(b"ckpt".to_vec()), None),
        ("with-inc", None, Some(b"sol".to_vec())),
    ] {
        let session_id = format!("sess-{label}");
        let mut task = make_search_task(
            &session_id,
            &format!("job-{label}"),
            "rev-malformed",
            clean_ref.clone(),
            5_000,
        );
        task.checkpoint = ckpt;
        task.incumbent = inc;
        let mut cfg = default_cfg(
            &session_id,
            150,
            5_000,
            Some(task),
            clean_bytes.clone(),
            clean_ref.sha256_hex.clone(),
            1024,
        );
        cfg.accepted_capabilities = vec![proto::Operation::Search as i32];
        let (addr, state, shutdown_tx, handle) = start_coordinator(&certs, cfg).await;

        let mut worker = spawn_worker(
            addr,
            &format!("worker-{label}"),
            &certs.ca_cert,
            &certs.client_cert,
            &certs.client_key,
        );
        let (status, _) =
            tokio::task::spawn_blocking(move || worker.wait_with_timeout(TEST_TIMEOUT))
                .await
                .expect("join wait");
        let _ = shutdown_tx.send(());
        let _ = handle.await;

        assert!(!status.success(), "{label}: worker must reject malformed search task");
        let st = state.lock().unwrap();
        assert!(
            st.reports
                .iter()
                .all(|r| r.kind != proto::ReportKind::Complete as i32),
            "{label}: malformed search task must never emit COMPLETE"
        );
    }
}
