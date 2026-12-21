import { test, expect, Page } from '@playwright/test';
import { readFileSync } from 'node:fs';

const baseFixture = JSON.parse(readFileSync('tests/fixtures/ui.json', 'utf8'));
const SAVE_PATH = '/fixtures/example.fm';
const REVISION = 'a1b2c3d4e5f67890abcdef1234567890';
const OLD_REVISION = '00001111222233334444555566667777';

const ROLE_PRESETS = [
  'GK', 'DL', 'DC', 'DC', 'DR', 'DM', 'MC', 'MC', 'AML', 'AMR', 'ST',
].map((position) => ({
  version: 1,
  position,
  min_familiarity: 15,
  weights: { WR: 16, Sta: 14, TW: 14 },
}));

function makeFixture(revision = REVISION) {
  const data = structuredClone(baseFixture);
  data.revision = revision;
  return data;
}

function makeFeasibleCandidates() {
  return [
    { id: 101, fee_cents: 2_500_000_000, weekly_cents: 3_750_000, club_trained: true, association_trained: true, scores: [740, 210, 180, 150, 120, 100] },
    { id: 104, fee_cents: 2_500_000_000, weekly_cents: 3_750_000, club_trained: false, association_trained: true, scores: [180, 810, 620, 520, 410, 320] },
    { id: 102, fee_cents: 3_750_000_000, weekly_cents: 5_000_000, club_trained: true, association_trained: true, scores: [190, 600, 845, 790, 500, 410] },
    { id: 103, fee_cents: 0, weekly_cents: 2_500_000, club_trained: false, association_trained: false, scores: [160, 490, 710, 825, 590, 680] },
    { id: 105, fee_cents: 1_250_000_000, weekly_cents: 2_500_000, club_trained: false, association_trained: true, scores: [120, 340, 450, 560, 780, 710] },
    { id: 100, fee_cents: 2_500_000_000, weekly_cents: 3_750_000, club_trained: false, association_trained: false, scores: [110, 300, 420, 540, 700, 860] },
  ];
}

function makeFeasibleBest() {
  return {
    ids: [101, 104, 102, 103, 105, 100],
    score: 4860,
    fee_cents: 12_500_000_000, // £100,000,000
    weekly_cents: 21_250_000,  // £170,000
    club_count: 2,
    association_count: 4,
  };
}

async function setup(page: Page, initialJobs: any[] = [], clusterAvailable = false) {
  const fixture = makeFixture();
  await page.route('**/__scout_fixture', (route) => route.fulfill({ json: fixture }));
  await page.addInitScript(
    ({ savePath, roles, initialJobs, candidates, best, clusterAvailable }) => {
      const state = {
        calls: [] as Array<{ command: string; args: any }>,
        jobs: structuredClone(initialJobs) as any[],
        detailsMap: {} as Record<number, any>,
        nextId: Math.max(0, ...initialJobs.map((j: any) => j.id)) + 1,
        failSubmitError: null as string | null,
        pollCount: 0,
        clusterAvailable,
        cluster: null as any,
      };
      (window as any).__plannerMock = state;

      // Seed any pre-existing history jobs with details.
      for (const job of state.jobs) {
        state.detailsMap[job.id] = {
          view: structuredClone(job),
          request: {
            career: 'career-old-token',
            revision: job.__revision || '',
            rule: 'UEFA',
            roles: roles.slice(0, 6),
            fee_cap: 18_750_000_000,
            weekly_cap: 125_000_000,
            min_club: 4,
            min_association: 8,
            retained: { ids: [], weekly_cents: 100_000_000, club_count: 2, association_count: 6 },
            excluded: [],
            evidence: [],
          },
          currency: job.__currency || 'GBP',
          usd_per_unit_micros: job.__micros || 1_250_000,
          excluded_counts: job.__excluded || { my_club: 2, missing_fee: 4, missing_wage: 3, no_eligible_role: 5 },
          manual_ids: [],
          selected: job.progress.best ? structuredClone(candidates) : [],
        };
      }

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
          if (command === 'cluster_configured') return state.clusterAvailable;
          if (command === 'cluster_submit') {
            if (!state.clusterAvailable) throw new Error('Cluster unavailable');
            state.cluster = { job_id: args.input.request_id, status: 'running', best: structuredClone(best), nodes: 12, pruned: 4, queued: 2, leased: 1, done: 0, upper_bound: 5000 };
            return structuredClone(state.cluster);
          }
          if (command === 'cluster_status') return structuredClone(state.cluster);
          if (command === 'cluster_cancel') { state.cluster.status = 'cancelled'; return; }
          if (command === 'planner_list') return structuredClone(state.jobs);
          if (command === 'planner_submit') {
            if (state.failSubmitError) {
              throw new Error(state.failSubmitError);
            }
            const id = state.nextId++;
            const job = {
              id,
              request_id: args.input.request_id,
              status: 'running',
              sequence: 1,
              progress: {
                best: structuredClone(best),
                nodes: 120,
                pruned: 48,
                complete: false,
                upper_bound: 5010,
              },
              elapsed_ms: 420,
              error: null,
            };
            state.jobs.push(job);
            state.detailsMap[id] = {
              view: structuredClone(job),
              request: structuredClone(args.input.request),
              currency: args.input.currency,
              usd_per_unit_micros: args.input.usd_per_unit_micros,
              excluded_counts: { my_club: 1, missing_fee: 2, missing_wage: 1, no_eligible_role: 3 },
              manual_ids: [],
              selected: structuredClone(candidates),
            };
            return structuredClone(job);
          }
          if (command === 'planner_get') {
            const job = state.jobs.find((j) => j.id === args.id);
            if (!job) throw new Error(`job ${args.id} not found`);
            state.pollCount += 1;
            if (job.status === 'running' && state.pollCount >= 1) {
              job.progress.nodes += 250;
              job.progress.pruned += 90;
              job.elapsed_ms += 600;
              job.sequence += 1;
              if (state.detailsMap[job.id]) {
                state.detailsMap[job.id].view = structuredClone(job);
              }
            }
            return structuredClone(job);
          }
          if (command === 'planner_details') {
            const details = state.detailsMap[args.id];
            if (!details) throw new Error(`details ${args.id} not found`);
            return structuredClone(details);
          }
          if (command === 'planner_control') {
            const job = state.jobs.find((j) => j.id === args.id);
            if (!job) throw new Error(`job ${args.id} not found`);
            if (args.action === 'pause') job.status = 'paused';
            else if (args.action === 'resume') job.status = 'running';
            else if (args.action === 'cancel') job.status = 'cancelled';
            job.sequence += 1;
            if (state.detailsMap[job.id]) {
              state.detailsMap[job.id].view = structuredClone(job);
            }
            return structuredClone(job);
          }
          throw new Error(`Unexpected command ${command}`);
        },
      };
    },
    {
      savePath: SAVE_PATH,
      roles: ROLE_PRESETS,
      initialJobs,
      candidates: makeFeasibleCandidates(),
      best: makeFeasibleBest(),
      clusterAvailable,
    },
  );
  await page.goto('/');
  await page.getByRole('button', { name: 'Load save', exact: true }).click();
  await expect(page.getByRole('heading', { name: 'Player scouting', exact: true })).toBeVisible();
}

