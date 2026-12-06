// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

// Persistent tmux sessions as tabs, against the fake in `src/ipc/fake-runtime.ts`.
// The fake host holds `build` (two windows of one pane each: control mode),
// `logs` (a split window: tmux's own client) and `ops` (six windows: a window
// bar), and answers an attach only for the key and witness it holds.

import { type Locator, type Page, expect, test } from "@playwright/test";
import { frame, palette as palettePage } from "./pages/index.ts";

declare global {
  interface Window {
    tauminusFakeRuntime?: { restartAll(): void; commands(): string[] };
  }
}

const tabs = (page: Page) => frame(page).tabs;
const panes = (page: Page) => page.locator("section[data-pane-id]");

/** A saved host with a terminal open on it, which brings its link up and scans it. */
async function connected(page: Page): Promise<void> {
  await frame(page).addHost({ name: "work box", address: "reconnect.test" });
  await frame(page).connectHost("work box");
  await expect(frame(page).focusedScreen).toContainText("Welcome to reconnect.test");
}

/** Attaches a session the scan found, from the palette; waits for the scan to list it. */
async function attach(page: Page, name: string): Promise<void> {
  const search = palettePage(page);
  await expect(async () => {
    await page.keyboard.press("Control+Shift+P");
    await search.input.fill(`Attach tmux session ${name}`);
    await expect(search.options.first()).toContainText(`Attach tmux session ${name}`, {
      timeout: 500,
    });
  }).toPass({ timeout: 10_000 });
  await search.input.press("Enter");
}

/** The active tab's wrapper in the strip, which holds its tab button and actions. */
function activeTabWrap(page: Page): Locator {
  return frame(page).tabList.locator('[data-tab-wrap][data-selected="true"]');
}

/** Clicks the active tab's close button and waits for the close confirmation dialog. */
async function openCloseDialog(page: Page): Promise<Locator> {
  await activeTabWrap(page)
    .getByRole("button", { name: /^Close /u })
    .click();
  const dialog = frame(page).closeTabDialog;
  await expect(dialog).toBeVisible();
  return dialog;
}

/** Moves through an open menu with the keyboard until `name` is focused, then activates it. */
async function chooseMenuItemByKeyboard(page: Page, menu: Locator, name: string): Promise<void> {
  const target = menu.getByRole("menuitem", { name, exact: true });
  const count = await menu.getByRole("menuitem").count();
  const step = async (remaining: number): Promise<void> => {
    if (await target.evaluate((el) => el === document.activeElement)) {
      await page.keyboard.press("Enter");
      return;
    }
    if (remaining <= 1) throw new Error(`menu item ${name} was not reached by keyboard`);
    await page.keyboard.press("ArrowDown");
    await step(remaining - 1);
  };
  await step(count);
}

/** Runs a rescan on `work box` and waits for its summary notice. */
async function rescan(page: Page): Promise<void> {
  const scanning = frame(page).hostTree.getByRole("treeitem", { name: "Scanning sessions" });
  await expect(scanning).toHaveCount(0);
  const notice = frame(page).sidebar.locator("output");
  const dismiss = notice.getByRole("button", { name: "Dismiss", exact: true });
  if (await dismiss.isVisible()) await dismiss.click();
  await expect(notice).toHaveCount(0);
  await frame(page).hostAction("work box", "Rescan sessions");
  await expect(notice).toContainText("work box:");
  await expect(scanning).toHaveCount(0);
}

test.beforeEach(async ({ page }) => {
  await page.goto("/");
  await expect(frame(page).focusedScreen).toContainText("$");
  await connected(page);
});

test("a session of two windows is one tab with a pane for each window", async ({ page }) => {
  const before = await tabs(page).count();
  await attach(page, "build");
  await expect(tabs(page)).toHaveCount(before + 1);
  await expect(panes(page)).toHaveCount(2);
  await expect(page.getByText("window 0: editor")).toBeVisible();
  await expect(page.getByText("window 1: shell")).toBeVisible();
  // The tab carries the runtime mark, and no window bar shows for so few windows.
  await expect(page.getByRole("img", { name: "tmux session on work box" })).toBeVisible();
  await expect(page.getByTestId("window-bar")).toHaveCount(0);
});

test("a session of six windows shows the window bar, and switching keeps each window's output", async ({
  page,
}) => {
  await attach(page, "ops");
  await expect(panes(page)).toHaveCount(1);
  const bar = page.getByRole("tablist", { name: "tmux windows in work box" });
  await expect(bar).toBeVisible();
  await expect(bar).toContainText("6 windows");
  await expect(bar.getByRole("tab", { selected: true })).toContainText("editor");
  await expect(page.getByText("window 0: editor")).toBeVisible();
  await frame(page).terminalInput.focus();
  await page.keyboard.type("echo kept-in-editor\r");
  await expect(frame(page).focusedScreen).toContainText("kept-in-editor");
  await bar.getByRole("tab", { name: /3 build/u }).click();
  await expect(bar.getByRole("tab", { selected: true })).toContainText("build");
  await expect(page.getByText("window 3: build")).toBeVisible();
  await expect(panes(page)).toHaveCount(1);
  await bar.getByRole("tab", { name: /0 editor/u }).click();
  await expect(frame(page).focusedScreen).toContainText("kept-in-editor");
});

