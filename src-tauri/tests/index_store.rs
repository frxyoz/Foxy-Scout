//! Integration tests for the optional PostgreSQL revision store.
//!
//! These tests are compiled only with the `cluster-store` feature and require an
//! explicit disposable harness: `scripts/test_index_store.sh` creates a private
//! temporary PostgreSQL 14 cluster and exports `FSS_INDEX_STORE_PG` plus
//! `FSS_INDEX_STORE_REQUIRED`. They never connect to an ambient database.
#![cfg(feature = "cluster-store")]

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Barrier};
use std::thread;

use foxy_scout::index_store::{self, IndexedPlayer, Manifest, Partition};
use foxy_scout::replica::{PinnedRevision, Replica};
use foxy_scout::scouting::ScoutPlayer;
use postgres::fallible_iterator::FallibleIterator;
use postgres::{Client, NoTls};
use std::time::Duration;

#[path = "support/disposable_pg.rs"]
mod disposable_pg;

fn connection_string() -> Option<String> {
    disposable_pg::connection_string("PostgreSQL index store test")
}

fn client() -> Option<Client> {
    let connection = connection_string()?;
    let mut client = disposable_pg::connect(&connection);
    index_store::migrate(&mut client).expect("migrate index store schema");
    Some(client)
}

fn career(label: &str) -> String {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    format!(
        "career-{label}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    )
}

fn player(id: u64, name: &str) -> IndexedPlayer {
    IndexedPlayer {
        player: ScoutPlayer {
            id,
            name: name.to_string(),
            age: Some(20),
            market_cents: Some(1_000_000),
            fee_cents: None,
            weekly_cents: None,
            positions: BTreeMap::new(),
            attributes: BTreeMap::new(),
            trained_clubs: None,
            trained_nations: None,
            save_local: Some(true),
        },
        my_club: Some(false),
    }
}

fn players(ids: impl IntoIterator<Item = u64>) -> Vec<IndexedPlayer> {
    ids.into_iter().map(|id| player(id, &format!("Player {id}"))).collect()
}

fn read_all(client: &mut Client, manifest: &Manifest) -> Vec<IndexedPlayer> {
    let mut all = Vec::new();
    for partition in &manifest.partitions {
        all.extend(index_store::read_partition(client, partition).expect("read partition"));
    }
    all.sort_by_key(|row| row.player.id);
    all
}

fn ids(rows: &[IndexedPlayer]) -> Vec<u64> {
    rows.iter().map(|row| row.player.id).collect()
}

fn pinned_rows(revision: &PinnedRevision) -> Vec<IndexedPlayer> {
    let mut rows = Vec::new();
    for shard in 0..index_store::PARTITION_COUNT {
        rows.extend(
            revision
                .shard(shard)
                .expect("read pinned shard")
                .iter()
                .cloned(),
        );
    }
    rows.sort_by_key(|row| row.player.id);
    rows
}

fn sorted_rows(mut rows: Vec<IndexedPlayer>) -> Vec<IndexedPlayer> {
    rows.sort_by_key(|row| row.player.id);
    rows
}

fn outbox_count(client: &mut Client, career: &str, revision: &str) -> i64 {
    client
        .query_one(
            "SELECT count(*) FROM foxy_scout.outbox WHERE career = $1 AND revision = $2",
            &[&career, &revision],
        )
        .expect("count outbox events")
        .get(0)
}

fn total_outbox(client: &mut Client, career: &str) -> i64 {
    client
        .query_one(
            "SELECT count(*) FROM foxy_scout.outbox WHERE career = $1",
            &[&career],
        )
        .expect("count outbox events")
        .get(0)
}

fn blob_count(client: &mut Client) -> i64 {
    client
        .query_one("SELECT count(*) FROM foxy_scout.player_blob", &[])
        .expect("count blobs")
        .get(0)
}

fn changed_shards(parent: &Manifest, child: &Manifest) -> usize {
    parent
        .partitions
        .iter()
        .zip(child.partitions.iter())
        .filter(|(before, after)| before.digest != after.digest)
        .count()
}

fn partition_containing(client: &mut Client, manifest: &Manifest, id: u64) -> Partition {
    for partition in &manifest.partitions {
        let rows = index_store::read_partition(client, partition).expect("read partition");
        if rows.iter().any(|row| row.player.id == id) {
            return partition.clone();
        }
    }
    panic!("player {id} is not stored in the manifest");
}

#[test]
fn migration_is_idempotent_and_rejects_future_versions() {
    let Some(mut client) = client() else {
        return;
    };
    index_store::migrate(&mut client).expect("repeated migration is idempotent");
    let version: Option<i32> = client
        .query_one("SELECT max(version) FROM foxy_scout.schema_version", &[])
        .expect("read schema version")
        .get(0);
    assert_eq!(version, Some(index_store::SCHEMA_VERSION));

    let future = index_store::SCHEMA_VERSION + 1;
    client
        .execute(
            "INSERT INTO foxy_scout.schema_version (version) VALUES ($1)",
            &[&future],
        )
        .expect("record a future schema version");
    let error = index_store::migrate(&mut client).expect_err("future schema version is rejected");
    assert!(
        error.contains("newer than supported"),
        "unexpected migration error: {error}"
    );
    client
        .execute(
            "DELETE FROM foxy_scout.schema_version WHERE version = $1",
            &[&future],
        )
        .expect("remove the future schema version");
    index_store::migrate(&mut client).expect("migration recovers once the future version is gone");
}

#[test]
fn publish_stores_ordered_shards_and_reads_them_back() {
    let Some(mut client) = client() else {
        return;
    };
    let career = career("ordered");
    let rows: Vec<IndexedPlayer> = (1..=200u64)
        .rev()
        .map(|id| player(id, &format!("Player {id}")))
        .collect();

    let manifest =
        index_store::publish(&mut client, &career, "rev-1", None, &rows, true).expect("publish");

    assert_eq!(manifest.career, career);
    assert_eq!(manifest.revision, "rev-1");
    assert_eq!(manifest.parent, None);
    assert_eq!(manifest.partitions.len(), 64);
    for (index, partition) in manifest.partitions.iter().enumerate() {
        assert_eq!(usize::from(partition.shard), index);
        assert_eq!(partition.digest.len(), 64);
        assert!(
            partition
                .digest
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)),
            "digest must be lowercase hex: {}",
            partition.digest
        );
    }
    assert_eq!(
        manifest.partitions.iter().map(|part| part.count).sum::<u64>(),
        200
    );

    for partition in &manifest.partitions {
        let stored = index_store::read_partition(&mut client, partition).expect("read partition");
        assert_eq!(stored.len() as u64, partition.count);
        assert!(
            stored.windows(2).all(|pair| pair[0].player.id < pair[1].player.id),
            "partition {} is not ordered by ID",
            partition.shard
        );
    }

    let mut expected = rows.clone();
    expected.sort_by_key(|row| row.player.id);
    assert_eq!(read_all(&mut client, &manifest), expected);
    assert_eq!(
        index_store::head(&mut client, &career).expect("head"),
        Some(manifest.clone())
    );
    assert_eq!(
        index_store::manifest(&mut client, &career, "rev-1").expect("manifest"),
        manifest
    );

    let non_empty = manifest
        .partitions
        .iter()
        .filter(|partition| partition.count > 0)
        .count();
    assert_eq!(
        outbox_count(&mut client, &career, "rev-1"),
        non_empty as i64,
        "the first publication emits one event per non-empty partition"
    );
}

