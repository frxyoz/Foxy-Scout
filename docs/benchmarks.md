# Foxy Scout Cluster Benchmarks

This document describes the reproducible benchmark harness for multi-process
optimization, distributed ranked scouting search, and failure/hedging drills
over ephemeral loopback mTLS and a disposable PostgreSQL 14 Unix-socket
cluster, along with the **Stage 13b full loopback measurements**. The harness
never reads Football Manager saves, never connects to an ambient database or
external service, and manages only test-owned child processes.

Sanitized raw JSONL records for the Stage 13b run are stored in
[benchmarks/loopback.log](benchmarks/loopback.log) (92 records: 1
`FSS_BENCH_META` + 91 `FSS_BENCH_RESULT`).

## Usage

Normal integration tests stay unchanged when `FSS_BENCH` is unset or `0`:

```sh
bash scripts/test_index_store.sh
```

Run the opt-in release benchmark harness after the existing disposable checks:

```sh
# Smoke check (1 cold + 1 warm repeat per workload and worker count)
FSS_BENCH=1 FSS_BENCH_REPEATS=1 bash scripts/test_index_store.sh | tee bench-smoke.log

# Full default run (1 cold + 10 warm repeats per workload and worker count)
FSS_BENCH=1 bash scripts/test_index_store.sh | tee bench-full.log
```

Validate completeness and summarize the captured output (or the checked-in
sanitized log) with Python 3 stdlib:

```sh
python3 scripts/summarize_bench.py docs/benchmarks/loopback.log
python3 scripts/summarize_bench.py --json docs/benchmarks/loopback.log
```

`scripts/summarize_bench.py` exits non-zero if any required record, field,
correctness assertion, drill, or warm parallel worker participation check
(`worker_count >= 2`) is missing or invalid. Cold trials include worker spawn
and mTLS startup, so a fast first worker can occasionally finish before a
sibling connects; `summarize_bench.py` records that as a warning rather than a
completeness failure.

## Configuration

| Variable | Default | Description |
| --- | --- | --- |
| `FSS_BENCH` | `0` | Must be unset, `0`, or `1`. Any other value fails closed. When `1`, runs `cargo test --release ... --test cluster_process bench:: -- --ignored --nocapture --test-threads=1` after all normal disposable checks. |
| `FSS_BENCH_REPEATS` | `10` | Number of warm trials per `(workload, worker_count)`. Bounded integer in `[1, 50]`. |

## Synthetic Deterministic Datasets

- **Seed**: `13001` (no random OS entropy, no real save data).
- **Optimization (`optimization`)**: Deterministic multi-slot problem with
  negatively correlated tiers and paired tied candidates (`7` slots, `26`
  candidates, `fee_cap = 11_550_000`, `weekly_cap = 287_000`, `min_club = 1`,
  `min_association = 2`), calibrated for release mode so branch-and-bound
  explores `27,523,350` nodes (`26,133,233` pruned) long enough for real
  multi-worker splitting and mid-search checkpoint recovery drills.
- **Ranked search (`ranked_search`)**: Deterministic `12,288`-player dataset
  spread across all `64` content shards with exact tie pairs and strict/inclusive
  currency conversion cutoffs (`usd_per_unit_micros = 1_250_000`, `top_k = 10`,
  `3,894` matching rows). Because `12,288 >= 4,096`, distributed mode scans
  every nonempty shard across real `foxy-worker` child processes.

Every single trial verifies exact correctness:

- Optimization asserts `status == "optimal"`, exact optimal solution (`ids`,
  `score`, `fee_cents`, `weekly_cents`, homegrown counts), exact `upper_bound`,
  and zero queued/leased tasks.
- Ranked search asserts `mode == "distributed"`, `complete == true`, zero
  missing shards, exact `scanned` (`12,288`) and `matched` (`3,894`) counts,
  exact `top_k` hit IDs and scores with tie-break order (`top_hit_id = 900001`,
  `top_hit_score = 164`), and `hedges == 0`.

## Cold vs Warm Trials and Timing Boundaries

All boundaries below match `src-tauri/tests/support/bench.rs` directly:

