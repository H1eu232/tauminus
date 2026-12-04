// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { type Page, expect, test } from "@playwright/test";
import { GROUPS, HOSTS } from "./fixtures/index.ts";
import { dialogs, frame } from "./pages/index.ts";

const sidebar = (page: Page) => frame(page).sidebar;
const screen = (page: Page) => frame(page).focusedScreen;

test("a dropped Telnet connection waits for an explicit retry", async ({ page }) => {
  await page.goto("/");
  await expect(screen(page)).toContainText("$");
  await sidebar(page).getByRole("button", { name: "Add host", exact: true }).click();
  const editor = dialogs(page).named("New host");
  await editor.getByLabel("Name").fill("router");
  await editor.getByLabel("Address").fill("10.0.0.1");
  await editor.getByLabel("Protocol").selectOption("telnet");
  await editor.getByRole("button", { name: "Save" }).click();
  await frame(page).connectHost("router");
  await expect(screen(page)).toContainText("Connected to router over Telnet");
  await page.keyboard.type("echo before");
  await page.keyboard.press("Enter");
  await expect(screen(page)).toContainText("before$");

  await page.keyboard.type("drop");
  await page.keyboard.press("Enter");
  await expect(screen(page)).toContainText("[connection lost]");
  const retry = page.getByRole("button", { name: "Try again" });
  await expect(retry).toBeVisible();
  await expect(screen(page)).not.toContainText("[connected again]");
  await retry.click();
  await expect(screen(page)).toContainText("[connected again]", { timeout: 10_000 });
  await expect(retry).toHaveCount(0);
  await expect(frame(page).terminalInput).toBeFocused();
  // What the pane showed is still there, and the new session takes input.
  await expect(screen(page)).toContainText("before$");
  await page.keyboard.type("echo after");
  await page.keyboard.press("Enter");
  await expect(screen(page)).toContainText("after$");
});

test("a saved SSH pane stays selected and cached after the host link returns", async ({ page }) => {
  const window = frame(page);
  await page.addInitScript(
    (seed) => {
      globalThis.tauminusSeed = seed;
    },
    { groups: GROUPS, hosts: HOSTS.slice(0, 1), projects: [] },
  );
  await page.goto("/");
  await expect(screen(page)).toContainText("$");
  await window.addHostButton.click();
  const editor = dialogs(page).named("New host");
  await editor.getByLabel("Name").fill("build box");
  await editor.getByLabel("Address").fill("reconnect.test");
  await editor.getByRole("button", { name: "Save" }).click();
  await window.connectHost("build box");
  await expect(screen(page)).toContainText("Welcome to reconnect.test");

  const pane = await window.focusedPaneId();
  const selectedTab = window.tabs.filter({ hasText: "build box" });
  await expect(selectedTab).toHaveAttribute("aria-selected", "true");
  await page.keyboard.type("echo before");
  await page.keyboard.press("Enter");
  await expect(screen(page)).toContainText("before$");

  await page.keyboard.type("drop");
  await page.keyboard.press("Enter");
  const cached = page.getByTestId("cached-terminal");
  await expect(cached).toContainText("Input is locked until the host reconnects");
  await expect(cached).toContainText("Check failed: Current remote state is unavailable.");
  await expect(window.host("build box").locator("[data-status=connected]")).toBeVisible();
  expect(await window.focusedPaneId()).toBe(pane);
  await expect(selectedTab).toHaveAttribute("aria-selected", "true");
  await expect(window.tabs).toHaveCount(1);
  await expect(screen(page)).toContainText("before$");
  await expect(screen(page)).not.toContainText("[connected again]");

  const host = window.host("build box");
  const rows = sidebar(page).locator('[role="treeitem"][aria-level="1"]');
  const position = async () =>
    (await rows.evaluateAll((els) => els.map((el) => el.getAttribute("aria-label")))).indexOf(
      "build box",
    );
  const previous = await position();
  await host.focus();
  await page.keyboard.press("Alt+ArrowDown");
  await expect.poll(position).toBe(previous + 1);
  await expect(host.locator("[data-status=connected]")).toBeVisible();
  await expect(selectedTab).toHaveAttribute("aria-selected", "true");
  expect(await window.focusedPaneId()).toBe(pane);
  await expect(screen(page)).toContainText("before$");

  await window.terminalInput.focus();
  await page.keyboard.type("echo while cached");
  await page.keyboard.press("Enter");
  await expect(screen(page)).not.toContainText("while cached");

  await window.hostAction("build box", "Disable host");
  await expect(cached).toContainText("This host is disabled.");
  await expect(cached.getByRole("button", { name: "New terminal" })).toHaveCount(0);
  await window.hostAction("build box", "Enable host");
  await cached.getByRole("button", { name: "New terminal" }).click();
  await expect(screen(page)).toContainText("Welcome to reconnect.test");
  await expect(window.tabs).toHaveCount(2);
  expect(await window.focusedPaneId()).not.toBe(pane);
});
