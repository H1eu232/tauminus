// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { type Locator, type Page, expect, test } from "@playwright/test";
import { dialogs, frame } from "./pages/index.ts";

const panes = (page: Page) => frame(page).panes;
const focusedPane = (page: Page) => frame(page).focusedPane;
const tabs = (page: Page) => frame(page).tabs;
const screenOf = (pane: Locator) => pane.locator(".xterm-rows");

async function typeIn(page: Page, text: string) {
  await page.keyboard.type(text);
  await page.keyboard.press("Enter");
}

test.beforeEach(async ({ page }) => {
  await page.goto("/");
  await expect(screenOf(focusedPane(page))).toContainText("$");
  await focusedPane(page).click();
});

test("runs commands in the first terminal", async ({ page }) => {
  await typeIn(page, "echo hello from e2e");
  await expect(screenOf(focusedPane(page))).toContainText("hello from e2e");
});

test("opens, cycles and closes tabs with shortcuts, asking before a shell ends", async ({
  page,
}) => {
  await page.keyboard.press("Control+Shift+T");
  await expect(tabs(page)).toHaveCount(2);
  await expect(tabs(page).nth(1)).toHaveAttribute("aria-selected", "true");

  await page.keyboard.press("Control+Tab");
  await expect(tabs(page).nth(0)).toHaveAttribute("aria-selected", "true");

  await page.keyboard.press("Control+Shift+W");
  const ask = frame(page).closeTabDialog;
  await expect(ask).toContainText("This is a local shell. Closing the tab ends its process.");
  await expect(ask.getByRole("button", { name: "Cancel" })).toBeFocused();
  await ask.getByRole("button", { name: "End process" }).click();
  await expect(tabs(page)).toHaveCount(1);
});

test("keeps each tab's screen when switching tabs", async ({ page }) => {
  await typeIn(page, "echo first-tab");
  await page.keyboard.press("Control+Shift+T");
  await expect(screenOf(focusedPane(page))).not.toContainText("first-tab");
  await page.keyboard.press("Control+Shift+Tab");
  await expect(screenOf(focusedPane(page))).toContainText("first-tab");
});

test("splits panes and moves focus between them", async ({ page }) => {
  await page.keyboard.press("Control+Shift+D");
  await expect(panes(page)).toHaveCount(2);
  const right = await frame(page).focusedPaneId();
  await typeIn(page, "echo right-pane");

  await page.keyboard.press("Alt+ArrowLeft");
  await expect(frame(page).focusedPane).not.toHaveAttribute(
    frame(page).paneIdAttribute,
    right ?? "",
  );
  await typeIn(page, "echo left-pane");

  await expect(frame(page).screenOf(frame(page).pane(right))).toContainText("right-pane");
  await expect(frame(page).screenOf(frame(page).pane(right))).not.toContainText("left-pane");

  await page.keyboard.press("Control+Shift+E");
  await expect(panes(page)).toHaveCount(3);
});

test("closes a pane whose shell exits cleanly, and keeps one that fails", async ({ page }) => {
  await page.keyboard.press("Control+Shift+D");
  await expect(panes(page)).toHaveCount(2);
  await typeIn(page, "exit 0");
  await expect(panes(page)).toHaveCount(1);

  await typeIn(page, "exit 3");
  await expect(panes(page)).toHaveCount(1);
  await expect(page.getByRole("status")).toContainText("Process exited with code 3");
});

test("an ended pane stays ended when a neighbour closes", async ({ page }) => {
  await typeIn(page, "exit 3");
  await expect(page.getByRole("status")).toContainText("Process exited with code 3");
  const ended = await frame(page).focusedPaneId();
  await page.keyboard.press("Control+Shift+D");
  await expect(panes(page)).toHaveCount(2);
  // The new pane's shell runs, so closing it asks first.
  await page.keyboard.press("Control+Shift+X");
  const asked = page.getByRole("dialog", { name: /^Close the .+ pane\?$/u });
  await expect(
    asked.getByText("This is a local shell. Closing the pane ends its process."),
  ).toBeVisible();
  await asked.getByRole("button", { name: "End process" }).click();
  await expect(panes(page)).toHaveCount(1);
  // The remount must not start a new shell under the old screen.
  const screen = frame(page).screenOf(frame(page).pane(ended));
  await expect(page.getByRole("status")).toContainText("Process exited with code 3");
  await expect(screen).toHaveText(/^\$ exit 3\s*$/);
});

