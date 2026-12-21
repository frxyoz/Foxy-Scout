# Foxy Scout Cluster Worker (`foxy-worker`)

The standalone optimization worker connects to a `foxy.compute.v1.Coordinator`
gRPC endpoint over mutual TLS (mTLS). It is built only when the `cluster-rpc`
feature is enabled and does not depend on `cluster-store` or any database
credentials.

## Build

```sh
cargo build --manifest-path src-tauri/Cargo.toml \
  --no-default-features --features cluster-rpc \
  --bin foxy-worker
```

## Configuration

All configuration is supplied via environment variables:

| Variable | Required | Description |
| --- | --- | --- |
| `FSS_COORDINATOR_URL` | Yes | `https://` coordinator endpoint (no userinfo, query, fragment, or non-root path). |
| `FSS_WORKER_ID` | Yes | Bounded ASCII worker identifier (`[A-Za-z0-9._:-]`, max 128 chars). |
| `FSS_CA_CERT` | Yes | Path to PEM CA certificate used to validate the coordinator server certificate. |
| `FSS_CLIENT_CERT` | Yes | Path to PEM client certificate presented for mutual TLS authentication. |
| `FSS_CLIENT_KEY` | Yes | Path to PEM private key matching `FSS_CLIENT_CERT`. |
| `FSS_WORKER_ONCE` | No | Set to `1` to exit after handling a single acquired task (unset or `0` runs continuously). |
| `FSS_DRAIN_FILE` | No | Optional path to a drain marker file. Once the file exists, the worker finishes any active lease and exits cleanly without acquiring new work. |

## Security Boundaries

- **TLS only**: Plaintext `http://` URLs are rejected. Server certificates are
  verified against `FSS_CA_CERT` and the endpoint host name; no insecure
  bypass option is provided.
- **Mutual TLS**: Coordinators use `foxy_scout::worker::load_server_tls_config`,
  which enforces `client_auth_optional(false)` against the client CA root.
- **No save files or DB access**: Workers receive only projected,
  content-addressed optimization payloads via `FetchChunk` and never read raw
  Football Manager saves or SQL/PostgreSQL credentials.
- **Secret handling**: Private key contents and raw payloads are never logged.

## Execution Model

- Advertises both `OPERATION_OPTIMIZATION` and `OPERATION_SEARCH` with
  capacity `1` and `score_version = 1`, accepts any negotiated non-empty subset
  of those capabilities, and reports `FAILURE` for tasks outside the accepted
  set.
- For `OPERATION_SEARCH` tasks: rejects tasks carrying `checkpoint` or
  `incumbent`, fetches chunked input through `ChunkAssembler` with SHA-256
  verification before decoding the versioned `SearchInput` envelope (`role`,
  positive exchange rate, `shard < 64`, `1 <= k <= 50_000` wire cap), verifies
  `query.revision == task.revision` and `role.version == task.score_version`,
  executes `ranked_search::search_shard` off the async reactor while keeping
  heartbeats and cancellation/expiry responsive, and never emits `COMPLETE`
  after cancellation. `COMPLETE` carries only the bounded versioned
  `search_result` (`ShardResult`) and `counters` (`nodes = scanned`,
  `pruned = 0`), with no `incumbent`, `upper_bound`, `checkpoint`, or split
  reports. Malformed inputs report `FAILURE`.
- Maintains an independent heartbeat loop that runs continuously during chunk
  transfers and CPU solver batches, reporting live `nodes`/`pruned` counters.
- Renews lease TTL only from directives whose `job_id`, `task_id`,
  `generation`, and `session_id` match the active lease exactly.
- Streams task inputs through `ChunkAssembler` with strict sequential offset,
  size, and SHA-256 verification before JSON decoding.
- Restores checkpoints (when provided) via `decode_checkpoint`, validates any
  incumbent via `Engine::offer`, and advances bounded node batches off the
  async reactor.
- Emits monotonically sequenced `IMPROVE` and periodic (~250 ms) `CHECKPOINT`
  reports, and includes the final checkpoint, counters, upper bound, and best
  solution on `COMPLETE`.
