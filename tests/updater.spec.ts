import { test, expect, Page } from "@playwright/test";
import { readFileSync } from "node:fs";

const fixture = JSON.parse(readFileSync("tests/fixtures/ui.json", "utf8"));

interface MockOptions {
  version?: string;
  supported?: boolean;
  initialCheck?: { version: string } | null | "error";
  checkSequence?: Array<{ version: string } | null | "error">;
  installBehavior?: "hang" | "error";
  installError?: string;
}

async function setup(page: Page, options: MockOptions = {}) {
  await page.route("**/__scout_fixture", (route) => route.fulfill({ json: fixture }));
  await page.addInitScript((opts: MockOptions) => {
    const calls: Array<{ command: string; args: unknown }> = [];
    const callbacks = new Map<number, (event: unknown) => void>();
    const listeners = new Map<string, Array<{ id: number; cbId: number }>>();
    let nextCbId = 1;
    let nextEventId = 1;
    let checkIndex = 0;

    (window as any).__updaterCalls = calls;
    (window as any).__emitUpdaterEvent = (event: string, payload: unknown) => {
      for (const entry of listeners.get(event) ?? []) {
        const cb = callbacks.get(entry.cbId);
        if (cb) cb({ event, id: entry.id, payload });
      }
    };
    (window as any).__TAURI_EVENT_PLUGIN_INTERNALS__ = {
      unregisterListener(event: string, eventId: number) {
        const list = listeners.get(event);
        if (!list) return;
        listeners.set(event, list.filter((e) => e.id !== eventId));
      },
    };
    (window as any).__TAURI_INTERNALS__ = {
      transformCallback(callback: (event: unknown) => void) {
        const id = nextCbId++;
        callbacks.set(id, callback);
        return id;
      },
      async invoke(command: string, args?: unknown) {
        if (command === "plugin:event|listen") {
          const { event, handler } = args as { event: string; handler: number };
          const id = nextEventId++;
          const list = listeners.get(event) ?? [];
          list.push({ id, cbId: handler });
          listeners.set(event, list);
          return id;
        }
        if (command === "plugin:event|unlisten") {
          return;
        }
        if (command === "recent_saves" || command === "list_saves") return ["/fixtures/example.fm"];
        if (command === "choose_save") return "/fixtures/example.fm";
        if (command === "load_save") return fetch("/__scout_fixture").then((r) => r.json());
        if (command === "load_preferences") return null;
        if (command === "role_report") return { current: [], potential: [] };
        if (command === "quit_app") return;

        if (command === "update_info") {
          calls.push({ command, args: args ?? null });
          return {
            version: opts.version ?? "2.3.0",
            supported: opts.supported ?? true,
          };
        }
        if (command === "check_update") {
          calls.push({ command, args: args ?? null });
          const sequence = opts.checkSequence ?? [opts.initialCheck ?? null];
          const result = sequence[Math.min(checkIndex, sequence.length - 1)];
          checkIndex += 1;
          if (result === "error") {
            throw "Could not check for updates. Check your connection and try again.";
          }
          return result;
        }
        if (command === "install_update") {
          calls.push({ command, args: args ?? null });
          if (opts.installBehavior === "error") {
            throw opts.installError ?? "Could not install the update. The update was not applied.";
          }
          // Simulate an in-flight download that stays open while progress events arrive.
          return new Promise<void>(() => {});
        }
        throw new Error("Unexpected command " + command);
      },
    };
  }, options);

  await page.goto("/");
  await page.getByRole("button", { name: "Load save", exact: true }).click();
  await expect(page.getByRole("heading", { name: "Player scouting", exact: true })).toBeVisible();
}

const settings = (page: Page) => page.getByRole("region", { name: "Settings", exact: true });
const updatesSection = (page: Page) => settings(page).getByRole("group", { name: "Updates", exact: true });

async function openSettings(page: Page) {
  await page.getByRole("button", { name: "Settings", exact: true }).click();
  await expect(settings(page)).toBeVisible();
  await expect(updatesSection(page)).toBeVisible();
  await updatesSection(page).scrollIntoViewIfNeeded();
}

async function getCalls(page: Page) {
  return page.evaluate(() => (window as any).__updaterCalls as Array<{ command: string; args: unknown }>);
}

test("startup update notice shows newer version, Later defers without losing manual option", async ({ page }) => {
  await setup(page, {
    version: "2.3.0",
    supported: true,
    initialCheck: { version: "2.4.0" },
  });

  const notice = page.getByRole("status", { name: "Update available", exact: true });
  await expect(notice).toBeVisible();
  await expect(notice).toContainText("v2.4.0");
  await expect(notice.getByRole("button", { name: "Later", exact: true })).toBeVisible();
  await expect(notice.getByRole("button", { name: "Review update", exact: true })).toBeVisible();
  await page.screenshot({ path: "test-results/update-notice.png" });

  await notice.getByRole("button", { name: "Later", exact: true }).click();
  await expect(notice).toHaveCount(0);

  await openSettings(page);
  await expect(updatesSection(page)).toContainText("v2.3.0");
  await expect(updatesSection(page)).toContainText("v2.4.0");
  await expect(updatesSection(page).getByRole("button", { name: "Update to v2.4.0", exact: true })).toBeVisible();

  const calls = await getCalls(page);
  expect(calls.filter((c) => c.command === "install_update")).toHaveLength(0);
});