#[test]
fn identical_retry_is_idempotent_and_emits_no_duplicate_events() {
    let Some(mut client) = client() else {
        return;
    };
    let career = career("retry");
    let rows = vec![player(11, "Alpha"), player(12, "Bravo"), player(13, "Charlie")];
    let first = index_store::publish(&mut client, &career, "rev-1", None, &rows, true)
        .expect("first publish");
    let events = total_outbox(&mut client, &career);
    let blobs = blob_count(&mut client);
    assert!(events > 0);

    let retry = index_store::publish(&mut client, &career, "rev-1", None, &rows, true)
        .expect("identical retry");
    assert_eq!(retry, first);
    assert_eq!(total_outbox(&mut client, &career), events);
    assert_eq!(blob_count(&mut client), blobs, "unchanged blobs are reused");
    assert_eq!(
        index_store::head(&mut client, &career).expect("head"),
        Some(first.clone())
    );

    let next = index_store::publish(&mut client, &career, "rev-2", Some("rev-1"), &rows, true)
        .expect("new revision with identical content");
    assert_eq!(next.parent.as_deref(), Some("rev-1"));
    assert_eq!(next.partitions, first.partitions);
    assert_eq!(
        total_outbox(&mut client, &career),
        events,
        "an unchanged revision emits no events"
    );
    assert_eq!(outbox_count(&mut client, &career, "rev-2"), 0);
    assert_eq!(
        index_store::head(&mut client, &career)
            .expect("head")
            .expect("head exists")
            .revision,
        "rev-2"
    );
}

#[test]
fn changed_content_for_the_same_revision_conflicts() {
    let Some(mut client) = client() else {
        return;
    };
    let career = career("conflict");
    let rows = vec![player(21, "Alpha"), player(22, "Bravo")];
    let original =
        index_store::publish(&mut client, &career, "rev-1", None, &rows, true).expect("publish");
    let events = total_outbox(&mut client, &career);

    let error = index_store::publish(
        &mut client,
        &career,
        "rev-1",
        None,
        &[player(21, "Renamed")],
        true,
    )
    .expect_err("changed content conflicts");
    assert!(error.contains("conflict"), "unexpected error: {error}");

    assert_eq!(
        index_store::head(&mut client, &career).expect("head"),
        Some(original.clone()),
        "a conflicting publication must not move the head"
    );
    assert_eq!(
        index_store::manifest(&mut client, &career, "rev-1").expect("manifest"),
        original
    );
    assert_eq!(total_outbox(&mut client, &career), events);
}

#[test]
fn stale_parent_is_rejected() {
    let Some(mut client) = client() else {
        return;
    };
    let career = career("stale");
    let rows = vec![player(31, "Alpha")];
    index_store::publish(&mut client, &career, "rev-1", None, &rows, true).expect("publish rev-1");

    let error = index_store::publish(&mut client, &career, "rev-2", None, &rows, true)
        .expect_err("missing parent is stale");
    assert!(error.contains("stale parent"), "unexpected error: {error}");

    index_store::publish(&mut client, &career, "rev-2", Some("rev-1"), &rows, true)
        .expect("expected parent matches the head");

    let error = index_store::publish(&mut client, &career, "rev-3", Some("rev-1"), &rows, true)
        .expect_err("an older parent is stale");
    assert!(error.contains("stale parent"), "unexpected error: {error}");

    let error = index_store::publish(&mut client, &career, "rev-3", Some("rev-2"), &rows, true)
        .expect("the current head is an acceptable parent");
    assert_eq!(error.revision, "rev-3");
}

#[test]
fn incomplete_publish_upserts_and_complete_publish_deletes() {
    let Some(mut client) = client() else {
        return;
    };
    let career = career("upsert");
    let base = index_store::publish(
        &mut client,
        &career,
        "rev-1",
        None,
        &[player(41, "Alpha"), player(42, "Bravo"), player(43, "Charlie")],
        true,
    )
    .expect("publish baseline");

    let partial = index_store::publish(
        &mut client,
        &career,
        "rev-2",
        Some("rev-1"),
        &[player(42, "Bravo renamed"), player(44, "Delta")],
        false,
    )
    .expect("incomplete publish upserts");
    let stored = read_all(&mut client, &partial);
    assert_eq!(ids(&stored), vec![41, 42, 43, 44]);
    assert_eq!(
        stored.iter().find(|row| row.player.id == 42).unwrap().player.name,
        "Bravo renamed"
    );
    let changed = changed_shards(&base, &partial);
    assert!(changed > 0);
    assert_eq!(
        outbox_count(&mut client, &career, "rev-2"),
        changed as i64,
        "only changed partitions are announced"
    );

    let replacement = index_store::publish(
        &mut client,
        &career,
        "rev-3",
        Some("rev-2"),
        &[player(41, "Alpha"), player(44, "Delta")],
        true,
    )
    .expect("complete publish replaces the dataset");
    assert_eq!(ids(&read_all(&mut client, &replacement)), vec![41, 44]);
    assert_eq!(
        outbox_count(&mut client, &career, "rev-3"),
        changed_shards(&partial, &replacement) as i64
    );

    let upsert = index_store::publish(
        &mut client,
        &career,
        "rev-4",
        Some("rev-3"),
        &[player(41, "Alpha again")],
        false,
    )
    .expect("incomplete publish keeps omitted rows");
    assert_eq!(ids(&read_all(&mut client, &upsert)), vec![41, 44]);

    let cleared = index_store::publish(&mut client, &career, "rev-5", Some("rev-4"), &[], true)
        .expect("complete publish with no rows clears the dataset");
    assert!(read_all(&mut client, &cleared).is_empty());
    assert_eq!(cleared.partitions.len(), 64);
    assert!(cleared.partitions.iter().all(|part| part.count == 0));
    assert!(
        outbox_count(&mut client, &career, "rev-5") > 0,
        "deletions must announce the emptied partitions"
    );

    // Pinned history survives later publications.
    assert_eq!(ids(&read_all(&mut client, &base)), vec![41, 42, 43]);
}

#[test]
fn incremental_publication_matches_a_clean_build() {
    let Some(mut client) = client() else {
        return;
    };
    let rows: Vec<IndexedPlayer> = (1..=40u64)
        .map(|id| player(id, &format!("Player {id}")))
        .collect();
    let clean_career = career("clean");
    let incremental_career = career("incremental");

    let clean = index_store::publish(&mut client, &clean_career, "rev-clean", None, &rows, true)
        .expect("clean build");

    index_store::publish(
        &mut client,
        &incremental_career,
        "rev-1",
        None,
        &rows[..20],
        true,
    )
    .expect("incremental baseline");
    index_store::publish(
        &mut client,
        &incremental_career,
        "rev-2",
        Some("rev-1"),
        &rows[20..30],
        false,
    )
    .expect("incremental upsert");
    let incremental = index_store::publish(
        &mut client,
        &incremental_career,
        "rev-3",
        Some("rev-2"),
        &rows[30..],
        false,
    )
    .expect("incremental completion");

    assert_eq!(incremental.partitions, clean.partitions);
    assert_eq!(
        read_all(&mut client, &incremental),
        read_all(&mut client, &clean)
    );

    // Rebuild after a deletion also matches a clean build of the final dataset.
    let rebuild_career = career("rebuild");
    let trimmed = &rows[..25];
    index_store::publish(&mut client, &rebuild_career, "rev-1", None, &rows, true)
        .expect("seed rebuild career");
    let rebuild = index_store::publish(
        &mut client,
        &rebuild_career,
        "rev-2",
        Some("rev-1"),
        trimmed,
        true,
    )
    .expect("rebuild after deletion");
    let clean_trimmed_career = career("clean-trimmed");
    let clean_trimmed = index_store::publish(
        &mut client,
        &clean_trimmed_career,
        "rev-clean",
        None,
        trimmed,
        true,
    )
    .expect("clean build of the trimmed dataset");
    assert_eq!(rebuild.partitions, clean_trimmed.partitions);
    assert_eq!(
        read_all(&mut client, &rebuild),
        read_all(&mut client, &clean_trimmed)
    );
}

#[test]
fn careers_are_isolated() {
    let Some(mut client) = client() else {
        return;
    };
    let first_career = career("isolated-a");
    let second_career = career("isolated-b");
    let first = index_store::publish(
        &mut client,
        &first_career,
        "rev-1",
        None,
        &[player(1, "First")],
        true,
    )
    .expect("first career");
    let second = index_store::publish(
        &mut client,
        &second_career,
        "rev-1",
        None,
        &[player(2, "Second")],
        true,
    )
    .expect("second career");

    assert_eq!(first.career, first_career);
    assert_eq!(second.career, second_career);
    assert_ne!(first.partitions, second.partitions);

    index_store::publish(&mut client, &first_career, "rev-2", Some("rev-1"), &[], true)
        .expect("clear the first career");
    let other_head = index_store::head(&mut client, &second_career)
        .expect("head")
        .expect("second career head");
    assert_eq!(other_head.revision, "rev-1");
    assert_eq!(ids(&read_all(&mut client, &other_head)), vec![2]);
    assert_eq!(
        ids(&read_all(&mut client, &first)),
        vec![1],
        "the first career's pinned revision is untouched"
    );
}

