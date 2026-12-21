use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::thread::sleep;
use std::time::{Duration, Instant};

use foxy_scout::jobs::{JobView, Status, Submission};
use foxy_scout::local_pool::LocalPool;
use foxy_scout::optimizer::{solve, Candidate, Problem};
use foxy_scout::planner::{self, PlanDetails, PlanInput};
use foxy_scout::recruitment::{Evidence, Prepared, Request, Retained, Training};
use foxy_scout::scouting::{high_press_433, score, project, ScoreSpec};
use foxy_scout::storage;

fn isolate_cache() -> &'static Path {
    static CACHE: OnceLock<PathBuf> = OnceLock::new();
    CACHE
        .get_or_init(|| {
            let dir = tempfile::tempdir().unwrap().keep();
            std::env::set_var("FSS_CACHE_DIR", &dir);
            dir
        })
        .as_path()
}

fn fixture_copy(dir: &Path, edition: i32) -> PathBuf {
    let source = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join(format!("../tests/fixtures/fm{edition}-synthetic.fm"));
    let destination = dir.join(format!("fm{edition}-copy.fm"));
    fs::copy(source, &destination).expect("copy synthetic fixture");
    destination
}

fn fixture_role(position: &str) -> Vec<ScoreSpec> {
    high_press_433()
        .into_iter()
        .filter(|role| role.position == position)
        .take(1)
        .collect()
}

fn fixture_request(revision: &str, roles: Vec<ScoreSpec>) -> Request {
    Request {
        career: "career-fixture".to_string(),
        revision: revision.to_string(),
        rule: "england-hg".to_string(),
        roles,
        fee_cap: 18_750_000_000,
        weekly_cap: 125_000_000,
        min_club: 0,
        min_association: 0,
        retained: Retained {
            ids: Vec::new(),
            weekly_cents: Some(0),
            club_count: Some(0),
            association_count: Some(0),
        },
        excluded: Vec::new(),
        evidence: Vec::new(),
    }
}

fn plan_input(path: &Path, request_id: &str, request: Request) -> PlanInput {
    PlanInput {
        path: path.to_string_lossy().into_owned(),
        request_id: request_id.to_string(),
        request,
        priority: 0,
        currency: "GBP".to_string(),
        usd_per_unit_micros: 1_250_000,
        time_limit_ms: Some(30_000),
    }
}

fn start_pool(dir: &Path) -> LocalPool {
    let db = dir.join("planner").join("jobs.sqlite3");
    fs::create_dir_all(db.parent().unwrap()).unwrap();
    LocalPool::start(&db, 1).expect("start local pool")
}

fn wait_terminal(pool: &LocalPool, id: i64) -> JobView {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let view = pool.get(id).expect("read job");
        if matches!(
            view.status,
            Status::Optimal | Status::Infeasible | Status::Cancelled | Status::Failed
        ) {
            return view;
        }
        assert!(Instant::now() < deadline, "job {id} did not finish: {view:?}");
        sleep(Duration::from_millis(5));
    }
}

fn candidate_with_scores(
    id: u64,
    fee: Option<u64>,
    weekly: Option<u64>,
    scores: Vec<Option<i32>>,
) -> Candidate {
    Candidate {
        id,
        fee_cents: fee,
        weekly_cents: weekly,
        club_trained: Some(false),
        association_trained: Some(false),
        scores,
    }
}

fn direct_submission(
    request_id: &str,
    problem: Problem,
    excluded_counts: BTreeMap<String, usize>,
    manual_ids: Vec<u64>,
) -> Submission {
    let roles = high_press_433()
        .into_iter()
        .take(problem.slots)
        .collect::<Vec<_>>();
    let request = Request {
        career: "career-direct".to_string(),
        revision: "rev-direct".to_string(),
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
            excluded_counts,
            training: BTreeMap::new(),
            manual_ids,
        },
        priority: 0,
        currency: "GBP".to_string(),
        usd_per_unit_micros: 1_250_000,
        time_limit_ms: Some(30_000),
    }
}