- Handles `split` directives via a two-step handshake: reports the current
  checkpoint and awaits a valid matching acknowledgement, calls
  `Engine::split()` with no intervening advance or incumbent offer, and on
  `Some` emits a `SPLIT` report with the retained checkpoint,
  `sibling_frontier`, and retained counters/upper bound/incumbent on the next
  sequence without advancing retained work until acknowledged. `None` continues
  safely; failed or ambiguous acknowledgements stop the lease without emitting
  `COMPLETE`, and cancellation/timeouts are honored while reports are in flight.
- Stops stale work on cancellation, lease expiry, or invalid session/lease
  acknowledgements, never emits `COMPLETE` on invalid input or cancellation,
  and reconnects with capped backoff and a fresh session after transient errors.
- Handles `Ctrl-C` cleanly by sending a best-effort checkpoint when the lease
  remains valid and shutting down without reporting completion.

## Durable Lease Scheduler (`scheduler`)

The optional PostgreSQL-backed lease scheduler is compiled only when both
`cluster-store` and `cluster-rpc` features are enabled. It stores its schema in
the `foxy_scout` namespace under a dedicated version table
(`foxy_scout.scheduler_schema_version`) and uses its own advisory migration lock
so it evolves independently of the index store schema.

### Scheduling and Lease Rules

- **Lock order**: Every scheduler transaction acquires row locks strictly in
  the order `scheduler_worker` (by `worker_id ASC`) -> `scheduler_session` (by
  `session_id ASC`) -> `scheduler_job` (by `job_id ASC`) -> `scheduler_task` (by
  `task_id ASC`).
- **Priority, aging, and FIFO**: Eligible queued tasks are ordered by
  `priority + floor(max(0, now() - available_at) / 60s)` descending, then by
  job creation order (`created_at ASC, seq ASC`), then task creation order
  (`created_at ASC, seq ASC`).
- **Clock and lease TTL**: All lease expiry checks, heartbeat renewals, and
  retry backoff timestamps use the PostgreSQL server wall clock
  (`clock_timestamp()`), never transaction-start `now()`. Expiry is rechecked
  explicitly after acquiring row locks before any mutation so lock waits cannot
  accept stale reports or renew expired leases. Workers cannot extend leases
  using local clocks, and expired/cancelled/stale tasks always receive
  `cancel = true` on heartbeat and are denied `FetchChunk`.
- **Retry backoff and exhaustion**: Reaping an expired lease preserves the last
  checkpoint, counters, and bound, increments generation on the next claim, and
  applies capped exponential backoff (`100 ms * 2^(attempts - 1)`, capped at
  `30 s`). When `attempts >= max_attempts`, the task and job transition to
  `failed` — expiry never marks a job complete or optimal.
- **Worker identity and fencing**: Each `worker_id` is permanently bound to the
  SHA-256 fingerprint of the certificate presented on its first registration.
  Re-registration generates a new opaque session ID, marks prior active
  sessions inactive, and immediately requeues their leased tasks (or fails them
  if `attempts >= max_attempts`).
- **Idle split demand**: When an idle (`active_leased == 0`) optimization-capable
  worker calls `acquire` with no queued task available, the scheduler marks at
  most one busy compatible task with `split_requested = true`, bounded to
  `3` requests per task with a `5 s` cooldown. The flag clears when emitted on
  the busy worker's next heartbeat directive.

### Operational Limits

- **No long transactions**: `Engine::new`, initial checkpoint encoding, report
  payload decoding, incumbent evaluation, checkpoint restoration, and split
  validation all run outside database transactions. `FetchChunk` streams bounded
  SQL `substring` slices (`<= 1 MiB`) guarded by active lease, session,
  generation, expiry, and input digest.
