// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

// Layout across window sizes: the frame modes (wide, medium, narrow), the
// rail with the tree as a sheet in a narrow window, dialogs that fit the window, touch target sizes, and the
// theme switch.

import { type Locator, type Page, expect, test } from "@playwright/test";
import { dialogs, frame, palette as palettePage } from "./pages/index.ts";

const sidebar = (page: Page) => frame(page).sidebar;
const hostsButton = (page: Page) => frame(page).sidebarToggle;
const focusedScreen = (page: Page) => frame(page).focusedScreen;

const PHONE = { width: 390, height: 844 };

async function noSideScroll(page: Page) {
  expect(await frame(page).sideOverflow()).toBeLessThanOrEqual(0);
}

async function importConfig(page: Page) {
  await frame(page).importSshConfig();
  // The toast says so; dismissed, it covers no button at the bottom.
  const toast = page.getByRole("region", { name: "Notifications" }).getByRole("status");
  await expect(toast).toHaveText(/^Imported 3 hosts\. Connect to run preflight\./u);
  await toast.getByRole("button", { name: "Dismiss" }).click();
  await expect(toast).toHaveCount(0);
}

test.describe("on a phone", () => {
  test.use({ viewport: PHONE });

  test.beforeEach(async ({ page }) => {
    await page.goto("/");
    await expect(focusedScreen(page)).toContainText("$");
  });

  test("stacks a host key prompt in a pane at its narrowest", async ({ page }) => {
    await hostsButton(page).click();
    await importConfig(page);
    await frame(page).connectHost("prompt");
    await dialogs(page).trustOnce.click();
    const password = dialogs(page).named("Password for alice@prompt.test");
    await password.getByLabel("Password", { exact: true }).fill("secret");
    await password.getByLabel("Password", { exact: true }).press("Enter");
    await expect(focusedScreen(page)).toContainText("Welcome to prompt.test");
    // A phone has no room for two panes side by side.
    await page.keyboard.press("Control+Shift+D");
    await expect(frame(page).panes).toHaveCount(1);
    // Turned on its side it has, each pane near its 260 px minimum: the
    // window leaves the work area 540 px, whatever the rail and padding take.
    await page.setViewportSize({ width: PHONE.height, height: PHONE.width });
    const area = page.locator("[data-split-root]");
    await expect
      .poll(() => area.evaluate((element) => element.clientWidth))
      .toBeLessThan(PHONE.height);
    const chrome = PHONE.height - (await area.evaluate((element) => element.clientWidth));
    await page.setViewportSize({ width: chrome + 540, height: PHONE.width });
    // The work area is measured once the window settles; a third pane never fits.
    await expect
      .poll(async () => {
        await page.keyboard.press("Control+Shift+D");
        return frame(page).panes.count();
      })
      .toBe(2);
    const fingerprint = dialogs(page).fingerprint;
    await expect(fingerprint).toBeVisible();
    const label = page.getByText("Fingerprint", { exact: true });
    const [code, term] = await Promise.all([fingerprint.boundingBox(), label.boundingBox()]);
    if (!code || !term) throw new Error("no fingerprint on screen");
    // Label above value, so the 50-character fingerprint gets the whole width.
    expect(code.y).toBeGreaterThan(term.y + term.height - 1);
    expect(Math.abs(code.x - term.x)).toBeLessThan(1.5);
    const widths = await Promise.all(
      ["Cancel", "Trust once", "Trust and remember"].map(async (name) => {
        const box = await page.getByRole("button", { name, exact: true }).boundingBox();
        return Math.round(box?.width ?? 0);
      }),
    );
    expect(new Set(widths).size).toBe(1);
    await noSideScroll(page);
  });

  test("starts on the terminal and opens the hosts as a drawer", async ({ page }) => {
    await expect(sidebar(page)).toHaveCount(0);
    await expect(hostsButton(page)).toHaveAttribute("aria-pressed", "false");
    await noSideScroll(page);

    await hostsButton(page).click();
    await expect(sidebar(page)).toBeVisible();
    const box = await sidebar(page).boundingBox();
    // The drawer leaves a strip of the terminal to tap away.
    expect(box?.width).toBeLessThanOrEqual(PHONE.width - 48);
    await noSideScroll(page);

    await frame(page).closeSheet(frame(page).sidebarSheet).click();
    await expect(sidebar(page)).toHaveCount(0);
  });

  test("keeps keys out of the terminal the drawer covers", async ({ page }) => {
    await hostsButton(page).click();
    const search = sidebar(page).getByRole("searchbox", { name: "Search hosts" });
    await expect(search).toBeFocused();
    await page.keyboard.type("zz");
    await expect(search).toHaveValue("zz");
    await expect(focusedScreen(page)).not.toContainText("zz");

    await page.keyboard.press("Escape");
    // The first Escape only clears the query; the drawer stays.
    await expect(search).toHaveValue("");
    await expect(sidebar(page)).toBeVisible();
    await page.keyboard.press("Escape");
    await expect(sidebar(page)).toHaveCount(0);
    // Focus returns to the terminal a frame after the drawer goes.
    await expect(frame(page).terminalInput).toBeFocused();
    await page.keyboard.type("echo back");
    await expect(focusedScreen(page)).toContainText("echo back");
  });

  test("closes the drawer on connect, and Escape in its dialogs leaves it open", async ({
    page,
  }) => {
    await hostsButton(page).click();
    await importConfig(page);

    await sidebar(page).getByRole("button", { name: "Add host", exact: true }).click();
    const editor = frame(page).addHostDialog;
    await expect(editor).toBeVisible();
    await page.keyboard.press("Escape");
    await expect(editor).toHaveCount(0);
    await expect(sidebar(page)).toBeVisible();

    // Focus returns to the button that opened the editor, and a focused
    // button shows its tooltip at once. The first Escape hides the tooltip
    // and goes no further (docs/design.md), so the drawer needs a second.
    await page.keyboard.press("Escape");
    await expect(page.getByRole("tooltip")).toHaveCount(0);
    await page.keyboard.press("Escape");
    await expect(sidebar(page)).toHaveCount(0);

    await hostsButton(page).click();
    await frame(page).connectHost("prompt");
    await expect(sidebar(page)).toHaveCount(0);
    await expect(dialogs(page).trustOnce).toBeVisible();
  });

  test("shows dialogs as sheets along the bottom edge", async ({ page }) => {
    await hostsButton(page).click();
    await importConfig(page);
    const editor = await frame(page).editHost("prompt");
    // Measure the resting sheet, not its opening animation.
    await page.waitForFunction(() => document.getAnimations().length === 0);
    const box = await editor.boundingBox();
    expect(box?.width).toBe(PHONE.width);
    expect(Math.round((box?.y ?? 0) + (box?.height ?? 0))).toBe(PHONE.height);
    await expect(editor.getByRole("button", { name: "Save" })).toBeInViewport();
  });
});

