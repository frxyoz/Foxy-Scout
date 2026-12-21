import { describe, expect, it } from "vitest";
import type { ScoreSpec } from "./planner";
import {
  DEFAULT_DEADLINE_MS,
  DEFAULT_HEDGE_MS,
  DEFAULT_TOP_K,
  MAX_SEARCH_K,
  buildExportInput,
  buildRankedCsv,
  buildRankedInput,
  createInitialRankedDraft,
  defaultDmPresetIndex,
  displayAmountToMinorUnits,
  isStaleRevisionError,
  verifyCompleteExport,
  type RankedInput,
  type RankedOutput,
} from "./rankedSearch.ts";

function sampleRoles(): ScoreSpec[] {
  const positions = ["GK", "DL", "DC", "DC", "DR", "DM", "MC", "MC", "AML", "AMR", "ST"];
  return positions.map((position) => ({
    version: 1,
    position,
    min_familiarity: 15,
    weights: { WR: 16, Sta: 14, TW: 14 },
  }));
}

describe("rankedSearch defaults and minor-unit conversion", () => {
  it("selects high press 4-3-3 DM preset and initializes default draft", () => {
    const roles = sampleRoles();
    expect(defaultDmPresetIndex(roles)).toBe(5);
    const draft = createInitialRankedDraft(roles);
    expect(draft.slot.presetIndex).toBe(5);
    expect(draft.ageUnder).toBe("23");
    expect(draft.marketUnder).toBe("20000000");
    expect(draft.weeklyMax).toBe("");
    expect(draft.k).toBe("50");
    expect(DEFAULT_TOP_K).toBe(50);
    expect(MAX_SEARCH_K).toBe(50_000);
    expect(DEFAULT_DEADLINE_MS).toBe(30_000);
    expect(DEFAULT_HEDGE_MS).toBe(1_000);
  });

  it("converts display currency amounts to integer minor units without converting to USD", () => {
    expect(displayAmountToMinorUnits("20000000")).toBe(2_000_000_000);
    expect(displayAmountToMinorUnits("50000")).toBe(5_000_000);
    expect(displayAmountToMinorUnits("19.99")).toBe(1_999);
    expect(displayAmountToMinorUnits("19.9")).toBe(1_990);
    expect(displayAmountToMinorUnits("0")).toBe(0);
    expect(displayAmountToMinorUnits("0.005")).toBe(0);
    expect(displayAmountToMinorUnits("0.015")).toBe(2);
    expect(() => displayAmountToMinorUnits("")).toThrow();
    expect(() => displayAmountToMinorUnits("-100")).toThrow();
    expect(() => displayAmountToMinorUnits("1e6")).toThrow();
    expect(() => displayAmountToMinorUnits("abc")).toThrow();
    expect(() => displayAmountToMinorUnits("999999999999999")).toThrow();
  });
});