#[test]
fn competing_writers_serialize_while_a_reader_observes_consistent_manifests() {
    let Some(mut client) = client() else {
        return;
    };
    let connection = connection_string().expect("connection string");
    let career = career("concurrent");
    let base = index_store::publish(
        &mut client,
        &career,
        "rev-base",
        None,
        &players(1..=10),
        true,
    )
    .expect("baseline");

    let barrier = Arc::new(Barrier::new(3));
    let mut writers = Vec::new();
    for (index, label) in ["writer-a", "writer-b"].into_iter().enumerate() {
        let connection = connection.clone();
        let career = career.clone();
        let barrier = Arc::clone(&barrier);
        writers.push(thread::spawn(move || {
            let mut writer =
                Client::connect(&connection, NoTls).expect("connect competing writer");
            index_store::migrate(&mut writer).expect("migrate competing writer");
            barrier.wait();
            index_store::publish(
                &mut writer,
                &career,
                "rev-2",
                Some("rev-base"),
                &[player(100 + index as u64, label)],
                true,
            )
        }));
    }

    let reader_connection = connection.clone();
    let reader_career = career.clone();
    let reader_barrier = Arc::clone(&barrier);
    let reader = thread::spawn(move || {
        let mut reader = Client::connect(&reader_connection, NoTls).expect("connect reader");
        reader_barrier.wait();
        let mut seen = BTreeSet::new();
        for _ in 0..60 {
            let Some(manifest) = index_store::head(&mut reader, &reader_career).expect("head")
            else {
                panic!("the head disappeared during publication");
            };
            assert_eq!(manifest.partitions.len(), 64);
            for partition in &manifest.partitions {
                let stored = index_store::read_partition(&mut reader, partition)
                    .expect("reader must see complete partitions");
                assert_eq!(stored.len() as u64, partition.count);
            }
            seen.insert(manifest.revision);
        }
        seen
    });

    let results: Vec<Result<Manifest, String>> = writers
        .into_iter()
        .map(|writer| writer.join().expect("writer thread"))
        .collect();
    let winners = results.iter().filter(|result| result.is_ok()).count();
    assert_eq!(winners, 1, "exactly one competing writer wins: {results:?}");
    let loser = results
        .iter()
        .find(|result| result.is_err())
        .expect("one writer loses")
        .as_ref()
        .expect_err("loser error");
    assert!(
        loser.contains("stale parent") || loser.contains("conflict"),
        "unexpected loser error: {loser}"
    );

    let seen = reader.join().expect("reader thread");
    assert!(seen.contains("rev-base"));
    assert!(seen.contains("rev-2"));
    assert!(seen.iter().all(|revision| revision == "rev-base" || revision == "rev-2"));

    let head = index_store::head(&mut client, &career)
        .expect("head")
        .expect("head exists");
    assert_eq!(head.revision, "rev-2");
    assert_eq!(head.parent.as_deref(), Some("rev-base"));
    let stored = read_all(&mut client, &head);
    assert_eq!(stored.len(), 1, "the winner replaced the dataset");
    assert!(stored[0].player.id >= 100);
    assert!(changed_shards(&base, &head) > 0);
}

#[test]
fn rejected_publications_leave_state_untouched() {
    let Some(mut client) = client() else {
        return;
    };
    let career = career("rollback");
    let baseline = index_store::publish(
        &mut client,
        &career,
        "rev-1",
        None,
        &[player(51, "Alpha"), player(52, "Bravo")],
        true,
    )
    .expect("baseline");
    let events = total_outbox(&mut client, &career);

    let duplicate = index_store::publish(
        &mut client,
        &career,
        "rev-2",
        Some("rev-1"),
        &[player(51, "One"), player(51, "Two")],
        true,
    )
    .expect_err("duplicate IDs are rejected");
    assert!(duplicate.contains("duplicate"), "unexpected error: {duplicate}");

    let zero = index_store::publish(
        &mut client,
        &career,
        "rev-2",
        Some("rev-1"),
        &[player(0, "Nobody")],
        true,
    )
    .expect_err("zero IDs are rejected");
    assert!(zero.contains("positive"), "unexpected error: {zero}");

    let blank_career = index_store::publish(&mut client, "   ", "rev-2", Some("rev-1"), &[], true)
        .expect_err("blank career is rejected");
    assert!(blank_career.contains("career"), "unexpected error: {blank_career}");

    let blank_revision =
        index_store::publish(&mut client, &career, "", Some("rev-1"), &[], true)
            .expect_err("blank revision is rejected");
    assert!(
        blank_revision.contains("revision"),
        "unexpected error: {blank_revision}"
    );

    let stale = index_store::publish(&mut client, &career, "rev-2", None, &[], true)
        .expect_err("stale parent is rejected");
    assert!(stale.contains("stale parent"), "unexpected error: {stale}");

    assert_eq!(
        index_store::head(&mut client, &career).expect("head"),
        Some(baseline.clone())
    );
    assert!(index_store::manifest(&mut client, &career, "rev-2").is_err());
    assert_eq!(total_outbox(&mut client, &career), events);
    assert_eq!(ids(&read_all(&mut client, &baseline)), vec![51, 52]);
    assert!(index_store::head(&mut client, "  ").is_err());
    assert!(index_store::manifest(&mut client, &career, "missing").is_err());
}

#[test]
fn tampered_blobs_and_manifests_are_rejected() {
    let Some(mut client) = client() else {
        return;
    };
    let career = career("tamper");
    let manifest = index_store::publish(
        &mut client,
        &career,
        "rev-1",
        None,
        &players(61..=65),
        true,
    )
    .expect("publish");
    let partition = partition_containing(&mut client, &manifest, 61);

    let original_payload: Vec<u8> = client
        .query_one(
            "SELECT payload FROM foxy_scout.player_blob WHERE digest = $1",
            &[&partition.digest],
        )
        .expect("load blob")
        .get(0);
    client
        .execute(
            "UPDATE foxy_scout.player_blob SET payload = payload || $2::bytea WHERE digest = $1",
            &[&partition.digest, &vec![0u8]],
        )
        .expect("tamper with the blob");
    let error = index_store::read_partition(&mut client, &partition)
        .expect_err("tampered payloads are rejected");
    assert!(error.contains("digest"), "unexpected error: {error}");
    client
        .execute(
            "UPDATE foxy_scout.player_blob SET payload = $2::bytea WHERE digest = $1",
            &[&partition.digest, &original_payload],
        )
        .expect("restore the blob");
    index_store::read_partition(&mut client, &partition).expect("restored blob verifies");

    let mut wrong_shard = partition.clone();
    wrong_shard.shard = (partition.shard + 1) % index_store::PARTITION_COUNT;
    assert!(index_store::read_partition(&mut client, &wrong_shard).is_err());
    let mut bad_digest = partition.clone();
    bad_digest.digest = "not-a-digest".to_string();
    assert!(index_store::read_partition(&mut client, &bad_digest).is_err());
    let mut wrong_count = partition.clone();
    wrong_count.count += 1;
    assert!(index_store::read_partition(&mut client, &wrong_count).is_err());

    let original_manifest: String = client
        .query_one(
            "SELECT partitions FROM foxy_scout.revision WHERE career = $1 AND revision = $2",
            &[&career, &"rev-1"],
        )
        .expect("load manifest")
        .get(0);
    client
        .execute(
            "UPDATE foxy_scout.revision SET partitions = $3 WHERE career = $1 AND revision = $2",
            &[&career, &"rev-1", &"{not json"],
        )
        .expect("tamper with the manifest");
    assert!(index_store::manifest(&mut client, &career, "rev-1").is_err());
    assert!(index_store::head(&mut client, &career).is_err());
    client
        .execute(
            "UPDATE foxy_scout.revision SET partitions = $3 WHERE career = $1 AND revision = $2",
            &[&career, &"rev-1", &original_manifest],
        )
        .expect("restore the manifest");
    assert_eq!(
        index_store::head(&mut client, &career).expect("head"),
        Some(manifest)
    );
}

