import { describe, it, expect } from "vitest";
import { readClusterHistory, saveClusterHistory } from "./clusterPlanner";
import {
  PLANNER_CAREERS_KEY,
  PLANNER_OVERRIDES_KEY,
  SUPPORTED_ATTRS,
  buildPlanInput,
  careerTokenForPath,
  computeHeadroom,
  computeScoreBreakdown,
  createInitialSlots,
  currencyAmountToUsdCents,
  formatMoneyFromUsdCents,
  indexPlayersById,
  newRequestId,
  readStoredOverrides,
  resetSlotForPreset,
  resolveScopedOverrides,
  usdPerUnitToMicros,
  writeStoredOverride,
  type PlannerDraft,
  type ScoreSpec,
} from "./planner";

function sampleRoles(): ScoreSpec[] {
  const positions = ["GK", "DL", "DC", "DC", "DR", "DM", "MC", "MC", "AML", "AMR", "ST"];
  return positions.map((position) => ({
    version: 1,
    position,
    min_familiarity: 15,
    weights: { WR: 16, Sta: 14 },
  }));
}

function makeStorage(initial: Record<string, string> = {}) {
  const map = new Map(Object.entries(initial));
  return {
    getItem: (key: string) => map.get(key) ?? null,
    setItem: (key: string, value: string) => {
      map.set(key, value);
    },
    removeItem: (key: string) => {
      map.delete(key);
    },
    dump: () => Object.fromEntries(map),
  };
}

describe("cluster planner history", () => {
  it("stores bounded job context by career without a raw path or player list", () => {
    const storage = makeStorage();
    const entry = { id: "planner-00000000-0000-4000-8000-000000000001", revision: "rev-1", rule: "UEFA", roles: ["GK"], currency: "GBP", usdPerUnitMicros: 1250000 };
    saveClusterHistory("career-a", Array.from({ length: 25 }, () => entry), storage);
    expect(readClusterHistory("career-a", storage)).toHaveLength(20);
    expect(readClusterHistory("career-b", storage)).toEqual([]);
    expect(JSON.stringify(storage.dump())).not.toContain("/saves/");
  });
  it("ignores malformed history", () => {
    const storage = makeStorage({ "foxy-cluster-planner-v1:career-a": "[{\"id\":\"bad\"}]" });
    expect(readClusterHistory("career-a", storage)).toEqual([]);
  });
});

function validDraft(roles: ScoreSpec[]): PlannerDraft {
  return {
    rule: "UEFA",
    slots: createInitialSlots(roles),
    feeCap: "150000000",
    weeklyCap: "1000000",
    retainedWeekly: "800000",
    minClub: "4",
    minAssociation: "8",
    retainedClub: "2",
    retainedAssociation: "6",
    priority: "0",
    timeLimitSec: "30",
  };
}

describe("planner fixed-point money conversion", () => {
  it("converts exchange rates to exact integer micros without float drift", () => {
    expect(usdPerUnitToMicros(1)).toBe(1_000_000);
    expect(usdPerUnitToMicros(1.25)).toBe(1_250_000);
    expect(usdPerUnitToMicros("1.1127")).toBe(1_112_700);
    expect(usdPerUnitToMicros("1.1234565")).toBe(1_123_456);
    expect(usdPerUnitToMicros("1.1234575")).toBe(1_123_458);
    expect(() => usdPerUnitToMicros(0)).toThrow();
    expect(() => usdPerUnitToMicros(-1.25)).toThrow();
    expect(() => usdPerUnitToMicros("abc")).toThrow();
    expect(() => usdPerUnitToMicros(Number.NaN)).toThrow();
    expect(() => usdPerUnitToMicros("0.0000001")).toThrow();
  });

  it("converts decimal currency amounts to canonical USD cents using integer micros", () => {
    expect(currencyAmountToUsdCents("150000000", 1_250_000)).toBe(18_750_000_000);
    expect(currencyAmountToUsdCents("1000000", 1_250_000)).toBe(125_000_000);
    expect(currencyAmountToUsdCents("800000", 1_250_000)).toBe(100_000_000);
    expect(currencyAmountToUsdCents("0", 1_112_700)).toBe(0);
    expect(currencyAmountToUsdCents("19.99", 1_112_700)).toBe(2_224);
    expect(currencyAmountToUsdCents("0.005", 1_000_000)).toBe(0);
    expect(currencyAmountToUsdCents("0.015", 1_000_000)).toBe(2);
    expect(currencyAmountToUsdCents("0.025", 1_000_000)).toBe(2);
    expect(() => currencyAmountToUsdCents("", 1_000_000)).toThrow();
    expect(() => currencyAmountToUsdCents("-1", 1_000_000)).toThrow();
    expect(() => currencyAmountToUsdCents("1e6", 1_000_000)).toThrow();
    expect(() => currencyAmountToUsdCents("999999999999999999", 1_250_000)).toThrow();
  });

  it("formats frozen USD cents back into the job's currency", () => {
    expect(formatMoneyFromUsdCents(18_750_000_000, "GBP", 1_250_000)).toBe("£150,000,000");
    expect(formatMoneyFromUsdCents(25_000_000, "GBP", 1_250_000)).toBe("£200,000");
    expect(formatMoneyFromUsdCents(12_345_678, "USD", 1_000_000)).toBe("$123,456.78");
    expect(formatMoneyFromUsdCents(null, "EUR", 1_112_700)).toBe("—");
  });
});

