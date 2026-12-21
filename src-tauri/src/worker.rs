//! Independent mTLS gRPC optimization worker for Foxy Scout.
//!
//! Connects strictly over `https://` with mutual TLS to a coordinator exposing
//! `foxy.compute.v1.Coordinator`, advertises optimization capacity `1`, keeps
//! heartbeats running continuously during chunk fetches and CPU search, and
//! executes bounded `Engine::advance` slices off the async reactor.
//!
//! # Security boundaries
//! - Never reads Football Manager saves or database credentials.
//! - Rejects non-HTTPS URLs, embedded URL credentials, queries, and fragments.
//! - Requires validated server certificates and client CA mutual auth; no
//!   insecure bypass option exists.
//! - Never logs private key contents, raw payloads, or secrets.

use std::env;
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::sync::{watch, Notify};
use tonic::transport::{Certificate, ClientTlsConfig, Endpoint, Identity, ServerTlsConfig, Uri};
use tonic::{Code, Request};

use crate::compute_rpc::{
    self, proto, ChunkAssembler, MAX_CHUNK_BYTES, MAX_ERROR_MESSAGE_LEN, MAX_MESSAGE_BYTES,
    PROTOCOL_VERSION,
};
use crate::optimizer::{Engine, Progress, Solution};
use crate::ranked_search;

/// Score specification version supported by this worker build.
pub const WORKER_SCORE_VERSION: u32 = 1;
/// Nodes explored per bounded engine batch before re-checking stop signals.
pub const DEFAULT_NODE_BATCH: u64 = 32;
/// Target interval between periodic progress checkpoints.
pub const DEFAULT_CHECKPOINT_INTERVAL: Duration = Duration::from_millis(250);
/// Default deadline for each coordinator RPC.
pub const DEFAULT_RPC_TIMEOUT: Duration = Duration::from_secs(10);
/// Default deadline for establishing the mTLS connection.
pub const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Initial reconnect backoff after a transient transport/session failure.
pub const DEFAULT_INITIAL_BACKOFF: Duration = Duration::from_millis(200);
/// Maximum reconnect backoff cap.
pub const DEFAULT_MAX_BACKOFF: Duration = Duration::from_secs(15);

const MAX_SOLVE_SLICE: Duration = Duration::from_millis(50);
const MAX_PENDING_INCUMBENTS: usize = 16;
const MAX_CHUNK_TRANSIENT_RETRIES: usize = 2;
const CHUNK_RETRY_BASE_MS: u64 = 100;

/// PEM file paths required for mutual TLS authentication.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TlsFiles {
    pub ca_cert_path: PathBuf,
    pub cert_path: PathBuf,
    pub key_path: PathBuf,
}

/// Runtime configuration for [`run_worker`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkerConfig {
    pub coordinator_url: String,
    pub worker_id: String,
    pub tls: TlsFiles,
    pub once: bool,
    pub drain_file: Option<PathBuf>,
    pub rpc_timeout: Duration,
    pub connect_timeout: Duration,
    pub initial_backoff: Duration,
    pub max_backoff: Duration,
    pub checkpoint_interval: Duration,
    pub node_batch: u64,
}

impl WorkerConfig {
    /// Loads worker configuration from `FSS_*` environment variables.
    ///
    /// Required variables: `FSS_COORDINATOR_URL`, `FSS_WORKER_ID`,
    /// `FSS_CA_CERT`, `FSS_CLIENT_CERT`, `FSS_CLIENT_KEY`.
    /// Optional: `FSS_WORKER_ONCE` (`"1"` enables single-task exit mode),
    /// `FSS_DRAIN_FILE` (path to drain marker; finishes any active lease and
    /// exits cleanly without acquiring new work once the file exists).
    pub fn from_env() -> Result<Self, WorkerError> {
        let coordinator_url = required_env("FSS_COORDINATOR_URL")?;
        validate_coordinator_url(&coordinator_url)?;

        let worker_id = required_env("FSS_WORKER_ID")?;
        compute_rpc::validate_identifier("FSS_WORKER_ID", &worker_id)
            .map_err(|err| WorkerError::Config(err.message))?;

        let ca_cert_path = PathBuf::from(required_env("FSS_CA_CERT")?);
        let cert_path = PathBuf::from(required_env("FSS_CLIENT_CERT")?);
        let key_path = PathBuf::from(required_env("FSS_CLIENT_KEY")?);
        let once = match env::var("FSS_WORKER_ONCE") {
            Ok(val) if val.is_empty() || val == "0" => false,
            Ok(val) if val == "1" => true,
            Ok(_) => {
                return Err(WorkerError::Config(
                    "FSS_WORKER_ONCE must be unset, \"0\", or \"1\"".to_string(),
                ));
            }
            Err(env::VarError::NotPresent) => false,
            Err(env::VarError::NotUnicode(_)) => {
                return Err(WorkerError::Config(
                    "FSS_WORKER_ONCE must be valid UTF-8".to_string(),
                ));
            }
        };
        let drain_file = match env::var("FSS_DRAIN_FILE") {
            Ok(val) if val.trim().is_empty() => {
                return Err(WorkerError::Config(
                    "FSS_DRAIN_FILE must not be empty when set".to_string(),
                ));
            }
            Ok(val) => Some(PathBuf::from(val)),
            Err(env::VarError::NotPresent) => None,
            Err(env::VarError::NotUnicode(_)) => {
                return Err(WorkerError::Config(
                    "FSS_DRAIN_FILE must be valid UTF-8".to_string(),
                ));
            }
        };

        Ok(Self {
            coordinator_url,
            worker_id,
            tls: TlsFiles {
                ca_cert_path,
                cert_path,
                key_path,
            },
            once,
            drain_file,
            rpc_timeout: DEFAULT_RPC_TIMEOUT,
            connect_timeout: DEFAULT_CONNECT_TIMEOUT,
            initial_backoff: DEFAULT_INITIAL_BACKOFF,
            max_backoff: DEFAULT_MAX_BACKOFF,
            checkpoint_interval: DEFAULT_CHECKPOINT_INTERVAL,
            node_batch: DEFAULT_NODE_BATCH,
        })
    }

    fn validate(&self) -> Result<(Uri, String), WorkerError> {
        let (uri, domain) = validate_coordinator_url(&self.coordinator_url)?;
        compute_rpc::validate_identifier("worker_id", &self.worker_id)
            .map_err(|err| WorkerError::Config(err.message))?;
        if self.node_batch == 0 {
            return Err(WorkerError::Config("node_batch must be >= 1".to_string()));
        }
        if self.checkpoint_interval.is_zero() {
            return Err(WorkerError::Config(
                "checkpoint_interval must be > 0".to_string(),
            ));
        }
        if self.rpc_timeout.is_zero() {
            return Err(WorkerError::Config("rpc_timeout must be > 0".to_string()));
        }
        if self.connect_timeout.is_zero() {
            return Err(WorkerError::Config(
                "connect_timeout must be > 0".to_string(),
            ));
        }
        if self.initial_backoff.is_zero() || self.max_backoff < self.initial_backoff {
            return Err(WorkerError::Config(
                "backoff bounds must satisfy 0 < initial_backoff <= max_backoff".to_string(),
            ));
        }
        if let Some(ref drain) = self.drain_file {
            if drain.as_os_str().is_empty() {
                return Err(WorkerError::Config(
                    "drain_file path must not be empty".to_string(),
                ));
            }
        }
        Ok((uri, domain))
    }
}

fn required_env(name: &str) -> Result<String, WorkerError> {
    match env::var(name) {
        Ok(value) if !value.trim().is_empty() => Ok(value),
        Ok(_) => Err(WorkerError::Config(format!("{name} must not be empty"))),
        Err(env::VarError::NotPresent) => Err(WorkerError::Config(format!("{name} is required"))),
        Err(env::VarError::NotUnicode(_)) => {
            Err(WorkerError::Config(format!("{name} must be valid UTF-8")))
        }
    }
}

/// Errors returned by worker configuration, mTLS setup, or session execution.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WorkerError {
    Config(String),
    Tls(String),
    Connect(String),
    Protocol(String),
    Rpc { code: Code, message: String },
}

impl fmt::Display for WorkerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Config(msg) => write!(f, "configuration error: {msg}"),
            Self::Tls(msg) => write!(f, "TLS error: {msg}"),
            Self::Connect(msg) => write!(f, "connection error: {msg}"),
            Self::Protocol(msg) => write!(f, "protocol error: {msg}"),
            Self::Rpc { code, message } => write!(f, "RPC error ({code}): {message}"),
        }
    }
}

