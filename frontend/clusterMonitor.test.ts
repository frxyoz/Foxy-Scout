import { describe, expect, it } from "vitest";
import {
  MAX_METRICS_HISTORY,
  MAX_METRICS_JOBS,
  POLL_INTERVAL_MS,
  buildHistoryChartModel,
  formatDurationMs,
  formatHeartbeatAge,
  formatOptionalScore,
  formatTimestampMs,
  formatWorkerUtilization,
  sanitizeClusterError,
  type IncumbentPoint,
} from "./clusterMonitor.ts";

describe("clusterMonitor constants and formatting", () => {
  it("matches backend metrics bounds and polling interval", () => {
    expect(MAX_METRICS_JOBS).toBe(50);
    expect(MAX_METRICS_HISTORY).toBe(32);
    expect(POLL_INTERVAL_MS).toBe(3000);
  });

  it("formats durations and heartbeat ages cleanly without NaN", () => {
    expect(formatDurationMs(0)).toBe("0 ms");
    expect(formatDurationMs(450)).toBe("450 ms");
    expect(formatDurationMs(1_500)).toBe("1.5 s");
    expect(formatDurationMs(62_400)).toBe("1m 2s");
    expect(formatDurationMs(3_720_000)).toBe("1h 2m");
    expect(formatDurationMs(-5)).toBe("0 ms");
    expect(formatHeartbeatAge(2_340)).toBe("2.3 s ago");
    expect(formatHeartbeatAge(0)).toBe("0 ms ago");
  });

  it("keeps unknown scores distinct from zero and preserves negative values", () => {
    expect(formatOptionalScore(null)).toBe("Unknown");
    expect(formatOptionalScore(undefined)).toBe("Unknown");
    expect(formatOptionalScore(0)).toBe("0");
    expect(formatOptionalScore(-42)).toBe("-42");
    expect(formatOptionalScore(1250)).toBe("1,250");
  });

  it("computes worker utilization safely including zero capacity", () => {
    expect(formatWorkerUtilization(0, 0)).toEqual({
      percent: null,
      label: "0 / 0 (—)",
    });
    expect(formatWorkerUtilization(2, 4)).toEqual({
      percent: 50,
      label: "2 / 4 (50%)",
    });
    expect(formatWorkerUtilization(5, 4)).toEqual({
      percent: 100,
      label: "5 / 4 (100%)",
    });
  });

  it("formats timestamps deterministically and rejects invalid values", () => {
    expect(formatTimestampMs(Number.NaN)).toBe("Unknown");
    const ts = Date.UTC(2026, 5, 1, 12, 30, 45);
    expect(formatTimestampMs(ts)).toContain(":");
  });
});

describe("sanitizeClusterError", () => {
  it("redacts connection strings, passwords, tokens, and env URLs", () => {
    const cases = [
      "connection failed: postgres://scout:s3cr3t@127.0.0.1:5432/foxy",
      "postgresql://admin:hunter2@db.local/app refused",
      "FATAL: password authentication failed for user \"scout\"",
      "error: FSS_DATABASE_URL=postgres://u:p@localhost/db invalid",
      "Authorization: Bearer eyJhbGciOiJIUzI1NiJ9.secret",
      "invalid token=supersecretvalue123",
      "host=127.0.0.1 user=foxy password=pw dbname=scout",
      "failed with api_key: abcd1234",
    ];
    for (const raw of cases) {
      const safe = sanitizeClusterError(new Error(raw));
      expect(safe).not.toMatch(/s3cr3t|hunter2|supersecretvalue123|eyJhb|abcd1234|pw\b|postgres:\/\//i);
      expect(safe).toMatch(/redacted|connection or authentication error/i);
    }
  });

  it("keeps safe non-credential messages and truncates very long text", () => {
    expect(sanitizeClusterError("Unable to reach the coordinator.")).toBe(
      "Unable to reach the coordinator.",
    );
    expect(sanitizeClusterError("")).toBe(
      "Unable to read cluster metrics. Check that PostgreSQL and the coordinator are reachable.",
    );
    const longMsg = "timeout ".repeat(50);
    expect(sanitizeClusterError(longMsg).length).toBeLessThanOrEqual(203);
  });
});

describe("buildHistoryChartModel", () => {
  it("returns empty state when no history points exist", () => {
    expect(buildHistoryChartModel([], null)).toBeNull();
  });

  it("handles tied negative scores without division by zero", () => {
    const history: IncumbentPoint[] = [
      { seq: 1, at_ms: 1000, score: -15 },
      { seq: 2, at_ms: 2000, score: -15 },
      { seq: 3, at_ms: 3000, score: -15 },
    ];
    const model = buildHistoryChartModel(history, null);
    expect(model).not.toBeNull();
    if (!model) return;
    expect(model.points).toHaveLength(3);
    expect(model.minValue).toBe(-15);
    expect(model.maxValue).toBe(-15);
    for (const p of model.points) {
      expect(Number.isFinite(p.x)).toBe(true);
      expect(Number.isFinite(p.y)).toBe(true);
    }
    expect(model.points[0].y).toBe(model.points[1].y);
    expect(model.points[1].y).toBe(model.points[2].y);
    expect(model.upperBoundY).toBeNull();
    expect(model.zeroLineY).toBeNull();
  });

  it("handles single point and includes zero line and upper bound in range", () => {
    const history: IncumbentPoint[] = [{ seq: 7, at_ms: 5000, score: -10 }];
    const model = buildHistoryChartModel(history, 40);
    expect(model).not.toBeNull();
    if (!model) return;
    expect(model.points).toHaveLength(1);
    expect(model.minValue).toBe(-10);
    expect(model.maxValue).toBe(40);
    expect(model.upperBoundY).not.toBeNull();
    expect(model.zeroLineY).not.toBeNull();
    // Upper bound should be drawn above (smaller y than) the negative score.
    expect(model.upperBoundY!).toBeLessThan(model.points[0].y);
    // Zero line lies strictly between upper bound and -10.
    expect(model.zeroLineY!).toBeGreaterThan(model.upperBoundY!);
    expect(model.zeroLineY!).toBeLessThan(model.points[0].y);
  });

  it("orders plotted points chronologically by seq and keeps score values exact", () => {
    const history: IncumbentPoint[] = [
      { seq: 4, at_ms: 4000, score: 25 },
      { seq: 1, at_ms: 1000, score: -5 },
      { seq: 2, at_ms: 2000, score: 0 },
      { seq: 3, at_ms: 3000, score: 0 },
    ];
    const model = buildHistoryChartModel(history, 30);
    expect(model).not.toBeNull();
    if (!model) return;
    expect(model.points.map((p) => p.point.seq)).toEqual([1, 2, 3, 4]);
    expect(model.points.map((p) => p.point.score)).toEqual([-5, 0, 0, 25]);
    expect(model.points[0].x).toBeLessThan(model.points[3].x);
    expect(model.points[1].y).toBe(model.points[2].y);
    expect(model.points[0].y).toBeGreaterThan(model.points[3].y);
    expect(model.ariaLabel).toContain("4");
    expect(model.ariaLabel).toContain("-5");
    expect(model.ariaLabel).toContain("25");
  });
});
