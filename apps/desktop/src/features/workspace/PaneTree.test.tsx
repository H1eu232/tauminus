// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import "@/app/styles.css";

import { afterEach, describe, expect, it, vi } from "vitest";
import { type Locator, page, userEvent } from "vitest/browser";
import { render } from "vitest-browser-react";

import { Root } from "@/app/Root.tsx";
import { AppShell } from "@/app/shell.ts";
import { fakeSessionsOver } from "@/ipc/fake.ts";
import { fakeHosts } from "@/ipc/fake-hosts.ts";
import { fakeProjects } from "@/ipc/fake-projects.ts";
import { fakeVault, sharedFakeVault } from "@/ipc/fake-vault.ts";
import { fakeWorkspace } from "@/ipc/fake-workspace.ts";
import type { GridSize, SessionClient } from "@/ipc/index.ts";

import { type LayoutNode, MIN_PANE_HEIGHT, MIN_PANE_WIDTH, paneIds } from "./layout.ts";
import { PaneTree, SEPARATOR_LABEL, fallbackMinimum, hiddenLabel } from "./PaneTree.tsx";

/** Where the fake workspace keeps its copy in storage. */
const KEPT = "tauminus.e2e.workspace";

const shells: AppShell[] = [];
afterEach(() => {
  for (const made of shells.splice(0)) made.dispose();
  localStorage.removeItem(KEPT);
});

/** Sessions that record the sizes they were given and what was written to them, by session id. */
function recording(base: SessionClient) {
  const sizes = new Map<number, GridSize[]>();
  const writes = new Map<number, string[]>();
  const client: SessionClient = {
    async open(spec, size, events) {
      const session = await base.open(spec, size, events);
      sizes.set(session.id, [size]);
      writes.set(session.id, []);
      const resize = session.resize.bind(session);
      const write = session.write.bind(session);
      Object.assign(session, {
        resize: (next: GridSize) => {
          sizes.get(session.id)?.push(next);
          return resize(next);
        },
        write: (data: string) => {
          writes.get(session.id)?.push(data);
          return write(data);
        },
      });
      return session;
    },
  };
  return { client, sizes, writes };
}

function setup(hosts = fakeHosts(), folders: string[] = []) {
  const projects = fakeProjects({
    home: "/home/me",
    folders: [{ host: null, path: "/home/me" }, ...folders.map((path) => ({ host: null, path }))],
  });
  const sessions = recording(fakeSessionsOver(projects));
  const app = new AppShell({
    sessions: sessions.client,
    projects,
    hosts,
    vault: fakeVault(),
    userAgent: "test",
    storage: localStorage,
    root: document.documentElement,
    clipboard: undefined,
  });
  shells.push(app);
  return { app, projects, sessions };
}

/** The app with one terminal tab in Home, shown in a 1400 by 700 px window. */
async function opened() {
  const made = setup();
  await made.app.projects.load();
  const home = made.app.projects.getSnapshot().projects.find((p) => p.id === "home");
  if (!home) throw new Error("no Home");
  expect(made.app.newTerminalIn(home).ok).toBe(true);
  const view = await render(
    <div data-window style={{ width: 1400, height: 700 }}>
      <Root shell={made.app} />
    </div>,
  );
  await running(made.app);
  return { ...made, view };
}

const tab = (app: AppShell) => {
  const active = app.workspace.activeTab;
  if (!active) throw new Error("no tab");
  return active;
};
const section = (id: string) =>
  document.querySelector<HTMLElement>(`section[data-pane-id="${id}"]`)!;
const container = () => document.querySelector<HTMLElement>("[data-split-root]")!;
const sizesOf = (root: LayoutNode) => (root.kind === "split" ? root.sizes : []);

/** Every pane of the active tab has its session running. */
const running = (app: AppShell) =>
  vi.waitFor(() => {
    for (const id of paneIds(tab(app).root)) {
      expect(app.workspace.terminal(id)?.getStatus().kind).toBe("running");
    }
  });

/** The size the session of `paneId` was last given. */
function sessionSize(app: AppShell, sizes: Map<number, GridSize[]>, paneId: string) {
  const id = app.workspace.terminal(paneId)?.sessionId;
  return id === undefined ? undefined : sizes.get(id)?.at(-1);
}

/** The grid the terminal of `paneId` shows. */
function gridOf(app: AppShell, paneId: string) {
  const { cols, rows } = app.workspace.terminal(paneId)!.terminal;
  return { cols, rows };
}

/** Every line the terminal of `paneId` holds. */
function screenOf(app: AppShell, paneId: string) {
  const buffer = app.workspace.terminal(paneId)!.terminal.buffer.active;
  const lines: string[] = [];
  for (let y = 0; y < buffer.length; y += 1)
    lines.push(buffer.getLine(y)?.translateToString(true) ?? "");
  return lines.join("\n");
}

