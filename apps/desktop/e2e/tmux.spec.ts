// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

// tmux windows as tabs, against the fake in `src/ipc/fake.ts`: a host at
// `tmux.test` shows two windows, `shell` and `logs`; any other host's tmux
// is too old, and it joins as one terminal.

import { type Page, expect, test } from "@playwright/test";
import { dialogs, frame, palette as palettePage } from "./pages/index.ts";

const sidebar = (page: Page) => frame(page).sidebar;
const tabs = (page: Page) => frame(page).tabs;
const screen = (page: Page) => frame(page).focusedScreen;

async function tmuxHost(page: Page, name: string, address: string) {
  await sidebar(page).getByRole("button", { name: "Add host", exact: true }).click();
  const editor = dialogs(page).named("New host");
  await editor.getByLabel("Name").fill(name);
  await editor.getByLabel("Address").fill(address);
  await editor.getByText("Session").click();
  await editor.getByLabel(/tmux to join/).fill("work");
  await editor.getByLabel(/windows as tabs/).selectOption("on");
  await editor.getByRole("button", { name: "Save" }).click();
  await expect(editor).toHaveCount(0);
}

async function palette(page: Page, command: string) {
  await palettePage(page).run(command, { focused: true });
}

test.beforeEach(async ({ page }) => {
  await page.goto("/");
  await expect(screen(page)).toContainText("$");
});

test("opens each tmux window as a tab, the first in front", async ({ page }) => {
  await tmuxHost(page, "work box", "tmux.test");
  await frame(page).connectHost("work box");
  // The strip shows the host's tabs; Home's tab stays in its own.
  await expect(tabs(page)).toHaveCount(2);
  await expect(tabs(page).nth(0)).toContainText("work box");
  await expect(tabs(page).nth(1)).toContainText("work box: logs");
  await expect(screen(page)).toContainText("tmux pane %1");
  await tabs(page).nth(1).click();
  await expect(screen(page)).toContainText("tmux pane %2");
  // A new window comes back from tmux as a tab of its own.
  await frame(page).terminalInput.focus();
  await palette(page, "New tmux window");
  await expect(tabs(page)).toHaveCount(3);
  await expect(tabs(page).nth(2)).toContainText("work box: new");
});

test("a host whose tmux cannot show tabs joins as one terminal, and says why", async ({ page }) => {
  await tmuxHost(page, "old box", "old.test");
  await frame(page).connectHost("old box");
  await expect(tabs(page)).toHaveCount(1);
  await expect(screen(page)).toContainText("Connected to old box, in tmux");
  await expect(page.getByText(/too old to show its windows as tabs/u)).toBeVisible();
});

test("reattaches an existing tmux session in its restored tab on request", async ({ page }) => {
  const workspace = frame(page);
  await page.addInitScript(() => {
    globalThis.tauminusSeed = {
      groups: [],
      hosts: [
        {
          id: "tmux-restore",
          label: "restored box",
          address: "tmux.test",
          settings: { tmux: "work", tmuxTabs: true },
        },
      ],
      projects: [],
    };
  });
  await page.reload();
  await workspace.connectHost("restored box");
  await expect(tabs(page)).toHaveCount(2);
  await expect(screen(page)).toContainText("tmux pane %1");
  await tabs(page).nth(1).click();
  await expect(screen(page)).toContainText("tmux pane %2");
  await expect
    .poll(() =>
      page.evaluate(() => {
        const raw = sessionStorage.getItem("tauminus.e2e.workspace");
        return raw === null ? null : JSON.parse(raw).activeTab;
      }),
    )
    .not.toBeNull();

  await page.reload();
  const attach = page.getByRole("button", { name: "Reattach", exact: true });
  await expect(attach).toBeVisible();
  await expect(tabs(page)).toHaveCount(1);
  await expect(screen(page)).not.toContainText("tmux pane %1");
  const restoredPane = await workspace.focusedPaneId();
  await attach.click();
  await expect(attach).toHaveCount(0);
  await expect(screen(page)).toContainText("tmux pane %1");
  expect(await workspace.focusedPaneId()).toBe(restoredPane);
  await expect(tabs(page)).toHaveCount(2);
  await expect(tabs(page).nth(0)).toHaveAttribute("aria-selected", "true");
  await tabs(page).nth(1).click();
  await expect(screen(page)).toContainText("tmux pane %2");

  await page.getByRole("button", { name: "Close restored box", exact: true }).click();
  await workspace.closeTabDialog.getByRole("button", { name: "Close tab" }).click();
  await expect(tabs(page)).toHaveCount(1);
  await page.reload();
  await expect(attach).toBeVisible();
  await expect(tabs(page)).toHaveCount(1);
  await attach.click();
  await expect(tabs(page)).toHaveCount(2);
});

test("keeps one restored pane when the host has tmux tabs off", async ({ page }) => {
  const workspace = frame(page);
  await page.addInitScript(() => {
    globalThis.tauminusSeed = {
      groups: [],
      projects: [],
      hosts: [
        {
          id: "plain-tmux-restore",
          label: "plain tmux box",
          address: "reconnect.test",
          settings: { tmux: "work", tmuxTabs: false },
        },
      ],
    };
  });
  await page.reload();
  await workspace.connectHost("plain tmux box");
  await expect(screen(page)).toContainText("Welcome to reconnect.test");
  await expect(tabs(page)).toHaveCount(1);
  await expect
    .poll(() =>
      page.evaluate(() => {
        const raw = sessionStorage.getItem("tauminus.e2e.workspace");
        return raw === null ? null : JSON.parse(raw).activeTab;
      }),
    )
    .not.toBeNull();

  await page.reload();
  await expect(
    page.getByText("This pane stays cached while tmux windows as tabs is off."),
  ).toBeVisible();
  await expect(tabs(page)).toHaveCount(1);
  await expect(page.getByRole("button", { name: "Reattach", exact: true })).toHaveCount(0);
  await expect(page.getByRole("button", { name: "New terminal", exact: true })).toBeVisible();
});
