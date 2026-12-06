// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

// Add host, steps Connection and Verify identity, against the fake host_test
// in `src/ipc/fake-host-test.ts`: `prompt.test` asks to trust its key, then
// the password `secret`; `changed.test` presents a changed key Tauminus saved;
// `changed-ssh.test` one saved in ~/.ssh; `offline.test` does not answer.
// Any other host cannot be resolved.

import { type Page, expect, test } from "@playwright/test";
import { frame, palette } from "./pages/index.ts";

const dialog = (page: Page) => frame(page).addHostDialog;
const field = (page: Page, name: string) =>
  dialog(page).getByRole("textbox", { name, exact: true });
const button = (page: Page, name: string) =>
  dialog(page).getByRole("button", { name, exact: true });

async function open(page: Page, quick: string) {
  await frame(page).addHostButton.click();
  await expect(field(page, "Quick connect")).toBeFocused();
  await page.keyboard.type(quick);
}

test.beforeEach(async ({ page }) => {
  await page.goto("/");
  await expect(frame(page).focusedScreen).toContainText("$");
});

test("Quick connect fills the form, and Enter connects, verifies and saves", async ({ page }) => {
  await open(page, "alice@prompt.test:22");
  await expect(field(page, "Host name or IP")).toHaveValue("prompt.test");
  await expect(field(page, "User name")).toHaveValue("alice");
  await expect(field(page, "Name")).toHaveValue("prompt");
  await page.keyboard.press("Enter");

  const steps = dialog(page).getByRole("list", { name: "Add host steps" });
  await expect(steps.locator('[aria-current="step"]')).toHaveText("2Verify identity");
  await expect(dialog(page).getByTestId("host-key-fingerprint")).toHaveText(/^SHA256:/);
  await expect(button(page, "Trust and continue")).toBeFocused();
  await button(page, "Trust and continue").click();

  const password = page.getByRole("dialog", { name: "Password for alice@prompt.test" });
  await password.getByLabel("Password", { exact: true }).fill("secret");
  await password.getByLabel("Password", { exact: true }).press("Enter");
  await button(page, "Continue").click();
  await button(page, "Open prompt").click();
  await expect(dialog(page)).toHaveCount(0);
  await expect(frame(page).project("Home on prompt")).toBeVisible();
  await expect(frame(page).host("prompt")).toBeVisible();
});

test("an unreachable host keeps every entry on Connection", async ({ page }) => {
  await open(page, "alice@offline.test");
  await button(page, "Connect & check environment").click();
  await expect(dialog(page).getByRole("alert")).toContainText("Host unreachable");
  await expect(field(page, "Host name or IP")).toHaveValue("offline.test");
  await expect(field(page, "User name")).toHaveValue("alice");
  await expect(button(page, "Connect again")).toBeVisible();
  await button(page, "Cancel").click();
  await expect(frame(page).host("offline")).toHaveCount(0);
});

test("a field's error shows once it is left", async ({ page }) => {
  await frame(page).addHostButton.click();
  await field(page, "Port").fill("0");
  await expect(dialog(page).getByText("Port must be 1 to 65535")).toHaveCount(0);
  await page.keyboard.press("Tab");
  await expect(dialog(page).getByText("Port must be 1 to 65535")).toBeVisible();
  await expect(field(page, "Port")).toHaveAttribute("aria-invalid", "true");
});

test("a changed key shows both keys, focuses Cancel and replaces only on request", async ({
  page,
}) => {
  await open(page, "alice@changed.test");
  await page.keyboard.press("Enter");
  await expect(dialog(page).getByText("Host key changed for changed.test")).toBeVisible();
  await expect(dialog(page).getByTestId("saved-host-key")).toContainText("SHA256:");
  await expect(dialog(page).getByTestId("presented-host-key")).toContainText("SHA256:");
  await expect(button(page, "Cancel")).toBeFocused();
  await button(page, "Replace saved key and continue").click();
  await button(page, "Continue").click();
  await button(page, "Open changed").click();
  await expect(dialog(page)).toHaveCount(0);
  await expect(frame(page).host("changed")).toBeVisible();
});

