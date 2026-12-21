use foxy_scout::optimizer::{evaluate, solve};
use foxy_scout::recruitment::{prepare, Evidence, Prepared, Request, Retained, Training};
use foxy_scout::scouting::{high_press_433, ScoreSpec};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;

const USD_PER_GBP_NUM: u64 = 5;
const USD_PER_GBP_DEN: u64 = 4;

fn gbp_to_usd_cents(gbp: u64) -> u64 {
    gbp.checked_mul(100)
        .and_then(|c| c.checked_mul(USD_PER_GBP_NUM))
        .map(|c| c / USD_PER_GBP_DEN)
        .expect("gbp_to_usd_cents overflow")
}

fn usd_cents_to_json_usd(cents: u64) -> f64 {
    (cents as f64) / 100.0
}

fn full_attrs(base: u8) -> BTreeMap<String, u8> {
    const CODES: &[&str] = &[
        "Consis", "Dirt", "ImpM", "InjP", "Vers", "LF", "RF", "Cor", "Cro", "Dri", "Fin", "FT",
        "FK", "Hea", "LS", "LT", "Mar", "Pas", "PT", "Tac", "Tec", "Agg", "Ant", "Bra", "Com",
        "Con", "Dec", "Det", "Fla", "Lea", "OTB", "Pos", "TW", "Vis", "WR", "Acc", "Agi", "Bal",
        "JR", "NF", "Pac", "Sta", "Str", "1v1", "AA", "CoA", "Comm", "Ecc", "Han", "Kic", "Ref",
        "RO", "TTP", "Thr",
    ];
    CODES.iter().map(|&k| (k.to_string(), base)).collect()
}

/// Builds an enriched player row using real fixture-shaped keys.
fn player_row(
    id: u64,
    pos: &str,
    attr_base: u8,
    fee_usd_cents: Option<u64>,
    weekly_usd_cents: Option<u64>,
    my_club: bool,
    save_local: Option<bool>,
) -> Value {
    let mut obj = Map::new();
    obj.insert("UID".into(), json!(id));
    obj.insert("Name".into(), json!(format!("Player {id}")));
    obj.insert("Age".into(), json!(23));
    obj.insert("MarketValue".into(), json!(10_000_000));
    obj.insert(
        "SaleValue".into(),
        match fee_usd_cents {
            Some(c) => json!(usd_cents_to_json_usd(c)),
            None => Value::Null,
        },
    );
    obj.insert(
        "WeeklyWage".into(),
        match weekly_usd_cents {
            Some(c) => json!(usd_cents_to_json_usd(c)),
            None => Value::Null,
        },
    );
    obj.insert("MyClub".into(), json!(my_club));
    obj.insert(format!("Pos_{pos}"), json!(18));
    for (k, v) in full_attrs(attr_base) {
        obj.insert(k, json!(v));
    }
    obj.insert("home_grown_club_uids".into(), json!([5002]));
    obj.insert("home_grown_nation_ids".into(), json!([5]));
    if let Some(flag) = save_local {
        obj.insert("uid_is_save_local".into(), json!(flag));
    } else {
        obj.insert("uid_is_save_local".into(), Value::Null);
    }
    obj.insert("transfer_value_raw".into(), json!(99_999_999));
    obj.insert("transfer_value_state".into(), json!("ok"));
    obj.insert("Nation".into(), json!("England"));
    Value::Object(obj)
}

fn six_slot_roles() -> Vec<ScoreSpec> {
    let all = high_press_433();
    // GK, DL, DC (BPD), DM, MC (BBM), ST
    vec![
        all[0].clone(),
        all[1].clone(),
        all[2].clone(),
        all[5].clone(),
        all[6].clone(),
        all[10].clone(),
    ]
}

fn evidence(
    id: u64,
    career: &str,
    revision: Option<&str>,
    rule: &str,
    verified: (Option<bool>, Option<bool>),
    manual: (Option<bool>, Option<bool>),
) -> Evidence {
    Evidence {
        career: career.to_string(),
        revision: revision.map(ToString::to_string),
        rule: rule.to_string(),
        id,
        verified: Training {
            club: verified.0,
            association: verified.1,
        },
        manual: Training {
            club: manual.0,
            association: manual.1,
        },
    }
}