test("shows the title a program sets", async ({ page }) => {
  await typeIn(page, "title deploy@prod-db-2");
  await expect(tabs(page).first()).toContainText("deploy@prod-db-2");
});

test("runs commands from the palette", async ({ page }) => {
  await page.keyboard.press("Control+Shift+P");
  const palette = dialogs(page).named();
  await expect(palette).toBeVisible();
  await page.keyboard.type("split pane right");
  await page.keyboard.press("Enter");
  await expect(palette).toBeHidden();
  await expect(panes(page)).toHaveCount(2);
});

test("switches theme in Settings and remembers it", async ({ page }) => {
  const html = page.locator("html");
  await page.keyboard.press("Control+,");
  await page.getByRole("button", { name: "Theme" }).click();
  await page.getByRole("option", { name: "Light" }).click();
  await expect(html).toHaveClass(/light/);
  await page.reload();
  await expect(html).toHaveClass(/light/);
});

test("restores the open tabs and their splits after a reload", async ({ page }) => {
  await page.keyboard.press("Control+Shift+P");
  await page.keyboard.type("split pane right");
  await page.keyboard.press("Enter");
  await expect(panes(page)).toHaveCount(2);
  await page.keyboard.press("Control+Shift+T");
  await expect(tabs(page)).toHaveCount(2);
  await tabs(page).nth(0).click();
  await expect(tabs(page).nth(0)).toHaveAttribute("aria-selected", "true");

  await page.reload();
  await expect(tabs(page)).toHaveCount(2);
  await expect(tabs(page).nth(0)).toHaveAttribute("aria-selected", "true");
  await expect(panes(page)).toHaveCount(2);
  await expect(screenOf(focusedPane(page))).toContainText("$");
});

test("numbers tabs of one name and keeps a renamed tab's name after a reload", async ({ page }) => {
  await frame(page).newTab();
  await frame(page).newTab();
  await expect(tabs(page)).toHaveCount(3);
  const [first] = await tabs(page).evaluateAll((all) =>
    all.map((t) => t.getAttribute("aria-label")),
  );
  expect(
    await tabs(page).evaluateAll((all) => all.map((t) => t.getAttribute("aria-label"))),
  ).toEqual([first, `${first} (2)`, `${first} (3)`]);

  await tabs(page).nth(1).dblclick();
  const field = page.getByRole("textbox", { name: "Tab name" });
  await expect(field).toBeFocused();
  await field.fill("build");
  await field.press("Enter");
  await expect(tabs(page).nth(1)).toHaveAccessibleName("build");
  // The third is numbered again once the second has a name of its own.
  await expect(tabs(page).nth(2)).toHaveAccessibleName(`${first} (2)`);

  await page.reload();
  await expect(tabs(page)).toHaveCount(3);
  await expect(tabs(page).nth(1)).toHaveAccessibleName("build");
});

test("reorders tabs by dragging, and keeps the order after a reload", async ({ page }) => {
  await typeIn(page, "title alpha");
  await page.keyboard.press("Control+Shift+T");
  await focusedPane(page).click();
  await typeIn(page, "title beta");
  await expect(tabs(page)).toHaveText([/alpha/, /beta/]);

  await tabs(page).nth(1).dragTo(tabs(page).nth(0));
  await expect(tabs(page)).toHaveText([/beta/, /alpha/]);

  // A title set by a program is not kept; a name the user gave is.
  await tabs(page).nth(0).dblclick();
  await page.getByRole("textbox", { name: "Tab name" }).fill("second");
  await page.keyboard.press("Enter");
  await expect(tabs(page).nth(0)).toHaveAccessibleName("second");
  await page.reload();
  await expect(tabs(page)).toHaveCount(2);
  await expect(tabs(page).nth(0)).toHaveAccessibleName("second");
});

