#![allow(dead_code)]

use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};

use postgres::{Client, NoTls};

pub const CONNECTION_ENV: &str = "FSS_INDEX_STORE_PG";
pub const REQUIRED_ENV: &str = "FSS_INDEX_STORE_REQUIRED";
pub const DISPOSABLE_ENV: &str = "FSS_INDEX_STORE_DISPOSABLE";
pub const DATA_DIR_ENV: &str = "FSS_INDEX_STORE_DATA_DIR";

/// Validates the explicit disposable harness marker and canonical ephemeral
/// PostgreSQL data directory path before any connection or destructive SQL runs.
pub fn validate_disposable_inputs(
    marker: Option<&str>,
    data_dir: Option<&str>,
) -> Result<PathBuf, String> {
    if marker != Some("1") {
        return Err(format!(
            "refusing to run destructive PostgreSQL test without {DISPOSABLE_ENV}=1"
        ));
    }
    let raw = data_dir
        .filter(|v| !v.trim().is_empty())
        .ok_or_else(|| format!("refusing to run destructive PostgreSQL test without {DATA_DIR_ENV}"))?;
    let raw_path = Path::new(raw);
    if !raw_path.is_absolute() {
        return Err(format!(
            "{DATA_DIR_ENV} must be an absolute canonical path, got {raw:?}"
        ));
    }
    let canonical = fs::canonicalize(raw_path).map_err(|err| {
        format!("{DATA_DIR_ENV} ({raw:?}) could not be canonicalized: {err}")
    })?;
    if canonical != raw_path {
        return Err(format!(
            "{DATA_DIR_ENV} ({raw:?}) must already be canonical ({})",
            canonical.display()
        ));
    }
    if !canonical.is_dir() {
        return Err(format!(
            "{DATA_DIR_ENV} ({}) is not a directory",
            canonical.display()
        ));
    }
    let is_data_subdir = canonical.file_name() == Some(OsStr::new("data"));
    let parent_is_harness_tmp = canonical
        .parent()
        .and_then(|p| p.file_name())
        .and_then(|n| n.to_str())
        .is_some_and(|name| name.starts_with("foxy-index-store."));
    if !(is_data_subdir && parent_is_harness_tmp) {
        return Err(format!(
            "{DATA_DIR_ENV} ({}) is not an ephemeral scripts/test_index_store.sh data directory",
            canonical.display()
        ));
    }
    Ok(canonical)
}

/// Validates the current process environment against the disposable harness rules.
pub fn expected_data_dir() -> PathBuf {
    let marker = std::env::var(DISPOSABLE_ENV).ok();
    let data_dir = std::env::var(DATA_DIR_ENV).ok();
    validate_disposable_inputs(marker.as_deref(), data_dir.as_deref())
        .unwrap_or_else(|err| panic!("{err}"))
}

/// Returns the disposable PostgreSQL connection string when configured by the
/// harness, or `None` to skip cleanly when unset and not required.
pub fn connection_string(test_label: &str) -> Option<String> {
    match std::env::var(CONNECTION_ENV) {
        Ok(value) if !value.trim().is_empty() => {
            // Never accept an ambient DSN without the explicit disposable harness guard.
            let _ = expected_data_dir();
            Some(value)
        }
        _ => {
            if std::env::var(REQUIRED_ENV).is_ok() {
                panic!("{CONNECTION_ENV} must be set when {REQUIRED_ENV} is set");
            }
            eprintln!("skipping {test_label}: {CONNECTION_ENV} is not set");
            None
        }
    }
}

/// Verifies that the connected PostgreSQL server's canonical `data_directory`
/// matches the ephemeral directory exported by `scripts/test_index_store.sh`.
pub fn verify_connected(client: &mut Client) {
    let expected = expected_data_dir();
    let actual: String = client
        .query_one("SELECT current_setting('data_directory')", &[])
        .expect("query PostgreSQL data_directory")
        .get(0);
    let actual_canonical = fs::canonicalize(Path::new(&actual)).unwrap_or_else(|err| {
        panic!("could not canonicalize connected data_directory {actual:?}: {err}")
    });
    assert_eq!(
        actual_canonical,
        expected,
        "refusing destructive operation: connected data_directory ({}) does not match disposable harness directory ({})",
        actual_canonical.display(),
        expected.display()
    );
}

/// Connects to PostgreSQL only after validating the harness marker and
/// confirming the server's canonical `data_directory`.
pub fn connect(conn: &str) -> Client {
    let _ = expected_data_dir();
    let mut client = Client::connect(conn, NoTls).expect("connect to disposable PostgreSQL");
    verify_connected(&mut client);
    client
}

/// Verifies the connected cluster is disposable before truncating scheduler tables.
pub fn truncate_scheduler_tables(client: &mut Client) {
    verify_connected(client);
    client
        .batch_execute(
            "TRUNCATE foxy_scout.scheduler_task, foxy_scout.scheduler_job,
                      foxy_scout.scheduler_session, foxy_scout.scheduler_worker
             RESTART IDENTITY CASCADE;",
        )
        .expect("truncate scheduler tables");
}
