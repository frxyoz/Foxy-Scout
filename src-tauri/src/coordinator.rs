//! Production mTLS gRPC coordinator backed by the PostgreSQL lease scheduler.
//!
//! Compiled only when both `cluster-store` and `cluster-rpc` features are
//! enabled. Implements all five `foxy.compute.v1.Coordinator` RPCs, delegating
//! to [`Scheduler`] on a bounded pool of synchronous PostgreSQL connections
//! running on blocking threads without holding a single mutex across requests.
//!
//! # Security boundaries
//! - Enforces mandatory mutual TLS via [`worker::load_server_tls_config`] and
//!   derives every worker's certificate fingerprint strictly from the
//!   authenticated TLS peer leaf certificate DER bytes (never RPC metadata).
//! - Accepts `NoTls` PostgreSQL connections only to explicit local Unix socket
//!   directories or loopback IP addresses (`127.0.0.0/8`, `::1`).
//! - Sanitizes all gRPC error statuses and diagnostics so database errors,
//!   DSNs, passwords, and SQL statements are never exposed.

use std::fmt;
use std::net::{IpAddr, SocketAddr};
use std::str::FromStr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use postgres::config::{Host, SslMode};
use postgres::{Client, Config as PgConfig, NoTls};
use tokio::net::TcpListener;
use tokio::sync::{watch, Semaphore};
use tokio::time::MissedTickBehavior;
use tonic::transport::server::TcpIncoming;
use tonic::transport::{Server, ServerTlsConfig};
use tonic::{Request, Response, Status};

use crate::compute_rpc::{
    self, proto, MAX_LEASE_TTL_MS, MAX_MESSAGE_BYTES, MIN_LEASE_TTL_MS,
};
use crate::scheduler::{self, Scheduler};
use crate::worker::{self, TlsFiles};

/// Default coordinator gRPC bind address (loopback only).
pub const DEFAULT_LISTEN_ADDR: &str = "127.0.0.1:50051";
/// Default task lease duration in milliseconds.
pub const DEFAULT_LEASE_MS: u64 = 15_000;
/// Default maximum task attempts before failure.
pub const DEFAULT_MAX_ATTEMPTS: u32 = 4;
/// Default number of pooled synchronous PostgreSQL connections.
pub const DEFAULT_POOL_SIZE: usize = 8;
/// Upper bound on pooled PostgreSQL connections.
pub const MAX_POOL_SIZE: usize = 64;
/// Default per-connection concurrent RPC limit.
pub const DEFAULT_MAX_CONCURRENT_REQUESTS: usize = 32;
/// Upper bound on per-connection concurrent RPC limit.
pub const MAX_CONCURRENT_REQUESTS: usize = 1024;
/// Default RPC and pool-acquire timeout.
pub const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(15);

const MIN_REAP_INTERVAL_MS: u64 = 250;
const MAX_REAP_INTERVAL_MS: u64 = 2_000;
const DEFAULT_PG_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// Runtime configuration for the production coordinator server.
#[derive(Clone)]
pub struct CoordinatorConfig {
    pub database_url: String,
    pub listen_addr: SocketAddr,
    pub tls: TlsFiles,
    pub lease_ms: u64,
    pub max_attempts: u32,
    pub pool_size: usize,
    pub max_concurrent_requests: usize,
    pub request_timeout: Duration,
    pub reap_interval: Duration,
}

impl fmt::Debug for CoordinatorConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CoordinatorConfig")
            .field("database_url", &"<redacted>")
            .field("listen_addr", &self.listen_addr)
            .field("tls", &self.tls)
            .field("lease_ms", &self.lease_ms)
            .field("max_attempts", &self.max_attempts)
            .field("pool_size", &self.pool_size)
            .field("max_concurrent_requests", &self.max_concurrent_requests)
            .field("request_timeout", &self.request_timeout)
            .field("reap_interval", &self.reap_interval)
            .finish()
    }
}

