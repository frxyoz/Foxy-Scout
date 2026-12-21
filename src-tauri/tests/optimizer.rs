use foxy_scout::optimizer::{evaluate, solve, Candidate, Outcome, Problem, Solution};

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

#[test]
fn enforces_simultaneous_quotas_and_shared_credit() {
    let problem = Problem {
        slots: 2,
        candidates: vec![
            // Dual-trained player satisfies both quotas simultaneously.
            cand(1, Some(100), Some(10), Some(true), Some(true), vec![Some(70), None]),
            // Club-only and association-only players.
            cand(2, Some(100), Some(10), Some(true), Some(false), vec![None, Some(60)]),
            cand(3, Some(100), Some(10), Some(false), Some(true), vec![None, Some(65)]),
            // Non-trained player with highest score for slot 1.
            cand(4, Some(100), Some(10), Some(false), Some(false), vec![None, Some(90)]),
            // Unknown training must not count toward either quota.
            cand(5, Some(100), Some(10), None, None, vec![None, Some(100)]),
        ],
        fee_cap: 200,
        weekly_cap: 20,
        min_club: 1,
        min_association: 1,
    };

    let outcome = solve(&problem).expect("solve ok");
    let sol = outcome.best.expect("feasible via shared credit");
    assert_eq!(sol.ids, vec![1, 5]);
    assert_eq!(sol.score, 170);
    assert_eq!(sol.club_count, 1);
    assert_eq!(sol.association_count, 1);
    assert_eq!(evaluate(&problem, &sol.ids).expect("eval ok"), sol);

    // Requiring 2 club and 2 association is still feasible with two dual-trained players.
    let dual_problem = Problem {
        slots: 2,
        candidates: vec![
            cand(10, Some(0), Some(0), Some(true), Some(true), vec![Some(50), None]),
            cand(11, Some(0), Some(0), Some(true), Some(true), vec![None, Some(50)]),
            cand(12, Some(0), Some(0), Some(true), Some(false), vec![None, Some(99)]),
        ],
        fee_cap: 0,
        weekly_cap: 0,
        min_club: 2,
        min_association: 2,
    };
    let dual_sol = solve(&dual_problem).expect("ok").best.expect("feasible");
    assert_eq!(dual_sol.ids, vec![10, 11]);
    assert_eq!(dual_sol.club_count, 2);
    assert_eq!(dual_sol.association_count, 2);

    // Requiring 2 club and 2 association with only 1 dual-trained and 1 club-only fails.
    let short_problem = Problem {
        slots: 2,
        candidates: vec![
            cand(10, Some(0), Some(0), Some(true), Some(true), vec![Some(50), None]),
            cand(12, Some(0), Some(0), Some(true), Some(false), vec![None, Some(99)]),
        ],
        fee_cap: 0,
        weekly_cap: 0,
        min_club: 2,
        min_association: 2,
    };
    assert_eq!(solve(&short_problem).expect("ok").best, None);
    assert!(evaluate(&short_problem, &[10, 12]).is_err());
}

#[test]
fn preserves_original_slot_order_under_most_constrained_reordering() {
    // Slot 2 is most constrained (1 option), slot 0 has 3 options, slot 1 has 2 options.
    // Tie-breaking must still compare original slot order [slot0, slot1, slot2].
    // With fee_cap = 1, [2, 20, 99] (fee 2) is infeasible, leaving [1, 20, 99] and
    // [2, 1, 99] tied at 110; in original slot order [1, 20, 99] < [2, 1, 99].
    let problem = Problem {
        slots: 3,
        candidates: vec![
            cand(1, Some(0), Some(0), Some(false), Some(false), vec![Some(40), Some(40), None]),
            cand(2, Some(1), Some(0), Some(false), Some(false), vec![Some(60), None, None]),
            cand(20, Some(1), Some(0), Some(false), Some(false), vec![Some(20), Some(60), None]),
            cand(99, Some(0), Some(0), Some(false), Some(false), vec![None, None, Some(10)]),
        ],
        fee_cap: 1,
        weekly_cap: 0,
        min_club: 0,
        min_association: 0,
    };

    let sol = solve(&problem).expect("ok").best.expect("feasible");
    assert_eq!(sol.ids, vec![1, 20, 99]);
    assert_eq!(sol.score, 110);
    assert_eq!(evaluate(&problem, &sol.ids).expect("eval ok"), sol);
}