- **Worker count `0` (serial baseline)**:
  - `optimization`: In-process `optimizer::solve(&problem)`. Trial `0` is `cold`;
    trials `1..=repeats` are `warm` (`startup_included = false`).
  - `ranked_search`: In-process `ranked_search::full_scan(&query, &players)`.
    Trial `0` is `cold`; trials `1..=repeats` are `warm`
    (`startup_included = false`).
- **Worker counts `1`, `2`, `4` (cluster)**: Fresh `foxy-coordinator`,
  transparent counting loopback TCP proxy, and `W` real `foxy-worker` child
  processes with distinct mTLS client certificates. Coordinator/proxy startup
  and worker teardown are excluded from all trials.
  - **Optimization cluster `wall_ms`**: Starts before spawning workers (cold
    only) and calling `foxy-coordinator submit` CLI (both cold and warm), and
    ends when a `15 ms` PostgreSQL poll observes `status` in
    `('done', 'failed', 'cancelled')`. Therefore, both cold and warm `wall_ms`
    include `foxy-coordinator submit` subprocess overhead and up to `15 ms`
    completion polling latency, and exclude `foxy-coordinator status`.
  - **Ranked search cluster `wall_ms`**: Starts before spawning workers (cold
    only) and launching an in-process thread that opens a fresh PostgreSQL
    `Scheduler` connection and calls `distributed_search::execute`, and ends
    when that thread finishes and is joined. Excludes dataset publication
    (`publish` CLI).
- **Failure and hedge drills**:
  - `drill_worker_kill`: `run_submit_cli` completes **before** `drill_start` and
    `wire_before`. `drill_start` spans spawning worker A, checkpointing,
    killing worker A, spawning distinct worker B, and polling (`10 ms`) until
    terminal DB status (excludes `status` CLI and teardown). `kill_to_new_lease_ms`
    and `kill_to_resumed_progress_ms` start right before `worker_a.kill_abruptly()`
    and therefore include the kill wait, DB checkpoint read, spawning worker B,
    mTLS handshake, lease expiry (`lease_ms = 1000`), and acquire.
  - `drill_coordinator_restart`: `run_submit_cli` completes **before**
    `drill_start` and `wire_before`. `drill_start` spans spawning worker,
    checkpointing, killing coordinator 1, restarting coordinator 2 on the same
    endpoint and disposable database, and polling (`10 ms`) until terminal DB
    status (excludes `status` CLI and teardown). `kill_to_new_session_ms` and
    `kill_to_resumed_progress_ms` start right before `coord1.kill_abruptly()`
    and include the kill wait, DB read, restarting coordinator 2 (migrations +
    bind), worker reconnect backoff, and lease handoff.
  - `drill_hedged_straggler`: The controlled in-process slow worker is
    registered before `drill_start`. `drill_start` spans spawning the
    `distributed_search::execute` thread (`hedge_ms = 400`), the slow worker
    acquiring the primary task, spawning a real `foxy-worker` child process for
    the hedge attempt, and joining the completed search. `wire_before` is
    captured right before spawning the fast worker, so wire bytes measure
    `fast_worker_tls_only`. Note that `hedge_to_complete_ms` is approximated as
    `max(0, wall_ms - hedge_delay_ms)` anchored to `drill_start`, not an
    internal hedge-dispatch timestamp.

## Measurement Definitions and Exclusions

- **Percentiles**: `p50` and `p95` use linear interpolation across trials.
- **Speedup**:
  - `speedup_vs_serial = serial_p50 / p50` (same phase: cold vs cold, warm vs warm).
  - `speedup_vs_1w = one_worker_p50 / p50` (same phase, for `worker_count >= 1`).
- **Throughput**: `median(nodes_explored) / (p50_ms / 1000)` (`nodes/s` for
  optimization, `players/s` for ranked search).
- **Utilization approximation (`sampled_leased_slots_15ms`)**: During each
  cluster trial, the harness sleeps `15 ms` between polls of leased tasks for
  the trial's job(s) in PostgreSQL (capped at `worker_count`) and integrates
  `active_leased * dt` (using actual elapsed `dt` between samples) into
  `busy_worker_seconds`. Dividing by
  `available_worker_seconds = wall_s * worker_count` yields leased-slot
  occupancy, which includes cold-start idle time (in cold trials), submit/publish
  overhead, RPC/chunk-fetch/checkpoint overhead, and polling granularity. It is
  **not** OS CPU utilization. Serial runs emit `null`.
