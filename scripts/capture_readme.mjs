// Capture the current UI with fictional data; never open a private career save.
// Run: node scripts/capture_readme.mjs (after npm ci and playwright install chromium).
import { readFileSync } from 'node:fs';
import { chromium, expect } from '@playwright/test';
import { createServer } from 'vite';

const fixture = JSON.parse(readFileSync(new URL('../tests/fixtures/ui.json', import.meta.url)));
const playerNames = ['Elias Moreau', 'Luca Navarro', 'Noah Berg', 'Mateo Costa', 'Oliver Hayes', 'Leo Lindholm', 'Gabriel Silva', 'Adam Laurent', 'Hugo Pereira', 'Finn Weber', 'Theo Martin', 'Rafael Santos', 'Oscar Jensen', 'Marco Rossi'];
fixture.players = playerNames.map((Name, i) => {
  const row = structuredClone(fixture.players[i % fixture.players.length]);
  const attributeKeys = ['Cor', 'Cro', 'Dri', 'Fin', 'FT', 'FK', 'Hea', 'LS', 'LT', 'Mar', 'Pas', 'PT', 'Tac', 'Tec', 'Agg', 'Ant', 'Bra', 'Com', 'Con', 'Dec', 'Det', 'Fla', 'Lea', 'OTB', 'Pos', 'TW', 'Vis', 'WR', 'Acc', 'Agi', 'Bal', 'JR', 'NF', 'Pac', 'Sta', 'Str'];
  attributeKeys.forEach((key, j) => { row[key] = 9 + (i + j * 3) % 10; });
  return { ...row, Name, UID: 1000 + i, Nation: ['FRA', 'ESP', 'NOR', 'POR', 'ENG', 'SWE'][i % 6],
    Club: ['Northbridge FC', 'Porto Vale', 'Westhaven', 'Riverside United'][i % 4],
    Age: 18 + i % 9, CA: 158 - i * 3, PA: 185 - i * 2, Diff: 27 + i,
    Contract: '30/06/2029', DoB: `14/03/${2026 - (18 + i % 9)}` };
});
const staffNames = ['Daniel Moreau', 'Sofia Navarro', 'Henrik Berg', 'Miguel Costa', 'James Hayes', 'Erik Lindholm', 'Bruno Silva', 'Louis Laurent', 'Andre Pereira', 'Lukas Weber', 'Julien Martin', 'Paulo Santos'];
fixture.staff = staffNames.map((name, i) => ({ ...structuredClone(fixture.staff[0]), name, uid: 2000 + i,
  nation: ['FRA', 'ESP', 'NOR', 'POR', 'ENG', 'SWE'][i % 6], age: 38 + i * 2, ca: 170 - i * 4, pa: 180 - i * 3,
  Role: ['Coach', 'Scout', 'Assistant Manager', 'Physio'][i % 4],
  PreferredRoles: ['Coach', 'Scout', 'Assistant Manager', 'Physio'][i % 4],
  attributes: Object.fromEntries([...Object.keys(fixture.staff[0].attributes), 'Possession'].map((key, j) => [key, 11 + (i * 3 + j * 2) % 9])) }));

const server = await createServer({ server: { port: 1421, strictPort: true, host: '127.0.0.1' } });
let browser;
try {
  await server.listen();
  browser = await chromium.launch();
  const page = await browser.newPage({ viewport: { width: 1600, height: 1000 }, deviceScaleFactor: 2, reducedMotion: 'reduce' });
  const errors = [];
  page.on('pageerror', error => errors.push(error.message));
  await page.route('**/__scout_fixture', route => route.fulfill({ json: fixture }));
  await page.addInitScript(() => {
    localStorage.setItem('foxy-appearance', JSON.stringify('light'));
    window.__TAURI_INTERNALS__ = { invoke: async command => {
      if (command === 'recent_saves' || command === 'list_saves') return ['/demo/Scouting demo.fm'];
      if (command === 'load_save') return fetch('/__scout_fixture').then(response => response.json());
      if (command === 'load_preferences') return null;
      if (command === 'role_report') return { current: [], potential: [] };
      throw new Error(`Unexpected screenshot command: ${command}`);
    } };
  });
  await page.goto('http://127.0.0.1:1421');
  await page.getByRole('button', { name: 'Load save', exact: true }).click();
  await expect(page.getByRole('heading', { name: 'Player scouting', exact: true })).toBeVisible();
  await expect(page.locator('.results tbody tr[aria-label]')).toHaveCount(playerNames.length);
  const capture = async name => {
    await page.locator(':focus').evaluateAll(elements => elements.forEach(element => element.blur()));
    await page.mouse.move(1590, 990);
    await page.evaluate(() => document.fonts.ready);
    await expect(page.locator('body')).not.toContainText('NaN');
    await page.screenshot({ path: `assets/screenshot-${name}.png`, animations: 'disabled' });
  };
  await capture('players');
  await page.getByRole('row', { name: 'Open Elias Moreau', exact: true }).click();
  await expect(page.getByRole('heading', { name: 'Technical', exact: true })).toBeVisible();
  await capture('report');
  await page.getByRole('button', { name: 'Back to Player List', exact: false }).click();
  await page.getByRole('button', { name: 'Staff', exact: true }).click();
  await expect(page.locator('.results tbody tr[aria-label]')).toHaveCount(staffNames.length);
  await page.getByRole('button', { name: 'Settings', exact: true }).click();
  await page.getByLabel('Appearance', { exact: true }).selectOption('dark');
  await page.keyboard.press('Escape');
  await capture('staff');
  expect(errors).toEqual([]);
  console.log('Captured players, player report, and staff screenshots with fictional data.');
} finally {
  await browser?.close();
  await server.close();
}
