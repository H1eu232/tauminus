// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import "@/app/styles.css";

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { page, userEvent } from "vitest/browser";
import { render } from "vitest-browser-react";

import { Root } from "@/app/Root.tsx";
import { AppShell } from "@/app/shell.ts";
import { FAKE_SHELLS, fakeSessionsOver } from "@/ipc/fake.ts";
import { fakeAgents } from "@/ipc/fake-agents.ts";
import { fakeHosts } from "@/ipc/fake-hosts.ts";
import { FakeSessionInventory } from "@/ipc/fake-inventory.ts";
import { fakeProjects } from "@/ipc/fake-projects.ts";
import { fakeRuntimeClient, fakeRuntimeControls } from "@/ipc/fake-runtime.ts";
import { fakeSettings } from "@/ipc/fake-settings.ts";
import { fakeVault, sharedFakeVault } from "@/ipc/fake-vault.ts";
import {
  agentKeyId,
  type AgentStartView,
  type LocalShellView,
  type ProjectView,
  type SessionClient,
  type SessionSpec,
  type SettingsClient,
} from "@/ipc/index.ts";

import { NO_AGENTS, NO_PREVIEW } from "./Launcher.tsx";
import { paneIds } from "./layout.ts";
import { NO_RELAY } from "./TabActions.tsx";
import { PROD_LABEL } from "./TabStrip.tsx";
import { HOME_TERMINAL } from "./workspace.ts";

const shells: AppShell[] = [];
beforeEach(() => fakeRuntimeControls.reset());
afterEach(() => {
  for (const made of shells.splice(0)) made.dispose();
});

interface Setup {
  app: AppShell;
  home: ProjectView;
  api: ProjectView;
  inventory: FakeSessionInventory;
}

/** This computer with Home, and host web with project api; no tab open. */
async function setup({
  localShells,
  projectPath = "/srv/api",
  settings,
  holdOpen,
}: {
  localShells?: () => Promise<LocalShellView[]>;
  projectPath?: string;
  settings?: SettingsClient;
  /** Opens wait for it before they reach the fake. */
  holdOpen?: Promise<void>;
} = {}): Promise<Setup> {
  const hosts = fakeHosts();
  await hosts.saveHost({ label: "web", address: "web.test", tags: [] });
  // The fake signs in to vault.test with the shared vault.
  await hosts.saveHost({ label: "secure", address: "vault.test", tags: [] });
  await hosts.saveHost({ label: "router", address: "10.0.0.1", tags: [], protocol: "telnet" });
  // Guarded by its prod tag.
  await hosts.saveHost({ label: "live", address: "web.test", tags: ["prod"] });
  // Holds a tmux session that is attached by its key.
  await hosts.saveHost({ label: "jobs", address: "jobs.test", tags: [] });
  const saved = await hosts.list().then((list) => list.hosts.find((h) => h.label === "web"));
  if (!saved) throw new Error("no host");
  const projects = fakeProjects({
    home: "/home/me",
    folders: [
      { host: null, path: "/home/me" },
      { host: saved.id, path: projectPath },
    ],
    hosts: () => [saved.id],
    windowsHosts: projectPath.startsWith("/") ? [] : [saved.id],
  });
  await projects.add({ host: saved.id, path: projectPath, name: "api" });
  const inventory = new FakeSessionInventory();
  const sessions = fakeSessionsOver(projects);
  const app = new AppShell({
    sessions: {
      ...sessions,
      ...(localShells ? { localShells } : {}),
      ...(holdOpen
        ? {
            open: async (...args: Parameters<SessionClient["open"]>) => {
              await holdOpen;
              return sessions.open(...args);
            },
          }
        : {}),
    },
    agents: () => Promise.resolve(fakeAgents),
    runtime: fakeRuntimeClient,
    inventory,
    projects,
    hosts,
    vault: fakeVault(),
    userAgent: "test",
    storage: localStorage,
    root: document.documentElement,
    clipboard: undefined,
    ...(settings ? { settings } : {}),
  });
  shells.push(app);
  await app.hosts.load();
  await app.projects.load();
  const all = app.projects.getSnapshot().projects;
  const home = all.find((p) => p.id === "home");
  const api = all.find((p) => p.name === "api");
  if (!home || !api) throw new Error("no projects");
  return { app, home, api, inventory };
}

/** Codex on This computer, in Home. */
const codexHere: AgentStartView = {
  hostId: null,
  cli: "codex",
  args: [],
  projectId: null,
  folder: "/home/me",
  executable: null,
};

/** Room for two panes side by side at their minimum width. */
const WIDE = 1200;

/** The app at the page's width, as the window holds it, or at `width`. */
async function show(app: AppShell, width?: number) {
  return render(
    <div style={{ height: 600, ...(width === undefined ? {} : { width }) }}>
      <Root shell={app} />
    </div>,
  );
}

/** Opens `count` terminals in `project`, each from the one before it. */
function open(app: AppShell, project: ProjectView, count: number): string[] {
  const ids: string[] = [];
  for (let i = 0; i < count; i += 1) {
    expect(app.newTerminalIn(project).ok).toBe(true);
    const id = app.workspace.activeTab?.id;
    if (!id) throw new Error("no tab");
    ids.push(id);
  }
  return ids;
}

const strip = () => page.getByRole("tablist", { name: "Terminal tabs" });
const tabNames = () =>
  strip()
    .getByRole("tab")
    .elements()
    .map((el) => el.getAttribute("aria-label"));
const tabEl = (id: string) =>
  document.querySelector<HTMLElement>(`[role="tab"][data-tab-id="${id}"]`);
const wrap = (id: string) => document.querySelector<HTMLElement>(`[data-tab-wrap="${id}"]`);
const running = (app: AppShell, tabId: string) =>
  vi.waitFor(() => {
    const tab = app.workspace.getSnapshot().tabs.find((t) => t.id === tabId);
    const terminal = tab && app.workspace.terminal(tab.focused);
    expect(terminal?.getStatus().kind).toBe("running");
  });
/** The terminal of `tabId`'s focused pane. */
const focusedOf = (app: AppShell, tabId: string) => {
  const tab = app.workspace.getSnapshot().tabs.find((t) => t.id === tabId);
  const terminal = tab && app.workspace.terminal(tab.focused);
  if (!terminal) throw new Error("no terminal");
  return terminal;
};
/** Connects to the saved host `label` in a new tab and returns the tab's id. */
function connect(app: AppShell, label: string): string {
  const host = app.hosts.getSnapshot().view.hosts.find((h) => h.label === label);
  if (!host) throw new Error(`no host ${label}`);
  app.connectHost(host);
  const id = app.workspace.activeTab?.id;
  if (!id) throw new Error("no tab");
  return id;
}
/** Attaches the fake tmux session `runtimeId` of a host in a tab. */
function attach(app: AppShell, label: string, runtimeId = "$1"): string {
  const host = app.hosts.getSnapshot().view.hosts.find((h) => h.label === label);
  if (!host) throw new Error(`no host ${label}`);
  const witness = runtimeId === "$0" ? 1700000100 : runtimeId === "$2" ? 1700000102 : 1700000101;
  app.attachRuntimeSession(host.id, { instance: "tmux:4242:1700000000", runtimeId }, witness);
  const id = app.workspace.activeTab?.id;
  if (!id) throw new Error("no tab");
  return id;
}
const stripEl = () => document.querySelector<HTMLElement>("[role=tablist]")!;
/** The origin mark of `id`'s tab, if it shows one. */
const origin = (id: string) => tabEl(id)?.querySelector<HTMLElement>("[data-origin]");
const tabIds = (app: AppShell) => app.workspace.getSnapshot().tabs.map((t) => t.id);

