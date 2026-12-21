//! Quick Load for explicitly pinned saves. Save files are only ever read.
use crate::storage::Snapshot;
use serde::{Deserialize, Serialize};
use std::{
    collections::HashSet,
    fs,
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

const QUIET_INTERVAL: Duration = Duration::from_millis(500);
const MAX_RETRIES: usize = 2;

#[derive(Serialize, Deserialize, Debug)]
pub struct QuickLoadResult {
    pub path: String,
    pub modified_ms: u64,
    pub snapshot: Snapshot,
}

#[cfg(unix)]
#[derive(Clone, Debug, PartialEq, Eq)]
struct FileIdentity {
    dev: u64,
    ino: u64,
}

#[cfg(unix)]
fn file_identity(meta: &fs::Metadata) -> FileIdentity {
    use std::os::unix::fs::MetadataExt;
    FileIdentity {
        dev: meta.dev(),
        ino: meta.ino(),
    }
}

#[cfg(not(unix))]
#[derive(Clone, Debug, PartialEq, Eq)]
struct FileIdentity {
    created: Option<SystemTime>,
}

#[cfg(not(unix))]
fn file_identity(meta: &fs::Metadata) -> FileIdentity {
    FileIdentity {
        created: meta.created().ok(),
    }
}

#[derive(Clone, Debug)]
struct PinnedFile {
    display_path: String,
    fs_path: PathBuf,
    identity: FileIdentity,
    len: u64,
    modified: SystemTime,
    modified_ms: u64,
}

impl PinnedFile {
    fn same_state(&self, other: &Self) -> bool {
        self.fs_path == other.fs_path
            && self.identity == other.identity
            && self.len == other.len
            && self.modified == other.modified
    }
}

pub fn quick_load(paths: Vec<String>) -> Result<QuickLoadResult, String> {
    quick_load_with(
        paths,
        std::thread::sleep,
        |path| crate::storage::load_save(path, true),
    )
}

fn quick_load_with<D, P>(
    paths: Vec<String>,
    mut delay: D,
    mut parser: P,
) -> Result<QuickLoadResult, String>
where
    D: FnMut(Duration),
    P: FnMut(&Path) -> Result<Snapshot, String>,
{
    let mut retries = 0usize;
    loop {
        let before = resolve_selection(&paths)?;
        delay(QUIET_INTERVAL);
        let after_wait = resolve_selection(&paths)?;

        if !before.same_state(&after_wait) {
            check_selected_exists(&before)?;
            if retries < MAX_RETRIES {
                retries += 1;
                continue;
            }
            return Err(changing_error());
        }

        let parsed = parser(&before.fs_path);
        let after_parse = resolve_selection(&paths)?;
        if !before.same_state(&after_parse) {
            check_selected_exists(&before)?;
            if retries < MAX_RETRIES {
                retries += 1;
                continue;
            }
            return Err(changing_error());
        }

        let snapshot = parsed.map_err(|e| {
            format!(
                "Cannot load the newest pinned save {}: {e}",
                before.display_path
            )
        })?;
        return Ok(QuickLoadResult {
            path: before.display_path,
            modified_ms: before.modified_ms,
            snapshot,
        });
    }
}

fn changing_error() -> String {
    "The pinned saves kept changing while loading. Finish saving in Football Manager and try again."
        .into()
}

fn check_selected_exists(selected: &PinnedFile) -> Result<(), String> {
    match fs::metadata(&selected.fs_path) {
        Ok(meta) if meta.is_file() => Ok(()),
        Ok(_) => Err(format!(
            "The newest pinned save {} is no longer a regular file. Choose a save and try again.",
            selected.display_path
        )),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Err(format!(
            "The newest pinned save {} disappeared while loading. Choose a save and try again.",
            selected.display_path
        )),
        Err(e) => Err(format!(
            "Cannot read pinned save {}: {e}",
            selected.display_path
        )),
    }
}

fn resolve_selection(paths: &[String]) -> Result<PinnedFile, String> {
    let files = collect_pins(paths)?;
    if files.is_empty() {
        return Err(
            "No usable pinned Football Manager .fm save was found. Choose a save file to load."
                .into(),
        );
    }

    let mut newest = 0usize;
    for i in 1..files.len() {
        if files[i].modified > files[newest].modified {
            newest = i;
        }
    }
    let selected = &files[newest];
    if files
        .iter()
        .enumerate()
        .any(|(i, file)| i != newest && file.modified == selected.modified)
    {
        return Err(
            "Two pinned saves have the same newest modification time, so the newest save is ambiguous. Choose the save you want to load."
                .into(),
        );
    }
    Ok(selected.clone())
}

fn collect_pins(paths: &[String]) -> Result<Vec<PinnedFile>, String> {
    let mut files = Vec::new();
    let mut seen = HashSet::new();
    for raw in paths {
        let raw_path = Path::new(raw);
        if !raw_path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("fm"))
        {
            continue;
        }
        let meta = match fs::metadata(raw_path) {
            Ok(meta) => meta,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(format!("Cannot read pinned save {raw}: {e}")),
        };
        if !meta.is_file() {
            continue;
        }
        let fs_path = match raw_path.canonicalize() {
            Ok(path) => path,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(format!("Cannot open pinned save {raw}: {e}")),
        };
        if !seen.insert(fs_path.clone()) {
            continue;
        }
        let meta = fs::metadata(&fs_path)
            .map_err(|e| format!("Cannot read pinned save {raw}: {e}"))?;
        if !meta.is_file() {
            continue;
        }
        let modified = meta
            .modified()
            .map_err(|e| format!("Cannot read modification time for pinned save {raw}: {e}"))?;
        let modified_ms = modified
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0)
            .min(u128::from(u64::MAX)) as u64;
        files.push(PinnedFile {
            display_path: raw.clone(),
            fs_path,
            identity: file_identity(&meta),
            len: meta.len(),
            modified,
            modified_ms,
        });
    }
    Ok(files)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::{
        cell::Cell,
        fs::OpenOptions,
    };
    use tempfile::tempdir;

    fn snapshot(marker: i64, version: i32) -> Snapshot {
        Snapshot {
            players: vec![json!({ "uid": marker })],
            staff: vec![],
            game_year: 2031,
            game_date: "2031-03-01".into(),
            fm_version: version,
            reader_warnings: vec![],
            managed_club: None,
            revision: String::new(),
            cache_hit: false,
            elapsed_ms: 0,
        }
    }

    fn set_mtime(path: &Path, millis: u64) {
        OpenOptions::new()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(UNIX_EPOCH + Duration::from_millis(millis))
            .unwrap();
    }

    fn write_fm(path: &Path, bytes: &[u8], millis: u64) {
        fs::write(path, bytes).unwrap();
        set_mtime(path, millis);
    }

    fn path_string(path: &Path) -> String {
        path.to_string_lossy().into_owned()
    }

    #[test]
    fn mutations_during_wait_retry_twice_then_succeed() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("pinned.fm");
        write_fm(&path, b"v0", 1_000);
        let waits = Cell::new(0usize);
        let parses = Cell::new(0usize);

        let result = quick_load_with(
            vec![path_string(&path)],
            |_| {
                let n = waits.get() + 1;
                waits.set(n);
                if n <= 2 {
                    fs::write(&path, format!("v{n}")).unwrap();
                    set_mtime(&path, 1_000 + n as u64 * 1_000);
                }
            },
            |p| {
                parses.set(parses.get() + 1);
                let bytes = fs::read(p).unwrap();
                let version = if bytes == b"v2" { 27 } else { 26 };
                Ok(snapshot(i64::from(version), version))
            },
        )
        .unwrap();

        assert_eq!(waits.get(), 3);
        assert_eq!(parses.get(), 1);
        assert_eq!(result.path, path_string(&path));
        assert_eq!(result.modified_ms, 3_000);
        assert_eq!(result.snapshot.fm_version, 27);
        assert_eq!(result.snapshot.players[0]["uid"], 27);
    }

    #[test]
    fn sustained_mutations_during_wait_fail_after_bounded_retries() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("pinned.fm");
        write_fm(&path, b"v0", 1_000);
        let waits = Cell::new(0usize);

        let err = quick_load_with(
            vec![path_string(&path)],
            |_| {
                let n = waits.get() + 1;
                waits.set(n);
                fs::write(&path, format!("v{n}")).unwrap();
                set_mtime(&path, 1_000 + n as u64 * 1_000);
            },
            |_| -> Result<Snapshot, String> { panic!("must not parse a changing save") },
        )
        .unwrap_err();

        assert_eq!(waits.get(), 3);
        assert!(err.contains("changing"), "unexpected error: {err}");
    }

    #[test]
    fn mutation_during_parse_never_returns_a_stale_snapshot() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("pinned.fm");
        write_fm(&path, b"v0", 1_000);
        let waits = Cell::new(0usize);
        let parses = Cell::new(0usize);

        let result = quick_load_with(
            vec![path_string(&path)],
            |_| waits.set(waits.get() + 1),
            |p| {
                let n = parses.get() + 1;
                parses.set(n);
                if n == 1 {
                    fs::write(p, b"v1").unwrap();
                    set_mtime(p, 2_000);
                    return Ok(snapshot(1, 26));
                }
                let _ = fs::read(p).unwrap();
                Ok(snapshot(2, 27))
            },
        )
        .unwrap();

        assert_eq!(parses.get(), 2);
        assert_eq!(waits.get(), 2);
        assert_eq!(result.modified_ms, 2_000);
        assert_eq!(result.snapshot.fm_version, 27);
        assert_eq!(result.snapshot.players[0]["uid"], 2);
    }

    #[test]
    fn sustained_mutations_during_parse_fail_without_stale_success() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("pinned.fm");
        write_fm(&path, b"v0", 1_000);
        let parses = Cell::new(0usize);

        let err = quick_load_with(
            vec![path_string(&path)],
            |_| {},
            |p| {
                let n = parses.get() + 1;
                parses.set(n);
                fs::write(p, format!("v{n}")).unwrap();
                set_mtime(p, 1_000 + n as u64 * 1_000);
                Ok(snapshot(n as i64, 26))
            },
        )
        .unwrap_err();

        assert_eq!(parses.get(), 3);
        assert!(err.contains("changing"), "unexpected error: {err}");
    }

    #[test]
    fn newer_selection_change_during_wait_restarts_from_the_new_newest() {
        let dir = tempdir().unwrap();
        let first = dir.path().join("a.fm");
        let second = dir.path().join("b.fm");
        write_fm(&first, b"a0", 2_000);
        write_fm(&second, b"b0", 1_000);
        let waits = Cell::new(0usize);
        let parsed_path = std::cell::RefCell::new(PathBuf::new());

        let result = quick_load_with(
            vec![path_string(&first), path_string(&second)],
            |_| {
                waits.set(waits.get() + 1);
                if waits.get() == 1 {
                    write_fm(&second, b"b1", 3_000);
                }
            },
            |p| {
                *parsed_path.borrow_mut() = p.to_path_buf();
                Ok(snapshot(27, 27))
            },
        )
        .unwrap();

        assert_eq!(waits.get(), 2);
        assert_eq!(*parsed_path.borrow(), second.canonicalize().unwrap());
        assert_eq!(result.path, path_string(&second));
        assert_eq!(result.modified_ms, 3_000);
    }

    #[test]
    fn corrupt_newest_is_not_retried_and_never_substitutes_older() {
        let dir = tempdir().unwrap();
        let older = dir.path().join("older.fm");
        let newest = dir.path().join("newest.fm");
        write_fm(&older, b"old", 1_000);
        write_fm(&newest, b"bad", 2_000);
        let waits = Cell::new(0usize);
        let parses = Cell::new(0usize);

        let err = quick_load_with(
            vec![path_string(&older), path_string(&newest)],
            |_| waits.set(waits.get() + 1),
            |_| {
                parses.set(parses.get() + 1);
                Err("corrupt save payload".into())
            },
        )
        .unwrap_err();

        assert_eq!(waits.get(), 1);
        assert_eq!(parses.get(), 1);
        assert!(err.contains("corrupt save payload"), "unexpected error: {err}");
        assert!(err.contains("newest.fm"), "error should name the newest pin: {err}");
    }

    #[test]
    fn disappeared_newest_never_falls_back_to_older_pin() {
        let dir = tempdir().unwrap();
        let older = dir.path().join("older.fm");
        let newest = dir.path().join("newest.fm");
        write_fm(&older, b"old", 1_000);
        write_fm(&newest, b"new", 2_000);
        let waits = Cell::new(0usize);

        let err = quick_load_with(
            vec![path_string(&older), path_string(&newest)],
            |_| {
                waits.set(waits.get() + 1);
                fs::remove_file(&newest).unwrap();
            },
            |_| -> Result<Snapshot, String> { panic!("must not parse an older substitute") },
        )
        .unwrap_err();

        assert_eq!(waits.get(), 1);
        assert!(err.contains("disappeared"), "unexpected error: {err}");
    }

    #[cfg(unix)]
    #[test]
    fn replaced_file_identity_during_parse_is_detected_even_with_same_len_and_mtime() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("pinned.fm");
        let replacement = dir.path().join("replacement.fm");
        write_fm(&path, b"v0", 1_000);
        let parses = Cell::new(0usize);

        let result = quick_load_with(
            vec![path_string(&path)],
            |_| {},
            |p| {
                let n = parses.get() + 1;
                parses.set(n);
                if n == 1 {
                    write_fm(&replacement, b"v1", 1_000);
                    fs::remove_file(p).unwrap();
                    fs::rename(&replacement, p).unwrap();
                    return Ok(snapshot(1, 26));
                }
                Ok(snapshot(2, 27))
            },
        )
        .unwrap();

        assert_eq!(parses.get(), 2);
        assert_eq!(result.snapshot.fm_version, 27);
        assert_eq!(result.snapshot.players[0]["uid"], 2);
    }
}
