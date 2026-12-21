import { invoke } from "@tauri-apps/api/core";
import type { Row } from "./data";

/** Mirrors `src-tauri/src/scouting.rs::ScoreSpec`. */
export type ScoreSpec = {
  version: number;
  position: string;
  min_familiarity: number;
  weights: Record<string, number>;
};

/** Mirrors `src-tauri/src/recruitment.rs::Training`. */
export type Training = {
  club: boolean | null;
  association: boolean | null;
};

/** Mirrors `src-tauri/src/recruitment.rs::Evidence`. */
export type Evidence = {
  career: string;
  revision: string | null;
  rule: string;
  id: number;
  verified: Training;
  manual: Training;
};

/** Mirrors `src-tauri/src/recruitment.rs::Retained`. */
export type Retained = {
  ids: number[];
  weekly_cents: number | null;
  club_count: number | null;
  association_count: number | null;
};

/** Mirrors `src-tauri/src/recruitment.rs::Request`. */
export type Request = {
  career: string;
  revision: string;
  rule: string;
  roles: ScoreSpec[];
  fee_cap: number;
  weekly_cap: number;
  min_club: number;
  min_association: number;
  retained: Retained;
  excluded: number[];
  evidence: Evidence[];
};

/** Mirrors `src-tauri/src/optimizer.rs::Candidate`. */
export type Candidate = {
  id: number;
  fee_cents: number | null;
  weekly_cents: number | null;
  club_trained: boolean | null;
  association_trained: boolean | null;
  scores: Array<number | null>;
};

/** Mirrors `src-tauri/src/optimizer.rs::Solution`. */
export type Solution = {
  ids: number[];
  score: number;
  fee_cents: number;
  weekly_cents: number;
  club_count: number;
  association_count: number;
};

/** Mirrors `src-tauri/src/optimizer.rs::Progress`. */
export type Progress = {
  best: Solution | null;
  nodes: number;
  pruned: number;
  complete: boolean;
  upper_bound: number | null;
};

/** Mirrors `src-tauri/src/jobs.rs::Status`. */
export type JobStatus =
  | "queued"
  | "running"
  | "paused"
  | "cancelled"
  | "failed"
  | "optimal"
  | "infeasible";

/** Mirrors `src-tauri/src/jobs.rs::JobView`. */
export type JobView = {
  id: number;
  request_id: string;
  status: JobStatus;
  sequence: number;
  progress: Progress;
  elapsed_ms: number;
  error: string | null;
};

/** Mirrors `src-tauri/src/planner.rs::PlanInput`. */
export type PlanInput = {
  path: string;
  request_id: string;
  request: Request;
  priority: number;
  currency: string;
  usd_per_unit_micros: number;
  time_limit_ms: number | null;
};

/** Mirrors `src-tauri/src/planner.rs::PlanDetails`. */
export type PlanDetails = {
  view: JobView;
  request: Request;
  currency: string;
  usd_per_unit_micros: number;
  excluded_counts: Record<string, number>;
  manual_ids: number[];
  selected: Candidate[];
};

export type PlannerAction = "pause" | "resume" | "cancel";

export type SlotDraft = {
  key: string;
  presetIndex: number;
  minFamiliarity?: string;
  weights?: Record<string, string>;
};

export type StoredPlayerOverride = {
  excluded?: true;
  retained?: true;
  club?: boolean;
  association?: boolean;
};

export type OverridePatch = {
  excluded?: boolean;
  retained?: boolean;
  club?: boolean | null;
  association?: boolean | null;
};

export type PlayerIndex = {
  byId: Map<number, Row>;
  ambiguousIds: Set<number>;
  invalidCount: number;
};

export type ScoreComponent = {
  attr: string;
  value: number;
  weight: number;
  contribution: number;
};

export type ScoreBreakdownResult =
  | { ok: true; score: number; familiarity: number; components: ScoreComponent[] }
  | { ok: false; reason: string; computedScore?: number; returnedScore?: number | null };

export type PlannerDraft = {
  rule: string;
  slots: SlotDraft[];
  feeCap: string;
  weeklyCap: string;
  retainedWeekly: string;
  minClub: string;
  minAssociation: string;
  retainedClub: string;
  retainedAssociation: string;
  priority: string;
  timeLimitSec: string;
};

export type DraftHeadroom = {
  remainingWeeklyCents: number | null;
  negativeWeekly: boolean;
  remainingClub: number | null;
  remainingAssociation: number | null;
};

export type BuiltPlanResult =
  | { ok: true; input: PlanInput }
  | { ok: false; error: string; fieldErrors: Record<string, string> };

export const PLANNER_CAREERS_KEY = "foxy-planner-careers-v1";
export const PLANNER_OVERRIDES_KEY = "foxy-planner-overrides-v1";
export const DEFAULT_SLOT_INDICES = [0, 2, 5, 6, 8, 10];
export const DEFAULT_RULE = "UEFA";

/** Exact unique attribute codes supported by Rust `enrich::ATTRS` and `scouting::validate_spec`. */
export const SUPPORTED_ATTRS: readonly string[] = [
  "Consis", "Dirt", "ImpM", "InjP", "Vers", "LF", "RF",
  "Cor", "Cro", "Dri", "Fin", "FT", "FK", "Hea", "LS", "LT", "Mar", "Pas", "PT", "Tac", "Tec",
  "Agg", "Ant", "Bra", "Com", "Con", "Dec", "Det", "Fla", "Lea", "OTB", "Pos", "TW", "Vis", "WR",
  "Acc", "Agi", "Bal", "JR", "NF", "Pac", "Sta", "Str",
  "1v1", "AA", "CoA", "Comm", "Ecc", "Han", "Kic", "Ref", "RO", "TTP", "Thr",
];

