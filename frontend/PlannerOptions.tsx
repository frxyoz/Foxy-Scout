import { useMemo, useState } from "react";
import { names, type Row } from "./data";
import {
  SUPPORTED_ATTRS,
  computeScoreBreakdown,
  getPlayerOverride,
  isSafePlayerId,
  slotHasOverrides,
  type Evidence,
  type OverridePatch,
  type PlayerIndex,
  type ScoreSpec,
  type SlotDraft,
  type StoredPlayerOverride,
} from "./planner";

const MAX_PICKER_RESULTS = 20;

function attrDisplayName(code: string): string {
  return names[code] || code;
}

function evidenceListText(raw: unknown): string {
  if (raw === null || raw === undefined) return "Unknown";
  if (!Array.isArray(raw)) return "Invalid";
  const valid = raw.filter((item) => typeof item === "number" && Number.isSafeInteger(item) && item > 0);
  if (valid.length === 0) return "None";
  return valid.join(", ");
}

function trainingBoolSelectValue(value: boolean | undefined): "unknown" | "yes" | "no" {
  if (value === true) return "yes";
  if (value === false) return "no";
  return "unknown";
}

function parseTrainingSelectValue(value: string): boolean | null {
  if (value === "yes") return true;
  if (value === "no") return false;
  return null;
}

function statusSelectValue(entry: StoredPlayerOverride | undefined): "eligible" | "excluded" | "retained" {
  if (entry?.retained) return "retained";
  if (entry?.excluded) return "excluded";
  return "eligible";
}

function formatTrainingLabel(value: boolean | null): string {
  if (value === true) return "Yes";
  if (value === false) return "No";
  return "Unknown";
}

