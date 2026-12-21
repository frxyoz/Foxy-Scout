//! Opt-in bounded local process autoscaler for `foxy-worker`.
//!
//! Explicitly launched via the `foxy-scaler` binary only — never installed as
//! a background service and never started by the desktop app automatically.
//!
//! # Security boundaries
//! - Connects to local PostgreSQL strictly via [`coordinator::connect_local_pg`]
//!   and reads only aggregate [`ClusterMetrics`] snapshots.
//! - Spawns only the sibling `foxy-worker` executable directly (no shell) with
//!   `Command::env_clear()` and a minimal `FSS_*` allowlist. Never forwards
//!   `FSS_DATABASE_URL`, `PG*`, or inherited secrets to worker processes.
//! - Requires an explicit loopback `https://` coordinator URL and an explicit
//!   `FSS_SCALER_MAX` bounded to `1..=min(available_parallelism, 8)`.
//! - Manages and terminates only its own spawned `Child` handles; never kills
//!   processes by name.
//! - Never logs DSNs, credentials, or private key contents.

use std::collections::BTreeMap;
use std::env;
use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::str::FromStr;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use tempfile::{Builder as TempDirBuilder, TempDir};
use tokio::sync::watch;

use crate::compute_rpc::{self, MAX_LEASE_TTL_MS, MIN_LEASE_TTL_MS};
use crate::coordinator::{self, DEFAULT_LEASE_MS, DEFAULT_MAX_ATTEMPTS};
use crate::scheduler::{self, ClusterMetrics, Scheduler};
use crate::worker::{self, TlsFiles};

/// Hard upper bound on autoscaler-managed local worker processes.
pub const MAX_SCALER_WORKERS_HARD_CAP: usize = 8;
/// Default poll interval in milliseconds.
pub const DEFAULT_POLL_MS: u64 = 1_000;
/// Default sustained idle cooldown before scaling down an owned worker.
pub const DEFAULT_IDLE_COOLDOWN_MS: u64 = 30_000;
/// Default minimum delay between speculative scale-up spawns.
pub const DEFAULT_SCALE_UP_COOLDOWN_MS: u64 = 1_000;
/// Default warmup grace window for newly spawned workers awaiting registration.
pub const DEFAULT_WARMUP_MS: u64 = 5_000;
/// Default graceful drain timeout before terminating owned children.
pub const DEFAULT_SHUTDOWN_GRACE_MS: u64 = 5_000;
/// Default age threshold after which a running optimization job with no idle
/// slots signals demand for an extra worker to trigger splitting.
pub const DEFAULT_SPLIT_AFTER_MS: u64 = 2_000;
/// Initial exponential backoff after a worker spawn failure.
pub const DEFAULT_FAILURE_BACKOFF_INITIAL: Duration = Duration::from_millis(1_000);
/// Maximum exponential backoff after repeated worker spawn failures.
pub const DEFAULT_FAILURE_BACKOFF_MAX: Duration = Duration::from_secs(30);

const MAX_INSTANCE_ID_LEN: usize = 96;
const SHUTDOWN_POLL_INTERVAL: Duration = Duration::from_millis(25);
const DRAIN_FORCE_KILL_WAIT: Duration = Duration::from_millis(500);
const MIN_METRICS_STALE_FACTOR: u64 = 3;
const MIN_METRICS_MAX_AGE_MS: u64 = 5_000;

/// Returns the platform-bounded maximum allowed `FSS_SCALER_MAX`:
/// `min(available_parallelism, 8)`, at least `1`.
pub fn hard_max_workers() -> usize {
    std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1)
        .clamp(1, MAX_SCALER_WORKERS_HARD_CAP)
}

/// Errors returned by autoscaler configuration or execution.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ScalerError {
    Config(String),
    Database(String),
}

impl fmt::Display for ScalerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Config(msg) => write!(f, "configuration error: {msg}"),
            Self::Database(msg) => write!(f, "database error: {msg}"),
        }
    }
}

impl std::error::Error for ScalerError {}

/// Runtime configuration for `foxy-scaler`.
#[derive(Clone)]
pub struct ScalerConfig {
    pub database_url: String,
    pub coordinator_url: String,
    pub tls: TlsFiles,
    pub worker_bin: PathBuf,
    pub instance_id: String,
    pub min_workers: usize,
    pub max_workers: usize,
    pub lease_ms: u64,
    pub max_attempts: u32,
    pub poll_interval: Duration,
    pub idle_cooldown: Duration,
    pub scale_up_cooldown: Duration,
    pub warmup_grace: Duration,
    pub shutdown_grace: Duration,
    pub split_demand_after: Duration,
}

impl fmt::Debug for ScalerConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ScalerConfig")
            .field("database_url", &"<redacted>")
            .field("coordinator_url", &self.coordinator_url)
            .field("tls", &self.tls)
            .field("worker_bin", &self.worker_bin)
            .field("instance_id", &self.instance_id)
            .field("min_workers", &self.min_workers)
            .field("max_workers", &self.max_workers)
            .field("lease_ms", &self.lease_ms)
            .field("max_attempts", &self.max_attempts)
            .field("poll_interval", &self.poll_interval)
            .field("idle_cooldown", &self.idle_cooldown)
            .field("scale_up_cooldown", &self.scale_up_cooldown)
            .field("warmup_grace", &self.warmup_grace)
            .field("shutdown_grace", &self.shutdown_grace)
            .field("split_demand_after", &self.split_demand_after)
            .finish()
    }
}

impl ScalerConfig {
    /// Loads configuration from `FSS_*` environment variables.
    ///
    /// Uses the sibling `foxy-worker` executable adjacent to the current
    /// binary; never invokes a shell or reads an arbitrary worker command from
    /// the environment.
    pub fn from_env() -> Result<Self, ScalerError> {
        let exe = env::current_exe().map_err(|_| {
            ScalerError::Config("failed to locate current executable path".to_string())
        })?;
        let worker_bin = sibling_worker_bin(&exe)?;
        Self::from_lookup_with_worker_bin(worker_bin, |name| env::var(name))
    }