test("opens the launcher under New tab and starts the shell picked there", async ({ page }) => {
  const button = frame(page).newTabButton;
  await button.click();
  const launcher = frame(page).launcher;
  await expect(launcher).toBeVisible();
  await expect(button).toHaveAttribute("aria-expanded", "true");
  const below = await button.boundingBox();
  const box = await launcher.boundingBox();
  expect(box!.y).toBeGreaterThanOrEqual(below!.y + below!.height);
  await expect(launcher.getByRole("group", { name: "Terminal" })).toBeVisible();
  await expect(launcher.getByRole("menuitem", { name: "Coding agent" })).toHaveAttribute(
    "aria-disabled",
    "true",
  );
  await page.keyboard.press("Escape");
  await expect(launcher).toBeHidden();
  await expect(button).toBeFocused();

  const pane = focusedPane(page);
  await button.click();
  await expect(launcher).toBeVisible();
  await pane.locator(".xterm-screen").click();
  await expect(launcher).toBeHidden();
  await expect(pane.locator(".xterm-helper-textarea")).toBeFocused();

  await button.click();
  await launcher.getByRole("menuitem", { name: "zsh", exact: true }).click();
  await expect(tabs(page)).toHaveCount(2);
  await expect(screenOf(focusedPane(page))).toContainText("Started /bin/zsh");
});

test("asks before a middle click closes a tab, and Cancel keeps it", async ({ page }) => {
  await frame(page).newTab();
  await expect(tabs(page)).toHaveCount(2);
  await tabs(page).nth(0).click({ button: "middle" });
  const ask = frame(page).closeTabDialog;
  await expect(ask.getByRole("button", { name: "Cancel" })).toBeFocused();
  await expect(ask.getByRole("button", { name: "End process" })).toHaveClass(/tm-btn-danger/u);
  await ask.getByRole("button", { name: "Cancel" }).click();
  await expect(ask).toBeHidden();
  await expect(tabs(page)).toHaveCount(2);

  // The Close button asks the same question.
  await frame(page)
    .tabList.getByRole("button", { name: /^Close /u })
    .first()
    .click();
  await ask.getByRole("button", { name: "End process" }).click();
  await expect(tabs(page)).toHaveCount(1);
});

test("marks a hidden tab with new output by a named shape, until it is shown", async ({ page }) => {
  const first = tabs(page).first();
  await typeIn(page, "later built");
  await frame(page).newTab();
  await expect(tabs(page)).toHaveCount(2);
  const mark = first.getByRole("img", { name: "New output" });
  await expect(mark).toBeVisible();
  await expect(first).toHaveAccessibleDescription("New output");
  await expect(tabs(page).nth(1).getByRole("img")).toHaveCount(0);

  await first.click();
  await expect(mark).toHaveCount(0);
});

test("marks a tab from a pane split after it opened", async ({ page }) => {
  await page.keyboard.press("Control+Shift+D");
  await expect(panes(page)).toHaveCount(2);
  await expect(screenOf(focusedPane(page))).toContainText("$");
  await typeIn(page, "later done");
  await frame(page).newTab();
  await expect(tabs(page).first().getByRole("img", { name: "New output" })).toBeVisible();
});

test("opens the tab menu from the keyboard, with Share session disabled and why", async ({
  page,
}) => {
  await tabs(page).first().focus();
  await page.keyboard.press("Shift+F10");
  const menu = page.getByRole("menu", { name: /^Actions for /u });
  await expect(menu).toBeVisible();
  await expect(menu.getByRole("menuitem")).toHaveText([
    /Maximise pane/u,
    /Close pane/u,
    /Share session…/u,
    /Session info/u,
    /Rename tab/u,
    /Close tab…/u,
  ]);
  const share = menu.getByRole("menuitem", { name: /Share session/u });
  await expect(share).toHaveAttribute("aria-disabled", "true");
  await expect(share).toHaveAccessibleDescription(
    "Sharing needs a relay, which this build does not have",
  );
  await page.keyboard.press("Escape");
  await expect(menu).toBeHidden();
  await expect(tabs(page).first()).toBeFocused();
});

