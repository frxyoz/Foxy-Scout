//! Bounded local worker pool for durable recruitment optimization jobs.
//!
//! A pool owns its journal exclusively for its whole lifetime: a sibling lock
//! file is held through `File::try_lock`, interrupted work is recovered exactly
//! once by the owner, and a fixed set of worker threads each use their own
//! SQLite connection. Jobs are solved outside the journal's write lock in
//! small bounded node batches, checkpointing periodically, on completion, at a
//! per-run deadline and on graceful shutdown. Only projected solver inputs are
//! persisted; save files and FM are never touched here.

use std::any::Any;
use std::fmt;
use std::fs::{File, OpenOptions, TryLockError};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::jobs::{Claim, JobStore, JobView, Status, Submission};
use crate::optimizer::Engine;

/// Additional nodes one engine slice may explore before the worker re-checks
/// cancellation, the deadline, shutdown and the checkpoint interval.
const NODE_BATCH: u64 = 32;

/// Target interval between durable periodic checkpoints during a long run.
const CHECKPOINT_INTERVAL: Duration = Duration::from_millis(250);

/// Bounded idle wait for workers with nothing to claim, so an external journal
/// change or a missed wake-up cannot leave the pool asleep forever without
/// busy polling.
const IDLE_WAIT: Duration = Duration::from_millis(100);

/// Maximum number of worker threads a pool will spawn on one machine.
const MAX_WORKERS: usize = 8;

#[derive(Debug)]
struct PoolState {
    stop: bool,
    generation: u64,
}

struct Shared {
    path: PathBuf,
    state: Mutex<PoolState>,
    wake: Condvar,
}

impl Shared {
    fn lock_state(&self) -> MutexGuard<'_, PoolState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn is_stopped(&self) -> bool {
        self.lock_state().stop
    }

    fn generation(&self) -> u64 {
        self.lock_state().generation
    }

    /// Bumps the wake generation under the mutex and wakes every idle worker.
    fn signal_wake(&self) {
        {
            let mut state = self.lock_state();
            state.generation = state.generation.wrapping_add(1);
        }
        self.wake.notify_all();
    }
}

fn sibling_lock_path(path: &Path) -> PathBuf {
    let mut sibling = path.as_os_str().to_os_string();
    sibling.push(".lock");
    PathBuf::from(sibling)
}

/// Fixed set of local solver workers sharing one exclusive SQLite journal.
pub struct LocalPool {
    shared: Arc<Shared>,
    api: Mutex<JobStore>,
    workers: Vec<JoinHandle<()>>,
    _lock_file: File,
}

impl fmt::Debug for LocalPool {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("LocalPool")
            .field("path", &self.shared.path)
            .field("workers", &self.workers.len())
            .finish()
    }
}

impl LocalPool {
    /// Starts a pool owning `path`'s journal with `workers` solver threads.
    ///
    /// Rejects zero workers and more than `available_parallelism` capped at 8.
    /// A sibling lock file is locked exclusively before recovery runs; a second
    /// owner is refused without touching the first owner's jobs. Interrupted
    /// jobs are recovered exactly once, before any worker starts.
    pub fn start(path: &Path, workers: usize) -> Result<Self, String> {
        let max_workers = thread::available_parallelism()
            .map(|parallelism| parallelism.get())
            .unwrap_or(1)
            .clamp(1, MAX_WORKERS);
        if workers == 0 {
            return Err("local pool requires at least one worker".to_string());
        }
        if workers > max_workers {
            return Err(format!(
                "local pool supports at most {max_workers} workers on this machine, requested {workers}"
            ));
        }

        let lock_path = sibling_lock_path(path);
        let lock_file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .open(&lock_path)
            .map_err(|error| {
                format!(
                    "cannot open the local pool lock {}: {error}",
                    lock_path.display()
                )
            })?;
        match lock_file.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => {
                return Err(format!(
                    "local pool lock {} is already held by another owner",
                    lock_path.display()
                ));
            }
            Err(TryLockError::Error(error)) => {
                return Err(format!(
                    "cannot exclusively lock {}: {error}",
                    lock_path.display()
                ));
            }
        }

        // Only the lock owner may requeue work left running by a previous
        // owner, and it does so exactly once before any worker exists.
        let mut api_store = JobStore::open(path)?;
        api_store.recover_interrupted()?;

        // Open every worker connection before spawning threads, so a startup
        // error cannot leave an orphan worker behind.
        let mut worker_stores = Vec::with_capacity(workers);
        for _ in 0..workers {
            worker_stores.push(JobStore::open(path)?);
        }