    fn from_lookup_with_worker_bin<F>(
        worker_bin: PathBuf,
        mut get: F,
    ) -> Result<Self, ScalerError>
    where
        F: FnMut(&str) -> Result<String, env::VarError>,
    {
        let database_url = required_var(&mut get, "FSS_DATABASE_URL")?;
        coordinator::validate_local_pg_url(&database_url)
            .map_err(|err| ScalerError::Config(err.to_string()))?;

        let coordinator_url = required_var(&mut get, "FSS_COORDINATOR_URL")?;
        validate_loopback_coordinator_url(&coordinator_url)?;

        let ca_cert_path = validate_existing_file("FSS_CA_CERT", &required_var(&mut get, "FSS_CA_CERT")?)?;
        let cert_path =
            validate_existing_file("FSS_CLIENT_CERT", &required_var(&mut get, "FSS_CLIENT_CERT")?)?;
        let key_path =
            validate_existing_file("FSS_CLIENT_KEY", &required_var(&mut get, "FSS_CLIENT_KEY")?)?;

        let hard_max = hard_max_workers() as u64;
        let max_workers = required_u64(&mut get, "FSS_SCALER_MAX", 1, hard_max)? as usize;
        let min_workers = optional_u64(&mut get, "FSS_SCALER_MIN", 0, 0, max_workers as u64)? as usize;

        let instance_id = match optional_string(&mut get, "FSS_SCALER_ID")? {
            Some(id) => {
                validate_instance_id(&id)?;
                id
            }
            None => default_instance_id(),
        };

        let lease_ms = optional_u64(
            &mut get,
            "FSS_LEASE_MS",
            DEFAULT_LEASE_MS,
            MIN_LEASE_TTL_MS,
            MAX_LEASE_TTL_MS,
        )?;
        let max_attempts = optional_u64(
            &mut get,
            "FSS_MAX_ATTEMPTS",
            u64::from(DEFAULT_MAX_ATTEMPTS),
            1,
            i32::MAX as u64,
        )? as u32;
        let poll_ms = optional_u64(&mut get, "FSS_SCALER_POLL_MS", DEFAULT_POLL_MS, 50, 60_000)?;
        let idle_cooldown_ms = optional_u64(
            &mut get,
            "FSS_SCALER_IDLE_COOLDOWN_MS",
            DEFAULT_IDLE_COOLDOWN_MS,
            100,
            3_600_000,
        )?;
        let scale_up_cooldown_ms = optional_u64(
            &mut get,
            "FSS_SCALER_SCALE_UP_COOLDOWN_MS",
            DEFAULT_SCALE_UP_COOLDOWN_MS,
            0,
            60_000,
        )?;
        let warmup_ms = optional_u64(
            &mut get,
            "FSS_SCALER_WARMUP_MS",
            DEFAULT_WARMUP_MS,
            200,
            120_000,
        )?;
        let shutdown_grace_ms = optional_u64(
            &mut get,
            "FSS_SCALER_SHUTDOWN_GRACE_MS",
            DEFAULT_SHUTDOWN_GRACE_MS,
            100,
            120_000,
        )?;
        let split_after_ms = optional_u64(
            &mut get,
            "FSS_SCALER_SPLIT_AFTER_MS",
            DEFAULT_SPLIT_AFTER_MS,
            0,
            600_000,
        )?;

        Ok(Self {
            database_url,
            coordinator_url,
            tls: TlsFiles {
                ca_cert_path,
                cert_path,
                key_path,
            },
            worker_bin,
            instance_id,
            min_workers,
            max_workers,
            lease_ms,
            max_attempts,
            poll_interval: Duration::from_millis(poll_ms),
            idle_cooldown: Duration::from_millis(idle_cooldown_ms),
            scale_up_cooldown: Duration::from_millis(scale_up_cooldown_ms),
            warmup_grace: Duration::from_millis(warmup_ms),
            shutdown_grace: Duration::from_millis(shutdown_grace_ms),
            split_demand_after: Duration::from_millis(split_after_ms),
        })
    }

    pub fn policy_config(&self) -> PolicyConfig {
        let max_metrics_age = self
            .poll_interval
            .saturating_mul(MIN_METRICS_STALE_FACTOR as u32)
            .max(Duration::from_millis(MIN_METRICS_MAX_AGE_MS));
        PolicyConfig {
            min_workers: self.min_workers,
            max_workers: self.max_workers,
            idle_cooldown: self.idle_cooldown,
            scale_up_cooldown: self.scale_up_cooldown,
            warmup_grace: self.warmup_grace,
            max_metrics_age,
            initial_failure_backoff: DEFAULT_FAILURE_BACKOFF_INITIAL,
            max_failure_backoff: DEFAULT_FAILURE_BACKOFF_MAX,
            split_demand_after: self.split_demand_after,
        }
    }
}

/// Validates that `raw` is an `https://` URL targeting an explicit loopback IP
/// (`127.0.0.1` or `::1`), with no userinfo, query, fragment, or extra path.
pub fn validate_loopback_coordinator_url(raw: &str) -> Result<String, ScalerError> {
    let (_, domain) = worker::validate_coordinator_url(raw)
        .map_err(|err| ScalerError::Config(err.message_or_display()))?;
    let is_loopback = IpAddr::from_str(&domain)
        .map(|ip| ip.is_loopback())
        .unwrap_or(false);
    if !is_loopback {
        return Err(ScalerError::Config(
            "FSS_COORDINATOR_URL must target an explicit loopback IP address (127.0.0.1 or ::1)"
                .to_string(),
        ));
    }
    Ok(raw.to_string())
}

trait WorkerErrMsg {
    fn message_or_display(&self) -> String;
}

impl WorkerErrMsg for worker::WorkerError {
    fn message_or_display(&self) -> String {
        self.to_string()
    }
}

fn validate_instance_id(id: &str) -> Result<(), ScalerError> {
    compute_rpc::validate_identifier("FSS_SCALER_ID", id)
        .map_err(|err| ScalerError::Config(err.message))?;
    if id.len() > MAX_INSTANCE_ID_LEN {
        return Err(ScalerError::Config(format!(
            "FSS_SCALER_ID exceeds max length {MAX_INSTANCE_ID_LEN}"
        )));
    }
    Ok(())
}

