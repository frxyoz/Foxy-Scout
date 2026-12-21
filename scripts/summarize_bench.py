#!/usr/bin/env python3
"""Validate and summarize Foxy Scout FSS_BENCH_RESULT JSONL output.

Reads from a file path argument or stdin. Uses Python standard library only.
Exits non-zero if any required trial, drill, correctness check, or parallel
worker participation check is missing or invalid.
"""

from __future__ import annotations

import argparse
import json
import math
import statistics
import sys
from collections import defaultdict
from typing import Any, Dict, List, Optional, Tuple

META_PREFIX = "FSS_BENCH_META "
RESULT_PREFIX = "FSS_BENCH_RESULT "
SCHEMA_VERSION = 1
EXPECTED_WORKLOADS = ("optimization", "ranked_search")
EXPECTED_WORKER_COUNTS = (0, 1, 2, 4)
EXPECTED_DRILLS = (
    "drill_worker_kill",
    "drill_coordinator_restart",
    "drill_hedged_straggler",
)
REQUIRED_RESULT_FIELDS = (
    "schema_version",
    "kind",
    "workload",
    "seed",
    "dataset",
    "worker_count",
    "trial",
    "phase",
    "startup_included",
    "wall_ms",
    "nodes_explored",
    "utilization_method",
    "bytes_boundary",
    "participating_workers",
    "participating_worker_count",
    "correctness_verified",
    "missing_metrics",
    "details",
)


def percentile(values: List[float], pct: float) -> float:
    """Linear-interpolation percentile matching NumPy's default method."""
    if not values:
        raise ValueError("cannot compute percentile of empty list")
    ordered = sorted(values)
    if len(ordered) == 1:
        return ordered[0]
    rank = (len(ordered) - 1) * (pct / 100.0)
    lo = math.floor(rank)
    hi = math.ceil(rank)
    if lo == hi:
        return ordered[lo]
    weight = rank - lo
    return ordered[lo] * (1.0 - weight) + ordered[hi] * weight


def is_number(value: Any) -> bool:
    return isinstance(value, (int, float)) and not isinstance(value, bool) and math.isfinite(value)


def parse_stream(lines: List[str]) -> Tuple[Optional[Dict[str, Any]], List[Dict[str, Any]], List[str]]:
    meta: Optional[Dict[str, Any]] = None
    results: List[Dict[str, Any]] = []
    errors: List[str] = []

    for lineno, raw in enumerate(lines, start=1):
        line = raw.strip()
        if line.startswith(META_PREFIX):
            if meta is not None:
                errors.append(f"line {lineno}: duplicate {META_PREFIX.strip()} record")
                continue
            try:
                parsed = json.loads(line[len(META_PREFIX) :])
            except json.JSONDecodeError as exc:
                errors.append(f"line {lineno}: invalid meta JSON: {exc}")
                continue
            if not isinstance(parsed, dict):
                errors.append(f"line {lineno}: meta record must be a JSON object")
                continue
            meta = parsed
        elif line.startswith(RESULT_PREFIX):
            try:
                parsed = json.loads(line[len(RESULT_PREFIX) :])
            except json.JSONDecodeError as exc:
                errors.append(f"line {lineno}: invalid result JSON: {exc}")
                continue
            if not isinstance(parsed, dict):
                errors.append(f"line {lineno}: result record must be a JSON object")
                continue
            results.append(parsed)

    return meta, results, errors