fn candidate_by_id(candidates: &[Candidate], id: u64) -> Candidate {
    candidates
        .iter()
        .find(|candidate| candidate.id == id)
        .expect("candidate exists")
        .clone()
}

#[test]
fn fresh_and_cached_loads_share_the_pinned_revision() {
    let _ = isolate_cache();
    let dir = tempfile::tempdir().unwrap();
    let save = fixture_copy(dir.path(), 26);
    let fingerprint = storage::fingerprint(&save).expect("fingerprint");

    let fresh = storage::load_save(&save, false).expect("fresh load");
    assert!(!fresh.cache_hit);
    assert_eq!(fresh.revision, fingerprint);

    let cached = storage::load_save(&save, false).expect("cached load");
    assert!(cached.cache_hit);
    assert_eq!(cached.revision, fingerprint);
    assert_eq!(cached.revision, fresh.revision);
    assert_eq!(cached.players, fresh.players);
}

#[test]
fn submit_finishes_reopen_and_details_reports_selection_and_diagnostics() {
    let _ = isolate_cache();
    let dir = tempfile::tempdir().unwrap();
    let save = fixture_copy(dir.path(), 26);
    let fingerprint = storage::fingerprint(&save).expect("fingerprint");
    let request = fixture_request(&fingerprint, fixture_role("DC"));
    let input = plan_input(&save, "req-fixture", request.clone());

    let pool = start_pool(dir.path());
    let queued = planner::submit(&pool, input).expect("planner submit");
    assert_eq!(queued.request_id, "req-fixture");
    let id = queued.id;
    let normalised_save = save.canonicalize().unwrap();
    let stored = pool.submission(id).expect("stored submission");
    let stored_json = serde_json::to_string(&stored).unwrap();
    assert!(!stored_json.contains(save.to_str().unwrap()));
    assert!(!stored_json.contains(normalised_save.to_str().unwrap()));
    assert!(!stored_json.contains("jobs.sqlite"));
    assert_eq!(stored.request, request);
    assert_eq!(stored.currency, "GBP");
    assert_eq!(stored.usd_per_unit_micros, 1_250_000);
    assert!(pool.submission(9_999).is_err());

    let finished = wait_terminal(&pool, id);
    assert_eq!(finished.status, Status::Optimal);
    assert!(finished.progress.complete);
    let best = finished.progress.best.clone().expect("best assignment");
    assert_eq!(best.ids, vec![900002]);

    let details: PlanDetails = planner::details(&pool, id).expect("details");
    assert_eq!(details.view, finished);
    assert_eq!(details.request, request);
    assert_eq!(details.currency, "GBP");
    assert_eq!(details.usd_per_unit_micros, 1_250_000);
    assert_eq!(
        details.excluded_counts.get("my_club"),
        Some(&1),
        "diagnostics: {:?}",
        details.excluded_counts
    );
    assert_eq!(details.excluded_counts.get("missing_fee"), Some(&2));
    assert_eq!(details.excluded_counts.get("missing_wage"), Some(&1));
    assert!(details.manual_ids.is_empty());
    assert_eq!(details.selected.len(), 1);
    let selected = &details.selected[0];
    assert_eq!(selected.id, 900002);
    assert_eq!(selected.fee_cents, Some(414_095_200));
    assert_eq!(selected.weekly_cents, Some(405_165));
    assert_eq!(selected.club_trained, None);
    assert_eq!(selected.association_trained, None);

    let snapshot = storage::load_save(&save, false).expect("cached snapshot");
    assert!(snapshot.cache_hit);
    let row = snapshot
        .players
        .iter()
        .find(|row| row["UID"] == 900002)
        .expect("fixture player");
    let player = project(row).expect("project");
    let expected_score = score(&player, &request.roles[0])
        .expect("score")
        .expect("eligible for DC")
        .score;
    assert_eq!(selected.scores, vec![Some(expected_score)]);
    assert_eq!(best.score, i64::from(expected_score));

    // Dropping the pool releases its lock; a fresh owner sees the durable job.
    drop(pool);
    let reopened = start_pool(dir.path());
    let reopened_details = planner::details(&reopened, id).expect("reopened details");
    assert_eq!(reopened_details, details);
    assert_eq!(reopened.list().unwrap().len(), 1);
    assert!(planner::details(&reopened, 9_999).is_err());
}

