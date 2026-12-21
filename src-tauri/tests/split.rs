use foxy_scout::optimizer::{solve, validate_split, Candidate, Engine, Problem, Solution};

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

fn tiny_problem() -> Problem {
    Problem {
        slots: 6,
        candidates: vec![
            cand(101, Some(8_000_000_00), Some(30_000_00), Some(true), Some(false), vec![Some(80), None, None, None, None, None]),
            cand(102, Some(12_000_000_00), Some(40_000_00), Some(false), Some(false), vec![None, Some(85), None, None, None, None]),
            cand(103, Some(22_000_000_00), Some(80_000_00), Some(false), Some(false), vec![None, None, Some(95), None, None, None]),
            cand(104, Some(10_000_000_00), Some(35_000_00), Some(true), Some(false), vec![None, None, Some(82), None, None, None]),
            cand(105, Some(10_000_000_00), Some(40_000_00), Some(false), Some(false), vec![None, None, None, Some(84), None, None]),
            cand(106, Some(9_000_000_00), Some(35_000_00), Some(false), Some(false), vec![None, None, None, None, Some(81), None]),
            cand(107, Some(11_000_000_00), Some(45_000_00), Some(true), Some(false), vec![None, Some(88), Some(86), Some(89), Some(83), None]),
            cand(108, Some(10_000_000_00), Some(45_000_00), None, None, vec![None, None, None, None, None, Some(87)]),
        ],
        fee_cap: 60_000_000_00,
        weekly_cap: 250_000_00,
        min_club: 2,
        min_association: 0,
    }
}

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

fn negative_tie_problem() -> Problem {
    Problem {
        slots: 3,
        candidates: vec![
            cand(5, Some(0), Some(0), Some(false), Some(false), vec![Some(-5), Some(-5), Some(-5)]),
            cand(2, Some(0), Some(0), Some(false), Some(false), vec![Some(-5), Some(-5), Some(-5)]),
            cand(9, Some(0), Some(0), Some(false), Some(false), vec![Some(-5), Some(-5), Some(-5)]),
            cand(7, Some(0), Some(0), Some(false), Some(false), vec![Some(-5), Some(-5), Some(-5)]),
            cand(4, Some(0), Some(0), Some(false), Some(false), vec![Some(-5), Some(-5), Some(-5)]),
        ],
        fee_cap: 0,
        weekly_cap: 0,
        min_club: 0,
        min_association: 0,
    }
}

fn tied_asymmetric_problem() -> Problem {
    Problem {
        slots: 3,
        candidates: vec![
            cand(1, Some(1), Some(1), Some(false), Some(false), vec![Some(10), Some(20), Some(30)]),
            cand(2, Some(1), Some(1), Some(false), Some(false), vec![Some(10), Some(20), Some(30)]),
            cand(3, Some(1), Some(1), Some(false), Some(false), vec![Some(10), Some(20), Some(30)]),
            cand(4, Some(1), Some(1), Some(false), Some(false), vec![Some(10), Some(20), Some(30)]),
            cand(5, Some(1), Some(1), Some(false), Some(false), vec![Some(10), Some(20), Some(30)]),
        ],
        fee_cap: 10,
        weekly_cap: 10,
        min_club: 0,
        min_association: 0,
    }
}

fn symmetric_quota_problem() -> Problem {
    Problem {
        slots: 4,
        candidates: vec![
            cand(30, Some(10), Some(1), Some(true), Some(false), vec![Some(50), Some(50), Some(20), Some(20)]),
            cand(10, Some(10), Some(1), Some(false), Some(true), vec![Some(50), Some(50), Some(20), Some(20)]),
            cand(20, Some(10), Some(1), Some(true), Some(true), vec![Some(50), Some(50), Some(20), Some(20)]),
            cand(40, Some(10), Some(1), Some(false), Some(false), vec![Some(50), Some(50), Some(20), Some(20)]),
            cand(50, Some(10), Some(1), Some(true), Some(false), vec![Some(50), Some(50), Some(20), Some(20)]),
            cand(60, Some(10), Some(1), Some(false), Some(true), vec![Some(50), Some(50), Some(20), Some(20)]),
        ],
        fee_cap: 40,
        weekly_cap: 4,
        min_club: 1,
        min_association: 1,
    }
}

fn infeasible_problem() -> Problem {
    Problem {
        slots: 2,
        candidates: vec![
            cand(1, Some(10), Some(1), Some(true), Some(true), vec![Some(50), None]),
            cand(2, Some(10), Some(1), Some(true), Some(true), vec![Some(40), None]),
        ],
        fee_cap: 100,
        weekly_cap: 10,
        min_club: 0,
        min_association: 0,
    }
}