- **Transactional reports and summaries**:
  - `report_seq` is scoped to each lease generation (reset on `acquire`),
    starts at `1`, and advances consecutively. An exact retry of the last
    accepted report (matching protobuf SHA-256 digest and owning session)
    returns the same acknowledgement without mutation, including `SPLIT` and
    `COMPLETE`. Changed replays, gaps, stale owners, expired leases, cancelled
    jobs, and wrong operations are rejected.
  - Durable checkpoint counters (`checkpoint_nodes`, `checkpoint_pruned`) are
    stored separately from heartbeat estimates (`nodes`, `pruned`) so a racing
    heartbeat can never invalidate an in-flight report or a resumed checkpoint.
  - Every incumbent is independently verified via `optimizer::evaluate` and
    reconciled across tasks (highest score, then lexicographically smallest
    original-slot IDs). `COMPLETE` requires a restored exhausted checkpoint and
    reconciles its incumbent even if omitted from the report.
  - `SPLIT` validates atomically against the last acknowledged checkpoint via
    `optimizer::validate_split`, updates the retained task, and inserts one
    queued sibling with zero counts. Failures preserve the last checkpoint and
    follow bounded retry/backoff and exhaustion rules.
  - `summary` reads a consistent `REPEATABLE READ` snapshot, derives `optimal`
    or `infeasible` only after all tasks finish with no failures, and computes
    a conservative `upper_bound` across all open tasks (including delayed
    retries), returning `None` whenever the bound is unknown.
  - **Durable search shard jobs (schema v3)**: `submit_search` stores one
    immutable `OPERATION_SEARCH` job and one task per shard attempt with no
    checkpoint or incumbent. `acquire` schedules optimization and search jobs
    via negotiated capabilities using the same priority aging and capacity
    limits; only optimization-capable idle workers can request splits and only
    optimization tasks ever receive split or incumbent directives. Search jobs
    accept only `FAILURE` or `COMPLETE` with a versioned `search_result`
    (`ShardResult`) and no optimization fields, committing result bytes/digest
    and terminal status atomically. `search_status` verifies the stored digest
    and rejects wrong-operation queries (just as `summary` rejects search jobs).
- **Trusted worker assumptions**: Workers are mTLS-authenticated and
  permanently bound to their first certificate fingerprint. The coordinator
  independently validates solution feasibility/totals (`optimizer::evaluate`),
  checkpoint framing/problem digest/counters/bounds (`Engine::restore`), and
  deterministic split partitions (`optimizer::validate_split`), protecting
  against stale/crashed workers, forged solutions, and corrupt or overlapping
  splits. However, the coordinator does not re-execute every pruned subtree, so
  it relies on authenticated workers not to maliciously fabricate skipped
  search traversal when producing an exhausted checkpoint. For search shard
  completion, the coordinator validates input/result digests, scope, shard,
  revision, query digest, exact `scanned` count, `matched <= scanned`, exact
  `hits.len() == min(matched, k)`, counters (`nodes == scanned`, `pruned == 0`),
  strict hit ordering, unique shard membership, and each reported hit's query
  predicates and exact score — without recomputing the full ranking over
  non-hit players. It therefore relies on authenticated workers not to
  maliciously omit valid higher-scoring matches or misreport `matched` for
  non-returned players.
- **Current scope (Stage 10f)**: Single-host, disposable-PostgreSQL,
  ephemeral-loopback mTLS operation is verified for `foxy-coordinator` and
  `foxy-worker`, including two-process work sharing, active cancellation,
  abrupt worker kill recovery, and abrupt coordinator restart recovery.
  Multi-host deployment and desktop opt-in wiring remain outside this stage.

## Production Coordinator (`foxy-coordinator`)

The coordinator binary exposes all five `foxy.compute.v1.Coordinator` RPCs over
mandatory mutual TLS, delegating to the durable PostgreSQL lease scheduler on a
bounded pool of synchronous blocking connections (no single mutex held across
requests). It migrates the scheduler schema once before serving, runs periodic
lease reaping, enforces message-size and concurrency limits, and shuts down
gracefully on `SIGINT` / `SIGTERM`.

### Build

```sh
cargo build --manifest-path src-tauri/Cargo.toml \
  --no-default-features --features cluster-store,cluster-rpc \
  --bin foxy-coordinator --bin foxy-worker
```

### Configuration

