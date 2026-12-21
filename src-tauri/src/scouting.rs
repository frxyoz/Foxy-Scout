//! Typed scouting projection and bounded tactical scoring.
use crate::enrich::{ATTRS, POSITIONS};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

/// Schema version accepted by [`score`].
pub const SCORE_SPEC_VERSION: u16 = 1;

/// Typed representation of a player row projected from an enriched save snapshot.
///
/// Monetary amounts are canonical USD integer cents. Unknown values remain `None`
/// and are never coerced to zero or inferred from unrelated fields such as
/// `transfer_value_raw` or nationality.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScoutPlayer {
    pub id: u64,
    pub name: String,
    pub age: Option<u8>,
    pub market_cents: Option<u64>,
    pub fee_cents: Option<u64>,
    pub weekly_cents: Option<u64>,
    pub positions: BTreeMap<String, u8>,
    pub attributes: BTreeMap<String, u8>,
    pub trained_clubs: Option<Vec<u64>>,
    pub trained_nations: Option<Vec<u64>>,
    pub save_local: Option<bool>,
}

/// Declarative, non-executable scoring specification for a single tactical slot.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScoreSpec {
    pub version: u16,
    pub position: String,
    pub min_familiarity: u8,
    pub weights: BTreeMap<String, i16>,
}

/// Auditable score result whose component values sum exactly to `score`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Breakdown {
    pub score: i32,
    pub components: BTreeMap<String, i32>,
}

fn usd_to_cents(row: &serde_json::Map<String, Value>, field: &str) -> Result<Option<u64>, String> {
    let Some(value) = row.get(field) else {
        return Ok(None);
    };
    if value.is_null() {
        return Ok(None);
    }
    let Some(num) = value.as_number() else {
        return Err(format!("{field} must be a number or null"));
    };
    if let Some(whole_usd) = num.as_u64() {
        return whole_usd
            .checked_mul(100)
            .map(Some)
            .ok_or_else(|| format!("{field} overflows USD cents"));
    }
    if num.as_i64().is_some() {
        return Err(format!("{field} cannot be negative"));
    }
    let Some(usd) = num.as_f64() else {
        return Err(format!("{field} is not a representable number"));
    };
    if !usd.is_finite() || usd < 0.0 {
        return Err(format!("{field} must be finite and non-negative"));
    }
    let scaled = usd * 100.0;
    if !scaled.is_finite() {
        return Err(format!("{field} overflows USD cents"));
    }
    let rounded = scaled.round_ties_even();
    // u64::MAX rounds up to 2^64 in f64, so compare against 2^64 strictly.
    const U64_MAX_PLUS_ONE: f64 = 18_446_744_073_709_551_616.0;
    if rounded < 0.0 || rounded >= U64_MAX_PLUS_ONE {
        return Err(format!("{field} overflows USD cents"));
    }
    Ok(Some(rounded as u64))
}

fn optional_positive_u64_list(
    row: &serde_json::Map<String, Value>,
    field: &str,
) -> Result<Option<Vec<u64>>, String> {
    let Some(value) = row.get(field) else {
        return Ok(None);
    };
    if value.is_null() {
        return Ok(None);
    }
    let Some(items) = value.as_array() else {
        return Err(format!("{field} must be an array or null"));
    };
    let mut ids = Vec::with_capacity(items.len());
    for item in items {
        let Some(id) = item.as_u64().filter(|&v| v > 0) else {
            return Err(format!("{field} entries must be positive integers"));
        };
        ids.push(id);
    }
    Ok(Some(ids))
}

fn optional_bool(row: &serde_json::Map<String, Value>, field: &str) -> Result<Option<bool>, String> {
    match row.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(flag)) => Ok(Some(*flag)),
        Some(_) => Err(format!("{field} must be a boolean or null")),
    }
}

fn optional_rating_u8(value: Option<&Value>, field: &str) -> Result<Option<u8>, String> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(v) => {
            let Some(n) = v.as_u64() else {
                return Err(format!("{field} must be an integer between 0 and 20"));
            };
            if n > 20 {
                return Err(format!("{field} must be between 0 and 20"));
            }
            Ok(Some(n as u8))
        }
    }
}