describe("TabStrip", () => {
  it("shows the shown project's tabs only, and keeps each project's set across switches", async () => {
    const { app, home, api } = await setup();
    const [a, b, c] = open(app, home, 3);
    for (const id of [a, b, c]) app.workspace.renameTab(id!, "pwsh");
    await show(app);
    await expect.poll(tabNames).toEqual(["pwsh", "pwsh (2)", "pwsh (3)"]);

    const [served] = open(app, api, 1);
    await expect.poll(tabNames).toHaveLength(1);
    app.workspace.activateTab(b!);
    await expect.poll(tabNames).toEqual(["pwsh", "pwsh (2)", "pwsh (3)"]);
    await expect
      .element(strip().getByRole("tab", { name: "pwsh (2)" }))
      .toHaveAttribute("aria-selected", "true");

    app.selectProject(api);
    await expect.poll(tabNames).toHaveLength(1);
    expect(app.workspace.activeTab?.id).toBe(served);
    app.selectProject(home);
    // Home shows the tab it showed last.
    expect(app.workspace.activeTab?.id).toBe(b);
    await expect.poll(tabNames).toHaveLength(3);
  });

  it("scrolls sideways under a vertical wheel, and the page never does", async () => {
    const { app, home } = await setup();
    const ids = open(app, home, 14);
    app.workspace.activateTab(ids[0]!);
    await show(app);
    const list = document.querySelector<HTMLElement>("[role=tablist]")!;
    await expect.poll(() => list.scrollWidth > list.clientWidth).toBe(true);
    const before = list.scrollLeft;
    list.dispatchEvent(new WheelEvent("wheel", { deltaY: 120, bubbles: true, cancelable: true }));
    await expect.poll(() => list.scrollLeft).toBeGreaterThan(before);
    expect(document.documentElement.scrollWidth).toBeLessThanOrEqual(
      document.documentElement.clientWidth,
    );
    const work = document.querySelector<HTMLElement>("[data-work-area]");
    expect(work).not.toBeNull();
    expect(getComputedStyle(work!).overflowX).toBe("hidden");
  });

  it("keeps the selected tab in view and caps each tab at 220 px", async () => {
    const { app, home } = await setup();
    const ids = open(app, home, 14);
    app.workspace.activateTab(ids[0]!);
    app.workspace.renameTab(ids[1]!, "a very long name ".repeat(12));
    await show(app);
    await expect.poll(() => wrap(ids[1]!)?.getBoundingClientRect().width).toBeLessThanOrEqual(220);
    expect(wrap(ids[1]!)!.getBoundingClientRect().width).toBeGreaterThan(200);

    const last = ids.at(-1)!;
    app.workspace.activateTab(last);
    const list = document.querySelector<HTMLElement>("[role=tablist]")!;
    await expect
      .poll(() => {
        const box = wrap(last)!.getBoundingClientRect();
        const view = list.getBoundingClientRect();
        return box.left >= view.left - 1 && box.right <= view.right + 1;
      })
      .toBe(true);
  });

  it("brings the selected tab back into view when the strip narrows", async () => {
    const { app, home } = await setup();
    const ids = open(app, home, 6);
    const last = ids.at(-1)!;
    await page.viewport(1600, 900);
    await show(app);
    const inView = () => {
      const box = wrap(last)?.getBoundingClientRect();
      const view = stripEl()?.getBoundingClientRect();
      return !!box && !!view && box.left >= view.left - 1 && box.right <= view.right + 1;
    };
    await expect.poll(() => stripEl() && stripEl().scrollWidth <= stripEl().clientWidth).toBe(true);
    await expect.poll(inView).toBe(true);
    try {
      // The window narrows; the selection stays the same tab.
      await page.viewport(600, 900);
      await expect.poll(() => stripEl().scrollWidth > stripEl().clientWidth).toBe(true);
      await expect.poll(inView).toBe(true);
      expect(app.workspace.activeTab?.id).toBe(last);
    } finally {
      // The size the other tests run at.
      await page.viewport(414, 896);
    }
  });

  it("asks before a middle click ends a local shell: Cancel is focused, End process is the danger", async () => {
    const { app, home } = await setup();
    const [a] = open(app, home, 1);
    await show(app);
    await running(app, a!);
    tabEl(a!)!.dispatchEvent(new MouseEvent("auxclick", { button: 1, bubbles: true }));
    const dialog = page.getByRole("dialog", { name: "Close Terminal?" });
    await expect.element(dialog).toBeVisible();
    await expect
      .element(dialog.getByText("This is a local shell. Closing the tab ends its process."))
      .toBeVisible();
    await expect.element(dialog.getByRole("button", { name: "Cancel" })).toHaveFocus();
    await expect
      .element(dialog.getByRole("button", { name: "End process" }))
      .toHaveClass(/tm-btn-danger/u);
    await dialog.getByRole("button", { name: "Cancel" }).click();
    await expect.element(dialog).not.toBeInTheDocument();
    expect(app.workspace.getSnapshot().tabs.map((t) => t.id)).toEqual([a]);
  });

  it("keeps a running plain agent when its close is cancelled, and ends it on End process", async () => {
    const { app } = await setup();
    expect(app.openPlainAgent(codexHere, "Codex", "This computer").ok).toBe(true);
    const id = app.workspace.activeTab!.id;
    await show(app);
    await running(app, id);
    const tab = app.workspace.getSnapshot().tabs.find((t) => t.id === id)!;
    const spec = app.workspace.terminal(tab.focused)?.spec;
    if (spec?.kind !== "plain-agent" || !spec.key) throw new Error("no agent key");
    const key = spec.key;
    const row = () => fakeAgents.rows().find((item) => agentKeyId(item.key) === agentKeyId(key));
    expect(row()).toBeDefined();

    tabEl(id)!.dispatchEvent(new MouseEvent("auxclick", { button: 1, bubbles: true }));
    const dialog = page.getByRole("dialog");
    await expect
      .element(
        dialog.getByText("This is an agent in a local terminal. Closing the tab ends its process."),
      )
      .toBeVisible();
    await expect.element(dialog.getByRole("button", { name: "Cancel" })).toHaveFocus();
    await dialog.getByRole("button", { name: "Cancel" }).click();
    await expect.element(dialog).not.toBeInTheDocument();
    expect(app.workspace.getSnapshot().tabs.map((t) => t.id)).toEqual([id]);
    expect(app.workspace.terminal(tab.focused)?.getStatus().kind).toBe("running");
    expect(row()).toBeDefined();

    tabEl(id)!.dispatchEvent(new MouseEvent("auxclick", { button: 1, bubbles: true }));
    await page.getByRole("dialog").getByRole("button", { name: "End process" }).click();
    await expect.poll(() => app.workspace.getSnapshot().tabs.length).toBe(0);
    await vi.waitFor(() => expect(row()).toBeUndefined());
  });

  it("keeps a lost plain agent's row and last activity on a saved host", async () => {
    const { app } = await setup();
    const web = app.hosts.getSnapshot().view.hosts.find((h) => h.label === "web")!;
    const request = { ...codexHere, hostId: web.id, folder: "/srv/app" };
    expect(app.openPlainAgent(request, "Codex", "web").ok).toBe(true);
    const id = app.workspace.activeTab!.id;
    await show(app);
    await running(app, id);
    const tab = app.workspace.getSnapshot().tabs.find((t) => t.id === id)!;
    const terminal = app.workspace.terminal(tab.focused)!;
    const spec = terminal.spec;
    if (spec?.kind !== "plain-agent" || !spec.key) throw new Error("no agent key");
    const key = spec.key;
    const row = () => fakeAgents.rows().find((item) => agentKeyId(item.key) === agentKeyId(key));
    const status = () => document.getElementById(`tab-agent-status-${id}`);
    fakeAgents.report(key, { activity: "working" });
    await vi.waitFor(() => expect(status()?.textContent).toBe("Working"));

    terminal.type("drop\r");
    await vi.waitFor(() => expect(row()?.stale).toBe(true));
    expect(row()).toMatchObject({ attached: false, activity: "working" });
    await vi.waitFor(() => expect(status()?.textContent).toBe("Working (cached)"));
  });

  it("shows a plain agent tab as Starting while its open is pending", async () => {
    let release!: () => void;
    const holdOpen = new Promise<void>((done) => {
      release = done;
    });
    const { app } = await setup({ holdOpen });
    expect(app.openPlainAgent(codexHere, "Codex", "This computer").ok).toBe(true);
    const id = app.workspace.activeTab!.id;
    await show(app);
    const status = () => document.getElementById(`tab-agent-status-${id}`);
    await vi.waitFor(() => expect(status()?.textContent).toBe("Starting"));
    const tab = app.workspace.getSnapshot().tabs.find((t) => t.id === id)!;
    expect(app.workspace.terminal(tab.focused)?.getStatus().kind).toBe("starting");

    release();
    await running(app, id);
    const spec = app.workspace.terminal(tab.focused)?.spec;
    expect(spec?.kind === "plain-agent" && spec.key !== undefined).toBe(true);
    expect(status()).not.toBeNull();
  });

  it("closes from the Close button to the tab it was opened from, else the last tab", async () => {
    const { app, home } = await setup();
    const [a, b, c] = open(app, home, 3);
    app.workspace.activateTab(b!);
    await show(app);
    await running(app, b!);
    await strip().getByRole("button", { name: "Close Terminal (2)" }).click();
    await page.getByRole("button", { name: "End process" }).click();
    // b was opened from a; the last tab would be c.
    expect(app.workspace.activeTab?.id).toBe(a);
    await expect.poll(tabNames).toEqual(["Terminal", "Terminal (2)"]);

    app.workspace.closeTab(a!);
    expect(app.workspace.activeTab?.id).toBe(c);
  });

  it("closes a tab whose shell ended without asking", async () => {
    const { app, home } = await setup();
    const [a, b] = open(app, home, 2);
    await show(app);
    await running(app, b!);
    const tab = app.workspace.activeTab!;
    const terminal = app.workspace.terminal(tab.focused)!;
    terminal.type("exit 3\r");
    await vi.waitFor(() => expect(terminal.getStatus().kind).toBe("exited"));
    tabEl(b!)!.dispatchEvent(new MouseEvent("auxclick", { button: 1, bubbles: true }));
    await expect.poll(() => app.workspace.getSnapshot().tabs.map((t) => t.id)).toEqual([a]);
    expect(document.querySelector("dialog[open], [role=dialog]")).toBeNull();
  });

  it("leaves the project picked when its last tab closes, with a way to open one", async () => {
    const { app, home, api } = await setup();
    open(app, api, 1);
    const [a] = open(app, home, 1);
    await show(app);
    app.workspace.closeTab(a!);
    expect(app.workspace.activeTab).toBeUndefined();
    expect(app.getState().pickedProject).toBe(home.id);
    await expect.poll(tabNames).toEqual([]);
    await expect.element(page.getByText("No open tabs in Home")).toBeVisible();
    await page.getByRole("button", { name: "Open terminal" }).click();
    expect(app.workspace.activeTab).toMatchObject({ project: home.id });
  });

  it("marks what happened in a hidden tab with a named shape of its own", async () => {
    const { app, home } = await setup();
    const [unread, waiting, error, shown] = open(app, home, 4);
    await show(app);
    // Each pane starts once shown.
    for (const id of [unread, waiting, error, shown]) {
      app.workspace.activateTab(id!);
      // oxlint-disable-next-line no-await-in-loop -- one tab is shown at a time
      await running(app, id!);
    }
    const terminal = (tabId: string) => {
      const tab = app.workspace.getSnapshot().tabs.find((t) => t.id === tabId)!;
      return app.workspace.terminal(tab.focused)!;
    };
    terminal(unread!).type("echo done\r");
    terminal(waiting!).terminal.write("\u0007");
    terminal(error!).type("fail build\r");
    await expect.element(tabEl(unread!)!).toHaveAccessibleDescription("New output");
    await expect.element(tabEl(waiting!)!).toHaveAccessibleDescription("Asks for input");
    await expect.element(tabEl(error!)!).toHaveAccessibleDescription("Error");
    const shapes = ["New output", "Asks for input", "Error"].map(
      (name) => page.getByRole("img", { name }).element().innerHTML,
    );
    expect(new Set(shapes).size).toBe(3);
    expect(tabEl(shown!)!.getAttribute("aria-describedby")).toBeNull();
    // Shown, the mark goes.
    app.workspace.activateTab(waiting!);
    await expect.poll(() => tabEl(waiting!)!.getAttribute("aria-describedby")).toBeNull();
  });

  it("opens the menu from the keyboard, with Share session disabled and why", async () => {
    const { app, home } = await setup();
    const [a] = open(app, home, 1);
    await show(app);
    tabEl(a!)!.focus();
    await userEvent.keyboard("{Shift>}{F10}{/Shift}");
    const menu = page.getByRole("menu", { name: "Actions for Terminal" });
    await expect.element(menu).toBeVisible();
    const labels = menu
      .getByRole("menuitem")
      .elements()
      .map((el) => el.querySelector(".truncate, span")?.textContent ?? el.textContent);
    expect(labels.join("|")).toMatch(
      /Maximise pane.*Close pane.*Share session….*Session info.*Rename tab.*Close tab…/u,
    );
    const share = menu.getByRole("menuitem", { name: /Share session/u });
    await expect.element(share).toHaveAttribute("aria-disabled", "true");
    await expect.element(share).toHaveAccessibleDescription(NO_RELAY);
    await expect
      .element(menu.getByRole("menuitem", { name: /Maximise pane/u }))
      .toHaveAttribute("aria-disabled", "true");
    await userEvent.keyboard("{Escape}");
    await expect.element(menu).not.toBeInTheDocument();
    expect(document.activeElement).toBe(tabEl(a!));
  });

  it("maximises the focused pane from the menu and restores the panes", async () => {
    const { app, home } = await setup();
    open(app, home, 1);
    await show(app, WIDE);
    app.splitPane("row");
    await expect.poll(() => document.querySelectorAll("[data-pane-id]").length).toBe(2);
    await strip().getByRole("button", { name: "More actions for Terminal" }).click();
    await page.getByRole("menuitem", { name: /Maximise pane/u }).click();
    // The other pane stays mounted, inert and hidden.
    await expect
      .poll(() => document.querySelectorAll("[data-pane-id]:not([inert])").length)
      .toBe(1);
    expect(document.querySelectorAll("[data-pane-id]")).toHaveLength(2);
    expect(document.querySelector('[data-pane-id][data-maximized="true"]')).not.toBeNull();
    expect(app.workspace.getSnapshot().tabs[0]?.root.kind).toBe("split");
    await strip().getByRole("button", { name: "More actions for Terminal" }).click();
    await page.getByRole("menuitem", { name: /Restore panes/u }).click();
    await expect
      .poll(() => document.querySelectorAll("[data-pane-id]:not([inert])").length)
      .toBe(2);
  });

  it("shows Session info from the menu", async () => {
    const { app, home } = await setup();
    const [a] = open(app, home, 1);
    await show(app);
    await running(app, a!);
    await strip().getByRole("button", { name: "More actions for Terminal" }).click();
    await page.getByRole("menuitem", { name: /Session info/u }).click();
    const dialog = page.getByRole("dialog", { name: "Terminal", exact: true });
    await expect.element(dialog.getByText("This computer", { exact: true })).toBeVisible();
    await expect.element(dialog.getByText("Home (/home/me)")).toBeVisible();
    await expect.element(dialog.getByText("Added manually")).toBeVisible();
    await expect.element(dialog.getByText("Plain local terminal", { exact: true })).toBeVisible();
    await expect.element(dialog.getByText("Ends with its process")).toBeVisible();
    await expect.element(dialog.getByText(/: Running$/u)).toBeVisible();
    await expect.element(dialog.getByText("Working directory: Not reported")).toBeVisible();
    await expect.element(dialog.getByText("Unaffected")).toBeVisible();
    const close = dialog.getByRole("button", { name: "Close", exact: true }).last();
    await close.click();
    await expect.element(dialog).not.toBeInTheDocument();

    // Reachable and closable by keyboard from the tab menu, returning focus to the active pane.
    tabEl(a!)!.focus();
    await userEvent.keyboard("{Shift>}{F10}{/Shift}");
    const menu = page.getByRole("menu", { name: "Actions for Terminal" });
    await expect.element(menu).toBeVisible();
    const infoItem = menu.getByRole("menuitem", { name: /Session info/u });
    await expect.element(infoItem).toHaveFocus();
    await userEvent.keyboard("{Enter}");
    await expect.element(dialog).toBeVisible();
    await expect.element(close).toHaveFocus();
    await userEvent.keyboard("{Escape}");
    await expect.element(dialog).not.toBeInTheDocument();
    await expect
      .poll(() => document.activeElement?.closest("[data-pane-id]")?.getAttribute("data-pane-id"))
      .toBe(app.workspace.activeTab?.focused);

    // Attached tmux tab shows runtime version, session/window ids, attach state, and pane cwd.
    const jobsHost = app.hosts.getSnapshot().view.hosts.find((h) => h.label === "jobs")!;
    // Through the store, so Session info sees the runtime version.
    await app.inventory!.scan(jobsHost.id);
    const jobs = attach(app, "jobs", "$0");
    await running(app, jobs);
    await vi.waitFor(() => {
      const tab = app.workspace.getSnapshot().tabs.find((t) => t.id === jobs)!;
      expect(app.runtimeTabs.runtimeInfo(tab.focused)?.attachState).toBe("Attached");
    });
    await strip().getByRole("button", { name: "More actions for jobs" }).click();
    await page.getByRole("menuitem", { name: /Session info/u }).click();
    const runtimeDialog = page.getByRole("dialog", { name: "build", exact: true });
    await expect.element(runtimeDialog.getByText("tmux", { exact: true })).toBeVisible();
    await expect.element(runtimeDialog.getByText("3.4")).toBeVisible();
    await expect.element(runtimeDialog.getByText("$0")).toBeVisible();
    await expect.element(runtimeDialog.getByText("tmux:4242:1700000000")).toBeVisible();
    await expect.element(runtimeDialog.getByText("Attached")).toBeVisible();
    await expect.element(runtimeDialog.getByText("editor (active)")).toBeVisible();
    await expect
      .element(runtimeDialog.getByText("Working directory: /srv/demo/src").first())
      .toBeVisible();
    await runtimeDialog.getByRole("button", { name: "Close", exact: true }).last().click();
    await expect.element(runtimeDialog).not.toBeInTheDocument();
  });

  it("renames by double click and by F2, and Escape keeps the name", async () => {
    const { app, home } = await setup();
    const [a] = open(app, home, 1);
    await show(app);
    await userEvent.dblClick(tabEl(a!)!);
    const field = page.getByRole("textbox", { name: "Tab name" });
    await expect.element(field).toHaveFocus();
    await userEvent.keyboard("build{Enter}");
    await expect.poll(tabNames).toEqual(["build"]);
    await expect.poll(() => document.activeElement).toBe(tabEl(a!));

    await userEvent.keyboard("{F2}");
    await expect.element(field).toHaveFocus();
    await userEvent.keyboard("other{Escape}");
    await expect.poll(tabNames).toEqual(["build"]);
    expect(app.workspace.getSnapshot().tabs[0]?.name).toBe("build");
  });

  it("reorders by drag and drop within the strip", async () => {
    const { app, home } = await setup();
    const [a, b, c] = open(app, home, 3);
    for (const [id, name] of [
      [a, "one"],
      [b, "two"],
      [c, "three"],
    ] as const) {
      app.workspace.renameTab(id!, name);
    }
    await show(app);
    const data = new DataTransfer();
    wrap(c!)!.dispatchEvent(new DragEvent("dragstart", { bubbles: true, dataTransfer: data }));
    await expect.poll(() => wrap(a!)?.getAttribute("draggable")).toBe("true");
    const over = new DragEvent("dragover", { bubbles: true, cancelable: true, dataTransfer: data });
    wrap(a!)!.dispatchEvent(over);
    expect(over.defaultPrevented).toBe(true);
    wrap(a!)!.dispatchEvent(
      new DragEvent("drop", { bubbles: true, cancelable: true, dataTransfer: data }),
    );
    await expect.poll(tabNames).toEqual(["three", "one", "two"]);
  });
  it("asks before discarding a cached SSH screen", async () => {
    const { app } = await setup();
    const vault = sharedFakeVault();
    if (!vault.unlocked()) await vault.create("correct horse");
    const secure = connect(app, "secure");
    await show(app);
    await running(app, secure);
    const terminal = focusedOf(app, secure);
    terminal.type("drop\r");
    await vi.waitFor(() => expect(terminal.getStatus().kind).toBe("cached"));
    await strip().getByRole("button", { name: "Close secure" }).click();
    const dialog = page.getByRole("dialog", { name: "Close secure?" });
    await expect.element(dialog).toBeVisible();
    await expect
      .element(dialog.getByText("Closing this tab discards its cached terminal screen."))
      .toBeVisible();
    await expect
      .element(dialog.getByRole("button", { name: "End process" }))
      .not.toBeInTheDocument();
    await dialog.getByRole("button", { name: "Close tab" }).click();
    await expect.element(dialog).not.toBeInTheDocument();
    expect(tabIds(app)).toEqual([]);
  });

  it("asks before discarding a lost Telnet screen", async () => {
    const { app } = await setup();
    const router = connect(app, "router");
    await show(app);
    await running(app, router);
    const terminal = focusedOf(app, router);
    terminal.type("drop\r");
    await vi.waitFor(() => expect(terminal.getStatus().kind).toBe("failed"));
    app.commands.run("tab.close");
    const dialog = page.getByRole("dialog", { name: "Close router?" });
    await expect
      .element(dialog.getByText("Closing this tab discards its cached terminal screen."))
      .toBeVisible();
    await dialog.getByRole("button", { name: "Cancel" }).click();
    expect(tabIds(app)).toEqual([router]);
  });

  it("offers neutral End process and focused primary Detach; Detach keeps tmux in the scan", async () => {
    const { app, inventory } = await setup();
    const jobsHost = app.hosts.getSnapshot().view.hosts.find((h) => h.label === "jobs")!;
    const jobs = attach(app, "jobs");
    await show(app);
    await running(app, jobs);
    expect(focusedOf(app, jobs).spec.kind).toBe("runtime");
    tabEl(jobs)!.dispatchEvent(new MouseEvent("auxclick", { button: 1, bubbles: true }));
    const dialog = page.getByRole("dialog", { name: "Close jobs?" });
    await expect
      .element(
        dialog.getByText(
          "Detach keeps the tmux session running on jobs; you can reattach later. End stops the process.",
        ),
      )
      .toBeVisible();
    const cancel = dialog.getByRole("button", { name: "Cancel" });
    const end = dialog.getByRole("button", { name: "End process" });
    const detach = dialog.getByRole("button", { name: "Detach" });
    await expect.element(cancel).toBeVisible();
    await expect.element(end).toHaveClass(/tm-btn-secondary/u);
    await expect.element(detach).toHaveClass(/tm-btn-primary/u);
    await expect.element(detach).toHaveFocus();
    await detach.click();
    await expect.element(dialog).not.toBeInTheDocument();
    expect(tabIds(app)).toEqual([]);
    const scan = await inventory.scan(jobsHost.id);
    expect(scan.sessions.map((s) => s.id)).toContain("$1");
  });

  it("focuses Detach and shows Herdr copy for a live Herdr runtime session", async () => {
    const hosts = fakeHosts();
    await hosts.saveHost({ label: "herdr-box", address: "herdr.test", tags: [] });
    const sessions: SessionClient = {
      async open() {
        return {
          id: 1,
          write: async () => {},
          writeBytes: async () => {},
          resize: async () => {},
          acknowledge: async () => {},
          close: async () => {},
        };
      },
    };
    const app = new AppShell({
      sessions,
      runtime: fakeRuntimeClient,
      hosts,
      vault: fakeVault(),
      userAgent: "test",
      storage: localStorage,
      root: document.documentElement,
      clipboard: undefined,
    });
    shells.push(app);
    await app.hosts.load();
    const host = app.hosts.getSnapshot().view.hosts[0]!;
    app.attachRuntimeSession(host.id, { instance: "herdr:core-1", runtimeId: "t7" }, 1);
    const tabId = app.workspace.activeTab!.id;
    await show(app);
    await running(app, tabId);
    await strip().getByRole("button", { name: "Close herdr-box" }).click();
    const dialog = page.getByRole("dialog", { name: "Close herdr-box?" });
    await expect
      .element(
        dialog.getByText(
          "Detach keeps the Herdr session running on herdr-box; you can reattach later. End stops the process.",
        ),
      )
      .toBeVisible();
    await expect.element(dialog.getByRole("button", { name: "Detach" })).toHaveFocus();
    await expect
      .element(dialog.getByRole("button", { name: "End process" }))
      .toHaveClass(/tm-btn-secondary/u);
  });

  it("End process ends a multi-pane tmux session once per session key and drops it from the scan", async () => {
    const { app, inventory } = await setup();
    const jobsHost = app.hosts.getSnapshot().view.hosts.find((h) => h.label === "jobs")!;
    const jobs = attach(app, "jobs", "$0");
    await show(app, WIDE);
    await vi.waitFor(() =>
      expect(
        paneIds(app.workspace.getSnapshot().tabs.find((t) => t.id === jobs)!.root),
      ).toHaveLength(2),
    );
    await running(app, jobs);
    await strip().getByRole("button", { name: "Close jobs" }).click();
    const dialog = page.getByRole("dialog", { name: "Close jobs?" });
    await dialog.getByRole("button", { name: "End process" }).click();
    await expect.element(dialog).not.toBeInTheDocument();
    expect(tabIds(app)).toEqual([]);
    expect(fakeRuntimeControls.commands().filter((c) => c === "end $0")).toHaveLength(1);
    expect(fakeRuntimeControls.commands().filter((c) => /^detach \d+/u.test(c))).toEqual([]);
    const scan = await inventory.scan(jobsHost.id);
    expect(scan.sessions.map((s) => s.id)).not.toContain("$0");
    expect(scan.sessions.map((s) => s.id)).toEqual(["$1", "$2"]);
  });

  it.each(["verified", "attach failed", "unconfirmed"] as const)(
    "waits for a pending create before ending it (%s)",
    async (outcome) => {
      const { app, home, inventory } = await setup();
      const host = app.hosts.getSnapshot().view.hosts.find((h) => h.label === "jobs")!;
      const split = outcome === "attach failed";
      let reply: (() => void) | undefined;
      fakeRuntimeControls.holdNextCreateReply(
        new Promise<void>((resolve) => {
          reply = resolve;
        }),
      );
      if (outcome === "unconfirmed") fakeRuntimeControls.loseNextCreateReply();
      if (split) fakeRuntimeControls.failNextFirstPaneAttach();
      if (split) open(app, home, 1);
      const opened = split
        ? app.workspace.split("row", {
            kind: "runtime-new",
            hostId: host.id,
            label: host.label,
            name: "pending",
          })
        : app.newRuntimeSession(host.id, { name: "pending" });
      expect(opened.ok).toBe(true);
      const tabId = app.workspace.activeTab!.id;
      await show(app, WIDE);
      try {
        await expect
          .poll(() => fakeRuntimeControls.sessions(host.id).some((s) => s.id === "$10"))
          .toBe(true);
        app.commands.run(split ? "pane.close" : "tab.close");
        const dialog = page.getByRole("dialog");
        await dialog.getByRole("button", { name: "End process" }).click();
        expect(tabIds(app)).toEqual([tabId]);
        expect(fakeRuntimeControls.commands()).not.toContain("end $10");
        reply?.();

        await expect.element(dialog).not.toBeInTheDocument();
        const scan = await inventory.scan(host.id);
        const unconfirmed = outcome === "unconfirmed";
        expect(tabIds(app)).toEqual(unconfirmed || split ? [tabId] : []);
        const remaining = app.workspace.activeTab;
        expect(remaining && app.workspace.terminal(remaining.focused)?.spec.kind).toBe(
          split ? "local" : unconfirmed ? "runtime-new" : undefined,
        );
        expect(fakeRuntimeControls.commands().filter((c) => c === "end $10")).toHaveLength(
          unconfirmed ? 0 : 1,
        );
        expect(scan.sessions.some((s) => s.id === "$10")).toBe(unconfirmed);
        await expect
          .poll(
            () =>
              page
                .getByRole("status")
                .filter({
                  hasText: "jobs: could not confirm the session ended; the next scan decides",
                })
                .elements().length,
          )
          .toBe(unconfirmed ? 1 : 0);
      } finally {
        reply?.();
      }
    },
  );

  it("reports alreadyGone honestly while closing the tab, and keeps the tab open on failed/unconfirmed", async () => {
    const { app } = await setup();
    const jobs = attach(app, "jobs", "$0");
    await show(app);
    await running(app, jobs);

    fakeRuntimeControls.failNextEnd({ code: "unconfirmed", message: "no answer" });
    await strip().getByRole("button", { name: "Close jobs" }).click();
    await page.getByRole("dialog").getByRole("button", { name: "End process" }).click();
    await expect
      .element(
        page
          .getByRole("status")
          .filter({ hasText: "jobs: could not confirm the session ended; the next scan decides" }),
      )
      .toBeVisible();
    expect(tabIds(app)).toEqual([jobs]);

    fakeRuntimeControls.failNextEnd("alreadyGone");
    await strip().getByRole("button", { name: "Close jobs" }).click();
    await page.getByRole("dialog").getByRole("button", { name: "End process" }).click();
    await expect.element(page.getByRole("dialog")).not.toBeInTheDocument();
    expect(tabIds(app)).toEqual([]);
    await expect
      .element(
        page
          .getByRole("status")
          .filter({ hasText: "jobs: the session had already ended on the host" }),
      )
      .toBeVisible();
  });

  it("routes SSH prompts during End process and keeps the tab open when a prompt is cancelled", async () => {
    const { app, inventory } = await setup();
    await app.hosts.saveHost({ label: "ask", address: "prompt.test", tags: [] });
    const askHost = app.hosts.getSnapshot().view.hosts.find((h) => h.label === "ask")!;
    const tabId = attach(app, "ask", "$0");
    await show(app);
    // Attach prompts first: trust host key and supply password.
    await page.getByRole("button", { name: "Trust once" }).click();
    await page.getByLabelText("Password").fill("secret");
    await page.getByRole("button", { name: "Continue" }).click();
    await running(app, tabId);

    // End process prompts via promptChannel; cancelling the prompt keeps the tab open.
    await strip().getByRole("button", { name: "Close ask" }).click();
    await page.getByRole("dialog").getByRole("button", { name: "End process" }).click();
    await expect
      .element(page.getByRole("heading", { name: /New host: prompt\.test/u }))
      .toBeVisible();
    await page.getByRole("button", { name: "Cancel" }).click();
    await expect.element(page.getByRole("dialog")).not.toBeInTheDocument();
    expect(tabIds(app)).toEqual([tabId]);

    // Answering the prompt ends the session and closes the tab.
    await strip().getByRole("button", { name: "Close ask" }).click();
    await page.getByRole("dialog").getByRole("button", { name: "End process" }).click();
    await page.getByRole("button", { name: "Trust once" }).click();
    await page.getByLabelText("Password").fill("secret");
    await page.getByRole("button", { name: "Continue" }).click();
    await expect.element(page.getByRole("dialog")).not.toBeInTheDocument();
    expect(tabIds(app)).toEqual([]);
    const scan = await inventory.scan(askHost.id);
    expect(scan.sessions.map((s) => s.id)).not.toContain("$0");
  });

  it("closes an already detached runtime tab without asking", async () => {
    const { app, inventory } = await setup();
    const jobsHost = app.hosts.getSnapshot().view.hosts.find((h) => h.label === "jobs")!;
    const jobs = attach(app, "jobs", "$0");
    await show(app);
    await running(app, jobs);
    app.commands.run("tmux.detach");
    await vi.waitFor(() => expect(app.focusedDetached()).toBe(true));
    await strip().getByRole("button", { name: "Close jobs" }).click();
    expect(document.querySelector("[role=dialog]")).toBeNull();
    expect(tabIds(app)).toEqual([]);
    const scan = await inventory.scan(jobsHost.id);
    expect(scan.sessions.map((s) => s.id)).toContain("$0");
  });

  it("handles a mixed runtime + plain tab with Cancel focused, Detach keeping the session and End ending it", async () => {
    const { app, inventory } = await setup();
    const jobsHost = app.hosts.getSnapshot().view.hosts.find((h) => h.label === "jobs")!;
    const first = attach(app, "jobs", "$1");
    await show(app, WIDE);
    await running(app, first);
    app.workspace.split("row", { kind: "local", project: "home" });
    app.workspace.renameTab(first, "mix");
    await vi.waitFor(() =>
      expect(
        paneIds(app.workspace.activeTab!.root).map(
          (id) => app.workspace.terminal(id)?.getStatus().kind,
        ),
      ).toEqual(["running", "running"]),
    );

    await strip().getByRole("button", { name: "Close mix" }).click();
    const dialog = page.getByRole("dialog", { name: "Close mix?" });
    await expect.element(dialog.getByRole("button", { name: "Cancel" })).toHaveFocus();
    await expect
      .element(dialog.getByRole("button", { name: "End process" }))
      .toHaveClass(/tm-btn-secondary/u);
    await expect
      .element(
        dialog.getByText("Detach keeps the tmux session running on jobs; you can reattach later."),
      )
      .toBeVisible();
    await expect
      .element(dialog.getByText("This is a local shell. Closing the tab ends its process."))
      .toBeVisible();
    await expect.element(dialog.getByText("End process ends everything.")).toBeVisible();
    await dialog.getByRole("button", { name: "Detach" }).click();
    expect(tabIds(app)).toEqual([]);
    expect((await inventory.scan(jobsHost.id)).sessions.map((s) => s.id)).toContain("$1");

    const second = attach(app, "jobs", "$1");
    await running(app, second);
    app.workspace.split("row", { kind: "local", project: "home" });
    app.workspace.renameTab(second, "mix2");
    await vi.waitFor(() =>
      expect(
        paneIds(app.workspace.activeTab!.root).map(
          (id) => app.workspace.terminal(id)?.getStatus().kind,
        ),
      ).toEqual(["running", "running"]),
    );
    await strip().getByRole("button", { name: "Close mix2" }).click();
    await page.getByRole("dialog").getByRole("button", { name: "End process" }).click();
    await expect.element(page.getByRole("dialog")).not.toBeInTheDocument();
    expect(tabIds(app)).toEqual([]);
    expect((await inventory.scan(jobsHost.id)).sessions.map((s) => s.id)).not.toContain("$1");
  });

  it("asks before Close pane ends a live local shell, naming the pane", async () => {
    const { app, home } = await setup();
    const [a] = open(app, home, 1);
    await show(app, WIDE);
    app.splitPane("row");
    await expect.poll(() => document.querySelectorAll("[data-pane-id]").length).toBe(2);
    const tab = () => app.workspace.getSnapshot().tabs[0]!;
    const panes = () => paneIds(tab().root);
    await vi.waitFor(() =>
      expect(panes().map((id) => app.workspace.terminal(id)?.getStatus().kind)).toEqual([
        "running",
        "running",
      ]),
    );
    const focused = tab().focused;

    await strip().getByRole("button", { name: "More actions for Terminal" }).click();
    await page.getByRole("menuitem", { name: /Close pane/u }).click();
    const dialog = page.getByRole("dialog", { name: "Close the Terminal pane?" });
    await expect
      .element(dialog.getByText("This is a local shell. Closing the pane ends its process."))
      .toBeVisible();
    await dialog.getByRole("button", { name: "Cancel" }).click();
    await expect.element(dialog).not.toBeInTheDocument();
    expect(panes()).toHaveLength(2);

    app.commands.run("pane.close");
    await page.getByRole("dialog").getByRole("button", { name: "End process" }).click();
    await expect.poll(panes).toHaveLength(1);
    expect(panes()).not.toContain(focused);
    expect(tabIds(app)).toEqual([a]);
  });

  it("closes a pane whose shell ended without asking", async () => {
    const { app, home } = await setup();
    open(app, home, 1);
    await show(app, WIDE);
    app.splitPane("row");
    const tab = () => app.workspace.getSnapshot().tabs[0]!;
    const terminal = app.workspace.terminal(tab().focused)!;
    await vi.waitFor(() => expect(terminal.getStatus().kind).toBe("running"));
    terminal.type("exit 3\r");
    await vi.waitFor(() => expect(terminal.getStatus().kind).toBe("exited"));
    app.commands.run("pane.close");
    await expect.poll(() => paneIds(tab().root)).toHaveLength(1);
    expect(document.querySelector("[role=dialog]")).toBeNull();
  });

  it("drops the close question when the tab's session ends on its own, closing nothing else", async () => {
    const { app, home } = await setup();
    const [a, b] = open(app, home, 2);
    await show(app);
    await running(app, b!);
    await strip().getByRole("button", { name: "Close Terminal (2)" }).click();
    const dialog = page.getByRole("dialog", { name: "Close Terminal (2)?" });
    await expect.element(dialog).toBeVisible();
    // A clean exit closes the tab by itself.
    focusedOf(app, b!).type("exit\r");
    await expect.element(dialog).not.toBeInTheDocument();
    expect(tabIds(app)).toEqual([a]);
    expect(app.getState().closing).toBeUndefined();
  });

  it("marks a tab with a pane on a production host, with a name", async () => {
    const { app, home } = await setup();
    const [plain] = open(app, home, 1);
    const live = connect(app, "live");
    await show(app);
    await expect.element(tabEl(live)!).toHaveAccessibleDescription(PROD_LABEL);
    expect(wrap(live)!.getAttribute("data-guarded")).toBe("true");
    await expect.element(tabEl(live)!.querySelector<HTMLElement>("[data-prod]")!).toBeVisible();
    expect(tabEl(live)!.querySelector("[data-prod] .tm-pill")?.textContent).toBe("prod");
    // Any pane counts: a local split does not hide it. The tab now shows
    // under this computer, so the saved host gets an origin mark too.
    app.workspace.split("row", { kind: "local", project: "home" });
    await expect.element(tabEl(live)!).toHaveAccessibleDescription(`SSH to live ${PROD_LABEL}`);
    app.workspace.activateTab(plain!);
    await expect.poll(() => wrap(plain!)?.getAttribute("data-guarded")).toBe("false");
    expect(tabEl(plain!)!.getAttribute("aria-describedby")).toBeNull();
  });

  it("marks where a tab runs when its project does not say it", async () => {
    const { app, home } = await setup();
    const [shell] = open(app, home, 1);
    const jobs = attach(app, "jobs");
    const router = connect(app, "router");
    const web = connect(app, "web");
    await show(app);
    app.workspace.activateTab(jobs);
    await expect.element(page.getByRole("img", { name: "tmux session on jobs" })).toBeVisible();
    expect(origin(jobs)?.getAttribute("data-origin")).toBe("tmux");
    await expect.element(tabEl(jobs)!).toHaveAccessibleDescription("tmux session on jobs");
    app.workspace.activateTab(router);
    await expect.element(page.getByRole("img", { name: "Telnet to router" })).toBeVisible();
    expect(origin(router)?.getAttribute("data-origin")).toBe("remote");
    // A shell of the project's own host has none.
    app.workspace.activateTab(web);
    await expect.poll(() => tabEl(web)).not.toBeNull();
    expect(origin(web)).toBeNull();
    app.workspace.activateTab(shell!);
    await expect.poll(() => tabEl(shell!)).not.toBeNull();
    expect(origin(shell!)).toBeNull();
    // Each kind its own shape.
    app.openSerial({
      path: "/dev/ttyUSB0",
      baud: 115200,
      dataBits: 8,
      parity: "none",
      stopBits: 1,
      flow: "none",
    });
    const serial = app.workspace.activeTab!.id;
    await expect.element(page.getByRole("img", { name: "Serial port /dev/ttyUSB0" })).toBeVisible();
    expect(origin(serial)?.getAttribute("data-origin")).toBe("serial");
  });

  it("holds a plain, a tmux and a Herdr tab in one project, each marked by where it runs", async () => {
    const { app, api } = await setup();
    const web = app.hosts.getSnapshot().view.hosts.find((h) => h.label === "web")!;
    const place = { host: web.id, project: api.id, kind: "terminal" } as const;
    const [plain] = open(app, api, 1);
    app.attachRuntimeSession(
      web.id,
      { instance: fakeRuntimeControls.instance(web.id), runtimeId: "$1" },
      1700000101,
      place,
    );
    const tmux = app.workspace.activeTab!.id;
    fakeRuntimeControls.herdr(web.id, [
      { id: "t1", name: "train", space: "s1", witness: 1_700_000_000_123 },
    ]);
    app.attachRuntimeSession(
      web.id,
      { instance: "herdr:core", runtimeId: "t1" },
      1_700_000_000_123,
      place,
      { session: "train", space: "s1" },
    );
    const herdr = app.workspace.activeTab!.id;
    await show(app);
    await running(app, herdr);
    // All three are tabs of api, side by side in its strip.
    for (const id of [plain!, tmux, herdr]) {
      const tab = app.workspace.getSnapshot().tabs.find((t) => t.id === id)!;
      expect(app.tabPlace(tab)).toMatchObject({ host: web.id, project: api.id });
      expect(tabEl(id)).not.toBeNull();
    }
    expect(origin(plain!)).toBeNull();
    expect(origin(tmux)?.getAttribute("data-origin")).toBe("tmux");
    expect(origin(herdr)?.getAttribute("data-origin")).toBe("herdr");
    await expect
      .element(page.getByRole("img", { name: "Herdr session train in space s1 on web" }))
      .toBeVisible();
    app.workspace.activateTab(tmux);
    await running(app, tmux);
    await expect.element(page.getByRole("img", { name: "tmux session on web" })).toBeVisible();
  });

  it("names a restored Herdr tab's session and space as soon as its Rescan attaches", async () => {
    const { app, api } = await setup();
    const web = app.hosts.getSnapshot().view.hosts.find((h) => h.label === "web")!;
    fakeRuntimeControls.herdr(web.id, [
      { id: "t1", name: "train", space: "s1", witness: 1_700_000_000_123 },
    ]);
    // Restored, it knows only its key, and waits for the person.
    app.workspace.newTab(
      { host: web.id, project: api.id, kind: "terminal" },
      {
        kind: "runtime",
        hostId: web.id,
        label: web.label,
        key: { instance: "herdr:core", runtimeId: "t1" },
        witness: 1_700_000_000_123,
        waiting: true,
      },
    );
    const herdr = app.workspace.activeTab!.id;
    // A name the person gave: the mark describes the tab, not its title.
    app.workspace.renameTab(herdr, "build");
    await show(app);
    const terminal = focusedOf(app, herdr);
    await vi.waitFor(() => expect(terminal.getStatus()).toMatchObject({ waiting: true }));
    await expect
      .element(page.getByRole("img", { name: "Herdr session t1, space not known, on web" }))
      .toBeVisible();
    // The Rescan alone, with no other change the strip would draw.
    terminal.rescanHerdr();
    await running(app, herdr);
    await expect
      .element(page.getByRole("img", { name: "Herdr session train in space s1 on web" }))
      .toBeVisible();
    expect(origin(herdr)?.getAttribute("data-origin")).toBe("herdr");
  });

  it("marks a tab that spans two saved SSH hosts, which its place does not name", async () => {
    const { app } = await setup();
    const hostSpec = (label: string): SessionSpec => {
      const host = app.hosts.getSnapshot().view.hosts.find((h) => h.label === label);
      if (!host?.target) throw new Error(`no host ${label}`);
      return { kind: "host", hostId: host.id, label: host.label, target: host.target };
    };
    // As a snippet run on two hosts opens them: one tab, shown under Home.
    app.workspace.newTab(HOME_TERMINAL, hostSpec("web"));
    app.workspace.split("row", hostSpec("secure"));
    const both = app.workspace.activeTab!.id;
    await show(app);
    expect(app.tabPlace(app.workspace.activeTab!).host).toBeNull();
    await expect.element(page.getByRole("img", { name: "SSH to web" })).toBeVisible();
    expect(origin(both)?.getAttribute("data-origin")).toBe("remote");
    await expect.element(tabEl(both)!).toHaveAccessibleDescription("SSH to web");
  });

  it("asks before closing a serial port with Close port as the answer", async () => {
    const { app } = await setup();
    app.openSerial({
      path: "/dev/ttyUSB0",
      baud: 115200,
      dataBits: 8,
      parity: "none",
      stopBits: 1,
      flow: "none",
    });
    const port = app.workspace.activeTab!.id;
    await show(app);
    await running(app, port);
    tabEl(port)!.dispatchEvent(new MouseEvent("auxclick", { button: 1, bubbles: true }));
    const dialog = page.getByRole("dialog");
    await expect
      .element(dialog.getByText("This is a serial port. Closing the tab closes the port."))
      .toBeVisible();
    await expect
      .element(dialog.getByRole("button", { name: "End process" }))
      .not.toBeInTheDocument();
    const close = dialog.getByRole("button", { name: "Close port" });
    await expect.element(close).toHaveClass(/tm-btn-danger/u);
    await close.click();
    expect(tabIds(app)).not.toContain(port);
  });

  it("keeps a name read from the pane unfrozen when the title changes while renaming", async () => {
    const { app, home } = await setup();
    const [a] = open(app, home, 1);
    await show(app);
    await running(app, a!);
    focusedOf(app, a!).terminal.write("\u001b]0;vim notes\u0007");
    await expect.poll(tabNames).toEqual(["vim notes"]);
    tabEl(a!)!.focus();
    await userEvent.keyboard("{F2}");
    const field = page.getByRole("textbox", { name: "Tab name" });
    await expect.element(field).toHaveFocus();
    // The program renames itself while the field is open.
    focusedOf(app, a!).terminal.write("\u001b]0;less log\u0007");
    await expect.poll(() => focusedOf(app, a!).title).toBe("less log");
    await userEvent.keyboard("{Enter}");
    await expect.poll(() => tabEl(a!)).not.toBeNull();
    expect(app.workspace.getSnapshot().tabs[0]?.name).toBeUndefined();
    await expect.poll(tabNames).toEqual(["less log"]);
  });

  it("keeps a name read from the pane unfrozen when rename ends unchanged", async () => {
    const { app, home } = await setup();
    const [a] = open(app, home, 1);
    await show(app);
    tabEl(a!)!.focus();
    await userEvent.keyboard("{F2}");
    await expect.element(page.getByRole("textbox", { name: "Tab name" })).toHaveFocus();
    await userEvent.keyboard("{Enter}");
    await expect.poll(() => tabEl(a!)).not.toBeNull();
    expect(app.workspace.getSnapshot().tabs[0]?.name).toBeUndefined();
    // A program's title still names it.
    focusedOf(app, a!).terminal.write("\u001b]0;vim notes\u0007");
    await expect.poll(tabNames).toEqual(["vim notes"]);
  });

  it("clears the name when the field is emptied", async () => {
    const { app, home } = await setup();
    const [a] = open(app, home, 1);
    app.workspace.renameTab(a!, "build");
    await show(app);
    await expect.poll(tabNames).toEqual(["build"]);
    tabEl(a!)!.focus();
    await userEvent.keyboard("{F2}");
    await expect.element(page.getByRole("textbox", { name: "Tab name" })).toHaveFocus();
    await userEvent.keyboard("{Backspace}{Enter}");
    await expect.poll(tabNames).toEqual(["Terminal"]);
    expect(app.workspace.getSnapshot().tabs[0]?.name).toBeUndefined();
  });

  it("leaves a host picked when its last tab with no project closes, and New tab connects to it", async () => {
    const { app, home } = await setup();
    open(app, home, 1);
    const web = connect(app, "web");
    expect(app.tabPlace(app.workspace.activeTab!)).toMatchObject({
      host: expect.any(String),
      project: null,
    });
    await show(app);
    app.workspace.closeTab(web);
    expect(app.workspace.activeTab).toBeUndefined();
    expect(app.getState().pickedHost).toMatchObject({ label: "web" });
    await expect.poll(tabNames).toEqual([]);
    await expect.element(page.getByText("No open tabs on web")).toBeVisible();
    expect(page.getByText("No open terminals.").query()).toBeNull();

    await page.getByRole("button", { name: "New tab" }).click();
    await page.getByRole("menuitem", { name: "Login shell", exact: true }).click();
    await expect.poll(() => app.workspace.activeTab?.id).toBeDefined();
    const again = app.workspace.activeTab!;
    expect(focusedOf(app, again.id).spec).toMatchObject({ kind: "host", label: "web" });
    expect(app.getState().pickedHost).toBeUndefined();

    app.workspace.closeTab(again.id);
    await page.getByRole("button", { name: "Open terminal" }).click();
    expect(focusedOf(app, app.workspace.activeTab!.id).spec).toMatchObject({ kind: "host" });
  });
});