const SUPPORTED_ATTR_SET = new Set<string>(SUPPORTED_ATTRS);

const MICROS_SCALE = 1_000_000n;
const USD_CENTS_DIVISOR = 10_000n;
const MAX_SAFE_BIGINT = BigInt(Number.MAX_SAFE_INTEGER);
const MAX_I32 = 2_147_483_647;
const MIN_I32 = -2_147_483_648;

const PRESET_ROLE_NAMES = [
  "Sweeper Keeper",
  "Pressing Left Wing-Back",
  "Ball-Playing Left Centre-Back",
  "Recovering Right Centre-Back",
  "Inverted Pressing Right Full-Back",
  "Pressing Single Pivot",
  "Box-to-Box Pressing Midfielder",
  "Creative Pressing Mezzala",
  "Inside Forward Left",
  "Direct Pressing Winger Right",
  "Pressing Forward",
];

const EXCLUSION_LABELS: Record<string, string> = {
  malformed: "Malformed rows",
  retained: "Retained squad",
  my_club: "Already at your club",
  excluded: "Excluded manually",
  missing_fee: "Missing estimated fee",
  missing_wage: "Missing weekly wage",
  no_eligible_role: "No eligible role / attribute",
};

const sessionCareerTokens = new Map<string, string>();
let slotCounter = 0;

function nextSlotKey(): string {
  slotCounter += 1;
  return `slot-${slotCounter}`;
}

export function newRequestId(): string {
  return crypto.randomUUID();
}

export function currencySymbol(currency: string): string {
  if (currency === "USD") return "$";
  if (currency === "GBP") return "£";
  if (currency === "EUR") return "€";
  return `${currency} `;
}

function divRoundHalfEven(num: bigint, den: bigint): bigint {
  const negative = (num < 0n) !== (den < 0n);
  const absNum = num < 0n ? -num : num;
  const absDen = den < 0n ? -den : den;
  const quotient = absNum / absDen;
  const remainder = absNum % absDen;
  const twice = remainder * 2n;
  let rounded = quotient;
  if (twice > absDen || (twice === absDen && quotient % 2n === 1n)) {
    rounded = quotient + 1n;
  }
  return negative ? -rounded : rounded;
}

function numberToPlainDecimal(value: number): string {
  if (!Number.isFinite(value) || value <= 0) {
    throw new Error("Exchange rate must be a finite number greater than zero.");
  }
  const raw = String(value);
  if (!/[eE]/.test(raw)) return raw;
  const [mantissa, expText] = raw.split(/[eE]/);
  const exp = Number(expText);
  const [whole, frac = ""] = mantissa.split(".");
  const digits = whole + frac;
  const point = whole.length + exp;
  if (point <= 0) return `0.${"0".repeat(-point)}${digits}`;
  if (point >= digits.length) return `${digits}${"0".repeat(point - digits.length)}`;
  return `${digits.slice(0, point)}.${digits.slice(point)}`;
}

function parseNonNegativeDecimal(raw: string, label: string): { digits: bigint; scale: number } {
  const trimmed = raw.trim();
  if (!trimmed) {
    throw new Error(`${label} is required.`);
  }
  if (!/^\d+(?:\.\d+)?$/.test(trimmed)) {
    throw new Error(`${label} must be a non-negative decimal number.`);
  }
  const [whole, frac = ""] = trimmed.split(".");
  return {
    digits: BigInt(whole + frac),
    scale: frac.length,
  };
}

/** Converts USD per currency unit into exact integer micros (`1_000_000` = 1.0 USD). */
export function usdPerUnitToMicros(rate: number | string): number {
  const text = typeof rate === "number" ? numberToPlainDecimal(rate) : rate.trim();
  const { digits, scale } = parseNonNegativeDecimal(text, "Exchange rate");
  if (digits === 0n) {
    throw new Error("Exchange rate must be greater than zero.");
  }
  let micros: bigint;
  if (scale <= 6) {
    micros = digits * 10n ** BigInt(6 - scale);
  } else {
    micros = divRoundHalfEven(digits, 10n ** BigInt(scale - 6));
  }
  if (micros <= 0n) {
    throw new Error("Exchange rate is too small to represent in integer micros.");
  }
  if (micros > MAX_SAFE_BIGINT) {
    throw new Error("Exchange rate exceeds the supported safe integer range.");
  }
  return Number(micros);
}

/** Converts a non-negative display currency decimal string directly into canonical USD cents. */
export function currencyAmountToUsdCents(raw: string, usdPerUnitMicros: number): number {
  if (!Number.isSafeInteger(usdPerUnitMicros) || usdPerUnitMicros <= 0) {
    throw new Error("Pinned exchange rate micros must be a positive safe integer.");
  }
  const { digits, scale } = parseNonNegativeDecimal(raw, "Amount");
  const num = digits * BigInt(usdPerUnitMicros);
  const den = USD_CENTS_DIVISOR * 10n ** BigInt(scale);
  const cents = divRoundHalfEven(num, den);
  if (cents < 0n || cents > MAX_SAFE_BIGINT) {
    throw new Error("Converted USD amount exceeds the supported safe integer range.");
  }
  return Number(cents);
}

export function formatUsdMicrosRate(currency: string, usdPerUnitMicros: number): string {
  const whole = Math.floor(usdPerUnitMicros / 1_000_000);
  const frac = String(usdPerUnitMicros % 1_000_000)
    .padStart(6, "0")
    .replace(/0+$/, "");
  const formatted = frac ? `${whole}.${frac}` : String(whole);
  return `1 ${currency} = $${formatted}`;
}