fn base_request(roles: Vec<ScoreSpec>) -> Request {
    Request {
        career: "career-alpha".to_string(),
        revision: "rev-2026-08".to_string(),
        rule: "epl-hg-25".to_string(),
        roles,
        fee_cap: gbp_to_usd_cents(150_000_000),      // £150M @ 1.25 = $187.5M
        weekly_cap: gbp_to_usd_cents(1_000_000),   // £1M @ 1.25 = $1.25M
        min_club: 8,
        min_association: 8,
        retained: Retained {
            ids: vec![1001, 1002],
            weekly_cents: Some(gbp_to_usd_cents(800_000)), // £800k @ 1.25 = $1M
            club_count: Some(6),
            association_count: Some(6),
        },
        excluded: vec![2001],
        evidence: Vec::new(),
    }
}

#[test]
fn six_new_slots_exact_limits_quotas_and_end_to_end_solve() {
    let roles = six_slot_roles();
    let positions = ["GK", "DL", "DC", "DM", "MC", "ST"];

    // Exact totals across the 6 optimal signings:
    // Fees: 6 * £25M = £150M = 18_750_000_000 USD cents (exact cap).
    // Weekly: 5 * £30k + 1 * £50k = £200k = 25_000_000 USD cents (exact headroom after £800k retained).
    let mut rows = Vec::new();
    let mut evs = Vec::new();

    // Retained players present in snapshot (should be skipped)
    rows.push(player_row(1001, "GK", 20, Some(0), Some(0), false, Some(false)));
    rows.push(player_row(1002, "ST", 20, Some(0), Some(0), false, Some(false)));
    // MyClub player not in retained.ids (should also be skipped)
    rows.push(player_row(1003, "DM", 20, Some(0), Some(0), true, Some(false)));
    // Explicitly excluded player (should be skipped)
    rows.push(player_row(2001, "MC", 20, Some(0), Some(0), false, Some(false)));

    let expected_ids = vec![10, 20, 30, 40, 50, 60];
    for (idx, (&id, &pos)) in expected_ids.iter().zip(positions.iter()).enumerate() {
        let weekly = if idx == 5 {
            gbp_to_usd_cents(50_000)
        } else {
            gbp_to_usd_cents(30_000)
        };
        let fee = gbp_to_usd_cents(25_000_000);
        rows.push(player_row(id, pos, 15, Some(fee), Some(weekly), false, Some(false)));
        // Only players 10 and 20 are club+association trained (2 needed: 8 - 6 = 2).
        if idx < 2 {
            evs.push(evidence(
                id,
                "career-alpha",
                None, // stable ID allows revision None
                "epl-hg-25",
                (Some(true), Some(true)),
                (None, None),
            ));
        } else {
            evs.push(evidence(
                id,
                "career-alpha",
                Some("rev-2026-08"),
                "epl-hg-25",
                (Some(false), Some(false)),
                (None, None),
            ));
        }
    }

    // Stronger but non-trained alternatives for GK and DL (cannot meet quota of 2).
    rows.push(player_row(
        11,
        "GK",
        19,
        Some(gbp_to_usd_cents(25_000_000)),
        Some(gbp_to_usd_cents(30_000)),
        false,
        Some(false),
    ));
    rows.push(player_row(
        21,
        "DL",
        19,
        Some(gbp_to_usd_cents(25_000_000)),
        Some(gbp_to_usd_cents(30_000)),
        false,
        Some(false),
    ));

    // Also include reverse order check for determinism.
    let mut req = base_request(roles);
    req.evidence = evs;

    let prepared: Prepared = prepare(&rows, &req).expect("prepare ok");
    assert_eq!(prepared.problem.slots, 6);
    assert_eq!(prepared.problem.fee_cap, gbp_to_usd_cents(150_000_000));
    assert_eq!(prepared.problem.weekly_cap, gbp_to_usd_cents(200_000));
    assert_eq!(prepared.problem.min_club, 2);
    assert_eq!(prepared.problem.min_association, 2);
    assert_eq!(prepared.excluded_counts.get("retained"), Some(&2));
    assert_eq!(prepared.excluded_counts.get("my_club"), Some(&1));
    assert_eq!(prepared.excluded_counts.get("excluded"), Some(&1));
    assert!(prepared.manual_ids.is_empty());

    // IDs in prepared problem must be strictly ascending.
    let cand_ids: Vec<u64> = prepared.problem.candidates.iter().map(|c| c.id).collect();
    let mut sorted_ids = cand_ids.clone();
    sorted_ids.sort_unstable();
    assert_eq!(cand_ids, sorted_ids);

    // Reverse input rows produces identical Prepared output.
    let mut rev_rows = rows.clone();
    rev_rows.reverse();
    let prepared_rev = prepare(&rev_rows, &req).expect("prepare reversed ok");
    assert_eq!(prepared_rev, prepared);

    let outcome = solve(&prepared.problem).expect("solve ok");
    let sol = outcome.best.expect("feasible at exact caps");
    assert_eq!(sol.ids, expected_ids);
    assert_eq!(sol.fee_cents, gbp_to_usd_cents(150_000_000));
    assert_eq!(sol.weekly_cents, gbp_to_usd_cents(200_000));
    assert_eq!(sol.club_count, 2);
    assert_eq!(sol.association_count, 2);
    assert_eq!(evaluate(&prepared.problem, &sol.ids).expect("eval ok"), sol);

    // Round-trip serde on Request and Prepared.
    let req_json = serde_json::to_string(&req).expect("serialize request");
    let req_back: Request = serde_json::from_str(&req_json).expect("deserialize request");
    assert_eq!(req_back, req);

    let prep_json = serde_json::to_string(&prepared).expect("serialize prepared");
    let prep_back: Prepared = serde_json::from_str(&prep_json).expect("deserialize prepared");
    assert_eq!(prep_back, prepared);

    // One cent insufficient on fee_cap makes problem infeasible.
    let mut tight_fee = req.clone();
    tight_fee.fee_cap -= 1;
    let prep_fee = prepare(&rows, &tight_fee).expect("prepare tight fee");
    assert_eq!(solve(&prep_fee.problem).expect("solve tight fee").best, None);

    // One cent insufficient on weekly_cap makes problem infeasible.
    let mut tight_wage = req;
    tight_wage.weekly_cap -= 1;
    let prep_wage = prepare(&rows, &tight_wage).expect("prepare tight wage");
    assert_eq!(solve(&prep_wage.problem).expect("solve tight wage").best, None);
}