impl CoordinatorConfig {
    /// Returns the default periodic reap interval derived from `lease_ms`.
    pub fn default_reap_interval(lease_ms: u64) -> Duration {
        let ms = (lease_ms / 2).clamp(MIN_REAP_INTERVAL_MS, MAX_REAP_INTERVAL_MS);
        Duration::from_millis(ms)
    }

    fn validate(&self) -> Result<PgConfig, CoordinatorError> {
        let pg_config = validate_local_pg_url(&self.database_url)?;
        if !(MIN_LEASE_TTL_MS..=MAX_LEASE_TTL_MS).contains(&self.lease_ms) {
            return Err(CoordinatorError::Config(format!(
                "lease TTL {} ms must be in [{MIN_LEASE_TTL_MS}, {MAX_LEASE_TTL_MS}]",
                self.lease_ms
            )));
        }
        if self.max_attempts == 0 || self.max_attempts > i32::MAX as u32 {
            return Err(CoordinatorError::Config(format!(
                "max attempts {} must be in [1, {}]",
                self.max_attempts,
                i32::MAX
            )));
        }
        if self.pool_size == 0 || self.pool_size > MAX_POOL_SIZE {
            return Err(CoordinatorError::Config(format!(
                "pool size {} must be in [1, {MAX_POOL_SIZE}]",
                self.pool_size
            )));
        }
        if self.max_concurrent_requests == 0
            || self.max_concurrent_requests > MAX_CONCURRENT_REQUESTS
        {
            return Err(CoordinatorError::Config(format!(
                "max concurrent requests {} must be in [1, {MAX_CONCURRENT_REQUESTS}]",
                self.max_concurrent_requests
            )));
        }
        if self.request_timeout.is_zero() {
            return Err(CoordinatorError::Config(
                "request timeout must be > 0".to_string(),
            ));
        }
        if self.reap_interval.is_zero() {
            return Err(CoordinatorError::Config(
                "reap interval must be > 0".to_string(),
            ));
        }
        Ok(pg_config)
    }
}

/// Errors returned by coordinator configuration, setup, or serving.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CoordinatorError {
    Config(String),
    Tls(String),
    Database(String),
    Bind(String),
    Serve(String),
}

impl fmt::Display for CoordinatorError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Config(msg) => write!(f, "configuration error: {msg}"),
            Self::Tls(msg) => write!(f, "TLS error: {msg}"),
            Self::Database(msg) => write!(f, "database error: {msg}"),
            Self::Bind(msg) => write!(f, "bind error: {msg}"),
            Self::Serve(msg) => write!(f, "server error: {msg}"),
        }
    }
}

impl std::error::Error for CoordinatorError {}

/// Validates that `raw` is an explicit local Unix-socket or loopback-IP
/// PostgreSQL connection specification suitable for `NoTls`.
///
/// Never echoes `raw` or raw parser errors in returned error messages so
/// embedded credentials cannot leak into logs or status text.
pub fn validate_local_pg_url(raw: &str) -> Result<PgConfig, CoordinatorError> {
    if raw.is_empty() || raw.trim() != raw {
        return Err(CoordinatorError::Config(
            "FSS_DATABASE_URL must be non-empty without surrounding whitespace".to_string(),
        ));
    }
    if raw.chars().any(|c| c.is_control()) {
        return Err(CoordinatorError::Config(
            "FSS_DATABASE_URL must not contain control characters".to_string(),
        ));
    }

    let mut cfg = PgConfig::from_str(raw).map_err(|_| {
        CoordinatorError::Config(
            "FSS_DATABASE_URL could not be parsed as a valid PostgreSQL connection string"
                .to_string(),
        )
    })?;

    if cfg.get_ssl_mode() == SslMode::Require {
        return Err(CoordinatorError::Config(
            "FSS_DATABASE_URL sslmode=require is unsupported with local NoTls mode".to_string(),
        ));
    }

    let hosts = cfg.get_hosts();
    let hostaddrs = cfg.get_hostaddrs();
    if hosts.is_empty() && hostaddrs.is_empty() {
        return Err(CoordinatorError::Config(
            "FSS_DATABASE_URL must explicitly specify a local Unix socket path or loopback IP"
                .to_string(),
        ));
    }

    for host in hosts {
        match host {
            #[cfg(unix)]
            Host::Unix(path) => {
                if path.as_os_str().is_empty() || !path.is_absolute() {
                    return Err(CoordinatorError::Config(
                        "FSS_DATABASE_URL Unix socket host must be an absolute path".to_string(),
                    ));
                }
            }
            Host::Tcp(name) => {
                let is_loopback = IpAddr::from_str(name)
                    .map(|ip| ip.is_loopback())
                    .unwrap_or(false);
                if !is_loopback {
                    return Err(CoordinatorError::Config(
                        "FSS_DATABASE_URL TCP host must be an explicit loopback IP address (127.0.0.1 or ::1)"
                            .to_string(),
                    ));
                }
            }
        }
    }

    for addr in hostaddrs {
        if !addr.is_loopback() {
            return Err(CoordinatorError::Config(
                "FSS_DATABASE_URL hostaddr must be a loopback IP address".to_string(),
            ));
        }
    }

    if cfg.get_connect_timeout().is_none() {
        cfg.connect_timeout(DEFAULT_PG_CONNECT_TIMEOUT);
    }

    Ok(cfg)
}

