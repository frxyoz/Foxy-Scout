use std::env;
use std::io::{self, Read, Write};
use std::net::SocketAddr;
use std::path::PathBuf;

use foxy_scout::compute_rpc::{self, MAX_LEASE_TTL_MS, MIN_LEASE_TTL_MS};
use foxy_scout::coordinator::{
    self, CoordinatorConfig, DEFAULT_LEASE_MS, DEFAULT_LISTEN_ADDR, DEFAULT_MAX_ATTEMPTS,
    DEFAULT_MAX_CONCURRENT_REQUESTS, DEFAULT_POOL_SIZE, DEFAULT_REQUEST_TIMEOUT,
};
use foxy_scout::distributed_search::{self, SearchPlan};
use foxy_scout::index_store::{self, IndexedPlayer};
use foxy_scout::optimizer::Problem;
use foxy_scout::replica::Replica;
use foxy_scout::scheduler::{self, Scheduler};
use foxy_scout::worker::TlsFiles;
use tokio::net::TcpListener;
use tokio::sync::watch;

const MAX_STDIN_JSON_BYTES: u64 = 64 * 1024 * 1024;
const MAX_STDIN_SEARCH_PLAN_BYTES: u64 = 1024 * 1024;
const USAGE: &str = "Usage: foxy-coordinator <serve | submit JOB REVISION PRIORITY | status JOB | cancel JOB | metrics | publish CAREER REVISION PARENT_OR_DASH | search CAREER>";

fn main() {
    if let Err(err) = run() {
        eprintln!("foxy-coordinator: {err}");
        std::process::exit(1);
    }
}

fn run() -> Result<(), String> {
    let args: Vec<String> = env::args().skip(1).collect();
    let Some(cmd) = args.first().map(String::as_str) else {
        return Err(USAGE.to_string());
    };

    match cmd {
        "serve" => {
            if args.len() != 1 {
                return Err(USAGE.to_string());
            }
            cmd_serve()
        }
        "submit" => {
            if args.len() != 4 {
                return Err(USAGE.to_string());
            }
            cmd_submit(&args[1], &args[2], &args[3])
        }
        "status" => {
            if args.len() != 2 {
                return Err(USAGE.to_string());
            }
            cmd_status(&args[1])
        }
        "cancel" => {
            if args.len() != 2 {
                return Err(USAGE.to_string());
            }
            cmd_cancel(&args[1])
        }
        "metrics" => {
            if args.len() != 1 {
                return Err(USAGE.to_string());
            }
            cmd_metrics()
        }
        "publish" => {
            if args.len() != 4 {
                return Err(USAGE.to_string());
            }
            cmd_publish(&args[1], &args[2], &args[3])
        }
        "search" => {
            if args.len() != 2 {
                return Err(USAGE.to_string());
            }
            cmd_search(&args[1])
        }
        _ => Err(USAGE.to_string()),
    }
}

fn required_env(name: &str) -> Result<String, String> {
    match env::var(name) {
        Ok(val) if !val.trim().is_empty() => Ok(val),
        Ok(_) => Err(format!("{name} must not be empty")),
        Err(env::VarError::NotPresent) => Err(format!("{name} is required")),
        Err(env::VarError::NotUnicode(_)) => Err(format!("{name} must be valid UTF-8")),
    }
}

fn optional_u64_env(name: &str, default: u64, min: u64, max: u64) -> Result<u64, String> {
    let raw = match env::var(name) {
        Ok(val) if val.trim().is_empty() => return Err(format!("{name} must not be empty when set")),
        Ok(val) => val,
        Err(env::VarError::NotPresent) => return Ok(default),
        Err(env::VarError::NotUnicode(_)) => return Err(format!("{name} must be valid UTF-8")),
    };
    let parsed: u64 = raw
        .trim()
        .parse()
        .map_err(|_| format!("{name} must be a valid integer"))?;
    if !(min..=max).contains(&parsed) {
        return Err(format!("{name} must be in [{min}, {max}]"));
    }
    Ok(parsed)
}

