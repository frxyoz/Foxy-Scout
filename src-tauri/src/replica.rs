//! Replica-side cache and immutable snapshot pins for the distributed index.
//!
//! Compiled only with the `cluster-store` feature. A [`Replica`] reconciles the
//! canonical head manifest from PostgreSQL (or stages a manifest supplied by a
//! future transport), fetches only the shards it does not already hold, verifies
//! every payload, and atomically swaps the visible revision after complete
//! validation. Outbox events and wakeup notifications are treated only as
//! hints; the canonical head is always reconciled.
//!
//! Decoded shard blobs are cached behind [`Weak`] references. A blob stays
//! alive only while some [`PinnedRevision`] (current or historical) still holds
//! it, so dropping the last pin releases its unused shards.

use crate::index_store::{self, IndexedPlayer, Manifest, Partition, PARTITION_COUNT};
use postgres::Client;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Weak};

/// Observable counters for a replica instance.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ReplicaStats {
    /// Distinct outbox invalidation hints consumed by successful refreshes.
    pub events: u64,
    /// Partition references served from the live blob cache.
    pub hits: u64,
    /// Partition payloads fetched and verified from the store or a fetch closure.
    pub fetched_blobs: u64,
}

/// Immutable snapshot of one published revision and its decoded shards.
#[derive(Debug)]
pub struct PinnedRevision {
    pub manifest: Manifest,
    shards: Vec<Arc<Vec<IndexedPlayer>>>,
}

impl PinnedRevision {
    /// Returns the decoded rows of one shard, or an error for an out-of-range
    /// shard index.
    pub fn shard(&self, id: u16) -> Result<&[IndexedPlayer], String> {
        if id >= PARTITION_COUNT {
            return Err(format!("partition shard {id} is out of range"));
        }
        self.shards
            .get(usize::from(id))
            .map(|rows| rows.as_slice())
            .ok_or_else(|| format!("partition shard {id} is out of range"))
    }
}

/// Cache key includes shard membership, digest and count so equal payload bytes
/// can never alias a reference from a different shard or claim.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct BlobKey {
    shard: u16,
    digest: String,
    count: u64,
}

#[derive(Default)]
pub struct Replica {
    current: BTreeMap<String, Arc<PinnedRevision>>,
    cursors: BTreeMap<String, i64>,
    blobs: BTreeMap<BlobKey, Weak<Vec<IndexedPlayer>>>,
    stats: ReplicaStats,
}

impl Replica {
    /// Returns the current observable counters.
    pub fn stats(&self) -> ReplicaStats {
        self.stats.clone()
    }

    /// Returns the currently published snapshot for `career`, if any.
    pub fn current(&self, career: &str) -> Option<Arc<PinnedRevision>> {
        self.current.get(career).cloned()
    }

    /// Validates `manifest` and every referenced shard, sharing cached blobs and
    /// fetching only missing or changed ones through `fetch`.
    ///
    /// This is transport independent so a future gRPC worker can supply a
    /// remote payload fetcher. Nothing is exposed as current until the caller
    /// installs the returned revision; a missing, invalid or tampered payload
    /// fails the whole stage without mutating the cache or current snapshot.
    pub fn stage<F>(
        &mut self,
        manifest: Manifest,
        mut fetch: F,
    ) -> Result<Arc<PinnedRevision>, String>
    where
        F: FnMut(&Partition) -> Result<Vec<u8>, String>,
    {
        validate_manifest(&manifest)?;

        let mut slots: Vec<Option<Arc<Vec<IndexedPlayer>>>> =
            vec![None; usize::from(PARTITION_COUNT)];
        let mut pending: Vec<(usize, BlobKey, Partition)> = Vec::new();
        let mut hits = 0u64;
        for (index, partition) in manifest.partitions.iter().enumerate() {
            let key = BlobKey {
                shard: partition.shard,
                digest: partition.digest.clone(),
                count: partition.count,
            };
            if let Some(existing) = self.blobs.get(&key).and_then(Weak::upgrade) {
                hits += 1;
                slots[index] = Some(existing);
            } else {
                pending.push((index, key, partition.clone()));
            }
        }

        let mut fetched = 0u64;
        let mut new_entries: Vec<(usize, BlobKey)> = Vec::with_capacity(pending.len());
        for (index, key, partition) in pending {
            let payload = fetch(&partition)?;
            let rows = index_store::decode_partition(&payload, &partition)?;
            slots[index] = Some(Arc::new(rows));
            new_entries.push((index, key));
            fetched += 1;
        }

        let shards: Vec<Arc<Vec<IndexedPlayer>>> = slots
            .into_iter()
            .map(|slot| slot.expect("every manifest partition is resolved"))
            .collect();
        for (index, key) in new_entries {
            self.blobs.insert(key, Arc::downgrade(&shards[index]));
        }
        self.blobs.retain(|_, weak| weak.strong_count() > 0);
        self.stats.hits += hits;
        self.stats.fetched_blobs += fetched;
        Ok(Arc::new(PinnedRevision { manifest, shards }))
    }