| Variable | Required | Default | Description |
| --- | --- | --- | --- |
| `FSS_DATABASE_URL` | Yes | — | Explicit local PostgreSQL Unix socket (absolute path) or loopback IP (`127.0.0.1` / `::1`) connection string for `NoTls`. Hostnames, non-loopback `hostaddr`, missing hosts, and `sslmode=require` are rejected. |
| `FSS_LISTEN_ADDR` | No | `127.0.0.1:50051` | TCP bind address for gRPC (`serve`). Port `0` selects an ephemeral port. |
| `FSS_CA_CERT` | `serve` | — | Path to PEM client CA certificate used to verify worker certificates. |
| `FSS_SERVER_CERT` | `serve` | — | Path to PEM coordinator server certificate. |
| `FSS_SERVER_KEY` | `serve` | — | Path to PEM private key matching `FSS_SERVER_CERT`. |
| `FSS_LEASE_MS` | No | `15000` | Task lease TTL in milliseconds (`1000..=3600000`). |
| `FSS_MAX_ATTEMPTS` | No | `4` | Maximum task attempts before failing task and job. |

### Subcommands

```sh
# Start the mTLS gRPC coordinator; prints the bound host:port line once migrated and listening.
foxy-coordinator serve

# Submit a typed optimizer::Problem JSON document read from stdin.
foxy-coordinator submit <JOB> <REVISION> <PRIORITY> < problem.json

# Print a consistent JobSummary JSON snapshot for a job.
foxy-coordinator status <JOB>

# Cancel a queued or running job (idempotent on already-cancelled jobs).
foxy-coordinator cancel <JOB>

# Print a consistent ClusterMetrics JSON snapshot (workers, queue totals, scaling demand, last 50 jobs).
foxy-coordinator metrics

# Publish a complete Vec<IndexedPlayer> JSON array from stdin as an immutable revision.
# Pass "-" as PARENT_OR_DASH when publishing the career's initial revision.
foxy-coordinator publish <CAREER> <REVISION> <PARENT_OR_DASH> < players.json

# Pin the query's immutable revision from the index store and execute a SearchPlan JSON
# read from stdin, printing SearchOutcome JSON to stdout.
foxy-coordinator search <CAREER> < search_plan.json
```

Example `SearchPlan` JSON (all monetary bounds are minor units of the selected
display currency, converted against canonical USD cents with exact `u128`
cross-products):

```json
{
  "request_id": "search-001",
  "mode": "auto",
  "priority": 10,
  "deadline_ms": 15000,
  "hedge_ms": 1000,
  "query": {
    "revision": "rev-0001",
    "role": {
      "version": 1,
      "position": "ST",
      "min_familiarity": 15,
      "weights": { "Fin": 4, "OTB": 3, "Pac": 2 }
    },
    "age_under": 26,
    "market_under": 10000000,
    "weekly_at_most": 100000,
    "usd_per_unit_micros": 1250000,
    "k": 25
  }
}
```

### Distributed Scatter-Gather (`distributed_search`)

- **Schema v4 (`excluded_worker_id`)**: Adds a nullable `excluded_worker_id`
  column on `foxy_scout.scheduler_job` so hedged search attempts are prevented
  from being claimed by the slow original owner during `acquire` (both in
  candidate filtering and under the job lock). Existing optimization jobs leave
  the column `NULL` with unchanged behavior.
- **Mode routing**:
  - `auto`: runs locally via `ranked_search::full_scan` (truncated to `k`) when
    total players `< 4096`, when no live compatible search worker has refreshed
    within `lease_ms`, or when `k > 50_000`. Otherwise dispatches distributed.
  - `local`: always executes locally with `complete = true`.
  - `distributed`: never falls back silently to local execution; rejects
    `k > 50_000`.
- **Execution and hedging**: Empty shards are counted locally without queueing
  jobs. Nonempty shards use deterministic SHA-256-derived job IDs containing no
  paths. A slow leased shard may trigger at most one hedge attempt after
  `hedge_ms` when another live compatible worker exists, excluding the primary
  owner. Only one validated response per shard is merged via
  `ranked_search::merge`.
