import { describe, expect, it } from "vitest";
import { csv, currencyRow, defaults, filterPlayers, Row } from "./data";
const rows: Row[] = [
  {
    Name: "Tejay McGrann",
    UID: 2002066982,
    Age: 23,
    CA: 160,
    PA: 190,
    Diff: 30,
    RoleRtg: 80,
    PotRtg: 90,
    Club: "Arsenal",
    Nation: "ENG",
    Pos_ST: 20,
    Contract: "17/02/2032",
    MarketValue: 1112700,
    SaleValue: 2000000,
    SaleValueForeign: 500000,
    SaleValueBasisForeign: "Foreign release",
    ReleaseClauseForeign: 500000,
    ReleaseClauses: "Foreign clubs: $500,000",
  },
  {
    Name: "Low Player",
    UID: 20,
    Age: 18,
    CA: 80,
    PA: 130,
    Diff: 50,
    RoleRtg: 40,
    PotRtg: 70,
    Club: "Other",
    Nation: "FRA",
    Pos_ST: 9,
    Contract: "Free",
    MarketValue: null,
    SaleValue: null,
    SaleValueForeign: null,
  },
];
describe("filter parity", () => {
  it("converts weekly wages without changing annual records", () => {
    const row = { ...rows[0], Wage: 1300000, WeeklyWage: 25000 };
    expect(currencyRow(row, 0.8, "€").WeeklyWage).toBe(20000);
    expect(csv([row], 0.8, "€", { columns: ["WeeklyWage"] })).toContain('"20000"');
    expect(row.Wage).toBe(1300000);
    expect(row.WeeklyWage).toBe(25000);
  });
  it("does not coerce unknown core numbers into zero", () => {
    for (const key of ["Age", "CA", "PA", "RoleRtg", "PotRtg"]) {
      for (const value of [null, undefined, "", false]) {
        expect(filterPlayers([{ ...rows[0], [key]: value }], {
          ...defaults, age: [0, 100], ca: [0, 200], pa: [0, 200],
          rating: [0, 100], potential: [0, 100],
        }, "2031-08-17", 1)).toHaveLength(0);
      }
    }
  });
  it("filters independent listing flags without treating unknown values as listed", () => {
    const input = [
      { ...rows[0], UID: 1, TransferListed: true, LoanListed: false },
      { ...rows[0], UID: 2, TransferListed: false, LoanListed: true },
      { ...rows[0], UID: 3, TransferListed: true, LoanListed: true },
      { ...rows[0], UID: 4, TransferListed: null, LoanListed: null },
      { ...rows[0], UID: 5, TransferListed: false, LoanListed: false },
    ];
    const ids = (listing: string) => filterPlayers(input, { ...defaults, listing }, "2031-08-17", 1).map(r => r.UID);
    expect(ids("All")).toEqual([1, 2, 3, 4, 5]);
    expect(ids("Transfer")).toEqual([1, 3]);
    expect(ids("Loan")).toEqual([2, 3]);
    expect(ids("Either")).toEqual([1, 2, 3]);
    expect(csv([input[0]], 1, "$", { columns: ["Name", "TransferListed", "LoanListed"] }))
      .toContain('"true","false"');
  });
  it("calculates market minus sale for the selected scenario, sorting and CSV currency", () => {
    const result = filterPlayers(rows, { ...defaults, sort: "ValueDifference" }, "2031-08-17", 1);
    expect(result[0].ValueDifference).toBe(-887300);
    expect(result[1].ValueDifference).toBeNull();
    const foreign = filterPlayers(rows, { ...defaults, scenario: "Foreign clubs" }, "2031-08-17", 1);
    expect(foreign[0].ValueDifference).toBe(612700);
    expect(currencyRow(foreign[0], 2, "$" ).ValueDifference).toBe(1225400);
    expect(csv(foreign, 2, "$", { columns: ["ValueDifference"] })).toBe('\uFEFF"ValueDifference"\r\n"1225400"\r\n""');
    expect(rows[0].ValueDifference).toBeUndefined();
  });
  it("uses literal search and UID substring matching", () => {
    expect(
      filterPlayers(
        rows,
        { ...defaults, search: "200206" },
        "2031-08-17",
        1,
      ).map((r) => r.Name),
    ).toEqual(["Tejay McGrann"]);
    expect(
      filterPlayers(rows, { ...defaults, search: "[" }, "2031-08-17", 1),
    ).toHaveLength(0);
  });
  it("requires competent position familiarity", () => {
    expect(
      filterPlayers(rows, { ...defaults, positions: ["ST"] }, "2031-08-17", 1),
    ).toHaveLength(1);
  });
  it("filters current club by a trimmed case-insensitive substring", () => {
    expect(
      filterPlayers(rows, { ...defaults, club: "  arse  " }, "2031-08-17", 1).map((r) => r.Name),
    ).toEqual(["Tejay McGrann"]);
    expect(
      filterPlayers(rows, { ...defaults, club: "north" }, "2031-08-17", 1),
    ).toHaveLength(0);
  });
  it("changes clause scenario before applying currency budget", () => {
    const result = filterPlayers(
      rows,
      { ...defaults, scenario: "Foreign clubs", basis: "SaleValue", max: 0.5 },
      "2031-08-17",
      1 / 1.1127,
    );
    expect(result).toHaveLength(1);
    expect(result[0].SaleValue).toBe(500000);
    expect(rows[0].SaleValue).toBe(2000000);
  });
  it("only includes decoded dates within contract cutoff", () => {
    expect(
      filterPlayers(
        rows,
        { ...defaults, contract: "Expiring in 6 months" },
        "2031-08-17",
        1,
      ),
    ).toHaveLength(0);
    expect(
      filterPlayers(
        rows,
        { ...defaults, contract: "Expiring in 12 months" },
        "2031-08-17",
        1,
      ),
    ).toHaveLength(1);
  });
  it("preserves null pricing in filters and sorting", () => {
    expect(
      filterPlayers(rows, { ...defaults, min: 0.1 }, "2031-08-17", 1),
    ).toHaveLength(1);
    expect(filterPlayers(rows, defaults, "2031-08-17", 1)[0].CA).toBe(160);
  });
});
describe("display currency and CSV", () => {
  it("exports requested columns in order with optional headers and separators", () => {
    const input = [{ Name: 'A; "B"\nC', MarketValue: 1112700, Age: 20 }];
    expect(csv(input, 1 / 1.1127, "€", {
      columns: ["MarketValue", "Name"], delimiter: ";", includeHeaders: false,
    })).toBe('\uFEFF"1000000";"A; ""B""\nC"');
    expect(csv(input, 1, "$", { columns: ["Age", "Name"], delimiter: "\t" }))
      .toBe('\uFEFF"Age"\t"Name"\r\n"20"\t"A; ""B""\nC"');
  });
  it("includes scalar columns discovered after the first row and omits nested payloads", () => {
    expect(csv([{ Name: "First" }, { Name: "Second", Age: 21, RoleReport: {} }], 1, "$"))
      .toBe('\uFEFF"Name","Age"\r\n"First",""\r\n"Second","21"');
    expect(csv([], 1, "$", { includeHeaders: false })).toBe("");
    expect(csv([{ Name: "First" }], 1, "$", { columns: ["Name", "Age"] }))
      .toBe('\uFEFF"Name","Age"\r\n"First",""');
  });
  it("converts amounts and clause descriptions without mutating canonical USD", () => {
    const euro = currencyRow(rows[0], 1 / 1.1127, "€");
    expect(euro.MarketValue).toBe(1000000);
    expect(euro.ReleaseClauses).toBe("Foreign clubs: €449,357");
    expect(rows[0].MarketValue).toBe(1112700);
  });
  it("exports full values with safe CSV quoting and no nested parser payloads", () => {
    const result = csv(
      [
        {
          Name: 'A, "B"',
          MarketValue: 1112700,
          attributes: { CA: 160 },
          RoleReport: { current: [] },
        },
      ],
      1 / 1.1127,
      "€",
    );
    expect(result).toContain('"A, ""B"""');
    expect(result).toContain('"1000000"');
    expect(result).not.toContain("RoleReport");
  });
});

