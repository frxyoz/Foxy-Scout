import { invoke } from "@tauri-apps/api/core";
import { useEffect, useMemo, useRef, useState, type FormEvent } from "react";
import type { Row } from "./data";
import { SlotWeightEditor } from "./PlannerOptions";
import {
  careerTokenForPath,
  currencySymbol,
  formatDurationMs,
  formatMoneyFromUsdCents,
  formatUsdMicrosRate,
  indexPlayersById,
  newRequestId,
  plannerRoles,
  presetRoleLabel,
  resetSlotForPreset,
  usdPerUnitToMicros,
  type ScoreSpec,
  type SlotDraft,
} from "./planner";
import {
  DEFAULT_DEADLINE_MS,
  DEFAULT_HEDGE_MS,
  MAX_SEARCH_K,
  buildExportInput,
  buildRankedCsv,
  buildRankedInput,
  clusterConfigured,
  createInitialRankedDraft,
  isStaleRevisionError,
  rankedSearch,
  usdUnitsToCents,
  verifyCompleteExport,
  type RankedDraft,
  type RankedInput,
  type RankedOutput,
} from "./rankedSearch.ts";
import "./planner.css";
import "./rankedSearch.css";

type CurrencyContext = {
  currency: string;
  usdPerUnitMicros: number;
};

