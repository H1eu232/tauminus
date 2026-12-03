// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import "@/app/styles.css";

import { afterEach, describe, expect, it, vi } from "vitest";
import { userEvent } from "vitest/browser";
import { render } from "vitest-browser-react";

import { Root } from "@/app/Root.tsx";
import { AppShell } from "@/app/shell.ts";
import { fakeSessions } from "@/ipc/fake.ts";
import { fakeHosts } from "@/ipc/fake-hosts.ts";
import { fakeProjects } from "@/ipc/fake-projects.ts";
import { type FakeRecents, fakeRecents } from "@/ipc/fake-recents.ts";
import { fakeSnippets } from "@/ipc/fake-snippets.ts";
import { fakeVault } from "@/ipc/fake-vault.ts";
import { fakeWorkspace } from "@/ipc/fake-workspace.ts";
import type {
  HostsClient,
  ProjectsClient,
  SessionClient,
  TerminalSession,
  WorkspacesClient,
} from "@/ipc/index.ts";
import { HOME_TERMINAL } from "@/features/workspace/workspace.ts";

const shells: AppShell[] = [];
afterEach(() => {
  for (const made of shells.splice(0)) made.dispose();
});

function shell(
  options: {
    hosts?: HostsClient;
    projects?: ProjectsClient;
    recents?: FakeRecents;
    sessions?: SessionClient;
  } = {},
): AppShell {
  const made = new AppShell({
    sessions: options.sessions ?? fakeSessions,
    hosts: options.hosts ?? fakeHosts(),
    vault: fakeVault(),
    snippets: fakeSnippets(() => []),
    userAgent: "test",
    storage: localStorage,
    root: document.documentElement,
    clipboard: undefined,
    ...(options.projects ? { projects: options.projects } : {}),
    recents: options.recents ?? fakeRecents(),
  });
  shells.push(made);
  return made;
}

const start = () => document.querySelector('main[aria-label="Start"]');
const headings = () =>
  [...document.querySelectorAll('main[aria-label="Start"] h3')].map((h) => h.textContent);

async function settle(): Promise<void> {
  await new Promise((resolve) => setTimeout(resolve, 0));
}