fn better_solution(a: &Option<Solution>, b: &Option<Solution>) -> Option<Solution> {
    match (a, b) {
        (None, None) => None,
        (Some(x), None) => Some(x.clone()),
        (None, Some(y)) => Some(y.clone()),
        (Some(x), Some(y)) => {
            if x.score > y.score || (x.score == y.score && x.ids < y.ids) {
                Some(x.clone())
            } else {
                Some(y.clone())
            }
        }
    }
}

fn json_payload(bytes: &[u8]) -> serde_json::Value {
    let env: serde_json::Value = serde_json::from_slice(bytes).expect("envelope");
    let payload = env["payload"].as_str().expect("payload str");
    serde_json::from_str(payload).expect("payload json")
}

fn resign(payload: &serde_json::Value) -> Vec<u8> {
    use sha2::{Digest, Sha256};
    let text = serde_json::to_string(payload).expect("serialize payload");
    let mut hasher = Sha256::new();
    hasher.update(text.as_bytes());
    let checksum: String = hasher.finalize().iter().map(|b| format!("{b:02x}")).collect();
    serde_json::to_vec(&serde_json::json!({ "checksum": checksum, "payload": text }))
        .expect("serialize envelope")
}

fn run_with_recursive_splits(problem: &Problem, advance_step: u64) -> (Option<Solution>, u64, u64, usize) {
    let mut root = Engine::new(problem).expect("engine");
    root.advance(advance_step).expect("initial advance");
    let root_nodes = root.progress().expect("progress").nodes;
    let root_pruned = root.progress().expect("progress").pruned;

    // (checkpoint_bytes, inherited_nodes, inherited_pruned)
    let mut queue: Vec<(Vec<u8>, u64, u64)> = vec![(
        root.checkpoint().expect("root checkpoint"),
        root_nodes,
        root_pruned,
    )];
    let mut global_best: Option<Solution> = None;
    let mut total_new_nodes: u64 = 0;
    let mut total_new_pruned: u64 = 0;
    let mut splits = 0usize;

    while let Some((ckpt, base_nodes, base_pruned)) = queue.pop() {
        let mut worker = Engine::restore(problem, &ckpt).expect("restore worker");
        let before = worker.checkpoint().expect("before split");
        if let Some(sibling) = worker.split().expect("split") {
            let retained = worker.checkpoint().expect("retained");
            validate_split(problem, &before, &retained, &sibling).expect("validate_split");
            let sib_engine = Engine::restore(problem, &sibling).expect("restore sibling");
            let sib_prog = sib_engine.progress().expect("sibling progress");
            assert_eq!(sib_prog.nodes, 0, "sibling must start with zero nodes");
            assert_eq!(sib_prog.pruned, 0, "sibling must start with zero pruned");
            assert!(!sib_prog.complete, "sibling must have pending work");
            splits += 1;
            queue.push((sibling, 0, 0));
        }

        let progress = worker.advance(advance_step).expect("advance worker");
        if progress.complete {
            global_best = better_solution(&global_best, &progress.best);
            total_new_nodes += progress.nodes - base_nodes;
            total_new_pruned += progress.pruned - base_pruned;
        } else {
            queue.push((worker.checkpoint().expect("re-checkpoint"), base_nodes, base_pruned));
        }
    }

    (
        global_best,
        root_nodes + total_new_nodes,
        root_pruned + total_new_pruned,
        splits,
    )
}

#[test]
fn no_split_before_start_after_exhaustion_or_when_infeasible() {
    let problem = mixed_problem();
    let mut engine = Engine::new(&problem).expect("engine");
    let before = engine.checkpoint().expect("before");
    assert_eq!(engine.split().expect("split before start"), None);
    assert_eq!(engine.checkpoint().expect("unchanged"), before);

    // Exhaustion.
    engine.advance(10_000).expect("finish");
    assert!(engine.progress().expect("progress").complete);
    let done = engine.checkpoint().expect("done");
    assert_eq!(engine.split().expect("split after done"), None);
    assert_eq!(engine.checkpoint().expect("unchanged done"), done);

    // Infeasible root pruned immediately.
    let mut inf = Engine::new(&infeasible_problem()).expect("inf");
    inf.advance(1).expect("root");
    assert!(inf.progress().expect("progress").complete);
    assert_eq!(inf.split().expect("split infeasible"), None);
}