function addGrouping(intText: string): string {
  return intText.replace(/\B(?=(\d{3})+(?!\d))/g, ",");
}

/** Formats canonical USD cents in the frozen job currency using integer micros math. */
export function formatMoneyFromUsdCents(
  cents: number | null,
  currency: string,
  usdPerUnitMicros: number,
): string {
  if (cents === null || !Number.isFinite(cents)) return "—";
  if (!Number.isSafeInteger(usdPerUnitMicros) || usdPerUnitMicros <= 0) return "—";
  const roundedUsdCents = BigInt(Math.round(cents));
  const displayCents = divRoundHalfEven(roundedUsdCents * MICROS_SCALE, BigInt(usdPerUnitMicros));
  const negative = displayCents < 0n;
  const abs = negative ? -displayCents : displayCents;
  const whole = abs / 100n;
  const frac = abs % 100n;
  const sym = currencySymbol(currency);
  const body =
    frac === 0n
      ? addGrouping(whole.toString())
      : `${addGrouping(whole.toString())}.${frac.toString().padStart(2, "0")}`;
  return `${negative ? "-" : ""}${sym}${body}`;
}

export function formatDurationMs(ms: number): string {
  if (!Number.isFinite(ms) || ms < 0) return "—";
  if (ms < 1000) return `${Math.round(ms)}ms`;
  const seconds = ms / 1000;
  if (seconds < 60) return `${seconds.toFixed(1)}s`;
  const minutes = Math.floor(seconds / 60);
  const rem = Math.round(seconds % 60);
  return `${minutes}m ${String(rem).padStart(2, "0")}s`;
}

function parseCareerMap(raw: string | null): Record<string, string> {
  if (!raw) return {};
  try {
    const parsed = JSON.parse(raw);
    if (!parsed || typeof parsed !== "object" || Array.isArray(parsed)) return {};
    const out: Record<string, string> = {};
    for (const [k, v] of Object.entries(parsed)) {
      if (typeof v === "string" && v.trim() && v !== k) {
        out[k] = v;
      }
    }
    return out;
  } catch {
    return {};
  }
}

/**
 * Returns a persistent random career token for an explicitly loaded save path.
 * Never returns the raw save path as the career identifier.
 */
export function careerTokenForPath(
  path: string,
  storage?: Pick<Storage, "getItem" | "setItem">,
): string {
  const key = path.trim();
  const target = storage ?? (typeof localStorage !== "undefined" ? localStorage : undefined);
  if (target) {
    try {
      const map = parseCareerMap(target.getItem(PLANNER_CAREERS_KEY));
      const existing = map[key];
      if (existing && existing !== key) {
        sessionCareerTokens.set(key, existing);
        return existing;
      }
      const token = `career-${crypto.randomUUID()}`;
      map[key] = token;
      target.setItem(PLANNER_CAREERS_KEY, JSON.stringify(map));
      sessionCareerTokens.set(key, token);
      return token;
    } catch {
      // Fall back to a random session-only token without ever returning raw path.
    }
  }
  const existing = sessionCareerTokens.get(key);
  if (existing && existing !== key) return existing;
  const token = `career-${crypto.randomUUID()}`;
  sessionCareerTokens.set(key, token);
  return token;
}

export function presetRoleLabel(index: number, spec: ScoreSpec | undefined): string {
  if (!spec) return `Preset ${index + 1}`;
  const title = PRESET_ROLE_NAMES[index];
  return title ? `${spec.position} — ${title}` : `${spec.position} (Preset ${index + 1})`;
}

export function createInitialSlots(roles: ScoreSpec[]): SlotDraft[] {
  if (!roles.length) return [];
  const indices =
    roles.length >= 11
      ? DEFAULT_SLOT_INDICES
      : roles.slice(0, Math.min(6, roles.length)).map((_, i) => i);
  return indices.map((presetIndex) => ({
    key: nextSlotKey(),
    presetIndex,
  }));
}

export function makeSlot(presetIndex: number): SlotDraft {
  return { key: nextSlotKey(), presetIndex };
}

export function resetSlotForPreset(slot: SlotDraft, presetIndex: number): SlotDraft {
  return { key: slot.key, presetIndex };
}

export function slotHasOverrides(slot: SlotDraft): boolean {
  return slot.minFamiliarity !== undefined || slot.weights !== undefined;
}

export function isSafePlayerId(value: unknown): value is number {
  return typeof value === "number" && Number.isSafeInteger(value) && value > 0;
}

export function indexPlayersById(players: Row[]): PlayerIndex {
  const counts = new Map<number, number>();
  const firstRow = new Map<number, Row>();
  let invalidCount = 0;

  for (const row of players) {
    const uid = row?.UID;
    if (!isSafePlayerId(uid)) {
      invalidCount += 1;
      continue;
    }
    const next = (counts.get(uid) ?? 0) + 1;
    counts.set(uid, next);
    if (next === 1) {
      firstRow.set(uid, row);
    }
  }

  const byId = new Map<number, Row>();
  const ambiguousIds = new Set<number>();
  for (const [id, count] of counts.entries()) {
    if (count === 1) {
      byId.set(id, firstRow.get(id)!);
    } else {
      ambiguousIds.add(id);
    }
  }

  return { byId, ambiguousIds, invalidCount };
}

