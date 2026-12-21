//! Optional PostgreSQL revision store for distributed scouting.
//!
//! Compiled only with the `cluster-store` feature. A publication is scoped to a
//! single career, serialized by a transaction-scoped advisory lock, and stored as
//! an immutable revision manifest plus a transactional outbox entry for every
//! shard whose content changed. Players are split into 64 stable content shards
//! so a replica can fetch only the partitions it is missing and verify each
//! payload against its SHA-256 digest.
//!
//! No raw save data is stored: callers pass already projected [`ScoutPlayer`]
//! rows. Blobs are content addressed and immutable; revisions and their parent
//! links are retained so a pinned historical manifest stays readable.
//!
//! Each revision records a digest of the exact normalized input it was built
//! from, so an altered retry is rejected even when it would merge to the same
//! dataset. An incomplete import reads and rewrites only the parent shards it
//! actually touches; every other partition reference is carried unchanged.

use crate::scouting::ScoutPlayer;
use postgres::Client;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};

/// Number of stable content shards referenced by every manifest.
pub const PARTITION_COUNT: u16 = 64;
/// Version of the canonical partition payload encoding.
pub const PAYLOAD_VERSION: u16 = 1;
/// Version of the canonical publication-input encoding bound to each revision.
pub const INPUT_VERSION: u16 = 1;
/// Highest schema version understood by this build.
pub const SCHEMA_VERSION: i32 = 2;
/// Fixed PostgreSQL notification channel for opaque publication wakeups.
pub const WAKEUP_CHANNEL: &str = "foxy_index";

const MIGRATION_SQL: &str = include_str!("../migrations/001_index.sql");
/// Advisory lock key that serializes schema migrations across connections.
const MIGRATION_LOCK: i64 = 0x666f_7879_7363_6f75;

/// A projected player row plus the importing career's own-club flag.
///
/// `my_club` stays `None` when the import could not establish ownership; it is
/// never inferred from unrelated fields.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct IndexedPlayer {
    pub player: ScoutPlayer,
    pub my_club: Option<bool>,
}

/// Reference to one shard of a revision: stable shard index, content digest and
/// the number of players it contains.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Partition {
    pub shard: u16,
    pub digest: String,
    pub count: u64,
}

/// Immutable description of one published revision of a career.
///
/// `partitions` always holds exactly [`PARTITION_COUNT`] references ordered by
/// shard index, including empty shards.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Manifest {
    pub career: String,
    pub revision: String,
    pub parent: Option<String>,
    pub partitions: Vec<Partition>,
}

/// Canonical, versioned payload of a single shard.
#[derive(Serialize, Deserialize)]
struct PartitionPayload {
    version: u16,
    players: Vec<IndexedPlayer>,
}

fn db_error(context: &str, failure: postgres::Error) -> String {
    format!("{context}: {failure}")
}

/// Applies the index store migrations transactionally and idempotently.
///
/// Re-running is harmless. A database migrated by a newer build is rejected
/// rather than downgraded, so an older process never misreads new columns.
pub fn migrate(client: &mut Client) -> Result<(), String> {
    let mut tx = client
        .transaction()
        .map_err(|failure| db_error("begin index store migration", failure))?;
    tx.execute("SELECT pg_advisory_xact_lock($1)", &[&MIGRATION_LOCK])
        .map_err(|failure| db_error("lock index store migration", failure))?;
    tx.batch_execute(
        "CREATE SCHEMA IF NOT EXISTS foxy_scout;
         CREATE TABLE IF NOT EXISTS foxy_scout.schema_version (
             version integer PRIMARY KEY,
             applied_at timestamptz NOT NULL DEFAULT now()
         );",
    )
    .map_err(|failure| db_error("prepare index store migration bookkeeping", failure))?;

    let current: Option<i32> = tx
        .query_one("SELECT max(version) FROM foxy_scout.schema_version", &[])
        .map_err(|failure| db_error("read index store schema version", failure))?
        .get(0);
    if let Some(version) = current {
        if version > SCHEMA_VERSION {
            return Err(format!(
                "index store schema version {version} is newer than supported version {SCHEMA_VERSION}"
            ));
        }
    }
    if current != Some(SCHEMA_VERSION) {
        tx.batch_execute(MIGRATION_SQL)
            .map_err(|failure| db_error("apply index store migration", failure))?;
        tx.execute(
            "INSERT INTO foxy_scout.schema_version (version) VALUES ($1) ON CONFLICT (version) DO NOTHING",
            &[&SCHEMA_VERSION],
        )
        .map_err(|failure| db_error("record index store schema version", failure))?;
    }

    tx.commit()
        .map_err(|failure| db_error("commit index store migration", failure))
}

