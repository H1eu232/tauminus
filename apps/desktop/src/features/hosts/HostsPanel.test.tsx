// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import "@/app/styles.css";

import { afterEach, describe, expect, it, vi } from "vitest";
import { page, userEvent } from "vitest/browser";
import { render } from "vitest-browser-react";

import { AppShell } from "@/app/shell.ts";
import { fakeSessionsOver } from "@/ipc/fake.ts";
import { fakeHosts } from "@/ipc/fake-hosts.ts";
import { type FakeLayout, fakeLayout } from "@/ipc/fake-layout.ts";
import { type FakeProjects, type FakeRepo, fakeProjects } from "@/ipc/fake-projects.ts";
import { fakeSettings } from "@/ipc/fake-settings.ts";
import { fakeVault } from "@/ipc/fake-vault.ts";
import { fakeWorkspace } from "@/ipc/fake-workspace.ts";
import type {
  ConnectionView,
  HostLinkClient,
  HostRuntimeView,
  HostView,
  LinkView,
  ProjectView,
  ProjectsClient,
  SessionClient,
  SessionInventoryClient,
  SessionInventoryView,
  SyncClient,
  SyncStatusView,
} from "@/ipc/index.ts";
import { paneIds } from "@/features/workspace/layout.ts";

import { PLACE_LABEL } from "./HostTree.tsx";
import { HostsPanel, NO_OPEN_TAB } from "./HostsPanel.tsx";

const KEPT = "tauminus.e2e.workspace";
/** A 1 px PNG. */
const PNG =
  "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNkYAAAAAYAAjCB0C8AAAAASUVORK5CYII=";
const shells: AppShell[] = [];
afterEach(() => {
  for (const made of shells.splice(0)) made.dispose();
  localStorage.removeItem(KEPT);
});

interface Setup {
  app: AppShell;
  layout: FakeLayout;
  projects: FakeProjects;
  api: ProjectView;
  web: HostView;
}

interface Options {
  layout?: FakeLayout;
  tabs?: boolean;
  /** Tags `prod` on web, which turns its guard on. */
  prod?: boolean;
  /** Replaces the projects list, such as with one that fails. */
  list?: ProjectsClient["list"];
  remove?: ProjectsClient["remove"];
  /** Wraps the sessions, such as to count the closes. */
  sessions?: (client: SessionClient) => SessionClient;
  /** Saves alpha too, which sorts before web. */
  alpha?: boolean;
  /** Optional sync client for verifying live refresh after sync. */
  sync?: SyncClient;
  /** Makes /srv/api on web a repository whose origin is `forge`. */
  repo?: Omit<FakeRepo, "host" | "root" | "branch">;
  /** What the forge sends for an owner, as the fake's `avatars`. */
  avatars?: Readonly<Record<string, string | null>>;
  /** The session inventory and the links that decide when it scans. */
  inventory?: SessionInventoryClient;
  links?: HostLinkClient;
  /** web's address, `web.test` by default. */
  address?: string;
  /** Gives the shell a settings client, so Settings can open. */
  settings?: boolean;
}

/** This computer with Home and one tab, and host web with project api. */
async function setup(options: Options = {}): Promise<Setup> {
  const hosts = fakeHosts();
  await hosts.saveHost({
    label: "web",
    address: options.address ?? "web.test",
    tags: options.prod ? ["prod"] : [],
  });
  const [saved] = await hosts.list().then((list) => list.hosts);
  if (!saved) throw new Error("no host");
  if (options.alpha) await hosts.saveHost({ label: "alpha", address: "alpha.test", tags: [] });
  const projects = fakeProjects({
    home: "/home/me",
    folders: [
      { host: null, path: "/home/me" },
      { host: saved.id, path: "/srv/api" },
    ],
    hosts: () => [saved.id],
    ...(options.repo && {
      repos: [{ host: saved.id, root: "/srv/api", branch: "main", ...options.repo }],
    }),
    ...(options.avatars && { avatars: options.avatars }),
  });
  const { added: api } = await projects.add({ host: saved.id, path: "/srv/api", name: "api" });
  const layout = options.layout ?? fakeLayout();
  const sessions = fakeSessionsOver(projects);
  const app = new AppShell({
    sessions: options.sessions ? options.sessions(sessions) : sessions,
    projects: {
      ...projects,
      ...(options.list && { list: options.list }),
      ...(options.remove && { remove: options.remove }),
    },
    hosts,
    layout,
    vault: fakeVault(),
    ...(options.inventory && { inventory: options.inventory }),
    ...(options.links && { hostLinks: options.links }),
    ...(options.sync && { sync: options.sync }),
    userAgent: "test",
    storage: localStorage,
    root: document.documentElement,
    clipboard: undefined,
    // Show repository avatars is read from the settings, on by default.
    ...((options.repo || options.settings) && { settings: fakeSettings() }),
  });
  shells.push(app);
  if (options.repo) await app.settings.load();
  await app.hosts.load();
  if (options.tabs !== false) await app.restoreWorkspace(fakeWorkspace());
  await Promise.all([app.projects.load(), app.tree.load()]);
  const web = app.hosts.getSnapshot().view.hosts.find((host) => host.label === "web");
  if (!web) throw new Error("no host");
  return { app, layout, projects, api, web };
}

async function show(app: AppShell, connected: HostView[] = []) {
  return render(
    <div style={{ width: 280, height: 700, display: "flex", flexDirection: "column" }}>
      <HostsPanel shell={app} onConnect={(host) => connected.push(host)} />
    </div>,
  );
}