impl std::error::Error for WorkerError {}

/// Outcome of executing a single acquired optimization task.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TaskOutcome {
    Completed,
    Cancelled,
    LeaseExpired,
    FailedReported,
    SessionLost,
}

/// Terminal outcome of [`run_worker`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RunOutcome {
    Shutdown,
    Drained,
    CompletedOnce(TaskOutcome),
}

/// Validates that `raw` is an `https://` coordinator endpoint without userinfo,
/// query parameters, fragments, or unexpected path segments.
///
/// Returns the parsed [`Uri`] and the unbracketed host string used for TLS
/// server-name verification.
pub fn validate_coordinator_url(raw: &str) -> Result<(Uri, String), WorkerError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed != raw {
        return Err(WorkerError::Config(
            "coordinator URL must not be empty or contain surrounding whitespace".to_string(),
        ));
    }
    let uri: Uri = trimmed
        .parse()
        .map_err(|err| WorkerError::Config(format!("invalid coordinator URL: {err}")))?;
    match uri.scheme_str() {
        Some(scheme) if scheme.eq_ignore_ascii_case("https") => {}
        Some(other) => {
            return Err(WorkerError::Config(format!(
                "coordinator URL must use https scheme, got {other}"
            )));
        }
        None => {
            return Err(WorkerError::Config(
                "coordinator URL must include https:// scheme".to_string(),
            ));
        }
    }
    let authority = uri.authority().ok_or_else(|| {
        WorkerError::Config("coordinator URL must include a host authority".to_string())
    })?;
    if authority.as_str().contains('@') {
        return Err(WorkerError::Config(
            "coordinator URL must not contain embedded credentials".to_string(),
        ));
    }
    if uri.query().is_some() || trimmed.contains('#') {
        return Err(WorkerError::Config(
            "coordinator URL must not contain query parameters or fragments".to_string(),
        ));
    }
    if !matches!(uri.path(), "" | "/") {
        return Err(WorkerError::Config(
            "coordinator URL must not contain a non-root path".to_string(),
        ));
    }
    let host = uri
        .host()
        .ok_or_else(|| WorkerError::Config("coordinator URL must include a host".to_string()))?;
    if host.is_empty() {
        return Err(WorkerError::Config(
            "coordinator URL host must not be empty".to_string(),
        ));
    }
    let domain = host
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(host)
        .to_string();
    Ok((uri, domain))
}

fn read_pem_file(label: &str, path: &Path) -> Result<Vec<u8>, WorkerError> {
    if path.as_os_str().is_empty() {
        return Err(WorkerError::Tls(format!("{label} path must not be empty")));
    }
    let bytes = fs::read(path).map_err(|err| {
        WorkerError::Tls(format!("cannot read {label} at {}: {err}", path.display()))
    })?;
    if bytes.is_empty() {
        return Err(WorkerError::Tls(format!(
            "{label} file at {} is empty",
            path.display()
        )));
    }
    if !bytes.windows(11).any(|w| w == b"-----BEGIN ") {
        return Err(WorkerError::Tls(format!(
            "{label} file at {} does not look like PEM data",
            path.display()
        )));
    }
    Ok(bytes)
}

/// Builds a mutual-TLS [`ServerTlsConfig`] requiring client certificates signed
/// by `tls.ca_cert_path`. Intended for reuse by the coordinator.
pub fn load_server_tls_config(tls: &TlsFiles) -> Result<ServerTlsConfig, WorkerError> {
    let ca_pem = read_pem_file("client CA cert", &tls.ca_cert_path)?;
    let cert_pem = read_pem_file("server cert", &tls.cert_path)?;
    let key_pem = read_pem_file("server key", &tls.key_path)?;
    Ok(ServerTlsConfig::new()
        .identity(Identity::from_pem(cert_pem, key_pem))
        .client_ca_root(Certificate::from_pem(ca_pem))
        .client_auth_optional(false))
}

/// Builds a mutual-TLS [`ClientTlsConfig`] that validates the coordinator's
/// certificate against `tls.ca_cert_path` and `domain_name`.
pub fn load_client_tls_config(
    tls: &TlsFiles,
    domain_name: &str,
) -> Result<ClientTlsConfig, WorkerError> {
    if domain_name.is_empty() {
        return Err(WorkerError::Tls(
            "TLS server domain name must not be empty".to_string(),
        ));
    }
    let ca_pem = read_pem_file("CA cert", &tls.ca_cert_path)?;
    let cert_pem = read_pem_file("client cert", &tls.cert_path)?;
    let key_pem = read_pem_file("client key", &tls.key_path)?;
    Ok(ClientTlsConfig::new()
        .ca_certificate(Certificate::from_pem(ca_pem))
        .identity(Identity::from_pem(cert_pem, key_pem))
        .domain_name(domain_name.to_string()))
}

type CoordinatorClient = proto::coordinator_client::CoordinatorClient<tonic::transport::Channel>;

#[derive(Clone, Debug)]
struct ActiveLease {
    lease: proto::Lease,
    expires_at: Instant,
    nodes: u64,
    pruned: u64,
    cancel_requested: bool,
    split_requested: bool,
    pending_incumbents: Vec<Vec<u8>>,
}

#[derive(Default)]
struct SharedState {
    active_lease: Option<ActiveLease>,
    session_lost: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct DirectiveOutcome {
    renewed: bool,
    cancelled: bool,
    split: bool,
    received_incumbent: bool,
    ignored_non_matching: usize,
}

struct SharedContext {
    state: Mutex<SharedState>,
    stop_work: AtomicBool,
    event: Notify,
}

impl SharedContext {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(SharedState::default()),
            stop_work: AtomicBool::new(false),
            event: Notify::new(),
        })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, SharedState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn set_active_lease(&self, lease: proto::Lease, expires_at: Instant) {
        let mut st = self.lock();
        st.active_lease = Some(ActiveLease {
            lease,
            expires_at,
            nodes: 0,
            pruned: 0,
            cancel_requested: false,
            split_requested: false,
            pending_incumbents: Vec::new(),
        });
        self.stop_work.store(false, Ordering::Release);
    }

    fn clear_active_lease(&self) {
        let mut st = self.lock();
        st.active_lease = None;
        self.stop_work.store(false, Ordering::Release);
    }

    fn mark_cancel(&self) {
        let mut st = self.lock();
        if let Some(active) = st.active_lease.as_mut() {
            active.cancel_requested = true;
        }
        self.stop_work.store(true, Ordering::Release);
        self.event.notify_waiters();
    }

    fn mark_session_lost(&self) {
        let mut st = self.lock();
        st.session_lost = true;
        self.stop_work.store(true, Ordering::Release);
        self.event.notify_waiters();
    }

    fn update_counters(&self, nodes: u64, pruned: u64) {
        let mut st = self.lock();
        if let Some(active) = st.active_lease.as_mut() {
            active.nodes = nodes;
            active.pruned = pruned;
        }
    }

    fn active_snapshot(&self) -> Option<(proto::Lease, proto::Counters)> {
        let st = self.lock();
        st.active_lease.as_ref().map(|a| {
            (
                a.lease.clone(),
                proto::Counters {
                    nodes: a.nodes,
                    pruned: a.pruned,
                },
            )
        })
    }

    fn stop_reason(&self, shutdown: &watch::Receiver<bool>) -> Option<TaskOutcome> {
        if *shutdown.borrow() {
            return Some(TaskOutcome::Cancelled);
        }
        let st = self.lock();
        if st.session_lost {
            return Some(TaskOutcome::SessionLost);
        }
        let active = st.active_lease.as_ref()?;
        if active.cancel_requested {
            return Some(TaskOutcome::Cancelled);
        }
        if Instant::now() >= active.expires_at {
            return Some(TaskOutcome::LeaseExpired);
        }
        None
    }

    fn remaining_ttl(&self) -> Option<Duration> {
        let st = self.lock();
        let active = st.active_lease.as_ref()?;
        Some(active.expires_at.saturating_duration_since(Instant::now()))
    }

    fn take_pending_signals(&self) -> (bool, Vec<Vec<u8>>) {
        let mut st = self.lock();
        let Some(active) = st.active_lease.as_mut() else {
            return (false, Vec::new());
        };
        let split = active.split_requested;
        active.split_requested = false;
        let incumbents = std::mem::take(&mut active.pending_incumbents);
        (split, incumbents)
    }
}

