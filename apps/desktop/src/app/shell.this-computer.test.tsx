// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { afterEach, describe, expect, it, vi } from "vitest";
import { render } from "vitest-browser-react";

import { statusHostOf } from "@/app/frame.ts";
import { PaneTree } from "@/features/workspace/PaneTree.tsx";
import { HOME_TERMINAL } from "@/features/workspace/workspace.ts";
import { fakeSessions, fakeSessionsOver } from "@/ipc/fake.ts";
import { fakeHosts } from "@/ipc/fake-hosts.ts";
import { type FakeProjects, fakeProjects } from "@/ipc/fake-projects.ts";
import { fakeSnippets } from "@/ipc/fake-snippets.ts";
import { fakeVault } from "@/ipc/fake-vault.ts";
import { fakeWorkspace } from "@/ipc/fake-workspace.ts";

import { filePagerCommand } from "./file-pager.ts";
import { AppShell } from "./shell.ts";

/** This computer's home folder, declared to exist. */
const HOME_FOLDER = { host: null, path: "/home/me" };

/** Where the fake workspace keeps its copy in storage. */
const KEPT = "tauminus.e2e.workspace";

const shells: AppShell[] = [];
afterEach(() => {
  for (const made of shells.splice(0)) made.dispose();
  localStorage.removeItem(KEPT);
});

function shell(hosts = fakeHosts(), projects?: FakeProjects): AppShell {
  const made = new AppShell({
    // With projects, a local shell opens only where the backend would open it.
    sessions: projects ? fakeSessionsOver(projects) : fakeSessions,
    ...(projects ? { projects } : {}),
    hosts,
    vault: fakeVault(),
    snippets: fakeSnippets(() => []),
    userAgent: "test",
    storage: localStorage,
    root: document.documentElement,
    clipboard: undefined,
  });
  shells.push(made);
  return made;
}

/** Ctrl+Shift+T, the new-local-terminal shortcut off macOS. */
function newLocalTerminalKey(app: AppShell): void {
  const key = new KeyboardEvent("keydown", {
    key: "T",
    code: "KeyT",
    ctrlKey: true,
    shiftKey: true,
    bubbles: true,
    cancelable: true,
  });
  expect(app.handleKey(key)).toBe(true);
}

/** Shows the active tab, so its panes open their sessions. */
async function show(app: AppShell) {
  const tab = app.workspace.activeTab;
  if (!tab) throw new Error("no tab");
  return render(
    <div style={{ width: 1200, height: 800 }}>
      <PaneTree workspace={app.workspace} tab={tab} broadcast={app.broadcast} />
    </div>,
  );
}

const focusedSpec = (app: AppShell) => app.workspace.focusedSpec();

/** A promise and the function that fulfils it. */
function deferred<T>(): { promise: Promise<T>; resolve: (value: T) => void } {
  let resolve: ((value: T) => void) | undefined;
  const promise = new Promise<T>((done) => {
    resolve = done;
  });
  return { promise, resolve: (value) => resolve?.(value) };
}

async function settle(): Promise<void> {
  // Saves go out once per task.
  await new Promise((resolve) => setTimeout(resolve, 0));
}