def validate_record(rec: Dict[str, Any], idx: int, errors: List[str]) -> bool:
    before = len(errors)
    for field in REQUIRED_RESULT_FIELDS:
        if field not in rec:
            errors.append(f"record {idx}: missing required field '{field}'")
    if len(errors) > before:
        return False

    if rec["schema_version"] != SCHEMA_VERSION:
        errors.append(
            f"record {idx}: unsupported schema_version {rec['schema_version']!r} (expected {SCHEMA_VERSION})"
        )
    if rec["kind"] not in ("trial", "drill"):
        errors.append(f"record {idx}: invalid kind {rec['kind']!r}")
    if rec["phase"] not in ("cold", "warm", "drill"):
        errors.append(f"record {idx}: invalid phase {rec['phase']!r}")
    if not isinstance(rec["worker_count"], int) or isinstance(rec["worker_count"], bool) or rec["worker_count"] < 0:
        errors.append(f"record {idx}: invalid worker_count {rec['worker_count']!r}")
    if not isinstance(rec["trial"], int) or isinstance(rec["trial"], bool) or rec["trial"] < 0:
        errors.append(f"record {idx}: invalid trial {rec['trial']!r}")
    if not is_number(rec["wall_ms"]) or rec["wall_ms"] < 0:
        errors.append(f"record {idx}: invalid wall_ms {rec['wall_ms']!r}")
    if not isinstance(rec["nodes_explored"], int) or isinstance(rec["nodes_explored"], bool) or rec["nodes_explored"] < 0:
        errors.append(f"record {idx}: invalid nodes_explored {rec['nodes_explored']!r}")
    if rec["correctness_verified"] is not True:
        errors.append(f"record {idx}: correctness_verified is not true for {rec['workload']}")
    if not isinstance(rec["participating_workers"], list):
        errors.append(f"record {idx}: participating_workers must be a list")
    elif rec["participating_worker_count"] != len(rec["participating_workers"]):
        errors.append(
            f"record {idx}: participating_worker_count ({rec['participating_worker_count']}) != len(participating_workers) ({len(rec['participating_workers'])})"
        )
    if not isinstance(rec["missing_metrics"], list):
        errors.append(f"record {idx}: missing_metrics must be a list")
    if not isinstance(rec["details"], dict):
        errors.append(f"record {idx}: details must be a dict")
    if not isinstance(rec["dataset"], dict):
        errors.append(f"record {idx}: dataset must be a dict")

    if rec["kind"] == "trial" and rec["worker_count"] >= 1:
        for opt_field in (
            "busy_worker_seconds",
            "available_worker_seconds",
            "utilization",
            "bytes_worker_to_coord",
            "bytes_coord_to_worker",
            "bytes_total",
            "tcp_connections_delta",
        ):
            if rec.get(opt_field) is None or not is_number(rec[opt_field]) or rec[opt_field] < 0:
                errors.append(
                    f"record {idx}: cluster trial {rec['workload']} w={rec['worker_count']} missing/invalid '{opt_field}'"
                )

    return len(errors) == before