test("maximises a pane from the tab menu and restores the panes", async ({ page }) => {
  await page.keyboard.press("Control+Shift+D");
  await expect(panes(page)).toHaveCount(2);
  await frame(page)
    .tabList.getByRole("button", { name: /^More actions for /u })
    .click();
  await page.getByRole("menuitem", { name: /Maximise pane/u }).click();
  // The other pane stays mounted, inert, so its session keeps running.
  const shown = panes(page).and(page.locator(":not([inert])"));
  await expect(shown).toHaveCount(1);
  await expect(panes(page)).toHaveCount(2);
  await frame(page)
    .tabList.getByRole("button", { name: /^More actions for /u })
    .click();
  await page.getByRole("menuitem", { name: /Restore panes/u }).click();
  await expect(shown).toHaveCount(2);
});

test("keeps a keyboard resize of the panes across a reload", async ({ page }) => {
  await page.keyboard.press("Control+Shift+D");
  await expect(panes(page)).toHaveCount(2);
  const separator = page.getByRole("separator", { name: "Resize panes side by side" });
  await expect(separator).toHaveAttribute("aria-valuenow", "50");
  await separator.focus();
  await page.keyboard.press("ArrowLeft");
  await page.keyboard.press("ArrowLeft");
  await expect(separator).toHaveAttribute("aria-valuenow", "40");
  await page.reload();
  await expect(panes(page)).toHaveCount(2);
  await expect(separator).toHaveAttribute("aria-valuenow", "40");
});

test("scrolls the strip sideways under a vertical wheel, and never the page", async ({ page }) => {
  await page.setViewportSize({ width: 700, height: 600 });
  for (let i = 0; i < 12; i += 1) {
    // oxlint-disable-next-line no-await-in-loop -- one tab after another
    await frame(page).newTab();
  }
  await expect(tabs(page)).toHaveCount(13);
  // The last tab opened is selected and in view.
  await expect(tabs(page).last()).toBeInViewport();
  await tabs(page).first().click();
  await expect(tabs(page).first()).toBeInViewport();
  const strip = frame(page).tabList;
  const before = await strip.evaluate((el) => el.scrollLeft);
  await strip.hover();
  await page.mouse.wheel(0, 300);
  await expect.poll(() => strip.evaluate((el) => el.scrollLeft)).toBeGreaterThan(before);
  expect(await frame(page).sideOverflow()).toBeLessThanOrEqual(0);
});

test("leaves plain Ctrl+K to the shell", async ({ page }) => {
  await page.keyboard.press("Control+K");
  await expect(dialogs(page).named()).toHaveCount(0);
});

test("opens a link only on Ctrl+click, and only http and https", async ({ page }) => {
  await typeIn(page, "echo docs https://example.com/docs file:///etc/passwd");
  const screen = screenOf(focusedPane(page));
  await expect(screen).toContainText("https://example.com/docs");
  const terminal = focusedPane(page).locator(".xterm");
  const opened = () => page.evaluate(() => window.tauminusOpenedLinks ?? []);
  // A point inside `text` on screen. xterm.js may split a word across spans
  // (a hovered link, a selection), so this walks the spans of the row.
  const pointAt = async (text: string) => {
    const row = screen.locator("> div", { hasText: text }).last();
    const spans = await row.locator("span").evaluateAll((nodes) =>
      nodes.map((node) => {
        const box = node.getBoundingClientRect();
        return {
          text: node.textContent ?? "",
          x: box.x,
          y: box.y,
          width: box.width,
          height: box.height,
        };
      }),
    );
    const line = spans.map((span) => span.text).join("");
    const at = line.indexOf(text);
    if (at < 0) throw new Error(`no ${text} on screen`);
    let start = 0;
    for (const span of spans) {
      if (at < start + span.text.length) {
        const cell = span.width / span.text.length;
        return { x: span.x + (at - start + 1.5) * cell, y: span.y + span.height / 2 };
      }
      start += span.text.length;
    }
    throw new Error(`no ${text} on screen`);
  };
  const { x, y } = await pointAt("example.com");

  // xterm finds links on hover; its title says how to open one.
  await page.mouse.move(x, y + 40);
  await page.mouse.move(x, y);
  await expect(terminal).toHaveAttribute("title", "Ctrl+click to open");

  // A plain click selects; it never opens a page.
  await page.mouse.click(x, y);
  expect(await opened()).toEqual([]);

  await page.mouse.move(x, y + 40);
  await page.mouse.move(x + 2, y);
  await expect(terminal).toHaveAttribute("title", "Ctrl+click to open");
  await page.keyboard.down("Control");
  await page.mouse.click(x + 2, y);
  await page.keyboard.up("Control");
  await expect.poll(opened).toEqual(["https://example.com/docs"]);

  // file: is not a link Tauminus offers to open.
  const passwd = await pointAt("passwd");
  await page.mouse.move(passwd.x, passwd.y);
  await page.keyboard.down("Control");
  await page.mouse.click(passwd.x, passwd.y);
  await page.keyboard.up("Control");
  expect(await opened()).toEqual(["https://example.com/docs"]);
});

