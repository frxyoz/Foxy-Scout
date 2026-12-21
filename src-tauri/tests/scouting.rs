use foxy_scout::scouting::{high_press_433, project, score, Breakdown, ScoreSpec, ScoutPlayer};
use serde_json::{json, Map, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    sync::OnceLock,
};

fn isolate_cache() {
    static CACHE: OnceLock<PathBuf> = OnceLock::new();
    let _ = CACHE.get_or_init(|| {
        let dir = tempfile::tempdir().unwrap().keep();
        std::env::set_var("FSS_CACHE_DIR", &dir);
        dir
    });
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

fn sample_row(id: u64) -> Value {
    let mut obj = Map::new();
    obj.insert("UID".into(), json!(id));
    obj.insert("Name".into(), json!("Alex Press"));
    obj.insert("Age".into(), json!(22));
    obj.insert("MarketValue".into(), json!(12_500_000));
    obj.insert("SaleValue".into(), json!(15_000_000));
    obj.insert("WeeklyWage".into(), json!(2025.8269));
    obj.insert("Pos_DM".into(), json!(18));
    obj.insert("Pos_MC".into(), json!(15));
    obj.insert("Pos_GK".into(), json!(1));
    for (k, v) in full_attrs(12) {
        obj.insert(k, json!(v));
    }
    obj.insert("WR".into(), json!(18));
    obj.insert("Sta".into(), json!(17));
    obj.insert("TW".into(), json!(16));
    obj.insert("home_grown_club_uids".into(), json!([5002]));
    obj.insert("home_grown_nation_ids".into(), json!([5]));
    obj.insert("uid_is_save_local".into(), json!(false));
    obj.insert("transfer_value_raw".into(), json!(99_999_999));
    obj.insert("transfer_value_state".into(), json!("ok"));
    obj.insert("Nation".into(), json!("England"));
    Value::Object(obj)
}

#[test]
fn project_maps_fields_rounds_cents_and_ignores_raw_transfer_value() {
    let row = sample_row(900002);
    let p: ScoutPlayer = project(&row).unwrap();
    assert_eq!(p.id, 900002);
    assert_eq!(p.name, "Alex Press");
    assert_eq!(p.age, Some(22));
    assert_eq!(p.market_cents, Some(1_250_000_000));
    assert_eq!(p.fee_cents, Some(1_500_000_000));
    assert_eq!(p.weekly_cents, Some(202_583));
    assert_eq!(p.positions.get("DM"), Some(&18));
    assert_eq!(p.positions.get("MC"), Some(&15));
    assert_eq!(p.positions.get("GK"), Some(&1));
    assert_eq!(p.attributes.get("WR"), Some(&18));
    assert_eq!(p.attributes.get("Sta"), Some(&17));
    assert_eq!(p.attributes.get("TW"), Some(&16));
    assert_eq!(p.trained_clubs, Some(vec![5002]));
    assert_eq!(p.trained_nations, Some(vec![5]));
    assert_eq!(p.save_local, Some(false));

    // Roundtrip serde check
    let encoded = serde_json::to_string(&p).unwrap();
    let decoded: ScoutPlayer = serde_json::from_str(&encoded).unwrap();
    assert_eq!(decoded, p);
}

#[test]
fn project_preserves_unknowns_and_explicit_zero_distinctly() {
    let unknown_row = json!({
        "UID": 10,
        "Name": "Unknown Kid",
        "Age": null,
        "MarketValue": null,
        "SaleValue": null,
        "WeeklyWage": null,
        "Pos_DM": null,
        "WR": null,
        "home_grown_club_uids": null,
        "home_grown_nation_ids": null,
        "uid_is_save_local": null,
        "transfer_value_raw": 4_500_000,
        "transfer_value_state": "ok",
        "Nation": "England",
    });
    let unknown = project(&unknown_row).unwrap();
    assert_eq!(unknown.age, None);
    assert_eq!(unknown.market_cents, None);
    assert_eq!(unknown.fee_cents, None);
    assert_eq!(unknown.weekly_cents, None);
    assert!(!unknown.positions.contains_key("DM"));
    assert!(!unknown.attributes.contains_key("WR"));
    assert_eq!(unknown.trained_clubs, None);
    assert_eq!(unknown.trained_nations, None);
    assert_eq!(unknown.save_local, None);

    let zero_row = json!({
        "UID": 11,
        "Name": "Free Agent",
        "Age": 0,
        "MarketValue": 0,
        "SaleValue": 0,
        "WeeklyWage": 0.0,
        "home_grown_club_uids": [],
        "home_grown_nation_ids": [],
        "uid_is_save_local": true,
    });
    let zero = project(&zero_row).unwrap();
    assert_eq!(zero.age, Some(0));
    assert_eq!(zero.market_cents, Some(0));
    assert_eq!(zero.fee_cents, Some(0));
    assert_eq!(zero.weekly_cents, Some(0));
    assert_eq!(zero.trained_clubs, Some(vec![]));
    assert_eq!(zero.trained_nations, Some(vec![]));
    assert_eq!(zero.save_local, Some(true));
}

#[test]
fn project_rejects_invalid_ids_money_overflow_and_bad_evidence() {
    for bad_uid in [
        json!(null),
        json!(0),
        json!(-1),
        json!("900002"),
        json!(12.5),
        json!(true),
    ] {
        let mut row = sample_row(1);
        row["UID"] = bad_uid;
        assert!(project(&row).is_err());
    }

    assert!(project(&json!({"Name": "No UID"})).is_err());
    assert!(project(&json!(["not", "object"])).is_err());

    for bad_money in [json!(-1), json!(-0.5), json!("100"), json!(true)] {
        let mut row = sample_row(2);
        row["MarketValue"] = bad_money.clone();
        assert!(project(&row).is_err());
        let mut row = sample_row(2);
        row["SaleValue"] = bad_money.clone();
        assert!(project(&row).is_err());
        let mut row = sample_row(2);
        row["WeeklyWage"] = bad_money;
        assert!(project(&row).is_err());
    }

    // u64::MAX * 100 must fail checked multiplication instead of saturating/wrapping.
    let mut overflow = sample_row(3);
    overflow["MarketValue"] = json!(u64::MAX);
    assert!(project(&overflow).is_err());

    let mut overflow_float = sample_row(4);
    overflow_float["WeeklyWage"] = json!(1e30);
    assert!(project(&overflow_float).is_err());

    // Invalid homegrown list items (bool, 0, negative, null, string).
    for bad_list in [
        json!([0]),
        json!([-5]),
        json!([true]),
        json!([null]),
        json!(["5002"]),
        json!(5002),
    ] {
        let mut row = sample_row(5);
        row["home_grown_club_uids"] = bad_list.clone();
        assert!(project(&row).is_err());
        let mut row = sample_row(5);
        row["home_grown_nation_ids"] = bad_list;
        assert!(project(&row).is_err());
    }

    // Unknown/bad save_local type.
    let mut row = sample_row(6);
    row["uid_is_save_local"] = json!("false");
    assert!(project(&row).is_err());
}

#[test]
fn score_supports_custom_negative_weights_and_auditable_component_sums() {
    let player = project(&sample_row(20)).unwrap();
    let mut weights = BTreeMap::new();
    weights.insert("WR".into(), 20);
    weights.insert("Sta".into(), 10);
    weights.insert("Agg".into(), -5);
    weights.insert("Fin".into(), 0); // zero weight allowed when paired with nonzero

    let spec = ScoreSpec {
        version: 1,
        position: "DM".into(),
        min_familiarity: 15,
        weights,
    };

    let breakdown: Breakdown = score(&player, &spec).unwrap().unwrap();
    assert_eq!(breakdown.components.get("WR"), Some(&(18 * 20)));
    assert_eq!(breakdown.components.get("Sta"), Some(&(17 * 10)));
    assert_eq!(breakdown.components.get("Agg"), Some(&(12 * -5)));
    assert_eq!(breakdown.score, 18 * 20 + 17 * 10 - 12 * 5);
    assert_eq!(breakdown.components.values().sum::<i32>(), breakdown.score);

    // Zero-weight attribute being missing must not produce None.
    let mut missing_zero = player.clone();
    missing_zero.attributes.remove("Fin");
    let breakdown2 = score(&missing_zero, &spec).unwrap().unwrap();
    assert_eq!(breakdown2.score, breakdown.score);
}

#[test]
fn score_returns_none_for_missing_nonzero_attribute_or_ineligible_position() {
    let player = project(&sample_row(30)).unwrap();
    let mut weights = BTreeMap::new();
    weights.insert("WR".into(), 10);
    weights.insert("Sta".into(), 10);

    // Missing nonzero-weight attribute -> None
    let mut missing_attr = player.clone();
    missing_attr.attributes.remove("Sta");
    let spec = ScoreSpec {
        version: 1,
        position: "DM".into(),
        min_familiarity: 15,
        weights: weights.clone(),
    };
    assert_eq!(score(&missing_attr, &spec).unwrap(), None);

    // Position familiarity below threshold -> None; equal to threshold -> Some
    let threshold_19 = ScoreSpec {
        min_familiarity: 19,
        ..spec.clone()
    };
    assert_eq!(score(&player, &threshold_19).unwrap(), None);

    let threshold_18 = ScoreSpec {
        min_familiarity: 18,
        ..spec.clone()
    };
    assert!(score(&player, &threshold_18).unwrap().is_some());

    // Missing position -> None
    let mut missing_pos = player;
    missing_pos.positions.remove("DM");
    assert_eq!(score(&missing_pos, &spec).unwrap(), None);
}

#[test]
fn score_rejects_invalid_specs() {
    let player = project(&sample_row(40)).unwrap();
    let valid_weights: BTreeMap<String, i16> = [("WR".into(), 10)].into_iter().collect();

    // Version != 1
    assert!(score(
        &player,
        &ScoreSpec {
            version: 2,
            position: "DM".into(),
            min_familiarity: 15,
            weights: valid_weights.clone(),
        }
    )
    .is_err());

    // Invalid position
    assert!(score(
        &player,
        &ScoreSpec {
            version: 1,
            position: "CB".into(),
            min_familiarity: 15,
            weights: valid_weights.clone(),
        }
    )
    .is_err());

    // Threshold outside 1..=20
    for bad in [0u8, 21u8] {
        assert!(score(
            &player,
            &ScoreSpec {
                version: 1,
                position: "DM".into(),
                min_familiarity: bad,
                weights: valid_weights.clone(),
            }
        )
        .is_err());
    }

    // Unsupported attribute code (including formula/arbitrary strings)
    assert!(score(
        &player,
        &ScoreSpec {
            version: 1,
            position: "DM".into(),
            min_familiarity: 15,
            weights: [("Pace + 1".into(), 10)].into_iter().collect(),
        }
    )
    .is_err());

    // Weights outside -100..=100
    for bad in [-101i16, 101i16] {
        assert!(score(
            &player,
            &ScoreSpec {
                version: 1,
                position: "DM".into(),
                min_familiarity: 15,
                weights: [("WR".into(), bad)].into_iter().collect(),
            }
        )
        .is_err());
    }

    // Empty or all-zero weights
    assert!(score(
        &player,
        &ScoreSpec {
            version: 1,
            position: "DM".into(),
            min_familiarity: 15,
            weights: BTreeMap::new(),
        }
    )
    .is_err());
    assert!(score(
        &player,
        &ScoreSpec {
            version: 1,
            position: "DM".into(),
            min_familiarity: 15,
            weights: [("WR".into(), 0), ("Sta".into(), 0)].into_iter().collect(),
        }
    )
    .is_err());

    // Invalid spec must error even if player is ineligible.
    let mut ineligible = player;
    ineligible.positions.remove("DM");
    assert!(score(
        &ineligible,
        &ScoreSpec {
            version: 9,
            position: "DM".into(),
            min_familiarity: 15,
            weights: valid_weights,
        }
    )
    .is_err());
}

#[test]
fn high_press_433_has_eleven_distinct_role_specs_with_pressing_emphasis() {
    let specs = high_press_433();
    let expected_positions = [
        "GK", "DL", "DC", "DC", "DR", "DM", "MC", "MC", "AML", "AMR", "ST",
    ];
    let actual_positions: Vec<&str> = specs.iter().map(|s| s.position.as_str()).collect();
    assert_eq!(actual_positions, expected_positions);

    let mut seen_weights = BTreeSet::new();
    for spec in &specs {
        assert_eq!(spec.version, 1);
        assert!((1..=20).contains(&spec.min_familiarity));
        assert!(!spec.weights.is_empty());
        assert!(spec.weights.values().any(|&w| w != 0));
        assert!(spec.weights.values().all(|&w| (-100..=100).contains(&w)));
        assert!(
            seen_weights.insert(&spec.weights),
            "slot {} duplicates another slot's weights",
            spec.position
        );

        // Outfield slots emphasize WR, Sta, TW.
        if spec.position != "GK" {
            for attr in ["WR", "Sta", "TW"] {
                let w = spec.weights.get(attr).copied().unwrap_or(0);
                assert!(w > 0, "slot {} must emphasize {attr}", spec.position);
            }
        }

        // Every slot scores a complete matching player validly with consistent component sum.
        let mut row = sample_row(50);
        row[format!("Pos_{}", spec.position)] = json!(spec.min_familiarity);
        let player = project(&row).unwrap();
        let breakdown = score(&player, spec).unwrap().unwrap();
        assert_eq!(breakdown.components.values().sum::<i32>(), breakdown.score);
    }
}

#[test]
fn dm_under_23_below_20m_gbp_at_fixed_rate_excludes_unknowns_and_exact_cap() {
    // Fixed conversion rate: $1.25 / £1 = 5 / 4.
    // Strict comparison: market_usd_cents < £20,000,000 * $1.25 = $25,000,000 = 2_500_000_000 cents.
    const MAX_GBP_CENTS: u128 = 2_000_000_000;
    const RATE_NUM_USD: u128 = 5;
    const RATE_DEN_GBP: u128 = 4;

    let dm_spec = high_press_433()
        .into_iter()
        .find(|s| s.position == "DM")
        .unwrap();

    let mut qualifying = sample_row(101);
    qualifying["Age"] = json!(22);
    qualifying["MarketValue"] = json!(24_999_999.99);
    qualifying["Pos_DM"] = json!(dm_spec.min_familiarity);

    let mut exact_cap = sample_row(102);
    exact_cap["Age"] = json!(22);
    exact_cap["MarketValue"] = json!(25_000_000);
    exact_cap["Pos_DM"] = json!(dm_spec.min_familiarity);

    let mut age_23 = sample_row(103);
    age_23["Age"] = json!(23);
    age_23["MarketValue"] = json!(10_000_000);
    age_23["Pos_DM"] = json!(dm_spec.min_familiarity);

    let mut unknown_market = sample_row(104);
    unknown_market["Age"] = json!(21);
    unknown_market["MarketValue"] = json!(null);
    unknown_market["Pos_DM"] = json!(dm_spec.min_familiarity);

    let mut unknown_age = sample_row(105);
    unknown_age["Age"] = json!(null);
    unknown_age["MarketValue"] = json!(10_000_000);
    unknown_age["Pos_DM"] = json!(dm_spec.min_familiarity);

    let mut low_dm = sample_row(106);
    low_dm["Age"] = json!(21);
    low_dm["MarketValue"] = json!(10_000_000);
    low_dm["Pos_DM"] = json!(dm_spec.min_familiarity - 1);

    let mut zero_market = sample_row(107);
    zero_market["Age"] = json!(21);
    zero_market["MarketValue"] = json!(0);
    zero_market["Pos_DM"] = json!(dm_spec.min_familiarity);

    let candidates: Vec<ScoutPlayer> = [
        qualifying,
        exact_cap,
        age_23,
        unknown_market,
        unknown_age,
        low_dm,
        zero_market,
    ]
    .iter()
    .map(|row| project(row).unwrap())
    .collect();

    let matches: Vec<u64> = candidates
        .iter()
        .filter(|p| p.age.is_some_and(|a| a < 23))
        .filter(|p| {
            p.market_cents
                .is_some_and(|c| u128::from(c) * RATE_DEN_GBP < MAX_GBP_CENTS * RATE_NUM_USD)
        })
        .filter(|p| score(p, &dm_spec).unwrap().is_some())
        .map(|p| p.id)
        .collect();

    assert_eq!(matches, vec![101, 107]);
}

#[test]
fn fm26_synthetic_fixture_projects_and_scores_without_raw_value_assumptions() {
    isolate_cache();
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("../tests/fixtures/fm26-synthetic.fm");
    let snapshot = foxy_scout::storage::load_save(&fixture, false).unwrap();
    let players: Vec<ScoutPlayer> = snapshot
        .players
        .iter()
        .map(|row| project(row).unwrap())
        .collect();

    let p900002 = players
        .iter()
        .find(|p| p.id == 900002)
        .expect("player 900002");
    assert_eq!(p900002.trained_clubs, Some(vec![5002]));
    assert_eq!(p900002.trained_nations, Some(vec![5]));
    assert_eq!(p900002.save_local, Some(false));
    // transfer_value_raw (4_500_000) must not be assumed to be USD MarketValue/SaleValue.
    assert_ne!(p900002.market_cents, Some(450_000_000));

    let dc_spec = high_press_433()
        .into_iter()
        .find(|s| s.position == "DC")
        .unwrap();
    let raw_900002 = snapshot
        .players
        .iter()
        .find(|row| row["UID"] == 900002)
        .unwrap();
    let fam = raw_900002["Pos_DC"].as_u64().unwrap() as u8;
    let mut exact_spec = dc_spec;
    exact_spec.min_familiarity = fam;
    let scored = score(p900002, &exact_spec).unwrap();
    if let Some(breakdown) = scored {
        assert_eq!(breakdown.components.values().sum::<i32>(), breakdown.score);
    }
}
