import { useEffect, useMemo, useRef, useState } from "react";
import type { Row } from "./data";
import { EligibilityEditor, ScoreBreakdownPanel, SlotWeightEditor } from "./PlannerOptions";
import { ClusterPlanner } from "./ClusterJobsPanel";
import { clusterConfigured, clusterSubmit, type ClusterHistory, type ClusterSummary } from "./clusterPlanner";
import {
  DEFAULT_RULE,
  buildPlanInput,
  careerTokenForPath,
  computeHeadroom,
  createInitialSlots,
  currencySymbol,
  exclusionLabel,
  formatDurationMs,
  formatMoneyFromUsdCents,
  formatUsdMicrosRate,
  gapSummary,
  indexPlayersById,
  isJobActive,
  makeSlot,
  newRequestId,
  plannerControl,
  plannerDetails,
  plannerGet,
  plannerList,
  plannerRoles,
  plannerSubmit,
  presetRoleLabel,
  readStoredOverrides,
  resetSlotForPreset,
  resolveScopedOverrides,
  usdPerUnitToMicros,
  writeStoredOverride,
  type Evidence,
  type JobView,
  type OverridePatch,
  type PlanDetails,
  type PlannerAction,
  type PlannerDraft,
  type ScoreSpec,
  type SlotDraft,
  type StoredPlayerOverride,
} from "./planner";
import "./planner.css";

const POLL_INTERVAL_MS = 600;

type CurrencyContext = {
  currency: string;
  usdPerUnitMicros: number;
};

function initialCurrencyContext(currency: string, rate: number): CurrencyContext {
  const effectiveRate = currency === "USD" ? 1 : rate;
  try {
    return {
      currency,
      usdPerUnitMicros: usdPerUnitToMicros(effectiveRate),
    };
  } catch {
    return {
      currency: "USD",
      usdPerUnitMicros: 1_000_000,
    };
  }
}

function initialDraft(roles: ScoreSpec[]): PlannerDraft {
  return {
    rule: DEFAULT_RULE,
    slots: createInitialSlots(roles),
    feeCap: "",
    weeklyCap: "",
    retainedWeekly: "",
    minClub: "0",
    minAssociation: "0",
    retainedClub: "",
    retainedAssociation: "",
    priority: "0",
    timeLimitSec: "",
  };
}

function trainingText(value: boolean | null): string {
  if (value === true) return "Yes";
  if (value === false) return "No";
  return "Unknown";
}

function saveName(path: string): string {
  return path.split(/[\\/]/).at(-1) || path || "No save loaded";
}

function isStaleRevisionError(message: string): boolean {
  return /stale revision|changed since the plan|reload the save/i.test(message);
}