#[test]
fn retained_payroll_headroom_zero_totals_missing_totals_and_quota_floor() {
    let roles = vec![six_slot_roles()[0].clone()]; // 1 GK slot
    let rows = vec![player_row(1, "GK", 14, Some(0), Some(0), false, Some(false))];

    // Negative payroll headroom rejected.
    let mut neg = base_request(roles.clone());
    neg.weekly_cap = 100;
    neg.retained.weekly_cents = Some(101);
    assert!(prepare(&rows, &neg).is_err());

    // Missing retained totals rejected (never silently assumed zero).
    let mut missing_wage = base_request(roles.clone());
    missing_wage.retained.weekly_cents = None;
    assert!(prepare(&rows, &missing_wage).is_err());

    let mut missing_club = base_request(roles.clone());
    missing_club.retained.club_count = None;
    assert!(prepare(&rows, &missing_club).is_err());

    let mut missing_assoc = base_request(roles.clone());
    missing_assoc.retained.association_count = None;
    assert!(prepare(&rows, &missing_assoc).is_err());

    // Explicit zero totals allowed; retained count >= min floors remaining quota at zero.
    let mut zeros = base_request(roles);
    zeros.fee_cap = 0;
    zeros.weekly_cap = 0;
    zeros.min_club = 2;
    zeros.min_association = 2;
    zeros.retained = Retained {
        ids: vec![],
        weekly_cents: Some(0),
        club_count: Some(5),
        association_count: Some(2),
    };
    let prepared = prepare(&rows, &zeros).expect("explicit zero allowed");
    assert_eq!(prepared.problem.weekly_cap, 0);
    assert_eq!(prepared.problem.min_club, 0);
    assert_eq!(prepared.problem.min_association, 0);
    let sol = solve(&prepared.problem).expect("solve ok").best.expect("feasible");
    assert_eq!(sol.ids, vec![1]);
    assert_eq!(sol.fee_cents, 0);
    assert_eq!(sol.weekly_cents, 0);
}

