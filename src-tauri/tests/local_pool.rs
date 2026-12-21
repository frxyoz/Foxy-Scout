use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use foxy_scout::jobs::{JobStore, JobView, Status, Submission};
use foxy_scout::local_pool::LocalPool;
use foxy_scout::optimizer::{solve, Candidate, Engine, Problem};
use foxy_scout::recruitment::{Prepared, Request, Retained};
use foxy_scout::scouting::high_press_433;
use tempfile::TempDir;

fn cand(
    id: u64,
    fee_cents: Option<u64>,
    weekly_cents: Option<u64>,
    club_trained: Option<bool>,
    association_trained: Option<bool>,
    scores: Vec<Option<i32>>,
) -> Candidate {
    Candidate {
        id,
        fee_cents,
        weekly_cents,
        club_trained,
        association_trained,
        scores,
    }
}

/// Four slots with quotas, a negative column and tied score columns; small
/// enough to finish almost instantly.
fn mixed_problem() -> Problem {
    Problem {
        slots: 4,
        candidates: vec![
            cand(11, Some(40), Some(4), Some(true), Some(true), vec![Some(30), Some(10), None, Some(5)]),
            cand(12, Some(35), Some(3), Some(true), Some(false), vec![Some(20), Some(25), None, Some(-5)]),
            cand(13, Some(60), Some(6), Some(false), Some(true), vec![None, Some(15), Some(40), Some(10)]),
            cand(14, Some(20), Some(2), Some(false), Some(false), vec![Some(10), None, Some(35), Some(20)]),
            cand(15, Some(15), Some(1), Some(false), Some(false), vec![None, None, Some(45), Some(-10)]),
            cand(16, Some(25), Some(3), Some(true), Some(false), vec![Some(30), Some(30), Some(30), Some(30)]),
            cand(17, Some(50), Some(5), Some(false), Some(false), vec![Some(5), Some(5), Some(5), Some(5)]),
        ],
        fee_cap: 110,
        weekly_cap: 12,
        min_club: 1,
        min_association: 1,
    }
}

/// Large, densely eligible search for long runs. Every candidate reaches every
/// slot. Candidate 100 scores 100 everywhere, candidates 101..106 score 81 in
/// one distinct slot and 80 elsewhere (which also breaks slot symmetry), and the
/// rest score 80 everywhere. Because the per-slot bound ignores that candidate
/// 100 cannot fill every slot, it stays well above the achievable incumbent
/// (100 + 5 * 81 = 505), so the tree stays wide open and one uninterrupted run
/// takes long enough to observe pauses, cancellations, checkpoints and shutdown.
fn big_problem() -> Problem {
    let slots = 6usize;
    let candidates = (0..18u64)
        .map(|i| {
            let scores = (0..slots)
                .map(|slot| {
                    let score = if i == 0 {
                        100
                    } else if i >= 1 && i <= slots as u64 && i as usize - 1 == slot {
                        81
                    } else {
                        80
                    };
                    Some(score)
                })
                .collect::<Vec<_>>();
            cand(
                100 + i,
                Some(1),
                Some(1),
                Some(i % 2 == 0),
                Some(i % 3 == 0),
                scores,
            )
        })
        .collect();
    Problem {
        slots,
        candidates,
        fee_cap: 100,
        weekly_cap: 100,
        min_club: 0,
        min_association: 0,
    }
}

fn submission(request_id: &str, problem: Problem, priority: i32) -> Submission {
    let roles = high_press_433()
        .into_iter()
        .take(problem.slots)
        .collect::<Vec<_>>();
    let request = Request {
        career: "career-fixture".to_string(),
        revision: "rev-1".to_string(),
        rule: "england-hg".to_string(),
        roles,
        fee_cap: problem.fee_cap,
        weekly_cap: problem.weekly_cap,
        min_club: problem.min_club,
        min_association: problem.min_association,
        retained: Retained {
            ids: Vec::new(),
            weekly_cents: Some(0),
            club_count: Some(0),
            association_count: Some(0),
        },
        excluded: Vec::new(),
        evidence: Vec::new(),
    };
    Submission {
        request_id: request_id.to_string(),
        request,
        prepared: Prepared {
            problem,
            excluded_counts: BTreeMap::new(),
            training: BTreeMap::new(),
            manual_ids: Vec::new(),
        },
        priority,
        currency: "GBP".to_string(),
        usd_per_unit_micros: 1_250_000,
        time_limit_ms: Some(60_000),
    }
}

fn database(dir: &TempDir) -> std::path::PathBuf {
    dir.path().join("jobs.sqlite")
}