/// Publishes `rows` as a revision of `career`.
///
/// `expected_parent` must equal the current head (`None` only when the career has
/// no head yet); otherwise the publication is rejected as stale. A `complete`
/// import replaces the whole dataset, including deletions. An incomplete import
/// upserts only the supplied rows and preserves rows the caller omitted; only
/// the parent shards it touches are decoded and re-encoded.
///
/// Repeating an already published revision is idempotent only when the
/// normalized input (ordered rows, `complete` flag, `expected_parent`) matches
/// exactly what was published; reordering rows is equivalent. Reusing a
/// revision name with different input, or republishing a historical revision,
/// conflicts. Revisions published before input digests were recorded cannot be
/// verified as retries and are rejected explicitly.
pub fn publish(
    client: &mut Client,
    career: &str,
    revision: &str,
    expected_parent: Option<&str>,
    rows: &[IndexedPlayer],
    complete: bool,
) -> Result<Manifest, String> {
    validate_scope(career, revision)?;
    if let Some(parent) = expected_parent {
        if parent.trim().is_empty() {
            return Err("expected parent must not be blank".into());
        }
    }
    let incoming = collect_rows(rows)?;
    let input_digest = digest_input(expected_parent, complete, &incoming)?;

    let mut tx = client
        .transaction()
        .map_err(|failure| db_error("begin publication", failure))?;
    // Serialize publications per career without blocking unrelated careers.
    tx.execute("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))", &[&career])
        .map_err(|failure| db_error("lock career publication", failure))?;

    let head_revision: Option<String> = tx
        .query_opt("SELECT revision FROM foxy_scout.head WHERE career = $1", &[&career])
        .map_err(|failure| db_error("read career head", failure))?
        .map(|row| row.get(0));

    if head_revision.as_deref() == Some(revision) {
        // Retry of the current revision: accept only the exact recorded input.
        let existing = load_manifest(&mut tx, career, revision)?;
        if existing.parent.as_deref() != expected_parent {
            return Err(format!(
                "publication conflict: revision {revision} is already published with parent {:?}",
                existing.parent
            ));
        }
        let stored = load_input_digest(&mut tx, career, revision)?;
        let Some(stored) = stored else {
            return Err(format!(
                "publication conflict: revision {revision} was published without a recorded input digest and cannot be verified as an identical retry; publish a new revision"
            ));
        };
        if stored != input_digest {
            return Err(format!(
                "publication conflict: revision {revision} is already published from a different input"
            ));
        }
        tx.commit()
            .map_err(|failure| db_error("commit idempotent publication", failure))?;
        return Ok(existing);
    }

    if expected_parent != head_revision.as_deref() {
        return Err(format!(
            "stale parent: expected {expected_parent:?} but the head is {head_revision:?}"
        ));
    }

    let already_published: Option<String> = tx
        .query_opt(
            "SELECT revision FROM foxy_scout.revision WHERE career = $1 AND revision = $2",
            &[&career, &revision],
        )
        .map_err(|failure| db_error("check existing revision", failure))?
        .map(|row| row.get(0));
    if already_published.is_some() {
        return Err(format!(
            "publication conflict: revision {revision} is already published for this career"
        ));
    }

    let parent_manifest = match &head_revision {
        Some(parent) => Some(load_manifest(&mut tx, career, parent)?),
        None => None,
    };

    // A complete import rewrites every shard from scratch so deletions are
    // detected; an incomplete import rewrites only the shards its rows touch.
    let built: Vec<(Partition, Option<Vec<u8>>)> = if complete {
        build_partitions(&incoming)?
            .into_iter()
            .map(|(partition, payload)| (partition, Some(payload)))
            .collect()
    } else {
        build_incremental(&mut tx, parent_manifest.as_ref(), &incoming)?
    };
    let partitions: Vec<Partition> = built.iter().map(|(partition, _)| partition.clone()).collect();

    let digests: Vec<String> = partitions.iter().map(|part| part.digest.clone()).collect();
    let known: BTreeSet<String> = tx
        .query(
            "SELECT digest FROM foxy_scout.player_blob WHERE digest = ANY($1)",
            &[&digests],
        )
        .map_err(|failure| db_error("read known partition blobs", failure))?
        .into_iter()
        .map(|row| row.get(0))
        .collect();
    let mut seen = BTreeSet::new();
    let mut missing: Vec<(Partition, Vec<u8>)> = Vec::new();
    for (partition, payload) in built {
        let Some(payload) = payload else {
            continue;
        };
        if known.contains(&partition.digest) || !seen.insert(partition.digest.clone()) {
            continue;
        }
        missing.push((partition, payload));
    }
    insert_blobs(&mut tx, &missing)?;

    let encoded = serde_json::to_string(&partitions)
        .map_err(|error| format!("encode revision manifest: {error}"))?;
    tx.execute(
        "INSERT INTO foxy_scout.revision (career, revision, parent, complete, partitions, input_digest)
         VALUES ($1, $2, $3, $4, $5, $6)",
        &[
            &career,
            &revision,
            &head_revision,
            &complete,
            &encoded,
            &input_digest,
        ],
    )
    .map_err(|failure| db_error("insert revision manifest", failure))?;
    tx.execute(
        "INSERT INTO foxy_scout.head (career, revision) VALUES ($1, $2)
         ON CONFLICT (career) DO UPDATE SET revision = EXCLUDED.revision, updated_at = now()",
        &[&career, &revision],
    )
    .map_err(|failure| db_error("advance career head", failure))?;

    // Only shards whose content differs from the parent need an event. A missing
    // parent is treated as "empty", so a first publication announces exactly the
    // non-empty shards, and a later deletion announces the shards it empties.
    let empty = empty_partition_digest();
    let mut changed_shards: Vec<i16> = Vec::new();
    let mut changed_digests: Vec<String> = Vec::new();
    for partition in &partitions {
        let previous = parent_manifest
            .as_ref()
            .and_then(|parent| parent.partitions.get(usize::from(partition.shard)))
            .map(|previous| previous.digest.as_str())
            .unwrap_or(empty.as_str());
        if previous != partition.digest {
            changed_shards.push(partition.shard as i16);
            changed_digests.push(partition.digest.clone());
        }
    }
    if !changed_shards.is_empty() {
        tx.execute(
            "INSERT INTO foxy_scout.outbox (career, revision, shard, digest)
             SELECT $1, $2, shard, digest FROM UNNEST($3::smallint[], $4::text[]) AS changed(shard, digest)
             ON CONFLICT (career, revision, shard) DO NOTHING",
            &[&career, &revision, &changed_shards, &changed_digests],
        )
        .map_err(|failure| db_error("append publication outbox events", failure))?;
    }

    // Transactional wakeup: delivered only if this publication commits. The
    // payload stays opaque; consumers always reconcile the canonical head.
    tx.execute("SELECT pg_notify($1, '')", &[&WAKEUP_CHANNEL])
        .map_err(|failure| db_error("notify publication", failure))?;

    tx.commit()
        .map_err(|failure| db_error("commit publication", failure))?;
    Ok(Manifest {
        career: career.to_string(),
        revision: revision.to_string(),
        parent: head_revision,
        partitions,
    })
}

