//! Deterministic exact branch-and-bound solver for multi-slot recruitment.
//!
//! All monetary values are exact non-negative USD cents (`u64`), with sums
//! checked in `u128` or via exact subtraction from remaining caps to prevent
//! overflow. Scores are signed `i32` per `(candidate, slot)` edge, accumulated
//! in `i128` internally and returned as `i64`.
//!
//! [`solve`] is the run-to-exhaustion convenience wrapper around [`Engine`], the
//! resumable form of the same search. The engine owns the prepared problem and
//! the explicit DFS frontier, so callers can advance it in bounded node slices,
//! checkpoint/restore the frontier, and merge externally produced incumbents
//! without changing ranking, eligibility, pruning, or node accounting.

use std::collections::{HashMap, HashSet};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Candidate {
    pub id: u64,
    pub fee_cents: Option<u64>,
    pub weekly_cents: Option<u64>,
    pub club_trained: Option<bool>,
    pub association_trained: Option<bool>,
    pub scores: Vec<Option<i32>>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Problem {
    pub slots: usize,
    pub candidates: Vec<Candidate>,
    pub fee_cap: u64,
    pub weekly_cap: u64,
    pub min_club: usize,
    pub min_association: usize,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Solution {
    pub ids: Vec<u64>,
    pub score: i64,
    pub fee_cents: u64,
    pub weekly_cents: u64,
    pub club_count: usize,
    pub association_count: usize,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Outcome {
    pub best: Option<Solution>,
    pub nodes: u64,
    pub pruned: u64,
}

/// Monotonic snapshot of a (possibly partial) search.
///
/// `upper_bound` is a safe over-estimate of the best score any pending branch can
/// still reach, combined with the incumbent. Once `complete` is true it equals
/// the incumbent score, or `None` when the problem was proven infeasible.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Progress {
    pub best: Option<Solution>,
    pub nodes: u64,
    pub pruned: u64,
    pub complete: bool,
    pub upper_bound: Option<i64>,
}

#[derive(Clone, Debug)]
struct IndexedCandidate {
    id: u64,
    fee: u64,
    weekly: u64,
    club: bool,
    association: bool,
    scores: Vec<Option<i32>>,
}

#[derive(Clone, Copy, Debug)]
struct SlotEdge {
    cand: usize,
    score: i32,
}

/// Immutable preindexed representation shared across search nodes.
#[derive(Clone, Debug)]
struct PreparedProblem {
    slots: usize,
    fee_cap: u64,
    weekly_cap: u64,
    min_club: usize,
    min_association: usize,
    /// Eligible candidates (known costs within caps), sorted by `id` ascending.
    candidates: Vec<IndexedCandidate>,
    /// All eligible edges per slot sorted by `score` descending, then `id` ascending.
    /// No top-K truncation is performed.
    slot_candidates: Vec<Vec<SlotEdge>>,
    /// Candidate indices sorted by `fee` ascending, then `id` ascending.
    by_fee: Vec<usize>,
    /// Candidate indices sorted by `weekly` ascending, then `id` ascending.
    by_weekly: Vec<usize>,
    /// Equivalence class ID for each original slot based on identical score columns.
    sym_group: Vec<usize>,
    /// Original slot indices (ascending) belonging to each symmetry group.
    sym_group_slots: Vec<Vec<usize>>,
}

#[derive(Clone, Debug)]
struct BestSolution {
    ids: Vec<u64>,
    score: i128,
    fee_cents: u64,
    weekly_cents: u64,
    club_count: usize,
    association_count: usize,
}

/// Explicit DFS frame enabling iterative traversal and disjoint frontier splitting.
#[derive(Clone, Debug)]
struct SearchFrame {
    slot: usize,
    edge_idx: usize,
    /// Exclusive upper bound on `slot_candidates[slot]` owned by this frame.
    edge_end: usize,
    chosen_cand: Option<usize>,
}

/// Mutable search state kept strictly separate from `PreparedProblem` so a
/// future coordinator can snapshot, split, or resume the frontier.
#[derive(Clone, Debug)]
struct SearchState {
    /// Assigned candidate index per original slot order.
    assigned_cand: Vec<Option<usize>>,
    /// Assigned candidate ID per original slot order (`0` when unassigned).
    assigned_ids: Vec<u64>,
    /// Whether a prepared candidate is currently assigned to any slot.
    used: Vec<bool>,
    remaining_slots: usize,
    remaining_fee: u64,
    remaining_weekly: u64,
    club_count: usize,
    association_count: usize,
    score: i128,
    best: Option<BestSolution>,
    nodes: u64,
    pruned: u64,
    frames: Vec<SearchFrame>,
    /// Generation-stamped membership table for the union of currently eligible
    /// candidates across unassigned slots.
    union_stamp: Vec<u32>,
    current_stamp: u32,
}

enum NodeBound {
    Prune,
    Branch { slot: usize },
}

fn validate_problem(problem: &Problem) -> Result<(), String> {
    if problem.slots == 0 {
        return Err("slots must be greater than zero".to_string());
    }

    let mut seen_ids = HashSet::with_capacity(problem.candidates.len());
    for candidate in &problem.candidates {
        if candidate.id == 0 {
            return Err("candidate id must be non-zero".to_string());
        }
        if !seen_ids.insert(candidate.id) {
            return Err(format!("duplicate candidate id: {}", candidate.id));
        }
        if candidate.scores.len() != problem.slots {
            return Err(format!(
                "candidate {} has {} scores, expected {}",
                candidate.id,
                candidate.scores.len(),
                problem.slots
            ));
        }
    }

    Ok(())
}

/// Independently validates and recomputes totals for a proposed assignment
/// against the raw `Problem`, suitable for verifying shared incumbents.
pub fn evaluate(problem: &Problem, ids: &[u64]) -> Result<Solution, String> {
    validate_problem(problem)?;

    if ids.len() != problem.slots {
        return Err(format!(
            "assignment has {} ids, expected {}",
            ids.len(),
            problem.slots
        ));
    }

    let by_id: HashMap<u64, &Candidate> =
        problem.candidates.iter().map(|c| (c.id, c)).collect();

    let mut seen = HashSet::with_capacity(ids.len());
    let mut total_fee: u128 = 0;
    let mut total_weekly: u128 = 0;
    let mut total_score: i128 = 0;
    let mut club_count: usize = 0;
    let mut association_count: usize = 0;

    for (slot, &id) in ids.iter().enumerate() {
        if id == 0 {
            return Err(format!("slot {slot} has invalid zero id"));
        }
        if !seen.insert(id) {
            return Err(format!("duplicate candidate id in assignment: {id}"));
        }
        let candidate = by_id
            .get(&id)
            .ok_or_else(|| format!("unknown candidate id in assignment: {id}"))?;
        let fee = candidate
            .fee_cents
            .ok_or_else(|| format!("candidate {id} is missing fee_cents"))?;
        let weekly = candidate
            .weekly_cents
            .ok_or_else(|| format!("candidate {id} is missing weekly_cents"))?;
        let slot_score = candidate.scores[slot]
            .ok_or_else(|| format!("candidate {id} is ineligible for slot {slot}"))?;

        total_fee = total_fee
            .checked_add(u128::from(fee))
            .ok_or_else(|| "fee sum overflowed u128".to_string())?;
        total_weekly = total_weekly
            .checked_add(u128::from(weekly))
            .ok_or_else(|| "weekly wage sum overflowed u128".to_string())?;
        total_score = total_score
            .checked_add(i128::from(slot_score))
            .ok_or_else(|| "score sum overflowed i128".to_string())?;

        if candidate.club_trained == Some(true) {
            club_count += 1;
        }
        if candidate.association_trained == Some(true) {
            association_count += 1;
        }
    }

    if total_fee > u128::from(problem.fee_cap) {
        return Err(format!(
            "total fee {total_fee} exceeds cap {}",
            problem.fee_cap
        ));
    }
    if total_weekly > u128::from(problem.weekly_cap) {
        return Err(format!(
            "total weekly wage {total_weekly} exceeds cap {}",
            problem.weekly_cap
        ));
    }
    if club_count < problem.min_club {
        return Err(format!(
            "club-trained count {club_count} below minimum {}",
            problem.min_club
        ));
    }
    if association_count < problem.min_association {
        return Err(format!(
            "association-trained count {association_count} below minimum {}",
            problem.min_association
        ));
    }

    let score = i64::try_from(total_score)
        .map_err(|_| format!("total score {total_score} does not fit in i64"))?;
    let fee_cents = u64::try_from(total_fee)
        .map_err(|_| format!("total fee {total_fee} does not fit in u64"))?;
    let weekly_cents = u64::try_from(total_weekly)
        .map_err(|_| format!("total weekly wage {total_weekly} does not fit in u64"))?;

    Ok(Solution {
        ids: ids.to_vec(),
        score,
        fee_cents,
        weekly_cents,
        club_count,
        association_count,
    })
}

fn prepare_problem(problem: &Problem) -> PreparedProblem {
    // Only candidates with both costs known and individually within the caps
    // can participate in a feasible solution (costs are non-negative).
    // Only explicit `Some(true)` counts toward each quota independently.
    let mut candidates: Vec<IndexedCandidate> = problem
        .candidates
        .iter()
        .filter_map(|c| {
            let fee = c.fee_cents?;
            let weekly = c.weekly_cents?;
            if fee > problem.fee_cap || weekly > problem.weekly_cap {
                return None;
            }
            Some(IndexedCandidate {
                id: c.id,
                fee,
                weekly,
                club: c.club_trained == Some(true),
                association: c.association_trained == Some(true),
                scores: c.scores.clone(),
            })
        })
        .collect();

    // Canonical ID ordering guarantees complete input-order independence.
    candidates.sort_by_key(|c| c.id);

    let slots = problem.slots;
    let mut slot_candidates = Vec::with_capacity(slots);
    for slot in 0..slots {
        let mut edges: Vec<SlotEdge> = candidates
            .iter()
            .enumerate()
            .filter_map(|(cand, c)| {
                c.scores[slot].map(|score| SlotEdge { cand, score })
            })
            .collect();
        // Sort score descending, then ID ascending (`cand` is ordered by ID ascending).
        edges.sort_by(|a, b| b.score.cmp(&a.score).then_with(|| a.cand.cmp(&b.cand)));
        slot_candidates.push(edges);
    }

    let mut by_fee: Vec<usize> = (0..candidates.len()).collect();
    by_fee.sort_by(|&a, &b| {
        candidates[a]
            .fee
            .cmp(&candidates[b].fee)
            .then_with(|| candidates[a].id.cmp(&candidates[b].id))
    });

    let mut by_weekly: Vec<usize> = (0..candidates.len()).collect();
    by_weekly.sort_by(|&a, &b| {
        candidates[a]
            .weekly
            .cmp(&candidates[b].weekly)
            .then_with(|| candidates[a].id.cmp(&candidates[b].id))
    });

    // Group slots whose score columns match identically across every eligible
    // candidate. Within each group, swapping any two assigned candidates leaves
    // score, costs, quotas, and feasibility unchanged; thus the lexicographically
    // smallest original slot-order ID vector must assign strictly ascending IDs
    // across the ascending original slot indices in each group.
    let mut sym_group = vec![0usize; slots];
    let mut sym_group_slots: Vec<Vec<usize>> = Vec::new();
    let mut col_to_group: HashMap<Vec<Option<i32>>, usize> = HashMap::with_capacity(slots);
    for slot in 0..slots {
        let col: Vec<Option<i32>> = candidates.iter().map(|c| c.scores[slot]).collect();
        let group = *col_to_group.entry(col).or_insert_with(|| {
            let idx = sym_group_slots.len();
            sym_group_slots.push(Vec::new());
            idx
        });
        sym_group[slot] = group;
        sym_group_slots[group].push(slot);
    }

    PreparedProblem {
        slots,
        fee_cap: problem.fee_cap,
        weekly_cap: problem.weekly_cap,
        min_club: problem.min_club,
        min_association: problem.min_association,
        candidates,
        slot_candidates,
        by_fee,
        by_weekly,
        sym_group,
        sym_group_slots,
    }
}

impl SearchState {
    fn new(prepared: &PreparedProblem) -> Self {
        let cand_count = prepared.candidates.len();
        Self {
            assigned_cand: vec![None; prepared.slots],
            assigned_ids: vec![0; prepared.slots],
            used: vec![false; cand_count],
            remaining_slots: prepared.slots,
            remaining_fee: prepared.fee_cap,
            remaining_weekly: prepared.weekly_cap,
            club_count: 0,
            association_count: 0,
            score: 0,
            best: None,
            nodes: 0,
            pruned: 0,
            frames: Vec::with_capacity(prepared.slots),
            union_stamp: vec![0; cand_count],
            current_stamp: 0,
        }
    }

    fn next_stamp(&mut self) -> u32 {
        if self.current_stamp == u32::MAX {
            self.union_stamp.fill(0);
            self.current_stamp = 1;
        } else {
            self.current_stamp += 1;
        }
        self.current_stamp
    }
}

/// Computes `(min_id_exclusive, max_id_exclusive)` enforced by already-assigned
/// slots in the same symmetry group. Uses `Option<u64>` so `u64::MAX` remains a
/// valid candidate ID.
fn sym_bounds(
    prepared: &PreparedProblem,
    state: &SearchState,
    slot: usize,
) -> (Option<u64>, Option<u64>) {
    let group = prepared.sym_group[slot];
    if prepared.sym_group_slots[group].len() <= 1 {
        return (None, None);
    }

    let mut lower: Option<u64> = None;
    let mut upper: Option<u64> = None;
    for &other in &prepared.sym_group_slots[group] {
        let other_id = state.assigned_ids[other];
        if other_id == 0 {
            continue;
        }
        if other < slot {
            lower = Some(lower.map_or(other_id, |prev| prev.max(other_id)));
        } else if other > slot {
            upper = Some(upper.map_or(other_id, |prev| prev.min(other_id)));
        }
    }
    (lower, upper)
}

fn id_in_bounds(id: u64, lower: Option<u64>, upper: Option<u64>) -> bool {
    lower.map_or(true, |l| id > l) && upper.map_or(true, |u| id < u)
}

fn assign_slot(prepared: &PreparedProblem, state: &mut SearchState, slot: usize, cand: usize) {
    let c = &prepared.candidates[cand];
    let slot_score = c.scores[slot].expect("assigned edge must be eligible");
    state.assigned_cand[slot] = Some(cand);
    state.assigned_ids[slot] = c.id;
    state.used[cand] = true;
    state.remaining_slots -= 1;
    state.remaining_fee -= c.fee;
    state.remaining_weekly -= c.weekly;
    if c.club {
        state.club_count += 1;
    }
    if c.association {
        state.association_count += 1;
    }
    state.score += i128::from(slot_score);
}

fn unassign_slot(prepared: &PreparedProblem, state: &mut SearchState, slot: usize, cand: usize) {
    let c = &prepared.candidates[cand];
    let slot_score = c.scores[slot].expect("assigned edge must be eligible");
    state.assigned_cand[slot] = None;
    state.assigned_ids[slot] = 0;
    state.used[cand] = false;
    state.remaining_slots += 1;
    state.remaining_fee += c.fee;
    state.remaining_weekly += c.weekly;
    if c.club {
        state.club_count -= 1;
    }
    if c.association {
        state.association_count -= 1;
    }
    state.score -= i128::from(slot_score);
}

fn update_best(prepared: &PreparedProblem, state: &mut SearchState) {
    let is_better = match &state.best {
        None => true,
        Some(best) => {
            state.score > best.score
                || (state.score == best.score && state.assigned_ids < best.ids)
        }
    };
    if is_better {
        state.best = Some(BestSolution {
            ids: state.assigned_ids.clone(),
            score: state.score,
            fee_cents: prepared.fee_cap - state.remaining_fee,
            weekly_cents: prepared.weekly_cap - state.remaining_weekly,
            club_count: state.club_count,
            association_count: state.association_count,
        });
    }
}

/// Checks whether the `need_total` cheapest candidates (plus independently the
/// `need_club` cheapest club-trained and `need_assoc` cheapest
/// association-trained candidates) in the stamped union `U` fit within `cap`.
///
/// Bound safety:
/// Any valid completion selects `r = remaining_slots` distinct candidates
/// from `U`, including at least `need_club` distinct club-trained candidates
/// and at least `need_assoc` distinct association-trained candidates. Because
/// costs are non-negative and `ordered` is sorted ascending, summing the first
/// `k` matching elements gives a guaranteed lower bound (and partial sums
/// exceeding `cap` already prove infeasibility).
fn cost_bound_feasible(
    prepared: &PreparedProblem,
    ordered: &[usize],
    union_stamp: &[u32],
    stamp: u32,
    cap: u128,
    need_total: usize,
    need_club: usize,
    need_assoc: usize,
    cost_of: fn(&IndexedCandidate) -> u64,
) -> bool {
    let mut total_count = 0usize;
    let mut total_sum = 0u128;
    let mut club_count = 0usize;
    let mut club_sum = 0u128;
    let mut assoc_count = 0usize;
    let mut assoc_sum = 0u128;

    for &cand in ordered {
        if union_stamp[cand] != stamp {
            continue;
        }
        let c = &prepared.candidates[cand];
        let cost = u128::from(cost_of(c));

        if total_count < need_total {
            total_sum += cost;
            total_count += 1;
            if total_sum > cap {
                return false;
            }
        }
        if club_count < need_club && c.club {
            club_sum += cost;
            club_count += 1;
            if club_sum > cap {
                return false;
            }
        }
        if assoc_count < need_assoc && c.association {
            assoc_sum += cost;
            assoc_count += 1;
            if assoc_sum > cap {
                return false;
            }
        }
        if total_count == need_total && club_count == need_club && assoc_count == need_assoc {
            return true;
        }
    }

    total_count == need_total && club_count == need_club && assoc_count == need_assoc
}

/// Evaluates admissible feasibility/optimality bounds for the current partial
/// assignment and selects the most constrained unassigned slot (MRV) to branch on.
///
/// Bound safety summary:
/// - **Domain wipeout & pigeonhole**: Every unassigned slot `s` must have at
///   least one currently eligible candidate `avail(s)` respecting unused status,
///   remaining caps, and symmetry bounds against already-assigned slots; the
///   union `U = ⋃ avail(s)` must contain at least `remaining_slots` distinct
///   candidates.
/// - **Quota feasibility**: Each remaining quota is checked independently so a
///   dual-trained candidate validly counts toward both. Neither quota may exceed
///   `remaining_slots`, the distinct trained candidates in `U`, or the number
///   of unassigned slots accepting at least one trained candidate.
/// - **Score upper bound**: Because `slot_candidates[s]` is sorted descending,
///   the first eligible candidate for `s` achieves `max_{c ∈ avail(s)} score(c, s)`
///   (exact for negative scores too). Summing these per-slot maxima ignores
///   cross-slot collisions and therefore upper-bounds every valid completion.
///   Pruning occurs ONLY on strictly worse scores (`upper < best.score`), so
///   tied optima with lexicographically smaller original slot-order IDs are
///   never pruned.
/// - **Fee/wage lower bounds**: Both the sum of per-slot minimum costs (safe
///   even if two slots share their cheapest candidate, since each slot's chosen
///   cost is at least that slot's minimum) and the sum of the `remaining_slots`
///   cheapest distinct candidates in `U` (plus independent quota-specific sums)
///   are accumulated in `u128`, eliminating overflow.
fn analyze_node(prepared: &PreparedProblem, state: &mut SearchState) -> NodeBound {
    let need_club = prepared.min_club.saturating_sub(state.club_count);
    let need_assoc = prepared.min_association.saturating_sub(state.association_count);
    if need_club > state.remaining_slots || need_assoc > state.remaining_slots {
        return NodeBound::Prune;
    }

    let stamp = state.next_stamp();
    let mut upper_score_rem: i128 = 0;
    let mut sum_slot_min_fee: u128 = 0;
    let mut sum_slot_min_weekly: u128 = 0;
    let mut union_count: usize = 0;
    let mut union_club: usize = 0;
    let mut union_assoc: usize = 0;
    let mut slots_with_club: usize = 0;
    let mut slots_with_assoc: usize = 0;

    let mut best_mrv_slot: Option<usize> = None;
    let mut best_mrv_count: usize = usize::MAX;

    for slot in 0..prepared.slots {
        if state.assigned_cand[slot].is_some() {
            continue;
        }
        let (lower, upper) = sym_bounds(prepared, state, slot);
        let mut slot_avail = 0usize;
        let mut slot_max_score: Option<i32> = None;
        let mut slot_min_fee = u64::MAX;
        let mut slot_min_weekly = u64::MAX;
        let mut slot_has_club = false;
        let mut slot_has_assoc = false;

        for edge in &prepared.slot_candidates[slot] {
            if state.used[edge.cand] {
                continue;
            }
            let c = &prepared.candidates[edge.cand];
            if c.fee > state.remaining_fee || c.weekly > state.remaining_weekly {
                continue;
            }
            if !id_in_bounds(c.id, lower, upper) {
                continue;
            }

            if slot_max_score.is_none() {
                slot_max_score = Some(edge.score);
            }
            slot_avail += 1;
            if c.fee < slot_min_fee {
                slot_min_fee = c.fee;
            }
            if c.weekly < slot_min_weekly {
                slot_min_weekly = c.weekly;
            }
            if c.club {
                slot_has_club = true;
            }
            if c.association {
                slot_has_assoc = true;
            }

            if state.union_stamp[edge.cand] != stamp {
                state.union_stamp[edge.cand] = stamp;
                union_count += 1;
                if c.club {
                    union_club += 1;
                }
                if c.association {
                    union_assoc += 1;
                }
            }
        }

        let Some(max_s) = slot_max_score else {
            return NodeBound::Prune;
        };

        upper_score_rem += i128::from(max_s);
        sum_slot_min_fee += u128::from(slot_min_fee);
        sum_slot_min_weekly += u128::from(slot_min_weekly);
        if slot_has_club {
            slots_with_club += 1;
        }
        if slot_has_assoc {
            slots_with_assoc += 1;
        }

        // Strict `<` breaks MRV ties deterministically by original slot index ascending.
        if slot_avail < best_mrv_count {
            best_mrv_count = slot_avail;
            best_mrv_slot = Some(slot);
        }
    }

    if let Some(ref best) = state.best {
        // Prune ONLY on strictly worse score upper bounds; ties must remain open
        // so lexicographically smaller original slot-order ID vectors are found.
        if state.score + upper_score_rem < best.score {
            return NodeBound::Prune;
        }
    }

    if union_count < state.remaining_slots {
        return NodeBound::Prune;
    }
    if union_club < need_club || slots_with_club < need_club {
        return NodeBound::Prune;
    }
    if union_assoc < need_assoc || slots_with_assoc < need_assoc {
        return NodeBound::Prune;
    }
    if sum_slot_min_fee > u128::from(state.remaining_fee) {
        return NodeBound::Prune;
    }
    if sum_slot_min_weekly > u128::from(state.remaining_weekly) {
        return NodeBound::Prune;
    }

    if !cost_bound_feasible(
        prepared,
        &prepared.by_fee,
        &state.union_stamp,
        stamp,
        u128::from(state.remaining_fee),
        state.remaining_slots,
        need_club,
        need_assoc,
        |c| c.fee,
    ) {
        return NodeBound::Prune;
    }

    if !cost_bound_feasible(
        prepared,
        &prepared.by_weekly,
        &state.union_stamp,
        stamp,
        u128::from(state.remaining_weekly),
        state.remaining_slots,
        need_club,
        need_assoc,
        |c| c.weekly,
    ) {
        return NodeBound::Prune;
    }

    match best_mrv_slot {
        Some(slot) => NodeBound::Branch { slot },
        None => NodeBound::Prune,
    }
}

/// Deterministic MRV greedy pass used only to seed an initial feasible incumbent.
fn try_greedy_seed(prepared: &PreparedProblem, prefer_quota: bool) -> Option<BestSolution> {
    let mut state = SearchState::new(prepared);

    while state.remaining_slots > 0 {
        let need_club = prepared.min_club.saturating_sub(state.club_count);
        let need_assoc = prepared.min_association.saturating_sub(state.association_count);

        let mut chosen_slot: Option<usize> = None;
        let mut chosen_cand: Option<usize> = None;
        let mut min_avail = usize::MAX;

        for slot in 0..prepared.slots {
            if state.assigned_cand[slot].is_some() {
                continue;
            }
            let (lower, upper) = sym_bounds(prepared, &state, slot);
            let mut avail = 0usize;
            let mut first_feasible: Option<usize> = None;
            let mut best_quota_cand: Option<(usize, u8)> = None;

            for edge in &prepared.slot_candidates[slot] {
                if state.used[edge.cand] {
                    continue;
                }
                let c = &prepared.candidates[edge.cand];
                if c.fee > state.remaining_fee || c.weekly > state.remaining_weekly {
                    continue;
                }
                if !id_in_bounds(c.id, lower, upper) {
                    continue;
                }
                avail += 1;
                if first_feasible.is_none() {
                    first_feasible = Some(edge.cand);
                }
                if prefer_quota {
                    let gain = u8::from(need_club > 0 && c.club)
                        + u8::from(need_assoc > 0 && c.association);
                    if best_quota_cand.map_or(true, |(_, prev_gain)| gain > prev_gain) {
                        best_quota_cand = Some((edge.cand, gain));
                    }
                }
            }

            if avail == 0 {
                return None;
            }
            if avail < min_avail {
                min_avail = avail;
                chosen_slot = Some(slot);
                chosen_cand = if prefer_quota {
                    best_quota_cand.map(|(cand, _)| cand)
                } else {
                    first_feasible
                };
            }
        }

        let (slot, cand) = (chosen_slot?, chosen_cand?);
        assign_slot(prepared, &mut state, slot, cand);
    }

    if state.club_count >= prepared.min_club && state.association_count >= prepared.min_association {
        Some(BestSolution {
            ids: state.assigned_ids,
            score: state.score,
            fee_cents: prepared.fee_cap - state.remaining_fee,
            weekly_cents: prepared.weekly_cap - state.remaining_weekly,
            club_count: state.club_count,
            association_count: state.association_count,
        })
    } else {
        None
    }
}

fn seed_incumbent(prepared: &PreparedProblem, state: &mut SearchState) {
    if let Some(seed) = try_greedy_seed(prepared, false) {
        state.best = Some(seed);
    }
    if prepared.min_club > 0 || prepared.min_association > 0 {
        if let Some(seed) = try_greedy_seed(prepared, true) {
            let is_better = match &state.best {
                None => true,
                Some(best) => {
                    seed.score > best.score || (seed.score == best.score && seed.ids < best.ids)
                }
            };
            if is_better {
                state.best = Some(seed);
            }
        }
    }
}

fn into_solution(best: BestSolution) -> Result<Solution, String> {
    let score = i64::try_from(best.score)
        .map_err(|_| format!("total score {} does not fit in i64", best.score))?;
    Ok(Solution {
        ids: best.ids,
        score,
        fee_cents: best.fee_cents,
        weekly_cents: best.weekly_cents,
        club_count: best.club_count,
        association_count: best.association_count,
    })
}

/// Performs exactly one iteration of the DFS loop: re-opens the deepest frame,
/// releases its previous assignment, and consumes the next eligible sibling
/// edge. Assigning an edge is the only operation that counts a search node.
fn step_search(prepared: &PreparedProblem, state: &mut SearchState) {
    step_search_inner(prepared, state, &mut |_| {});
}

fn step_search_inner<F: FnMut(&[u64])>(
    prepared: &PreparedProblem,
    state: &mut SearchState,
    on_leaf: &mut F,
) {
    let Some(last_idx) = state.frames.len().checked_sub(1) else {
        return;
    };

    let (slot, prev_cand) = {
        let frame = &mut state.frames[last_idx];
        (frame.slot, frame.chosen_cand.take())
    };
    if let Some(cand) = prev_cand {
        unassign_slot(prepared, state, slot, cand);
    }

    let (lower, upper) = sym_bounds(prepared, state, slot);
    let next_cand = {
        let frame = &mut state.frames[last_idx];
        let edges = &prepared.slot_candidates[slot];
        debug_assert!(frame.edge_end <= edges.len());
        let mut found = None;
        while frame.edge_idx < frame.edge_end {
            let edge = edges[frame.edge_idx];
            frame.edge_idx += 1;
            if state.used[edge.cand] {
                continue;
            }
            let c = &prepared.candidates[edge.cand];
            if c.fee > state.remaining_fee || c.weekly > state.remaining_weekly {
                continue;
            }
            if !id_in_bounds(c.id, lower, upper) {
                continue;
            }
            found = Some(edge.cand);
            break;
        }
        found
    };

    let Some(cand) = next_cand else {
        state.frames.pop();
        return;
    };

    state.frames[last_idx].chosen_cand = Some(cand);
    assign_slot(prepared, state, slot, cand);
    state.nodes = state.nodes.saturating_add(1);

    if state.remaining_slots == 0 {
        on_leaf(&state.assigned_ids);
        if state.club_count >= prepared.min_club
            && state.association_count >= prepared.min_association
        {
            update_best(prepared, state);
        }
        unassign_slot(prepared, state, slot, cand);
        state.frames[last_idx].chosen_cand = None;
        return;
    }

    match analyze_node(prepared, state) {
        NodeBound::Prune => {
            state.pruned = state.pruned.saturating_add(1);
            unassign_slot(prepared, state, slot, cand);
            state.frames[last_idx].chosen_cand = None;
        }
        NodeBound::Branch { slot: next_slot } => {
            state.frames.push(SearchFrame {
                slot: next_slot,
                edge_idx: 0,
                edge_end: prepared.slot_candidates[next_slot].len(),
                chosen_cand: None,
            });
        }
    }
}

/// Legacy unsplit checkpoint layout version, accepted for durable migration.
const CHECKPOINT_VERSION_V1: u16 = 1;
/// Current checkpoint layout version carrying explicit `edge_end` bounds so
/// older readers reject split frontiers rather than overlapping.
const CHECKPOINT_VERSION: u16 = 2;

#[derive(Clone, Debug, Deserialize)]
struct CheckpointHeader {
    version: u16,
}

/// Serialized form of one legacy v1 unsplit DFS frame.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct FrameCheckpointV1 {
    slot: usize,
    edge_idx: usize,
    chosen_cand: Option<usize>,
}

/// Legacy v1 unsplit checkpoint payload, migrated to `edge_end = edges.len()`.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct CheckpointV1 {
    version: u16,
    problem_digest: String,
    nodes: u64,
    pruned: u64,
    started: bool,
    best: Option<Solution>,
    frames: Vec<FrameCheckpointV1>,
}

