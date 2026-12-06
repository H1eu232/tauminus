// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { expect, test } from "@playwright/test";

import { bootScenario } from "./fixtures/index.ts";
import { dialogs, frame, palette, settings } from "./pages/index.ts";

test("ranks groups, wraps selection, and remembers the command that ran", async ({ page }) => {
  await page.goto("/");
  await expect(frame(page).terminalInput).toBeFocused();
  const search = palette(page);
  await search.open();
  const dialog = dialogs(page).named("Command palette");
  const groups = dialog.getByRole("group");
  const names = ["Navigate", "Terminal & agents", "Project & sessions", "Host tools", "Settings"];
  await expect(groups.locator(":scope > div:first-child")).toHaveText(names);
  await expect(search.options.first()).toHaveAttribute("aria-selected", "true");
  await search.input.press("ArrowUp");
  await expect(search.options.last()).toHaveAttribute("aria-selected", "true");
  await search.input.press("ArrowDown");
  await expect(search.options.first()).toHaveAttribute("aria-selected", "true");

  await search.input.fill("settings");
  await expect(groups.first()).toHaveAccessibleName("Settings");
  await expect(search.options.first()).toHaveAttribute("aria-selected", "true");
  await search.input.press("Enter");
  await expect(dialogs(page).named("Settings")).toBeVisible();
  await page.keyboard.press("Escape");
  await search.open();
  await expect(groups.locator(":scope > div:first-child")).toHaveText(["Recent", ...names]);
  await expect(groups.first().getByRole("option", { name: /^Settings/u })).toBeVisible();
  await search.input.press("Escape");
  await expect(dialog).toHaveCount(0);
  await expect(frame(page).terminalInput).toBeFocused();
});

test("keeps unavailable results selectable and the dialog anchored while searching", async ({
  page,
}) => {
  await page.emulateMedia({ reducedMotion: "reduce" });
  await page.goto("/");
  await expect(frame(page).terminalInput).toBeFocused();
  const search = palette(page);
  await search.open();
  const dialog = dialogs(page).named("Command palette");
  const top = (await dialog.boundingBox())?.y;
  await search.input.fill("detach from tmux");
  await expect(search.options.first()).toHaveAttribute("aria-disabled", "true");
  await expect(search.options.first()).toContainText("The focused pane is not a tmux session");
  await search.input.press("Enter");
  await expect(dialog.getByRole("status")).toContainText("The focused pane is not a tmux session");
  await expect(search.input).toBeFocused();
  expect((await dialog.boundingBox())?.y).toBe(top);

  await search.input.fill("unmatched-query-123");
  await expect(dialog.getByText(/unmatched-query-123.*Try/u)).toBeVisible();
  await expect(search.input).not.toHaveAttribute("aria-activedescendant");
  expect((await dialog.boundingBox())?.y).toBe(top);
});

for (const query of ["add host", "new host", "connect", "ssh"]) {
  test(`finds Add host for “${query}”`, async ({ page }) => {
    await page.goto("/");
    await expect(frame(page).terminalInput).toBeFocused();
    const search = palette(page);
    await search.open();
    await search.input.fill(query);
    await expect(search.options.getByText("Add host", { exact: true })).toBeVisible();
  });
}

test("saves a host from the palette with the sidebar collapsed", async ({ page }) => {
  await page.goto("/");
  const workArea = frame(page);
  await workArea.sidebarToggle.click();
  await expect(workArea.sidebar).toHaveCount(0);

  await palette(page).runFromHeader("add host");
  const editor = workArea.addHostDialog;
  await editor.getByRole("textbox", { name: "Host name or IP", exact: true }).fill("prompt.test");
  await editor.getByRole("textbox", { name: "User name", exact: true }).fill("me");
  await editor.getByRole("textbox", { name: "Name", exact: true }).fill("from-palette");
  await editor.getByRole("button", { name: "Save host" }).click();
  await expect(editor).toHaveCount(0);
  await expect(workArea.sidebar).toHaveCount(0);

  await workArea.sidebarToggle.click();
  await expect(workArea.host("from-palette")).toBeVisible();
  await expect(workArea.tabs).toHaveCount(1);
});

