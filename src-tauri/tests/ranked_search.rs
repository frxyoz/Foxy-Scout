use foxy_scout::ranked_search::{
    full_scan, merge, query_digest, search_shard, Hit, Query, Ranking, ShardResult,
};
use foxy_scout::scouting::{high_press_433, ScoreSpec, ScoutPlayer};
use std::collections::BTreeMap;

struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed.wrapping_add(0x9E37_79B9_7F4A_7C15))
    }

    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn gen_range(&mut self, upper: u64) -> u64 {
        if upper == 0 {
            0
        } else {
            self.next_u64() % upper
        }
    }

    fn gen_bool(&mut self, num: u64, den: u64) -> bool {
        self.gen_range(den) < num
    }

    fn shuffle<T>(&mut self, items: &mut [T]) {
        for i in (1..items.len()).rev() {
            let j = self.gen_range((i + 1) as u64) as usize;
            items.swap(i, j);
        }
    }
}

fn dm_spec() -> ScoreSpec {
    high_press_433()
        .into_iter()
        .find(|s| s.position == "DM")
        .expect("DM spec in high_press_433")
}

fn simple_spec(pos: &str, min_fam: u8, weights: &[(&str, i16)]) -> ScoreSpec {
    ScoreSpec {
        version: 1,
        position: pos.to_string(),
        min_familiarity: min_fam,
        weights: weights.iter().map(|&(k, v)| (k.to_string(), v)).collect(),
    }
}

fn base_attrs(value: u8) -> BTreeMap<String, u8> {
    const CODES: &[&str] = &[
        "Consis", "Dirt", "ImpM", "InjP", "Vers", "LF", "RF", "Cor", "Cro", "Dri", "Fin", "FT",
        "FK", "Hea", "LS", "LT", "Mar", "Pas", "PT", "Tac", "Tec", "Agg", "Ant", "Bra", "Com",
        "Con", "Dec", "Det", "Fla", "Lea", "OTB", "Pos", "TW", "Vis", "WR", "Acc", "Agi", "Bal",
        "JR", "NF", "Pac", "Sta", "Str", "1v1", "AA", "CoA", "Comm", "Ecc", "Han", "Kic", "Ref",
        "RO", "TTP", "Thr",
    ];
    CODES.iter().map(|&k| (k.to_string(), value)).collect()
}

fn make_player(
    id: u64,
    age: Option<u8>,
    market_cents: Option<u64>,
    weekly_cents: Option<u64>,
    pos: &str,
    fam: Option<u8>,
    attrs: BTreeMap<String, u8>,
) -> ScoutPlayer {
    let mut positions = BTreeMap::new();
    if let Some(f) = fam {
        positions.insert(pos.to_string(), f);
    }
    ScoutPlayer {
        id,
        name: format!("Player {id}"),
        age,
        market_cents,
        fee_cents: None,
        weekly_cents,
        positions,
        attributes: attrs,
        trained_clubs: None,
        trained_nations: None,
        save_local: None,
    }
}

/// Independent reference implementation using naive exhaustive sort.
fn oracle_all_matches(query: &Query, players: &[ScoutPlayer]) -> Vec<Hit> {
    let rate = u128::from(query.usd_per_unit_micros);
    let mut hits = Vec::new();
    for p in players {
        if let Some(limit) = query.age_under {
            match p.age {
                Some(a) if a < limit => {}
                _ => continue,
            }
        }
        if let Some(limit) = query.market_under {
            match p.market_cents {
                Some(c) if u128::from(c) * 1_000_000u128 < u128::from(limit) * rate => {}
                _ => continue,
            }
        }
        if let Some(limit) = query.weekly_at_most {
            match p.weekly_cents {
                Some(c) if u128::from(c) * 1_000_000u128 <= u128::from(limit) * rate => {}
                _ => continue,
            }
        }
        let Some(&fam) = p.positions.get(&query.role.position) else {
            continue;
        };
        if fam < query.role.min_familiarity {
            continue;
        }
        let mut total = 0i32;
        let mut complete = true;
        for (attr, &w) in &query.role.weights {
            if w == 0 {
                continue;
            }
            let Some(&v) = p.attributes.get(attr) else {
                complete = false;
                break;
            };
            total += i32::from(v) * i32::from(w);
        }
        if complete {
            hits.push(Hit {
                id: p.id,
                score: total,
            });
        }
    }
    hits.sort_by(|a, b| b.score.cmp(&a.score).then_with(|| a.id.cmp(&b.id)));
    hits
}

