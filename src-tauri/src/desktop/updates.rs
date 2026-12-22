use serde::Serialize;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex,
};
use tauri::Emitter;
use tauri_plugin_updater::{Error as UpdaterError, Update, UpdaterExt};

pub(super) const UNSUPPORTED_MESSAGE: &str =
    "In-app updates are only available in the AppImage build on Linux.";

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct UpdateInfo {
    pub version: String,
    pub supported: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct UpdateNotice {
    pub version: String,
}

#[derive(Debug, Clone, Serialize)]
struct UpdateProgress {
    downloaded: u64,
    total: Option<u64>,
}

#[derive(Default)]
pub struct UpdateState {
    busy: Arc<AtomicBool>,
    checked: Mutex<Option<Update>>,
}

pub(super) struct BusyGuard(Arc<AtomicBool>);

impl Drop for BusyGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

impl UpdateState {
    pub(super) fn begin(&self) -> Result<BusyGuard, String> {
        self.busy
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .map(|_| BusyGuard(self.busy.clone()))
            .map_err(|_| "An update request is already in progress. Please wait.".to_string())
    }

    pub(super) fn clear(&self) -> Result<(), String> {
        let mut checked = self
            .checked
            .lock()
            .map_err(|_| "Update state is unavailable. Restart Foxy Scout and try again.".to_string())?;
        *checked = None;
        Ok(())
    }

    fn store(&self, update: Update) -> Result<(), String> {
        let mut checked = self
            .checked
            .lock()
            .map_err(|_| "Update state is unavailable. Restart Foxy Scout and try again.".to_string())?;
        *checked = Some(update);
        Ok(())
    }

    fn take(&self, version: &str) -> Result<Update, String> {
        take_checked(&self.checked, version, |update| update.version.as_str())
    }
}

fn supported_on(os: &str, appimage: bool) -> bool {
    match os {
        "macos" | "windows" => true,
        "linux" => appimage,
        _ => false,
    }
}

fn appimage_present() -> bool {
    std::env::var_os("APPIMAGE").is_some_and(|path| !path.is_empty())
}

pub(super) fn runtime_supported() -> bool {
    supported_on(std::env::consts::OS, appimage_present())
}

fn update_info_for(os: &str, appimage: bool) -> UpdateInfo {
    UpdateInfo {
        version: env!("CARGO_PKG_VERSION").to_owned(),
        supported: supported_on(os, appimage),
    }
}

pub(super) fn update_info() -> UpdateInfo {
    update_info_for(std::env::consts::OS, appimage_present())
}

fn take_checked<T>(
    slot: &Mutex<Option<T>>,
    requested: &str,
    version_of: impl Fn(&T) -> &str,
) -> Result<T, String> {
    let mut slot = slot
        .lock()
        .map_err(|_| "Update state is unavailable. Restart Foxy Scout and try again.".to_string())?;
    let Some(checked) = slot.as_ref() else {
        return Err("No checked update is available. Check for updates again.".into());
    };
    if version_of(checked) != requested {
        return Err("The checked update is for a different version. Check for updates again.".into());
    }
    slot.take()
        .ok_or_else(|| "No checked update is available. Check for updates again.".into())
}

pub(super) async fn check(
    app: &tauri::AppHandle,
    state: &UpdateState,
) -> Result<Option<UpdateNotice>, String> {
    let updater = app
        .updater()
        .map_err(|error| format!("Could not prepare the updater: {error}"))?;
    match updater.check().await {
        Ok(Some(update)) => {
            let version = update.version.clone();
            state.store(update)?;
            Ok(Some(UpdateNotice { version }))
        }
        Ok(None) => Ok(None),
        // GitHub returns an error before the first signed release publishes latest.json.
        Err(UpdaterError::ReleaseNotFound) => Ok(None),
        Err(error) => Err(format!(
            "Could not check for updates. Check your connection and try again. ({error})"
        )),
    }
}

pub(super) async fn install(
    app: &tauri::AppHandle,
    state: &UpdateState,
    version: &str,
) -> Result<(), String> {
    let update = state.take(version)?;
    let progress_app = app.clone();
    let mut downloaded = 0u64;
    let result = update
        .download_and_install(
            move |chunk, content_length| {
                downloaded = downloaded.saturating_add(chunk as u64);
                let _ = progress_app.emit(
                    "update-progress",
                    UpdateProgress {
                        downloaded,
                        total: content_length,
                    },
                );
            },
            || {},
        )
        .await;
    match result {
        Ok(()) => {
            #[cfg(target_os = "windows")]
            {
                // The Windows installer relaunches the app after installing.
                let _ = app;
                Ok(())
            }
            #[cfg(not(target_os = "windows"))]
            {
                app.restart()
            }
        }
        Err(error) => Err(format!(
            "Could not install the update. The update was not applied. ({error})"
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    #[derive(Debug)]
    struct Checked {
        version: String,
    }

    #[test]
    fn update_info_reports_supported_platforms() {
        assert!(update_info_for("macos", false).supported);
        assert!(update_info_for("windows", false).supported);
        assert!(!update_info_for("linux", false).supported);
        let linux = update_info_for("linux", true);
        assert!(linux.supported);
        assert_eq!(linux.version, env!("CARGO_PKG_VERSION"));
    }

    #[test]
    fn install_rejects_missing_or_mismatched_checked_version() {
        let slot: Mutex<Option<Checked>> = Mutex::new(None);
        let missing = take_checked(&slot, "2.4.0", |checked| checked.version.as_str());
        assert!(missing.is_err());

        *slot.lock().unwrap() = Some(Checked {
            version: "2.4.0".into(),
        });
        let mismatched = take_checked(&slot, "2.4.1", |checked| checked.version.as_str());
        assert!(mismatched.is_err());
        assert_eq!(slot.lock().unwrap().as_ref().unwrap().version, "2.4.0");

        let taken = take_checked(&slot, "2.4.0", |checked| checked.version.as_str()).unwrap();
        assert_eq!(taken.version, "2.4.0");
        assert!(slot.lock().unwrap().is_none());
    }

    #[test]
    fn busy_guard_released_after_errors() {
        let state = UpdateState::default();
        let active = state.begin().unwrap();
        assert!(state.begin().is_err());
        drop(active);

        let error = (|| -> Result<(), String> {
            let _guard = state.begin()?;
            Err("simulated update failure".into())
        })();
        assert_eq!(error.unwrap_err(), "simulated update failure");
        assert!(state.begin().is_ok());

        let mismatch = (|| -> Result<(), String> {
            let _guard = state.begin()?;
            state.take("9.9.9").map(|_| ())
        })();
        assert!(mismatch.is_err());
        assert!(state.begin().is_ok());
    }
}