struct ActiveLeaseGuard(Arc<SharedContext>);

impl Drop for ActiveLeaseGuard {
    fn drop(&mut self) {
        self.0.clear_active_lease();
    }
}

/// Applies heartbeat directives strictly to an exact matching active lease.
/// Non-matching directives never renew TTL or alter task state.
fn apply_heartbeat_directives(
    state: &mut SharedState,
    directives: &[proto::LeaseDirective],
    sent_at: Instant,
) -> DirectiveOutcome {
    let mut outcome = DirectiveOutcome::default();
    let Some(active) = state.active_lease.as_mut() else {
        outcome.ignored_non_matching = directives.len();
        return outcome;
    };

    for directive in directives {
        let Some(dir_lease) = directive.lease.as_ref() else {
            outcome.ignored_non_matching += 1;
            continue;
        };
        if compute_rpc::validate_lease_match(&active.lease, dir_lease).is_err() {
            outcome.ignored_non_matching += 1;
            continue;
        }
        active.expires_at = sent_at + Duration::from_millis(directive.lease_ttl_ms);
        outcome.renewed = true;
        if directive.cancel {
            active.cancel_requested = true;
            outcome.cancelled = true;
        }
        if directive.split {
            active.split_requested = true;
            outcome.split = true;
        }
        if let Some(inc) = directive.incumbent.as_ref() {
            if active.pending_incumbents.len() >= MAX_PENDING_INCUMBENTS {
                active.pending_incumbents.remove(0);
            }
            active.pending_incumbents.push(inc.clone());
            outcome.received_incumbent = true;
        }
    }
    outcome
}

fn next_backoff(current: Duration, max: Duration) -> Duration {
    current.saturating_mul(2).min(max)
}

fn is_fatal_session_code(code: Code) -> bool {
    matches!(
        code,
        Code::Unauthenticated
            | Code::PermissionDenied
            | Code::FailedPrecondition
            | Code::NotFound
            | Code::Aborted
            | Code::Unimplemented
            | Code::InvalidArgument
    )
}

fn is_transient_rpc_code(code: Code) -> bool {
    matches!(
        code,
        Code::Unavailable
            | Code::DeadlineExceeded
            | Code::ResourceExhausted
            | Code::Internal
            | Code::Unknown
    )
}

fn is_improvement(previous: Option<&Solution>, current: Option<&Solution>) -> bool {
    match (previous, current) {
        (_, None) => false,
        (None, Some(_)) => true,
        (Some(prev), Some(curr)) => {
            curr.score > prev.score || (curr.score == prev.score && curr.ids < prev.ids)
        }
    }
}

fn truncate_error_message(msg: &str) -> String {
    let trimmed = msg.trim();
    let fallback = if trimmed.is_empty() {
        "worker task error"
    } else {
        trimmed
    };
    if fallback.len() <= MAX_ERROR_MESSAGE_LEN {
        return fallback.to_string();
    }
    let mut end = MAX_ERROR_MESSAGE_LEN;
    while end > 0 && !fallback.is_char_boundary(end) {
        end -= 1;
    }
    fallback[..end].to_string()
}

fn timed_request<T>(msg: T, timeout: Duration) -> Request<T> {
    let mut req = Request::new(msg);
    req.set_timeout(timeout);
    req
}

const DRAIN_POLL_INTERVAL: Duration = Duration::from_millis(100);

fn is_draining(drain_file: &Option<PathBuf>) -> bool {
    drain_file.as_ref().is_some_and(|path| path.exists())
}

enum SleepStop {
    Elapsed,
    Shutdown,
    Drained,
}

async fn sleep_or_shutdown(
    duration: Duration,
    drain_file: &Option<PathBuf>,
    shutdown: &mut watch::Receiver<bool>,
) -> SleepStop {
    if *shutdown.borrow() {
        return SleepStop::Shutdown;
    }
    if is_draining(drain_file) {
        return SleepStop::Drained;
    }
    let deadline = tokio::time::Instant::now() + duration;
    loop {
        let now = tokio::time::Instant::now();
        if now >= deadline {
            return SleepStop::Elapsed;
        }
        let step = if drain_file.is_some() {
            (deadline - now).min(DRAIN_POLL_INTERVAL)
        } else {
            deadline - now
        };
        tokio::select! {
            _ = tokio::time::sleep(step) => {
                if is_draining(drain_file) {
                    return SleepStop::Drained;
                }
            }
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() {
                    return SleepStop::Shutdown;
                }
            }
        }
    }
}

async fn sleep_or_wake(
    duration: Duration,
    shared: &SharedContext,
    drain_file: &Option<PathBuf>,
    shutdown: &mut watch::Receiver<bool>,
) -> SleepStop {
    if *shutdown.borrow() {
        return SleepStop::Shutdown;
    }
    if is_draining(drain_file) {
        return SleepStop::Drained;
    }
    let deadline = tokio::time::Instant::now() + duration;
    loop {
        let now = tokio::time::Instant::now();
        if now >= deadline {
            return SleepStop::Elapsed;
        }
        let step = if drain_file.is_some() {
            (deadline - now).min(DRAIN_POLL_INTERVAL)
        } else {
            deadline - now
        };
        tokio::select! {
            _ = tokio::time::sleep(step) => {
                if is_draining(drain_file) {
                    return SleepStop::Drained;
                }
            }
            _ = shared.event.notified() => {
                if *shutdown.borrow() {
                    return SleepStop::Shutdown;
                }
                if is_draining(drain_file) {
                    return SleepStop::Drained;
                }
                return SleepStop::Elapsed;
            }
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() {
                    return SleepStop::Shutdown;
                }
            }
        }
    }
}

/// Runs the optimization worker until `shutdown` becomes `true`, the optional
/// `drain_file` marker appears while idle (after finishing any active lease),
/// or one task finishes when `config.once` is `true`.
pub async fn run_worker(
    config: WorkerConfig,
    mut shutdown: watch::Receiver<bool>,
) -> Result<RunOutcome, WorkerError> {
    let (uri, domain) = config.validate()?;
    let client_tls = load_client_tls_config(&config.tls, &domain)?;
    let mut backoff = config.initial_backoff;

    loop {
        if *shutdown.borrow() {
            return Ok(RunOutcome::Shutdown);
        }
        if is_draining(&config.drain_file) {
            return Ok(RunOutcome::Drained);
        }

        let client = match connect_client(&uri, client_tls.clone(), &config).await {
            Ok(client) => client,
            Err(err) => {
                if config.once {
                    return Err(err);
                }
                eprintln!("foxy-worker: {err}; reconnecting in {backoff:?}");
                match sleep_or_shutdown(backoff, &config.drain_file, &mut shutdown).await {
                    SleepStop::Shutdown => return Ok(RunOutcome::Shutdown),
                    SleepStop::Drained => return Ok(RunOutcome::Drained),
                    SleepStop::Elapsed => {}
                }
                backoff = next_backoff(backoff, config.max_backoff);
                continue;
            }
        };

        let outcome = run_session(client, &config, &mut shutdown).await;
        match outcome {
            Ok(RunOutcome::CompletedOnce(task_outcome)) => {
                return Ok(RunOutcome::CompletedOnce(task_outcome));
            }
            Ok(RunOutcome::Shutdown) => return Ok(RunOutcome::Shutdown),
            Ok(RunOutcome::Drained) => return Ok(RunOutcome::Drained),
            Err(err) => {
                if config.once {
                    return Err(err);
                }
                let fatal = matches!(
                    err,
                    WorkerError::Rpc { code, .. }
                        if matches!(
                            code,
                            Code::Unauthenticated
                                | Code::PermissionDenied
                                | Code::Unimplemented
                                | Code::InvalidArgument
                        )
                );
                if fatal {
                    return Err(err);
                }
                if is_draining(&config.drain_file) {
                    return Ok(RunOutcome::Drained);
                }
                eprintln!("foxy-worker: session ended ({err}); reconnecting in {backoff:?}");
                match sleep_or_shutdown(backoff, &config.drain_file, &mut shutdown).await {
                    SleepStop::Shutdown => return Ok(RunOutcome::Shutdown),
                    SleepStop::Drained => return Ok(RunOutcome::Drained),
                    SleepStop::Elapsed => {}
                }
                backoff = next_backoff(backoff, config.max_backoff);
            }
        }
    }
}