#[test]
fn partial_retry_must_repeat_the_exact_recorded_input() {
    let Some(mut client) = client() else {
        return;
    };
    let career = career("exact-input");
    let baseline = index_store::publish(
        &mut client,
        &career,
        "rev-1",
        None,
        &[player(71, "Alpha"), player(72, "Bravo"), player(73, "Charlie")],
        true,
    )
    .expect("publish baseline");
    let partial = index_store::publish(
        &mut client,
        &career,
        "rev-2",
        Some("rev-1"),
        &[player(72, "Bravo renamed")],
        false,
    )
    .expect("partial publication");
    let events = total_outbox(&mut client, &career);

    // An empty delta would merge to exactly the published dataset, but it is a
    // different input and must not be accepted as an identical retry.
    let error = index_store::publish(&mut client, &career, "rev-2", Some("rev-1"), &[], false)
        .expect_err("an omitted row changes the input");
    assert!(
        error.contains("different input"),
        "unexpected error: {error}"
    );

    let error = index_store::publish(
        &mut client,
        &career,
        "rev-2",
        Some("rev-1"),
        &[player(72, "Bravo renamed"), player(74, "Delta")],
        false,
    )
    .expect_err("an extra row changes the input");
    assert!(
        error.contains("different input"),
        "unexpected error: {error}"
    );

    let error = index_store::publish(
        &mut client,
        &career,
        "rev-2",
        Some("rev-1"),
        &[player(72, "Bravo renamed")],
        true,
    )
    .expect_err("a changed complete flag is a different input");
    assert!(
        error.contains("different input"),
        "unexpected error: {error}"
    );

    let retry = index_store::publish(
        &mut client,
        &career,
        "rev-2",
        Some("rev-1"),
        &[player(72, "Bravo renamed")],
        false,
    )
    .expect("the exact input retry is idempotent");
    assert_eq!(retry, partial);
    assert_eq!(
        index_store::head(&mut client, &career).expect("head"),
        Some(partial.clone())
    );
    assert_eq!(total_outbox(&mut client, &career), events);
    assert_eq!(ids(&read_all(&mut client, &baseline)), vec![71, 72, 73]);
    let stored = read_all(&mut client, &partial);
    assert_eq!(ids(&stored), vec![71, 72, 73]);
    assert_eq!(
        stored
            .iter()
            .find(|row| row.player.id == 72)
            .expect("row 72")
            .player
            .name,
        "Bravo renamed"
    );
}

#[test]
fn reordered_rows_are_an_identical_retry() {
    let Some(mut client) = client() else {
        return;
    };
    let career = career("reordered");
    let rows = vec![player(81, "Alpha"), player(82, "Bravo"), player(83, "Charlie")];
    let first = index_store::publish(&mut client, &career, "rev-1", None, &rows, true)
        .expect("first publication");
    let events = total_outbox(&mut client, &career);

    let reversed: Vec<IndexedPlayer> = rows.iter().rev().cloned().collect();
    let retry = index_store::publish(&mut client, &career, "rev-1", None, &reversed, true)
        .expect("row order does not change the normalized input");
    assert_eq!(retry, first);
    assert_eq!(total_outbox(&mut client, &career), events);

    let delta = [player(81, "Alpha again"), player(82, "Bravo again")];
    let partial = index_store::publish(&mut client, &career, "rev-2", Some("rev-1"), &delta, false)
        .expect("partial publication");
    let events = total_outbox(&mut client, &career);
    let mut swapped = delta;
    swapped.reverse();
    let retry = index_store::publish(
        &mut client,
        &career,
        "rev-2",
        Some("rev-1"),
        &swapped,
        false,
    )
    .expect("reordered delta is idempotent");
    assert_eq!(retry, partial);
    assert_eq!(total_outbox(&mut client, &career), events);
}

#[test]
fn empty_incomplete_delta_reuses_the_parent_manifest() {
    let Some(mut client) = client() else {
        return;
    };
    let career = career("empty-delta");
    let baseline = index_store::publish(&mut client, &career, "rev-1", None, &players(91..=96), true)
        .expect("publish baseline");
    let events = total_outbox(&mut client, &career);

    let empty = index_store::publish(&mut client, &career, "rev-2", Some("rev-1"), &[], false)
        .expect("empty delta reuses every partition");
    assert_eq!(empty.partitions, baseline.partitions);
    assert_eq!(outbox_count(&mut client, &career, "rev-2"), 0);
    assert_eq!(total_outbox(&mut client, &career), events);
    assert_eq!(
        read_all(&mut client, &empty),
        read_all(&mut client, &baseline)
    );

    let again = index_store::publish(&mut client, &career, "rev-3", Some("rev-2"), &[], false)
        .expect("a repeated empty delta also reuses every partition");
    assert_eq!(again.partitions, baseline.partitions);
    assert_eq!(outbox_count(&mut client, &career, "rev-3"), 0);
    assert_eq!(
        index_store::head(&mut client, &career)
            .expect("head")
            .expect("head exists")
            .revision,
        "rev-3"
    );
}

#[test]
fn first_partial_publication_matches_a_clean_build() {
    let Some(mut client) = client() else {
        return;
    };
    let rows = players(101..=140);
    let partial_career = career("first-partial");
    let clean_career = career("first-partial-clean");

    let partial = index_store::publish(&mut client, &partial_career, "rev-1", None, &rows, false)
        .expect("a first partial publication starts from the empty manifest");
    let clean = index_store::publish(&mut client, &clean_career, "rev-clean", None, &rows, true)
        .expect("clean build");

    assert_eq!(partial.partitions, clean.partitions);
    assert_eq!(
        read_all(&mut client, &partial),
        read_all(&mut client, &clean)
    );
    let non_empty = partial
        .partitions
        .iter()
        .filter(|partition| partition.count > 0)
        .count();
    assert_eq!(
        outbox_count(&mut client, &partial_career, "rev-1"),
        non_empty as i64
    );
}

#[test]
fn repeated_updates_to_one_shard_emit_one_event_per_revision() {
    let Some(mut client) = client() else {
        return;
    };
    let career = career("same-shard");
    let baseline = index_store::publish(&mut client, &career, "rev-1", None, &players(201..=320), true)
        .expect("publish baseline");
    let partition = baseline
        .partitions
        .iter()
        .find(|partition| partition.count >= 2)
        .cloned()
        .expect("a populated partition");
    let stored = index_store::read_partition(&mut client, &partition).expect("read partition");
    let mut first = stored[0].clone();
    first.player.name = "First renamed".to_string();
    let mut second = stored[1].clone();
    second.player.name = "Second renamed".to_string();

    let first_update = index_store::publish(
        &mut client,
        &career,
        "rev-2",
        Some("rev-1"),
        &[first.clone(), second.clone()],
        false,
    )
    .expect("update two rows in one shard");
    assert_eq!(outbox_count(&mut client, &career, "rev-2"), 1);
    assert_ne!(
        first_update.partitions[usize::from(partition.shard)].digest,
        partition.digest
    );
    assert_eq!(
        first_update.partitions[usize::from(partition.shard)].count,
        partition.count
    );

    let mut first_again = first;
    first_again.player.name = "First renamed again".to_string();
    let first_again_id = first_again.player.id;
    let second_update = index_store::publish(
        &mut client,
        &career,
        "rev-3",
        Some("rev-2"),
        &[first_again],
        false,
    )
    .expect("update the same shard again");
    assert_eq!(outbox_count(&mut client, &career, "rev-3"), 1);
    let stored = index_store::read_partition(
        &mut client,
        &second_update.partitions[usize::from(partition.shard)],
    )
    .expect("read the updated shard");
    assert_eq!(
        stored
            .iter()
            .find(|row| row.player.id == first_again_id)
            .expect("updated row")
            .player
            .name,
        "First renamed again"
    );
    assert_eq!(
        stored
            .iter()
            .find(|row| row.player.id == second.player.id)
            .expect("previously updated row")
            .player
            .name,
        "Second renamed"
    );
}