/// Serialized form of one DFS frame. Candidate indices are stable because
/// `prepare_problem` canonically sorts by ID, and the checkpoint binds the exact
/// serialized `Problem` so a different ordering is rejected on restore.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct FrameCheckpoint {
    slot: usize,
    edge_idx: usize,
    edge_end: usize,
    chosen_cand: Option<usize>,
}

/// Compact checkpoint payload: frontier, cumulative counters, incumbent,
/// version and problem digest. Deliberately excludes the player list, the
/// union-stamp scratch array, and every other transient array, so its size
/// scales with the slot count rather than the candidate pool.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Checkpoint {
    version: u16,
    problem_digest: String,
    nodes: u64,
    pruned: u64,
    started: bool,
    best: Option<Solution>,
    frames: Vec<FrameCheckpoint>,
}

/// Outer envelope carrying the checksum that detects byte-level corruption of
/// the payload before any of it is trusted.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct CheckpointFile {
    checksum: String,
    payload: String,
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn problem_digest(problem: &Problem) -> Result<String, String> {
    let bytes =
        serde_json::to_vec(problem).map_err(|error| format!("cannot serialize problem: {error}"))?;
    Ok(sha256_hex(&bytes))
}

fn saturate_i64(value: i128) -> i64 {
    if value > i128::from(i64::MAX) {
        i64::MAX
    } else if value < i128::from(i64::MIN) {
        i64::MIN
    } else {
        value as i64
    }
}