fn default_instance_id() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("scaler-{}-{:x}", std::process::id(), nanos & 0xffff_ffff)
}

fn sibling_worker_bin(current_exe: &Path) -> Result<PathBuf, ScalerError> {
    let dir = current_exe.parent().ok_or_else(|| {
        ScalerError::Config("cannot determine parent directory of current executable".to_string())
    })?;
    let name = if cfg!(windows) {
        "foxy-worker.exe"
    } else {
        "foxy-worker"
    };
    let candidate = dir.join(name);
    if !candidate.is_file() {
        return Err(ScalerError::Config(format!(
            "sibling {name} executable not found at {}",
            candidate.display()
        )));
    }
    Ok(candidate)
}

fn validate_existing_file(name: &str, raw: &str) -> Result<PathBuf, ScalerError> {
    let path = PathBuf::from(raw);
    if path.as_os_str().is_empty() || !path.is_file() {
        return Err(ScalerError::Config(format!(
            "{name} must point to an existing file"
        )));
    }
    Ok(path)
}

fn required_var<F>(get: &mut F, name: &str) -> Result<String, ScalerError>
where
    F: FnMut(&str) -> Result<String, env::VarError>,
{
    match get(name) {
        Ok(val) if !val.trim().is_empty() => Ok(val),
        Ok(_) => Err(ScalerError::Config(format!("{name} must not be empty"))),
        Err(env::VarError::NotPresent) => Err(ScalerError::Config(format!("{name} is required"))),
        Err(env::VarError::NotUnicode(_)) => {
            Err(ScalerError::Config(format!("{name} must be valid UTF-8")))
        }
    }
}

fn optional_string<F>(get: &mut F, name: &str) -> Result<Option<String>, ScalerError>
where
    F: FnMut(&str) -> Result<String, env::VarError>,
{
    match get(name) {
        Ok(val) if val.trim().is_empty() => Err(ScalerError::Config(format!(
            "{name} must not be empty when set"
        ))),
        Ok(val) => Ok(Some(val)),
        Err(env::VarError::NotPresent) => Ok(None),
        Err(env::VarError::NotUnicode(_)) => {
            Err(ScalerError::Config(format!("{name} must be valid UTF-8")))
        }
    }
}

fn required_u64<F>(get: &mut F, name: &str, min: u64, max: u64) -> Result<u64, ScalerError>
where
    F: FnMut(&str) -> Result<String, env::VarError>,
{
    let raw = required_var(get, name)?;
    parse_bounded_u64(name, &raw, min, max)
}

fn optional_u64<F>(
    get: &mut F,
    name: &str,
    default: u64,
    min: u64,
    max: u64,
) -> Result<u64, ScalerError>
where
    F: FnMut(&str) -> Result<String, env::VarError>,
{
    match optional_string(get, name)? {
        Some(raw) => parse_bounded_u64(name, &raw, min, max),
        None => Ok(default),
    }
}

fn parse_bounded_u64(name: &str, raw: &str, min: u64, max: u64) -> Result<u64, ScalerError> {
    let parsed: u64 = raw
        .trim()
        .parse()
        .map_err(|_| ScalerError::Config(format!("{name} must be a valid integer")))?;
    if !(min..=max).contains(&parsed) {
        return Err(ScalerError::Config(format!(
            "{name} must be in [{min}, {max}]"
        )));
    }
    Ok(parsed)
}

/// Pure timing and capacity bounds for [`ScalerPolicy`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PolicyConfig {
    pub min_workers: usize,
    pub max_workers: usize,
    pub idle_cooldown: Duration,
    pub scale_up_cooldown: Duration,
    pub warmup_grace: Duration,
    pub max_metrics_age: Duration,
    pub initial_failure_backoff: Duration,
    pub max_failure_backoff: Duration,
    pub split_demand_after: Duration,
}

/// View of one scaler-owned child worker passed to [`ScalerPolicy::evaluate`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OwnedWorkerView {
    pub worker_id: String,
    pub spawned_at: Duration,
    pub draining: bool,
}

/// Action emitted by [`ScalerPolicy::evaluate`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ScaleAction {
    None,
    Spawn(usize),
    Drain(Vec<String>),
}

/// Deterministic scaling policy driven strictly by caller-supplied monotonic
/// timestamps (`Duration` offsets from scaler start).
#[derive(Clone, Debug)]
pub struct ScalerPolicy {
    config: PolicyConfig,
    quiet_since: Option<Duration>,
    last_scale_down: Option<Duration>,
    next_spawn_allowed_at: Duration,
    consecutive_failures: u32,
}

impl ScalerPolicy {
    pub fn new(config: PolicyConfig) -> Self {
        Self {
            config,
            quiet_since: None,
            last_scale_down: None,
            next_spawn_allowed_at: Duration::ZERO,
            consecutive_failures: 0,
        }
    }

    pub fn consecutive_failures(&self) -> u32 {
        self.consecutive_failures
    }

    pub fn next_spawn_allowed_at(&self) -> Duration {
        self.next_spawn_allowed_at
    }

    /// Records a successful child spawn, clearing failure backoff and applying
    /// `scale_up_cooldown`.
    pub fn record_spawn_success(&mut self, now: Duration) {
        self.consecutive_failures = 0;
        self.next_spawn_allowed_at = now.saturating_add(self.config.scale_up_cooldown);
        self.quiet_since = None;
    }

    /// Records a failed child spawn, applying capped exponential backoff.
    pub fn record_spawn_failure(&mut self, now: Duration) {
        self.consecutive_failures = self.consecutive_failures.saturating_add(1);
        let shift = self.consecutive_failures.saturating_sub(1).min(16);
        let mult = 1u32.checked_shl(shift).unwrap_or(u32::MAX);
        let delay = self
            .config
            .initial_failure_backoff
            .saturating_mul(mult)
            .min(self.config.max_failure_backoff);
        self.next_spawn_allowed_at = now.saturating_add(delay);
    }