/** The app-wide toast that says `text`, announced politely. */
const toast = (text: string) => page.getByRole("status").filter({ hasText: text });

/** The first separator of the tab. */
const firstSeparator = () => document.querySelector<HTMLElement>('[role="separator"]')!;

/** Moves focus to what `locator` finds, as Tab would. */
function focusOn(locator: Locator) {
  const element = locator.element();
  if (!(element instanceof HTMLElement)) throw new Error("not an HTML element");
  element.focus();
}

async function split(app: AppShell, direction: "row" | "column") {
  expect(app.splitPane(direction).ok).toBe(true);
  await running(app);
}

/**
 * A tab on the production host "live", split with a local shell that has
 * focus: the guarded pane is the one that would be hidden.
 */
async function guardedSplit() {
  // The fake signs in to vault.test with the shared vault.
  const vault = sharedFakeVault();
  if (!vault.unlocked()) await vault.create("correct horse");
  const hosts = fakeHosts();
  await hosts.saveHost({ label: "live", address: "vault.test", tags: ["prod"] });
  const made = setup(hosts);
  await made.app.hosts.load();
  await made.app.projects.load();
  const host = made.app.hosts.getSnapshot().view.hosts.find((h) => h.label === "live")!;
  made.app.connectHost(host);
  await render(
    <div style={{ width: 1400, height: 700 }}>
      <Root shell={made.app} />
    </div>,
  );
  await running(made.app);
  const [live] = paneIds(tab(made.app).root);
  made.app.workspace.split("row", { kind: "local", project: "home" });
  await running(made.app);
  return { ...made, live: live! };
}

const prodLine = () => document.querySelector<HTMLElement>('[data-testid="prod-line"]');

describe("the look of a split", () => {
  it("draws no line and dims nothing while the tab holds one pane", async () => {
    const { app } = await opened();
    const [only] = paneIds(tab(app).root);
    expect(section(only!).classList.contains("pane-dim")).toBe(false);
    expect(getComputedStyle(container()).borderTopColor).toBe("rgba(0, 0, 0, 0)");
    expect(document.querySelector('[role="separator"]')).toBeNull();
  });

  it("dims the panes without focus to 62% and frames none, the focused one included", async () => {
    const { app } = await opened();
    await split(app, "row");
    const [left, right] = paneIds(tab(app).root);
    expect(tab(app).focused).toBe(right);
    await expect.poll(() => section(left!).classList.contains("pane-dim")).toBe(true);
    expect(section(right!).classList.contains("pane-dim")).toBe(false);
    await expect
      .poll(() => getComputedStyle(section(left!).querySelector(".terminal-host")!).opacity)
      .toBe("0.62");
    expect(getComputedStyle(section(right!).querySelector(".terminal-host")!).opacity).toBe("1");
    for (const id of [left!, right!]) {
      const style = getComputedStyle(section(id));
      expect(style.boxShadow).toBe("none");
      expect(style.borderTopWidth).toBe("0px");
      expect(style.outlineStyle).toBe("none");
    }
    // One rounded container with a 1 px line round it, square panes inside.
    const outer = getComputedStyle(container());
    expect(outer.borderTopWidth).toBe("1px");
    expect(outer.borderTopLeftRadius).toBe("6px");
    expect(outer.overflow).toBe("hidden");
    expect(getComputedStyle(section(left!)).borderTopLeftRadius).toBe("0px");

    // Focus moves the dim.
    app.workspace.focusPane(left!);
    await expect.poll(() => section(right!).classList.contains("pane-dim")).toBe(true);
    expect(section(left!).classList.contains("pane-dim")).toBe(false);
  });

  it("puts no frame and no bar on a guarded pane", async () => {
    const { app, live } = await guardedSplit();
    await expect.poll(() => section(live).dataset["guarded"]).toBe("true");
    expect(section(live).className).not.toMatch(/ring|border|outline/u);
    expect(getComputedStyle(section(live)).boxShadow).toBe("none");
    // Nothing is drawn into the terminal area (7.1-R6): the work area's line says it.
    expect(section(live).querySelector('[data-testid="prod-status"]')).toBeNull();
    expect(section(live).textContent).not.toContain("PROD");
    expect(tab(app).focused).not.toBe(live);
  });

  it("draws the 2 px production line over the work area while a prod pane has focus", async () => {
    const { app, live } = await guardedSplit();
    // The new local pane has focus: no line.
    expect(prodLine()).toBeNull();
    app.workspace.focusPane(live);
    await expect.poll(prodLine).not.toBeNull();
    const drawn = prodLine()!.getBoundingClientRect();
    const area = prodLine()!.parentElement!.getBoundingClientRect();
    expect(drawn.height).toBe(2);
    expect(drawn.top).toBe(area.top);
    expect(drawn.width).toBe(area.width);
    // The prod colour, as the theme resolves it.
    const probe = document.createElement("div");
    probe.className = "bg-prod";
    document.body.append(probe);
    const prod = getComputedStyle(probe).backgroundColor;
    probe.remove();
    expect(prod).not.toBe("rgba(0, 0, 0, 0)");
    expect(getComputedStyle(prodLine()!).backgroundColor).toBe(prod);
    // No pane carries a frame, the prod one included.
    for (const id of paneIds(tab(app).root)) {
      expect(getComputedStyle(section(id)).boxShadow).toBe("none");
    }
    app.workspace.focusPane(paneIds(tab(app).root).find((id) => id !== live)!);
    await expect.poll(prodLine).toBeNull();
  });
});