#[test]
fn split_and_independently_restored_children_match_serial() {
    for problem in [
        tiny_problem(),
        mixed_problem(),
        negative_tie_problem(),
        symmetric_quota_problem(),
    ] {
        let serial = solve(&problem).expect("solve");
        let (best, _nodes, _pruned, splits) = run_with_recursive_splits(&problem, 1);
        assert!(splits >= 1, "expected at least one split");
        assert_eq!(best, serial.best);
    }
}

#[test]
fn nested_and_repeated_splits_after_partial_advances_match_serial() {
    for step in [1u64, 2, 3, 5] {
        let problem = mixed_problem();
        let serial = solve(&problem).expect("solve");
        let (best, _nodes, _pruned, splits) = run_with_recursive_splits(&problem, step);
        assert!(splits >= 1, "expected splits with step {step}");
        assert_eq!(best, serial.best);
    }
}

#[test]
fn tied_exhaustive_permutations_match_serial_nodes_and_pruned() {
    let problem = tied_asymmetric_problem();
    let serial = solve(&problem).expect("solve");
    let (best, nodes, pruned, splits) = run_with_recursive_splits(&problem, 2);
    assert!(splits >= 4, "expected multiple nested splits, got {splits}");
    assert_eq!(best, serial.best);
    assert_eq!(nodes, serial.nodes, "combined node count must match serial exactly");
    assert_eq!(pruned, serial.pruned, "combined pruned count must match serial exactly");
}

#[test]
fn negative_ties_and_symmetry_keep_stable_winner_and_exact_counts() {
    let neg = negative_tie_problem();
    let serial_neg = solve(&neg).expect("solve");
    assert_eq!(
        serial_neg.best.as_ref().expect("best").ids,
        vec![2, 4, 5],
        "lexicographically smallest IDs must win negative ties"
    );
    let (best_neg, nodes_neg, pruned_neg, splits_neg) = run_with_recursive_splits(&neg, 1);
    assert!(splits_neg >= 2);
    assert_eq!(best_neg, serial_neg.best);
    assert_eq!(nodes_neg, serial_neg.nodes);
    assert_eq!(pruned_neg, serial_neg.pruned);

    let sym = symmetric_quota_problem();
    let serial_sym = solve(&sym).expect("solve");
    let (best_sym, _nodes_sym, _pruned_sym, splits_sym) = run_with_recursive_splits(&sym, 2);
    assert!(splits_sym >= 2);
    assert_eq!(best_sym, serial_sym.best);
}

#[test]
fn sibling_starts_at_zero_counts_and_retains_valid_incumbent() {
    let problem = mixed_problem();
    let optimal = solve(&problem).expect("solve").best.expect("feasible");

    let mut engine = Engine::new(&problem).expect("engine");
    engine.advance(2).expect("advance");
    engine.offer(&optimal).expect("offer");

    let before_prog = engine.progress().expect("before");
    assert!(before_prog.nodes >= 1);
    let before = engine.checkpoint().expect("before ckpt");

    let sibling_bytes = engine.split().expect("split").expect("splittable");
    let retained_bytes = engine.checkpoint().expect("retained ckpt");
    validate_split(&problem, &before, &retained_bytes, &sibling_bytes).expect("valid split");

    let retained_prog = engine.progress().expect("retained");
    assert_eq!(retained_prog.nodes, before_prog.nodes);
    assert_eq!(retained_prog.pruned, before_prog.pruned);
    assert_eq!(retained_prog.best.as_ref(), Some(&optimal));

    let sibling = Engine::restore(&problem, &sibling_bytes).expect("restore sibling");
    let sib_prog = sibling.progress().expect("sibling");
    assert_eq!(sib_prog.nodes, 0);
    assert_eq!(sib_prog.pruned, 0);
    assert_eq!(sib_prog.best.as_ref(), Some(&optimal));
}