def validate_and_summarize(
    meta: Optional[Dict[str, Any]],
    results: List[Dict[str, Any]],
    expected_repeats: Optional[int],
    allow_single_worker_parallel: bool,
) -> Tuple[Dict[str, Any], List[str]]:
    errors: List[str] = []
    if not results:
        errors.append(f"no {RESULT_PREFIX.strip()} records found")
        return {}, errors

    repeats = expected_repeats
    if meta is not None:
        if meta.get("schema_version") != SCHEMA_VERSION:
            errors.append(f"meta: unsupported schema_version {meta.get('schema_version')!r}")
        meta_repeats = meta.get("repeats")
        if not isinstance(meta_repeats, int) or isinstance(meta_repeats, bool) or meta_repeats < 1:
            errors.append(f"meta: invalid repeats {meta_repeats!r}")
        elif repeats is None:
            repeats = meta_repeats
        elif repeats != meta_repeats:
            errors.append(f"meta repeats ({meta_repeats}) does not match --repeats ({repeats})")

    if repeats is None:
        errors.append("missing FSS_BENCH_META record and --repeats was not supplied")
        return {}, errors

    valid_records: List[Dict[str, Any]] = []
    for idx, rec in enumerate(results, start=1):
        if validate_record(rec, idx, errors):
            valid_records.append(rec)

    seen_keys = set()
    grouped: Dict[Tuple[str, int, str], List[Dict[str, Any]]] = defaultdict(list)
    drills: Dict[str, Dict[str, Any]] = {}
    warnings: List[str] = []

    for rec in valid_records:
        key = (rec["workload"], rec["worker_count"], rec["phase"], rec["trial"])
        if key in seen_keys:
            errors.append(f"duplicate result key {key}")
            continue
        seen_keys.add(key)

        if rec["kind"] == "trial":
            grouped[(rec["workload"], rec["worker_count"], rec["phase"])].append(rec)
            if rec["worker_count"] == 1 and rec["participating_worker_count"] != 1:
                errors.append(
                    f"{rec['workload']} w=1 trial={rec['trial']} ({rec['phase']}): expected 1 participating worker, got {rec['participating_worker_count']}"
                )
            if rec["worker_count"] >= 2 and rec["participating_worker_count"] < 2:
                msg = (
                    f"{rec['workload']} w={rec['worker_count']} trial={rec['trial']} ({rec['phase']}): "
                    f"expected >=2 participating workers, got {rec['participating_worker_count']} "
                    f"({rec['participating_workers']})"
                )
                if rec["phase"] == "warm" and not allow_single_worker_parallel:
                    errors.append(msg)
                else:
                    warnings.append(msg)
        else:
            if rec["workload"] in drills:
                errors.append(f"duplicate drill {rec['workload']}")
            drills[rec["workload"]] = rec

    # Completeness checks for workloads and drills.
    for workload in EXPECTED_WORKLOADS:
        for wc in EXPECTED_WORKER_COUNTS:
            cold_rows = grouped.get((workload, wc, "cold"), [])
            warm_rows = grouped.get((workload, wc, "warm"), [])
            cold_trials = sorted(r["trial"] for r in cold_rows)
            warm_trials = sorted(r["trial"] for r in warm_rows)
            if cold_trials != [0]:
                errors.append(
                    f"incomplete cold trials for {workload} w={wc}: got {cold_trials}, expected [0]"
                )
            expected_warm = list(range(1, repeats + 1))
            if warm_trials != expected_warm:
                errors.append(
                    f"incomplete warm trials for {workload} w={wc}: got {warm_trials}, expected {expected_warm}"
                )

    for drill in EXPECTED_DRILLS:
        if drill not in drills:
            errors.append(f"missing required drill '{drill}'")

    # Compute summary tables.
    summary_rows: List[Dict[str, Any]] = []
    p50_lookup: Dict[Tuple[str, int, str], float] = {}

    for workload in EXPECTED_WORKLOADS:
        for phase in ("cold", "warm"):
            for wc in EXPECTED_WORKER_COUNTS:
                rows = grouped.get((workload, wc, phase), [])
                if not rows:
                    continue
                walls = [float(r["wall_ms"]) for r in rows]
                p50 = percentile(walls, 50)
                p95 = percentile(walls, 95)
                p50_lookup[(workload, wc, phase)] = p50

    for workload in EXPECTED_WORKLOADS:
        throughput_unit = "nodes/s" if workload == "optimization" else "players/s"
        for phase in ("cold", "warm"):
            serial_p50 = p50_lookup.get((workload, 0, phase))
            one_w_p50 = p50_lookup.get((workload, 1, phase))
            for wc in EXPECTED_WORKER_COUNTS:
                rows = grouped.get((workload, wc, phase), [])
                if not rows:
                    continue
                walls = [float(r["wall_ms"]) for r in rows]
                nodes = [float(r["nodes_explored"]) for r in rows]
                p50 = percentile(walls, 50)
                p95 = percentile(walls, 95)
                med_nodes = statistics.median(nodes)
                throughput = (med_nodes / (p50 / 1000.0)) if p50 > 0 else None

                utils = [float(r["utilization"]) for r in rows if r.get("utilization") is not None]
                med_util = statistics.median(utils) if utils else None
                bytes_vals = [float(r["bytes_total"]) for r in rows if r.get("bytes_total") is not None]
                med_bytes = statistics.median(bytes_vals) if bytes_vals else None
                w2c_vals = [float(r["bytes_worker_to_coord"]) for r in rows if r.get("bytes_worker_to_coord") is not None]
                med_w2c = statistics.median(w2c_vals) if w2c_vals else None
                c2w_vals = [float(r["bytes_coord_to_worker"]) for r in rows if r.get("bytes_coord_to_worker") is not None]
                med_c2w = statistics.median(c2w_vals) if c2w_vals else None
                conns = [float(r["tcp_connections_delta"]) for r in rows if r.get("tcp_connections_delta") is not None]
                med_conns = statistics.median(conns) if conns else None

                parts = [int(r["participating_worker_count"]) for r in rows]
                peak_vals = [
                    int(r["details"]["simultaneous_peak_workers"])
                    for r in rows
                    if "simultaneous_peak_workers" in r["details"]
                ]

                summary_rows.append(
                    {
                        "workload": workload,
                        "phase": phase,
                        "worker_count": wc,
                        "count": len(rows),
                        "wall_ms_p50": round(p50, 3),
                        "wall_ms_p95": round(p95, 3),
                        "wall_ms_min": round(min(walls), 3),
                        "wall_ms_max": round(max(walls), 3),
                        "nodes_median": med_nodes,
                        "throughput_unit": throughput_unit,
                        "throughput_at_p50": round(throughput, 1) if throughput is not None else None,
                        "speedup_vs_serial": round(serial_p50 / p50, 3) if serial_p50 and p50 > 0 else None,
                        "speedup_vs_1w": round(one_w_p50 / p50, 3) if one_w_p50 and p50 > 0 and wc >= 1 else None,
                        "utilization_median": round(med_util, 4) if med_util is not None else None,
                        "utilization_method": rows[0]["utilization_method"],
                        "bytes_total_median": round(med_bytes, 1) if med_bytes is not None else None,
                        "bytes_worker_to_coord_median": round(med_w2c, 1) if med_w2c is not None else None,
                        "bytes_coord_to_worker_median": round(med_c2w, 1) if med_c2w is not None else None,
                        "tcp_connections_median": round(med_conns, 1) if med_conns is not None else None,
                        "bytes_boundary": rows[0]["bytes_boundary"],
                        "participation_min": min(parts),
                        "participation_max": max(parts),
                        "peak_simultaneous_max": max(peak_vals) if peak_vals else None,
                        "missing_metrics": rows[0]["missing_metrics"],
                    }
                )

    drill_rows: List[Dict[str, Any]] = []
    for drill_name in EXPECTED_DRILLS:
        rec = drills.get(drill_name)
        if not rec:
            continue
        drill_rows.append(
            {
                "workload": drill_name,
                "wall_ms": round(float(rec["wall_ms"]), 3),
                "bytes_total": rec.get("bytes_total"),
                "bytes_boundary": rec["bytes_boundary"],
                "participating_worker_count": rec["participating_worker_count"],
                "details": rec["details"],
                "missing_metrics": rec["missing_metrics"],
            }
        )

    summary = {
        "schema_version": SCHEMA_VERSION,
        "meta": meta,
        "repeats": repeats,
        "rows": summary_rows,
        "drills": drill_rows,
        "warnings": warnings,
    }
    return summary, errors