describe("separators", () => {
  it("are separators with a name and a value that arrow keys move", async () => {
    const { app } = await opened();
    await split(app, "row");
    const separator = page.getByRole("separator", { name: SEPARATOR_LABEL.row });
    await expect.element(separator).toHaveAttribute("aria-valuenow", "50");
    await expect.element(separator).toHaveAttribute("aria-orientation", "vertical");
    focusOn(separator);
    await userEvent.keyboard("{ArrowRight}");
    await expect.element(separator).toHaveAttribute("aria-valuenow", "55");
    expect(sizesOf(tab(app).root)).toEqual([55, 45]);
    await userEvent.keyboard("{ArrowLeft}{ArrowLeft}");
    await expect.element(separator).toHaveAttribute("aria-valuenow", "45");
    expect(sizesOf(tab(app).root)).toEqual([45, 55]);
  });

  it("report their limits in percent from the pixel minimums when the panes fit", async () => {
    const { app } = await opened();
    await split(app, "row");
    const separator = page.getByRole("separator", { name: SEPARATOR_LABEL.row });
    await expect.element(separator).toHaveAttribute("aria-valuenow", "50");
    const element = separator.element();
    const min = Number(element.getAttribute("aria-valuemin"));
    const max = Number(element.getAttribute("aria-valuemax"));
    // 260 px of the 1381 px the two panes share.
    const width = container().clientWidth - 1;
    expect(min).toBeCloseTo((MIN_PANE_WIDTH / width) * 100, 0);
    expect(max).toBeCloseTo(100 - min, 3);
  });

  it("move up and down between stacked panes", async () => {
    const { app } = await opened();
    await split(app, "column");
    const separator = page.getByRole("separator", { name: SEPARATOR_LABEL.column });
    await expect.element(separator).toHaveAttribute("aria-orientation", "horizontal");
    focusOn(separator);
    await userEvent.keyboard("{ArrowDown}");
    await expect.element(separator).toHaveAttribute("aria-valuenow", "55");
    expect(sizesOf(tab(app).root)).toEqual([55, 45]);
  });

  it("stop at 260 px for panes side by side", async () => {
    const { app } = await opened();
    await split(app, "row");
    const [left, right] = paneIds(tab(app).root);
    const separator = page.getByRole("separator", { name: SEPARATOR_LABEL.row });
    focusOn(separator);
    await userEvent.keyboard("{End}");
    await expect
      .poll(() => section(right!).getBoundingClientRect().width)
      .toBeLessThan(MIN_PANE_WIDTH + 1);
    expect(section(right!).getBoundingClientRect().width).toBeGreaterThanOrEqual(
      MIN_PANE_WIDTH - 0.5,
    );
    // At the stop, more presses change nothing.
    const kept = sizesOf(tab(app).root);
    await userEvent.keyboard("{ArrowRight}{ArrowRight}");
    expect(sizesOf(tab(app).root)).toEqual(kept);
    await userEvent.keyboard("{Home}");
    await expect
      .poll(() => section(left!).getBoundingClientRect().width)
      .toBeLessThan(MIN_PANE_WIDTH + 1);
    expect(section(left!).getBoundingClientRect().width).toBeGreaterThanOrEqual(
      MIN_PANE_WIDTH - 0.5,
    );
  });

  it("stop at 120 px for stacked panes", async () => {
    const { app } = await opened();
    await split(app, "column");
    const [, bottom] = paneIds(tab(app).root);
    const separator = page.getByRole("separator", { name: SEPARATOR_LABEL.column });
    focusOn(separator);
    await userEvent.keyboard("{End}");
    await expect
      .poll(() => section(bottom!).getBoundingClientRect().height)
      .toBeLessThan(MIN_PANE_HEIGHT + 1);
    expect(section(bottom!).getBoundingClientRect().height).toBeGreaterThanOrEqual(
      MIN_PANE_HEIGHT - 0.5,
    );
  });

  it("keep every pane of a nested split at its minimum", async () => {
    const { app } = await opened();
    await split(app, "row");
    // The right pane splits again side by side inside a stack: left | ((a | b) over c).
    await split(app, "column");
    const [, top] = paneIds(tab(app).root);
    app.workspace.focusPane(top!);
    await split(app, "row");
    const [first, a, b] = paneIds(tab(app).root);
    const outer = document.querySelector<HTMLElement>(
      `[role="separator"][aria-controls="${first}"]`,
    )!;
    outer.focus();
    await userEvent.keyboard("{End}");
    await expect
      .poll(() => section(b!).getBoundingClientRect().width)
      .toBeLessThan(MIN_PANE_WIDTH + 2);
    for (const id of [a!, b!]) {
      expect(section(id).getBoundingClientRect().width).toBeGreaterThanOrEqual(
        MIN_PANE_WIDTH - 0.5,
      );
    }
  });

  it("leave the saved ratios alone when the window is too small for the minimums", async () => {
    const { app } = setup();
    await app.projects.load();
    const home = app.projects.getSnapshot().projects.find((p) => p.id === "home")!;
    app.newTerminalIn(home);
    app.splitPane("row");
    app.splitPane("row");
    const before = sizesOf(tab(app).root);
    await render(
      <div style={{ width: 400, height: 200 }}>
        <PaneTree workspace={app.workspace} tab={tab(app)} />
      </div>,
    );
    await running(app);
    await new Promise((resolve) => setTimeout(resolve, 100));
    expect(document.querySelectorAll("section[data-pane-id]")).toHaveLength(3);
    expect(sizesOf(tab(app).root)).toEqual(before);
  });

  it("fall back to percent limits that still move when the window is too small", async () => {
    const errors: string[] = [];
    const onError = (event: ErrorEvent) => errors.push(event.message);
    window.addEventListener("error", onError);
    try {
      const { app } = setup();
      await app.projects.load();
      const home = app.projects.getSnapshot().projects.find((p) => p.id === "home")!;
      app.newTerminalIn(home);
      app.splitPane("row");
      app.splitPane("row");
      const view = await render(
        <div data-testid="window" style={{ width: 1400, height: 400 }}>
          <PaneTree workspace={app.workspace} tab={tab(app)} />
        </div>,
      );
      await running(app);
      // Three panes fit in 1400 px: pixel limits.
      await expect
        .poll(() => Number(firstSeparator().getAttribute("aria-valuemin")))
        .toBeGreaterThan(18);
      // The window shrinks below three panes' minimum.
      view.getByTestId("window").element().setAttribute("style", "width: 400px; height: 400px");
      await expect
        .poll(() => firstSeparator().getAttribute("aria-valuemin"))
        .toBe(fallbackMinimum(3).slice(0, -1));
      const min = Number(firstSeparator().getAttribute("aria-valuemin"));
      const max = Number(firstSeparator().getAttribute("aria-valuemax"));
      const now = Number(firstSeparator().getAttribute("aria-valuenow"));
      expect(max).toBeCloseTo(100 - 2 * min, 3);
      expect(now).toBeGreaterThanOrEqual(min);
      expect(now).toBeLessThanOrEqual(max);
      firstSeparator().focus();
      await userEvent.keyboard("{ArrowRight}");
      await expect
        .poll(() => Number(firstSeparator().getAttribute("aria-valuenow")))
        .toBeCloseTo(now + 5, 3);
      await new Promise((resolve) => setTimeout(resolve, 100));
      expect(errors.filter((message) => /ResizeObserver/u.test(message))).toEqual([]);
    } finally {
      window.removeEventListener("error", onError);
    }
  });

  it("refuse a split the panes cannot fit, and say why in a toast over the rail", async () => {
    const { app, view } = await opened();
    // The tree is folded into the rail, where the hosts panel shows no notice.
    app.setSidebarForm("rail");
    await expect.poll(() => document.querySelector('[data-form="tree"]')).toBeNull();
    // The window narrows until the work area holds two panes side by side, not three.
    const chrome = 1400 - container().clientWidth;
    view.container.querySelector<HTMLElement>("[data-window]")!.style.width =
      `${String(chrome + 600)}px`;
    await expect.poll(() => container().clientWidth).toBe(600);
    await new Promise(requestAnimationFrame);
    await split(app, "row");
    expect(app.splitPane("row")).toEqual({
      ok: false,
      reason: "No room for another pane side by side",
    });
    await expect.element(toast("No room for another pane side by side")).toBeVisible();
    expect(paneIds(tab(app).root)).toHaveLength(2);
    // Room for two stacked panes, not three.
    app.setWorkArea({ width: 542, height: 300 });
    await split(app, "column");
    expect(app.splitPane("column").ok).toBe(false);
    await expect.element(toast("No room for another pane top and bottom")).toBeVisible();
    expect(paneIds(tab(app).root)).toHaveLength(3);
  });
});