fn base_query() -> Query {
    Query {
        revision: "rev-001".to_string(),
        role: dm_spec(),
        age_under: Some(23),
        market_under: Some(2_000_000_000),
        weekly_at_most: Some(10_000_000),
        usd_per_unit_micros: 1_250_000,
        k: 5,
    }
}

#[test]
fn query_digest_is_deterministic_versioned_sha256_and_field_sensitive() {
    let q = base_query();
    let d1 = query_digest(&q).unwrap();
    let d2 = query_digest(&q).unwrap();
    assert_eq!(d1, d2);
    assert_eq!(d1.len(), 64);
    assert!(d1.chars().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()));

    // Weight insertion order does not affect digest.
    let mut q_reordered = q.clone();
    let mut rev_weights = BTreeMap::new();
    for (k, v) in q.role.weights.iter().rev() {
        rev_weights.insert(k.clone(), *v);
    }
    q_reordered.role.weights = rev_weights;
    assert_eq!(query_digest(&q_reordered).unwrap(), d1);

    // Every single field changes the digest.
    let mut variants = Vec::new();
    let mut v = q.clone();
    v.revision = "rev-002".into();
    variants.push(v);

    let mut v = q.clone();
    v.role.position = "MC".into();
    variants.push(v);

    let mut v = q.clone();
    v.role.min_familiarity = 14;
    variants.push(v);

    let mut v = q.clone();
    v.role.weights.insert("Agg".into(), -5);
    variants.push(v);

    let mut v = q.clone();
    v.age_under = None;
    variants.push(v);

    let mut v = q.clone();
    v.age_under = Some(24);
    variants.push(v);

    let mut v = q.clone();
    v.market_under = None;
    variants.push(v);

    let mut v = q.clone();
    v.market_under = Some(2_000_000_001);
    variants.push(v);

    let mut v = q.clone();
    v.weekly_at_most = None;
    variants.push(v);

    let mut v = q.clone();
    v.weekly_at_most = Some(10_000_001);
    variants.push(v);

    let mut v = q.clone();
    v.usd_per_unit_micros = 1_250_001;
    variants.push(v);

    let mut v = q.clone();
    v.k = 6;
    variants.push(v);

    for variant in variants {
        assert_ne!(query_digest(&variant).unwrap(), d1);
    }
}

#[test]
fn query_validation_rejects_bad_revision_role_rate_and_k() {
    for bad_rev in ["", "   ", "\t\n"] {
        let mut q = base_query();
        q.revision = bad_rev.into();
        assert!(query_digest(&q).is_err());
        assert!(search_shard(&q, 0, &[]).is_err());
        assert!(merge(&q, &[0], &[]).is_err());
        assert!(full_scan(&q, &[]).is_err());
    }

    // Invalid role version.
    let mut bad_role = base_query();
    bad_role.role.version = 2;
    assert!(query_digest(&bad_role).is_err());
    assert!(search_shard(&bad_role, 0, &[]).is_err());
    assert!(merge(&bad_role, &[0], &[]).is_err());
    assert!(full_scan(&bad_role, &[]).is_err());

    // Invalid role position.
    let mut bad_pos = base_query();
    bad_pos.role.position = "CB".into();
    assert!(query_digest(&bad_pos).is_err());

    // Invalid weight range.
    let mut bad_weight = base_query();
    bad_weight.role.weights.insert("WR".into(), 101);
    assert!(query_digest(&bad_weight).is_err());

    // All-zero weights.
    let mut zero_weights = base_query();
    zero_weights.role = simple_spec("DM", 10, &[("WR", 0)]);
    assert!(query_digest(&zero_weights).is_err());

    // Zero exchange rate.
    let mut zero_rate = base_query();
    zero_rate.usd_per_unit_micros = 0;
    assert!(query_digest(&zero_rate).is_err());
    assert!(search_shard(&zero_rate, 0, &[]).is_err());
    assert!(merge(&zero_rate, &[0], &[]).is_err());
    assert!(full_scan(&zero_rate, &[]).is_err());

    // Zero k rejected by query_digest, search_shard, merge; ignored by full_scan.
    let mut zero_k = base_query();
    zero_k.k = 0;
    assert!(query_digest(&zero_k).is_err());
    assert!(search_shard(&zero_k, 0, &[]).is_err());
    assert!(merge(&zero_k, &[0], &[]).is_err());
    assert_eq!(full_scan(&zero_k, &[]).unwrap(), Vec::new());
}