def fmt_opt(val: Optional[float], fmt: str) -> str:
    return "-" if val is None else format(val, fmt)


def fmt_speedup(val: Optional[float]) -> str:
    return "-" if val is None else f"{val:.2f}x"


def render_markdown(summary: Dict[str, Any]) -> str:
    out: List[str] = []
    meta = summary.get("meta") or {}
    out.append("# Benchmark Summary")
    out.append("")
    if meta:
        out.append(
            f"- Seed: `{meta.get('seed')}`, repeats (warm): `{summary['repeats']}`, "
            f"CPUs: `{meta.get('cpu_count')}`, OS/arch: `{meta.get('os')}/{meta.get('arch')}`, "
            f"lease_ms: `{meta.get('lease_ms')}`, poll_ms: `{meta.get('poll_interval_ms')}`"
        )
        out.append(f"- Optimization fixture: `{json.dumps(meta.get('opt_fixture', {}), sort_keys=True)}`")
        out.append(f"- Ranked search fixture: `{json.dumps(meta.get('search_fixture', {}), sort_keys=True)}`")
    else:
        out.append(f"- Repeats (warm): `{summary['repeats']}` (no `FSS_BENCH_META` header present)")
    out.append("")
    out.append(
        "| Workload | Phase | Workers | n | p50 ms | p95 ms | Speedup vs serial | Speedup vs 1w | Throughput | Util (leased-slot approx) | Wire bytes (med) | Conns | Partic (min-max) |"
    )
    out.append(
        "| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | --- |"
    )
    for r in summary["rows"]:
        thr = (
            "-"
            if r["throughput_at_p50"] is None
            else f"{r['throughput_at_p50']:.0f} {r['throughput_unit']}"
        )
        part = f"{r['participation_min']}-{r['participation_max']}"
        if r["peak_simultaneous_max"] is not None and r["worker_count"] >= 1:
            part += f" (peak {r['peak_simultaneous_max']})"
        out.append(
            f"| {r['workload']} | {r['phase']} | {r['worker_count']} | {r['count']} "
            f"| {r['wall_ms_p50']:.2f} | {r['wall_ms_p95']:.2f} "
            f"| {fmt_speedup(r['speedup_vs_serial'])} | {fmt_speedup(r['speedup_vs_1w'])} "
            f"| {thr} | {fmt_opt(r['utilization_median'], '.3f')} "
            f"| {fmt_opt(r['bytes_total_median'], '.0f')} | {fmt_opt(r['tcp_connections_median'], '.0f')} "
            f"| {part} |"
        )

    out.append("")
    out.append("## Recovery and Hedge Drills")
    out.append("")
    out.append("| Drill | Wall ms | Wire bytes | Key raw timings |")
    out.append("| --- | ---: | ---: | --- |")
    for d in summary["drills"]:
        det = d["details"]
        if d["workload"] in ("drill_worker_kill", "drill_coordinator_restart"):
            handoff_name = det.get("handoff_metric", "handoff_ms")
            key_str = (
                f"serial_ms={det.get('serial_ms', 0):.1f}, "
                f"{handoff_name}={det.get('kill_to_handoff_ms', 0):.1f}, "
                f"kill_to_resumed_progress_ms={det.get('kill_to_resumed_progress_ms', 0):.1f}, "
                f"gen={det.get('saved_gen')}->{det.get('resumed_gen')}, "
                f"nodes={det.get('saved_nodes')}->{det.get('first_resumed_nodes')}->{det.get('final_nodes')}"
            )
        else:
            key_str = (
                f"hedge_delay_ms={det.get('hedge_delay_ms')}, "
                f"hedge_to_complete_ms={det.get('hedge_to_complete_ms', 0):.1f}, "
                f"hedges={det.get('hedges')}, "
                f"cancel_directive={det.get('saw_cancel_directive')}, "
                f"excluded_verified={det.get('excluded_worker_verified')}"
            )
        out.append(
            f"| {d['workload']} | {d['wall_ms']:.2f} | {fmt_opt(d.get('bytes_total'), '.0f')} | {key_str} |"
        )

    out.append("")
    out.append("## Notes and Boundaries")
    out.append("")
    out.append("- Percentiles use linear interpolation (`p50` / `p95`).")
    out.append("- Utilization is an approximation computed from discrete 15 ms PostgreSQL leased-slot samples (`busy_worker_seconds / available_worker_seconds`); it is not OS CPU time.")
    out.append("- Wire bytes are raw encrypted TLS TCP byte deltas observed by the loopback counting proxy between `foxy-worker` and `foxy-coordinator`; coordinator-to-PostgreSQL bytes and CLI bytes are excluded.")
    for warning in summary.get("warnings", []):
        out.append(f"- Warning: {warning}")
    return "\n".join(out)