fn optional_listen_addr() -> Result<SocketAddr, String> {
    let raw = match env::var("FSS_LISTEN_ADDR") {
        Ok(val) if val.trim().is_empty() => {
            return Err("FSS_LISTEN_ADDR must not be empty when set".to_string());
        }
        Ok(val) => val,
        Err(env::VarError::NotPresent) => DEFAULT_LISTEN_ADDR.to_string(),
        Err(env::VarError::NotUnicode(_)) => {
            return Err("FSS_LISTEN_ADDR must be valid UTF-8".to_string());
        }
    };
    raw.trim()
        .parse::<SocketAddr>()
        .map_err(|_| "FSS_LISTEN_ADDR must be a valid host:port socket address".to_string())
}

fn load_scheduler_settings() -> Result<(String, u64, u32), String> {
    let database_url = required_env("FSS_DATABASE_URL")?;
    coordinator::validate_local_pg_url(&database_url).map_err(|e| e.to_string())?;
    let lease_ms = optional_u64_env(
        "FSS_LEASE_MS",
        DEFAULT_LEASE_MS,
        MIN_LEASE_TTL_MS,
        MAX_LEASE_TTL_MS,
    )?;
    let max_attempts = optional_u64_env(
        "FSS_MAX_ATTEMPTS",
        u64::from(DEFAULT_MAX_ATTEMPTS),
        1,
        i32::MAX as u64,
    )? as u32;
    Ok((database_url, lease_ms, max_attempts))
}

fn open_migrated_scheduler() -> Result<Scheduler, String> {
    let (database_url, lease_ms, max_attempts) = load_scheduler_settings()?;
    let mut client = coordinator::connect_local_pg(&database_url).map_err(|e| e.to_string())?;
    scheduler::migrate(&mut client)
        .map_err(|_| "failed to apply scheduler schema migration".to_string())?;
    Scheduler::new(client, lease_ms, max_attempts)
}

fn cmd_serve() -> Result<(), String> {
    let (database_url, lease_ms, max_attempts) = load_scheduler_settings()?;
    let listen_addr = optional_listen_addr()?;
    let tls = TlsFiles {
        ca_cert_path: PathBuf::from(required_env("FSS_CA_CERT")?),
        cert_path: PathBuf::from(required_env("FSS_SERVER_CERT")?),
        key_path: PathBuf::from(required_env("FSS_SERVER_KEY")?),
    };
    let config = CoordinatorConfig {
        database_url,
        listen_addr,
        tls,
        lease_ms,
        max_attempts,
        pool_size: DEFAULT_POOL_SIZE,
        max_concurrent_requests: DEFAULT_MAX_CONCURRENT_REQUESTS,
        request_timeout: DEFAULT_REQUEST_TIMEOUT,
        reap_interval: CoordinatorConfig::default_reap_interval(lease_ms),
    };

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|err| format!("cannot initialize async runtime: {err}"))?;

    runtime.block_on(async move {
        let prepared = coordinator::prepare(config)
            .await
            .map_err(|err| err.to_string())?;
        let listener = TcpListener::bind(prepared.listen_addr())
            .await
            .map_err(|err| format!("failed to bind listener: {err}"))?;
        let bound_addr = listener
            .local_addr()
            .map_err(|err| format!("failed to read bound address: {err}"))?;

        let mut stdout = io::stdout().lock();
        writeln!(stdout, "{bound_addr}")
            .and_then(|()| stdout.flush())
            .map_err(|err| format!("failed to write bound address: {err}"))?;
        drop(stdout);

        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        spawn_shutdown_signal(shutdown_tx);

        coordinator::serve_prepared(prepared, listener, shutdown_rx)
            .await
            .map_err(|err| err.to_string())
    })
}

