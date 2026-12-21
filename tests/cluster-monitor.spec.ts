import { test, expect, Page } from '@playwright/test';

const BASE_MS = Date.UTC(2026, 11, 21, 14, 0, 0);

function makeHealthyMetrics(atMs = BASE_MS) {
  return {
    at_ms: atMs,
    capacity: 8,
    leased: 5,
    available: 3,
    queued: 6,
    desired_extra_workers: 3,
    workers: [
      {
        worker_id: 'worker-alpha',
        heartbeat_age_ms: 820,
        live: true,
        capacity: 4,
        leased: 3,
        capabilities: ['optimization', 'search'],
      },
      {
        worker_id: 'worker-beta',
        heartbeat_age_ms: 1450,
        live: true,
        capacity: 4,
        leased: 2,
        capabilities: ['search'],
      },
      {
        worker_id: 'worker-gamma',
        heartbeat_age_ms: 42_500,
        live: false,
        capacity: 2,
        leased: 0,
        capabilities: ['optimization'],
      },
    ],
    jobs: [
      {
        job_id: 'planner-opt-001',
        operation: 'optimization',
        status: 'running',
        queued: 2,
        leased: 3,
        done: 4,
        retries: 1,
        expiries: 1,
        checkpoints: 3,
        nodes: 12_450,
        pruned: 4_820,
        incumbent_score: 742,
        upper_bound: 810,
        elapsed_ms: 14_200,
        history: [
          { seq: 1, at_ms: BASE_MS - 12_000, score: 510 },
          { seq: 2, at_ms: BASE_MS - 8_000, score: 625 },
          { seq: 3, at_ms: BASE_MS - 5_000, score: 625 },
          { seq: 4, at_ms: BASE_MS - 2_000, score: 742 },
        ],
      },
      {
        job_id: 'planner-neg-002',
        operation: 'optimization',
        status: 'optimal',
        queued: 0,
        leased: 0,
        done: 6,
        retries: 0,
        expiries: 0,
        checkpoints: 2,
        nodes: 3_110,
        pruned: 1_905,
        incumbent_score: -15,
        upper_bound: -15,
        elapsed_ms: 4_600,
        history: [
          { seq: 1, at_ms: BASE_MS - 30_000, score: -40 },
          { seq: 2, at_ms: BASE_MS - 26_000, score: -15 },
          { seq: 3, at_ms: BASE_MS - 22_000, score: -15 },
        ],
      },
      {
        job_id: 'search-top-003',
        operation: 'search',
        status: 'done',
        queued: 0,
        leased: 0,
        done: 8,
        retries: 0,
        expiries: 0,
        checkpoints: 0,
        nodes: 18_200,
        pruned: 240,
        incumbent_score: null,
        upper_bound: null,
        elapsed_ms: 680,
        history: [],
      },
      {
        job_id: 'planner-zero-cap',
        operation: 'optimization',
        status: 'queued',
        queued: 4,
        leased: 0,
        done: 0,
        retries: 0,
        expiries: 0,
        checkpoints: 0,
        nodes: 0,
        pruned: 0,
        incumbent_score: 0,
        upper_bound: null,
        elapsed_ms: 200,
        history: [{ seq: 1, at_ms: BASE_MS - 100, score: 0 }],
      },
    ],
  };
}

async function setup(
  page: Page,
  options: { configured: boolean; initialMetrics?: any },
) {
  await page.addInitScript(
    ({ configured, initialMetrics }) => {
      const state = {
        calls: [] as string[],
        configured,
        metrics: initialMetrics,
        failError: null as string | null,
      };
      (window as any).__clusterMock = state;

      (window as any).__TAURI_INTERNALS__ = {
        invoke: async (command: string) => {
          state.calls.push(command);
          if (command === 'recent_saves') return [];
          if (command === 'load_preferences') return null;
          if (command === 'quit_app') return;
          if (command === 'cluster_configured') return state.configured;
          if (command === 'cluster_metrics') {
            if (state.failError) throw new Error(state.failError);
            return structuredClone(state.metrics);
          }
          throw new Error(`unexpected command ${command}`);
        },
      };
    },
    { configured: options.configured, initialMetrics: options.initialMetrics ?? null },
  );
  await page.goto('/');
}

