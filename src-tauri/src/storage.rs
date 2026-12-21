//! Versioned local snapshots. Save files are only ever opened for reading.
use flate2::{read::GzDecoder, write::GzEncoder, Compression};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{Read, Write},
    path::{Path, PathBuf},
    time::{Instant, UNIX_EPOCH},
};

const SCHEMA: &str = "foxy-agreed-professional-terms-v14";
#[derive(Serialize, Deserialize, Debug)]
pub struct Snapshot {
    pub players: Vec<Value>,
    pub staff: Vec<Value>,
    pub game_year: i32,
    pub game_date: String,
    pub fm_version: i32,
    #[serde(default)]
    pub reader_warnings: Vec<String>,
    #[serde(default)]
    pub managed_club: Option<crate::save_reader::ManagedClub>,
    #[serde(default)]
    pub revision: String,
    pub cache_hit: bool,
    pub elapsed_ms: u128,
}
#[derive(Serialize, Deserialize)]
struct Envelope {
    schema: String,
    key: String,
    snapshot: Snapshot,
}

pub fn cache_root() -> PathBuf {
    std::env::var_os("FSS_CACHE_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            dirs::cache_dir()
                .unwrap_or_else(std::env::temp_dir)
                .join("FoxyScout")
                .join("rust")
        })
}

pub fn fingerprint(path: &Path) -> Result<String, String> {
    let path = path
        .canonicalize()
        .map_err(|e| format!("Cannot open save: {e}"))?;
    let meta = path.metadata().map_err(|e| e.to_string())?;
    if !meta.is_file() {
        return Err("Select a Football Manager .fm save file.".into());
    }
    let modified = meta
        .modified()
        .map_err(|e| e.to_string())?
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    #[cfg(unix)]
    let extra = {
        use std::os::unix::fs::MetadataExt;
        format!("{}:{}:{}", meta.ino(), meta.ctime(), meta.ctime_nsec())
    };
    #[cfg(not(unix))]
    let extra = format!("{:?}", meta.created());
    let identity = format!(
        "{SCHEMA}|{}|{}|{modified}|{extra}",
        path.display(),
        meta.len()
    );
    Ok(format!("{:x}", Sha256::digest(identity.as_bytes())))
}

pub fn atomic_write(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let parent = path.parent().ok_or("Destination has no folder")?;
    fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    let mut file = tempfile::NamedTempFile::new_in(parent).map_err(|e| e.to_string())?;
    file.write_all(bytes)
        .and_then(|_| file.as_file().sync_all())
        .map_err(|e| e.to_string())?;
    file.persist(path).map_err(|e| e.to_string())?;
    Ok(())
}

pub fn load_save(path: &Path, force: bool) -> Result<Snapshot, String> {
    load_save_at(path, force, &cache_root(), crate::parser::parse_save_file)
}