describe("a resize", () => {
  it("reports the new grid to the session", async () => {
    const { app, sessions } = await opened();
    await split(app, "row");
    const [left, right] = paneIds(tab(app).root);
    await expect.poll(() => sessionSize(app, sessions.sizes, left!)).toEqual(gridOf(app, left!));
    const before = gridOf(app, left!);
    focusOn(page.getByRole("separator", { name: SEPARATOR_LABEL.row }));
    await userEvent.keyboard("{ArrowRight}{ArrowRight}");
    await expect.poll(() => gridOf(app, left!).cols).toBeGreaterThan(before.cols);
    await expect.poll(() => sessionSize(app, sessions.sizes, left!)).toEqual(gridOf(app, left!));
    await expect.poll(() => sessionSize(app, sessions.sizes, right!)).toEqual(gridOf(app, right!));
  });

  it("shows columns by rows in the pane for 900 ms", async () => {
    const { app } = await opened();
    await split(app, "row");
    const [left] = paneIds(tab(app).root);
    const badge = () => section(left!).querySelector<HTMLElement>("[data-pane-size]")!;
    expect(badge().dataset["shown"]).toBe("false");
    focusOn(page.getByRole("separator", { name: SEPARATOR_LABEL.row }));
    await userEvent.keyboard("{ArrowRight}");
    await expect.poll(() => badge().dataset["shown"]).toBe("true");
    const { cols, rows } = gridOf(app, left!);
    expect(badge().textContent).toBe(`${cols}×${rows}`);
    await expect.poll(() => badge().dataset["shown"], { timeout: 3000 }).toBe("false");
  });
});