#[test]
fn legacy_revision_without_input_digest_cannot_be_retried() {
    let Some(mut client) = client() else {
        return;
    };
    let career = career("legacy-input");
    let rows = vec![player(301, "Alpha")];
    let baseline = index_store::publish(&mut client, &career, "rev-1", None, &rows, true)
        .expect("publish baseline");
    let events = total_outbox(&mut client, &career);
    client
        .execute(
            "UPDATE foxy_scout.revision SET input_digest = NULL WHERE career = $1 AND revision = $2",
            &[&career, &"rev-1"],
        )
        .expect("simulate a revision published before input binding");

    let error = index_store::publish(&mut client, &career, "rev-1", None, &rows, true)
        .expect_err("a legacy revision cannot be verified as an identical retry");
    assert!(
        error.contains("input digest") && error.contains("cannot be verified"),
        "unexpected error: {error}"
    );
    assert_eq!(
        index_store::head(&mut client, &career).expect("head"),
        Some(baseline.clone())
    );
    assert_eq!(total_outbox(&mut client, &career), events);

    // A legacy parent does not block forward progress.
    let next = index_store::publish(&mut client, &career, "rev-2", Some("rev-1"), &rows, false)
        .expect("a new revision may follow a legacy one");
    assert_eq!(next.parent.as_deref(), Some("rev-1"));
    assert_eq!(
        index_store::head(&mut client, &career)
            .expect("head")
            .expect("head exists")
            .revision,
        "rev-2"
    );
}

#[test]
fn incomplete_publication_reads_only_touched_parent_shards() {
    let Some(mut client) = client() else {
        return;
    };
    // IDs are unique to this test so temporarily removing their blobs cannot
    // affect any other test data in the shared disposable cluster.
    let delta_career = career("delta-reads");
    let clean_career = career("delta-reads-clean");
    let rows: Vec<IndexedPlayer> = (900_001..=900_040u64)
        .map(|id| player(id, &format!("Player {id}")))
        .collect();
    let baseline = index_store::publish(&mut client, &delta_career, "rev-1", None, &rows, true)
        .expect("publish baseline");

    let changed_id = 900_001u64;
    let changed_shard = partition_containing(&mut client, &baseline, changed_id).shard;
    let untouched: Vec<Partition> = baseline
        .partitions
        .iter()
        .filter(|partition| partition.shard != changed_shard && partition.count > 0)
        .cloned()
        .collect();
    assert!(!untouched.is_empty(), "the fixture spans several shards");

    let saved: Vec<(String, i32, Vec<u8>)> = untouched
        .iter()
        .map(|partition| {
            let row = client
                .query_one(
                    "SELECT player_count, payload FROM foxy_scout.player_blob WHERE digest = $1",
                    &[&partition.digest],
                )
                .expect("load untouched blob");
            (partition.digest.clone(), row.get(0), row.get(1))
        })
        .collect();
    for (digest, _, _) in &saved {
        client
            .execute(
                "DELETE FROM foxy_scout.player_blob WHERE digest = $1",
                &[digest],
            )
            .expect("remove untouched blob");
    }

    let renamed = player(changed_id, "Player renamed");
    let outcome = index_store::publish(
        &mut client,
        &delta_career,
        "rev-2",
        Some("rev-1"),
        &[renamed.clone()],
        false,
    );

    // Restore before asserting so a failure still leaves the cluster usable.
    for (digest, count, payload) in &saved {
        client
            .execute(
                "INSERT INTO foxy_scout.player_blob (digest, player_count, payload) VALUES ($1, $2, $3)
                 ON CONFLICT (digest) DO NOTHING",
                &[digest, count, payload],
            )
            .expect("restore untouched blob");
    }

    let delta = outcome.expect("untouched parent shards are not read");
    for partition in &untouched {
        assert_eq!(
            delta.partitions[usize::from(partition.shard)], *partition,
            "untouched shard {} must be carried unchanged",
            partition.shard
        );
    }
    assert_eq!(outbox_count(&mut client, &delta_career, "rev-2"), 1);

    let mut expected = rows.clone();
    expected
        .iter_mut()
        .find(|row| row.player.id == changed_id)
        .expect("changed row")
        .player
        .name = renamed.player.name.clone();
    expected.sort_by_key(|row| row.player.id);
    assert_eq!(read_all(&mut client, &delta), expected);

    let clean = index_store::publish(&mut client, &clean_career, "rev-clean", None, &expected, true)
        .expect("clean rebuild");
    assert_eq!(delta.partitions, clean.partitions);
    assert_eq!(
        read_all(&mut client, &delta),
        read_all(&mut client, &clean)
    );
}

#[test]
fn migration_upgrades_a_version_one_install_without_rewriting_history() {
    let Some(connection) = connection_string() else {
        return;
    };
    let admin_config: postgres::Config = connection.parse().expect("parse connection string");
    let mut admin = admin_config.connect(NoTls).expect("connect admin");
    let database = format!(
        "fss_legacy_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock after epoch")
            .as_nanos()
    );
    admin
        .batch_execute(&format!("CREATE DATABASE \"{database}\""))
        .expect("create isolated legacy database");

    let mut config = admin_config.clone();
    config.dbname(&database);
    {
        let mut client = config.connect(NoTls).expect("connect isolated database");
        // Reconstruct a schema-version-1 installation: the revision table has
        // no input_digest column yet and already holds a published row.
        client
            .batch_execute(
                "CREATE SCHEMA foxy_scout;
                 CREATE TABLE foxy_scout.schema_version (
                     version integer PRIMARY KEY,
                     applied_at timestamptz NOT NULL DEFAULT now()
                 );
                 INSERT INTO foxy_scout.schema_version (version) VALUES (1);
                 CREATE TABLE foxy_scout.player_blob (
                     digest text PRIMARY KEY,
                     player_count integer NOT NULL CHECK (player_count >= 0),
                     payload bytea NOT NULL,
                     created_at timestamptz NOT NULL DEFAULT now()
                 );
                 CREATE TABLE foxy_scout.revision (
                     career text NOT NULL,
                     revision text NOT NULL,
                     parent text,
                     complete boolean NOT NULL,
                     partitions text NOT NULL,
                     created_at timestamptz NOT NULL DEFAULT now(),
                     PRIMARY KEY (career, revision)
                 );
                 INSERT INTO foxy_scout.revision (career, revision, parent, complete, partitions)
                 VALUES ('legacy-career', 'rev-1', NULL, true, '[]');
                 CREATE TABLE foxy_scout.head (
                     career text PRIMARY KEY,
                     revision text NOT NULL,
                     updated_at timestamptz NOT NULL DEFAULT now()
                 );
                 CREATE TABLE foxy_scout.outbox (
                     id bigserial PRIMARY KEY,
                     career text NOT NULL,
                     revision text NOT NULL,
                     shard smallint NOT NULL,
                     digest text NOT NULL,
                     created_at timestamptz NOT NULL DEFAULT now(),
                     UNIQUE (career, revision, shard)
                 );",
            )
            .expect("seed version 1 installation");

        index_store::migrate(&mut client).expect("upgrade a version 1 installation");
        let version: i32 = client
            .query_one("SELECT max(version) FROM foxy_scout.schema_version", &[])
            .expect("read upgraded schema version")
            .get(0);
        assert_eq!(version, index_store::SCHEMA_VERSION);
        let upgraded: bool = client
            .query_one(
                "SELECT EXISTS (
                     SELECT 1 FROM information_schema.columns
                     WHERE table_schema = 'foxy_scout'
                       AND table_name = 'revision'
                       AND column_name = 'input_digest'
                       AND is_nullable = 'YES'
                 )",
                &[],
            )
            .expect("inspect upgraded revision table")
            .get(0);
        assert!(upgraded, "migration must add a nullable input_digest column");
        let legacy_digest: Option<String> = client
            .query_one(
                "SELECT input_digest FROM foxy_scout.revision WHERE career = $1 AND revision = $2",
                &[&"legacy-career", &"rev-1"],
            )
            .expect("legacy revision row is preserved")
            .get(0);
        assert_eq!(legacy_digest, None);
        index_store::migrate(&mut client).expect("repeated migration is idempotent");
    }
    admin
        .batch_execute(&format!("DROP DATABASE IF EXISTS \"{database}\""))
        .expect("drop isolated legacy database");
}

