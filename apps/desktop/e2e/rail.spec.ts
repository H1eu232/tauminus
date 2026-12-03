// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

// The sidebar's two forms: the tree and the icon rail. The shortcut and
// the edge switch between them, the choice and the width survive a
// restart, and a narrow window docks the rail with the tree as a sheet.

import { type Page, expect, test } from "@playwright/test";
import { bootScenario } from "./fixtures/index.ts";
import { frame } from "./pages/index.ts";

const PHONE = { width: 390, height: 844 };

async function width(page: Page): Promise<number> {
  const box = await frame(page).sidebar.boundingBox();
  return Math.round(box?.width ?? 0);
}

/** Drags the sidebar's edge to `x` px from the window's left, in steps. */
async function dragEdge(page: Page, ...xs: number[]): Promise<void> {
  const box = await frame(page).sidebarEdge.boundingBox();
  if (!box) throw new Error("no sidebar edge");
  const y = box.y + box.height / 2;
  await page.mouse.move(box.x + box.width / 2, y);
  await page.mouse.down();
  for (const x of xs) {
    // oxlint-disable-next-line no-await-in-loop -- the pointer moves one step at a time
    await page.mouse.move(x, y, { steps: 4 });
  }
  await page.mouse.up();
}

test.beforeEach(async ({ page }) => {
  await page.setViewportSize({ width: 1280, height: 800 });
  await page.goto("/");
  await frame(page).ready();
});

test("switches between the tree and the rail with Ctrl+Shift+H, and keeps the choice", async ({
  page,
}) => {
  const f = frame(page);
  await expect(f.sidebar).toBeVisible();
  await expect(f.rail).toHaveCount(0);
  // The key is pressed in the terminal, and the shell gets none of it.
  await expect(f.terminalInput.first()).toBeFocused();
  await page.evaluate(() => {
    window.tauminusSentToHost = [];
  });
  await page.keyboard.press("Control+Shift+H");
  await expect(f.rail).toBeVisible();
  await expect(f.sidebar).toHaveCount(0);
  expect(await page.evaluate(() => window.tauminusSentToHost ?? [])).toEqual([]);
  const rail = await f.rail.boundingBox();
  expect(Math.round(rail?.width ?? 0)).toBe(60);
  await expect(f.sidebarToggle).toHaveAccessibleName("Expand sidebar");

  // A restart opens the form this device left.
  await page.reload();
  await f.ready();
  await expect(f.rail).toBeVisible();
  await expect(f.sidebar).toHaveCount(0);
  await page.keyboard.press("Control+Shift+H");
  await expect(f.sidebar).toBeVisible();
  await expect(f.rail).toHaveCount(0);
});

test("resizes the tree from its edge, switches to the rail and back, and keeps the width", async ({
  page,
}) => {
  const f = frame(page);
  expect(await width(page)).toBe(256);
  await dragEdge(page, 320);
  expect(await width(page)).toBe(320);
  await expect(f.sidebarEdge).toHaveAttribute("aria-valuenow", "320");

  await page.reload();
  await f.ready();
  expect(await width(page)).toBe(320);

  // Below 120 px the tree turns into the rail; between 120 and 200 it stays the rail.
  await dragEdge(page, 160, 100, 180);
  await expect(f.rail).toBeVisible();
  await expect(f.sidebar).toHaveCount(0);
  await expect(f.sidebarEdge).toHaveAttribute("aria-valuetext", "Icon rail");

  // Above 200 px the tree comes back, as wide as the drag.
  await dragEdge(page, 150, 260);
  await expect(f.sidebar).toBeVisible();
  expect(await width(page)).toBe(260);
});

test("opens a host's flyout from the rail and shows the tab picked there", async ({ page }) => {
  const f = frame(page);
  await page.keyboard.press("Control+Shift+T");
  await expect(f.tabs).toHaveCount(2);
  await expect(f.tabs.nth(1)).toHaveAttribute("aria-selected", "true");
  await page.keyboard.press("Control+Shift+H");
  const local = f.railHost("This computer");
  await expect(local).toHaveAttribute("aria-current", "true");
  await local.click();
  const flyout = f.flyout("This computer");
  await expect(flyout).toBeVisible();
  await expect(local).toHaveAttribute("aria-expanded", "true");
  const rows = flyout.locator("[data-flyout-row]");
  await expect(rows).toHaveCount(3);
  // Focus starts on the shown tab's row.
  await expect(rows.nth(2)).toBeFocused();

  // Escape closes it and gives the button focus back.
  await page.keyboard.press("Escape");
  await expect(flyout).toHaveCount(0);
  await expect(local).toBeFocused();

  await local.click();
  await rows.nth(1).click();
  await expect(flyout).toHaveCount(0);
  await expect(f.tabs.nth(0)).toHaveAttribute("aria-selected", "true");
  await expect(f.terminalInput.first()).toBeFocused();
});

test("docks the rail in a narrow window and opens the tree as a sheet beside it", async ({
  page,
}) => {
  const f = frame(page);
  await page.setViewportSize(PHONE);
  await expect(f.root).toHaveAttribute("data-frame-mode", "narrow");
  await expect(f.rail).toBeVisible();
  await expect(f.sidebar).toHaveCount(0);
  await expect(f.sidebarEdge).toHaveCount(0);

  await f.rail.getByRole("button", { name: "Show hosts" }).click();
  await expect(f.sidebarSheet).toBeVisible();
  await expect(f.sidebar).toBeVisible();
  const sheet = await f.sidebarSheet.boundingBox();
  expect(sheet?.x ?? 1).toBeLessThanOrEqual(1);
  await page.keyboard.press("Escape");
  await page.keyboard.press("Escape");
  await expect(f.sidebarSheet).toHaveCount(0);
  await expect(f.rail).toBeVisible();

  // A wide window again: the tree docks, as this device keeps it.
  await page.setViewportSize({ width: 1280, height: 800 });
  await expect(f.sidebar).toBeVisible();
  await expect(f.rail).toHaveCount(0);
});

test("reorder is off inside the rail flyout", async ({ page }) => {
  await bootScenario(page, "ten-hosts");
  const f = frame(page);
  await f.ready();

  // Collapse to rail and open dev-box flyout.
  await page.keyboard.press(process.platform === "darwin" ? "Meta+Shift+H" : "Control+Shift+H");
  await expect(f.rail).toBeVisible();
  await f.railHost("dev-box").click();
  const fly = f.flyout("dev-box");
  await expect(fly).toBeVisible();

  const rows = () =>
    fly.locator("[data-flyout-row]").evaluateAll((els) => els.map((el) => el.textContent?.trim()));
  expect(await rows()).toEqual(["Synapse", "cloudops-copilot"]);

  // Alt+Down does not reorder projects inside the flyout.
  await page.keyboard.press("Alt+ArrowDown");
  expect(await rows()).toEqual(["Synapse", "cloudops-copilot"]);

  // Dragging one flyout row over the other does not show a drop line or reorder.
  const firstBox = await fly.locator("[data-flyout-row]").first().boundingBox();
  const secondBox = await fly.locator("[data-flyout-row]").nth(1).boundingBox();
  if (!firstBox || !secondBox) throw new Error("missing flyout rows");
  await page.mouse.move(firstBox.x + 20, firstBox.y + firstBox.height / 2);
  await page.mouse.down();
  await page.mouse.move(secondBox.x + 20, secondBox.y + secondBox.height * 0.8, { steps: 4 });
  await expect(fly.locator("[data-drop]")).toHaveCount(0);
  await page.mouse.up();
  expect(await rows()).toEqual(["Synapse", "cloudops-copilot"]);
});