    /// Evaluates one deterministic scaling tick using monotonic time `now`.
    ///
    /// Never scales up or down on missing or stale metrics. Accounts for
    /// pending (not-yet-live) owned starts to avoid overshoot, recognizes
    /// demand from long-running splittable optimization jobs when no idle
    /// slots exist, and drains only live, idle, scaler-owned workers after
    /// sustained quiet time while honoring `min_workers` and cooldowns.
    pub fn evaluate(
        &mut self,
        now: Duration,
        metrics: Option<&ClusterMetrics>,
        metrics_observed_at: Option<Duration>,
        owned: &[OwnedWorkerView],
    ) -> ScaleAction {
        let Some(metrics) = metrics else {
            // Do not advance quiet timer or scale when metrics are unavailable.
            return ScaleAction::None;
        };
        let Some(observed_at) = metrics_observed_at else {
            return ScaleAction::None;
        };
        if now.saturating_sub(observed_at) > self.config.max_metrics_age {
            return ScaleAction::None;
        }

        let total_owned = owned.len();
        let active_owned: Vec<&OwnedWorkerView> = owned.iter().filter(|w| !w.draining).collect();
        let active_owned_count = active_owned.len();

        let worker_by_id: BTreeMap<&str, _> = metrics
            .workers
            .iter()
            .map(|w| (w.worker_id.as_str(), w))
            .collect();

        let mut pending_starts = 0usize;
        let mut live_idle_owned: Vec<&str> = Vec::new();
        for w in &active_owned {
            match worker_by_id.get(w.worker_id.as_str()) {
                Some(wm) if wm.live => {
                    if wm.leased == 0 {
                        live_idle_owned.push(w.worker_id.as_str());
                    }
                }
                _ => {
                    pending_starts += 1;
                }
            }
        }
        // Keep drain candidate selection deterministic.
        live_idle_owned.sort_unstable();

        // Scale-up demand from explicit backlog and min_workers floor.
        let min_deficit = self.config.min_workers.saturating_sub(active_owned_count);
        let ready_deficit = (metrics.desired_extra_workers.min(usize::MAX as u64) as usize)
            .saturating_sub(pending_starts);

        // Long-running splittable optimization job with no idle slots signals
        // speculative demand for one additional worker at a time.
        let split_after_ms = self.config.split_demand_after.as_millis().min(i64::MAX as u128) as i64;
        let has_splittable_opt = metrics.available == 0
            && metrics.desired_extra_workers == 0
            && pending_starts == 0
            && metrics.jobs.iter().any(|job| {
                job.operation == "optimization"
                    && job.status == "running"
                    && job.leased > 0
                    && job.elapsed_ms >= split_after_ms
            });
        let split_deficit = usize::from(has_splittable_opt);

        let desired_spawn = min_deficit.max(ready_deficit).max(split_deficit);
        let headroom = self.config.max_workers.saturating_sub(total_owned);

        let has_active_work = metrics.queued > 0
            || metrics.leased > 0
            || metrics.desired_extra_workers > 0
            || metrics.jobs.iter().any(|job| {
                matches!(job.status.as_str(), "queued" | "running")
            });

        if desired_spawn > 0 {
            self.quiet_since = None;
            if headroom > 0 && now >= self.next_spawn_allowed_at {
                return ScaleAction::Spawn(desired_spawn.min(headroom));
            }
            return ScaleAction::None;
        }

        if has_active_work {
            self.quiet_since = None;
            return ScaleAction::None;
        }

        // Cluster is quiet: wait for sustained idle cooldown before draining.
        let quiet_since = *self.quiet_since.get_or_insert(now);
        if now.saturating_sub(quiet_since) < self.config.idle_cooldown {
            return ScaleAction::None;
        }
        if let Some(last_down) = self.last_scale_down {
            if now.saturating_sub(last_down) < self.config.idle_cooldown {
                return ScaleAction::None;
            }
        }
        if active_owned_count <= self.config.min_workers {
            return ScaleAction::None;
        }
        // Drain only live, idle, scaler-owned workers — never busy or warming ones.
        let Some(victim) = live_idle_owned.into_iter().next() else {
            return ScaleAction::None;
        };
        self.last_scale_down = Some(now);
        ScaleAction::Drain(vec![victim.to_string()])
    }
}

struct ManagedWorker {
    worker_id: String,
    child: Child,
    temp_dir: TempDir,
    drain_file: PathBuf,
    spawned_at: Duration,
    drain_started_at: Option<Instant>,
    terminate_sent: bool,
}

impl ManagedWorker {
    fn view(&self) -> OwnedWorkerView {
        OwnedWorkerView {
            worker_id: self.worker_id.clone(),
            spawned_at: self.spawned_at,
            draining: self.drain_started_at.is_some(),
        }
    }

    fn request_drain(&mut self) {
        if self.drain_started_at.is_some() {
            return;
        }
        let res = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&self.drain_file)
            .and_then(|mut f| f.write_all(b"drain\n").and_then(|()| f.flush()));
        if res.is_ok() {
            self.drain_started_at = Some(Instant::now());
        } else {
            // Drain marker could not be created; fall back to bounded termination.
            self.drain_started_at = Some(Instant::now());
            self.send_term_once();
        }
    }

    fn send_term_once(&mut self) {
        if self.terminate_sent {
            return;
        }
        self.terminate_sent = true;
        #[cfg(unix)]
        {
            let pid = self.child.id().to_string();
            let _ = Command::new("kill")
                .args(["-TERM", &pid])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
        #[cfg(not(unix))]
        {
            let _ = self.child.kill();
        }
    }

    fn force_kill_and_reap(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }

    fn temp_dir_path(&self) -> &Path {
        self.temp_dir.path()
    }
}

/// Manages strictly the `foxy-worker` child processes spawned by this scaler
/// instance. Reaps and cleans up every owned child on drop.
struct ChildManager {
    config: ScalerConfig,
    next_slot: u64,
    workers: Vec<ManagedWorker>,
}

impl ChildManager {
    fn new(config: ScalerConfig) -> Self {
        Self {
            config,
            next_slot: 1,
            workers: Vec::new(),
        }
    }

    fn views(&self) -> Vec<OwnedWorkerView> {
        self.workers.iter().map(ManagedWorker::view).collect()
    }

