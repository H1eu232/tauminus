// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { type Locator, expect, test } from "@playwright/test";

import { TEN_HOSTS } from "./fixtures/index.ts";
import { frame } from "./pages/index.ts";

test.beforeEach(async ({ page }) => {
  await page.addInitScript((seed) => {
    window.tauminusSeed = seed;
  }, TEN_HOSTS);
  await page.goto("/");
  await frame(page).ready();
});

test("mouse and keyboard open the same actions and Escape returns to each row", async ({
  page,
}) => {
  const sidebar = frame(page);
  await sidebar.project("Home").getByRole("button", { name: "Show tabs in Home" }).click();
  const [tab] = await sidebar.hostTree.locator('[aria-level="3"]').all();
  if (!tab) throw new Error("Home has no tab");
  const menu = page.getByRole("menu");
  const menuLabels = () =>
    menu
      .getByRole("menuitem")
      .evaluateAll((items) =>
        items.map(
          (item) =>
            document.getElementById(item.getAttribute("aria-labelledby") ?? "")?.textContent,
        ),
      );
  const verifyTriggers = async (row: Locator) => {
    const verifyOpen = async (labels: readonly (string | null | undefined)[]) => {
      await expect(menu).toBeVisible();
      expect(await menuLabels()).toEqual(labels);
      await page.keyboard.press("Escape");
      await expect(menu).toHaveCount(0);
      await expect(row).toBeFocused();
    };
    await row.click({ button: "right" });
    await expect(menu).toBeVisible();
    const labels = await menuLabels();
    expect(labels.length).toBeGreaterThan(0);
    await verifyOpen(labels);
    await row.press("Shift+F10");
    await verifyOpen(labels);
    await row.press("ContextMenu");
    await verifyOpen(labels);
    await row.getByRole("button", { name: /^More actions for /u }).click();
    await verifyOpen(labels);
  };
  await verifyTriggers(sidebar.host("dev-box"));
  await verifyTriggers(sidebar.project("Home"));
  await verifyTriggers(tab);
  await tab.press("Shift+F10");
  await page.getByRole("menuitem", { name: "Rename tab" }).click();
  const name = sidebar.hostTree.getByRole("textbox", { name: "Tab name" });
  await name.fill("Home shell");
  await name.press("Enter");
  await expect(tab).toHaveAccessibleName("Home shell");
  await expect(tab).toBeFocused();
  await expect(sidebar.tabs).toHaveAccessibleName("Home shell");
  await tab.press("Shift+F10");
  await page.getByRole("menuitem", { name: "Close tab…" }).click();
  const close = page.getByRole("dialog", { name: "Close Home shell?" });
  await expect(close).toBeVisible();
  await close.getByRole("button", { name: "Cancel" }).click();
  await expect(sidebar.tabs).toHaveCount(1);
});

test("maximises an inactive tab from its tree row and restores it from the strip", async ({
  page,
}) => {
  const sidebar = frame(page);
  await sidebar.project("Home").getByRole("button", { name: "Show tabs in Home" }).click();
  await page.keyboard.press("Control+Shift+D");
  await expect(sidebar.panes).toHaveCount(2);
  await sidebar.newTab();
  await expect(sidebar.tabs.nth(1)).toHaveAttribute("aria-selected", "true");

  const first = sidebar.hostTree.locator('[aria-level="3"]').first();
  await first.press("Shift+F10");
  const maximise = page.getByRole("menuitem", { name: "Maximise pane", exact: true });
  await expect(maximise).toHaveAccessibleDescription("Ctrl+Shift+Enter");
  await maximise.click();
  await expect(sidebar.tabs.first()).toHaveAttribute("aria-selected", "true");
  // The hidden pane stays mounted and inert, so its session keeps running.
  const shown = sidebar.panes.and(page.locator(":not([inert])"));
  await expect(shown).toHaveCount(1);
  await expect(sidebar.panes).toHaveCount(2);

  await sidebar.tabs.first().press("Shift+F10");
  const restore = page.getByRole("menuitem", { name: "Restore panes", exact: true });
  await expect(restore).toHaveAccessibleDescription("Ctrl+Shift+Enter");
  await restore.click();
  await expect(shown).toHaveCount(2);
});