describe("buildRankedInput contract", () => {
  it("builds GBP 20M threshold as 2000000000 minor units with pinned micros in local mode by default", () => {
    const roles = sampleRoles();
    const draft = {
      ...createInitialRankedDraft(roles),
      weeklyMax: "75000",
    };
    const built = buildRankedInput({
      path: "/saves/test.fm",
      revision: "rev-abc-123",
      career: "career-token-1",
      requestId: "11111111-1111-4111-8111-111111111111",
      draft,
      roles,
      usdPerUnitMicros: 1_250_000,
      mode: "local",
      clusterConfigured: false,
      distributedOptIn: false,
    });
    expect(built.ok).toBe(true);
    if (!built.ok) return;
    expect(built.input).toEqual({
      path: "/saves/test.fm",
      career: "career-token-1",
      plan: {
        request_id: "11111111-1111-4111-8111-111111111111",
        query: {
          revision: "rev-abc-123",
          role: roles[5],
          age_under: 23,
          market_under: 2_000_000_000,
          weekly_at_most: 7_500_000,
          usd_per_unit_micros: 1_250_000,
          k: 50,
        },
        mode: "local",
        priority: 0,
        deadline_ms: 30_000,
        hedge_ms: 1_000,
      },
      export_all: false,
    });
  });

  it("supports blank optional filters and custom signed weights", () => {
    const roles = sampleRoles();
    const original = structuredClone(roles);
    const draft = {
      ...createInitialRankedDraft(roles),
      ageUnder: "",
      marketUnder: "",
      weeklyMax: "",
      k: "50000",
      slot: {
        key: "custom-dm",
        presetIndex: 5,
        minFamiliarity: "12",
        weights: { WR: "-20", Sta: "35", Pas: "0" },
      },
    };
    const built = buildRankedInput({
      path: "/saves/test.fm",
      revision: "rev-1",
      career: "career-1",
      requestId: "req-1",
      draft,
      roles,
      usdPerUnitMicros: 1_112_700,
      mode: "local",
      clusterConfigured: false,
      distributedOptIn: false,
    });
    expect(built.ok).toBe(true);
    if (!built.ok) return;
    expect(built.input.plan.query.age_under).toBeNull();
    expect(built.input.plan.query.market_under).toBeNull();
    expect(built.input.plan.query.weekly_at_most).toBeNull();
    expect(built.input.plan.query.k).toBe(50_000);
    expect(built.input.plan.query.role).toEqual({
      version: 1,
      position: "DM",
      min_familiarity: 12,
      weights: { WR: -20, Sta: 35, Pas: 0 },
    });
    expect(roles).toEqual(original);
  });

  it("enforces explicit cluster configuration and opt-in without silent fallback", () => {
    const roles = sampleRoles();
    const draft = createInitialRankedDraft(roles);
    const unconfigured = buildRankedInput({
      path: "/saves/test.fm",
      revision: "rev-1",
      career: "career-1",
      requestId: "req-2",
      draft,
      roles,
      usdPerUnitMicros: 1_250_000,
      mode: "distributed",
      clusterConfigured: false,
      distributedOptIn: true,
    });
    expect(unconfigured.ok).toBe(false);
    if (!unconfigured.ok) {
      expect(unconfigured.fieldErrors.mode).toMatch(/not configured/i);
    }

    const noOptIn = buildRankedInput({
      path: "/saves/test.fm",
      revision: "rev-1",
      career: "career-1",
      requestId: "req-3",
      draft,
      roles,
      usdPerUnitMicros: 1_250_000,
      mode: "distributed",
      clusterConfigured: true,
      distributedOptIn: false,
    });
    expect(noOptIn.ok).toBe(false);
    if (!noOptIn.ok) {
      expect(noOptIn.fieldErrors.optIn).toMatch(/opt in|disclosure|confirm/i);
    }

    const allowed = buildRankedInput({
      path: "/saves/test.fm",
      revision: "rev-1",
      career: "career-1",
      requestId: "req-4",
      draft,
      roles,
      usdPerUnitMicros: 1_250_000,
      mode: "distributed",
      clusterConfigured: true,
      distributedOptIn: true,
    });
    expect(allowed.ok).toBe(true);
    if (allowed.ok) {
      expect(allowed.input.plan.mode).toBe("distributed");
      expect(allowed.input.export_all).toBe(false);
    }
  });

  it("rejects invalid k, age, money, weights, raw path career, and zero rate", () => {
    const roles = sampleRoles();
    const base = createInitialRankedDraft(roles);
    const cases: Array<{ label: string; override: Partial<typeof base>; errKey: string }> = [
      { label: "k=0", override: { k: "0" }, errKey: "k" },
      { label: "k=50001", override: { k: "50001" }, errKey: "k" },
      { label: "blank k", override: { k: "" }, errKey: "k" },
      { label: "fractional k", override: { k: "10.5" }, errKey: "k" },
      { label: "age 0", override: { ageUnder: "0" }, errKey: "ageUnder" },
      { label: "age 256", override: { ageUnder: "256" }, errKey: "ageUnder" },
      { label: "bad market", override: { marketUnder: "-5" }, errKey: "marketUnder" },
      { label: "bad weekly", override: { weeklyMax: "abc" }, errKey: "weeklyMax" },
      {
        label: "weight out of range",
        override: { slot: { key: "s", presetIndex: 5, weights: { WR: "101" } } },
        errKey: "slot-0-weight-WR",
      },
      {
        label: "all zero weights",
        override: { slot: { key: "s", presetIndex: 5, weights: { WR: "0" } } },
        errKey: "slot-0-weights",
      },
      {
        label: "unsupported attr",
        override: { slot: { key: "s", presetIndex: 5, weights: { Prof: "10" } } },
        errKey: "slot-0-attr-Prof",
      },
      {
        label: "familiarity out of range",
        override: { slot: { key: "s", presetIndex: 5, minFamiliarity: "21" } },
        errKey: "slot-0-familiarity",
      },
    ];
    for (const tc of cases) {
      const result = buildRankedInput({
        path: "/saves/test.fm",
        revision: "rev-1",
        career: "career-1",
        requestId: "req-err",
        draft: { ...base, ...tc.override },
        roles,
        usdPerUnitMicros: 1_250_000,
        mode: "local",
        clusterConfigured: false,
        distributedOptIn: false,
      });
      expect(result.ok, tc.label).toBe(false);
      if (!result.ok) {
        expect(result.fieldErrors[tc.errKey], tc.label).toBeTruthy();
      }
    }

    const rawPathCareer = buildRankedInput({
      path: "/saves/test.fm",
      revision: "rev-1",
      career: "/saves/test.fm",
      requestId: "req-err",
      draft: base,
      roles,
      usdPerUnitMicros: 1_250_000,
      mode: "local",
      clusterConfigured: false,
      distributedOptIn: false,
    });
    expect(rawPathCareer.ok).toBe(false);
  });
});