#[test]
fn validate_split_rejects_overlap_gap_wrong_problem_and_corruption() {
    let problem = mixed_problem();
    let mut engine = Engine::new(&problem).expect("engine");
    engine.advance(1).expect("root");
    let before = engine.checkpoint().expect("before");
    let sibling = engine.split().expect("split").expect("splittable");
    let retained = engine.checkpoint().expect("retained");
    validate_split(&problem, &before, &retained, &sibling).expect("valid");

    // Overlapping retained edge_end (+1).
    let mut overlap = json_payload(&retained);
    let end = overlap["frames"][0]["edge_end"].as_u64().expect("end");
    overlap["frames"][0]["edge_end"] = serde_json::json!(end + 1);
    assert!(validate_split(&problem, &before, &resign(&overlap), &sibling).is_err());

    // Gapped retained edge_end (-1).
    let mut gap = json_payload(&retained);
    gap["frames"][0]["edge_end"] = serde_json::json!(end - 1);
    assert!(validate_split(&problem, &before, &resign(&gap), &sibling).is_err());

    // Widened sibling range (overlap).
    let mut sib_overlap = json_payload(&sibling);
    let sib_idx = sib_overlap["frames"][0]["edge_idx"].as_u64().expect("idx");
    sib_overlap["frames"][0]["edge_idx"] = serde_json::json!(sib_idx - 1);
    assert!(validate_split(&problem, &before, &retained, &resign(&sib_overlap)).is_err());

    // Tampered incumbent in sibling.
    let mut bad_best = json_payload(&sibling);
    bad_best["best"] = serde_json::Value::Null;
    assert!(validate_split(&problem, &before, &retained, &resign(&bad_best)).is_err());

    // Swapped retained and sibling.
    assert!(validate_split(&problem, &before, &sibling, &retained).is_err());

    // Wrong problem.
    let mut other = problem.clone();
    other.fee_cap += 1;
    assert!(validate_split(&other, &before, &retained, &sibling).is_err());

    // Corruption.
    let mut corrupted = sibling.clone();
    let mid = corrupted.len() / 2;
    corrupted[mid] ^= 0x55;
    assert!(validate_split(&problem, &before, &retained, &corrupted).is_err());
    assert!(validate_split(&problem, &before, &retained, &[]).is_err());

    // Non-splittable before (unstarted).
    let fresh = Engine::new(&problem).expect("fresh").checkpoint().expect("fresh ckpt");
    assert!(validate_split(&problem, &fresh, &retained, &sibling).is_err());
}

#[test]
fn v1_checkpoint_remains_resumable_and_splittable() {
    let problem = mixed_problem();
    let serial = solve(&problem).expect("solve");

    let mut engine = Engine::new(&problem).expect("engine");
    engine.advance(1).expect("root");
    let v2_bytes = engine.checkpoint().expect("v2");

    // Downgrade the serialized payload to legacy v1 format (no edge_end field).
    let mut v1_payload = json_payload(&v2_bytes);
    v1_payload["version"] = serde_json::json!(1);
    for frame in v1_payload["frames"].as_array_mut().expect("frames") {
        frame.as_object_mut().expect("frame obj").remove("edge_end");
    }
    let v1_bytes = resign(&v1_payload);

    // Restore v1 directly and complete.
    let mut resumed = Engine::restore(&problem, &v1_bytes).expect("restore v1");
    resumed.advance(10_000).expect("finish");
    assert_eq!(resumed.progress().expect("progress").best, serial.best);

    // Split a restored v1 checkpoint and validate against the v1 `before` bytes.
    let mut split_engine = Engine::restore(&problem, &v1_bytes).expect("restore v1 for split");
    let sibling = split_engine.split().expect("split").expect("splittable");
    let retained = split_engine.checkpoint().expect("retained");
    assert_eq!(json_payload(&retained)["version"].as_u64(), Some(2));
    assert_eq!(json_payload(&sibling)["version"].as_u64(), Some(2));
    validate_split(&problem, &v1_bytes, &retained, &sibling).expect("validate_split with v1 before");

    let mut sib_engine = Engine::restore(&problem, &sibling).expect("restore sibling");
    split_engine.advance(10_000).expect("finish retained");
    sib_engine.advance(10_000).expect("finish sibling");
    let combined = better_solution(
        &split_engine.progress().expect("ret prog").best,
        &sib_engine.progress().expect("sib prog").best,
    );
    assert_eq!(combined, serial.best);
}

#[test]
fn split_checkpoint_size_scales_with_slots_not_candidates() {
    fn pool_problem(candidate_count: u64) -> Problem {
        let candidates = (1..=candidate_count)
            .map(|id| cand(id, Some(id), Some(1), Some(id % 2 == 0), Some(false), vec![Some(10), Some(10)]))
            .collect();
        Problem {
            slots: 2,
            candidates,
            fee_cap: candidate_count,
            weekly_cap: 100,
            min_club: 0,
            min_association: 0,
        }
    }

    let mut few = Engine::new(&pool_problem(6)).expect("few");
    few.advance(1).expect("start");
    let few_sib = few.split().expect("split").expect("sib");

    let mut many = Engine::new(&pool_problem(120)).expect("many");
    many.advance(1).expect("start");
    let many_sib = many.split().expect("split").expect("sib");

    assert!(
        many_sib.len() < few_sib.len() + 512,
        "sibling checkpoint grew with candidate pool: {} vs {}",
        few_sib.len(),
        many_sib.len()
    );
    assert!(
        many_sib.len() < 4096,
        "sibling checkpoint for 120 candidates should stay compact, got {}",
        many_sib.len()
    );
}
