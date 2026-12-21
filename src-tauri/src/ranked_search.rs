//! Deterministic, pure-Rust ranked scouting search kernel.
//!
//! Operates purely on [`ScoutPlayer`] slices and serializable query/result
//! contracts with no database, network, or feature-flag dependencies.

use crate::scouting::{self, ScoreSpec, ScoutPlayer};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, BinaryHeap, HashSet};

/// Schema version mixed into [`query_digest`].
pub const QUERY_DIGEST_VERSION: u16 = 1;

const DIGEST_DOMAIN: &[u8] = b"foxy-scout-ranked-search-query\0";
const MICROS_PER_UNIT: u128 = 1_000_000;

/// Declarative ranked search query over one immutable save revision.
///
/// Monetary bounds (`market_under`, `weekly_at_most`) are expressed in minor
/// units of the selected display currency, converted against canonical USD
/// cents via `usd_per_unit_micros` using exact `u128` cross-products.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Query {
    pub revision: String,
    pub role: ScoreSpec,
    pub age_under: Option<u8>,
    pub market_under: Option<u64>,
    pub weekly_at_most: Option<u64>,
    pub usd_per_unit_micros: u64,
    pub k: usize,
}

/// One ranked match ordered by `score` descending, then `id` ascending.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hit {
    pub id: u64,
    pub score: i32,
}

/// Deterministic top-K result produced by scanning one shard.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShardResult {
    pub revision: String,
    pub query_digest: String,
    pub shard: u16,
    pub hits: Vec<Hit>,
    pub matched: u64,
    pub scanned: u64,
}

/// Merged ranked result across expected shards with explicit completeness.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ranking {
    pub hits: Vec<Hit>,
    pub missing: Vec<u16>,
    pub matched: u64,
    pub scanned: u64,
    pub complete: bool,
}

fn cmp_rank(a: &Hit, b: &Hit) -> Ordering {
    b.score.cmp(&a.score).then_with(|| a.id.cmp(&b.id))
}

/// Wrapper that orders the *worst* rank as `Greater` so a `BinaryHeap` acts
/// as a bounded top-K structure whose root is evicted first.
#[derive(Eq, PartialEq)]
struct WorstFirst(Hit);

impl Ord for WorstFirst {
    fn cmp(&self, other: &Self) -> Ordering {
        cmp_rank(&self.0, &other.0)
    }
}