test("docks the rail in place of the tree in a narrow window and brings the tree back", async ({
  page,
}) => {
  await page.goto("/");
  await expect(sidebar(page)).toBeVisible();
  await expect(frame(page).rail).toHaveCount(0);
  await page.setViewportSize(PHONE);
  await expect(sidebar(page)).toHaveCount(0);
  await expect(frame(page).rail).toBeVisible();
  await page.setViewportSize({ width: 1200, height: 760 });
  await expect(sidebar(page)).toBeVisible();
  await expect(frame(page).rail).toHaveCount(0);
});

test("keeps the saved host-list choice through a narrow window", async ({ page }) => {
  await page.goto("/");
  await expect(sidebar(page)).toBeVisible();
  await page.setViewportSize(PHONE);
  await expect(sidebar(page)).toHaveCount(0);
  await hostsButton(page).click();
  await importConfig(page);
  await frame(page).connectHost("prompt");
  await expect(sidebar(page)).toHaveCount(0);
  // Quit while narrow, start again wide: the list is open, as last chosen there.
  await page.reload();
  await page.setViewportSize({ width: 1200, height: 760 });
  await expect(sidebar(page)).toBeVisible();
});

test("keeps the sidebar's width through a restart, and Reset layout puts it back and keeps the tabs", async ({
  page,
}) => {
  await page.goto("/");
  await expect(focusedScreen(page)).toContainText("$");
  const edge = frame(page).sidebarEdge;
  await expect(edge).toHaveAttribute("aria-valuenow", "232");
  await edge.focus();
  await edge.press("ArrowRight");
  await edge.press("ArrowRight");
  await expect(edge).toHaveAttribute("aria-valuetext", "264 px");
  // A restart finds the sidebar as it was left on this device.
  await page.reload();
  await expect(focusedScreen(page)).toContainText("$");
  await expect(frame(page).sidebarEdge).toHaveAttribute("aria-valuenow", "264");
  const tabs = await frame(page).tabs.count();
  await sidebar(page).getByRole("button", { name: "More sidebar actions" }).click();
  await page.getByRole("menuitem", { name: "Reset layout" }).click();
  await expect(page.getByRole("status").filter({ hasText: "Layout reset" })).toBeVisible();
  await expect(frame(page).sidebarEdge).toHaveAttribute("aria-valuenow", "232");
  await expect(frame(page).tabs).toHaveCount(tabs);
  await page.reload();
  await expect(frame(page).sidebarEdge).toHaveAttribute("aria-valuenow", "232");
});