describe("planner career tokens and request builder", () => {
  it("generates persistent random career tokens isolated by save path", () => {
    const storage = makeStorage();
    const a1 = careerTokenForPath("/saves/career-a.fm", storage);
    const a2 = careerTokenForPath("/saves/career-a.fm", storage);
    const b1 = careerTokenForPath("/saves/career-b.fm", storage);
    expect(a1).toBe(a2);
    expect(a1).not.toBe("/saves/career-a.fm");
    expect(b1).not.toBe(a1);
    expect(b1).not.toBe("/saves/career-b.fm");
    expect(JSON.parse(storage.dump()[PLANNER_CAREERS_KEY])["/saves/career-a.fm"]).toBe(a1);
    expect(newRequestId()).toMatch(/^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i);
  });

  it("falls back safely when storage is corrupt or unavailable without using raw path", () => {
    const corrupt = makeStorage({ [PLANNER_CAREERS_KEY]: "{bad-json" });
    const token = careerTokenForPath("/saves/only.fm", corrupt);
    expect(token).not.toBe("/saves/only.fm");
    expect(token.length).toBeGreaterThan(8);

    const throwing = {
      getItem: () => {
        throw new Error("denied");
      },
      setItem: () => {
        throw new Error("denied");
      },
    };
    const fallback1 = careerTokenForPath("/saves/private.fm", throwing);
    const fallback2 = careerTokenForPath("/saves/private.fm", throwing);
    expect(fallback1).toBe(fallback2);
    expect(fallback1).not.toBe("/saves/private.fm");
  });

  it("builds a valid PlanInput matching Rust serde shape and computes headroom", () => {
    const roles = sampleRoles();
    const draft = validDraft(roles);
    const headroom = computeHeadroom(draft, 1_250_000);
    expect(headroom.remainingWeeklyCents).toBe(25_000_000);
    expect(headroom.negativeWeekly).toBe(false);
    expect(headroom.remainingClub).toBe(2);
    expect(headroom.remainingAssociation).toBe(2);

    const built = buildPlanInput({
      path: "/saves/club.fm",
      revision: "abc123def456",
      career: "career-token-1",
      requestId: "11111111-1111-4111-8111-111111111111",
      draft,
      roles,
      currency: "GBP",
      usdPerUnitMicros: 1_250_000,
    });
    expect(built.ok).toBe(true);
    if (!built.ok) return;
    expect(built.input).toEqual({
      path: "/saves/club.fm",
      request_id: "11111111-1111-4111-8111-111111111111",
      request: {
        career: "career-token-1",
        revision: "abc123def456",
        rule: "UEFA",
        roles: draft.slots.map((slot) => roles[slot.presetIndex]),
        fee_cap: 18_750_000_000,
        weekly_cap: 125_000_000,
        min_club: 4,
        min_association: 8,
        retained: {
          ids: [],
          weekly_cents: 100_000_000,
          club_count: 2,
          association_count: 6,
        },
        excluded: [],
        evidence: [],
      },
      priority: 0,
      currency: "GBP",
      usd_per_unit_micros: 1_250_000,
      time_limit_ms: 30_000,
    });
  });

  it("allows explicit zero retained inputs, floors quota minima at zero, and blocks blanks or negative headroom", () => {
    const roles = sampleRoles();
    const zeroRetained: PlannerDraft = {
      ...validDraft(roles),
      retainedWeekly: "0",
      retainedClub: "9",
      retainedAssociation: "0",
      timeLimitSec: "",
    };
    const headroom = computeHeadroom(zeroRetained, 1_000_000);
    expect(headroom.remainingClub).toBe(0);
    expect(headroom.remainingAssociation).toBe(8);
    const okZero = buildPlanInput({
      path: "/saves/club.fm",
      revision: "rev-1",
      career: "career-1",
      requestId: "req-1",
      draft: zeroRetained,
      roles,
      currency: "USD",
      usdPerUnitMicros: 1_000_000,
    });
    expect(okZero.ok).toBe(true);
    if (okZero.ok) {
      expect(okZero.input.request.retained.weekly_cents).toBe(0);
      expect(okZero.input.request.retained.club_count).toBe(9);
      expect(okZero.input.request.retained.association_count).toBe(0);
      expect(okZero.input.time_limit_ms).toBeNull();
    }

    const blankRetained = buildPlanInput({
      path: "/saves/club.fm",
      revision: "rev-1",
      career: "career-1",
      requestId: "req-2",
      draft: {
        ...validDraft(roles),
        retainedWeekly: "",
        retainedClub: "",
        retainedAssociation: "",
      },
      roles,
      currency: "GBP",
      usdPerUnitMicros: 1_250_000,
    });
    expect(blankRetained.ok).toBe(false);
    if (!blankRetained.ok) {
      expect(blankRetained.fieldErrors.retainedWeekly).toBeTruthy();
      expect(blankRetained.fieldErrors.retainedClub).toBeTruthy();
      expect(blankRetained.fieldErrors.retainedAssociation).toBeTruthy();
    }

    const negativeHeadroom = buildPlanInput({
      path: "/saves/club.fm",
      revision: "rev-1",
      career: "career-1",
      requestId: "req-3",
      draft: {
        ...validDraft(roles),
        weeklyCap: "800000",
        retainedWeekly: "900000",
      },
      roles,
      currency: "GBP",
      usdPerUnitMicros: 1_250_000,
    });
    expect(negativeHeadroom.ok).toBe(false);
    if (!negativeHeadroom.ok) {
      expect(negativeHeadroom.error).toMatch(/retained/i);
    }

    const rawPathCareer = buildPlanInput({
      path: "/saves/club.fm",
      revision: "rev-1",
      career: "/saves/club.fm",
      requestId: "req-4",
      draft: validDraft(roles),
      roles,
      currency: "GBP",
      usdPerUnitMicros: 1_250_000,
    });
    expect(rawPathCareer.ok).toBe(false);
  });
});

