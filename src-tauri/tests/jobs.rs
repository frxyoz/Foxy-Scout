use std::collections::BTreeMap;
use std::sync::{Arc, Barrier};

use foxy_scout::jobs::{JobStore, Status, Submission};
use foxy_scout::optimizer::{Candidate, Engine, Problem};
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

/// Four slots with quotas, a negative column and tied score columns so the
/// engine keeps equal-score siblings open across save/restore boundaries.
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
        time_limit_ms: Some(1_000),
    }
}

fn open(dir: &TempDir) -> JobStore {
    JobStore::open(&dir.path().join("jobs.sqlite")).expect("open job store")
}

#[test]
fn reopen_recovers_and_matches_uninterrupted_run() {
    let problem = mixed_problem();
    let mut reference = Engine::new(&problem).expect("reference engine");
    let expected = reference.advance(u64::MAX).expect("reference run");
    assert!(expected.complete);
    assert!(expected.best.is_some());

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("jobs.sqlite");

    let (id, saved_checkpoint, saved_sequence) = {
        let mut store = JobStore::open(&path).expect("open");
        let view = store
            .submit(&submission("req-reopen", problem.clone(), 0))
            .expect("submit");
        assert_eq!(view.status, Status::Queued);
        assert_eq!(view.sequence, 0);
        assert_eq!(view.elapsed_ms, 0);
        assert!(view.error.is_none());
        assert!(!view.progress.complete);
        assert_eq!(view.request_id, "req-reopen");

        let claim = store.claim_next().expect("claim").expect("queued job");
        assert_eq!(claim.view.id, view.id);
        assert_eq!(claim.view.status, Status::Running);
        assert_eq!(claim.view.sequence, 1);
        assert_eq!(claim.submission, submission("req-reopen", problem.clone(), 0));

        let mut engine = Engine::restore(&problem, &claim.checkpoint).expect("restore");
        engine.advance(3).expect("partial advance");
        let saved = store
            .save(claim.view.id, claim.view.sequence, &engine, 10)
            .expect("save");
        assert_eq!(saved.status, Status::Running);
        assert_eq!(saved.sequence, claim.view.sequence + 1);
        assert_eq!(saved.elapsed_ms, 10);
        assert_eq!(saved.progress, engine.progress().unwrap());

        // Stale sequence after a successful save is rejected.
        let stale = store
            .save(claim.view.id, claim.view.sequence, &engine, 11)
            .unwrap_err();
        assert!(stale.contains("stale"), "unexpected error: {stale}");

        (
            view.id,
            engine.checkpoint().expect("checkpoint"),
            saved.sequence,
        )
    };

    let mut store = JobStore::open(&path).expect("reopen");
    // Opening never requeues implicitly.
    assert_eq!(store.get(id).unwrap().status, Status::Running);
    assert_eq!(store.recover_interrupted().unwrap(), 1);
    let recovered = store.get(id).unwrap();
    assert_eq!(recovered.status, Status::Queued);
    assert_eq!(recovered.sequence, saved_sequence + 1);
    assert_eq!(store.recover_interrupted().unwrap(), 0);

    let claim = store.claim_next().expect("claim").expect("recovered job");
    assert_eq!(claim.view.id, id);
    assert_eq!(claim.checkpoint, saved_checkpoint);
    let mut engine = Engine::restore(&problem, &claim.checkpoint).expect("restore recovered");
    let final_progress = engine.advance(u64::MAX).expect("finish");
    assert_eq!(final_progress, expected);

    let done = store
        .save(claim.view.id, claim.view.sequence, &engine, 25)
        .expect("final save");
    assert_eq!(done.status, Status::Optimal);
    assert!(done.progress.complete);
    assert_eq!(done.progress.best, expected.best);
    assert_eq!(done.progress.nodes, expected.nodes);
    assert_eq!(done.elapsed_ms, 10 + 25);
    assert_eq!(store.recover_interrupted().unwrap(), 0);
}

#[test]
fn two_connections_race_to_claim_with_single_winner() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("jobs.sqlite");
    {
        let mut store = JobStore::open(&path).expect("open");
        store
            .submit(&submission("race", mixed_problem(), 0))
            .expect("submit");
    }

    let barrier = Arc::new(Barrier::new(2));
    let mut handles = Vec::new();
    for _ in 0..2 {
        let path = path.clone();
        let barrier = Arc::clone(&barrier);
        handles.push(std::thread::spawn(move || {
            let mut store = JobStore::open(&path).expect("open worker store");
            barrier.wait();
            store
                .claim_next()
                .expect("claim")
                .map(|claim| claim.view.request_id)
        }));
    }

    let winners: Vec<String> = handles
        .into_iter()
        .filter_map(|handle| handle.join().expect("join"))
        .collect();
    assert_eq!(winners, vec!["race".to_string()]);
}