struct SplitPlan {
    split_idx: usize,
    retained_end: usize,
    sibling_frames: Vec<FrameCheckpoint>,
}

/// Deterministically chooses the shallowest pending frame with at least two
/// unvisited edges `[lo, hi)` and bisects it at `mid = lo + (hi - lo) / 2`.
///
/// Disjointness and completeness:
/// - Since `hi - lo >= 2`, we have `lo < mid < hi`, so `[lo, mid)` and
///   `[mid, hi)` are non-empty, disjoint, and cover `[lo, hi)` without gaps.
/// - Every active choice and descendant frame (`split_idx + 1..`) stays in
///   the retained frontier alongside the lower half `[lo, mid)`.
/// - Every ancestor frame (`0..split_idx`) retains its active choice in both
///   frontiers so the sibling replays the exact prefix, while the sibling sets
///   each ancestor's `edge_end = edge_idx` (empty tail) so ancestor tails are
///   explored solely by the retained frontier.
/// - The sibling places `split_idx` at `[mid, hi)` with `chosen_cand = None`,
///   so it never revisits the retained active choice (at `lo - 1 < mid`) or
///   its descendants.
fn compute_split_plan(state: &SearchState, started: bool) -> Option<SplitPlan> {
    if !started || state.frames.is_empty() {
        return None;
    }
    let (split_idx, split_frame) = state
        .frames
        .iter()
        .enumerate()
        .find(|(_, frame)| frame.edge_end.saturating_sub(frame.edge_idx) >= 2)?;
    let lo = split_frame.edge_idx;
    let hi = split_frame.edge_end;
    let mid = lo + (hi - lo) / 2;

    let mut sibling_frames = Vec::with_capacity(split_idx + 1);
    for frame in &state.frames[..split_idx] {
        sibling_frames.push(FrameCheckpoint {
            slot: frame.slot,
            edge_idx: frame.edge_idx,
            edge_end: frame.edge_idx,
            chosen_cand: frame.chosen_cand,
        });
    }
    sibling_frames.push(FrameCheckpoint {
        slot: split_frame.slot,
        edge_idx: mid,
        edge_end: hi,
        chosen_cand: None,
    });

    Some(SplitPlan {
        split_idx,
        retained_end: mid,
        sibling_frames,
    })
}