test("Settings manual check reports current version without installing", async ({ page }) => {
  await setup(page, {
    version: "2.3.0",
    supported: true,
    checkSequence: [null, null],
  });

  await openSettings(page);
  await expect(updatesSection(page)).toContainText("v2.3.0");
  await expect(updatesSection(page)).toContainText("You’re up to date.");

  await updatesSection(page).getByRole("button", { name: "Check for updates", exact: true }).click();
  await expect(updatesSection(page)).toContainText("You’re up to date.");
  await settings(page).screenshot({ path: "test-results/update-current.png" });

  const calls = await getCalls(page);
  expect(calls.filter((c) => c.command === "update_info")).toHaveLength(1);
  expect(calls.filter((c) => c.command === "check_update")).toHaveLength(2);
  expect(calls.filter((c) => c.command === "install_update")).toHaveLength(0);
});

test("newer version requires explicit restart confirmation before installing and ignores stale progress", async ({ page }) => {
  await setup(page, {
    version: "2.3.0",
    supported: true,
    initialCheck: { version: "2.4.0" },
    installBehavior: "hang",
  });

  await openSettings(page);
  // Emit a stale progress event before install begins — should be ignored.
  await page.evaluate(() => (window as any).__emitUpdaterEvent("update-progress", { downloaded: 500000, total: 1000000 }));
  await expect(updatesSection(page).getByRole("progressbar")).toHaveCount(0);

  await updatesSection(page).getByRole("button", { name: "Update to v2.4.0", exact: true }).click();
  const confirm = updatesSection(page).getByRole("group", { name: "Confirm update and restart", exact: true });
  await expect(confirm).toBeVisible();
  await expect(confirm).toContainText("v2.4.0");
  await settings(page).screenshot({ path: "test-results/update-available.png" });

  let calls = await getCalls(page);
  expect(calls.filter((c) => c.command === "install_update")).toHaveLength(0);

  await confirm.getByRole("button", { name: "Cancel", exact: true }).click();
  await expect(confirm).toHaveCount(0);
  calls = await getCalls(page);
  expect(calls.filter((c) => c.command === "install_update")).toHaveLength(0);

  await updatesSection(page).getByRole("button", { name: "Update to v2.4.0", exact: true }).click();
  await updatesSection(page).getByRole("button", { name: "Update and restart", exact: true }).click();

  await expect(updatesSection(page).getByRole("progressbar", { name: "Update download progress" })).toBeVisible();
  await page.evaluate(() =>
    (window as any).__emitUpdaterEvent("update-progress", {
      downloaded: 5_242_880,
      total: 10_485_760,
    }),
  );
  await expect(updatesSection(page)).toContainText("50%");
  await expect(updatesSection(page)).toContainText("5.0 MB / 10.0 MB");
  await settings(page).screenshot({ path: "test-results/update-progress.png" });

  // Closing and reopening Settings preserves active download progress.
  await page.getByRole("button", { name: "Close settings", exact: true }).click();
  await expect(settings(page)).toHaveCount(0);
  await openSettings(page);
  await expect(updatesSection(page)).toContainText("50%");
  await expect(updatesSection(page).getByRole("progressbar", { name: "Update download progress" })).toHaveAttribute("aria-valuenow", "50");

  calls = await getCalls(page);
  const installs = calls.filter((c) => c.command === "install_update");
  expect(installs).toHaveLength(1);
  expect(installs[0].args).toEqual({ version: "2.4.0" });
});

test("failed installation shows error and retry triggers a fresh check without auto-install", async ({ page }) => {
  await setup(page, {
    version: "2.3.0",
    supported: true,
    checkSequence: [{ version: "2.4.0" }, { version: "2.4.1" }],
    installBehavior: "error",
    installError: "Could not install the update. Signature verification failed.",
  });

  await openSettings(page);
  await updatesSection(page).getByRole("button", { name: "Update to v2.4.0", exact: true }).click();
  await updatesSection(page).getByRole("button", { name: "Update and restart", exact: true }).click();

  await expect(updatesSection(page).getByRole("alert")).toContainText("Signature verification failed.");
  await expect(updatesSection(page).getByRole("button", { name: "Retry", exact: true })).toBeVisible();
  await settings(page).screenshot({ path: "test-results/update-error.png" });

  await updatesSection(page).getByRole("button", { name: "Retry", exact: true }).click();
  await expect(updatesSection(page)).toContainText("v2.4.1");
  await expect(updatesSection(page).getByRole("button", { name: "Update to v2.4.1", exact: true })).toBeVisible();

  const calls = await getCalls(page);
  expect(calls.filter((c) => c.command === "check_update")).toHaveLength(2);
  expect(calls.filter((c) => c.command === "install_update")).toHaveLength(1);
});

test("unsupported Linux build shows package manager guidance and never checks or installs", async ({ page }) => {
  await setup(page, {
    version: "2.3.0",
    supported: false,
    initialCheck: { version: "2.4.0" },
  });

  await expect(page.getByRole("status", { name: "Update available", exact: true })).toHaveCount(0);
  await openSettings(page);
  await expect(updatesSection(page)).toContainText("v2.3.0");
  await expect(updatesSection(page)).toContainText("package manager");
  await expect(updatesSection(page).getByRole("button", { name: "Check for updates", exact: true })).toHaveCount(0);
  await expect(updatesSection(page).getByRole("button", { name: /Update/i })).toHaveCount(0);
  await settings(page).screenshot({ path: "test-results/update-deb.png" });

  const calls = await getCalls(page);
  expect(calls.filter((c) => c.command === "update_info")).toHaveLength(1);
  expect(calls.filter((c) => c.command === "check_update")).toHaveLength(0);
  expect(calls.filter((c) => c.command === "install_update")).toHaveLength(0);
});