/// Polls through a real `get` call until `predicate` holds, with a bounded
/// wall-clock wait so a stuck worker fails the test instead of hanging it.
fn wait_for<F>(pool: &LocalPool, id: i64, timeout: Duration, mut predicate: F) -> JobView
where
    F: FnMut(&JobView) -> bool,
{
    let deadline = Instant::now() + timeout;
    loop {
        let view = pool.get(id).expect("read job while waiting");
        if predicate(&view) {
            return view;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for job {id}: status {:?}, sequence {}, nodes {}, elapsed {} ms, error {:?}",
            view.status,
            view.sequence,
            view.progress.nodes,
            view.elapsed_ms,
            view.error
        );
        std::thread::sleep(Duration::from_millis(2));
    }
}

#[test]
fn start_rejects_zero_and_excessive_worker_counts() {
    let dir = tempfile::tempdir().unwrap();
    let path = database(&dir);
    let max_workers = std::thread::available_parallelism()
        .map(|parallelism| parallelism.get())
        .unwrap_or(1)
        .clamp(1, 8);

    let zero = LocalPool::start(&path, 0).unwrap_err();
    assert!(zero.contains("worker"), "unexpected error: {zero}");
    let excessive = LocalPool::start(&path, max_workers + 1).unwrap_err();
    assert!(
        excessive.contains("worker"),
        "unexpected error: {excessive}"
    );

    // Rejected starts must not leave a lock or orphan worker behind.
    let pool = LocalPool::start(&path, 1).expect("valid start after rejections");
    let view = pool
        .submit(&submission("after-reject", mixed_problem(), 0))
        .unwrap();
    let done = wait_for(&pool, view.id, Duration::from_secs(10), |view| {
        view.status.is_terminal()
    });
    assert_eq!(done.status, Status::Optimal);
}

#[test]
fn automatically_claims_and_completes_exact_result() {
    let dir = tempfile::tempdir().unwrap();
    let problem = mixed_problem();
    let reference = solve(&problem).expect("reference solve");

    let pool = LocalPool::start(&database(&dir), 1).expect("start pool");
    let submitted = pool
        .submit(&submission("auto", problem.clone(), 0))
        .expect("submit");
    assert_eq!(submitted.status, Status::Queued);
    assert_eq!(submitted.request_id, "auto");

    let done = wait_for(&pool, submitted.id, Duration::from_secs(10), |view| {
        view.status.is_terminal()
    });
    assert_eq!(done.status, Status::Optimal);
    assert!(done.progress.complete);
    assert_eq!(done.progress.best, reference.best);
    assert_eq!(done.progress.nodes, reference.nodes);
    assert_eq!(done.progress.pruned, reference.pruned);
    assert!(done.error.is_none());
    assert_eq!(pool.get(submitted.id).unwrap(), done);
    assert_eq!(pool.list().unwrap(), vec![done.clone()]);

    // Re-submitting the identical payload is idempotent and reports the
    // current journal snapshot.
    let again = pool
        .submit(&submission("auto", problem.clone(), 0))
        .expect("idempotent submit");
    assert_eq!(again, done);
    assert!(pool.get(done.id + 1).is_err());
}

#[test]
fn deadline_auto_pauses_with_nodes_and_resume_grants_fresh_allowance() {
    let dir = tempfile::tempdir().unwrap();
    let problem = big_problem();
    let mut timed = submission("deadline", problem.clone(), 0);
    timed.time_limit_ms = Some(40);

    let pool = LocalPool::start(&database(&dir), 1).expect("start pool");
    let submitted = pool.submit(&timed).expect("submit");

    let paused = wait_for(&pool, submitted.id, Duration::from_secs(10), |view| {
        view.status == Status::Paused
    });
    assert!(!paused.progress.complete);
    assert!(
        paused.progress.nodes > 0,
        "deadline pause must keep the nodes explored so far"
    );
    assert!(
        paused.elapsed_ms >= 40,
        "paused run should have used its allowance, got {} ms",
        paused.elapsed_ms
    );
    let first_nodes = paused.progress.nodes;
    let first_elapsed = paused.elapsed_ms;

    // A pause is durable: the queue is empty while the job is paused.
    assert_eq!(pool.get(submitted.id).unwrap(), paused);

    let resumed = pool.resume(submitted.id).expect("resume");
    assert_eq!(resumed.status, Status::Queued);
    assert_eq!(resumed.progress.nodes, first_nodes);

    // The resumed run gets a fresh allowance, so it must make progress before
    // hitting its own deadline again.
    let paused_again = wait_for(&pool, submitted.id, Duration::from_secs(10), |view| {
        view.status == Status::Paused && view.progress.nodes > first_nodes
    });
    assert!(paused_again.progress.nodes > first_nodes);
    assert!(paused_again.elapsed_ms > first_elapsed);

    let cancelled = pool.cancel(submitted.id).expect("cancel paused job");
    assert_eq!(cancelled.status, Status::Cancelled);
}