#[test]
fn search_shard_and_full_scan_reject_zero_and_duplicate_ids() {
    let q = base_query();
    let zero_id = make_player(0, Some(20), Some(100), Some(100), "DM", Some(18), base_attrs(12));
    assert!(search_shard(&q, 1, &[zero_id.clone()]).is_err());
    assert!(full_scan(&q, &[zero_id]).is_err());

    // Duplicate non-matching players must still be rejected.
    let p1 = make_player(42, Some(30), None, None, "GK", Some(1), BTreeMap::new());
    let p2 = make_player(42, Some(31), None, None, "GK", Some(1), BTreeMap::new());
    assert!(search_shard(&q, 1, &[p1.clone(), p2.clone()]).is_err());
    assert!(full_scan(&q, &[p1, p2]).is_err());
}

#[test]
fn dm_under_23_below_20m_gbp_exact_threshold_at_125_rate() {
    let q = Query {
        revision: "rev-dm".into(),
        role: dm_spec(),
        age_under: Some(23),
        market_under: Some(2_000_000_000), // £20,000,000.00 in pence
        weekly_at_most: Some(5_000_000),   // £50,000.00 in pence -> $62,500.00 = 6_250_000 cents
        usd_per_unit_micros: 1_250_000,    // $1.25 / £1
        k: 10,
    };

    let attrs_high = base_attrs(15);
    let attrs_low = base_attrs(12);

    let players = vec![
        // Matches: 1 cent below $25M, exact weekly wage $62,500.00, age 22
        make_player(
            101,
            Some(22),
            Some(2_499_999_999),
            Some(6_250_000),
            "DM",
            Some(15),
            attrs_high.clone(),
        ),
        // Excluded: exact $25M market value (strict <)
        make_player(
            102,
            Some(22),
            Some(2_500_000_000),
            Some(1_000_000),
            "DM",
            Some(18),
            attrs_high.clone(),
        ),
        // Excluded: 1 cent above weekly wage cap (inclusive <=)
        make_player(
            103,
            Some(21),
            Some(1_000_000_000),
            Some(6_250_001),
            "DM",
            Some(18),
            attrs_high.clone(),
        ),
        // Excluded: exact age 23 (strict <)
        make_player(
            104,
            Some(23),
            Some(1_000_000_000),
            Some(1_000_000),
            "DM",
            Some(18),
            attrs_high.clone(),
        ),
        // Excluded: unknown age
        make_player(
            105,
            None,
            Some(1_000_000_000),
            Some(1_000_000),
            "DM",
            Some(18),
            attrs_high.clone(),
        ),
        // Excluded: unknown market value
        make_player(
            106,
            Some(20),
            None,
            Some(1_000_000),
            "DM",
            Some(18),
            attrs_high.clone(),
        ),
        // Excluded: unknown weekly wage
        make_player(
            107,
            Some(20),
            Some(1_000_000_000),
            None,
            "DM",
            Some(18),
            attrs_high.clone(),
        ),
        // Excluded: familiarity 14 < 15
        make_player(
            108,
            Some(20),
            Some(1_000_000_000),
            Some(1_000_000),
            "DM",
            Some(14),
            attrs_high.clone(),
        ),
        // Matches: explicit zero market & weekly & age 0
        make_player(
            109,
            Some(0),
            Some(0),
            Some(0),
            "DM",
            Some(15),
            attrs_low.clone(),
        ),
        // Excluded: missing nonzero-weight scoring attribute (WR)
        {
            let mut a = attrs_high.clone();
            a.remove("WR");
            make_player(110, Some(20), Some(100), Some(100), "DM", Some(18), a)
        },
        // Matches: missing non-weighted attribute (Ecc) does not exclude
        {
            let mut a = attrs_low.clone();
            a.remove("Ecc");
            make_player(111, Some(21), Some(100), Some(100), "DM", Some(16), a)
        },
    ];

    let shard = search_shard(&q, 7, &players).unwrap();
    assert_eq!(shard.scanned, 11);
    assert_eq!(shard.matched, 3);
    assert_eq!(
        shard.hits.iter().map(|h| h.id).collect::<Vec<_>>(),
        vec![101, 109, 111]
    );
    assert!(shard.hits[0].score > shard.hits[1].score);
    assert_eq!(shard.hits[1].score, shard.hits[2].score);
    assert_eq!(shard.hits, oracle_all_matches(&q, &players));
}

