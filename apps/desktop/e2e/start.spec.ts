// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

// The Start screen and the launch choice (spec 3, issue #119). A restart is
// a reload of the page: the fakes keep settings in localStorage and the
// workspace and recents in sessionStorage, which a reload keeps.

import { type Page, expect, test } from "@playwright/test";

import { TEN_HOSTS } from "./fixtures/data.ts";
import { frame, palette, settings } from "./pages/index.ts";

const start = (page: Page) => page.getByRole("main", { name: "Start" });

async function openStart(page: Page): Promise<void> {
  await palette(page).run("Open start screen", { focused: true });
  await expect(start(page)).toBeVisible();
}

test("launch never shows Start; the palette opens it and Escape returns to the terminal", async ({
  page,
}) => {
  await page.goto("/");
  await frame(page).ready();
  await expect(start(page)).toHaveCount(0);
  await expect(frame(page).tabs).toHaveCount(1);

  await openStart(page);
  await expect(start(page).getByRole("button", { name: "Open terminal" })).toBeFocused();
  await expect(start(page).getByRole("heading", { level: 3 })).toHaveText([
    "Open local terminal",
    "Connect host",
    "Open project",
    "Restore session",
  ]);
  // Nothing to count: no statistics on the screen.
  await expect(start(page)).not.toContainText(/\d/u);
  // The workspace's own tab is open, so there is nothing to restore.
  await expect(start(page).getByRole("button", { name: "Restore", exact: true })).toBeDisabled();

  await page.keyboard.press("Escape");
  await expect(start(page)).toHaveCount(0);
  await expect(frame(page).terminalInput.first()).toBeFocused();
  await expect(frame(page).tabs).toHaveCount(1);
});

test("the app menu opens Start, and Open terminal adds one local tab", async ({ page }) => {
  await page.goto("/");
  await frame(page).ready();
  await frame(page).appMenuButton.click();
  await frame(page)
    .appMenu.getByRole("menuitem", { name: /Open start screen/u })
    .click();
  await expect(start(page)).toBeVisible();
  await start(page).getByRole("button", { name: "Open terminal" }).click();
  await expect(start(page)).toHaveCount(0);
  await expect(frame(page).tabs).toHaveCount(2);
  await expect(frame(page).tabs.nth(1)).toHaveAttribute("aria-selected", "true");
});

test("a recent project row opens that project and survives a restart", async ({ page }) => {
  await page.addInitScript((seed) => {
    window.tauminusSeed = seed;
  }, TEN_HOSTS);
  await page.goto("/");
  await frame(page).ready();
  if (!(await frame(page).sidebar.isVisible())) await frame(page).sidebarToggle.click();
  await frame(page).project("dotfiles").click();
  await frame(page).project("tauminus").click();

  await page.reload();
  await frame(page).ready();
  await palette(page).runFromHeader("Open start screen");
  const recents = start(page).getByRole("list", { name: "Recent projects" }).getByRole("button");
  await expect(recents).toHaveCount(2);
  await expect(recents.nth(0)).toContainText("tauminus");
  await expect(recents.nth(1)).toContainText("dotfiles");
  await expect(recents.nth(1)).toContainText("on This computer");

  await recents.nth(1).click();
  await expect(start(page)).toHaveCount(0);
  await expect(frame(page).project("dotfiles")).toHaveAttribute("aria-selected", "true");
});

test("with New local terminal chosen, launch opens one shell and Restore session brings back the rest", async ({
  page,
}) => {
  await page.goto("/");
  await frame(page).ready();
  await palette(page).run("Split pane right", { focused: true });
  await expect(frame(page).panes).toHaveCount(2);
  await page.keyboard.press("Control+Shift+T");
  await expect(frame(page).tabs).toHaveCount(2);

  await settings(page).openWithShortcut();
  await settings(page).search.fill("launch");
  await settings(page).choose("On launch", "New local terminal");
  await settings(page).dialog.getByRole("button", { name: "Apply" }).click();
  // The choice is stored before the restart.
  await expect
    .poll(() => page.evaluate(() => window.localStorage.getItem("tauminus.e2e.settings")))
    .toContain('"workspace.onLaunch":"terminal"');

  await page.reload();
  await frame(page).ready();
  await expect(frame(page).tabs).toHaveCount(1);
  await expect(frame(page).panes).toHaveCount(1);
  await expect(start(page)).toHaveCount(0);

  await openStart(page);
  await expect(start(page)).toContainText("Launch opens a local terminal.");
  const restore = start(page).getByRole("button", { name: "Restore", exact: true });
  await expect(restore).toBeEnabled();
  await restore.click();
  await expect(start(page)).toHaveCount(0);
  await expect(frame(page).tabs).toHaveCount(2);
});

test("the first-launch hint offers three ways on, and a dismissal survives a restart", async ({
  page,
}) => {
  await page.goto("/");
  await frame(page).ready();
  const hint = page.getByRole("region", { name: "Getting started" });
  await expect(hint).toContainText("Local shell ready. Optional:");
  await expect(hint.getByRole("button")).toHaveText([
    "Connect SSH host",
    "Import from ~/.ssh/config",
    "Open a project",
    "",
  ]);
  await hint.getByRole("button", { name: "Dismiss hint" }).click();
  await expect(hint).toHaveCount(0);
  await expect(frame(page).terminalInput.first()).toBeFocused();
  await expect
    .poll(() => page.evaluate(() => window.localStorage.getItem("tauminus.e2e.settings")))
    .toContain('"start.hintShown":true');

  // A restart with nothing saved is still a first launch; the hint stays closed.
  await page.evaluate(() => window.sessionStorage.clear());
  await page.reload();
  await frame(page).ready();
  await expect(frame(page).tabs).toHaveCount(1);
  await expect(hint).toHaveCount(0);
});

test("the hint shows on the first launch only", async ({ page }) => {
  await page.goto("/");
  await frame(page).ready();
  const hint = page.getByRole("region", { name: "Getting started" });
  await expect(hint).toBeVisible();
  // The launch after it finds the saved tab, so it is not the first.
  await page.reload();
  await frame(page).ready();
  await expect(frame(page).tabs).toHaveCount(1);
  await expect(hint).toHaveCount(0);
});

test("the hint shows once, even when it was never dismissed and nothing was saved", async ({
  page,
}) => {
  await page.goto("/");
  await frame(page).ready();
  const hint = page.getByRole("region", { name: "Getting started" });
  await expect(hint).toBeVisible();
  await expect
    .poll(() => page.evaluate(() => window.localStorage.getItem("tauminus.e2e.settings")))
    .toContain('"start.hintShown":true');
  // Nothing saved, as after closing every tab: the launch looks like a first one.
  await page.evaluate(() => window.sessionStorage.clear());
  await page.reload();
  await frame(page).ready();
  await expect(frame(page).tabs).toHaveCount(1);
  await expect(hint).toHaveCount(0);
});