#[test]
fn evidence_manual_override_reset_scope_isolation_and_provenance() {
    let roles = vec![six_slot_roles()[0].clone()]; // 1 GK slot
    let rows = vec![
        // 1: stable ID, verified=(true, true), manual=(false, None) -> (false, true), manual_id
        player_row(1, "GK", 14, Some(100), Some(10), false, Some(false)),
        // 2: stable ID, verified=(true, false), manual=(None, None) -> reset falls back to verified
        player_row(2, "GK", 14, Some(100), Some(10), false, Some(false)),
        // 3: stable ID, only unrelated career/rule evidence -> unknown (None, None)
        player_row(3, "GK", 14, Some(100), Some(10), false, Some(false)),
        // 4: save-local ID with stale revision mismatch -> unknown (None, None)
        player_row(4, "GK", 14, Some(100), Some(10), false, Some(true)),
        // 5: save-local ID with revision None -> exact revision required, so unknown (None, None)
        player_row(5, "GK", 14, Some(100), Some(10), false, Some(true)),
        // 6: unknown provenance (save_local None) with revision None -> unknown (None, None)
        player_row(6, "GK", 14, Some(100), Some(10), false, None),
        // 7: save-local ID with exact matching revision -> accepted
        player_row(7, "GK", 14, Some(100), Some(10), false, Some(true)),
        // 8: stable ID with no evidence at all (has home_grown_club_uids=[5002], nation=[5]) -> unknown
        player_row(8, "GK", 14, Some(100), Some(10), false, Some(false)),
    ];

    let mut req = base_request(roles);
    req.min_club = 1;
    req.min_association = 0;
    req.retained = Retained {
        ids: vec![],
        weekly_cents: Some(0),
        club_count: Some(0),
        association_count: Some(0),
    };
    req.excluded = vec![];
    req.evidence = vec![
        evidence(
            1,
            "career-alpha",
            None,
            "epl-hg-25",
            (Some(true), Some(true)),
            (Some(false), None),
        ),
        evidence(
            2,
            "career-alpha",
            Some("rev-2026-08"),
            "epl-hg-25",
            (Some(true), Some(false)),
            (None, None),
        ),
        evidence(
            3,
            "other-career",
            Some("rev-2026-08"),
            "epl-hg-25",
            (Some(true), Some(true)),
            (Some(true), Some(true)),
        ),
        evidence(
            3,
            "career-alpha",
            Some("rev-2026-08"),
            "uefa-hg-a",
            (Some(true), Some(true)),
            (None, None),
        ),
        evidence(
            4,
            "career-alpha",
            Some("stale-rev"),
            "epl-hg-25",
            (Some(true), Some(true)),
            (Some(true), Some(true)),
        ),
        evidence(
            5,
            "career-alpha",
            None,
            "epl-hg-25",
            (Some(true), Some(true)),
            (None, None),
        ),
        evidence(
            6,
            "career-alpha",
            None,
            "epl-hg-25",
            (Some(true), Some(true)),
            (None, None),
        ),
        evidence(
            7,
            "career-alpha",
            Some("rev-2026-08"),
            "epl-hg-25",
            (Some(false), Some(true)),
            (Some(true), None),
        ),
    ];

    let prepared = prepare(&rows, &req).expect("prepare ok");
    assert_eq!(
        prepared.training.get(&1),
        Some(&Training {
            club: Some(false),
            association: Some(true),
        })
    );
    assert_eq!(
        prepared.training.get(&2),
        Some(&Training {
            club: Some(true),
            association: Some(false),
        })
    );
    for unknown_id in [3, 4, 5, 6, 8] {
        assert_eq!(
            prepared.training.get(&unknown_id),
            Some(&Training {
                club: None,
                association: None,
            }),
            "player {unknown_id} training must remain unknown"
        );
    }
    assert_eq!(
        prepared.training.get(&7),
        Some(&Training {
            club: Some(true),
            association: Some(true),
        })
    );
    assert_eq!(prepared.manual_ids, vec![1, 7]);

    // Solver requires 1 club-trained: candidates 2 and 7 qualify; tie breaks by smallest ID (2).
    let sol = solve(&prepared.problem).expect("solve ok").best.expect("feasible");
    assert_eq!(sol.ids, vec![2]);
    assert_eq!(evaluate(&prepared.problem, &sol.ids).expect("eval ok"), sol);
}

