import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import {
  MAX_METRICS_HISTORY,
  MAX_METRICS_JOBS,
  POLL_INTERVAL_MS,
  buildHistoryChartModel,
  clusterConfigured,
  clusterMetrics,
  formatCapabilities,
  formatCount,
  formatDurationMs,
  formatHeartbeatAge,
  formatJobStatusLabel,
  formatOperationLabel,
  formatOptionalScore,
  formatTimestampMs,
  formatWorkerUtilization,
  sanitizeClusterError,
  type ClusterMetrics,
  type JobMetrics,
} from "./clusterMonitor";
import "./clusterMonitor.css";

function statusBadgeClass(status: string): string {
  switch (status) {
    case "optimal":
    case "done":
      return "cm-badge cm-badge-live";
    case "running":
    case "queued":
      return "cm-badge cm-badge-accent";
    case "infeasible":
    case "cancelled":
      return "cm-badge cm-badge-warn";
    case "failed":
      return "cm-badge cm-badge-error";
    default:
      return "cm-badge";
  }
}

function IncumbentHistoryPanel({
  job,
  missingSelection,
}: {
  job: JobMetrics | null;
  missingSelection: boolean;
}) {
  const chart = useMemo(
    () => (job ? buildHistoryChartModel(job.history, job.upper_bound) : null),
    [job],
  );

  return (
    <section className="cm-panel" aria-label="Selected job history">
      <div className="cm-panel-head">
        <h2>Incumbent score history</h2>
        {job && (
          <span className="cm-meta">
            Up to {MAX_METRICS_HISTORY} points · <code>{job.job_id}</code>
          </span>
        )}
      </div>
      {missingSelection && !job && (
        <p className="cm-empty">
          The previously selected job is no longer in the latest {MAX_METRICS_JOBS} jobs. Select a job above to inspect its history.
        </p>
      )}
      {!missingSelection && !job && (
        <p className="cm-empty">Select a job above to inspect its incumbent score history and bounds.</p>
      )}
      {job && (
        <>
          <div className="cm-history-summary">
            <div className="cm-stat">
              <span className="cm-stat-label">Operation</span>
              <span className="cm-stat-value" style={{ fontSize: 14 }}>
                {formatOperationLabel(job.operation)}
              </span>
            </div>
            <div className="cm-stat">
              <span className="cm-stat-label">State</span>
              <span className="cm-stat-value" style={{ fontSize: 14 }}>
                {formatJobStatusLabel(job.status)}
              </span>
            </div>
            <div className="cm-stat">
              <span className="cm-stat-label">Incumbent</span>
              <span className="cm-stat-value" style={{ fontSize: 16 }}>
                {formatOptionalScore(job.incumbent_score)}
              </span>
            </div>
            <div className="cm-stat">
              <span className="cm-stat-label">Upper bound</span>
              <span className="cm-stat-value" style={{ fontSize: 16 }}>
                {formatOptionalScore(job.upper_bound)}
              </span>
            </div>
          </div>

          {!chart ? (
            <p className="cm-empty">
              {job.operation === "search"
                ? "No incumbent score history recorded. Search jobs do not track optimization incumbents or upper bounds."
                : "No incumbent score history recorded for this job."}
            </p>
          ) : (
            <>
              <div className="cm-chart-wrap">
                <svg
                  className="cm-chart-svg"
                  viewBox={`0 0 ${chart.width} ${chart.height}`}
                  role="img"
                  aria-label={chart.ariaLabel}
                >
                  <rect
                    className="cm-chart-frame"
                    x={chart.padLeft}
                    y={chart.padTop}
                    width={chart.plotWidth}
                    height={chart.plotHeight}
                  />
                  {chart.zeroLineY !== null && (
                    <>
                      <line
                        className="cm-chart-zero"
                        x1={chart.padLeft}
                        y1={chart.zeroLineY}
                        x2={chart.padLeft + chart.plotWidth}
                        y2={chart.zeroLineY}
                      />
                      <text
                        className="cm-chart-axis-text"
                        x={chart.padLeft - 8}
                        y={chart.zeroLineY + 4}
                        textAnchor="end"
                      >
                        0
                      </text>
                    </>
                  )}
                  {chart.upperBoundY !== null && job.upper_bound !== null && (
                    <>
                      <line
                        className="cm-chart-bound"
                        x1={chart.padLeft}
                        y1={chart.upperBoundY}
                        x2={chart.padLeft + chart.plotWidth}
                        y2={chart.upperBoundY}
                      />
                      <text
                        className="cm-chart-bound-text"
                        x={chart.padLeft + chart.plotWidth - 4}
                        y={Math.max(chart.padTop + 12, chart.upperBoundY - 5)}
                        textAnchor="end"
                      >
                        Upper bound: {formatOptionalScore(job.upper_bound)}
                      </text>
                    </>
                  )}
                  {chart.points.length > 1 && (
                    <polyline className="cm-chart-line" points={chart.polyline} />
                  )}
                  {chart.points.map(({ point, x, y }) => (
                    <circle
                      key={point.seq}
                      className="cm-chart-point"
                      cx={x}
                      cy={y}
                      r={4}
                    >
                      <title>{`Seq ${point.seq} · ${formatTimestampMs(point.at_ms)} · Score ${point.score.toLocaleString("en-US")}`}</title>
                    </circle>
                  ))}
                  <text
                    className="cm-chart-axis-text"
                    x={chart.padLeft - 8}
                    y={chart.padTop + 4}
                    textAnchor="end"
                  >
                    {chart.maxValue.toLocaleString("en-US")}
                  </text>
                  {chart.minValue !== chart.maxValue && (
                    <text
                      className="cm-chart-axis-text"
                      x={chart.padLeft - 8}
                      y={chart.padTop + chart.plotHeight + 4}
                      textAnchor="end"
                    >
                      {chart.minValue.toLocaleString("en-US")}
                    </text>
                  )}
                  <text
                    className="cm-chart-axis-text"
                    x={chart.padLeft}
                    y={chart.height - 10}
                    textAnchor="start"
                  >
                    {formatTimestampMs(chart.firstAtMs)}
                  </text>
                  {chart.points.length > 1 && (
                    <text
                      className="cm-chart-axis-text"
                      x={chart.padLeft + chart.plotWidth}
                      y={chart.height - 10}
                      textAnchor="end"
                    >
                      {formatTimestampMs(chart.lastAtMs)}
                    </text>
                  )}
                </svg>
                <div className="cm-chart-legend" aria-hidden="true">
                  <span className="cm-legend-item">
                    <span className="cm-legend-swatch" />
                    Best incumbent score
                  </span>
                  {chart.upperBoundY !== null && (
                    <span className="cm-legend-item">
                      <span className="cm-legend-swatch cm-legend-swatch-bound" />
                      Upper bound
                    </span>
                  )}
                  {chart.zeroLineY !== null && (
                    <span className="cm-legend-item">
                      <span className="cm-legend-swatch cm-legend-swatch-zero" />
                      Zero baseline
                    </span>
                  )}
                </div>
              </div>

              <div className="cm-table-wrap cm-history-table-wrap">
                <table className="cm-table" aria-label="Incumbent score history table">
                  <thead>
                    <tr>
                      <th scope="col" className="num">Seq</th>
                      <th scope="col">Recorded</th>
                      <th scope="col" className="num">Score</th>
                    </tr>
                  </thead>
                  <tbody>
                    {chart.points.map(({ point }) => (
                      <tr key={point.seq}>
                        <td className="num">{point.seq}</td>
                        <td>
                          <time dateTime={new Date(point.at_ms).toISOString()}>
                            {formatTimestampMs(point.at_ms)}
                          </time>
                        </td>
                        <td className="num">{point.score.toLocaleString("en-US")}</td>
                      </tr>
                    ))}
                  </tbody>
                </table>
              </div>
            </>
          )}
        </>
      )}
    </section>
  );
}

