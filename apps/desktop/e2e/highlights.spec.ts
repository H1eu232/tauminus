// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

// Highlight sets against the in-memory library in `src/ipc/fake-triggers.ts`.

import { type Page, expect, test } from "@playwright/test";
import { dialogs, frame, palette as palettePage } from "./pages/index.ts";

const screen = (page: Page) => frame(page).focusedScreen;
const dialog = (page: Page) => dialogs(page).named("Highlight sets");

async function palette(page: Page, command: string) {
  await palettePage(page).run(command, { focused: true });
}

async function run(page: Page, command: string) {
  await expect(frame(page).terminalInput).toBeFocused();
  await page.keyboard.type(command);
  await page.keyboard.press("Enter");
}

test.beforeEach(async ({ page }) => {
  await page.goto("/");
  await expect(screen(page)).toContainText("$");
});

const sidebar = (page: Page) => frame(page).sidebar;
/** Cells a decoration colours in the focused pane, by their text. */
const coloured = (page: Page) => screen(page).locator("span.xterm-decoration-top");

async function newSet(page: Page, name: string, pattern: string) {
  await palette(page, "Highlight sets and triggers");
  await dialog(page).getByRole("button", { name: "New set" }).click();
  await dialog(page).getByLabel("Name", { exact: true }).fill(name);
  await dialog(page).getByLabel("Rule 1 pattern").fill(pattern);
  await dialog(page).getByLabel("Rule 1 background").selectOption({ label: "Yellow" });
  await dialog(page).getByRole("button", { name: "Save" }).click();
  await expect(dialog(page).getByRole("list", { name: "Highlight sets" })).toContainText(name);
}

/** The theme's ANSI yellow, as the browser computes it, which "Yellow" names. */
async function themeYellow(page: Page): Promise<string> {
  return page.evaluate(() => {
    const probe = document.createElement("span");
    probe.style.color = getComputedStyle(document.documentElement).getPropertyValue(
      "--terminal-yellow",
    );
    document.body.append(probe);
    const rgb = getComputedStyle(probe).color;
    probe.remove();
    return rgb;
  });
}

test("a set applied to every session colours what it matches, in every pane", async ({ page }) => {
  await newSet(page, "Errors", "ERROR|FAIL\\w*");
  await dialog(page).getByLabel("Apply Errors to every session").check();
  await dialog(page).getByRole("button", { name: "Close" }).click();
  await run(page, "echo an ERROR, then FAILED");
  await expect(coloured(page)).toHaveCount(2 * "ERRORFAILED".length);
  await expect(coloured(page).first()).toHaveCSS("background-color", await themeYellow(page));

  // Not applied any more: the colour goes, without new output.
  await palette(page, "Highlight sets and triggers");
  await dialog(page).getByLabel("Apply Errors to every session").uncheck();
  await dialog(page).getByRole("button", { name: "Close" }).click();
  await expect(coloured(page)).toHaveCount(0);
});

test("a pattern that cannot be one says why before it is saved", async ({ page }) => {
  await palette(page, "Highlight sets and triggers");
  await dialog(page).getByRole("button", { name: "New set" }).click();
  await dialog(page).getByLabel("Name", { exact: true }).fill("Broken");
  await dialog(page).getByLabel("Rule 1 pattern").fill("(a)\\1");
  await expect(dialog(page).getByRole("alert")).toContainText("not valid");
  await dialog(page).getByRole("button", { name: "Save" }).click();
  await expect(dialog(page).getByRole("alert").first()).toBeVisible();
  await expect(dialog(page).getByRole("list", { name: "Highlight sets" })).not.toContainText(
    "Broken",
  );
});

test("a group's set colours its hosts' panes and no other", async ({ page }) => {
  await newSet(page, "Errors", "ERROR");
  await dialog(page).getByRole("button", { name: "Close" }).click();
  await sidebar(page).getByRole("button", { name: "Import 3 hosts from ~/.ssh/config" }).click();
  await frame(page).hostAction("prompt", "Edit group");
  const group = dialogs(page).named("Edit group SSH config");
  await group.getByText("Highlight sets", { exact: true }).click();
  await group.getByLabel("Add a highlight set").selectOption({ label: "Errors" });
  await expect(group.getByRole("list", { name: "Highlight sets" })).toContainText("Errors");
  await group.getByRole("button", { name: "Save" }).click();
  await expect(group).toHaveCount(0);

  // The local pane names no set.
  await frame(page).focusedPane.click();
  await run(page, "echo local ERROR");
  await expect(screen(page)).toContainText("local ERROR");

  await frame(page).connectHost("prompt");
  await dialogs(page).trustOnce.click();
  const password = dialogs(page).named("Password for alice@prompt.test");
  await password.getByLabel("Password", { exact: true }).fill("secret");
  await password.getByLabel("Password", { exact: true }).press("Enter");
  await expect(screen(page)).toContainText("Welcome to prompt.test");
  await run(page, "echo remote ERROR");
  await expect(coloured(page)).toHaveCount(2 * "ERROR".length);

  // Home's tab is in Home's strip.
  await frame(page).project("Home").click();
  await expect(screen(page)).toContainText("local ERROR");
  // Give a scan time to run, then check it found nothing to colour.
  await page.waitForTimeout(500);
  await expect(coloured(page)).toHaveCount(0);
});