/// Opens a validated local `NoTls` PostgreSQL connection without leaking DSN
/// details on failure.
pub fn connect_local_pg(database_url: &str) -> Result<Client, CoordinatorError> {
    let pg_config = validate_local_pg_url(database_url)?;
    pg_config
        .connect(NoTls)
        .map_err(|_| CoordinatorError::Database("failed to connect to local PostgreSQL".to_string()))
}

/// Validated, migrated coordinator state ready to bind and serve.
pub struct PreparedCoordinator {
    pool: Arc<SchedulerPool>,
    tls_config: ServerTlsConfig,
    listen_addr: SocketAddr,
    max_concurrent_requests: usize,
    request_timeout: Duration,
    reap_interval: Duration,
}

impl PreparedCoordinator {
    /// Returns the configured listen address.
    pub fn listen_addr(&self) -> SocketAddr {
        self.listen_addr
    }
}

struct SchedulerPool {
    pg_config: PgConfig,
    lease_ms: u64,
    max_attempts: u32,
    permits: Arc<Semaphore>,
    idle: Mutex<Vec<Scheduler>>,
    acquire_timeout: Duration,
}

impl SchedulerPool {
    fn new_migrated(config: &CoordinatorConfig, pg_config: PgConfig) -> Result<Self, CoordinatorError> {
        let mut initial_client = pg_config.connect(NoTls).map_err(|_| {
            CoordinatorError::Database("failed to connect to local PostgreSQL".to_string())
        })?;
        scheduler::migrate(&mut initial_client).map_err(|_| {
            CoordinatorError::Database("failed to apply scheduler schema migration".to_string())
        })?;
        let initial =
            Scheduler::new(initial_client, config.lease_ms, config.max_attempts).map_err(|msg| {
                CoordinatorError::Config(msg)
            })?;

        Ok(Self {
            pg_config,
            lease_ms: config.lease_ms,
            max_attempts: config.max_attempts,
            permits: Arc::new(Semaphore::new(config.pool_size)),
            idle: Mutex::new(vec![initial]),
            acquire_timeout: config.request_timeout,
        })
    }

    fn take_or_connect(&self) -> Result<Scheduler, String> {
        let existing = self
            .idle
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .pop();
        if let Some(scheduler) = existing {
            return Ok(scheduler);
        }
        let client = self
            .pg_config
            .connect(NoTls)
            .map_err(|_| "connection closed: failed to connect to PostgreSQL".to_string())?;
        Scheduler::new(client, self.lease_ms, self.max_attempts)
    }

    fn return_scheduler(&self, scheduler: Scheduler) {
        self.idle
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(scheduler);
    }

