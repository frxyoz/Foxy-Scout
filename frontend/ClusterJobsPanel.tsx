import { useEffect, useState } from "react";
import { clusterCancel, clusterStatus, readClusterHistory, saveClusterHistory, type ClusterHistory, type ClusterSummary } from "./clusterPlanner";
import { formatMoneyFromUsdCents } from "./planner";

export function ClusterPlanner({ career, revision, names, submitted }: {
  career: string;
  revision: string;
  names: Map<number, string>;
  submitted: { summary: ClusterSummary; context: ClusterHistory } | null;
}) {
  const [history, setHistory] = useState<ClusterHistory[]>(() => readClusterHistory(career));
  const [selected, setSelected] = useState<string | null>(null);
  const [summary, setSummary] = useState<ClusterSummary | null>(null);
  const [error, setError] = useState("");
  const [busy, setBusy] = useState(false);

  useEffect(() => {
    const restored = readClusterHistory(career);
    setHistory(restored);
    setSelected(null);
    setSummary(null);
    setError("");
  }, [career]);

  useEffect(() => {
    if (!submitted || !career) return;
    setHistory((current) => {
      const next = [...current.filter((item) => item.id !== submitted.context.id), submitted.context].slice(-20);
      saveClusterHistory(career, next);
      return next;
    });
    setSelected(submitted.context.id);
    setSummary(submitted.summary);
    setError("");
  }, [submitted, career]);

  useEffect(() => {
    if (!selected) return;
    let cancelled = false;
    const refresh = async () => {
      try {
        const next = await clusterStatus(selected);
        if (!cancelled) { setSummary(next); setError(""); }
      } catch (err) { if (!cancelled) setError(String(err)); }
    };
    void refresh();
    const timer = summary?.job_id === selected && ["optimal", "infeasible", "cancelled", "failed"].includes(summary.status)
      ? null : window.setInterval(() => void refresh(), 1000);
    return () => { cancelled = true; if (timer !== null) window.clearInterval(timer); };
  }, [selected, summary?.status, summary?.job_id]);

  const context = history.find((item) => item.id === selected);
  const current = summary?.job_id === selected ? summary : null;
  const best = current?.best;
  const sameRevision = !!context && context.revision === revision;
  return <section className="planner-card cluster-panel" aria-label="Cluster jobs">
    <div className="planner-section-head"><h2>Cluster jobs ({history.length})</h2><span className="muted">Recent jobs for this career</span></div>
    {history.length > 0 && <div className="cluster-history" aria-label="Cluster job history">{[...history].reverse().map((item) =>
      <button key={item.id} type="button" aria-pressed={selected === item.id} onClick={() => { setSelected(item.id); setSummary(null); setError(""); }}>
        {item.id.slice(0, 16)} · {item.rule} · {item.revision.slice(0, 8)}
      </button>)}</div>}
    {error && <p role="alert">Cluster job error: {error}</p>}
    {context && <p className="muted">Revision <code>{context.revision.slice(0, 8)}</code> · {context.currency} at frozen rate · {context.roles.length} slots</p>}
    {current && <div className="cluster-summary" aria-live="polite">
      <strong>{current.status === "optimal" ? "Proven optimal" : current.status === "infeasible" ? "Proven infeasible" : current.status === "cancelled" ? "Cancelled · incumbent not proven optimal" : current.status === "failed" ? "Failed · incumbent not proven optimal" : best ? "Incumbent, not proven optimal" : current.status}</strong>
      <span>Tasks: {current.queued} queued · {current.leased} leased · {current.done} completed</span>
      <span>Nodes {current.nodes.toLocaleString()} · pruned {current.pruned.toLocaleString()}</span>
      <span>Score {best?.score.toLocaleString() ?? "—"} · upper bound {current.upper_bound?.toLocaleString() ?? "unknown"}</span>
      {best && context && <>
        <span>Fee {formatMoneyFromUsdCents(best.fee_cents, context.currency, context.usdPerUnitMicros)} · wages {formatMoneyFromUsdCents(best.weekly_cents, context.currency, context.usdPerUnitMicros)}/wk</span>
        <span>Club-trained {best.club_count} · association-trained {best.association_count}</span>
        <ol>{best.ids.map((id, index) => <li key={index}>{context.roles[index] || `Slot ${index + 1}`}: {sameRevision ? names.get(id) || `Player ${id}` : `Player ID ${id}`}</li>)}</ol>
        {!sameRevision && <span>Names hidden because this job used a different save revision.</span>}
      </>}
      {["queued", "running"].includes(current.status) && <button type="button" disabled={busy} onClick={async () => {
        setBusy(true); setError("");
        try { await clusterCancel(current.job_id); setSummary(await clusterStatus(current.job_id)); }
        catch (err) { setError(String(err)); }
        finally { setBusy(false); }
      }}>Cancel cluster job</button>}
    </div>}
  </section>;
}