#[test]
fn stale_writer_rejected_after_cancel_and_recovery() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = open(&dir);
    let problem = mixed_problem();

    let view = store
        .submit(&submission("stale-cancel", problem.clone(), 0))
        .expect("submit");
    let claim = store.claim_next().unwrap().unwrap();
    let mut engine = Engine::restore(&problem, &claim.checkpoint).unwrap();
    engine.advance(2).unwrap();

    let cancelled = store.cancel(view.id).expect("cancel");
    assert_eq!(cancelled.status, Status::Cancelled);
    assert_eq!(cancelled.sequence, claim.view.sequence + 1);

    let err = store
        .save(view.id, claim.view.sequence, &engine, 5)
        .unwrap_err();
    assert!(err.contains("cancelled"), "unexpected error: {err}");
    let err = store
        .save(view.id, cancelled.sequence, &engine, 5)
        .unwrap_err();
    assert!(err.contains("cancelled"), "unexpected error: {err}");
    let err = store.fail(view.id, cancelled.sequence, "boom").unwrap_err();
    assert!(err.contains("cancelled"), "unexpected error: {err}");

    let second = store
        .submit(&submission("stale-recover", problem.clone(), 0))
        .expect("submit");
    let claim = store.claim_next().unwrap().unwrap();
    assert_eq!(claim.view.id, second.id);
    let mut engine = Engine::restore(&problem, &claim.checkpoint).unwrap();
    engine.advance(2).unwrap();
    assert_eq!(store.recover_interrupted().unwrap(), 1);
    let err = store
        .save(second.id, claim.view.sequence, &engine, 5)
        .unwrap_err();
    assert!(err.contains("queued"), "unexpected error: {err}");
    assert_eq!(store.get(second.id).unwrap().status, Status::Queued);
    assert_eq!(store.get(second.id).unwrap().progress.nodes, 0);
}

#[test]
fn claims_follow_priority_then_fifo() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = open(&dir);
    let problem = mixed_problem();
    store
        .submit(&submission("low-1", problem.clone(), 1))
        .unwrap();
    store
        .submit(&submission("high", problem.clone(), 10))
        .unwrap();
    store
        .submit(&submission("low-2", problem.clone(), 1))
        .unwrap();
    store
        .submit(&submission("mid", problem.clone(), 5))
        .unwrap();

    let mut order = Vec::new();
    while let Some(claim) = store.claim_next().unwrap() {
        order.push(claim.view.request_id);
    }
    assert_eq!(order, vec!["high", "mid", "low-1", "low-2"]);
    assert!(store.claim_next().unwrap().is_none());
}

#[test]
fn repeated_submission_is_idempotent_and_conflicts_on_change() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = open(&dir);
    let problem = mixed_problem();
    let original = submission("idem", problem.clone(), 3);
    let first = store.submit(&original).expect("first submit");
    let again = store.submit(&original).expect("idempotent submit");
    assert_eq!(again, first);
    assert_eq!(store.list().unwrap().len(), 1);

    let mut changed = original.clone();
    changed.priority = 4;
    let err = store.submit(&changed).unwrap_err();
    assert!(err.contains("different payload"), "unexpected error: {err}");
    assert_eq!(store.list().unwrap().len(), 1);

    let mut changed_scope = original.clone();
    changed_scope.request.career = "other-career".to_string();
    let err = store.submit(&changed_scope).unwrap_err();
    assert!(err.contains("different payload"), "unexpected error: {err}");
    assert_eq!(store.list().unwrap().len(), 1);
    assert_eq!(store.get(first.id).unwrap(), first);
}

