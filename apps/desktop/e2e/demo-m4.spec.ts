// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { expect, test, type Page } from "@playwright/test";
import type { FakeWindowState } from "../src/ipc/fake-lifecycle.ts";

import { frame, palette } from "./pages/index.ts";

const host = "dev-box";
const original = "tmux:4242:1700000000";
const replacement = "tmux:4243:1700000100";
const witness = 1700000020;
const key = { kind: "session", hostId: host, instance: original, runtimeId: "$0", witness };

async function savedSessions(page: Page) {
  return page.evaluate(() => {
    const saved: unknown = JSON.parse(sessionStorage.getItem("tauminus.e2e.workspace") ?? "null");
    if (!saved || typeof saved !== "object" || !("tabs" in saved) || !Array.isArray(saved.tabs))
      return [];
    const tabs: unknown[] = saved.tabs;
    const sessions = [];
    for (const entry of tabs) {
      if (!entry || typeof entry !== "object" || !("tree" in entry)) continue;
      const tree = entry.tree;
      if (!tree || typeof tree !== "object" || !("launch" in tree)) continue;
      const launch = tree.launch;
      if (launch && typeof launch === "object" && "kind" in launch && launch.kind === "session")
        sessions.push(launch);
    }
    return sessions;
  });
}

async function quitFromTray(page: Page) {
  await page.getByRole("button", { name: "Close to tray" }).click();
  const state = (): Promise<FakeWindowState | undefined> =>
    page.evaluate(() => globalThis.tauminusFakeLifecycle?.windowState);
  await expect.poll(state).toBe("tray");
  await page.evaluate(() => globalThis.tauminusFakeLifecycle?.triggerTrayQuit());
  const dialog = page.getByRole("dialog", { name: "Quit tauminus?" });
  await expect(dialog.getByRole("region", { name: "On remote hosts" })).toContainText("dev-box");
  await dialog.getByRole("button", { name: "Quit tauminus", exact: true }).click();
  await expect.poll(state).toBe("quit");
}