        let shared = Arc::new(Shared {
            path: path.to_path_buf(),
            state: Mutex::new(PoolState {
                stop: false,
                generation: 0,
            }),
            wake: Condvar::new(),
        });

        let mut handles: Vec<JoinHandle<()>> = Vec::with_capacity(workers);
        for (index, store) in worker_stores.into_iter().enumerate() {
            let worker_shared = Arc::clone(&shared);
            let spawned = thread::Builder::new()
                .name(format!("foxy-scout-local-{index}"))
                .spawn(move || worker_loop(worker_shared, store));
            match spawned {
                Ok(handle) => handles.push(handle),
                Err(error) => {
                    // Stop and join workers that already started before
                    // returning; dropping this function then releases the lock.
                    shared.lock_state().stop = true;
                    shared.wake.notify_all();
                    for handle in handles {
                        let _ = handle.join();
                    }
                    return Err(format!("cannot spawn local worker thread: {error}"));
                }
            }
        }

        Ok(Self {
            shared,
            api: Mutex::new(api_store),
            workers: handles,
            _lock_file: lock_file,
        })
    }

    fn api(&self) -> MutexGuard<'_, JobStore> {
        self.api
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub fn submit(&self, submission: &Submission) -> Result<JobView, String> {
        let view = self.api().submit(submission)?;
        self.shared.signal_wake();
        Ok(view)
    }

    pub fn get(&self, id: i64) -> Result<JobView, String> {
        self.api().get(id)
    }

    pub fn submission(&self, id: i64) -> Result<Submission, String> {
        self.api().submission(id)
    }

    pub fn list(&self) -> Result<Vec<JobView>, String> {
        self.api().list()
    }

    pub fn pause(&self, id: i64) -> Result<JobView, String> {
        self.api().pause(id)
    }

    pub fn cancel(&self, id: i64) -> Result<JobView, String> {
        self.api().cancel(id)
    }

    pub fn resume(&self, id: i64) -> Result<JobView, String> {
        let view = self.api().resume(id)?;
        self.shared.signal_wake();
        Ok(view)
    }
}

impl Drop for LocalPool {
    fn drop(&mut self) {
        self.shared.lock_state().stop = true;
        self.shared.wake.notify_all();
        for handle in self.workers.drain(..) {
            let _ = handle.join();
        }
        // `_lock_file` is dropped after this method returns, releasing the lock
        // only once every worker has saved its last progress and exited.
    }
}

fn worker_loop(shared: Arc<Shared>, mut store: JobStore) {
    loop {
        if shared.is_stopped() {
            break;
        }
        // Capture the wake generation before the claim attempt: a submit or
        // resume that lands between the attempt and the wait bumps it, so the
        // wait predicate is already false and no wake-up is lost.
        let generation = shared.generation();
        match store.claim_next() {
            Ok(Some(claim)) => {
                run_claim(&shared, &mut store, claim);
                continue;
            }
            Ok(None) => {}
            Err(error) => {
                eprintln!("foxy-scout local pool: cannot claim a job: {error}");
            }
        }

        let state = shared.lock_state();
        if state.stop {
            break;
        }
        match shared.wake.wait_timeout_while(state, IDLE_WAIT, |state| {
            !state.stop && state.generation == generation
        }) {
            Ok((state, _)) => {
                if state.stop {
                    break;
                }
            }
            Err(poisoned) => {
                if poisoned.into_inner().0.stop {
                    break;
                }
            }
        }
    }
}

fn run_claim(shared: &Arc<Shared>, store: &mut JobStore, claim: Claim) {
    let id = claim.view.id;
    let mut sequence = claim.view.sequence;
    // A panic in one job must not silently leave the claim running forever or
    // kill the worker thread: it is converted into a terminal failure.
    let outcome = catch_unwind(AssertUnwindSafe(|| {
        execute_claim(shared, store, &claim, &mut sequence)
    }));
    match outcome {
        Ok(Ok(())) => {}
        Ok(Err(error)) => fail_claim(store, id, sequence, &error),
        Err(payload) => {
            let detail = panic_message(payload.as_ref());
            fail_claim(
                store,
                id,
                sequence,
                &format!("local worker panicked while solving job {id}: {detail}"),
            );
        }
    }
}

fn panic_message(payload: &(dyn Any + Send)) -> String {
    if let Some(message) = payload.downcast_ref::<&str>() {
        (*message).to_string()
    } else if let Some(message) = payload.downcast_ref::<String>() {
        message.clone()
    } else {
        "unknown panic payload".to_string()
    }
}

