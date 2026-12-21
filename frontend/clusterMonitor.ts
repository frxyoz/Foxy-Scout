import { invoke } from "@tauri-apps/api/core";

export const MAX_METRICS_JOBS = 50;
export const MAX_METRICS_HISTORY = 32;
export const POLL_INTERVAL_MS = 3000;

export type ClusterMetrics = {
  at_ms: number;
  workers: WorkerMetrics[];
  jobs: JobMetrics[];
  queued: number;
  leased: number;
  capacity: number;
  available: number;
  desired_extra_workers: number;
};

export type WorkerMetrics = {
  worker_id: string;
  heartbeat_age_ms: number;
  live: boolean;
  capacity: number;
  leased: number;
  capabilities: string[];
};

export type IncumbentPoint = {
  seq: number;
  at_ms: number;
  score: number;
};

export type JobMetrics = {
  job_id: string;
  operation: string;
  status: string;
  queued: number;
  leased: number;
  done: number;
  retries: number;
  expiries: number;
  checkpoints: number;
  nodes: number;
  pruned: number;
  incumbent_score: number | null;
  upper_bound: number | null;
  elapsed_ms: number;
  history: IncumbentPoint[];
};

export type ChartPoint = {
  point: IncumbentPoint;
  x: number;
  y: number;
};

export type HistoryChartModel = {
  width: number;
  height: number;
  padLeft: number;
  padRight: number;
  padTop: number;
  padBottom: number;
  plotWidth: number;
  plotHeight: number;
  points: ChartPoint[];
  polyline: string;
  minValue: number;
  maxValue: number;
  upperBoundY: number | null;
  zeroLineY: number | null;
  firstAtMs: number;
  lastAtMs: number;
  ariaLabel: string;
};

export function clusterConfigured(): Promise<boolean> {
  return invoke<boolean>("cluster_configured");
}

export function clusterMetrics(): Promise<ClusterMetrics> {
  return invoke<ClusterMetrics>("cluster_metrics");
}

const DEFAULT_ERROR_MESSAGE =
  "Unable to read cluster metrics. Check that PostgreSQL and the coordinator are reachable.";
const REDACTED_ERROR_MESSAGE =
  "Cluster metrics request failed due to a connection or authentication error. Details were redacted.";

const SENSITIVE_PATTERN =
  /([a-z][a-z0-9+.-]*:\/\/|\b(?:password|passwd|pwd|secret|token|api[_-]?key|sslpassword|sslkey|passphrase|credential|credentials|authorization|bearer|pgpass)\b|fss_database_url\s*=|\b(?:user|username|host|hostaddr|dbname)\s*=)/i;

export function sanitizeClusterError(error: unknown): string {
  const raw =
    error instanceof Error
      ? error.message
      : typeof error === "string"
        ? error
        : String(error ?? "");
  const collapsed = raw.replace(/\s+/g, " ").trim();
  if (!collapsed) return DEFAULT_ERROR_MESSAGE;
  if (SENSITIVE_PATTERN.test(collapsed)) return REDACTED_ERROR_MESSAGE;
  if (collapsed.length > 200) {
    return `${collapsed.slice(0, 200).trimEnd()}...`;
  }
  return collapsed;
}

export function formatDurationMs(rawMs: number): string {
  if (!Number.isFinite(rawMs) || rawMs <= 0) return "0 ms";
  const ms = Math.round(rawMs);
  if (ms < 1000) return `${ms} ms`;
  if (ms < 60_000) {
    const secs = ms / 1000;
    return `${secs.toFixed(1).replace(/\.0$/, "")} s`;
  }
  const totalSeconds = Math.floor(ms / 1000);
  const hours = Math.floor(totalSeconds / 3600);
  const minutes = Math.floor((totalSeconds % 3600) / 60);
  const seconds = totalSeconds % 60;
  if (hours > 0) return `${hours}h ${minutes}m`;
  return `${minutes}m ${seconds}s`;
}

export function formatHeartbeatAge(ageMs: number): string {
  return `${formatDurationMs(ageMs)} ago`;
}

export function formatOptionalScore(value: number | null | undefined): string {
  if (value === null || value === undefined || !Number.isFinite(value)) {
    return "Unknown";
  }
  return value.toLocaleString("en-US");
}