fn spawn_shutdown_signal(shutdown_tx: watch::Sender<bool>) {
    tokio::spawn(async move {
        #[cfg(unix)]
        {
            use tokio::signal::unix::{signal, SignalKind};
            let mut sigterm = signal(SignalKind::terminate()).ok();
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = async {
                    if let Some(ref mut s) = sigterm {
                        let _ = s.recv().await;
                    } else {
                        std::future::pending::<()>().await;
                    }
                } => {}
            }
        }
        #[cfg(not(unix))]
        {
            let _ = tokio::signal::ctrl_c().await;
        }
        let _ = shutdown_tx.send(true);
    });
}

fn read_bounded_stdin(label: &str, max_bytes: u64) -> Result<Vec<u8>, String> {
    let mut bytes = Vec::new();
    let read = io::stdin()
        .lock()
        .take(max_bytes + 1)
        .read_to_end(&mut bytes)
        .map_err(|err| format!("failed to read {label} JSON from stdin: {err}"))?;
    if read as u64 > max_bytes {
        return Err(format!(
            "{label} JSON exceeds maximum allowed size of {max_bytes} bytes"
        ));
    }
    if bytes.is_empty() {
        return Err(format!("{label} JSON on stdin must not be empty"));
    }
    Ok(bytes)
}

fn write_stdout_line(line: &str, label: &str) -> Result<(), String> {
    let mut stdout = io::stdout().lock();
    writeln!(stdout, "{line}")
        .and_then(|()| stdout.flush())
        .map_err(|err| format!("failed to write {label}: {err}"))
}

fn cmd_submit(job_id: &str, revision: &str, priority_raw: &str) -> Result<(), String> {
    compute_rpc::validate_identifier("JOB", job_id).map_err(|e| e.message)?;
    compute_rpc::validate_identifier("REVISION", revision).map_err(|e| e.message)?;
    let priority: i32 = priority_raw
        .parse()
        .map_err(|_| "PRIORITY must be a signed 32-bit integer".to_string())?;

    let bytes = read_bounded_stdin("problem", MAX_STDIN_JSON_BYTES)?;
    let problem: Problem = serde_json::from_slice(&bytes)
        .map_err(|err| format!("invalid problem JSON on stdin: {err}"))?;

    let mut scheduler = open_migrated_scheduler()?;
    scheduler
        .submit(job_id, revision, priority, &problem)
        .map_err(sanitize_cli_error)?;
    Ok(())
}

fn cmd_status(job_id: &str) -> Result<(), String> {
    compute_rpc::validate_identifier("JOB", job_id).map_err(|e| e.message)?;
    let mut scheduler = open_migrated_scheduler()?;
    let summary = scheduler.summary(job_id).map_err(sanitize_cli_error)?;
    let json = serde_json::to_string(&summary)
        .map_err(|err| format!("failed to serialize job summary: {err}"))?;
    write_stdout_line(&json, "status JSON")
}

fn cmd_cancel(job_id: &str) -> Result<(), String> {
    compute_rpc::validate_identifier("JOB", job_id).map_err(|e| e.message)?;
    let mut scheduler = open_migrated_scheduler()?;
    scheduler.cancel(job_id).map_err(sanitize_cli_error)
}

fn cmd_metrics() -> Result<(), String> {
    let mut scheduler = open_migrated_scheduler()?;
    let metrics = scheduler.metrics().map_err(sanitize_cli_error)?;
    let json = serde_json::to_string(&metrics)
        .map_err(|err| format!("failed to serialize cluster metrics: {err}"))?;
    write_stdout_line(&json, "metrics JSON")
}

