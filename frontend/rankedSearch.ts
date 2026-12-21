import { invoke } from "@tauri-apps/api/core";
import type { Row } from "./data";
import {
  indexPlayersById,
  validateSlotRoleSpec,
  type ScoreSpec,
  type SlotDraft,
} from "./planner";

/** Mirrors `src-tauri/src/distributed_search.rs::Mode`. */
export type SearchMode = "auto" | "local" | "distributed";

/** Mirrors `src-tauri/src/ranked_search.rs::Query`. */
export type RankedQuery = {
  revision: string;
  role: ScoreSpec;
  age_under: number | null;
  market_under: number | null;
  weekly_at_most: number | null;
  usd_per_unit_micros: number;
  k: number;
};

/** Mirrors `src-tauri/src/distributed_search.rs::SearchPlan`. */
export type SearchPlan = {
  request_id: string;
  query: RankedQuery;
  mode: SearchMode;
  priority: number;
  deadline_ms: number;
  hedge_ms: number;
};

/** Mirrors `src-tauri/src/ranked_search.rs::Hit`. */
export type RankedHit = {
  id: number;
  score: number;
};

/** Mirrors `src-tauri/src/ranked_search.rs::Ranking`. */
export type Ranking = {
  hits: RankedHit[];
  missing: number[];
  matched: number;
  scanned: number;
  complete: boolean;
};

/** Mirrors `src-tauri/src/distributed_search.rs::SearchOutcome`. */
export type SearchOutcome = {
  ranking: Ranking;
  mode: SearchMode;
  hedges: number;
  workers: string[];
  elapsed_ms: number;
};

/** Mirrors `src-tauri/src/desktop_compute.rs::RankedInput`. */
export type RankedInput = {
  path: string;
  career: string;
  plan: SearchPlan;
  export_all: boolean;
};

/** Mirrors `src-tauri/src/desktop_compute.rs::RankedOutput`. */
export type RankedOutput = {
  outcome: SearchOutcome;
  excluded: number;
};

export type RankedDraft = {
  slot: SlotDraft;
  ageUnder: string;
  marketUnder: string;
  weeklyMax: string;
  k: string;
};

export type BuiltRankedResult =
  | { ok: true; input: RankedInput }
  | { ok: false; error: string; fieldErrors: Record<string, string> };

export const DEFAULT_AGE_UNDER = "23";
export const DEFAULT_MARKET_UNDER = "20000000";
export const DEFAULT_TOP_K = 50;
export const MAX_SEARCH_K = 50_000;
export const DEFAULT_DEADLINE_MS = 30_000;
export const DEFAULT_HEDGE_MS = 1_000;

const MICROS_SCALE = 1_000_000n;
const MAX_SAFE_BIGINT = BigInt(Number.MAX_SAFE_INTEGER);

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

/**
 * Converts a non-negative display currency decimal string directly into
 * display currency minor units (e.g. GBP "20000000" -> 2_000_000_000 pence).
 * Does NOT convert to USD.
 */
export function displayAmountToMinorUnits(raw: string, label = "Amount"): number {
  const trimmed = raw.trim();
  if (!trimmed) {
    throw new Error(`${label} is required.`);
  }
  if (!/^\d+(?:\.\d+)?$/.test(trimmed)) {
    throw new Error(`${label} must be a non-negative decimal number.`);
  }
  const [whole, frac = ""] = trimmed.split(".");
  const digits = BigInt(whole + frac);
  const scale = frac.length;
  const minor =
    scale <= 2
      ? digits * 10n ** BigInt(2 - scale)
      : divRoundHalfEven(digits, 10n ** BigInt(scale - 2));
  if (minor < 0n || minor > MAX_SAFE_BIGINT) {
    throw new Error(`${label} exceeds the supported safe integer range.`);
  }
  return Number(minor);
}

/** Converts a canonical USD whole-unit number from a save row to USD integer cents. */
export function usdUnitsToCents(value: unknown): number | null {
  if (typeof value !== "number" || !Number.isFinite(value)) return null;
  const cents = Math.round(value * 100);
  if (!Number.isSafeInteger(cents)) return null;
  return cents;
}