#[test]
fn non_rounding_cross_product_and_u64_max_extremes() {
    // Market cap in display currency: 3 minor units at 1_234_567 micros = 3_703_701 / 1_000_000 = 3.703701 USD cents.
    // 3 USD cents < 3.703701 USD cents (match); 4 USD cents > 3.703701 (exclude).
    let spec = simple_spec("DM", 10, &[("WR", 10)]);
    let q = Query {
        revision: "rev-frac".into(),
        role: spec.clone(),
        age_under: None,
        market_under: Some(3),
        weekly_at_most: Some(3),
        usd_per_unit_micros: 1_234_567,
        k: 10,
    };
    let mut a = BTreeMap::new();
    a.insert("WR".into(), 10);
    let p_in = make_player(1, None, Some(3), Some(3), "DM", Some(10), a.clone());
    let p_out_m = make_player(2, None, Some(4), Some(3), "DM", Some(10), a.clone());
    let p_out_w = make_player(3, None, Some(3), Some(4), "DM", Some(10), a.clone());
    let res = search_shard(&q, 0, &[p_in, p_out_m, p_out_w]).unwrap();
    assert_eq!(res.hits.iter().map(|h| h.id).collect::<Vec<_>>(), vec![1]);

    // Extreme u64::MAX values must compare cleanly with zero overflow or rounding.
    let q_max = Query {
        revision: "rev-max".into(),
        role: spec.clone(),
        age_under: None,
        market_under: Some(u64::MAX),
        weekly_at_most: Some(u64::MAX),
        usd_per_unit_micros: u64::MAX,
        k: usize::MAX, // Must not preallocate untrusted k!
    };
    let p_max = make_player(
        10,
        None,
        Some(u64::MAX),
        Some(u64::MAX),
        "DM",
        Some(10),
        a.clone(),
    );
    let res_max = search_shard(&q_max, 0, &[p_max]).unwrap();
    // u64::MAX * 1_000_000 < u64::MAX * u64::MAX (strict market_under passes!)
    assert_eq!(res_max.matched, 1);
    assert_eq!(res_max.hits, vec![Hit { id: 10, score: 100 }]);

    // Exact equality at u64::MAX with rate = 1_000_000 (1:1 USD): strict < excludes, inclusive <= includes.
    let q_eq = Query {
        revision: "rev-max-eq".into(),
        role: spec,
        age_under: None,
        market_under: Some(u64::MAX),
        weekly_at_most: Some(u64::MAX),
        usd_per_unit_micros: 1_000_000,
        k: usize::MAX,
    };
    let p_eq = make_player(20, None, Some(u64::MAX), Some(u64::MAX), "DM", Some(10), a.clone());
    let p_below = make_player(
        21,
        None,
        Some(u64::MAX - 1),
        Some(u64::MAX),
        "DM",
        Some(10),
        a,
    );
    let res_eq = search_shard(&q_eq, 0, &[p_eq, p_below]).unwrap();
    assert_eq!(res_eq.hits, vec![Hit { id: 21, score: 100 }]);
    let merged_max = merge(&q_eq, &[0], &[res_eq]).unwrap();
    assert!(merged_max.complete);
    assert_eq!(merged_max.hits, vec![Hit { id: 21, score: 100 }]);
}