- **Cleanup and limitations**: Losing hedge attempts are cancelled once the
  winning attempt completes, and all remaining owned tasks are cancelled on
  timeout or error. Exhausted or timed-out shards return an incomplete ranking
  (`complete = false`, explicit sorted `missing` shard IDs) and must never be
  treated as an untruncated full export. No raw Football Manager saves are
  accepted or stored; inputs are bounded projected `IndexedPlayer` / `SearchPlan`
  JSON documents. Single-host disposable PostgreSQL 14 and loopback mTLS
  scope applies; multi-host deployment remains outside this stage.

Cleanup for disposable verification runs is handled automatically by
`scripts/test_index_store.sh`, which stops and removes the private Unix-socket
PostgreSQL cluster on exit.

### Trust Boundaries

- **Coordinator <-> PostgreSQL**: Only local Unix socket paths or explicit
  loopback IPs are accepted for `NoTls`. Workers never receive
  `FSS_DATABASE_URL` or any database credentials.
- **Coordinator <-> Workers**: Mandatory mutual TLS via
  `worker::load_server_tls_config`. Every RPC computes the worker certificate
  fingerprint strictly from the authenticated TLS peer leaf certificate DER
  bytes via SHA-256; RPC metadata headers are never trusted for identity.
- **Error sanitization**: All gRPC status responses and CLI errors strip raw
  PostgreSQL errors, DSNs, credentials, and SQL text.
- **Fail-closed CLI**: Invalid options, remote DSNs, missing TLS files, invalid
  identifiers, or malformed stdin JSON exit non-zero without logging secrets.

### Crash-Recovery Verification (Stage 10f, Single-Host Scope)

Verified against a private Unix-socket PostgreSQL 14 cluster created by
`scripts/test_index_store.sh` with ephemeral loopback mTLS (`127.0.0.1:0`),
cleared worker environments (`.env_clear()` with only required `FSS_*` vars; no
`FSS_DATABASE_URL` or `FSS_INDEX_STORE_*`), and explicit disposable-harness
guards (`FSS_INDEX_STORE_DISPOSABLE=1` and canonical `FSS_INDEX_STORE_DATA_DIR`
matched against `SELECT current_setting('data_directory')` before destructive
setup or `TRUNCATE`).

| Scenario | Recovery Mechanism | Observed Sample Timings (monotonic, non-binding) | Verified Invariants |
| --- | --- | --- | --- |
| Abrupt worker A kill (`SIGKILL`) mid-search, no second worker present | Server-clock lease expiry (`1000 ms` TTL), periodic reap, retry backoff, and reassignment to distinct worker B with distinct mTLS leaf cert (no manual DB clock edits) | `kill_to_new_lease_ms = 1294`, `kill_to_resumed_progress_ms = 1306`, `serial_ms = 5006`, `saved_nodes = 256 -> first_resumed_nodes = 3456 -> final_nodes = 9707961` | Same `task_id`, generation `1 -> 2`, checkpoint digest/counters never reset, exact optimal tied solution, `nodes = 9707961` and `pruned = 9125168` equal serial, `done = 1`, zero splits/duplicates |
| Abrupt coordinator restart (`SIGKILL`) after durable progress on same DB | Replacement `foxy-coordinator` bound to the **same endpoint** (`FSS_LISTEN_ADDR`); existing `foxy-worker` stays running and reconnects automatically via a new session | `kill_to_new_session_ms = 232`, `kill_to_resumed_progress_ms = 232`, `serial_ms = 4847`, `saved_nodes = 96 -> first_resumed_nodes = 256 -> final_nodes = 9707961` | Same `task_id`, new `session_id`, generation `1 -> 2`, no lost durable progress, no duplicate tasks (`1`), never early done, exact optimal tied solution, `nodes` and `pruned` equal serial |

These measurements confirm real single-host process-crash recovery on macOS
loopback with disposable PostgreSQL 14; they do not establish latency guarantees
or cover multi-host network partitions, power loss, or desktop app wiring.

## Desktop Compute Gateway (`desktop_compute`)