fn serialize_checkpoint(
    digest: &str,
    nodes: u64,
    pruned: u64,
    started: bool,
    best: Option<Solution>,
    frames: Vec<FrameCheckpoint>,
) -> Result<Vec<u8>, String> {
    let payload = Checkpoint {
        version: CHECKPOINT_VERSION,
        problem_digest: digest.to_string(),
        nodes,
        pruned,
        started,
        best,
        frames,
    };
    let payload = serde_json::to_string(&payload)
        .map_err(|error| format!("cannot serialize checkpoint: {error}"))?;
    let file = CheckpointFile {
        checksum: sha256_hex(payload.as_bytes()),
        payload,
    };
    serde_json::to_vec(&file)
        .map_err(|error| format!("cannot serialize checkpoint envelope: {error}"))
}

fn decode_checkpoint(
    problem: &Problem,
    prepared: &PreparedProblem,
    digest: &str,
    bytes: &[u8],
) -> Result<(SearchState, bool, u16), String> {
    let file: CheckpointFile = serde_json::from_slice(bytes)
        .map_err(|error| format!("checkpoint is not readable: {error}"))?;
    if sha256_hex(file.payload.as_bytes()) != file.checksum {
        return Err("checkpoint checksum does not match its payload".to_string());
    }
    let header: CheckpointHeader = serde_json::from_str(&file.payload)
        .map_err(|error| format!("checkpoint payload is not readable: {error}"))?;

    let (version, problem_digest_val, nodes, pruned, started, best, frames): (
        u16,
        String,
        u64,
        u64,
        bool,
        Option<Solution>,
        Vec<FrameCheckpoint>,
    ) = match header.version {
        CHECKPOINT_VERSION_V1 => {
            let legacy: CheckpointV1 = serde_json::from_str(&file.payload)
                .map_err(|error| format!("checkpoint payload is not readable: {error}"))?;
            let mut migrated = Vec::with_capacity(legacy.frames.len());
            for (depth, frame) in legacy.frames.into_iter().enumerate() {
                if frame.slot >= prepared.slots {
                    return Err(format!(
                        "checkpoint frame {depth} references unknown slot {}",
                        frame.slot
                    ));
                }
                let edge_end = prepared.slot_candidates[frame.slot].len();
                migrated.push(FrameCheckpoint {
                    slot: frame.slot,
                    edge_idx: frame.edge_idx,
                    edge_end,
                    chosen_cand: frame.chosen_cand,
                });
            }
            (
                legacy.version,
                legacy.problem_digest,
                legacy.nodes,
                legacy.pruned,
                legacy.started,
                legacy.best,
                migrated,
            )
        }
        CHECKPOINT_VERSION => {
            let current: Checkpoint = serde_json::from_str(&file.payload)
                .map_err(|error| format!("checkpoint payload is not readable: {error}"))?;
            (
                current.version,
                current.problem_digest,
                current.nodes,
                current.pruned,
                current.started,
                current.best,
                current.frames,
            )
        }
        other => {
            return Err(format!("unsupported checkpoint version {other}"));
        }
    };

    if problem_digest_val != digest {
        return Err("checkpoint was produced for a different problem".to_string());
    }

    let mut state = SearchState::new(prepared);
    state.nodes = nodes;
    state.pruned = pruned;

    if !started && !frames.is_empty() {
        return Err("checkpoint has search frames but never started".to_string());
    }

    let mut seen_slots = vec![false; prepared.slots];
    for (depth, frame) in frames.iter().enumerate() {
        if frame.slot >= prepared.slots {
            return Err(format!(
                "checkpoint frame {depth} references unknown slot {}",
                frame.slot
            ));
        }
        if std::mem::replace(&mut seen_slots[frame.slot], true) {
            return Err(format!(
                "checkpoint assigns slot {} more than once",
                frame.slot
            ));
        }
        let edges = &prepared.slot_candidates[frame.slot];
        if frame.edge_end > edges.len() {
            return Err(format!(
                "checkpoint frame {depth} edge end {} is out of range",
                frame.edge_end
            ));
        }
        if frame.edge_idx > frame.edge_end {
            return Err(format!(
                "checkpoint frame {depth} edge index {} is out of range",
                frame.edge_idx
            ));
        }
        match frame.chosen_cand {
            Some(cand) => {
                if cand >= prepared.candidates.len() {
                    return Err(format!(
                        "checkpoint frame {depth} references unknown candidate {cand}"
                    ));
                }
                let cursor = frame.edge_idx.checked_sub(1).ok_or_else(|| {
                    format!("checkpoint frame {depth} chose an edge it has not consumed")
                })?;
                if edges[cursor].cand != cand {
                    return Err(format!(
                        "checkpoint frame {depth} chosen candidate does not match edge at cursor {cursor}"
                    ));
                }
                let candidate = &prepared.candidates[cand];
                if state.used[cand] {
                    return Err(format!(
                        "checkpoint reuses candidate {}",
                        candidate.id
                    ));
                }
                if candidate.scores[frame.slot].is_none() {
                    return Err(format!(
                        "checkpoint assigns ineligible candidate {}",
                        candidate.id
                    ));
                }
                if candidate.fee > state.remaining_fee
                    || candidate.weekly > state.remaining_weekly
                {
                    return Err(format!(
                        "checkpoint assignment for candidate {} exceeds the remaining caps",
                        candidate.id
                    ));
                }
                let (lower, upper) = sym_bounds(prepared, &state, frame.slot);
                if !id_in_bounds(candidate.id, lower, upper) {
                    return Err(format!(
                        "checkpoint assignment for candidate {} violates symmetry bounds",
                        candidate.id
                    ));
                }
                assign_slot(prepared, &mut state, frame.slot, cand);
            }
            None => {
                if depth + 1 != frames.len() {
                    return Err(format!(
                        "checkpoint frame {depth} is unassigned but not the deepest frame"
                    ));
                }
            }
        }
    }

    // Rebuild the frontier itself; the replay above only restored the
    // derived scratch state of the active assignments.
    state.frames = frames
        .into_iter()
        .map(|frame| SearchFrame {
            slot: frame.slot,
            edge_idx: frame.edge_idx,
            edge_end: frame.edge_end,
            chosen_cand: frame.chosen_cand,
        })
        .collect();

    state.best = match best {
        None => None,
        Some(solution) => {
            let recomputed = evaluate(problem, &solution.ids)?;
            if recomputed != solution {
                return Err("checkpoint incumbent totals are inconsistent".to_string());
            }
            Some(BestSolution {
                ids: solution.ids,
                score: i128::from(solution.score),
                fee_cents: solution.fee_cents,
                weekly_cents: solution.weekly_cents,
                club_count: solution.club_count,
                association_count: solution.association_count,
            })
        }
    };

    Ok((state, started, version))
}

