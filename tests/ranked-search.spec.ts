import { test, expect, Page } from '@playwright/test';
import { readFileSync } from 'node:fs';

const baseFixture = JSON.parse(readFileSync('tests/fixtures/ui.json', 'utf8'));
const SAVE_PATH = '/fixtures/example.fm';
const REVISION = 'a1b2c3d4e5f67890abcdef1234567890';

const ROLE_PRESETS = [
  'GK', 'DL', 'DC', 'DC', 'DR', 'DM', 'MC', 'MC', 'AML', 'AMR', 'ST',
].map((position) => ({
  version: 1,
  position,
  min_familiarity: 15,
  weights: { WR: 16, Sta: 14, TW: 14 },
}));

function makeFixture() {
  const data = structuredClone(baseFixture);
  data.revision = REVISION;
  // Ensure distinct weekly wages including unknown (null) and commas/quotes in name for CSV test.
  if (data.players[0]) {
    data.players[0].Name = 'Alex, "Young"';
    data.players[0].WeeklyWage = 50_000;
  }
  if (data.players[1]) {
    data.players[1].WeeklyWage = null;
  }
  if (data.players[2]) {
    data.players[2].WeeklyWage = 25_000;
  }
  return data;
}

async function setup(page: Page, options: { clusterConfigured: boolean }) {
  const fixture = makeFixture();
  await page.route('**/__scout_fixture', (route) => route.fulfill({ json: fixture }));
  await page.addInitScript(
    ({ savePath, roles, clusterConfigured }) => {
      const state = {
        calls: [] as Array<{ command: string; args: any }>,
        clusterConfigured,
        nextOutcome: null as any,
        exportOutcome: null as any,
        failError: null as string | null,
        lastCsv: null as string | null,
      };
      (window as any).__rankedMock = state;

      (window as any).__TAURI_INTERNALS__ = {
        invoke: async (command: string, args: any) => {
          state.calls.push({ command, args });
          if (command === 'recent_saves') return [savePath];
          if (command === 'choose_save') return savePath;
          if (command === 'list_saves') return [savePath];
          if (command === 'load_save') return fetch('/__scout_fixture').then((r) => r.json());
          if (command === 'load_preferences') {
            return { currency: 'GBP', usd_per_eur: 1.1127, usd_per_gbp: 1.25 };
          }
          if (command === 'role_report') return { current: [], potential: [] };
          if (command === 'quit_app') return;
          if (command === 'planner_roles') return roles;
          if (command === 'cluster_configured') return state.clusterConfigured;
          if (command === 'ranked_search') {
            if (state.failError) {
              throw new Error(state.failError);
            }
            if (args.input.export_all && state.exportOutcome) {
              return structuredClone(state.exportOutcome);
            }
            if (state.nextOutcome) {
              return structuredClone(state.nextOutcome);
            }
            return {
              outcome: {
                ranking: {
                  hits: [
                    { id: 102, score: 690 },
                    { id: 100, score: 642 },
                  ],
                  missing: [],
                  matched: 3,
                  scanned: 6,
                  complete: true,
                },
                mode: args.input.plan.mode,
                hedges: 0,
                workers: [],
                elapsed_ms: 18,
              },
              excluded: 0,
            };
          }
          if (command === 'export_csv') {
            state.lastCsv = args.contents;
            return '/tmp/foxy-ranked-search.csv';
          }
          throw new Error(`unexpected command ${command}`);
        },
      };
    },
    { savePath: SAVE_PATH, roles: ROLE_PRESETS, clusterConfigured: options.clusterConfigured },
  );
  await page.goto('/');
  await page.getByRole('button', { name: 'Load save', exact: true }).click();
  await expect(page.getByRole('button', { name: 'Ranked search', exact: true })).toBeVisible();
  // Switch currency preference to GBP explicitly (matches planner.spec.ts).
  await page.getByRole('button', { name: 'Settings', exact: true }).click();
  await page.getByLabel('Currency', { exact: true }).selectOption('GBP');
  await page.keyboard.press('Escape');
}