describe("Stage 7b custom scoring overrides", () => {
  it("lists unique Rust enrich::ATTRS codes and excludes personality keys", () => {
    expect(new Set(SUPPORTED_ATTRS).size).toBe(SUPPORTED_ATTRS.length);
    expect(SUPPORTED_ATTRS.length).toBe(54);
    expect(SUPPORTED_ATTRS).toContain("WR");
    expect(SUPPORTED_ATTRS).toContain("1v1");
    expect(SUPPORTED_ATTRS).toContain("Consis");
    expect(SUPPORTED_ATTRS).not.toContain("Prof");
    expect(SUPPORTED_ATTRS).not.toContain("Adapt");
    expect(SUPPORTED_ATTRS).not.toContain("Tempr");
  });

  it("keeps repeated slots independent, preserves templates, and resets when switching role", () => {
    const roles = sampleRoles();
    const originalWeightsSnapshot = structuredClone(roles);
    const slotA = {
      key: "a",
      presetIndex: 2,
      minFamiliarity: "18",
      weights: { WR: "-25", Sta: "40", Pas: "0" },
    };
    const slotB = {
      key: "b",
      presetIndex: 2,
    };
    const draft: PlannerDraft = {
      ...validDraft(roles),
      slots: [slotA, slotB],
    };

    const built = buildPlanInput({
      path: "/saves/club.fm",
      revision: "rev-1",
      career: "career-1",
      requestId: "req-custom",
      draft,
      roles,
      currency: "GBP",
      usdPerUnitMicros: 1_250_000,
    });
    expect(built.ok).toBe(true);
    if (!built.ok) return;

    expect(built.input.request.roles[0]).toEqual({
      version: 1,
      position: "DC",
      min_familiarity: 18,
      weights: { WR: -25, Sta: 40, Pas: 0 },
    });
    expect(built.input.request.roles[1]).toEqual({
      version: 1,
      position: "DC",
      min_familiarity: 15,
      weights: { WR: 16, Sta: 14 },
    });

    // Mutating template or built copy must not affect the other.
    built.input.request.roles[0].weights.WR = 99;
    built.input.request.roles[1].weights.Sta = 1;
    expect(roles).toEqual(originalWeightsSnapshot);

    // Switching role resets slot overrides.
    expect(resetSlotForPreset(slotA, 5)).toEqual({ key: "a", presetIndex: 5 });
  });

  it("rejects out-of-range weights, all-zero weights, blanks, non-integers, invalid familiarity, and unsupported attributes", () => {
    const roles = sampleRoles();
    const base = validDraft(roles);
    const cases: Array<{ name: string; slot: PlannerDraft["slots"][number]; errorKeyPart: string }> = [
      { name: "weight > 100", slot: { key: "s1", presetIndex: 0, weights: { WR: "101" } }, errorKeyPart: "weight" },
      { name: "weight < -100", slot: { key: "s1", presetIndex: 0, weights: { WR: "-101" } }, errorKeyPart: "weight" },
      { name: "fractional weight", slot: { key: "s1", presetIndex: 0, weights: { WR: "10.5" } }, errorKeyPart: "weight" },
      { name: "blank weight", slot: { key: "s1", presetIndex: 0, weights: { WR: "" } }, errorKeyPart: "weight" },
      { name: "all zero weights", slot: { key: "s1", presetIndex: 0, weights: { WR: "0", Sta: "0" } }, errorKeyPart: "weights" },
      { name: "empty weights", slot: { key: "s1", presetIndex: 0, weights: {} }, errorKeyPart: "weights" },
      { name: "unsupported attr", slot: { key: "s1", presetIndex: 0, weights: { Prof: "10" } }, errorKeyPart: "attr" },
      { name: "familiarity 0", slot: { key: "s1", presetIndex: 0, minFamiliarity: "0" }, errorKeyPart: "familiarity" },
      { name: "familiarity 21", slot: { key: "s1", presetIndex: 0, minFamiliarity: "21" }, errorKeyPart: "familiarity" },
      { name: "blank familiarity", slot: { key: "s1", presetIndex: 0, minFamiliarity: "" }, errorKeyPart: "familiarity" },
      { name: "decimal familiarity", slot: { key: "s1", presetIndex: 0, minFamiliarity: "15.5" }, errorKeyPart: "familiarity" },
    ];

    for (const tc of cases) {
      const built = buildPlanInput({
        path: "/saves/club.fm",
        revision: "rev-1",
        career: "career-1",
        requestId: "req-bad",
        draft: { ...base, slots: [tc.slot] },
        roles,
        currency: "GBP",
        usdPerUnitMicros: 1_250_000,
      });
      expect(built.ok, tc.name).toBe(false);
      if (!built.ok) {
        expect(
          Object.keys(built.fieldErrors).some((k) => k.includes(tc.errorKeyPart)),
          `${tc.name}: ${JSON.stringify(built.fieldErrors)}`,
        ).toBe(true);
      }
    }
  });

  it("computes frozen score component breakdowns and detects mismatches or missing attributes", () => {
    const role: ScoreSpec = {
      version: 1,
      position: "MC",
      min_familiarity: 15,
      weights: { WR: 10, Sta: -2, Pas: 0 },
    };
    const row = { UID: 10, Pos_MC: 18, WR: 16, Sta: 12, Pas: 14 };
    const ok = computeScoreBreakdown(row, role, 136);
    expect(ok.ok).toBe(true);
    if (ok.ok) {
      expect(ok.score).toBe(136);
      expect(ok.familiarity).toBe(18);
      expect(ok.components).toEqual([
        { attr: "WR", value: 16, weight: 10, contribution: 160 },
        { attr: "Sta", value: 12, weight: -2, contribution: -24 },
      ]);
    }

    const mismatch = computeScoreBreakdown(row, role, 135);
    expect(mismatch.ok).toBe(false);
    if (!mismatch.ok) {
      expect(mismatch.reason).toMatch(/136.*135|match/i);
    }

    const missingAttr = computeScoreBreakdown({ UID: 10, Pos_MC: 18, WR: 16, Sta: null }, role, 136);
    expect(missingAttr.ok).toBe(false);

    const lowFam = computeScoreBreakdown({ UID: 10, Pos_MC: 14, WR: 16, Sta: 12 }, role, 136);
    expect(lowFam.ok).toBe(false);

    const missingScore = computeScoreBreakdown(row, role, null);
    expect(missingScore.ok).toBe(false);
  });
});