impl PartialOrd for WorstFirst {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

fn push_bounded(heap: &mut BinaryHeap<WorstFirst>, hit: Hit, k: usize) {
    let candidate = WorstFirst(hit);
    if heap.len() < k {
        heap.push(candidate);
    } else if let Some(mut worst) = heap.peek_mut() {
        if candidate < *worst {
            *worst = candidate;
        }
    }
}

fn validate_query_base(query: &Query) -> Result<(), String> {
    if query.revision.trim().is_empty() {
        return Err("query revision must not be blank".to_string());
    }
    scouting::validate_spec(&query.role)?;
    if query.usd_per_unit_micros == 0 {
        return Err("usd_per_unit_micros must be greater than zero".to_string());
    }
    Ok(())
}

fn validate_query(query: &Query) -> Result<(), String> {
    validate_query_base(query)?;
    if query.k == 0 {
        return Err("k must be greater than zero".to_string());
    }
    Ok(())
}

fn feed_str(hasher: &mut Sha256, value: &str) {
    let bytes = value.as_bytes();
    hasher.update((bytes.len() as u64).to_be_bytes());
    hasher.update(bytes);
}

fn feed_opt_u8(hasher: &mut Sha256, value: Option<u8>) {
    match value {
        None => hasher.update([0u8]),
        Some(v) => {
            hasher.update([1u8, v]);
        }
    }
}

fn feed_opt_u64(hasher: &mut Sha256, value: Option<u64>) {
    match value {
        None => hasher.update([0u8]),
        Some(v) => {
            hasher.update([1u8]);
            hasher.update(v.to_be_bytes());
        }
    }
}

/// Computes a versioned, deterministic lowercase-hex SHA-256 digest of `query`.
///
/// Rejects blank revisions, invalid role specs, zero conversion rates, and `k == 0`.
pub fn query_digest(query: &Query) -> Result<String, String> {
    validate_query(query)?;

    let mut hasher = Sha256::new();
    hasher.update(DIGEST_DOMAIN);
    hasher.update(QUERY_DIGEST_VERSION.to_be_bytes());
    feed_str(&mut hasher, &query.revision);
    hasher.update(query.role.version.to_be_bytes());
    feed_str(&mut hasher, &query.role.position);
    hasher.update([query.role.min_familiarity]);
    hasher.update((query.role.weights.len() as u64).to_be_bytes());
    for (attr, &weight) in &query.role.weights {
        feed_str(&mut hasher, attr);
        hasher.update(weight.to_be_bytes());
    }
    feed_opt_u8(&mut hasher, query.age_under);
    feed_opt_u64(&mut hasher, query.market_under);
    feed_opt_u64(&mut hasher, query.weekly_at_most);
    hasher.update(query.usd_per_unit_micros.to_be_bytes());
    hasher.update((query.k as u64).to_be_bytes());

    Ok(hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect())
}

pub(crate) fn matches_predicates(player: &ScoutPlayer, query: &Query) -> bool {
    if let Some(limit) = query.age_under {
        match player.age {
            Some(age) if age < limit => {}
            _ => return false,
        }
    }
    let rate = u128::from(query.usd_per_unit_micros);
    if let Some(limit) = query.market_under {
        match player.market_cents {
            Some(cents) if u128::from(cents) * MICROS_PER_UNIT < u128::from(limit) * rate => {}
            _ => return false,
        }
    }
    if let Some(limit) = query.weekly_at_most {
        match player.weekly_cents {
            Some(cents) if u128::from(cents) * MICROS_PER_UNIT <= u128::from(limit) * rate => {}
            _ => return false,
        }
    }
    true
}

/// Scans one shard and returns its bounded top-`k` hits and exact counts.
///
/// Rejects invalid queries, zero player IDs, and duplicate player IDs across
/// all rows in `players`. Missing compared fields or missing scoring evidence
/// never match.
pub fn search_shard(
    query: &Query,
    shard: u16,
    players: &[ScoutPlayer],
) -> Result<ShardResult, String> {
    let digest = query_digest(query)?;
    let scanned = u64::try_from(players.len())
        .map_err(|_| "shard player count overflows u64".to_string())?;

    let mut seen_ids = HashSet::with_capacity(players.len());
    // Do not preallocate `query.k`; untrusted callers may pass very large `k`.
    let mut heap = BinaryHeap::new();
    let mut matched: u64 = 0;

    for player in players {
        if player.id == 0 {
            return Err("player id must be a positive integer".to_string());
        }
        if !seen_ids.insert(player.id) {
            return Err(format!("duplicate player id {} in shard {shard}", player.id));
        }
        if !matches_predicates(player, query) {
            continue;
        }
        let Some(breakdown) = scouting::score(player, &query.role)? else {
            continue;
        };
        matched = matched
            .checked_add(1)
            .ok_or_else(|| "matched count overflows u64".to_string())?;
        push_bounded(
            &mut heap,
            Hit {
                id: player.id,
                score: breakdown.score,
            },
            query.k,
        );
    }

    let hits = heap.into_sorted_vec().into_iter().map(|w| w.0).collect();

    Ok(ShardResult {
        revision: query.revision.clone(),
        query_digest: digest,
        shard,
        hits,
        matched,
        scanned,
    })
}

fn validate_shard_result(
    resp: &ShardResult,
    query: &Query,
    expected_digest: &str,
    expected_shards: &BTreeSet<u16>,
) -> Result<(), String> {
    if resp.revision != query.revision {
        return Err(format!(
            "shard {} revision mismatch: expected '{}', got '{}'",
            resp.shard, query.revision, resp.revision
        ));
    }
    if resp.query_digest != expected_digest {
        return Err(format!(
            "shard {} query digest mismatch: expected '{}', got '{}'",
            resp.shard, expected_digest, resp.query_digest
        ));
    }
    if !expected_shards.contains(&resp.shard) {
        return Err(format!("unexpected shard {}", resp.shard));
    }
    if resp.matched > resp.scanned {
        return Err(format!(
            "shard {} matched ({}) exceeds scanned ({})",
            resp.shard, resp.matched, resp.scanned
        ));
    }
    let expected_hits_len = usize::try_from(resp.matched)
        .ok()
        .map_or(query.k, |m| m.min(query.k));
    if resp.hits.len() != expected_hits_len {
        return Err(format!(
            "shard {} hit count ({}) does not match min(matched={}, k={})",
            resp.shard,
            resp.hits.len(),
            resp.matched,
            query.k
        ));
    }

    let mut seen_ids = HashSet::with_capacity(resp.hits.len());
    let mut prev: Option<&Hit> = None;
    for hit in &resp.hits {
        if hit.id == 0 {
            return Err(format!("shard {} contains zero hit id", resp.shard));
        }
        if !seen_ids.insert(hit.id) {
            return Err(format!(
                "shard {} contains duplicate hit id {}",
                resp.shard, hit.id
            ));
        }
        if let Some(previous) = prev {
            if cmp_rank(previous, hit) != Ordering::Less {
                return Err(format!("shard {} hits are not strictly ordered", resp.shard));
            }
        }
        prev = Some(hit);
    }
    Ok(())
}

/// Deterministically merges shard responses into a bounded top-`k` ranking.
///
/// Validates query scope, digest, expected shards, lengths, counts, ordering,
/// and uniqueness. Identical retries for the same shard are deduplicated;
/// conflicting duplicates, unexpected shards, and cross-shard duplicate hits
/// are rejected. Never sets `complete = true` while any expected shard is missing.
pub fn merge(
    query: &Query,
    expected: &[u16],
    responses: &[ShardResult],
) -> Result<Ranking, String> {
    let expected_digest = query_digest(query)?;

    let mut expected_shards = BTreeSet::new();
    for &shard in expected {
        if !expected_shards.insert(shard) {
            return Err(format!("duplicate expected shard {shard}"));
        }
    }

    let mut accepted: BTreeMap<u16, &ShardResult> = BTreeMap::new();
    for resp in responses {
        validate_shard_result(resp, query, &expected_digest, &expected_shards)?;
        if let Some(existing) = accepted.get(&resp.shard) {
            if *existing != resp {
                return Err(format!(
                    "conflicting duplicate response for shard {}",
                    resp.shard
                ));
            }
            continue;
        }
        accepted.insert(resp.shard, resp);
    }

    let mut global_ids = HashSet::new();
    // Do not preallocate `query.k`; untrusted callers may pass very large `k`.
    let mut heap = BinaryHeap::new();
    let mut matched: u64 = 0;
    let mut scanned: u64 = 0;

    for resp in accepted.values() {
        matched = matched
            .checked_add(resp.matched)
            .ok_or_else(|| "merged matched count overflows u64".to_string())?;
        scanned = scanned
            .checked_add(resp.scanned)
            .ok_or_else(|| "merged scanned count overflows u64".to_string())?;
        for hit in &resp.hits {
            if !global_ids.insert(hit.id) {
                return Err(format!("cross-shard duplicate hit id {}", hit.id));
            }
            push_bounded(&mut heap, hit.clone(), query.k);
        }
    }

    let missing: Vec<u16> = expected_shards
        .into_iter()
        .filter(|shard| !accepted.contains_key(shard))
        .collect();
    let complete = missing.is_empty();
    let hits = heap.into_sorted_vec().into_iter().map(|w| w.0).collect();

    Ok(Ranking {
        hits,
        missing,
        matched,
        scanned,
        complete,
    })
}

/// Returns every matching player sorted by rank order, ignoring `query.k`,
/// for untruncated local export.
pub fn full_scan(query: &Query, players: &[ScoutPlayer]) -> Result<Vec<Hit>, String> {
    validate_query_base(query)?;

    let mut seen_ids = HashSet::with_capacity(players.len());
    let mut hits = Vec::new();

    for player in players {
        if player.id == 0 {
            return Err("player id must be a positive integer".to_string());
        }
        if !seen_ids.insert(player.id) {
            return Err(format!("duplicate player id {}", player.id));
        }
        if !matches_predicates(player, query) {
            continue;
        }
        let Some(breakdown) = scouting::score(player, &query.role)? else {
            continue;
        };
        hits.push(Hit {
            id: player.id,
            score: breakdown.score,
        });
    }

    hits.sort_by(cmp_rank);
    Ok(hits)
}