#[test]
fn submit_validates_scope_rate_currency_and_problem() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = open(&dir);
    let problem = mixed_problem();

    let mut blank_id = submission("   ", problem.clone(), 0);
    blank_id.request_id = "  ".to_string();
    assert!(store.submit(&blank_id).is_err());

    let mut zero_rate = submission("zero-rate", problem.clone(), 0);
    zero_rate.usd_per_unit_micros = 0;
    assert!(store.submit(&zero_rate).is_err());

    let mut blank_currency = submission("blank-currency", problem.clone(), 0);
    blank_currency.currency = "  ".to_string();
    assert!(store.submit(&blank_currency).is_err());

    let mut blank_career = submission("blank-career", problem.clone(), 0);
    blank_career.request.career = "".to_string();
    assert!(store.submit(&blank_career).is_err());

    let mut slot_mismatch = submission("slot-mismatch", problem.clone(), 0);
    slot_mismatch.request.roles.pop();
    assert!(store.submit(&slot_mismatch).is_err());

    let mut invalid_problem = submission("invalid-problem", problem.clone(), 0);
    invalid_problem.prepared.problem.slots = 0;
    assert!(store.submit(&invalid_problem).is_err());

    // Failed validations leave no partial rows behind.
    assert!(store.list().unwrap().is_empty());
    assert!(store.claim_next().unwrap().is_none());
    assert!(store.get(1).is_err());

    store
        .submit(&submission("valid", problem.clone(), 0))
        .expect("store still usable");
    assert_eq!(store.list().unwrap().len(), 1);
}

#[test]
fn paused_time_limit_run_resumes_with_fresh_allowance() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = open(&dir);
    let problem = mixed_problem();
    let view = store
        .submit(&submission("timed", problem.clone(), 0))
        .unwrap();
    let claim = store.claim_next().unwrap().unwrap();
    let mut engine = Engine::restore(&problem, &claim.checkpoint).unwrap();
    engine.advance(2).unwrap();

    let saved = store
        .save(claim.view.id, claim.view.sequence, &engine, 100)
        .unwrap();
    assert_eq!(saved.elapsed_ms, 100);
    // Regressing time within the same run is rejected.
    let err = store
        .save(claim.view.id, saved.sequence, &engine, 50)
        .unwrap_err();
    assert!(err.contains("regress"), "unexpected error: {err}");
    // Regressing node counters is rejected even with fresh time.
    let older = Engine::restore(&problem, &claim.checkpoint).unwrap();
    let err = store
        .save(claim.view.id, saved.sequence, &older, 200)
        .unwrap_err();
    assert!(err.contains("regress"), "unexpected error: {err}");

    let paused = store.pause(view.id).expect("pause");
    assert_eq!(paused.status, Status::Paused);
    assert_eq!(paused.sequence, saved.sequence + 1);
    assert!(store.claim_next().unwrap().is_none());
    let err = store
        .save(view.id, saved.sequence, &engine, 101)
        .unwrap_err();
    assert!(err.contains("paused"), "unexpected error: {err}");

    let resumed = store.resume(view.id).expect("resume");
    assert_eq!(resumed.status, Status::Queued);
    assert_eq!(resumed.elapsed_ms, 100);

    let claim = store.claim_next().unwrap().unwrap();
    assert_eq!(claim.view.elapsed_ms, 100);
    assert_eq!(claim.view.sequence, resumed.sequence + 1);
    let mut engine = Engine::restore(&problem, &claim.checkpoint).unwrap();
    let expected = engine.advance(u64::MAX).unwrap();
    let finished = store
        .save(claim.view.id, claim.view.sequence, &engine, 30)
        .unwrap();
    assert_eq!(finished.status, Status::Optimal);
    assert_eq!(finished.progress, expected);
    assert_eq!(finished.elapsed_ms, 130);
}

#[test]
fn infeasible_job_completes_as_infeasible() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = open(&dir);
    let mut problem = mixed_problem();
    problem.fee_cap = 0;
    let view = store
        .submit(&submission("infeasible", problem.clone(), 0))
        .unwrap();
    let claim = store.claim_next().unwrap().unwrap();
    let mut engine = Engine::restore(&problem, &claim.checkpoint).unwrap();
    let expected = engine.advance(u64::MAX).unwrap();
    assert!(expected.complete);
    assert!(expected.best.is_none());

    let done = store
        .save(claim.view.id, claim.view.sequence, &engine, 7)
        .unwrap();
    assert_eq!(done.status, Status::Infeasible);
    assert!(done.progress.complete);
    assert!(done.progress.best.is_none());
    assert_eq!(done.progress, expected);
    assert_eq!(store.get(view.id).unwrap(), done);
}