export function overrideScopeKey(params: {
  career: string;
  rule: string;
  revision: string;
  id: number;
  saveLocal: boolean | null | undefined;
}): string {
  const career = params.career.trim();
  const rule = params.rule.trim();
  const revToken = params.saveLocal === false ? "stable" : ["rev", params.revision.trim()];
  return JSON.stringify([career, rule, revToken, params.id]);
}

function isValidOverrideEntry(value: unknown): value is StoredPlayerOverride {
  if (!value || typeof value !== "object" || Array.isArray(value)) return false;
  const obj = value as Record<string, unknown>;
  const hasAny =
    obj.excluded === true ||
    obj.retained === true ||
    typeof obj.club === "boolean" ||
    typeof obj.association === "boolean";
  return hasAny;
}

function normalizeOverrideEntry(value: Record<string, unknown>): StoredPlayerOverride | null {
  const entry: StoredPlayerOverride = {};
  // Mutual exclusion: retained takes precedence if a corrupt record ever set both.
  if (value.retained === true) {
    entry.retained = true;
  } else if (value.excluded === true) {
    entry.excluded = true;
  }
  if (typeof value.club === "boolean") {
    entry.club = value.club;
  }
  if (typeof value.association === "boolean") {
    entry.association = value.association;
  }
  return isValidOverrideEntry(entry) ? entry : null;
}

export function readStoredOverrides(
  storage?: Pick<Storage, "getItem">,
): Record<string, StoredPlayerOverride> {
  const target = storage ?? (typeof localStorage !== "undefined" ? localStorage : undefined);
  if (!target) return {};
  try {
    const raw = target.getItem(PLANNER_OVERRIDES_KEY);
    if (!raw) return {};
    const parsed = JSON.parse(raw);
    if (!parsed || typeof parsed !== "object" || Array.isArray(parsed)) return {};
    const out: Record<string, StoredPlayerOverride> = {};
    for (const [key, value] of Object.entries(parsed)) {
      if (!value || typeof value !== "object" || Array.isArray(value)) continue;
      // Validate JSON array key shape so corrupt keys never pollute state.
      let keyParts: unknown;
      try {
        keyParts = JSON.parse(key);
      } catch {
        continue;
      }
      if (!Array.isArray(keyParts) || keyParts.length !== 4) continue;
      if (typeof keyParts[0] !== "string" || !keyParts[0].trim()) continue;
      if (typeof keyParts[1] !== "string" || !keyParts[1].trim()) continue;
      if (!isSafePlayerId(keyParts[3])) continue;
      const revOk =
        keyParts[2] === "stable" ||
        (Array.isArray(keyParts[2]) &&
          keyParts[2].length === 2 &&
          keyParts[2][0] === "rev" &&
          typeof keyParts[2][1] === "string" &&
          keyParts[2][1].trim().length > 0);
      if (!revOk) continue;

      const normalized = normalizeOverrideEntry(value as Record<string, unknown>);
      if (normalized) {
        out[key] = normalized;
      }
    }
    return out;
  } catch {
    return {};
  }
}

export function getPlayerOverride(
  map: Record<string, StoredPlayerOverride>,
  params: {
    career: string;
    rule: string;
    revision: string;
    id: number;
    saveLocal: boolean | null | undefined;
  },
): StoredPlayerOverride | undefined {
  if (!params.career.trim() || !params.rule.trim() || !isSafePlayerId(params.id)) {
    return undefined;
  }
  if (params.saveLocal !== false && !params.revision.trim()) {
    return undefined;
  }
  return map[overrideScopeKey(params)];
}

export function writeStoredOverride(params: {
  career: string;
  rule: string;
  revision: string;
  id: number;
  saveLocal: boolean | null | undefined;
  patch: OverridePatch;
  storage?: Pick<Storage, "getItem" | "setItem" | "removeItem">;
}): Record<string, StoredPlayerOverride> {
  const target = params.storage ?? (typeof localStorage !== "undefined" ? localStorage : undefined);
  const current = readStoredOverrides(target);
  const career = params.career.trim();
  const rule = params.rule.trim();
  if (!career || !rule || !isSafePlayerId(params.id)) return current;
  if (params.saveLocal !== false && !params.revision.trim()) return current;

  const key = overrideScopeKey(params);
  const nextEntry: StoredPlayerOverride = { ...(current[key] ?? {}) };

  if (params.patch.excluded !== undefined) {
    if (params.patch.excluded) {
      nextEntry.excluded = true;
      delete nextEntry.retained;
    } else {
      delete nextEntry.excluded;
    }
  }
  if (params.patch.retained !== undefined) {
    if (params.patch.retained) {
      nextEntry.retained = true;
      delete nextEntry.excluded;
    } else {
      delete nextEntry.retained;
    }
  }
  if (params.patch.club !== undefined) {
    if (params.patch.club === null) {
      delete nextEntry.club;
    } else {
      nextEntry.club = params.patch.club;
    }
  }
  if (params.patch.association !== undefined) {
    if (params.patch.association === null) {
      delete nextEntry.association;
    } else {
      nextEntry.association = params.patch.association;
    }
  }

  const nextMap = { ...current };
  if (isValidOverrideEntry(nextEntry)) {
    nextMap[key] = nextEntry;
  } else {
    delete nextMap[key];
  }

  if (target) {
    try {
      if (Object.keys(nextMap).length === 0) {
        target.removeItem(PLANNER_OVERRIDES_KEY);
      } else {
        target.setItem(PLANNER_OVERRIDES_KEY, JSON.stringify(nextMap));
      }
    } catch {
      // Best-effort local persistence; keep returning updated in-memory map.
    }
  }
  return nextMap;
}