test('no initial connection and local-only unconfigured setup guidance before loading a save', async ({ page }) => {
  const errors: string[] = [];
  page.on('pageerror', (err) => errors.push(err.message));

  await setup(page, { configured: false });

  // Usable before loading a save; no metrics/configured IPC until user opens monitor.
  await expect(page.getByRole('heading', { name: 'Your next signing starts here.' })).toBeVisible();
  const preOpen = await page.evaluate(() => (window as any).__clusterMock.calls);
  expect(preOpen).not.toContain('cluster_configured');
  expect(preOpen).not.toContain('cluster_metrics');

  // Safe keyboard focus & Escape in More app actions menu.
  await page.getByRole('button', { name: 'More app actions', exact: true }).click();
  const clusterBtn = page.getByRole('button', { name: 'Cluster monitor', exact: true });
  await expect(clusterBtn).toBeFocused();
  await page.keyboard.press('Escape');
  await expect(page.getByRole('button', { name: 'More app actions', exact: true })).toBeFocused();

  // Reopen and navigate to Cluster monitor.
  await page.getByRole('button', { name: 'More app actions', exact: true }).click();
  await clusterBtn.click();

  await expect(page.getByRole('heading', { name: 'Cluster monitor', exact: true })).toBeVisible();
  await expect(page.getByText('Local only', { exact: true })).toBeVisible();
  await expect(page.getByText('FSS_DATABASE_URL', { exact: false })).toBeVisible();
  await expect(page.getByText('foxy-coordinator', { exact: false })).toBeVisible();
  await expect(page.getByText('foxy-worker', { exact: false })).toBeVisible();

  const afterOpen = await page.evaluate(() => (window as any).__clusterMock.calls);
  expect(afterOpen).toContain('cluster_configured');
  expect(afterOpen).not.toContain('cluster_metrics');

  await page.screenshot({ path: 'test-results/monitor-local.png', fullPage: true });

  // Back returns cleanly to welcome screen when no save is loaded.
  await page.getByRole('button', { name: '← Back', exact: true }).click();
  await expect(page.getByRole('heading', { name: 'Your next signing starts here.' })).toBeVisible();
  expect(errors).toEqual([]);
});