#[test]
fn cancel_during_work_is_terminal_and_pool_stays_usable() {
    let dir = tempfile::tempdir().unwrap();
    let pool = LocalPool::start(&database(&dir), 1).expect("start pool");
    let submitted = pool
        .submit(&submission("cancel-me", big_problem(), 0))
        .expect("submit");
    let running = wait_for(&pool, submitted.id, Duration::from_secs(10), |view| {
        view.status == Status::Running
    });

    let cancelled = pool.cancel(submitted.id).expect("cancel running job");
    assert_eq!(cancelled.status, Status::Cancelled);
    assert!(cancelled.sequence > running.sequence);

    // Give the worker time to observe the cancellation; it must not overwrite
    // the terminal cancellation or mark the job failed.
    std::thread::sleep(Duration::from_millis(80));
    let after = pool.get(submitted.id).unwrap();
    assert_eq!(after.status, Status::Cancelled);
    assert_eq!(after.sequence, cancelled.sequence);
    assert!(after.error.is_none());

    let submitted = pool
        .submit(&submission("after-cancel", mixed_problem(), 0))
        .expect("submit after cancel");
    let done = wait_for(&pool, submitted.id, Duration::from_secs(10), |view| {
        view.status.is_terminal()
    });
    assert_eq!(done.status, Status::Optimal);
}

#[test]
fn duplicate_owner_is_rejected_without_touching_running_jobs() {
    let dir = tempfile::tempdir().unwrap();
    let path = database(&dir);
    let pool = LocalPool::start(&path, 1).expect("first owner");
    let submitted = pool
        .submit(&submission("owned", big_problem(), 0))
        .expect("submit");
    let running = wait_for(&pool, submitted.id, Duration::from_secs(10), |view| {
        view.status == Status::Running
    });

    let rejected = LocalPool::start(&path, 1).expect_err("second owner must be refused");
    assert!(
        rejected.contains("already"),
        "unexpected lock error: {rejected}"
    );
    // The refused start must not have recovered the first owner's running job.
    let still = pool.get(submitted.id).unwrap();
    assert_eq!(still.status, Status::Running);
    assert!(still.sequence >= running.sequence);
    assert!(!still.progress.complete);

    pool.cancel(submitted.id).expect("cancel owned job");
    drop(pool);

    // Dropping the owner releases the lock for a new owner.
    let replacement = LocalPool::start(&path, 1).expect("lock released after drop");
    let view = replacement
        .submit(&submission("replacement", mixed_problem(), 0))
        .expect("submit with new owner");
    let done = wait_for(&replacement, view.id, Duration::from_secs(10), |view| {
        view.status.is_terminal()
    });
    assert_eq!(done.status, Status::Optimal);
}

#[test]
fn dropped_pool_saves_last_progress_and_restart_recovers_to_same_result() {
    let dir = tempfile::tempdir().unwrap();
    let path = database(&dir);
    let problem = big_problem();
    let reference = solve(&problem).expect("reference solve");

    let pool = LocalPool::start(&path, 1).expect("start pool");
    let submitted = pool
        .submit(&submission("restart", problem.clone(), 0))
        .expect("submit");
    let mid = wait_for(&pool, submitted.id, Duration::from_secs(20), |view| {
        view.status == Status::Running && view.progress.nodes > 0
    });
    assert!(!mid.progress.complete);

    // Stay below the periodic checkpoint interval so only graceful shutdown
    // can persist this last progress.
    std::thread::sleep(Duration::from_millis(30));
    drop(pool);

    // Once dropped, the sole owner is gone and the journal can be inspected.
    let mut store = JobStore::open(&path).expect("open journal after drop");
    let after_drop = store.get(submitted.id).expect("job survives shutdown");
    assert_eq!(after_drop.status, Status::Running);
    assert!(after_drop.progress.nodes >= mid.progress.nodes);
    assert!(
        after_drop.elapsed_ms > mid.elapsed_ms,
        "graceful shutdown should persist the latest elapsed time"
    );
    let saved_elapsed = after_drop.elapsed_ms;
    drop(store);

    // Restarting recovers the interrupted run from its saved checkpoint.
    let pool = LocalPool::start(&path, 1).expect("restart pool");
    let done = wait_for(&pool, submitted.id, Duration::from_secs(30), |view| {
        view.status.is_terminal()
    });
    assert_eq!(done.status, Status::Optimal);
    assert_eq!(done.progress.best, reference.best);
    assert_eq!(done.progress.nodes, reference.nodes);
    assert_eq!(done.progress.pruned, reference.pruned);
    assert!(done.elapsed_ms >= saved_elapsed);
}