export function resolveScopedOverrides(params: {
  map: Record<string, StoredPlayerOverride>;
  career: string;
  rule: string;
  revision: string;
  players: Row[];
}): { excluded: number[]; retainedIds: number[]; evidence: Evidence[] } {
  const career = params.career.trim();
  const rule = params.rule.trim();
  const revision = params.revision.trim();
  if (!career || !rule) {
    return { excluded: [], retainedIds: [], evidence: [] };
  }

  const { byId } = indexPlayersById(params.players);
  const excluded: number[] = [];
  const retainedIds: number[] = [];
  const evidence: Evidence[] = [];

  for (const [id, row] of byId.entries()) {
    const saveLocal = row.uid_is_save_local;
    if (saveLocal !== false && !revision) continue;
    const entry = params.map[overrideScopeKey({ career, rule, revision, id, saveLocal })];
    if (!entry) continue;

    if (entry.retained === true) {
      retainedIds.push(id);
    } else if (entry.excluded === true) {
      excluded.push(id);
    }

    const manualClub = typeof entry.club === "boolean" ? entry.club : null;
    const manualAssoc = typeof entry.association === "boolean" ? entry.association : null;
    if (manualClub !== null || manualAssoc !== null) {
      evidence.push({
        career,
        revision: saveLocal === false ? null : revision,
        rule,
        id,
        verified: { club: null, association: null },
        manual: { club: manualClub, association: manualAssoc },
      });
    }
  }

  excluded.sort((a, b) => a - b);
  retainedIds.sort((a, b) => a - b);
  evidence.sort((a, b) => a.id - b.id);
  return { excluded, retainedIds, evidence };
}

export function computeScoreBreakdown(
  row: Row | undefined,
  role: ScoreSpec | undefined,
  returnedScore: number | null | undefined,
): ScoreBreakdownResult {
  if (!row || !role) {
    return { ok: false, reason: "Missing player row or frozen role specification." };
  }
  if (typeof returnedScore !== "number" || !Number.isFinite(returnedScore)) {
    return { ok: false, reason: "Returned slot score is unavailable.", returnedScore };
  }
  const fam = row[`Pos_${role.position}`];
  if (typeof fam !== "number" || !Number.isInteger(fam) || fam < 0 || fam > 20) {
    return {
      ok: false,
      reason: `Position familiarity for ${role.position} is missing or invalid.`,
      returnedScore,
    };
  }
  if (fam < role.min_familiarity) {
    return {
      ok: false,
      reason: `${role.position} familiarity ${fam} is below required minimum ${role.min_familiarity}.`,
      returnedScore,
    };
  }

  let sum = 0;
  const components: ScoreComponent[] = [];
  for (const [attr, weight] of Object.entries(role.weights)) {
    if (weight === 0) continue;
    if (!SUPPORTED_ATTR_SET.has(attr)) {
      return {
        ok: false,
        reason: `Unsupported attribute code '${attr}' in frozen role spec.`,
        returnedScore,
      };
    }
    const val = row[attr];
    if (typeof val !== "number" || !Number.isInteger(val) || val < 0 || val > 20) {
      return {
        ok: false,
        reason: `Player attribute '${attr}' is missing or invalid.`,
        returnedScore,
      };
    }
    const contribution = val * weight;
    sum += contribution;
    components.push({ attr, value: val, weight, contribution });
  }

  components.sort(
    (a, b) => Math.abs(b.contribution) - Math.abs(a.contribution) || a.attr.localeCompare(b.attr),
  );

  if (sum !== returnedScore) {
    return {
      ok: false,
      reason: `Computed breakdown sum (${sum}) does not match returned score (${returnedScore}).`,
      computedScore: sum,
      returnedScore,
    };
  }

  return { ok: true, score: sum, familiarity: fam, components };
}

function parseNonNegativeInt(raw: string, label: string): number {
  const trimmed = raw.trim();
  if (!trimmed) throw new Error(`${label} is required.`);
  if (!/^\d+$/.test(trimmed)) throw new Error(`${label} must be a whole non-negative number.`);
  const value = BigInt(trimmed);
  if (value > MAX_SAFE_BIGINT) {
    throw new Error(`${label} exceeds the supported safe integer range.`);
  }
  return Number(value);
}

function parseOptionalNonNegativeInt(raw: string, label: string): number | null {
  if (!raw.trim()) return null;
  return parseNonNegativeInt(raw, label);
}

function parseOptionalUsdCents(raw: string, usdPerUnitMicros: number): number | null {
  if (!raw.trim()) return null;
  try {
    return currencyAmountToUsdCents(raw, usdPerUnitMicros);
  } catch {
    return null;
  }
}

export function computeHeadroom(draft: PlannerDraft, usdPerUnitMicros: number): DraftHeadroom {
  let remainingWeeklyCents: number | null = null;
  let negativeWeekly = false;
  const weeklyCapCents = parseOptionalUsdCents(draft.weeklyCap, usdPerUnitMicros);
  const retainedWeeklyCents = parseOptionalUsdCents(draft.retainedWeekly, usdPerUnitMicros);
  if (weeklyCapCents !== null && retainedWeeklyCents !== null) {
    remainingWeeklyCents = weeklyCapCents - retainedWeeklyCents;
    negativeWeekly = remainingWeeklyCents < 0;
  }

  let remainingClub: number | null = null;
  let remainingAssociation: number | null = null;
  try {
    const minClub = parseOptionalNonNegativeInt(draft.minClub, "Min club-trained");
    const retClub = parseOptionalNonNegativeInt(draft.retainedClub, "Retained club-trained");
    if (minClub !== null && retClub !== null) {
      remainingClub = Math.max(0, minClub - retClub);
    }
  } catch {
    remainingClub = null;
  }
  try {
    const minAssoc = parseOptionalNonNegativeInt(draft.minAssociation, "Min association-trained");
    const retAssoc = parseOptionalNonNegativeInt(
      draft.retainedAssociation,
      "Retained association-trained",
    );
    if (minAssoc !== null && retAssoc !== null) {
      remainingAssociation = Math.max(0, minAssoc - retAssoc);
    }
  } catch {
    remainingAssociation = null;
  }

  return {
    remainingWeeklyCents,
    negativeWeekly,
    remainingClub,
    remainingAssociation,
  };
}