export function SquadPlanner({
  path,
  revision,
  players,
  currency,
  rate,
  onBack,
}: {
  path: string;
  revision: string;
  players: Row[];
  currency: string;
  rate: number;
  onBack: () => void;
}) {
  const [roles, setRoles] = useState<ScoreSpec[]>([]);
  const [rolesLoading, setRolesLoading] = useState(true);
  const [draft, setDraft] = useState<PlannerDraft>(() => initialDraft([]));
  const [pinnedCurrency, setPinnedCurrency] = useState<CurrencyContext>(() =>
    initialCurrencyContext(currency, rate),
  );
  const [fieldErrors, setFieldErrors] = useState<Record<string, string>>({});
  const [error, setError] = useState("");
  const [submitting, setSubmitting] = useState(false);
  const [jobs, setJobs] = useState<JobView[]>([]);
  const [jobsError, setJobsError] = useState("");
  const [selectedId, setSelectedId] = useState<number | null>(null);
  const [details, setDetails] = useState<PlanDetails | null>(null);
  const [detailsLoading, setDetailsLoading] = useState(false);
  const [detailsError, setDetailsError] = useState("");
  const [controlling, setControlling] = useState<Record<number, boolean>>({});
  const [expandedSlots, setExpandedSlots] = useState<Record<string, boolean>>({});
  const [overrides, setOverrides] = useState<Record<string, StoredPlayerOverride>>(() =>
    readStoredOverrides(),
  );
  const [selectedResultSlot, setSelectedResultSlot] = useState<number | null>(null);
  const [clusterAvailable, setClusterAvailable] = useState(false);
  const [execution, setExecution] = useState<"local" | "cluster">("local");
  const [clusterSubmitted, setClusterSubmitted] = useState<{ summary: ClusterSummary; context: ClusterHistory } | null>(null);

  const aliveRef = useRef(true);
  const submittingRef = useRef(false);
  const detailsReqRef = useRef(0);
  const loadedDetailsKeyRef = useRef<string>("");

  const careerToken = useMemo(() => (path.trim() ? careerTokenForPath(path) : ""), [path]);

  const playerIndex = useMemo(() => indexPlayersById(players), [players]);

  const playerNames = useMemo(() => {
    const map = new Map<number, string>();
    for (const [id, row] of playerIndex.byId.entries()) {
      if (typeof row.Name === "string" && row.Name) {
        map.set(id, row.Name);
      }
    }
    return map;
  }, [playerIndex]);

  const scopedOverrides = useMemo(
    () =>
      resolveScopedOverrides({
        map: overrides,
        career: careerToken,
        rule: draft.rule,
        revision,
        players,
      }),
    [overrides, careerToken, draft.rule, revision, players],
  );

  const liveCurrency = useMemo(() => initialCurrencyContext(currency, rate), [currency, rate]);
  const currencyDrifted =
    liveCurrency.currency !== pinnedCurrency.currency ||
    liveCurrency.usdPerUnitMicros !== pinnedCurrency.usdPerUnitMicros;

  const headroom = useMemo(
    () => computeHeadroom(draft, pinnedCurrency.usdPerUnitMicros),
    [draft, pinnedCurrency.usdPerUnitMicros],
  );

  const selectedJob = useMemo(
    () => (selectedId === null ? null : jobs.find((job) => job.id === selectedId) ?? null),
    [jobs, selectedId],
  );

  const activeIdsKey = useMemo(
    () =>
      jobs
        .filter((job) => isJobActive(job.status))
        .map((job) => job.id)
        .sort((a, b) => a - b)
        .join(","),
    [jobs],
  );

  useEffect(() => {
    aliveRef.current = true;
    return () => {
      aliveRef.current = false;
    };
  }, []);

  useEffect(() => {
    let cancelled = false;
    clusterConfigured().then((available) => { if (!cancelled) setClusterAvailable(available); }).catch(() => { if (!cancelled) setClusterAvailable(false); });
    return () => { cancelled = true; };
  }, []);

  // Load role presets and persisted jobs only when the planner opens.
  useEffect(() => {
    let cancelled = false;
    setRolesLoading(true);
    plannerRoles()
      .then((loaded) => {
        if (cancelled) return;
        setRoles(loaded);
        setDraft((current) =>
          current.slots.length ? current : { ...current, slots: createInitialSlots(loaded) },
        );
      })
      .catch((err) => {
        if (!cancelled) setError(`Could not load planner role presets: ${String(err)}`);
      })
      .finally(() => {
        if (!cancelled) setRolesLoading(false);
      });

    plannerList()
      .then((list) => {
        if (cancelled) return;
        setJobs(list);
        setJobsError("");
        setSelectedId((current) => {
          if (current !== null && list.some((job) => job.id === current)) return current;
          return list.length ? list[list.length - 1].id : null;
        });
      })
      .catch((err) => {
        if (!cancelled) setJobsError(`Could not load planner jobs: ${String(err)}`);
      });

    return () => {
      cancelled = true;
    };
  }, []);

  // Lightweight polling for active jobs only; stops cleanly on unmount.
  useEffect(() => {
    if (!activeIdsKey) return;
    const ids = activeIdsKey.split(",").map(Number);
    let stopped = false;
    let inFlight = false;

    const tick = async () => {
      if (stopped || inFlight) return;
      inFlight = true;
      try {
        const updates = await Promise.allSettled(ids.map((id) => plannerGet(id)));
        if (stopped) return;
        const fresh = new Map<number, JobView>();
        for (const result of updates) {
          if (result.status === "fulfilled") {
            fresh.set(result.value.id, result.value);
          }
        }
        if (fresh.size > 0) {
          setJobs((current) =>
            current.map((job) => {
              const next = fresh.get(job.id);
              return next && next.sequence >= job.sequence ? next : job;
            }),
          );
        }
      } finally {
        inFlight = false;
      }
    };

    const timer = window.setInterval(() => {
      void tick();
    }, POLL_INTERVAL_MS);

    return () => {
      stopped = true;
      window.clearInterval(timer);
    };
  }, [activeIdsKey]);

  // Fetch full job details only when selection, sequence, or status changes.
  const detailsKey = selectedJob
    ? `${selectedJob.id}:${selectedJob.sequence}:${selectedJob.status}`
    : "";

  useEffect(() => {
    if (!selectedJob || !detailsKey) {
      loadedDetailsKeyRef.current = "";
      setDetails(null);
      setDetailsError("");
      setDetailsLoading(false);
      return;
    }
    if (loadedDetailsKeyRef.current === detailsKey) return;
    loadedDetailsKeyRef.current = detailsKey;
    const reqId = ++detailsReqRef.current;
    setDetailsLoading(true);
    setDetailsError("");
    plannerDetails(selectedJob.id)
      .then((loaded) => {
        if (!aliveRef.current || detailsReqRef.current !== reqId) return;
        setDetails(loaded);
      })
      .catch((err) => {
        if (!aliveRef.current || detailsReqRef.current !== reqId) return;
        loadedDetailsKeyRef.current = "";
        setDetailsError(`Could not load job details: ${String(err)}`);
      })
      .finally(() => {
        if (aliveRef.current && detailsReqRef.current === reqId) {
          setDetailsLoading(false);
        }
      });
  }, [selectedJob, detailsKey]);

  // Reset selected breakdown slot when switching jobs.
  useEffect(() => {
    setSelectedResultSlot(null);
  }, [selectedId]);

  // Reload overrides from storage when career/revision changes so edits stay strictly scoped.
  useEffect(() => {
    setOverrides(readStoredOverrides());
  }, [careerToken, revision]);

  function clearSlotFieldErrors(slotIndex: number) {
    setFieldErrors((current) => {
      const prefix = `slot-${slotIndex}-`;
      const hasAny =
        "slots" in current || Object.keys(current).some((key) => key.startsWith(prefix));
      if (!hasAny) return current;
      const next: Record<string, string> = {};
      for (const [k, v] of Object.entries(current)) {
        if (k === "slots" || k.startsWith(prefix)) continue;
        next[k] = v;
      }
      return next;
    });
  }

  function updateSlot(slotIndex: number, nextSlot: SlotDraft) {
    setDraft((current) => ({
      ...current,
      slots: current.slots.map((item, idx) => (idx === slotIndex ? nextSlot : item)),
    }));
    clearSlotFieldErrors(slotIndex);
  }

  function handleUpdateOverride(
    id: number,
    saveLocal: boolean | null | undefined,
    patch: OverridePatch,
  ) {
    const next = writeStoredOverride({
      career: careerToken,
      rule: draft.rule,
      revision,
      id,
      saveLocal,
      patch,
    });
    setOverrides(next);
    setFieldErrors((current) => {
      if (!("eligibility" in current)) return current;
      const copy = { ...current };
      delete copy.eligibility;
      return copy;
    });
  }

  function updateDraft<K extends keyof PlannerDraft>(key: K, value: PlannerDraft[K]) {
    setDraft((current) => ({ ...current, [key]: value }));
    setFieldErrors((current) => {
      if (!(key in current)) return current;
      const next = { ...current };
      delete next[key];
      return next;
    });
  }

  function applyLiveCurrency() {
    setPinnedCurrency(liveCurrency);
    setDraft((current) => ({
      ...current,
      feeCap: "",
      weeklyCap: "",
      retainedWeekly: "",
    }));
    setFieldErrors((current) => {
      const next = { ...current };
      delete next.feeCap;
      delete next.weeklyCap;
      delete next.retainedWeekly;
      return next;
    });
  }

  async function handleSubmit(event: React.FormEvent) {
    event.preventDefault();
    if (submittingRef.current) return;
    setError("");
    if (execution === "cluster" && draft.timeLimitSec.trim()) {
      setFieldErrors({ timeLimitSec: "Cluster optimization does not support a time limit. Clear this field to submit." });
      setError("Clear the time limit before submitting to the cluster.");
      return;
    }
    const built = buildPlanInput({
      path,
      revision,
      career: careerToken,
      requestId: execution === "cluster" ? `planner-${crypto.randomUUID().toLowerCase()}` : newRequestId(),
      draft,
      roles,
      currency: pinnedCurrency.currency,
      usdPerUnitMicros: pinnedCurrency.usdPerUnitMicros,
      players,
      overrides,
    });
    if (!built.ok) {
      setFieldErrors(built.fieldErrors);
      setError(built.error);
      return;
    }

    setFieldErrors({});
    submittingRef.current = true;
    setSubmitting(true);
    try {
      if (execution === "cluster") {
        const created = await clusterSubmit(built.input);
        if (!aliveRef.current) return;
        setClusterSubmitted({ summary: created, context: {
          id: created.job_id, revision: built.input.request.revision, rule: built.input.request.rule,
          roles: built.input.request.roles.map((role) => role.position),
          currency: built.input.currency, usdPerUnitMicros: built.input.usd_per_unit_micros,
        } });
        return;
      }
      const created = await plannerSubmit(built.input);
      if (!aliveRef.current) return;
      setJobs((current) =>
        current.some((job) => job.id === created.id)
          ? current.map((job) => (job.id === created.id ? created : job))
          : [...current, created],
      );
      loadedDetailsKeyRef.current = "";
      setSelectedId(created.id);
    } catch (err) {
      if (!aliveRef.current) return;
      setError(String(err));
    } finally {
      submittingRef.current = false;
      if (aliveRef.current) setSubmitting(false);
    }
  }

  async function handleControl(id: number, action: PlannerAction) {
    if (controlling[id]) return;
    setControlling((current) => ({ ...current, [id]: true }));
    setJobsError("");
    try {
      const updated = await plannerControl(id, action);
      if (!aliveRef.current) return;
      setJobs((current) =>
        current.map((job) =>
          job.id === updated.id && updated.sequence >= job.sequence ? updated : job,
        ),
      );
    } catch (err) {
      if (!aliveRef.current) return;
      setJobsError(String(err));
    } finally {
      if (aliveRef.current) {
        setControlling((current) => ({ ...current, [id]: false }));
      }
    }
  }

  const symbol = currencySymbol(pinnedCurrency.currency);
  const activeDetails = details && selectedJob && details.view.id === selectedJob.id ? details : null;
  const revisionMatches =
    activeDetails !== null && !!revision && activeDetails.request.revision === revision;
  const displayView = activeDetails ? activeDetails.view : selectedJob;
  const selectedGap = displayView ? gapSummary(displayView) : null;
  const best = displayView?.progress.best ?? null;

  const remainingFeeCap =
    activeDetails && best ? activeDetails.request.fee_cap - best.fee_cents : null;
  const effectiveWeeklyCap =
    activeDetails && activeDetails.request.retained.weekly_cents !== null
      ? activeDetails.request.weekly_cap - activeDetails.request.retained.weekly_cents
      : null;
  const remainingWeeklyCap =
    effectiveWeeklyCap !== null && best ? effectiveWeeklyCap - best.weekly_cents : null;
  const requiredClubNew =
    activeDetails && activeDetails.request.retained.club_count !== null
      ? Math.max(0, activeDetails.request.min_club - activeDetails.request.retained.club_count)
      : null;
  const requiredAssocNew =
    activeDetails && activeDetails.request.retained.association_count !== null
      ? Math.max(
          0,
          activeDetails.request.min_association - activeDetails.request.retained.association_count,
        )
      : null;

  const exclusionEntries = activeDetails
    ? Object.entries(activeDetails.excluded_counts).filter(([, count]) => count > 0)
    : [];

  const manualEvidenceById = useMemo(() => {
    const map = new Map<number, Evidence>();
    if (!activeDetails) return map;
    for (const ev of activeDetails.request.evidence) {
      if (ev.career !== activeDetails.request.career || ev.rule !== activeDetails.request.rule) {
        continue;
      }
      if (ev.revision !== null && ev.revision !== activeDetails.request.revision) {
        continue;
      }
      map.set(ev.id, ev);
    }
    return map;
  }, [activeDetails]);

  const manualIdSet = useMemo(
    () => new Set<number>(activeDetails?.manual_ids ?? []),
    [activeDetails],
  );

  return (
    <section className="planner" aria-label="Squad planner">
      <div className="planner-topbar">
        <div className="planner-title-block">
          <button type="button" className="back" onClick={onBack}>
            ← Back to Player List
          </button>
          <h1>Squad planner</h1>
          <p className="planner-context">
            <span title={path}>
              Save: <strong>{saveName(path)}</strong>
            </span>
            <span title={revision || "Unavailable"}>
              Revision: <code>{revision ? revision.slice(0, 8) : "missing"}</code>
            </span>
            <span>
              Pool: <strong>{players.length.toLocaleString("en-US")}</strong> loaded players
            </span>
            <span>
              Currency: <strong>{formatUsdMicrosRate(pinnedCurrency.currency, pinnedCurrency.usdPerUnitMicros)}</strong>
            </span>
          </p>
          <p className="planner-note">
            Evaluates all loaded players except your club’s players and rows with missing fee or wage
            data—current table filters are ignored. Fees and wages are estimates. Homegrown eligibility
            is never inferred automatically.
          </p>
        </div>
      </div>

      {currencyDrifted && (
        <div className="planner-banner" role="status">
          <p>
            Draft amounts remain pinned to{" "}
            <strong>{formatUsdMicrosRate(pinnedCurrency.currency, pinnedCurrency.usdPerUnitMicros)}</strong>.
            Settings is now{" "}
            <strong>{formatUsdMicrosRate(liveCurrency.currency, liveCurrency.usdPerUnitMicros)}</strong>.
            Amounts are never reinterpreted silently.
          </p>
          <div className="planner-banner-actions">
            <button type="button" onClick={applyLiveCurrency}>
              Switch draft to {liveCurrency.currency} (clear money fields)
            </button>
          </div>
        </div>
      )}

      {error && (
        <div className="planner-banner planner-banner-error" role="alert">
          <p>
            {error}
            {isStaleRevisionError(error) &&
              (/reload the save/i.test(error)
                ? " Your draft has been kept intact."
                : " Your draft has been kept intact. Reload the save from the sidebar before submitting again.")}
          </p>
          <div className="planner-banner-actions">
            <button type="button" onClick={() => setError("")}>
              Dismiss
            </button>
          </div>
        </div>
      )}

      <div className="planner-layout">
        <form className="planner-card planner-form" onSubmit={handleSubmit} noValidate>
          <div className="planner-section-head">
            <h2>Plan constraints</h2>
            <span className="muted">Stored in canonical USD cents</span>
          </div>

          <div className="planner-field">
            <label htmlFor="planner-rule">Competition rule</label>
            <input
              id="planner-rule"
              type="text"
              value={draft.rule}
              aria-invalid={!!fieldErrors.rule}
              onChange={(event) => updateDraft("rule", event.target.value)}
              placeholder="e.g. UEFA"
            />
            {fieldErrors.rule && <p className="planner-field-error">{fieldErrors.rule}</p>}
          </div>

          <div className="planner-grid-2">
            <div className="planner-field">
              <label htmlFor="planner-fee-cap">Transfer budget ({symbol})</label>
              <input
                id="planner-fee-cap"
                type="text"
                inputMode="decimal"
                value={draft.feeCap}
                aria-invalid={!!fieldErrors.feeCap}
                onChange={(event) => updateDraft("feeCap", event.target.value)}
                placeholder="e.g. 150000000"
              />
              {fieldErrors.feeCap && <p className="planner-field-error">{fieldErrors.feeCap}</p>}
            </div>

            <div className="planner-field">
              <label htmlFor="planner-weekly-cap">Total weekly wage cap ({symbol}/wk)</label>
              <input
                id="planner-weekly-cap"
                type="text"
                inputMode="decimal"
                value={draft.weeklyCap}
                aria-invalid={!!fieldErrors.weeklyCap}
                onChange={(event) => updateDraft("weeklyCap", event.target.value)}
                placeholder="e.g. 1000000"
              />
              {fieldErrors.weeklyCap && (
                <p className="planner-field-error">{fieldErrors.weeklyCap}</p>
              )}
            </div>

            <div className="planner-field">
              <label htmlFor="planner-retained-weekly">
                Retained weekly payroll ({symbol}/wk, 0 if none)
              </label>
              <input
                id="planner-retained-weekly"
                type="text"
                inputMode="decimal"
                value={draft.retainedWeekly}
                aria-invalid={!!fieldErrors.retainedWeekly}
                onChange={(event) => updateDraft("retainedWeekly", event.target.value)}
                placeholder="Required (0 valid)"
              />
              {fieldErrors.retainedWeekly && (
                <p className="planner-field-error">{fieldErrors.retainedWeekly}</p>
              )}
            </div>

            <div className="planner-field">
              <label htmlFor="planner-time-limit">Time limit (seconds, optional)</label>
              <input
                id="planner-time-limit"
                type="text"
                inputMode="decimal"
                value={draft.timeLimitSec}
                aria-invalid={!!fieldErrors.timeLimitSec}
                onChange={(event) => updateDraft("timeLimitSec", event.target.value)}
                placeholder="No limit"
              />
              {fieldErrors.timeLimitSec && (
                <p className="planner-field-error">{fieldErrors.timeLimitSec}</p>
              )}
            </div>
          </div>

          <div className="planner-grid-2">
            <div className="planner-field">
              <label htmlFor="planner-min-club">Min club-trained (total squad)</label>
              <input
                id="planner-min-club"
                type="text"
                inputMode="numeric"
                value={draft.minClub}
                aria-invalid={!!fieldErrors.minClub}
                onChange={(event) => updateDraft("minClub", event.target.value)}
              />
              {fieldErrors.minClub && <p className="planner-field-error">{fieldErrors.minClub}</p>}
            </div>

            <div className="planner-field">
              <label htmlFor="planner-retained-club">Retained club-trained count</label>
              <input
                id="planner-retained-club"
                type="text"
                inputMode="numeric"
                value={draft.retainedClub}
                aria-invalid={!!fieldErrors.retainedClub}
                onChange={(event) => updateDraft("retainedClub", event.target.value)}
                placeholder="Required (0 valid)"
              />
              {fieldErrors.retainedClub && (
                <p className="planner-field-error">{fieldErrors.retainedClub}</p>
              )}
            </div>

            <div className="planner-field">
              <label htmlFor="planner-min-assoc">Min association-trained (total squad)</label>
              <input
                id="planner-min-assoc"
                type="text"
                inputMode="numeric"
                value={draft.minAssociation}
                aria-invalid={!!fieldErrors.minAssociation}
                onChange={(event) => updateDraft("minAssociation", event.target.value)}
              />
              {fieldErrors.minAssociation && (
                <p className="planner-field-error">{fieldErrors.minAssociation}</p>
              )}
            </div>

            <div className="planner-field">
              <label htmlFor="planner-retained-assoc">Retained association-trained count</label>
              <input
                id="planner-retained-assoc"
                type="text"
                inputMode="numeric"
                value={draft.retainedAssociation}
                aria-invalid={!!fieldErrors.retainedAssociation}
                onChange={(event) => updateDraft("retainedAssociation", event.target.value)}
                placeholder="Required (0 valid)"
              />
              {fieldErrors.retainedAssociation && (
                <p className="planner-field-error">{fieldErrors.retainedAssociation}</p>
              )}
            </div>
          </div>

          <div className="planner-headroom" aria-live="polite">
            <div className={`planner-stat ${headroom.negativeWeekly ? "planner-stat-danger" : ""}`}>
              <span>Remaining weekly payroll</span>
              <strong>
                {headroom.remainingWeeklyCents === null
                  ? "Enter cap & retained"
                  : formatMoneyFromUsdCents(
                      headroom.remainingWeeklyCents,
                      pinnedCurrency.currency,
                      pinnedCurrency.usdPerUnitMicros,
                    )}
              </strong>
            </div>
            <div className="planner-stat">
              <span>Club-trained still needed</span>
              <strong>{headroom.remainingClub === null ? "—" : headroom.remainingClub}</strong>
            </div>
            <div className="planner-stat">
              <span>Association still needed</span>
              <strong>
                {headroom.remainingAssociation === null ? "—" : headroom.remainingAssociation}
              </strong>
            </div>
          </div>

          <div className="planner-section-head">
            <h3>Target slots ({draft.slots.length})</h3>
            <button
              type="button"
              disabled={!roles.length}
              onClick={() =>
                setDraft((current) => ({
                  ...current,
                  slots: [...current.slots, makeSlot(0)],
                }))
              }
            >
              + Add slot
            </button>
          </div>
          {fieldErrors.slots && <p className="planner-field-error">{fieldErrors.slots}</p>}

          {rolesLoading ? (
            <p className="planner-empty">Loading high-press 4-3-3 role presets…</p>
          ) : (
            <div className="planner-slots">
              {draft.slots.map((slot, index) => (
                <div className="planner-slot-card" key={slot.key}>
                  <div className="planner-slot-row">
                    <span className="planner-slot-label">Slot {index + 1}</span>
                    <select
                      aria-label={`Slot ${index + 1} role`}
                      value={slot.presetIndex}
                      onChange={(event) => {
                        const presetIndex = Number(event.target.value);
                        updateSlot(index, resetSlotForPreset(slot, presetIndex));
                      }}
                    >
                      {roles.map((spec, roleIndex) => (
                        <option key={`${spec.position}-${roleIndex}`} value={roleIndex}>
                          {presetRoleLabel(roleIndex, spec)}
                        </option>
                      ))}
                    </select>
                    <button
                      type="button"
                      className="planner-slot-remove"
                      aria-label={`Remove slot ${index + 1}`}
                      disabled={draft.slots.length <= 1}
                      onClick={() => {
                        setDraft((current) => ({
                          ...current,
                          slots: current.slots.filter((item) => item.key !== slot.key),
                        }));
                        setExpandedSlots((current) => {
                          if (!(slot.key in current)) return current;
                          const next = { ...current };
                          delete next[slot.key];
                          return next;
                        });
                      }}
                    >
                      Remove
                    </button>
                  </div>
                  <SlotWeightEditor
                    slot={slot}
                    slotIndex={index}
                    spec={roles[slot.presetIndex]}
                    expanded={!!expandedSlots[slot.key]}
                    fieldErrors={fieldErrors}
                    onToggle={() =>
                      setExpandedSlots((current) => ({
                        ...current,
                        [slot.key]: !current[slot.key],
                      }))
                    }
                    onChangeSlot={(nextSlot) => updateSlot(index, nextSlot)}
                    onReset={() => updateSlot(index, resetSlotForPreset(slot, slot.presetIndex))}
                  />
                </div>
              ))}
            </div>
          )}

          <EligibilityEditor
            career={careerToken}
            rule={draft.rule}
            revision={revision}
            players={players}
            playerIndex={playerIndex}
            overrides={overrides}
            activeCounts={{
              excluded: scopedOverrides.excluded.length,
              retained: scopedOverrides.retainedIds.length,
              evidence: scopedOverrides.evidence.length,
            }}
            fieldError={fieldErrors.eligibility}
            onUpdateOverride={handleUpdateOverride}
          />

          <div className="planner-field">
            <label htmlFor="planner-priority">Queue priority (higher runs first)</label>
            <input
              id="planner-priority"
              type="text"
              inputMode="numeric"
              value={draft.priority}
              aria-invalid={!!fieldErrors.priority}
              onChange={(event) => updateDraft("priority", event.target.value)}
            />
            {fieldErrors.priority && (
              <p className="planner-field-error">{fieldErrors.priority}</p>
            )}
          </div>

          <div className="planner-submit-bar">
            <fieldset className="cluster-choice"><legend>Execution</legend>
              <label><input type="radio" name="planner-execution" checked={execution === "local"} onChange={() => setExecution("local")} /> Local (offline)</label>
              {clusterAvailable && <label><input type="radio" name="planner-execution" checked={execution === "cluster"} onChange={() => setExecution("cluster")} /> Cluster</label>}
              {execution === "cluster" && <p>Cluster sends projected optimization data to workers and saves the job in PostgreSQL. It does not send the raw save file.</p>}
            </fieldset>
            <span className="planner-note">
              {scopedOverrides.excluded.length} excluded · {scopedOverrides.retainedIds.length} retained ·{" "}
              {scopedOverrides.evidence.length} manual training override(s) included in submission.
            </span>
            <button type="submit" className="primary" disabled={submitting || rolesLoading}>
              {submitting ? "Submitting…" : "Run optimization"}
            </button>
          </div>
        </form>

        <div className="planner-jobs-panel">
          {clusterAvailable && <ClusterPlanner career={careerToken} revision={revision} names={playerNames} submitted={clusterSubmitted} />}
          <section className="planner-card" aria-label="Optimization jobs">
            <div className="planner-section-head">
              <h2>Jobs ({jobs.length})</h2>
              <span className="muted">Persists across navigation</span>
            </div>

            {jobsError && (
              <div className="planner-banner planner-banner-error" role="alert">
                <p>{jobsError}</p>
              </div>
            )}

            {!jobs.length ? (
              <p className="planner-empty">
                No optimization jobs yet. Fill in budgets and explicit retained totals, then run a
                plan.
              </p>
            ) : (
              <ul className="planner-job-list">
                {[...jobs].reverse().map((job) => {
                  const busy = !!controlling[job.id];
                  const isSelected = job.id === selectedId;
                  return (
                    <li
                      key={job.id}
                      className={`planner-job-item ${isSelected ? "planner-job-item-selected" : ""}`}
                    >
                      <button
                        type="button"
                        className="planner-job-select"
                        aria-pressed={isSelected}
                        onClick={() => setSelectedId(job.id)}
                      >
                        <div className="planner-job-head">
                          <strong>Job #{job.id}</strong>
                          <span className={`planner-status planner-status-${job.status}`}>
                            {job.status}
                          </span>
                        </div>
                        <div className="planner-job-meta">
                          <span>Nodes: {job.progress.nodes.toLocaleString("en-US")}</span>
                          <span>Elapsed: {formatDurationMs(job.elapsed_ms)}</span>
                          <span>
                            Best:{" "}
                            {job.progress.best
                              ? job.progress.best.score.toLocaleString("en-US")
                              : "—"}
                          </span>
                        </div>
                      </button>

                      <div className="planner-job-actions">
                        {(job.status === "queued" || job.status === "running") && (
                          <button
                            type="button"
                            disabled={busy}
                            aria-label={`Pause job ${job.id}`}
                            onClick={() => void handleControl(job.id, "pause")}
                          >
                            Pause
                          </button>
                        )}
                        {job.status === "paused" && (
                          <button
                            type="button"
                            disabled={busy}
                            aria-label={`Resume job ${job.id}`}
                            onClick={() => void handleControl(job.id, "resume")}
                          >
                            Resume
                          </button>
                        )}
                        {(job.status === "queued" ||
                          job.status === "running" ||
                          job.status === "paused") && (
                          <button
                            type="button"
                            disabled={busy}
                            aria-label={`Cancel job ${job.id}`}
                            onClick={() => void handleControl(job.id, "cancel")}
                          >
                            Cancel
                          </button>
                        )}
                      </div>
                    </li>
                  );
                })}
              </ul>
            )}
          </section>
        </div>

        <section className="planner-card planner-details-card" aria-label="Selected job details">
            <div className="planner-section-head">
              <h2>{displayView ? `Job #${displayView.id} details` : "Job details"}</h2>
              {displayView && (
                <span className={`planner-status planner-status-${displayView.status}`}>
                  {displayView.status}
                </span>
              )}
            </div>

            {detailsError && (
              <div className="planner-banner planner-banner-error" role="alert">
                <p>{detailsError}</p>
              </div>
            )}

            {!displayView ? (
              <p className="planner-empty">Select a job to inspect progress, totals, and exclusions.</p>
            ) : (
              <>
                {selectedGap && (
                  <p
                    className={`planner-provenance ${
                      displayView.status === "optimal"
                        ? "planner-provenance-optimal"
                        : displayView.status === "infeasible" || displayView.status === "failed"
                          ? "planner-provenance-infeasible"
                          : best
                            ? "planner-provenance-partial"
                            : ""
                    }`}
                  >
                    {selectedGap.provenance}
                  </p>
                )}

                {displayView.error && (
                  <div className="planner-banner planner-banner-error" role="alert">
                    <p>{displayView.error}</p>
                  </div>
                )}

                <div className="planner-detail-metrics">
                  <div className="planner-stat">
                    <span>Nodes searched</span>
                    <strong>{displayView.progress.nodes.toLocaleString("en-US")}</strong>
                  </div>
                  <div className="planner-stat">
                    <span>Pruned</span>
                    <strong>{displayView.progress.pruned.toLocaleString("en-US")}</strong>
                  </div>
                  <div className="planner-stat">
                    <span>Elapsed</span>
                    <strong>{formatDurationMs(displayView.elapsed_ms)}</strong>
                  </div>
                  <div className="planner-stat">
                    <span>Incumbent score</span>
                    <strong>{best ? best.score.toLocaleString("en-US") : "—"}</strong>
                  </div>
                  <div className="planner-stat">
                    <span>Upper bound</span>
                    <strong>
                      {displayView.progress.upper_bound !== null
                        ? displayView.progress.upper_bound.toLocaleString("en-US")
                        : "—"}
                    </strong>
                  </div>
                  <div className="planner-stat">
                    <span>Optimality gap</span>
                    <strong>{selectedGap?.gapText ?? "—"}</strong>
                  </div>
                </div>

                {activeDetails && (
                  <p className="planner-note">
                    Frozen context:{" "}
                    <strong>
                      {formatUsdMicrosRate(
                        activeDetails.currency,
                        activeDetails.usd_per_unit_micros,
                      )}
                    </strong>{" "}
                    · Rule <strong>{activeDetails.request.rule}</strong> · Revision{" "}
                    <code title={activeDetails.request.revision}>
                      {activeDetails.request.revision.slice(0, 8)}
                    </code>
                    {!revisionMatches &&
                      " — does not match the currently loaded save; showing player IDs only."}
                  </p>
                )}

                {detailsLoading && !activeDetails && (
                  <p className="planner-empty">Loading job details…</p>
                )}

                {activeDetails && best && activeDetails.selected.length > 0 && (
                  <>
                    <div className="planner-detail-metrics">
                      <div className="planner-stat">
                        <span>Estimated total fees</span>
                        <strong>
                          {formatMoneyFromUsdCents(
                            best.fee_cents,
                            activeDetails.currency,
                            activeDetails.usd_per_unit_micros,
                          )}
                        </strong>
                      </div>
                      <div className="planner-stat">
                        <span>Remaining budget</span>
                        <strong>
                          {formatMoneyFromUsdCents(
                            remainingFeeCap,
                            activeDetails.currency,
                            activeDetails.usd_per_unit_micros,
                          )}
                        </strong>
                      </div>
                      <div className="planner-stat">
                        <span>Remaining weekly cap</span>
                        <strong>
                          {formatMoneyFromUsdCents(
                            remainingWeeklyCap,
                            activeDetails.currency,
                            activeDetails.usd_per_unit_micros,
                          )}
                        </strong>
                      </div>
                      <div className="planner-stat">
                        <span>Estimated weekly wages</span>
                        <strong>
                          {formatMoneyFromUsdCents(
                            best.weekly_cents,
                            activeDetails.currency,
                            activeDetails.usd_per_unit_micros,
                          )}
                        </strong>
                      </div>
                      <div className="planner-stat">
                        <span>Club-trained (new / need)</span>
                        <strong>
                          {best.club_count} / {requiredClubNew ?? "—"}
                        </strong>
                      </div>
                      <div className="planner-stat">
                        <span>Assoc.-trained (new / need)</span>
                        <strong>
                          {best.association_count} / {requiredAssocNew ?? "—"}
                        </strong>
                      </div>
                    </div>

                    <div className="planner-table-wrap">
                      <table className="planner-table">
                        <thead>
                          <tr>
                            <th>Slot</th>
                            <th>Role</th>
                            <th>{revisionMatches ? "Player" : "Player ID"}</th>
                            <th className="num">Score</th>
                            <th className="num">Est. fee</th>
                            <th className="num">Est. weekly</th>
                            <th>Club</th>
                            <th>Assoc.</th>
                            {revisionMatches && <th>Detail</th>}
                          </tr>
                        </thead>
                        <tbody>
                          {activeDetails.selected.map((candidate, slotIndex) => {
                            const role = activeDetails.request.roles[slotIndex];
                            const resolvedName = revisionMatches
                              ? playerNames.get(candidate.id) ?? `Player #${candidate.id}`
                              : `Player #${candidate.id}`;
                            const ev = manualEvidenceById.get(candidate.id);
                            const clubManual =
                              ev?.manual.club !== null && ev?.manual.club !== undefined;
                            const assocManual =
                              ev?.manual.association !== null &&
                              ev?.manual.association !== undefined;
                            const isManualRow = manualIdSet.has(candidate.id);
                            const isBreakdownOpen = selectedResultSlot === slotIndex;
                            return (
                              <tr
                                key={`${slotIndex}-${candidate.id}`}
                                className={isBreakdownOpen ? "planner-row-selected" : undefined}
                              >
                                <td>{slotIndex + 1}</td>
                                <td>{role ? role.position : `Slot ${slotIndex + 1}`}</td>
                                <td title={`Player ID ${candidate.id}`}>{resolvedName}</td>
                                <td className="num">
                                  {candidate.scores[slotIndex] !== null &&
                                  candidate.scores[slotIndex] !== undefined
                                    ? candidate.scores[slotIndex]!.toLocaleString("en-US")
                                    : "—"}
                                </td>
                                <td className="num">
                                  {formatMoneyFromUsdCents(
                                    candidate.fee_cents,
                                    activeDetails.currency,
                                    activeDetails.usd_per_unit_micros,
                                  )}
                                </td>
                                <td className="num">
                                  {formatMoneyFromUsdCents(
                                    candidate.weekly_cents,
                                    activeDetails.currency,
                                    activeDetails.usd_per_unit_micros,
                                  )}
                                </td>
                                <td>
                                  {trainingText(candidate.club_trained)}
                                  {(clubManual || (isManualRow && !ev)) && (
                                    <>
                                      {" "}
                                      <span className="planner-badge planner-badge-manual">
                                        Manual
                                      </span>
                                    </>
                                  )}
                                </td>
                                <td>
                                  {trainingText(candidate.association_trained)}
                                  {assocManual && (
                                    <>
                                      {" "}
                                      <span className="planner-badge planner-badge-manual">
                                        Manual
                                      </span>
                                    </>
                                  )}
                                </td>
                                {revisionMatches && (
                                  <td>
                                    <button
                                      type="button"
                                      className="planner-breakdown-btn"
                                      aria-pressed={isBreakdownOpen}
                                      aria-label={`Breakdown for slot ${slotIndex + 1}`}
                                      onClick={() =>
                                        setSelectedResultSlot((cur) =>
                                          cur === slotIndex ? null : slotIndex,
                                        )
                                      }
                                    >
                                      {isBreakdownOpen ? "Hide" : "Breakdown"}
                                    </button>
                                  </td>
                                )}
                              </tr>
                            );
                          })}
                        </tbody>
                      </table>
                    </div>

                    {selectedResultSlot !== null && activeDetails.selected[selectedResultSlot] && (
                      <ScoreBreakdownPanel
                        slotIndex={selectedResultSlot}
                        role={activeDetails.request.roles[selectedResultSlot]}
                        playerRow={
                          revisionMatches
                            ? playerIndex.byId.get(
                                activeDetails.selected[selectedResultSlot].id,
                              )
                            : undefined
                        }
                        playerId={activeDetails.selected[selectedResultSlot].id}
                        returnedScore={
                          activeDetails.selected[selectedResultSlot].scores[selectedResultSlot]
                        }
                        revisionMatches={revisionMatches}
                        manualEvidence={manualEvidenceById.get(
                          activeDetails.selected[selectedResultSlot].id,
                        )}
                        isManualId={manualIdSet.has(
                          activeDetails.selected[selectedResultSlot].id,
                        )}
                        clubTrained={activeDetails.selected[selectedResultSlot].club_trained}
                        associationTrained={
                          activeDetails.selected[selectedResultSlot].association_trained
                        }
                        onClose={() => setSelectedResultSlot(null)}
                      />
                    )}
                  </>
                )}

                {activeDetails && displayView.status === "infeasible" && (
                  <p className="planner-empty">
                    No combination of eligible players satisfies the fee cap, remaining weekly wage
                    headroom, and homegrown quotas. Review the exclusion counts below or adjust the
                    constraints and submit a new plan.
                  </p>
                )}

                {activeDetails && (
                  <div>
                    <h3>Exclusion counts</h3>
                    {exclusionEntries.length ? (
                      <ul className="planner-exclusions">
                        {exclusionEntries.map(([key, count]) => (
                          <li key={key}>
                            <span>{exclusionLabel(key)}</span>
                            <strong>{count.toLocaleString("en-US")}</strong>
                          </li>
                        ))}
                      </ul>
                    ) : (
                      <p className="planner-note">No players were excluded.</p>
                    )}
                  </div>
                )}
              </>
            )}
        </section>
      </div>
    </section>
  );
}