test("shows which actions are unavailable on This computer and Home", async ({ page }) => {
  const sidebar = frame(page);
  const local = await sidebar.openHostMenu("This computer");
  await expect(local.getByRole("menuitem")).toHaveCount(3);
  await Promise.all(
    ["Add project…", "New terminal", "Settings for This computer"].map((name) =>
      expect(local.getByRole("menuitem", { name, exact: true })).toBeVisible(),
    ),
  );
  await expect(local.getByRole("menuitem", { name: /Delete|Disable|Reconnect/u })).toHaveCount(0);
  await page.keyboard.press("Escape");
  await sidebar.project("Home").press("Shift+F10");
  const menu = page.getByRole("menu", { name: "Actions for Home" });
  const remove = menu.getByRole("menuitem", { name: "Remove from workspace…" });
  await expect(remove).toBeDisabled();
  await expect(remove).toHaveAccessibleDescription("Home holds This computer's shells");
  await page.keyboard.press("End");
  await expect(remove).toBeFocused();
  await page.keyboard.press("Enter");
  await expect(menu).toBeVisible();
  await expect(page.getByRole("dialog", { name: /^Remove Home/u })).toHaveCount(0);
  const changes = menu.getByRole("menuitem", { name: "Changes" });
  await expect(changes).toBeDisabled();
  await expect(changes).toHaveAccessibleDescription("Not a Git repository");
});

test("lists the affected tabs and folder before removing a project", async ({ page }) => {
  const sidebar = frame(page);
  const project = sidebar.project("tauminus");
  const menu = page.getByRole("menu", { name: "Actions for tauminus" });
  const openTerminal = async () => {
    await project.press("Shift+F10");
    await menu.getByRole("menuitem", { name: "New terminal", exact: true }).click();
    await sidebar.ready();
  };
  await openTerminal();
  await openTerminal();
  const tabs = await sidebar.tabs.evaluateAll((items) =>
    items.map((item) => item.getAttribute("aria-label") ?? ""),
  );
  expect(tabs).toHaveLength(2);
  await project.press("Shift+F10");
  await menu.getByRole("menuitem", { name: "Remove from workspace…" }).click();
  const dialog = page.getByRole("dialog", { name: "Remove tauminus from the workspace?" });
  await expect(dialog).toHaveAccessibleDescription(
    "C:\\work\\tauminus on This computer is not deleted.",
  );
  await expect(dialog.getByRole("listitem")).toHaveText(tabs);
  await expect(dialog.getByRole("button", { name: "Cancel" })).toBeFocused();
  await dialog.getByRole("button", { name: "Cancel" }).click();
  await expect(project).toBeFocused();
  await expect(sidebar.tabs).toHaveCount(2);

  await project.press("Shift+F10");
  await menu.getByRole("menuitem", { name: "Remove from workspace…" }).click();
  const before = await page.evaluate(() => [...(window.tauminusSentToHost ?? [])]);
  await dialog.getByRole("button", { name: "Remove project" }).click();
  await expect(project).toHaveCount(0);
  await expect(dialog).toHaveCount(0);
  await expect(sidebar.host("This computer")).toBeFocused();
  await expect(sidebar.hostTree.getByRole("treeitem", { name: "Missing project" })).toHaveCount(0);
  expect(await page.evaluate(() => window.tauminusSentToHost ?? [])).toEqual(before);
  await sidebar.project("Home").click();
  await expect(sidebar.tabs).toHaveCount(1);
});