describe("This computer and the Home project", () => {
  it("a workspace without any saved host has This computer, Home and one terminal tab", async () => {
    const projects = fakeProjects({ home: "/home/me", folders: [HOME_FOLDER] });
    const app = shell(fakeHosts(), projects);
    await app.restoreWorkspace(fakeWorkspace());
    expect(app.hosts.getSnapshot().view.hosts).toEqual([]);
    const [home, ...others] = await projects.list();
    expect(others).toEqual([]);
    expect(home).toMatchObject({ host: null, name: "Home", path: "/home/me", home: true });
    // The one tab is in that project on This computer, and so is its pane,
    // which the status bar names as This computer's.
    const { tabs } = app.workspace.getSnapshot();
    expect(tabs).toHaveLength(1);
    expect(tabs[0]).toMatchObject({ host: home?.host, project: home?.id, kind: "terminal" });
    expect(focusedSpec(app)).toEqual({ kind: "local", project: home?.id });
    expect(statusHostOf(focusedSpec(app))).toEqual({ kind: "local" });
    const local = app.workspace.terminal(app.workspace.activeTab!.focused)!;
    await show(app);
    await vi.waitFor(() => expect(local.getStatus().kind).toBe("running"));
  });

  it.each([false, true])(
    "sends the file pager only while its original project pane remains selected (switch=%s)",
    async (switched) => {
      const projects = fakeProjects({
        home: "/home/me",
        folders: [HOME_FOLDER, { host: null, path: "/work/api" }],
      });
      const { added } = await projects.add({ path: "/work/api", name: "api" });
      const app = shell(fakeHosts(), projects);
      await app.projects?.load();
      expect(app.openFileInTerminal(added, "odd ' name.log").ok).toBe(true);
      const pane = app.activeController()!;
      expect(pane.spec).toMatchObject({ kind: "local", project: added.id });
      const typed = vi.spyOn(pane, "type");
      const tab = app.workspace.activeTab!;
      if (switched) app.workspace.newTab(HOME_TERMINAL);
      await render(
        <div style={{ width: 1000, height: 600 }}>
          <PaneTree workspace={app.workspace} tab={tab} broadcast={app.broadcast} />
        </div>,
      );
      await vi.waitFor(() => expect(pane.status.kind).toBe("running"));
      const pager = (await filePagerCommand(added.path, "odd ' name.log")) + "\r";
      await vi.waitFor(() =>
        expect(typed.mock.calls.map(([text]) => text)).toEqual(switched ? [] : [pager]),
      );
    },
  );

  it("Ctrl+Shift+T in a local project opens in that folder; in an SSH project it opens in Home", async () => {
    const projects = fakeProjects({
      home: "/home/me",
      folders: [HOME_FOLDER, { host: null, path: "/work/api" }],
    });
    const { added } = await projects.add({ path: "/work/api", name: "api" });
    const app = shell(fakeHosts(), projects);
    const api = { host: null, project: added.id, kind: "terminal" } as const;
    app.workspace.newTab(api, { kind: "local", project: added.id });
    newLocalTerminalKey(app);
    await vi.waitFor(() => expect(app.workspace.getSnapshot().tabs).toHaveLength(2));
    expect(app.workspace.activeTab).toMatchObject(api);
    expect(focusedSpec(app)).toEqual({ kind: "local", project: added.id });
    expect(projects.shellFolder(added.id)).toBe("/work/api");
    const shellInApi = app.workspace.terminal(app.workspace.activeTab!.focused)!;
    await show(app);
    await vi.waitFor(() => expect(shellInApi.getStatus().kind).toBe("running"));

    // The project is removed while its tab is open: the next one opens in Home.
    await projects.remove(added.id);
    newLocalTerminalKey(app);
    await vi.waitFor(() => expect(app.workspace.getSnapshot().tabs).toHaveLength(3));
    expect(app.workspace.activeTab).toMatchObject(HOME_TERMINAL);
    expect(focusedSpec(app)).toEqual({ kind: "local", project: "home" });

    app.workspace.newTab(
      { host: "web", project: "site", kind: "terminal" },
      {
        kind: "host",
        hostId: "web",
        label: "web",
        target: {
          destination: { user: "me", host: "web.test", port: 22 },
          route: { kind: "direct" },
        },
      },
    );
    newLocalTerminalKey(app);
    await vi.waitFor(() => expect(app.workspace.getSnapshot().tabs).toHaveLength(5));
    expect(app.workspace.activeTab).toMatchObject(HOME_TERMINAL);
    expect(focusedSpec(app)).toEqual({ kind: "local", project: "home" });
  });

  it("a new local terminal opens in the tab that is active once the project list is in", async () => {
    const projects = fakeProjects({
      home: "/home/me",
      folders: [HOME_FOLDER, { host: null, path: "/work/api" }, { host: null, path: "/work/web" }],
    });
    const api = (await projects.add({ path: "/work/api", name: "api" })).added.id;
    const web = (await projects.add({ path: "/work/web", name: "web" })).added.id;
    const app = shell(fakeHosts(), projects);
    app.workspace.newTab({ host: null, project: web, kind: "terminal" });
    const webTab = app.workspace.activeTab!.id;
    app.workspace.newTab({ host: null, project: api, kind: "terminal" });

    // The list answers only after another tab became active.
    const listed = await projects.list();
    const late = deferred<typeof listed>();
    vi.spyOn(projects, "list").mockReturnValueOnce(late.promise);
    const opening = app.newLocalTerminal();
    app.workspace.activateTab(webTab);
    late.resolve(listed);
    await expect(opening).resolves.toEqual({ ok: true });
    expect(app.workspace.activeTab).toMatchObject({ host: null, project: web });
    expect(focusedSpec(app)).toEqual({ kind: "local", project: web });
  });

  it("a local shell the backend refuses shows the reason in its pane", async () => {
    const projects = fakeProjects({
      home: "/home/me",
      folders: [HOME_FOLDER, { host: null, path: "/work/api" }],
    });
    const { added } = await projects.add({ path: "/work/api", name: "api" });
    projects.removeFolder(null, "/work/api");
    const app = shell(fakeHosts(), projects);
    app.workspace.newTab(
      { host: null, project: added.id, kind: "terminal" },
      { kind: "local", project: added.id },
    );
    const pane = app.workspace.terminal(app.workspace.activeTab!.focused)!;
    const view = await show(app);
    await vi.waitFor(() => expect(pane.getStatus().kind).toBe("failed"));
    expect(view.container.textContent).toContain(
      "Could not start the shell: path: the folder does not exist",
    );

    // A project that is gone, and one of a saved host, are refused too.
    expect(() => projects.shellFolder("gone")).toThrow("no project gone");
    const web = fakeProjects({ hosts: () => ["web"], folders: [{ host: "web", path: "/srv" }] });
    const site = (await web.add({ host: "web", path: "/srv" })).added.id;
    expect(() => web.shellFolder(site)).toThrow(`project ${site} is not on This computer`);
  });

  it("every tab in the store has a host, a project and a kind; a tab without them fails to load with an error entry", async () => {
    const pane = { kind: "pane", launch: { kind: "local" } };
    localStorage.setItem(
      KEPT,
      JSON.stringify({
        tabs: [
          {
            id: "good",
            title: "api",
            hostId: null,
            projectId: "api",
            kind: "terminal",
            tree: pane,
          },
          { id: "loose", title: "old", hostId: null, kind: "terminal", tree: pane },
          { id: "kindless", title: "old", hostId: null, projectId: "home", tree: pane },
        ],
        activeTab: "good",
        selections: [],
      }),
    );
    const store = fakeWorkspace({ storage: localStorage });
    const app = shell();
    await app.restoreWorkspace(store);
    const { tabs } = app.workspace.getSnapshot();
    expect(tabs).toHaveLength(1);
    expect(tabs[0]).toMatchObject({ host: null, project: "api", kind: "terminal" });
    expect(focusedSpec(app)).toEqual({ kind: "local", project: "api" });
    expect(app.hosts.getSnapshot().notice).toBe(
      "Restored tabs: 2 tabs did not load and are kept as saved",
    );

    // Saving goes on: a new tab is saved, and the tabs that did not load
    // keep their rows after it.
    newLocalTerminalKey(app);
    await settle();
    expect(store.saved?.tabs.map((t) => [t.id, t.projectId, t.kind])).toEqual([
      [tabs[0]?.id, "api", "terminal"],
      [app.workspace.activeTab?.id, "api", "terminal"],
      ["loose", undefined, "terminal"],
      ["kindless", "home", undefined],
    ]);

    // The next launch reports them again and restores the new tab.
    const later = shell();
    await later.restoreWorkspace(fakeWorkspace({ storage: localStorage }));
    expect(later.workspace.getSnapshot().tabs.map((t) => t.project)).toEqual(["api", "api"]);
    expect(later.hosts.getSnapshot().notice).toBe(
      "Restored tabs: 2 tabs did not load and are kept as saved",
    );

    // A workspace that loads whole is saved with every tab placed.
    localStorage.removeItem(KEPT);
    const fresh = fakeWorkspace();
    const next = shell();
    await next.restoreWorkspace(fresh);
    newLocalTerminalKey(next);
    await settle();
    expect(
      fresh.saved?.tabs.map(({ hostId, projectId, kind }) => ({ hostId, projectId, kind })),
    ).toEqual([
      { hostId: null, projectId: "home", kind: "terminal" },
      { hostId: null, projectId: "home", kind: "terminal" },
    ]);
  });

  it("says which tabs that did not load are kept, and saves nothing while the store would drop one", async () => {
    const pane = { kind: "pane", launch: { kind: "local" } };
    localStorage.setItem(
      KEPT,
      JSON.stringify({
        tabs: [
          {
            id: "good",
            title: "api",
            hostId: null,
            projectId: "api",
            kind: "terminal",
            tree: pane,
          },
          { id: "kindless", title: "old", hostId: null, projectId: "home", tree: pane },
          { id: "blank", title: "old", hostId: null, projectId: "api", kind: " ", tree: pane },
          { id: "empty", title: "old", hostId: null, projectId: "api", kind: "", tree: pane },
        ],
        activeTab: "good",
        selections: [],
      }),
    );
    const store = fakeWorkspace({ storage: localStorage });
    const loaded = await store.load();
    expect(loaded.failedTabs.map(({ id, kept }) => [id, kept])).toEqual([
      ["kindless", true],
      ["blank", false],
      ["empty", false],
    ]);
    const before = structuredClone(store.saved);
    const app = shell();
    await app.restoreWorkspace(store);
    expect(app.hosts.getSnapshot().notice).toBe(
      "Restored tabs: 1 tab did not load and is kept as saved; " +
        "2 tabs could not be kept by the store and stay as saved. " +
        "Tabs in this window are not saved, so the kept ones stay as they are",
    );
    // The next save would drop the two rows the store refuses, so none is made.
    newLocalTerminalKey(app);
    await settle();
    expect(store.saves).toBe(0);
    expect(store.saved).toEqual(before);
    expect(store.saved?.tabs.map((t) => t.id)).toEqual(["good", "kindless", "blank", "empty"]);
  });

  it("a Home tab on a saved host with an unreadable tree fails once and saving goes on", async () => {
    const pane = { kind: "pane", launch: { kind: "local" } };
    localStorage.setItem(
      KEPT,
      JSON.stringify({
        tabs: [
          {
            id: "good",
            title: "api",
            hostId: null,
            projectId: "api",
            kind: "terminal",
            tree: pane,
          },
          {
            id: "home-on-web",
            title: "old",
            hostId: "web",
            projectId: "home",
            kind: "terminal",
            tree: "not a tree",
          },
        ],
        activeTab: "good",
        selections: [],
      }),
    );
    const store = fakeWorkspace({ storage: localStorage });
    const loaded = await store.load();
    expect(loaded.unreadableTabs).toEqual([]);
    expect(loaded.failedTabs.map(({ id, kept }) => [id, kept])).toEqual([["home-on-web", true]]);
    const app = shell();
    await app.restoreWorkspace(store);
    expect(app.hosts.getSnapshot().notice).toBe(
      "Restored tabs: 1 tab did not load and is kept as saved",
    );

    // Saving stays on: a change to the healthy tab lands, and the failed tab
    // keeps its row and its raw tree.
    newLocalTerminalKey(app);
    await settle();
    const saved = store.saved?.tabs ?? [];
    expect(saved.map((t) => t.id)).toEqual([
      app.workspace.getSnapshot().tabs[0]?.id,
      app.workspace.activeTab?.id,
      "home-on-web",
    ]);
    expect(saved[2]?.tree).toBe("not a tree");
  });

  it("a loaded tab whose tree does not read opens no placeholder and turns saving off", async () => {
    localStorage.setItem(
      KEPT,
      JSON.stringify({
        tabs: [
          { id: "odd", title: "api", hostId: null, projectId: "api", kind: "terminal", tree: 7 },
        ],
        activeTab: "odd",
        selections: [],
      }),
    );
    const store = fakeWorkspace({ storage: localStorage });
    const app = shell();
    await app.restoreWorkspace(store);
    // Nothing usable opened: the placeholder gives way to a terminal, and
    // Start says the workspace was not opened, with Restore to try again.
    expect(focusedSpec(app)).toEqual({ kind: "local", project: "home" });
    expect(app.start.getSnapshot().restore.kind).toBe("unusable");
    expect(app.hosts.getSnapshot().notice).toMatch(
      /^Restored tabs: 1 tab could not be read\. .*not saved/u,
    );
    const saves = store.saves;
    newLocalTerminalKey(app);
    await settle();
    expect(store.saves).toBe(saves);
  });

  it("This computer has no reconnect, disable or delete command", async () => {
    const hosts = fakeHosts();
    await hosts.saveHost({ label: "router", address: "10.0.0.1", protocol: "telnet" });
    const app = shell(hosts);
    await app.restoreWorkspace(fakeWorkspace());
    // Delete and disable act on a row of the hosts list. Only the saved host
    // has one; This computer is no record.
    const rows = app.hosts.getSnapshot().view.hosts;
    expect(rows.map((h) => h.label)).toEqual(["router"]);

    // A lost Telnet link offers a retry; This computer's shell ends.
    app.connectHost(rows[0]!);
    const remote = app.workspace.terminal(app.workspace.activeTab!.focused)!;
    await show(app);
    await vi.waitFor(() => expect(remote.getStatus().kind).toBe("running"));
    remote.type("drop\r");
    await vi.waitFor(() => expect(remote.getStatus().kind).toBe("failed"));

    await app.newLocalTerminal();
    const local = app.workspace.terminal(app.workspace.activeTab!.focused)!;
    expect(local.spec).toEqual({ kind: "local", project: "home" });
    const view = await show(app);
    await vi.waitFor(() => expect(local.getStatus().kind).toBe("running"));
    local.type("drop\r");
    await vi.waitFor(() => expect(local.getStatus().kind).toBe("exited"));
    expect(view.container.textContent).toContain("Process exited");
    expect(
      [...view.container.querySelectorAll("button")].filter((b) =>
        /reconnect|retry|try again/iu.test(b.textContent ?? ""),
      ),
    ).toEqual([]);
  });

  it("the 65th open returns a reason and says it", async () => {
    const app = shell();
    const toasts: string[] = [];
    app.onToast((message) => toasts.push(message));
    const opens = Array.from({ length: 64 }, () => app.newLocalTerminal());
    expect(await Promise.all(opens)).toEqual(opens.map(() => ({ ok: true })));
    const reason = "At most 64 terminals can be open at once";
    await expect(app.newLocalTerminal()).resolves.toEqual({ ok: false, reason });
    expect(toasts).toEqual([reason]);
    expect(app.workspace.paneCount).toBe(64);

    // The split shortcut at the limit says why too.
    expect(app.commands.run("pane.splitRight")).toEqual({ status: "ran" });
    expect(toasts).toEqual([reason, reason]);
  });

  it("a split in a full tab says why", () => {
    const app = shell();
    app.workspace.newTab(HOME_TERMINAL, { kind: "local", project: "home" });
    for (let i = 1; i < 16; i += 1)
      expect(app.splitPane(i % 2 ? "row" : "column")).toEqual({ ok: true });
    app.commands.run("pane.splitDown");
    // No view listens yet: the toast keeps the message for the first one.
    const toasts: string[] = [];
    app.onToast((message) => toasts.push(message));
    expect(toasts).toEqual(["A tab holds at most 16 panes"]);
    expect(app.workspace.paneCount).toBe(16);
  });
});