test("a session with a split window uses tmux's own client and shows no window bar", async ({
  page,
}) => {
  await attach(page, "logs");
  await expect(panes(page)).toHaveCount(1);
  await expect(frame(page).focusedScreen).toContainText("[logs]");
  await expect(page.getByTestId("window-bar")).toHaveCount(0);
});

test("attaching a key that is open selects its tab and opens no second client", async ({
  page,
}) => {
  await attach(page, "build");
  await expect(panes(page)).toHaveCount(2);
  const count = await tabs(page).count();
  await tabs(page).first().click();
  await attach(page, "build");
  await expect(tabs(page)).toHaveCount(count);
  await expect(panes(page)).toHaveCount(2);
  const commands = await page.evaluate(() => window.tauminusFakeRuntime?.commands() ?? []);
  expect(commands.filter((c) => c === "attach $0")).toHaveLength(1);
});

test("a server that restarted keeps the tab with the cause and offers a new session", async ({
  page,
}) => {
  await attach(page, "logs");
  await expect(frame(page).focusedScreen).toContainText("[logs]");
  // Close the tab (it detaches), and the server restarts while the app is away.
  await page.keyboard.press("Control+Shift+P");
  await palettePage(page).input.fill("Detach from tmux");
  await palettePage(page).input.press("Enter");
  await page.evaluate(() => window.tauminusFakeRuntime?.restartAll());
  const before = await tabs(page).count();
  await attach(page, "logs");
  await expect(page.getByRole("heading", { name: /This session is gone from/u })).toBeVisible();
  await expect(tabs(page)).toHaveCount(before + 1);
  await page.getByRole("button", { name: "New session" }).click();
  await expect(tabs(page)).toHaveCount(before + 2);
  const commands = await page.evaluate(() => window.tauminusFakeRuntime?.commands() ?? []);
  expect(commands.filter((c) => c.startsWith("create"))).toHaveLength(1);
});

test("a plain terminal shows no runtime mark and records that it ends with its connection", async ({
  page,
}) => {
  const plain = tabs(page).filter({ hasText: "work box" }).first();
  await expect(plain).toHaveAttribute("data-lifecycle", "connection");
  await expect(plain).toHaveAttribute("data-lifecycle-label", "Ends with its connection");
  await expect(page.getByRole("img", { name: /tmux session on/u })).toHaveCount(0);
});

test("detach closes the tab, keeps the session in the next scan, and attaches it again", async ({
  page,
}) => {
  const before = await tabs(page).count();
  await attach(page, "build");
  await expect(tabs(page)).toHaveCount(before + 1);
  await expect(panes(page)).toHaveCount(2);

  const dialog = await openCloseDialog(page);
  await dialog.getByRole("button", { name: "Detach", exact: true }).click();
  await expect(dialog).toHaveCount(0);
  await expect(tabs(page)).toHaveCount(before);

  await rescan(page);
  await attach(page, "build");
  await expect(tabs(page)).toHaveCount(before + 1);
  await expect(panes(page)).toHaveCount(2);
  await expect(page.getByText("window 0: editor")).toBeVisible();
  await expect(page.getByText("window 1: shell")).toBeVisible();
});

test("end process ends the session and the next scan no longer lists it", async ({ page }) => {
  const before = await tabs(page).count();
  await attach(page, "build");
  await expect(tabs(page)).toHaveCount(before + 1);
  await expect(panes(page)).toHaveCount(2);

  const dialog = await openCloseDialog(page);
  await dialog.getByRole("button", { name: "End process", exact: true }).click();
  await expect(dialog).toHaveCount(0);
  await expect(tabs(page)).toHaveCount(before);

  await rescan(page);
  const search = palettePage(page);
  await search.open();
  await search.input.fill("Attach tmux session");
  await expect(search.options.filter({ hasText: "Attach tmux session logs" })).toHaveCount(1);
  await expect(search.options.filter({ hasText: "Attach tmux session build" })).toHaveCount(0);
  await page.keyboard.press("Escape");
});

