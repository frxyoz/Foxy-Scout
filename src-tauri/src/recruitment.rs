//! Pure Rust adapter preparing recruitment optimization inputs from snapshot rows.

use crate::optimizer::{Candidate, Problem};
use crate::scouting::{self, ScoreSpec};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

/// Effective or partial homegrown training evidence for one competition rule.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Training {
    pub club: Option<bool>,
    pub association: Option<bool>,
}

/// Verified and manual training evidence scoped to a career, rule, and player ID.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Evidence {
    pub career: String,
    pub revision: Option<String>,
    pub rule: String,
    pub id: u64,
    pub verified: Training,
    pub manual: Training,
}

/// Fixed retained squad identifiers and explicit aggregate totals.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Retained {
    pub ids: Vec<u64>,
    pub weekly_cents: Option<u64>,
    pub club_count: Option<usize>,
    pub association_count: Option<usize>,
}

/// Full recruitment request retained for provenance alongside prepared solver inputs.
///
/// Caps and retained payroll are canonical USD integer cents.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Request {
    pub career: String,
    pub revision: String,
    pub rule: String,
    pub roles: Vec<ScoreSpec>,
    pub fee_cap: u64,
    pub weekly_cap: u64,
    pub min_club: usize,
    pub min_association: usize,
    pub retained: Retained,
    pub excluded: Vec<u64>,
    pub evidence: Vec<Evidence>,
}

/// Deterministic solver problem, exclusion diagnostics, and resolved training evidence.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Prepared {
    pub problem: Problem,
    pub excluded_counts: BTreeMap<String, usize>,
    pub training: BTreeMap<u64, Training>,
    pub manual_ids: Vec<u64>,
}

fn require_nonblank(value: &str, field: &str) -> Result<(), String> {
    if value.trim().is_empty() {
        return Err(format!("{field} must not be blank"));
    }
    Ok(())
}

fn bump(counts: &mut BTreeMap<String, usize>, key: &str) {
    *counts.entry(key.to_string()).or_insert(0) += 1;
}

fn index_applicable_evidence<'a>(
    evidence: &'a [Evidence],
    request: &Request,
) -> Result<BTreeMap<u64, &'a Evidence>, String> {
    let mut applicable: BTreeMap<u64, &'a Evidence> = BTreeMap::new();
    for ev in evidence {
        require_nonblank(&ev.career, "evidence career")?;
        require_nonblank(&ev.rule, "evidence rule")?;
        if let Some(ref rev) = ev.revision {
            require_nonblank(rev, "evidence revision")?;
        }
        if ev.id == 0 {
            return Err("evidence id must be a positive integer".to_string());
        }

        if ev.career != request.career || ev.rule != request.rule {
            continue;
        }
        if let Some(ref rev) = ev.revision {
            if rev != &request.revision {
                continue;
            }
        }
        if applicable.insert(ev.id, ev).is_some() {
            return Err(format!(
                "duplicate applicable evidence for career '{}', rule '{}', id {}",
                request.career, request.rule, ev.id
            ));
        }
    }
    Ok(applicable)
}