test("takes text from an input method, as Telex sends it", async ({ page }) => {
  // An IME such as ibus-unikey composes "tiếng" from "tieesng": the page
  // sees a composition, then the committed text once.
  await page.keyboard.type("echo ");
  const cdp = await page.context().newCDPSession(page);
  for (const step of ["t", "ti", "tie", "tiê", "tiế", "tiến", "tiếng"]) {
    // oxlint-disable-next-line no-await-in-loop -- composition steps arrive in order
    await cdp.send("Input.imeSetComposition", {
      text: step,
      selectionStart: step.length,
      selectionEnd: step.length,
    });
  }
  await cdp.send("Input.insertText", { text: "tiếng" });
  // A person types the next key after the committed word is on screen;
  // xterm.js settles a composition on a timer that must run first.
  const prompt = screenOf(focusedPane(page)).locator("> div").first();
  await expect(prompt).toContainText("echo tiếng");
  await page.keyboard.type(" ");
  for (const step of ["V", "Vi", "Việ", "Việt"]) {
    // oxlint-disable-next-line no-await-in-loop -- composition steps arrive in order
    await cdp.send("Input.imeSetComposition", {
      text: step,
      selectionStart: step.length,
      selectionEnd: step.length,
    });
  }
  await cdp.send("Input.insertText", { text: "Việt" });
  await expect(prompt).toContainText("echo tiếng Việt");
  await page.keyboard.press("Enter");
  const rows = screenOf(focusedPane(page)).locator("> div");
  // The echo prints the text once: nothing doubled, nothing lost.
  await expect(rows.nth(1)).toHaveText(/^tiếng Việt\s*$/);
});

test("takes text from IBus on WebKitGTK, which never starts a composition", async ({ page }) => {
  await page.keyboard.type("echo ");
  // What WebKitGTK sends for ibus-unikey typing "tieesng Vieejt", all
  // inside the keydown: keydown 229, beforeinput and input of type
  // insertFromComposition, compositionend. No compositionstart.
  for (const word of ["tiếng ", "Việt"]) {
    // oxlint-disable-next-line no-await-in-loop -- one commit after the other, as typed
    await page.evaluate((text) => {
      const textarea = document.querySelector<HTMLTextAreaElement>(
        'section[data-focused="true"] textarea',
      );
      if (!textarea) throw new Error("no terminal textarea");
      // Chromium blanks input types it does not implement; WebKit sends this one.
      const composed = (type: string) => {
        const event = new InputEvent(type, { data: text, bubbles: true });
        Object.defineProperty(event, "inputType", { value: "insertFromComposition" });
        return event;
      };
      const keydown = new KeyboardEvent("keydown", { key: "Unidentified", bubbles: true });
      Object.defineProperty(keydown, "keyCode", { value: 229 });
      textarea.dispatchEvent(keydown);
      textarea.dispatchEvent(composed("beforeinput"));
      textarea.value += text;
      textarea.dispatchEvent(composed("input"));
      textarea.dispatchEvent(new CompositionEvent("compositionend", { data: text, bubbles: true }));
    }, word);
  }
  await page.keyboard.press("Enter");
  const rows = screenOf(focusedPane(page)).locator("> div");
  await expect(rows.nth(1)).toHaveText(/^tiếng Việt\s*$/);
});

test("keeps spaces in the input textarea, so WebKit never commits them as U+00A0", async ({
  page,
}) => {
  const whiteSpace = await page
    .locator('section[data-focused="true"] textarea')
    .evaluate((textarea) => getComputedStyle(textarea).whiteSpace);
  expect(whiteSpace).toBe("pre");
});