// The strip's button carries the label; the empty project view has its own
// "New tab" button with that text, so match the label only.
const newTabButton = () => page.getByLabelText("New tab", { exact: true });
const launcher = () => document.querySelector<HTMLElement>('[role="menu"]');
/** A launcher row's name: its label, without the reason or hint beside it. */
const rowName = (row: Element | null) =>
  row && document.getElementById(row.getAttribute("aria-labelledby") ?? "")?.textContent;
const launcherRows = () => Array.from(launcher()?.querySelectorAll('[role="menuitem"]') ?? []);
const focusedRow = () => rowName(document.activeElement);
/** What a screen reader reads after a row's name. */
const rowDescription = (row: Element) =>
  (row.getAttribute("aria-describedby") ?? "")
    .split(" ")
    .map((id) => document.getElementById(id)?.textContent)
    .join(" ");
const launcherRow = (name: string) => launcherRows().find((r) => rowName(r) === name);
async function openLauncher() {
  await newTabButton().click();
  await expect.poll(launcher).not.toBeNull();
  return launcher()!;
}

describe("New tab launcher", () => {
  it("returns focus on Escape and a noninteractive outside press", async () => {
    const { app, api } = await setup();
    open(app, api, 1);
    await show(app);
    await render(
      <div style={{ position: "fixed", bottom: 0, left: 0, zIndex: 50 }}>Outside surface</div>,
    );
    const menu = await openLauncher();
    const button = newTabButton().element().getBoundingClientRect();
    const box = menu.getBoundingClientRect();
    expect(box.top).toBeGreaterThanOrEqual(button.bottom);
    expect(box.top - button.bottom).toBeLessThan(8);
    expect(box.left).toBeLessThan(button.right);
    expect(menu.getAttribute("aria-label")).toBe("New tab on web");
    // The head names the host and the folder, and describes the menu.
    const head = document.getElementById(menu.getAttribute("aria-describedby") ?? "");
    expect(head?.textContent).toBe("web/srv/api");
    await expect.element(newTabButton()).toHaveAttribute("aria-expanded", "true");

    await userEvent.keyboard("{Escape}");
    await expect.poll(launcher).toBeNull();
    await expect.element(newTabButton()).toHaveFocus();
    await expect.element(newTabButton()).toHaveAttribute("aria-expanded", "false");

    await openLauncher();
    await page.getByText("Outside surface", { exact: true }).click();
    await expect.poll(launcher).toBeNull();
    await expect.element(newTabButton()).toHaveFocus();
    // The button closes it again too.
    await openLauncher();
    await newTabButton().click();
    await expect.poll(launcher).toBeNull();
    expect(app.workspace.getSnapshot().tabs).toHaveLength(1);
  });

  it("leaves focus with a different control pressed outside the launcher", async () => {
    const { app, home } = await setup();
    open(app, home, 1);
    await show(app);
    await render(<button type="button">Another control</button>);
    await openLauncher();
    const other = page.getByRole("button", { name: "Another control" });
    await other.click();
    await expect.poll(launcher).toBeNull();
    await expect.element(other).toHaveFocus();
  });

  it("moves over available and unavailable rows alike, and an unavailable row gives its reason", async () => {
    const { app, home } = await setup();
    open(app, home, 1);
    await show(app);
    await openLauncher();
    expect(launcherRows().map(rowName)).toEqual([
      "bash",
      "zsh",
      "fish",
      "Coding agent",
      "Web preview",
      "Host settings",
    ]);
    await expect.poll(focusedRow).toBe("bash");
    await userEvent.keyboard("{ArrowDown}{ArrowDown}{ArrowDown}");
    expect(focusedRow()).toBe("Coding agent");
    const agent = document.activeElement!;
    expect(agent.getAttribute("aria-disabled")).toBe("true");
    expect(rowDescription(agent)).toBe(NO_AGENTS);
    // Choosing it does nothing and keeps the launcher open.
    await userEvent.keyboard("{Enter}");
    expect(launcher()).not.toBeNull();
    expect(app.workspace.getSnapshot().tabs).toHaveLength(1);
    await userEvent.keyboard("{ArrowDown}");
    expect(focusedRow()).toBe("Web preview");
    expect(rowDescription(document.activeElement!)).toBe(NO_PREVIEW);
    await userEvent.keyboard("{End}");
    expect(focusedRow()).toBe("Host settings");
    await userEvent.keyboard("{ArrowDown}");
    expect(focusedRow()).toBe("bash");
    await userEvent.keyboard("{ArrowUp}");
    expect(focusedRow()).toBe("Host settings");
    await userEvent.keyboard("{Home}");
    expect(focusedRow()).toBe("bash");
  });

  it("keeps the focused action when the local shells finish loading", async () => {
    let offerShells!: (shells: LocalShellView[]) => void;
    const found = new Promise<LocalShellView[]>((resolve) => {
      offerShells = resolve;
    });
    const { app, home } = await setup({
      localShells: () => found,
      settings: fakeSettings(),
    });
    open(app, home, 1);
    await show(app);
    await openLauncher();
    await userEvent.keyboard("{End}");
    expect(focusedRow()).toBe("Host settings");

    offerShells([...FAKE_SHELLS]);
    await expect.element(page.getByRole("menuitem", { name: "zsh", exact: true })).toBeVisible();
    expect(focusedRow()).toBe("Host settings");
    await userEvent.keyboard("{Enter}");
    expect(app.settings.controller.request).toEqual({ group: "terminal" });
  });

  it("opens the picked shell for the new tab only, in the project's folder", async () => {
    const { app, home } = await setup();
    open(app, home, 1);
    await show(app);
    await openLauncher();
    await page.getByRole("menuitem", { name: "zsh", exact: true }).click();
    await expect.poll(() => app.workspace.getSnapshot().tabs).toHaveLength(2);
    await expect.poll(launcher).toBeNull();
    const picked = app.workspace.activeTab!;
    expect(app.tabPlace(picked)).toEqual({ host: null, project: "home" });
    expect(focusedOf(app, picked.id).spec).toEqual({
      kind: "local",
      project: "home",
      shell: "/bin/zsh",
    });
    await running(app, picked.id);

    // The default row starts the default shell, as before: nothing picked.
    await openLauncher();
    await page.getByRole("menuitem", { name: "bash", exact: true }).click();
    await expect.poll(() => app.workspace.getSnapshot().tabs).toHaveLength(3);
    expect(focusedOf(app, app.workspace.activeTab!.id).spec).toEqual({
      kind: "local",
      project: "home",
    });
  });

  it("marks the default shell with the word default, also on a saved host", async () => {
    const { app, home, api } = await setup();
    open(app, home, 1);
    await show(app);
    await openLauncher();
    expect(launcherRow("bash")?.textContent).toContain("default");
    expect(rowDescription(launcherRow("bash")!)).toBe("default");
    expect(launcherRow("zsh")?.textContent).not.toContain("default");
    expect(launcherRow("fish")?.textContent).not.toContain("default");
    await userEvent.keyboard("{Escape}");

    app.selectProject(api);
    await openLauncher();
    expect(launcherRows().map(rowName).slice(0, 1)).toEqual(["Login shell"]);
    expect(launcherRow("Login shell")?.textContent).toContain("default");
    await page.getByRole("menuitem", { name: "Login shell", exact: true }).click();
    const opened = app.workspace.activeTab!;
    expect(focusedOf(app, opened.id).spec).toMatchObject({
      kind: "host",
      hostId: api.host,
      project: api.id,
    });
  });

  it("disables the login shell on current connection loss and keeps Host settings available", async () => {
    const { app } = await setup({ settings: fakeSettings() });
    const vault = sharedFakeVault();
    if (!vault.unlocked()) await vault.create("correct horse");
    const secure = connect(app, "secure");
    await show(app);
    await running(app, secure);
    await openLauncher();
    const login = page.getByRole("menuitem", { name: "Login shell", exact: true });
    await expect.element(login).not.toBeDisabled();

    const terminal = focusedOf(app, secure);
    terminal.type("drop\r");
    await expect.element(login).toHaveAttribute("aria-disabled", "true");
    expect(rowDescription(login.element())).toBe("secure: the connection was lost default");
    await userEvent.keyboard("{Enter}");
    expect(tabIds(app)).toEqual([secure]);
    await page.getByRole("menuitem", { name: "Host settings", exact: true }).click();
    const host = app.hosts.getSnapshot().view.hosts.find((h) => h.label === "secure")!;
    expect(app.settings.controller.request).toEqual({ group: "terminal", host: host.id });
  });

  it("has no Open file and no Open diff row", async () => {
    const { app, home } = await setup();
    open(app, home, 1);
    await show(app);
    const menu = await openLauncher();
    const groups = Array.from(menu.querySelectorAll('[role="group"]')).map(
      (g) => document.getElementById(g.getAttribute("aria-labelledby") ?? "")?.textContent,
    );
    expect(groups).toEqual(["Terminal", "Coding agents", "Preview & settings"]);
    const text = menu.textContent ?? "";
    expect(text).not.toMatch(/open file/iu);
    expect(text).not.toMatch(/open diff/iu);
    expect(
      launcherRows()
        .map(rowName)
        .filter((n) => /file|diff/iu.test(n ?? "")),
    ).toEqual([]);
  });

  it("explains where the login shell opens for a Windows SSH project", async () => {
    const { app, api } = await setup({ projectPath: "C:\\work\\api" });
    app.selectProject(api);
    await show(app);
    await openLauncher();
    const menu = page.getByRole("menu", { name: "New tab on web" });
    await expect.element(menu).toHaveAccessibleDescription(/host's default folder/u);
    await expect.element(menu.getByRole("menuitem", { name: "Login shell" })).not.toBeDisabled();
  });

  it("disables the terminal rows with '<host> is deleted' when the host is gone", async () => {
    const { app, home } = await setup();
    open(app, home, 1);
    const web = connect(app, "web");
    await show(app);
    const saved = app.hosts.getSnapshot().view.hosts.find((h) => h.label === "web")!;
    await app.hosts.deleteHost(saved.id);
    await expect
      .poll(() => app.hosts.getSnapshot().view.hosts.some((h) => h.label === "web"))
      .toBe(false);
    app.showTab(web);
    await openLauncher();
    const login = launcherRow("Login shell")!;
    expect(login.getAttribute("aria-disabled")).toBe("true");
    expect(rowDescription(login)).toBe("web is deleted default");
    if (!(login instanceof HTMLElement)) throw new Error("no row");
    login.click();
    expect(launcher()).not.toBeNull();
    expect(app.workspace.getSnapshot().tabs).toHaveLength(2);
    // The rows that do not reach the host keep their own reasons.
    expect(rowDescription(launcherRow("Coding agent")!)).toBe(NO_AGENTS);
  });

  it("opens Settings on the Terminal group, scoped to the saved host or App for This computer", async () => {
    const { app, home, api } = await setup({ settings: fakeSettings() });
    open(app, api, 1);
    await show(app);
    await openLauncher();
    expect(launcherRow("Host settings")?.textContent).toContain("web");
    await page.getByRole("menuitem", { name: "Host settings", exact: true }).click();
    expect(app.settings.controller.request).toEqual({ group: "terminal", host: api.host });
    // The dialog itself opens on the Terminal group, in Host scope for that host.
    await expect.element(page.getByRole("dialog", { name: "Settings" })).toBeVisible();
    await expect
      .element(page.getByRole("button", { name: "Terminal", exact: true }))
      .toHaveAttribute("aria-current", "page");
    await expect.element(page.getByRole("heading", { name: "Terminal" })).toBeVisible();
    await expect.element(page.getByText("Host scope for web.", { exact: false })).toBeVisible();
    await expect
      .element(page.getByRole("button", { name: "Settings scope" }))
      .toHaveTextContent("Host: web");
    app.settings.controller.close();
    await expect.element(page.getByRole("dialog", { name: "Settings" })).not.toBeInTheDocument();

    app.selectProject(home);
    open(app, home, 1);
    await openLauncher();
    await page.getByRole("menuitem", { name: "Host settings", exact: true }).click();
    expect(app.settings.controller.request).toEqual({ group: "terminal" });
    await expect
      .element(page.getByRole("button", { name: "Settings scope" }))
      .toHaveTextContent("App: this computer and synced devices");
  });
});