/// Returns the current head manifest of `career`, or `None` before its first
/// publication.
pub fn head(client: &mut Client, career: &str) -> Result<Option<Manifest>, String> {
    validate_career(career)?;
    let revision: Option<String> = client
        .query_opt("SELECT revision FROM foxy_scout.head WHERE career = $1", &[&career])
        .map_err(|failure| db_error("read career head", failure))?
        .map(|row| row.get(0));
    match revision {
        Some(revision) => Ok(Some(manifest(client, career, &revision)?)),
        None => Ok(None),
    }
}

/// Loads the immutable manifest of one published revision.
pub fn manifest(client: &mut Client, career: &str, revision: &str) -> Result<Manifest, String> {
    validate_scope(career, revision)?;
    let row = client
        .query_opt(
            "SELECT parent, partitions FROM foxy_scout.revision WHERE career = $1 AND revision = $2",
            &[&career, &revision],
        )
        .map_err(|failure| db_error("read revision manifest", failure))?;
    let Some(row) = row else {
        return Err(format!(
            "revision {revision} for career {career} is not published"
        ));
    };
    parse_manifest(career, revision, row.get(0), &row.get::<_, String>(1))
}

/// Reads one partition payload and verifies its digest, size and membership.
///
/// Any mismatch (tampered payload, wrong shard, wrong count, corrupt encoding)
/// is an error rather than silently returning partial data.
pub fn read_partition(
    client: &mut Client,
    partition: &Partition,
) -> Result<Vec<IndexedPlayer>, String> {
    let payload = read_payload(client, partition)?;
    decode_partition(&payload, partition)
}