test("M4 demo follows the project session across detach, relaunch, and a tmux restart", async ({
  page,
}) => {
  test.slow();
  await page.addInitScript(
    (fixture) => {
      globalThis.tauminusSeed = {
        groups: [],
        hosts: [{ id: fixture.host, label: fixture.host, address: "reconnect.test" }],
        projects: [{ host: fixture.host, name: "demo", path: "/srv/demo" }],
      };
      const restarted = sessionStorage.getItem("m4-server-restarted") === "yes";
      globalThis.tauminusSeed.runtimes = {
        [fixture.host]: {
          instance: restarted ? fixture.replacement : fixture.original,
          sessions: [
            {
              id: "$0",
              witness: restarted ? fixture.witness + 1 : fixture.witness,
              name: "build",
              windows: [
                {
                  index: 0,
                  name: "editor",
                  panes: 1,
                  startDir: "/srv/demo",
                  currentDir: "/srv/demo/src",
                },
              ],
              placement: { kind: "project", projectId: "project-1", confirmed: false },
            },
          ],
        },
      };
    },
    { host, original, replacement, witness },
  );
  await page.goto("/");
  const ui = frame(page);
  await ui.connectHost(host);
  await expect(ui.focusedScreen).toContainText("Welcome to reconnect.test");
  const project = ui.project("demo");
  await project.getByRole("button", { name: "Show tabs in demo" }).click();
  await ui.hostAction(host, "Rescan sessions");
  const proposal = ui.hostTree.getByRole("treeitem", {
    name: /tmux session build, .*proposed for demo/u,
  });
  await expect(proposal).toHaveAttribute("aria-level", "3");
  await proposal.getByRole("button", { name: "Attach tmux session build" }).click();
  const build = ui.tabs.filter({ has: page.getByRole("img", { name: "tmux session on dev-box" }) });
  await expect(build).toHaveCount(1);
  await expect(page.getByText("window 0: editor")).toBeVisible();
  await expect.poll(() => savedSessions(page)).toMatchObject([key]);
  await ui.project("Home").click();
  await palette(page).runFromHeader("Attach tmux session build");
  await expect(build).toHaveAttribute("aria-selected", "true");
  await expect(build).toHaveCount(1);
  const commands = () => page.evaluate(() => window.tauminusFakeRuntime?.commands() ?? []);
  expect((await commands()).filter((cmd) => cmd.startsWith("attach "))).toEqual(["attach $0"]);

  await ui.tabList
    .locator('[data-tab-wrap][data-selected="true"]')
    .getByRole("button", { name: /^Close /u })
    .click();
  await ui.closeTabDialog.getByRole("button", { name: "Detach", exact: true }).click();
  await expect(build).toHaveCount(0);
  await ui.hostAction(host, "Rescan sessions");
  await proposal.getByRole("button", { name: "Attach tmux session build" }).click();
  await expect(page.getByText("window 0: editor")).toBeVisible();
  await expect.poll(() => savedSessions(page)).toMatchObject([key]);

  await quitFromTray(page);
  await page.reload();
  await expect(page.getByText("window 0: editor")).toBeVisible();
  await expect(build).toHaveCount(1);
  await expect.poll(() => savedSessions(page)).toMatchObject([key]);
  expect((await commands()).filter((cmd) => cmd.startsWith("attach "))).toEqual(["attach $0"]);

  await quitFromTray(page);
  await page.evaluate(() => sessionStorage.setItem("m4-server-restarted", "yes"));
  await page.reload();
  await expect(page.getByRole("heading", { name: /This session is gone from/u })).toBeVisible();
  await expect(build).toHaveCount(1);
  await expect.poll(() => savedSessions(page)).toMatchObject([key]);
  await expect(page.getByRole("alert")).toContainText(
    "Nothing was attached and nothing was created",
  );
  await ui.connectHost(host);
  await expect(ui.focusedScreen).toContainText("Welcome to reconnect.test");
  await ui.hostAction(host, "Rescan sessions");
  await project.click();
  await expect(proposal).toBeVisible();
  await expect(build).toHaveCount(1);
  const oldTab = await build.getAttribute("data-tab-id");
  if (!oldTab) throw new Error("Changed tab has no ID");
  await proposal.getByRole("button", { name: "Attach tmux session build" }).click();
  await expect(build).toHaveCount(2);
  await expect(page.getByText("window 0: editor")).toBeVisible();
  await expect(build.and(page.locator('[aria-selected="true"]'))).not.toHaveAttribute(
    "data-tab-id",
    oldTab,
  );
  await expect
    .poll(() => savedSessions(page))
    .toMatchObject([key, { ...key, instance: replacement, witness: witness + 1 }]);
  await build.and(page.locator('[aria-selected="false"]')).click();
  await expect(page.getByRole("heading", { name: /This session is gone from/u })).toBeVisible();
  await expect(build.and(page.locator('[aria-selected="true"]'))).toHaveAttribute(
    "data-tab-id",
    oldTab,
  );
  expect(await commands()).not.toContainEqual(expect.stringMatching(/^create /u));
});

test("M4 shows the tmux scan failure and retries the existing session", async ({ page }) => {
  await page.addInitScript(() => {
    globalThis.tauminusSeed = {
      groups: [],
      hosts: [{ id: "dev-box", label: "dev-box", address: "reconnect.test" }],
      projects: [],
    };
    window.tauminusInventory = { fail: [null, "tmux exited with an error"] };
  });
  await page.goto("/");
  const ui = frame(page);
  await ui.connectHost(host);
  await expect(ui.focusedScreen).toContainText("Welcome to reconnect.test");
  const waiting = ui.hostTree.getByRole("treeitem", { name: /^Unassigned, /u });
  await expect(waiting).toBeVisible();
  await ui.hostAction(host, "Rescan sessions");
  const failed = ui.hostTree.getByRole("treeitem", {
    name: "Session scan failed: tmux exited with an error",
  });
  await expect(failed).toBeVisible();
  await failed.getByRole("button", { name: "Retry" }).click();
  await expect(failed).toHaveCount(0);
  await expect(waiting).toBeVisible();
  expect(
    await page.evaluate(() => window.tauminusFakeRuntime?.commands() ?? []),
  ).not.toContainEqual(expect.stringMatching(/^create /u));
});
