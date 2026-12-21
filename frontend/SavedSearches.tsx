import { Select } from "./Select";
import { useEffect, useId, useState } from "react";
import { ColumnRule, Filters, defaults, overview } from "./data";
import "./savedSearches.css";

export type StaffFilters = {
  search: string; age: [number, number]; nations: string[];
  attr: string; min: number; sort: string; columnRules: ColumnRule[];
  roles: string[]; preferredRoles: string[];
};
type SearchSort = { key: string; asc: boolean } | null;
export type SearchConfiguration =
  | { mode: "Players"; filters: Filters; sort: SearchSort; group: string; columns: string[]; currency: string; rate: number }
  | { mode: "Staff"; filters: StaffFilters; sort: SearchSort; group: string; currency: string; rate: number };
export interface SavedSearchesProps {
  mode: "Players" | "Staff";
  configuration: SearchConfiguration;
  disabled: boolean;
  managedClub?: string;
  onLoad: (configuration: SearchConfiguration) => void;
}
type Entry = { id: string; name: string; configuration: SearchConfiguration; builtIn?: boolean };
export function youthSearch(currency: string, rate: number): Entry {
  return { id: "builtin-youth-before-pro", name: "Youth prospects before professional terms", builtIn: true,
    configuration: { mode: "Players", filters: { ...structuredClone(defaults), age: [15, 16], pa: [150, 200], sort: "PA",
      columnRules: [{ column: "ContractType", operator: "eq", value: "Youth" },
        { column: "ProfessionalContractSigned", operator: "boolean", value: "false_or_unknown" }] },
      sort: { key: "PA", asc: false }, group: "Overview", columns: [...overview], currency, rate } };
}
export function myClubSearch(currency: string, rate: number): Entry {
  return { id: "builtin-my-club", name: "My club", builtIn: true,
    configuration: { mode: "Players", filters: { ...structuredClone(defaults), age: [0, 100],
      columnRules: [{ column: "MyClub", operator: "boolean", value: "true" }] },
      sort: { key: "CA", asc: false }, group: "Overview", columns: [...overview], currency, rate } };
}
const removedLoanColumns = new Set(["SuggestedLoanFee", "SuggestedWeeklyLoanFee"]);
const storageKey = "foxy-saved-searches-v1";
const isObject = (value: unknown): value is Record<string, unknown> => !!value && typeof value === "object" && !Array.isArray(value);
const isText = (value: unknown): value is string => typeof value === "string" && value.length <= 1000;
const isNumber = (value: unknown): value is number => typeof value === "number" && Number.isFinite(value);
const isTexts = (value: unknown): value is string[] => Array.isArray(value) && value.length <= 1000 && value.every(isText);
const isRange = (value: unknown): value is [number, number] => Array.isArray(value) && value.length === 2 && value.every(isNumber) && value[0] <= value[1];

// Copy only configuration fields, even when local storage contains unrelated data.
function parseConfiguration(value: unknown): SearchConfiguration | null {
  if (!isObject(value) || !isObject(value.filters)) return null;
  const f = value.filters;
  if ((value.mode !== "Players" && value.mode !== "Staff") || !isText(value.group)
    || typeof value.currency !== "string" || !["EUR", "USD", "GBP"].includes(value.currency) || !isNumber(value.rate) || value.rate <= 0 || value.rate > 10000) return null;
  if (value.sort !== null && (!isObject(value.sort) || !isText(value.sort.key) || typeof value.sort.asc !== "boolean")) return null;
  if (!isText(f.search) || !isText(f.sort) || !isRange(f.age) || !isTexts(f.nations) || !isNumber(f.min)
    || !Array.isArray(f.columnRules) || f.columnRules.length > 200 || !f.columnRules.every(rule => isObject(rule)
      && isText(rule.column) && isText(rule.operator) && isText(rule.value))) return null;
  const shared = {
    search: f.search, sort: removedLoanColumns.has(f.sort) ? "CA" : f.sort, age: [...f.age] as [number, number], nations: [...f.nations], min: f.min,
    columnRules: f.columnRules.filter(rule => !removedLoanColumns.has(rule.column)).map(rule => ({ column: rule.column, operator: rule.operator, value: rule.value })) as ColumnRule[],
  };
  const common = { group: value.group, currency: String(value.currency), rate: value.rate,
    sort: value.sort === null || removedLoanColumns.has(String(value.sort.key)) ? null : { key: value.sort.key as string, asc: value.sort.asc as boolean } };
  if (value.mode === "Staff") {
    if (!isText(f.attr) || (f.roles !== undefined && !isTexts(f.roles)) || (f.preferredRoles !== undefined && !isTexts(f.preferredRoles))) return null;
    return { ...common, mode: "Staff", filters: { ...shared, attr: f.attr, roles: (f.roles as string[] | undefined)?.slice() || [], preferredRoles: (f.preferredRoles as string[] | undefined)?.slice() || [] } };
  }
  if (!isText(f.club) || !isRange(f.ca) || !isRange(f.pa) || !isRange(f.rating) || !isRange(f.potential)
    || !isTexts(f.positions) || !isNumber(f.max) || !isText(f.basis) || !isText(f.scenario)
    || !isText(f.contract) || !isText(f.listing) || !isTexts(value.columns)) return null;
  if ((f.contractFrom !== undefined && !isText(f.contractFrom)) || (f.contractTo !== undefined && !isText(f.contractTo))) return null;
  return { ...common, mode: "Players", columns: value.columns.filter(column => !removedLoanColumns.has(column)), filters: {
    ...shared, club: f.club, ca: [...f.ca], pa: [...f.pa], rating: [...f.rating], potential: [...f.potential],
    positions: [...f.positions], min: removedLoanColumns.has(f.basis) ? 0 : shared.min, max: removedLoanColumns.has(f.basis) ? 0 : f.max, basis: removedLoanColumns.has(f.basis) ? defaults.basis : f.basis, scenario: f.scenario, contract: f.contract, contractFrom: f.contractFrom || "", contractTo: f.contractTo || "", listing: f.listing,
  } };
}