for (const command of ["Clear scrollback", "Switch the sidebar between tree and rail"]) {
  test(`returns focus to the terminal after running “${command}” from the header`, async ({
    page,
  }) => {
    await page.goto("/");
    const workArea = frame(page);
    await expect(workArea.terminalInput).toBeFocused();
    await palette(page).runFromHeader(command);
    await expect(workArea.terminalInput).toBeFocused();
  });
}

test("lets a dialog opened from the header palette take focus", async ({ page }) => {
  await page.goto("/");
  await expect(frame(page).terminalInput).toBeFocused();
  await palette(page).runFromHeader("Settings");
  await expect(settings(page).search).toBeFocused();
});

test("the scoped palette switches to a different open tab", async ({ page }) => {
  await page.goto("/");
  const workArea = frame(page);
  await expect(workArea.terminalInput).toBeFocused();
  await workArea.newTab();
  await expect(workArea.tabs).toHaveCount(2);
  await expect(workArea.tabs.last()).toHaveAttribute("aria-selected", "true");

  const search = palette(page);
  await search.runFromHeader("Find a project or tab");
  await expect(search.input).toBeFocused();
  await expect(dialogs(page).named("Find a project or tab")).toBeVisible();
  await expect(search.options).toHaveCount(3);
  await expect(search.options.first()).toContainText("Terminal");
  await expect(search.options.nth(1)).toContainText("Terminal (2)");
  await search.input.fill("add host");
  await expect(search.options).toHaveCount(0);
  await search.input.fill("terminal");
  await search.input.press("Enter");
  await expect(workArea.tabs.first()).toHaveAttribute("aria-selected", "true");
  await expect(workArea.terminalInput).toBeFocused();
});

test("finds same-named saved projects by host and path in the scoped palette", async ({ page }) => {
  await bootScenario(page, "ten-hosts");
  const search = palette(page);
  await search.runFromHeader("Find a project or tab");
  await search.input.fill("synapse");
  await expect(search.options).toHaveCount(2);
  await expect(search.options.filter({ hasText: "This computer" })).toContainText(
    "C:\\work\\synapse",
  );
  await expect(search.options.filter({ hasText: "dev-box" })).toContainText("/home/vinh/synapse");
  await search.input.fill("/home/vinh/synapse");
  await expect(search.options).toHaveCount(1);
  await search.input.press("Enter");
  await expect(dialogs(page).named("Find a project or tab")).toHaveCount(0);
  await expect(page.getByText("No open tabs in Synapse.")).toBeVisible();
  await expect(frame(page).tabs).toHaveCount(0);
});

for (const form of ["tree", "rail"] as const) {
  test(`going to a tab expands exactly its host and project with the sidebar in ${form} form`, async ({
    page,
  }) => {
    await bootScenario(page, "ten-hosts");
    const workArea = frame(page);
    await palette(page).runFromHeader("/home/vinh/synapse");
    await page.getByRole("button", { name: "Open terminal", exact: true }).click();
    await expect(workArea.tabs).toHaveCount(1);
    await expect(workArea.terminalInput).toBeFocused();
    const tab = await workArea.tabs.first().getAttribute("data-tab-id");
    await workArea.project("Home").click();
    await workArea.sidebar.getByRole("button", { name: "Collapse all hosts and projects" }).click();
    await workArea.sidebar.getByRole("searchbox", { name: "Search hosts" }).fill("staging");
    await expect(workArea.host("dev-box")).toHaveCount(0);
    if (form === "rail") {
      await workArea.sidebarToggle.click();
      await expect(workArea.sidebar).toHaveCount(0);
    }

    const search = palette(page);
    await search.runFromHeader("Find a project or tab");
    await search.input.fill("dev-box");
    await expect(search.options.first()).toContainText("/home/vinh/synapse");
    await search.input.press("Enter");

    await expect(workArea.tabs).toHaveCount(1);
    await expect(workArea.tabs.first()).toHaveAttribute("data-tab-id", tab ?? "");
    await expect(workArea.terminalInput).toBeFocused();
    if (form === "rail") {
      await expect(workArea.sidebar).toHaveCount(0);
      await workArea.sidebarToggle.click();
    }
    const expanded = workArea.hostTree.locator('[role="treeitem"][aria-expanded="true"]');
    await expect(expanded).toHaveCount(2);
    await expect(workArea.host("dev-box")).toHaveAttribute("aria-expanded", "true");
    await expect(workArea.project("Synapse")).toHaveAttribute("aria-expanded", "true");
    await expect(
      workArea.hostTree.locator('[aria-level="3"][aria-current="page"]'),
    ).toBeInViewport();
  });
}

