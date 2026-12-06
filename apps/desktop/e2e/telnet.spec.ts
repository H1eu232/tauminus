// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

// A saved Telnet host: chosen in the editor, warned about, and opened
// without SSH's prompts, against the in-memory backend.

import { type Page, expect, test } from "@playwright/test";
import { frame } from "./pages/index.ts";

const focusedScreen = (page: Page) => frame(page).focusedScreen;

test("a Telnet host opens without SSH prompts and has no files", async ({ page }) => {
  await page.goto("/");
  await expect(focusedScreen(page)).toContainText("$");
  // Add host is SSH; the protocol changes in Edit host.
  await frame(page).addHost({ name: "router", address: "10.0.0.1" });
  const editor = await frame(page).editHost("router");
  await editor.getByLabel("Protocol").selectOption("telnet");
  await expect(editor).toContainText("clear text");
  await editor.getByRole("button", { name: "Save" }).click();
  await expect(editor).toHaveCount(0);

  const menu = await frame(page).openHostMenu("router");
  await expect(menu.getByRole("menuitem", { name: "Connect", exact: true })).toHaveCount(1);
  await expect(menu.getByRole("menuitem", { name: "Files", exact: true })).toHaveCount(0);
  await page.keyboard.press("Escape");
  await frame(page).connectHost("router");
  await expect(focusedScreen(page)).toContainText("Connected to router over Telnet");
  await expect(frame(page).tab({ name: /^router/ })).toHaveAttribute("aria-selected", "true");
  await page.keyboard.type("echo over telnet");
  await page.keyboard.press("Enter");
  await expect(focusedScreen(page)).toContainText("echo over telnetover telnet$");
});
