-- Foxy Scout durable lease scheduler, schema version 5.
--
-- Applied transactionally by `scheduler::migrate`, which tracks its own schema
-- version in `foxy_scout.scheduler_schema_version` independently of the index
-- store's `foxy_scout.schema_version`. Every statement is idempotent so
-- re-running this file is harmless. No secrets or raw Football Manager save
-- paths are stored in these tables.

CREATE SCHEMA IF NOT EXISTS foxy_scout;

CREATE TABLE IF NOT EXISTS foxy_scout.scheduler_schema_version (
    version integer PRIMARY KEY,
    applied_at timestamptz NOT NULL DEFAULT now()
);

-- Durable optimization jobs. The encoded problem payload and digest are
-- immutable once inserted; retries with the same `job_id` must match the
-- recorded scope, priority, and digest.
CREATE TABLE IF NOT EXISTS foxy_scout.scheduler_job (
    job_id text PRIMARY KEY,
    seq bigserial NOT NULL,
    revision text NOT NULL,
    operation integer NOT NULL CHECK (operation > 0),
    score_version integer NOT NULL CHECK (score_version > 0),
    priority integer NOT NULL,
    status text NOT NULL CHECK (status IN ('queued', 'running', 'done', 'cancelled', 'failed')),
    input_bytes bytea NOT NULL,
    input_digest text NOT NULL CHECK (char_length(input_digest) = 64),
    input_length bigint NOT NULL CHECK (input_length > 0),
    incumbent bytea,
    incumbent_digest text CHECK (incumbent_digest IS NULL OR char_length(incumbent_digest) = 64),
    incumbent_score bigint,
    search_result bytea,
    search_result_digest text CHECK (search_result_digest IS NULL OR char_length(search_result_digest) = 64),
    excluded_worker_id text,
    error_code text,
    error_message text,
    created_at timestamptz NOT NULL DEFAULT now(),
    updated_at timestamptz NOT NULL DEFAULT now()
);

-- Binds each worker identity permanently to the SHA-256 fingerprint of the
-- client certificate presented on its first registration.
CREATE TABLE IF NOT EXISTS foxy_scout.scheduler_worker (
    worker_id text PRIMARY KEY,
    cert_fingerprint text NOT NULL CHECK (char_length(cert_fingerprint) = 64),
    created_at timestamptz NOT NULL DEFAULT now()
);

-- Worker sessions with opaque generated session IDs. At most one session may
-- be active per worker_id; re-registration fences all prior active sessions.
CREATE TABLE IF NOT EXISTS foxy_scout.scheduler_session (
    session_id text PRIMARY KEY,
    worker_id text NOT NULL REFERENCES foxy_scout.scheduler_worker(worker_id),
    cert_fingerprint text NOT NULL CHECK (char_length(cert_fingerprint) = 64),
    capabilities integer[] NOT NULL CHECK (cardinality(capabilities) > 0),
    capacity integer NOT NULL CHECK (capacity > 0),
    score_version integer NOT NULL CHECK (score_version > 0),
    active boolean NOT NULL DEFAULT true,
    created_at timestamptz NOT NULL DEFAULT now(),
    last_heartbeat_at timestamptz NOT NULL DEFAULT now()
);

CREATE UNIQUE INDEX IF NOT EXISTS scheduler_session_one_active_per_worker_idx
    ON foxy_scout.scheduler_session (worker_id)
    WHERE active;