function parseSignedIntInRange(
  raw: string,
  min: number,
  max: number,
  label: string,
): number {
  const trimmed = raw.trim();
  if (!trimmed) throw new Error(`${label} is required.`);
  if (!/^-?\d+$/.test(trimmed)) throw new Error(`${label} must be a whole integer.`);
  const parsed = BigInt(trimmed);
  if (parsed < BigInt(min) || parsed > BigInt(max)) {
    throw new Error(`${label} must be an integer between ${min} and ${max}.`);
  }
  return Number(parsed);
}

/** Validates one role slot draft against `roles` without submitting a plan. */
export function validateSlotRoleSpec(
  slot: SlotDraft,
  slotIndex: number,
  roles: ScoreSpec[],
): { spec?: ScoreSpec; fieldErrors: Record<string, string> } {
  const fieldErrors: Record<string, string> = {};
  const spec = roles[slot.presetIndex];
  if (!spec) {
    fieldErrors.slots = "Every slot must use a valid role preset.";
    return { fieldErrors };
  }

  let minFamiliarity = spec.min_familiarity;
  if (slot.minFamiliarity !== undefined) {
    try {
      minFamiliarity = parseSignedIntInRange(
        slot.minFamiliarity,
        1,
        20,
        `Slot ${slotIndex + 1} min familiarity`,
      );
    } catch (error) {
      fieldErrors[`slot-${slotIndex}-familiarity`] =
        error instanceof Error ? error.message : String(error);
    }
  }

  const copiedWeights: Record<string, number> = {};
  if (slot.weights !== undefined) {
    let hasNonzero = false;
    for (const [attr, rawWeight] of Object.entries(slot.weights)) {
      if (!SUPPORTED_ATTR_SET.has(attr)) {
        fieldErrors[`slot-${slotIndex}-attr-${attr}`] =
          `Slot ${slotIndex + 1} uses unsupported attribute '${attr}'.`;
        continue;
      }
      try {
        const parsedWeight = parseSignedIntInRange(
          rawWeight,
          -100,
          100,
          `Slot ${slotIndex + 1} weight for ${attr}`,
        );
        copiedWeights[attr] = parsedWeight;
        if (parsedWeight !== 0) {
          hasNonzero = true;
        }
      } catch (error) {
        fieldErrors[`slot-${slotIndex}-weight-${attr}`] =
          error instanceof Error ? error.message : String(error);
      }
    }
    if (!hasNonzero && Object.keys(fieldErrors).every((k) => !k.startsWith(`slot-${slotIndex}-`) || k === `slot-${slotIndex}-familiarity`)) {
      fieldErrors[`slot-${slotIndex}-weights`] =
        `Slot ${slotIndex + 1} must have at least one nonzero attribute weight.`;
    }
  } else {
    for (const [attr, weight] of Object.entries(spec.weights)) {
      copiedWeights[attr] = weight;
    }
  }

  return {
    spec: {
      version: spec.version,
      position: spec.position,
      min_familiarity: minFamiliarity,
      weights: copiedWeights,
    },
    fieldErrors,
  };
}