The `desktop` Cargo feature now compiles `cluster-store` and `cluster-rpc`
support (`foxy_scout::desktop_compute`), using vendored `protoc` and pure-Rust
TLS/PostgreSQL crates so standalone builds require no external system services.
Ordinary desktop usage remains **standalone by default**: no server, no DSN,
and no database connection are required or opened until a caller explicitly
opts into a cluster command or distributed search.

### Operator Configuration

All configuration is backend-only via environment variables and is never
exposed to the frontend, errors, or logs:

| Variable | Required | Default | Description |
| --- | --- | --- | --- |
| `FSS_DATABASE_URL` | Opt-in cluster | — | Validated via `coordinator::validate_local_pg_url` and opened via `coordinator::connect_local_pg` (absolute Unix socket path or explicit loopback IP only; no `sslmode=require`). |
| `FSS_LEASE_MS` | No | `15000` | Task lease TTL in milliseconds (`1000..=3600000`). |
| `FSS_MAX_ATTEMPTS` | No | `4` | Maximum task attempts before failing task and job. |

All PostgreSQL work runs inside `tauri::async_runtime::spawn_blocking` outside
the Tokio reactor so UI and async worker threads are never blocked.

### Desktop Commands

- `cluster_configured() -> bool` — checks whether `FSS_DATABASE_URL` is present
  and non-empty without connecting to PostgreSQL or leaking the value.
- `cluster_submit(input: PlanInput) -> Result<JobSummary, String>` — prepares
  the full candidate pool via `planner::prepare_submission`, checks the save
  fingerprint before and after loading, enforces `planner-<lowercase UUID>` job
  IDs, rejects `time_limit_ms: Some(_)` until supported, runs scheduler
  migrations, submits to the shared queue using `request_id` as the scheduler
  job ID, and returns the `JobSummary` without silent local fallback.
- `cluster_status(id: String) -> Result<JobSummary, String>` — returns a
  consistent summary for a `planner-<lowercase UUID>` job ID.
- `cluster_cancel(id: String) -> Result<(), String>` — idempotently cancels a
  queued or running `planner-<lowercase UUID>` job.
- `cluster_metrics() -> Result<ClusterMetrics, String>` — returns a consistent
  read-only snapshot of active worker sessions, queue/capacity totals,
  non-double-counted `desired_extra_workers`, and the last 50 jobs (with up to
  32 chronological incumbent history points each), using existing backend
  configuration and sanitized errors.

### Scheduler Observability (Schema v5)

Schema version 5 adds two durable per-task counters (`checkpoint_count` and
`expiry_count`) and the `foxy_scout.scheduler_incumbent_history` table
(`job_id` FK with `ON DELETE CASCADE`, `seq`, database `recorded_at`, and
`score` only, primary-key indexed on `(job_id, seq)`). No raw payloads,
solution IDs, save paths, session IDs, certificate fingerprints, error
messages, or credentials are recorded or returned by `Scheduler::metrics()`.

- **Counter semantics**:
  - `checkpoints` counts accepted checkpoint saves across `CHECKPOINT`,
    `IMPROVE` (only when a checkpoint is attached), `SPLIT` (retained task), and
    `COMPLETE`. Exact report replays do not increment the count.
  - `expiries` counts actual lease expirations reaped by `reap` (including
    requeue, retry exhaustion, and expired tasks on inactive jobs). Worker
    re-registration fencing does not increment `expiries`.
  - `retries` is `sum(max(attempts - 1, 0))` across each job's tasks.
  - `history` records committed incumbent replacements (including
    lexicographically better equal-score ties) inside the same transaction as
    the job incumbent update, capped at the last 32 points per job in ascending
    `seq` order.
