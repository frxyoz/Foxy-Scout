use crate::local_pool::LocalPool;
use crate::planner::{PlanDetails, PlanInput};
use crate::storage::{self, Snapshot};
use std::{
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex, MutexGuard,
    },
};
use tauri::Manager;

fn expand_path(value: &str) -> PathBuf {
    if let Some(rest) = value
        .strip_prefix("~/")
        .or_else(|| value.strip_prefix("~\\"))
    {
        return dirs::home_dir().unwrap_or_default().join(rest);
    }
    PathBuf::from(value)
}

#[derive(Default)]
struct LoadGuard(Arc<AtomicBool>);

enum PlannerBackend {
    Ready(Arc<LocalPool>),
    Failed(String),
}

/// Process-wide planner state. A startup failure is kept as data so the
/// browsing and save-loading commands keep working.
struct PlannerState {
    backend: Mutex<Option<PlannerBackend>>,
}

impl PlannerState {
    fn new(started: Result<Arc<LocalPool>, String>) -> Self {
        let backend = match started {
            Ok(pool) => PlannerBackend::Ready(pool),
            Err(error) => PlannerBackend::Failed(error),
        };
        Self {
            backend: Mutex::new(Some(backend)),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Option<PlannerBackend>> {
        self.backend
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn pool(&self) -> Result<Arc<LocalPool>, String> {
        match self.lock().as_ref() {
            Some(PlannerBackend::Ready(pool)) => Ok(Arc::clone(pool)),
            Some(PlannerBackend::Failed(error)) => {
                Err(format!("Planner is unavailable: {error}"))
            }
            None => Err("Planner is shutting down.".to_string()),
        }
    }

    fn shutdown(&self) {
        // Drop the pool outside the state lock so workers can finish saving
        // and release the journal lock before the app exits.
        let backend = self.lock().take();
        drop(backend);
    }
}

fn start_planner(path: &Path) -> Result<Arc<LocalPool>, String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|error| {
            format!(
                "Cannot create planner data folder {}: {error}",
                parent.display()
            )
        })?;
    }
    let workers = std::thread::available_parallelism()
        .map(|parallelism| parallelism.get())
        .unwrap_or(1)
        .clamp(1, 2);
    // LocalPool::start performs the single startup recovery pass while holding
    // the exclusive sibling lock.
    LocalPool::start(path, workers).map(Arc::new)
}

async fn run_planner_blocking<T>(
    task: impl FnOnce() -> Result<T, String> + Send + 'static,
) -> Result<T, String>
where
    T: Send + 'static,
{
    tauri::async_runtime::spawn_blocking(task)
        .await
        .map_err(|error| format!("Planner task failed: {error}"))?
}