test("keeps the sidebar's footer inside it, and shows the Settings shortcut when it fits", async ({
  page,
}) => {
  await page.goto("/");
  await expect(focusedScreen(page)).toContainText("$");
  const side = (await sidebar(page).boundingBox())!;
  const settings = sidebar(page).getByRole("button", { name: "Settings" });
  const names = ["Host tools", "Settings", "Add host", "More sidebar actions"];
  const controls = names.map((name) => sidebar(page).getByRole("button", { name, exact: true }));
  for (const box of await Promise.all(controls.map((control) => control.boundingBox()))) {
    expect(box!.x).toBeGreaterThanOrEqual(side.x);
    expect(box!.x + box!.width).toBeLessThanOrEqual(side.x + side.width);
  }
  // Nothing lies over them: a click lands on each control itself.
  await Promise.all(controls.map((control) => control.click({ trial: true })));
  // At the default width the label keeps its room and the shortcut gives way.
  await expect(settings.locator(".tm-btn-text")).toHaveText("Settings");
  expect(
    await settings.locator(".tm-btn-text").evaluate((text) => text.scrollWidth <= text.clientWidth),
  ).toBe(true);
  await expect(settings.locator("kbd")).toBeHidden();
  const edge = frame(page).sidebarEdge;
  await edge.focus();
  await edge.press("ArrowRight");
  await edge.press("ArrowRight");
  await expect(edge).toHaveAttribute("aria-valuetext", "264 px");
  await expect(settings.locator("kbd")).toBeVisible();
});

test("names hosts as written, whatever their typeface", async ({ page }) => {
  await page.goto("/");
  await importConfig(page);
  // The engine's own accessibility tree, which applies text-transform; the
  // role queries in other tests read the DOM and would not notice.
  const cdp = await page.context().newCDPSession(page);
  const { nodes } = (await cdp.send("Accessibility.getFullAXTree")) as {
    nodes: { role?: { value?: string }; name?: { value?: string } }[];
  };
  const rows = nodes.filter((node) => node.role?.value === "treeitem");
  const names = rows.map((node) => node.name?.value);
  expect(names).toEqual(expect.arrayContaining(["This computer", "prompt", "kbd", "changed"]));
  expect(names).not.toContain("THIS COMPUTER");
});

/** A pane's frame and how far its terminal is dimmed. */
const look = (pane: Locator) =>
  pane.evaluate((element) => ({
    ring: getComputedStyle(element).boxShadow,
    opacity: getComputedStyle(element.querySelector(".terminal-host")!).opacity,
  }));

test("dims the panes without focus once a tab is split, and frames none", async ({ page }) => {
  await page.goto("/");
  await expect(focusedScreen(page)).toContainText("$");
  expect(await look(frame(page).focusedPane)).toEqual({ ring: "none", opacity: "1" });
  await page.locator("body").press("Control+Shift+D");
  await expect(frame(page).panes).toHaveCount(2);
  const other = frame(page).panes.and(page.locator('[data-focused="false"]'));
  await expect.poll(() => look(other)).toEqual({ ring: "none", opacity: "0.62" });
  expect(await look(frame(page).focusedPane)).toEqual({ ring: "none", opacity: "1" });
});

test("dims without a fade when motion is reduced", async ({ page }) => {
  await page.emulateMedia({ reducedMotion: "reduce" });
  await page.goto("/");
  await expect(focusedScreen(page)).toContainText("$");
  await page.locator("body").press("Control+Shift+D");
  await expect(frame(page).panes).toHaveCount(2);
  const fade = await frame(page)
    .focusedPane.locator(".terminal-host")
    .evaluate((element) => getComputedStyle(element).transitionDuration);
  expect(fade).toBe("0s");
  // The size badge appears and goes without a fade too.
  const badge = await frame(page)
    .focusedPane.locator(".pane-size")
    .evaluate((element) => getComputedStyle(element).transitionDuration);
  expect(badge).toBe("0s");
});