def main() -> int:
    parser = argparse.ArgumentParser(description="Validate and summarize FSS_BENCH_RESULT JSONL output.")
    parser.add_argument("input", nargs="?", help="Path to captured benchmark output (default: stdin)")
    parser.add_argument("--repeats", type=int, default=None, help="Expected number of warm repeats per series")
    parser.add_argument("--json", action="store_true", help="Emit JSON summary instead of Markdown")
    parser.add_argument(
        "--allow-single-worker-parallel",
        action="store_true",
        help="Do not fail completeness validation when a w>=2 run used fewer than 2 workers",
    )
    args = parser.parse_args()

    if args.input:
        with open(args.input, "r", encoding="utf-8", errors="replace") as fh:
            lines = fh.readlines()
    else:
        lines = sys.stdin.readlines()

    meta, results, parse_errors = parse_stream(lines)
    if parse_errors:
        for err in parse_errors:
            print(f"ERROR: {err}", file=sys.stderr)
        return 1

    summary, val_errors = validate_and_summarize(
        meta,
        results,
        expected_repeats=args.repeats,
        allow_single_worker_parallel=args.allow_single_worker_parallel,
    )
    if val_errors:
        for err in val_errors:
            print(f"ERROR: {err}", file=sys.stderr)
        return 1

    if args.json:
        print(json.dumps(summary, indent=2, sort_keys=True))
    else:
        print(render_markdown(summary))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
