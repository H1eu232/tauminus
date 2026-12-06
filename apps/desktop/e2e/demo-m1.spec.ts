// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

// The M1 demo script (EPIC M1-13, issue #104) as one automated test. Spec
// requirements 3-R2 (launch opens a terminal, never a start screen) and
// 22.2-R5 (an instant setting applies at once and is kept).
//
// Two steps differ from the issue text, because main moved on:
//  - The theme is chosen in the Settings dialog (Control+comma, Theme, Light).
//    PR #259 removed the palette theme command, and it is not re-added.
//  - The theme is the `light` class on the root element (`applyTheme` in
//    src/app/theme.ts); there is no `data-theme` attribute.
// The palette has no command named Hosts. Saved hosts are added through
// Add host, which the palette opens (Connect to SSH host went with M3-06).
// A restart is a reload of the page: the fakes keep their settings in the
// page's storage, as the backend keeps them in `settings.json`.

import { expect, test } from "@playwright/test";

import { bootScenario } from "./fixtures/index.ts";
import { dialogs, frame, palette, settings } from "./pages/index.ts";

test.describe("M1 demo", () => {
  test("launch opens one terminal pane and no start screen", async ({ page }) => {
    await bootScenario(page, "first-launch");
    await frame(page).ready();
    await expect(frame(page).tabs).toHaveCount(1);
    await expect(frame(page).panes).toHaveCount(1);
    await expect(frame(page).focusedScreen).toBeVisible();
    await expect(page.getByRole("heading", { name: /start/i })).toHaveCount(0);
    await expect(dialogs(page).anyOpen).toHaveCount(0);
  });

  test("echo ok prints ok in the pane", async ({ page }) => {
    await bootScenario(page, "first-launch");
    await frame(page).ready();
    await frame(page).run("echo ok");
    // The rows read back joined: the typed line, then the output row, then a new prompt.
    await expect(frame(page).focusedScreen).toContainText("$ echo okok$");
  });

  test("Light theme from Settings applies and survives a restart", async ({ page }) => {
    await bootScenario(page, "first-launch");
    await frame(page).ready();
    await settings(page).openWithShortcut();
    await expect(settings(page).dialog).toBeVisible();
    await settings(page).choose("Theme", "Light");
    await expect(page.locator("html")).toHaveClass(/light/);
    await page.keyboard.press("Escape");
    await expect(settings(page).dialog).toHaveCount(0);

    // Restart: the page loads again over the same fake storage.
    await page.reload();
    await frame(page).ready();
    await expect(page.locator("html")).toHaveClass(/light/);
  });

  test("the palette opens Add host", async ({ page }) => {
    await bootScenario(page, "first-launch");
    await frame(page).ready();
    await palette(page).run("Add host", { focused: true });
    await expect(frame(page).addHostDialog).toBeVisible();
  });

  test("the palette lists no AI command and no external editor command", async ({ page }) => {
    await bootScenario(page, "first-launch");
    await frame(page).ready();
    await palette(page).open();
    await expect(palette(page).options.first()).toBeVisible();
    const titles = await palette(page).options.allInnerTexts();
    expect(titles.length).toBeGreaterThan(10);
    expect(titles.filter((title) => /\bAI\b|assistant|agent chat/iu.test(title))).toEqual([]);
    expect(titles.filter((title) => /external editor|edit in/iu.test(title))).toEqual([]);
  });
});
