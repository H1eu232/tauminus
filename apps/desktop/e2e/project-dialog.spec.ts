// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { expect, test } from "@playwright/test";

import { TEN_HOSTS } from "./fixtures/index.ts";
import { frame } from "./pages/index.ts";

test.beforeEach(async ({ page }) => {
  await page.addInitScript((seed) => {
    window.tauminusSeed = seed;
  }, TEN_HOSTS);
  await page.goto("/");
  await frame(page).ready();
});

test("adds a project on a host with the keyboard alone", async ({ page }) => {
  const sidebar = frame(page);
  await sidebar.host("dev-box").press("Shift+F10");
  await page.getByRole("menuitem", { name: "Add project…" }).press("Enter");
  const dialog = page.getByRole("dialog", { name: "Add project" });
  const path = dialog.getByRole("textbox", { name: "Folder" });
  await expect(path).toBeFocused();
  await expect(dialog.getByRole("button", { name: "Host" })).toHaveText("dev-box");

  await expect(dialog.getByRole("listbox", { name: "Folders in /" })).toBeVisible();
  await page.keyboard.press("Shift+Tab");
  await expect(dialog.getByRole("option", { name: "This folder" })).toBeFocused();
  await page.keyboard.press("ArrowDown");
  await page.keyboard.press("Enter");
  await expect(dialog.getByRole("listbox", { name: "Folders in /home" })).toBeVisible();
  await page.keyboard.press("ArrowDown");
  await expect(dialog.getByRole("option", { name: "vinh" })).toBeFocused();
  await page.keyboard.press("Enter");
  const synapse = dialog.getByRole("option", { name: "synapse" });
  await expect(synapse).toHaveAccessibleDescription("Project Synapse");
  await page.keyboard.press("Backspace");
  await expect(dialog.getByRole("listbox", { name: "Folders in /home" })).toBeVisible();
  await page.keyboard.press("ArrowDown");
  await page.keyboard.press(" ");
  await expect(path).toHaveValue("/home/vinh");
  await expect(path).toHaveAccessibleDescription("Folder found on dev-box and readable");
  await expect(dialog.getByRole("textbox", { name: "Name" })).toHaveValue("vinh");

  await path.focus();
  await page.keyboard.press("Enter");
  await expect(dialog).toHaveCount(0);
  const added = sidebar.project("vinh");
  await expect(added).toHaveAttribute("aria-selected", "true");
  await expect(sidebar.host("dev-box")).toHaveAttribute("aria-expanded", "true");
});

test("points at the project that already uses a folder", async ({ page }) => {
  const sidebar = frame(page);
  await sidebar.host("dev-box").getByRole("button", { name: "Add project on dev-box" }).click();
  const dialog = page.getByRole("dialog", { name: "Add project" });
  const path = dialog.getByRole("textbox", { name: "Folder" });
  await path.fill("/home/vinh/synapse/");
  await expect(path).toHaveAccessibleDescription(
    "Synapse already uses this folder on dev-box. Open it",
  );
  await expect(dialog.getByRole("button", { name: "Add project" })).toHaveAttribute(
    "aria-disabled",
    "true",
  );
  await dialog.getByRole("button", { name: "Open it" }).click();
  await expect(dialog).toHaveCount(0);
  // This computer holds a Synapse too; the one on dev-box, second in the tree, is picked.
  const synapse = sidebar.project("Synapse");
  await expect(synapse).toHaveCount(2);
  await expect(synapse.nth(1)).toHaveAttribute("aria-selected", "true");
  await expect(synapse.nth(0)).toHaveAttribute("aria-selected", "false");
});