/** Formats canonical USD whole units into an exact CSV numeric decimal in the target currency. */
function usdUnitsToCsvDisplay(value: unknown, usdPerUnitMicros: number): string {
  const usdCents = usdUnitsToCents(value);
  if (usdCents === null) return "";
  if (!Number.isSafeInteger(usdPerUnitMicros) || usdPerUnitMicros <= 0) return "";
  const displayMinor = divRoundHalfEven(
    BigInt(usdCents) * MICROS_SCALE,
    BigInt(usdPerUnitMicros),
  );
  const negative = displayMinor < 0n;
  const abs = negative ? -displayMinor : displayMinor;
  const whole = abs / 100n;
  const frac = abs % 100n;
  if (frac === 0n) return `${negative ? "-" : ""}${whole.toString()}`;
  const fracText = frac.toString().padStart(2, "0").replace(/0+$/, "");
  return `${negative ? "-" : ""}${whole.toString()}.${fracText}`;
}

export function defaultDmPresetIndex(roles: ScoreSpec[]): number {
  const index = roles.findIndex((spec) => spec.position === "DM");
  return index >= 0 ? index : 0;
}

export function createInitialRankedDraft(roles: ScoreSpec[]): RankedDraft {
  return {
    slot: {
      key: "ranked-role",
      presetIndex: defaultDmPresetIndex(roles),
    },
    ageUnder: DEFAULT_AGE_UNDER,
    marketUnder: DEFAULT_MARKET_UNDER,
    weeklyMax: "",
    k: String(DEFAULT_TOP_K),
  };
}

