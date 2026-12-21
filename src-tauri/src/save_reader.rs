//! Dispatch by the save's embedded edition, using a bundled reader without a shell.
use crate::parser::ParseResult;
use std::{
    path::{Path, PathBuf},
    process::{Command, Output},
};

fn reader_path() -> Result<PathBuf, String> {
    if let Some(path) = std::env::var_os("FSS_READER_PATH") {
        return Ok(PathBuf::from(path));
    }
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let name = if cfg!(windows) {
        "foxy-reader.exe"
    } else {
        "foxy-reader"
    };
    let bundled = exe
        .parent()
        .ok_or("Cannot locate application folder")?
        .join(name);
    if bundled.is_file() {
        return Ok(bundled);
    }
    if cfg!(debug_assertions) || exe.file_stem().is_some_and(|s| s == "scout-data") {
        let suffix = if cfg!(windows) { ".exe" } else { "" };
        let dev = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("binaries")
            .join(format!("foxy-reader-{}{suffix}", env!("FSS_TARGET")));
        if dev.is_file() {
            return Ok(dev);
        }
    }
    Err("The bundled save reader is missing. Reinstall Foxy Scout.".into())
}

fn run_reader(args: &[&std::ffi::OsStr]) -> Result<Output, String> {
    let mut command = Command::new(reader_path()?);
    command.args(args);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x08000000); // CREATE_NO_WINDOW
    }
    let output = command
        .output()
        .map_err(|e| format!("Cannot start save reader: {e}"))?;
    if !output.status.success() {
        let message = String::from_utf8_lossy(&output.stderr);
        let message = message.trim();
        return Err(if message.is_empty() {
            format!("Save reader exited with {}", output.status)
        } else {
            message.chars().take(4000).collect()
        });
    }
    Ok(output)
}

pub fn detect_version(path: &Path) -> Result<i32, String> {
    let output = run_reader(&[path.as_os_str(), std::ffi::OsStr::new("--probe")])?;
    let version = String::from_utf8_lossy(&output.stdout)
        .trim()
        .parse::<i32>()
        .map_err(|_| "The save reader returned an invalid edition".to_string())?;
    if ![24, 26, 27].contains(&version) {
        return Err("Select an FM24, FM26 or FM27 save.".into());
    }
    Ok(version)
}