/// Projects an enriched snapshot player JSON object into a typed [`ScoutPlayer`].
///
/// Only canonical enriched scalar fields (`UID`, `Name`, `Age`, `MarketValue`,
/// `SaleValue`, `WeeklyWage`, `Pos_*`, attribute codes from `enrich::ATTRS`) and
/// preserved raw evidence keys (`home_grown_club_uids`, `home_grown_nation_ids`,
/// `uid_is_save_local`) are read. `transfer_value_raw` is intentionally ignored.
pub fn project(row: &Value) -> Result<ScoutPlayer, String> {
    let Some(obj) = row.as_object() else {
        return Err("Player row must be a JSON object".into());
    };

    let id = obj
        .get("UID")
        .and_then(Value::as_u64)
        .filter(|&v| v > 0)
        .ok_or_else(|| "Player UID must be a positive integer".to_string())?;

    let name = match obj.get("Name") {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(_) => return Err("Player Name must be a string".into()),
    };

    let age = match obj.get("Age") {
        None | Some(Value::Null) => None,
        Some(v) => {
            let raw = v
                .as_u64()
                .ok_or_else(|| "Player Age must be a non-negative integer".to_string())?;
            Some(u8::try_from(raw).map_err(|_| "Player Age overflows u8".to_string())?)
        }
    };

    let market_cents = usd_to_cents(obj, "MarketValue")?;
    let fee_cents = usd_to_cents(obj, "SaleValue")?;
    let weekly_cents = usd_to_cents(obj, "WeeklyWage")?;

    let mut positions = BTreeMap::new();
    for &pos in POSITIONS {
        let key = format!("Pos_{pos}");
        if let Some(val) = optional_rating_u8(obj.get(&key), &key)? {
            positions.insert(pos.to_string(), val);
        }
    }

    let mut attributes = BTreeMap::new();
    for &attr in ATTRS {
        if attributes.contains_key(attr) {
            continue;
        }
        if let Some(val) = optional_rating_u8(obj.get(attr), attr)? {
            attributes.insert(attr.to_string(), val);
        }
    }

    let trained_clubs = optional_positive_u64_list(obj, "home_grown_club_uids")?;
    let trained_nations = optional_positive_u64_list(obj, "home_grown_nation_ids")?;
    let save_local = optional_bool(obj, "uid_is_save_local")?;

    Ok(ScoutPlayer {
        id,
        name,
        age,
        market_cents,
        fee_cents,
        weekly_cents,
        positions,
        attributes,
        trained_clubs,
        trained_nations,
        save_local,
    })
}

fn spec_for(position: &str, min_familiarity: u8, weights: &[(&str, i16)]) -> ScoreSpec {
    ScoreSpec {
        version: SCORE_SPEC_VERSION,
        position: position.to_string(),
        min_familiarity,
        weights: weights.iter().map(|&(k, v)| (k.to_string(), v)).collect(),
    }
}