#[test]
fn counts_malformed_missing_costs_and_no_eligible_role_separately() {
    let roles = vec![six_slot_roles()[0].clone()]; // 1 GK slot
    let mut bad_money = player_row(102, "GK", 14, Some(100), Some(10), false, Some(false));
    bad_money["SaleValue"] = json!(-5);

    let mut bad_myclub = player_row(103, "GK", 14, Some(100), Some(10), false, Some(false));
    bad_myclub["MyClub"] = json!("yes");

    let rows = vec![
        // malformed rows
        json!("not-an-object"),
        json!({"UID": 0, "Name": "Zero UID"}),
        bad_money,
        bad_myclub,
        // missing fee
        player_row(201, "GK", 14, None, Some(10), false, Some(false)),
        // missing wage
        player_row(202, "GK", 14, Some(100), None, false, Some(false)),
        // no eligible role (ST instead of GK)
        player_row(301, "ST", 14, Some(100), Some(10), false, Some(false)),
        // retained / my_club / excluded
        player_row(1001, "GK", 14, Some(100), Some(10), false, Some(false)),
        player_row(401, "GK", 14, Some(100), Some(10), true, Some(false)),
        player_row(2001, "GK", 14, Some(100), Some(10), false, Some(false)),
        // valid candidate
        player_row(500, "GK", 14, Some(100), Some(10), false, Some(false)),
    ];

    let req = base_request(roles);
    let prepared = prepare(&rows, &req).expect("prepare ok");
    assert_eq!(prepared.problem.candidates.len(), 1);
    assert_eq!(prepared.problem.candidates[0].id, 500);
    assert_eq!(prepared.excluded_counts.get("malformed"), Some(&4));
    assert_eq!(prepared.excluded_counts.get("missing_fee"), Some(&1));
    assert_eq!(prepared.excluded_counts.get("missing_wage"), Some(&1));
    assert_eq!(prepared.excluded_counts.get("no_eligible_role"), Some(&1));
    assert_eq!(prepared.excluded_counts.get("retained"), Some(&1));
    assert_eq!(prepared.excluded_counts.get("my_club"), Some(&1));
    assert_eq!(prepared.excluded_counts.get("excluded"), Some(&1));
}