function readEntries(): { entries: Entry[]; message: string } {
  try {
    const raw = localStorage.getItem(storageKey);
    if (!raw) return { entries: [], message: "" };
    const value: unknown = JSON.parse(raw);
    if (!Array.isArray(value)) throw new Error("Invalid saved searches");
    const entries: Entry[] = [];
    for (const item of value) {
      if (!isObject(item) || !isText(item.id) || !item.id || !isText(item.name) || !item.name.trim() || item.name.trim().length > 80) continue;
      const configuration = parseConfiguration(item.configuration);
      if (!configuration || entries.some(entry => entry.id === item.id || (entry.configuration.mode === configuration.mode && entry.name.toLowerCase() === String(item.name).trim().toLowerCase()))) continue;
      entries.push({ id: item.id, name: item.name.trim(), configuration });
    }
    return { entries, message: entries.length < value.length ? "Some unreadable saved searches were skipped." : "" };
  } catch {
    return { entries: [], message: "Saved searches could not be read. Saving a new search will replace unreadable saved searches." };
  }
}

function SearchIcon({ action }: { action: "save" | "load" | "update" | "rename" | "delete" }) {
  return <svg aria-hidden="true" width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="1.7" strokeLinecap="round" strokeLinejoin="round">
    {action === "save" ? <><path d="M19 21H5a2 2 0 0 1-2-2V5a2 2 0 0 1 2-2h12l4 4v12a2 2 0 0 1-2 2Z"/><path d="M7 3v6h10V3M7 21v-8h10v8"/></>
      : action === "load" ? <><path d="M12 3v12m-5-5 5 5 5-5M4 15v5h16v-5"/></>
      : action === "update" ? <><path d="M20 7v5h-5M4 17v-5h5"/><path d="M6 7a7 7 0 0 1 12-1l2 3M4 15l2 3a7 7 0 0 0 12-1"/></>
      : action === "rename" ? <><path d="m14 5 5 5M4 20l5-1L21 7a2 2 0 0 0-5-5L4 14v6Z"/></>
      : <><path d="M3 6h18M9 6V3h6v3M5 6l1 15h12l1-15M10 10v7m4-7v7"/></>}
  </svg>;
}