fn best_matches(a: &Option<BestSolution>, b: &Option<BestSolution>) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(x), Some(y)) => {
            x.ids == y.ids
                && x.score == y.score
                && x.fee_cents == y.fee_cents
                && x.weekly_cents == y.weekly_cents
                && x.club_count == y.club_count
                && x.association_count == y.association_count
        }
        _ => false,
    }
}

fn frames_match(a: &[SearchFrame], b: &[SearchFrame]) -> bool {
    a.len() == b.len()
        && a.iter().zip(b.iter()).all(|(x, y)| {
            x.slot == y.slot
                && x.edge_idx == y.edge_idx
                && x.edge_end == y.edge_end
                && x.chosen_cand == y.chosen_cand
        })
}

fn states_match(
    actual: &SearchState,
    actual_started: bool,
    expected: &SearchState,
    expected_started: bool,
) -> bool {
    actual_started == expected_started
        && actual.nodes == expected.nodes
        && actual.pruned == expected.pruned
        && best_matches(&actual.best, &expected.best)
        && frames_match(&actual.frames, &expected.frames)
}

/// Validates that `retained` and `sibling` match the exact deterministic split
/// of `before` for `problem`.
///
/// The scheduler supplies the previously acknowledged checkpoint as `before`.
/// `before` may be a legacy v1 unsplit checkpoint or a v2 checkpoint; both
/// `retained` and `sibling` must use the versioned split format (v2).
/// Forged, overlapping, gapped, mismatched, corrupt or foreign-problem
/// checkpoints are rejected.
pub fn validate_split(
    problem: &Problem,
    before: &[u8],
    retained: &[u8],
    sibling: &[u8],
) -> Result<(), String> {
    validate_problem(problem)?;
    let digest = problem_digest(problem)?;
    let prepared = prepare_problem(problem);

    let (mut before_state, before_started, _before_version) =
        decode_checkpoint(problem, &prepared, &digest, before)?;
    let (retained_state, retained_started, retained_version) =
        decode_checkpoint(problem, &prepared, &digest, retained)?;
    let (sibling_state, sibling_started, sibling_version) =
        decode_checkpoint(problem, &prepared, &digest, sibling)?;

    if retained_version != CHECKPOINT_VERSION {
        return Err(format!(
            "retained checkpoint must use version {CHECKPOINT_VERSION}, got {retained_version}"
        ));
    }
    if sibling_version != CHECKPOINT_VERSION {
        return Err(format!(
            "sibling checkpoint must use version {CHECKPOINT_VERSION}, got {sibling_version}"
        ));
    }

    let plan = compute_split_plan(&before_state, before_started)
        .ok_or_else(|| "before checkpoint is not splittable".to_string())?;

    before_state.frames[plan.split_idx].edge_end = plan.retained_end;
    if !states_match(
        &retained_state,
        retained_started,
        &before_state,
        before_started,
    ) {
        return Err("retained checkpoint does not match deterministic split".to_string());
    }

    let expected_sibling_frames: Vec<SearchFrame> = plan
        .sibling_frames
        .into_iter()
        .map(|frame| SearchFrame {
            slot: frame.slot,
            edge_idx: frame.edge_idx,
            edge_end: frame.edge_end,
            chosen_cand: frame.chosen_cand,
        })
        .collect();
    if !sibling_started
        || sibling_state.nodes != 0
        || sibling_state.pruned != 0
        || !best_matches(&sibling_state.best, &before_state.best)
        || !frames_match(&sibling_state.frames, &expected_sibling_frames)
    {
        return Err("sibling checkpoint does not match deterministic split".to_string());
    }

    Ok(())
}

/// Resumable form of the exact search.
///
/// The engine prepares the problem once and then advances the existing DFS
/// frontier in caller-sized node slices. Ranking, eligibility, greedy seeding,
/// symmetry breaking, pruning and node counting are identical to [`solve`].
#[derive(Clone, Debug)]
pub struct Engine {
    problem: Problem,
    prepared: PreparedProblem,
    state: SearchState,
    started: bool,
    /// Highest score available per slot, used only for safe progress bounds.
    slot_max: Vec<Option<i32>>,
    digest: String,
}

impl Engine {
    /// Validates the problem, prepares the immutable search structures, and
    /// seeds the greedy incumbent exactly as [`solve`] does.
    pub fn new(problem: &Problem) -> Result<Self, String> {
        validate_problem(problem)?;
        let prepared = prepare_problem(problem);
        let slot_max = prepared
            .slot_candidates
            .iter()
            .map(|edges| edges.first().map(|edge| edge.score))
            .collect();
        let digest = problem_digest(problem)?;
        let mut state = SearchState::new(&prepared);
        seed_incumbent(&prepared, &mut state);
        Ok(Self {
            problem: problem.clone(),
            prepared,
            state,
            started: false,
            slot_max,
            digest,
        })
    }

    /// Analyzes the root node once, on the first non-zero advance.
    fn start(&mut self) {
        if self.started {
            return;
        }
        self.started = true;
        self.state.nodes = self.state.nodes.saturating_add(1);
        match analyze_node(&self.prepared, &mut self.state) {
            NodeBound::Prune => {
                self.state.pruned = self.state.pruned.saturating_add(1);
            }
            NodeBound::Branch { slot } => {
                self.state.frames.push(SearchFrame {
                    slot,
                    edge_idx: 0,
                    edge_end: self.prepared.slot_candidates[slot].len(),
                    chosen_cand: None,
                });
            }
        }
    }

    /// Exhaustive coverage has happened only once every frame has been closed.
    fn is_complete(&self) -> bool {
        self.started && self.state.frames.is_empty()
    }

    /// Advances the search by at most `max_nodes` additional nodes.
    ///
    /// `max_nodes == 0` is read-only. Frame re-openings that consume no node do
    /// not count against the budget, and the budget is never overshot. Calling
    /// this after completion returns the unchanged terminal progress.
    pub fn advance(&mut self, max_nodes: u64) -> Result<Progress, String> {
        if max_nodes == 0 {
            return self.progress();
        }
        let start_nodes = self.state.nodes;
        self.start();
        while !self.is_complete() {
            if self.state.nodes.saturating_sub(start_nodes) >= max_nodes {
                break;
            }
            step_search(&self.prepared, &mut self.state);
        }
        self.progress()
    }

