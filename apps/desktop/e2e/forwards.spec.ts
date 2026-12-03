// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

// Forwarding rules: saved in the host editor, started and stopped from the
// palette, against the in-memory backend in `src/ipc/fake-forwards.ts`.

import { type Page, expect, test } from "@playwright/test";
import { dialogs, frame, palette as palettePage } from "./pages/index.ts";

const sidebar = (page: Page) => frame(page).sidebar;
const focusedScreen = (page: Page) => frame(page).focusedScreen;

async function palette(page: Page, command: string) {
  await palettePage(page).run(command);
}

test.beforeEach(async ({ page }) => {
  await page.goto("/");
  await expect(focusedScreen(page)).toContainText("$");
  await sidebar(page).getByRole("button", { name: "Add host", exact: true }).click();
  const dialog = dialogs(page).named("New host");
  await dialog.getByLabel("Name").fill("db");
  await dialog.getByLabel("Address").fill("db.internal");
  await dialog.getByText("Port forwarding").click();
  await dialog.getByRole("button", { name: "Add Local (-L)" }).click();
  // Named "New rule" until it has a name, then by it.
  const rule = dialog.locator("fieldset").nth(0);
  await rule.getByLabel("Rule name").fill("postgres");
  await rule.getByLabel("Listen port").fill("15432");
  await rule.getByLabel("Destination port").fill("5432");
  await dialog.getByRole("button", { name: "Add SOCKS (-D)" }).click();
  await dialog.locator("fieldset").nth(1).getByLabel("Rule name").fill("busy");
  await dialog.getByRole("button", { name: "Save" }).click();
  await expect(dialog).toHaveCount(0);
});

test("a saved rule starts and stops from the palette", async ({ page }) => {
  await palette(page, "db postgres");
  const list = dialogs(page).named("Port forwarding");
  const postgres = list.getByRole("listitem").filter({ hasText: "postgres" });
  await expect(postgres).toContainText("localhost:41000 → localhost:5432 (from the server)");
  await expect(postgres).toContainText("Listening on 41000");
  await postgres.getByRole("button", { name: "Stop" }).click();
  await expect(postgres).toContainText("Stopped");
  await page.keyboard.press("Escape");
  await expect(list).toHaveCount(0);

  await palette(page, "Start forward: postgres");
  await expect(dialogs(page).named("Port forwarding").getByRole("listitem").first()).toContainText(
    "Listening on",
  );
  await page.keyboard.press("Escape");
  await page.keyboard.press("Control+Shift+P");
  const stop = palettePage(page).options.filter({ hasText: "Stop forward: postgres" }).first();
  await expect(stop.getByText("db", { exact: true })).toBeVisible();
});

test("a rule that cannot start says why", async ({ page }) => {
  await palette(page, "Port forwarding");
  const busy = dialogs(page)
    .named("Port forwarding")
    .getByRole("listitem")
    .filter({ hasText: "busy" });
  await expect(busy).toContainText("SOCKS proxy on localhost:1080");
  await busy.getByRole("button", { name: "Start" }).click();
  await expect(busy).toContainText("address in use");
  await expect(busy.getByRole("button", { name: "Start" })).toBeEnabled();
});

test("the editor keeps rules and warns about a listener open to the network", async ({ page }) => {
  await frame(page).hostAction("db", "Edit host");
  const dialog = dialogs(page).named("Edit db");
  const postgres = dialog.getByRole("group", { name: "postgres" });
  await expect(postgres.getByLabel("Listen port")).toHaveValue("15432");
  await postgres.getByLabel("Listen on this machine").selectOption("any");
  await expect(postgres).toContainText("Other machines on the network can use this tunnel.");
  await postgres.getByLabel("Destination port").fill("0");
  await dialog.getByRole("button", { name: "Save" }).click();
  await expect(dialog).toContainText("postgres: the destination port must be 1 to 65535");
});