/** Waits `count` animation frames. */
async function frames(count: number): Promise<void> {
  for (let left = count; left > 0; left -= 1) {
    // oxlint-disable-next-line no-await-in-loop -- one frame after another
    await new Promise((done) => requestAnimationFrame(done));
  }
}

const isWaiting = (name: string | null) =>
  name?.startsWith("Unassigned") === true || name?.startsWith("tmux session ") === true;
const item = (name: string) => page.getByRole("treeitem", { name, exact: true });
/** The link status mark of the host web. */
const webStatus = () => item("web").element().querySelector("[data-status]");
const names = () =>
  page
    .getByRole("treeitem")
    .elements()
    .map((el) => el.getAttribute("aria-label"));

/** A link status with `connection` and the runtime the check gave. */
function linkStatus(
  connection: ConnectionView,
  runtime: HostRuntimeView = { kind: "unchecked" },
): LinkView {
  return {
    kind: "status",
    connection,
    runtime,
    freshness: { kind: "live", atMs: 1 },
    runtimes: [],
    survivesLogout: "unknown",
    survivesReboot: "unknown",
  };
}

/** Links the test drives. */
class DrivenLinks implements HostLinkClient {
  readonly #watchers = new Set<(link: LinkView) => void>();
  #now: LinkView | undefined;
  subscribe(_id: string, status: (link: LinkView) => void): () => void {
    this.#watchers.add(status);
    if (this.#now) status(this.#now);
    return () => this.#watchers.delete(status);
  }
  emit(link: LinkView): void {
    this.#now = link;
    for (const watcher of this.#watchers) watcher(link);
  }
  readonly reconnected: string[] = [];
  reconnect = (id: string) => {
    this.reconnected.push(id);
    return Promise.resolve();
  };
  cancel = () => Promise.resolve();
  disable = () => Promise.resolve();
}

/** What a scan answers: these sessions, and a failure when given. */
function inventoryAnswer(sessionNames: string[], failure?: string): SessionInventoryView {
  return {
    scanning: false,
    scannedMs: sessionNames.length > 0 ? 1 : null,
    runtimes: [{ kind: "tmux", state: "running", version: "3.4", reason: null }],
    sessions: sessionNames.map((name, i) => ({
      runtime: "tmux",
      instance: "tmux:1:2",
      id: `$${i}`,
      witness: 1_700_000_000 + i,
      name,
      attached: 0,
      space: null,
      metadataUnavailable: false,
      windows: [],
      paneDirectories: [],
      placement: { kind: "unassigned", reason: "Window 0 has no working directory" },
    })),
    skipped: 0,
    unassigned: sessionNames.length,
    new: sessionNames.length,
    spaces: [],
    failure: failure === undefined ? null : { message: failure, atMs: 2 },
  };
}

/** A host whose scans end when the test says. */
class HeldInventory implements SessionInventoryClient {
  readonly calls: string[] = [];
  #open: ((answer: SessionInventoryView) => void) | undefined;
  get(): Promise<SessionInventoryView> {
    return Promise.resolve(inventoryAnswer([]));
  }
  scan(host: string): Promise<SessionInventoryView> {
    this.calls.push(host);
    return new Promise((resolve) => {
      this.#open = resolve;
    });
  }
  end(view: SessionInventoryView): void {
    this.#open?.(view);
  }
}

const rescan = () => page.getByRole("menuitem", { name: "Rescan sessions" });
const scanning = () => page.getByRole("treeitem", { name: "Scanning sessions" });

describe("HostsPanel", () => {
  it("collapses everything from the header and closes no tab", async () => {
    const { app } = await setup();
    await show(app);
    const before = app.workspace.getSnapshot().tabs.map((t) => t.id);
    await page.getByRole("button", { name: "Show tabs in Home" }).click();
    expect(names()).toEqual(["This computer", "Home", "Terminal", "web", "api"]);
    await page.getByRole("button", { name: "Collapse all hosts and projects" }).click();
    expect(names()).toEqual(["This computer", "web"]);
    expect(app.workspace.getSnapshot().tabs.map((t) => t.id)).toEqual(before);
    expect(app.workspace.activeTab?.id).toBe(before[0]);
  });

  it("expands everything from the header menu", async () => {
    const { app } = await setup();
    await show(app);
    await page.getByRole("button", { name: "More host actions" }).click();
    await page.getByRole("menuitem", { name: "Expand all" }).click();
    expect(names()).toEqual(["This computer", "Home", "Terminal", "web", "api", "New terminal"]);
  });

  it("reveals exactly the active tab's host and project", async () => {
    const { app, api } = await setup();
    // A project of This computer that stays closed.
    expect(app.newTerminalIn(api).ok).toBe(true);
    await show(app);
    await page.getByRole("button", { name: "Collapse all hosts and projects" }).click();
    await page.getByRole("button", { name: "More host actions" }).click();
    await page.getByRole("menuitem", { name: "Reveal active tab" }).click();
    expect(names()).toEqual(["This computer", "web", "api", expect.any(String)]);
    await expect.element(item("api")).toHaveAttribute("aria-expanded", "true");
    await expect.element(item("This computer")).toHaveAttribute("aria-expanded", "false");
    const row = page.getByRole("treeitem").last();
    await expect.element(row).toHaveAttribute("aria-current", "page");
  });

  it("says why Reveal active tab is unavailable with no tab open", async () => {
    const { app } = await setup({ tabs: false });
    await show(app);
    await page.getByRole("button", { name: "More host actions" }).click();
    const reveal = page.getByRole("menuitem", { name: /Reveal active tab/u });
    await expect.element(reveal).toHaveAttribute("aria-disabled", "true");
    await expect.element(reveal).toHaveAccessibleDescription(NO_OPEN_TAB);
  });

  it("opens the tree as it was left on this device", async () => {
    const layout = fakeLayout();
    const first = await setup({ layout });
    const view = await show(first.app);
    await item("This computer").click();
    await page.getByRole("button", { name: "Show tabs in api" }).click();
    await first.app.tree.settled();
    await view.unmount();
    const second = await setup({ layout });
    await show(second.app);
    expect(names()).toEqual(["This computer", "web", "api", "New terminal"]);
  });

  it("selects a project: its last tab, else marks it picked", async () => {
    const { app, api } = await setup();
    await show(app);
    const home = app.workspace.activeTab?.id;
    await item("api").click();
    expect(app.getState().pickedProject).toBe(api.id);
    // Its strip is empty: no other project's tab stays shown.
    expect(app.workspace.activeTab).toBeUndefined();
    expect(app.workspace.getSnapshot().tabs.map((t) => t.id)).toContain(home);
    await expect.element(item("api")).toHaveAttribute("aria-selected", "true");
    await expect.element(item("Home")).toHaveAttribute("aria-selected", "false");
    // A New terminal opens in the project, on its host.
    await page.getByRole("button", { name: "Show tabs in api" }).click();
    await item("New terminal").click();
    expect(app.workspace.activeTab).toMatchObject({ host: api.host, project: api.id });
    const apiTab = app.workspace.activeTab?.id;
    // Home again shows its tab; api again shows the tab it showed last.
    await item("Home").click();
    expect(app.workspace.activeTab?.id).toBe(home);
    await item("api").click();
    expect(app.workspace.activeTab?.id).toBe(apiTab);
  });

  it("drops a picked empty project for the project of the tab already shown", async () => {
    const { app, api } = await setup();
    await show(app);
    const home = app.workspace.activeTab?.id;
    await item("api").click();
    expect(app.getState().pickedProject).toBe(api.id);
    // Home holds the active tab; selecting it changes no tab but ends the pick.
    await item("Home").click();
    expect(app.workspace.activeTab?.id).toBe(home);
    expect(app.getState().pickedProject).toBeUndefined();
    await expect.element(item("Home")).toHaveAttribute("aria-selected", "true");
    await expect.element(item("api")).toHaveAttribute("aria-selected", "false");
    // The same holds for a click on the shown tab's own row.
    await item("api").click();
    await page.getByRole("button", { name: "Show tabs in Home" }).click();
    await item("Terminal").click();
    expect(app.getState().pickedProject).toBeUndefined();
    await expect.element(item("Home")).toHaveAttribute("aria-selected", "true");
  });

  it("selects Home over a connection the tree lists under its saved host", async () => {
    const { app, web } = await setup();
    const home = app.workspace.activeTab?.id;
    app.connectHost(web);
    const ssh = app.workspace.activeTab?.id;
    expect(ssh).not.toBe(home);
    await show(app);
    await item("Home").click();
    expect(app.workspace.activeTab?.id).toBe(home);
    await expect.element(item("Home")).toHaveAttribute("aria-selected", "true");
  });

  it("marks Home picked without showing a connection when Home has no tab of its own", async () => {
    const { app, web } = await setup({ tabs: false });
    app.connectHost(web);
    const ssh = app.workspace.activeTab?.id;
    expect(app.workspace.activeTab).toMatchObject({ host: null, project: "home" });
    await show(app);
    await item("Home").click();
    expect(app.workspace.activeTab).toBeUndefined();
    expect(app.workspace.getSnapshot().tabs.map((t) => t.id)).toEqual([ssh]);
    expect(app.getState().pickedProject).toBe("home");
    await expect.element(item("Home")).toHaveAttribute("aria-selected", "true");
  });

  it("narrows the hosts by search and connects the best match on Enter", async () => {
    const { app, web } = await setup();
    const connected: HostView[] = [];
    await show(app, connected);
    await userEvent.type(page.getByRole("searchbox", { name: "Search hosts" }), "web");
    await expect.poll(names).toEqual(["web", "api"]);
    await userEvent.keyboard("{Enter}");
    expect(connected.map((h) => h.id)).toEqual([web.id]);
    await userEvent.keyboard("{Escape}");
    await expect.poll(names).toEqual(["This computer", "Home", "web", "api"]);
  });

  it("connects on Enter the match of what the search holds, before the list narrows", async () => {
    const { app, web } = await setup({ alpha: true });
    const connected: HostView[] = [];
    await show(app, connected);
    const search = page.getByRole("searchbox", { name: "Search hosts" }).element();
    if (!(search instanceof HTMLInputElement)) throw new Error("no search box");
    /** Types `text` and presses Enter before the deferred search renders. */
    const typeAndEnter = async (text: string) => {
      search.focus();
      // The prototype's setter, so React sees the change as typing.
      Reflect.set(HTMLInputElement.prototype, "value", text, search);
      search.dispatchEvent(new Event("input", { bubbles: true }));
      // The urgent render runs in a microtask; the deferred one waits for a task.
      await Promise.resolve();
      expect(names()).toContain("alpha");
      search.dispatchEvent(new KeyboardEvent("keydown", { key: "Enter", bubbles: true }));
    };
    await typeAndEnter("web");
    expect(connected.map((h) => h.label)).toEqual(["web"]);
    expect(connected[0]?.id).toBe(web.id);
    // Nothing matches: Enter connects nothing, not the first host by name.
    await typeAndEnter("zzz");
    expect(connected.map((h) => h.label)).toEqual(["web"]);
    await expect.element(page.getByText("No host matches.")).toBeVisible();
  });

  it("opens New group and a group that holds no host in Host tools from the sidebar menu", async () => {
    const { app } = await setup();
    await app.hosts.saveGroup({ name: "staging", parent: null, settings: {} });
    const staging = app.hosts.getSnapshot().view.groups[0]!;
    await show(app);
    // The tree has no group heading, and no host leads to the group.
    expect(names()).not.toContain("staging");
    await page.getByRole("button", { name: "More sidebar actions" }).click();
    await page.getByRole("menuitem", { name: "Edit group staging" }).click();
    expect(app.getState().hostTools).toEqual({ host: null, edit: false, group: staging.id });
    // Host tools holds the form; this panel opens no dialog of its own.
    expect(page.getByRole("dialog").elements()).toHaveLength(0);
    app.closeHostTools();
    await page.getByRole("button", { name: "More sidebar actions" }).click();
    await page.getByRole("menuitem", { name: "New group" }).click();
    expect(app.getState().hostTools).toEqual({ host: null, edit: false, group: null });

    await app.hosts.deleteGroup(staging.id);
    await page.getByRole("button", { name: "More sidebar actions" }).click();
    await expect.element(page.getByRole("menuitem", { name: "New group" })).toBeVisible();
    await expect
      .element(page.getByRole("menuitem", { name: "Edit group staging" }))
      .not.toBeInTheDocument();
  });

  it("opens a host's group in Host tools from the host's menu", async () => {
    const { app, web } = await setup();
    await app.hosts.saveGroup({ name: "prod", parent: null, settings: {} });
    const prod = app.hosts.getSnapshot().view.groups[0]!;
    await app.hosts.saveHost({ id: web.id, label: "web", address: "web.test", group: prod.id });
    await show(app);
    await page.getByRole("button", { name: "More actions for web" }).click();
    await page.getByRole("menuitem", { name: "Edit group" }).click();
    expect(app.getState().hostTools).toEqual({ host: web.id, edit: false, group: prod.id });
    expect(page.getByRole("dialog").elements()).toHaveLength(0);
  });

  it("connects and edits a host from its menu", async () => {
    const { app, web } = await setup();
    const connected: HostView[] = [];
    await show(app, connected);
    await page.getByRole("button", { name: "More actions for web" }).click();
    await page.getByRole("menuitem", { name: "Connect" }).click();
    expect(connected.map((h) => h.id)).toEqual([web.id]);
    await page.getByRole("button", { name: "More actions for web" }).click();
    await page.getByRole("menuitem", { name: "Edit host" }).click();
    expect(app.getState().hostTools).toEqual({ host: web.id, edit: true });
  });
  it("gives focus back to what opened Add host, and to the pane only once that is gone", async () => {
    const { app } = await setup();
    await show(app);
    const focusPane = vi.spyOn(app, "focusActivePane");
    const dialog = page.getByRole("dialog", { name: "Add host" });
    // Its shortcut over a focused row of the docked tree: focus comes back to the row.
    const web = item("web");
    web.element().focus();
    await expect.element(web).toHaveFocus();
    app.addHost();
    await expect.element(dialog).toBeVisible();
    await userEvent.keyboard("{Escape}");
    await expect.element(dialog).not.toBeInTheDocument();
    await frames(2);
    await expect.element(web).toHaveFocus();
    expect(focusPane).not.toHaveBeenCalled();
    // From the palette, whose input is gone once Add host shows: the pane takes it.
    const palette = document.createElement("input");
    document.body.append(palette);
    palette.focus();
    app.addHost();
    await expect.element(dialog).toBeVisible();
    palette.remove();
    await userEvent.keyboard("{Escape}");
    await expect.element(dialog).not.toBeInTheDocument();
    await expect.poll(() => focusPane.mock.calls.length).toBe(1);
  });

  it("checks a saved host's environment in Add host, its imported ProxyCommand read-only", async () => {
    const { app } = await setup();
    const command = "cloudflared access ssh --hostname %h";
    await app.hosts.saveHost({
      label: "edge",
      address: "edge.test",
      tags: [],
      settings: { user: "ops", route: { kind: "proxyCommand", command } },
    });
    await show(app);
    await page.getByRole("button", { name: "More actions for edge" }).click();
    await page.getByRole("menuitem", { name: "Check environment…" }).click();
    const dialog = page.getByRole("dialog", { name: "Check edge" });
    await expect.element(dialog).toBeVisible();
    await expect
      .element(dialog.getByRole("textbox", { name: "Host name or IP" }))
      .toHaveValue("edge.test");
    await expect.element(dialog.getByRole("textbox", { name: "User name" })).toHaveValue("ops");
    // Advanced starts open, as the host has a route of its own.
    await expect
      .element(dialog.getByRole("button", { name: "Advanced" }))
      .toHaveAttribute("aria-expanded", "true");
    const proxy = dialog.getByRole("textbox", { name: "Proxy command" });
    await expect.element(proxy).toHaveValue(command);
    await expect.element(proxy).toHaveAttribute("readonly");
    await dialog.getByRole("button", { name: "Cancel" }).click();
    await expect.element(dialog).not.toBeInTheDocument();
  });

  it("removes a remote project without running commands on the host", async () => {
    const { app, projects, api } = await setup();
    const home = app.workspace.activeTab?.id;
    expect(app.newTerminalIn(api).ok).toBe(true);
    const remote = app.workspace.activeTab?.id;
    if (!remote) throw new Error("no remote tab");
    app.workspace.renameTab(remote, "build");
    await show(app);

    const before = projects.commandsRun();
    await page.getByRole("button", { name: "More actions for api" }).click();
    await page.getByRole("menuitem", { name: "Remove from workspace…" }).click();
    const dialog = page.getByRole("dialog", { name: "Remove api from the workspace?" });
    await expect.element(dialog).toHaveAccessibleDescription("/srv/api on web is not deleted.");
    await expect.element(dialog.getByRole("listitem")).toHaveTextContent("build");
    await dialog.getByRole("button", { name: "Remove project" }).click();
    await expect.element(item("api")).not.toBeInTheDocument();
    expect(app.workspace.getSnapshot().tabs.map((tab) => tab.id)).toEqual([home]);
    expect(projects.commandsRun()).toBe(before);
    const { added } = await projects.add({ host: api.host, path: api.path });
    expect(added.path).toBe(api.path);
  });

  it("shows a GitHub project's owner avatar and keeps the row's menu", async () => {
    const { app, projects } = await setup({
      repo: { forge: "github", owner: "octo" },
      avatars: { octo: PNG },
    });
    await show(app);
    const row = item("api");
    await expect.element(row).toBeVisible();
    await expect
      .poll(() => row.element().querySelector("[data-avatar]")?.getAttribute("data-avatar"))
      .toBe("loaded");
    expect(row.element().querySelector("img")?.getAttribute("src")).toBe(PNG);
    expect(projects.avatarRequests()).toEqual(["octo"]);
    await page.getByRole("button", { name: "More actions for api" }).click();
    await expect
      .element(page.getByRole("menuitem", { name: "Remove from workspace…" }))
      .toBeVisible();
  });

  it("drops a removed project's avatar from the store", async () => {
    const { app, api } = await setup({
      repo: { forge: "github", owner: "octo" },
      avatars: { octo: PNG },
    });
    await show(app);
    const row = item("api");
    await expect
      .poll(() => row.element().querySelector("[data-avatar]")?.getAttribute("data-avatar"))
      .toBe("loaded");
    const before = app.avatars.held();
    expect(before.images).toBe(1);
    await app.projects.remove(api.id);
    await expect.poll(() => app.avatars.held().images).toBe(0);
    expect(app.avatars.held().forges).toBe(before.forges - 1);
  });

  it("preserves project tabs when removal fails", async () => {
    const { app, api } = await setup({
      remove: () => Promise.reject(new Error("Workspace could not be saved")),
    });
    expect(app.newTerminalIn(api).ok).toBe(true);
    const before = app.workspace.getSnapshot().tabs;
    await show(app);

    await page.getByRole("button", { name: "More actions for api" }).click();
    await page.getByRole("menuitem", { name: "Remove from workspace…" }).click();
    const dialog = page.getByRole("dialog", { name: "Remove api from the workspace?" });
    await dialog.getByRole("button", { name: "Remove project" }).click();
    await expect
      .element(dialog.getByRole("alert"))
      .toHaveTextContent("Workspace could not be saved");
    expect(app.workspace.getSnapshot().tabs).toBe(before);
    await dialog.getByRole("button", { name: "Cancel" }).click();
    await expect.poll(() => document.activeElement).toBe(item("api").element());
  });

  it("says when the projects cannot be read, offers Retry and hides Add project", async () => {
    let fail = true;
    const projects = fakeProjects({ home: "/home/me" });
    const { app, api } = await setup({
      list: () => (fail ? Promise.reject(new Error("state.db is locked")) : projects.list()),
    });
    // A tab in web's project api, which the failed list does not hold.
    expect(app.newTerminalIn(api).ok).toBe(true);
    await show(app);
    await expect
      .element(page.getByRole("alert"))
      .toHaveTextContent("Projects are unavailable: state.db is locked");
    expect(names()).not.toContain("Add project");
    // No host row offers it either, also with its buttons shown.
    await item("web").first().hover();
    await expect
      .element(page.getByRole("button", { name: "Add project on web" }))
      .not.toBeInTheDocument();
    // The tab stays in reach under its host, with why.
    const missing = item(PLACE_LABEL.missing);
    await expect.element(missing).toHaveAccessibleDescription(/state\.db is locked/u);
    expect(names().slice(names().indexOf("web"))).toEqual([
      "web",
      PLACE_LABEL.missing,
      expect.any(String),
    ]);
    fail = false;
    await page.getByRole("button", { name: "Retry" }).click();
    await expect.element(page.getByRole("alert")).not.toBeInTheDocument();
    expect(app.projects.getSnapshot().status).toBe("ready");
    await expect
      .element(page.getByRole("button", { name: "Add project on web" }))
      .toBeInTheDocument();
  });

  it("shows a connection to a saved host under that host, with its prod tag", async () => {
    const { app, web } = await setup({ prod: true });
    app.connectHost(web);
    const tab = app.workspace.activeTab;
    // The tab model needs a project; Home keeps it until web has projects.
    expect(tab).toMatchObject({ host: null, project: "home" });
    await show(app);
    await page.getByRole("button", { name: "Show tabs in Home" }).click();
    expect(names()).toEqual([
      "This computer",
      "Home",
      "Terminal",
      "web",
      "api",
      PLACE_LABEL.none,
      expect.any(String),
    ]);
    const row = page.getByRole("treeitem").last();
    await expect.element(row).toHaveAttribute("aria-current", "page");
    await expect.element(item("web").getByText("prod", { exact: true })).toBeVisible();
    // Home is not the selected project: the active tab is not in it.
    await expect.element(item("Home")).toHaveAttribute("aria-selected", "false");

    await page.getByRole("button", { name: "Collapse all hosts and projects" }).click();
    await page.getByRole("button", { name: "More host actions" }).click();
    await page.getByRole("menuitem", { name: "Reveal active tab" }).click();
    expect(names()).toEqual(["This computer", "web", "api", PLACE_LABEL.none, expect.any(String)]);
    await expect.element(item("This computer")).toHaveAttribute("aria-expanded", "false");
  });

  it("clears the search to reveal a tab on a host it hides", async () => {
    const { app } = await setup();
    await show(app);
    const search = page.getByRole("searchbox", { name: "Search hosts" });
    await userEvent.type(search, "web");
    await expect.poll(names).toEqual(["web", "api"]);
    await page.getByRole("button", { name: "More host actions" }).click();
    await page.getByRole("menuitem", { name: "Reveal active tab" }).click();
    await expect.element(search).toHaveValue("");
    expect(names()).toEqual(["This computer", "Home", "Terminal", "web", "api"]);
    await expect.element(item("Terminal")).toBeInViewport();
  });

  it("closes no session when a host, a project or everything collapses", async () => {
    let closes = 0;
    const { app } = await setup({
      sessions: (client) => ({
        async open(spec, size, events) {
          const session = await client.open(spec, size, events);
          const close = session.close.bind(session);
          session.close = async () => {
            closes += 1;
            await close();
          };
          return session;
        },
      }),
    });
    const tab = app.workspace.activeTab;
    if (!tab) throw new Error("no tab");
    const terminal = app.workspace.terminal(paneIds(tab.root)[0] ?? "");
    if (!terminal) throw new Error("no terminal");
    const host = document.createElement("div");
    document.body.append(host);
    terminal.attach(host);
    await expect.poll(() => terminal.getStatus().kind).toBe("running");
    await show(app);
    await page.getByRole("button", { name: "Show tabs in Home" }).click();
    await page.getByRole("button", { name: "Hide tabs in Home" }).click();
    await item("This computer").click();
    await page.getByRole("button", { name: "Collapse all hosts and projects" }).click();
    expect(closes).toBe(0);
    expect(terminal.getStatus().kind).toBe("running");
    expect(app.workspace.getSnapshot().tabs.map((t) => t.id)).toEqual([tab.id]);
    host.remove();
  });

  it("reorders hosts and projects, keeps new hosts after This computer, and disables reorder while searching", async () => {
    const { app } = await setup({ alpha: true });
    await show(app);
    // alpha was added after web, so it sits right after This computer.
    expect(names()).toEqual(["This computer", "Home", "alpha", "Add project", "web", "api"]);

    // Alt+Down moves alpha below web, keeps focus on alpha, and announces the new position.
    item("alpha").element().focus();
    await userEvent.keyboard("{Alt>}{ArrowDown}{/Alt}");
    await expect
      .poll(names)
      .toEqual(["This computer", "Home", "web", "api", "alpha", "Add project"]);
    await expect.element(item("alpha")).toHaveFocus();
    await expect
      .element(
        page
          .getByRole("tree")
          .element()
          .parentElement?.querySelector<HTMLElement>('[aria-live="polite"]') ?? null,
      )
      .toHaveTextContent("Moved alpha to position 3 of 3");

    // Typing in search disables keyboard reorder.
    const search = page.getByRole("searchbox", { name: "Search hosts" });
    await userEvent.type(search, "a");
    await expect.poll(names).toEqual(["alpha", "Add project"]);
    item("alpha").element().focus();
    await userEvent.keyboard("{Alt>}{ArrowUp}{/Alt}");
    await userEvent.clear(search);
    await expect
      .poll(names)
      .toEqual(["This computer", "Home", "web", "api", "alpha", "Add project"]);

    // Saving a new host places it right after This computer.
    await app.hosts.saveHost({ label: "zebra", address: "zebra.test" });
    await expect
      .poll(names)
      .toEqual([
        "This computer",
        "Home",
        "zebra",
        "Add project",
        "web",
        "api",
        "alpha",
        "Add project",
      ]);
  });

  it("refreshes the sidebar project order without a restart when sync brings changes", async () => {
    let pushStatus: ((status: SyncStatusView) => void) | undefined;
    const sync: SyncClient = {
      status: async () => ({
        setup: { kind: "on", through: "folder", shown: "/sync" },
        running: false,
        last: null,
      }),
      listen: async (handler) => {
        pushStatus = handler;
      },
      create: async () => {
        throw new Error("unused");
      },
      join: async () => {
        throw new Error("unused");
      },
      now: async () => {
        throw new Error("unused");
      },
      leave: async () => {
        throw new Error("unused");
      },
      reviews: async () => ({ reviews: [], noted: 0 }),
      accept: async () => [],
      chooseFolder: async () => null,
    };

    const { app, projects, web } = await setup({ sync });
    projects.setFolder({ host: web.id, path: "/srv/ui" });
    const { added: ui } = await projects.add({ host: web.id, path: "/srv/ui", name: "ui" });
    await app.projects.load();
    await app.sync?.listen();
    await show(app);
    expect(names()).toEqual(["This computer", "Home", "web", "api", "ui"]);

    // Simulate a peer's project reorder landing in projects.json and sync reporting changed: true.
    await projects.move(ui.id, 0);
    pushStatus?.({
      setup: { kind: "on", through: "folder", shown: "/sync" },
      running: false,
      last: {
        at: 1000,
        changed: true,
        error: null,
        clashes: [],
        repairs: [],
        notices: [],
      },
    });
    await expect.poll(names).toEqual(["This computer", "Home", "web", "ui", "api"]);
  });

  it("shows a host's connection details from its menu, and follows them while open", async () => {
    const links = new DrivenLinks();
    const { app } = await setup({ links });
    await show(app);
    await page.getByRole("button", { name: "More actions for web" }).click();
    await expect
      .element(page.getByRole("menuitem", { name: "Connection details…" }))
      .toHaveAttribute("aria-disabled", "true");
    await userEvent.keyboard("{Escape}");
    links.emit(
      linkStatus({
        kind: "reconnecting",
        attempt: 3,
        retryAtMs: Date.now() + 60_000,
        reason: "The SSH link stopped answering",
        class: "timeout",
      }),
    );
    await page.getByRole("button", { name: "More actions for web" }).click();
    await page.getByRole("menuitem", { name: "Connection details…" }).click();
    const dialog = page.getByRole("dialog", { name: "Reconnect: web" });
    await expect.element(dialog.getByText(/^Reconnecting, attempt 3, next try /)).toBeVisible();
    await expect.element(dialog.getByText("Runtime not checked yet")).toBeVisible();
    links.emit(linkStatus({ kind: "connected" }, { kind: "running", version: null }));
    const live = page.getByRole("dialog", { name: "Connection: web" });
    await expect.element(live).toBeVisible();
    await expect.element(live.getByText("Live")).toBeVisible();
  });

  it("verifies a changed key from Needs attention, then reconnects the host's link", async () => {
    const links = new DrivenLinks();
    const { app } = await setup({ links, address: "changed.test" });
    await show(app);
    links.emit(
      linkStatus({
        kind: "needsAttention",
        reason: "the host key for changed.test:22 has changed",
        retryAtMs: null,
        class: "hostKey",
      }),
    );
    await page.getByRole("button", { name: "More actions for web" }).click();
    await page.getByRole("menuitem", { name: "Connection details…" }).click();
    const review = page.getByRole("dialog", { name: "Review host key: web" });
    await review.getByRole("button", { name: "Verify identity" }).click();
    // The check connects at once and shows both keys; nothing reconnects
    // until the person accepts the new one.
    await expect.element(page.getByText("Host key changed for changed.test")).toBeVisible();
    expect(links.reconnected).toEqual([]);
    await page.getByRole("button", { name: "Replace saved key and continue" }).click();
    const web = app.hosts.getSnapshot().view.hosts.find((host) => host.label === "web");
    await expect.poll(() => links.reconnected).toEqual([web?.id]);
    // The supervised link comes back, and the row says so.
    links.emit(linkStatus({ kind: "connected" }));
    await expect.element(page.getByText("Connected", { exact: true })).toBeInTheDocument();
  });

  it("opens Updates and dependencies for the host from a runtime that needs an update", async () => {
    const links = new DrivenLinks();
    const { app } = await setup({ links, settings: true });
    await show(app);
    // The shape the native link gives a Herdr core outside the supported
    // range: Connected, the issue on the runtime axis only.
    links.emit(
      linkStatus(
        { kind: "connected" },
        {
          kind: "needsUpdate",
          name: "herdr",
          version: "0.1.20",
          reason:
            "Herdr 0.1.20 needs an update. Tauminus supports Herdr core protocol generation 1, version 0.1.22 or later",
        },
      ),
    );
    await page.getByRole("button", { name: "More actions for web" }).click();
    await page.getByRole("menuitem", { name: "Connection details…" }).click();
    const dialog = page.getByRole("dialog", { name: "Update the runtime: web" });
    await dialog.getByRole("button", { name: "Open updates" }).click();
    const web = app.hosts.getSnapshot().view.hosts.find((host) => host.label === "web");
    expect(app.settings.controller.request).toEqual({ group: "updates", host: web?.id });
    await expect.element(dialog).not.toBeInTheDocument();
    expect(links.reconnected).toEqual([]);
  });

  it("edits the host from the platform requirements of an unsupported platform", async () => {
    const links = new DrivenLinks();
    const { app } = await setup({ links });
    await show(app);
    links.emit(
      linkStatus({
        kind: "needsAttention",
        reason: "This host uses a different connection protocol",
        retryAtMs: null,
        class: "unsupportedPlatform",
      }),
    );
    await page.getByRole("button", { name: "More actions for web" }).click();
    await page.getByRole("menuitem", { name: "Connection details…" }).click();
    const dialog = page.getByRole("dialog", { name: "Unsupported platform: web" });
    await dialog.getByRole("button", { name: "Show requirements" }).click();
    const requirements = dialog.getByRole("region", { name: "Platform requirements" });
    await requirements.getByRole("button", { name: "Edit host" }).click();
    // Host tools holds the host form.
    const web = app.hosts.getSnapshot().view.hosts.find((host) => host.label === "web");
    expect(app.getState().hostTools).toEqual({ host: web?.id, edit: true });
    await expect.element(dialog).not.toBeInTheDocument();
    expect(links.reconnected).toEqual([]);
  });

  describe("session scans", () => {
    it("shows Scanning sessions while a scan runs and disables Rescan with its reason", async () => {
      const links = new DrivenLinks();
      const held = new HeldInventory();
      const { app } = await setup({ inventory: held, links });
      await show(app);
      // Not connected: nothing runs and Rescan says why.
      await page.getByRole("button", { name: "More actions for web" }).click();
      await expect.element(rescan()).toHaveAttribute("aria-disabled", "true");
      await expect.element(rescan()).toHaveAccessibleDescription("Connect to this host first");
      await userEvent.keyboard("{Escape}");
      expect(held.calls).toEqual([]);

      // Connecting starts one scan, and the tree says so under the host.
      links.emit(linkStatus({ kind: "connected" }));
      await expect.element(scanning()).toBeVisible();
      expect(held.calls).toHaveLength(1);
      await page.getByRole("button", { name: "More actions for web" }).click();
      await expect.element(rescan()).toHaveAttribute("aria-disabled", "true");
      await expect
        .element(rescan())
        .toHaveAccessibleDescription("A scan of this host is already running");
      await userEvent.keyboard("{Escape}");

      held.end(inventoryAnswer(["build", "logs"]));
      await expect.element(scanning()).not.toBeInTheDocument();
      await page.getByRole("button", { name: "More actions for web" }).click();
      await expect.element(rescan()).not.toHaveAttribute("aria-disabled");
    });

    it("tells a connected host whose Herdr core needs an update from a plain connected one", async () => {
      const links = new DrivenLinks();
      const held = new HeldInventory();
      const { app } = await setup({ inventory: held, links });
      await show(app);
      links.emit(linkStatus({ kind: "connected" }, { kind: "running", version: "0.1.22" }));
      await expect.poll(() => webStatus()?.textContent).toBe("Connected");
      const reason = "Herdr 0.1.20 needs an update. Tauminus supports version 0.1.22 or later";
      links.emit(
        linkStatus(
          { kind: "connected" },
          { kind: "needsUpdate", name: "herdr", version: "0.1.20", reason },
        ),
      );
      // The connection stays Connected; the runtime axis says what to update.
      await expect.poll(() => webStatus()?.textContent).toBe(`${reason}Connected`);
      expect(webStatus()?.querySelector(".bg-warn")).not.toBeNull();
      held.end(inventoryAnswer([]));
    });

    it("explains on a connected host's row that its tmux is too old to create a session", async () => {
      const links = new DrivenLinks();
      const held = new HeldInventory();
      const { app } = await setup({ inventory: held, links });
      await show(app);
      const reason =
        "tmux 3.1c needs an update: new tmux sessions need tmux 3.2 or later. Its running sessions still open.";
      links.emit(
        linkStatus(
          { kind: "connected" },
          { kind: "needsUpdate", name: "tmux", version: "3.1c", reason },
        ),
      );
      // The connection stays Connected beside the runtime issue.
      await expect.poll(() => webStatus()?.textContent).toBe(`${reason}Connected`);
      expect(webStatus()?.querySelector(".bg-warn")).not.toBeNull();
      held.end(inventoryAnswer([]));
    });

    it("shows the cause of a failed scan with Retry and keeps the sessions it had", async () => {
      const links = new DrivenLinks();
      const held = new HeldInventory();
      const { app, web } = await setup({ inventory: held, links });
      await show(app);
      links.emit(linkStatus({ kind: "connected" }));
      held.end(inventoryAnswer(["build"]));
      await expect.poll(() => app.inventory?.state(web.id).view?.sessions.length).toBe(1);

      await page.getByRole("button", { name: "More actions for web" }).click();
      await rescan().click();
      held.end(inventoryAnswer(["build"], "The host did not answer within 15 s"));
      const failed = page.getByRole("treeitem", {
        name: "Session scan failed: The host did not answer within 15 s",
      });
      await expect.element(failed).toBeVisible();
      // The sessions of the scan before are still held.
      expect(app.inventory?.state(web.id).view?.sessions.map((s) => s.name)).toEqual(["build"]);

      await failed.getByRole("button", { name: "Retry" }).click();
      await expect.element(scanning()).toBeVisible();
      held.end(inventoryAnswer(["build", "logs"]));
      await expect.element(failed).not.toBeInTheDocument();
      expect(app.inventory?.state(web.id).view?.sessions).toHaveLength(2);
    });

    it("finding sessions adds no project to the tree", async () => {
      const links = new DrivenLinks();
      const held = new HeldInventory();
      const { app } = await setup({ inventory: held, links });
      await show(app);
      const before = names();
      const projectsBefore = app.projects.getSnapshot().projects;
      links.emit(linkStatus({ kind: "connected" }, { kind: "checkFailed", reason: "x" }));
      held.end(inventoryAnswer(["build", "logs", "notes"]));
      await expect.element(scanning()).not.toBeInTheDocument();
      // The sessions wait in the host's Unassigned list, which is no project:
      // apart from it and its rows the tree is as it was.
      await expect.element(item("Unassigned, 3 sessions")).toBeInTheDocument();
      expect(names().filter((name) => !isWaiting(name))).toEqual(before);
      expect(app.projects.getSnapshot().projects).toEqual(projectsBefore);
    });
  });
});