describe("Stage 7b scoped eligibility, persistence, and safe player IDs", () => {
  const players = [
    { UID: 101, Name: "Stable Player", Club: "A", uid_is_save_local: false },
    { UID: 102, Name: "Local Player", Club: "B", uid_is_save_local: true },
    { UID: 103, Name: "Unknown Prov Player", Club: "C" },
    { UID: 200, Name: "Dup One", Club: "D", uid_is_save_local: false },
    { UID: 200, Name: "Dup Two", Club: "E", uid_is_save_local: false },
    { UID: 0, Name: "Zero ID", Club: "F" },
    { UID: Number.MAX_SAFE_INTEGER + 100, Name: "Unsafe ID", Club: "G" },
  ];

  it("identifies ambiguous and unsafe IDs and prevents selecting them", () => {
    const idx = indexPlayersById(players);
    expect(idx.ambiguousIds.has(200)).toBe(true);
    expect(idx.byId.has(200)).toBe(false);
    expect(idx.byId.has(101)).toBe(true);
    expect(idx.byId.has(0)).toBe(false);
    expect(idx.invalidCount).toBe(2);
  });

  it("isolates persisted overrides by career, trimmed rule, player ID, and revision for save-local players", () => {
    const storage = makeStorage();
    let map = writeStoredOverride({
      career: "career-a",
      rule: " UEFA ",
      revision: "rev-1",
      id: 101,
      saveLocal: false,
      patch: { club: true, association: false },
      storage,
    });
    map = writeStoredOverride({
      career: "career-a",
      rule: "UEFA",
      revision: "rev-1",
      id: 102,
      saveLocal: true,
      patch: { excluded: true, club: false },
      storage,
    });
    map = writeStoredOverride({
      career: "career-a",
      rule: "UEFA",
      revision: "rev-1",
      id: 103,
      saveLocal: undefined,
      patch: { retained: true },
      storage,
    });
    map = writeStoredOverride({
      career: "career-b",
      rule: "UEFA",
      revision: "rev-1",
      id: 101,
      saveLocal: false,
      patch: { club: false },
      storage,
    });
    map = writeStoredOverride({
      career: "career-a",
      rule: "Premier League",
      revision: "rev-1",
      id: 101,
      saveLocal: false,
      patch: { excluded: true },
      storage,
    });

    // Re-read from storage to prove persistence.
    const reloaded = readStoredOverrides(storage);
    const sameRev = resolveScopedOverrides({
      map: reloaded,
      career: "career-a",
      rule: "UEFA",
      revision: "rev-1",
      players,
    });
    expect(sameRev.excluded).toEqual([102]);
    expect(sameRev.retainedIds).toEqual([103]);
    expect(sameRev.evidence).toEqual([
      {
        career: "career-a",
        revision: null,
        rule: "UEFA",
        id: 101,
        verified: { club: null, association: null },
        manual: { club: true, association: false },
      },
      {
        career: "career-a",
        revision: "rev-1",
        rule: "UEFA",
        id: 102,
        verified: { club: null, association: null },
        manual: { club: false, association: null },
      },
    ]);

    // Switching revision preserves ONLY stable (uid_is_save_local === false) overrides.
    const nextRev = resolveScopedOverrides({
      map: reloaded,
      career: "career-a",
      rule: "UEFA",
      revision: "rev-2",
      players,
    });
    expect(nextRev.excluded).toEqual([]);
    expect(nextRev.retainedIds).toEqual([]);
    expect(nextRev.evidence).toEqual([
      {
        career: "career-a",
        revision: null,
        rule: "UEFA",
        id: 101,
        verified: { club: null, association: null },
        manual: { club: true, association: false },
      },
    ]);

    // Resetting deletes the stored entry completely.
    const afterReset = writeStoredOverride({
      career: "career-a",
      rule: "UEFA",
      revision: "rev-1",
      id: 101,
      saveLocal: false,
      patch: { club: null, association: null },
      storage,
    });
    expect(Object.keys(afterReset)).toHaveLength(Object.keys(reloaded).length - 1);
    const raw = JSON.parse(storage.dump()[PLANNER_OVERRIDES_KEY]);
    expect(Object.keys(raw)).toHaveLength(Object.keys(reloaded).length - 1);
  });

  it("handles mutual exclusion between excluded and retained, corrupt storage, and exact buildPlanInput payload", () => {
    const corrupt = makeStorage({ [PLANNER_OVERRIDES_KEY]: "{not-json" });
    expect(readStoredOverrides(corrupt)).toEqual({});

    const storage = makeStorage();
    writeStoredOverride({
      career: "career-a",
      rule: "UEFA",
      revision: "rev-1",
      id: 101,
      saveLocal: false,
      patch: { excluded: true },
      storage,
    });
    const afterRetained = writeStoredOverride({
      career: "career-a",
      rule: "UEFA",
      revision: "rev-1",
      id: 101,
      saveLocal: false,
      patch: { retained: true },
      storage,
    });
    const resolved = resolveScopedOverrides({
      map: afterRetained,
      career: "career-a",
      rule: "UEFA",
      revision: "rev-1",
      players,
    });
    expect(resolved.excluded).toEqual([]);
    expect(resolved.retainedIds).toEqual([101]);

    const roles = sampleRoles();
    // buildPlanInput sorts, deduplicates, filters to loaded current players, and forces verified null.
    const built = buildPlanInput({
      path: "/saves/club.fm",
      revision: "rev-1",
      career: "career-a",
      requestId: "req-elig",
      draft: validDraft(roles),
      roles,
      currency: "GBP",
      usdPerUnitMicros: 1_250_000,
      players,
      excluded: [103, 102, 103, 999],
      retainedIds: [101, 101, 888],
      evidence: [
        {
          career: "career-a",
          revision: null,
          rule: "UEFA",
          id: 101,
          verified: { club: true, association: true },
          manual: { club: false, association: null },
        },
        {
          career: "career-a",
          revision: "rev-1",
          rule: "UEFA",
          id: 102,
          verified: { club: null, association: null },
          manual: { club: null, association: null },
        },
        {
          career: "career-a",
          revision: null,
          rule: "UEFA",
          id: 999,
          verified: { club: null, association: null },
          manual: { club: true, association: null },
        },
      ],
    });
    expect(built.ok).toBe(true);
    if (!built.ok) return;
    expect(built.input.request.excluded).toEqual([102, 103]);
    expect(built.input.request.retained.ids).toEqual([101]);
    expect(built.input.request.evidence).toEqual([
      {
        career: "career-a",
        revision: null,
        rule: "UEFA",
        id: 101,
        verified: { club: null, association: null },
        manual: { club: false, association: null },
      },
    ]);

    // Rejects overlapping excluded & retained IDs and ambiguous IDs.
    const overlap = buildPlanInput({
      path: "/saves/club.fm",
      revision: "rev-1",
      career: "career-a",
      requestId: "req-ov",
      draft: validDraft(roles),
      roles,
      currency: "GBP",
      usdPerUnitMicros: 1_250_000,
      players,
      excluded: [101],
      retainedIds: [101],
    });
    expect(overlap.ok).toBe(false);

    const ambig = buildPlanInput({
      path: "/saves/club.fm",
      revision: "rev-1",
      career: "career-a",
      requestId: "req-amb",
      draft: validDraft(roles),
      roles,
      currency: "GBP",
      usdPerUnitMicros: 1_250_000,
      players,
      excluded: [200],
    });
    expect(ambig.ok).toBe(false);
  });
});