test("close dialog focuses Detach for a tmux tab and Cancel for a plain local tab", async ({
  page,
}) => {
  await attach(page, "build");
  await expect(panes(page)).toHaveCount(2);

  const tmuxClose = await openCloseDialog(page);
  const tmuxFooter = tmuxClose.locator(".tm-dialog-foot");
  await expect(tmuxFooter.getByRole("button")).toHaveText(["Cancel", "End process", "Detach"]);
  const detach = tmuxFooter.getByRole("button", { name: "Detach", exact: true });
  await expect(detach).toHaveClass(/tm-btn-primary/u);
  await expect(detach).toBeFocused();
  await expect(tmuxFooter.getByRole("button", { name: "End process" })).toHaveClass(
    /tm-btn-secondary/u,
  );
  await expect(
    tmuxClose.getByText(
      "Detach keeps the tmux session running on work box; you can reattach later. End stops the process.",
      { exact: true },
    ),
  ).toBeVisible();
  await tmuxClose.getByRole("button", { name: "Cancel", exact: true }).click();
  await expect(tmuxClose).toHaveCount(0);

  await frame(page).project("Home").click();
  await expect(tabs(page)).toHaveCount(1);
  const localClose = await openCloseDialog(page);
  await expect(localClose.locator(".tm-dialog-foot").getByRole("button")).toHaveText([
    "Cancel",
    "End process",
  ]);
  await expect(localClose.getByRole("button", { name: "Cancel", exact: true })).toBeFocused();
  await expect(localClose.getByRole("button", { name: "End process" })).toHaveClass(
    /tm-btn-danger/u,
  );
  await expect(
    localClose.getByText("This is a local shell. Closing the tab ends its process.", {
      exact: true,
    }),
  ).toBeVisible();
  await localClose.getByRole("button", { name: "Cancel", exact: true }).click();
  await expect(localClose).toHaveCount(0);
});

test("session info from the tab menu shows tmux survival rows and local process lifecycle", async ({
  page,
}) => {
  await attach(page, "build");
  await expect(panes(page)).toHaveCount(2);

  const tabButton = activeTabWrap(page).getByRole("tab");
  await tabButton.focus();
  await tabButton.press("Shift+F10");
  const menu = page.getByRole("menu", { name: /^Actions for /u });
  await expect(menu).toBeVisible();
  await chooseMenuItemByKeyboard(page, menu, "Session info");

  const info = page.getByRole("dialog", { name: "build", exact: true });
  await expect(info).toBeVisible();
  await expect(info.getByRole("heading", { name: "build", exact: true })).toBeVisible();
  const close = info.locator(".tm-dialog-foot").getByRole("button", { name: "Close", exact: true });
  await expect(close).toHaveClass(/tm-btn-secondary/u);
  await expect(close).toBeFocused();
  await expect(info).toContainText(/tmux/iu);
  await expect(info).toContainText(/keeps running/iu);
  const text = await info.evaluate((root) => {
    const parts: string[] = [];
    const walker = document.createTreeWalker(root, NodeFilter.SHOW_TEXT);
    for (let node = walker.nextNode(); node; node = walker.nextNode()) {
      const chunk = node.textContent?.trim();
      if (chunk) parts.push(chunk);
    }
    return parts.join(" ");
  });
  expect(text).toMatch(/(?:network lost|disconnect)[:\s]+keeps running/iu);
  expect(text).toMatch(/(?:quit(?:\s+the\s+app)?|app\s+quit)[:\s]+keeps running/iu);
  expect(text).toMatch(/(?:runtime|tmux)\s+restart[:\s]+lost\b/iu);
  expect(text).toMatch(/host\s+reboot[:\s]+lost\b/iu);
  await page.keyboard.press("Escape");
  await expect(info).toHaveCount(0);

  await frame(page).project("Home").click();
  await expect(tabs(page)).toHaveCount(1);
  await expect(frame(page).inputOf(frame(page).focusedPane)).toBeFocused();
  await tabButton.focus();
  await tabButton.press("Shift+F10");
  await expect(menu).toBeVisible();
  await chooseMenuItemByKeyboard(page, menu, "Session info");
  const localInfo = page.getByRole("dialog", { name: "Terminal", exact: true });
  await expect(localInfo).toContainText(/ends with its process/iu);
  await page.keyboard.press("Escape");
  await expect(localInfo).toHaveCount(0);
});

test("session info is reachable by keyboard from a tree row and closes on Escape", async ({
  page,
}) => {
  await attach(page, "build");
  await expect(panes(page)).toHaveCount(2);
  const tmuxTabId = await activeTabWrap(page).getAttribute("data-tab-wrap");
  expect(tmuxTabId).toBeTruthy();

  await frame(page).project("Home").getByRole("button", { name: "Show tabs in Home" }).click();
  const tree = frame(page).hostTree;
  const menu = page.getByRole("menu", { name: /^Actions for /u });
  const localInfo = page.getByRole("dialog", { name: "Terminal", exact: true });

  const localRow = tree.getByRole("treeitem", { name: "Terminal", exact: true });
  await localRow.focus();
  await localRow.press("Shift+F10");
  await expect(menu).toBeVisible();
  await chooseMenuItemByKeyboard(page, menu, "Session info");
  await expect(localInfo).toContainText(/This computer/u);
  await page.keyboard.press("Escape");
  await expect(localInfo).toHaveCount(0);
  await expect(frame(page).inputOf(frame(page).focusedPane)).toBeFocused();

  const tmuxRow = tree.getByRole("treeitem").filter({
    has: page.locator(`[data-tab-id="${tmuxTabId}"]`),
  });
  await tmuxRow.focus();
  await tmuxRow.press("ContextMenu");
  await expect(menu).toBeVisible();
  await chooseMenuItemByKeyboard(page, menu, "Session info");
  const info = page.getByRole("dialog", { name: "build", exact: true });
  await expect(info).toContainText(/work box/u);
  await page.keyboard.press("Escape");
  await expect(info).toHaveCount(0);
});