#[test]
fn checkpoint_pause_is_fenced_and_never_downgrades_completion() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = JobStore::open(&database(&dir)).expect("open journal");
    let problem = mixed_problem();

    // A stale sequence is rejected without mutating the running job.
    let view = store
        .submit(&submission("pause-stale", problem.clone(), 0))
        .unwrap();
    let claim = store.claim_next().unwrap().unwrap();
    let mut engine = Engine::restore(&problem, &claim.checkpoint).unwrap();
    engine.advance(2).unwrap();
    let stale = store
        .save_and_pause(view.id, claim.view.sequence + 7, &engine, 5)
        .unwrap_err();
    assert!(stale.contains("stale"), "unexpected error: {stale}");
    let before = store.get(view.id).unwrap();
    assert_eq!(before.status, Status::Running);
    assert_eq!(before.progress.nodes, 0);

    // A completed engine is committed as optimal, never paused unfinished.
    let done_progress = engine.advance(u64::MAX).unwrap();
    assert!(done_progress.complete);
    let reject = store
        .save_and_pause(view.id, before.sequence, &engine, 6)
        .unwrap_err();
    assert!(reject.contains("complete"), "unexpected error: {reject}");
    assert_eq!(store.get(view.id).unwrap(), before);
    let finished = store.save(view.id, before.sequence, &engine, 6).unwrap();
    assert_eq!(finished.status, Status::Optimal);
    let reject_terminal = store
        .save_and_pause(view.id, finished.sequence, &engine, 7)
        .unwrap_err();
    assert!(
        reject_terminal.contains("optimal"),
        "unexpected error: {reject_terminal}"
    );

    // An unfinished expired run pauses with its checkpoint and elapsed time.
    let second = store
        .submit(&submission("pause-unfinished", problem.clone(), 0))
        .unwrap();
    let claim = store.claim_next().unwrap().unwrap();
    let mut engine = Engine::restore(&problem, &claim.checkpoint).unwrap();
    engine.advance(1).unwrap();
    let paused = store
        .save_and_pause(second.id, claim.view.sequence, &engine, 40)
        .unwrap();
    assert_eq!(paused.status, Status::Paused);
    assert_eq!(paused.sequence, claim.view.sequence + 1);
    assert_eq!(paused.elapsed_ms, 40);
    assert_eq!(paused.progress, engine.progress().unwrap());

    // A stale writer cannot overwrite the pause.
    let stale_after_pause = store
        .save_and_pause(second.id, claim.view.sequence, &engine, 41)
        .unwrap_err();
    assert!(
        stale_after_pause.contains("paused"),
        "unexpected error: {stale_after_pause}"
    );
    assert_eq!(store.get(second.id).unwrap(), paused);

    // Resume grants a fresh run while preserving cumulative elapsed time.
    let resumed = store.resume(second.id).unwrap();
    assert_eq!(resumed.status, Status::Queued);
    assert_eq!(resumed.elapsed_ms, 40);
    let claim = store.claim_next().unwrap().unwrap();
    assert_eq!(claim.view.elapsed_ms, 40);
    engine.advance(u64::MAX).unwrap();
    let done = store
        .save(claim.view.id, claim.view.sequence, &engine, 12)
        .unwrap();
    assert_eq!(done.status, Status::Optimal);
    assert_eq!(done.elapsed_ms, 52);
}

#[test]
fn corrupt_checkpoint_fails_claim_and_worker_keeps_running() {
    let dir = tempfile::tempdir().unwrap();
    let path = database(&dir);
    let problem = mixed_problem();

    let id = {
        let mut store = JobStore::open(&path).expect("open journal");
        store
            .submit(&submission("corrupt", problem.clone(), 0))
            .expect("submit")
            .id
    };
    {
        let conn = rusqlite::Connection::open(&path).expect("raw sqlite");
        conn.execute(
            "UPDATE jobs SET checkpoint = ?1 WHERE id = ?2",
            rusqlite::params![vec![0u8, 1, 2, 3], id],
        )
        .expect("corrupt checkpoint");
    }

    let pool = LocalPool::start(&path, 1).expect("start pool");
    let failed = wait_for(&pool, id, Duration::from_secs(10), |view| {
        view.status == Status::Failed
    });
    let message = failed.error.expect("failure diagnostic");
    assert!(
        message.contains("checkpoint"),
        "unexpected failure diagnostic: {message}"
    );

    // The worker survived the bad claim and still completes new work.
    let submitted = pool
        .submit(&submission("after-corrupt", problem, 0))
        .expect("submit valid follow-up");
    let done = wait_for(&pool, submitted.id, Duration::from_secs(10), |view| {
        view.status.is_terminal()
    });
    assert_eq!(done.status, Status::Optimal);
}