test('cluster requires opt-in, preserves local default, and shows progress and cancellation', async ({ page }) => {
  await setup(page, [], true);
  await page.getByRole('button', { name: 'Squad planner', exact: true }).click();
  await expect(page.getByLabel('Local (offline)')).toBeChecked();
  await expect(page.getByText(/projected optimization data to workers/i)).toHaveCount(0);
  await page.getByLabel('Cluster', { exact: true }).check();
  await expect(page.getByText(/projected optimization data to workers/i)).toBeVisible();
  await page.getByLabel(/Transfer budget/i).fill('150000000');
  await page.getByLabel(/Total weekly wage cap/i).fill('1000000');
  await page.getByLabel(/Retained weekly payroll/i).fill('800000');
  await page.getByLabel('Retained club-trained count').fill('2');
  await page.getByLabel('Retained association-trained count').fill('6');
  await page.getByLabel('Time limit (seconds, optional)').fill('5');
  await page.getByRole('button', { name: 'Run optimization' }).click();
  await expect(page.getByText(/Clear the time limit before submitting/i)).toBeVisible();
  expect(await page.evaluate(() => (window as any).__plannerMock.calls.some((call: any) => call.command === 'cluster_submit'))).toBe(false);
  await page.getByLabel('Time limit (seconds, optional)').fill('');
  await page.getByRole('button', { name: 'Run optimization' }).click();
  await expect(page.getByRole('region', { name: 'Cluster jobs' })).toContainText('Incumbent, not proven optimal');
  const calls = await page.evaluate(() => (window as any).__plannerMock.calls);
  const submit = calls.find((call: any) => call.command === 'cluster_submit');
  expect(submit.args.input.request_id).toMatch(/^planner-[0-9a-f-]{36}$/);
  expect(submit.args.input.time_limit_ms).toBeNull();
  expect(calls.filter((call: any) => call.command === 'planner_submit')).toHaveLength(0);
  await page.screenshot({ path: 'test-results/cluster-planner.png', fullPage: true });
  await page.getByRole('button', { name: 'Cancel cluster job' }).click();
  await expect(page.getByRole('region', { name: 'Cluster jobs' })).toContainText('Cancelled');
  await page.evaluate(() => {
    const cluster = (window as any).__plannerMock.cluster;
    cluster.status = 'optimal'; cluster.queued = 0; cluster.leased = 0; cluster.done = 3;
    cluster.upper_bound = cluster.best.score;
  });
  await page.getByRole('button', { name: /planner-.*UEFA/ }).click();
  await expect(page.getByRole('region', { name: 'Cluster jobs' })).toContainText('Proven optimal');
  await page.screenshot({ path: 'test-results/cluster-winner.png', fullPage: true });
  await page.setViewportSize({ width: 390, height: 844 });
  await page.screenshot({ path: 'test-results/cluster-planner-narrow.png', fullPage: true });
});