export function SlotWeightEditor({
  slot,
  slotIndex,
  spec,
  expanded,
  fieldErrors,
  onToggle,
  onChangeSlot,
  onReset,
}: {
  slot: SlotDraft;
  slotIndex: number;
  spec: ScoreSpec | undefined;
  expanded: boolean;
  fieldErrors: Record<string, string>;
  onToggle: () => void;
  onChangeSlot: (next: SlotDraft) => void;
  onReset: () => void;
}) {
  const [attrToAdd, setAttrToAdd] = useState("");
  const slotNum = slotIndex + 1;
  const panelId = `slot-${slot.key}-editor`;
  const customized = slotHasOverrides(slot);

  const draftWeights = useMemo<Record<string, string>>(() => {
    if (slot.weights !== undefined) return slot.weights;
    const out: Record<string, string> = {};
    if (spec) {
      for (const [attr, value] of Object.entries(spec.weights)) {
        out[attr] = String(value);
      }
    }
    return out;
  }, [slot.weights, spec]);

  const draftFamiliarity =
    slot.minFamiliarity !== undefined
      ? slot.minFamiliarity
      : spec
        ? String(spec.min_familiarity)
        : "";

  const weightEntries = useMemo(
    () => Object.entries(draftWeights).sort(([a], [b]) => a.localeCompare(b)),
    [draftWeights],
  );

  const availableAttrs = useMemo(
    () => SUPPORTED_ATTRS.filter((code) => !(code in draftWeights)),
    [draftWeights],
  );

  const famError = fieldErrors[`slot-${slotIndex}-familiarity`];
  const groupError = fieldErrors[`slot-${slotIndex}-weights`];
  const hasSlotError = Object.keys(fieldErrors).some((key) => key.startsWith(`slot-${slotIndex}-`));

  function handleFamiliarityChange(value: string) {
    onChangeSlot({ ...slot, minFamiliarity: value });
  }

  function handleWeightChange(attr: string, value: string) {
    onChangeSlot({
      ...slot,
      weights: { ...draftWeights, [attr]: value },
    });
  }

  function handleRemoveAttr(attr: string) {
    const next = { ...draftWeights };
    delete next[attr];
    onChangeSlot({ ...slot, weights: next });
  }

  function handleAddAttr() {
    const target = attrToAdd || availableAttrs[0];
    if (!target || target in draftWeights) return;
    onChangeSlot({
      ...slot,
      weights: { ...draftWeights, [target]: "10" },
    });
    setAttrToAdd("");
  }

  return (
    <div className={`planner-slot-editor-wrap ${hasSlotError ? "has-error" : ""}`}>
      <div className="planner-slot-editor-bar">
        <button
          type="button"
          className="planner-slot-toggle"
          aria-expanded={expanded}
          aria-controls={panelId}
          onClick={onToggle}
        >
          {expanded ? "Hide weights" : "Customize weights"}
        </button>
        {customized && <span className="planner-custom-badge">Custom</span>}
        {hasSlotError && !expanded && <span className="planner-field-error">Fix invalid values</span>}
      </div>

      {expanded && spec && (
        <div id={panelId} className="planner-slot-editor" role="region" aria-label={`Slot ${slotNum} scoring weights`}>
          <div className="planner-slot-editor-top">
            <div className="planner-field planner-fam-field">
              <label htmlFor={`slot-${slot.key}-fam`}>Slot {slotNum} min familiarity (1–20)</label>
              <input
                id={`slot-${slot.key}-fam`}
                type="text"
                inputMode="numeric"
                value={draftFamiliarity}
                aria-invalid={!!famError}
                onChange={(event) => handleFamiliarityChange(event.target.value)}
              />
              {famError && <p className="planner-field-error">{famError}</p>}
            </div>
            <button
              type="button"
              className="planner-reset-btn"
              disabled={!customized}
              onClick={onReset}
            >
              Reset slot {slotNum}
            </button>
          </div>

          <div className="planner-weight-list">
            {weightEntries.map(([attr, rawVal]) => {
              const label = attrDisplayName(attr);
              const errKey = `slot-${slotIndex}-weight-${attr}`;
              const attrErrKey = `slot-${slotIndex}-attr-${attr}`;
              const rowError = fieldErrors[errKey] || fieldErrors[attrErrKey];
              const isNeg = rawVal.trim().startsWith("-");
              return (
                <div className="planner-weight-item" key={attr}>
                  <div className="planner-weight-row">
                    <label htmlFor={`slot-${slot.key}-w-${attr}`} className="planner-weight-label">
                      <span>{label}</span>
                      <code>{attr}</code>
                    </label>
                    <input
                      id={`slot-${slot.key}-w-${attr}`}
                      type="text"
                      inputMode="text"
                      aria-label={`Slot ${slotNum} weight for ${label}`}
                      className={isNeg ? "planner-weight-neg" : ""}
                      value={rawVal}
                      aria-invalid={!!rowError}
                      onChange={(event) => handleWeightChange(attr, event.target.value)}
                    />
                    <button
                      type="button"
                      className="planner-weight-remove"
                      aria-label={`Remove ${label} from slot ${slotNum}`}
                      onClick={() => handleRemoveAttr(attr)}
                    >
                      Remove
                    </button>
                  </div>
                  {rowError && <p className="planner-field-error">{rowError}</p>}
                </div>
              );
            })}
            {weightEntries.length === 0 && (
              <p className="planner-note">No attributes selected. Add at least one nonzero weight.</p>
            )}
          </div>

          {groupError && <p className="planner-field-error">{groupError}</p>}

          <div className="planner-add-attr">
            <select
              aria-label={`Add attribute to slot ${slotNum}`}
              value={attrToAdd || availableAttrs[0] || ""}
              disabled={availableAttrs.length === 0}
              onChange={(event) => setAttrToAdd(event.target.value)}
            >
              {availableAttrs.map((code) => (
                <option key={code} value={code}>
                  {attrDisplayName(code)} ({code})
                </option>
              ))}
            </select>
            <button
              type="button"
              disabled={availableAttrs.length === 0}
              onClick={handleAddAttr}
            >
              + Add attribute
            </button>
          </div>
          <p className="planner-note">
            Integer weights from -100 to 100 (at least one nonzero). Switching the role preset resets this slot.
          </p>
        </div>
      )}
    </div>
  );
}