test('live metrics, stale worker, job history, pause, manual refresh, stale error redaction, cleanup, and narrow layout', async ({ page }) => {
  const errors: string[] = [];
  page.on('pageerror', (err) => errors.push(err.message));

  await setup(page, { configured: true, initialMetrics: makeHealthyMetrics() });

  await page.getByRole('button', { name: 'More app actions', exact: true }).click();
  await page.getByRole('button', { name: 'Cluster monitor', exact: true }).click();

  await expect(page.getByRole('heading', { name: 'Cluster monitor', exact: true })).toBeVisible();
  await expect(page.getByText('Live · 3s', { exact: true })).toBeVisible();

  // Capacity summary & limitations.
  const summary = page.getByRole('region', { name: 'Cluster capacity and queue' });
  await expect(summary).toContainText('Capacity');
  await expect(summary).toContainText('8');
  await expect(summary).toContainText('5');
  await expect(summary).toContainText('3');
  await expect(summary).toContainText('6');
  await expect(summary).toContainText('retry backoff');

  // Workers table includes live and stale worker with heartbeat age and utilization.
  const workers = page.getByRole('region', { name: 'Workers' });
  await expect(workers).toContainText('worker-alpha');
  await expect(workers).toContainText('3 / 4 (75%)');
  await expect(workers).toContainText('worker-gamma');
  await expect(workers).toContainText('Stale');
  await expect(workers).toContainText('42.5 s ago');

  // Jobs distinguish search and optimization and show unknown vs zero bounds cleanly.
  const jobs = page.getByRole('region', { name: 'Recent jobs' });
  await expect(jobs).toContainText('planner-opt-001');
  await expect(jobs).toContainText('Optimization');
  await expect(jobs).toContainText('search-top-003');
  await expect(jobs).toContainText('Search');
  await expect(jobs).toContainText('Unknown');
  const jobsWrapOverflow = await jobs.locator('.cm-table-wrap').evaluate(
    (el) => el.scrollWidth - el.clientWidth,
  );
  expect(jobsWrapOverflow).toBeLessThanOrEqual(1);

  await page.screenshot({ path: 'test-results/monitor-live.png', fullPage: true });

  // Selected job history chart & table (first job auto-selected with upper bound and tied points).
  const history = page.getByRole('region', { name: 'Selected job history' });
  await expect(history).toContainText('planner-opt-001');
  await expect(history.getByRole('img', { name: /Incumbent score history/ })).toBeVisible();
  await expect(history).toContainText('Upper bound: 810');
  await expect(history.getByRole('table', { name: 'Incumbent score history table' })).toContainText('625');
  await expect(history.getByRole('table', { name: 'Incumbent score history table' })).toContainText('742');

  await history.scrollIntoViewIfNeeded();
  await history.screenshot({ path: 'test-results/monitor-history.png' });

  // Select job with negative/tied history.
  await page.getByRole('button', { name: 'planner-neg-002', exact: true }).click();
  await expect(history).toContainText('-15');
  await expect(history).toContainText('-40');
  await expect(history.getByRole('img', { name: /min -40/ })).toBeVisible();

  // Select search job with absent history and unknown bounds.
  await page.getByRole('button', { name: 'search-top-003', exact: true }).click();
  await expect(history).toContainText('No incumbent score history recorded');
  await expect(history).toContainText('Unknown');

  // Select job with score 0 (must NOT render as Unknown) and null upper bound.
  await page.getByRole('button', { name: 'planner-zero-cap', exact: true }).click();
  await expect(history.getByRole('table', { name: 'Incumbent score history table' })).toContainText('0');
  await expect(history.getByRole('img', { name: /upper bound unknown/ })).toBeVisible();
  await expect(history).toContainText('Incumbent0');
  await expect(history).toContainText('Upper boundUnknown');

  // Return selection to first job for stale/narrow screenshots.
  await page.getByRole('button', { name: 'planner-opt-001', exact: true }).click();

  // Manual refresh updates snapshot immediately.
  const callsBeforeRefresh = await page.evaluate(
    () => (window as any).__clusterMock.calls.filter((c: string) => c === 'cluster_metrics').length,
  );
  await page.evaluate((nextAt) => {
    const mock = (window as any).__clusterMock;
    mock.metrics = { ...mock.metrics, at_ms: nextAt, queued: 9 };
  }, BASE_MS + 10_000);
  await page.getByRole('button', { name: 'Refresh', exact: true }).click();
  await expect(summary).toContainText('9');
  const callsAfterRefresh = await page.evaluate(
    () => (window as any).__clusterMock.calls.filter((c: string) => c === 'cluster_metrics').length,
  );
  expect(callsAfterRefresh).toBe(callsBeforeRefresh + 1);

  // Pause polling stops automatic 3s refreshes.
  await page.getByRole('button', { name: 'Pause polling', exact: true }).click();
  await expect(page.getByText('Paused', { exact: true })).toBeVisible();
  await page.waitForTimeout(3400);
  const callsWhilePaused = await page.evaluate(
    () => (window as any).__clusterMock.calls.filter((c: string) => c === 'cluster_metrics').length,
  );
  expect(callsWhilePaused).toBe(callsAfterRefresh);

  // Trigger failure containing secret URL: must preserve last snapshot labeled Stale and redact secret.
  await page.evaluate(() => {
    (window as any).__clusterMock.failError =
      'connection failed: postgres://admin:topsecretpw@127.0.0.1:5432/foxy';
  });
  await page.getByRole('button', { name: 'Refresh', exact: true }).click();
  const alert = page.getByRole('alert').first();
  await expect(alert).toBeVisible();
  await expect(alert).toContainText('Stale data:');
  await expect(alert).toContainText('redacted');
  await expect(alert).not.toContainText('topsecretpw');
  await expect(alert).not.toContainText('postgres://');
  await expect(summary).toContainText('9'); // last good snapshot preserved!

  await page.screenshot({ path: 'test-results/monitor-stale.png', fullPage: true });

  // Narrow viewport usability (520px) with no horizontal page overflow or collapsed job IDs.
  await page.setViewportSize({ width: 520, height: 900 });
  await expect(page.getByRole('region', { name: 'Workers' }).getByLabel('Worker details')).toBeVisible();
  const jobBtnBox = await page.getByRole('button', { name: 'planner-opt-001', exact: true }).boundingBox();
  expect(jobBtnBox).not.toBeNull();
  expect(jobBtnBox!.height).toBeLessThanOrEqual(40);
  const overflow = await page.evaluate(
    () => document.documentElement.scrollWidth - document.documentElement.clientWidth,
  );
  expect(overflow).toBeLessThanOrEqual(2);

  await page.screenshot({ path: 'test-results/monitor-narrow.png', fullPage: true });

  // Resume polling, navigate back, verify timer cleaned up (no further metrics calls).
  await page.getByRole('button', { name: 'Resume polling', exact: true }).click();
  await page.getByRole('button', { name: '← Back', exact: true }).click();
  const callsAfterBack = await page.evaluate(
    () => (window as any).__clusterMock.calls.filter((c: string) => c === 'cluster_metrics').length,
  );
  await page.waitForTimeout(3400);
  const callsLater = await page.evaluate(
    () => (window as any).__clusterMock.calls.filter((c: string) => c === 'cluster_metrics').length,
  );
  expect(callsLater).toBe(callsAfterBack);
  expect(errors).toEqual([]);
});