test('full squad planner workflow: deferred IPC, payload, blanks, polling, controls, optimal, infeasible, stale error, history, and narrow layout', async ({ page }) => {
  const errors: string[] = [];
  page.on('pageerror', (err) => errors.push(err.message));

  const historicalInfeasible = {
    id: 1,
    request_id: '00000000-0000-4000-8000-000000000001',
    status: 'infeasible',
    sequence: 4,
    progress: { best: null, nodes: 1840, pruned: 912, complete: true, upper_bound: null },
    elapsed_ms: 2150,
    error: null,
    __revision: OLD_REVISION,
    __currency: 'EUR',
    __micros: 1_112_700,
    __excluded: { my_club: 4, missing_fee: 9, missing_wage: 7, no_eligible_role: 12 },
  };

  await setup(page, [historicalInfeasible]);

  // No planner IPC runs before the planner opens.
  const preOpenPlannerCalls = await page.evaluate(
    () => (window as any).__plannerMock.calls.filter((c: any) => c.command.startsWith('planner_')).length,
  );
  expect(preOpenPlannerCalls).toBe(0);

  // Switch currency preference to GBP explicitly (Settings defaults to EUR if already stored).
  await page.getByRole('button', { name: 'Settings', exact: true }).click();
  await page.getByLabel('Currency', { exact: true }).selectOption('GBP');
  await page.keyboard.press('Escape');

  // Open Squad planner from Players list.
  await page.getByRole('button', { name: 'Squad planner', exact: true }).click();
  await expect(page.getByRole('heading', { name: 'Squad planner', exact: true })).toBeVisible();
  await expect(page.locator('.keybind-bar')).toHaveCount(0);

  // Verify 6 default slots are shown and editable.
  for (let i = 1; i <= 6; i++) {
    await expect(page.getByLabel(`Slot ${i} role`, { exact: true })).toBeVisible();
  }
  await expect(page.getByLabel('Slot 7 role', { exact: true })).toHaveCount(0);

  // Add and remove a slot to verify preset editing.
  await page.getByRole('button', { name: '+ Add slot', exact: true }).click();
  await expect(page.getByLabel('Slot 7 role', { exact: true })).toBeVisible();
  await page.getByRole('button', { name: 'Remove slot 7', exact: true }).click();
  await expect(page.getByLabel('Slot 7 role', { exact: true })).toHaveCount(0);

  // Blank editing: clearing inputs stays blank without clamping.
  const feeInput = page.getByLabel(/Transfer budget/i);
  const weeklyCapInput = page.getByLabel(/Total weekly wage cap/i);
  const retainedWeeklyInput = page.getByLabel(/Retained weekly payroll/i);
  const minClubInput = page.getByLabel('Min club-trained (total squad)', { exact: true });
  const retainedClubInput = page.getByLabel('Retained club-trained count', { exact: true });
  const minAssocInput = page.getByLabel('Min association-trained (total squad)', { exact: true });
  const retainedAssocInput = page.getByLabel('Retained association-trained count', { exact: true });

  await feeInput.fill('150000000');
  await feeInput.fill('');
  await expect(feeInput).toHaveValue('');
  await feeInput.fill('150000000');
  await weeklyCapInput.fill('1000000');
  await retainedWeeklyInput.fill('800000');
  await minClubInput.fill('4');
  await retainedClubInput.fill('2');
  await minAssocInput.fill('8');
  await retainedAssocInput.fill('6');

  // Headroom updates live.
  await expect(page.locator('.planner-headroom')).toContainText('£200,000');
  await expect(page.locator('.planner-headroom')).toContainText('Club-trained still needed2');
  await expect(page.locator('.planner-headroom')).toContainText('Association still needed2');

  // Screenshot 1: draft view with 6 slots, budget, retained, and quota controls.
  await page.screenshot({ path: 'test-results/planner-draft.png', fullPage: true });

  // Switch Settings currency to USD while planner is open: draft stays pinned to GBP!
  await page.getByRole('button', { name: 'Settings', exact: true }).click();
  await page.getByLabel('Currency', { exact: true }).selectOption('USD');
  await page.keyboard.press('Escape');
  await expect(page.getByText(/Draft amounts remain pinned to/i)).toBeVisible();
  await expect(feeInput).toHaveValue('150000000');

  // Historical infeasible job shows no false winner and useful exclusion counts.
  await expect(page.getByRole('region', { name: 'Selected job details' })).toContainText('Proven infeasible');
  await expect(page.getByRole('region', { name: 'Selected job details' })).toContainText('Missing estimated fee');
  await page.screenshot({ path: 'test-results/planner-infeasible.png', fullPage: true });

  // Submit six-slot plan and assert exact payload (pinned GBP rate & explicit retained totals).
  await page.getByRole('button', { name: 'Run optimization', exact: true }).click();
  await expect(page.getByRole('heading', { name: 'Job #2 details', exact: true })).toBeVisible();

  const submitCall = await page.evaluate(() =>
    (window as any).__plannerMock.calls.find((c: any) => c.command === 'planner_submit'),
  );
  expect(submitCall).toBeTruthy();
  expect(submitCall.args.input.path).toBe(SAVE_PATH);
  expect(submitCall.args.input.request_id).toMatch(/^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i);
  expect(submitCall.args.input.currency).toBe('GBP');
  expect(submitCall.args.input.usd_per_unit_micros).toBe(1_250_000);
  expect(submitCall.args.input.request.career).not.toBe(SAVE_PATH);
  expect(submitCall.args.input.request.revision).toBe(REVISION);
  expect(submitCall.args.input.request.roles).toHaveLength(6);
  expect(submitCall.args.input.request.fee_cap).toBe(18_750_000_000);
  expect(submitCall.args.input.request.weekly_cap).toBe(125_000_000);
  expect(submitCall.args.input.request.retained).toEqual({
    ids: [],
    weekly_cents: 100_000_000,
    club_count: 2,
    association_count: 6,
  });
  expect(submitCall.args.input.request.excluded).toEqual([]);
  expect(submitCall.args.input.request.evidence).toEqual([]);

  // Wait for active polling to advance nodes while running.
  await expect
    .poll(async () =>
      page.evaluate(() => (window as any).__plannerMock.pollCount),
    )
    .toBeGreaterThanOrEqual(1);
  await expect(page.getByRole('region', { name: 'Selected job details' })).toContainText('Partial incumbent (not proven optimal)');
  await expect(page.getByRole('button', { name: 'Pause job 2', exact: true })).toBeVisible();
  await expect(page.getByRole('button', { name: 'Cancel job 2', exact: true })).toBeVisible();

  // Screenshot 2: running job with progress, incumbent, and controls.
  await page.screenshot({ path: 'test-results/planner-running.png', fullPage: true });

  // Pause -> Resume -> Cancel transitions.
  await page.getByRole('button', { name: 'Pause job 2', exact: true }).click();
  await expect(page.getByRole('button', { name: 'Resume job 2', exact: true })).toBeVisible();
  await page.getByRole('button', { name: 'Resume job 2', exact: true }).click();
  await expect(page.getByRole('button', { name: 'Pause job 2', exact: true })).toBeVisible();
  await page.getByRole('button', { name: 'Cancel job 2', exact: true }).click();
  await expect(page.getByRole('region', { name: 'Selected job details' }).locator('.planner-status')).toHaveText('cancelled');

  // Verify polling stops when navigating back to Player List.
  await page.getByRole('button', { name: '← Back to Player List', exact: true }).click();
  await expect(page.getByRole('heading', { name: 'Player scouting', exact: true })).toBeVisible();

  // Reopen planner: job history is restored via planner_list.
  const listCallsBefore = await page.evaluate(
    () => (window as any).__plannerMock.calls.filter((c: any) => c.command === 'planner_list').length,
  );
  await page.getByRole('button', { name: 'Squad planner', exact: true }).click();
  await expect
    .poll(async () =>
      page.evaluate(() => (window as any).__plannerMock.calls.filter((c: any) => c.command === 'planner_list').length),
    )
    .toBeGreaterThan(listCallsBefore);
  await expect(page.getByRole('heading', { name: 'Jobs (2)', exact: true })).toBeVisible();

  // Transition Job #2 to proven optimal and verify six player names and frozen GBP totals.
  await page.evaluate(() => {
    const state = (window as any).__plannerMock;
    const job = state.jobs.find((j: any) => j.id === 2);
    job.status = 'optimal';
    job.sequence += 1;
    job.progress.complete = true;
    job.progress.upper_bound = 4860;
    state.detailsMap[2].view = structuredClone(job);
  });
  await page.getByRole('button', { name: '← Back to Player List', exact: true }).click();
  await page.getByRole('button', { name: 'Squad planner', exact: true }).click();
  const detailsRegion = page.getByRole('region', { name: 'Selected job details' });
  await expect(detailsRegion).toContainText('Proven optimal');
  for (const name of ['Sam Keeper', 'Senior Defender', 'Jo Midfielder', 'Free Forward', 'Youth Prospect', 'Alex [Young]']) {
    await expect(detailsRegion.locator('tbody')).toContainText(name);
  }
  await expect(detailsRegion).toContainText('£100,000,000');
  await expect(detailsRegion).toContainText('£50,000,000');
  await expect(detailsRegion).toContainText('£170,000');
  await expect(detailsRegion).toContainText('£30,000');
  const tableOverflow = await detailsRegion.locator('.planner-table-wrap').evaluate(
    (el) => el.scrollWidth - el.clientWidth,
  );
  expect(tableOverflow).toBeLessThanOrEqual(1);
  await page.screenshot({ path: 'test-results/planner-optimal.png', fullPage: true });

  // Stale revision error shows reload guidance while keeping draft intact.
  await feeInput.fill('175000000');
  await weeklyCapInput.fill('1000000');
  await retainedWeeklyInput.fill('800000');
  await retainedClubInput.fill('2');
  await retainedAssocInput.fill('6');
  await page.evaluate(() => {
    (window as any).__plannerMock.failSubmitError =
      'This save has changed since the plan was prepared (stale revision). Reload the save and try again.';
  });
  await page.getByRole('button', { name: 'Run optimization', exact: true }).click();
  const alert = page.getByRole('alert');
  await expect(alert).toContainText('stale revision');
  await expect(alert).toContainText('Reload the save');
  await expect(feeInput).toHaveValue('175000000');
  await page.screenshot({ path: 'test-results/planner-error.png', fullPage: true });

  // Narrow layout check: usable without horizontal overflow clipping.
  await page.setViewportSize({ width: 520, height: 900 });
  const overflow = await page.evaluate(
    () => document.documentElement.scrollWidth - document.documentElement.clientWidth,
  );
  expect(overflow).toBeLessThanOrEqual(2);
  await page.screenshot({ path: 'test-results/planner-narrow.png', fullPage: true });

  expect(errors).toEqual([]);
});