test.describe("on a touch screen", () => {
  test.use({ viewport: { width: 820, height: 1180 }, hasTouch: true, isMobile: true });

  test("gives buttons and fields 40 px targets", async ({ page }) => {
    await page.goto("/");
    await expect(focusedScreen(page)).toContainText("$");
    await importConfig(page);
    // An import from the palette leaves its report in the sidebar, with Dismiss.
    await page.keyboard.press("Control+Shift+P");
    await palettePage(page).input.fill("Import hosts from MobaXterm");
    await palettePage(page).input.press("Enter");
    await expect(sidebar(page).getByRole("status")).toHaveText(/^Imported 1 host from MobaXterm/u);
    const names = [
      "Collapse sidebar",
      "New tab",
      "Search commands",
      "Collapse all hosts and projects",
      "More host actions",
      "Show tabs in Home",
      "Add project on prompt",
      "More actions for prompt",
      "Add host",
      "More sidebar actions",
      "Dismiss",
    ];
    const boxes = await Promise.all(
      names.map((name) => page.getByRole("button", { name, exact: true }).boundingBox()),
    );
    for (const [index, box] of boxes.entries()) {
      expect(box?.height, names[index]).toBeGreaterThanOrEqual(40);
      expect(box?.width, names[index]).toBeGreaterThanOrEqual(40);
    }
  });
});

test("switches the theme in Settings, terminal included", async ({ page }) => {
  await page.addInitScript(() => localStorage.setItem("tauminus.theme", "system"));
  await page.emulateMedia({ colorScheme: "dark" });
  await page.goto("/");
  await expect(focusedScreen(page)).toContainText("$");
  const terminalBackground = () =>
    page.evaluate(() => {
      // xterm.js 6 paints its theme background here.
      const viewport = document.querySelector(
        'section[data-focused="true"] .xterm-scrollable-element',
      );
      return viewport ? getComputedStyle(viewport).backgroundColor : "";
    });
  await expect.poll(terminalBackground).toBe("rgb(14, 15, 19)");

  const choose = async (theme: "Light" | "Dark") => {
    await page.keyboard.press("Control+,");
    await page.getByRole("button", { name: "Theme" }).click();
    await page.getByRole("option", { name: theme }).click();
    await page.keyboard.press("Escape");
    await expect(dialogs(page).named()).toHaveCount(0);
  };
  await choose("Light");
  await expect(page.locator("html")).toHaveClass(/\blight\b/u);
  await expect.poll(terminalBackground).toBe("rgb(255, 255, 255)");

  await choose("Dark");
  await expect(page.locator("html")).toHaveClass(/\bdark\b/u);
  await expect.poll(terminalBackground).toBe("rgb(14, 15, 19)");
});

test("shows code as typed, without ligatures", async ({ page }) => {
  await page.goto("/");
  await frame(page).importSshConfig();
  await frame(page).connectHost("prompt");
  const fingerprint = dialogs(page).fingerprint;
  await expect(fingerprint).toBeVisible();
  const ligatures = (locator: typeof fingerprint) =>
    locator.evaluate((element) => getComputedStyle(element).fontVariantLigatures);
  expect(await ligatures(fingerprint)).toBe("none");
  expect(await ligatures(frame(page).xterm.first())).toBe("none");
});

test("follows the system theme when the OS switches", async ({ page }) => {
  await page.addInitScript(() => localStorage.setItem("tauminus.theme", "system"));
  await page.emulateMedia({ colorScheme: "dark" });
  await page.goto("/");
  await expect(focusedScreen(page)).toContainText("$");
  const terminalBackground = () =>
    page.evaluate(() => {
      const viewport = document.querySelector(
        'section[data-focused="true"] .xterm-scrollable-element',
      );
      return viewport ? getComputedStyle(viewport).backgroundColor : "";
    });
  await expect.poll(terminalBackground).toBe("rgb(14, 15, 19)");
  await page.emulateMedia({ colorScheme: "light" });
  await expect.poll(terminalBackground).toBe("rgb(255, 255, 255)");
});