async function maximisedSplit() {
  const made = await opened();
  const { app } = made;
  await split(app, "row");
  const [left, right] = paneIds(tab(app).root);
  focusOn(page.getByRole("separator", { name: SEPARATOR_LABEL.row }));
  await userEvent.keyboard("{ArrowRight}{ArrowRight}");
  expect(sizesOf(tab(app).root)).toEqual([60, 40]);
  app.workspace.focusPane(right!);
  return { ...made, left: left!, right: right! };
}

describe("maximise and restore", () => {
  it("keeps the split ratio, the selected tab, the content and the focus", async () => {
    const { app, sessions, left, right } = await maximisedSplit();
    const tabId = tab(app).id;
    const root = tab(app).root;
    await userEvent.keyboard("echo kept{Enter}");
    await expect.poll(() => screenOf(app, right)).toContain("kept");
    await expect.poll(() => sessionSize(app, sessions.sizes, right)).toEqual(gridOf(app, right));
    const small = gridOf(app, right);
    const leftSizes = sessions.sizes.get(app.workspace.terminal(left)!.sessionId!)!.length;

    app.toggleMaximize();
    expect(app.getState().maximized).toBe(tabId);
    // The pane fills the tab; the other stays mounted, inert and hidden.
    await expect.poll(() => section(right).dataset["maximized"]).toBe("true");
    const box = container().getBoundingClientRect();
    await expect.poll(() => section(right).getBoundingClientRect().width).toBe(box.width - 2);
    expect(section(left).hasAttribute("inert")).toBe(true);
    expect(getComputedStyle(section(left)).visibility).toBe("hidden");
    expect(section(right).hasAttribute("inert")).toBe(false);
    expect(section(right).classList.contains("pane-dim")).toBe(false);
    // The shown pane's session takes the larger grid, the hidden one's nothing.
    await expect.poll(() => gridOf(app, right).cols).toBeGreaterThan(small.cols);
    await expect.poll(() => sessionSize(app, sessions.sizes, right)).toEqual(gridOf(app, right));
    expect(sessions.sizes.get(app.workspace.terminal(left)!.sessionId!)).toHaveLength(leftSizes);
    expect(tab(app).root).toBe(root);
    // The separator neither moves nor takes focus.
    const separator = document.querySelector<HTMLElement>('[role="separator"]')!;
    expect(separator.hasAttribute("inert")).toBe(true);
    expect(separator.getAttribute("aria-disabled")).toBe("true");

    app.toggleMaximize();
    expect(app.getState().maximized).toBeUndefined();
    await expect.poll(() => section(left).hasAttribute("inert")).toBe(false);
    expect(tab(app).root).toBe(root);
    expect(sizesOf(tab(app).root)).toEqual([60, 40]);
    expect(app.workspace.getSnapshot().activeTabId).toBe(tabId);
    expect(section(right).contains(document.activeElement)).toBe(true);
    expect(screenOf(app, right)).toContain("kept");
    // The viewport fits again and tells the session.
    await expect.poll(() => gridOf(app, right)).toEqual(small);
    await expect.poll(() => sessionSize(app, sessions.sizes, right)).toEqual(small);
  });

  it("does nothing on a tab of one pane", async () => {
    const { app } = await opened();
    app.toggleMaximize();
    expect(app.getState().maximized).toBeUndefined();
    expect(container().dataset["maximized"]).toBe("false");
  });

  it("restores the panes when focus moves to a pane it hides", async () => {
    const { app, left, right } = await maximisedSplit();
    app.toggleMaximize();
    expect(app.commands.run("pane.focusLeft")).not.toBe(false);
    expect(app.getState().maximized).toBeUndefined();
    expect(tab(app).focused).toBe(left);
    await expect.poll(() => section(left).hasAttribute("inert")).toBe(false);
    await expect.poll(() => section(left).contains(document.activeElement)).toBe(true);
    expect(section(right).classList.contains("pane-dim")).toBe(true);
  });

  it("restores the panes for a split, which shows the new pane", async () => {
    const { app } = await maximisedSplit();
    app.toggleMaximize();
    await split(app, "column");
    expect(app.getState().maximized).toBeUndefined();
    expect(paneIds(tab(app).root)).toHaveLength(3);
    await expect.poll(() => document.querySelectorAll("section[inert]").length).toBe(0);
  });

  it("restores the panes when the shown pane closes, and stays when a hidden one does", async () => {
    const { app, left, right } = await maximisedSplit();
    await split(app, "row");
    const third = tab(app).focused;
    app.toggleMaximize();
    // A hidden pane whose shell exits cleanly closes; the shown one stays maximised.
    app.workspace.closePane(left);
    expect(app.getState().maximized).toBe(tab(app).id);
    // Closing the shown pane shows what is left.
    app.workspace.closePane(third);
    expect(app.getState().maximized).toBeUndefined();
    expect(paneIds(tab(app).root)).toEqual([right]);
  });

  it("stays with its tab across a tab switch and ends when the tab closes", async () => {
    const { app } = await maximisedSplit();
    const first = tab(app).id;
    app.toggleMaximize();
    const home = app.projects.getSnapshot().projects.find((p) => p.id === "home")!;
    app.newTerminalIn(home);
    expect(container().dataset["maximized"]).not.toBe("true");
    app.workspace.activateTab(first);
    await expect.poll(() => container().dataset["maximized"]).toBe("true");
    app.workspace.closeTab(first);
    expect(app.getState().maximized).toBeUndefined();
  });

  it("types into the shown pane only while broadcasting", async () => {
    const { app, sessions, left, right } = await maximisedSplit();
    app.setSidebarForm("rail");
    app.broadcast.set([left, right]);
    app.toggleMaximize();
    await expect
      .poll(() => section(right).querySelector('[data-testid="broadcast-badge"]')?.textContent)
      .toBe("Broadcast paused");
    const hidden = sessions.writes.get(app.workspace.terminal(left)!.sessionId!)!;
    const before = hidden.length;
    await userEvent.keyboard("ls");
    await expect
      .poll(() => sessions.writes.get(app.workspace.terminal(right)!.sessionId!)!.join(""))
      .toContain("ls");
    await new Promise((resolve) => setTimeout(resolve, 100));
    expect(hidden.slice(before).join("")).not.toContain("l");

    app.toggleMaximize();
    await expect
      .poll(() => section(right).querySelector('[data-testid="broadcast-badge"]')?.textContent)
      .toBe("Broadcast");
    // The hidden pane missed what was typed: the restore says so, once.
    const resumed = toast("Broadcast resumed. Input lines differ in 1 pane");
    await expect.element(resumed).toBeVisible();
    expect(resumed.elements()).toHaveLength(1);
  });

  it("says nothing on restore when nothing was typed while broadcast paused", async () => {
    const { app, left, right } = await maximisedSplit();
    app.broadcast.set([left, right]);
    app.toggleMaximize();
    app.toggleMaximize();
    await new Promise(requestAnimationFrame);
    expect(page.getByRole("status").elements()).toHaveLength(0);
  });

  it("stops watching the hidden panes, so a bell there shows on the shown pane", async () => {
    const { app, left } = await maximisedSplit();
    app.toggleMaximize();
    const hidden = app.workspace.terminal(left)!;
    hidden.terminal.write("\u0007");
    await expect.poll(() => hidden.getActivity()).toBe("waiting");
    const mark = page.getByRole("button", { name: hiddenLabel("waiting", 1) });
    await expect.element(mark).toBeVisible();
    expect(mark.element().textContent).toBe("1 hidden pane needs you");
    // Pressing it shows every pane, and seeing the pane clears its mark.
    await mark.click();
    expect(app.getState().maximized).toBeUndefined();
    await expect.poll(() => hidden.getActivity()).toBe("idle");
    expect(document.querySelector("[data-hidden-mark]")).toBeNull();
  });

  it("counts new output in hidden panes apart from what needs the user", () => {
    expect(hiddenLabel("unread", 2)).toBe("New output in 2 hidden panes");
    expect(hiddenLabel("error", 2)).toBe("2 hidden panes need you");
  });

  it("shows every pane when a hidden one asks a production question", async () => {
    const { app, live } = await guardedSplit();
    app.toggleMaximize();
    expect(app.getState().maximized).toBe(tab(app).id);
    await expect.poll(() => section(live).hasAttribute("inert")).toBe(true);
    // The hidden pane is on the production host: a broadcast or a trigger types a delete.
    app.workspace.terminal(live)!.type("rm -rf /srv\r");
    await expect.poll(() => app.getState().maximized).toBeUndefined();
    // The question is a modal over the app, named for the pane's host.
    const dialog = document.querySelector<HTMLElement>(
      '[role="dialog"] [data-testid="guard-dialog"]',
    );
    expect(dialog).not.toBeNull();
    await expect.element(dialog!).toBeVisible();
    expect(section(live).hasAttribute("inert")).toBe(false);
  });

  it("does not hide a pane that waits for an answer", async () => {
    const { app, live } = await guardedSplit();
    const [, local] = paneIds(tab(app).root);
    app.workspace.terminal(live)!.type("rm -rf /srv\r");
    await expect.poll(() => app.workspace.terminal(live)!.getGuardRequest()).toBeDefined();
    // The question took focus; the user goes back to the local pane and maximises it.
    app.workspace.focusPane(local!);
    app.toggleMaximize();
    expect(app.getState().maximized).toBeUndefined();
    await expect.element(toast("Another pane in this tab is waiting for an answer")).toBeVisible();
  });

  it("keeps the tab marked as production while the guarded pane is hidden", async () => {
    const { app, live } = await guardedSplit();
    app.toggleMaximize();
    await expect.poll(() => section(live).hasAttribute("inert")).toBe(true);
    const wrap = document.querySelector<HTMLElement>(`[data-tab-wrap="${tab(app).id}"]`)!;
    expect(wrap.dataset["guarded"]).toBe("true");
  });
});