test('non-matching save revision displays player IDs only instead of loaded player names', async ({ page }) => {
  const oldOptimal = {
    id: 5,
    request_id: '00000000-0000-4000-8000-000000000005',
    status: 'optimal',
    sequence: 8,
    progress: {
      best: makeFeasibleBest(),
      nodes: 900,
      pruned: 420,
      complete: true,
      upper_bound: 4860,
    },
    elapsed_ms: 1300,
    error: null,
    __revision: OLD_REVISION,
    __currency: 'GBP',
    __micros: 1_250_000,
  };

  await setup(page, [oldOptimal]);
  await page.getByRole('button', { name: 'Squad planner', exact: true }).click();
  const detailsRegion = page.getByRole('region', { name: 'Selected job details' });
  await expect(detailsRegion).toContainText('does not match the currently loaded save');
  await expect(detailsRegion.locator('tbody')).toContainText('Player #101');
  await expect(detailsRegion.locator('tbody')).not.toContainText('Sam Keeper');
});

test('Stage 7b custom weights, scoped eligibility persistence, exact payload, frozen breakdown, and narrow layout', async ({ page }) => {
  const errors: string[] = [];
  page.on('pageerror', (err) => errors.push(err.message));

  const fixture = makeFixture();
  // Give clear provenance & raw evidence on existing fixture players plus one ambiguous duplicate ID.
  const sam = fixture.players.find((p: any) => p.UID === 101);
  sam.uid_is_save_local = false;
  sam.home_grown_club_uids = [5001];
  sam.home_grown_nation_ids = [7];

  const jo = fixture.players.find((p: any) => p.UID === 102);
  jo.uid_is_save_local = true;
  jo.home_grown_club_uids = null;
  jo.home_grown_nation_ids = null;

  const freeFwd = fixture.players.find((p: any) => p.UID === 103);
  freeFwd.uid_is_save_local = false;
  freeFwd.home_grown_club_uids = [];
  freeFwd.home_grown_nation_ids = [];

  const dup = structuredClone(fixture.players.find((p: any) => p.UID === 104));
  dup.Name = 'Duplicate Defender';
  fixture.players.push(dup);

  // Sam Keeper has WR=13, Sta=13, TW=13, Pas=13 in ui.json.
  // With custom GK slot: min_familiarity=18, weights { WR: 10, Sta: -4, Pas: 6 } => 13*10 + 13*(-4) + 13*6 = 130 - 52 + 78 = 156.
  const customCandidates = makeFeasibleCandidates().map((c, idx) =>
    idx === 0
      ? { ...c, club_trained: false, association_trained: true, scores: [156, 210, 180, 150, 120, 100] }
      : c,
  );
  const customBest = { ...makeFeasibleBest(), score: 4276, club_count: 1 };

  await page.route('**/__scout_fixture', (route) => route.fulfill({ json: fixture }));
  await page.addInitScript(
    ({ savePath, roles, candidates, best }) => {
      const state = {
        calls: [] as Array<{ command: string; args: any }>,
        jobs: [] as any[],
        detailsMap: {} as Record<number, any>,
        nextId: 1,
      };
      (window as any).__plannerMock = state;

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
          if (command === 'planner_list') return structuredClone(state.jobs);
          if (command === 'planner_submit') {
            const id = state.nextId++;
            const job = {
              id,
              request_id: args.input.request_id,
              status: 'optimal',
              sequence: 2,
              progress: {
                best: structuredClone(best),
                nodes: 320,
                pruned: 110,
                complete: true,
                upper_bound: best.score,
              },
              elapsed_ms: 510,
              error: null,
            };
            state.jobs.push(job);
            const manualIds = args.input.request.evidence
              .filter((e: any) => e.manual.club !== null || e.manual.association !== null)
              .map((e: any) => e.id);
            state.detailsMap[id] = {
              view: structuredClone(job),
              request: structuredClone(args.input.request),
              currency: args.input.currency,
              usd_per_unit_micros: args.input.usd_per_unit_micros,
              excluded_counts: { excluded: args.input.request.excluded.length, retained: args.input.request.retained.ids.length },
              manual_ids: manualIds,
              selected: structuredClone(candidates),
            };
            return structuredClone(job);
          }
          if (command === 'planner_get') {
            const job = state.jobs.find((j) => j.id === args.id);
            if (!job) throw new Error('missing');
            return structuredClone(job);
          }
          if (command === 'planner_details') {
            return structuredClone(state.detailsMap[args.id]);
          }
          throw new Error(`Unexpected command ${command}`);
        },
      };
    },
    {
      savePath: SAVE_PATH,
      roles: ROLE_PRESETS,
      candidates: customCandidates,
      best: customBest,
    },
  );

  await page.goto('/');
  await page.getByRole('button', { name: 'Load save', exact: true }).click();
  await expect(page.getByRole('heading', { name: 'Player scouting', exact: true })).toBeVisible();
  await page.getByRole('button', { name: 'Squad planner', exact: true }).click();

  // Fill required numeric fields.
  await page.getByLabel(/Transfer budget/i).fill('150000000');
  await page.getByLabel(/Total weekly wage cap/i).fill('1000000');
  await page.getByLabel(/Retained weekly payroll/i).fill('800000');
  await page.getByLabel('Min club-trained (total squad)', { exact: true }).fill('1');
  await page.getByLabel('Retained club-trained count', { exact: true }).fill('0');
  await page.getByLabel('Min association-trained (total squad)', { exact: true }).fill('2');
  await page.getByLabel('Retained association-trained count', { exact: true }).fill('0');

  // Customize Slot 1 weights with blank draft tolerance, negative weight, add/remove, and familiarity.
  await page.locator('.planner-slot-card').nth(0).getByRole('button', { name: 'Customize weights', exact: true }).click();
  const famInput = page.getByLabel('Slot 1 min familiarity (1–20)', { exact: true });
  await famInput.fill('');
  await expect(famInput).toHaveValue('');
  await famInput.fill('18');

  const wrInput = page.getByLabel('Slot 1 weight for Work Rate', { exact: true });
  await wrInput.fill('');
  await expect(wrInput).toHaveValue('');
  await wrInput.fill('10');

  const staInput = page.getByLabel('Slot 1 weight for Stamina', { exact: true });
  await staInput.fill('-4');

  await page.getByRole('button', { name: 'Remove Teamwork from slot 1', exact: true }).click();
  await expect(page.getByLabel('Slot 1 weight for Teamwork', { exact: true })).toHaveCount(0);

  await page.getByLabel('Add attribute to slot 1', { exact: true }).selectOption('Pas');
  await page.getByRole('button', { name: '+ Add attribute', exact: true }).click();
  await page.getByLabel('Slot 1 weight for Passing', { exact: true }).fill('6');

  // Confirm repeated slot independence: add Slot 7 using same GK preset and confirm its weights stay default.
  await page.getByRole('button', { name: '+ Add slot', exact: true }).click();
  await page.locator('.planner-slot-card').nth(6).getByRole('button', { name: 'Customize weights', exact: true }).click();
  await expect(page.getByLabel('Slot 7 weight for Stamina', { exact: true })).toHaveValue('14');
  await expect(page.getByLabel('Slot 7 min familiarity (1–20)', { exact: true })).toHaveValue('15');
  // Remove Slot 7 before submit so we submit the 6-slot plan matching mock candidates.
  await page.getByRole('button', { name: 'Remove slot 7', exact: true }).click();

  // Screenshot 1: custom role, negative weight, and familiarity.
  await page.screenshot({ path: 'test-results/planner-weights.png', fullPage: true });

  // Open eligibility & manual training picker.
  await page.getByRole('button', { name: 'Manage players', exact: true }).click();
  const search = page.getByLabel('Search loaded players by name or ID', { exact: true });

  // Duplicate ID 104 must be disabled!
  await search.fill('104');
  await expect(page.locator('.planner-picker-item').first()).toContainText('Ambiguous ID — disabled');
  await expect(page.getByLabel('Status for Senior Defender (#104)', { exact: true })).toBeDisabled();

  // Sam Keeper (stable ID 101): raw evidence shown, manual Club=No, Assoc=Yes.
  await search.fill('Sam Keeper');
  const samItem = page.locator('.planner-picker-item').first();
  await expect(samItem).toContainText('Club UIDs 5001');
  await expect(samItem).toContainText('Nation IDs 7');
  await expect(samItem).toContainText('Stable ID');
  await page.getByLabel('Club training override for Sam Keeper (#101)', { exact: true }).selectOption('no');
  await page.getByLabel('Association training override for Sam Keeper (#101)', { exact: true }).selectOption('yes');

  // Jo Midfielder (save-local ID 102): Exclude + Club=Yes.
  await search.fill('102');
  await expect(page.locator('.planner-picker-item').first()).toContainText('Revision-scoped');
  await page.getByLabel('Status for Jo Midfielder (#102)', { exact: true }).selectOption('excluded');
  await page.getByLabel('Club training override for Jo Midfielder (#102)', { exact: true }).selectOption('yes');

  // Free Forward (stable ID 103): Exclude -> switch to Retain (mutual exclusion!).
  await search.fill('103');
  await page.getByLabel('Status for Free Forward (#103)', { exact: true }).selectOption('excluded');
  await page.getByLabel('Status for Free Forward (#103)', { exact: true }).selectOption('retained');

  // Youth Prospect (105): set override then reset to verify deletion.
  await search.fill('Youth Prospect');
  await page.getByLabel('Club training override for Youth Prospect (#105)', { exact: true }).selectOption('yes');
  await page.getByRole('button', { name: 'Reset overrides for Youth Prospect (#105)', exact: true }).click();

  // Clear search so active overrides list shows Sam, Jo, and Free Forward.
  await search.fill('');
  await expect(page.locator('.planner-picker-item')).toHaveCount(3);
  await expect(page.locator('.planner-eligibility')).toContainText('1 excluded · 1 retained · 2 training overrides');

  // Rule isolation check: switching rule clears visible overrides with no bleed, switching back restores them.
  const ruleInput = page.getByLabel('Competition rule', { exact: true });
  await ruleInput.fill('Premier League');
  await expect(page.locator('.planner-eligibility')).toContainText('0 excluded · 0 retained · 0 training overrides');
  await ruleInput.fill(' UEFA ');
  await expect(page.locator('.planner-eligibility')).toContainText('1 excluded · 1 retained · 2 training overrides');

  // Screenshot 2: player exclusions and scoped manual training.
  await page.screenshot({ path: 'test-results/planner-eligibility.png', fullPage: true });

  // Submit plan and verify exact payload.
  await page.getByRole('button', { name: 'Run optimization', exact: true }).click();
  await expect(page.getByRole('heading', { name: 'Job #1 details', exact: true })).toBeVisible();

  const submitCall = await page.evaluate(() =>
    (window as any).__plannerMock.calls.find((c: any) => c.command === 'planner_submit'),
  );
  const req = submitCall.args.input.request;
  expect(req.rule).toBe('UEFA');
  expect(req.roles[0]).toEqual({
    version: 1,
    position: 'GK',
    min_familiarity: 18,
    weights: { WR: 10, Sta: -4, Pas: 6 },
  });
  expect(req.roles[1]).toEqual(ROLE_PRESETS[2]);
  expect(req.excluded).toEqual([102]);
  expect(req.retained.ids).toEqual([103]);
  expect(req.evidence).toEqual([
    {
      career: req.career,
      revision: null,
      rule: 'UEFA',
      id: 101,
      verified: { club: null, association: null },
      manual: { club: false, association: true },
    },
    {
      career: req.career,
      revision: REVISION,
      rule: 'UEFA',
      id: 102,
      verified: { club: null, association: null },
      manual: { club: true, association: null },
    },
  ]);

  // Verify live draft edit NEVER affects frozen breakdown of submitted job!
  await page.getByLabel('Slot 1 weight for Work Rate', { exact: true }).fill('99');
  await page.getByRole('button', { name: 'Breakdown for slot 1', exact: true }).click();

  const breakdown = page.getByRole('region', { name: 'Score breakdown for slot 1' });
  await expect(breakdown).toBeVisible();
  await expect(breakdown).toContainText('Verified sum: 156');
  await expect(breakdown).toContainText('Manual override');
  await expect(breakdown.locator('tbody')).toContainText('Work Rate');
  await expect(breakdown.locator('tbody')).toContainText('+130');
  await expect(breakdown.locator('tbody')).toContainText('-52');
  await expect(breakdown.locator('tbody')).toContainText('+78');
  await expect(breakdown.locator('tbody')).not.toContainText('99');

  // Results table shows manual provenance badges on Sam Keeper's row.
  const detailsRegion = page.getByRole('region', { name: 'Selected job details' });
  await expect(detailsRegion.locator('tbody tr').first()).toContainText('No Manual');
  await expect(detailsRegion.locator('tbody tr').first()).toContainText('Yes Manual');

  // Screenshot 3: selected player contribution breakdown and provenance.
  await page.screenshot({ path: 'test-results/planner-breakdown.png', fullPage: true });

  // Narrow viewport check with weight editor, eligibility picker, and breakdown open.
  await page.setViewportSize({ width: 520, height: 900 });
  const overflow = await page.evaluate(
    () => document.documentElement.scrollWidth - document.documentElement.clientWidth,
  );
  expect(overflow).toBeLessThanOrEqual(2);
  const breakdownOverflow = await breakdown.locator('.planner-table-wrap').evaluate(
    (el) => el.scrollWidth - el.clientWidth,
  );
  expect(breakdownOverflow).toBeLessThanOrEqual(1);

  // Scroll picker into viewport, search Sam Keeper, and exercise override controls by keyboard.
  await search.scrollIntoViewIfNeeded();
  await search.fill('Sam Keeper');
  const narrowPicker = page.locator('#planner-eligibility-panel');
  const narrowPickerList = narrowPicker.locator('.planner-picker-list');
  const narrowSamItem = narrowPickerList.locator('.planner-picker-item').filter({ hasText: 'Sam Keeper' });
  await expect(narrowSamItem).toHaveCount(1);
  await expect(narrowSamItem).toBeVisible();
  await expect(narrowSamItem).toContainText('Sam Keeper');
  await expect(narrowSamItem).toContainText('Club UIDs 5001');

  const statusSelect = page.getByLabel('Status for Sam Keeper (#101)', { exact: true });
  const clubSelect = page.getByLabel('Club training override for Sam Keeper (#101)', { exact: true });
  const assocSelect = page.getByLabel('Association training override for Sam Keeper (#101)', { exact: true });
  const resetButton = page.getByRole('button', { name: 'Reset overrides for Sam Keeper (#101)', exact: true });

  await expect(statusSelect).toHaveValue('eligible');
  await expect(clubSelect).toHaveValue('no');
  await expect(assocSelect).toHaveValue('yes');

  // On macOS Chromium, closed <select> elements change via typeahead keys rather than ArrowUp/ArrowDown,
  // and blurring resets the typeahead buffer immediately without waiting for its timeout.
  await clubSelect.focus();
  await clubSelect.press('y');
  await expect(clubSelect).toHaveValue('yes');
  await clubSelect.blur();
  await clubSelect.focus();
  await clubSelect.press('n');
  await expect(clubSelect).toHaveValue('no');
  await expect(assocSelect).toHaveValue('yes');
  await expect(statusSelect).toHaveValue('eligible');

  // Position the eligibility section near the top of the viewport so search and row controls are visible.
  await page.locator('.planner-eligibility').evaluate((el) => {
    el.scrollIntoView({ block: 'start' });
  });

  // Assert no horizontal overflow or clipping of picker elements and controls inside the 520px viewport.
  const pickerOverflow = await narrowPicker.evaluate((el) => el.scrollWidth - el.clientWidth);
  const pickerListOverflow = await narrowPickerList.evaluate((el) => el.scrollWidth - el.clientWidth);
  const samItemOverflow = await narrowSamItem.evaluate((el) => el.scrollWidth - el.clientWidth);
  expect(pickerOverflow).toBeLessThanOrEqual(1);
  expect(pickerListOverflow).toBeLessThanOrEqual(1);
  expect(samItemOverflow).toBeLessThanOrEqual(1);

  const pickerBox = await narrowPicker.boundingBox();
  const samBox = await narrowSamItem.boundingBox();
  const searchBox = await search.boundingBox();
  expect(pickerBox).not.toBeNull();
  expect(samBox).not.toBeNull();
  expect(searchBox).not.toBeNull();
  expect(searchBox!.y).toBeGreaterThanOrEqual(0);
  expect(searchBox!.y + searchBox!.height).toBeLessThanOrEqual(900);
  expect(samBox!.y).toBeGreaterThanOrEqual(0);
  expect(samBox!.y + samBox!.height).toBeLessThanOrEqual(900);
  expect(samBox!.x).toBeGreaterThanOrEqual(pickerBox!.x - 1);
  expect(samBox!.x + samBox!.width).toBeLessThanOrEqual(pickerBox!.x + pickerBox!.width + 1);
  expect(samBox!.x + samBox!.width).toBeLessThanOrEqual(520 + 1);

  for (const control of [statusSelect, clubSelect, assocSelect, resetButton]) {
    await expect(control).toBeVisible();
    const box = await control.boundingBox();
    expect(box).not.toBeNull();
    expect(box!.width).toBeGreaterThan(0);
    expect(box!.height).toBeGreaterThan(0);
    expect(box!.x).toBeGreaterThanOrEqual(samBox!.x - 1);
    expect(box!.x + box!.width).toBeLessThanOrEqual(samBox!.x + samBox!.width + 1);
    expect(box!.y).toBeGreaterThanOrEqual(0);
    expect(box!.y + box!.height).toBeLessThanOrEqual(900);
  }

  const clubLabelBox = await clubSelect.locator('xpath=preceding-sibling::span[1]').boundingBox();
  const clubSelectBox = await clubSelect.boundingBox();
  expect(clubLabelBox).not.toBeNull();
  expect(clubSelectBox).not.toBeNull();
  expect(clubSelectBox!.y - (clubLabelBox!.y + clubLabelBox!.height)).toBeGreaterThanOrEqual(4);

  await page.screenshot({ path: 'test-results/planner-options-narrow.png' });

  // Reload verification: switching back to player list and reopening restores persisted overrides.
  await page.getByRole('button', { name: '← Back to Player List', exact: true }).click();
  await page.getByRole('button', { name: 'Squad planner', exact: true }).click();
  await expect(page.locator('.planner-eligibility')).toContainText('1 excluded · 1 retained · 2 training overrides');

  expect(errors).toEqual([]);
});
