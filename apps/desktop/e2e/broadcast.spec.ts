// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

// Broadcast input: what is typed in one selected pane goes to the others,
// Ctrl+C at once; and a snippet run on several saved hosts, one pane each.

import { type Page, expect, test } from "@playwright/test";
import { dialogs, frame, palette as palettePage } from "./pages/index.ts";

const panes = (page: Page) => frame(page).panes;
const screenOf = (page: Page, index: number) => panes(page).nth(index).locator(".xterm-rows");
const sidebar = (page: Page) => frame(page).sidebar;

async function palette(page: Page, command: string) {
  await palettePage(page).run(command);
}

async function newHost(page: Page, name: string) {
  await sidebar(page).getByRole("button", { name: "Add host", exact: true }).click();
  const editor = dialogs(page).named("New host");
  await editor.getByLabel("Name").fill(name);
  await editor.getByLabel("Address").fill("prompt.test");
  await editor.getByLabel("User (blank inherits)").fill(name);
  await editor.getByRole("button", { name: "Save" }).click();
  await expect(editor).toHaveCount(0);
}

async function logIn(page: Page, user: string) {
  await dialogs(page).trustOnce.first().click();
  const password = dialogs(page).named(`Password for ${user}@prompt.test`);
  await password.getByLabel("Password", { exact: true }).fill("secret");
  await password.getByLabel("Password", { exact: true }).press("Enter");
}

test.beforeEach(async ({ page }) => {
  await page.goto("/");
  await expect(screenOf(page, 0)).toContainText("$");
});

test("typing in one pane of a broadcast reaches the others, and Ctrl+C at once", async ({
  page,
}) => {
  await palette(page, "Split pane right");
  await expect(panes(page)).toHaveCount(2);
  await expect(screenOf(page, 1)).toContainText("$");
  await palette(page, "Broadcast input to every pane in this tab");
  await expect(page.getByTestId("broadcast-badge")).toHaveCount(2);

  await page.keyboard.type("echo half");
  await page.keyboard.press("Control+C");
  await page.keyboard.type("echo both");
  await page.keyboard.press("Enter");
  // Rows join without breaks: the output, then the next prompt.
  await Promise.all(
    [0, 1].map((index) =>
      expect(screenOf(page, index)).toContainText("echo half^C$ echo bothboth$"),
    ),
  );

  await palette(page, "Stop broadcasting input");
  await expect(page.getByTestId("broadcast-badge")).toHaveCount(0);
  await page.keyboard.type("echo alone");
  await page.keyboard.press("Enter");
  await expect(screenOf(page, 1)).toContainText("alone");
  await expect(screenOf(page, 0)).not.toContainText("alone");
});

test("authentication input stays local when both broadcast panes ask for it", async ({ page }) => {
  await palette(page, "Split pane right");
  await expect(screenOf(page, 1)).toContainText("$");
  await palette(page, "Broadcast input to every pane in this tab");
  await expect(page.getByTestId("broadcast-badge")).toHaveCount(2);

  await page.keyboard.type("sudo");
  await page.keyboard.press("Enter");
  await Promise.all(
    [0, 1].map((index) => expect(screenOf(page, index)).toContainText("password for me:")),
  );

  await page.keyboard.type("hunter2");
  await page.keyboard.press("Enter");
  await expect(screenOf(page, 1)).toContainText("sudo: ok");
  await expect(page.getByRole("status").or(page.getByRole("alert")).first()).toContainText(
    /Broadcast (held a secret back|skipped .*waiting for authentication)/,
  );
  await expect(screenOf(page, 0)).not.toContainText("sudo: ok");

  await panes(page).nth(0).locator(".xterm-screen").click();
  await page.keyboard.type("another-test-password");
  await page.keyboard.press("Enter");
  await expect(screenOf(page, 0)).toContainText("sudo: ok");

  await page.keyboard.type("echo after");
  await page.keyboard.press("Enter");
  await Promise.all(
    [0, 1].map((index) => expect(screenOf(page, index)).toContainText("echo afterafter$")),
  );
});

test("a snippet runs on several saved hosts, one pane each", async ({ page }) => {
  await newHost(page, "web1");
  await newHost(page, "web2");
  await palette(page, "Snippets");
  const dialog = dialogs(page).named("Snippets");
  await dialog.getByRole("button", { name: "New snippet" }).click();
  await dialog.getByLabel("Name").fill("hello");
  await dialog.getByLabel("Command").fill("echo hello from {{who:all}}");
  await dialog.getByRole("button", { name: "Save" }).click();
  await dialog.getByRole("button", { name: "Run hello on hosts" }).click();

  const picker = dialogs(page).named("Run hello on hosts");
  await picker.getByRole("checkbox", { name: /web1/ }).check();
  await picker.getByRole("checkbox", { name: /web2/ }).check();
  await picker.getByRole("button", { name: "Run on 2 hosts" }).click();
  const form = dialogs(page).named("Run hello");
  await form.getByLabel("who").fill("both");
  await form.getByRole("button", { name: "Run" }).click();

  await expect(panes(page)).toHaveCount(2);
  await logIn(page, "web1");
  await logIn(page, "web2");
  // Typed after the login, once each: the command, its output, the prompt.
  await Promise.all(
    [0, 1].map((index) =>
      expect(screenOf(page, index)).toContainText(
        "Welcome to prompt.test$ echo hello from bothhello from both$",
      ),
    ),
  );
  await expect(page.getByTestId("broadcast-badge")).toHaveCount(2);
});
