#[path = "support/careers.rs"]
mod careers;

#[derive(Clone, Debug, PartialEq, Eq)]
struct Candidate {
    id: u64,
    fee: Option<u64>,
    weekly: Option<u64>,
    trained: Option<bool>,
    scores: Vec<Option<i32>>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Solution {
    ids: Vec<u64>,
    score: i64,
}

fn exhaustive(
    pool: &[Candidate],
    slots: usize,
    fees: u64,
    wages: u64,
    quota: usize,
) -> Option<Solution> {
    fn search(
        pool: &[Candidate],
        slot: usize,
        slots: usize,
        fees_cap: u128,
        wages_cap: u128,
        quota: usize,
        chosen_indices: &mut Vec<usize>,
        chosen_ids: &mut Vec<u64>,
        best: &mut Option<Solution>,
    ) {
        if slot == slots {
            let mut total_fee: u128 = 0;
            let mut total_wage: u128 = 0;
            let mut trained_count: usize = 0;
            let mut total_score: i128 = 0;

            for (pos, &idx) in chosen_indices.iter().enumerate() {
                let candidate = &pool[idx];
                let (Some(fee), Some(weekly)) = (candidate.fee, candidate.weekly) else {
                    return;
                };
                let Some(slot_score) = candidate.scores.get(pos).copied().flatten() else {
                    return;
                };
                total_fee = match total_fee.checked_add(u128::from(fee)) {
                    Some(sum) => sum,
                    None => return,
                };
                total_wage = match total_wage.checked_add(u128::from(weekly)) {
                    Some(sum) => sum,
                    None => return,
                };
                if candidate.trained == Some(true) {
                    trained_count += 1;
                }
                total_score += i128::from(slot_score);
            }

            if total_fee > fees_cap || total_wage > wages_cap || trained_count < quota {
                return;
            }
            let Ok(score) = i64::try_from(total_score) else {
                return;
            };
            let is_better = match best {
                None => true,
                Some(current) => {
                    score > current.score || (score == current.score && *chosen_ids < current.ids)
                }
            };
            if is_better {
                *best = Some(Solution {
                    ids: chosen_ids.clone(),
                    score,
                });
            }
            return;
        }

        for (idx, candidate) in pool.iter().enumerate() {
            if candidate.id == 0 || chosen_ids.contains(&candidate.id) {
                continue;
            }
            if candidate.fee.is_none() || candidate.weekly.is_none() {
                continue;
            }
            if candidate.scores.get(slot).copied().flatten().is_none() {
                continue;
            }
            chosen_indices.push(idx);
            chosen_ids.push(candidate.id);
            search(
                pool,
                slot + 1,
                slots,
                fees_cap,
                wages_cap,
                quota,
                chosen_indices,
                chosen_ids,
                best,
            );
            chosen_ids.pop();
            chosen_indices.pop();
        }
    }

    let mut chosen_indices = Vec::with_capacity(slots);
    let mut chosen_ids = Vec::with_capacity(slots);
    let mut best = None;
    search(
        pool,
        0,
        slots,
        u128::from(fees),
        u128::from(wages),
        quota,
        &mut chosen_indices,
        &mut chosen_ids,
        &mut best,
    );
    best
}

fn totals_for(pool: &[Candidate], ids: &[u64]) -> (u128, u128, usize, i64) {
    let mut fee = 0u128;
    let mut weekly = 0u128;
    let mut trained = 0usize;
    let mut score = 0i64;
    for (slot, &id) in ids.iter().enumerate() {
        let candidate = pool.iter().find(|c| c.id == id).expect("id present in pool");
        fee += u128::from(candidate.fee.expect("known fee"));
        weekly += u128::from(candidate.weekly.expect("known wage"));
        if candidate.trained == Some(true) {
            trained += 1;
        }
        score += i64::from(candidate.scores[slot].expect("eligible score"));
    }
    (fee, weekly, trained, score)
}

#[test]
fn tiny_career_matches_hand_computed_winner_and_totals() {
    let pool = careers::tiny_career();
    let sol = exhaustive(&pool, 6, 60_000_000_00, 250_000_00, 2).expect("feasible");

    assert_eq!(sol.ids, vec![101, 102, 104, 107, 106, 108]);
    assert_eq!(sol.score, 504);

    let (fee, weekly, trained, score) = totals_for(&pool, &sol.ids);
    assert_eq!(fee, 60_000_000_00);
    assert_eq!(weekly, 230_000_00);
    assert_eq!(trained, 3);
    assert_eq!(score, 504);

    let one_cent_short = exhaustive(&pool, 6, 59_999_999_99, 250_000_00, 2).expect("fallback");
    assert_eq!(one_cent_short.ids, vec![101, 107, 104, 105, 106, 108]);
    assert_eq!(one_cent_short.score, 502);
    let (fb_fee, fb_weekly, fb_trained, _) = totals_for(&pool, &one_cent_short.ids);
    assert_eq!(fb_fee, 58_000_000_00);
    assert_eq!(fb_weekly, 230_000_00);
    assert_eq!(fb_trained, 3);
}

#[test]
fn solution_is_invariant_to_input_order() {
    let base = careers::tiny_career();
    let expected = exhaustive(&base, 6, 60_000_000_00, 250_000_00, 2);

    let mut reversed = base.clone();
    reversed.reverse();
    assert_eq!(
        exhaustive(&reversed, 6, 60_000_000_00, 250_000_00, 2),
        expected
    );

    let mut rotated = base.clone();
    rotated.rotate_left(3);
    assert_eq!(
        exhaustive(&rotated, 6, 60_000_000_00, 250_000_00, 2),
        expected
    );

    let interleaved = vec![
        base[6].clone(),
        base[2].clone(),
        base[7].clone(),
        base[0].clone(),
        base[4].clone(),
        base[1].clone(),
        base[5].clone(),
        base[3].clone(),
    ];
    assert_eq!(
        exhaustive(&interleaved, 6, 60_000_000_00, 250_000_00, 2),
        expected
    );
}

#[test]
fn avoids_greedy_trap() {
    // Greedy by highest slot score picks id 1 (100) for slot 0 and id 3 (40) for slot 1 (total 140),
    // missing id 2 (80) + id 1 (90) = 170.
    let pool = vec![
        Candidate {
            id: 1,
            fee: Some(500),
            weekly: Some(100),
            trained: Some(false),
            scores: vec![Some(100), Some(90)],
        },
        Candidate {
            id: 2,
            fee: Some(500),
            weekly: Some(100),
            trained: Some(false),
            scores: vec![Some(80), None],
        },
        Candidate {
            id: 3,
            fee: Some(500),
            weekly: Some(100),
            trained: Some(false),
            scores: vec![None, Some(40)],
        },
    ];

    let sol = exhaustive(&pool, 2, 1_000, 200, 0).expect("feasible");
    assert_eq!(
        sol,
        Solution {
            ids: vec![2, 1],
            score: 170,
        }
    );
}

#[test]
fn enforces_exact_fee_and_wage_caps_without_overflow() {
    let pool = vec![
        Candidate {
            id: 1,
            fee: Some(1_000),
            weekly: Some(250),
            trained: Some(false),
            scores: vec![Some(50), None],
        },
        Candidate {
            id: 2,
            fee: Some(2_000),
            weekly: Some(750),
            trained: Some(false),
            scores: vec![None, Some(60)],
        },
    ];

    assert_eq!(
        exhaustive(&pool, 2, 3_000, 1_000, 0),
        Some(Solution {
            ids: vec![1, 2],
            score: 110,
        })
    );
    assert_eq!(exhaustive(&pool, 2, 2_999, 1_000, 0), None);
    assert_eq!(exhaustive(&pool, 2, 3_000, 999, 0), None);

    // u64::MAX + 1 must exceed u64::MAX instead of wrapping to 0.
    let overflow_pool = vec![
        Candidate {
            id: 10,
            fee: Some(u64::MAX),
            weekly: Some(u64::MAX),
            trained: Some(false),
            scores: vec![Some(10), None],
        },
        Candidate {
            id: 11,
            fee: Some(1),
            weekly: Some(1),
            trained: Some(false),
            scores: vec![None, Some(10)],
        },
    ];
    assert_eq!(exhaustive(&overflow_pool, 2, u64::MAX, u64::MAX, 0), None);
}

#[test]
fn maximizes_negative_scores() {
    let pool = vec![
        Candidate {
            id: 1,
            fee: Some(100),
            weekly: Some(10),
            trained: Some(false),
            scores: vec![Some(-20), None],
        },
        Candidate {
            id: 2,
            fee: Some(100),
            weekly: Some(10),
            trained: Some(false),
            scores: vec![Some(-5), None],
        },
        Candidate {
            id: 3,
            fee: Some(100),
            weekly: Some(10),
            trained: Some(false),
            scores: vec![None, Some(-15)],
        },
        Candidate {
            id: 4,
            fee: Some(100),
            weekly: Some(10),
            trained: Some(false),
            scores: vec![None, Some(-3)],
        },
    ];

    assert_eq!(
        exhaustive(&pool, 2, 200, 20, 0),
        Some(Solution {
            ids: vec![2, 4],
            score: -8,
        })
    );
}

#[test]
fn breaks_ties_by_lexicographically_smallest_slot_ordered_ids() {
    let pool = vec![
        Candidate {
            id: 2,
            fee: Some(0),
            weekly: Some(0),
            trained: Some(false),
            scores: vec![Some(50), Some(50)],
        },
        Candidate {
            id: 1,
            fee: Some(0),
            weekly: Some(0),
            trained: Some(false),
            scores: vec![Some(50), Some(50)],
        },
        Candidate {
            id: 20,
            fee: Some(0),
            weekly: Some(0),
            trained: Some(false),
            scores: vec![Some(50), Some(50)],
        },
    ];

    // [1, 2] ties [2, 1], [1, 20], [2, 20], etc. and is lexicographically smallest.
    assert_eq!(
        exhaustive(&pool, 2, 0, 0, 0),
        Some(Solution {
            ids: vec![1, 2],
            score: 100,
        })
    );

    // Confirm slot order matters: with fee cap 1, [2, 20] costs 2 and is infeasible,
    // leaving [1, 20] and [2, 1] tied at 100; [1, 20] wins on slot 0 even though 20 > 1.
    let tied_slot_pool = vec![
        Candidate {
            id: 1,
            fee: Some(0),
            weekly: Some(0),
            trained: Some(false),
            scores: vec![Some(40), Some(40)],
        },
        Candidate {
            id: 2,
            fee: Some(1),
            weekly: Some(0),
            trained: Some(false),
            scores: vec![Some(60), None],
        },
        Candidate {
            id: 20,
            fee: Some(1),
            weekly: Some(0),
            trained: Some(false),
            scores: vec![None, Some(60)],
        },
    ];
    assert_eq!(
        exhaustive(&tied_slot_pool, 2, 1, 0, 0),
        Some(Solution {
            ids: vec![1, 20],
            score: 100,
        })
    );
}

#[test]
fn prevents_duplicate_player_selection() {
    let single_versatile = vec![Candidate {
        id: 7,
        fee: Some(0),
        weekly: Some(0),
        trained: Some(true),
        scores: vec![Some(99), Some(99)],
    }];
    assert_eq!(exhaustive(&single_versatile, 2, 1_000, 1_000, 0), None);

    // Even if the same ID appears twice in the pool, it may only fill one slot.
    let duplicate_id_pool = vec![
        Candidate {
            id: 7,
            fee: Some(0),
            weekly: Some(0),
            trained: Some(true),
            scores: vec![Some(99), Some(99)],
        },
        Candidate {
            id: 7,
            fee: Some(0),
            weekly: Some(0),
            trained: Some(true),
            scores: vec![Some(99), Some(99)],
        },
        Candidate {
            id: 8,
            fee: Some(0),
            weekly: Some(0),
            trained: Some(false),
            scores: vec![None, Some(50)],
        },
    ];
    assert_eq!(
        exhaustive(&duplicate_id_pool, 2, 1_000, 1_000, 0),
        Some(Solution {
            ids: vec![7, 8],
            score: 149,
        })
    );
}

#[test]
fn distinguishes_unknown_values_and_zero_id_from_explicit_zero() {
    let pool = vec![
        Candidate {
            id: 0,
            fee: Some(0),
            weekly: Some(0),
            trained: Some(true),
            scores: vec![Some(1_000)],
        },
        Candidate {
            id: 1,
            fee: None,
            weekly: Some(0),
            trained: Some(true),
            scores: vec![Some(500)],
        },
        Candidate {
            id: 2,
            fee: Some(0),
            weekly: None,
            trained: Some(true),
            scores: vec![Some(400)],
        },
        Candidate {
            id: 3,
            fee: Some(0),
            weekly: Some(0),
            trained: Some(false),
            scores: vec![Some(10)],
        },
    ];

    assert_eq!(
        exhaustive(&pool, 1, 0, 0, 0),
        Some(Solution {
            ids: vec![3],
            score: 10,
        })
    );
}

#[test]
fn rejects_quota_shortfall_and_unknown_training_status() {
    let pool = vec![
        Candidate {
            id: 1,
            fee: Some(0),
            weekly: Some(0),
            trained: Some(true),
            scores: vec![Some(50), None],
        },
        Candidate {
            id: 2,
            fee: Some(0),
            weekly: Some(0),
            trained: None,
            scores: vec![None, Some(90)],
        },
        Candidate {
            id: 3,
            fee: Some(0),
            weekly: Some(0),
            trained: Some(false),
            scores: vec![None, Some(80)],
        },
    ];

    // Only player 1 has Some(true); None and Some(false) cannot satisfy quota 2.
    assert_eq!(exhaustive(&pool, 2, 0, 0, 2), None);
    assert_eq!(
        exhaustive(&pool, 2, 0, 0, 1),
        Some(Solution {
            ids: vec![1, 2],
            score: 140,
        })
    );

    let career = careers::tiny_career();
    assert_eq!(exhaustive(&career, 6, 60_000_000_00, 250_000_00, 4), None);
}

fn to_optimizer_problem(
    pool: &[Candidate],
    slots: usize,
    fees: u64,
    wages: u64,
    quota: usize,
    map_to_association: bool,
) -> foxy_scout::optimizer::Problem {
    let candidates = pool
        .iter()
        .map(|c| foxy_scout::optimizer::Candidate {
            id: c.id,
            fee_cents: c.fee,
            weekly_cents: c.weekly,
            club_trained: if map_to_association { None } else { c.trained },
            association_trained: if map_to_association { c.trained } else { None },
            scores: c.scores.clone(),
        })
        .collect();
    foxy_scout::optimizer::Problem {
        slots,
        candidates,
        fee_cap: fees,
        weekly_cap: wages,
        min_club: if map_to_association { 0 } else { quota },
        min_association: if map_to_association { quota } else { 0 },
    }
}

struct Rng(u64);

impl Rng {
    fn next_u64(&mut self) -> u64 {
        // Deterministic SplitMix64 generator.
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn range_usize(&mut self, upper: usize) -> usize {
        (self.next_u64() as usize) % upper
    }

    fn range_u64(&mut self, upper_inclusive: u64) -> u64 {
        if upper_inclusive == u64::MAX {
            self.next_u64()
        } else {
            self.next_u64() % (upper_inclusive + 1)
        }
    }
}

#[test]
fn optimizer_matches_exhaustive_on_tiny_career() {
    let pool = careers::tiny_career();

    for (fee_cap, expected_ids, expected_score, expected_fee, expected_weekly, expected_trained) in [
        (
            60_000_000_00,
            vec![101, 102, 104, 107, 106, 108],
            504,
            60_000_000_00,
            230_000_00,
            3,
        ),
        (
            59_999_999_99,
            vec![101, 107, 104, 105, 106, 108],
            502,
            58_000_000_00,
            230_000_00,
            3,
        ),
    ] {
        let oracle = exhaustive(&pool, 6, fee_cap, 250_000_00, 2).expect("oracle feasible");
        assert_eq!(oracle.ids, expected_ids);
        assert_eq!(oracle.score, expected_score);

        for map_to_association in [false, true] {
            let problem = to_optimizer_problem(&pool, 6, fee_cap, 250_000_00, 2, map_to_association);
            let outcome = foxy_scout::optimizer::solve(&problem).expect("solve ok");
            let sol = outcome.best.expect("solver feasible");
            assert_eq!(sol.ids, oracle.ids);
            assert_eq!(sol.score, oracle.score);
            assert_eq!(sol.fee_cents, expected_fee);
            assert_eq!(sol.weekly_cents, expected_weekly);
            if map_to_association {
                assert_eq!(sol.club_count, 0);
                assert_eq!(sol.association_count, expected_trained);
            } else {
                assert_eq!(sol.club_count, expected_trained);
                assert_eq!(sol.association_count, 0);
            }
            assert_eq!(
                foxy_scout::optimizer::evaluate(&problem, &sol.ids).expect("evaluate ok"),
                sol
            );
        }
    }

    let infeasible_problem = to_optimizer_problem(&pool, 6, 60_000_000_00, 250_000_00, 4, false);
    assert_eq!(
        exhaustive(&pool, 6, 60_000_000_00, 250_000_00, 4),
        None
    );
    assert_eq!(
        foxy_scout::optimizer::solve(&infeasible_problem)
            .expect("solve ok")
            .best,
        None
    );
}

#[test]
fn optimizer_matches_exhaustive_on_300_seeded_tiny_cases() {
    let mut rng = Rng(0x5a_f0_c1_5c_00_00_2026);
    let mut feasible_count = 0usize;
    let mut infeasible_count = 0usize;
    let mut negative_best_count = 0usize;
    let mut tied_case_count = 0usize;

    for case_idx in 0..300 {
        let slots = 1 + rng.range_usize(4); // 1..=4 slots
        let cand_count = rng.range_usize(7); // 0..=6 candidates (includes empty & short pools)
        let mode = case_idx % 5;
        let map_to_association = (case_idx % 2) == 1;

        let mut pool = Vec::with_capacity(cand_count);
        let mut next_id = 1 + rng.range_u64(5);
        for _ in 0..cand_count {
            let id = next_id;
            next_id += 1 + rng.range_u64(4);

            let fee = match rng.range_usize(10) {
                0 => None,
                1 => Some(0),
                _ => Some(rng.range_u64(15)),
            };
            let weekly = match rng.range_usize(10) {
                0 => None,
                1 => Some(0),
                _ => Some(rng.range_u64(10)),
            };
            let trained = match rng.range_usize(4) {
                0 => None,
                1 => Some(false),
                _ => Some(true),
            };

            let scores: Vec<Option<i32>> = (0..slots)
                .map(|_| match mode {
                    // Tied / identical-column heavy mode
                    0 => match rng.range_usize(5) {
                        0 => None,
                        _ => Some(5 * ((rng.range_usize(3) as i32) - 1)),
                    },
                    // Negative score mode
                    1 => match rng.range_usize(6) {
                        0 => None,
                        _ => Some(-((rng.range_usize(25) + 1) as i32)),
                    },
                    // Versatile mode (few None edges)
                    2 => match rng.range_usize(8) {
                        0 => None,
                        _ => Some((rng.range_usize(21) as i32) - 10),
                    },
                    // Sparse / infeasible-prone mode
                    3 => match rng.range_usize(3) {
                        0 => Some((rng.range_usize(11) as i32) - 3),
                        _ => None,
                    },
                    // Mixed general mode
                    _ => match rng.range_usize(5) {
                        0 => None,
                        _ => Some((rng.range_usize(31) as i32) - 10),
                    },
                })
                .collect();

            pool.push(Candidate {
                id,
                fee,
                weekly,
                trained,
                scores,
            });
        }

        // Occasionally make two slots share identical score columns to stress symmetry breaking.
        if mode == 0 && slots >= 2 && cand_count > 0 {
            let src_slot = 0;
            let dst_slot = slots - 1;
            for c in &mut pool {
                c.scores[dst_slot] = c.scores[src_slot];
            }
            tied_case_count += 1;
        }

        let fee_cap = match mode {
            3 => rng.range_u64(15),
            _ => rng.range_u64(45),
        };
        let weekly_cap = match mode {
            3 => rng.range_u64(10),
            _ => rng.range_u64(30),
        };
        let quota = rng.range_usize(slots + 2);

        let oracle = exhaustive(&pool, slots, fee_cap, weekly_cap, quota);
        let problem =
            to_optimizer_problem(&pool, slots, fee_cap, weekly_cap, quota, map_to_association);
        let outcome = foxy_scout::optimizer::solve(&problem)
            .unwrap_or_else(|e| panic!("case {case_idx} failed unexpectedly: {e}"));

        match (&oracle, &outcome.best) {
            (None, None) => infeasible_count += 1,
            (Some(exp), Some(got)) => {
                feasible_count += 1;
                if exp.score < 0 {
                    negative_best_count += 1;
                }
                assert_eq!(
                    got.ids, exp.ids,
                    "case {case_idx} ids mismatch (slots={slots}, mode={mode}, fee_cap={fee_cap}, weekly_cap={weekly_cap}, quota={quota}, map_assoc={map_to_association}, pool={pool:?})"
                );
                assert_eq!(
                    got.score, exp.score,
                    "case {case_idx} score mismatch (pool={pool:?})"
                );
                let evaluated =
                    foxy_scout::optimizer::evaluate(&problem, &got.ids).expect("valid solution");
                assert_eq!(&evaluated, got, "case {case_idx} evaluate mismatch");
                let (exp_fee, exp_weekly, exp_trained, exp_score) = totals_for(&pool, &exp.ids);
                assert_eq!(u128::from(got.fee_cents), exp_fee);
                assert_eq!(u128::from(got.weekly_cents), exp_weekly);
                assert_eq!(got.score, exp_score);
                if map_to_association {
                    assert_eq!(got.association_count, exp_trained);
                    assert_eq!(got.club_count, 0);
                } else {
                    assert_eq!(got.club_count, exp_trained);
                    assert_eq!(got.association_count, 0);
                }
            }
            _ => panic!(
                "case {case_idx} feasibility mismatch: oracle={oracle:?}, solver={outcome:?}, slots={slots}, fee_cap={fee_cap}, weekly_cap={weekly_cap}, quota={quota}, map_assoc={map_to_association}, pool={pool:?}"
            ),
        }
    }

    assert!(feasible_count >= 50, "expected >= 50 feasible cases, got {feasible_count}");
    assert!(infeasible_count >= 50, "expected >= 50 infeasible cases, got {infeasible_count}");
    assert!(negative_best_count >= 10, "expected >= 10 negative cases, got {negative_best_count}");
    assert!(tied_case_count >= 20, "expected >= 20 tied/symmetric cases, got {tied_case_count}");
}