fn cmd_publish(career: &str, revision: &str, parent_arg: &str) -> Result<(), String> {
    compute_rpc::validate_identifier("CAREER", career).map_err(|e| e.message)?;
    compute_rpc::validate_identifier("REVISION", revision).map_err(|e| e.message)?;
    let expected_parent = if parent_arg == "-" {
        None
    } else {
        compute_rpc::validate_identifier("PARENT", parent_arg).map_err(|e| e.message)?;
        Some(parent_arg)
    };

    let bytes = read_bounded_stdin("players", MAX_STDIN_JSON_BYTES)?;
    let rows: Vec<IndexedPlayer> = serde_json::from_slice(&bytes)
        .map_err(|err| format!("invalid players JSON on stdin: {err}"))?;

    let (database_url, _, _) = load_scheduler_settings()?;
    let mut client = coordinator::connect_local_pg(&database_url).map_err(|e| e.to_string())?;
    index_store::migrate(&mut client)
        .map_err(|_| "failed to apply index store schema migration".to_string())?;
    let manifest =
        index_store::publish(&mut client, career, revision, expected_parent, &rows, true)
            .map_err(sanitize_cli_error)?;
    let json = serde_json::to_string(&manifest)
        .map_err(|err| format!("failed to serialize manifest: {err}"))?;
    write_stdout_line(&json, "manifest JSON")
}

fn cmd_search(career: &str) -> Result<(), String> {
    compute_rpc::validate_identifier("CAREER", career).map_err(|e| e.message)?;
    let bytes = read_bounded_stdin("search plan", MAX_STDIN_SEARCH_PLAN_BYTES)?;
    let plan: SearchPlan = serde_json::from_slice(&bytes)
        .map_err(|err| format!("invalid search plan JSON on stdin: {err}"))?;
    compute_rpc::validate_identifier("request_id", &plan.request_id).map_err(|e| e.message)?;
    compute_rpc::validate_identifier("query.revision", &plan.query.revision)
        .map_err(|e| e.message)?;

    let (database_url, lease_ms, max_attempts) = load_scheduler_settings()?;
    let mut client = coordinator::connect_local_pg(&database_url).map_err(|e| e.to_string())?;
    index_store::migrate(&mut client)
        .map_err(|_| "failed to apply index store schema migration".to_string())?;
    scheduler::migrate(&mut client)
        .map_err(|_| "failed to apply scheduler schema migration".to_string())?;

    let mut replica = Replica::default();
    let pinned = replica
        .pin(&mut client, career, &plan.query.revision)
        .map_err(sanitize_cli_error)?;
    let mut scheduler = Scheduler::new(client, lease_ms, max_attempts)?;
    let outcome =
        distributed_search::execute(&mut scheduler, &pinned, &plan).map_err(sanitize_cli_error)?;
    let json = serde_json::to_string(&outcome)
        .map_err(|err| format!("failed to serialize search outcome: {err}"))?;
    write_stdout_line(&json, "search outcome JSON")
}

fn sanitize_cli_error(err: String) -> String {
    let lower = err.to_ascii_lowercase();
    if lower.contains("job conflict") {
        "job conflict: existing job has different parameters or input digest".to_string()
    } else if lower.contains("publication conflict") {
        "publication conflict: revision already exists with different input or parent".to_string()
    } else if lower.contains("stale parent") {
        "stale parent: expected parent does not match current career head".to_string()
    } else if lower.contains("is not published") || lower.contains("has no published revision") {
        "revision not found".to_string()
    } else if lower.contains("not found") {
        "job not found".to_string()
    } else if lower.contains("cannot cancel terminal job") {
        "cannot cancel terminal job".to_string()
    } else if lower.contains("exceeds wire limit") {
        "search k exceeds distributed wire limit".to_string()
    } else if lower.contains("duplicate player id") {
        "duplicate player id in input".to_string()
    } else if lower.contains("player id must be a positive") {
        "player id must be a positive integer".to_string()
    } else if lower.contains("does not match pinned revision") {
        "query revision does not match pinned revision".to_string()
    } else if lower.contains("unsupported score_version") {
        "unsupported score_version".to_string()
    } else if lower.contains("deadline_ms") || lower.contains("hedge_ms") {
        "invalid search timing bounds".to_string()
    } else if lower.contains("invalid ") || lower.contains("encode ") || lower.contains("prepare problem") {
        "invalid job input or identifier".to_string()
    } else {
        "scheduler operation failed".to_string()
    }
}