async fn connect_client(
    uri: &Uri,
    tls_cfg: ClientTlsConfig,
    config: &WorkerConfig,
) -> Result<CoordinatorClient, WorkerError> {
    let endpoint = Endpoint::from_shared(uri.to_string())
        .map_err(|err| WorkerError::Config(format!("invalid coordinator endpoint: {err}")))?
        .tls_config(tls_cfg)
        .map_err(|err| WorkerError::Tls(format!("invalid client TLS configuration: {err}")))?
        .connect_timeout(config.connect_timeout)
        .timeout(config.rpc_timeout);

    let channel = tokio::time::timeout(config.connect_timeout, endpoint.connect())
        .await
        .map_err(|_| WorkerError::Connect("timed out connecting to coordinator".to_string()))?
        .map_err(|err| WorkerError::Connect(format!("failed to connect to coordinator: {err}")))?;

    Ok(CoordinatorClient::new(channel)
        .max_decoding_message_size(MAX_MESSAGE_BYTES)
        .max_encoding_message_size(MAX_MESSAGE_BYTES))
}

async fn run_session(
    mut client: CoordinatorClient,
    config: &WorkerConfig,
    shutdown: &mut watch::Receiver<bool>,
) -> Result<RunOutcome, WorkerError> {
    let reg_req = proto::RegisterRequest {
        protocol_version: PROTOCOL_VERSION,
        worker_id: config.worker_id.clone(),
        capabilities: vec![
            proto::Operation::Optimization as i32,
            proto::Operation::Search as i32,
        ],
        capacity: 1,
        score_version: WORKER_SCORE_VERSION,
    };
    compute_rpc::validate_register_request(&reg_req)
        .map_err(|err| WorkerError::Protocol(err.message))?;

    let reg_resp = client
        .register(timed_request(reg_req, config.rpc_timeout))
        .await
        .map_err(|status| WorkerError::Rpc {
            code: status.code(),
            message: status.message().to_string(),
        })?
        .into_inner();
    compute_rpc::validate_register_response(&reg_resp)
        .map_err(|err| WorkerError::Protocol(err.message))?;
    let mut accepted_capabilities = Vec::with_capacity(reg_resp.accepted_capabilities.len());
    for &raw in &reg_resp.accepted_capabilities {
        let op = compute_rpc::validate_operation(raw)
            .map_err(|err| WorkerError::Protocol(err.message))?;
        if !matches!(
            op,
            proto::Operation::Optimization | proto::Operation::Search
        ) {
            return Err(WorkerError::Protocol(format!(
                "coordinator accepted unsupported capability {}",
                op as i32
            )));
        }
        accepted_capabilities.push(op);
    }
    if accepted_capabilities.is_empty() {
        return Err(WorkerError::Protocol(
            "coordinator accepted no supported capabilities".to_string(),
        ));
    }

    let session_id = reg_resp.session_id;
    let initial_hb_interval = Duration::from_millis(reg_resp.heartbeat_interval_ms);
    let shared = SharedContext::new();
    let (hb_stop_tx, hb_stop_rx) = watch::channel(false);

    let hb_task = tokio::spawn(heartbeat_loop(
        client.clone(),
        config.worker_id.clone(),
        session_id.clone(),
        initial_hb_interval,
        config.rpc_timeout,
        Arc::clone(&shared),
        hb_stop_rx,
        shutdown.clone(),
    ));

    let session_result = acquire_and_run_loop(
        &mut client,
        config,
        &session_id,
        &accepted_capabilities,
        &shared,
        shutdown,
    )
    .await;

    let _ = hb_stop_tx.send(true);
    shared.event.notify_waiters();
    let _ = hb_task.await;
    session_result
}

#[allow(clippy::too_many_arguments)]
async fn heartbeat_loop(
    mut client: CoordinatorClient,
    worker_id: String,
    session_id: String,
    mut interval: Duration,
    rpc_timeout: Duration,
    shared: Arc<SharedContext>,
    mut stop_rx: watch::Receiver<bool>,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    loop {
        if *stop_rx.borrow() || *shutdown_rx.borrow() {
            break;
        }
        tokio::select! {
            _ = tokio::time::sleep(interval) => {}
            _ = stop_rx.changed() => {
                if *stop_rx.borrow() {
                    break;
                }
            }
            _ = shutdown_rx.changed() => {
                if *shutdown_rx.borrow() {
                    break;
                }
            }
        }
        if *stop_rx.borrow() || *shutdown_rx.borrow() {
            break;
        }

        let leases = match shared.active_snapshot() {
            Some((lease, counters)) => vec![proto::LeaseStatus {
                lease: Some(lease),
                counters: Some(counters),
            }],
            None => Vec::new(),
        };
        let req = proto::HeartbeatRequest {
            protocol_version: PROTOCOL_VERSION,
            session_id: session_id.clone(),
            worker_id: worker_id.clone(),
            leases,
        };
        if compute_rpc::validate_heartbeat_request(&req).is_err() {
            shared.mark_session_lost();
            break;
        }

        let sent_at = Instant::now();
        match client.heartbeat(timed_request(req, rpc_timeout)).await {
            Ok(resp) => {
                let resp = resp.into_inner();
                if compute_rpc::validate_heartbeat_response(&resp).is_err() {
                    shared.mark_session_lost();
                    break;
                }
                interval = Duration::from_millis(resp.heartbeat_interval_ms);
                let (outcome, expired) = {
                    let mut st = shared.lock();
                    let outcome = apply_heartbeat_directives(&mut st, &resp.directives, sent_at);
                    let expired = st
                        .active_lease
                        .as_ref()
                        .is_some_and(|a| Instant::now() >= a.expires_at);
                    (outcome, expired)
                };
                if outcome.ignored_non_matching > 0 {
                    eprintln!(
                        "foxy-worker: ignored {} non-matching heartbeat directive(s)",
                        outcome.ignored_non_matching
                    );
                }
                if outcome.cancelled || expired {
                    shared.stop_work.store(true, Ordering::Release);
                    shared.event.notify_waiters();
                } else if outcome.split || outcome.received_incumbent {
                    shared.event.notify_waiters();
                }
            }
            Err(status) => {
                if is_fatal_session_code(status.code()) {
                    shared.mark_session_lost();
                    break;
                }
                // Transient failure: do not renew TTL; let lease expire naturally if unreachable.
                let expired = shared
                    .lock()
                    .active_lease
                    .as_ref()
                    .is_some_and(|a| Instant::now() >= a.expires_at);
                if expired {
                    shared.stop_work.store(true, Ordering::Release);
                    shared.event.notify_waiters();
                }
            }
        }
    }
}

async fn acquire_and_run_loop(
    client: &mut CoordinatorClient,
    config: &WorkerConfig,
    session_id: &str,
    accepted_capabilities: &[proto::Operation],
    shared: &Arc<SharedContext>,
    shutdown: &mut watch::Receiver<bool>,
) -> Result<RunOutcome, WorkerError> {
    loop {
        if *shutdown.borrow() {
            return Ok(RunOutcome::Shutdown);
        }
        if is_draining(&config.drain_file) {
            return Ok(RunOutcome::Drained);
        }
        if shared.lock().session_lost {
            return Err(WorkerError::Connect("heartbeat session lost".to_string()));
        }

        let req = proto::AcquireRequest {
            protocol_version: PROTOCOL_VERSION,
            session_id: session_id.to_string(),
            worker_id: config.worker_id.clone(),
            available_capacity: 1,
        };
        compute_rpc::validate_acquire_request(&req)
            .map_err(|err| WorkerError::Protocol(err.message))?;

        let sent_at = Instant::now();
        let resp = tokio::select! {
            res = client.acquire(timed_request(req, config.rpc_timeout)) => res,
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() {
                    return Ok(RunOutcome::Shutdown);
                }
                continue;
            }
            _ = shared.event.notified() => {
                if shared.lock().session_lost {
                    return Err(WorkerError::Connect("heartbeat session lost".to_string()));
                }
                continue;
            }
        };

        let resp = resp
            .map_err(|status| WorkerError::Rpc {
                code: status.code(),
                message: status.message().to_string(),
            })?
            .into_inner();
        compute_rpc::validate_acquire_response(&resp)
            .map_err(|err| WorkerError::Protocol(err.message))?;

        match resp.outcome {
            Some(proto::acquire_response::Outcome::IdleBackoffMs(ms)) => {
                match sleep_or_wake(Duration::from_millis(ms), shared, &config.drain_file, shutdown)
                    .await
                {
                    SleepStop::Shutdown => return Ok(RunOutcome::Shutdown),
                    SleepStop::Drained => return Ok(RunOutcome::Drained),
                    SleepStop::Elapsed => {}
                }
            }
            Some(proto::acquire_response::Outcome::Task(task)) => {
                let lease = task
                    .lease
                    .clone()
                    .ok_or_else(|| WorkerError::Protocol("task missing lease".to_string()))?;
                if lease.session_id != session_id {
                    return Err(WorkerError::Protocol(
                        "acquired task lease session_id does not match registered session"
                            .to_string(),
                    ));
                }
                let expires_at = sent_at + Duration::from_millis(task.lease_ttl_ms);
                shared.set_active_lease(lease.clone(), expires_at);
                let _lease_guard = ActiveLeaseGuard(Arc::clone(shared));

                let task_outcome = execute_task(
                    client,
                    config,
                    accepted_capabilities,
                    task,
                    lease,
                    shared,
                    shutdown,
                )
                .await;
                drop(_lease_guard);

                if config.once {
                    return Ok(RunOutcome::CompletedOnce(task_outcome));
                }
                if task_outcome == TaskOutcome::SessionLost {
                    return Err(WorkerError::Connect("session lost during task".to_string()));
                }
            }
            None => {
                return Err(WorkerError::Protocol(
                    "acquire response missing outcome".to_string(),
                ));
            }
        }
    }
}