- **Snapshot consistency and limits**:
  - `Scheduler::metrics()` runs inside a single `REPEATABLE READ READ ONLY`
    transaction anchored to one PostgreSQL `clock_timestamp()`, avoids reading
    `bytea` payloads, and uses a fixed set of queries (no N+1 lookups).
  - `workers` includes active sessions only; `live` uses the same freshness
    rule as `live_compatible_worker_count`
    (`last_heartbeat_at + lease_ttl > snapshot_ts`).
  - `capacity` sums capacity over live sessions only; `available` sums
    `max(0, capacity - leased)` over live sessions only.
  - `desired_extra_workers` groups ready queued tasks
    (`available_at <= snapshot_ts`, parent job `queued` or `running`) and live
    spare slots by `score_version`, absorbing optimization-only and search-only
    spare slots first, then subtracting dual-capability spare slots once
    (`max(0, rem_opt + rem_search - spare_dual) + ready_other`) so dual slots
    are never double-counted.
  - Returns at most the 50 most recent jobs (`ORDER BY created_at DESC, seq DESC`).
    Global `queued` and `leased` reflect all active jobs even when more than 50
    jobs exist. Job `status`, `nodes`, `pruned`, and `upper_bound` match
    `summary()` for optimization jobs and `search_status()` for search jobs
    (`elapsed_ms` freezes at `updated_at - created_at` for terminal jobs).
  - Known limitation: `excluded_worker_id` on hedged search shard attempts is
    not modelled in the aggregate `desired_extra_workers` count, and initial
    greedy incumbents stored during `submit` do not emit a history row (only
    committed report updates do).
- `ranked_search(input: RankedInput) -> Result<RankedOutput, String>` — checks
  the save fingerprint before and after loading against `plan.query.revision`,
  projects positive unique IDs via `scouting::project`, counts malformed rows
  in `excluded`, and rejects ambiguous duplicate UIDs.

### Data Boundaries

- **Local vs distributed search**: `mode = "local"` always runs offline via
  `ranked_search::full_scan` with zero database writes (truncating to `k`
  unless `export_all = true`). `export_all = true` is allowed only in local
  mode. `mode = "auto"` stays offline when unconfigured, below `4096` players,
  above the wire `k` cap, or when no live compatible search worker exists.
- **Complete projected publication**: `mode = "distributed"` never falls back
  locally and publishes only projected `IndexedPlayer` rows (never raw saves
  or raw save paths). It preserves unknown fields as `None`, rejects empty
  snapshots, reader warnings (possible partial coverage), and excluded
  malformed rows before publishing so unsafe deletes cannot occur.
- **Revision reuse without rollback**: Retrying an already-published revision
  validates exact stored content against the projected rows before reusing it
  and never rolls back a newer career head. Content mismatches fail with a
  conflict error.
- **Error sanitization**: Errors returned across the desktop boundary strip
  DSNs, credentials, raw SQL text, and PostgreSQL diagnostics.
- **Local jobs API unchanged**: Existing `planner_submit`, `planner_list`,
  `planner_get`, `planner_details`, and `planner_control` commands remain
  independent on the local SQLite pool.

## Opt-In Bounded Process Autoscaler (`foxy-scaler`)

`foxy-scaler` is an explicit, CLI-only local worker autoscaler compiled only
when both `cluster-store` and `cluster-rpc` features are enabled. It is never
installed as a background service and is never started automatically by the
desktop application.

### Build

```sh
cargo build --manifest-path src-tauri/Cargo.toml \
  --no-default-features --features cluster-store,cluster-rpc \
  --bin foxy-scaler --bin foxy-worker
```

### Configuration

All settings are supplied via environment variables (no command-line arguments):