/// Returns the eleven tactical slot specs for a high-press 4-3-3.
///
/// All slots use version `1` and require `min_familiarity: 15` (Accomplished or
/// better). Every outfield role emphasizes pressing engine attributes (`WR`,
/// `Sta`, `TW`) alongside role-specific technical, mental, and physical traits.
///
/// Slots in order:
/// 1. `GK`  — Sweeper Keeper (shot-stopping, rushing out, distribution)
/// 2. `DL`  — Pressing Left Wing-Back (overlap speed, crossing, pressing)
/// 3. `DC`  — Ball-Playing Left Centre-Back (build-up passing, composure, cover)
/// 4. `DC`  — Aggressive Recovering Right Centre-Back (duels, aerial, recovery)
/// 5. `DR`  — Inverted Pressing Right Full-Back (ball security, tackling, press)
/// 6. `DM`  — Pressing Single Pivot (ball-winning screen, distribution, engine)
/// 7. `MC`  — Box-to-Box Pressing Midfielder (highest WR/Sta/TW shuttle engine)
/// 8. `MC`  — Creative Pressing Mezzala (chance creation, vision, half-space press)
/// 9. `AML` — Inside Forward Left (dribbling, finishing, off-ball runs, press)
/// 10. `AMR` — Direct Pressing Winger Right (pace, crossing, wide pressing)
/// 11. `ST` — Pressing Forward (lead press trigger, aggression, finishing)
pub fn high_press_433() -> Vec<ScoreSpec> {
    vec![
        // 1. GK — Sweeper Keeper
        spec_for(
            "GK",
            15,
            &[
                ("Ref", 18),
                ("Agi", 14),
                ("1v1", 14),
                ("CoA", 12),
                ("Kic", 14),
                ("Han", 12),
                ("RO", 12),
                ("Pas", 10),
                ("Com", 10),
                ("Ant", 10),
                ("Dec", 10),
                ("Pos", 10),
                ("Acc", 8),
                ("TW", 6),
            ],
        ),
        // 2. DL — Pressing Left Wing-Back
        spec_for(
            "DL",
            15,
            &[
                ("WR", 16),
                ("Sta", 16),
                ("TW", 14),
                ("Acc", 14),
                ("Pac", 14),
                ("Tac", 12),
                ("Mar", 10),
                ("Cro", 10),
                ("Dri", 10),
                ("Pas", 10),
                ("Ant", 10),
                ("Pos", 10),
                ("Agi", 8),
            ],
        ),
        // 3. DC — Ball-Playing Left Centre-Back
        spec_for(
            "DC",
            15,
            &[
                ("Pas", 16),
                ("Com", 14),
                ("Dec", 12),
                ("Mar", 14),
                ("Tac", 14),
                ("Pos", 14),
                ("Ant", 12),
                ("Pac", 12),
                ("Acc", 10),
                ("Hea", 10),
                ("JR", 10),
                ("WR", 12),
                ("Sta", 10),
                ("TW", 12),
            ],
        ),
        // 4. DC — Aggressive Recovering Right Centre-Back
        spec_for(
            "DC",
            15,
            &[
                ("Tac", 16),
                ("Mar", 16),
                ("Pos", 14),
                ("Ant", 14),
                ("Pac", 14),
                ("Acc", 12),
                ("Hea", 14),
                ("JR", 12),
                ("Str", 12),
                ("Bra", 10),
                ("Agg", 10),
                ("WR", 12),
                ("Sta", 12),
                ("TW", 12),
            ],
        ),
        // 5. DR — Inverted Pressing Right Full-Back
        spec_for(
            "DR",
            15,
            &[
                ("WR", 16),
                ("Sta", 16),
                ("TW", 14),
                ("Tac", 14),
                ("Mar", 12),
                ("Pas", 14),
                ("FT", 12),
                ("Dec", 12),
                ("Com", 10),
                ("Ant", 12),
                ("Pos", 12),
                ("Acc", 12),
                ("Pac", 12),
            ],
        ),
        // 6. DM — Pressing Single Pivot
        spec_for(
            "DM",
            15,
            &[
                ("WR", 18),
                ("Sta", 18),
                ("TW", 16),
                ("Tac", 16),
                ("Ant", 14),
                ("Pos", 14),
                ("Dec", 14),
                ("Pas", 14),
                ("FT", 12),
                ("Com", 12),
                ("Con", 12),
                ("Agg", 10),
                ("Acc", 8),
                ("Str", 8),
            ],
        ),
        // 7. MC — Box-to-Box Pressing Midfielder
        spec_for(
            "MC",
            15,
            &[
                ("WR", 20),
                ("Sta", 20),
                ("TW", 18),
                ("Tac", 14),
                ("Pas", 14),
                ("OTB", 12),
                ("Ant", 12),
                ("Dec", 12),
                ("Agg", 10),
                ("Acc", 12),
                ("Pac", 10),
                ("FT", 10),
                ("Str", 8),
            ],
        ),
        // 8. MC — Creative Pressing Mezzala
        spec_for(
            "MC",
            15,
            &[
                ("Pas", 18),
                ("Vis", 16),
                ("FT", 14),
                ("Tec", 14),
                ("Dec", 14),
                ("Com", 12),
                ("OTB", 14),
                ("Dri", 12),
                ("WR", 16),
                ("Sta", 16),
                ("TW", 16),
                ("Acc", 12),
                ("Agi", 10),
            ],
        ),
        // 9. AML — Inside Forward Left
        spec_for(
            "AML",
            15,
            &[
                ("Dri", 16),
                ("Fin", 14),
                ("OTB", 16),
                ("Acc", 16),
                ("Pac", 14),
                ("FT", 12),
                ("Tec", 12),
                ("Agi", 12),
                ("Com", 10),
                ("Ant", 10),
                ("WR", 16),
                ("Sta", 14),
                ("TW", 14),
            ],
        ),
        // 10. AMR — Direct Pressing Winger Right
        spec_for(
            "AMR",
            15,
            &[
                ("Cro", 14),
                ("Dri", 16),
                ("Acc", 16),
                ("Pac", 16),
                ("OTB", 14),
                ("Tec", 12),
                ("Agi", 12),
                ("Pas", 12),
                ("FT", 10),
                ("WR", 18),
                ("Sta", 16),
                ("TW", 16),
            ],
        ),
        // 11. ST — Pressing Forward
        spec_for(
            "ST",
            15,
            &[
                ("WR", 20),
                ("Sta", 18),
                ("TW", 18),
                ("Agg", 14),
                ("Ant", 14),
                ("Bra", 10),
                ("Acc", 14),
                ("Pac", 14),
                ("Fin", 16),
                ("OTB", 16),
                ("Com", 12),
                ("FT", 12),
                ("Str", 10),
            ],
        ),
    ]
}