#[test]
fn replicas_refresh_independently_and_stale_pins_survive_updates() {
    let Some(mut client) = client() else {
        return;
    };
    let career = career("replica-basic");
    let rows = players(1001..=1030);
    let rev1 = index_store::publish(&mut client, &career, "rev-1", None, &rows, true)
        .expect("publish rev1");

    let mut first = Replica::default();
    let mut second = Replica::default();
    let pinned_first = first.refresh(&mut client, &career).expect("first refresh");
    assert_eq!(pinned_first.manifest, rev1);
    assert_eq!(pinned_rows(&pinned_first), sorted_rows(rows.clone()));
    assert_eq!(
        first.stats().fetched_blobs,
        u64::from(index_store::PARTITION_COUNT)
    );
    assert_eq!(first.stats().hits, 0);
    assert!(second.current(&career).is_none());

    let pinned_second = second.refresh(&mut client, &career).expect("second refresh");
    assert_eq!(pinned_second.manifest, rev1);
    assert_eq!(pinned_rows(&pinned_second), pinned_rows(&pinned_first));
    assert_eq!(
        second.stats().fetched_blobs,
        u64::from(index_store::PARTITION_COUNT)
    );
    assert_eq!(
        first.stats().fetched_blobs,
        u64::from(index_store::PARTITION_COUNT),
        "the first replica is unaffected by the second"
    );

    let stale = Arc::clone(&pinned_first);
    let rev2 = index_store::publish(
        &mut client,
        &career,
        "rev-2",
        Some("rev-1"),
        &[player(1001, "Renamed player")],
        false,
    )
    .expect("publish rev2");
    let refreshed = first.refresh(&mut client, &career).expect("refresh rev2");
    assert_eq!(refreshed.manifest, rev2);
    assert_eq!(stale.manifest, rev1);
    assert_eq!(
        pinned_rows(&stale)
            .iter()
            .find(|row| row.player.id == 1001)
            .expect("old row")
            .player
            .name,
        "Player 1001",
        "a stale pin keeps its original rows"
    );
    assert_eq!(
        pinned_rows(&refreshed)
            .iter()
            .find(|row| row.player.id == 1001)
            .expect("new row")
            .player
            .name,
        "Renamed player"
    );
    assert_eq!(
        second.current(&career).expect("second current").manifest,
        rev1,
        "the second replica does not observe the update before refreshing"
    );
    let second_again = second.refresh(&mut client, &career).expect("second refresh rev2");
    assert_eq!(second_again.manifest, rev2);
}

#[test]
fn untouched_shards_are_shared_and_unused_blobs_are_released() {
    let Some(mut client) = client() else {
        return;
    };
    let career = career("replica-share");
    let rows = players(1101..=1140);
    let rev1 = index_store::publish(&mut client, &career, "rev-1", None, &rows, true)
        .expect("publish rev1");
    let mut replica = Replica::default();
    let old = replica.refresh(&mut client, &career).expect("refresh rev1");
    assert_eq!(old.manifest, rev1);

    let changed_id = 1101u64;
    let changed_shard = partition_containing(&mut client, &rev1, changed_id).shard;
    let rev2 = index_store::publish(
        &mut client,
        &career,
        "rev-2",
        Some("rev-1"),
        &[player(changed_id, "Renamed")],
        false,
    )
    .expect("publish rev2");
    let fetched_before = replica.stats().fetched_blobs;
    let hits_before = replica.stats().hits;
    let new = replica.refresh(&mut client, &career).expect("refresh rev2");
    assert_eq!(new.manifest, rev2);
    let stats = replica.stats();
    assert_eq!(
        stats.fetched_blobs - fetched_before,
        1,
        "only the changed shard is fetched"
    );
    assert_eq!(
        stats.hits - hits_before,
        u64::from(index_store::PARTITION_COUNT) - 1
    );
    for shard in 0..index_store::PARTITION_COUNT {
        let shared = std::ptr::eq(
            old.shard(shard).expect("old shard"),
            new.shard(shard).expect("new shard"),
        );
        assert_eq!(shared, shard != changed_shard, "shard {shard} sharing");
    }
    assert_eq!(
        pinned_rows(&old)
            .iter()
            .find(|row| row.player.id == changed_id)
            .expect("old row")
            .player
            .name,
        "Player 1101"
    );

    let fetched_before = replica.stats().fetched_blobs;
    let hits_before = replica.stats().hits;
    let pinned = replica
        .pin(&mut client, &career, "rev-1")
        .expect("pin rev1 while its Arc is alive");
    assert_eq!(pinned.manifest, rev1);
    assert_eq!(
        replica.stats().fetched_blobs,
        fetched_before,
        "a live pin's blobs are served from cache"
    );
    assert_eq!(
        replica.stats().hits - hits_before,
        u64::from(index_store::PARTITION_COUNT)
    );
    drop(pinned);
    drop(old);

    let fetched_before = replica.stats().fetched_blobs;
    let hits_before = replica.stats().hits;
    let pinned = replica
        .pin(&mut client, &career, "rev-1")
        .expect("pin rev1 after its old Arc was released");
    assert_eq!(pinned.manifest, rev1);
    assert_eq!(
        replica.stats().fetched_blobs - fetched_before,
        1,
        "the released shard blob was dropped and refetched"
    );
    assert_eq!(
        replica.stats().hits - hits_before,
        u64::from(index_store::PARTITION_COUNT) - 1,
        "blobs still used by the current revision stay cached"
    );
    assert_eq!(
        replica.current(&career).expect("current").manifest.revision,
        "rev-2",
        "pinning history must not move the current head"
    );
}

#[test]
fn no_op_revision_and_duplicate_refresh_reuse_cache() {
    let Some(mut client) = client() else {
        return;
    };
    let career = career("replica-noop");
    let rows = players(1201..=1210);
    let rev1 = index_store::publish(&mut client, &career, "rev-1", None, &rows, true)
        .expect("publish rev1");
    let mut replica = Replica::default();
    let first = replica.refresh(&mut client, &career).expect("refresh");
    assert_eq!(first.manifest, rev1);
    let events_after_first = replica.stats().events;
    assert_eq!(events_after_first, total_outbox(&mut client, &career) as u64);
    assert!(events_after_first > 0);
    let fetched = replica.stats().fetched_blobs;
    let hits = replica.stats().hits;

    let duplicate = replica.refresh(&mut client, &career).expect("duplicate refresh");
    assert_eq!(duplicate.manifest, rev1);
    assert_eq!(
        replica.stats().fetched_blobs,
        fetched,
        "duplicate refresh fetches nothing"
    );
    assert_eq!(
        replica.stats().hits - hits,
        u64::from(index_store::PARTITION_COUNT)
    );
    assert_eq!(
        replica.stats().events,
        events_after_first,
        "already consumed outbox events are not replayed"
    );

    let rev2 = index_store::publish(&mut client, &career, "rev-2", Some("rev-1"), &rows, true)
        .expect("no-op revision");
    assert_eq!(rev2.partitions, rev1.partitions);
    assert_eq!(outbox_count(&mut client, &career, "rev-2"), 0);
    let fetched = replica.stats().fetched_blobs;
    let hits = replica.stats().hits;
    let updated = replica
        .refresh(&mut client, &career)
        .expect("refresh no-op revision");
    assert_eq!(updated.manifest, rev2);
    assert_eq!(pinned_rows(&updated), pinned_rows(&first));
    assert_eq!(
        replica.stats().fetched_blobs,
        fetched,
        "a no-op revision fetches no blobs"
    );
    assert_eq!(
        replica.stats().hits - hits,
        u64::from(index_store::PARTITION_COUNT)
    );
    assert_eq!(replica.stats().events, events_after_first);
    assert_eq!(
        replica.current(&career).expect("current").manifest.revision,
        "rev-2"
    );
}