    async fn run_reap(self: &Arc<Self>) -> Result<u64, String> {
        let Ok(permit) = Arc::clone(&self.permits).try_acquire_owned() else {
            return Ok(0);
        };
        let pool = Arc::clone(self);
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            let mut scheduler = pool.take_or_connect()?;
            let res = scheduler.reap();
            let drop_conn = matches!(&res, Err(msg) if is_connection_loss(msg));
            if !drop_conn {
                pool.return_scheduler(scheduler);
            }
            res
        })
        .await
        .map_err(|_| "reap task panicked".to_string())?
    }
}

#[derive(Clone)]
struct CoordinatorService {
    pool: Arc<SchedulerPool>,
}

impl CoordinatorService {
    async fn run<T, F>(&self, op: F) -> Result<T, Status>
    where
        T: Send + 'static,
        F: FnOnce(&mut Scheduler) -> Result<T, String> + Send + 'static,
    {
        let permit = tokio::time::timeout(
            self.pool.acquire_timeout,
            Arc::clone(&self.pool.permits).acquire_owned(),
        )
        .await
        .map_err(|_| Status::resource_exhausted("coordinator busy; retry shortly"))?
        .map_err(|_| Status::unavailable("coordinator shutting down"))?;

        let pool = Arc::clone(&self.pool);
        let result = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            let mut scheduler = pool.take_or_connect()?;
            let res = op(&mut scheduler);
            let drop_conn = matches!(&res, Err(msg) if is_connection_loss(msg));
            if !drop_conn {
                pool.return_scheduler(scheduler);
            }
            res
        })
        .await
        .map_err(|_| Status::internal("coordinator worker task failed"))?;

        result.map_err(|err| map_scheduler_error(&err))
    }
}

/// Extracts the SHA-256 fingerprint strictly from the authenticated TLS peer
/// leaf certificate DER bytes. Never reads RPC metadata headers.
fn peer_cert_fingerprint<T>(request: &Request<T>) -> Result<String, Status> {
    let certs = request
        .peer_certs()
        .ok_or_else(|| Status::unauthenticated("missing authenticated client certificate"))?;
    let leaf = certs
        .first()
        .ok_or_else(|| Status::unauthenticated("missing client leaf certificate"))?;
    let der = leaf.as_ref();
    if der.is_empty() {
        return Err(Status::unauthenticated("empty client leaf certificate"));
    }
    Ok(compute_rpc::sha256_hex(der))
}

fn is_connection_loss(err: &str) -> bool {
    let lower = err.to_ascii_lowercase();
    lower.contains("connection closed")
        || lower.contains("closed connection")
        || lower.contains("broken pipe")
        || lower.contains("connection reset")
        || lower.contains("unexpected eof")
        || lower.contains("terminating connection")
        || lower.contains("error communicating with server")
}

/// Maps scheduler error strings to sanitized gRPC statuses without exposing
/// PostgreSQL diagnostics, DSNs, credentials, or SQL text.
fn map_scheduler_error(err: &str) -> Status {
    let lower = err.to_ascii_lowercase();

    if is_connection_loss(err) {
        return Status::unavailable("scheduler storage unavailable");
    }
    if lower.contains("unsupported score_version") || lower.contains("unsupported operation") {
        return Status::unimplemented("unsupported version or operation");
    }
    if lower.contains("peer certificate does not match")
        || lower.contains("bound to a different certificate")
        || lower.contains("worker session does not match")
    {
        return Status::permission_denied("worker certificate or session mismatch");
    }
    if lower.contains("chunk fetch denied") {
        return Status::permission_denied("chunk fetch denied for lease");
    }
    if lower.contains("unknown worker session")
        || lower.contains("unknown worker ")
        || lower.contains("has been fenced or deactivated")
        || lower.contains("invalid peer certificate")
    {
        return Status::unauthenticated("invalid or inactive worker session");
    }
    if lower.contains("not found") {
        return Status::not_found("requested resource not found");
    }
    if lower.contains("exceeds registered capacity") {
        return Status::invalid_argument("requested capacity exceeds registered limit");
    }
    if lower.contains("stale")
        || lower.contains("report_seq")
        || lower.contains("changed replay")
        || lower.contains("job conflict")
        || lower.contains("expired")
        || lower.contains("cancelled")
        || lower.contains("not running")
        || lower.contains("not exhausted")
        || lower.contains("regress")
        || lower.contains("mismatch")
        || lower.contains("base checkpoint")
        || lower.contains("no acknowledged")
        || lower.contains("split rejected")
        || lower.contains("complete rejected")
        || lower.contains("failure rejected")
        || lower.contains("report rejected")
        || lower.contains("not supported")
    {
        return Status::failed_precondition("lease or precondition rejected");
    }
    if lower.contains("invalid ")
        || lower.contains("decode ")
        || lower.contains("encode ")
        || lower.contains("overflow")
        || lower.contains("exceeds postgresql")
    {
        return Status::invalid_argument("invalid request or payload");
    }

    Status::internal("internal scheduler error")
}