#[test]
fn stale_save_is_rejected_before_loading_with_reload_guidance() {
    let _ = isolate_cache();
    let dir = tempfile::tempdir().unwrap();
    let save = fixture_copy(dir.path(), 26);
    let fingerprint = storage::fingerprint(&save).expect("fingerprint");
    let request = fixture_request(&fingerprint, fixture_role("DC"));
    let input = plan_input(&save, "req-stale", request);

    // Replace the save with bytes that could not be parsed. If the planner
    // tried to load before checking the fingerprint, this would be a reader error.
    fs::write(&save, b"changed since draft").unwrap();

    let pool = start_pool(dir.path());
    let error = planner::submit(&pool, input).unwrap_err();
    assert!(
        error.to_lowercase().contains("reload"),
        "stale error must guide the caller to reload: {error}"
    );
    assert!(
        error.to_lowercase().contains("stale") || error.to_lowercase().contains("changed"),
        "stale error must explain the save changed: {error}"
    );
    assert!(pool.list().unwrap().is_empty());

    // Reloading gives the new revision, which is accepted.
    let refreshed = storage::fingerprint(&save).unwrap();
    assert_ne!(refreshed, fingerprint);
    let mut request = fixture_request(&refreshed, fixture_role("DC"));
    // The overwritten file is intentionally not a valid save, so a matching
    // fingerprint still reaches the loader and fails there instead of as stale.
    let load_error = planner::submit(
        &pool,
        plan_input(&save, "req-refreshed", request.clone()),
    )
    .unwrap_err();
    assert!(
        !load_error.to_lowercase().contains("reload"),
        "matching revision must attempt load: {load_error}"
    );
    assert!(pool.list().unwrap().is_empty());

    // Restore a valid synthetic save and confirm the refreshed revision submits.
    fs::remove_file(&save).unwrap();
    let valid = fixture_copy(dir.path(), 26);
    let refreshed_valid = storage::fingerprint(&valid).unwrap();
    request.revision = refreshed_valid;
    let view = planner::submit(
        &pool,
        plan_input(&valid, "req-refreshed-valid", request),
    )
    .expect("refreshed valid submit");
    let finished = wait_terminal(&pool, view.id);
    assert_eq!(finished.status, Status::Optimal);
}