#[test]
fn failed_partial_refresh_keeps_current_and_retries_after_restore() {
    let Some(mut client) = client() else {
        return;
    };
    let career = career("replica-retry");
    let rows: Vec<IndexedPlayer> = (920_001..=920_040u64)
        .map(|id| player(id, &format!("Player {id}")))
        .collect();
    let rev1 = index_store::publish(&mut client, &career, "rev-1", None, &rows, true)
        .expect("publish rev1");
    let mut replica = Replica::default();
    let current = replica.refresh(&mut client, &career).expect("refresh rev1");
    assert_eq!(current.manifest, rev1);

    let changed_id = 920_001u64;
    let changed_shard = partition_containing(&mut client, &rev1, changed_id).shard;
    let rev2 = index_store::publish(
        &mut client,
        &career,
        "rev-2",
        Some("rev-1"),
        &[player(changed_id, "Player renamed")],
        false,
    )
    .expect("publish rev2");
    let changed_partition = rev2.partitions[usize::from(changed_shard)].clone();
    let blob = client
        .query_one(
            "SELECT player_count, payload FROM foxy_scout.player_blob WHERE digest = $1",
            &[&changed_partition.digest],
        )
        .expect("load changed blob");
    let count: i32 = blob.get(0);
    let payload: Vec<u8> = blob.get(1);
    client
        .execute(
            "DELETE FROM foxy_scout.player_blob WHERE digest = $1",
            &[&changed_partition.digest],
        )
        .expect("remove changed blob");

    let fetched_before = replica.stats().fetched_blobs;
    let events_before = replica.stats().events;
    let error = replica
        .refresh(&mut client, &career)
        .expect_err("missing payload fails refresh");
    assert!(error.contains("missing"), "unexpected error: {error}");
    assert_eq!(
        replica.stats().fetched_blobs,
        fetched_before,
        "a failed stage does not count fetched blobs"
    );
    assert_eq!(
        replica.stats().events,
        events_before,
        "a failed refresh does not consume outbox events"
    );
    let still = replica.current(&career).expect("current pin retained");
    assert_eq!(still.manifest, rev1);
    assert_eq!(pinned_rows(&still), sorted_rows(rows.clone()));

    client
        .execute(
            "INSERT INTO foxy_scout.player_blob (digest, player_count, payload)
             VALUES ($1, $2, $3) ON CONFLICT (digest) DO NOTHING",
            &[&changed_partition.digest, &count, &payload],
        )
        .expect("restore blob");
    let recovered = replica.refresh(&mut client, &career).expect("retry after restore");
    assert_eq!(recovered.manifest, rev2);
    assert_eq!(replica.stats().fetched_blobs - fetched_before, 1);
    assert_eq!(
        pinned_rows(&recovered)
            .iter()
            .find(|row| row.player.id == changed_id)
            .expect("updated row")
            .player
            .name,
        "Player renamed"
    );
    assert!(replica.stats().events > events_before);
}

#[test]
fn tampered_payloads_and_invalid_staging_never_publish() {
    let Some(mut client) = client() else {
        return;
    };
    let career = career("replica-tamper");
    let rows: Vec<IndexedPlayer> = (930_001..=930_030u64)
        .map(|id| player(id, &format!("Player {id}")))
        .collect();
    let rev1 = index_store::publish(&mut client, &career, "rev-1", None, &rows, true)
        .expect("publish rev1");
    let mut replica = Replica::default();
    let current = replica.refresh(&mut client, &career).expect("refresh rev1");
    assert_eq!(current.manifest, rev1);

    let changed_id = 930_001u64;
    let changed_shard = partition_containing(&mut client, &rev1, changed_id).shard;
    let rev2 = index_store::publish(
        &mut client,
        &career,
        "rev-2",
        Some("rev-1"),
        &[player(changed_id, "Player renamed")],
        false,
    )
    .expect("publish rev2");
    let changed_partition = rev2.partitions[usize::from(changed_shard)].clone();
    let original: Vec<u8> = client
        .query_one(
            "SELECT payload FROM foxy_scout.player_blob WHERE digest = $1",
            &[&changed_partition.digest],
        )
        .expect("load blob")
        .get(0);
    let payload = index_store::read_payload(&mut client, &changed_partition).expect("read payload");
    assert_eq!(payload, original);
    let decoded = index_store::decode_partition(&payload, &changed_partition)
        .expect("decode verified payload");
    assert_eq!(decoded.len() as u64, changed_partition.count);
    let mut tampered = original.clone();
    tampered.push(0);
    assert!(
        index_store::decode_partition(&tampered, &changed_partition).is_err(),
        "decode rejects tampered bytes"
    );
    client
        .execute(
            "UPDATE foxy_scout.player_blob SET payload = $2::bytea WHERE digest = $1",
            &[&changed_partition.digest, &tampered],
        )
        .expect("tamper blob");
    let error = replica
        .refresh(&mut client, &career)
        .expect_err("tampered payload rejected");
    assert!(error.contains("digest"), "unexpected error: {error}");
    assert_eq!(replica.current(&career).expect("current").manifest, rev1);
    client
        .execute(
            "UPDATE foxy_scout.player_blob SET payload = $2::bytea WHERE digest = $1",
            &[&changed_partition.digest, &original],
        )
        .expect("restore blob");

    let mut bad_shape = rev2.clone();
    bad_shape.partitions.swap(0, 1);
    let error = replica
        .stage(bad_shape, |_part| Ok(original.clone()))
        .expect_err("unordered manifest rejected");
    assert!(error.contains("ordered"), "unexpected error: {error}");
    let mut bad_len = rev2.clone();
    bad_len.partitions.pop();
    let error = replica
        .stage(bad_len, |_part| Ok(original.clone()))
        .expect_err("short manifest rejected");
    assert!(error.contains("partitions"), "unexpected error: {error}");
    let mut bad_digest = rev2.clone();
    bad_digest.partitions[usize::from(changed_shard)].digest = "not-a-digest".into();
    let error = replica
        .stage(bad_digest, |_part| Ok(original.clone()))
        .expect_err("invalid digest rejected");
    assert!(error.contains("digest"), "unexpected error: {error}");

    let error = replica
        .stage(rev2.clone(), |part| {
            if part.shard == changed_shard {
                Err("simulated missing payload".to_string())
            } else {
                index_store::read_payload(&mut client, part)
            }
        })
        .expect_err("missing payload rejected");
    assert!(
        error.contains("simulated missing payload"),
        "unexpected error: {error}"
    );
    assert_eq!(replica.current(&career).expect("current").manifest, rev1);
    let error = replica
        .stage(rev2.clone(), |part| {
            if part.shard == changed_shard {
                Ok(tampered.clone())
            } else {
                index_store::read_payload(&mut client, part)
            }
        })
        .expect_err("corrupt payload rejected");
    assert!(error.contains("digest"), "unexpected error: {error}");
    assert_eq!(replica.current(&career).expect("current").manifest, rev1);

    let refreshed = replica.refresh(&mut client, &career).expect("refresh after restore");
    assert_eq!(refreshed.manifest, rev2);
    assert_eq!(
        pinned_rows(&refreshed)
            .iter()
            .find(|row| row.player.id == changed_id)
            .expect("updated row")
            .player
            .name,
        "Player renamed"
    );
}