#[tonic::async_trait]
impl proto::coordinator_server::Coordinator for CoordinatorService {
    async fn register(
        &self,
        request: Request<proto::RegisterRequest>,
    ) -> Result<Response<proto::RegisterResponse>, Status> {
        let peer = peer_cert_fingerprint(&request)?;
        let req = request.into_inner();
        compute_rpc::validate_register_request(&req)?;
        if req.score_version != scheduler::SCORE_VERSION {
            return Err(Status::unimplemented("unsupported score_version"));
        }
        let resp = self.run(move |s| s.register(&peer, req)).await?;
        Ok(Response::new(resp))
    }

    async fn heartbeat(
        &self,
        request: Request<proto::HeartbeatRequest>,
    ) -> Result<Response<proto::HeartbeatResponse>, Status> {
        let peer = peer_cert_fingerprint(&request)?;
        let req = request.into_inner();
        compute_rpc::validate_heartbeat_request(&req)?;
        let resp = self.run(move |s| s.heartbeat(&peer, req)).await?;
        Ok(Response::new(resp))
    }

    async fn acquire(
        &self,
        request: Request<proto::AcquireRequest>,
    ) -> Result<Response<proto::AcquireResponse>, Status> {
        let peer = peer_cert_fingerprint(&request)?;
        let req = request.into_inner();
        compute_rpc::validate_acquire_request(&req)?;
        let resp = self.run(move |s| s.acquire(&peer, req)).await?;
        Ok(Response::new(resp))
    }

    async fn report(
        &self,
        request: Request<proto::ReportRequest>,
    ) -> Result<Response<proto::ReportResponse>, Status> {
        let peer = peer_cert_fingerprint(&request)?;
        let req = request.into_inner();
        compute_rpc::validate_report_request(&req, None)?;
        let resp = self.run(move |s| s.report(&peer, req)).await?;
        Ok(Response::new(resp))
    }

    async fn fetch_chunk(
        &self,
        request: Request<proto::FetchChunkRequest>,
    ) -> Result<Response<proto::FetchChunkResponse>, Status> {
        let peer = peer_cert_fingerprint(&request)?;
        let req = request.into_inner();
        compute_rpc::validate_fetch_chunk_request(&req)?;
        let resp = self.run(move |s| s.fetch(&peer, req)).await?;
        Ok(Response::new(resp))
    }
}

/// Validates config, loads mandatory mTLS server identity, connects to local
/// PostgreSQL, and runs the scheduler schema migration once before serving.
pub async fn prepare(config: CoordinatorConfig) -> Result<PreparedCoordinator, CoordinatorError> {
    let pg_config = config.validate()?;
    let tls_config = worker::load_server_tls_config(&config.tls)
        .map_err(|err| CoordinatorError::Tls(err.to_string()))?;

    let cfg_for_pool = config.clone();
    let pool = tokio::task::spawn_blocking(move || SchedulerPool::new_migrated(&cfg_for_pool, pg_config))
        .await
        .map_err(|_| CoordinatorError::Database("migration task failed".to_string()))??;

    Ok(PreparedCoordinator {
        pool: Arc::new(pool),
        tls_config,
        listen_addr: config.listen_addr,
        max_concurrent_requests: config.max_concurrent_requests,
        request_timeout: config.request_timeout,
        reap_interval: config.reap_interval,
    })
}