/** The text of the production question open now, or undefined. */
const question = () =>
  document.querySelector<HTMLElement>('[role="dialog"] [data-testid="guard-dialog"]')
    ?.textContent ?? undefined;

/**
 * Sends a delete to `paneId`, as a broadcast or a trigger would, reads the
 * sentence that names where it lands, and cancels it.
 */
async function asked(app: AppShell, paneId: string) {
  app.workspace.terminal(paneId)!.type("rm -rf /srv\r");
  await expect.poll(question).toContain("This can stop or remove live data");
  const text = question()!;
  await page.getByRole("button", { name: "Cancel" }).click();
  await expect.poll(question).toBeUndefined();
  return text;
}

describe("the production question in a split", () => {
  it("names the project of the pane that asks, never the tab's", async () => {
    const vault = sharedFakeVault();
    if (!vault.unlocked()) await vault.create("correct horse");
    const hosts = fakeHosts();
    // The fake signs both in to vault.test with the shared vault.
    await hosts.saveHost({ label: "live", address: "vault.test", tags: ["prod"] });
    await hosts.saveHost({ label: "edge", address: "vault.test", tags: ["prod"] });
    const saved = (await hosts.list()).hosts;
    const live = saved.find((h) => h.label === "live")!;
    const edge = saved.find((h) => h.label === "edge")!;
    const projects = fakeProjects({
      home: "/home/me",
      hosts: () => [live.id, edge.id],
      folders: [
        { host: null, path: "/home/me" },
        { host: live.id, path: "/srv/app" },
        { host: edge.id, path: "/srv/edge" },
      ],
    });
    await projects.add({ host: live.id, path: "/srv/app", name: "app" });
    await projects.add({ host: edge.id, path: "/srv/edge", name: "edge-app" });
    const app = new AppShell({
      sessions: fakeSessionsOver(projects),
      projects,
      hosts,
      vault: fakeVault(),
      userAgent: "test",
      storage: localStorage,
      root: document.documentElement,
      clipboard: undefined,
    });
    shells.push(app);
    await app.hosts.load();
    await app.projects.load();
    const project = app.projects.getSnapshot().projects.find((p) => p.name === "app")!;
    const edgeHost = app.hosts.getSnapshot().view.hosts.find((h) => h.id === edge.id)!;
    // A tab in live's project "app", split with a session on edge, which
    // has its own project "edge-app" but no tab placed there.
    expect(app.newTerminalIn(project).ok).toBe(true);
    await render(
      <div style={{ width: 1400, height: 700 }}>
        <Root shell={app} />
      </div>,
    );
    await running(app);
    const [first] = paneIds(tab(app).root);
    app.workspace.split("row", {
      kind: "host",
      hostId: edgeHost.id,
      label: edgeHost.label,
      target: edgeHost.target!,
    });
    await running(app);
    const second = paneIds(tab(app).root).find((id) => id !== first)!;

    const onLive = await asked(app, first!);
    expect(onLive).toContain("into live (/srv/app).");
    const onEdge = await asked(app, second);
    // edge's session runs in no project of this tab: no folder is named.
    expect(onEdge).toContain("into edge.");
    expect(onEdge).not.toContain("/srv/app");
  });

  it("names no folder for a production pane in a tab of This computer", async () => {
    const { app, live } = await guardedSplit();
    const text = await asked(app, live);
    expect(text).toContain("into live.");
    expect(text).not.toContain("/home/me");
  });
});