- **Wire bytes (`tls_worker_to_coord_proxy_delta`)**: A transparent loopback TCP
  proxy forwards raw encrypted TLS bytes between `foxy-worker` and
  `foxy-coordinator` without decrypting traffic or modifying certificates. Each
  trial records counter deltas (`after - before`). Cold trials include TLS
  handshakes and registration; warm trials exclude startup but may include
  background heartbeat/acquire polling traffic occurring during the trial.
- **Missing/excluded metrics** (recorded explicitly per row in
  `missing_metrics`):
  - `os_cpu_time`: Not collected from OS process accounting.
  - `coordinator_pg_bytes`: Traffic between coordinator and disposable
    PostgreSQL Unix socket is not proxied.
  - `submit_status_cli_bytes` / `publish_bytes_excluded`: One-shot CLI admin
    calls and initial dataset publication are excluded from worker TLS byte
    deltas.
  - `slow_primary_wire_bytes_in_process`: In `drill_hedged_straggler`, the
    controlled slow worker runs in-process against the scheduler, so wire bytes
    measure `fast_worker_tls_only`.
  - `worker_utilization` / `tls_wire_bytes`: Not applicable to serial
    (`worker_count = 0`) in-process runs.

## Stage 13b Loopback Measurement Report

### Environment and Provenance

| Field | Value |
| --- | --- |
| Command | `FSS_BENCH=1 FSS_BENCH_REPEATS=10 bash scripts/test_index_store.sh` |
| Raw sanitized log | [docs/benchmarks/loopback.log](benchmarks/loopback.log) (92 JSONL lines; validated with `python3 scripts/summarize_bench.py`, 0 warnings) |
| Base Git commit | `a43183ab2424acc2d0cd338096598c54c6160b56` |
| Uncommitted source tree fingerprint | `681b63c29d3f46dd018ead8cdc8af6448530ff532db88f1097fce2336eecc013` (SHA-256 over sorted `git status --porcelain -uall` entries excluding `docs/` and `README.md`, 88 files) |
| Hardware | Apple M4, 10 CPUs (10 physical / 10 logical), 16 GiB RAM (`17179869184` bytes) |
| OS | macOS 27.0.1 (`BuildVersion 26A434`, `macos/aarch64`) |
| Rust / Cargo | `rustc 1.100.1 (20ddd0171 2026-11-25)` / `cargo 1.100.1 (3acc79c0c 2026-11-05)` |
| PostgreSQL | PostgreSQL 14.23 (Homebrew), disposable Unix socket, `fsync=off` |
| Node / Python | `node v20.20.1` / `Python 3.9.12` |
| Harness parameters | `seed = 13001`, `repeats = 10` warm (`1` cold per series), `lease_ms = 1000`, `poll_interval_ms = 15` |
| Pre-bench disposable suite | `cluster_process`: 16 passed, 0 failed, 2 ignored (`57.28 s`, incl. `worker_drain_file_finishes_active_lease_and_exits_without_new_work`); `index_store`: 28 passed, 0 failed (`0.92 s`); `scheduler`: 30 passed, 0 failed (`1.83 s`) |

### Optimization and Ranked Search Results

All values come directly from `python3 scripts/summarize_bench.py --json docs/benchmarks/loopback.log`.
`nodes_explored` was exactly `27,523,350` for every optimization trial and
`12,288` for every ranked search trial. Every trial passed full correctness
verification.