/// Serves an already-prepared coordinator on `listener` with periodic lease
/// reaping and graceful shutdown.
pub async fn serve_prepared(
    prepared: PreparedCoordinator,
    listener: TcpListener,
    mut shutdown: watch::Receiver<bool>,
) -> Result<(), CoordinatorError> {
    let service = CoordinatorService {
        pool: Arc::clone(&prepared.pool),
    };
    let grpc_service = proto::coordinator_server::CoordinatorServer::new(service)
        .max_decoding_message_size(MAX_MESSAGE_BYTES)
        .max_encoding_message_size(MAX_MESSAGE_BYTES);

    let reap_pool = Arc::clone(&prepared.pool);
    let reap_interval = prepared.reap_interval;
    let mut reap_shutdown = shutdown.clone();
    let reap_task = tokio::spawn(async move {
        let mut ticker = tokio::time::interval(reap_interval);
        ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
        // Skip the immediate initial tick; acquire() also reaps on demand.
        ticker.tick().await;
        loop {
            if *reap_shutdown.borrow() {
                break;
            }
            tokio::select! {
                _ = ticker.tick() => {
                    if *reap_shutdown.borrow() {
                        break;
                    }
                    if reap_pool.run_reap().await.is_err() {
                        eprintln!("foxy-coordinator: periodic lease reap failed");
                    }
                }
                changed = reap_shutdown.changed() => {
                    if changed.is_err() || *reap_shutdown.borrow() {
                        break;
                    }
                }
            }
        }
    });

    let incoming = TcpIncoming::from(listener).with_nodelay(Some(true));
    let serve_result = Server::builder()
        .tls_config(prepared.tls_config)
        .map_err(|err| CoordinatorError::Tls(format!("invalid server TLS config: {err}")))?
        .concurrency_limit_per_connection(prepared.max_concurrent_requests)
        .timeout(prepared.request_timeout)
        .tcp_nodelay(true)
        .add_service(grpc_service)
        .serve_with_incoming_shutdown(incoming, async move {
            if *shutdown.borrow() {
                return;
            }
            loop {
                if shutdown.changed().await.is_err() || *shutdown.borrow() {
                    break;
                }
            }
        })
        .await
        .map_err(|err| CoordinatorError::Serve(format!("gRPC server stopped with error: {err}")));

    let _ = reap_task.await;
    serve_result
}

/// Prepares and serves the coordinator on an already-bound `listener`.
pub async fn serve_with_listener(
    config: CoordinatorConfig,
    listener: TcpListener,
    shutdown: watch::Receiver<bool>,
) -> Result<(), CoordinatorError> {
    let prepared = prepare(config).await?;
    serve_prepared(prepared, listener, shutdown).await
}