#[test]
fn unknown_vs_zero_and_missing_zero_weight_attribute() {
    let spec = simple_spec("DM", 10, &[("WR", 5), ("Fin", 0)]);
    let mut a = BTreeMap::new();
    a.insert("WR".into(), 10);
    // Fin intentionally absent (zero weight).

    let q_zero_caps = Query {
        revision: "rev-zero".into(),
        role: spec,
        age_under: Some(0),
        market_under: Some(0),
        weekly_at_most: Some(0),
        usd_per_unit_micros: 1_000_000,
        k: 5,
    };
    let zero_p = make_player(1, Some(0), Some(0), Some(0), "DM", Some(10), a.clone());
    let none_p = make_player(2, None, None, None, "DM", Some(10), a.clone());
    assert_eq!(full_scan(&q_zero_caps, &[zero_p.clone(), none_p.clone()]).unwrap(), vec![]);

    let q_one_strict = Query {
        age_under: Some(1),
        market_under: Some(1),
        weekly_at_most: Some(0),
        ..q_zero_caps
    };
    assert_eq!(
        full_scan(&q_one_strict, &[zero_p, none_p]).unwrap(),
        vec![Hit { id: 1, score: 50 }]
    );
}

#[test]
fn merge_dedups_identical_retries_handles_missing_and_rejects_invalid_responses() {
    let spec = simple_spec("DM", 10, &[("WR", 10), ("Agg", -10)]);
    let q = Query {
        revision: "rev-m".into(),
        role: spec,
        age_under: None,
        market_under: None,
        weekly_at_most: None,
        usd_per_unit_micros: 1_000_000,
        k: 3,
    };
    let digest = query_digest(&q).unwrap();

    let mk_attrs = |wr: u8, agg: u8| -> BTreeMap<String, u8> {
        [("WR".into(), wr), ("Agg".into(), agg)].into_iter().collect()
    };

    let s0_players = vec![
        make_player(10, None, None, None, "DM", Some(15), mk_attrs(5, 10)), // -50
        make_player(3, None, None, None, "DM", Some(15), mk_attrs(5, 10)),  // -50 (beats 10 on id)
    ];
    let s1_players = vec![
        make_player(20, None, None, None, "DM", Some(15), mk_attrs(10, 5)), // +50
        make_player(7, None, None, None, "DM", Some(15), mk_attrs(2, 10)),  // -80
    ];

    let r0 = search_shard(&q, 0, &s0_players).unwrap();
    let r1 = search_shard(&q, 1, &s1_players).unwrap();

    // Identical retry deduplicated, reversed order.
    let ok = merge(&q, &[2, 0, 1], &[r1.clone(), r0.clone(), r1.clone()]).unwrap();
    assert!(!ok.complete);
    assert_eq!(ok.missing, vec![2]); // sorted ascending
    assert_eq!(ok.scanned, 4);
    assert_eq!(ok.matched, 4);
    assert_eq!(
        ok.hits,
        vec![
            Hit { id: 20, score: 50 },
            Hit { id: 3, score: -50 },
            Hit { id: 10, score: -50 },
        ]
    );

    // Duplicate expected shard rejected.
    assert!(merge(&q, &[0, 0], &[r0.clone()]).is_err());

    // Wrong revision.
    let mut bad = r0.clone();
    bad.revision = "rev-other".into();
    assert!(merge(&q, &[0], &[bad]).is_err());

    // Wrong digest.
    let mut bad = r0.clone();
    bad.query_digest = "0".repeat(64);
    assert!(merge(&q, &[0], &[bad]).is_err());

    // Unexpected shard.
    assert!(merge(&q, &[0], &[r0.clone(), r1.clone()]).is_err());

    // Empty expected with a response -> unexpected shard.
    assert!(merge(&q, &[], &[r0.clone()]).is_err());

    // Empty expected with no responses -> complete, zero totals.
    let empty_ok = merge(&q, &[], &[]).unwrap();
    assert!(empty_ok.complete);
    assert!(empty_ok.missing.is_empty());
    assert!(empty_ok.hits.is_empty());
    assert_eq!(empty_ok.matched, 0);
    assert_eq!(empty_ok.scanned, 0);

    // Out-of-order hits (score ascending).
    let mut bad = r0.clone();
    bad.hits = vec![Hit { id: 3, score: -50 }, Hit { id: 20, score: 50 }];
    assert!(merge(&q, &[0], &[bad]).is_err());

    // Out-of-order tie (id descending).
    let mut bad = r0.clone();
    bad.hits = vec![Hit { id: 10, score: -50 }, Hit { id: 3, score: -50 }];
    assert!(merge(&q, &[0], &[bad]).is_err());

    // Duplicate hit ID within shard response.
    let mut bad = r0.clone();
    bad.hits = vec![Hit { id: 3, score: -50 }, Hit { id: 3, score: -50 }];
    assert!(merge(&q, &[0], &[bad]).is_err());

    // Zero hit ID in shard response.
    let mut bad = ShardResult {
        revision: q.revision.clone(),
        query_digest: digest.clone(),
        shard: 0,
        hits: vec![Hit { id: 0, score: 10 }],
        matched: 1,
        scanned: 1,
    };
    assert!(merge(&q, &[0], &[bad.clone()]).is_err());

    // hits.len() > k.
    bad.hits = vec![
        Hit { id: 1, score: 40 },
        Hit { id: 2, score: 30 },
        Hit { id: 3, score: 20 },
        Hit { id: 4, score: 10 },
    ];
    bad.matched = 4;
    bad.scanned = 4;
    assert!(merge(&q, &[0], &[bad]).is_err());

    // hits.len() > matched.
    let mut bad = r0.clone();
    bad.matched = 1;
    assert!(merge(&q, &[0], &[bad]).is_err());

    // hits.len() < min(k, matched).
    let mut bad = r0.clone();
    bad.matched = 3;
    bad.scanned = 3;
    assert!(merge(&q, &[0], &[bad]).is_err());

    // matched > scanned.
    let mut bad = r0.clone();
    bad.matched = 2;
    bad.scanned = 1;
    assert!(merge(&q, &[0], &[bad]).is_err());

    // Conflicting duplicate shard response.
    let mut conflict = r0.clone();
    conflict.scanned += 1;
    assert!(merge(&q, &[0], &[r0.clone(), conflict]).is_err());

    let mut conflict_hits = r0.clone();
    conflict_hits.hits[0].id = 4;
    assert!(merge(&q, &[0], &[r0.clone(), conflict_hits]).is_err());

    // Cross-shard duplicate hit ID (same score and different score).
    let dup_shard = ShardResult {
        revision: q.revision.clone(),
        query_digest: digest.clone(),
        shard: 1,
        hits: vec![Hit { id: 3, score: -50 }],
        matched: 1,
        scanned: 1,
    };
    assert!(merge(&q, &[0, 1], &[r0.clone(), dup_shard]).is_err());

    let dup_diff_score = ShardResult {
        revision: q.revision.clone(),
        query_digest: digest.clone(),
        shard: 1,
        hits: vec![Hit { id: 3, score: 99 }],
        matched: 1,
        scanned: 1,
    };
    assert!(merge(&q, &[0, 1], &[r0, dup_diff_score]).is_err());

    // Count overflow across shards.
    let big0 = ShardResult {
        revision: q.revision.clone(),
        query_digest: digest.clone(),
        shard: 0,
        hits: vec![],
        matched: 0,
        scanned: u64::MAX,
    };
    let big1 = ShardResult {
        revision: q.revision.clone(),
        query_digest: digest,
        shard: 1,
        hits: vec![],
        matched: 0,
        scanned: 1,
    };
    assert!(merge(&q, &[0, 1], &[big0, big1]).is_err());
}

