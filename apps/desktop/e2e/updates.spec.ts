// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { expect, test } from "@playwright/test";
import { frame, palette as palettePage } from "./pages/index.ts";

test("downloads in Settings, stops at Ready to restart, supports Later and Restart now", async ({
  page,
}) => {
  await page.addInitScript(() => window.localStorage.setItem("tauminus.e2e.update", "1"));
  await page.goto("/");

  // Status bar mark replaces the old UpdateBanner.
  const mark = page.getByTestId("update-status-mark");
  await expect(mark).toHaveText("Update 9.9.9 available");
  await mark.click();

  const dialog = page.getByRole("dialog", { name: "Settings" });
  const section = dialog.getByRole("region", { name: "Application update" });
  await expect(section).toBeVisible();
  await expect(section).toContainText("Tauminus 0.0.0");
  await expect(section).toContainText("Tauminus 9.9.9");
  await expect(section).toContainText("Fewer bugs.");

  // No "Update all" control on the page.
  await expect(dialog.getByRole("button", { name: /update all/i })).toHaveCount(0);

  // Step 1: Download stops at Ready to restart without restarting.
  await section.getByRole("button", { name: "Download 9.9.9" }).click();
  await expect(section).toContainText("Ready to restart.");
  expect(await page.evaluate(() => window.localStorage.getItem("tauminus.e2e.installed"))).toBe(
    "9.9.9",
  );
  expect(await page.evaluate(() => window.localStorage.getItem("tauminus.e2e.restarted"))).toBe(
    null,
  );

  // Later postpones in the backend without restarting and says so.
  await section.getByRole("button", { name: "Later" }).click();
  await expect(section).toContainText("Ready to restart, postponed.");
  await expect(section).toContainText(
    "Tauminus 9.9.9 will be used on next start. Nothing restarts now.",
  );
  expect(await page.evaluate(() => window.localStorage.getItem("tauminus.e2e.postponed"))).toBe(
    "9.9.9",
  );
  expect(await page.evaluate(() => window.localStorage.getItem("tauminus.e2e.restarted"))).toBe(
    null,
  );

  // Step 2: Restart… shows the restart impact list before Restart now.
  await section.getByRole("button", { name: "Restart…" }).click();
  const impact = section.getByRole("group", { name: "Restart impact" });
  await expect(impact).toBeVisible();
  await expect(impact).toContainText(
    "Everything listed above stops on this computer; tmux and Herdr sessions on remote hosts are not stopped by this restart.",
  );
  await impact.getByRole("button", { name: "Restart now" }).click();
  expect(await page.evaluate(() => window.localStorage.getItem("tauminus.e2e.restarted"))).toBe(
    "9.9.9",
  );
});

test("says nothing at start without a new version, and opens Settings when asked", async ({
  page,
}) => {
  await page.addInitScript(() => window.localStorage.setItem("tauminus.e2e.version", "1.4.0"));
  await page.goto("/");
  await expect(frame(page).tabs.first()).toBeVisible();
  await expect(page.getByTestId("update-status-mark")).toHaveCount(0);

  await page.keyboard.press("Control+Shift+P");
  const input = palettePage(page).input;
  await input.fill("Check for updates");
  await input.press("Enter");

  const dialog = page.getByRole("dialog", { name: "Settings" });
  const section = dialog.getByRole("region", { name: "Application update" });
  await expect(section).toContainText("Up to date.");
  await expect(section).toContainText("Tauminus 1.4.0");
  await dialog.getByRole("button", { name: "Close" }).click();

  await page.keyboard.press("Control+Shift+P");
  await input.fill("Check for updates at start");
  await input.press("Enter");
  await expect
    .poll(() =>
      page.evaluate(() => {
        // The e2e fake keeps the settings store under one key; no
        // `tauminus.updates.*` key is left in the page's storage.
        const saved = JSON.parse(window.localStorage.getItem("tauminus.e2e.settings") ?? "{}");
        return [saved.app?.["updates.auto"], window.localStorage.getItem("tauminus.updates.auto")];
      }),
    )
    .toEqual([false, null]);
});

test("shows Offline and Failed as distinct states with Retry", async ({ page }) => {
  await page.addInitScript(() => window.localStorage.setItem("tauminus.e2e.update", "offline"));
  await page.goto("/");
  await expect(frame(page).tabs.first()).toBeVisible();

  await page.keyboard.press("Control+Shift+P");
  const input = palettePage(page).input;
  await input.fill("Check for updates");
  await input.press("Enter");

  const dialog = page.getByRole("dialog", { name: "Settings" });
  const section = dialog.getByRole("region", { name: "Application update" });
  await expect(section).toContainText("Offline: could not reach the update server.");

  await page.evaluate(() => window.localStorage.setItem("tauminus.e2e.update", "check-failed"));
  await section.getByRole("button", { name: "Retry" }).click();
  await expect(section).toContainText("Release manifest returned HTTP 500");

  await page.evaluate(() => window.localStorage.removeItem("tauminus.e2e.update"));
  await section.getByRole("button", { name: "Retry" }).click();
  await expect(section).toContainText("Up to date.");
});

test("updates the selected host through Settings and leaves the app update pending", async ({
  page,
}) => {
  await page.addInitScript(() => window.localStorage.setItem("tauminus.e2e.update", "1"));
  await page.goto("/");
  await page.getByTestId("update-status-mark").click();
  const settings = page.getByRole("dialog", { name: "Settings" });
  const deps = settings.getByRole("region", { name: "Host dependencies" });
  await deps.getByRole("button", { name: "Dependency host" }).click();
  await page.getByRole("option", { name: "This computer", exact: true }).click();
  const runtime = deps.getByRole("region", { name: "tmux", exact: true });
  await expect(runtime.getByRole("status")).toHaveText("Unknown");
  await deps.getByRole("button", { name: "Check dependencies" }).click();
  await runtime.getByRole("button", { name: "Update", exact: true }).click();
  const review = page.getByRole("dialog", { name: "Update tmux on This computer" });
  await expect(review.getByText("No running sessions were found.")).toBeVisible();
  await review.getByRole("button", { name: "Update now" }).click();
  await review.getByRole("button", { name: "Done" }).click();
  await expect(runtime.getByRole("status")).toHaveText("Up to date");
  await expect(settings.getByRole("button", { name: "Download 9.9.9" })).toBeVisible();
});