for (const [command, name] of [
  ["Snippets", "Snippets"],
  ["Highlight sets and triggers", "Highlight sets"],
] as const) {
  test(`a dialog opened from the palette keeps focus: ${name}`, async ({ page }) => {
    await page.goto("/");
    await expect(frame(page).terminalInput).toBeFocused();
    await page.keyboard.press("Control+Shift+P");
    await palettePage(page).input.fill(command);
    await page.keyboard.press("Enter");
    const dialog = dialogs(page).named(name);
    await expect(dialog).toBeVisible();
    // The palette hands focus back to the terminal as it closes; the dialog must win.
    await page.waitForTimeout(100);
    expect(await dialog.evaluate((el) => el.contains(document.activeElement))).toBe(true);
    await page.keyboard.press("Escape");
    await expect(dialog).toHaveCount(0);
  });
}

// The frame's breakpoints (app/frame.ts): wide from sidebar + Inspector + 520
// = 1000 px, medium from sidebar + 520 = 752 px, narrow below.
const MODES = [
  { width: 1440, mode: "wide" },
  { width: 1000, mode: "wide" },
  { width: 999, mode: "medium" },
  { width: 752, mode: "medium" },
  { width: 751, mode: "narrow" },
  { width: 390, mode: "narrow" },
] as const;

test("a mounted split follows desktop and phone ratios without replacing terminal panes", async ({
  page,
}) => {
  await page.setViewportSize({ width: 1440, height: 900 });
  await page.goto("/");
  await expect(focusedScreen(page)).toContainText("$");
  await palettePage(page).run("Split pane down");
  const edge = page.getByRole("separator", { name: "Resize panes top and bottom" });
  await expect(edge).toHaveAttribute("aria-valuenow", "50");
  const terminals = await page
    .locator("section[data-pane-id]")
    .evaluateAll((nodes) => nodes.map((n) => n.getAttribute("data-pane-id")));
  await edge.focus();
  await page.keyboard.press("ArrowUp");
  await page.keyboard.press("ArrowUp");
  await expect(edge).toHaveAttribute("aria-valuenow", "40");
  await page.setViewportSize({ width: 700, height: 900 });
  await expect(edge).toHaveAttribute("aria-valuenow", "50");
  await edge.focus();
  await page.keyboard.press("ArrowDown");
  await expect(edge).toHaveAttribute("aria-valuenow", "55");
  await page.setViewportSize({ width: 1440, height: 900 });
  await expect(edge).toHaveAttribute("aria-valuenow", "40");
  expect(
    await page
      .locator("section[data-pane-id]")
      .evaluateAll((nodes) => nodes.map((n) => n.getAttribute("data-pane-id"))),
  ).toEqual(terminals);
  await expect(edge).toBeFocused();
});