/// Reads one partition's raw payload after verifying its reference and stored
/// player count. Callers must verify and decode the bytes with
/// [`decode_partition`] before using them.
pub fn read_payload(client: &mut Client, partition: &Partition) -> Result<Vec<u8>, String> {
    if partition.shard >= PARTITION_COUNT {
        return Err(format!("partition shard {} is out of range", partition.shard));
    }
    if !is_digest(&partition.digest) {
        return Err("partition digest must be 64 lowercase hex characters".into());
    }
    let row = client
        .query_opt(
            "SELECT player_count, payload FROM foxy_scout.player_blob WHERE digest = $1",
            &[&partition.digest],
        )
        .map_err(|failure| db_error("read partition blob", failure))?;
    let Some(row) = row else {
        return Err(format!(
            "partition {} blob {} is missing",
            partition.shard, partition.digest
        ));
    };
    let count: i32 = row.get(0);
    let payload: Vec<u8> = row.get(1);
    if count < 0 || count as u64 != partition.count {
        return Err(format!(
            "partition {} blob holds {count} players but the manifest claims {}",
            partition.shard, partition.count
        ));
    }
    Ok(payload)
}

fn validate_career(career: &str) -> Result<(), String> {
    if career.trim().is_empty() {
        return Err("career scope must not be blank".into());
    }
    Ok(())
}

fn validate_scope(career: &str, revision: &str) -> Result<(), String> {
    validate_career(career)?;
    if revision.trim().is_empty() {
        return Err("revision must not be blank".into());
    }
    Ok(())
}

/// Stable shard of a positive player ID: the high 64 bits of SHA-256 over the
/// big-endian ID, reduced modulo the partition count.
fn shard_for(id: u64) -> u16 {
    let digest = Sha256::digest(id.to_be_bytes());
    let mut head = [0u8; 8];
    head.copy_from_slice(&digest[..8]);
    (u64::from_be_bytes(head) % u64::from(PARTITION_COUNT)) as u16
}

fn to_hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(DIGITS[(byte >> 4) as usize] as char);
        out.push(DIGITS[(byte & 0x0f) as usize] as char);
    }
    out
}