test("a changed key saved in ~/.ssh cannot be replaced here", async ({ page }) => {
  await open(page, "alice@changed-ssh.test");
  await page.keyboard.press("Enter");
  const replace = button(page, "Replace saved key and continue");
  await expect(replace).toHaveAttribute("aria-disabled", "true");
  await expect(dialog(page).getByTestId("remove-key-command")).toHaveText(
    "ssh-keygen -R changed-ssh.test -f ~/.ssh/known_hosts",
  );
});

test("a saved host's environment is checked from its menu, with its entries filled", async ({
  page,
}) => {
  await frame(page).addHost({ name: "build", address: "offline.test", user: "alice", port: 2200 });
  await frame(page).hostAction("build", "Check environment…");
  const check = page.getByRole("dialog", { name: "Check build" });
  const entry = (name: string) => check.getByRole("textbox", { name, exact: true });
  await expect(entry("Host name or IP")).toHaveValue("offline.test");
  await expect(entry("Port")).toHaveValue("2200");
  await expect(entry("User name")).toHaveValue("alice");
  await check.getByRole("button", { name: "Connect & check environment", exact: true }).click();
  await expect(check.getByRole("alert")).toContainText("Host unreachable");
  await check.getByRole("button", { name: "Cancel", exact: true }).click();
  await expect(check).toHaveCount(0);
  await expect(frame(page).host("build")).toBeVisible();
});

test("Import from SSH config marks a host already added and imports the chosen ones without connecting", async ({
  page,
}) => {
  // Saved first, at prompt's address, under another name and user.
  await frame(page).addHost({ name: "prompt-box", address: "prompt.test", user: "carol" });
  await frame(page).addHostButton.click();
  await dialog(page).getByRole("tab", { name: "Import from SSH config" }).click();
  await button(page, "Read ~/.ssh/config").click();
  await expect(dialog(page).getByText("4 hosts in ~/.ssh/config on This computer")).toBeVisible();
  const list = dialog(page).getByRole("list", { name: "Hosts in ~/.ssh/config" });
  const row = (target: string) =>
    list.getByRole("listitem").filter({ hasText: target }).getByRole("checkbox");
  await expect(row("prompt → alice@prompt.test:22")).toHaveAttribute("aria-disabled", "true");
  await expect(list.getByText("Already added as prompt-box")).toBeVisible();
  await expect(list.getByText("IdentityFile ~/.ssh/kbd_ed25519 and 1 more")).toBeVisible();
  await row("kbd → bob@kbd.test:22").check();
  await row("changed → me@changed.test:22").check();
  await button(page, "Import selected (2)").click();
  await expect(dialog(page)).toHaveCount(0);
  await expect(page.getByText("Imported 2 hosts. Connect to run preflight.")).toBeVisible();
  await expect(frame(page).host("kbd")).toBeVisible();
  await expect(frame(page).host("changed")).toBeVisible();
  // Saved, not connected: no tab opened for them.
  await expect(frame(page).tab({ name: /^kbd/ })).toHaveCount(0);
});

test("the palette's Import hosts from ~/.ssh/config opens Add host on its mode, read on request", async ({
  page,
}) => {
  await page.keyboard.press("Control+Shift+P");
  const input = palette(page).input;
  await input.fill("Import hosts from ~/.ssh/config");
  await input.press("Enter");
  await expect(dialog(page).getByRole("tab", { name: "Import from SSH config" })).toHaveAttribute(
    "aria-selected",
    "true",
  );
  const list = dialog(page).getByRole("list", { name: "Hosts in ~/.ssh/config" });
  // Nothing runs before the warning about Match exec was shown.
  await expect(list).toHaveCount(0);
  await button(page, "Read ~/.ssh/config").click();
  await expect(list).toBeVisible();
});