test("duplicates a saved host with a new row and the (2) suffix", async ({ page }) => {
  const sidebar = frame(page);
  const original = sidebar.host("dev-box");
  const copy = sidebar.host("dev-box (2)");
  const id = await original.getAttribute("data-key");
  await sidebar.hostAction("dev-box", "Duplicate host");
  await expect(copy).toBeVisible();
  const copiedId = await copy.getAttribute("data-key");
  expect(copiedId).toBeTruthy();
  expect(copiedId).not.toBe(id);
  await expect(original).toHaveAttribute("data-key", id ?? "");
  await expect(copy.getByText("dev-box (2)", { exact: true })).toHaveAttribute(
    "data-tip",
    "dev-box (2) at vinh@10.24.0.8",
  );
});

test("opens the same project and tab actions from the collapsed sidebar", async ({ page }) => {
  await page.keyboard.press("Control+Shift+H");
  const rail = page.getByRole("navigation", { name: "Hosts (collapsed)" });
  const host = rail.getByRole("button", { name: "This computer, local", exact: true });
  await host.click();
  const flyout = page.getByRole("dialog", { name: "This computer projects and tabs" });
  const home = flyout.getByRole("button", { name: "Home", exact: true });
  await home.press("Shift+F10");
  const menu = page.getByRole("menu", { name: "Actions for Home" });
  await expect(menu.getByRole("menuitem", { name: "Remove from workspace…" })).toBeDisabled();
  await expect(flyout).toBeVisible();
  await page.keyboard.press("Escape");
  await expect(home).toBeFocused();

  const tab = flyout.locator(".tm-flyout-tab").first();
  const name = await tab.innerText();
  await flyout.getByRole("button", { name: `More actions for ${name}` }).click();
  await page.getByRole("menuitem", { name: "Rename tab" }).click();
  const input = flyout.getByRole("textbox", { name: "Tab name" });
  await input.fill("Renamed from flyout");
  await input.press("Enter");
  await expect(
    flyout.getByRole("button", { name: "Renamed from flyout", exact: true }),
  ).toBeFocused();
  await page.keyboard.press("Escape");
  await expect(flyout).toHaveCount(0);
  await expect(host).toBeFocused();
});

test("opens New tab for the project row in the tree and the rail flyout", async ({ page }) => {
  const sidebar = frame(page);
  const launcher = page.getByRole("menu", { name: "New tab on This computer" });
  const openFrom = async (project: Locator) => {
    await project.press("Shift+F10");
    await page.getByRole("menuitem", { name: "New tab…", exact: true }).click();
    await expect(launcher).toHaveAccessibleDescription(/work\\tauminus/u);
  };

  const treeProject = sidebar.project("tauminus");
  await openFrom(treeProject);
  await page.keyboard.press("Escape");
  await expect(launcher).toHaveCount(0);
  await expect(treeProject).toBeFocused();

  await page.keyboard.press("Control+Shift+H");
  const rail = page.getByRole("navigation", { name: "Hosts (collapsed)" });
  await rail.getByRole("button", { name: "This computer, local", exact: true }).click();
  const flyout = page.getByRole("dialog", { name: "This computer projects and tabs" });
  const flyoutProject = flyout.getByRole("button", { name: "tauminus", exact: true });
  await openFrom(flyoutProject);
  await expect(flyout).toBeVisible();
  await page.keyboard.press("Escape");
  await expect(launcher).toHaveCount(0);
  await expect(flyoutProject).toBeFocused();

  await openFrom(flyoutProject);
  await sidebar.sidebarEdge.click();
  await expect(launcher).toHaveCount(0);
  await expect(flyout).toHaveCount(0);
  await rail.getByRole("button", { name: "This computer, local", exact: true }).click();
  await openFrom(flyoutProject);
  await launcher.getByRole("menuitem", { name: "zsh", exact: true }).click();
  await expect(sidebar.tabs).toHaveCount(1);
  await expect(sidebar.screenOf(sidebar.focusedPane)).toContainText("Started /bin/zsh");
  await expect(launcher).toHaveCount(0);
});