    fn reap_exited(&mut self) -> usize {
        let mut reaped = 0usize;
        let mut kept = Vec::with_capacity(self.workers.len());
        for mut worker in self.workers.drain(..) {
            match worker.child.try_wait() {
                Ok(Some(_)) => {
                    reaped += 1;
                    // Dropping `worker` removes its private temp_dir.
                }
                Ok(None) => kept.push(worker),
                Err(_) => {
                    worker.force_kill_and_reap();
                    reaped += 1;
                }
            }
        }
        self.workers = kept;
        reaped
    }

    fn enforce_drain_deadlines(&mut self) {
        let grace = self.config.shutdown_grace;
        let kill_after = grace.saturating_add(DRAIN_FORCE_KILL_WAIT);
        for worker in &mut self.workers {
            let Some(started) = worker.drain_started_at else {
                continue;
            };
            let elapsed = started.elapsed();
            if elapsed >= kill_after {
                worker.send_term_once();
                let _ = worker.child.kill();
            } else if elapsed >= grace {
                worker.send_term_once();
            }
        }
    }

    fn spawn_one(&mut self, now: Duration) -> Result<String, String> {
        let slot = self.next_slot;
        self.next_slot = self.next_slot.saturating_add(1);
        let worker_id = format!("{}-s{slot}", self.config.instance_id);
        compute_rpc::validate_identifier("worker_id", &worker_id).map_err(|e| e.message)?;

        let temp_dir = TempDirBuilder::new()
            .prefix("foxy-worker-")
            .tempdir()
            .map_err(|_| "failed to create private worker temp directory".to_string())?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(temp_dir.path(), fs::Permissions::from_mode(0o700));
        }
        let drain_file = temp_dir.path().join("drain");

        // Strict env_clear() allowlist: never forward FSS_DATABASE_URL, PG*,
        // or any inherited environment variable to worker processes.
        let child = Command::new(&self.config.worker_bin)
            .env_clear()
            .env("FSS_COORDINATOR_URL", &self.config.coordinator_url)
            .env("FSS_WORKER_ID", &worker_id)
            .env("FSS_CA_CERT", &self.config.tls.ca_cert_path)
            .env("FSS_CLIENT_CERT", &self.config.tls.cert_path)
            .env("FSS_CLIENT_KEY", &self.config.tls.key_path)
            .env("FSS_DRAIN_FILE", &drain_file)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|_| "failed to spawn sibling foxy-worker process".to_string())?;

        // Touch the parent directory path only via TempDir ownership.
        debug_assert!(temp_dir.path().exists());
        self.workers.push(ManagedWorker {
            worker_id: worker_id.clone(),
            child,
            temp_dir,
            drain_file,
            spawned_at: now,
            drain_started_at: None,
            terminate_sent: false,
        });
        let _ = self.workers.last().map(ManagedWorker::temp_dir_path);
        Ok(worker_id)
    }

    fn drain_ids(&mut self, ids: &[String]) {
        for worker in &mut self.workers {
            if ids.iter().any(|id| id == &worker.worker_id) {
                worker.request_drain();
            }
        }
    }

    fn shutdown_all(&mut self, grace: Duration) {
        for worker in &mut self.workers {
            worker.request_drain();
        }
        let drain_deadline = Instant::now() + grace;
        while !self.workers.is_empty() && Instant::now() < drain_deadline {
            self.reap_exited();
            if !self.workers.is_empty() {
                std::thread::sleep(SHUTDOWN_POLL_INTERVAL);
            }
        }
        if self.workers.is_empty() {
            return;
        }
        for worker in &mut self.workers {
            worker.send_term_once();
        }
        let term_deadline = Instant::now() + DRAIN_FORCE_KILL_WAIT.min(grace);
        while !self.workers.is_empty() && Instant::now() < term_deadline {
            self.reap_exited();
            if !self.workers.is_empty() {
                std::thread::sleep(SHUTDOWN_POLL_INTERVAL);
            }
        }
        for mut worker in self.workers.drain(..) {
            match worker.child.try_wait() {
                Ok(Some(_)) => {}
                _ => worker.force_kill_and_reap(),
            }
        }
    }
}

impl Drop for ChildManager {
    fn drop(&mut self) {
        for mut worker in self.workers.drain(..) {
            match worker.child.try_wait() {
                Ok(Some(_)) => {}
                _ => worker.force_kill_and_reap(),
            }
        }
    }
}

fn open_scheduler(config: &ScalerConfig) -> Result<Scheduler, ScalerError> {
    let mut client = coordinator::connect_local_pg(&config.database_url)
        .map_err(|err| ScalerError::Database(err.to_string()))?;
    scheduler::migrate(&mut client)
        .map_err(|_| ScalerError::Database("failed to apply scheduler schema migration".to_string()))?;
    Scheduler::new(client, config.lease_ms, config.max_attempts)
        .map_err(|_| ScalerError::Database("failed to initialize scheduler client".to_string()))
}