#[test]
fn breaks_identical_score_column_symmetry_with_ascending_ids() {
    // All 3 slots have identical score columns across 6 players.
    // Exact optimal score is 100+100+100 = 300; smallest lex ids are [1, 2, 3].
    let candidates: Vec<Candidate> = (1..=6)
        .map(|id| {
            cand(
                id,
                Some(10),
                Some(5),
                Some(false),
                Some(false),
                vec![Some(100), Some(100), Some(100)],
            )
        })
        .collect();
    let problem = Problem {
        slots: 3,
        candidates,
        fee_cap: 30,
        weekly_cap: 15,
        min_club: 0,
        min_association: 0,
    };

    let outcome = solve(&problem).expect("ok");
    let sol = outcome.best.as_ref().expect("feasible");
    assert_eq!(sol.ids, vec![1, 2, 3]);
    assert_eq!(sol.score, 300);

    // Reverse input order must give the exact same result and node count.
    let mut reversed = problem.clone();
    reversed.candidates.reverse();
    let rev_outcome = solve(&reversed).expect("ok");
    assert_eq!(rev_outcome, outcome);

    // Non-adjacent identical score columns (slots 0 and 2 identical, slot 1 distinct).
    let non_adjacent = Problem {
        slots: 3,
        candidates: vec![
            cand(5, Some(0), Some(0), Some(false), Some(false), vec![Some(50), Some(10), Some(50)]),
            cand(2, Some(0), Some(0), Some(false), Some(false), vec![Some(50), Some(10), Some(50)]),
            cand(8, Some(0), Some(0), Some(false), Some(false), vec![None, Some(90), None]),
            cand(u64::MAX, Some(0), Some(0), Some(false), Some(false), vec![Some(50), Some(10), Some(50)]),
        ],
        fee_cap: 0,
        weekly_cap: 0,
        min_club: 0,
        min_association: 0,
    };
    let na_sol = solve(&non_adjacent).expect("ok").best.expect("feasible");
    assert_eq!(na_sol.ids, vec![2, 8, 5]);
    assert_eq!(na_sol.score, 190);
}

#[test]
fn handles_u64_max_id_with_symmetry_breaking() {
    let problem = Problem {
        slots: 2,
        candidates: vec![
            cand(u64::MAX, Some(0), Some(0), Some(false), Some(false), vec![Some(10), Some(10)]),
            cand(u64::MAX - 1, Some(0), Some(0), Some(false), Some(false), vec![Some(10), Some(10)]),
        ],
        fee_cap: 0,
        weekly_cap: 0,
        min_club: 0,
        min_association: 0,
    };
    let sol = solve(&problem).expect("ok").best.expect("feasible");
    assert_eq!(sol.ids, vec![u64::MAX - 1, u64::MAX]);
    assert_eq!(sol.score, 20);
}

#[test]
fn excludes_missing_costs_and_none_edges_while_keeping_explicit_zero() {
    let problem = Problem {
        slots: 2,
        candidates: vec![
            cand(1, None, Some(0), Some(true), Some(true), vec![Some(999), Some(999)]),
            cand(2, Some(0), None, Some(true), Some(true), vec![Some(999), Some(999)]),
            cand(3, Some(0), Some(0), Some(false), Some(false), vec![Some(10), None]),
            cand(4, Some(0), Some(0), Some(false), Some(false), vec![None, Some(20)]),
        ],
        fee_cap: 0,
        weekly_cap: 0,
        min_club: 0,
        min_association: 0,
    };

    let sol = solve(&problem).expect("ok").best.expect("feasible");
    assert_eq!(sol.ids, vec![3, 4]);
    assert_eq!(sol.score, 30);
    assert_eq!(sol.fee_cents, 0);
    assert_eq!(sol.weekly_cents, 0);
}