fn is_digest(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn digest_payload(payload: &[u8]) -> String {
    to_hex(&Sha256::digest(payload))
}

fn empty_partition_digest() -> String {
    digest_payload(&encode_payload(Vec::new()))
}

fn encode_payload(players: Vec<IndexedPlayer>) -> Vec<u8> {
    serde_json::to_vec(&PartitionPayload {
        version: PAYLOAD_VERSION,
        players,
    })
    .expect("partition payload is always serializable")
}

fn collect_rows(rows: &[IndexedPlayer]) -> Result<BTreeMap<u64, IndexedPlayer>, String> {
    let mut dataset = BTreeMap::new();
    for row in rows {
        if row.player.id == 0 {
            return Err("player ID must be positive".into());
        }
        if dataset.insert(row.player.id, row.clone()).is_some() {
            return Err(format!("duplicate player ID {}", row.player.id));
        }
    }
    Ok(dataset)
}

/// Canonical encoding of the normalized publication input: rows sorted by ID,
/// the complete flag and the expected parent. Reordering input rows does not
/// change the digest; any other difference does.
#[derive(Serialize)]
struct InputDigestPayload<'a> {
    version: u16,
    parent: Option<&'a str>,
    complete: bool,
    players: Vec<&'a IndexedPlayer>,
}

fn digest_input(
    expected_parent: Option<&str>,
    complete: bool,
    rows: &BTreeMap<u64, IndexedPlayer>,
) -> Result<String, String> {
    let payload = InputDigestPayload {
        version: INPUT_VERSION,
        parent: expected_parent,
        complete,
        players: rows.values().collect(),
    };
    let encoded = serde_json::to_vec(&payload)
        .map_err(|error| format!("encode publication input: {error}"))?;
    Ok(digest_payload(&encoded))
}

/// Splits a dataset into the 64 canonical partitions, returning each reference
/// with its encoded payload. The dataset map keeps every shard ordered by ID.
fn build_partitions(
    dataset: &BTreeMap<u64, IndexedPlayer>,
) -> Result<Vec<(Partition, Vec<u8>)>, String> {
    let mut buckets: Vec<Vec<IndexedPlayer>> = vec![Vec::new(); usize::from(PARTITION_COUNT)];
    for row in dataset.values() {
        buckets[usize::from(shard_for(row.player.id))].push(row.clone());
    }
    let mut built = Vec::with_capacity(buckets.len());
    for (shard, players) in buckets.into_iter().enumerate() {
        let count = players.len() as u64;
        let payload = encode_payload(players);
        let digest = digest_payload(&payload);
        built.push((
            Partition {
                shard: shard as u16,
                digest,
                count,
            },
            payload,
        ));
    }
    Ok(built)
}

fn empty_partition(shard: u16) -> Partition {
    Partition {
        shard,
        digest: empty_partition_digest(),
        count: 0,
    }
}