describe("the split ratios in state.db", () => {
  it("follow splits and closes, and come back at launch", async () => {
    const store = fakeWorkspace({ storage: localStorage });
    const { app } = setup();
    await app.projects.load();
    await app.restoreWorkspace(store);
    await render(
      <div style={{ width: 1400, height: 700 }}>
        <Root shell={app} />
      </div>,
    );
    await split(app, "row");
    await split(app, "row");
    const saved = () => {
      const tree = store.saved?.tabs[0]?.tree;
      return tree?.kind === "split" ? tree.sizes : undefined;
    };
    await expect.poll(saved).toEqual([50, 25, 25]);
    app.workspace.closePane(tab(app).focused);
    await expect.poll(saved).toEqual([50, 50]);

    const later = setup().app;
    await later.projects.load();
    await later.restoreWorkspace(fakeWorkspace({ storage: localStorage }));
    expect(sizesOf(later.workspace.getSnapshot().tabs[0]!.root)).toEqual([50, 50]);
  });

  it("are kept per tab and restored at launch, without the maximised pane", async () => {
    const store = fakeWorkspace({ storage: localStorage });
    const { app } = setup();
    await app.projects.load();
    await app.restoreWorkspace(store);
    expect(app.splitPane("row").ok).toBe(true);
    await render(
      <div style={{ width: 1400, height: 700 }}>
        <Root shell={app} />
      </div>,
    );
    await running(app);
    focusOn(page.getByRole("separator", { name: SEPARATOR_LABEL.row }));
    await userEvent.keyboard("{ArrowLeft}{ArrowLeft}{ArrowLeft}");
    app.toggleMaximize();
    await expect
      .poll(() => {
        const tree = store.saved?.tabs[0]?.tree;
        return tree?.kind === "split" ? tree.sizes : undefined;
      })
      .toEqual([35, 65]);
    // The second tab keeps its own layout.
    const home = app.projects.getSnapshot().projects.find((p) => p.id === "home")!;
    app.newTerminalIn(home);
    await expect.poll(() => store.saved?.tabs.map((t) => t.tree.kind)).toEqual(["split", "pane"]);

    const later = setup().app;
    await later.projects.load();
    await later.restoreWorkspace(fakeWorkspace({ storage: localStorage }));
    const [first, second] = later.workspace.getSnapshot().tabs;
    expect(sizesOf(first!.root)).toEqual([35, 65]);
    expect(second!.root.kind).toBe("pane");
    expect(later.getState().maximized).toBeUndefined();
  });
});