#[test]
fn prevents_cost_and_score_overflow() {
    let fee_overflow = Problem {
        slots: 2,
        candidates: vec![
            cand(1, Some(u64::MAX), Some(0), Some(false), Some(false), vec![Some(10), None]),
            cand(2, Some(1), Some(0), Some(false), Some(false), vec![None, Some(10)]),
        ],
        fee_cap: u64::MAX,
        weekly_cap: 0,
        min_club: 0,
        min_association: 0,
    };
    assert_eq!(solve(&fee_overflow).expect("ok").best, None);
    assert!(evaluate(&fee_overflow, &[1, 2]).is_err());

    let weekly_overflow = Problem {
        slots: 2,
        candidates: vec![
            cand(1, Some(0), Some(u64::MAX), Some(false), Some(false), vec![Some(10), None]),
            cand(2, Some(0), Some(1), Some(false), Some(false), vec![None, Some(10)]),
        ],
        fee_cap: 0,
        weekly_cap: u64::MAX,
        min_club: 0,
        min_association: 0,
    };
    assert_eq!(solve(&weekly_overflow).expect("ok").best, None);
    assert!(evaluate(&weekly_overflow, &[1, 2]).is_err());

    let exact_max = Problem {
        slots: 2,
        candidates: vec![
            cand(1, Some(u64::MAX), Some(u64::MAX), Some(false), Some(false), vec![Some(i32::MAX), None]),
            cand(2, Some(0), Some(0), Some(false), Some(false), vec![None, Some(i32::MAX)]),
        ],
        fee_cap: u64::MAX,
        weekly_cap: u64::MAX,
        min_club: 0,
        min_association: 0,
    };
    let sol = solve(&exact_max).expect("ok").best.expect("feasible");
    assert_eq!(sol.score, i64::from(i32::MAX) * 2);
    assert_eq!(sol.fee_cents, u64::MAX);
    assert_eq!(sol.weekly_cents, u64::MAX);
    assert_eq!(evaluate(&exact_max, &sol.ids).expect("eval ok"), sol);

    let min_scores = Problem {
        slots: 2,
        candidates: vec![
            cand(1, Some(0), Some(0), Some(false), Some(false), vec![Some(i32::MIN), None]),
            cand(2, Some(0), Some(0), Some(false), Some(false), vec![None, Some(i32::MIN)]),
        ],
        fee_cap: 0,
        weekly_cap: 0,
        min_club: 0,
        min_association: 0,
    };
    let min_sol = solve(&min_scores).expect("ok").best.expect("feasible");
    assert_eq!(min_sol.score, i64::from(i32::MIN) * 2);
    assert_eq!(evaluate(&min_scores, &min_sol.ids).expect("eval ok"), min_sol);
}

#[test]
fn rejects_invalid_problems_and_invalid_assignments() {
    let zero_slots = Problem {
        slots: 0,
        candidates: vec![],
        fee_cap: 0,
        weekly_cap: 0,
        min_club: 0,
        min_association: 0,
    };
    assert!(solve(&zero_slots).is_err());
    assert!(evaluate(&zero_slots, &[]).is_err());

    let zero_id = Problem {
        slots: 1,
        candidates: vec![cand(0, Some(0), Some(0), Some(false), Some(false), vec![Some(10)])],
        fee_cap: 0,
        weekly_cap: 0,
        min_club: 0,
        min_association: 0,
    };
    assert!(solve(&zero_id).is_err());
    assert!(evaluate(&zero_id, &[0]).is_err());

    let dup_id = Problem {
        slots: 1,
        candidates: vec![
            cand(7, Some(0), Some(0), Some(false), Some(false), vec![Some(10)]),
            cand(7, Some(0), Some(0), Some(false), Some(false), vec![Some(20)]),
        ],
        fee_cap: 0,
        weekly_cap: 0,
        min_club: 0,
        min_association: 0,
    };
    assert!(solve(&dup_id).is_err());
    assert!(evaluate(&dup_id, &[7]).is_err());

    let wrong_len = Problem {
        slots: 2,
        candidates: vec![cand(1, Some(0), Some(0), Some(false), Some(false), vec![Some(10)])],
        fee_cap: 0,
        weekly_cap: 0,
        min_club: 0,
        min_association: 0,
    };
    assert!(solve(&wrong_len).is_err());
    assert!(evaluate(&wrong_len, &[1, 1]).is_err());

    let valid_problem = Problem {
        slots: 2,
        candidates: vec![
            cand(1, Some(60), Some(20), Some(true), Some(false), vec![Some(80), Some(70)]),
            cand(2, Some(60), Some(20), Some(false), Some(true), vec![None, Some(75)]),
            cand(3, None, Some(10), Some(true), Some(true), vec![Some(90), Some(90)]),
            cand(4, Some(40), Some(30), Some(false), Some(false), vec![Some(50), Some(50)]),
        ],
        fee_cap: 100,
        weekly_cap: 40,
        min_club: 1,
        min_association: 0,
    };

    // Wrong length
    assert!(evaluate(&valid_problem, &[1]).is_err());
    assert!(evaluate(&valid_problem, &[1, 2, 4]).is_err());
    // Zero ID
    assert!(evaluate(&valid_problem, &[0, 2]).is_err());
    // Duplicate ID
    assert!(evaluate(&valid_problem, &[1, 1]).is_err());
    // Unknown ID
    assert!(evaluate(&valid_problem, &[1, 999]).is_err());
    // Missing cost
    assert!(evaluate(&valid_problem, &[3, 2]).is_err());
    // None edge (id 2 ineligible for slot 0)
    assert!(evaluate(&valid_problem, &[2, 1]).is_err());
    // Over fee cap (60 + 60 = 120 > 100)
    assert!(evaluate(&valid_problem, &[1, 2]).is_err());
    // Over weekly cap (20 + 30 = 50 > 40)
    assert!(evaluate(&valid_problem, &[1, 4]).is_err());
    // Short club quota (4 + 2 => 0 club < 1)
    assert!(evaluate(&valid_problem, &[4, 2]).is_err());
}