export function buildRankedInput(params: {
  path: string;
  revision: string;
  career: string;
  requestId: string;
  draft: RankedDraft;
  roles: ScoreSpec[];
  usdPerUnitMicros: number;
  mode: "local" | "distributed";
  clusterConfigured: boolean;
  distributedOptIn: boolean;
}): BuiltRankedResult {
  const fieldErrors: Record<string, string> = {};
  const path = params.path.trim();
  const revision = params.revision.trim();
  const career = params.career.trim();
  const requestId = params.requestId.trim();

  if (!path) {
    return { ok: false, error: "Load a .fm save file before running ranked search.", fieldErrors };
  }
  if (!revision) {
    return {
      ok: false,
      error: "Save revision is missing. Reload the save before running ranked search.",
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
  if (!Number.isSafeInteger(params.usdPerUnitMicros) || params.usdPerUnitMicros <= 0) {
    return { ok: false, error: "Exchange rate must be greater than zero.", fieldErrors };
  }

  if (params.mode === "distributed") {
    if (!params.clusterConfigured) {
      fieldErrors.mode = "Cluster search is not configured (FSS_DATABASE_URL is not set).";
    } else if (!params.distributedOptIn) {
      fieldErrors.optIn =
        "Confirm the distributed data disclosure to opt in before running on the cluster.";
    }
  }

  const validatedRole = validateSlotRoleSpec(params.draft.slot, 0, params.roles);
  Object.assign(fieldErrors, validatedRole.fieldErrors);

  let ageUnder: number | null = null;
  const rawAge = params.draft.ageUnder.trim();
  if (rawAge) {
    if (!/^\d+$/.test(rawAge)) {
      fieldErrors.ageUnder = "Age limit must be a whole number (or blank).";
    } else {
      const parsed = BigInt(rawAge);
      if (parsed < 1n || parsed > 255n) {
        fieldErrors.ageUnder = "Age limit must be between 1 and 255.";
      } else {
        ageUnder = Number(parsed);
      }
    }
  }

  let marketUnder: number | null = null;
  const rawMarket = params.draft.marketUnder.trim();
  if (rawMarket) {
    try {
      marketUnder = displayAmountToMinorUnits(rawMarket, "Market value limit");
    } catch (error) {
      fieldErrors.marketUnder = error instanceof Error ? error.message : String(error);
    }
  }

  let weeklyAtMost: number | null = null;
  const rawWeekly = params.draft.weeklyMax.trim();
  if (rawWeekly) {
    try {
      weeklyAtMost = displayAmountToMinorUnits(rawWeekly, "Weekly wage max");
    } catch (error) {
      fieldErrors.weeklyMax = error instanceof Error ? error.message : String(error);
    }
  }

  let k = DEFAULT_TOP_K;
  const rawK = params.draft.k.trim();
  if (!rawK) {
    fieldErrors.k = `Top K is required (1–${MAX_SEARCH_K.toLocaleString("en-US")}).`;
  } else if (!/^\d+$/.test(rawK)) {
    fieldErrors.k = "Top K must be a whole integer.";
  } else {
    const parsed = BigInt(rawK);
    if (parsed < 1n || parsed > BigInt(MAX_SEARCH_K)) {
      fieldErrors.k = `Top K must be between 1 and ${MAX_SEARCH_K.toLocaleString("en-US")}.`;
    } else {
      k = Number(parsed);
    }
  }

  const firstError = Object.values(fieldErrors)[0];
  if (firstError || !validatedRole.spec) {
    return {
      ok: false,
      error: firstError ?? "Select a valid role preset.",
      fieldErrors,
    };
  }

  return {
    ok: true,
    input: {
      path,
      career,
      plan: {
        request_id: requestId,
        query: {
          revision,
          role: validatedRole.spec,
          age_under: ageUnder,
          market_under: marketUnder,
          weekly_at_most: weeklyAtMost,
          usd_per_unit_micros: params.usdPerUnitMicros,
          k,
        },
        mode: params.mode,
        priority: 0,
        deadline_ms: DEFAULT_DEADLINE_MS,
        hedge_ms: DEFAULT_HEDGE_MS,
      },
      export_all: false,
    },
  };
}

export function buildExportInput(frozen: RankedInput, requestId: string): RankedInput {
  return {
    path: frozen.path,
    career: frozen.career,
    plan: {
      ...frozen.plan,
      request_id: requestId,
      mode: "local",
    },
    export_all: true,
  };
}

export function verifyCompleteExport(
  output: RankedOutput,
): { ok: true } | { ok: false; error: string } {
  const { ranking, mode } = output.outcome;
  if (mode !== "local") {
    return {
      ok: false,
      error: `Expected local full export, but received mode '${mode}'. Export aborted.`,
    };
  }
  if (!ranking.complete || ranking.missing.length > 0) {
    const missingList = ranking.missing.length > 0 ? ranking.missing.join(", ") : "unknown";
    return {
      ok: false,
      error: `Export result is incomplete (missing shard(s): ${missingList}). Export aborted.`,
    };
  }
  if (ranking.hits.length !== ranking.matched) {
    return {
      ok: false,
      error: `Full export is truncated: received ${ranking.hits.length} of ${ranking.matched} matched players. Export aborted.`,
    };
  }
  return { ok: true };
}

function escapeCsvCell(value: unknown): string {
  return `"${String(value ?? "").replaceAll('"', '""')}"`;
}

/**
 * Builds an untruncated RFC 4180 CSV with UTF-8 BOM from ranked hits, joining
 * player details by unique safe UID and preserving unknown values as empty strings.
 */
export function buildRankedCsv(
  hits: RankedHit[],
  players: Row[],
  currencyContext: { currency: string; usdPerUnitMicros: number },
): string {
  const { byId } = indexPlayersById(players);
  const headers = [
    "Rank",
    "UID",
    "Name",
    "Score",
    "Club",
    "Age",
    "Market Value",
    "Weekly Wage",
    "Currency",
  ];
  const lines = [headers.map(escapeCsvCell).join(",")];
  for (let i = 0; i < hits.length; i += 1) {
    const hit = hits[i];
    const row = byId.get(hit.id);
    const name = row && typeof row.Name === "string" ? row.Name : "";
    const club = row && typeof row.Club === "string" ? row.Club : "";
    const age =
      row && typeof row.Age === "number" && Number.isFinite(row.Age) ? String(row.Age) : "";
    const market = row ? usdUnitsToCsvDisplay(row.MarketValue, currencyContext.usdPerUnitMicros) : "";
    const weekly = row ? usdUnitsToCsvDisplay(row.WeeklyWage, currencyContext.usdPerUnitMicros) : "";
    lines.push(
      [
        i + 1,
        hit.id,
        name,
        hit.score,
        club,
        age,
        market,
        weekly,
        currencyContext.currency,
      ]
        .map(escapeCsvCell)
        .join(","),
    );
  }
  return `\uFEFF${lines.join("\r\n")}`;
}

export function isStaleRevisionError(message: string): boolean {
  return /stale revision|changed since the (search|plan)|reload the save/i.test(message);
}

export function clusterConfigured(): Promise<boolean> {
  return invoke<boolean>("cluster_configured");
}

export function rankedSearch(input: RankedInput): Promise<RankedOutput> {
  return invoke<RankedOutput>("ranked_search", { input });
}