export function buildPlanInput(params: {
  path: string;
  revision: string;
  career: string;
  requestId: string;
  draft: PlannerDraft;
  roles: ScoreSpec[];
  currency: string;
  usdPerUnitMicros: number;
  players?: Row[];
  overrides?: Record<string, StoredPlayerOverride>;
  excluded?: number[];
  retainedIds?: number[];
  evidence?: Evidence[];
}): BuiltPlanResult {
  const fieldErrors: Record<string, string> = {};
  const path = params.path.trim();
  const revision = params.revision.trim();
  const career = params.career.trim();
  const requestId = params.requestId.trim();
  const rule = params.draft.rule.trim();
  const currency = params.currency.trim();

  if (!path) {
    return { ok: false, error: "Load a .fm save file before submitting a plan.", fieldErrors };
  }
  if (!revision) {
    return {
      ok: false,
      error: "Save revision is missing. Reload the save before submitting a plan.",
      fieldErrors,
    };
  }
  if (!career || career === path) {
    return {
      ok: false,
      error: "A valid career token is required (cannot use the raw save path).",
      fieldErrors,
    };
  }
  if (!requestId) {
    return { ok: false, error: "Request ID is required.", fieldErrors };
  }
  if (!currency) {
    return { ok: false, error: "Currency is required.", fieldErrors };
  }
  if (!Number.isSafeInteger(params.usdPerUnitMicros) || params.usdPerUnitMicros <= 0) {
    return { ok: false, error: "Exchange rate must be greater than zero.", fieldErrors };
  }
  if (!rule) fieldErrors.rule = "Competition rule is required.";
  if (!params.draft.slots.length) fieldErrors.slots = "Add at least one target slot.";

  const selectedRoles: ScoreSpec[] = [];
  for (let i = 0; i < params.draft.slots.length; i += 1) {
    const validated = validateSlotRoleSpec(params.draft.slots[i], i, params.roles);
    if (!validated.spec) {
      fieldErrors.slots = validated.fieldErrors.slots ?? "Every slot must use a valid role preset.";
      break;
    }
    const entries = Object.entries(validated.fieldErrors);
    for (const [k, msg] of entries) {
      fieldErrors[k] = msg;
      fieldErrors.slots ??= msg;
    }
    selectedRoles.push(validated.spec);
  }

  let feeCap = 0;
  try {
    feeCap = currencyAmountToUsdCents(params.draft.feeCap, params.usdPerUnitMicros);
  } catch (error) {
    fieldErrors.feeCap =
      error instanceof Error ? error.message.replace(/^Amount/, "Transfer budget") : String(error);
  }

  let weeklyCap = 0;
  let hasWeeklyCap = false;
  try {
    weeklyCap = currencyAmountToUsdCents(params.draft.weeklyCap, params.usdPerUnitMicros);
    hasWeeklyCap = true;
  } catch (error) {
    fieldErrors.weeklyCap =
      error instanceof Error
        ? error.message.replace(/^Amount/, "Total weekly wage cap")
        : String(error);
  }

  let retainedWeekly = 0;
  let hasRetainedWeekly = false;
  try {
    retainedWeekly = currencyAmountToUsdCents(params.draft.retainedWeekly, params.usdPerUnitMicros);
    hasRetainedWeekly = true;
  } catch (error) {
    fieldErrors.retainedWeekly =
      error instanceof Error
        ? error.message.replace(/^Amount/, "Retained weekly payroll")
        : String(error);
  }

  if (hasWeeklyCap && hasRetainedWeekly && retainedWeekly > weeklyCap) {
    fieldErrors.retainedWeekly =
      "Retained weekly payroll exceeds total weekly wage cap (negative headroom).";
  }

  let minClub = 0;
  try {
    minClub = parseNonNegativeInt(params.draft.minClub, "Min club-trained");
  } catch (error) {
    fieldErrors.minClub = error instanceof Error ? error.message : String(error);
  }

  let minAssociation = 0;
  try {
    minAssociation = parseNonNegativeInt(params.draft.minAssociation, "Min association-trained");
  } catch (error) {
    fieldErrors.minAssociation = error instanceof Error ? error.message : String(error);
  }

  let retainedClub = 0;
  try {
    retainedClub = parseNonNegativeInt(params.draft.retainedClub, "Retained club-trained");
  } catch (error) {
    fieldErrors.retainedClub = error instanceof Error ? error.message : String(error);
  }

  let retainedAssociation = 0;
  try {
    retainedAssociation = parseNonNegativeInt(
      params.draft.retainedAssociation,
      "Retained association-trained",
    );
  } catch (error) {
    fieldErrors.retainedAssociation = error instanceof Error ? error.message : String(error);
  }

  let priority = 0;
  const rawPriority = params.draft.priority.trim();
  if (rawPriority) {
    if (!/^-?\d+$/.test(rawPriority)) {
      fieldErrors.priority = "Priority must be a whole integer.";
    } else {
      const parsed = BigInt(rawPriority);
      if (parsed < BigInt(MIN_I32) || parsed > BigInt(MAX_I32)) {
        fieldErrors.priority = "Priority is outside the supported 32-bit integer range.";
      } else {
        priority = Number(parsed);
      }
    }
  }

  let timeLimitMs: number | null = null;
  const rawTime = params.draft.timeLimitSec.trim();
  if (rawTime) {
    try {
      const { digits, scale } = parseNonNegativeDecimal(rawTime, "Time limit");
      if (digits === 0n) {
        fieldErrors.timeLimitSec = "Time limit must be greater than zero seconds (or blank).";
      } else {
        const ms =
          scale <= 3
            ? digits * 10n ** BigInt(3 - scale)
            : divRoundHalfEven(digits, 10n ** BigInt(scale - 3));
        if (ms <= 0n || ms > MAX_SAFE_BIGINT) {
          fieldErrors.timeLimitSec = "Time limit is outside the supported range.";
        } else {
          timeLimitMs = Number(ms);
        }
      }
    } catch (error) {
      fieldErrors.timeLimitSec = error instanceof Error ? error.message : String(error);
    }
  }

  const playerIndex = params.players ? indexPlayersById(params.players) : null;
  let excluded: number[] = [];
  let retainedIds: number[] = [];
  let evidence: Evidence[] = [];

  const hasExplicitEligibility =
    params.excluded !== undefined || params.retainedIds !== undefined || params.evidence !== undefined;

  if (!hasExplicitEligibility && params.overrides && params.players && rule) {
    const resolved = resolveScopedOverrides({
      map: params.overrides,
      career,
      rule,
      revision,
      players: params.players,
    });
    excluded = resolved.excluded;
    retainedIds = resolved.retainedIds;
    evidence = resolved.evidence;
  } else if (hasExplicitEligibility) {
    const excludedSet = new Set<number>();
    const retainedSet = new Set<number>();

    for (const id of params.excluded ?? []) {
      if (!isSafePlayerId(id)) {
        fieldErrors.eligibility = "Excluded player IDs must be positive safe integers.";
        break;
      }
      if (playerIndex?.ambiguousIds.has(id)) {
        fieldErrors.eligibility = `Player ID ${id} is ambiguous in the loaded save and cannot be excluded.`;
        break;
      }
      if (playerIndex && !playerIndex.byId.has(id)) continue;
      excludedSet.add(id);
    }

    for (const id of params.retainedIds ?? []) {
      if (!isSafePlayerId(id)) {
        fieldErrors.eligibility ??= "Retained player IDs must be positive safe integers.";
        break;
      }
      if (playerIndex?.ambiguousIds.has(id)) {
        fieldErrors.eligibility ??= `Player ID ${id} is ambiguous in the loaded save and cannot be marked retained.`;
        break;
      }
      if (playerIndex && !playerIndex.byId.has(id)) continue;
      retainedSet.add(id);
    }

    for (const id of excludedSet) {
      if (retainedSet.has(id)) {
        fieldErrors.eligibility ??= `Player ID ${id} cannot be both excluded and retained.`;
        break;
      }
    }

    const evidenceById = new Map<number, Evidence>();
    for (const item of params.evidence ?? []) {
      if (!isSafePlayerId(item.id)) {
        fieldErrors.eligibility ??= "Evidence player IDs must be positive safe integers.";
        break;
      }
      if (playerIndex?.ambiguousIds.has(item.id)) {
        fieldErrors.eligibility ??= `Player ID ${item.id} is ambiguous in the loaded save and cannot receive training overrides.`;
        break;
      }
      const row = playerIndex ? playerIndex.byId.get(item.id) : undefined;
      if (playerIndex && !row) continue;

      const manualClub = typeof item.manual.club === "boolean" ? item.manual.club : null;
      const manualAssoc =
        typeof item.manual.association === "boolean" ? item.manual.association : null;
      if (manualClub === null && manualAssoc === null) continue;

      const effectiveRevision = row
        ? row.uid_is_save_local === false
          ? null
          : revision
        : item.revision;
      evidenceById.set(item.id, {
        career,
        revision: effectiveRevision,
        rule,
        id: item.id,
        verified: { club: null, association: null },
        manual: { club: manualClub, association: manualAssoc },
      });
    }

    excluded = [...excludedSet].sort((a, b) => a - b);
    retainedIds = [...retainedSet].sort((a, b) => a - b);
    evidence = [...evidenceById.values()].sort((a, b) => a.id - b.id);
  }

  const firstError = Object.values(fieldErrors)[0];
  if (firstError) {
    return { ok: false, error: firstError, fieldErrors };
  }

  return {
    ok: true,
    input: {
      path,
      request_id: requestId,
      request: {
        career,
        revision,
        rule,
        roles: selectedRoles,
        fee_cap: feeCap,
        weekly_cap: weeklyCap,
        min_club: minClub,
        min_association: minAssociation,
        retained: {
          ids: retainedIds,
          weekly_cents: retainedWeekly,
          club_count: retainedClub,
          association_count: retainedAssociation,
        },
        excluded,
        evidence,
      },
      priority,
      currency,
      usd_per_unit_micros: params.usdPerUnitMicros,
      time_limit_ms: timeLimitMs,
    },
  };
}