#[test]
fn outbox_gaps_and_missing_events_still_reconcile_canonical_head() {
    let Some(mut client) = client() else {
        return;
    };
    let career = career("replica-gap");
    let rows: Vec<IndexedPlayer> = (940_001..=940_060u64)
        .map(|id| player(id, &format!("Player {id}")))
        .collect();
    let rev1 = index_store::publish(&mut client, &career, "rev-1", None, &rows, true)
        .expect("publish rev1");
    let mut replica = Replica::default();
    let pinned = replica.refresh(&mut client, &career).expect("refresh rev1");
    let events_before = replica.stats().events;
    assert!(events_before > 0);

    let populated: Vec<Partition> = rev1
        .partitions
        .iter()
        .filter(|partition| partition.count > 0)
        .cloned()
        .collect();
    assert!(populated.len() >= 2, "the fixture spans several shards");
    let first_id = index_store::read_partition(&mut client, &populated[0])
        .expect("read first shard")[0]
        .player
        .id;
    let second_id = index_store::read_partition(&mut client, &populated[1])
        .expect("read second shard")[0]
        .player
        .id;
    assert_ne!(populated[0].shard, populated[1].shard);

    let rev2 = index_store::publish(
        &mut client,
        &career,
        "rev-2",
        Some("rev-1"),
        &[player(first_id, "Second name")],
        false,
    )
    .expect("publish rev2");
    client
        .execute(
            "DELETE FROM foxy_scout.outbox WHERE career = $1 AND revision = $2",
            &[&career, &"rev-2"],
        )
        .expect("drop rev-2 outbox events");
    let rev3 = index_store::publish(
        &mut client,
        &career,
        "rev-3",
        Some("rev-2"),
        &[player(second_id, "Third name")],
        false,
    )
    .expect("publish rev3");
    let changed_from_rev1 = changed_shards(&pinned.manifest, &rev3);
    assert_eq!(changed_from_rev1, 2);
    assert_ne!(rev2.partitions, rev1.partitions);

    let fetched_before = replica.stats().fetched_blobs;
    let hits_before = replica.stats().hits;
    let refreshed = replica
        .refresh(&mut client, &career)
        .expect("refresh across an outbox gap");
    assert_eq!(refreshed.manifest, rev3);
    let stored = pinned_rows(&refreshed);
    assert_eq!(
        stored
            .iter()
            .find(|row| row.player.id == first_id)
            .expect("first row")
            .player
            .name,
        "Second name"
    );
    assert_eq!(
        stored
            .iter()
            .find(|row| row.player.id == second_id)
            .expect("second row")
            .player
            .name,
        "Third name"
    );
    assert_eq!(
        replica.stats().fetched_blobs - fetched_before,
        changed_from_rev1 as u64
    );
    assert_eq!(
        replica.stats().hits - hits_before,
        u64::from(index_store::PARTITION_COUNT) - changed_from_rev1 as u64
    );
    assert!(replica.stats().events > events_before);

    let rev4 = index_store::publish(&mut client, &career, "rev-4", Some("rev-3"), &[], false)
        .expect("no-op revision");
    assert_eq!(outbox_count(&mut client, &career, "rev-4"), 0);
    let events_before = replica.stats().events;
    let fetched_before = replica.stats().fetched_blobs;
    let refreshed = replica
        .refresh(&mut client, &career)
        .expect("refresh with no new events");
    assert_eq!(refreshed.manifest, rev4);
    assert_eq!(replica.stats().events, events_before);
    assert_eq!(replica.stats().fetched_blobs, fetched_before);
}

#[test]
fn cross_career_isolation_and_historical_pin() {
    let Some(mut client) = client() else {
        return;
    };
    let career_a = career("replica-a");
    let career_b = career("replica-b");
    let rev_a1 = index_store::publish(
        &mut client,
        &career_a,
        "rev-1",
        None,
        &players(950_001..=950_030),
        true,
    )
    .expect("publish a rev1");
    let rev_b1 = index_store::publish(
        &mut client,
        &career_b,
        "rev-1",
        None,
        &players(960_001..=960_030),
        true,
    )
    .expect("publish b rev1");
    let mut replica = Replica::default();
    let a1 = replica.refresh(&mut client, &career_a).expect("refresh a");
    let b1 = replica.refresh(&mut client, &career_b).expect("refresh b");
    assert_eq!(a1.manifest, rev_a1);
    assert_eq!(b1.manifest, rev_b1);
    assert_eq!(ids(&pinned_rows(&a1))[0], 950_001);
    assert_eq!(ids(&pinned_rows(&b1))[0], 960_001);
    assert_eq!(
        replica.current(&career_a).expect("a current").manifest,
        rev_a1
    );
    assert_eq!(
        replica.current(&career_b).expect("b current").manifest,
        rev_b1
    );

    let rev_a2 = index_store::publish(
        &mut client,
        &career_a,
        "rev-2",
        Some("rev-1"),
        &[player(950_001, "A renamed")],
        false,
    )
    .expect("publish a rev2");
    let a2 = replica.refresh(&mut client, &career_a).expect("refresh a rev2");
    assert_eq!(a2.manifest, rev_a2);
    assert_eq!(
        replica.current(&career_b).expect("b current").manifest,
        rev_b1,
        "refreshing career A does not touch career B"
    );
    assert_eq!(
        ids(&pinned_rows(&replica.current(&career_b).expect("b current")))[0],
        960_001
    );
    drop(a1);

    let fetched_before = replica.stats().fetched_blobs;
    let historical = replica
        .pin(&mut client, &career_a, "rev-1")
        .expect("pin historical revision");
    assert_eq!(historical.manifest, rev_a1);
    assert_eq!(
        pinned_rows(&historical)
            .iter()
            .find(|row| row.player.id == 950_001)
            .expect("historical row")
            .player
            .name,
        "Player 950001"
    );
    assert_eq!(
        replica.stats().fetched_blobs - fetched_before,
        changed_shards(&rev_a1, &rev_a2) as u64,
        "only changed historical shards are fetched"
    );
    assert_eq!(
        replica.current(&career_a).expect("a current").manifest.revision,
        "rev-2"
    );
    assert_eq!(
        index_store::head(&mut client, &career_a)
            .expect("head")
            .expect("head exists")
            .revision,
        "rev-2",
        "pinning history must not move the published head"
    );
    assert_eq!(
        replica
            .pin(&mut client, &career_b, "rev-1")
            .expect("pin b")
            .manifest,
        rev_b1
    );
    assert!(replica.pin(&mut client, &career_a, "missing").is_err());
    assert!(replica.pin(&mut client, "  ", "rev-1").is_err());
    assert_eq!(
        replica.current(&career_a).expect("a current").manifest.revision,
        "rev-2"
    );
}

#[test]
fn staged_revision_installs_without_touching_current_until_installed() {
    let Some(mut client) = client() else {
        return;
    };
    let career = career("replica-stage");
    let rows = players(980_001..=980_020);
    let manifest = index_store::publish(&mut client, &career, "rev-1", None, &rows, true)
        .expect("publish");
    let mut replica = Replica::default();
    let staged = replica
        .stage(manifest.clone(), |part| {
            index_store::read_payload(&mut client, part)
        })
        .expect("stage through a transport-independent fetch closure");
    assert_eq!(staged.manifest, manifest);
    assert_eq!(pinned_rows(&staged), sorted_rows(rows));
    assert!(
        replica.current(&career).is_none(),
        "staging alone does not publish"
    );
    assert_eq!(
        replica.stats().fetched_blobs,
        u64::from(index_store::PARTITION_COUNT)
    );
    let installed = Arc::clone(&staged);
    replica.install(staged);
    assert_eq!(
        replica.current(&career).expect("current").manifest,
        manifest
    );
    assert_eq!(
        pinned_rows(&installed),
        pinned_rows(&replica.current(&career).expect("current"))
    );
}

#[test]
fn publication_emits_a_transactional_wakeup_notification() {
    let Some(mut client) = client() else {
        return;
    };
    let connection = connection_string().expect("connection string");
    let mut listener = Client::connect(&connection, NoTls).expect("connect listener");
    listener
        .batch_execute("LISTEN foxy_index")
        .expect("listen on foxy_index");
    while listener
        .notifications()
        .iter()
        .next()
        .expect("drain buffered notifications")
        .is_some()
    {}

    let career = career("notify");
    index_store::publish(
        &mut client,
        &career,
        "rev-1",
        None,
        &[player(970_001, "Alpha")],
        true,
    )
    .expect("publish");
    let notification = listener
        .notifications()
        .timeout_iter(Duration::from_secs(5))
        .next()
        .expect("read notification")
        .expect("publication notification");
    assert_eq!(notification.channel(), "foxy_index");
    assert!(
        notification.payload().is_empty(),
        "wakeup payload must be opaque, got {:?}",
        notification.payload()
    );
    assert!(!notification.payload().contains(&career));
    assert!(!notification.payload().contains("rev-1"));
}