export function formatCount(value: number): string {
  if (!Number.isFinite(value)) return "Unknown";
  return Math.max(0, Math.round(value)).toLocaleString("en-US");
}

export function formatTimestampMs(ms: number): string {
  if (!Number.isFinite(ms)) return "Unknown";
  return new Date(ms).toLocaleTimeString(undefined, {
    hour: "2-digit",
    minute: "2-digit",
    second: "2-digit",
    hour12: false,
  });
}

export function formatWorkerUtilization(
  leased: number,
  capacity: number,
): { percent: number | null; label: string } {
  const safeLeased = Number.isFinite(leased) ? Math.max(0, leased) : 0;
  const safeCap = Number.isFinite(capacity) ? Math.max(0, capacity) : 0;
  if (safeCap === 0) {
    return {
      percent: null,
      label: `${safeLeased.toLocaleString("en-US")} / 0 (—)`,
    };
  }
  const pct = Math.min(100, Math.round((safeLeased / safeCap) * 100));
  return {
    percent: pct,
    label: `${safeLeased.toLocaleString("en-US")} / ${safeCap.toLocaleString("en-US")} (${pct}%)`,
  };
}

export function formatOperationLabel(operation: string): string {
  if (operation === "optimization") return "Optimization";
  if (operation === "search") return "Search";
  return operation ? operation.charAt(0).toUpperCase() + operation.slice(1) : "Unknown";
}

export function formatJobStatusLabel(status: string): string {
  if (!status) return "Unknown";
  return status.charAt(0).toUpperCase() + status.slice(1);
}

export function formatCapabilities(capabilities: string[]): string {
  if (!capabilities.length) return "None";
  return capabilities.map(formatOperationLabel).join(", ");
}

export function buildHistoryChartModel(
  history: IncumbentPoint[],
  upperBound: number | null,
): HistoryChartModel | null {
  if (!history.length) return null;

  const sorted = [...history].sort((a, b) => a.seq - b.seq);
  const width = 640;
  const height = 220;
  const padLeft = 64;
  const padRight = 20;
  const padTop = 20;
  const padBottom = 34;
  const plotWidth = width - padLeft - padRight;
  const plotHeight = height - padTop - padBottom;

  const scores = sorted.map((p) => p.score);
  const hasUpperBound = upperBound !== null && Number.isFinite(upperBound);
  const allValues = hasUpperBound ? [...scores, upperBound] : scores;
  const minValue = Math.min(...allValues);
  const maxValue = Math.max(...allValues);
  const span = maxValue - minValue;

  const yFor = (val: number): number => {
    if (span === 0) return padTop + plotHeight / 2;
    return padTop + ((maxValue - val) / span) * plotHeight;
  };

  const xFor = (index: number): number => {
    if (sorted.length === 1) return padLeft + plotWidth / 2;
    return padLeft + (index / (sorted.length - 1)) * plotWidth;
  };

  const points: ChartPoint[] = sorted.map((point, index) => ({
    point,
    x: xFor(index),
    y: yFor(point.score),
  }));

  const polyline = points.map((p) => `${p.x.toFixed(1)},${p.y.toFixed(1)}`).join(" ");
  const upperBoundY = hasUpperBound ? yFor(upperBound) : null;
  const zeroLineY = minValue <= 0 && maxValue >= 0 && span > 0 ? yFor(0) : null;

  const first = sorted[0];
  const last = sorted[sorted.length - 1];
  const boundSummary = hasUpperBound ? `, upper bound ${upperBound}` : ", upper bound unknown";
  const ariaLabel = `Incumbent score history with ${sorted.length} point${sorted.length === 1 ? "" : "s"}, min ${minValue}, max ${maxValue}, latest score ${last.score} from sequence ${first.seq} to ${last.seq}${boundSummary}.`;

  return {
    width,
    height,
    padLeft,
    padRight,
    padTop,
    padBottom,
    plotWidth,
    plotHeight,
    points,
    polyline,
    minValue,
    maxValue,
    upperBoundY,
    zeroLineY,
    firstAtMs: first.at_ms,
    lastAtMs: last.at_ms,
    ariaLabel,
  };
}