#[test]
fn save_rejects_engine_from_another_problem() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = open(&dir);
    let problem = mixed_problem();
    store
        .submit(&submission("wrong-problem", problem.clone(), 0))
        .unwrap();
    let claim = store.claim_next().unwrap().unwrap();

    let mut other = mixed_problem();
    other.fee_cap += 1;
    let foreign = Engine::new(&other).unwrap();
    let before = store.get(claim.view.id).unwrap();
    let err = store
        .save(claim.view.id, claim.view.sequence, &foreign, 1)
        .unwrap_err();
    assert!(err.contains("problem"), "unexpected error: {err}");
    assert_eq!(store.get(claim.view.id).unwrap(), before);
}

#[test]
fn terminal_statuses_reject_every_transition() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = open(&dir);
    let problem = mixed_problem();

    // Optimal is terminal.
    let view = store
        .submit(&submission("terminal-optimal", problem.clone(), 0))
        .unwrap();
    let claim = store.claim_next().unwrap().unwrap();
    let mut engine = Engine::restore(&problem, &claim.checkpoint).unwrap();
    engine.advance(u64::MAX).unwrap();
    let optimal = store
        .save(claim.view.id, claim.view.sequence, &engine, 1)
        .unwrap();
    assert_eq!(optimal.status, Status::Optimal);
    assert!(store.pause(view.id).is_err());
    assert!(store.cancel(view.id).is_err());
    assert!(store.resume(view.id).is_err());
    assert!(store.fail(view.id, optimal.sequence, "nope").is_err());
    assert!(store
        .save(view.id, optimal.sequence, &engine, 2)
        .is_err());
    assert_eq!(store.get(view.id).unwrap(), optimal);

    // Failed is terminal and records the error message.
    let view = store
        .submit(&submission("terminal-failed", problem.clone(), 0))
        .unwrap();
    let claim = store.claim_next().unwrap().unwrap();
    let failed = store
        .fail(claim.view.id, claim.view.sequence, "worker crashed")
        .expect("fail");
    assert_eq!(failed.status, Status::Failed);
    assert_eq!(failed.error.as_deref(), Some("worker crashed"));
    assert_eq!(failed.sequence, claim.view.sequence + 1);
    assert!(store.pause(view.id).is_err());
    assert!(store.cancel(view.id).is_err());
    assert!(store.resume(view.id).is_err());
    assert!(store.fail(view.id, failed.sequence, "again").is_err());

    // Cancelled is terminal and cancel requires a live job.
    let view = store
        .submit(&submission("terminal-cancelled", problem.clone(), 0))
        .unwrap();
    assert!(store.resume(view.id).is_err());
    let cancelled = store.cancel(view.id).expect("cancel queued");
    assert_eq!(cancelled.status, Status::Cancelled);
    assert!(store.cancel(view.id).is_err());
    assert!(store.pause(view.id).is_err());
    assert!(store.resume(view.id).is_err());
    assert!(store.claim_next().unwrap().is_none());

    // Stale fail after cancel is rejected.
    let view = store
        .submit(&submission("fail-after-cancel", problem.clone(), 0))
        .unwrap();
    let claim = store.claim_next().unwrap().unwrap();
    store.cancel(view.id).unwrap();
    let err = store
        .fail(view.id, claim.view.sequence, "late")
        .unwrap_err();
    assert!(err.contains("cancelled"), "unexpected error: {err}");
    assert!(store.get(view.id).unwrap().error.is_none());
}

#[test]
fn rejects_future_schema_version_and_preserves_existing_rows() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("jobs.sqlite");
    let mut store = JobStore::open(&path).expect("open");
    let problem = mixed_problem();
    let view = store
        .submit(&submission("schema", problem.clone(), 0))
        .unwrap();
    drop(store);

    // A future schema version is refused rather than overwritten.
    {
        let conn = rusqlite::Connection::open(&path).expect("raw sqlite");
        conn.pragma_update(None, "user_version", 999).unwrap();
    }
    let err = JobStore::open(&path).unwrap_err();
    assert!(err.contains("version"), "unexpected error: {err}");

    // Rolling the marker back to the supported version preserves the row.
    {
        let conn = rusqlite::Connection::open(&path).expect("raw sqlite");
        conn.pragma_update(None, "user_version", 1).unwrap();
    }
    let mut reopened = JobStore::open(&path).expect("reopen");
    assert_eq!(reopened.get(view.id).unwrap(), view);
    let claim = reopened.claim_next().unwrap().expect("claimed");
    assert_eq!(claim.view.id, view.id);
}
