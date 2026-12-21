use foxy_scout::optimizer::{evaluate, solve, Candidate, Engine, Problem, Solution};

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

/// Six-slot pool mirroring the tiny career used by the exhaustive oracle:
/// 101 GK, 102 CB, 103/104 DM, 105 CM, 106 W, 107 versatile, 108 ST.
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

/// Four slots with quotas, a negative column and tied score columns so the
/// engine must keep equal-score siblings open while resuming.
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

/// Every column is identical and negative: the optimum keeps the lexicographically
/// smallest slot-ordered IDs even though all scores tie.
fn negative_tie_problem() -> Problem {
    Problem {
        slots: 3,
        candidates: vec![
            cand(5, Some(0), Some(0), Some(false), Some(false), vec![Some(-5), Some(-5), Some(-5)]),
            cand(2, Some(0), Some(0), Some(false), Some(false), vec![Some(-5), Some(-5), Some(-5)]),
            cand(9, Some(0), Some(0), Some(false), Some(false), vec![Some(-5), Some(-5), Some(-5)]),
            cand(7, Some(0), Some(0), Some(false), Some(false), vec![Some(-5), Some(-5), Some(-5)]),
        ],
        fee_cap: 0,
        weekly_cap: 0,
        min_club: 0,
        min_association: 0,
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

fn empty_pool_problem() -> Problem {
    Problem {
        slots: 2,
        candidates: vec![],
        fee_cap: 10,
        weekly_cap: 10,
        min_club: 0,
        min_association: 0,
    }
}

fn run_to_completion(problem: &Problem, slice: u64) -> Engine {
    let mut engine = Engine::new(problem).expect("engine");
    let mut guard = 0;
    while !engine.progress().expect("progress").complete {
        engine.advance(slice).expect("advance");
        guard += 1;
        assert!(guard < 100_000, "engine did not terminate");
    }
    engine
}

#[test]
fn single_node_advance_matches_uninterrupted_solve() {
    for problem in [tiny_problem(), mixed_problem(), negative_tie_problem()] {
        let expected = solve(&problem).expect("solve");
        let engine = run_to_completion(&problem, 1);
        let progress = engine.progress().expect("progress");

        assert!(progress.complete);
        assert_eq!(progress.best, expected.best);
        assert_eq!(progress.nodes, expected.nodes);
        assert_eq!(progress.pruned, expected.pruned);
        assert_eq!(
            progress.upper_bound,
            expected.best.as_ref().map(|solution| solution.score)
        );
    }
}

#[test]
fn irregular_slicing_matches_uninterrupted_solve() {
    let slices = [3u64, 1, 0, 2, 7, 0, 1, 4];
    for problem in [tiny_problem(), mixed_problem(), negative_tie_problem()] {
        let expected = solve(&problem).expect("solve");
        let mut engine = Engine::new(&problem).expect("engine");
        let mut index = 0usize;
        let mut guard = 0;
        loop {
            let before = engine.progress().expect("progress").nodes;
            let slice = slices[index % slices.len()];
            let progress = engine.advance(slice).expect("advance");
            assert!(
                progress.nodes - before <= slice,
                "advance({slice}) consumed {} nodes",
                progress.nodes - before
            );
            index += 1;
            guard += 1;
            assert!(guard < 100_000, "engine did not terminate");
            if progress.complete {
                break;
            }
        }

        let progress = engine.progress().expect("progress");
        assert_eq!(progress.best, expected.best);
        assert_eq!(progress.nodes, expected.nodes);
        assert_eq!(progress.pruned, expected.pruned);
    }
}

#[test]
fn zero_node_advance_is_read_only() {
    let problem = mixed_problem();
    let mut engine = Engine::new(&problem).expect("engine");
    let before = engine.progress().expect("progress");
    let after = engine.advance(0).expect("advance");
    assert_eq!(after, before);
    assert_eq!(after.nodes, 0);
    assert!(!after.complete);
    assert_eq!(engine.checkpoint().expect("checkpoint"), engine.checkpoint().expect("checkpoint"));
}

#[test]
fn advance_never_overshoots_its_budget_and_is_stable_after_exhaustion() {
    let problem = tiny_problem();
    let mut engine = Engine::new(&problem).expect("engine");

    let first = engine.advance(1).expect("advance");
    assert_eq!(first.nodes, 1, "root analysis must consume exactly one node");
    assert!(!first.complete);

    let second = engine.advance(2).expect("advance");
    assert!(second.nodes <= 3, "advance(2) overshot: {} nodes", second.nodes);

    let engine = run_to_completion(&problem, 4);
    let terminal = engine.progress().expect("progress");
    assert!(terminal.complete);

    let mut engine = engine;
    for _ in 0..3 {
        let stable = engine.advance(5).expect("advance");
        assert_eq!(stable, terminal);
    }
}

#[test]
fn checkpoint_round_trip_at_every_step_matches_uninterrupted_run() {
    let problem = mixed_problem();
    let expected = solve(&problem).expect("solve");
    let mut engine = Engine::new(&problem).expect("engine");
    let mut guard = 0;

    loop {
        let before = engine.progress().expect("progress");
        let bytes = engine.checkpoint().expect("checkpoint");
        let mut restored = Engine::restore(&problem, &bytes).expect("restore");
        assert_eq!(restored.progress().expect("progress"), before);

        let original = engine.advance(2).expect("advance");
        let resumed = restored.advance(2).expect("advance");
        assert_eq!(resumed, original);

        if original.complete {
            break;
        }

        // Chain through the restored copy so repeated round trips are exercised.
        engine = Engine::restore(&problem, &restored.checkpoint().expect("checkpoint"))
            .expect("restore");
        assert_eq!(
            engine.progress().expect("progress"),
            restored.progress().expect("progress")
        );

        guard += 1;
        assert!(guard < 100_000, "engine did not terminate");
    }

    assert_eq!(engine.progress().expect("progress").best, expected.best);
}

#[test]
fn rejected_checkpoint_is_not_a_reason_to_panic() {
    let problem = mixed_problem();
    let mut engine = Engine::new(&problem).expect("engine");
    engine.advance(2).expect("advance");
    let bytes = engine.checkpoint().expect("checkpoint");

    assert!(Engine::restore(&problem, &[]).is_err());
    assert!(Engine::restore(&problem, b"not a checkpoint").is_err());
    assert!(Engine::restore(&problem, b"{}").is_err());

    let mut truncated = bytes.clone();
    truncated.truncate(bytes.len() / 2);
    assert!(Engine::restore(&problem, &truncated).is_err());

    let mut flipped = bytes.clone();
    let index = flipped.len() / 2;
    flipped[index] ^= 0xff;
    assert!(Engine::restore(&problem, &flipped).is_err());

    let mut envelope: serde_json::Value = serde_json::from_slice(&bytes).expect("envelope");
    let payload = envelope["payload"].as_str().expect("payload").to_string();
    let mut chars: Vec<char> = payload.chars().collect();
    let position = chars.len() / 2;
    chars[position] = if chars[position] == '1' { '2' } else { '1' };
    envelope["payload"] = serde_json::Value::String(chars.into_iter().collect());
    let tampered = serde_json::to_vec(&envelope).expect("tampered");
    assert!(Engine::restore(&problem, &tampered).is_err());
}

#[test]
fn rejects_checkpoint_for_a_different_problem() {
    let problem = mixed_problem();
    let mut engine = Engine::new(&problem).expect("engine");
    engine.advance(3).expect("advance");
    let bytes = engine.checkpoint().expect("checkpoint");

    let mut reordered = problem.clone();
    reordered.candidates.reverse();
    assert!(Engine::restore(&reordered, &bytes).is_err());

    let mut reprice = problem.clone();
    reprice.fee_cap += 1;
    assert!(Engine::restore(&reprice, &bytes).is_err());

    let mut rescored = problem.clone();
    let score = rescored.candidates[0].scores[0].as_mut().expect("score");
    *score += 1;
    assert!(Engine::restore(&rescored, &bytes).is_err());

    let mut reshaped = problem.clone();
    reshaped.slots -= 1;
    for candidate in &mut reshaped.candidates {
        candidate.scores.pop();
    }
    assert!(Engine::restore(&reshaped, &bytes).is_err());
}

#[test]
fn accepts_only_independently_valid_improvements() {
    let problem = tiny_problem();
    let optimal = solve(&problem).expect("solve").best.expect("feasible");

    let mut engine = Engine::new(&problem).expect("engine");
    let before = engine.progress().expect("progress");
    assert!(before.upper_bound.expect("bound") >= optimal.score);

    let improves = engine.offer(&optimal).expect("offer");
    let expected_improves = before.best.as_ref().map_or(true, |best| {
        optimal.score > best.score || (optimal.score == best.score && optimal.ids < best.ids)
    });
    assert_eq!(improves, expected_improves);
    assert_eq!(
        engine.progress().expect("progress").best.as_ref(),
        Some(&optimal)
    );

    // Re-offering the same incumbent is not an improvement.
    assert!(!engine.offer(&optimal).expect("offer"));

    let mut inflated = optimal.clone();
    inflated.fee_cents += 1;
    assert!(engine.offer(&inflated).is_err());

    let mut understated = optimal.clone();
    understated.score -= 1;
    assert!(engine.offer(&understated).is_err());

    let mut wrong_count = optimal.clone();
    wrong_count.club_count += 1;
    assert!(engine.offer(&wrong_count).is_err());

    let mut duplicate = optimal.clone();
    duplicate.ids[1] = duplicate.ids[0];
    assert!(engine.offer(&duplicate).is_err());

    let mut ineligible = optimal.clone();
    ineligible.ids[0] = 999;
    assert!(engine.offer(&ineligible).is_err());

    let mut over_budget = optimal.clone();
    over_budget.fee_cents = problem.fee_cap + 1;
    assert!(engine.offer(&over_budget).is_err());

    // A valid but suboptimal assignment is rejected as a non-improvement.
    let worse = evaluate(&problem, &[101, 102, 104, 107, 106, 108]).expect("valid");
    let improves = engine.offer(&worse).expect("offer");
    assert_eq!(improves, worse.score > optimal.score);
}

#[test]
fn changing_incumbent_updates_progress_and_bound() {
    let problem = tiny_problem();
    let optimal = solve(&problem).expect("solve").best.expect("feasible");

    let mut engine = Engine::new(&problem).expect("engine");
    let first = engine.progress().expect("progress");
    assert!(first.upper_bound.expect("bound") >= optimal.score);

    assert!(engine.offer(&optimal).expect("offer"));
    let second = engine.progress().expect("progress");
    assert_eq!(second.best.as_ref(), Some(&optimal));
    assert!(second.upper_bound.expect("bound") >= optimal.score);
    assert_eq!(second.nodes, first.nodes);

    let finished = run_to_completion(&problem, 3);
    assert_eq!(
        finished.progress().expect("progress").best,
        Some(optimal.clone())
    );
    assert_eq!(
        finished.progress().expect("progress").upper_bound,
        Some(optimal.score)
    );
}

#[test]
fn negative_ties_survive_resume() {
    let problem = negative_tie_problem();
    let expected = solve(&problem).expect("solve").best.expect("feasible");
    assert_eq!(
        expected,
        Solution {
            ids: vec![2, 5, 7],
            score: -15,
            fee_cents: 0,
            weekly_cents: 0,
            club_count: 0,
            association_count: 0,
        }
    );

    let mut engine = Engine::new(&problem).expect("engine");
    for slice in [1u64, 2, 1, 0, 3, 1, 1] {
        let bytes = engine.checkpoint().expect("checkpoint");
        engine = Engine::restore(&problem, &bytes).expect("restore");
        let progress = engine.advance(slice).expect("advance");
        if let Some(bound) = progress.upper_bound {
            assert!(bound >= expected.score, "bound {bound} below optimum");
        }
        if progress.complete {
            break;
        }
    }
    assert_eq!(engine.progress().expect("progress").best, Some(expected));
}

#[test]
fn empty_and_infeasible_problems_report_no_bound_when_complete() {
    for problem in [infeasible_problem(), empty_pool_problem()] {
        let expected = solve(&problem).expect("solve");
        assert_eq!(expected.best, None);

        let mut engine = Engine::new(&problem).expect("engine");
        let progress = engine.advance(1).expect("advance");
        assert!(progress.complete);
        assert_eq!(progress.best, None);
        assert_eq!(progress.upper_bound, None);
        assert_eq!(progress.nodes, expected.nodes);
        assert_eq!(progress.pruned, expected.pruned);

        let bytes = engine.checkpoint().expect("checkpoint");
        let restored = Engine::restore(&problem, &bytes).expect("restore");
        assert_eq!(restored.progress().expect("progress"), progress);
    }
}

#[test]
fn upper_bound_stays_safe_at_every_step() {
    for problem in [tiny_problem(), mixed_problem(), negative_tie_problem()] {
        let expected = solve(&problem).expect("solve");
        let target = expected.best.as_ref().map(|solution| solution.score);

        let mut engine = Engine::new(&problem).expect("engine");
        loop {
            let progress = engine.progress().expect("progress");
            if let Some(target) = target {
                let bound = progress.upper_bound.expect("bound while pending");
                assert!(bound >= target, "bound {bound} below optimum {target}");
            }
            if let Some(best) = &progress.best {
                let bound = progress.upper_bound.expect("bound");
                assert!(bound >= best.score, "bound {bound} below incumbent {}", best.score);
            }
            if progress.complete {
                assert_eq!(progress.upper_bound, target);
                break;
            }
            engine.advance(3).expect("advance");
        }
    }
}

#[test]
fn checkpoint_size_scales_with_slots_not_candidates() {
    fn pool_problem(candidate_count: u64) -> Problem {
        let candidates = (1..=candidate_count)
            .map(|id| {
                cand(
                    id,
                    Some(id),
                    Some(1),
                    Some(id % 2 == 0),
                    Some(false),
                    vec![Some(10), Some(10)],
                )
            })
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

    let mut few = Engine::new(&pool_problem(4)).expect("engine");
    few.advance(1).expect("advance");
    let few_bytes = few.checkpoint().expect("checkpoint");

    let mut many = Engine::new(&pool_problem(80)).expect("engine");
    many.advance(1).expect("advance");
    let many_bytes = many.checkpoint().expect("checkpoint");

    assert!(
        many_bytes.len() < few_bytes.len() + 512,
        "checkpoint grew with the candidate list: {} vs {}",
        few_bytes.len(),
        many_bytes.len()
    );
    assert!(
        many_bytes.len() < 4096,
        "checkpoint for an 80 candidate problem should stay small, got {}",
        many_bytes.len()
    );
}