test('local default without cluster, minor-unit thresholds, custom weight, full CSV export, stale error, and back', async ({ page }) => {
  const errors: string[] = [];
  page.on('pageerror', (err) => errors.push(err.message));

  await setup(page, { clusterConfigured: false });

  // No ranked/cluster IPC calls before opening Ranked search.
  const preOpenCalls = await page.evaluate(() =>
    (window as any).__rankedMock.calls.map((c: any) => c.command),
  );
  expect(preOpenCalls).not.toContain('cluster_configured');
  expect(preOpenCalls).not.toContain('planner_roles');
  expect(preOpenCalls).not.toContain('ranked_search');

  await page.getByRole('button', { name: 'Ranked search', exact: true }).click();
  await expect(page.getByRole('heading', { name: 'Ranked search', exact: true })).toBeVisible();
  await expect(page.getByText('all loaded players', { exact: false })).toBeVisible();

  // Local default with disabled cluster radio and setup guidance.
  await expect(page.getByRole('radio', { name: /Local/ })).toBeChecked();
  await expect(page.getByRole('radio', { name: /Distributed/ })).toBeDisabled();
  await expect(page.getByText('FSS_DATABASE_URL', { exact: false })).toBeVisible();

  // Defaults: High Press 4-3-3 DM, age under 23, market under 20M, weekly blank, k=50.
  await expect(page.getByLabel('Role preset (High Press 4-3-3)')).toHaveValue('5');
  await expect(page.getByLabel('Age under (strict <)')).toHaveValue('23');
  await expect(page.getByLabel(/Market value under/)).toHaveValue('20000000');
  await expect(page.getByLabel(/Weekly wage max/)).toHaveValue('');
  await expect(page.getByLabel(/Top K/)).toHaveValue('50');

  // Set mock full export response with 3 hits (beyond k=2).
  await page.evaluate(() => {
    (window as any).__rankedMock.exportOutcome = {
      outcome: {
        ranking: {
          hits: [
            { id: 102, score: 690 },
            { id: 100, score: 642 },
            { id: 101, score: 510 },
          ],
          missing: [],
          matched: 3,
          scanned: 6,
          complete: true,
        },
        mode: 'local',
        hedges: 0,
        workers: [],
        elapsed_ms: 25,
      },
      excluded: 1,
    };
    (window as any).__rankedMock.nextOutcome = {
      outcome: {
        ranking: {
          hits: [
            { id: 102, score: 690 },
            { id: 100, score: 642 },
          ],
          missing: [],
          matched: 3,
          scanned: 6,
          complete: true,
        },
        mode: 'local',
        hedges: 0,
        workers: [],
        elapsed_ms: 14,
      },
      excluded: 1,
    };
  });

  // Run default GBP 20M query first and verify 2000000000 minor units (NOT USD).
  await page.getByRole('button', { name: 'Run ranked search', exact: true }).click();
  const results = page.getByRole('region', { name: 'Ranked search results' });
  await expect(results).toBeVisible();
  await expect(results).toContainText('Jo Midfielder');
  await expect(results).toContainText('Alex, "Young"');
  await expect(results).toContainText('690');
  await expect(results).toContainText('£20,000'); // WeeklyWage 25000 USD / 1.25 = £20,000
  await expect(results).toContainText('Showing top 2 of 3 matched players');

  const firstCall = await page.evaluate(() =>
    (window as any).__rankedMock.calls.find((c: any) => c.command === 'ranked_search'),
  );
  expect(firstCall.args.input.export_all).toBe(false);
  expect(firstCall.args.input.career).not.toBe(SAVE_PATH);
  expect(firstCall.args.input.plan.mode).toBe('local');
  expect(firstCall.args.input.plan.deadline_ms).toBe(30_000);
  expect(firstCall.args.input.plan.hedge_ms).toBe(1_000);
  expect(firstCall.args.input.plan.query).toMatchObject({
    revision: REVISION,
    age_under: 23,
    market_under: 2_000_000_000,
    weekly_at_most: null,
    usd_per_unit_micros: 1_250_000,
    k: 50,
  });

  await page.screenshot({ path: 'test-results/ranked-local.png', fullPage: true });

  // Change Settings currency to USD and mutate draft: full export MUST use frozen GBP query!
  await page.getByRole('button', { name: 'Settings', exact: true }).click();
  await page.getByLabel('Currency', { exact: true }).selectOption('USD');
  await page.keyboard.press('Escape');

  await page.getByLabel('Clear age filter').click();
  await page.getByLabel('Clear market value filter').click();
  await page.getByLabel(/Top K/).fill('2');
  await page.getByRole('button', { name: 'Customize weights', exact: true }).click();
  await page.getByLabel('Slot 1 weight for Work Rate', { exact: true }).fill('-20');

  // Export uses the PREVIOUS frozen query (GBP 20M, age 23, default weights, k=50, mode local, export_all=true).
  await page.getByRole('button', { name: 'Export all CSV', exact: true }).click();
  await expect(page.getByRole('region', { name: 'Ranked search', exact: true }).getByRole('status')).toContainText('Exported 3 ranked player(s) in GBP');

  const exportInfo = await page.evaluate(() => {
    const mock = (window as any).__rankedMock;
    const searches = mock.calls.filter((c: any) => c.command === 'ranked_search');
    return {
      exportCall: searches[searches.length - 1],
      firstReqId: searches[0].args.input.plan.request_id,
      csv: mock.lastCsv as string,
    };
  });
  expect(exportInfo.exportCall.args.input.export_all).toBe(true);
  expect(exportInfo.exportCall.args.input.plan.mode).toBe('local');
  expect(exportInfo.exportCall.args.input.plan.request_id).not.toBe(exportInfo.firstReqId);
  expect(exportInfo.exportCall.args.input.plan.query.market_under).toBe(2_000_000_000);
  expect(exportInfo.exportCall.args.input.plan.query.age_under).toBe(23);
  expect(exportInfo.exportCall.args.input.plan.query.role.weights.WR).toBe(16);

  const csvLines = exportInfo.csv.slice(1).split('\r\n');
  expect(csvLines).toHaveLength(4); // header + 3 hits (beyond k=2)
  expect(csvLines[2]).toContain('"Alex, ""Young"""');
  expect(csvLines[2]).toContain('"GBP"');
  expect(csvLines[3]).toContain('"101"'); // 3rd player included, null WeeklyWage empty
  expect(csvLines[3]).toMatch(/"","GBP"$/);

  // Now run the edited draft with blank optional filters and signed weight WR=-20.
  await page.getByRole('button', { name: 'Run ranked search', exact: true }).click();
  await expect(results).toContainText('Custom weights');
  const customCall = await page.evaluate(() => {
    const searches = (window as any).__rankedMock.calls.filter((c: any) => c.command === 'ranked_search');
    return searches[searches.length - 1];
  });
  expect(customCall.args.input.plan.query.age_under).toBeNull();
  expect(customCall.args.input.plan.query.market_under).toBeNull();
  expect(customCall.args.input.plan.query.weekly_at_most).toBeNull();
  expect(customCall.args.input.plan.query.k).toBe(2);
  expect(customCall.args.input.plan.query.role.weights.WR).toBe(-20);

  // Trigger stale revision error: draft preserved and export disabled.
  await page.getByLabel(/Weekly wage max/).fill('90000');
  await page.evaluate(() => {
    (window as any).__rankedMock.failError =
      'This save has changed since the search was prepared (stale revision). Reload the save and try again.';
  });
  await page.getByRole('button', { name: 'Run ranked search', exact: true }).click();
  await expect(page.getByRole('alert').first()).toContainText('stale revision');
  await expect(page.getByLabel(/Weekly wage max/)).toHaveValue('90000');
  await expect(page.getByRole('button', { name: 'Export all CSV', exact: true })).toBeDisabled();

  // Narrow viewport usability check.
  await page.setViewportSize({ width: 520, height: 900 });
  const overflow = await page.evaluate(
    () => document.documentElement.scrollWidth - document.documentElement.clientWidth,
  );
  expect(overflow).toBeLessThanOrEqual(2);
  await page.screenshot({ path: 'test-results/ranked-narrow.png', fullPage: true });

  // Back returns cleanly to player list.
  await page.getByRole('button', { name: '← Back to Player List', exact: true }).click();
  await expect(page.getByRole('button', { name: 'Ranked search', exact: true })).toBeVisible();
  expect(errors).toEqual([]);
});