| Workload | Phase | Workers | n | p50 ms | p95 ms | Min–Max ms | vs serial | vs 1w | Throughput (at p50) | Util (approx) | Wire B med (w→c / c→w) | Conns | Partic (peak) |
| --- | --- | ---: | ---: | ---: | ---: | --- | ---: | ---: | ---: | ---: | ---: | ---: | --- |
| optimization | cold | 0 | 1 | 1887.14 | 1887.14 | 1887.14–1887.14 | 1.00x | - | 14,584,648 nodes/s | - | - | - | 0–0 (0) |
| optimization | cold | 1 | 1 | 2593.89 | 2593.89 | 2593.89–2593.89 | 0.73x | 1.00x | 10,610,817 nodes/s | 0.934 | 49,887 (36,676 / 13,211) | 1 | 1–1 (1) |
| optimization | cold | 2 | 1 | 1624.98 | 1624.98 | 1624.98–1624.98 | 1.16x | 1.60x | 16,937,611 nodes/s | 0.686 | 69,781 (45,009 / 24,772) | 2 | 2–2 (2) |
| optimization | cold | 4 | 1 | 1447.05 | 1447.05 | 1447.05–1447.05 | 1.30x | 1.79x | 19,020,336 nodes/s | 0.468 | 99,626 (59,915 / 39,711) | 4 | 4–4 (4) |
| optimization | warm | 0 | 10 | 1882.04 | 1901.92 | 1874.66–1903.90 | 1.00x | - | 14,624,242 nodes/s | - | - | - | 0–0 (0) |
| optimization | warm | 1 | 10 | 2537.43 | 2818.82 | 2375.49–2985.61 | 0.74x | 1.00x | 10,846,936 nodes/s | 0.902 | 46,087 (34,319 / 11,768) | 0 | 1–1 (1) |
| optimization | warm | 2 | 10 | 1674.12 | 1891.79 | 1433.52–1915.88 | 1.12x | 1.52x | 16,440,485 nodes/s | 0.702 | 63,225 (41,348 / 21,877) | 0 | 2–2 (2) |
| optimization | warm | 4 | 10 | 1507.71 | 1665.21 | 1322.60–1671.87 | 1.25x | 1.68x | 18,255,075 nodes/s | 0.511 | 89,836 (55,264 / 34,501) | 0 | 4–4 (4) |
| ranked_search | cold | 0 | 1 | 1.78 | 1.78 | 1.78–1.78 | 1.00x | - | 6,884,354 players/s | - | - | - | 0–0 |
| ranked_search | cold | 1 | 1 | 312.35 | 312.35 | 312.35–312.35 | 0.006x | 1.00x | 39,341 players/s | 0.633 | 2,976,581 (88,464 / 2,888,117) | 1 | 1–1 |
| ranked_search | cold | 2 | 1 | 323.33 | 323.33 | 323.33–323.33 | 0.006x | 0.97x | 38,005 players/s | 0.313 | 2,979,701 (90,117 / 2,889,584) | 2 | 2–2 |
| ranked_search | cold | 4 | 1 | 395.20 | 395.20 | 395.20–395.20 | 0.005x | 0.79x | 31,093 players/s | 0.191 | 2,985,780 (93,257 / 2,892,523) | 4 | 4–4 |
| ranked_search | warm | 0 | 10 | 1.60 | 1.69 | 1.49–1.73 | 1.00x | - | 7,700,054 players/s | - | - | - | 0–0 |
| ranked_search | warm | 1 | 10 | 508.01 | 566.47 | 482.68–573.42 | 0.003x | 1.00x | 24,188 players/s | 0.298 | 2,974,150 (87,365 / 2,886,796) | 0 | 1–1 |
| ranked_search | warm | 2 | 10 | 424.32 | 483.27 | 383.38–500.16 | 0.004x | 1.20x | 28,959 players/s | 0.291 | 2,974,446 (87,569 / 2,886,882) | 0 | 2–2 |
| ranked_search | warm | 4 | 10 | 372.73 | 391.70 | 360.10–395.38 | 0.004x | 1.36x | 32,967 players/s | 0.213 | 2,975,083 (88,121 / 2,887,054) | 0 | 4–4 |

Note: Median `bytes_worker_to_coord` and `bytes_coord_to_worker` are computed
independently from `bytes_total`, so their sum may differ by a few bytes from
the reported `bytes_total` median on even `n = 10` samples.

### Recovery and Hedge Drills