#[test]
fn exhaustive_seeded_comparison_matches_oracle_across_250_cases() {
    let attrs_pool = ["WR", "Sta", "TW", "Agg", "Pas", "Tac"];
    let positions = ["DM", "MC", "DC", "ST", "GK"];
    let mut rng = Rng::new(0xF0C7_5C00_7EED_11A0);

    for case in 0..250u64 {
        let pos = positions[rng.gen_range(positions.len() as u64) as usize];
        let min_fam = 1 + rng.gen_range(20) as u8;
        let mut weights = BTreeMap::new();
        let weight_count = 1 + rng.gen_range(4) as usize;
        let mut any_nonzero = false;
        for i in 0..weight_count {
            let code = attrs_pool[(i + rng.gen_range(attrs_pool.len() as u64) as usize) % attrs_pool.len()];
            // Include negative, zero, and positive weights to produce negative scores and ties.
            let raw = match rng.gen_range(5) {
                0 => -20 + rng.gen_range(20) as i16,
                1 => -5 + rng.gen_range(11) as i16,
                _ => -10 + rng.gen_range(25) as i16,
            };
            if raw != 0 {
                any_nonzero = true;
            }
            weights.insert(code.to_string(), raw);
        }
        if !any_nonzero {
            weights.insert("WR".into(), -3);
        }

        let age_under = if rng.gen_bool(2, 3) {
            Some(16 + rng.gen_range(22) as u8)
        } else {
            None
        };
        let market_under = if rng.gen_bool(2, 3) {
            Some(match rng.gen_range(4) {
                0 => 0,
                1 => 10_000,
                2 => 5_000_000,
                _ => 50_000_000,
            })
        } else {
            None
        };
        let weekly_at_most = if rng.gen_bool(2, 3) {
            Some(match rng.gen_range(4) {
                0 => 0,
                1 => 5_000,
                2 => 200_000,
                _ => 2_000_000,
            })
        } else {
            None
        };
        let rate = match rng.gen_range(4) {
            0 => 1_000_000,
            1 => 1_250_000,
            2 => 1_083_456,
            _ => 875_123,
        };

        let pool_size = rng.gen_range(60) as usize;
        let k = match rng.gen_range(5) {
            0 => 1,
            1 => 3,
            2 => 10,
            3 => pool_size.saturating_add(5).max(1),
            _ => 1 + rng.gen_range(15) as usize,
        };

        let query = Query {
            revision: format!("rev-{case}"),
            role: ScoreSpec {
                version: 1,
                position: pos.to_string(),
                min_familiarity: min_fam,
                weights,
            },
            age_under,
            market_under,
            weekly_at_most,
            usd_per_unit_micros: rate,
            k,
        };

        // Generate unique positive IDs in shuffled order.
        let mut ids: Vec<u64> = (1..=(pool_size as u64)).map(|x| x * 7 + rng.gen_range(5)).collect();
        // Ensure uniqueness (monotonic stride guarantees x*7+0..4 never collides).
        rng.shuffle(&mut ids);

        let mut players = Vec::with_capacity(pool_size);
        for id in ids {
            let age = if rng.gen_bool(1, 8) {
                None
            } else if rng.gen_bool(1, 10) {
                Some(0)
            } else {
                Some(15 + rng.gen_range(24) as u8)
            };
            let market = if rng.gen_bool(1, 8) {
                None
            } else if rng.gen_bool(1, 10) {
                Some(0)
            } else {
                Some(rng.gen_range(60_000_000))
            };
            let weekly = if rng.gen_bool(1, 8) {
                None
            } else if rng.gen_bool(1, 10) {
                Some(0)
            } else {
                Some(rng.gen_range(2_500_000))
            };
            let fam = if rng.gen_bool(1, 10) {
                None
            } else {
                Some(1 + rng.gen_range(20) as u8)
            };
            let mut attrs = BTreeMap::new();
            for &code in &attrs_pool {
                if !rng.gen_bool(1, 12) {
                    // Small range promotes frequent ties, including negative ties.
                    attrs.insert(code.to_string(), rng.gen_range(6) as u8 * 3);
                }
            }
            players.push(make_player(id, age, market, weekly, pos, fam, attrs));
        }

        // Split players into varied / empty / skewed shards.
        let shard_count = 1 + rng.gen_range(6) as usize;
        let expected: Vec<u16> = (0..shard_count).map(|i| (i as u16) * 3 + 1).collect();
        let mut buckets: Vec<Vec<ScoutPlayer>> = vec![Vec::new(); shard_count];
        let skew_mode = rng.gen_range(4);
        for p in &players {
            let bucket = match skew_mode {
                0 => 0, // all in first shard, rest empty
                1 if rng.gen_bool(4, 5) => shard_count - 1, // heavily skewed to last shard
                _ => rng.gen_range(shard_count as u64) as usize,
            };
            buckets[bucket].push(p.clone());
        }

        let mut responses: Vec<ShardResult> = expected
            .iter()
            .zip(buckets.iter())
            .map(|(&shard, rows)| search_shard(&query, shard, rows).unwrap())
            .collect();

        // Oracle check for full_scan (ignores k).
        let oracle = oracle_all_matches(&query, &players);
        let export = full_scan(&query, &players).unwrap();
        assert_eq!(export, oracle, "case {case} full_scan mismatch");

        // Oracle check for complete merge in reversed + retry order.
        responses.reverse();
        if !responses.is_empty() && rng.gen_bool(1, 2) {
            let retry_idx = rng.gen_range(responses.len() as u64) as usize;
            let retry = responses[retry_idx].clone();
            responses.push(retry);
        }
        let merged: Ranking = merge(&query, &expected, &responses).unwrap();
        let expected_top_k: Vec<Hit> = oracle.iter().take(k).cloned().collect();
        assert!(merged.complete, "case {case} expected complete");
        assert!(merged.missing.is_empty(), "case {case} expected no missing");
        assert_eq!(merged.hits, expected_top_k, "case {case} top-k mismatch");
        assert_eq!(merged.matched, oracle.len() as u64, "case {case} matched mismatch");
        assert_eq!(merged.scanned, players.len() as u64, "case {case} scanned mismatch");

        // Partial merge when dropping one shard (if > 1 shard).
        if expected.len() > 1 && rng.gen_bool(1, 2) {
            let drop_shard = expected[rng.gen_range(expected.len() as u64) as usize];
            let partial_responses: Vec<ShardResult> = responses
                .into_iter()
                .filter(|r| r.shard != drop_shard)
                .collect();
            let remaining_players: Vec<ScoutPlayer> = expected
                .iter()
                .zip(buckets.iter())
                .filter(|(&s, _)| s != drop_shard)
                .flat_map(|(_, rows)| rows.iter().cloned())
                .collect();
            let partial_oracle = oracle_all_matches(&query, &remaining_players);
            let partial_merged = merge(&query, &expected, &partial_responses).unwrap();
            assert!(!partial_merged.complete, "case {case} partial must be incomplete");
            assert_eq!(partial_merged.missing, vec![drop_shard]);
            assert_eq!(
                partial_merged.hits,
                partial_oracle.iter().take(k).cloned().collect::<Vec<_>>()
            );
            assert_eq!(partial_merged.matched, partial_oracle.len() as u64);
            assert_eq!(partial_merged.scanned, remaining_players.len() as u64);
        }
    }
}

#[test]
fn serde_roundtrip_for_public_types() {
    let q = base_query();
    let q_rt: Query = serde_json::from_str(&serde_json::to_string(&q).unwrap()).unwrap();
    assert_eq!(q_rt, q);

    let p = make_player(1, Some(21), Some(100), Some(100), "DM", Some(18), base_attrs(15));
    let sr = search_shard(&q, 3, &[p]).unwrap();
    let sr_rt: ShardResult = serde_json::from_str(&serde_json::to_string(&sr).unwrap()).unwrap();
    assert_eq!(sr_rt, sr);

    let rk = merge(&q, &[3], &[sr]).unwrap();
    let rk_rt: Ranking = serde_json::from_str(&serde_json::to_string(&rk).unwrap()).unwrap();
    assert_eq!(rk_rt, rk);
}