test('explicit distributed opt-in with disclosure, worker stats, and partial shard warning blocks export', async ({ page }) => {
  const errors: string[] = [];
  page.on('pageerror', (err) => errors.push(err.message));

  await setup(page, { clusterConfigured: true });
  await page.getByRole('button', { name: 'Ranked search', exact: true }).click();

  // Local still default even when cluster is configured.
  await expect(page.getByRole('radio', { name: /Local/ })).toBeChecked();
  await expect(page.getByRole('radio', { name: /Distributed/ })).toBeEnabled();

  await page.getByRole('radio', { name: /Distributed/ }).check();
  await expect(page.getByText('Data disclosure:', { exact: false })).toBeVisible();
  await expect(page.getByText('No raw save file', { exact: false })).toBeVisible();

  // Submitting without opt-in is blocked client-side (no ranked_search IPC call).
  await page.getByRole('button', { name: 'Run ranked search', exact: true }).click();
  await expect(page.getByText(/opt in/i).first()).toBeVisible();
  const blockedCount = await page.evaluate(
    () => (window as any).__rankedMock.calls.filter((c: any) => c.command === 'ranked_search').length,
  );
  expect(blockedCount).toBe(0);

  // Opt in and run distributed search.
  await page.getByRole('checkbox', { name: /I opt in/i }).check();
  await page.evaluate(() => {
    (window as any).__rankedMock.nextOutcome = {
      outcome: {
        ranking: {
          hits: [
            { id: 102, score: 710 },
            { id: 100, score: 665 },
          ],
          missing: [],
          matched: 2,
          scanned: 6,
          complete: true,
        },
        mode: 'distributed',
        hedges: 1,
        workers: ['worker-a', 'worker-b'],
        elapsed_ms: 142,
      },
      excluded: 0,
    };
  });

  await page.getByRole('button', { name: 'Run ranked search', exact: true }).click();
  const results = page.getByRole('region', { name: 'Ranked search results' });
  await expect(results).toContainText('Distributed');
  await expect(results).toContainText('worker-a, worker-b');
  await expect(results).toContainText('142ms');
  await expect(page.getByRole('button', { name: 'Export all CSV', exact: true })).toBeEnabled();

  await page.screenshot({ path: 'test-results/ranked-cluster.png', fullPage: true });

  // Partial shard outcome warns clearly and disables CSV export.
  await page.evaluate(() => {
    (window as any).__rankedMock.nextOutcome = {
      outcome: {
        ranking: {
          hits: [{ id: 102, score: 710 }],
          missing: [3, 7],
          matched: 1,
          scanned: 4,
          complete: false,
        },
        mode: 'distributed',
        hedges: 2,
        workers: ['worker-a'],
        elapsed_ms: 30_005,
      },
      excluded: 0,
    };
  });
  await page.getByRole('button', { name: 'Run ranked search', exact: true }).click();
  await expect(results).toContainText('Partial result:');
  await expect(results).toContainText('3, 7');
  await expect(page.getByRole('button', { name: 'Export all CSV', exact: true })).toBeDisabled();

  await page.screenshot({ path: 'test-results/ranked-partial.png', fullPage: true });
  expect(errors).toEqual([]);
});
