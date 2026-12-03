// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

// A saved Mosh host: chosen in the editor, explained, and opened against
// the in-memory backend; files still go over SSH.

import { type Page, expect, test } from "@playwright/test";
import { dialogs, frame } from "./pages/index.ts";

const sidebar = (page: Page) => frame(page).sidebar;
const screen = (page: Page) => frame(page).focusedScreen;

test("a Mosh host opens over Mosh and keeps its files", async ({ page }) => {
  await page.goto("/");
  await expect(screen(page)).toContainText("$");
  await sidebar(page).getByRole("button", { name: "Add host", exact: true }).click();
  const editor = dialogs(page).named("New host");
  await editor.getByLabel("Name").fill("laptop-db");
  await editor.getByLabel("Address").fill("db.internal");
  await editor.getByLabel("Protocol").selectOption("mosh");
  await expect(editor).toContainText("UDP ports 60000 to 61000");
  await editor.getByRole("button", { name: "Save" }).click();
  await expect(editor).toHaveCount(0);

  const menu = await frame(page).openHostMenu("laptop-db");
  await expect(menu.getByRole("menuitem", { name: "Files", exact: true })).toHaveCount(1);
  await page.keyboard.press("Escape");
  await frame(page).connectHost("laptop-db");
  await expect(screen(page)).toContainText("Connected to laptop-db over Mosh");
  await page.keyboard.type("echo over mosh");
  await page.keyboard.press("Enter");
  await expect(screen(page)).toContainText("over mosh$");

  await frame(page).hostAction("laptop-db", "Edit host");
  await expect(dialogs(page).named("Edit laptop-db").getByLabel("Protocol")).toHaveValue("mosh");
});