export function EligibilityEditor({
  career,
  rule,
  revision,
  players,
  playerIndex,
  overrides,
  activeCounts,
  fieldError,
  onUpdateOverride,
}: {
  career: string;
  rule: string;
  revision: string;
  players: Row[];
  playerIndex: PlayerIndex;
  overrides: Record<string, StoredPlayerOverride>;
  activeCounts: { excluded: number; retained: number; evidence: number };
  fieldError?: string;
  onUpdateOverride: (id: number, saveLocal: boolean | null | undefined, patch: OverridePatch) => void;
}) {
  const [expanded, setExpanded] = useState(false);
  const [query, setQuery] = useState("");
  const trimmedRule = rule.trim();

  // Always show players that currently have an active scoped override when search is empty,
  // or bounded search matches across all loaded rows when searching.
  const searchState = useMemo(() => {
    const q = query.trim().toLowerCase();
    if (!q) {
      const activeRows: Array<{ row: Row; id: number | null; status: "ok" | "ambiguous" | "unsafe" }> = [];
      for (const [id, row] of playerIndex.byId.entries()) {
        const entry = getPlayerOverride(overrides, {
          career,
          rule: trimmedRule,
          revision,
          id,
          saveLocal: row.uid_is_save_local,
        });
        if (entry) {
          activeRows.push({ row, id, status: "ok" });
        }
      }
      activeRows.sort((a, b) => (a.id ?? 0) - (b.id ?? 0));
      return { rows: activeRows, totalMatches: activeRows.length, isSearch: false };
    }

    const matches: Array<{ row: Row; id: number | null; status: "ok" | "ambiguous" | "unsafe" }> = [];
    for (const row of players) {
      const nameStr = typeof row.Name === "string" ? row.Name : "";
      const uidRaw = row.UID;
      const uidStr = uidRaw !== undefined && uidRaw !== null ? String(uidRaw) : "";
      const clubStr = typeof row.Club === "string" ? row.Club : "";
      if (
        !nameStr.toLowerCase().includes(q) &&
        !uidStr.includes(q) &&
        !clubStr.toLowerCase().includes(q)
      ) {
        continue;
      }
      if (!isSafePlayerId(uidRaw)) {
        matches.push({ row, id: null, status: "unsafe" });
      } else if (playerIndex.ambiguousIds.has(uidRaw)) {
        matches.push({ row, id: uidRaw, status: "ambiguous" });
      } else {
        matches.push({ row, id: uidRaw, status: "ok" });
      }
    }
    return {
      rows: matches.slice(0, MAX_PICKER_RESULTS),
      totalMatches: matches.length,
      isSearch: true,
    };
  }, [query, players, playerIndex, overrides, career, trimmedRule, revision]);

  const totalActive = activeCounts.excluded + activeCounts.retained + activeCounts.evidence;

  return (
    <div className="planner-eligibility">
      <div className="planner-section-head">
        <div>
          <h3>Eligibility &amp; manual training</h3>
          <span className="muted">
            {activeCounts.excluded} excluded · {activeCounts.retained} retained · {activeCounts.evidence} training overrides
          </span>
        </div>
        <button
          type="button"
          aria-expanded={expanded}
          aria-controls="planner-eligibility-panel"
          onClick={() => setExpanded((open) => !open)}
        >
          {expanded ? "Hide picker" : totalActive > 0 ? "Edit overrides" : "Manage players"}
        </button>
      </div>

      {fieldError && <p className="planner-field-error">{fieldError}</p>}

      {expanded && (
        <div id="planner-eligibility-panel" className="planner-eligibility-panel">
          <p className="planner-note">
            Exclusions and retained IDs are mutually exclusive and apply to this plan only. Retained
            weekly payroll and homegrown count totals above remain manual inputs. Manual training
            overrides are saved locally for career + rule <strong>{trimmedRule || "—"}</strong>{" "}
            (plus save revision unless ID is confirmed stable). Raw records are never inferred automatically.
          </p>

          {(playerIndex.ambiguousIds.size > 0 || playerIndex.invalidCount > 0) && (
            <p className="planner-note planner-warn-text">
              {playerIndex.ambiguousIds.size > 0 &&
                `${playerIndex.ambiguousIds.size} duplicate/ambiguous player ID(s) disabled. `}
              {playerIndex.invalidCount > 0 &&
                `${playerIndex.invalidCount} row(s) with missing or unsafe IDs disabled.`}
            </p>
          )}

          <div className="planner-field">
            <label htmlFor="planner-player-search">Search loaded players by name or ID</label>
            <input
              id="planner-player-search"
              type="search"
              value={query}
              onChange={(event) => setQuery(event.target.value)}
              placeholder="e.g. Sam Keeper or 101"
            />
          </div>

          {!trimmedRule && (
            <p className="planner-field-error">Enter a competition rule before editing scoped overrides.</p>
          )}

          {searchState.isSearch && searchState.totalMatches > MAX_PICKER_RESULTS && (
            <p className="planner-note">
              Showing first {MAX_PICKER_RESULTS} of {searchState.totalMatches.toLocaleString("en-US")} matches—refine your search.
            </p>
          )}

          {searchState.rows.length === 0 ? (
            <p className="planner-empty">
              {searchState.isSearch
                ? "No loaded players match that search."
                : "No player overrides saved for this career, rule, and revision. Search above to exclude, retain, or override training."}
            </p>
          ) : (
            <ul className="planner-picker-list">
              {searchState.rows.map((item, idx) => {
                const { row, id, status } = item;
                const displayName = typeof row.Name === "string" && row.Name ? row.Name : "Unnamed";
                const club = typeof row.Club === "string" && row.Club ? row.Club : "—";
                const key = id !== null ? `${status}-${id}-${idx}` : `unsafe-${idx}`;
                const saveLocal = row.uid_is_save_local;
                const disabled = status !== "ok" || !trimmedRule || !career;
                const entry =
                  status === "ok" && id !== null
                    ? getPlayerOverride(overrides, {
                        career,
                        rule: trimmedRule,
                        revision,
                        id,
                        saveLocal,
                      })
                    : undefined;
                const hasEntry = !!entry;

                return (
                  <li key={key} className={`planner-picker-item ${disabled ? "is-disabled" : ""}`}>
                    <div className="planner-picker-head">
                      <div className="planner-picker-identity">
                        <strong>{displayName}</strong>
                        <span className="muted">
                          ID: {id !== null ? id : String(row.UID ?? "missing")} · {club}
                        </span>
                      </div>
                      <div className="planner-picker-badges">
                        {status === "ambiguous" && (
                          <span className="planner-badge planner-badge-warn">Ambiguous ID — disabled</span>
                        )}
                        {status === "unsafe" && (
                          <span className="planner-badge planner-badge-warn">Unsafe ID — disabled</span>
                        )}
                        {status === "ok" && (
                          <span className="planner-badge">
                            {saveLocal === false ? "Stable ID" : "Revision-scoped"}
                          </span>
                        )}
                      </div>
                    </div>

                    <p className="planner-picker-evidence">
                      Raw evidence (not inferred): Club UIDs{" "}
                      <strong>{evidenceListText(row.home_grown_club_uids)}</strong> · Nation IDs{" "}
                      <strong>{evidenceListText(row.home_grown_nation_ids)}</strong>
                    </p>

                    <div className="planner-picker-controls">
                      <label className="planner-mini-field">
                        <span>Status</span>
                        <select
                          aria-label={`Status for ${displayName} (#${id ?? "invalid"})`}
                          disabled={disabled}
                          value={statusSelectValue(entry)}
                          onChange={(event) => {
                            if (id === null) return;
                            const val = event.target.value;
                            if (val === "excluded") {
                              onUpdateOverride(id, saveLocal, { excluded: true, retained: false });
                            } else if (val === "retained") {
                              onUpdateOverride(id, saveLocal, { retained: true, excluded: false });
                            } else {
                              onUpdateOverride(id, saveLocal, { excluded: false, retained: false });
                            }
                          }}
                        >
                          <option value="eligible">Eligible</option>
                          <option value="excluded">Exclude</option>
                          <option value="retained">Retain</option>
                        </select>
                      </label>

                      <label className="planner-mini-field">
                        <span>Club-trained</span>
                        <select
                          aria-label={`Club training override for ${displayName} (#${id ?? "invalid"})`}
                          disabled={disabled}
                          value={trainingBoolSelectValue(entry?.club)}
                          onChange={(event) => {
                            if (id === null) return;
                            onUpdateOverride(id, saveLocal, {
                              club: parseTrainingSelectValue(event.target.value),
                            });
                          }}
                        >
                          <option value="unknown">Unknown</option>
                          <option value="yes">Yes (manual)</option>
                          <option value="no">No (manual)</option>
                        </select>
                      </label>

                      <label className="planner-mini-field">
                        <span>Assoc.-trained</span>
                        <select
                          aria-label={`Association training override for ${displayName} (#${id ?? "invalid"})`}
                          disabled={disabled}
                          value={trainingBoolSelectValue(entry?.association)}
                          onChange={(event) => {
                            if (id === null) return;
                            onUpdateOverride(id, saveLocal, {
                              association: parseTrainingSelectValue(event.target.value),
                            });
                          }}
                        >
                          <option value="unknown">Unknown</option>
                          <option value="yes">Yes (manual)</option>
                          <option value="no">No (manual)</option>
                        </select>
                      </label>

                      <button
                        type="button"
                        className="planner-reset-btn"
                        disabled={disabled || !hasEntry}
                        aria-label={`Reset overrides for ${displayName} (#${id ?? "invalid"})`}
                        onClick={() => {
                          if (id === null) return;
                          onUpdateOverride(id, saveLocal, {
                            excluded: false,
                            retained: false,
                            club: null,
                            association: null,
                          });
                        }}
                      >
                        Reset
                      </button>
                    </div>
                  </li>
                );
              })}
            </ul>
          )}
        </div>
      )}
    </div>
  );
}