pub fn parse_modern_save(path: &Path, version: i32) -> Result<ParseResult, String> {
    let directory = tempfile::tempdir().map_err(|e| e.to_string())?;
    let output_path = directory.path().join("snapshot.json");
    run_reader(&[path.as_os_str(), output_path.as_os_str()])?;
    let file = std::fs::File::open(&output_path)
        .map_err(|e| format!("Cannot read save reader output: {e}"))?;
    if file.metadata().map_err(|e| e.to_string())?.len() > 2 * 1024 * 1024 * 1024 {
        return Err("Save reader output exceeds 2 GiB safety limit".into());
    }
    let result: ParseResult = serde_json::from_reader(std::io::BufReader::new(file))
        .map_err(|e| format!("Invalid save reader output: {e}"))?;
    if result.fm_version != version || ![26, 27].contains(&result.fm_version) {
        return Err("The save edition changed while loading. Try again.".into());
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn synthetic_modern_saves_dispatch_from_metadata_and_keep_unknowns() {
        for version in [26, 27] {
            let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
                .join(format!("../tests/fixtures/fm{version}-synthetic.fm"));
            assert_eq!(detect_version(&fixture).unwrap(), version);
            let parsed = crate::parser::parse_save_file(&fixture).unwrap();
            assert_eq!(parsed.fm_version, version);
            assert!(!parsed.players.is_empty());
            assert!(parsed
                .players
                .iter()
                .all(|p| p["contract_listing_flags"].is_null()));
            assert!(parsed.players.iter().all(|p| p["weight"].is_null()));
        }
    }

    #[test]
    fn synthetic_modern_saves_preserve_ids_and_unknowns_on_repeat_parse() {
        let player_ids = |parsed: &ParseResult| -> Vec<i64> {
            parsed
                .players
                .iter()
                .map(|p| p["uid"].as_i64().expect("player uid integer"))
                .collect()
        };
        let staff_ids = |parsed: &ParseResult| -> Vec<i64> {
            parsed
                .staff
                .iter()
                .map(|s| s["uid"].as_i64().expect("staff uid integer"))
                .collect()
        };

        for version in [26, 27] {
            let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
                .join(format!("../tests/fixtures/fm{version}-synthetic.fm"));
            assert_eq!(detect_version(&fixture).unwrap(), version);
            assert_eq!(detect_version(&fixture).unwrap(), version);

            let first = crate::parser::parse_save_file(&fixture).unwrap();
            let second = crate::parser::parse_save_file(&fixture).unwrap();

            assert_eq!(first.fm_version, second.fm_version);
            assert_eq!(first.game_year, second.game_year);
            assert_eq!(first.game_date, second.game_date);
            assert_eq!(player_ids(&first), player_ids(&second));
            assert_eq!(staff_ids(&first), staff_ids(&second));
            assert_eq!(
                first.managed_club.as_ref().map(|c| (c.id, &c.name, &c.manager_name)),
                second.managed_club.as_ref().map(|c| (c.id, &c.name, &c.manager_name)),
            );

            for parsed in [&first, &second] {
                assert!(parsed.players.iter().all(|p| p["weight"].is_null()));
                assert!(parsed.players.iter().all(|p| p["gender"].is_null()));
                assert!(parsed.players.iter().all(|p| p["wage"].is_null()));
                assert!(parsed
                    .players
                    .iter()
                    .all(|p| p["contract_listing_flags"].is_null()));
                assert!(parsed.players.iter().all(|p| p["best_position"] == "DC"));
                assert!(parsed
                    .players
                    .iter()
                    .all(|p| p["uid_is_save_local"] == false));
            }

            if version == 26 {
                assert_eq!(first.game_date, "2031-03-01");
                assert_eq!(player_ids(&first), vec![900002, 900003, 900004, 900015]);
                let club = first.managed_club.as_ref().expect("FM26 managed club");
                assert_eq!(club.id, 5001);
                assert_eq!(club.name, "Northbridge");
                let alex = first
                    .players
                    .iter()
                    .find(|p| p["uid"] == 900002)
                    .expect("FM26 player 900002");
                assert_eq!(alex["home_grown_club_uids"], serde_json::json!([5002]));
                assert_eq!(alex["home_grown_nation_ids"], serde_json::json!([5]));
                assert_eq!(alex["transfer_value_raw"], 4_500_000);
                assert_eq!(alex["transfer_value_state"], "ok");
                for (uid, state) in [(900003, "unset"), (900004, "placeholder"), (900015, "zero")] {
                    let player = first
                        .players
                        .iter()
                        .find(|p| p["uid"] == uid)
                        .expect("FM26 player");
                    assert_eq!(player["home_grown_club_uids"], serde_json::json!([]));
                    assert_eq!(player["home_grown_nation_ids"], serde_json::json!([]));
                    assert!(player["transfer_value_raw"].is_null());
                    assert_eq!(player["transfer_value_state"], state);
                }
                assert!(first.players.iter().any(|p| p["my_club"] == true));
                assert!(first.players.iter().any(|p| p["my_club"] == false));
                assert!(first.players.iter().any(|p| p["my_club"].is_null()));
                assert!(first
                    .players
                    .iter()
                    .any(|p| p["wage_annual_usd"].is_null()));
                assert!(first
                    .players
                    .iter()
                    .any(|p| p["professional_contract_signed"].is_null()));
            } else {
                assert_eq!(first.game_date, "2032-07-08");
                assert_eq!(player_ids(&first), vec![900101]);
                let p27 = &first.players[0];
                // Empty FM27 homegrown lists reflect missing/unverified evidence, never verified ineligible.
                assert_eq!(p27["home_grown_club_uids"], serde_json::json!([]));
                assert_eq!(p27["home_grown_nation_ids"], serde_json::json!([]));
                assert_eq!(p27["transfer_value_raw"], 500_000);
                assert_eq!(p27["transfer_value_state"], "ok");
                assert!(first.managed_club.is_none());
                assert!(first.players.iter().all(|p| p["my_club"].is_null()));
                assert!(first.players.iter().all(|p| p["wage_annual_usd"].is_null()));
                assert!(first.players.iter().all(|p| p["contract_end"].is_null()));
                assert!(first.players.iter().all(|p| p["contract_type"].is_null()));
                assert!(first.players.iter().all(|p| p["release_clauses"].is_null()));
                assert!(first
                    .players
                    .iter()
                    .all(|p| p["professional_contract_signed"].is_null()));
                assert!(!first.reader_warnings.is_empty());
            }
        }
    }

    #[test]
    fn detect_version_and_parse_reject_invalid_input() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("missing.fm");
        assert!(detect_version(&missing).is_err());
        assert!(crate::parser::parse_save_file(&missing).is_err());

        let broken = dir.path().join("broken.fm");
        std::fs::write(&broken, b"not a valid save").unwrap();
        assert!(detect_version(&broken).is_err());
        assert!(crate::parser::parse_save_file(&broken).is_err());

        let misleading = dir.path().join("FM24 career.fm");
        let fm27 = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../tests/fixtures/fm27-synthetic.fm");
        std::fs::copy(&fm27, &misleading).unwrap();
        assert_eq!(detect_version(&misleading).unwrap(), 27);
    }
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct ManagedClub {
    pub id: u32,
    pub name: String,
    pub manager_name: Option<String>,
}
#[derive(serde::Deserialize)]
struct Fm24Context {
    human_count: Option<u16>,
    clubs: Vec<SummaryClub>,
}
#[derive(serde::Deserialize)]
struct SummaryClub {
    name: String,
    manager_name: String,
}

pub fn fm24_managed_club(
    path: &Path,
    data: &[u8],
) -> Result<(Option<ManagedClub>, Vec<u32>), String> {
    let output = run_reader(&[path.as_os_str(), std::ffi::OsStr::new("--fm24-context")])?;
    let context: Fm24Context = serde_json::from_slice(&output.stdout)
        .map_err(|e| format!("Invalid manager context: {e}"))?;
    Ok(resolve_fm24_club(data, context))
}
fn resolve_fm24_club(data: &[u8], context: Fm24Context) -> (Option<ManagedClub>, Vec<u32>) {
    if context.human_count != Some(1) {
        return (None, vec![]);
    }
    let (entries, selected) = crate::clubs::build_club_table(data);
    let candidates: Vec<_> = entries
        .iter()
        .enumerate()
        .filter_map(|(i, entry)| {
            context
                .clubs
                .iter()
                .find(|club| club.name == entry.short || club.name == entry.name)
                .map(|club| (i, entry, club))
        })
        .collect();
    if let [(i, entry, club)] = candidates.as_slice() {
        if let Some(teams) = &selected[*i] {
            return (
                Some(ManagedClub {
                    id: entry.club_id,
                    name: entry.short.clone(),
                    manager_name: Some(club.manager_name.clone()),
                }),
                teams.clone(),
            );
        }
    }
    (None, vec![])
}