#[test]
fn malformed_planner_inputs_are_rejected_without_queueing() {
    let _ = isolate_cache();
    let dir = tempfile::tempdir().unwrap();
    let save = fixture_copy(dir.path(), 26);
    let fingerprint = storage::fingerprint(&save).expect("fingerprint");
    let pool = start_pool(dir.path());

    let valid_request = || fixture_request(&fingerprint, fixture_role("DC"));

    let txt = dir.path().join("save.txt");
    fs::write(&txt, b"not a save").unwrap();
    let error = planner::submit(&pool, plan_input(&txt, "req-ext", valid_request())).unwrap_err();
    assert!(error.contains(".fm"), "extension error: {error}");

    let missing = dir.path().join("missing.fm");
    assert!(planner::submit(&pool, plan_input(&missing, "req-missing", valid_request())).is_err());

    let mut input = plan_input(&save, "   ", valid_request());
    input.request_id = "   ".to_string();
    let error = planner::submit(&pool, input).unwrap_err();
    assert!(
        error.to_lowercase().contains("request_id"),
        "blank request id: {error}"
    );

    let mut blank_career = valid_request();
    blank_career.career = "  ".to_string();
    assert!(planner::submit(&pool, plan_input(&save, "req-career", blank_career)).is_err());

    let mut blank_rule = valid_request();
    blank_rule.rule = String::new();
    assert!(planner::submit(&pool, plan_input(&save, "req-rule", blank_rule)).is_err());

    let mut no_roles = valid_request();
    no_roles.roles.clear();
    assert!(planner::submit(&pool, plan_input(&save, "req-roles", no_roles)).is_err());

    let mut bad_spec = valid_request();
    bad_spec.roles[0].min_familiarity = 0;
    assert!(planner::submit(&pool, plan_input(&save, "req-spec", bad_spec)).is_err());

    let mut zero_rate = plan_input(&save, "req-rate", valid_request());
    zero_rate.usd_per_unit_micros = 0;
    assert!(planner::submit(&pool, zero_rate).is_err());

    let mut bad_currency = plan_input(&save, "req-currency", valid_request());
    bad_currency.currency = "GB1".to_string();
    assert!(planner::submit(&pool, bad_currency).is_err());

    let mut path_career = valid_request();
    path_career.career = save.to_string_lossy().into_owned();
    let error = planner::submit(&pool, plan_input(&save, "req-path-career", path_career))
        .unwrap_err();
    assert!(
        error.to_lowercase().contains("path") || error.to_lowercase().contains("career"),
        "raw path career error: {error}"
    );

    assert!(pool.list().unwrap().is_empty());
}

#[test]
fn forged_verification_is_rejected_but_manual_overrides_are_accepted() {
    let _ = isolate_cache();
    let dir = tempfile::tempdir().unwrap();
    let save = fixture_copy(dir.path(), 26);
    let fingerprint = storage::fingerprint(&save).expect("fingerprint");
    let pool = start_pool(dir.path());

    for training in [
        Training {
            club: Some(true),
            association: None,
        },
        Training {
            club: None,
            association: Some(false),
        },
        Training {
            club: Some(true),
            association: Some(true),
        },
    ] {
        let mut request = fixture_request(&fingerprint, fixture_role("DC"));
        request.evidence = vec![Evidence {
            career: request.career.clone(),
            revision: Some(fingerprint.clone()),
            rule: request.rule.clone(),
            id: 900002,
            verified: training,
            manual: Training {
                club: None,
                association: None,
            },
        }];
        let error = planner::submit(&pool, plan_input(&save, "req-forged", request)).unwrap_err();
        assert!(
            error.to_lowercase().contains("verified"),
            "forged verification error: {error}"
        );
    }
    assert!(pool.list().unwrap().is_empty());

    let mut request = fixture_request(&fingerprint, fixture_role("DC"));
    request.evidence = vec![Evidence {
        career: request.career.clone(),
        revision: Some(fingerprint.clone()),
        rule: request.rule.clone(),
        id: 900002,
        verified: Training {
            club: None,
            association: None,
        },
        manual: Training {
            club: Some(true),
            association: None,
        },
    }];
    let queued = planner::submit(&pool, plan_input(&save, "req-manual", request))
        .expect("manual override accepted");
    let finished = wait_terminal(&pool, queued.id);
    assert_eq!(finished.status, Status::Optimal);
    let details = planner::details(&pool, queued.id).expect("details");
    assert_eq!(details.manual_ids, vec![900002]);
    assert_eq!(details.selected.len(), 1);
    assert_eq!(details.selected[0].id, 900002);
    assert_eq!(details.selected[0].club_trained, Some(true));
    assert_eq!(details.selected[0].association_trained, None);
}

