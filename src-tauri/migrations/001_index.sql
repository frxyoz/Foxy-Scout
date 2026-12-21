-- Foxy Scout distributed index store, schema version 2.
--
-- Applied transactionally by `index_store::migrate`, which also records the
-- version in `foxy_scout.schema_version` and refuses newer versions. Every
-- statement is idempotent so a re-run of this file is harmless. No destructive
-- statements: published blobs and revisions are immutable and retained.

CREATE SCHEMA IF NOT EXISTS foxy_scout;

CREATE TABLE IF NOT EXISTS foxy_scout.schema_version (
    version integer PRIMARY KEY,
    applied_at timestamptz NOT NULL DEFAULT now()
);

-- Content-addressed, immutable partition payloads. A blob is written once per
-- digest and reused by every career/revision that shares the same content.
CREATE TABLE IF NOT EXISTS foxy_scout.player_blob (
    digest text PRIMARY KEY,
    player_count integer NOT NULL CHECK (player_count >= 0),
    payload bytea NOT NULL,
    created_at timestamptz NOT NULL DEFAULT now()
);

-- One immutable row per published revision. `partitions` is canonical JSON for
-- exactly 64 partition references (shard, digest, count), including empty ones.
-- `input_digest` binds the revision to the exact normalized publication input
-- (ordered rows, complete flag, expected parent) so an altered retry is
-- rejected even when it would merge to the same dataset.
CREATE TABLE IF NOT EXISTS foxy_scout.revision (
    career text NOT NULL,
    revision text NOT NULL,
    parent text,
    complete boolean NOT NULL,
    partitions text NOT NULL,
    input_digest text,
    created_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (career, revision)
);

-- Additive upgrade for installations created before the input binding existed.
-- Legacy revisions keep NULL and are never treated as verifiable retries.
ALTER TABLE foxy_scout.revision ADD COLUMN IF NOT EXISTS input_digest text;

-- Current revision per career. Advanced atomically with the revision row.
CREATE TABLE IF NOT EXISTS foxy_scout.head (
    career text PRIMARY KEY,
    revision text NOT NULL,
    updated_at timestamptz NOT NULL DEFAULT now()
);

-- Transactional outbox: one event per partition whose content changed in the
-- revision. The unique constraint keeps retries from duplicating events.
CREATE TABLE IF NOT EXISTS foxy_scout.outbox (
    id bigserial PRIMARY KEY,
    career text NOT NULL,
    revision text NOT NULL,
    shard smallint NOT NULL,
    digest text NOT NULL,
    created_at timestamptz NOT NULL DEFAULT now(),
    UNIQUE (career, revision, shard)
);

CREATE INDEX IF NOT EXISTS outbox_career_id_idx ON foxy_scout.outbox (career, id);