struct Loading(Arc<AtomicBool>);
impl Drop for Loading {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

#[tauri::command]
async fn load_save(
    path: String,
    force: bool,
    state: tauri::State<'_, LoadGuard>,
) -> Result<Snapshot, String> {
    // Serialize loads to bound peak memory when a user repeatedly clicks Load.
    state
        .0
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .map_err(|_| "A save is already loading. Please wait.".to_string())?;
    let guard = Loading(state.0.clone());
    // The worker owns all parser buffers; errors cannot leave partial records in the UI.
    let path = expand_path(&path);
    tauri::async_runtime::spawn_blocking(move || {
        let _guard = guard;
        storage::load_save(&path, force)
    })
    .await
    .map_err(|e| format!("Save reader failed: {e}"))?
}

#[tauri::command]
async fn quick_load(
    paths: Vec<String>,
    state: tauri::State<'_, LoadGuard>,
) -> Result<crate::quick_load::QuickLoadResult, String> {
    state
        .0
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .map_err(|_| "A save is already loading. Please wait.".to_string())?;
    let guard = Loading(state.0.clone());
    let paths = paths
        .into_iter()
        .map(|path| expand_path(&path).to_string_lossy().into_owned())
        .collect();
    tauri::async_runtime::spawn_blocking(move || {
        let _guard = guard;
        crate::quick_load::quick_load(paths)
    })
    .await
    .map_err(|e| format!("Save reader failed: {e}"))?
}

#[tauri::command]
fn planner_roles() -> Vec<crate::scouting::ScoreSpec> {
    crate::scouting::high_press_433()
}

#[tauri::command]
async fn planner_submit(
    input: PlanInput,
    state: tauri::State<'_, PlannerState>,
) -> Result<crate::jobs::JobView, String> {
    let pool = state.pool()?;
    let path = expand_path(&input.path).to_string_lossy().into_owned();
    let input = PlanInput { path, ..input };
    run_planner_blocking(move || crate::planner::submit(&pool, input)).await
}

#[tauri::command]
fn cluster_configured() -> bool {
    crate::desktop_compute::configured()
}

#[tauri::command]
async fn ranked_search(
    input: crate::desktop_compute::RankedInput,
) -> Result<crate::desktop_compute::RankedOutput, String> {
    let path = expand_path(&input.path).to_string_lossy().into_owned();
    let input = crate::desktop_compute::RankedInput { path, ..input };
    run_planner_blocking(move || crate::desktop_compute::ranked(input)).await
}

#[tauri::command]
async fn cluster_submit(input: PlanInput) -> Result<crate::scheduler::JobSummary, String> {
    let path = expand_path(&input.path).to_string_lossy().into_owned();
    let input = PlanInput { path, ..input };
    run_planner_blocking(move || crate::desktop_compute::submit_cluster(input)).await
}

#[tauri::command]
async fn cluster_status(id: String) -> Result<crate::scheduler::JobSummary, String> {
    run_planner_blocking(move || crate::desktop_compute::cluster_status(&id)).await
}

#[tauri::command]
async fn cluster_cancel(id: String) -> Result<(), String> {
    run_planner_blocking(move || crate::desktop_compute::cluster_cancel(&id)).await
}

#[tauri::command]
async fn cluster_metrics() -> Result<crate::scheduler::ClusterMetrics, String> {
    run_planner_blocking(crate::desktop_compute::cluster_metrics).await
}

#[tauri::command]
async fn planner_list(
    state: tauri::State<'_, PlannerState>,
) -> Result<Vec<crate::jobs::JobView>, String> {
    let pool = state.pool()?;
    run_planner_blocking(move || pool.list()).await
}

#[tauri::command]
async fn planner_get(
    id: i64,
    state: tauri::State<'_, PlannerState>,
) -> Result<crate::jobs::JobView, String> {
    let pool = state.pool()?;
    run_planner_blocking(move || pool.get(id)).await
}

#[tauri::command]
async fn planner_details(
    id: i64,
    state: tauri::State<'_, PlannerState>,
) -> Result<PlanDetails, String> {
    let pool = state.pool()?;
    run_planner_blocking(move || crate::planner::details(&pool, id)).await
}

#[tauri::command]
async fn planner_control(
    id: i64,
    action: String,
    state: tauri::State<'_, PlannerState>,
) -> Result<crate::jobs::JobView, String> {
    enum Control {
        Pause,
        Resume,
        Cancel,
    }
    let control = match action.as_str() {
        "pause" => Control::Pause,
        "resume" => Control::Resume,
        "cancel" => Control::Cancel,
        other => {
            return Err(format!(
                "Unsupported planner action '{other}'. Use pause, resume or cancel."
            ));
        }
    };
    let pool = state.pool()?;
    run_planner_blocking(move || match control {
        Control::Pause => pool.pause(id),
        Control::Resume => pool.resume(id),
        Control::Cancel => pool.cancel(id),
    })
    .await
}

#[tauri::command]
async fn choose_save() -> Option<String> {
    rfd::AsyncFileDialog::new()
        .add_filter("Football Manager save", &["fm"])
        .pick_file()
        .await
        .map(|f| f.path().to_string_lossy().into_owned())
}
#[tauri::command]
fn list_saves(directory: String) -> Result<Vec<String>, String> {
    let directory = expand_path(&directory);
    let path = directory.as_path();
    if !path.is_dir() {
        return Err("Save folder was not found.".into());
    }
    Ok(storage::list_saves(path)
        .into_iter()
        .map(|p| p.to_string_lossy().into_owned())
        .collect())
}
#[tauri::command]
fn recent_saves() -> Vec<String> {
    let mut saves = Vec::new();
    for dir in storage::default_save_folders() {
        saves.extend(storage::list_saves(&dir));
    }
    saves.sort_by_key(|p| std::cmp::Reverse(p.metadata().and_then(|m| m.modified()).ok()));
    saves.dedup();
    saves
        .into_iter()
        .map(|p| p.to_string_lossy().into_owned())
        .collect()
}
#[tauri::command]
async fn export_csv(contents: String, suggested_name: String) -> Result<Option<String>, String> {
    let Some(file) = rfd::AsyncFileDialog::new()
        .set_file_name(&suggested_name)
        .add_filter("CSV", &["csv"])
        .save_file()
        .await
    else {
        return Ok(None);
    };
    let path = file.path().to_path_buf();
    // Never allow an export to overwrite an FM save, even if typed into the dialog.
    if !path
        .extension()
        .is_some_and(|s| s.eq_ignore_ascii_case("csv"))
    {
        return Err("Export must use a .csv filename.".into());
    }
    storage::atomic_write(&path, contents.as_bytes())?;
    Ok(Some(path.to_string_lossy().into_owned()))
}
#[tauri::command]
fn role_report(player: serde_json::Value) -> serde_json::Value {
    let attrs: serde_json::Map<String, serde_json::Value> = crate::parser::ATTRS
        .iter()
        .map(|k| ((*k).to_owned(), player[*k].clone()))
        .collect();
    let positions: serde_json::Map<String, serde_json::Value> = crate::parser::POSITIONS
        .iter()
        .map(|k| ((*k).to_owned(), player[format!("Pos_{k}")].clone()))
        .collect();
    crate::ratings::player_role_report(
        &serde_json::Value::Object(attrs),
        &serde_json::Value::Object(positions),
        player["CA"].as_i64().unwrap_or(0),
        player["PA"].as_i64().unwrap_or(0),
        player["Age"].as_i64().unwrap_or(0),
    )
}
#[tauri::command]
fn load_preferences() -> Option<serde_json::Value> {
    let legacy_root = std::env::var_os("FSS_CACHE_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| dirs::cache_dir().unwrap_or_default().join("FoxyScout"));
    let bytes = std::fs::read(legacy_root.join("preferences.json")).ok()?;
    let prefs: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    if !matches!(prefs["currency"].as_str(), Some("EUR" | "USD"))
        || !prefs["usd_per_eur"]
            .as_f64()
            .is_some_and(|r| r.is_finite() && r > 0.0)
    {
        return None;
    }
    Some(prefs)
}
#[tauri::command]
fn quit_app(app: tauri::AppHandle) {
    app.exit(0);
}

pub fn run() {
    let app = tauri::Builder::default()
        .manage(LoadGuard::default())
        .setup(|app| {
            let started = match app.path().app_local_data_dir() {
                Ok(directory) => {
                    start_planner(&directory.join("planner").join("jobs.sqlite3"))
                }
                Err(error) => Err(format!(
                    "Cannot resolve the planner data folder: {error}"
                )),
            };
            app.manage(PlannerState::new(started));
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            load_save,
            quick_load,
            choose_save,
            recent_saves,
            list_saves,
            export_csv,
            load_preferences,
            role_report,
            quit_app,
            planner_roles,
            planner_submit,
            planner_list,
            planner_get,
            planner_details,
            planner_control,
            cluster_configured,
            ranked_search,
            cluster_submit,
            cluster_status,
            cluster_cancel,
            cluster_metrics
        ])
        .build(tauri::generate_context!())
        .expect("Foxy Scout desktop failed to start");
    app.run(|app_handle, event| {
        if matches!(event, tauri::RunEvent::Exit) {
            if let Some(state) = app_handle.try_state::<PlannerState>() {
                state.shutdown();
            }
        }
    });
}