pub(crate) fn validate_spec(spec: &ScoreSpec) -> Result<(), String> {
    if spec.version != SCORE_SPEC_VERSION {
        return Err(format!("Unsupported score spec version: {}", spec.version));
    }
    if !POSITIONS.contains(&spec.position.as_str()) {
        return Err(format!("Invalid position: {}", spec.position));
    }
    if !(1..=20).contains(&spec.min_familiarity) {
        return Err(format!(
            "min_familiarity must be between 1 and 20, got {}",
            spec.min_familiarity
        ));
    }
    let mut has_nonzero = false;
    for (attr, &weight) in &spec.weights {
        if !ATTRS.contains(&attr.as_str()) {
            return Err(format!("Unsupported attribute code: {attr}"));
        }
        if !(-100..=100).contains(&weight) {
            return Err(format!(
                "Weight for {attr} must be between -100 and 100, got {weight}"
            ));
        }
        if weight != 0 {
            has_nonzero = true;
        }
    }
    if !has_nonzero {
        return Err("Score spec must contain at least one nonzero weight".into());
    }
    Ok(())
}

/// Deterministically scores a player against a validated [`ScoreSpec`].
///
/// Returns `Err` for invalid specs regardless of player eligibility. Returns
/// `Ok(None)` when the player lacks the required position familiarity or is
/// missing any attribute carrying a nonzero weight.
pub fn score(player: &ScoutPlayer, spec: &ScoreSpec) -> Result<Option<Breakdown>, String> {
    validate_spec(spec)?;

    let Some(&familiarity) = player.positions.get(&spec.position) else {
        return Ok(None);
    };
    if familiarity < spec.min_familiarity {
        return Ok(None);
    }

    let mut total: i32 = 0;
    let mut components = BTreeMap::new();
    for (attr, &weight) in &spec.weights {
        if weight == 0 {
            continue;
        }
        let Some(&value) = player.attributes.get(attr) else {
            return Ok(None);
        };
        let component = i32::from(value)
            .checked_mul(i32::from(weight))
            .ok_or_else(|| format!("Component overflow for attribute {attr}"))?;
        total = total
            .checked_add(component)
            .ok_or_else(|| "Score sum overflow".to_string())?;
        components.insert(attr.clone(), component);
    }

    Ok(Some(Breakdown {
        score: total,
        components,
    }))
}