test.describe("frame modes", () => {
  for (const { width, mode } of MODES) {
    test(`is ${mode} at ${width} px`, async ({ page }) => {
      await page.setViewportSize({ width, height: 760 });
      await page.goto("/");
      await frame(page).ready();
      await expect(frame(page).root).toHaveAttribute("data-frame-mode", mode);
      // Wide and medium dock the tree; narrow docks the rail.
      if (mode === "narrow") {
        await expect(sidebar(page)).toHaveCount(0);
        await expect(frame(page).rail).toBeVisible();
      } else {
        await expect(sidebar(page)).toBeVisible();
        await expect(frame(page).rail).toHaveCount(0);
      }
      await expect(frame(page).sidebarSheet).toHaveCount(0);
      await expect(frame(page).statusBar).toContainText("Local shell");
      await noSideScroll(page);
    });
  }

  test("opens the Inspector dock or sheet in every window mode", async ({ page }) => {
    await page.goto("/");
    await frame(page).ready();
    for (const { width, mode } of [MODES[0], MODES[2], MODES[4]]) {
      // oxlint-disable-next-line no-await-in-loop -- each viewport owns its dock/sheet
      await page.setViewportSize({ width, height: 760 });
      // oxlint-disable-next-line no-await-in-loop -- wait for this viewport's real frame
      await expect(frame(page).root).toHaveAttribute("data-frame-mode", mode);
      // oxlint-disable-next-line no-await-in-loop -- controls remain available in every mode
      await expect(frame(page).inspectorToggle).toBeEnabled();
      if (mode === "wide") {
        // oxlint-disable-next-line no-await-in-loop -- close the default dock then reopen it
        await frame(page).inspectorToggle.click();
        // oxlint-disable-next-line no-await-in-loop -- verify actual dock content is hidden
        await expect(page.getByRole("region", { name: "Project Inspector" })).not.toBeVisible();
        // oxlint-disable-next-line no-await-in-loop -- reopen the wide dock
        await frame(page).inspectorToggle.click();
      } else {
        // oxlint-disable-next-line no-await-in-loop -- sheets open explicitly after each size change
        await frame(page).inspectorToggle.click();
        // oxlint-disable-next-line no-await-in-loop -- verify actual sheet
        await expect(frame(page).inspectorSheet).toBeVisible();
      }
      // oxlint-disable-next-line no-await-in-loop -- both slot types contain the real Inspector
      await expect(page.getByRole("region", { name: "Project Inspector" })).toBeVisible();
      if (mode !== "wide") {
        // oxlint-disable-next-line no-await-in-loop -- Escape closes only this sheet
        await page.keyboard.press("Escape");
        // oxlint-disable-next-line no-await-in-loop -- no carried modal between viewport cases
        await expect(frame(page).inspectorSheet).toHaveCount(0);
      }
    }
  });

  test("switches the docked sidebar between the tree and the rail in a medium window", async ({
    page,
  }) => {
    await page.setViewportSize({ width: 900, height: 760 });
    await page.goto("/");
    await frame(page).ready();
    await expect(sidebar(page)).toBeVisible();
    await hostsButton(page).click();
    await expect(sidebar(page)).toHaveCount(0);
    await expect(frame(page).rail).toBeVisible();
    await expect(frame(page).sidebarSheet).toHaveCount(0);
    await hostsButton(page).click();
    await expect(sidebar(page)).toBeVisible();
    await expect(frame(page).sidebarSheet).toHaveCount(0);
  });

  test("shows the sidebar as a sheet in a narrow window and closes it on Escape", async ({
    page,
  }) => {
    await page.setViewportSize({ width: 700, height: 760 });
    await page.goto("/");
    await frame(page).ready();
    await expect(sidebar(page)).toHaveCount(0);
    await hostsButton(page).click();
    await expect(frame(page).sidebarSheet).toBeVisible();
    await expect(sidebar(page)).toBeVisible();
    await page.keyboard.press("Escape");
    await expect(frame(page).sidebarSheet).toHaveCount(0);
    await expect(frame(page).terminalInput).toBeFocused();
  });

  test("keeps a host draft while the window changes mode", async ({ page }) => {
    await page.setViewportSize({ width: 1300, height: 760 });
    await page.goto("/");
    await frame(page).ready();
    await sidebar(page).getByRole("button", { name: "Add host", exact: true }).click();
    const editor = frame(page).addHostDialog;
    const name = editor.getByRole("textbox", { name: "Name", exact: true });
    const address = editor.getByRole("textbox", { name: "Host name or IP", exact: true });
    await name.fill("draft-host");
    await address.fill("draft.test");
    await editor.getByRole("textbox", { name: "User name", exact: true }).fill("me");
    for (const width of [900, 500, 900, 1300]) {
      // oxlint-disable-next-line no-await-in-loop -- one window size at a time
      await page.setViewportSize({ width, height: 760 });
      // oxlint-disable-next-line no-await-in-loop -- one window size at a time
      await expect(editor).toBeVisible();
      // oxlint-disable-next-line no-await-in-loop -- one window size at a time
      await expect(name).toHaveValue("draft-host");
      // oxlint-disable-next-line no-await-in-loop -- one window size at a time
      await expect(address).toHaveValue("draft.test");
    }
    await editor.getByRole("button", { name: "Save host" }).click();
    await expect(editor).toHaveCount(0);
    await expect(frame(page).host("draft-host")).toBeVisible();
  });

  test("keeps the sheet when Escape closes the editor inside it", async ({ page }) => {
    await page.setViewportSize(PHONE);
    await page.goto("/");
    await frame(page).ready();
    await hostsButton(page).click();
    await sidebar(page).getByRole("button", { name: "Add host", exact: true }).click();
    await expect(frame(page).addHostDialog).toBeVisible();
    await page.keyboard.press("Escape");
    await expect(frame(page).addHostDialog).toHaveCount(0);
    // The sheet stays: Escape closed the editor only.
    await expect(frame(page).sidebarSheet).toBeVisible();
  });
});