/// Runs the autoscaler loop until `shutdown` becomes `true`.
///
/// Opens a local PostgreSQL connection via [`coordinator::connect_local_pg`],
/// polls [`Scheduler::metrics`] using monotonic intervals, applies
/// [`ScalerPolicy`], and on shutdown drains and reaps all owned worker child
/// processes within `config.shutdown_grace`.
pub async fn run_scaler(
    config: ScalerConfig,
    mut shutdown: watch::Receiver<bool>,
) -> Result<(), ScalerError> {
    let mut scheduler: Option<Scheduler> = None;
    let mut policy = ScalerPolicy::new(config.policy_config());
    let mut manager = ChildManager::new(config.clone());
    let started = Instant::now();

    let mut last_metrics: Option<ClusterMetrics> = None;
    let mut last_metrics_at: Option<Duration> = None;

    // Emit a sanitized readiness line so operators/tests know the loop started.
    let mut stdout = std::io::stdout().lock();
    let _ = writeln!(
        stdout,
        "foxy-scaler: ready instance={} min={} max={}",
        config.instance_id, config.min_workers, config.max_workers
    )
    .and_then(|()| stdout.flush());
    drop(stdout);

    loop {
        if *shutdown.borrow() {
            break;
        }

        manager.reap_exited();
        manager.enforce_drain_deadlines();

        let poll_res: Result<ClusterMetrics, ScalerError> =
            if let Some(mut sched) = scheduler.take() {
                let res = tokio::task::spawn_blocking(move || {
                    let out = sched.metrics();
                    (sched, out)
                })
                .await;
                match res {
                    Ok((sched, Ok(metrics))) => {
                        scheduler = Some(sched);
                        Ok(metrics)
                    }
                    Ok((_, Err(_))) => {
                        // Reconnect cleanly on next tick; never log raw DB diagnostics.
                        Err(ScalerError::Database(
                            "failed to read scheduler metrics".to_string(),
                        ))
                    }
                    Err(_) => Err(ScalerError::Database(
                        "metrics task panicked".to_string(),
                    )),
                }
            } else {
                let cfg = config.clone();
                let res = tokio::task::spawn_blocking(move || {
                    let mut sched = open_scheduler(&cfg)?;
                    let metrics = sched
                        .metrics()
                        .map_err(|_| ScalerError::Database("failed to read scheduler metrics".to_string()))?;
                    Ok::<_, ScalerError>((sched, metrics))
                })
                .await;
                match res {
                    Ok(Ok((sched, metrics))) => {
                        scheduler = Some(sched);
                        Ok(metrics)
                    }
                    Ok(Err(err)) => Err(err),
                    Err(_) => Err(ScalerError::Database(
                        "metrics connect task panicked".to_string(),
                    )),
                }
            };

        let now = started.elapsed();
        match poll_res {
            Ok(metrics) => {
                last_metrics = Some(metrics);
                last_metrics_at = Some(now);
            }
            Err(_) => {
                // Keep previous snapshot timestamp so policy treats metrics as stale
                // and refuses to scale up or down until fresh data arrives.
            }
        }

        let views = manager.views();
        match policy.evaluate(now, last_metrics.as_ref(), last_metrics_at, &views) {
            ScaleAction::None => {}
            ScaleAction::Spawn(count) => {
                for _ in 0..count {
                    match manager.spawn_one(now) {
                        Ok(_) => policy.record_spawn_success(now),
                        Err(err) => {
                            eprintln!("foxy-scaler: {err}");
                            policy.record_spawn_failure(now);
                            break;
                        }
                    }
                }
            }
            ScaleAction::Drain(ids) => {
                manager.drain_ids(&ids);
            }
        }

        tokio::select! {
            _ = tokio::time::sleep(config.poll_interval) => {}
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() {
                    break;
                }
            }
        }
    }

    let grace = config.shutdown_grace;
    let _ = tokio::task::spawn_blocking(move || {
        // Drop synchronous postgres::Client outside the Tokio reactor context.
        drop(scheduler);
        manager.shutdown_all(grace);
        drop(manager);
    })
    .await;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scheduler::{JobMetrics, WorkerMetrics};

    fn test_policy_config() -> PolicyConfig {
        PolicyConfig {
            min_workers: 0,
            max_workers: 3,
            idle_cooldown: Duration::from_secs(10),
            scale_up_cooldown: Duration::from_secs(2),
            warmup_grace: Duration::from_secs(5),
            max_metrics_age: Duration::from_secs(5),
            initial_failure_backoff: Duration::from_secs(1),
            max_failure_backoff: Duration::from_secs(8),
            split_demand_after: Duration::from_secs(3),
        }
    }

    fn empty_metrics() -> ClusterMetrics {
        ClusterMetrics {
            at_ms: 1_000,
            workers: Vec::new(),
            jobs: Vec::new(),
            queued: 0,
            leased: 0,
            capacity: 0,
            available: 0,
            desired_extra_workers: 0,
        }
    }

    fn worker(id: &str, live: bool, leased: u64) -> WorkerMetrics {
        WorkerMetrics {
            worker_id: id.to_string(),
            heartbeat_age_ms: if live { 100 } else { 20_000 },
            live,
            capacity: 1,
            leased,
            capabilities: vec!["optimization".to_string(), "search".to_string()],
        }
    }

    fn owned(id: &str, spawned_at: Duration, draining: bool) -> OwnedWorkerView {
        OwnedWorkerView {
            worker_id: id.to_string(),
            spawned_at,
            draining,
        }
    }

    fn running_opt_job(elapsed_ms: i64, leased: u64) -> JobMetrics {
        JobMetrics {
            job_id: "job-1".to_string(),
            operation: "optimization".to_string(),
            status: "running".to_string(),
            queued: 0,
            leased,
            done: 0,
            retries: 0,
            expiries: 0,
            checkpoints: 0,
            nodes: 100,
            pruned: 10,
            incumbent_score: None,
            upper_bound: Some(500),
            elapsed_ms,
            history: Vec::new(),
        }
    }

    #[test]
    fn zero_demand_stays_idle_at_zero() {
        let mut policy = ScalerPolicy::new(test_policy_config());
        let metrics = empty_metrics();
        assert_eq!(
            policy.evaluate(Duration::from_secs(0), Some(&metrics), Some(Duration::from_secs(0)), &[]),
            ScaleAction::None
        );
        assert_eq!(
            policy.evaluate(Duration::from_secs(60), Some(&metrics), Some(Duration::from_secs(60)), &[]),
            ScaleAction::None
        );
    }

    #[test]
    fn warmup_accounts_for_pending_starts_without_overshoot() {
        let mut policy = ScalerPolicy::new(test_policy_config());
        let mut metrics = empty_metrics();
        metrics.queued = 1;
        metrics.desired_extra_workers = 1;

        assert_eq!(
            policy.evaluate(Duration::from_secs(0), Some(&metrics), Some(Duration::from_secs(0)), &[]),
            ScaleAction::Spawn(1)
        );
        policy.record_spawn_success(Duration::from_secs(0));

        // Still not registered at t=3s; pending start satisfies desired=1.
        let owned_list = vec![owned("s-s1", Duration::from_secs(0), false)];
        assert_eq!(
            policy.evaluate(
                Duration::from_secs(3),
                Some(&metrics),
                Some(Duration::from_secs(3)),
                &owned_list
            ),
            ScaleAction::None
        );

        // Two tasks queued, one pending -> only spawn 1 more after cooldown.
        metrics.queued = 2;
        metrics.desired_extra_workers = 2;
        assert_eq!(
            policy.evaluate(
                Duration::from_secs(3),
                Some(&metrics),
                Some(Duration::from_secs(3)),
                &owned_list
            ),
            ScaleAction::Spawn(1)
        );
    }

    #[test]
    fn respects_max_cap_and_draining_children_occupy_cap() {
        let mut policy = ScalerPolicy::new(test_policy_config());
        let mut metrics = empty_metrics();
        metrics.queued = 10;
        metrics.desired_extra_workers = 10;

        // With 0 owned and max=3, spawn capped at 3.
        assert_eq!(
            policy.evaluate(Duration::from_secs(0), Some(&metrics), Some(Duration::from_secs(0)), &[]),
            ScaleAction::Spawn(3)
        );

        // Draining child still consumes a process slot against max=3.
        let owned_list = vec![
            owned("s-s1", Duration::from_secs(0), false),
            owned("s-s2", Duration::from_secs(0), false),
            owned("s-s3", Duration::from_secs(0), true),
        ];
        assert_eq!(
            policy.evaluate(
                Duration::from_secs(5),
                Some(&metrics),
                Some(Duration::from_secs(5)),
                &owned_list
            ),
            ScaleAction::None
        );
    }

    #[test]
    fn scales_up_for_long_running_splittable_optimization_when_no_idle_slots() {
        let mut policy = ScalerPolicy::new(test_policy_config());
        let mut metrics = empty_metrics();
        metrics.leased = 1;
        metrics.capacity = 1;
        metrics.available = 0;
        metrics.workers = vec![worker("s-s1", true, 1)];
        let owned_list = vec![owned("s-s1", Duration::from_secs(0), false)];

        // Below split_demand_after (3s): no scale up yet.
        metrics.jobs = vec![running_opt_job(2_000, 1)];
        assert_eq!(
            policy.evaluate(
                Duration::from_secs(2),
                Some(&metrics),
                Some(Duration::from_secs(2)),
                &owned_list
            ),
            ScaleAction::None
        );

        // At split_demand_after: spawn one extra worker to request a split.
        metrics.jobs = vec![running_opt_job(3_000, 1)];
        assert_eq!(
            policy.evaluate(
                Duration::from_secs(3),
                Some(&metrics),
                Some(Duration::from_secs(3)),
                &owned_list
            ),
            ScaleAction::Spawn(1)
        );

        // If an idle slot already exists, do not spawn.
        metrics.available = 1;
        assert_eq!(
            policy.evaluate(
                Duration::from_secs(10),
                Some(&metrics),
                Some(Duration::from_secs(10)),
                &owned_list
            ),
            ScaleAction::None
        );
    }

    #[test]
    fn idle_cooldown_and_min_workers_govern_scale_down() {
        let mut cfg = test_policy_config();
        cfg.min_workers = 1;
        let mut policy = ScalerPolicy::new(cfg);

        let mut metrics = empty_metrics();
        metrics.capacity = 2;
        metrics.available = 2;
        metrics.workers = vec![
            worker("s-s1", true, 0),
            worker("s-s2", true, 0),
            worker("external-1", true, 0),
        ];
        let owned_list = vec![
            owned("s-s1", Duration::from_secs(0), false),
            owned("s-s2", Duration::from_secs(0), false),
        ];

        // Quiet starts at t=10s.
        assert_eq!(
            policy.evaluate(
                Duration::from_secs(10),
                Some(&metrics),
                Some(Duration::from_secs(10)),
                &owned_list
            ),
            ScaleAction::None
        );
        // Before cooldown (t=19s): still waiting.
        assert_eq!(
            policy.evaluate(
                Duration::from_secs(19),
                Some(&metrics),
                Some(Duration::from_secs(19)),
                &owned_list
            ),
            ScaleAction::None
        );
        // At t=20s (10s elapsed): drain exactly one owned idle worker (never external-1).
        assert_eq!(
            policy.evaluate(
                Duration::from_secs(20),
                Some(&metrics),
                Some(Duration::from_secs(20)),
                &owned_list
            ),
            ScaleAction::Drain(vec!["s-s1".to_string()])
        );

        // With s-s1 draining, active_owned == min_workers (1): never drain s-s2.
        let after_drain = vec![
            owned("s-s1", Duration::from_secs(0), true),
            owned("s-s2", Duration::from_secs(0), false),
        ];
        assert_eq!(
            policy.evaluate(
                Duration::from_secs(60),
                Some(&metrics),
                Some(Duration::from_secs(60)),
                &after_drain
            ),
            ScaleAction::None
        );
    }

    #[test]
    fn busy_and_external_workers_are_never_drained() {
        let mut policy = ScalerPolicy::new(test_policy_config());
        let mut metrics = empty_metrics();
        metrics.capacity = 2;
        metrics.available = 1;
        metrics.leased = 1;
        metrics.workers = vec![worker("s-s1", true, 1), worker("ext-1", true, 0)];
        let owned_list = vec![owned("s-s1", Duration::from_secs(0), false)];

        assert_eq!(
            policy.evaluate(
                Duration::from_secs(0),
                Some(&metrics),
                Some(Duration::from_secs(0)),
                &owned_list
            ),
            ScaleAction::None
        );
        assert_eq!(
            policy.evaluate(
                Duration::from_secs(60),
                Some(&metrics),
                Some(Duration::from_secs(60)),
                &owned_list
            ),
            ScaleAction::None
        );

        // Even with leased == 0 globally if worker metrics says leased == 1, refuse to drain.
        metrics.leased = 0;
        assert_eq!(
            policy.evaluate(
                Duration::from_secs(70),
                Some(&metrics),
                Some(Duration::from_secs(70)),
                &owned_list
            ),
            ScaleAction::None
        );
        assert_eq!(
            policy.evaluate(
                Duration::from_secs(90),
                Some(&metrics),
                Some(Duration::from_secs(90)),
                &owned_list
            ),
            ScaleAction::None
        );
    }

    #[test]
    fn failure_backoff_is_exponential_capped_and_resets_on_success() {
        let mut policy = ScalerPolicy::new(test_policy_config());
        let mut metrics = empty_metrics();
        metrics.queued = 1;
        metrics.desired_extra_workers = 1;

        assert_eq!(
            policy.evaluate(Duration::from_secs(0), Some(&metrics), Some(Duration::from_secs(0)), &[]),
            ScaleAction::Spawn(1)
        );
        policy.record_spawn_failure(Duration::from_secs(0)); // +1s
        assert_eq!(policy.next_spawn_allowed_at(), Duration::from_secs(1));
        assert_eq!(
            policy.evaluate(
                Duration::from_millis(900),
                Some(&metrics),
                Some(Duration::from_millis(900)),
                &[]
            ),
            ScaleAction::None
        );

        policy.record_spawn_failure(Duration::from_secs(1)); // +2s -> 3s
        assert_eq!(policy.next_spawn_allowed_at(), Duration::from_secs(3));
        policy.record_spawn_failure(Duration::from_secs(3)); // +4s -> 7s
        assert_eq!(policy.next_spawn_allowed_at(), Duration::from_secs(7));
        policy.record_spawn_failure(Duration::from_secs(7)); // +8s (cap) -> 15s
        assert_eq!(policy.next_spawn_allowed_at(), Duration::from_secs(15));
        policy.record_spawn_failure(Duration::from_secs(15)); // capped at +8s -> 23s
        assert_eq!(policy.next_spawn_allowed_at(), Duration::from_secs(23));

        policy.record_spawn_success(Duration::from_secs(23));
        assert_eq!(policy.consecutive_failures(), 0);
        assert_eq!(policy.next_spawn_allowed_at(), Duration::from_secs(25));
    }

    #[test]
    fn stale_or_missing_metrics_never_trigger_scaling() {
        let mut policy = ScalerPolicy::new(test_policy_config());
        let mut metrics = empty_metrics();
        metrics.queued = 2;
        metrics.desired_extra_workers = 2;

        // Missing snapshot.
        assert_eq!(
            policy.evaluate(Duration::from_secs(0), None, None, &[]),
            ScaleAction::None
        );
        // Stale snapshot (6s old > 5s max_metrics_age).
        assert_eq!(
            policy.evaluate(
                Duration::from_secs(10),
                Some(&metrics),
                Some(Duration::from_secs(4)),
                &[]
            ),
            ScaleAction::None
        );

        // Quiet but stale must not drain owned idle worker.
        let mut quiet = empty_metrics();
        quiet.capacity = 1;
        quiet.available = 1;
        quiet.workers = vec![worker("s-s1", true, 0)];
        let owned_list = vec![owned("s-s1", Duration::from_secs(0), false)];
        assert_eq!(
            policy.evaluate(
                Duration::from_secs(20),
                Some(&quiet),
                Some(Duration::from_secs(10)),
                &owned_list
            ),
            ScaleAction::None
        );
    }

    #[test]
    fn config_rejects_missing_max_non_loopback_and_leaks_no_secrets() {
        let temp = TempDirBuilder::new().tempdir().unwrap();
        let ca = temp.path().join("ca.pem");
        let cert = temp.path().join("cert.pem");
        let key = temp.path().join("key.pem");
        let worker_bin = temp.path().join("foxy-worker");
        for p in [&ca, &cert, &key, &worker_bin] {
            fs::write(p, b"stub").unwrap();
        }

        let base_vars = |overrides: &[(&str, Option<&str>)]| {
            let mut map: BTreeMap<String, String> = BTreeMap::new();
            map.insert(
                "FSS_DATABASE_URL".to_string(),
                "postgresql://user:supersecret@127.0.0.1:5432/postgres".to_string(),
            );
            map.insert("FSS_COORDINATOR_URL".to_string(), "https://127.0.0.1:50051".to_string());
            map.insert("FSS_CA_CERT".to_string(), ca.to_string_lossy().into_owned());
            map.insert("FSS_CLIENT_CERT".to_string(), cert.to_string_lossy().into_owned());
            map.insert("FSS_CLIENT_KEY".to_string(), key.to_string_lossy().into_owned());
            map.insert("FSS_SCALER_MAX".to_string(), "1".to_string());
            for (k, v) in overrides {
                match v {
                    Some(val) => {
                        map.insert((*k).to_string(), (*val).to_string());
                    }
                    None => {
                        map.remove(*k);
                    }
                }
            }
            map
        };

        // Missing FSS_SCALER_MAX fails closed.
        let m = base_vars(&[("FSS_SCALER_MAX", None)]);
        assert!(ScalerConfig::from_lookup_with_worker_bin(worker_bin.clone(), |k| {
            m.get(k).cloned().ok_or(env::VarError::NotPresent)
        })
        .is_err());

        // Over hard cap fails closed.
        let over = (hard_max_workers() + 1).to_string();
        let m = base_vars(&[("FSS_SCALER_MAX", Some(&over))]);
        assert!(ScalerConfig::from_lookup_with_worker_bin(worker_bin.clone(), |k| {
            m.get(k).cloned().ok_or(env::VarError::NotPresent)
        })
        .is_err());

        // Non-loopback coordinator URL fails closed.
        let m = base_vars(&[("FSS_COORDINATOR_URL", Some("https://coord.example.com:50051"))]);
        assert!(ScalerConfig::from_lookup_with_worker_bin(worker_bin.clone(), |k| {
            m.get(k).cloned().ok_or(env::VarError::NotPresent)
        })
        .is_err());

        // Remote DSN rejected without leaking password.
        let m = base_vars(&[(
            "FSS_DATABASE_URL",
            Some("postgresql://user:supersecret@db.example.com:5432/postgres"),
        )]);
        let err = ScalerConfig::from_lookup_with_worker_bin(worker_bin.clone(), |k| {
            m.get(k).cloned().ok_or(env::VarError::NotPresent)
        })
        .unwrap_err();
        assert!(!err.to_string().contains("supersecret"));

        // Valid config redacts database_url in Debug.
        let m = base_vars(&[]);
        let cfg = ScalerConfig::from_lookup_with_worker_bin(worker_bin, |k| {
            m.get(k).cloned().ok_or(env::VarError::NotPresent)
        })
        .unwrap();
        let dbg = format!("{cfg:?}");
        assert!(!dbg.contains("supersecret"));
        assert!(dbg.contains("<redacted>"));
        assert_eq!(cfg.min_workers, 0);
        assert_eq!(cfg.max_workers, 1);
    }
}