describe("recruitment searches", () => {
  it("includes unknown professional terms without treating them as confirmed unsigned", async () => {
    const { youthSearch } = await import("./SavedSearches");
    const preset = youthSearch("EUR", 1.2).configuration;
    if (preset.mode !== "Players") throw new Error("Expected player preset");
    const youth = { ...rows[0], Age: 16, PA: 180, ContractType: "Youth", ProfessionalContractSigned: false };
    const input = [
      { ...youth, UID: 1 }, { ...youth, UID: 2, Age: 15, PA: 190 },
      { ...youth, UID: 3, Age: 17 }, { ...youth, UID: 4, PA: 149 },
      { ...youth, UID: 5, ContractType: "Full-time" },
      { ...youth, UID: 6, ProfessionalContractSigned: true },
      { ...youth, UID: 7, Name: "Unreadable Prospect", CA: 100, PA: 195, ProfessionalContractSigned: null },
      { ...youth, UID: 8, ContractType: null },
    ];
    expect(filterPlayers(input, preset.filters, "2031-08-17", 1).map(row => row.UID)).toEqual([7, 2, 1]);
  });
  it("keeps current jobs distinct from preferences and excludes unknown ratings", async () => {
    const { matchesStaffRoles, searchColumns } = await import("./data");
    const coach = { Role: "Coach", "RolePreference_Manager": 20, "RolePreference_Coach": 10 };
    expect(matchesStaffRoles(coach, ["Coach"], ["Manager"])).toBe(true);
    expect(matchesStaffRoles(coach, ["Manager"], [])).toBe(false);
    expect(matchesStaffRoles(coach, [], ["Coach"])).toBe(false);
    for (const rating of [null, undefined, 0, 14]) {
      expect(matchesStaffRoles({ "RolePreference_Manager": rating }, [], ["Manager"])).toBe(false);
    }
    expect(searchColumns([], ["RolePreference_Manager", "ProfessionalContractSigned"]).map(c => c.kind)).toEqual(["boolean", "number"]);
  });
});

describe("contextual recruitment columns", () => {
  it("shows contract details only for applied conditions, including older saved column lists", async () => {
    const { contextualColumns, contractColumns } = await import("./data");
    const previous = ["Club", ...contractColumns, "PA"];
    expect(contextualColumns(previous, defaults)).toEqual(["Club", "PA"]);
    expect(contextualColumns(previous, { ...defaults, columnRules: [
      { column: "ContractType", operator: "eq", value: "Youth" },
      { column: "ProfessionalContractSigned", operator: "boolean", value: "false" },
    ] })).toEqual(["Club", "PA", ...contractColumns]);
    expect(contextualColumns(previous, { ...defaults, columnRules: [
      { column: "ContractType", operator: "eq", value: "Youth" },
    ] })).toEqual(["Club", "PA", "ContractType"]);
  });
});