| Drill | Wall ms | Wire bytes | Conns | Partic | Key raw timings & checks |
| --- | ---: | ---: | ---: | ---: | --- |
| `drill_worker_kill` | 3411.85 | 59,371 | 2 | 2 (`bench-worker-a`, `bench-worker-b`) | `serial_ms = 1887.76`, `kill_to_new_lease_ms = 1292.66`, `kill_to_resumed_progress_ms = 1292.66` (same 10 ms poll), `gen 1 -> 2`, `nodes 1120 -> 17408 -> 27523350`, `pruned = 26133233` |
| `drill_coordinator_restart` | 2371.17 | 57,957 | 2 | 1 (`bench-worker-r1`) | `serial_ms = 1887.76`, `kill_to_new_session_ms = 216.81`, `kill_to_resumed_progress_ms = 228.08`, `gen 1 -> 2`, `nodes 10368 -> 17408 -> 27523350`, `pruned = 26133233` |
| `drill_hedged_straggler` | 615.40 | 5,760 (`fast_worker_tls_only`) | 1 | 1 (`bench-fast-hedge`) | `hedge_delay_ms = 400`, `hedge_to_complete_ms = 215.40` (approx: `wall_ms - 400`), `hedges = 1`, `saw_cancel_directive = true`, `excluded_worker_verified = true`, `top_hit_id = 501`, `top_hit_score = 155` |

### Candid Interpretation and Limitations

1. **Cluster ranked search is far slower than local scan at this dataset size**:
   At `12,288` players, in-process `full_scan` finishes in `1.60 ms` p50 warm,
   while distributed search takes `508.01 ms` (1w), `424.32 ms` (2w), and
   `372.73 ms` (4w) — roughly `233x–318x` slower — and transfers `~2.97 MB` of
   encrypted TLS bytes per query across 64 shard tasks. Scaling from 1 to 4
   workers yields only `1.36x` because scheduler/DB/mTLS coordination dominates
   actual scanning. On a single workstation, local/in-process search should be
   used unless the dataset and network topology justify distribution.
2. **Single-worker optimization has ~35% coordination overhead**:
   Warm `1`-worker optimization is `2537.43 ms` p50 vs `1882.04 ms` serial
   (`0.74x`). Adding workers yields real speedups (`1.12x` vs serial / `1.52x`
   vs 1w at 2 workers; `1.25x` vs serial / `1.68x` vs 1w at 4 workers) with
   modest wire traffic (`~46–90 KB` TLS per warm solve), though diminishing
   returns appear by 4 workers (`0.511` leased-slot approx utilization) because
   split latency, incumbent propagation, and `foxy-coordinator submit` overhead
   consume a growing share of wall time.
3. **Cold vs warm anomalies (reported without cherry-picking)**:
   - Cold runs have `n = 1`, so variance is high. Cold optimization at `w=2`
     (`1624.98 ms`) and `w=4` (`1447.05 ms`) fell inside the warm min–max ranges
     (`1433.52–1915.88 ms` and `1322.60–1671.87 ms`), reflecting split-timing
     variance rather than cold startup being cheaper than warm reuse.
   - Cold ranked search at `w=1` (`312.35 ms`) and `w=2` (`323.33 ms`) finished
     faster than their warm medians (`508.01 ms` and `424.32 ms`), and warm
     utilization (`0.298` at 1w) was lower than cold (`0.633` at 1w). Warm
     workers between trials sit in idle backoff polling before acquiring new
     shard tasks, whereas freshly spawned cold workers acquire immediately on
     registration.
4. **Single-host loopback with `fsync=off`**:
   All processes ran on one Apple M4 host over loopback TCP and a local
   PostgreSQL 14 Unix socket with `fsync=off`. These measurements do **not**
   characterize real multi-host network latency, packet loss, TLS certificate
   rotation, durable disk `fsync` commit latency, memory pressure, power loss,
   or full desktop UI/save-loading end-to-end times.
5. **Utilization and hedge timing are approximations**:
   `utilization` samples PostgreSQL leased-slot counts every `15 ms` and is
   not OS CPU time. `drill_hedged_straggler`'s `hedge_to_complete_ms` is
   `max(0, wall_ms - hedge_delay_ms)` rather than an internal hedge-dispatch
   delta, and its byte counter omits the controlled in-process slow worker.
