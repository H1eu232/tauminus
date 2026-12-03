// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { type Page, expect } from "@playwright/test";

import type { Seed } from "../../src/ipc/fake-seed.ts";
import { frame, palette } from "../pages/index.ts";
import { HOSTS, LOCAL_ONLY, TEN_HOSTS } from "./data.ts";

/**
 * A named starting state. `seed` fills the in-memory hosts and projects
 * before the app loads; `setup` then drives the app with the page objects to
 * a state no seed can express (open panes, a collapsed tree); `check` asserts
 * the state is there. The names mirror the reference's DEMOS list
 * (src/routes/index.tsx line 71) where the app has the matching feature.
 */
export interface Scenario {
  readonly label: string;
  readonly seed?: Seed;
  readonly setup?: (page: Page) => Promise<void>;
  readonly check: (page: Page) => Promise<void>;
}

/** The host rows of the tree: This computer and the saved hosts. */
const hostRows = (page: Page) => frame(page).hostTree.locator('[role="treeitem"][aria-level="1"]');
/** The project rows of the tree. */
const projectRows = (page: Page) =>
  frame(page).hostTree.locator('[role="treeitem"][aria-level="2"]');

/**
 * Runs `look` with the sidebar showing. A narrow window shows it as a sheet,
 * which is opened for the look and closed after, so the scenario leaves the
 * window as it found it.
 */
async function withSidebar(page: Page, look: () => Promise<void>): Promise<void> {
  const sheet = !(await frame(page).sidebar.isVisible());
  if (sheet) await frame(page).sidebarToggle.click();
  await expect(frame(page).sidebar).toBeVisible();
  await look();
  if (sheet) {
    await frame(page).closeSheet(frame(page).sidebarSheet).click();
    await expect(frame(page).sidebarSheet).toHaveCount(0);
    await expect(frame(page).terminalInput.first()).toBeFocused();
  }
}

/** Every scenario, in the order the README lists them. */
export const SCENARIO_NAMES = [
  "first-launch",
  "local-only",
  "ten-hosts",
  "tree-collapsed",
  "many-panes",
] as const;
export type ScenarioName = (typeof SCENARIO_NAMES)[number];

export const SCENARIOS: Record<ScenarioName, Scenario> = {
  "first-launch": {
    label: "First launch: nothing saved, This computer only",
    check: async (page) => {
      await expect(
        page
          .getByRole("region", { name: "Getting started" })
          .getByRole("button", { name: "Import from ~/.ssh/config" }),
      ).toBeVisible();
      await expect(frame(page).tabs).toHaveCount(1);
      await expect(frame(page).statusBar).toContainText("Local shell");
    },
  },
  "local-only": {
    label: "This computer only: no saved hosts, a Windows home folder",
    seed: LOCAL_ONLY,
    check: async (page) => {
      await withSidebar(page, async () => {
        await expect(hostRows(page)).toHaveCount(1);
        await expect(frame(page).host("This computer")).toBeVisible();
        await expect(frame(page).project("Home")).toBeVisible();
      });
      await expect(frame(page).statusBar).toContainText("Local shell");
    },
  },
  "ten-hosts": {
    label: "Ten hosts: This computer and the reference's nine saved hosts with their projects",
    seed: TEN_HOSTS,
    check: async (page) => {
      await withSidebar(page, async () => {
        await expect(hostRows(page)).toHaveCount(HOSTS.length + 1);
        await expect(frame(page).host("dev-box")).toBeVisible();
        await expect(frame(page).host("staging")).toBeVisible();
      });
    },
  },
  "tree-collapsed": {
    label: "Tree collapsed: the ten hosts with every host closed",
    seed: TEN_HOSTS,
    setup: async (page) => {
      await withSidebar(page, async () => {
        await frame(page)
          .sidebar.getByRole("button", { name: "Collapse all hosts and projects" })
          .click();
      });
    },
    check: async (page) => {
      await withSidebar(page, async () => {
        await expect(hostRows(page)).toHaveCount(HOSTS.length + 1);
        await expect(hostRows(page).and(page.locator('[aria-expanded="true"]'))).toHaveCount(0);
        await expect(projectRows(page)).toHaveCount(0);
      });
    },
  },
  "many-panes": {
    label: "Many panes: four panes in one tab",
    setup: async (page) => {
      for (let count = 2; count <= 4; count += 1) {
        // oxlint-disable-next-line no-await-in-loop -- each split waits for the last
        await palette(page).run("Split pane right", { focused: true });
        // oxlint-disable-next-line no-await-in-loop -- each split waits for the last
        await expect(frame(page).panes).toHaveCount(count);
      }
    },
    check: async (page) => {
      await expect(frame(page).panes).toHaveCount(4);
      await expect(frame(page).tabs).toHaveCount(1);
    },
  },
};

/**
 * Opens the app in a scenario's state. The seed goes in through an init
 * script, so it is there before the first line of the app runs.
 */
export async function bootScenario(page: Page, name: ScenarioName): Promise<void> {
  const scenario = SCENARIOS[name];
  if (scenario.seed) {
    await page.addInitScript((seed) => {
      window.tauminusSeed = seed;
    }, scenario.seed);
  }
  await page.goto("/");
  await frame(page).ready();
  await scenario.setup?.(page);
  await scenario.check(page);
}