-- Schedulable tasks belonging to jobs. Holds the latest verified checkpoint,
-- monotonic counters, safe upper bound, lease ownership, retry backoff state,
-- report sequence bookkeeping, and bounded split demand state.
CREATE TABLE IF NOT EXISTS foxy_scout.scheduler_task (
    task_id text PRIMARY KEY,
    seq bigserial NOT NULL,
    job_id text NOT NULL REFERENCES foxy_scout.scheduler_job(job_id),
    status text NOT NULL CHECK (status IN ('queued', 'leased', 'done', 'cancelled', 'failed')),
    generation bigint NOT NULL DEFAULT 0 CHECK (generation >= 0),
    session_id text REFERENCES foxy_scout.scheduler_session(session_id),
    lease_expires_at timestamptz,
    available_at timestamptz NOT NULL DEFAULT now(),
    checkpoint bytea,
    checkpoint_digest text CHECK (checkpoint_digest IS NULL OR char_length(checkpoint_digest) = 64),
    nodes bigint NOT NULL DEFAULT 0 CHECK (nodes >= 0),
    pruned bigint NOT NULL DEFAULT 0 CHECK (pruned >= 0),
    checkpoint_nodes bigint NOT NULL DEFAULT 0 CHECK (checkpoint_nodes >= 0),
    checkpoint_pruned bigint NOT NULL DEFAULT 0 CHECK (checkpoint_pruned >= 0),
    upper_bound bigint,
    attempts integer NOT NULL DEFAULT 0 CHECK (attempts >= 0),
    checkpoint_count bigint NOT NULL DEFAULT 0 CHECK (checkpoint_count >= 0),
    expiry_count bigint NOT NULL DEFAULT 0 CHECK (expiry_count >= 0),
    report_seq bigint NOT NULL DEFAULT 0 CHECK (report_seq >= 0),
    last_report_digest text CHECK (last_report_digest IS NULL OR char_length(last_report_digest) = 64),
    last_report_session_id text REFERENCES foxy_scout.scheduler_session(session_id),
    split_requested boolean NOT NULL DEFAULT false,
    split_request_count integer NOT NULL DEFAULT 0 CHECK (split_request_count >= 0),
    split_requested_at timestamptz,
    created_at timestamptz NOT NULL DEFAULT now(),
    updated_at timestamptz NOT NULL DEFAULT now(),
    CHECK (
        (status = 'leased' AND session_id IS NOT NULL AND lease_expires_at IS NOT NULL)
        OR (status <> 'leased' AND session_id IS NULL AND lease_expires_at IS NULL)
    )
);

CREATE INDEX IF NOT EXISTS scheduler_task_job_id_idx
    ON foxy_scout.scheduler_task (job_id);

CREATE INDEX IF NOT EXISTS scheduler_task_queued_idx
    ON foxy_scout.scheduler_task (status, available_at)
    WHERE status = 'queued';

CREATE INDEX IF NOT EXISTS scheduler_task_leased_expiry_idx
    ON foxy_scout.scheduler_task (lease_expires_at)
    WHERE status = 'leased';

CREATE INDEX IF NOT EXISTS scheduler_task_session_idx
    ON foxy_scout.scheduler_task (session_id)
    WHERE status = 'leased';

-- Additive v2 columns for upgrades from schema version 1.
ALTER TABLE foxy_scout.scheduler_task
    ADD COLUMN IF NOT EXISTS checkpoint_nodes bigint NOT NULL DEFAULT 0 CHECK (checkpoint_nodes >= 0),
    ADD COLUMN IF NOT EXISTS checkpoint_pruned bigint NOT NULL DEFAULT 0 CHECK (checkpoint_pruned >= 0),
    ADD COLUMN IF NOT EXISTS last_report_session_id text REFERENCES foxy_scout.scheduler_session(session_id);

-- Additive v3 columns for upgrades from schema version 2.
ALTER TABLE foxy_scout.scheduler_job
    ADD COLUMN IF NOT EXISTS search_result bytea,
    ADD COLUMN IF NOT EXISTS search_result_digest text CHECK (search_result_digest IS NULL OR char_length(search_result_digest) = 64);

-- Additive v4 column for upgrades from schema version 3 (search hedge exclusion).
ALTER TABLE foxy_scout.scheduler_job
    ADD COLUMN IF NOT EXISTS excluded_worker_id text;

-- Additive v5 observability schema: durable per-task checkpoint/expiry counts
-- and transactional incumbent score history (no solution payloads or IDs).
ALTER TABLE foxy_scout.scheduler_task
    ADD COLUMN IF NOT EXISTS checkpoint_count bigint NOT NULL DEFAULT 0 CHECK (checkpoint_count >= 0),
    ADD COLUMN IF NOT EXISTS expiry_count bigint NOT NULL DEFAULT 0 CHECK (expiry_count >= 0);

CREATE TABLE IF NOT EXISTS foxy_scout.scheduler_incumbent_history (
    job_id text NOT NULL REFERENCES foxy_scout.scheduler_job(job_id) ON DELETE CASCADE,
    seq bigserial NOT NULL,
    recorded_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    score bigint NOT NULL,
    PRIMARY KEY (job_id, seq)
);