#[test]
fn prunes_meaningfully_on_larger_exact_instance() {
    // 5 slots, 10 candidates per slot (10^5 naive assignments per permutation,
    // 50 candidates total). With clear best candidates and tight budget, B&B prunes heavily.
    let mut candidates = Vec::new();
    for slot in 0..5usize {
        for rank in 0..10usize {
            let id = (slot as u64) * 100 + (rank as u64) + 1;
            let mut scores = vec![None; 5];
            scores[slot] = Some(100 - (rank as i32) * 5);
            candidates.push(cand(
                id,
                Some(100 + (rank as u64) * 10),
                Some(50 + (rank as u64) * 5),
                Some(rank % 3 == 0),
                Some(rank % 2 == 0),
                scores,
            ));
        }
    }
    let problem = Problem {
        slots: 5,
        candidates,
        fee_cap: 500,
        weekly_cap: 250,
        min_club: 2,
        min_association: 2,
    };

    let outcome = solve(&problem).expect("ok");
    let sol = outcome.best.as_ref().expect("feasible");
    assert_eq!(sol.ids, vec![1, 101, 201, 301, 401]);
    assert_eq!(sol.score, 500);
    assert_eq!(sol.fee_cents, 500);
    assert_eq!(sol.weekly_cents, 250);
    assert_eq!(sol.club_count, 5);
    assert_eq!(sol.association_count, 5);
    assert!(outcome.pruned > 0, "expected pruning on 10^5 search space, got {outcome:?}");
    assert!(
        outcome.nodes < 1_000,
        "expected far fewer than 1000 nodes (10^5 brute force), got {}",
        outcome.nodes
    );
}

#[test]
fn avoids_greedy_trap_and_maximizes_negative_scores() {
    let greedy_trap = Problem {
        slots: 2,
        candidates: vec![
            cand(1, Some(500), Some(100), Some(false), Some(false), vec![Some(100), Some(90)]),
            cand(2, Some(500), Some(100), Some(false), Some(false), vec![Some(80), None]),
            cand(3, Some(500), Some(100), Some(false), Some(false), vec![None, Some(40)]),
        ],
        fee_cap: 1_000,
        weekly_cap: 200,
        min_club: 0,
        min_association: 0,
    };
    let trap_sol = solve(&greedy_trap).expect("ok").best.expect("feasible");
    assert_eq!(trap_sol.ids, vec![2, 1]);
    assert_eq!(trap_sol.score, 170);

    let negatives = Problem {
        slots: 2,
        candidates: vec![
            cand(1, Some(100), Some(10), Some(false), Some(false), vec![Some(-20), None]),
            cand(2, Some(100), Some(10), Some(false), Some(false), vec![Some(-5), None]),
            cand(3, Some(100), Some(10), Some(false), Some(false), vec![None, Some(-15)]),
            cand(4, Some(100), Some(10), Some(false), Some(false), vec![None, Some(-3)]),
        ],
        fee_cap: 200,
        weekly_cap: 20,
        min_club: 0,
        min_association: 0,
    };
    let neg_sol = solve(&negatives).expect("ok").best.expect("feasible");
    assert_eq!(neg_sol.ids, vec![2, 4]);
    assert_eq!(neg_sol.score, -8);
}

#[test]
fn public_types_round_trip_serde_json() {
    let problem = Problem {
        slots: 2,
        candidates: vec![
            cand(1, Some(100), Some(20), Some(true), Some(false), vec![Some(50), None]),
            cand(2, Some(200), Some(30), Some(false), Some(true), vec![None, Some(60)]),
        ],
        fee_cap: 300,
        weekly_cap: 50,
        min_club: 1,
        min_association: 1,
    };
    let p_json = serde_json::to_string(&problem).expect("serialize problem");
    let p_back: Problem = serde_json::from_str(&p_json).expect("deserialize problem");
    assert_eq!(p_back, problem);

    let outcome: Outcome = solve(&problem).expect("ok");
    let o_json = serde_json::to_string(&outcome).expect("serialize outcome");
    let o_back: Outcome = serde_json::from_str(&o_json).expect("deserialize outcome");
    assert_eq!(o_back, outcome);

    let sol: Solution = outcome.best.expect("feasible");
    let s_json = serde_json::to_string(&sol).expect("serialize solution");
    let s_back: Solution = serde_json::from_str(&s_json).expect("deserialize solution");
    assert_eq!(s_back, sol);
}