struct Reporter<'a> {
    client: &'a mut CoordinatorClient,
    lease: proto::Lease,
    rpc_timeout: Duration,
    next_seq: u64,
    last_accepted_seq: Option<u64>,
    shared: &'a Arc<SharedContext>,
    shutdown: watch::Receiver<bool>,
}

impl<'a> Reporter<'a> {
    fn new(
        client: &'a mut CoordinatorClient,
        lease: proto::Lease,
        rpc_timeout: Duration,
        shared: &'a Arc<SharedContext>,
        shutdown: watch::Receiver<bool>,
    ) -> Self {
        Self {
            client,
            lease,
            rpc_timeout,
            next_seq: 1,
            last_accepted_seq: None,
            shared,
            shutdown,
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn send(
        &mut self,
        kind: proto::ReportKind,
        counters: proto::Counters,
        upper_bound: Option<i64>,
        incumbent: Option<Vec<u8>>,
        checkpoint: Option<Vec<u8>>,
        sibling_frontier: Option<Vec<u8>>,
        search_result: Option<Vec<u8>>,
        error: Option<proto::ErrorDetail>,
        allow_during_shutdown: bool,
    ) -> Result<bool, TaskOutcome> {
        let stop_check = |shared: &SharedContext, shutdown: &watch::Receiver<bool>| {
            let reason = shared.stop_reason(shutdown)?;
            if allow_during_shutdown && *shutdown.borrow() && reason == TaskOutcome::Cancelled {
                let st = shared.lock();
                if st.session_lost {
                    return Some(TaskOutcome::SessionLost);
                }
                let Some(active) = st.active_lease.as_ref() else {
                    return Some(TaskOutcome::LeaseExpired);
                };
                if active.cancel_requested {
                    return Some(TaskOutcome::Cancelled);
                }
                if Instant::now() >= active.expires_at {
                    return Some(TaskOutcome::LeaseExpired);
                }
                return None;
            }
            Some(reason)
        };

        if let Some(reason) = stop_check(self.shared, &self.shutdown) {
            return Err(reason);
        }

        let ttl_left = self.shared.remaining_ttl().unwrap_or(Duration::ZERO);
        if ttl_left.is_zero() {
            self.shared.stop_work.store(true, Ordering::Release);
            return Err(TaskOutcome::LeaseExpired);
        }
        let call_timeout = self.rpc_timeout.min(ttl_left);

        let seq = self.next_seq;
        let req = proto::ReportRequest {
            protocol_version: PROTOCOL_VERSION,
            lease: Some(self.lease.clone()),
            report_seq: seq,
            kind: kind as i32,
            counters: Some(counters),
            upper_bound,
            incumbent,
            checkpoint,
            sibling_frontier,
            search_result,
            error,
        };
        if compute_rpc::validate_report_request(&req, self.last_accepted_seq).is_err() {
            self.shared.mark_session_lost();
            return Err(TaskOutcome::SessionLost);
        }

        let report_res = {
            let report_fut = self.client.report(timed_request(req, call_timeout));
            tokio::pin!(report_fut);
            let sleep_fut = tokio::time::sleep(ttl_left);
            tokio::pin!(sleep_fut);
            loop {
                tokio::select! {
                    res = &mut report_fut => break res,
                    _ = &mut sleep_fut => {
                        self.shared.stop_work.store(true, Ordering::Release);
                        return Err(TaskOutcome::LeaseExpired);
                    }
                    _ = self.shared.event.notified() => {
                        if let Some(reason) = stop_check(self.shared, &self.shutdown) {
                            return Err(reason);
                        }
                    }
                    changed = self.shutdown.changed(), if !allow_during_shutdown => {
                        if changed.is_err() || *self.shutdown.borrow() {
                            self.shared.mark_cancel();
                            return Err(TaskOutcome::Cancelled);
                        }
                    }
                }
            }
        };

        let resp = match report_res {
            Ok(resp) => resp.into_inner(),
            Err(status) => {
                if status.code() == Code::Aborted {
                    self.shared.mark_cancel();
                    return Err(TaskOutcome::Cancelled);
                }
                self.shared.mark_session_lost();
                return Err(TaskOutcome::SessionLost);
            }
        };

        if compute_rpc::validate_report_response(&resp).is_err() {
            self.shared.mark_session_lost();
            return Err(TaskOutcome::SessionLost);
        }
        let Some(resp_lease) = resp.lease.as_ref() else {
            self.shared.mark_session_lost();
            return Err(TaskOutcome::SessionLost);
        };
        if compute_rpc::validate_lease_match(&self.lease, resp_lease).is_err() {
            self.shared.mark_session_lost();
            return Err(TaskOutcome::SessionLost);
        }
        if resp.accepted_seq != seq {
            self.shared.mark_session_lost();
            return Err(TaskOutcome::SessionLost);
        }

        self.last_accepted_seq = Some(seq);
        self.next_seq = seq.saturating_add(1);
        if resp.cancel {
            self.shared.mark_cancel();
            return Ok(true);
        }
        Ok(false)
    }

    async fn send_failure(&mut self, code: &str, message: &str, nodes: u64, pruned: u64) -> TaskOutcome {
        let detail = proto::ErrorDetail {
            code: code.to_string(),
            message: truncate_error_message(message),
        };
        match self
            .send(
                proto::ReportKind::Failure,
                proto::Counters { nodes, pruned },
                None,
                None,
                None,
                None,
                None,
                Some(detail),
                false,
            )
            .await
        {
            Ok(true) => TaskOutcome::Cancelled,
            Ok(false) => TaskOutcome::FailedReported,
            Err(outcome) => outcome,
        }
    }
}

async fn execute_task(
    client: &mut CoordinatorClient,
    config: &WorkerConfig,
    accepted_capabilities: &[proto::Operation],
    task: proto::Task,
    lease: proto::Lease,
    shared: &Arc<SharedContext>,
    shutdown: &mut watch::Receiver<bool>,
) -> TaskOutcome {
    let mut fetch_client = client.clone();
    let mut reporter = Reporter::new(
        client,
        lease.clone(),
        config.rpc_timeout,
        shared,
        shutdown.clone(),
    );

    let op = match compute_rpc::validate_operation(task.operation) {
        Ok(op) => op,
        Err(err) => {
            return reporter
                .send_failure("unsupported_operation", &err.message, 0, 0)
                .await;
        }
    };
    if !accepted_capabilities.contains(&op) {
        return reporter
            .send_failure(
                "capability_not_accepted",
                &format!(
                    "task operation {} was not accepted during registration",
                    op as i32
                ),
                0,
                0,
            )
            .await;
    }
    if task.score_version != WORKER_SCORE_VERSION {
        return reporter
            .send_failure(
                "unsupported_score_version",
                &format!(
                    "worker supports score_version {WORKER_SCORE_VERSION}, got {}",
                    task.score_version
                ),
                0,
                0,
            )
            .await;
    }

    match op {
        proto::Operation::Search => {
            return execute_search_task(
                &mut fetch_client,
                &mut reporter,
                config,
                task,
                lease,
                shared,
                shutdown,
            )
            .await;
        }
        proto::Operation::Optimization => {}
        proto::Operation::Unspecified => {
            return reporter
                .send_failure("unsupported_operation", "operation unspecified", 0, 0)
                .await;
        }
    }

    let Some(input_ref) = task.input.as_ref() else {
        return reporter
            .send_failure("invalid_input", "task missing input reference", 0, 0)
            .await;
    };

    let input_bytes = match fetch_input_bytes(
        &mut fetch_client,
        &lease,
        input_ref,
        config.rpc_timeout,
        shared,
        shutdown,
    )
    .await
    {
        Ok(bytes) => bytes,
        Err(FetchError::Stopped(outcome)) => return outcome,
        Err(FetchError::InvalidInput(msg)) => {
            return reporter.send_failure("invalid_input", &msg, 0, 0).await;
        }
        Err(FetchError::SessionLost) => {
            shared.mark_session_lost();
            return TaskOutcome::SessionLost;
        }
    };

    let problem = match compute_rpc::decode_problem(&input_bytes, &input_ref.sha256_hex) {
        Ok(problem) => problem,
        Err(err) => {
            return reporter
                .send_failure("invalid_problem", &err.message, 0, 0)
                .await;
        }
    };

    let mut engine = if let Some(ckpt_bytes) = task.checkpoint.as_deref() {
        let digest = compute_rpc::sha256_hex(ckpt_bytes);
        match compute_rpc::decode_checkpoint(&problem, ckpt_bytes, &digest) {
            Ok(engine) => engine,
            Err(err) => {
                return reporter
                    .send_failure("invalid_checkpoint", &err.message, 0, 0)
                    .await;
            }
        }
    } else {
        match Engine::new(&problem) {
            Ok(engine) => engine,
            Err(err) => {
                return reporter
                    .send_failure("invalid_problem", &err, 0, 0)
                    .await;
            }
        }
    };

    if let Some(inc_bytes) = task.incumbent.as_deref() {
        if let Err(msg) = offer_incumbent_bytes(&mut engine, inc_bytes) {
            let counters = engine.progress().ok();
            let (nodes, pruned) = counters.map_or((0, 0), |p| (p.nodes, p.pruned));
            return reporter
                .send_failure("invalid_incumbent", &msg, nodes, pruned)
                .await;
        }
    }

    let mut progress = match engine.progress() {
        Ok(p) => p,
        Err(err) => {
            return reporter.send_failure("solver_error", &err, 0, 0).await;
        }
    };
    shared.update_counters(progress.nodes, progress.pruned);

    let mut last_reported_best = progress.best.clone();
    let mut last_checkpoint = Instant::now();
    let node_batch = config.node_batch;
    let slice_cap = config.checkpoint_interval.min(MAX_SOLVE_SLICE);

    loop {
        if let Some(reason) = shared.stop_reason(shutdown) {
            if *shutdown.borrow() && reason == TaskOutcome::Cancelled {
                if let Ok((ckpt_bytes, _)) = compute_rpc::encode_checkpoint(&engine) {
                    let inc_bytes = progress
                        .best
                        .as_ref()
                        .and_then(|s| compute_rpc::encode_solution(s).ok().map(|(b, _)| b));
                    let _ = reporter
                        .send(
                            proto::ReportKind::Checkpoint,
                            proto::Counters {
                                nodes: progress.nodes,
                                pruned: progress.pruned,
                            },
                            progress.upper_bound,
                            inc_bytes,
                            Some(ckpt_bytes),
                            None,
                            None,
                            None,
                            true,
                        )
                        .await;
                }
            }
            return reason;
        }

        // Apply any split / incumbent directives delivered by the heartbeat loop.
        let (split_requested, pending_incumbents) = shared.take_pending_signals();
        for inc_bytes in pending_incumbents {
            if let Err(msg) = offer_incumbent_bytes(&mut engine, &inc_bytes) {
                return reporter
                    .send_failure("invalid_incumbent", &msg, progress.nodes, progress.pruned)
                    .await;
            }
        }
        if let Ok(p) = engine.progress() {
            progress = p;
            shared.update_counters(progress.nodes, progress.pruned);
        }

        if progress.complete {
            let ckpt_bytes = match compute_rpc::encode_checkpoint(&engine) {
                Ok((bytes, _)) => bytes,
                Err(err) => {
                    return reporter
                        .send_failure("checkpoint_error", &err.message, progress.nodes, progress.pruned)
                        .await;
                }
            };
            let inc_bytes = match progress.best.as_ref() {
                Some(best) => match compute_rpc::encode_solution(best) {
                    Ok((bytes, _)) => Some(bytes),
                    Err(err) => {
                        return reporter
                            .send_failure(
                                "solution_error",
                                &err.message,
                                progress.nodes,
                                progress.pruned,
                            )
                            .await;
                    }
                },
                None => None,
            };
            return match reporter
                .send(
                    proto::ReportKind::Complete,
                    proto::Counters {
                        nodes: progress.nodes,
                        pruned: progress.pruned,
                    },
                    progress.upper_bound,
                    inc_bytes,
                    Some(ckpt_bytes),
                    None,
                    None,
                    None,
                    false,
                )
                .await
            {
                Ok(true) => TaskOutcome::Cancelled,
                Ok(false) => TaskOutcome::Completed,
                Err(outcome) => outcome,
            };
        }

        // Split handshake: durably checkpoint and await a matching ack, then
        // split with no intervening advance or incumbent offer. Do not advance
        // the retained frontier until the SPLIT report is acknowledged.
        if split_requested {
            let base_ckpt_bytes = match compute_rpc::encode_checkpoint(&engine) {
                Ok((bytes, _)) => bytes,
                Err(err) => {
                    return reporter
                        .send_failure(
                            "checkpoint_error",
                            &err.message,
                            progress.nodes,
                            progress.pruned,
                        )
                        .await;
                }
            };
            let base_inc_bytes = match progress.best.as_ref() {
                Some(best) => match compute_rpc::encode_solution(best) {
                    Ok((bytes, _)) => Some(bytes),
                    Err(err) => {
                        return reporter
                            .send_failure(
                                "solution_error",
                                &err.message,
                                progress.nodes,
                                progress.pruned,
                            )
                            .await;
                    }
                },
                None => None,
            };
            match reporter
                .send(
                    proto::ReportKind::Checkpoint,
                    proto::Counters {
                        nodes: progress.nodes,
                        pruned: progress.pruned,
                    },
                    progress.upper_bound,
                    base_inc_bytes,
                    Some(base_ckpt_bytes),
                    None,
                    None,
                    None,
                    false,
                )
                .await
            {
                Ok(true) => return TaskOutcome::Cancelled,
                Ok(false) => {
                    last_reported_best = progress.best.clone();
                    last_checkpoint = Instant::now();
                }
                Err(outcome) => return outcome,
            }

            if let Some(reason) = shared.stop_reason(shutdown) {
                return reason;
            }

            match engine.split() {
                Ok(None) => {}
                Ok(Some(sibling_bytes)) => {
                    let retained_progress = match engine.progress() {
                        Ok(p) => p,
                        Err(err) => {
                            return reporter
                                .send_failure(
                                    "solver_error",
                                    &err,
                                    progress.nodes,
                                    progress.pruned,
                                )
                                .await;
                        }
                    };
                    let retained_ckpt_bytes = match compute_rpc::encode_checkpoint(&engine) {
                        Ok((bytes, _)) => bytes,
                        Err(err) => {
                            return reporter
                                .send_failure(
                                    "checkpoint_error",
                                    &err.message,
                                    retained_progress.nodes,
                                    retained_progress.pruned,
                                )
                                .await;
                        }
                    };
                    let retained_inc_bytes = match retained_progress.best.as_ref() {
                        Some(best) => match compute_rpc::encode_solution(best) {
                            Ok((bytes, _)) => Some(bytes),
                            Err(err) => {
                                return reporter
                                    .send_failure(
                                        "solution_error",
                                        &err.message,
                                        retained_progress.nodes,
                                        retained_progress.pruned,
                                    )
                                    .await;
                            }
                        },
                        None => None,
                    };
                    match reporter
                        .send(
                            proto::ReportKind::Split,
                            proto::Counters {
                                nodes: retained_progress.nodes,
                                pruned: retained_progress.pruned,
                            },
                            retained_progress.upper_bound,
                            retained_inc_bytes,
                            Some(retained_ckpt_bytes),
                            Some(sibling_bytes),
                            None,
                            None,
                            false,
                        )
                        .await
                    {
                        Ok(true) => return TaskOutcome::Cancelled,
                        Ok(false) => {
                            progress = retained_progress;
                            shared.update_counters(progress.nodes, progress.pruned);
                            last_reported_best = progress.best.clone();
                            last_checkpoint = Instant::now();
                            continue;
                        }
                        Err(outcome) => return outcome,
                    }
                }
                Err(err) => {
                    return reporter
                        .send_failure("split_error", &err, progress.nodes, progress.pruned)
                        .await;
                }
            }
        }

        // Advance bounded node batches off the async reactor.
        let slice_shared = Arc::clone(shared);
        let prev_best_for_slice = last_reported_best.clone();
        let slice_res = tokio::task::spawn_blocking(move || -> (Engine, Result<Progress, String>) {
            let start = Instant::now();
            let mut latest = engine.progress();
            while let Ok(ref p) = latest {
                if p.complete
                    || slice_shared.stop_work.load(Ordering::Acquire)
                    || start.elapsed() >= slice_cap
                {
                    break;
                }
                latest = engine.advance(node_batch);
                if let Ok(ref cur) = latest {
                    slice_shared.update_counters(cur.nodes, cur.pruned);
                    if is_improvement(prev_best_for_slice.as_ref(), cur.best.as_ref()) {
                        break;
                    }
                    let expired = slice_shared
                        .lock()
                        .active_lease
                        .as_ref()
                        .is_some_and(|a| Instant::now() >= a.expires_at);
                    if expired {
                        slice_shared.stop_work.store(true, Ordering::Release);
                        break;
                    }
                }
            }
            (engine, latest)
        })
        .await;

        let (returned_engine, step_result) = match slice_res {
            Ok(pair) => pair,
            Err(err) => {
                return reporter
                    .send_failure(
                        "solver_panic",
                        &format!("solver worker task failed: {err}"),
                        progress.nodes,
                        progress.pruned,
                    )
                    .await;
            }
        };
        engine = returned_engine;
        progress = match step_result {
            Ok(p) => p,
            Err(err) => {
                return reporter
                    .send_failure("solver_error", &err, progress.nodes, progress.pruned)
                    .await;
            }
        };
        shared.update_counters(progress.nodes, progress.pruned);

        if let Some(reason) = shared.stop_reason(shutdown) {
            if *shutdown.borrow() && reason == TaskOutcome::Cancelled {
                continue; // handled at top of loop with best-effort checkpoint
            }
            return reason;
        }

        if progress.complete {
            continue; // handled at top of loop
        }

        if is_improvement(last_reported_best.as_ref(), progress.best.as_ref()) {
            let best = progress.best.as_ref().expect("improvement has best");
            let inc_bytes = match compute_rpc::encode_solution(best) {
                Ok((bytes, _)) => bytes,
                Err(err) => {
                    return reporter
                        .send_failure("solution_error", &err.message, progress.nodes, progress.pruned)
                        .await;
                }
            };
            let ckpt_bytes = compute_rpc::encode_checkpoint(&engine).ok().map(|(b, _)| b);
            match reporter
                .send(
                    proto::ReportKind::Improve,
                    proto::Counters {
                        nodes: progress.nodes,
                        pruned: progress.pruned,
                    },
                    progress.upper_bound,
                    Some(inc_bytes),
                    ckpt_bytes,
                    None,
                    None,
                    None,
                    false,
                )
                .await
            {
                Ok(true) => return TaskOutcome::Cancelled,
                Ok(false) => {
                    last_reported_best = progress.best.clone();
                    last_checkpoint = Instant::now();
                }
                Err(outcome) => return outcome,
            }
        } else if last_checkpoint.elapsed() >= config.checkpoint_interval {
            if let Ok((ckpt_bytes, _)) = compute_rpc::encode_checkpoint(&engine) {
                let inc_bytes = progress
                    .best
                    .as_ref()
                    .and_then(|s| compute_rpc::encode_solution(s).ok().map(|(b, _)| b));
                match reporter
                    .send(
                        proto::ReportKind::Checkpoint,
                        proto::Counters {
                            nodes: progress.nodes,
                            pruned: progress.pruned,
                        },
                        progress.upper_bound,
                        inc_bytes,
                        Some(ckpt_bytes),
                        None,
                        None,
                        None,
                        false,
                    )
                    .await
                {
                    Ok(true) => return TaskOutcome::Cancelled,
                    Ok(false) => {
                        last_checkpoint = Instant::now();
                    }
                    Err(outcome) => return outcome,
                }
            }
        }

        tokio::task::yield_now().await;
    }
}

async fn execute_search_task(
    fetch_client: &mut CoordinatorClient,
    reporter: &mut Reporter<'_>,
    config: &WorkerConfig,
    task: proto::Task,
    lease: proto::Lease,
    shared: &Arc<SharedContext>,
    shutdown: &mut watch::Receiver<bool>,
) -> TaskOutcome {
    if task.checkpoint.is_some() || task.incumbent.is_some() {
        return reporter
            .send_failure(
                "invalid_task",
                "search task must not carry checkpoint or incumbent",
                0,
                0,
            )
            .await;
    }

    let Some(input_ref) = task.input.as_ref() else {
        return reporter
            .send_failure("invalid_input", "task missing input reference", 0, 0)
            .await;
    };

    let input_bytes = match fetch_input_bytes(
        fetch_client,
        &lease,
        input_ref,
        config.rpc_timeout,
        shared,
        shutdown,
    )
    .await
    {
        Ok(bytes) => bytes,
        Err(FetchError::Stopped(outcome)) => return outcome,
        Err(FetchError::InvalidInput(msg)) => {
            return reporter.send_failure("invalid_input", &msg, 0, 0).await;
        }
        Err(FetchError::SessionLost) => {
            shared.mark_session_lost();
            return TaskOutcome::SessionLost;
        }
    };

    let search_input = match compute_rpc::decode_search_input(&input_bytes, &input_ref.sha256_hex) {
        Ok(input) => input,
        Err(err) => {
            return reporter
                .send_failure("invalid_search_input", &err.message, 0, 0)
                .await;
        }
    };

    if search_input.query.revision != task.revision {
        return reporter
            .send_failure(
                "revision_mismatch",
                &format!(
                    "search query revision '{}' does not match task revision '{}'",
                    search_input.query.revision, task.revision
                ),
                0,
                0,
            )
            .await;
    }
    if u32::from(search_input.query.role.version) != task.score_version {
        return reporter
            .send_failure(
                "unsupported_score_version",
                &format!(
                    "search role version {} does not match task score_version {}",
                    search_input.query.role.version, task.score_version
                ),
                0,
                0,
            )
            .await;
    }

    if let Some(reason) = shared.stop_reason(shutdown) {
        return reason;
    }

    let search_handle = tokio::task::spawn_blocking(move || {
        ranked_search::search_shard(&search_input.query, search_input.shard, &search_input.players)
    });
    tokio::pin!(search_handle);

    let search_res = loop {
        if let Some(reason) = shared.stop_reason(shutdown) {
            return reason;
        }
        let ttl_left = shared.remaining_ttl().unwrap_or(Duration::ZERO);
        if ttl_left.is_zero() {
            shared.stop_work.store(true, Ordering::Release);
            return TaskOutcome::LeaseExpired;
        }
        tokio::select! {
            res = &mut search_handle => break res,
            _ = tokio::time::sleep(ttl_left) => {
                shared.stop_work.store(true, Ordering::Release);
                return TaskOutcome::LeaseExpired;
            }
            _ = shared.event.notified() => {
                if let Some(reason) = shared.stop_reason(shutdown) {
                    return reason;
                }
            }
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() {
                    return TaskOutcome::Cancelled;
                }
            }
        }
    };

    let result = match search_res {
        Ok(Ok(res)) => res,
        Ok(Err(err)) => {
            return reporter
                .send_failure("invalid_search_input", &err, 0, 0)
                .await;
        }
        Err(err) => {
            return reporter
                .send_failure(
                    "search_panic",
                    &format!("search worker task failed: {err}"),
                    0,
                    0,
                )
                .await;
        }
    };

    shared.update_counters(result.scanned, 0);

    let result_bytes = match compute_rpc::encode_search_result(&result) {
        Ok(bytes) => bytes,
        Err(err) => {
            return reporter
                .send_failure("search_result_error", &err.message, result.scanned, 0)
                .await;
        }
    };

    if let Some(reason) = shared.stop_reason(shutdown) {
        return reason;
    }

    match reporter
        .send(
            proto::ReportKind::Complete,
            proto::Counters {
                nodes: result.scanned,
                pruned: 0,
            },
            None,
            None,
            None,
            None,
            Some(result_bytes),
            None,
            false,
        )
        .await
    {
        Ok(true) => TaskOutcome::Cancelled,
        Ok(false) => TaskOutcome::Completed,
        Err(outcome) => outcome,
    }
}

fn offer_incumbent_bytes(engine: &mut Engine, bytes: &[u8]) -> Result<bool, String> {
    let digest = compute_rpc::sha256_hex(bytes);
    let solution = compute_rpc::decode_solution(bytes, &digest).map_err(|err| err.message)?;
    engine.offer(&solution)
}

enum FetchError {
    Stopped(TaskOutcome),
    InvalidInput(String),
    SessionLost,
}

async fn fetch_input_bytes(
    client: &mut CoordinatorClient,
    lease: &proto::Lease,
    input_ref: &proto::InputRef,
    rpc_timeout: Duration,
    shared: &Arc<SharedContext>,
    shutdown: &mut watch::Receiver<bool>,
) -> Result<Vec<u8>, FetchError> {
    let mut assembler =
        ChunkAssembler::new(input_ref).map_err(|err| FetchError::InvalidInput(err.message))?;

    while !assembler.is_complete() {
        if let Some(reason) = shared.stop_reason(shutdown) {
            return Err(FetchError::Stopped(reason));
        }

        let offset = assembler.bytes_received();
        let remaining = input_ref.length_bytes.saturating_sub(offset);
        let max_bytes = remaining.min(MAX_CHUNK_BYTES as u64) as u32;
        let req = proto::FetchChunkRequest {
            protocol_version: PROTOCOL_VERSION,
            lease: Some(lease.clone()),
            sha256_hex: input_ref.sha256_hex.clone(),
            offset,
            max_bytes,
        };
        compute_rpc::validate_fetch_chunk_request(&req)
            .map_err(|err| FetchError::InvalidInput(err.message))?;

        let mut retries = 0usize;
        let resp = loop {
            let ttl_left = shared.remaining_ttl().unwrap_or(Duration::ZERO);
            if ttl_left.is_zero() {
                return Err(FetchError::Stopped(TaskOutcome::LeaseExpired));
            }
            let call_timeout = rpc_timeout.min(ttl_left);

            let res = tokio::select! {
                res = client.fetch_chunk(timed_request(req.clone(), call_timeout)) => res,
                _ = tokio::time::sleep(ttl_left) => {
                    return Err(FetchError::Stopped(TaskOutcome::LeaseExpired));
                }
                _ = shared.event.notified() => {
                    if let Some(reason) = shared.stop_reason(shutdown) {
                        return Err(FetchError::Stopped(reason));
                    }
                    continue;
                }
                changed = shutdown.changed() => {
                    if changed.is_err() || *shutdown.borrow() {
                        return Err(FetchError::Stopped(TaskOutcome::Cancelled));
                    }
                    continue;
                }
            };

            match res {
                Ok(ok) => break ok.into_inner(),
                Err(status) => {
                    if status.code() == Code::Aborted {
                        shared.mark_cancel();
                        return Err(FetchError::Stopped(TaskOutcome::Cancelled));
                    }
                    if matches!(
                        status.code(),
                        Code::InvalidArgument
                            | Code::FailedPrecondition
                            | Code::NotFound
                            | Code::ResourceExhausted
                    ) {
                        return Err(FetchError::InvalidInput(status.message().to_string()));
                    }
                    if is_transient_rpc_code(status.code()) && retries < MAX_CHUNK_TRANSIENT_RETRIES
                    {
                        retries += 1;
                        let delay = Duration::from_millis(CHUNK_RETRY_BASE_MS * retries as u64);
                        if matches!(
                            sleep_or_wake(delay, shared, &None, shutdown).await,
                            SleepStop::Shutdown
                        ) {
                            return Err(FetchError::Stopped(TaskOutcome::Cancelled));
                        }
                        if let Some(reason) = shared.stop_reason(shutdown) {
                            return Err(FetchError::Stopped(reason));
                        }
                        continue;
                    }
                    return Err(FetchError::SessionLost);
                }
            }
        };

        compute_rpc::validate_fetch_chunk_response(&resp, &req)
            .map_err(|err| FetchError::InvalidInput(err.message))?;
        assembler
            .push(&resp)
            .map_err(|err| FetchError::InvalidInput(err.message))?;
    }

    assembler
        .finish()
        .map_err(|err| FetchError::InvalidInput(err.message))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_coordinator_url_enforces_https_and_rejects_secrets() {
        let (uri, domain) = validate_coordinator_url("https://coord.example.com:8443").unwrap();
        assert_eq!(uri.scheme_str(), Some("https"));
        assert_eq!(domain, "coord.example.com");

        let (_, ip4) = validate_coordinator_url("https://127.0.0.1:12345").unwrap();
        assert_eq!(ip4, "127.0.0.1");

        let (_, ip6) = validate_coordinator_url("https://[::1]:12345").unwrap();
        assert_eq!(ip6, "::1");

        assert!(validate_coordinator_url("http://127.0.0.1:12345").is_err());
        assert!(validate_coordinator_url("https://user:pass@127.0.0.1:12345").is_err());
        assert!(validate_coordinator_url("https://127.0.0.1:12345?token=secret").is_err());
        assert!(validate_coordinator_url("https://127.0.0.1:12345#frag").is_err());
        assert!(validate_coordinator_url("https://127.0.0.1:12345/api").is_err());
        assert!(validate_coordinator_url(" https://127.0.0.1:12345").is_err());
    }

    #[test]
    fn heartbeat_directives_renew_only_exact_matching_lease() {
        let now = Instant::now();
        let active_lease = proto::Lease {
            job_id: "job-1".to_string(),
            task_id: "task-1".to_string(),
            generation: 2,
            session_id: "sess-a".to_string(),
        };
        let original_expiry = now + Duration::from_secs(1);
        let mut state = SharedState {
            active_lease: Some(ActiveLease {
                lease: active_lease.clone(),
                expires_at: original_expiry,
                nodes: 0,
                pruned: 0,
                cancel_requested: false,
                split_requested: false,
                pending_incumbents: Vec::new(),
            }),
            session_lost: false,
        };

        let stale_gen = proto::LeaseDirective {
            lease: Some(proto::Lease {
                generation: 1,
                ..active_lease.clone()
            }),
            lease_ttl_ms: 30_000,
            cancel: true,
            split: true,
            incumbent: Some(b"bad".to_vec()),
        };
        let wrong_sess = proto::LeaseDirective {
            lease: Some(proto::Lease {
                session_id: "sess-b".to_string(),
                ..active_lease.clone()
            }),
            lease_ttl_ms: 30_000,
            cancel: true,
            split: true,
            incumbent: None,
        };
        let res = apply_heartbeat_directives(&mut state, &[stale_gen, wrong_sess], now);
        assert!(!res.renewed);
        assert!(!res.cancelled);
        assert!(!res.split);
        assert_eq!(res.ignored_non_matching, 2);
        assert_eq!(state.active_lease.as_ref().unwrap().expires_at, original_expiry);
        assert!(!state.active_lease.as_ref().unwrap().cancel_requested);

        let matching = proto::LeaseDirective {
            lease: Some(active_lease),
            lease_ttl_ms: 15_000,
            cancel: false,
            split: true,
            incumbent: Some(b"ok".to_vec()),
        };
        let res = apply_heartbeat_directives(&mut state, &[matching], now);
        assert!(res.renewed);
        assert!(!res.cancelled);
        assert!(res.split);
        assert!(res.received_incumbent);
        assert_eq!(
            state.active_lease.as_ref().unwrap().expires_at,
            now + Duration::from_millis(15_000)
        );
        assert_eq!(
            state.active_lease.as_ref().unwrap().pending_incumbents.len(),
            1
        );
    }

    #[test]
    fn backoff_and_error_truncation_are_bounded() {
        let max = Duration::from_secs(1);
        assert_eq!(next_backoff(Duration::from_millis(300), max), Duration::from_millis(600));
        assert_eq!(next_backoff(Duration::from_millis(600), max), max);

        let long = "é".repeat(MAX_ERROR_MESSAGE_LEN);
        let truncated = truncate_error_message(&long);
        assert!(truncated.len() <= MAX_ERROR_MESSAGE_LEN);
        assert!(std::str::from_utf8(truncated.as_bytes()).is_ok());
    }
}
