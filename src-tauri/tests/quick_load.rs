use foxy_scout::quick_load::quick_load;
use std::{
    fs::{self, OpenOptions},
    path::{Path, PathBuf},
    sync::OnceLock,
    time::{Duration, UNIX_EPOCH},
};

fn isolate_cache() {
    static CACHE: OnceLock<PathBuf> = OnceLock::new();
    let dir = CACHE.get_or_init(|| {
        let dir = tempfile::tempdir().unwrap().keep();
        std::env::set_var("FSS_CACHE_DIR", &dir);
        dir
    });
    let _ = dir;
}

fn fixture(version: i32) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join(format!("../tests/fixtures/fm{version}-synthetic.fm"))
}

fn set_mtime(path: &Path, millis: u64) {
    let file = OpenOptions::new().write(true).open(path).unwrap();
    file.set_modified(UNIX_EPOCH + Duration::from_millis(millis))
        .unwrap();
}

fn pinned_copy(dir: &Path, name: &str, version: i32, mtime_ms: u64) -> (PathBuf, Vec<u8>) {
    let bytes = fs::read(fixture(version)).unwrap();
    let path = dir.join(name);
    fs::write(&path, &bytes).unwrap();
    set_mtime(&path, mtime_ms);
    (path, bytes)
}

fn s(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

#[test]
fn quick_load_newest_pinned_save_wins_over_newer_unlinked_save_and_stays_unchanged() {
    isolate_cache();
    let dir = tempfile::tempdir().unwrap();
    let (older, older_bytes) = pinned_copy(dir.path(), "alpha.fm", 26, 1_700_000_001_000);
    let (newer, newer_bytes) = pinned_copy(dir.path(), "beta.fm", 27, 1_700_000_002_000);
    let (unlinked, unlinked_bytes) = pinned_copy(dir.path(), "gamma.fm", 26, 1_700_000_003_000);

    let result = quick_load(vec![s(&older), s(&newer)]).unwrap();
    assert_eq!(result.path, s(&newer));
    assert_eq!(result.modified_ms, 1_700_000_002_000);
    assert_eq!(result.snapshot.fm_version, 27);
    assert_eq!(result.snapshot.game_date, "2032-07-08");
    assert!(!result.snapshot.players.is_empty());

    assert_eq!(fs::read(&older).unwrap(), older_bytes);
    assert_eq!(fs::read(&newer).unwrap(), newer_bytes);
    assert_eq!(fs::read(&unlinked).unwrap(), unlinked_bytes);

    // Only the newest pinned copy is returned even when the older pin is FM26.
    let older_only = quick_load(vec![s(&older)]).unwrap();
    assert_eq!(older_only.path, s(&older));
    assert_eq!(older_only.modified_ms, 1_700_000_001_000);
    assert_eq!(older_only.snapshot.fm_version, 26);
    assert_eq!(older_only.snapshot.game_date, "2031-03-01");
}

#[test]
fn quick_load_deduplicates_spellings_and_ignores_missing_or_invalid_pins() {
    isolate_cache();
    let dir = tempfile::tempdir().unwrap();
    let (valid, valid_bytes) = pinned_copy(dir.path(), "career.fm", 26, 1_700_000_005_000);
    let missing = dir.path().join("missing.fm");
    let (text_file, text_bytes) = pinned_copy(dir.path(), "newer.txt", 27, 1_700_000_009_000);
    let alternate = dir.path().join(".").join("career.fm");

    let result = quick_load(vec![
        s(&missing),
        s(&text_file),
        s(&valid),
        s(&valid),
        s(&alternate),
    ])
    .unwrap();
    assert_eq!(result.path, s(&valid));
    assert_eq!(result.modified_ms, 1_700_000_005_000);
    assert_eq!(result.snapshot.fm_version, 26);
    assert_eq!(fs::read(&valid).unwrap(), valid_bytes);
    assert_eq!(fs::read(&text_file).unwrap(), text_bytes);

    for paths in [
        vec![],
        vec![s(&missing)],
        vec![s(&text_file)],
        vec![s(&missing), s(&text_file)],
    ] {
        let err = quick_load(paths).unwrap_err();
        assert!(
            err.to_lowercase().contains("choose"),
            "unusable pins should request a chooser selection, got: {err}"
        );
    }
}

#[test]
fn quick_load_rejects_equal_newest_timestamps_as_ambiguous() {
    isolate_cache();
    let dir = tempfile::tempdir().unwrap();
    let (first, first_bytes) = pinned_copy(dir.path(), "first.fm", 26, 1_700_000_010_000);
    let (second, second_bytes) = pinned_copy(dir.path(), "second.fm", 27, 1_700_000_010_000);
    let (older, _) = pinned_copy(dir.path(), "older.fm", 26, 1_700_000_001_000);

    for paths in [
        vec![s(&first), s(&second)],
        vec![s(&older), s(&first), s(&second)],
    ] {
        let err = quick_load(paths).unwrap_err();
        assert!(
            err.to_lowercase().contains("same") || err.to_lowercase().contains("ambiguous"),
            "tie should explain ambiguity, got: {err}"
        );
    }
    assert_eq!(fs::read(&first).unwrap(), first_bytes);
    assert_eq!(fs::read(&second).unwrap(), second_bytes);
}

#[test]
fn quick_load_corrupt_newest_returns_error_without_substituting_older_career() {
    isolate_cache();
    let dir = tempfile::tempdir().unwrap();
    let (older, older_bytes) = pinned_copy(dir.path(), "healthy.fm", 26, 1_700_000_001_000);
    let newest = dir.path().join("writing.fm");
    fs::write(&newest, b"not a valid save").unwrap();
    set_mtime(&newest, 1_700_000_020_000);
    let corrupt_bytes = fs::read(&newest).unwrap();

    let err = quick_load(vec![s(&older), s(&newest)]).unwrap_err();
    assert!(!err.is_empty());
    assert_eq!(fs::read(&older).unwrap(), older_bytes);
    assert_eq!(fs::read(&newest).unwrap(), corrupt_bytes);
}