describe("Start", () => {
  it("never shows at launch, and opens from the palette in place of the work area", async () => {
    const app = shell();
    await app.restoreWorkspace(fakeWorkspace());
    const view = await render(<Root shell={app} />);
    expect(start()).toBeNull();
    await userEvent.click(
      view.getByRole("banner").getByRole("button", { name: "Search commands" }),
    );
    await userEvent.keyboard("Open start screen");
    await userEvent.keyboard("{Enter}");
    await expect.element(view.getByRole("main", { name: "Start" })).toBeVisible();
    // The work area and the sidebar are behind it, hidden, not closed.
    expect(document.querySelector("[data-work-area]")?.closest("[hidden]")).not.toBeNull();
    expect(app.workspace.getSnapshot().tabs).toHaveLength(1);
  });

  it("shows the four ways in, Restore session fourth, and no statistics", async () => {
    const projects = fakeProjects({
      home: "/home/me",
      folders: [{ host: null, path: "/work/api" }],
    });
    const { added } = await projects.add({ path: "/work/api", name: "api" });
    const recents = fakeRecents({ projects: [added.id] });
    const app = shell({ projects, recents });
    await app.restoreWorkspace(fakeWorkspace());
    await app.projects.load();
    const view = await render(<Root shell={app} />);
    app.openStart();
    await expect.element(view.getByRole("button", { name: /api/u })).toBeVisible();
    expect(headings()).toEqual([
      "Open local terminal",
      "Connect host",
      "Open project",
      "Restore session",
    ]);
    expect(document.querySelectorAll('main[aria-label="Start"] section')).toHaveLength(4);
    // Orientation only: nothing on it is a count, except what a recent's path holds.
    const text = start()!.textContent.replace("/work/api", "");
    expect(text).not.toMatch(/\d/u);
  });

  it("takes the keyboard on open, and Escape hands it back to the terminal", async () => {
    const app = shell();
    await app.restoreWorkspace(fakeWorkspace());
    const view = await render(<Root shell={app} />);
    app.openStart();
    await expect.element(view.getByRole("button", { name: "Open terminal" })).toHaveFocus();
    await userEvent.keyboard("{Escape}");
    await vi.waitFor(() => expect(start()).toBeNull());
    await vi.waitFor(() => expect(document.activeElement?.closest(".xterm")).not.toBeNull());
  });

  it("Open terminal opens one local terminal and puts Start away", async () => {
    const app = shell();
    await app.restoreWorkspace(fakeWorkspace());
    const view = await render(<Root shell={app} />);
    app.openStart();
    await userEvent.click(view.getByRole("button", { name: "Open terminal" }));
    await vi.waitFor(() => expect(app.workspace.getSnapshot().tabs).toHaveLength(2));
    expect(app.workspace.focusedSpec()).toEqual({ kind: "local", project: "home" });
    await vi.waitFor(() => expect(start()).toBeNull());
  });

  it("Open terminal opens in Home even while a project tab is active", async () => {
    const projects = fakeProjects({
      home: "/home/me",
      folders: [{ host: null, path: "/work/api" }],
    });
    const { added } = await projects.add({ path: "/work/api", name: "api" });
    const app = shell({ projects });
    await app.restoreWorkspace(fakeWorkspace());
    await app.projects.load();
    app.workspace.newTab(
      { host: null, project: added.id, kind: "terminal" },
      { kind: "local", project: added.id },
    );
    const view = await render(<Root shell={app} />);
    app.openStart();
    await userEvent.click(view.getByRole("button", { name: "Open terminal" }));
    await vi.waitFor(() => expect(app.workspace.getSnapshot().tabs).toHaveLength(3));
    expect(app.workspace.focusedSpec()).toEqual({ kind: "local", project: "home" });
    expect(app.workspace.activeTab?.project).toBe("home");
  });

  it("Add host puts Start away and opens the host editor in the tree", async () => {
    const app = shell();
    await app.restoreWorkspace(fakeWorkspace());
    const view = await render(<Root shell={app} />);
    app.openStart();
    await userEvent.click(view.getByRole("button", { name: "Add host…" }));
    await vi.waitFor(() => expect(start()).toBeNull());
    expect(app.getState().addingHost).toBe(true);
  });

  it("a recent project opens that project's own tab", async () => {
    const projects = fakeProjects({
      home: "/home/me",
      folders: [{ host: null, path: "/work/api" }],
    });
    const { added } = await projects.add({ path: "/work/api", name: "api" });
    const app = shell({ projects });
    await app.restoreWorkspace(fakeWorkspace());
    await app.projects.load();
    const api = { host: null, project: added.id, kind: "terminal" } as const;
    app.workspace.newTab(api, { kind: "local", project: added.id });
    const apiTab = app.workspace.activeTab!.id;
    app.workspace.newTab(HOME_TERMINAL);
    await settle();
    const view = await render(<Root shell={app} />);
    app.openStart();
    const row = view.getByRole("list", { name: "Recent projects" }).getByRole("button");
    await expect.element(row).toHaveTextContent("api/work/api on This computer");
    await userEvent.click(row);
    expect(app.workspace.activeTab?.id).toBe(apiTab);
    expect(app.workspace.getSnapshot().tabs).toHaveLength(3);
    await vi.waitFor(() => expect(start()).toBeNull());
  });

  it("a recent project of a saved host with no open tab shows its empty strip and connects nothing", async () => {
    const hosts = fakeHosts();
    await hosts.saveHost({ label: "db", address: "prompt.test" });
    const hostId = (await hosts.list()).hosts[0]!.id;
    const projects = fakeProjects({
      home: "/home/me",
      hosts: () => [hostId],
      folders: [{ host: hostId, path: "/srv/app" }],
    });
    const { added } = await projects.add({ host: hostId, path: "/srv/app", name: "app" });
    const opened: string[] = [];
    const sessions: SessionClient = {
      async open(spec, size, events): Promise<TerminalSession> {
        opened.push(spec.kind);
        return fakeSessions.open(spec, size, events);
      },
    };
    const recents = fakeRecents({ projects: [added.id] });
    const app = shell({ hosts, projects, recents, sessions });
    await app.restoreWorkspace(fakeWorkspace());
    await app.projects.load();
    const view = await render(<Root shell={app} />);
    app.openStart();
    const row = view.getByRole("list", { name: "Recent projects" }).getByRole("button");
    await expect.element(row).toHaveTextContent("app/srv/app on db");
    await userEvent.click(row);
    await vi.waitFor(() => expect(start()).toBeNull());
    expect(app.getState().pickedProject).toBe(added.id);
    expect(app.workspace.getSnapshot().tabs).toHaveLength(1);
    await expect.element(view.getByText("No open tabs in app", { exact: true })).toBeVisible();
    // The keyboard lands on the way to open one, not on the page.
    await vi.waitFor(() => expect(document.activeElement?.textContent).toBe("Open terminal"));
    await settle();
    expect(opened.filter((kind) => kind !== "local")).toEqual([]);
  });

  it("leaves out a recent project that is gone or whose host was deleted", async () => {
    const hosts = fakeHosts();
    await hosts.saveHost({ label: "db", address: "prompt.test" });
    const hostId = (await hosts.list()).hosts[0]!.id;
    const known = [hostId];
    const projects = fakeProjects({
      home: "/home/me",
      hosts: () => known,
      folders: [
        { host: hostId, path: "/srv/app" },
        { host: null, path: "/work/api" },
      ],
    });
    const { added: remote } = await projects.add({ host: hostId, path: "/srv/app", name: "app" });
    const { added: local } = await projects.add({ path: "/work/api", name: "api" });
    const recents = fakeRecents({ projects: ["gone", remote.id, local.id] });
    const app = shell({ hosts, projects, recents });
    await app.restoreWorkspace(fakeWorkspace());
    await app.hosts.deleteHost(hostId);
    known.length = 0;
    await app.projects.load();
    const view = await render(<Root shell={app} />);
    app.openStart();
    const list = view.getByRole("list", { name: "Recent projects" });
    await expect.element(list).toBeVisible();
    expect(list.getByRole("button").elements()).toHaveLength(1);
    await expect
      .element(list.getByRole("button"))
      .toHaveTextContent("api/work/api on This computer");
  });

  it("says when the recent projects could not be read", async () => {
    const recents = fakeRecents();
    recents.fail(true);
    const app = shell({ recents });
    await app.restoreWorkspace(fakeWorkspace());
    const view = await render(<Root shell={app} />);
    app.openStart();
    await expect
      .element(view.getByText(/Recent projects could not be read: state.db is unavailable/u))
      .toBeVisible();
  });

  it("says there are no recent projects only once the lists are read", async () => {
    const projects = fakeProjects({ home: "/home/me" });
    const app = shell({ projects });
    await app.restoreWorkspace(fakeWorkspace());
    const view = await render(<Root shell={app} />);
    app.openStart();
    await expect.element(view.getByText("Open project", { exact: true })).toBeVisible();
    // The project list is still loading: nothing is claimed yet.
    expect(start()?.textContent).not.toContain("No recent projects yet.");
    await app.projects.load();
    await expect.element(view.getByText("No recent projects yet.")).toBeVisible();
  });

  it("says recent projects may be missing when the project list could not be read", async () => {
    const projects = fakeProjects({
      home: "/home/me",
      folders: [{ host: null, path: "/work/api" }],
    });
    const { added } = await projects.add({ path: "/work/api", name: "api" });
    const broken: ProjectsClient = {
      ...projects,
      list: () => Promise.reject(new Error("state.db is locked")),
    };
    const recents = fakeRecents({ projects: [added.id] });
    const app = shell({ projects: broken, recents });
    await app.restoreWorkspace(fakeWorkspace());
    await app.projects.load();
    const view = await render(<Root shell={app} />);
    app.openStart();
    await expect.element(view.getByText(/Some recent projects may be missing/u)).toBeVisible();
    expect(start()?.textContent).toContain(
      "Some recent projects may be missing: the projects could not be read: state.db is locked",
    );
    expect(start()?.textContent).not.toContain("No recent projects yet.");
  });

  it("says so, and keeps Restore available, when the only saved tab could not be read", async () => {
    const store = fakeWorkspace();
    const first = shell();
    await first.restoreWorkspace(store);
    await settle();
    let broken = true;
    const client: WorkspacesClient = {
      ...store,
      load: async () => {
        const view = await store.load();
        if (!broken) return view;
        const tabs = structuredClone(view.workspace.tabs);
        for (const tab of tabs) {
          tab.tree = {
            kind: "pane",
            launch: {
              kind: "unavailable",
              label: "This tab could not be read",
              reason: "notRestorable",
            },
          };
        }
        return {
          ...view,
          unreadableTabs: tabs.map((t) => t.id),
          workspace: { ...view.workspace, tabs },
        };
      },
    };
    const app = shell();
    await app.restoreWorkspace(client);
    const view = await render(<Root shell={app} />);
    app.openStart();
    const restore = view.getByRole("button", { name: "Restore", exact: true });
    await expect.element(restore).not.toHaveAttribute("aria-disabled");
    expect(start()?.textContent).toContain(
      "Nothing in the last workspace could be opened: 1 tab could not be read. Tabs in this window are not saved until it opens. Restore tries again.",
    );
    expect(start()?.textContent).not.toContain("already open");
    broken = false;
    await userEvent.click(restore);
    await vi.waitFor(() => expect(start()).toBeNull());
    expect(app.start.getSnapshot().restore).toEqual({ kind: "open" });
  });

  it("stays open with the message when Restore session meets an unreadable tab, and retries from there", async () => {
    const store = fakeWorkspace();
    const first = shell();
    await first.restoreWorkspace(store);
    await settle();
    let broken = true;
    const client: WorkspacesClient = {
      ...store,
      load: async () => {
        const view = await store.load();
        if (!broken) return view;
        const tabs = structuredClone(view.workspace.tabs);
        for (const tab of tabs) {
          tab.tree = {
            kind: "pane",
            launch: {
              kind: "unavailable",
              label: "This tab could not be read",
              reason: "notRestorable",
            },
          };
        }
        return {
          ...view,
          unreadableTabs: tabs.map((t) => t.id),
          workspace: { ...view.workspace, tabs },
        };
      },
    };
    // New local terminal chosen: the saved workspace is held.
    const app = shell();
    await app.restoreWorkspace(client, false);
    const view = await render(<Root shell={app} />);
    app.openStart();
    const restore = view.getByRole("button", { name: "Restore", exact: true });
    await userEvent.click(restore);
    await vi.waitFor(() => expect(app.start.getSnapshot().restore.kind).toBe("unusable"));
    // Start is still showing, says what failed, and Restore is still there.
    expect(start()).not.toBeNull();
    expect(app.start.getSnapshot().open).toBe(true);
    expect(start()?.textContent).toContain("Nothing in the last workspace could be opened");
    expect(start()?.textContent).not.toContain("already open");
    await expect.element(restore).not.toHaveAttribute("aria-disabled");
    expect(app.workspace.getSnapshot().tabs).toHaveLength(1);

    broken = false;
    await userEvent.click(restore);
    await vi.waitFor(() => expect(start()).toBeNull());
    expect(app.start.getSnapshot().restore).toEqual({ kind: "open" });
  });

  it("Restore session says why it cannot run, and opens a held workspace", async () => {
    const store = fakeWorkspace();
    const first = shell();
    await first.restoreWorkspace(store);
    first.workspace.newTab(HOME_TERMINAL);
    first.workspace.split("row");
    await settle();

    const restored = shell();
    await restored.restoreWorkspace(store);
    const view = await render(<Root shell={restored} />);
    restored.openStart();
    const button = view.getByRole("button", { name: "Restore", exact: true });
    await expect.element(button).toHaveAttribute("aria-disabled", "true");
    await expect.element(view.getByText("The last workspace is already open.")).toBeVisible();
    await view.unmount();

    const held = shell();
    await held.restoreWorkspace(store, false);
    const again = await render(<Root shell={held} />);
    held.openStart();
    const restore = again.getByRole("button", { name: "Restore", exact: true });
    await expect.element(restore).not.toHaveAttribute("aria-disabled");
    await userEvent.click(restore);
    await vi.waitFor(() => expect(held.workspace.getSnapshot().tabs).toHaveLength(2));
    await vi.waitFor(() => expect(start()).toBeNull());
    expect(held.start.getSnapshot().restore).toEqual({ kind: "open" });
  });

  it("closes no session while it shows", async () => {
    const closes: ReturnType<typeof vi.spyOn>[] = [];
    const sessions: SessionClient = {
      async open(spec, size, events) {
        const session = await fakeSessions.open(spec, size, events);
        closes.push(vi.spyOn(session, "close"));
        return session;
      },
    };
    const app = shell({ sessions });
    await app.restoreWorkspace(fakeWorkspace());
    const view = await render(<Root shell={app} />);
    const terminal = app.workspace.terminal(app.workspace.activeTab!.focused)!;
    await vi.waitFor(() => expect(terminal.getStatus().kind).toBe("running"));
    app.openStart();
    await expect.element(view.getByRole("main", { name: "Start" })).toBeVisible();
    app.closeStart();
    await vi.waitFor(() => expect(start()).toBeNull());
    expect(terminal.getStatus().kind).toBe("running");
    for (const close of closes) expect(close).not.toHaveBeenCalled();
  });

  it("gives way to another tab or a picked project, and stays for a palette that was dismissed", async () => {
    const projects = fakeProjects({
      home: "/home/me",
      folders: [{ host: null, path: "/work/api" }],
    });
    const { added } = await projects.add({ path: "/work/api", name: "api" });
    const app = shell({ projects });
    await app.restoreWorkspace(fakeWorkspace());
    await app.projects.load();
    app.openStart();
    app.setPaletteOpen(true, "projects");
    app.setPaletteOpen(false);
    expect(app.start.getSnapshot().open).toBe(true);
    app.workspace.newTab(HOME_TERMINAL);
    expect(app.start.getSnapshot().open).toBe(false);
    app.openStart();
    app.selectProject(app.projects.getSnapshot().projects.find((p) => p.id === added.id)!);
    expect(app.start.getSnapshot().open).toBe(false);
  });

  it("notes the project shown as recent, never Home, and once per change", async () => {
    const projects = fakeProjects({
      home: "/home/me",
      folders: [
        { host: null, path: "/work/api" },
        { host: null, path: "/work/web" },
      ],
    });
    const { added: api } = await projects.add({ path: "/work/api", name: "api" });
    const { added: web } = await projects.add({ path: "/work/web", name: "web" });
    const recents = fakeRecents();
    const notes = vi.spyOn(recents, "noteProject");
    const app = shell({ projects, recents });
    await app.restoreWorkspace(fakeWorkspace());
    app.workspace.newTab(
      { host: null, project: api.id, kind: "terminal" },
      { kind: "local", project: api.id },
    );
    app.workspace.newTab(
      { host: null, project: web.id, kind: "terminal" },
      { kind: "local", project: web.id },
    );
    app.workspace.newTab(HOME_TERMINAL);
    app.workspace.split("row");
    await settle();
    expect(notes.mock.calls.map(([id]) => id)).toEqual([api.id, web.id]);
    expect(await recents.projects()).toEqual([web.id, api.id]);
  });

  it("lists a project noted a moment ago even when Start opens before the write lands", async () => {
    const projects = fakeProjects({
      home: "/home/me",
      folders: [
        { host: null, path: "/work/api" },
        { host: null, path: "/work/web" },
      ],
    });
    const { added: api } = await projects.add({ path: "/work/api", name: "api" });
    const { added: web } = await projects.add({ path: "/work/web", name: "web" });
    const base = fakeRecents({ projects: [api.id] });
    // The write to state.db takes a while.
    const gate = { open: false };
    const recents: FakeRecents = {
      ...base,
      noteProject: async (project) => {
        await vi.waitFor(() => expect(gate.open).toBe(true));
        return base.noteProject(project);
      },
    };
    const app = shell({ projects, recents });
    await app.restoreWorkspace(fakeWorkspace());
    await app.projects.load();
    const view = await render(<Root shell={app} />);
    app.workspace.newTab(
      { host: null, project: web.id, kind: "terminal" },
      { kind: "local", project: web.id },
    );
    app.openStart();
    await settle();
    // The read waits for the write.
    expect(app.start.getSnapshot().recents).toEqual({ kind: "loading" });
    gate.open = true;
    await vi.waitFor(() =>
      expect(app.start.getSnapshot().recents).toEqual({ kind: "ready", ids: [web.id, api.id] }),
    );
    const rows = view.getByRole("list", { name: "Recent projects" }).getByRole("button");
    await expect.element(rows.first()).toBeVisible();
    expect(rows.elements()[0]?.textContent).toContain("web");
  });

  it("opens Start with the older list when the pending write fails", async () => {
    const projects = fakeProjects({
      home: "/home/me",
      folders: [
        { host: null, path: "/work/api" },
        { host: null, path: "/work/web" },
      ],
    });
    const { added: api } = await projects.add({ path: "/work/api", name: "api" });
    const { added: web } = await projects.add({ path: "/work/web", name: "web" });
    const recents = fakeRecents({ projects: [api.id] });
    recents.noteProject = () => Promise.reject(new Error("state.db is locked"));
    const app = shell({ projects, recents });
    await app.restoreWorkspace(fakeWorkspace());
    app.workspace.newTab(
      { host: null, project: web.id, kind: "terminal" },
      { kind: "local", project: web.id },
    );
    app.openStart();
    await vi.waitFor(() =>
      expect(app.start.getSnapshot().recents).toEqual({ kind: "ready", ids: [api.id] }),
    );
  });

  it("notes only the shown tab of a restored workspace, not each tab as it opens", async () => {
    const projects = fakeProjects({
      home: "/home/me",
      folders: [
        { host: null, path: "/work/api" },
        { host: null, path: "/work/web" },
      ],
    });
    const { added: api } = await projects.add({ path: "/work/api", name: "api" });
    const { added: web } = await projects.add({ path: "/work/web", name: "web" });
    const store = fakeWorkspace();
    const first = shell({ projects });
    await first.restoreWorkspace(store);
    first.workspace.newTab(
      { host: null, project: api.id, kind: "terminal" },
      { kind: "local", project: api.id },
    );
    const apiTab = first.workspace.activeTab!.id;
    first.workspace.newTab(
      { host: null, project: web.id, kind: "terminal" },
      { kind: "local", project: web.id },
    );
    first.workspace.activateTab(apiTab);
    await settle();

    const recents = fakeRecents();
    const notes = vi.spyOn(recents, "noteProject");
    const app = shell({ projects, recents });
    await app.restoreWorkspace(store);
    expect(notes.mock.calls.map(([id]) => id)).toEqual([api.id]);
  });
});
