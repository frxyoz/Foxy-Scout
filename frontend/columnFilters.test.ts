import { describe, expect, it } from "vitest";
import { searchColumns, matchesColumnRules, matchesSearch, ruleError, defaults, filterPlayers, csv, currencyRow, ColumnRule, groups, staffGroups, extras } from "./data";
const rule = (column: string, operator: string, value = ""): ColumnRule => ({ column, operator, value });
describe("column search", () => {
  it("discovers every scalar column across records and all attribute groups", () => {
    const columns = searchColumns([{ Name: "First", MarketValue: null, RoleReport: {}, attributes: {} }, { ExtraMetric: 12, LoanListed: false }], [...extras, ...Object.values(groups).flat(), ...Object.values(staffGroups).flat()]);
    for (const key of [...extras, ...Object.values(groups).flat(), ...Object.values(staffGroups).flat(), "ExtraMetric"]) expect(columns.some(c => c.key === key)).toBe(true);
    expect(columns.find(c => c.key === "MarketValue")?.kind).toBe("number");
    expect(columns.find(c => c.key === "LoanListed")?.kind).toBe("boolean");
    expect(columns.some(c => ["RoleReport", "attributes"].includes(c.key))).toBe(false);
  });
  it("matches numbers, currency, booleans, text and missing values without coercing unknowns", () => {
    const row = { CA: 120, MarketValue: 1000000, Diff: -5, Club: "North [FC]", LoanListed: false, Wage: null };
    expect(matchesColumnRules(row, [rule("CA", "gte", "120"), rule("CA", "lte", "130"), rule("Diff", "lt", "0")], 1)).toBe(true);
    expect(matchesColumnRules(row, [rule("MarketValue", "number_eq", "500000")], .5)).toBe(true);
    expect(matchesColumnRules(row, [rule("LoanListed", "boolean", "false"), rule("Club", "contains", "[fc]")], 1)).toBe(true);
    expect(matchesColumnRules(row, [rule("Wage", "lte", "0")], 1)).toBe(false);
    expect(matchesColumnRules(row, [rule("Wage", "empty")], 1)).toBe(true);
    expect(matchesColumnRules(row, [rule("Wage", "present")], 1)).toBe(false);
    expect(matchesColumnRules({}, [rule("LoanListed", "boolean", "false")], 1)).toBe(false);
    expect(ruleError(rule("CA", "gte", ""))).toBeTruthy();
    expect(ruleError(rule("CA", "gte", "NaN"))).toBeTruthy();
  });
  it("includes unknown booleans only when explicitly requested", () => {
    for (const raw of [false, null, undefined]) {
      expect(matchesColumnRules({ ProfessionalContractSigned: raw }, [rule("ProfessionalContractSigned", "boolean", "false_or_unknown")], 1)).toBe(true);
    }
    for (const raw of [true, 0, "false", ""]) {
      expect(matchesColumnRules({ ProfessionalContractSigned: raw }, [rule("ProfessionalContractSigned", "boolean", "false_or_unknown")], 1)).toBe(false);
    }
    expect(matchesColumnRules({ ProfessionalContractSigned: null }, [rule("ProfessionalContractSigned", "boolean", "false")], 1)).toBe(false);
  });
  it("matches dates chronologically and excludes non-date contract statuses", () => {
    expect(matchesColumnRules({ Contract: "31/12/2031" }, [rule("Contract", "before", "2032-01-01")], 1)).toBe(true);
    expect(matchesColumnRules({ Contract: "01/01/2032" }, [rule("Contract", "after", "2031-12-31")], 1)).toBe(true);
    expect(matchesColumnRules({ Contract: "Free" }, [rule("Contract", "before", "2032-01-01")], 1)).toBe(false);
  });
  it("quick search finds terms across columns, including converted amounts", () => {
    const row = { Name: "Alex Young", Club: "North FC", Nation: "ENG", MarketValue: 1000000, attributes: { secret: "hidden" } };
    expect(matchesSearch(row, "Alex North eng", 1)).toBe(true);
    expect(matchesSearch(row, "500000", .5)).toBe(true);
    expect(matchesSearch(row, "hidden", 1)).toBe(false);
    expect(matchesSearch(row, "absent", 1)).toBe(false);
  });
  it("filters derived values after the buying-club scenario and keeps source rows intact", () => {
    const input = [{ Name: "One", Age: 20, CA: 120, PA: 150, RoleRtg: 0, PotRtg: 0, MarketValue: 1000000, SaleValue: 2000000, SaleValueForeign: 500000, Consis: 17 }];
    const f = { ...defaults, scenario: "Foreign clubs", columnRules: [rule("ValueDifference", "gt", "0"), rule("Consis", "gte", "16")] };
    expect(filterPlayers(input, f, "2031-01-01", 1)).toHaveLength(1);
    expect(filterPlayers(input, { ...f, scenario: "Any club" }, "2031-01-01", 1)).toHaveLength(0);
    expect(input[0].SaleValue).toBe(2000000);
  });
  it("compares GBP monetary thresholds strictly without rounding sub-unit differences", () => {
    const gbpFactor = 1 / 1.25;
    const justBelow = { MarketValue: 25_000_000 - 0.5 }; // £19,999,999.60
    const exact = { MarketValue: 25_000_000 }; // £20,000,000.00
    const justAbove = { MarketValue: 25_000_000 + 0.5 }; // £20,000,000.40
    const tinyAbove = { MarketValue: 25_000_000 + 0.01 }; // £20,000,000.008

    expect(matchesColumnRules(justBelow, [rule("MarketValue", "lt", "20000000")], gbpFactor)).toBe(true);
    expect(matchesColumnRules(justBelow, [rule("MarketValue", "lte", "20000000")], gbpFactor)).toBe(true);
    expect(matchesColumnRules(justBelow, [rule("MarketValue", "number_eq", "20000000")], gbpFactor)).toBe(false);
    expect(matchesColumnRules(justBelow, [rule("MarketValue", "number_ne", "20000000")], gbpFactor)).toBe(true);
    expect(matchesColumnRules(justBelow, [rule("MarketValue", "gte", "20000000")], gbpFactor)).toBe(false);
    expect(matchesColumnRules(justBelow, [rule("MarketValue", "gt", "20000000")], gbpFactor)).toBe(false);

    expect(matchesColumnRules(exact, [rule("MarketValue", "number_eq", "20000000")], gbpFactor)).toBe(true);
    expect(matchesColumnRules(exact, [rule("MarketValue", "number_ne", "20000000")], gbpFactor)).toBe(false);
    expect(matchesColumnRules(exact, [rule("MarketValue", "gte", "20000000")], gbpFactor)).toBe(true);
    expect(matchesColumnRules(exact, [rule("MarketValue", "lte", "20000000")], gbpFactor)).toBe(true);
    expect(matchesColumnRules(exact, [rule("MarketValue", "gt", "20000000")], gbpFactor)).toBe(false);
    expect(matchesColumnRules(exact, [rule("MarketValue", "lt", "20000000")], gbpFactor)).toBe(false);

    expect(matchesColumnRules(justAbove, [rule("MarketValue", "gt", "20000000")], gbpFactor)).toBe(true);
    expect(matchesColumnRules(justAbove, [rule("MarketValue", "gte", "20000000")], gbpFactor)).toBe(true);
    expect(matchesColumnRules(justAbove, [rule("MarketValue", "lte", "20000000")], gbpFactor)).toBe(false);
    expect(matchesColumnRules(justAbove, [rule("MarketValue", "number_eq", "20000000")], gbpFactor)).toBe(false);
    expect(matchesColumnRules(justAbove, [rule("MarketValue", "number_ne", "20000000")], gbpFactor)).toBe(true);

    expect(matchesColumnRules(tinyAbove, [rule("MarketValue", "gt", "20000000")], gbpFactor)).toBe(true);
    expect(matchesColumnRules(tinyAbove, [rule("MarketValue", "lte", "20000000")], gbpFactor)).toBe(false);
  });
  it("handles floating point equality near machine precision for legacy and GBP rates", () => {
    const eurFactor = 1 / 1.1127;
    const eurExact = { MarketValue: 22_254_000 }; // 22_254_000 * (1/1.1127) = 20000000.000000004
    expect(matchesColumnRules(eurExact, [rule("MarketValue", "number_eq", "20000000")], eurFactor)).toBe(true);
    expect(matchesColumnRules(eurExact, [rule("MarketValue", "lte", "20000000")], eurFactor)).toBe(true);
    expect(matchesColumnRules(eurExact, [rule("MarketValue", "gte", "20000000")], eurFactor)).toBe(true);
    expect(matchesColumnRules(eurExact, [rule("MarketValue", "gt", "20000000")], eurFactor)).toBe(false);
    expect(matchesColumnRules(eurExact, [rule("MarketValue", "lt", "20000000")], eurFactor)).toBe(false);

    const gbpDriftFactor = 1 / 1.2;
    const gbpDriftExact = { MarketValue: 24_000_000 }; // 24_000_000 * (1/1.2) = 19999999.999999996
    expect(matchesColumnRules(gbpDriftExact, [rule("MarketValue", "number_eq", "20000000")], gbpDriftFactor)).toBe(true);
    expect(matchesColumnRules(gbpDriftExact, [rule("MarketValue", "gte", "20000000")], gbpDriftFactor)).toBe(true);
    expect(matchesColumnRules(gbpDriftExact, [rule("MarketValue", "lt", "20000000")], gbpDriftFactor)).toBe(false);

    // USD legacy 1:1 exact check
    expect(matchesColumnRules({ MarketValue: 20_000_000 }, [rule("MarketValue", "number_eq", "20000000")], 1)).toBe(true);
    expect(matchesColumnRules({ MarketValue: 20_000_000.1 }, [rule("MarketValue", "gt", "20000000")], 1)).toBe(true);
  });
  it("distinguishes missing money from zero and rejects invalid thresholds or factors", () => {
    const gbpFactor = 1 / 1.25;
    for (const missing of [null, undefined, ""]) {
      expect(matchesColumnRules({ MarketValue: missing }, [rule("MarketValue", "lte", "0")], gbpFactor)).toBe(false);
      expect(matchesColumnRules({ MarketValue: missing }, [rule("MarketValue", "number_eq", "0")], gbpFactor)).toBe(false);
      expect(matchesColumnRules({ MarketValue: missing }, [rule("MarketValue", "lte", "20000000")], gbpFactor)).toBe(false);
      expect(matchesColumnRules({ MarketValue: missing }, [rule("MarketValue", "empty")], gbpFactor)).toBe(true);
    }
    expect(matchesColumnRules({ MarketValue: 0 }, [rule("MarketValue", "number_eq", "0")], gbpFactor)).toBe(true);
    expect(matchesColumnRules({ MarketValue: 0 }, [rule("MarketValue", "lte", "0")], gbpFactor)).toBe(true);
    expect(matchesColumnRules({ MarketValue: 0 }, [rule("MarketValue", "gt", "0")], gbpFactor)).toBe(false);
    expect(matchesColumnRules({ MarketValue: 0 }, [rule("MarketValue", "empty")], gbpFactor)).toBe(false);
    for (const bad of ["", "   ", "NaN", "Infinity", "-Infinity", "abc"]) {
      expect(matchesColumnRules({ MarketValue: 25_000_000 }, [rule("MarketValue", "lte", bad)], gbpFactor)).toBe(false);
    }
    for (const badFactor of [0, -1, Number.NaN, Number.POSITIVE_INFINITY]) {
      expect(matchesColumnRules({ MarketValue: 25_000_000 }, [rule("MarketValue", "lte", "20000000")], badFactor)).toBe(false);
    }
  });
  it("keeps CSV display rounding while filtering unrounded GBP amounts and preserving raw USD", () => {
    const row = { Name: "Rounded", Age: 20, CA: 120, PA: 150, RoleRtg: 0, PotRtg: 0, MarketValue: 25_000_000 + 0.5, ReleaseClauses: "Minimum fee: $25,000,000" };
    expect(filterPlayers([row], { ...defaults, columnRules: [rule("MarketValue", "lte", "20000000")] }, "2026-11-11", 1 / 1.25)).toHaveLength(0);
    expect(currencyRow(row, 1 / 1.25, "£").MarketValue).toBe(20_000_000);
    expect(currencyRow(row, 1 / 1.25, "£").ReleaseClauses).toBe("Minimum fee: £20,000,000");
    const output = csv([row], 1 / 1.25, "£", { columns: ["Name", "MarketValue", "ReleaseClauses"] });
    expect(output).toContain('"Rounded","20000000","Minimum fee: £20,000,000"');
    expect(row.MarketValue).toBe(25_000_000.5);
  });
});

describe("contract expiry range", () => {
  it("matches inclusive expiry dates and excludes unknown and free contracts", () => {
    const base = { Age: 20, CA: 120, PA: 150, RoleRtg: 0, PotRtg: 0 };
    const rows = ["31/05/2027", "01/06/2027", "30/06/2027", "01/07/2027", "Free", null].map(Contract => ({ ...base, Contract }));
    const filters = { ...defaults, contractFrom: "2027-06-01", contractTo: "2027-06-30" };
    expect(filterPlayers(rows, filters, "2026-11-11", 1).map(r => r.Contract)).toEqual(["01/06/2027", "30/06/2027"]);
    expect(filterPlayers(rows, { ...filters, contractFrom: "" }, "2026-11-11", 1)).toHaveLength(3);
    expect(filterPlayers(rows, { ...filters, contractTo: "" }, "2026-11-11", 1)).toHaveLength(3);
  });
});