fn load_save_at<F>(path: &Path, force: bool, root: &Path, parser: F) -> Result<Snapshot, String>
where
    F: FnOnce(&Path) -> Result<crate::parser::ParseResult, String>,
{
    let start = Instant::now();
    if !path
        .extension()
        .is_some_and(|s| s.eq_ignore_ascii_case("fm"))
    {
        return Err("Select a Football Manager .fm save file.".into());
    }
    let key = fingerprint(path)?;
    let location = root.join(format!("{key}.json.gz"));
    if !force {
        if let Ok(file) = fs::File::open(&location) {
            let mut bytes = Vec::new();
            let decoded = GzDecoder::new(file)
                .take(2 * 1024 * 1024 * 1024)
                .read_to_end(&mut bytes)
                .ok()
                .and_then(|_| serde_json::from_slice::<Envelope>(&bytes).ok());
            if let Some(mut cached) = decoded {
                if cached.schema == SCHEMA
                    && cached.key == key
                    && [24, 26, 27].contains(&cached.snapshot.fm_version)
                    && fingerprint(path)? == key
                {
                    cached.snapshot.revision = key.clone();
                    cached.snapshot.cache_hit = true;
                    cached.snapshot.elapsed_ms = start.elapsed().as_millis();
                    return Ok(cached.snapshot);
                }
            }
        }
    }
    let mut parsed = parser(path)?;
    if ![24, 26, 27].contains(&parsed.fm_version) {
        return Err("Select an FM24, FM26 or FM27 save.".into());
    }
    crate::enrich::enrich_players(&mut parsed.players, &parsed.game_date);
    // The webview needs table fields only. Decode detailed role reports on demand,
    // avoiding duplicate binary-reader records and thousands of unused role arrays.
    for player in &mut parsed.players {
        if let Some(row) = player.as_object_mut() {
            row.retain(|key, _| {
                matches!(
                    key.as_str(),
                    "home_grown_club_uids"
                        | "home_grown_nation_ids"
                        | "transfer_value_raw"
                        | "transfer_value_state"
                        | "uid_is_save_local"
                ) || (key != "RoleReport" && !key.starts_with(|c: char| c.is_ascii_lowercase()))
            });
        }
    }
    if fingerprint(path)? != key {
        return Err(
            "The save changed while loading. Finish saving in Football Manager and load it again."
                .into(),
        );
    }
    let result = Snapshot {
        players: parsed.players,
        staff: parsed.staff,
        game_year: parsed.game_year,
        game_date: parsed.game_date,
        fm_version: parsed.fm_version,
        reader_warnings: parsed.reader_warnings,
        managed_club: parsed.managed_club,
        revision: key.clone(),
        cache_hit: false,
        elapsed_ms: start.elapsed().as_millis(),
    };
    let mut envelope = Envelope {
        schema: SCHEMA.into(),
        key,
        snapshot: result,
    };
    // Cache failure must never prevent reading an otherwise valid save.
    let mut encoder = GzEncoder::new(Vec::new(), Compression::fast());
    if let Ok(json) = serde_json::to_vec(&envelope) {
        if encoder.write_all(&json).is_ok() {
            if let Ok(bytes) = encoder.finish() {
                let _ = atomic_write(&location, &bytes);
            }
        }
    }
    envelope.snapshot.elapsed_ms = start.elapsed().as_millis();
    Ok(envelope.snapshot)
}

pub fn list_saves(directory: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(directory) else {
        return vec![];
    };
    let mut paths: Vec<_> = entries
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| p.is_file() && p.extension().is_some_and(|s| s.eq_ignore_ascii_case("fm")))
        .collect();
    paths.sort_by_key(|p| std::cmp::Reverse(p.metadata().and_then(|m| m.modified()).ok()));
    paths
}

pub fn default_save_folders() -> Vec<PathBuf> {
    save_folders_for(
        &dirs::home_dir().unwrap_or_default(),
        dirs::document_dir().as_deref(),
        dirs::data_local_dir().as_deref(),
    )
}

fn save_folders_for(home: &Path, documents: Option<&Path>, data: Option<&Path>) -> Vec<PathBuf> {
    let mut folders = Vec::new();
    for edition in [
        "Football Manager 2024",
        "Football Manager 26",
        "Football Manager 27",
    ] {
        let relative = Path::new("Sports Interactive").join(edition).join("games");
        folders.push(home.join("Library/Application Support").join(&relative));
        if let Some(docs) = documents {
            folders.push(docs.join(&relative));
        }
        if let Some(data) = data {
            folders.push(data.join(&relative));
        }
        folders.push(home.join(".local/share").join(&relative));
        // Linux installations can also use Steam's Proton Windows Documents tree.
        for steam in [
            home.join(".local/share/Steam"),
            home.join(".steam/steam"),
            home.join(".var/app/com.valvesoftware.Steam/.local/share/Steam"),
        ] {
            let compat = steam.join("steamapps/compatdata");
            if let Ok(entries) = fs::read_dir(compat) {
                for entry in entries.filter_map(Result::ok) {
                    folders.push(
                        entry
                            .path()
                            .join("pfx/drive_c/users/steamuser/Documents")
                            .join(&relative),
                    );
                }
            }
        }
    }
    let capitalized: Vec<_> = folders
        .iter()
        .filter_map(|p| p.parent().map(|d| d.join("Games")))
        .collect();
    folders.extend(capitalized);
    let mut seen = std::collections::HashSet::new();
    folders.retain(|path| seen.insert(path.clone()));
    folders
}