fn fail_claim(store: &mut JobStore, id: i64, sequence: u64, message: &str) {
    if let Err(error) = store.fail(id, sequence, message) {
        // A fenced claim (paused, cancelled, recovered) rejects the failure
        // update; only report an error when the claim still looks active.
        if let Ok(view) = store.get(id) {
            if view.status == Status::Running && view.sequence == sequence {
                eprintln!("foxy-scout local pool: cannot mark job {id} failed: {error}");
            }
        }
    }
}

fn claim_still_running(store: &mut JobStore, id: i64, sequence: u64) -> Result<bool, String> {
    let view = store.get(id)?;
    Ok(view.status == Status::Running && view.sequence == sequence)
}

fn elapsed_ms(run_start: Instant) -> u64 {
    u64::try_from(run_start.elapsed().as_millis()).unwrap_or(u64::MAX)
}

fn pause_at_deadline(
    store: &mut JobStore,
    id: i64,
    sequence: &mut u64,
    engine: &Engine,
    run_start: Instant,
) -> Result<(), String> {
    let elapsed = elapsed_ms(run_start);
    match store.save_and_pause(id, *sequence, engine, elapsed) {
        Ok(view) => {
            *sequence = view.sequence;
            Ok(())
        }
        Err(error) => {
            if !claim_still_running(store, id, *sequence)? {
                return Ok(());
            }
            Err(format!("cannot pause job {id} at its time limit: {error}"))
        }
    }
}

fn commit_completion(
    store: &mut JobStore,
    id: i64,
    sequence: &mut u64,
    engine: &Engine,
    elapsed: u64,
) -> Result<(), String> {
    match store.save(id, *sequence, engine, elapsed) {
        Ok(view) => {
            *sequence = view.sequence;
            Ok(())
        }
        Err(error) => {
            if !claim_still_running(store, id, *sequence)? {
                return Ok(());
            }
            Err(format!("cannot commit completed job {id}: {error}"))
        }
    }
}

fn execute_claim(
    shared: &Arc<Shared>,
    store: &mut JobStore,
    claim: &Claim,
    sequence: &mut u64,
) -> Result<(), String> {
    let id = claim.view.id;
    let mut engine = Engine::restore(&claim.submission.prepared.problem, &claim.checkpoint)
        .map_err(|error| format!("cannot restore checkpoint for job {id}: {error}"))?;
    let run_start = Instant::now();
    let limit = claim.submission.time_limit_ms;
    let mut last_save = Instant::now();

    loop {
        if shared.is_stopped() {
            // Graceful shutdown: persist the latest progress but leave the job
            // running so the next owner's single recovery pass requeues it.
            let elapsed = elapsed_ms(run_start);
            match store.save(id, *sequence, &engine, elapsed) {
                Ok(view) => *sequence = view.sequence,
                Err(error) => {
                    if !claim_still_running(store, id, *sequence)? {
                        return Ok(());
                    }
                    return Err(format!("cannot checkpoint job {id} on shutdown: {error}"));
                }
            }
            return Ok(());
        }

        if let Some(limit) = limit {
            if run_start.elapsed() >= Duration::from_millis(limit) {
                return pause_at_deadline(store, id, sequence, &engine, run_start);
            }
        }

        let progress = engine
            .advance(NODE_BATCH)
            .map_err(|error| format!("search failed for job {id}: {error}"))?;
        let elapsed = elapsed_ms(run_start);

        // Completion always wins, even if the deadline or shutdown arrived
        // while the last batch was running.
        if progress.complete {
            return commit_completion(store, id, sequence, &engine, elapsed);
        }

        // Cheap read-only fence check between checkpoints: a pause, cancel,
        // recovery or foreign claim increments the sequence or leaves running.
        let current = store
            .get(id)
            .map_err(|error| format!("cannot inspect job {id}: {error}"))?;
        if current.status != Status::Running || current.sequence != *sequence {
            return Ok(());
        }

        if let Some(limit) = limit {
            if run_start.elapsed() >= Duration::from_millis(limit) {
                return pause_at_deadline(store, id, sequence, &engine, run_start);
            }
        }

        if shared.is_stopped() || last_save.elapsed() >= CHECKPOINT_INTERVAL {
            match store.save(id, *sequence, &engine, elapsed) {
                Ok(view) => {
                    *sequence = view.sequence;
                    last_save = Instant::now();
                }
                Err(error) => {
                    if !claim_still_running(store, id, *sequence)? {
                        return Ok(());
                    }
                    return Err(format!("cannot checkpoint job {id}: {error}"));
                }
            }
        }

        if shared.is_stopped() {
            return Ok(());
        }
    }
}
