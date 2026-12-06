// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

// Screenshots of the screens listed in SCREENS: each at 1440 x 900 and
// 390 x 844, in the dark and the light theme, so 4 images per screen. Each
// screen starts from a fixture scenario, so the names match the reference's
// prototype. Opt-in: TAUMINUS_SCREENS=<dir> pnpm e2e screens.spec.ts writes
// PNG files there. They are for review, not pixel assertions.

import { type Page, expect, test } from "@playwright/test";

import { type ScenarioName, bootScenario } from "./fixtures/index.ts";
import { dialogs, frame, palette } from "./pages/index.ts";

const OUT = process.env["TAUMINUS_SCREENS"];
test.skip(!OUT, "set TAUMINUS_SCREENS=<dir> to capture screenshots");

const SIZES = [
  { name: "desktop", width: 1440, height: 900 },
  { name: "phone", width: 390, height: 844 },
] as const;
const THEMES = ["dark", "light"] as const;

/** Opens the sidebar when the window shows it as a sheet. */
async function showSidebar(page: Page): Promise<void> {
  if (!(await frame(page).sidebar.isVisible())) await frame(page).sidebarToggle.click();
  await expect(frame(page).sidebar).toBeVisible();
}

/** Opens Add host from the sidebar's bottom bar. */
async function addHost(page: Page): Promise<void> {
  await showSidebar(page);
  await frame(page).addHostButton.click();
  await expect(frame(page).addHostDialog).toBeVisible();
}

interface Screen {
  /** The file name stem. */
  readonly name: string;
  readonly scenario: ScenarioName;
  /** Leaves the app showing the screen. */
  readonly open: (page: Page) => Promise<void>;
}

/** What each screen looks like; a new screen is one entry here. */
export const SCREENS: readonly Screen[] = [
  { name: "first-run", scenario: "first-launch", open: showSidebar },
  { name: "local-only", scenario: "local-only", open: showSidebar },
  { name: "ten-hosts", scenario: "ten-hosts", open: showSidebar },
  { name: "tree-collapsed", scenario: "tree-collapsed", open: showSidebar },
  { name: "many-panes", scenario: "many-panes", open: async () => {} },
  {
    name: "completion",
    scenario: "first-launch",
    open: async (page) => {
      await page.keyboard.type("integrate\n");
      await page.keyboard.type("git checkou");
      await expect(frame(page).focusedScreen).toContainText("$ git checkou");
      await page.keyboard.press("Control+Shift+Space");
      await expect(page.getByTestId("completion")).toBeVisible();
    },
  },
  { name: "add-host", scenario: "ten-hosts", open: addHost },
  {
    name: "add-host-verify",
    scenario: "first-launch",
    open: async (page) => {
      await addHost(page);
      await page.keyboard.type("alice@prompt.test");
      await page.keyboard.press("Enter");
      await expect(frame(page).addHostDialog.getByTestId("host-key-fingerprint")).toBeVisible();
    },
  },
  {
    name: "palette",
    scenario: "ten-hosts",
    open: async (page) => {
      await palette(page).open();
    },
  },
  {
    name: "host-key",
    scenario: "first-launch",
    open: async (page) => {
      await showSidebar(page);
      await frame(page).addHost({ name: "prompt", address: "prompt.test", user: "alice" });
      await showSidebar(page);
      await frame(page).connectHost("prompt");
      await expect(dialogs(page).trustOnce).toBeVisible();
    },
  },
  {
    name: "vault",
    scenario: "first-launch",
    open: async (page) => {
      await palette(page).runPersistently("open the vault");
      await expect(dialogs(page).vault).toBeVisible();
    },
  },
  {
    name: "snippets",
    scenario: "first-launch",
    open: async (page) => {
      await palette(page).runPersistently("snippets");
      await expect(dialogs(page).snippets).toBeVisible();
    },
  },
  {
    name: "recordings",
    scenario: "first-launch",
    open: async (page) => {
      await palette(page).runPersistently("recordings: play back");
      await expect(dialogs(page).recordings).toBeVisible();
    },
  },
  {
    name: "highlights",
    scenario: "first-launch",
    open: async (page) => {
      await palette(page).runPersistently("Highlight sets and triggers");
      await dialogs(page).highlightSets.getByRole("button", { name: "New set" }).click();
    },
  },
];

async function shot(page: Page, name: string): Promise<void> {
  // Let transitions settle so the image shows the resting state.
  await page.waitForTimeout(250);
  await page.screenshot({ path: `${OUT}/${name}.png` });
}

for (const screen of SCREENS) {
  for (const size of SIZES) {
    for (const theme of THEMES) {
      test(`${screen.name} ${size.name} ${theme}`, async ({ page }) => {
        test.setTimeout(60_000);
        await page.setViewportSize({ width: size.width, height: size.height });
        await page.addInitScript((t) => localStorage.setItem("tauminus.theme", t), theme);
        await bootScenario(page, screen.scenario);
        await screen.open(page);
        await shot(page, `${screen.name}-${size.name}-${theme}`);
      });
    }
  }
}
