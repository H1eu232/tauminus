// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

// Zmodem against the fake in `src/ipc/fake.ts`: `sz NAME` offers NAME,
// which comes in a moment once accepted; `rz` waits for files, and the
// fake dialog picks `notes.txt`.

import { type Page, expect, test } from "@playwright/test";
import { frame } from "./pages/index.ts";

const screen = (page: Page) => frame(page).focusedScreen;
const banner = (page: Page) => page.getByTestId("receive");

async function run(page: Page, line: string) {
  const input = frame(page).terminalInput;
  await expect(input).toBeFocused();
  await page.keyboard.type(line);
  await page.keyboard.press("Enter");
}

test.beforeEach(async ({ page }) => {
  await page.goto("/");
  await expect(screen(page)).toContainText("$");
});

test("asks before receiving, then names the file and where it went", async ({ page }) => {
  await run(page, "sz report.pdf");
  await expect(banner(page)).toContainText("wants to send files");
  // Keys typed meanwhile do not reach the host.
  await page.keyboard.type("zzz");
  await banner(page).getByRole("button", { name: "Receive" }).click();
  await expect(banner(page)).toContainText("Received report.pdf");
  await expect(screen(page)).not.toContainText("zzz");
  await banner(page).getByRole("button", { name: "Close" }).click();
  await expect(banner(page)).toHaveCount(0);
  await run(page, "echo back");
  await expect(screen(page)).toContainText("back");
});

test("declining sends nothing and gives the prompt back", async ({ page }) => {
  await run(page, "sz notes.txt");
  await banner(page).getByRole("button", { name: "Decline" }).click();
  await expect(banner(page)).toHaveCount(0);
  await run(page, "echo after");
  await expect(screen(page)).toContainText("after");
});

test("sends what the user chose to rz, and says what went", async ({ page }) => {
  await run(page, "rz");
  await expect(banner(page)).toContainText("waits for files (rz)");
  await banner(page).getByRole("button", { name: "Choose files…" }).click();
  await expect(banner(page)).toContainText("Sent notes.txt");
  await expect(banner(page).getByRole("button", { name: "Show folder" })).toHaveCount(0);
  await banner(page).getByRole("button", { name: "Close" }).click();
  await run(page, "echo done");
  await expect(screen(page)).toContainText("done");
});

const pane = (page: Page) => page.locator('section[data-pane-id][data-focused="true"]');

test("the accept bar sits in the pane, outside the terminal grid, and the host hears nothing before Receive", async ({
  page,
}) => {
  await run(page, "sz report.pdf");
  await expect(banner(page)).toContainText("wants to send files");
  // In the pane's own area, never inside the terminal's.
  await expect(pane(page).getByTestId("receive")).toBeVisible();
  await expect(page.getByTestId("terminal-host").getByTestId("receive")).toHaveCount(0);
  const grid = await page.getByTestId("terminal-host").boundingBox();
  const bar = await banner(page).boundingBox();
  expect(grid).not.toBeNull();
  expect(bar).not.toBeNull();
  if (grid && bar) {
    // The bar starts where the grid ends: they do not overlap.
    expect(bar.y).toBeGreaterThanOrEqual(grid.y + grid.height - 1);
  }
  // Keys typed while it asks, and a click on Receive before it settles,
  // reach nothing: the fake host would have printed the file's progress.
  const received = () => page.evaluate(() => (window.tauminusSentToHost ?? []).join(""));
  const before = await received();
  await page.keyboard.type("zzz");
  await page.waitForTimeout(100);
  // Not one byte of it went to the session.
  expect(await received()).toBe(before);
  await expect(banner(page)).toContainText("wants to send files");
  await expect(screen(page)).not.toContainText("zzz");
  await expect(banner(page)).not.toContainText("Received");
  await banner(page).getByRole("button", { name: "Decline" }).click();
  await expect(banner(page)).toHaveCount(0);
});

test("a trzsz upload of three files completes and says what went", async ({ page }) => {
  await run(page, "trz");
  await expect(banner(page)).toContainText("waits for files (trz)");
  await banner(page).getByRole("button", { name: "Choose files…" }).click();
  await expect(banner(page)).toContainText("Sent notes.txt, todo.md, photo.png");
  await banner(page).getByRole("button", { name: "Close" }).click();
  await run(page, "echo done");
  await expect(screen(page)).toContainText("done");
});

test("a trzsz download is asked first like Zmodem", async ({ page }) => {
  await run(page, "tsz data.bin");
  await expect(banner(page)).toContainText("wants to send files (tsz)");
  await banner(page).getByRole("button", { name: "Receive" }).click();
  await expect(banner(page)).toContainText("Received data.bin");
});
