// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

// SSH flows of a saved host against the fake hosts in `src/ipc/fake.ts`:
// `prompt.test` asks to trust its key and for the password `secret`,
// `kbd.test` asks for the code 123456, `changed.test` has a changed key, and
// others do not resolve. Each host is saved through Add host first.

import { type Page, expect, test } from "@playwright/test";
import { dialogs, frame } from "./pages/index.ts";

const focusedPane = (page: Page) => frame(page).focusedPane;
const screenOf = (page: Page) => focusedPane(page).locator(".xterm-rows");

/** Saves `name` at `address` and connects to it. */
async function connect(page: Page, name: string, address: string, user = "alice", port?: number) {
  await frame(page).addHost({ name, address, user, ...(port !== undefined && { port }) });
  await frame(page).connectHost(name);
}

test.beforeEach(async ({ page }) => {
  await page.goto("/");
  await expect(screenOf(page)).toContainText("$");
});

test("trusts a new host, signs in with a password, and runs a command", async ({ page }) => {
  await connect(page, "web", "prompt.test");
  await expect(frame(page).tab({ name: /^web/ })).toHaveAttribute("aria-selected", "true");

  const hostKey = dialogs(page).named("New host: prompt.test");
  await expect(hostKey.getByTestId("host-key-fingerprint")).toHaveText(/^SHA256:/);
  await expect(hostKey.getByRole("button", { name: "Cancel" })).toBeFocused();
  await hostKey.getByRole("button", { name: "Trust and remember" }).click();

  const password = dialogs(page).named("Password for alice@prompt.test");
  await password.getByLabel("Password").fill("wrong");
  await password.getByLabel("Password").press("Enter");
  // Asked again, with the field cleared.
  await expect(password.getByLabel("Password")).toHaveValue("");
  await password.getByLabel("Password").fill("secret");
  await password.getByRole("button", { name: "Continue" }).click();

  await expect(screenOf(page)).toContainText("Welcome to prompt.test");
  await expect(frame(page).tab({ name: /^web/ })).toHaveAttribute("aria-selected", "true");
  await page.keyboard.type("echo over ssh");
  await page.keyboard.press("Enter");
  await expect(screenOf(page)).toContainText("over ssh");
});

test("answers a keyboard-interactive challenge", async ({ page }) => {
  await connect(page, "two-factor", "kbd.test", "bob", 2222);
  await dialogs(page).trustOnce.click();
  const challenge = dialogs(page).named("Two-factor");
  await expect(challenge).toContainText("Enter the code from your app");
  await challenge.getByLabel("Code:").fill("123456");
  await challenge.getByLabel("Code:").press("Enter");
  await expect(screenOf(page)).toContainText("Welcome to kbd.test");
});

test("blocks a changed host key and offers no way around it", async ({ page }) => {
  await connect(page, "moved", "changed.test");
  const alert = page.getByRole("alert");
  await expect(alert.getByRole("heading")).toHaveText(
    "Warning: the host key for moved has changed",
  );
  await expect(alert).toContainText("known_hosts:3");
  await expect(alert).toContainText("The host key does not match the one on record.");
  await expect(alert.getByRole("button", { name: "Try again" })).toHaveCount(0);
});

test("cancelling the host key prompt ends the attempt and allows a retry", async ({ page }) => {
  await connect(page, "web", "prompt.test");
  await dialogs(page).named("New host: prompt.test").press("Escape");
  const alert = page.getByRole("alert");
  await expect(alert.getByRole("heading")).toHaveText("Connection to web cancelled");
  await alert.getByRole("button", { name: "Try again" }).click();
  await expect(dialogs(page).named("New host: prompt.test")).toBeVisible();
});

test("reports an unreachable host with next steps", async ({ page }) => {
  await connect(page, "nobody", "nobody.test");
  const alert = page.getByRole("alert");
  await expect(alert.getByRole("heading")).toHaveText("Could not reach nobody");
  await expect(alert).toContainText(
    "The host name did not resolve or the network did not reach the host.",
  );
  await expect(alert).toContainText("Check the host name and port");
});

test("says when a password manager gave no secret, and how to sign in to it", async ({ page }) => {
  await connect(page, "managed", "locked-manager.test");
  const alert = page.getByRole("alert");
  await expect(alert.getByRole("heading")).toHaveText(
    "Could not read the secret to sign in to managed",
  );
  await expect(alert).toContainText("reads it from a password manager");
  await expect(alert).toContainText("run vault login");
  await expect(alert).not.toContainText("ssh-agent");
  await expect(alert.getByRole("button", { name: "Try again" })).toBeVisible();
});

test("a split of an SSH pane connects to the same host", async ({ page }) => {
  await connect(page, "two-factor", "kbd.test", "bob");
  await dialogs(page).trustOnce.click();
  await page.getByLabel("Code:").fill("123456");
  await page.getByLabel("Code:").press("Enter");
  await expect(screenOf(page)).toContainText("Welcome to kbd.test");
  await page.keyboard.press("Control+Shift+D");
  await expect(dialogs(page).named("New host: kbd.test")).toBeVisible();
});