test("keeps composing and restores the header button on Escape", async ({ page }) => {
  await page.goto("/");
  const header = frame(page).searchButton;
  await header.click();
  const search = palette(page);
  await expect(search.input).toBeFocused();
  await search.input.fill("settings");
  await search.input.dispatchEvent("keydown", { key: "Enter", isComposing: true });
  await search.input.dispatchEvent("keydown", { key: "Escape", isComposing: true });
  await expect(search.input).toBeFocused();
  await search.input.press("Escape");
  await expect(header).toBeFocused();
});

for (const [platform, userAgent, openKey, settingsShortcut, newTerminal, maximize, maximizeKey] of [
  [
    "Linux",
    "Linux",
    "Control+Shift+P",
    "Ctrl+,",
    "Ctrl+Shift+T",
    "Ctrl+Shift+Enter",
    "Control+Shift+Enter",
  ],
  ["macOS", "Macintosh", "Meta+Shift+P", "⌘,", "⌘T", "⇧⌘Enter", "Meta+Shift+Enter"],
] as const) {
  test.describe(platform, () => {
    test.use({ userAgent });
    test("shows the platform shortcuts and opens with the advertised key", async ({ page }) => {
      await page.goto("/");
      await expect(frame(page).terminalInput).toBeFocused();
      await page.keyboard.press(openKey);
      const search = palette(page);
      await expect(search.input).toBeFocused();
      await search.input.fill("settings");
      await expect(search.options.first().locator("kbd")).toHaveText(settingsShortcut);
      await search.input.fill("new local terminal");
      await expect(search.options.first().locator("kbd")).toHaveText(newTerminal);
      await search.input.press("Escape");
      await page.keyboard.press(platform === "macOS" ? "Meta+T" : "Control+Shift+T");
      await expect(frame(page).tabs).toHaveCount(2);
      await search.runFromHeader("Split pane right");
      await expect(frame(page).panes).toHaveCount(2);
      await frame(page).searchButton.click();
      await search.input.fill("maximise pane");
      await expect(search.options.first().locator("kbd")).toHaveText(maximize);
      await search.input.press("Enter");
      await expect(frame(page).panes).toHaveCount(1);
      await expect(frame(page).terminalInput).toBeFocused();
      await page.keyboard.press(openKey);
      await search.input.fill("restore panes");
      await expect(search.options.first()).toContainText("Restore panes");
      await expect(search.options.first().locator("kbd")).toHaveText(maximize);
      await search.input.press("Escape");
      await page.keyboard.press(maximizeKey);
      await expect(frame(page).panes).toHaveCount(2);
    });
  });
}

test.describe("on a touch screen", () => {
  test.use({ hasTouch: true, viewport: { width: 390, height: 844 } });

  test("provides touch-sized rows and a visible close control", async ({ page }) => {
    await page.goto("/");
    await frame(page).searchButton.tap();
    const search = palette(page);
    await expect(search.input).toHaveCSS("font-size", "16px");
    await expect(search.options.first()).toHaveCSS("min-height", "40px");
    await dialogs(page).named("Command palette").getByRole("button", { name: "Close" }).tap();
    await expect(search.input).toHaveCount(0);
  });
});