    /// Publishes an already staged revision as the current snapshot of its
    /// career. Historical pins already handed out stay valid.
    pub fn install(&mut self, revision: Arc<PinnedRevision>) {
        self.current
            .insert(revision.manifest.career.clone(), revision);
    }

    /// Reconciles `career` against the canonical published head.
    ///
    /// Per-career outbox events are consumed as invalidation hints only, in
    /// ascending event ID order; the head manifest is always read and compared
    /// even when no events exist or a gap is present. Only missing or changed
    /// shards are fetched. On any error the previous current snapshot and
    /// outbox cursor remain untouched.
    pub fn refresh(
        &mut self,
        client: &mut Client,
        career: &str,
    ) -> Result<Arc<PinnedRevision>, String> {
        if career.trim().is_empty() {
            return Err("career scope must not be blank".into());
        }
        let cursor = self.cursors.get(career).copied().unwrap_or(0);
        let events = client
            .query(
                "SELECT id, revision, shard FROM foxy_scout.outbox
                 WHERE career = $1 AND id > $2 ORDER BY id",
                &[&career, &cursor],
            )
            .map_err(|failure| format!("read career outbox events: {failure}"))?;
        let mut next_cursor = cursor;
        let mut seen_ids = BTreeSet::new();
        let mut seen_hints: BTreeSet<(String, i16)> = BTreeSet::new();
        let mut event_count = 0u64;
        for row in events {
            let id: i64 = row.get(0);
            let revision: String = row.get(1);
            let shard: i16 = row.get(2);
            if id > next_cursor {
                next_cursor = id;
            }
            if seen_ids.insert(id) && seen_hints.insert((revision, shard)) {
                event_count += 1;
            }
        }

        let manifest = index_store::head(client, career)?
            .ok_or_else(|| format!("career {career} has no published revision"))?;
        let revision = self.stage(manifest, |partition| {
            index_store::read_payload(client, partition)
        })?;

        self.current.insert(career.to_string(), Arc::clone(&revision));
        self.cursors.insert(career.to_string(), next_cursor);
        self.stats.events += event_count;
        Ok(revision)
    }

    /// Loads and pins an immutable historical revision of `career` without
    /// changing the current snapshot or the published head.
    pub fn pin(
        &mut self,
        client: &mut Client,
        career: &str,
        revision: &str,
    ) -> Result<Arc<PinnedRevision>, String> {
        let manifest = index_store::manifest(client, career, revision)?;
        self.stage(manifest, |partition| {
            index_store::read_payload(client, partition)
        })
    }
}

fn validate_manifest(manifest: &Manifest) -> Result<(), String> {
    if manifest.career.trim().is_empty() {
        return Err("career scope must not be blank".into());
    }
    if manifest.revision.trim().is_empty() {
        return Err("revision must not be blank".into());
    }
    if manifest.partitions.len() != usize::from(PARTITION_COUNT) {
        return Err(format!(
            "revision {} manifest references {} partitions instead of {PARTITION_COUNT}",
            manifest.revision,
            manifest.partitions.len()
        ));
    }
    for (index, partition) in manifest.partitions.iter().enumerate() {
        if usize::from(partition.shard) != index {
            return Err(format!(
                "revision {} manifest partitions are not ordered by shard",
                manifest.revision
            ));
        }
        let digest = &partition.digest;
        if digest.len() != 64
            || !digest
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        {
            return Err(format!(
                "revision {} manifest has an invalid digest for shard {index}",
                manifest.revision
            ));
        }
    }
    Ok(())
}