| Variable | Required | Default | Description |
| --- | --- | --- | --- |
| `FSS_DATABASE_URL` | Yes | — | Local Unix socket or loopback IP PostgreSQL connection string validated via `coordinator::validate_local_pg_url`. Never forwarded to workers or logged. |
| `FSS_COORDINATOR_URL` | Yes | — | Explicit loopback `https://` coordinator URL (`127.0.0.1` or `::1`, no userinfo, query, fragment, or extra path). |
| `FSS_CA_CERT` | Yes | — | Path to PEM CA certificate used by spawned workers to verify the coordinator. |
| `FSS_CLIENT_CERT` | Yes | — | Path to PEM client certificate presented by spawned workers for mTLS. |
| `FSS_CLIENT_KEY` | Yes | — | Path to PEM private key matching `FSS_CLIENT_CERT`. |
| `FSS_SCALER_MAX` | Yes | — | Explicit hard cap on managed worker processes, bounded to `1..=min(available_parallelism, 8)`. |
| `FSS_SCALER_MIN` | No | `0` | Minimum managed worker count (`0..=FSS_SCALER_MAX`). |
| `FSS_SCALER_ID` | No | `scaler-<pid>-<nonce>` | Bounded ASCII instance prefix (`<= 96` chars). Spawned workers receive unique IDs `<instance>-s<slot>`. |
| `FSS_LEASE_MS` | No | `15000` | Scheduler lease TTL in milliseconds (`1000..=3600000`). |
| `FSS_MAX_ATTEMPTS` | No | `4` | Scheduler maximum task attempts (`1..=i32::MAX`). |
| `FSS_SCALER_POLL_MS` | No | `1000` | Metrics polling interval in milliseconds (`50..=60000`). |
| `FSS_SCALER_IDLE_COOLDOWN_MS` | No | `30000` | Sustained quiet period before draining an owned idle worker (`100..=3600000`). |
| `FSS_SCALER_SCALE_UP_COOLDOWN_MS` | No | `1000` | Minimum spacing between scale-up spawns (`0..=60000`). |
| `FSS_SCALER_WARMUP_MS` | No | `5000` | Warmup grace window (`200..=120000`). |
| `FSS_SCALER_SHUTDOWN_GRACE_MS` | No | `5000` | Graceful drain wait before escalating termination of owned children (`100..=120000`). |
| `FSS_SCALER_SPLIT_AFTER_MS` | No | `2000` | Age threshold (`0..=600000`) after which a running optimization job with no idle slots signals demand for one additional worker to request a split. |

### Scaling Policy and Limits

- **Direct sibling spawn**: Launches only the sibling `foxy-worker` executable
  next to `foxy-scaler` without a shell, using `Command::env_clear()` and a
  minimal allowlist (`FSS_COORDINATOR_URL`, `FSS_WORKER_ID`, `FSS_CA_CERT`,
  `FSS_CLIENT_CERT`, `FSS_CLIENT_KEY`, and a private per-child
  `FSS_DRAIN_FILE`).
- **No overshoot or stale scaling**: Uses monotonic timestamps, subtracts
  pending (not-yet-live) owned starts from `desired_extra_workers`, treats
  draining children as occupying `FSS_SCALER_MAX` until reaped, applies capped
  exponential backoff (`1 s` -> `30 s`) on repeated spawn failures, and refuses
  to scale up or down when metrics are missing or stale.
- **Splittable optimization demand**: When `available == 0`,
  `desired_extra_workers == 0`, and no owned worker is pending startup, a
  running optimization job with `leased > 0` and
  `elapsed_ms >= FSS_SCALER_SPLIT_AFTER_MS` triggers spawning one additional
  worker (up to `FSS_SCALER_MAX`) so the coordinator can request a branch split.
- **Safe scale-down and shutdown**: Only drains live, idle (`leased == 0`),
  scaler-owned workers after sustained quiet time while honoring
  `FSS_SCALER_MIN` and `FSS_SCALER_IDLE_COOLDOWN_MS`. External workers and busy
  workers are never drained. Writing `FSS_DRAIN_FILE` lets a worker finish any
  in-flight lease and exit cleanly without acquiring new work. On `SIGINT` or
  `SIGTERM`, all owned children are drained, waited up to
  `FSS_SCALER_SHUTDOWN_GRACE_MS`, then terminated and reaped strictly via their
  owned `Child` handles (no process-name kills). Private per-child temporary
  directories (`0700`) are removed when each worker is reaped or dropped.
- **Failure handling**: Database errors during metrics polling sanitize error
  output, keep metrics marked stale (preventing unintended scaling), and
  reconnect on subsequent ticks. Coordinator loss causes draining workers to
  exit cleanly rather than looping indefinitely.
- **Scope**: Single-host loopback only. External/multi-host deployments should
  consume `desired_extra_workers` from `foxy-coordinator metrics` or the
  observability dashboard instead of launching `foxy-scaler`.