describe("rankedSearch full export and CSV escaping", () => {
  const frozenInput: RankedInput = {
    path: "/saves/test.fm",
    career: "career-1",
    plan: {
      request_id: "orig-req",
      query: {
        revision: "rev-1",
        role: { version: 1, position: "DM", min_familiarity: 15, weights: { WR: 16, Sta: 14 } },
        age_under: 23,
        market_under: 2_000_000_000,
        weekly_at_most: 5_000_000,
        usd_per_unit_micros: 1_250_000,
        k: 2,
      },
      mode: "distributed",
      priority: 0,
      deadline_ms: 30_000,
      hedge_ms: 1_000,
    },
    export_all: false,
  };

  it("reruns frozen query in local mode with export_all=true and a fresh request id", () => {
    const exp = buildExportInput(frozenInput, "export-req-99");
    expect(exp.path).toBe(frozenInput.path);
    expect(exp.career).toBe(frozenInput.career);
    expect(exp.export_all).toBe(true);
    expect(exp.plan.mode).toBe("local");
    expect(exp.plan.request_id).toBe("export-req-99");
    expect(exp.plan.query).toEqual(frozenInput.plan.query);
  });

  it("rejects partial or non-local export results", () => {
    const complete: RankedOutput = {
      outcome: {
        ranking: { hits: [{ id: 1, score: 100 }], missing: [], matched: 1, scanned: 10, complete: true },
        mode: "local",
        hedges: 0,
        workers: [],
        elapsed_ms: 12,
      },
      excluded: 0,
    };
    expect(verifyCompleteExport(complete).ok).toBe(true);

    const partial: RankedOutput = {
      ...complete,
      outcome: {
        ...complete.outcome,
        ranking: { ...complete.outcome.ranking, complete: false, missing: [3, 7] },
      },
    };
    const partialCheck = verifyCompleteExport(partial);
    expect(partialCheck.ok).toBe(false);
    if (!partialCheck.ok) {
      expect(partialCheck.error).toMatch(/3, 7/);
    }

    const distributed: RankedOutput = {
      ...complete,
      outcome: { ...complete.outcome, mode: "distributed" },
    };
    expect(verifyCompleteExport(distributed).ok).toBe(false);

    const truncated: RankedOutput = {
      ...complete,
      outcome: {
        ...complete.outcome,
        ranking: { ...complete.outcome.ranking, matched: 2 },
      },
    };
    const truncatedCheck = verifyCompleteExport(truncated);
    expect(truncatedCheck.ok).toBe(false);
    if (!truncatedCheck.ok) expect(truncatedCheck.error).toMatch(/truncated/i);
  });

  it("builds untruncated RFC 4180 CSV with score, currency, unknown preservation, and frozen rate", () => {
    const hits = [
      { id: 101, score: 520 },
      { id: 102, score: 480 },
      { id: 103, score: 410 }, // beyond k=2
    ];
    const rows = [
      { UID: 101, Name: 'Alice, "Ace"', Club: "North FC", Age: 21, MarketValue: 12_500_000, WeeklyWage: 50_000 },
      { UID: 102, Name: "Bob\nTwo", Club: "South, FC", Age: 20, MarketValue: 0, WeeklyWage: null },
      { UID: 103, Name: "Cara", Club: null, Age: 19, MarketValue: null, WeeklyWage: 0 },
    ];
    const content = buildRankedCsv(hits, rows, {
      currency: "GBP",
      usdPerUnitMicros: 1_250_000,
    });
    expect(content.startsWith("\uFEFF")).toBe(true);
    const body = content.slice(1);
    const lines = body.split("\r\n");
    expect(lines[0]).toBe('"Rank","UID","Name","Score","Club","Age","Market Value","Weekly Wage","Currency"');
    // Alice: $12,500,000 / 1.25 = £10,000,000; $50,000 / 1.25 = £40,000
    expect(lines[1]).toBe('"1","101","Alice, ""Ace""","520","North FC","21","10000000","40000","GBP"');
    // Bob: 0 stays "0", null stays ""
    expect(lines[2]).toBe('"2","102","Bob\nTwo","480","South, FC","20","0","","GBP"');
    // Cara (beyond k=2): included!
    expect(lines[3]).toBe('"3","103","Cara","410","","19","","0","GBP"');
  });

  it("recognizes stale revision errors", () => {
    expect(
      isStaleRevisionError("This save has changed since the search was prepared (stale revision). Reload the save and try again."),
    ).toBe(true);
    expect(isStaleRevisionError("Unable to connect to the local cluster database.")).toBe(false);
  });
});