export function ScoreBreakdownPanel({
  slotIndex,
  role,
  playerRow,
  playerId,
  returnedScore,
  revisionMatches,
  manualEvidence,
  isManualId,
  clubTrained,
  associationTrained,
  onClose,
}: {
  slotIndex: number;
  role: ScoreSpec | undefined;
  playerRow: Row | undefined;
  playerId: number;
  returnedScore: number | null | undefined;
  revisionMatches: boolean;
  manualEvidence: Evidence | undefined;
  isManualId: boolean;
  clubTrained: boolean | null;
  associationTrained: boolean | null;
  onClose: () => void;
}) {
  const playerName =
    revisionMatches && playerRow && typeof playerRow.Name === "string" && playerRow.Name
      ? playerRow.Name
      : `Player #${playerId}`;

  const breakdown = revisionMatches
    ? computeScoreBreakdown(playerRow, role, returnedScore)
    : null;

  return (
    <div className="planner-breakdown" role="region" aria-label={`Score breakdown for slot ${slotIndex + 1}`}>
      <div className="planner-section-head">
        <div>
          <h3>
            Slot {slotIndex + 1} breakdown · {playerName}
            {role ? ` (${role.position})` : ""}
          </h3>
          <span className="muted">
            Computed from frozen job role weights (never live drafts)
          </span>
        </div>
        <button type="button" onClick={onClose}>
          Close breakdown
        </button>
      </div>

      <div className="planner-breakdown-provenance">
        <span>
          Club-trained: <strong>{formatTrainingLabel(clubTrained)}</strong>{" "}
          {manualEvidence?.manual.club !== null && manualEvidence?.manual.club !== undefined ? (
            <span className="planner-badge planner-badge-manual">Manual override</span>
          ) : (
            isManualId && <span className="planner-badge">Check manual evidence</span>
          )}
        </span>
        <span>
          Assoc.-trained: <strong>{formatTrainingLabel(associationTrained)}</strong>{" "}
          {manualEvidence?.manual.association !== null &&
          manualEvidence?.manual.association !== undefined ? (
            <span className="planner-badge planner-badge-manual">Manual override</span>
          ) : null}
        </span>
      </div>

      {!revisionMatches ? (
        <p className="planner-empty">
          Save revision does not match this job—attribute breakdown is hidden to prevent mixing players across saves.
        </p>
      ) : breakdown && breakdown.ok ? (
        <>
          <p className="planner-note">
            Position familiarity: <strong>{role?.position} {breakdown.familiarity}</strong> (min{" "}
            {role?.min_familiarity}) ·{" "}
            <strong className="planner-verified-sum">
              Verified sum: {breakdown.score.toLocaleString("en-US")} (matches returned score)
            </strong>
          </p>
          <div className="planner-table-wrap">
            <table className="planner-table planner-breakdown-table">
              <thead>
                <tr>
                  <th>Attribute</th>
                  <th className="num">Value</th>
                  <th className="num">Frozen weight</th>
                  <th className="num">Contribution</th>
                </tr>
              </thead>
              <tbody>
                {breakdown.components.map((comp) => (
                  <tr key={comp.attr}>
                    <td>
                      {attrDisplayName(comp.attr)} <code>{comp.attr}</code>
                    </td>
                    <td className="num">{comp.value}</td>
                    <td className={`num ${comp.weight < 0 ? "planner-weight-neg" : ""}`}>
                      {comp.weight}
                    </td>
                    <td className={`num ${comp.contribution < 0 ? "planner-weight-neg" : ""}`}>
                      {comp.contribution > 0 ? `+${comp.contribution}` : comp.contribution}
                    </td>
                  </tr>
                ))}
              </tbody>
            </table>
          </div>
        </>
      ) : (
        <div className="planner-banner planner-banner-error" role="alert">
          <p>{breakdown?.reason ?? "Breakdown unavailable."}</p>
        </div>
      )}
    </div>
  );
}
