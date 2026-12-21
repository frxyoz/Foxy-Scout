//! Desktop planner gateway between a save snapshot and the local durable pool.
//!
//! The webview sends only the path of an explicitly chosen save and a typed
//! recruitment request. This module checks the pinned file fingerprint before
//! any load, reads the snapshot through the normal reader/cache, prepares the
//! solver input from all snapshot rows and submits one frozen [`Submission`].
//! Raw rows and the save path are never persisted in the job journal.

use std::collections::BTreeMap;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::jobs::{JobView, Submission};
use crate::local_pool::LocalPool;
use crate::optimizer::Candidate;
use crate::recruitment::{self, Request};
use crate::scouting;

const STALE_SAVE: &str = "This save has changed since the plan was prepared (stale revision). Reload the save and try again.";

/// Typed planner submission request crossing the Tauri command boundary.
///
/// `path` is only used to fingerprint and load the save; it is never copied
/// into the persisted submission. Evidence may carry manual overrides only.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanInput {
    pub path: String,
    pub request_id: String,
    pub request: Request,
    pub priority: i32,
    pub currency: String,
    pub usd_per_unit_micros: u64,
    pub time_limit_ms: Option<u64>,
}

/// Solver-free view of one planner job with its immutable context and the
/// currently selected candidates in slot order.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanDetails {
    pub view: JobView,
    pub request: Request,
    pub currency: String,
    pub usd_per_unit_micros: u64,
    pub excluded_counts: BTreeMap<String, usize>,
    pub manual_ids: Vec<u64>,
    pub selected: Vec<Candidate>,
}

fn validate_input(input: &PlanInput, path: &Path) -> Result<(), String> {
    if !path
        .extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("fm"))
    {
        return Err("Select a Football Manager .fm save file.".into());
    }
    if input.request_id.trim().is_empty() {
        return Err("request_id must not be blank".to_string());
    }
    if input.request.career.trim().is_empty() {
        return Err("request career must not be blank".to_string());
    }
    if input.request.revision.trim().is_empty() {
        return Err("request revision must not be blank".to_string());
    }
    if input.request.rule.trim().is_empty() {
        return Err("request rule must not be blank".to_string());
    }
    if input.request.roles.is_empty() {
        return Err("request must define at least one role".to_string());
    }
    for role in &input.request.roles {
        scouting::validate_spec(role)?;
    }
    let currency = input.currency.trim();
    if currency.is_empty() {
        return Err("currency must not be blank".to_string());
    }
    if currency.len() > 8 || !currency.chars().all(|c| c.is_ascii_alphabetic()) {
        return Err(format!(
            "currency '{currency}' must be a short alphabetic code such as GBP"
        ));
    }
    if input.usd_per_unit_micros == 0 {
        return Err("usd_per_unit_micros must be greater than zero".to_string());
    }
    for evidence in &input.request.evidence {
        if evidence.verified.club.is_some() || evidence.verified.association.is_some() {
            return Err(
                "Verified training evidence cannot be supplied from the planner; only manual overrides are accepted."
                    .to_string(),
            );
        }
    }

    // Never let the save path become the career identifier stored in the journal.
    let career = input.request.career.trim();
    let raw_path = input.path.trim();
    let canonical = path.canonicalize().ok();
    if career == raw_path
        || canonical.as_ref().is_some_and(|canonical| {
            canonical.as_path() == Path::new(career)
                || canonical.to_string_lossy().as_ref() == career
        })
    {
        return Err(
            "Request career must identify the career, not the save file path.".to_string(),
        );
    }
    Ok(())
}

/// Validates and prepares one immutable recruitment [`Submission`] from an
/// on-disk save without touching any job store.
///
/// The save fingerprint must equal `request.revision` before the save is
/// loaded, and the loaded snapshot's revision is checked again. Any mismatch
/// is rejected as stale with reload guidance instead of silently using newer
/// save data. All snapshot player rows are prepared (never a top-K subset),
/// and the save path is never copied into the returned submission.
pub fn prepare_submission(input: PlanInput) -> Result<Submission, String> {
    let path = Path::new(&input.path);
    validate_input(&input, path)?;

    let current = crate::storage::fingerprint(path)?;
    if current != input.request.revision {
        return Err(STALE_SAVE.to_string());
    }

    let snapshot = crate::storage::load_save(path, false)?;
    if snapshot.revision != input.request.revision {
        return Err(STALE_SAVE.to_string());
    }

    let prepared = recruitment::prepare(&snapshot.players, &input.request)?;
    Ok(Submission {
        request_id: input.request_id,
        request: input.request,
        prepared,
        priority: input.priority,
        currency: input.currency,
        usd_per_unit_micros: input.usd_per_unit_micros,
        time_limit_ms: input.time_limit_ms,
    })
}

/// Validates and submits one recruitment plan from an on-disk save to the
/// local durable pool.
pub fn submit(pool: &LocalPool, input: PlanInput) -> Result<JobView, String> {
    let submission = prepare_submission(input)?;
    pool.submit(&submission)
}

/// Returns the immutable planner context and the selected candidates for the
/// job's current best assignment, in slot order.
///
/// Only the candidates assigned by the current incumbent cross this boundary;
/// the full candidate pool is never sent. A job without an incumbent (queued,
/// running without a feasible assignment, paused, cancelled, failed or
/// infeasible) yields an empty `selected` list.
pub fn details(pool: &LocalPool, id: i64) -> Result<PlanDetails, String> {
    let submission = pool.submission(id)?;
    let view = pool.get(id)?;
    let mut selected = Vec::new();
    if let Some(best) = &view.progress.best {
        let problem = &submission.prepared.problem;
        if best.ids.len() != problem.slots {
            return Err(format!(
                "job {id} best assignment has {} players for {} slots",
                best.ids.len(),
                problem.slots
            ));
        }
        selected.reserve(best.ids.len());
        for player_id in &best.ids {
            let candidate = problem
                .candidates
                .iter()
                .find(|candidate| candidate.id == *player_id)
                .ok_or_else(|| {
                    format!("job {id} best assignment references unknown player {player_id}")
                })?;
            selected.push(candidate.clone());
        }
    }

    Ok(PlanDetails {
        view,
        request: submission.request,
        currency: submission.currency,
        usd_per_unit_micros: submission.usd_per_unit_micros,
        excluded_counts: submission.prepared.excluded_counts,
        manual_ids: submission.prepared.manual_ids,
        selected,
    })
}