export function SavedSearches({ mode, configuration, disabled, managedClub, onLoad }: SavedSearchesProps) {
  const id = useId();
  const [initial] = useState(readEntries);
  const [entries, setEntries] = useState(initial.entries);
  const [message, setMessage] = useState(initial.message);
  const [name, setName] = useState("");
  const [nameError, setNameError] = useState("");
  const [selectedId, setSelectedId] = useState("");
  const options = [...(mode === "Players" ? [myClubSearch(configuration.currency, configuration.rate), youthSearch(configuration.currency, configuration.rate)] : []), ...entries.filter(entry => entry.configuration.mode === mode)];
  const selected = options.find(entry => entry.id === selectedId);
  useEffect(() => { setName(""); setNameError(""); setSelectedId(""); }, [mode]);

  function persist(next: Entry[], notice: string): boolean {
    try {
      localStorage.setItem(storageKey, JSON.stringify(next));
      setEntries(next); setNameError(""); setMessage(notice); return true;
    } catch {
      setMessage("Could not save changes. Local storage may be full or unavailable."); return false;
    }
  }
  function validName(exceptId?: string): string | null {
    const trimmed = name.trim();
    if (!trimmed || trimmed.length > 80) { setMessage(""); setNameError("Enter a search name with 1–80 characters."); return null; }
    if (options.some(entry => entry.id !== exceptId && entry.name.toLowerCase() === trimmed.toLowerCase())) {
      setMessage("");
      setNameError("That name is already saved. Choose another name or use Update search."); return null;
    }
    setNameError("");
    return trimmed;
  }
  function currentConfiguration(): SearchConfiguration | null {
    const parsed = parseConfiguration(configuration);
    if (disabled || !parsed || parsed.mode !== mode) { setMessage("Correct the current filters before saving this search."); return null; }
    return structuredClone(parsed);
  }
  function save() {
    const nextName = validName();
    if (!nextName) return;
    const config = currentConfiguration();
    if (!config) return;
    const entry: Entry = { id: crypto.randomUUID(), name: nextName, configuration: config };
    if (persist([...entries, entry], `Saved “${nextName}”.`)) { setSelectedId(entry.id); setName(nextName); }
  }

  function load(entry: Entry) {
    onLoad(structuredClone(entry.configuration));
    setMessage(`Loaded “${entry.name}”.`);
  }

  return <details className="saved-searches" open>
    <summary>Saved searches{options.length > 0 ? ` (${options.length})` : ""}</summary>
    <div className="saved-searches-content">
      <p className="filter-hint">{options.length ? "Choose a search to apply its filters." : "Name your current filters to save a search."}</p>
      {options.length > 0 && <>
        <label htmlFor={`${id}-saved`}>Saved searches</label>
        <Select id={`${id}-saved`} value={selected?.id || ""} onChange={event => {
          const entry = options.find(entry => entry.id === event.target.value);
          setSelectedId(entry?.id || ""); setName(entry?.name || ""); setNameError("");
          if (entry) load(entry); else setMessage("");
        }}><option value="">Choose a search to apply…</option>{options.map(entry => <option key={entry.id} value={entry.id}>{entry.name}</option>)}</Select>
      </>}
      {selected?.id === "builtin-my-club" && <p className="filter-hint">{managedClub ? `Current club: ${managedClub}. This search follows the human manager’s club in the loaded save.` : "No current club detected for a single employed human manager. Load an employed manager’s save to use this search. Multiple human managers cannot be resolved automatically."}</p>}
      {selected?.id === "builtin-youth-before-pro" && <p className="filter-hint">Built-in: ages 15–16, PA 150+, youth terms and no decoded signed professional contract, highest PA first. Check Approach to Sign in FM for eligibility and any compensation. Change filters and save under a new name to customize.</p>}
      <label htmlFor={`${id}-name`}>Search name</label>
      <div className="saved-search-name">
        <input id={`${id}-name`} type="text" maxLength={80} value={name} aria-invalid={!!nameError} aria-describedby={nameError ? `${id}-name-error` : undefined} placeholder="e.g. Young prospects"
          onChange={event => { setName(event.target.value); setNameError(""); }} onKeyDown={event => {
            if (event.key === "Enter") { event.preventDefault(); if (!disabled) save(); }
          }} />
        <button type="button" className="saved-search-save" aria-label="Save search" title="Save current filters as a new search" disabled={disabled || !name.trim()} onClick={save}><SearchIcon action="save"/><span>Save</span></button>
      </div>
      {nameError && <p id={`${id}-name-error`} className="filter-error" role="alert">{nameError}</p>}
      {selected && <>
        <div className="saved-search-actions" role="group" aria-label="Saved search actions">
          <button type="button" aria-label="Load search" title="Reload saved filters" disabled={!selected} onClick={() => {
            if (selected) load(selected);
          }}><SearchIcon action="load"/></button>
          <button type="button" aria-label="Update search" disabled={!selected || selected.builtIn || disabled} title="Update search with the current filters" onClick={() => {
            if (!selected || selected.builtIn) return;
            const config = currentConfiguration();
            if (config) persist(entries.map(entry => entry.id === selected.id ? { ...entry, configuration: config } : entry), `Updated “${selected.name}”.`);
          }}><SearchIcon action="update"/></button>
          <button type="button" aria-label="Rename search" title="Rename search using the entered name" disabled={!selected || selected.builtIn || !name.trim() || name.trim() === selected.name} onClick={() => {
            if (!selected || selected.builtIn) return;
            const nextName = validName(selected.id);
            if (nextName && persist(entries.map(entry => entry.id === selected.id ? { ...entry, name: nextName } : entry), `Renamed to “${nextName}”.`)) setName(nextName);
          }}><SearchIcon action="rename"/></button>
          <button type="button" className="saved-search-delete" aria-label="Delete search" title="Delete saved search" disabled={!selected || selected.builtIn} onClick={() => {
            if (selected && !selected.builtIn && persist(entries.filter(entry => entry.id !== selected.id), `Deleted “${selected.name}”.`)) { setSelectedId(""); setName(""); setNameError(""); }
          }}><SearchIcon action="delete"/></button>
        </div>
      </>}
      {disabled && <p className="filter-hint">Complete the current filters to save or update a search.</p>}
      <p className="saved-search-status" role="status" aria-live="polite" aria-atomic="true">{message}</p>
    </div>
  </details>;
}