/// Prepares an exact [`crate::optimizer::Problem`] from enriched snapshot player rows.
///
/// Validates scope, role specs (even when `rows` is empty), retained totals, and
/// evidence scope/uniqueness before projecting and scoring all remaining rows
/// with no top-K truncation and no invented costs.
///
/// Exclusion reasons are counted in `excluded_counts` under `"malformed"`,
/// `"retained"`, `"my_club"`, `"excluded"`, `"missing_fee"`, `"missing_wage"`,
/// and `"no_eligible_role"`. Missing fee and missing wage are counted
/// independently when a row lacks both hard cost inputs.
pub fn prepare(rows: &[Value], request: &Request) -> Result<Prepared, String> {
    require_nonblank(&request.career, "career")?;
    require_nonblank(&request.revision, "revision")?;
    require_nonblank(&request.rule, "rule")?;

    if request.roles.is_empty() {
        return Err("at least one role spec is required".to_string());
    }
    for role in &request.roles {
        scouting::validate_spec(role)?;
    }

    let retained_weekly = request
        .retained
        .weekly_cents
        .ok_or_else(|| "retained weekly_cents is required".to_string())?;
    let weekly_cap = request
        .weekly_cap
        .checked_sub(retained_weekly)
        .ok_or_else(|| {
            format!(
                "retained weekly_cents ({retained_weekly}) exceeds weekly_cap ({})",
                request.weekly_cap
            )
        })?;
    let retained_club = request
        .retained
        .club_count
        .ok_or_else(|| "retained club_count is required".to_string())?;
    let retained_association = request
        .retained
        .association_count
        .ok_or_else(|| "retained association_count is required".to_string())?;
    let min_club = request.min_club.saturating_sub(retained_club);
    let min_association = request.min_association.saturating_sub(retained_association);

    let applicable_evidence = index_applicable_evidence(&request.evidence, request)?;

    let retained_ids: BTreeSet<u64> = request.retained.ids.iter().copied().collect();
    let excluded_ids: BTreeSet<u64> = request.excluded.iter().copied().collect();

    let mut seen_ids: BTreeSet<u64> = BTreeSet::new();
    let mut excluded_counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut candidates: Vec<Candidate> = Vec::new();
    let mut training: BTreeMap<u64, Training> = BTreeMap::new();
    let mut manual_ids: Vec<u64> = Vec::new();

    for row in rows {
        let Some(obj) = row.as_object() else {
            bump(&mut excluded_counts, "malformed");
            continue;
        };
        let Some(uid) = obj.get("UID").and_then(Value::as_u64).filter(|&v| v > 0) else {
            bump(&mut excluded_counts, "malformed");
            continue;
        };
        if !seen_ids.insert(uid) {
            return Err(format!("duplicate candidate id: {uid}"));
        }

        if retained_ids.contains(&uid) {
            bump(&mut excluded_counts, "retained");
            continue;
        }
        match obj.get("MyClub") {
            Some(Value::Bool(true)) => {
                bump(&mut excluded_counts, "my_club");
                continue;
            }
            None | Some(Value::Null) | Some(Value::Bool(false)) => {}
            Some(_) => {
                bump(&mut excluded_counts, "malformed");
                continue;
            }
        }
        if excluded_ids.contains(&uid) {
            bump(&mut excluded_counts, "excluded");
            continue;
        }

        let Ok(player) = scouting::project(row) else {
            bump(&mut excluded_counts, "malformed");
            continue;
        };

        let missing_fee = player.fee_cents.is_none();
        let missing_wage = player.weekly_cents.is_none();
        if missing_fee {
            bump(&mut excluded_counts, "missing_fee");
        }
        if missing_wage {
            bump(&mut excluded_counts, "missing_wage");
        }
        if missing_fee || missing_wage {
            continue;
        }

        let mut scores = Vec::with_capacity(request.roles.len());
        let mut eligible = false;
        for role in &request.roles {
            let slot_score = scouting::score(&player, role)?.map(|b| b.score);
            if slot_score.is_some() {
                eligible = true;
            }
            scores.push(slot_score);
        }
        if !eligible {
            bump(&mut excluded_counts, "no_eligible_role");
            continue;
        }

        // Exact revision is required when identity provenance is save-local or unknown;
        // revision None is only allowed for confirmed stable IDs (save_local == Some(false)).
        let matched = applicable_evidence.get(&player.id).copied().filter(|ev| {
            ev.revision.is_some() || player.save_local == Some(false)
        });
        let resolved = if let Some(ev) = matched {
            if ev.manual.club.is_some() || ev.manual.association.is_some() {
                manual_ids.push(player.id);
            }
            Training {
                club: ev.manual.club.or(ev.verified.club),
                association: ev.manual.association.or(ev.verified.association),
            }
        } else {
            // Never infer homegrown eligibility from training history alone.
            Training {
                club: None,
                association: None,
            }
        };

        training.insert(player.id, resolved.clone());
        candidates.push(Candidate {
            id: player.id,
            fee_cents: player.fee_cents,
            weekly_cents: player.weekly_cents,
            club_trained: resolved.club,
            association_trained: resolved.association,
            scores,
        });
    }

    candidates.sort_by_key(|c| c.id);
    manual_ids.sort_unstable();

    Ok(Prepared {
        problem: Problem {
            slots: request.roles.len(),
            candidates,
            fee_cap: request.fee_cap,
            weekly_cap,
            min_club,
            min_association,
        },
        excluded_counts,
        training,
        manual_ids,
    })
}