/// Prepares, binds `config.listen_addr`, and serves the coordinator until
/// `shutdown` becomes `true`.
pub async fn serve(
    config: CoordinatorConfig,
    shutdown: watch::Receiver<bool>,
) -> Result<(), CoordinatorError> {
    let prepared = prepare(config).await?;
    let listener = TcpListener::bind(prepared.listen_addr)
        .await
        .map_err(|err| CoordinatorError::Bind(format!("failed to bind listener: {err}")))?;
    serve_prepared(prepared, listener, shutdown).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use tonic::Code;

    #[test]
    fn validate_local_pg_url_accepts_loopback_and_unix_socket() {
        assert!(validate_local_pg_url("postgresql://foxy@127.0.0.1:5432/postgres").is_ok());
        assert!(validate_local_pg_url("postgresql://foxy@[::1]:5432/postgres").is_ok());
        assert!(validate_local_pg_url(
            "host=/tmp/foxy-pg-sock port=55432 user=foxy dbname=postgres connect_timeout=5"
        )
        .is_ok());
        assert!(validate_local_pg_url("postgresql://foxy@127.0.0.1:5432/postgres?sslmode=disable").is_ok());
    }

    #[test]
    fn validate_local_pg_url_rejects_remote_ambiguous_or_ssl_require() {
        let cases = [
            "",
            "   ",
            " postgresql://foxy@127.0.0.1:5432/postgres",
            "postgresql://foxy:supersecret@db.example.com:5432/postgres",
            "postgresql://foxy:supersecret@10.0.0.5:5432/postgres",
            "postgresql://foxy:supersecret@localhost:5432/postgres",
            "postgresql://foxy:supersecret@127.0.0.1:5432/postgres?hostaddr=8.8.8.8",
            "postgresql://foxy:supersecret@127.0.0.1:5432/postgres?sslmode=require",
            "dbname=postgres user=foxy",
            "host=relative/socket dbname=postgres",
            "host=127.0.0.1\ndbname=postgres",
        ];
        for raw in cases {
            let err = validate_local_pg_url(raw).expect_err(&format!("must reject: {raw:?}"));
            let msg = err.to_string();
            assert!(
                !msg.contains("supersecret"),
                "error message leaked secret: {msg}"
            );
        }
    }

    #[test]
    fn coordinator_config_debug_redacts_database_url() {
        let cfg = CoordinatorConfig {
            database_url: "postgresql://user:topsecret@127.0.0.1:5432/db".to_string(),
            listen_addr: DEFAULT_LISTEN_ADDR.parse().unwrap(),
            tls: TlsFiles {
                ca_cert_path: "/tmp/ca.pem".into(),
                cert_path: "/tmp/server.pem".into(),
                key_path: "/tmp/server.key".into(),
            },
            lease_ms: DEFAULT_LEASE_MS,
            max_attempts: DEFAULT_MAX_ATTEMPTS,
            pool_size: DEFAULT_POOL_SIZE,
            max_concurrent_requests: DEFAULT_MAX_CONCURRENT_REQUESTS,
            request_timeout: DEFAULT_REQUEST_TIMEOUT,
            reap_interval: CoordinatorConfig::default_reap_interval(DEFAULT_LEASE_MS),
        };
        let dbg = format!("{cfg:?}");
        assert!(!dbg.contains("topsecret"));
        assert!(dbg.contains("<redacted>"));
    }

    #[test]
    fn peer_cert_fingerprint_ignores_metadata() {
        let mut req = Request::new(());
        req.metadata_mut().insert(
            "x-peer-cert-sha256",
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
                .parse()
                .unwrap(),
        );
        let status = peer_cert_fingerprint(&req).expect_err("must reject missing TLS peer cert");
        assert_eq!(status.code(), Code::Unauthenticated);
    }

    #[test]
    fn status_mapping_sanitizes_internal_details() {
        let cases = [
            (
                "begin transaction: FATAL password authentication failed for secretuser",
                Code::Internal,
            ),
            ("connection closed: EOF on socket /secret/path", Code::Unavailable),
            ("unknown worker session", Code::Unauthenticated),
            (
                "peer certificate does not match worker w-1",
                Code::PermissionDenied,
            ),
            ("chunk fetch denied: lease expired", Code::PermissionDenied),
            ("job j-1 not found", Code::NotFound),
            (
                "report rejected: stale report_seq 1; last accepted was 2",
                Code::FailedPrecondition,
            ),
            ("unsupported score_version 99", Code::Unimplemented),
            ("invalid job_id: contains bad chars", Code::InvalidArgument),
        ];
        for (raw, expected_code) in cases {
            let status = map_scheduler_error(raw);
            assert_eq!(status.code(), expected_code, "for error: {raw}");
            assert!(!status.message().contains("secretuser"));
            assert!(!status.message().contains("/secret/path"));
        }
    }
}