#[cfg(test)]
mod tests {
    use super::*;
    fn fixture(_: &Path) -> Result<crate::parser::ParseResult, String> {
        Ok(crate::parser::ParseResult {
            players: vec![],
            staff: vec![],
            game_year: 2031,
            game_date: "2031-08-17".into(),
            fm_version: 24,
            reader_warnings: vec![],
            managed_club: None,
        })
    }
    #[test]
    fn all_editions_cache_and_reopen_without_losing_reader_notes() {
        let dir = tempfile::tempdir().unwrap();
        for version in [24, 26, 27] {
            let path = dir.path().join(format!("save-{version}.fm"));
            fs::write(&path, b"save").unwrap();
            let cache = dir.path().join("cache");
            let first = load_save_at(&path, false, &cache, |p| {
                let mut parsed = fixture(p)?;
                parsed.fm_version = version;
                parsed.managed_club = Some(crate::save_reader::ManagedClub {
                    id: 42, name: "Example FC".into(), manager_name: Some("Human".into()),
                });
                parsed.reader_warnings = vec!["Partial build coverage".into()];
                Ok(parsed)
            }).unwrap();
            assert!(!first.cache_hit);
            let cached = load_save_at(&path, false, &cache, |_| panic!("must use cache")).unwrap();
            assert!(cached.cache_hit);
            assert_eq!(cached.fm_version, version);
            assert_eq!(cached.managed_club.as_ref().unwrap().name, "Example FC");
            assert_eq!(cached.reader_warnings, first.reader_warnings);
        }
    }
    #[test]
    fn default_folders_cover_editions_and_both_directory_cases() {
        let home = Path::new("/fictional/home");
        let docs = home.join("Documents");
        let data = home.join(".local/share");
        let folders = save_folders_for(home, Some(&docs), Some(&data));
        for edition in ["Football Manager 2024", "Football Manager 26", "Football Manager 27"] {
            for name in ["games", "Games"] {
                let relative = Path::new("Sports Interactive").join(edition).join(name);
                assert!(folders.contains(&docs.join(&relative)));
                assert!(folders.contains(&data.join(&relative)));
                assert!(folders.contains(&home.join("Library/Application Support").join(relative)));
            }
        }
        let unique: std::collections::HashSet<_> = folders.iter().collect();
        assert_eq!(folders.len(), unique.len());
    }
    #[test]
    fn snapshots_survive_sessions_and_corrupt_caches_rebuild() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("save.fm");
        let cache = dir.path().join("cache");
        fs::write(&path, b"save").unwrap();
        assert!(
            !load_save_at(&path, false, &cache, fixture)
                .unwrap()
                .cache_hit
        );
        assert!(
            load_save_at(&path, false, &cache, |_| panic!("must use cache"))
                .unwrap()
                .cache_hit
        );
        let location = cache.join(format!("{}.json.gz", fingerprint(&path).unwrap()));
        fs::write(&location, b"corrupt").unwrap();
        assert!(
            !load_save_at(&path, false, &cache, fixture)
                .unwrap()
                .cache_hit
        );
        assert!(
            !load_save_at(&path, true, &cache, fixture)
                .unwrap()
                .cache_hit
        );
        fs::write(&path, b"changed save").unwrap();
        assert!(
            !load_save_at(&path, false, &cache, fixture)
                .unwrap()
                .cache_hit
        );
    }
    #[test]
    fn listing_flags_survive_snapshot_compaction_and_cache() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("save.fm");
        let cache = dir.path().join("cache");
        fs::write(&path, b"save").unwrap();
        let snapshot = load_save_at(&path, false, &cache, |p| {
            let mut result = fixture(p)?;
            result.players.push(serde_json::json!({
                "attributes": {}, "positions": {}, "personality": {},
                "contract_listing_flags": 3,
            }));
            Ok(result)
        })
        .unwrap();
        assert_eq!(snapshot.players[0]["TransferListed"], true);
        assert_eq!(snapshot.players[0]["LoanListed"], true);
        assert!(snapshot.players[0].get("contract_listing_flags").is_none());
        let cached = load_save_at(&path, false, &cache, |_| panic!("must use cache")).unwrap();
        assert!(cached.cache_hit);
        assert_eq!(cached.players, snapshot.players);
    }
    #[test]
    fn fm26_evidence_survives_snapshot_compaction_and_cache() {
        let fixture_path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../tests/fixtures/fm26-synthetic.fm");
        let dir = tempfile::tempdir().unwrap();
        let cache = dir.path().join("cache");
        let allowed_lowercase = [
            "home_grown_club_uids",
            "home_grown_nation_ids",
            "transfer_value_raw",
            "transfer_value_state",
            "uid_is_save_local",
        ];

        let first = load_save_at(
            &fixture_path,
            false,
            &cache,
            crate::parser::parse_save_file,
        )
        .unwrap();
        assert!(!first.cache_hit);
        assert_eq!(first.fm_version, 26);

        let check = |players: &[Value]| {
            let p900002 = players
                .iter()
                .find(|p| p["UID"] == 900002)
                .expect("player 900002 must exist in FM26 synthetic fixture");
            assert_eq!(p900002["home_grown_club_uids"], serde_json::json!([5002]));
            assert_eq!(p900002["home_grown_nation_ids"], serde_json::json!([5]));
            assert_eq!(p900002["transfer_value_raw"], serde_json::json!(4_500_000));
            assert_eq!(p900002["transfer_value_state"], serde_json::json!("ok"));
            assert_eq!(p900002["uid_is_save_local"], serde_json::json!(false));

            for player in players {
                let obj = player.as_object().expect("player row must be object");
                assert!(!obj.contains_key("attributes"));
                assert!(!obj.contains_key("positions"));
                assert!(!obj.contains_key("personality"));
                assert!(!obj.contains_key("RoleReport"));
                assert!(!obj.contains_key("release_clauses"));
                assert!(!obj.contains_key("best_position"));
                assert!(!obj.contains_key("contract_listing_flags"));
                for key in obj.keys() {
                    if key.starts_with(|c: char| c.is_ascii_lowercase()) {
                        assert!(
                            allowed_lowercase.contains(&key.as_str()),
                            "unexpected lowercase key retained: {key}"
                        );
                    }
                }
            }
        };

        check(&first.players);

        let cached =
            load_save_at(&fixture_path, false, &cache, |_| panic!("must use cache")).unwrap();
        assert!(cached.cache_hit);
        check(&cached.players);
        assert_eq!(cached.players, first.players);
    }
    #[test]
    fn older_nationality_cache_is_rebuilt() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("save.fm");
        let cache = dir.path().join("cache");
        fs::write(&path, b"save").unwrap();
        let key = fingerprint(&path).unwrap();
        let mut old_snapshot = load_save_at(&path, false, &cache, fixture).unwrap();
        old_snapshot.players = vec![serde_json::json!({"Nation": "(203)"})];
        let old = Envelope {
            schema: "foxy-rust-fm24-v2".into(),
            key: key.clone(),
            snapshot: old_snapshot,
        };
        let mut encoder = GzEncoder::new(Vec::new(), Compression::fast());
        encoder
            .write_all(&serde_json::to_vec(&old).unwrap())
            .unwrap();
        atomic_write(
            &cache.join(format!("{key}.json.gz")),
            &encoder.finish().unwrap(),
        )
        .unwrap();
        let rebuilt = load_save_at(&path, false, &cache, fixture).unwrap();
        assert!(!rebuilt.cache_hit);
        assert!(rebuilt.players.is_empty());
    }

    #[test]
    fn changed_or_wrong_version_saves_never_enter_cache() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("save.fm");
        let cache = dir.path().join("cache");
        fs::write(&path, b"save").unwrap();
        let err = load_save_at(&path, false, &cache, |p| {
            fs::write(p, b"FM still saving").unwrap();
            fixture(p)
        })
        .unwrap_err();
        assert!(err.contains("changed"));
        assert!(!cache.exists());
        let err = load_save_at(&path, false, &cache, |p| {
            let mut f = fixture(p)?;
            f.fm_version = 25;
            Ok(f)
        })
        .unwrap_err();
        assert!(err.contains("FM24"));
        assert!(!cache.exists());
    }
    #[test]
    fn fingerprints_detect_replaced_and_changed_saves() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("save.fm");
        fs::write(&path, b"first").unwrap();
        let a = fingerprint(&path).unwrap();
        atomic_write(&path, b"second").unwrap();
        assert_ne!(a, fingerprint(&path).unwrap());
    }
    #[test]
    fn atomic_writes_and_folder_listing() {
        let dir = tempfile::tempdir().unwrap();
        atomic_write(&dir.path().join("nested/a.fm"), b"save").unwrap();
        fs::write(dir.path().join("nested/other.txt"), b"no").unwrap();
        assert_eq!(list_saves(&dir.path().join("nested")).len(), 1);
        assert!(list_saves(&dir.path().join("missing")).is_empty());
        assert!(load_save(&dir.path().join("other.txt"), false)
            .unwrap_err()
            .contains(".fm"));
    }
}
