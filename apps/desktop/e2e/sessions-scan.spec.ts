// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { type Page, expect, test } from "@playwright/test";
import { GROUPS, HOSTS } from "./fixtures/index.ts";
import { dialogs, frame } from "./pages/index.ts";

const scanning = (page: Page) =>
  frame(page).hostTree.getByRole("treeitem", { name: "Scanning sessions" });

/** Saves a host and opens a terminal on it, which brings its link up. */
async function connected(page: Page, name: string, address: string): Promise<void> {
  const ui = frame(page);
  await page.addInitScript(
    (seed) => {
      globalThis.tauminusSeed = seed;
    },
    { groups: GROUPS, hosts: HOSTS.slice(0, 1), projects: [] },
  );
  await page.goto("/");
  await expect(ui.focusedScreen).toContainText("$");
  await ui.addHostButton.click();
  const editor = dialogs(page).named("New host");
  await editor.getByLabel("Name").fill(name);
  await editor.getByLabel("Address").fill(address);
  await editor.getByRole("button", { name: "Save" }).click();
  await ui.connectHost(name);
  await expect(ui.focusedScreen).toContainText(`Welcome to ${address}`);
  await expect(ui.host(name).locator("[data-status=connected]")).toBeVisible();
}

test("a scan runs after connect, a failed rescan keeps the sessions and offers Retry", async ({
  page,
}) => {
  // The first scan (after connect) works, the second (Rescan) fails, the third (Retry) works.
  await page.addInitScript(() => {
    window.tauminusInventory = {
      delayMs: 700,
      fail: [null, "The host did not answer within 15 s"],
    };
  });
  const ui = frame(page);
  await connected(page, "build box", "reconnect.test");

  // Connecting starts a scan, and the tree says so under the host.
  await expect(scanning(page)).toBeVisible();
  await expect(scanning(page)).toHaveCount(0);
  const projectsBefore = await ui.hostTree.locator('[aria-level="2"]').count();

  // Rescan sessions is off while a scan runs, with its reason.
  const menu = await ui.openHostMenu("build box");
  const rescan = menu.getByRole("menuitem", { name: "Rescan sessions" });
  await expect(rescan).not.toHaveAttribute("aria-disabled", "true");
  await rescan.click();
  await expect(scanning(page)).toBeVisible();
  const during = await ui.openHostMenu("build box");
  const disabled = during.getByRole("menuitem", { name: "Rescan sessions" });
  await expect(disabled).toHaveAttribute("aria-disabled", "true");
  await expect(disabled).toHaveAccessibleDescription("A scan of this host is already running");
  await page.keyboard.press("Escape");

  // The rescan fails: the cause and Retry show, and the sessions are still held.
  const failed = ui.hostTree.getByRole("treeitem", {
    name: "Session scan failed: The host did not answer within 15 s",
  });
  await expect(failed).toBeVisible();
  await failed.getByRole("button", { name: "Retry" }).click();
  await expect(scanning(page)).toBeVisible();
  await expect(failed).toHaveCount(0);
  await expect(scanning(page)).toHaveCount(0);

  // Finding sessions never created a project row.
  await expect(ui.hostTree.locator('[aria-level="2"]')).toHaveCount(projectsBefore);
});