type SubmittedResult = {
  input: RankedInput;
  output: RankedOutput;
  currency: string;
  usdPerUnitMicros: number;
  roleLabel: string;
  customWeights: boolean;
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

function saveName(path: string): string {
  return path.split(/[\\/]/).at(-1) || path || "No save loaded";
}

function weightSummaryText(weights: Record<string, number>): string {
  const entries = Object.entries(weights)
    .filter(([, w]) => w !== 0)
    .sort(([, a], [, b]) => Math.abs(b) - Math.abs(a));
  if (!entries.length) return "none";
  return entries
    .slice(0, 5)
    .map(([attr, w]) => `${attr} ${w > 0 ? `+${w}` : w}`)
    .join(", ") + (entries.length > 5 ? ` +${entries.length - 5} more` : "");
}

function roleWeightsMatchPreset(role: ScoreSpec, preset: ScoreSpec | undefined): boolean {
  if (!preset) return false;
  if (role.min_familiarity !== preset.min_familiarity) return false;
  const aKeys = Object.keys(role.weights);
  const bKeys = Object.keys(preset.weights);
  if (aKeys.length !== bKeys.length) return false;
  return aKeys.every((key) => role.weights[key] === preset.weights[key]);
}

function formatModeLabel(mode: string): string {
  if (mode === "distributed") return "Distributed";
  if (mode === "local") return "Local";
  if (mode === "auto") return "Auto";
  return mode;
}

export function RankedSearch({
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
  const [draft, setDraft] = useState<RankedDraft>(() => createInitialRankedDraft([]));
  const [pinnedCurrency] = useState<CurrencyContext>(() =>
    initialCurrencyContext(currency, rate),
  );
  const [weightEditorOpen, setWeightEditorOpen] = useState(false);
  const [mode, setMode] = useState<"local" | "distributed">("local");
  const [clusterChecked, setClusterChecked] = useState(false);
  const [hasCluster, setHasCluster] = useState(false);
  const [distributedOptIn, setDistributedOptIn] = useState(false);
  const [fieldErrors, setFieldErrors] = useState<Record<string, string>>({});
  const [error, setError] = useState("");
  const [notice, setNotice] = useState("");
  const [stale, setStale] = useState(false);
  const [running, setRunning] = useState(false);
  const [exporting, setExporting] = useState(false);
  const [result, setResult] = useState<SubmittedResult | null>(null);

  const inFlightRef = useRef(false);
  const requestSeqRef = useRef(0);
  const mountedRef = useRef(true);

  const playerIndex = useMemo(() => indexPlayersById(players), [players]);
  const symbol = currencySymbol(pinnedCurrency.currency);
  const selectedPreset = roles[draft.slot.presetIndex];

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
      requestSeqRef.current += 1;
    };
  }, []);

  useEffect(() => {
    let cancelled = false;
    setRolesLoading(true);
    plannerRoles()
      .then((loaded) => {
        if (cancelled) return;
        setRoles(loaded);
        setDraft(createInitialRankedDraft(loaded));
      })
      .catch((err) => {
        if (cancelled) return;
        setError(String(err));
      })
      .finally(() => {
        if (!cancelled) setRolesLoading(false);
      });

    clusterConfigured()
      .then((ok) => {
        if (cancelled) return;
        setHasCluster(ok === true);
      })
      .catch(() => {
        if (cancelled) return;
        setHasCluster(false);
      })
      .finally(() => {
        if (!cancelled) setClusterChecked(true);
      });

    return () => {
      cancelled = true;
    };
  }, []);

  // Reset stale indicator when a different save revision is explicitly loaded.
  const resultRevisionMismatch =
    result !== null && result.input.plan.query.revision !== revision;
  const exportBlockedReason = useMemo(() => {
    if (!result) return "";
    if (stale || resultRevisionMismatch) {
      return "Export is disabled because this result is stale. Reload the save and rerun.";
    }
    if (!result.output.outcome.ranking.complete || result.output.outcome.ranking.missing.length > 0) {
      return "Export is disabled while shard results are incomplete.";
    }
    return "";
  }, [result, stale, resultRevisionMismatch]);

  function handleRolePresetChange(nextIndex: number) {
    setDraft((prev) => ({
      ...prev,
      slot: resetSlotForPreset(prev.slot, nextIndex),
    }));
    setFieldErrors((prev) => {
      const next = { ...prev };
      for (const key of Object.keys(next)) {
        if (key.startsWith("slot-") || key === "slots") delete next[key];
      }
      return next;
    });
  }

  function handleSlotChange(nextSlot: SlotDraft) {
    setDraft((prev) => ({ ...prev, slot: nextSlot }));
  }

  function handleSlotReset() {
    setDraft((prev) => ({
      ...prev,
      slot: resetSlotForPreset(prev.slot, prev.slot.presetIndex),
    }));
  }

  async function handleRun(event: FormEvent) {
    event.preventDefault();
    if (inFlightRef.current || rolesLoading) return;

    setNotice("");
    const career = careerTokenForPath(path);
    const requestId = newRequestId();
    const built = buildRankedInput({
      path,
      revision,
      career,
      requestId,
      draft,
      roles,
      usdPerUnitMicros: pinnedCurrency.usdPerUnitMicros,
      mode,
      clusterConfigured: hasCluster,
      distributedOptIn,
    });
    if (!built.ok) {
      setFieldErrors(built.fieldErrors);
      setError(built.error);
      return;
    }

    setFieldErrors({});
    setError("");
    setRunning(true);
    inFlightRef.current = true;
    const seq = ++requestSeqRef.current;

    const preset = roles[draft.slot.presetIndex];
    const roleLabel = presetRoleLabel(draft.slot.presetIndex, preset);
    const customWeights = !roleWeightsMatchPreset(built.input.plan.query.role, preset);

    try {
      const output = await rankedSearch(built.input);
      if (!mountedRef.current || requestSeqRef.current !== seq) return;
      setStale(false);
      setResult({
        input: built.input,
        output,
        currency: pinnedCurrency.currency,
        usdPerUnitMicros: pinnedCurrency.usdPerUnitMicros,
        roleLabel,
        customWeights,
      });
    } catch (err) {
      if (!mountedRef.current || requestSeqRef.current !== seq) return;
      const message = err instanceof Error ? err.message : String(err);
      setError(message);
      if (isStaleRevisionError(message)) {
        setStale(true);
      }
    } finally {
      inFlightRef.current = false;
      if (mountedRef.current && requestSeqRef.current === seq) {
        setRunning(false);
      }
    }
  }

  async function handleExportAll() {
    if (!result || exportBlockedReason || inFlightRef.current) return;

    setError("");
    setNotice("");
    setExporting(true);
    inFlightRef.current = true;
    const seq = ++requestSeqRef.current;

    try {
      const exportInput = buildExportInput(result.input, newRequestId());
      const exportOutput = await rankedSearch(exportInput);
      if (!mountedRef.current || requestSeqRef.current !== seq) return;

      const check = verifyCompleteExport(exportOutput);
      if (!check.ok) {
        setError(check.error);
        return;
      }

      const contents = buildRankedCsv(exportOutput.outcome.ranking.hits, players, {
        currency: result.currency,
        usdPerUnitMicros: result.usdPerUnitMicros,
      });
      const savedPath = await invoke<string | null>("export_csv", {
        contents,
        suggestedName: "foxy-ranked-search.csv",
      });
      if (!mountedRef.current || requestSeqRef.current !== seq) return;

      if (savedPath) {
        setNotice(
          `Exported ${exportOutput.outcome.ranking.hits.length.toLocaleString("en-US")} ranked player(s) in ${result.currency} to ${savedPath}.`,
        );
      } else {
        setNotice("Export cancelled.");
      }
    } catch (err) {
      if (!mountedRef.current || requestSeqRef.current !== seq) return;
      const message = err instanceof Error ? err.message : String(err);
      setError(message);
      if (isStaleRevisionError(message)) {
        setStale(true);
      }
    } finally {
      inFlightRef.current = false;
      if (mountedRef.current && requestSeqRef.current === seq) {
        setExporting(false);
      }
    }
  }

  const ranking = result?.output.outcome.ranking;
  const outcome = result?.output.outcome;
  const isPartial =
    !!ranking && (!ranking.complete || ranking.missing.length > 0);
  const canExport = !!result && !exportBlockedReason && !running && !exporting;

  return (
    <section className="ranked-search" aria-label="Ranked search">
      <div className="ranked-topbar">
        <div className="ranked-title-block">
          <button type="button" className="back" onClick={onBack}>
            ← Back to Player List
          </button>
          <h1>Ranked search</h1>
          <p className="ranked-context">
            <span>{saveName(path)}</span>
            <span>
              Rev <code>{revision ? revision.slice(0, 12) : "missing"}</code>
            </span>
            <span>
              {formatUsdMicrosRate(pinnedCurrency.currency, pinnedCurrency.usdPerUnitMicros)}
            </span>
            <span>{players.length.toLocaleString("en-US")} loaded players</span>
          </p>
        </div>
      </div>

      <p className="ranked-note">
        Ranks <strong>all loaded players</strong> independently of existing table filters.
        Unknown attribute or financial fields never match a threshold.
      </p>

      {error && (
        <div className="ranked-banner ranked-banner-error" role="alert">
          <p>{error}</p>
        </div>
      )}

      {notice && (
        <div className="ranked-banner" role="status">
          <p>{notice}</p>
        </div>
      )}

      <form className="ranked-panel" onSubmit={handleRun} noValidate>
        <div className="ranked-panel-head">
          <h2>Search query</h2>
          <span className="ranked-badge">
            {pinnedCurrency.currency} pinned
          </span>
        </div>

        <div className="ranked-role-row">
          <div className="ranked-field">
            <label htmlFor="ranked-role-preset">Role preset (High Press 4-3-3)</label>
            <select
              id="ranked-role-preset"
              value={draft.slot.presetIndex}
              disabled={rolesLoading || roles.length === 0}
              onChange={(event) => handleRolePresetChange(Number(event.target.value))}
            >
              {roles.map((spec, index) => (
                <option key={`${spec.position}-${index}`} value={index}>
                  {presetRoleLabel(index, spec)}
                </option>
              ))}
            </select>
            {fieldErrors.slots && <p className="ranked-field-error">{fieldErrors.slots}</p>}
          </div>

          <SlotWeightEditor
            slot={draft.slot}
            slotIndex={0}
            spec={selectedPreset}
            expanded={weightEditorOpen}
            fieldErrors={fieldErrors}
            onToggle={() => setWeightEditorOpen((open) => !open)}
            onChangeSlot={handleSlotChange}
            onReset={handleSlotReset}
          />
        </div>

        <div className="ranked-form-grid">
          <div className="ranked-field">
            <label htmlFor="ranked-age-under">Age under (strict &lt;)</label>
            <div className="ranked-input-row">
              <input
                id="ranked-age-under"
                type="text"
                inputMode="numeric"
                placeholder="Any age"
                value={draft.ageUnder}
                aria-invalid={!!fieldErrors.ageUnder}
                onChange={(event) =>
                  setDraft((prev) => ({ ...prev, ageUnder: event.target.value }))
                }
              />
              {draft.ageUnder !== "" && (
                <button
                  type="button"
                  className="ranked-clear-btn"
                  aria-label="Clear age filter"
                  onClick={() => setDraft((prev) => ({ ...prev, ageUnder: "" }))}
                >
                  Clear
                </button>
              )}
            </div>
            {fieldErrors.ageUnder && (
              <p className="ranked-field-error">{fieldErrors.ageUnder}</p>
            )}
          </div>

          <div className="ranked-field">
            <label htmlFor="ranked-market-under">
              Market value under ({symbol}, strict &lt;)
            </label>
            <div className="ranked-input-row">
              <input
                id="ranked-market-under"
                type="text"
                inputMode="decimal"
                placeholder="No market limit"
                value={draft.marketUnder}
                aria-invalid={!!fieldErrors.marketUnder}
                onChange={(event) =>
                  setDraft((prev) => ({ ...prev, marketUnder: event.target.value }))
                }
              />
              {draft.marketUnder !== "" && (
                <button
                  type="button"
                  className="ranked-clear-btn"
                  aria-label="Clear market value filter"
                  onClick={() => setDraft((prev) => ({ ...prev, marketUnder: "" }))}
                >
                  Clear
                </button>
              )}
            </div>
            {fieldErrors.marketUnder && (
              <p className="ranked-field-error">{fieldErrors.marketUnder}</p>
            )}
          </div>

          <div className="ranked-field">
            <label htmlFor="ranked-weekly-max">
              Weekly wage max ({symbol}, inclusive &le;)
            </label>
            <div className="ranked-input-row">
              <input
                id="ranked-weekly-max"
                type="text"
                inputMode="decimal"
                placeholder="Optional"
                value={draft.weeklyMax}
                aria-invalid={!!fieldErrors.weeklyMax}
                onChange={(event) =>
                  setDraft((prev) => ({ ...prev, weeklyMax: event.target.value }))
                }
              />
              {draft.weeklyMax !== "" && (
                <button
                  type="button"
                  className="ranked-clear-btn"
                  aria-label="Clear weekly wage filter"
                  onClick={() => setDraft((prev) => ({ ...prev, weeklyMax: "" }))}
                >
                  Clear
                </button>
              )}
            </div>
            {fieldErrors.weeklyMax && (
              <p className="ranked-field-error">{fieldErrors.weeklyMax}</p>
            )}
          </div>

          <div className="ranked-field">
            <label htmlFor="ranked-top-k">
              Top K (1–{MAX_SEARCH_K.toLocaleString("en-US")})
            </label>
            <input
              id="ranked-top-k"
              type="text"
              inputMode="numeric"
              value={draft.k}
              aria-invalid={!!fieldErrors.k}
              onChange={(event) =>
                setDraft((prev) => ({ ...prev, k: event.target.value }))
              }
            />
            {fieldErrors.k && <p className="ranked-field-error">{fieldErrors.k}</p>}
          </div>
        </div>

        <fieldset className="ranked-mode-box">
          <legend>Execution mode</legend>
          <div className="ranked-mode-options">
            <label className="ranked-radio-label">
              <input
                type="radio"
                name="ranked-mode"
                value="local"
                checked={mode === "local"}
                onChange={() => setMode("local")}
              />
              <span>Local (offline default)</span>
            </label>
            <label
              className={`ranked-radio-label ${!hasCluster ? "is-disabled" : ""}`}
            >
              <input
                type="radio"
                name="ranked-mode"
                value="distributed"
                checked={mode === "distributed"}
                disabled={!hasCluster}
                onChange={() => setMode("distributed")}
              />
              <span>Distributed (cluster)</span>
            </label>
          </div>

          {fieldErrors.mode && <p className="ranked-field-error">{fieldErrors.mode}</p>}

          {clusterChecked && !hasCluster && (
            <p className="ranked-note">
              Cluster mode is unavailable because <code>FSS_DATABASE_URL</code> is not
              configured. Set up a local PostgreSQL coordinator and search worker to enable
              distributed execution.
            </p>
          )}

          {hasCluster && mode === "distributed" && (
            <div className="ranked-disclosure" role="note">
              <p>
                <strong>Data disclosure:</strong> Distributed search stores projected player
                data (IDs, names, ages, fees, wages, positions, and attributes) in the
                configured database and sends shards to workers. <strong>No raw save file</strong>{" "}
                or path is uploaded. Distributed failures never fall back silently to local mode.
              </p>
              <label className="ranked-checkbox-label">
                <input
                  type="checkbox"
                  checked={distributedOptIn}
                  onChange={(event) => setDistributedOptIn(event.target.checked)}
                />
                <span>
                  I opt in to sending projected player data for distributed search in this view.
                </span>
              </label>
              {fieldErrors.optIn && <p className="ranked-field-error">{fieldErrors.optIn}</p>}
            </div>
          )}
        </fieldset>

        <div className="ranked-actions">
          <span className="ranked-note">
            Deadline {DEFAULT_DEADLINE_MS / 1000}s · Hedge {DEFAULT_HEDGE_MS / 1000}s ·
            Display limits sent in {pinnedCurrency.currency} minor units
          </span>
          <button
            type="submit"
            className="ranked-primary-btn"
            disabled={rolesLoading || running || exporting || !revision}
          >
            {running ? "Searching…" : "Run ranked search"}
          </button>
        </div>
      </form>

      {result && ranking && outcome && (
        <section className="ranked-panel" aria-label="Ranked search results">
          <div className="ranked-panel-head">
            <h2>Results ({ranking.hits.length.toLocaleString("en-US")})</h2>
            <button
              type="button"
              disabled={!canExport}
              title={exportBlockedReason || undefined}
              onClick={handleExportAll}
            >
              {exporting ? "Exporting…" : "Export all CSV"}
            </button>
          </div>

          <div className="ranked-submitted-meta">
            <span>
              Role: <strong>{result.roleLabel}</strong> (min fam{" "}
              {result.input.plan.query.role.min_familiarity})
            </span>
            {result.customWeights && (
              <span className="ranked-badge ranked-badge-accent">Custom weights</span>
            )}
            <span>
              Weights: <code>{weightSummaryText(result.input.plan.query.role.weights)}</code>
            </span>
            <span>
              Currency: <strong>{result.currency}</strong> (
              {formatUsdMicrosRate(result.currency, result.usdPerUnitMicros)})
            </span>
            <span>
              Rev <code>{result.input.plan.query.revision.slice(0, 12)}</code>
            </span>
          </div>

          {isPartial && (
            <div className="ranked-banner ranked-banner-warn" role="alert">
              <p>
                <strong>Partial result:</strong> missing shard(s){" "}
                <code>{ranking.missing.join(", ") || "unknown"}</code>. Full CSV export is
                disabled while coverage is incomplete.
              </p>
            </div>
          )}

          {(stale || resultRevisionMismatch) && (
            <div className="ranked-banner ranked-banner-error" role="alert">
              <p>
                <strong>Stale result:</strong> this save changed since the search was run.
                Reload the save and rerun before exporting.
              </p>
            </div>
          )}

          <div className="ranked-stats">
            <div className="ranked-stat">
              <span className="ranked-stat-label">Mode</span>
              <span className="ranked-stat-value">{formatModeLabel(outcome.mode)}</span>
            </div>
            <div className="ranked-stat">
              <span className="ranked-stat-label">Timing</span>
              <span className="ranked-stat-value">{formatDurationMs(outcome.elapsed_ms)}</span>
            </div>
            <div className="ranked-stat">
              <span className="ranked-stat-label">Workers</span>
              <span className="ranked-stat-value">
                {outcome.workers.length > 0
                  ? outcome.workers.join(", ")
                  : outcome.mode === "local"
                    ? "Local"
                    : "None"}
              </span>
            </div>
            <div className="ranked-stat">
              <span className="ranked-stat-label">Hedges</span>
              <span className="ranked-stat-value">{outcome.hedges}</span>
            </div>
            <div className="ranked-stat">
              <span className="ranked-stat-label">Scanned</span>
              <span className="ranked-stat-value">
                {ranking.scanned.toLocaleString("en-US")}
              </span>
            </div>
            <div className="ranked-stat">
              <span className="ranked-stat-label">Matched</span>
              <span className="ranked-stat-value">
                {ranking.matched.toLocaleString("en-US")}
              </span>
            </div>
            <div className="ranked-stat">
              <span className="ranked-stat-label">Excluded</span>
              <span className="ranked-stat-value">
                {result.output.excluded.toLocaleString("en-US")}
              </span>
            </div>
          </div>

          {ranking.hits.length === 0 ? (
            <p className="ranked-empty">No loaded players matched this query.</p>
          ) : (
            <div className="ranked-table-wrap">
              <table className="ranked-table">
                <thead>
                  <tr>
                    <th className="num">Rank</th>
                    <th>Player</th>
                    <th className="num">Score</th>
                    <th>Club</th>
                    <th className="num">Age</th>
                    <th className="num">Market Value</th>
                    <th className="num">Weekly Wage</th>
                  </tr>
                </thead>
                <tbody>
                  {ranking.hits.map((hit, idx) => {
                    const row = resultRevisionMismatch ? undefined : playerIndex.byId.get(hit.id);
                    const name =
                      row && typeof row.Name === "string" && row.Name
                        ? row.Name
                        : `Player #${hit.id}`;
                    const club = row && typeof row.Club === "string" && row.Club ? row.Club : "—";
                    const age =
                      row && typeof row.Age === "number" && Number.isFinite(row.Age)
                        ? String(row.Age)
                        : "—";
                    const market = row
                      ? formatMoneyFromUsdCents(
                          usdUnitsToCents(row.MarketValue),
                          result.currency,
                          result.usdPerUnitMicros,
                        )
                      : "—";
                    const weekly = row
                      ? formatMoneyFromUsdCents(
                          usdUnitsToCents(row.WeeklyWage),
                          result.currency,
                          result.usdPerUnitMicros,
                        )
                      : "—";
                    return (
                      <tr key={hit.id}>
                        <td className="num">{idx + 1}</td>
                        <td>
                          <div className="ranked-player-cell">
                            <strong>{name}</strong>
                            <span className="ranked-uid">UID {hit.id}</span>
                          </div>
                        </td>
                        <td className="num">{hit.score.toLocaleString("en-US")}</td>
                        <td>{club}</td>
                        <td className="num">{age}</td>
                        <td className="num">{market}</td>
                        <td className="num">{weekly}</td>
                      </tr>
                    );
                  })}
                </tbody>
              </table>
            </div>
          )}

          {ranking.matched > ranking.hits.length && (
            <p className="ranked-note">
              Showing top {ranking.hits.length.toLocaleString("en-US")} of{" "}
              {ranking.matched.toLocaleString("en-US")} matched players. Full CSV export
              reruns this frozen query locally without truncation.
            </p>
          )}
        </section>
      )}
    </section>
  );
}