    /// Current incumbent, counters, completion flag and safe upper bound.
    pub fn progress(&self) -> Result<Progress, String> {
        let best = self.state.best.clone().map(into_solution).transpose()?;
        let complete = self.is_complete();
        let upper_bound = if complete {
            best.as_ref().map(|solution| solution.score)
        } else {
            let mut bound = self.state.best.as_ref().map(|incumbent| incumbent.score);
            if let Some(pending) = self.pending_upper_bound() {
                bound = Some(bound.map_or(pending, |current| current.max(pending)));
            }
            bound.map(saturate_i64)
        };
        Ok(Progress {
            best,
            nodes: self.state.nodes,
            pruned: self.state.pruned,
            complete,
            upper_bound,
        })
    }

    /// Stable digest of the exact serialized problem this engine was prepared
    /// from.
    ///
    /// A durable journal stores this value at submission time and compares it on
    /// every checkpoint save, so a stale engine built for a different problem is
    /// rejected without reparsing the checkpoint.
    pub fn digest(&self) -> &str {
        &self.digest
    }

    /// Upper bound over every pending branch: the current node and every
    /// ancestor frame's unexplored siblings.
    ///
    /// Bound safety: for the prefix fixed by frames `0..k`, any completion fills
    /// each still-unassigned slot with a candidate whose score is at most that
    /// slot's global maximum, so `prefix_score + Σ slot_max` dominates it even
    /// when scores are negative. Ignoring collisions, caps and quotas only
    /// loosens the bound. Every level is considered, so deeper negative
    /// assignments cannot hide a better ancestor sibling.
    fn pending_upper_bound(&self) -> Option<i128> {
        let mut assigned = vec![false; self.prepared.slots];
        let mut best = Self::level_bound(&self.slot_max, &assigned, 0);
        if !self.started {
            return best;
        }

        let mut prefix: i128 = 0;
        for frame in &self.state.frames {
            let Some(cand) = frame.chosen_cand else {
                break;
            };
            let candidate = &self.prepared.candidates[cand];
            let Some(score) = candidate.scores[frame.slot] else {
                break;
            };
            assigned[frame.slot] = true;
            prefix = prefix.saturating_add(i128::from(score));
            let level = Self::level_bound(&self.slot_max, &assigned, prefix);
            best = match (best, level) {
                (Some(current), Some(candidate)) => Some(current.max(candidate)),
                (current, candidate) => current.or(candidate),
            };
        }
        best
    }

    fn level_bound(slot_max: &[Option<i32>], assigned: &[bool], prefix: i128) -> Option<i128> {
        let mut total = prefix;
        for (slot, max) in slot_max.iter().enumerate() {
            if assigned[slot] {
                continue;
            }
            // A slot with no eligible candidate anywhere admits no completion.
            let max = (*max)?;
            total = total.saturating_add(i128::from(max));
        }
        Some(total)
    }

    /// Serializes the frontier and incumbent into a checksummed, versioned
    /// payload bound to this exact problem.
    pub fn checkpoint(&self) -> Result<Vec<u8>, String> {
        let frames = self
            .state
            .frames
            .iter()
            .map(|frame| FrameCheckpoint {
                slot: frame.slot,
                edge_idx: frame.edge_idx,
                edge_end: frame.edge_end,
                chosen_cand: frame.chosen_cand,
            })
            .collect();
        serialize_checkpoint(
            &self.digest,
            self.state.nodes,
            self.state.pruned,
            self.started,
            self.state.best.clone().map(into_solution).transpose()?,
            frames,
        )
    }

    /// Splits this engine's pending frontier into two disjoint halves.
    ///
    /// Returns `Ok(None)` without mutating `self` before the search starts,
    /// after exhaustion, or when no pending frame has at least two unvisited
    /// edges. Otherwise deterministically bisects the shallowest pending frame
    /// with remaining range `[lo, hi)` at `mid = lo + (hi - lo) / 2`:
    /// - `self` retains `[lo, mid)`, all active choices, descendants, and
    ///   existing node/pruned counts.
    /// - The returned sibling checkpoint replays only the ancestor prefix
    ///   (with each ancestor's `edge_end = edge_idx` to exhaust its tail),
    ///   owns `[mid, hi)` with no active choice or descendants, and starts
    ///   with `nodes = 0` and `pruned = 0`.
    /// - Both retain the current valid incumbent so strict-worse pruning stays
    ///   sound without losing ties.
    ///
    /// On error, `self` is left untouched. Prepared problem data is never
    /// cloned.
    pub fn split(&mut self) -> Result<Option<Vec<u8>>, String> {
        let Some(plan) = compute_split_plan(&self.state, self.started) else {
            return Ok(None);
        };
        let best = self.state.best.clone().map(into_solution).transpose()?;
        let sibling_bytes = serialize_checkpoint(
            &self.digest,
            0,
            0,
            true,
            best,
            plan.sibling_frames,
        )?;
        self.state.frames[plan.split_idx].edge_end = plan.retained_end;
        Ok(Some(sibling_bytes))
    }

    /// Rebuilds an engine from a checkpoint without re-running the search.
    ///
    /// Every frame is validated (slot range, duplicate slots, cursor/end range,
    /// exact chosen edge at cursor, eligibility, remaining caps, symmetry
    /// bounds) and the active assignments are replayed to recompute the derived
    /// scratch state. Legacy v1 unsplit checkpoints are migrated with
    /// `edge_end = edges.len()`. The incumbent is re-validated through
    /// [`evaluate`]. Corrupt, foreign or incompatible payloads return `Err` and
    /// never panic.
    pub fn restore(problem: &Problem, bytes: &[u8]) -> Result<Self, String> {
        validate_problem(problem)?;
        let digest = problem_digest(problem)?;
        let prepared = prepare_problem(problem);
        let (state, started, _version) = decode_checkpoint(problem, &prepared, &digest, bytes)?;
        let slot_max = prepared
            .slot_candidates
            .iter()
            .map(|edges| edges.first().map(|edge| edge.score))
            .collect();

        Ok(Self {
            problem: problem.clone(),
            prepared,
            state,
            started,
            slot_max,
            digest,
        })
    }

    /// Merges an externally produced incumbent.
    ///
    /// The assignment is independently re-evaluated against the raw problem, so
    /// inconsistent totals, ineligible edges, duplicate IDs or cap/quota
    /// violations are rejected. Only strictly better scores, or equal scores
    /// with lexicographically smaller original slot-order IDs, replace the
    /// incumbent.
    pub fn offer(&mut self, solution: &Solution) -> Result<bool, String> {
        let recomputed = evaluate(&self.problem, &solution.ids)?;
        if recomputed != *solution {
            return Err("offered solution totals are inconsistent with its assignment".to_string());
        }
        let candidate = BestSolution {
            ids: solution.ids.clone(),
            score: i128::from(solution.score),
            fee_cents: solution.fee_cents,
            weekly_cents: solution.weekly_cents,
            club_count: solution.club_count,
            association_count: solution.association_count,
        };
        let improves = match &self.state.best {
            None => true,
            Some(best) => {
                candidate.score > best.score
                    || (candidate.score == best.score && candidate.ids < best.ids)
            }
        };
        if improves {
            self.state.best = Some(candidate);
        }
        Ok(improves)
    }
}