#[test]
fn details_selected_candidates_follow_slot_order_from_current_best_only() {
    let dir = tempfile::tempdir().unwrap();
    let pool = start_pool(dir.path());

    let problem = Problem {
        slots: 2,
        candidates: vec![
            candidate_with_scores(10, Some(100), Some(10), vec![Some(1), Some(9)]),
            candidate_with_scores(20, Some(100), Some(10), vec![Some(8), Some(1)]),
            candidate_with_scores(30, Some(100), Some(10), vec![Some(7), Some(7)]),
        ],
        fee_cap: 1_000,
        weekly_cap: 100,
        min_club: 0,
        min_association: 0,
    };
    let reference = solve(&problem)
        .expect("reference solve")
        .best
        .expect("feasible");
    assert_eq!(reference.ids, vec![20, 10]);

    let mut excluded = BTreeMap::new();
    excluded.insert("missing_fee".to_string(), 2usize);
    excluded.insert("my_club".to_string(), 1usize);
    let submission = direct_submission("req-order", problem.clone(), excluded.clone(), vec![10]);
    let queued = pool.submit(&submission).expect("submit direct problem");
    let finished = wait_terminal(&pool, queued.id);
    assert_eq!(finished.status, Status::Optimal);
    assert_eq!(finished.progress.best.as_ref().unwrap().ids, reference.ids);

    let details = planner::details(&pool, queued.id).expect("details");
    assert_eq!(details.excluded_counts, excluded);
    assert_eq!(details.manual_ids, vec![10]);
    assert_eq!(details.selected.len(), 2, "only selected candidates cross IPC");
    assert_eq!(details.selected[0].id, 20);
    assert_eq!(details.selected[1].id, 10);
    assert_eq!(details.selected[0], candidate_by_id(&problem.candidates, 20));
    assert_eq!(details.selected[1], candidate_by_id(&problem.candidates, 10));

    let infeasible = Problem {
        slots: 2,
        candidates: vec![candidate_with_scores(
            5,
            Some(100),
            Some(10),
            vec![Some(3), None],
        )],
        fee_cap: 1_000,
        weekly_cap: 100,
        min_club: 0,
        min_association: 0,
    };
    let queued = pool
        .submit(&direct_submission(
            "req-infeasible",
            infeasible,
            BTreeMap::from([("no_eligible_role".to_string(), 4usize)]),
            Vec::new(),
        ))
        .expect("submit infeasible");
    let finished = wait_terminal(&pool, queued.id);
    assert_eq!(finished.status, Status::Infeasible);
    let details = planner::details(&pool, queued.id).expect("infeasible details");
    assert!(details.view.progress.best.is_none());
    assert!(details.selected.is_empty());
    assert_eq!(details.excluded_counts.get("no_eligible_role"), Some(&4));
}

#[test]
fn plan_details_round_trip_through_serde_and_missing_jobs_error() {
    let dir = tempfile::tempdir().unwrap();
    let pool = start_pool(dir.path());
    let problem = Problem {
        slots: 1,
        candidates: vec![candidate_with_scores(
            7,
            Some(10),
            Some(1),
            vec![Some(42)],
        )],
        fee_cap: 100,
        weekly_cap: 10,
        min_club: 0,
        min_association: 0,
    };
    let queued = pool
        .submit(&direct_submission(
            "req-serde",
            problem,
            BTreeMap::new(),
            Vec::new(),
        ))
        .expect("submit");
    let finished = wait_terminal(&pool, queued.id);
    assert_eq!(finished.status, Status::Optimal);
    let details = planner::details(&pool, queued.id).expect("details");
    let encoded = serde_json::to_value(&details).expect("serialize details");
    assert!(encoded.get("view").is_some());
    assert!(encoded.get("request").is_some());
    assert!(encoded.get("selected").is_some());
    assert!(encoded.get("excluded_counts").is_some());
    assert!(encoded.get("manual_ids").is_some());
    assert!(encoded.get("currency").is_some());
    assert!(encoded.get("usd_per_unit_micros").is_some());
    for absent in ["path", "players", "staff", "problem", "candidates"] {
        assert!(
            encoded.get(absent).is_none(),
            "details must not expose {absent}"
        );
    }
    let decoded: PlanDetails = serde_json::from_value(encoded).expect("deserialize details");
    assert_eq!(decoded, details);
    assert!(planner::details(&pool, 404).is_err());
}