export function isJobActive(status: JobStatus): boolean {
  return status === "queued" || status === "running";
}

export function isJobTerminal(status: JobStatus): boolean {
  return (
    status === "cancelled" ||
    status === "failed" ||
    status === "optimal" ||
    status === "infeasible"
  );
}

export function exclusionLabel(key: string): string {
  return EXCLUSION_LABELS[key] || key.replaceAll("_", " ");
}

export function gapSummary(view: JobView): { gapText: string; provenance: string } {
  const { best, upper_bound: upper, complete } = view.progress;
  if (view.status === "optimal" || (complete && best !== null)) {
    return { gapText: "0 (proven)", provenance: "Proven optimal" };
  }
  if (view.status === "infeasible" || (complete && best === null)) {
    return { gapText: "—", provenance: "Proven infeasible" };
  }
  if (view.status === "failed") {
    return { gapText: "—", provenance: "Failed before completion" };
  }
  if (best !== null && upper !== null) {
    const gap = Math.max(0, upper - best.score);
    const pct = upper !== 0 ? ` (${((gap / Math.abs(upper)) * 100).toFixed(1)}%)` : "";
    const statusNote =
      view.status === "cancelled"
        ? "Partial incumbent (cancelled, not proven optimal)"
        : view.status === "paused"
          ? "Partial incumbent (paused, not proven optimal)"
          : "Partial incumbent (not proven optimal)";
    return { gapText: `${gap.toLocaleString("en-US")}${pct}`, provenance: statusNote };
  }
  if (best !== null) {
    return {
      gapText: "Unknown",
      provenance:
        view.status === "cancelled"
          ? "Partial incumbent (cancelled, not proven optimal)"
          : "Partial incumbent (not proven optimal)",
    };
  }
  return {
    gapText: "—",
    provenance: view.status === "cancelled" ? "Cancelled without a feasible plan" : "No feasible incumbent yet",
  };
}

export function plannerRoles(): Promise<ScoreSpec[]> {
  return invoke<ScoreSpec[]>("planner_roles");
}

export function plannerSubmit(input: PlanInput): Promise<JobView> {
  return invoke<JobView>("planner_submit", { input });
}

export function plannerList(): Promise<JobView[]> {
  return invoke<JobView[]>("planner_list");
}

export function plannerGet(id: number): Promise<JobView> {
  return invoke<JobView>("planner_get", { id });
}

export function plannerDetails(id: number): Promise<PlanDetails> {
  return invoke<PlanDetails>("planner_details", { id });
}

export function plannerControl(id: number, action: PlannerAction): Promise<JobView> {
  return invoke<JobView>("planner_control", { id, action });
}