/// Solves the recruitment problem exactly using deterministic branch and bound.
///
/// Returns `Ok(Outcome { best: None, .. })` when valid but infeasible, and
/// `Err(...)` for invalid problems (zero slots, zero/duplicate candidate IDs,
/// or mismatched score vector lengths).
pub fn solve(problem: &Problem) -> Result<Outcome, String> {
    let mut engine = Engine::new(problem)?;
    engine.start();
    while !engine.is_complete() {
        step_search(&engine.prepared, &mut engine.state);
    }
    Ok(Outcome {
        best: engine.state.best.clone().map(into_solution).transpose()?,
        nodes: engine.state.nodes,
        pruned: engine.state.pruned,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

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

    fn fixture() -> Problem {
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

    /// Returns an engine advanced far enough that at least two frames exist.
    fn engine_with_frames() -> (Problem, Engine) {
        let problem = fixture();
        let mut engine = Engine::new(&problem).expect("engine");
        for _ in 0..10_000 {
            if engine.state.frames.len() >= 2 || engine.is_complete() {
                break;
            }
            engine.advance(1).expect("advance");
        }
        assert!(engine.state.frames.len() >= 2, "fixture must have nested frames");
        (problem, engine)
    }

    fn decode(bytes: &[u8]) -> CheckpointFile {
        serde_json::from_slice(bytes).expect("checkpoint envelope")
    }

    fn payload_of(file: &CheckpointFile) -> Checkpoint {
        serde_json::from_str(&file.payload).expect("checkpoint payload")
    }

    fn seal(checkpoint: &Checkpoint) -> Vec<u8> {
        let payload = serde_json::to_string(checkpoint).expect("serialize payload");
        let file = CheckpointFile {
            checksum: sha256_hex(payload.as_bytes()),
            payload,
        };
        serde_json::to_vec(&file).expect("serialize envelope")
    }

    #[test]
    fn optimizer_rejects_out_of_range_edge_index() {
        let (problem, engine) = engine_with_frames();
        let file = decode(&engine.checkpoint().expect("checkpoint"));
        let mut checkpoint = payload_of(&file);
        checkpoint.frames[0].edge_idx = usize::MAX;
        let error = Engine::restore(&problem, &seal(&checkpoint)).unwrap_err();
        assert!(error.contains("out of range"), "unexpected error: {error}");
    }

    #[test]
    fn optimizer_rejects_unknown_slot_and_duplicate_frame_slots() {
        let (problem, engine) = engine_with_frames();
        let file = decode(&engine.checkpoint().expect("checkpoint"));

        let mut unknown_slot = payload_of(&file);
        unknown_slot.frames[0].slot = problem.slots + 3;
        let error = Engine::restore(&problem, &seal(&unknown_slot)).unwrap_err();
        assert!(error.contains("unknown slot"), "unexpected error: {error}");

        let mut duplicate_slot = payload_of(&file);
        duplicate_slot.frames[1].slot = duplicate_slot.frames[0].slot;
        let error = Engine::restore(&problem, &seal(&duplicate_slot)).unwrap_err();
        assert!(error.contains("more than once"), "unexpected error: {error}");
    }

    #[test]
    fn optimizer_rejects_unconsumed_and_unknown_chosen_candidate() {
        let (problem, engine) = engine_with_frames();
        let file = decode(&engine.checkpoint().expect("checkpoint"));

        let mut unconsumed = payload_of(&file);
        unconsumed.frames[0].edge_idx = 0;
        unconsumed.frames[0].chosen_cand = Some(0);
        let error = Engine::restore(&problem, &seal(&unconsumed)).unwrap_err();
        assert!(error.contains("has not consumed"), "unexpected error: {error}");

        let mut unknown = payload_of(&file);
        unknown.frames[0].edge_idx = 1;
        unknown.frames[0].chosen_cand = Some(usize::MAX - 1);
        let error = Engine::restore(&problem, &seal(&unknown)).unwrap_err();
        assert!(error.contains("unknown candidate"), "unexpected error: {error}");
    }

    #[test]
    fn optimizer_rejects_unassigned_frame_that_is_not_deepest() {
        let (problem, engine) = engine_with_frames();
        let file = decode(&engine.checkpoint().expect("checkpoint"));
        let mut checkpoint = payload_of(&file);
        assert!(checkpoint.frames.len() >= 2);
        checkpoint.frames[0].chosen_cand = None;
        let error = Engine::restore(&problem, &seal(&checkpoint)).unwrap_err();
        assert!(error.contains("deepest frame"), "unexpected error: {error}");
    }

    #[test]
    fn optimizer_rejects_frames_without_started_flag() {
        let (problem, engine) = engine_with_frames();
        let file = decode(&engine.checkpoint().expect("checkpoint"));
        let mut checkpoint = payload_of(&file);
        checkpoint.started = false;
        let error = Engine::restore(&problem, &seal(&checkpoint)).unwrap_err();
        assert!(error.contains("never started"), "unexpected error: {error}");
    }

    #[test]
    fn optimizer_rejects_wrong_version_and_checksum() {
        let (problem, engine) = engine_with_frames();
        let file = decode(&engine.checkpoint().expect("checkpoint"));

        let mut wrong_version = payload_of(&file);
        wrong_version.version = CHECKPOINT_VERSION + 1;
        let error = Engine::restore(&problem, &seal(&wrong_version)).unwrap_err();
        assert!(error.contains("unsupported checkpoint version"), "unexpected error: {error}");

        let mut wrong_checksum = file.clone();
        wrong_checksum.checksum = "00".repeat(32);
        let bytes = serde_json::to_vec(&wrong_checksum).expect("envelope");
        let error = Engine::restore(&problem, &bytes).unwrap_err();
        assert!(error.contains("checksum"), "unexpected error: {error}");
    }

    #[test]
    fn optimizer_rejects_tampered_incumbent_totals() {
        let problem = fixture();
        let mut engine = Engine::new(&problem).expect("engine");
        engine.advance(1000).expect("advance");
        let terminal = engine.progress().expect("progress");
        let best = terminal.best.expect("feasible");

        let file = decode(&engine.checkpoint().expect("checkpoint"));

        let mut inflated = payload_of(&file);
        inflated.best.as_mut().expect("incumbent").fee_cents += 1;
        let error = Engine::restore(&problem, &seal(&inflated)).unwrap_err();
        assert!(error.contains("inconsistent"), "unexpected error: {error}");

        let mut invalid = payload_of(&file);
        invalid.best.as_mut().expect("incumbent").ids[0] = 0;
        let error = Engine::restore(&problem, &seal(&invalid)).unwrap_err();
        assert!(error.contains("zero id"), "unexpected error: {error}");

        let mut missing = payload_of(&file);
        missing.best = Some(Solution {
            ids: best.ids.clone(),
            score: best.score,
            fee_cents: best.fee_cents,
            weekly_cents: best.weekly_cents,
            club_count: 0,
            association_count: 0,
        });
        if best.club_count > 0 || best.association_count > 0 {
            let error = Engine::restore(&problem, &seal(&missing)).unwrap_err();
            assert!(error.contains("inconsistent"), "unexpected error: {error}");
        }
    }

    fn advance_collecting_leaves(
        engine: &mut Engine,
        max_nodes: u64,
        leaves: &mut Vec<Vec<u64>>,
    ) {
        if max_nodes == 0 {
            return;
        }
        let start_nodes = engine.state.nodes;
        engine.start();
        while !engine.is_complete() {
            if engine.state.nodes.saturating_sub(start_nodes) >= max_nodes {
                break;
            }
            step_search_inner(&engine.prepared, &mut engine.state, &mut |ids| {
                leaves.push(ids.to_vec());
            });
        }
    }

    fn seal_value(value: &serde_json::Value) -> Vec<u8> {
        let payload = serde_json::to_string(value).expect("serialize payload");
        let file = CheckpointFile {
            checksum: sha256_hex(payload.as_bytes()),
            payload,
        };
        serde_json::to_vec(&file).expect("serialize envelope")
    }

    fn to_v1_bytes(engine: &Engine) -> Vec<u8> {
        let legacy = CheckpointV1 {
            version: CHECKPOINT_VERSION_V1,
            problem_digest: engine.digest.clone(),
            nodes: engine.state.nodes,
            pruned: engine.state.pruned,
            started: engine.started,
            best: engine
                .state
                .best
                .clone()
                .map(into_solution)
                .transpose()
                .expect("best"),
            frames: engine
                .state
                .frames
                .iter()
                .map(|frame| FrameCheckpointV1 {
                    slot: frame.slot,
                    edge_idx: frame.edge_idx,
                    chosen_cand: frame.chosen_cand,
                })
                .collect(),
        };
        let payload = serde_json::to_string(&legacy).expect("serialize v1");
        let file = CheckpointFile {
            checksum: sha256_hex(payload.as_bytes()),
            payload,
        };
        serde_json::to_vec(&file).expect("serialize v1 envelope")
    }

    /// Tied problem with distinct score columns (no symmetry collapsing) and zero
    /// score pruning, so every eligible permutation reaches a leaf.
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

    /// Tied symmetric problem with identical score columns so symmetry breaking
    /// stays active while splitting.
    fn tied_symmetric_problem() -> Problem {
        Problem {
            slots: 3,
            candidates: vec![
                cand(10, Some(0), Some(0), Some(false), Some(false), vec![Some(-5), Some(-5), Some(-5)]),
                cand(20, Some(0), Some(0), Some(false), Some(false), vec![Some(-5), Some(-5), Some(-5)]),
                cand(30, Some(0), Some(0), Some(false), Some(false), vec![Some(-5), Some(-5), Some(-5)]),
                cand(40, Some(0), Some(0), Some(false), Some(false), vec![Some(-5), Some(-5), Some(-5)]),
                cand(50, Some(0), Some(0), Some(false), Some(false), vec![Some(-5), Some(-5), Some(-5)]),
                cand(60, Some(0), Some(0), Some(false), Some(false), vec![Some(-5), Some(-5), Some(-5)]),
            ],
            fee_cap: 0,
            weekly_cap: 0,
            min_club: 0,
            min_association: 0,
        }
    }

    #[test]
    fn optimizer_rejects_cursor_mismatch_and_invalid_edge_end() {
        let (problem, mut engine) = engine_with_frames();
        // Advance until frame 0 has consumed at least 2 edges so edge_idx - 2 exists.
        for _ in 0..10_000 {
            if engine.state.frames.len() >= 2 && engine.state.frames[0].edge_idx >= 2 {
                break;
            }
            engine.advance(1).expect("advance");
        }
        assert!(engine.state.frames[0].edge_idx >= 2, "expected frame 0 at edge_idx >= 2");
        let file = decode(&engine.checkpoint().expect("checkpoint"));
        let base = payload_of(&file);

        // Choose an earlier consumed edge that does NOT match edge_idx - 1.
        let mut mismatched = base.clone();
        let slot = mismatched.frames[0].slot;
        let idx = mismatched.frames[0].edge_idx;
        let earlier_cand = engine.prepared.slot_candidates[slot][idx - 2].cand;
        assert_ne!(earlier_cand, engine.prepared.slot_candidates[slot][idx - 1].cand);
        mismatched.frames[0].chosen_cand = Some(earlier_cand);
        let error = Engine::restore(&problem, &seal(&mismatched)).unwrap_err();
        assert!(error.contains("does not match edge at cursor"), "unexpected error: {error}");

        // edge_end past edges.len().
        let mut end_oob = base.clone();
        end_oob.frames[0].edge_end = engine.prepared.slot_candidates[slot].len() + 1;
        let error = Engine::restore(&problem, &seal(&end_oob)).unwrap_err();
        assert!(error.contains("edge end"), "unexpected error: {error}");

        // edge_idx past edge_end.
        let mut cursor_past_end = base.clone();
        cursor_past_end.frames[0].edge_end = cursor_past_end.frames[0].edge_idx - 1;
        let error = Engine::restore(&problem, &seal(&cursor_past_end)).unwrap_err();
        assert!(error.contains("out of range"), "unexpected error: {error}");
    }

    #[test]
    fn optimizer_migrates_v1_and_enforces_schema_fields() {
        let (problem, engine) = engine_with_frames();
        let expected = solve(&problem).expect("solve");

        let v1_bytes = to_v1_bytes(&engine);
        let mut restored = Engine::restore(&problem, &v1_bytes).expect("restore v1");
        for (idx, frame) in restored.state.frames.iter().enumerate() {
            assert_eq!(frame.edge_end, restored.prepared.slot_candidates[frame.slot].len());
            assert_eq!(frame.edge_idx, engine.state.frames[idx].edge_idx);
            assert_eq!(frame.chosen_cand, engine.state.frames[idx].chosen_cand);
        }
        restored.advance(10_000).expect("finish restored v1");
        let progress = restored.progress().expect("progress");
        assert!(progress.complete);
        assert_eq!(progress.best, expected.best);

        // Smuggled edge_end inside v1 must be rejected.
        let v1_file = decode(&v1_bytes);
        let mut smuggled: serde_json::Value = serde_json::from_str(&v1_file.payload).expect("json");
        smuggled["frames"][0]["edge_end"] = serde_json::json!(1);
        assert!(Engine::restore(&problem, &seal_value(&smuggled)).is_err());

        // Missing edge_end inside v2 must be rejected.
        let v2_file = decode(&engine.checkpoint().expect("v2"));
        let mut missing_end: serde_json::Value = serde_json::from_str(&v2_file.payload).expect("json");
        missing_end["frames"][0].as_object_mut().expect("obj").remove("edge_end");
        assert!(Engine::restore(&problem, &seal_value(&missing_end)).is_err());
    }

    #[test]
    fn optimizer_split_proves_disjoint_union_of_remaining_leaf_ids() {
        for (problem, expected_leaf_count) in [
            (tied_asymmetric_problem(), 5 * 4 * 3), // 60 ordered permutations
            (tied_symmetric_problem(), 20),         // C(6, 3) = 20 ascending combinations
        ] {
            let serial = solve(&problem).expect("solve");

            // Reference: advance to nested frames, then collect remaining leaves.
            let mut reference = Engine::new(&problem).expect("engine");
            let mut prefix_leaves = Vec::new();
            advance_collecting_leaves(&mut reference, 4, &mut prefix_leaves);
            assert!(reference.state.frames.len() >= 2, "must have nested frames");

            let before_bytes = reference.checkpoint().expect("before");
            let mut expected_remaining = Vec::new();
            let mut ref_clone = reference.clone();
            advance_collecting_leaves(&mut ref_clone, u64::MAX, &mut expected_remaining);
            let expected_set: HashSet<Vec<u64>> = expected_remaining.iter().cloned().collect();
            assert_eq!(expected_set.len(), expected_remaining.len(), "serial leaves unique");

            let mut all_serial: HashSet<Vec<u64>> = prefix_leaves.iter().cloned().collect();
            all_serial.extend(expected_remaining);
            assert_eq!(all_serial.len(), expected_leaf_count);

            // Split recursively across restored children with interleaved advances.
            let mut queue: Vec<(Engine, u64, u64)> = vec![(
                Engine::restore(&problem, &before_bytes).expect("restore before"),
                reference.state.nodes,
                reference.state.pruned,
            )];
            let mut collected: Vec<Vec<u64>> = Vec::new();
            let mut added_nodes: u64 = 0;
            let mut added_pruned: u64 = 0;
            let mut splits_performed = 0usize;

            while let Some((mut worker, base_nodes, base_pruned)) = queue.pop() {
                if let Some(sibling_bytes) = worker.split().expect("split") {
                    splits_performed += 1;
                    let sibling = Engine::restore(&problem, &sibling_bytes).expect("restore sibling");
                    assert_eq!(sibling.state.nodes, 0);
                    assert_eq!(sibling.state.pruned, 0);
                    queue.push((sibling, 0, 0));
                }
                advance_collecting_leaves(&mut worker, 2, &mut collected);
                if worker.is_complete() {
                    added_nodes += worker.state.nodes - base_nodes;
                    added_pruned += worker.state.pruned - base_pruned;
                } else {
                    queue.push((worker, base_nodes, base_pruned));
                }
            }

            assert!(splits_performed >= 3, "expected nested splits, got {splits_performed}");

            // Direct proof: no duplicates, no overlaps, exact union with remaining leaves.
            let collected_set: HashSet<Vec<u64>> = collected.iter().cloned().collect();
            assert_eq!(
                collected.len(),
                collected_set.len(),
                "split leaves contain duplicate assignments"
            );
            assert_eq!(
                collected_set, expected_set,
                "split leaves do not equal remaining serial leaves"
            );
            assert_eq!(reference.state.nodes + added_nodes, serial.nodes);
            assert_eq!(reference.state.pruned + added_pruned, serial.pruned);
        }
    }

    #[test]
    fn optimizer_split_does_not_mutate_on_none_or_error() {
        let problem = fixture();
        // Before start.
        let mut engine = Engine::new(&problem).expect("engine");
        let before = engine.checkpoint().expect("before");
        assert!(engine.split().expect("split").is_none());
        assert_eq!(engine.checkpoint().expect("after"), before);

        // Single remaining edge per frame.
        engine.advance(1).expect("start root");
        for frame in &mut engine.state.frames {
            frame.edge_end = frame.edge_idx + 1;
        }
        let tight = engine.checkpoint().expect("tight");
        assert!(engine.split().expect("split").is_none());
        assert_eq!(engine.checkpoint().expect("after tight"), tight);

        // Error during sibling serialization leaves self unmutated.
        let mut failing = Engine::new(&problem).expect("engine");
        failing.advance(1).expect("start root");
        assert!(failing.state.frames[0].edge_end - failing.state.frames[0].edge_idx >= 2);
        let original_frames = failing.state.frames.clone();
        failing.state.best = Some(BestSolution {
            ids: vec![1, 2, 3, 4],
            score: i128::MAX,
            fee_cents: 0,
            weekly_cents: 0,
            club_count: 0,
            association_count: 0,
        });
        assert!(failing.split().is_err());
        assert_eq!(failing.state.frames[0].edge_end, original_frames[0].edge_end);
        assert_eq!(failing.state.frames[0].edge_idx, original_frames[0].edge_idx);

        // After completion.
        let mut done = Engine::new(&problem).expect("engine");
        done.advance(10_000).expect("complete");
        let terminal = done.checkpoint().expect("terminal");
        assert!(done.split().expect("split").is_none());
        assert_eq!(done.checkpoint().expect("after terminal"), terminal);
    }

    #[test]
    fn optimizer_validate_split_accepts_v1_before_and_rejects_forgeries() {
        let (problem, mut engine) = engine_with_frames();
        for _ in 0..10_000 {
            if engine.state.frames.len() >= 2
                && engine.state.frames[0].edge_end.saturating_sub(engine.state.frames[0].edge_idx) >= 2
            {
                break;
            }
            engine.advance(1).expect("advance");
        }
        let v1_before = to_v1_bytes(&engine);
        let sibling = engine.split().expect("split").expect("splittable");
        let retained = engine.checkpoint().expect("retained");

        validate_split(&problem, &v1_before, &retained, &sibling).expect("v1 before valid");

        // Reject ancestor tail left open in sibling.
        let mut engine_deep = Engine::restore(&problem, &v1_before).expect("restore");
        engine_deep.state.frames[0].edge_end = engine_deep.state.frames[0].edge_idx + 1;
        let deep_before = engine_deep.checkpoint().expect("deep before");
        let deep_sibling = engine_deep.split().expect("split deep").expect("splittable");
        let deep_retained = engine_deep.checkpoint().expect("deep retained");
        validate_split(&problem, &deep_before, &deep_retained, &deep_sibling).expect("deep valid");

        let mut bad_anc = payload_of(&decode(&deep_sibling));
        bad_anc.frames[0].edge_end += 1;
        assert!(validate_split(&problem, &deep_before, &deep_retained, &seal(&bad_anc)).is_err());

        // Reject sibling with active chosen_cand on split frame.
        let mut bad_choice = payload_of(&decode(&sibling));
        let slot = bad_choice.frames[0].slot;
        bad_choice.frames[0].edge_idx += 1;
        bad_choice.frames[0].chosen_cand = Some(engine.prepared.slot_candidates[slot][bad_choice.frames[0].edge_idx - 1].cand);
        assert!(validate_split(&problem, &v1_before, &retained, &seal(&bad_choice)).is_err());

        // Reject non-zero counters in sibling.
        let mut bad_nodes = payload_of(&decode(&sibling));
        bad_nodes.nodes = 1;
        assert!(validate_split(&problem, &v1_before, &retained, &seal(&bad_nodes)).is_err());

        let mut bad_pruned = payload_of(&decode(&sibling));
        bad_pruned.pruned = 1;
        assert!(validate_split(&problem, &v1_before, &retained, &seal(&bad_pruned)).is_err());

        // Reject v1 retained or v1 sibling.
        let v1_retained = to_v1_bytes(&engine);
        assert!(validate_split(&problem, &v1_before, &v1_retained, &sibling).is_err());
        let sib_engine = Engine::restore(&problem, &sibling).expect("sib engine");
        let v1_sibling = to_v1_bytes(&sib_engine);
        assert!(validate_split(&problem, &v1_before, &retained, &v1_sibling).is_err());
    }
}