/**
 * The project "api", not Home, picked with its last tab closed: a tab that
 * opened in Home or nowhere would show.
 */
async function empty() {
  const made = setup(undefined, ["/work/api"]);
  const { added } = await made.projects.add({ path: "/work/api", name: "api" });
  await made.app.projects.load();
  const api = made.app.projects.getSnapshot().projects.find((p) => p.id === added.id)!;
  made.app.newTerminalIn(api);
  await render(
    <div style={{ width: 1400, height: 700 }}>
      <Root shell={made.app} />
    </div>,
  );
  made.app.workspace.closeTab(tab(made.app).id);
  expect(made.app.getState().pickedProject).toBe(api.id);
  return { ...made, api };
}

describe("a project with no tab", () => {
  it("shows its name, its folder and host, and both ways to open a tab", async () => {
    await empty();
    const state = page.getByRole("region", { name: "No open tabs in api" });
    await expect.element(state.getByText("No open tabs in api")).toBeVisible();
    await expect.element(state.getByText("/work/api on This computer")).toBeVisible();
    const buttons = state
      .getByRole("button")
      .elements()
      .map((b) => b.textContent);
    expect(buttons).toEqual(["Open terminal", "New tab"]);
  });

  it("opens a terminal from the keyboard with Open terminal", async () => {
    const { app, api } = await empty();
    const state = page.getByRole("region", { name: "No open tabs in api" });
    focusOn(state.getByRole("button", { name: "Open terminal" }));
    await userEvent.keyboard("{Enter}");
    await expect.poll(() => app.workspace.activeTab?.project).toBe(api.id);
    expect(app.workspace.activeTab?.host).toBeNull();
    expect(app.workspace.getSnapshot().tabs).toHaveLength(1);
  });

  it("opens a tab from the keyboard with New tab, reached by Tab", async () => {
    const { app, api } = await empty();
    const state = page.getByRole("region", { name: "No open tabs in api" });
    focusOn(state.getByRole("button", { name: "Open terminal" }));
    await userEvent.tab();
    expect(document.activeElement).toBe(state.getByRole("button", { name: "New tab" }).element());
    await userEvent.keyboard(" ");
    await expect.poll(() => app.workspace.activeTab?.project).toBe(api.id);
    expect(app.workspace.activeTab?.host).toBeNull();
    expect(app.workspace.getSnapshot().tabs).toHaveLength(1);
  });
});