/// Applies an incomplete import as a delta over the parent manifest.
///
/// Only shards that receive incoming rows are read from the parent (one batched
/// query) and re-encoded; every other partition reference is carried unchanged.
/// A first partial publication starts from the canonical empty manifest. The
/// returned payload is `Some` only for rebuilt shards, so callers never write or
/// announce untouched partitions.
fn build_incremental(
    tx: &mut postgres::Transaction<'_>,
    parent: Option<&Manifest>,
    incoming: &BTreeMap<u64, IndexedPlayer>,
) -> Result<Vec<(Partition, Option<Vec<u8>>)>, String> {
    let mut incoming_by_shard: Vec<Vec<IndexedPlayer>> = vec![Vec::new(); usize::from(PARTITION_COUNT)];
    for row in incoming.values() {
        incoming_by_shard[usize::from(shard_for(row.player.id))].push(row.clone());
    }

    let mut partitions: Vec<(Partition, Option<Vec<u8>>)> = match parent {
        Some(manifest) => {
            if manifest.partitions.len() != usize::from(PARTITION_COUNT) {
                return Err(format!(
                    "revision {} manifest references {} partitions instead of {PARTITION_COUNT}",
                    manifest.revision,
                    manifest.partitions.len()
                ));
            }
            manifest
                .partitions
                .iter()
                .cloned()
                .map(|partition| (partition, None))
                .collect()
        }
        None => (0..PARTITION_COUNT)
            .map(|shard| (empty_partition(shard), None))
            .collect(),
    };

    let affected: Vec<u16> = incoming_by_shard
        .iter()
        .enumerate()
        .filter(|(_, rows)| !rows.is_empty())
        .map(|(shard, _)| shard as u16)
        .collect();
    if affected.is_empty() {
        return Ok(partitions);
    }

    // Fetch the parent's blobs for affected shards only, in a single query.
    let mut parent_rows: BTreeMap<u16, Vec<IndexedPlayer>> = BTreeMap::new();
    if let Some(manifest) = parent {
        let mut fetch: Vec<(u16, Partition)> = Vec::with_capacity(affected.len());
        for shard in &affected {
            let partition = manifest
                .partitions
                .get(usize::from(*shard))
                .ok_or_else(|| {
                    format!(
                        "revision {} manifest has no partition for shard {shard}",
                        manifest.revision
                    )
                })?;
            fetch.push((*shard, partition.clone()));
        }
        let digests: Vec<String> = fetch
            .iter()
            .map(|(_, partition)| partition.digest.clone())
            .collect();
        let payloads: BTreeMap<String, Vec<u8>> = tx
            .query(
                "SELECT digest, payload FROM foxy_scout.player_blob WHERE digest = ANY($1)",
                &[&digests],
            )
            .map_err(|failure| db_error("read parent partition blobs", failure))?
            .into_iter()
            .map(|row| (row.get(0), row.get(1)))
            .collect();
        for (shard, partition) in fetch {
            let payload = payloads.get(&partition.digest).ok_or_else(|| {
                format!(
                    "partition {shard} blob {} is missing",
                    partition.digest
                )
            })?;
            parent_rows.insert(shard, decode_partition(payload, &partition)?);
        }
    }

    for shard in affected {
        // Merge by ID so an updated row replaces its parent version and the
        // shard stays strictly ordered.
        let mut merged: BTreeMap<u64, IndexedPlayer> = parent_rows
            .remove(&shard)
            .unwrap_or_default()
            .into_iter()
            .map(|row| (row.player.id, row))
            .collect();
        for row in &incoming_by_shard[usize::from(shard)] {
            merged.insert(row.player.id, row.clone());
        }
        let rows: Vec<IndexedPlayer> = merged.into_values().collect();
        let count = rows.len() as u64;
        let payload = encode_payload(rows);
        let digest = digest_payload(&payload);
        partitions[usize::from(shard)] = (
            Partition {
                shard,
                digest,
                count,
            },
            Some(payload),
        );
    }

    Ok(partitions)
}

fn insert_blobs(
    tx: &mut postgres::Transaction<'_>,
    blobs: &[(Partition, Vec<u8>)],
) -> Result<(), String> {
    if blobs.is_empty() {
        return Ok(());
    }
    let digests: Vec<String> = blobs.iter().map(|(part, _)| part.digest.clone()).collect();
    let counts: Vec<i32> = blobs
        .iter()
        .map(|(part, _)| {
            i32::try_from(part.count).map_err(|_| format!("partition {} is too large", part.shard))
        })
        .collect::<Result<_, _>>()?;
    let payloads: Vec<Vec<u8>> = blobs.iter().map(|(_, payload)| payload.clone()).collect();
    tx.execute(
        "INSERT INTO foxy_scout.player_blob (digest, player_count, payload)
         SELECT * FROM UNNEST($1::text[], $2::integer[], $3::bytea[])
         ON CONFLICT (digest) DO NOTHING",
        &[&digests, &counts, &payloads],
    )
    .map_err(|failure| db_error("insert partition blobs", failure))?;
    Ok(())
}