#[test]
fn rejects_duplicate_ids_invalid_scope_duplicate_evidence_and_invalid_spec_on_empty_pool() {
    let valid_roles = vec![six_slot_roles()[0].clone()];

    // Empty roles on empty pool.
    let mut no_roles = base_request(vec![]);
    no_roles.roles.clear();
    assert!(prepare(&[], &no_roles).is_err());

    // Invalid spec on empty pool.
    let mut bad_spec = valid_roles[0].clone();
    bad_spec.version = 99;
    assert!(prepare(&[], &base_request(vec![bad_spec])).is_err());

    // Valid spec on empty pool succeeds with zero candidates.
    let empty_ok = prepare(&[], &base_request(valid_roles.clone())).expect("empty pool valid");
    assert!(empty_ok.problem.candidates.is_empty());
    assert_eq!(solve(&empty_ok.problem).expect("solve ok").best, None);

    // Blank request scope rejected.
    let mut blank_career = base_request(valid_roles.clone());
    blank_career.career = "   ".to_string();
    assert!(prepare(&[], &blank_career).is_err());

    let mut blank_rev = base_request(valid_roles.clone());
    blank_rev.revision = "".to_string();
    assert!(prepare(&[], &blank_rev).is_err());

    let mut blank_rule = base_request(valid_roles.clone());
    blank_rule.rule = "\t".to_string();
    assert!(prepare(&[], &blank_rule).is_err());

    // Ambiguous duplicate positive candidate IDs rejected (even if one is MyClub/retained).
    let dup_rows = vec![
        player_row(42, "GK", 14, Some(100), Some(10), false, Some(false)),
        player_row(42, "GK", 15, Some(100), Some(10), true, Some(false)),
    ];
    assert!(prepare(&dup_rows, &base_request(valid_roles.clone())).is_err());

    // Invalid evidence scope rejected even when career/rule don't match.
    let mut bad_ev_career = base_request(valid_roles.clone());
    bad_ev_career.evidence.push(evidence(
        1,
        " ",
        Some("rev-2026-08"),
        "epl-hg-25",
        (Some(true), Some(true)),
        (None, None),
    ));
    assert!(prepare(&[], &bad_ev_career).is_err());

    let mut bad_ev_rule = base_request(valid_roles.clone());
    bad_ev_rule.evidence.push(evidence(
        1,
        "other",
        Some("rev-2026-08"),
        "",
        (Some(true), Some(true)),
        (None, None),
    ));
    assert!(prepare(&[], &bad_ev_rule).is_err());

    let mut bad_ev_rev = base_request(valid_roles.clone());
    bad_ev_rev.evidence.push(evidence(
        1,
        "career-alpha",
        Some("   "),
        "epl-hg-25",
        (Some(true), Some(true)),
        (None, None),
    ));
    assert!(prepare(&[], &bad_ev_rev).is_err());

    let mut bad_ev_id = base_request(valid_roles.clone());
    bad_ev_id.evidence.push(evidence(
        0,
        "career-alpha",
        Some("rev-2026-08"),
        "epl-hg-25",
        (Some(true), Some(true)),
        (None, None),
    ));
    assert!(prepare(&[], &bad_ev_id).is_err());

    // Duplicate applicable evidence keys rejected (both exact, both None, or mixed None + exact).
    let mut dup_exact = base_request(valid_roles.clone());
    dup_exact.evidence = vec![
        evidence(
            1,
            "career-alpha",
            Some("rev-2026-08"),
            "epl-hg-25",
            (Some(true), Some(false)),
            (None, None),
        ),
        evidence(
            1,
            "career-alpha",
            Some("rev-2026-08"),
            "epl-hg-25",
            (Some(false), Some(true)),
            (None, None),
        ),
    ];
    assert!(prepare(&[], &dup_exact).is_err());

    let mut dup_none = base_request(valid_roles.clone());
    dup_none.evidence = vec![
        evidence(
            1,
            "career-alpha",
            None,
            "epl-hg-25",
            (Some(true), Some(false)),
            (None, None),
        ),
        evidence(
            1,
            "career-alpha",
            None,
            "epl-hg-25",
            (Some(false), Some(true)),
            (None, None),
        ),
    ];
    assert!(prepare(&[], &dup_none).is_err());

    let mut dup_mixed = base_request(valid_roles);
    dup_mixed.evidence = vec![
        evidence(
            1,
            "career-alpha",
            None,
            "epl-hg-25",
            (Some(true), Some(false)),
            (None, None),
        ),
        evidence(
            1,
            "career-alpha",
            Some("rev-2026-08"),
            "epl-hg-25",
            (Some(false), Some(true)),
            (None, None),
        ),
    ];
    assert!(prepare(&[], &dup_mixed).is_err());
}