export function ClusterMonitor({ onBack }: { onBack: () => void }) {
  const [configured, setConfigured] = useState<boolean | null>(null);
  const [metrics, setMetrics] = useState<ClusterMetrics | null>(null);
  const [lastUpdatedMs, setLastUpdatedMs] = useState<number | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [loading, setLoading] = useState(true);
  const [refreshing, setRefreshing] = useState(false);
  const [paused, setPaused] = useState(false);
  const [selectedJobId, setSelectedJobId] = useState<string | null>(null);
  const [visible, setVisible] = useState(
    () => typeof document === "undefined" || document.visibilityState === "visible",
  );

  const mountedRef = useRef(true);
  const inFlightRef = useRef(false);
  const requestSeqRef = useRef(0);
  const metricsRef = useRef<ClusterMetrics | null>(null);
  metricsRef.current = metrics;

  const fetchMetrics = useCallback(async (checkConfigFirst: boolean) => {
    if (inFlightRef.current || !mountedRef.current) return;
    inFlightRef.current = true;
    const seq = ++requestSeqRef.current;

    if (!metricsRef.current && checkConfigFirst) {
      setLoading(true);
    } else {
      setRefreshing(true);
    }

    try {
      if (checkConfigFirst) {
        const isConfigured = await clusterConfigured();
        if (!mountedRef.current || seq !== requestSeqRef.current) return;
        setConfigured(isConfigured);
        if (!isConfigured) {
          setMetrics(null);
          setLastUpdatedMs(null);
          setError(null);
          return;
        }
      }

      const snapshot = await clusterMetrics();
      if (!mountedRef.current || seq !== requestSeqRef.current) return;
      setMetrics(snapshot);
      setLastUpdatedMs(snapshot.at_ms);
      setError(null);
      setSelectedJobId((current) => current ?? snapshot.jobs[0]?.job_id ?? null);
    } catch (failure) {
      if (!mountedRef.current || seq !== requestSeqRef.current) return;
      setError(sanitizeClusterError(failure));
    } finally {
      if (seq === requestSeqRef.current) {
        inFlightRef.current = false;
      }
      if (mountedRef.current && seq === requestSeqRef.current) {
        setLoading(false);
        setRefreshing(false);
      }
    }
  }, []);

  useEffect(() => {
    mountedRef.current = true;
    void fetchMetrics(true);
    return () => {
      mountedRef.current = false;
      requestSeqRef.current += 1;
      inFlightRef.current = false;
    };
  }, [fetchMetrics]);

  useEffect(() => {
    const onVisibility = () => {
      const isVis = document.visibilityState === "visible";
      setVisible(isVis);
    };
    document.addEventListener("visibilitychange", onVisibility);
    return () => document.removeEventListener("visibilitychange", onVisibility);
  }, []);

  useEffect(() => {
    if (configured !== true || paused || !visible) return;
    const timer = window.setInterval(() => {
      void fetchMetrics(false);
    }, POLL_INTERVAL_MS);
    return () => window.clearInterval(timer);
  }, [configured, paused, visible, fetchMetrics]);

  const handleManualRefresh = () => {
    void fetchMetrics(configured !== true);
  };

  const selectedJob = useMemo(
    () => (selectedJobId && metrics ? metrics.jobs.find((j) => j.job_id === selectedJobId) ?? null : null),
    [metrics, selectedJobId],
  );
  const missingSelection = Boolean(selectedJobId && metrics && !selectedJob);
  const isStale = Boolean(metrics && error);
  const liveWorkerCount = metrics ? metrics.workers.filter((w) => w.live).length : 0;

  let modeBadge: { label: string; className: string };
  if (configured === null && loading) {
    modeBadge = { label: "Checking…", className: "cm-badge" };
  } else if (configured === false) {
    modeBadge = { label: "Local only", className: "cm-badge" };
  } else if (isStale) {
    modeBadge = { label: "Stale", className: "cm-badge cm-badge-warn" };
  } else if (error && !metrics) {
    modeBadge = { label: "Unavailable", className: "cm-badge cm-badge-error" };
  } else if (paused) {
    modeBadge = { label: "Paused", className: "cm-badge" };
  } else {
    modeBadge = { label: "Live · 3s", className: "cm-badge cm-badge-live" };
  }

  return (
    <section className="cluster-monitor" aria-label="Cluster monitor">
      <div className="cm-topbar">
        <div className="cm-title-block">
          <button type="button" className="back" onClick={onBack}>
            ← Back
          </button>
          <div className="cm-title-row">
            <h1>Cluster monitor</h1>
            <span className={modeBadge.className} role="status">
              {modeBadge.label}
            </span>
          </div>
          <p className="cm-subtitle">
            Read-only snapshot of coordinator queue, active workers, and recent jobs.
            {lastUpdatedMs !== null && (
              <>
                {" "}Last updated{" "}
                <time dateTime={new Date(lastUpdatedMs).toISOString()}>
                  {formatTimestampMs(lastUpdatedMs)}
                </time>
                .
              </>
            )}
          </p>
        </div>
        <div className="cm-controls">
          {configured === true && (
            <button
              type="button"
              aria-pressed={paused}
              onClick={() => setPaused((p) => !p)}
            >
              {paused ? "Resume polling" : "Pause polling"}
            </button>
          )}
          <button
            type="button"
            disabled={refreshing || loading}
            onClick={handleManualRefresh}
          >
            {refreshing ? "Refreshing…" : "Refresh"}
          </button>
        </div>
      </div>

      {configured === null && loading && (
        <div className="cm-loading-box" role="status">
          Checking cluster configuration…
        </div>
      )}

      {configured === false && (
        <section className="cm-panel" aria-label="Local mode setup">
          <div className="cm-panel-head">
            <h2>Running in local-only mode</h2>
          </div>
          <p className="cm-note">
            No distributed cluster is configured for this desktop session. Local scouting, Quick Load, squad planning, and ranked search work offline without a database.
          </p>
          <ol className="cm-setup-list">
            <li>
              Set <code>FSS_DATABASE_URL</code> in the environment before launching Foxy Scout to point at your PostgreSQL scheduler database (never enter credentials inside the app).
            </li>
            <li>
              Start the coordinator service (<code>foxy-coordinator</code>) with matching TLS/mTLS settings.
            </li>
            <li>
              Start one or more worker processes (<code>foxy-worker</code>) connected to the coordinator with matching score version.
            </li>
          </ol>
          <p className="cm-note">
            No metrics queries are sent while cluster mode is unconfigured.
          </p>
        </section>
      )}

      {error && isStale && (
        <div className="cm-banner cm-banner-warn" role="alert">
          <p>
            <strong>Stale data:</strong> {error} Showing last good snapshot from{" "}
            {lastUpdatedMs !== null ? (
              <time dateTime={new Date(lastUpdatedMs).toISOString()}>
                {formatTimestampMs(lastUpdatedMs)}
              </time>
            ) : (
              "earlier"
            )}
            .
          </p>
        </div>
      )}

      {error && configured === true && !metrics && (
        <div className="cm-banner cm-banner-error" role="alert">
          <p>{error}</p>
        </div>
      )}

      {configured === true && !metrics && loading && (
        <div className="cm-loading-box" role="status">
          Loading cluster metrics…
        </div>
      )}

      {metrics && (
        <>
          <section className="cm-panel" aria-label="Cluster capacity and queue">
            <div className="cm-panel-head">
              <h2>Capacity &amp; queue</h2>
              <span className="cm-meta">
                {liveWorkerCount} live of {metrics.workers.length} active worker{metrics.workers.length === 1 ? "" : "s"}
              </span>
            </div>
            <div className="cm-stats">
              <div className="cm-stat">
                <span className="cm-stat-label">Capacity</span>
                <span className="cm-stat-value">{formatCount(metrics.capacity)}</span>
                <span className="cm-stat-sub">Live worker slots</span>
              </div>
              <div className="cm-stat">
                <span className="cm-stat-label">Leased</span>
                <span className="cm-stat-value">{formatCount(metrics.leased)}</span>
                <span className="cm-stat-sub">In-flight tasks</span>
              </div>
              <div className="cm-stat">
                <span className="cm-stat-label">Available</span>
                <span className="cm-stat-value">{formatCount(metrics.available)}</span>
                <span className="cm-stat-sub">Spare live slots</span>
              </div>
              <div className="cm-stat">
                <span className="cm-stat-label">Queued</span>
                <span className="cm-stat-value">{formatCount(metrics.queued)}</span>
                <span className="cm-stat-sub">Pending tasks</span>
              </div>
              <div className="cm-stat">
                <span className="cm-stat-label">Est. extra workers</span>
                <span className="cm-stat-value">{formatCount(metrics.desired_extra_workers)}</span>
                <span className="cm-stat-sub">Ready slot deficit</span>
              </div>
            </div>
            <p className="cm-note">
              Estimate limitations: computed per score version from ready queued tasks and live spare slots; dual-capability slots count once. Tasks in retry backoff appear in Queued but not ready demand, and per-job excluded-worker constraints on hedged searches are not modeled.
            </p>
          </section>

          <section className="cm-panel" aria-label="Workers">
            <div className="cm-panel-head">
              <h2>Workers</h2>
              <span className="cm-meta">
                {metrics.workers.length} session{metrics.workers.length === 1 ? "" : "s"}
              </span>
            </div>
            {metrics.workers.length === 0 ? (
              <p className="cm-empty">No active worker sessions reported.</p>
            ) : (
              <>
                <div className="cm-table-wrap cm-worker-table-wrap">
                  <table className="cm-table">
                    <thead>
                      <tr>
                        <th scope="col">Worker</th>
                        <th scope="col">Status</th>
                        <th scope="col">Heartbeat</th>
                        <th scope="col">Capabilities</th>
                        <th scope="col">Utilization</th>
                      </tr>
                    </thead>
                    <tbody>
                      {metrics.workers.map((worker) => {
                        const util = formatWorkerUtilization(worker.leased, worker.capacity);
                        return (
                          <tr key={worker.worker_id}>
                            <td className="cm-worker-id">{worker.worker_id}</td>
                            <td>
                              <span
                                className={
                                  worker.live ? "cm-badge cm-badge-live" : "cm-badge cm-badge-warn"
                                }
                              >
                                {worker.live ? "Live" : "Stale"}
                              </span>
                            </td>
                            <td>{formatHeartbeatAge(worker.heartbeat_age_ms)}</td>
                            <td>{formatCapabilities(worker.capabilities)}</td>
                            <td>
                              <div className="cm-util">
                                <span className="cm-util-label">{util.label}</span>
                                <div
                                  className="cm-util-bar"
                                  role="progressbar"
                                  aria-label={`${worker.worker_id} utilization`}
                                  aria-valuemin={0}
                                  aria-valuemax={100}
                                  aria-valuenow={util.percent ?? 0}
                                >
                                  <div
                                    className="cm-util-fill"
                                    style={{ width: `${util.percent ?? 0}%` }}
                                  />
                                </div>
                              </div>
                            </td>
                          </tr>
                        );
                      })}
                    </tbody>
                  </table>
                </div>
                <div className="cm-worker-cards" aria-label="Worker details">
                  {metrics.workers.map((worker) => {
                    const util = formatWorkerUtilization(worker.leased, worker.capacity);
                    return (
                      <article className="cm-worker-card" key={worker.worker_id}>
                        <div className="cm-worker-card-head">
                          <span className="cm-worker-id">{worker.worker_id}</span>
                          <span
                            className={
                              worker.live ? "cm-badge cm-badge-live" : "cm-badge cm-badge-warn"
                            }
                          >
                            {worker.live ? "Live" : "Stale"}
                          </span>
                        </div>
                        <dl className="cm-worker-card-grid">
                          <div>
                            <dt>Heartbeat</dt>
                            <dd>{formatHeartbeatAge(worker.heartbeat_age_ms)}</dd>
                          </div>
                          <div>
                            <dt>Utilization</dt>
                            <dd>{util.label}</dd>
                          </div>
                          <div style={{ gridColumn: "1 / -1" }}>
                            <dt>Capabilities</dt>
                            <dd>{formatCapabilities(worker.capabilities)}</dd>
                          </div>
                        </dl>
                      </article>
                    );
                  })}
                </div>
              </>
            )}
          </section>

          <section className="cm-panel" aria-label="Recent jobs">
            <div className="cm-panel-head">
              <h2>Recent jobs</h2>
              <span className="cm-meta">
                {metrics.jobs.length} of up to {MAX_METRICS_JOBS} most recent
              </span>
            </div>
            {metrics.jobs.length === 0 ? (
              <p className="cm-empty">No recent jobs recorded.</p>
            ) : (
              <div className="cm-table-wrap">
                <table className="cm-table cm-jobs-table">
                  <thead>
                    <tr>
                      <th scope="col">Job</th>
                      <th scope="col">Type</th>
                      <th scope="col">State</th>
                      <th scope="col" className="num">Tasks (Q/L/D)</th>
                      <th scope="col" className="num">Elapsed</th>
                      <th scope="col" className="num">Explored</th>
                      <th scope="col" className="num">Pruned</th>
                      <th scope="col" className="num">Retries</th>
                      <th scope="col" className="num">Expiries</th>
                      <th scope="col" className="num">Checkpoints</th>
                      <th scope="col" className="num">Incumbent</th>
                      <th scope="col" className="num">Upper bound</th>
                    </tr>
                  </thead>
                  <tbody>
                    {metrics.jobs.map((job) => {
                      const isSelected = job.job_id === selectedJobId;
                      return (
                        <tr
                          key={job.job_id}
                          className={isSelected ? "cm-job-row is-selected" : "cm-job-row"}
                          onClick={() => setSelectedJobId(job.job_id)}
                        >
                          <td>
                            <button
                              type="button"
                              className="cm-job-select-btn"
                              aria-pressed={isSelected}
                              onClick={(e) => {
                                e.stopPropagation();
                                setSelectedJobId(job.job_id);
                              }}
                            >
                              {job.job_id}
                            </button>
                          </td>
                          <td>
                            <span className="cm-badge">
                              {formatOperationLabel(job.operation)}
                            </span>
                          </td>
                          <td>
                            <span className={statusBadgeClass(job.status)}>
                              {formatJobStatusLabel(job.status)}
                            </span>
                          </td>
                          <td className="num">
                            {formatCount(job.queued)} / {formatCount(job.leased)} / {formatCount(job.done)}
                          </td>
                          <td className="num">{formatDurationMs(job.elapsed_ms)}</td>
                          <td className="num">{formatCount(job.nodes)}</td>
                          <td className="num">{formatCount(job.pruned)}</td>
                          <td className="num">{formatCount(job.retries)}</td>
                          <td className="num">{formatCount(job.expiries)}</td>
                          <td className="num">{formatCount(job.checkpoints)}</td>
                          <td className="num">{formatOptionalScore(job.incumbent_score)}</td>
                          <td className="num">{formatOptionalScore(job.upper_bound)}</td>
                        </tr>
                      );
                    })}
                  </tbody>
                </table>
              </div>
            )}
          </section>

          <IncumbentHistoryPanel job={selectedJob} missingSelection={missingSelection} />
        </>
      )}
    </section>
  );
}