fn load_manifest(
    tx: &mut postgres::Transaction<'_>,
    career: &str,
    revision: &str,
) -> Result<Manifest, String> {
    let row = tx
        .query_opt(
            "SELECT parent, partitions FROM foxy_scout.revision WHERE career = $1 AND revision = $2",
            &[&career, &revision],
        )
        .map_err(|failure| db_error("read revision manifest", failure))?;
    let Some(row) = row else {
        return Err(format!(
            "revision {revision} for career {career} is not published"
        ));
    };
    parse_manifest(career, revision, row.get(0), &row.get::<_, String>(1))
}

fn parse_manifest(
    career: &str,
    revision: &str,
    parent: Option<String>,
    encoded: &str,
) -> Result<Manifest, String> {
    let partitions: Vec<Partition> = serde_json::from_str(encoded)
        .map_err(|error| format!("revision {revision} manifest is invalid: {error}"))?;
    if partitions.len() != usize::from(PARTITION_COUNT) {
        return Err(format!(
            "revision {revision} manifest references {} partitions instead of {PARTITION_COUNT}",
            partitions.len()
        ));
    }
    for (index, partition) in partitions.iter().enumerate() {
        if usize::from(partition.shard) != index {
            return Err(format!(
                "revision {revision} manifest partitions are not ordered by shard"
            ));
        }
        if !is_digest(&partition.digest) {
            return Err(format!(
                "revision {revision} manifest has an invalid digest for shard {index}"
            ));
        }
    }
    Ok(Manifest {
        career: career.to_string(),
        revision: revision.to_string(),
        parent,
        partitions,
    })
}

/// Reads the input digest recorded for a published revision. `None` means the
/// revision predates input binding, so it can never be verified as a retry.
fn load_input_digest(
    tx: &mut postgres::Transaction<'_>,
    career: &str,
    revision: &str,
) -> Result<Option<String>, String> {
    let row = tx
        .query_opt(
            "SELECT input_digest FROM foxy_scout.revision WHERE career = $1 AND revision = $2",
            &[&career, &revision],
        )
        .map_err(|failure| db_error("read revision input digest", failure))?;
    let Some(row) = row else {
        return Err(format!(
            "revision {revision} for career {career} is not published"
        ));
    };
    Ok(row.get(0))
}

/// Verifies and decodes one raw partition payload against its manifest
/// reference. The payload must match the digest, encoding version, count,
/// strict ID ordering and shard membership.
pub fn decode_partition(
    payload: &[u8],
    partition: &Partition,
) -> Result<Vec<IndexedPlayer>, String> {
    if partition.shard >= PARTITION_COUNT {
        return Err(format!("partition shard {} is out of range", partition.shard));
    }
    if digest_payload(payload) != partition.digest {
        return Err(format!(
            "partition {} payload digest mismatch",
            partition.shard
        ));
    }
    let decoded: PartitionPayload = serde_json::from_slice(payload)
        .map_err(|error| format!("partition {} payload is invalid: {error}", partition.shard))?;
    if decoded.version != PAYLOAD_VERSION {
        return Err(format!(
            "partition {} uses unsupported payload version {}",
            partition.shard, decoded.version
        ));
    }
    if decoded.players.len() as u64 != partition.count {
        return Err(format!(
            "partition {} holds {} players but the manifest claims {}",
            partition.shard,
            decoded.players.len(),
            partition.count
        ));
    }
    let mut previous = 0u64;
    for row in &decoded.players {
        if row.player.id == 0 {
            return Err(format!(
                "partition {} contains a non-positive player ID",
                partition.shard
            ));
        }
        if row.player.id <= previous {
            return Err(format!(
                "partition {} is not strictly ordered by player ID",
                partition.shard
            ));
        }
        previous = row.player.id;
        if shard_for(row.player.id) != partition.shard {
            return Err(format!(
                "player {} does not belong to partition {}",
                row.player.id, partition.shard
            ));
        }
    }
    Ok(decoded.players)
}
