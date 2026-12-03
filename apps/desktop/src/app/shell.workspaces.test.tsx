// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { afterEach, describe, expect, it } from "vitest";

import { HOME_TERMINAL, MAX_PANES } from "@/features/workspace/workspace.ts";
import { restoreNote, restoreUnavailable } from "@/features/start/start-store.ts";
import { fakeSessions } from "@/ipc/fake.ts";
import { fakeHosts } from "@/ipc/fake-hosts.ts";
import { fakeSnippets } from "@/ipc/fake-snippets.ts";
import { fakeSync } from "@/ipc/fake-sync.ts";
import { fakeVault } from "@/ipc/fake-vault.ts";
import { fakeWorkspace } from "@/ipc/fake-workspace.ts";
import type { WorkspacesClient } from "@/ipc/index.ts";

import { AppShell } from "./shell.ts";

const shells: AppShell[] = [];
afterEach(() => {
  for (const made of shells.splice(0)) made.dispose();
});

function shell(hosts = fakeHosts()): AppShell {
  const made = new AppShell({
    sessions: fakeSessions,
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

async function settle(): Promise<void> {
  // Saves go out once per task.
  await new Promise((resolve) => setTimeout(resolve, 0));
}

/** A store whose tabs read as the placeholder the loader supplies, until `repair()`. */
function tornStore(
  store: WorkspacesClient,
  torn: (tabId: string, index: number) => boolean,
): { client: WorkspacesClient; repair: () => void } {
  let broken = true;
  const client: WorkspacesClient = {
    ...store,
    load: async () => {
      const view = await store.load();
      if (!broken) return view;
      const unreadableTabs: string[] = [];
      const tabs = view.workspace.tabs.map((tab, index) => {
        if (!torn(tab.id, index)) return tab;
        unreadableTabs.push(tab.id);
        return {
          ...tab,
          tree: {
            kind: "pane" as const,
            launch: {
              kind: "unavailable" as const,
              label: "This tab could not be read",
              reason: "notRestorable" as const,
            },
          },
        };
      });
      return { ...view, workspace: { ...view.workspace, tabs }, unreadableTabs };
    },
  };
  return {
    client,
    repair: () => {
      broken = false;
    },
  };
}

/** A saved tab row as the store holds it, with the kind a test gives it. */
function row(id: string, kind: string | null) {
  return {
    id,
    title: "",
    hostId: null,
    projectId: "api",
    kind,
    tree: { kind: "pane", launch: { kind: "local" } },
  };
}

describe("AppShell restore outcome", () => {
  it("opens a Home terminal and keeps Restore available when the only saved tab is unreadable", async () => {
    const store = fakeWorkspace();
    const first = shell();
    await first.restoreWorkspace(store);
    await settle();
    const kept = structuredClone(store.saved);
    const saves = store.saves;
    const { client, repair } = tornStore(store, () => true);

    const fresh = shell();
    await fresh.restoreWorkspace(client);
    // Start does not say the workspace is open: nothing usable opened.
    const state = fresh.start.getSnapshot().restore;
    expect(state.kind).toBe("unusable");
    expect(restoreUnavailable(state)).toBeUndefined();
    expect(restoreNote(state)).toMatch(
      /Nothing in the last workspace could be opened: 1 tab could not be read/u,
    );
    // The window is a usable terminal, not a placeholder pane.
    expect(fresh.workspace.getSnapshot().tabs).toHaveLength(1);
    expect(fresh.workspace.focusedSpec()).toEqual({ kind: "local", project: "home" });
    // The saved copy is untouched, and nothing in this window overwrites it.
    fresh.workspace.newTab(HOME_TERMINAL);
    await settle();
    expect(store.saves).toBe(saves);
    expect(store.saved).toEqual(kept);

    // The data reads once repaired, and the same button opens it.
    repair();
    await fresh.restoreSession();
    expect(fresh.start.getSnapshot().restore).toEqual({ kind: "open" });
    expect(fresh.workspace.focusedSpec()).toEqual({ kind: "local", project: "home" });
    await settle();
    expect(store.saves).toBeGreaterThan(saves);
  });

  it("saves nothing while every saved tab fails to load, and keeps the rejected row until a restore works", async () => {
    // One row the store would refuse (an empty kind), one it would not load.
    localStorage.setItem(
      "tauminus.e2e.workspace",
      JSON.stringify({
        tabs: [row("empty-kind", ""), row("no-kind", null)],
        activeTab: "empty-kind",
        selections: [],
      }),
    );
    try {
      const store = fakeWorkspace({ storage: localStorage });
      const kept = structuredClone(store.saved);
      expect(kept?.tabs.map((t) => t.id)).toEqual(["empty-kind", "no-kind"]);
      let repaired: WorkspacesClient | undefined;
      let reachable = true;
      const client: WorkspacesClient = {
        ...store,
        load: () => {
          if (!reachable) return Promise.reject(new Error("state.db is locked"));
          return (repaired ?? store).load();
        },
      };

      const app = shell();
      await app.restoreWorkspace(client);
      expect(app.start.getSnapshot().restore.kind).toBe("unusable");
      expect(app.workspace.getSnapshot().tabs).toHaveLength(1);
      // The fallback terminal is not saved, and work in this window is not either.
      await settle();
      expect(store.saves).toBe(0);
      app.workspace.newTab(HOME_TERMINAL);
      await settle();
      expect(store.saves).toBe(0);
      expect(store.saved).toEqual(kept);

      // A retry that cannot read the store changes nothing either.
      reachable = false;
      await app.restoreSession();
      expect(app.start.getSnapshot().restore.kind).toBe("failed");
      app.workspace.newTab(HOME_TERMINAL);
      await settle();
      expect(store.saves).toBe(0);
      expect(store.saved).toEqual(kept);

      // Saving starts once a restore works.
      const good = fakeWorkspace();
      const other = shell();
      await other.restoreWorkspace(good);
      other.workspace.newTab(HOME_TERMINAL);
      await settle();
      repaired = good;
      reachable = true;
      await app.restoreSession();
      expect(app.start.getSnapshot().restore).toEqual({ kind: "open" });
      await settle();
      expect(store.saves).toBeGreaterThan(0);
    } finally {
      localStorage.removeItem("tauminus.e2e.workspace");
    }
  });

  it("does not save before the outcome is known when launch chose a terminal and the tabs fail to load", async () => {
    localStorage.setItem(
      "tauminus.e2e.workspace",
      JSON.stringify({
        tabs: [
          {
            id: "empty-kind",
            title: "",
            hostId: null,
            projectId: "api",
            kind: "",
            tree: { kind: "pane", launch: { kind: "local" } },
          },
        ],
        activeTab: "empty-kind",
        selections: [],
      }),
    );
    try {
      const store = fakeWorkspace({ storage: localStorage });
      const kept = structuredClone(store.saved);
      const app = shell();
      await app.restoreWorkspace(store, false);
      await app.restoreSession();
      expect(app.start.getSnapshot().restore.kind).toBe("unusable");
      app.workspace.newTab(HOME_TERMINAL);
      await settle();
      expect(store.saves).toBe(0);
      expect(store.saved).toEqual(kept);
    } finally {
      localStorage.removeItem("tauminus.e2e.workspace");
    }
  });

  it("keeps trying while the workspace stays unreadable, without piling up terminals", async () => {
    const store = fakeWorkspace();
    const first = shell();
    await first.restoreWorkspace(store);
    await settle();
    const { client } = tornStore(store, () => true);

    const fresh = shell();
    await fresh.restoreWorkspace(client);
    await fresh.restoreSession();
    await fresh.restoreSession();
    expect(fresh.start.getSnapshot().restore.kind).toBe("unusable");
    expect(fresh.workspace.getSnapshot().tabs).toHaveLength(1);
  });

  it("says it opened part of the workspace when one of several tabs is unreadable", async () => {
    const store = fakeWorkspace();
    const first = shell();
    await first.restoreWorkspace(store);
    first.workspace.newTab(HOME_TERMINAL);
    first.workspace.newTab(HOME_TERMINAL);
    await settle();
    const kept = structuredClone(store.saved);
    const saves = store.saves;
    const { client } = tornStore(store, (_id, index) => index === 1);

    const fresh = shell();
    await fresh.restoreWorkspace(client);
    const state = fresh.start.getSnapshot().restore;
    expect(state.kind).toBe("partial");
    // The rest is open (3 saved tabs, one of them the unreadable placeholder),
    // the missing tab is named, and Restore would only duplicate.
    expect(fresh.workspace.getSnapshot().tabs).toHaveLength(3);
    expect(restoreUnavailable(state)).toMatch(
      /Part of the last workspace is open: 1 tab could not be read/u,
    );
    fresh.workspace.newTab(HOME_TERMINAL);
    await settle();
    expect(store.saves).toBe(saves);
    expect(store.saved).toEqual(kept);
  });

  it("holds the same outcome when launch opened a terminal and Restore session meets an unreadable tab", async () => {
    const store = fakeWorkspace();
    const first = shell();
    await first.restoreWorkspace(store);
    await settle();
    const kept = structuredClone(store.saved);
    const { client, repair } = tornStore(store, () => true);

    const fresh = shell();
    await fresh.restoreWorkspace(client, false);
    expect(fresh.start.getSnapshot().restore).toEqual({ kind: "held" });
    await fresh.restoreSession();
    expect(fresh.start.getSnapshot().restore.kind).toBe("unusable");
    // Start stays up to say so, and one terminal is open.
    expect(fresh.start.getSnapshot().open).toBe(false);
    expect(fresh.workspace.getSnapshot().tabs).toHaveLength(1);
    expect(store.saved).toEqual(kept);

    repair();
    await fresh.restoreSession();
    expect(fresh.start.getSnapshot().restore).toEqual({ kind: "open" });
    expect(fresh.workspace.getSnapshot().tabs).toHaveLength(1);
  });

  it("keeps Restore available when the saved workspace could not be read, and retries", async () => {
    const store = fakeWorkspace();
    const first = shell();
    await first.restoreWorkspace(store);
    first.workspace.newTab(HOME_TERMINAL);
    await settle();
    let readable = false;
    const client: WorkspacesClient = {
      ...store,
      load: () => (readable ? store.load() : Promise.reject(new Error("state.db is locked"))),
    };

    const fresh = shell();
    await fresh.restoreWorkspace(client);
    const state = fresh.start.getSnapshot().restore;
    expect(state).toEqual({ kind: "failed", message: "state.db is locked" });
    expect(restoreUnavailable(state)).toBeUndefined();
    expect(restoreNote(state)).toMatch(
      /could not be read: state.db is locked\. Restore tries again/u,
    );

    // Still locked: it says so again and opens nothing more.
    await fresh.restoreSession();
    expect(fresh.start.getSnapshot().restore.kind).toBe("failed");
    expect(fresh.workspace.getSnapshot().tabs).toHaveLength(1);

    readable = true;
    await fresh.restoreSession();
    expect(fresh.start.getSnapshot().restore).toEqual({ kind: "open" });
    expect(fresh.workspace.getSnapshot().tabs).toHaveLength(2);
  });
});

describe("AppShell workspaces", () => {
  it("restores the tabs it saved, and keeps no typed-in endpoint", async () => {
    const hosts = fakeHosts();
    await hosts.saveHost({ label: "db", address: "prompt.test" });
    const store = fakeWorkspace();
    const app = shell(hosts);
    await app.restoreWorkspace(store);
    // Nothing kept: one local tab.
    expect(app.workspace.getSnapshot().tabs).toHaveLength(1);
    const db = app.hosts.getSnapshot().view.hosts[0]!;
    app.workspace.newTab(HOME_TERMINAL, {
      kind: "host",
      hostId: db.id,
      label: db.label,
      target: db.target!,
    });
    app.workspace.split("row", {
      kind: "ssh",
      target: {
        destination: { user: "me", host: "inner", port: 22 },
        route: { kind: "proxyCommand", command: "nc %h %p" },
      },
    });
    await settle();
    const saved = JSON.stringify(store.saved);
    expect(saved).not.toContain("nc %h");
    expect(saved).not.toContain("inner");

    const fresh = shell(hosts);
    await fresh.restoreWorkspace(store);
    const { tabs, activeTabId } = fresh.workspace.getSnapshot();
    expect(tabs).toHaveLength(2);
    expect(activeTabId).toBe(tabs[1]!.id);
    expect(fresh.workspace.templates()[1]).toMatchObject({
      kind: "split",
      children: [
        { spec: { kind: "host", hostId: db.id } },
        {
          spec: {
            kind: "unavailable",
            saved: { kind: "unavailable", reason: "connectionNotSaved" },
          },
        },
      ],
    });
  });

  it("keeps a renamed tab's name and the tab order across a restart", async () => {
    const store = fakeWorkspace();
    const app = shell();
    await app.restoreWorkspace(store);
    const first = app.workspace.getSnapshot().tabs[0]!.id;
    app.workspace.newTab(HOME_TERMINAL);
    const second = app.workspace.activeTab!.id;
    app.workspace.renameTab(second, "  build  ");
    app.workspace.moveTabTo(second, first);
    await settle();
    // Only a name the user gave is kept; the other tab is named by its shell.
    expect(store.saved?.tabs.map((t) => t.title)).toEqual(["build", ""]);

    const fresh = shell();
    await fresh.restoreWorkspace(store);
    const tabs = fresh.workspace.getSnapshot().tabs;
    expect(tabs.map((t) => t.name)).toEqual(["build", undefined]);
  });

  it("restores the saved project for SSH panes on its host", async () => {
    const hosts = fakeHosts();
    await hosts.saveHost({ label: "db", address: "db.test" });
    await hosts.saveHost({ label: "web", address: "web.test" });
    const store = fakeWorkspace();
    const first = shell(hosts);
    await first.restoreWorkspace(store);
    const [db, web] = first.hosts.getSnapshot().view.hosts;
    const project = "api";
    const dbSpec = { kind: "host", hostId: db!.id, label: db!.label, target: db!.target! } as const;
    const webSpec = {
      kind: "host",
      hostId: web!.id,
      label: web!.label,
      target: web!.target!,
    } as const;
    first.workspace.newTab({ host: db!.id, project, kind: "terminal" }, { ...dbSpec, project });
    first.workspace.split("row", webSpec);
    await settle();

    const fresh = shell(hosts);
    await fresh.restoreWorkspace(store);
    expect(fresh.workspace.templates().at(-1)).toMatchObject({
      kind: "split",
      children: [{ spec: { ...dbSpec, project } }, { spec: webSpec }],
    });
    expect(fresh.workspace.templates().at(-1)).not.toMatchObject({
      children: [{ spec: dbSpec }, { spec: { ...webSpec, project } }],
    });
  });

  it("restores tabs without openers, so closing one shows the last tab", async () => {
    const store = fakeWorkspace();
    const app = shell();
    await app.restoreWorkspace(store);
    app.workspace.newTab(HOME_TERMINAL);
    app.workspace.newTab(HOME_TERMINAL);
    const [a, b] = app.workspace.getSnapshot().tabs.map((t) => t.id);
    app.workspace.moveTabTo(b!, a!);
    await settle();

    const fresh = shell();
    await fresh.restoreWorkspace(store);
    const tabs = fresh.workspace.getSnapshot().tabs;
    expect(tabs).toHaveLength(3);
    // Saved order B, A, C: A was opened before B, so B is not its opener.
    const [, restoredA, restoredC] = tabs.map((t) => t.id);
    expect(tabs.map((t) => t.opener)).toEqual([undefined, undefined, undefined]);
    fresh.workspace.activateTab(restoredA!);
    fresh.workspace.closeTab(restoredA!);
    expect(fresh.workspace.getSnapshot().activeTabId).toBe(restoredC);
  });

  it("shows a pane whose host is gone in an error state, never as a local shell", async () => {
    const hosts = fakeHosts();
    await hosts.saveHost({ label: "db", address: "prompt.test" });
    const store = fakeWorkspace();
    const app = shell(hosts);
    await app.restoreWorkspace(store);
    const db = app.hosts.getSnapshot().view.hosts[0]!;
    app.workspace.closeTab(app.workspace.getSnapshot().tabs[0]!.id);
    app.workspace.newTab(HOME_TERMINAL, {
      kind: "host",
      hostId: db.id,
      label: db.label,
      target: db.target!,
    });
    await settle();

    await hosts.deleteHost(db.id);
    const fresh = shell(hosts);
    await fresh.restoreWorkspace(store);
    expect(fresh.workspace.focusedSpec()).toMatchObject({
      kind: "unavailable",
      saved: { kind: "host", hostId: db.id },
    });
    expect(fresh.hosts.getSnapshot().notice).toMatch(/1 saved host is gone/u);
    // Saving again keeps the host's pane as it was.
    await settle();
    expect(store.saved?.tabs[0]?.tree).toEqual({
      kind: "pane",
      launch: { kind: "host", hostId: db.id, transport: "ssh" },
    });
  });

  it("opens one terminal instead when the person chose that at launch, and keeps the saved tabs", async () => {
    const store = fakeWorkspace();
    const first = shell();
    await first.restoreWorkspace(store);
    first.workspace.newTab(HOME_TERMINAL);
    await settle();
    expect(store.saved?.tabs).toHaveLength(2);
    const kept = structuredClone(store.saved);
    const saves = store.saves;

    const fresh = shell();
    await fresh.restoreWorkspace(store, false);
    expect(fresh.workspace.getSnapshot().tabs).toHaveLength(1);
    expect(fresh.workspace.focusedSpec()).toEqual({ kind: "local", project: "home" });
    expect(fresh.start.getSnapshot().restore).toEqual({ kind: "held" });
    // Work in this window does not replace what Restore session opens.
    fresh.workspace.newTab(HOME_TERMINAL);
    fresh.workspace.split("row");
    await settle();
    await store.close();
    expect(store.saves).toBe(saves);
    expect(store.saved).toEqual(kept);

    // A later launch still finds it.
    const again = shell();
    await again.restoreWorkspace(store, false);
    expect(again.start.getSnapshot().restore).toEqual({ kind: "held" });
  });

  it("opens the held workspace on Restore session and saves from then on", async () => {
    const store = fakeWorkspace();
    const first = shell();
    await first.restoreWorkspace(store);
    first.workspace.newTab(HOME_TERMINAL);
    first.workspace.split("row");
    first.workspace.activateTab(first.workspace.getSnapshot().tabs[0]!.id);
    await settle();

    const fresh = shell();
    await fresh.restoreWorkspace(store, false);
    const launched = fresh.workspace.activeTab!.id;
    await fresh.restoreSession();
    const { tabs, activeTabId } = fresh.workspace.getSnapshot();
    // The launch terminal nobody typed in gives way to the saved tabs and trees.
    expect(tabs).toHaveLength(2);
    expect(tabs.map((t) => t.id)).not.toContain(launched);
    expect(fresh.workspace.templates()[1]).toMatchObject({ kind: "split" });
    expect(activeTabId).toBe(tabs[0]!.id);
    expect(fresh.start.getSnapshot().restore).toEqual({ kind: "open" });
    await settle();
    expect(store.saved?.tabs).toHaveLength(2);

    // A second Restore session opens nothing more.
    await fresh.restoreSession();
    expect(fresh.workspace.getSnapshot().tabs).toHaveLength(2);
  });

  it("keeps the launch terminal on Restore session once the person typed in it", async () => {
    const store = fakeWorkspace();
    const first = shell();
    await first.restoreWorkspace(store);
    first.workspace.newTab(HOME_TERMINAL);
    await settle();

    const fresh = shell();
    await fresh.restoreWorkspace(store, false);
    const launched = fresh.workspace.activeTab!;
    expect(launched.root.kind).toBe("pane");
    const pane = launched.root.kind === "pane" ? launched.root.id : "";
    fresh.workspace.terminal(pane)!.type("ls\r");
    await fresh.restoreSession();
    const { tabs } = fresh.workspace.getSnapshot();
    expect(tabs).toHaveLength(3);
    expect(tabs[0]!.id).toBe(launched.id);
  });

  it("keeps the saved tab count steady over repeated terminal launches and restores", async () => {
    const store = fakeWorkspace();
    const first = shell();
    await first.restoreWorkspace(store);
    first.workspace.newTab(HOME_TERMINAL);
    await settle();
    expect(store.saved?.tabs).toHaveLength(2);

    // Each launch opens a terminal, and Restore session brings back the rest.
    const launchAndRestore = async (): Promise<void> => {
      const next = shell();
      await next.restoreWorkspace(store, false);
      await next.restoreSession();
      await settle();
      expect(next.workspace.getSnapshot().tabs).toHaveLength(2);
      expect(store.saved?.tabs).toHaveLength(2);
    };
    await launchAndRestore();
    await launchAndRestore();
    await launchAndRestore();
  });

  it("keeps the workspace held when it cannot fit, and opens it once panes are closed", async () => {
    const store = fakeWorkspace();
    const first = shell();
    await first.restoreWorkspace(store);
    first.workspace.newTab(HOME_TERMINAL);
    first.workspace.split("row");
    await settle();
    const savedPanes = 3;
    const kept = structuredClone(store.saved);

    const fresh = shell();
    await fresh.restoreWorkspace(store, false);
    const launch = fresh.workspace.activeTab!;
    const launchPane = launch.root.kind === "pane" ? launch.root.id : "";
    // The person types in the launch shell, so it stays, and fills the rest.
    fresh.workspace.terminal(launchPane)!.type("ls\r");
    const toasts: string[] = [];
    fresh.onToast((message) => toasts.push(message));
    const filler: string[] = [];
    while (fresh.workspace.paneCount < MAX_PANES - 1) {
      const opened = fresh.workspace.newTab(HOME_TERMINAL);
      if (!opened.ok) break;
      filler.push(fresh.workspace.activeTab!.id);
    }
    expect(fresh.workspace.paneCount).toBe(MAX_PANES - 1);
    const tabsBefore = fresh.workspace.getSnapshot().tabs.length;

    await fresh.restoreSession();
    // Nothing changed: no tab opened, no tab closed, still held, said why.
    expect(fresh.workspace.getSnapshot().tabs).toHaveLength(tabsBefore);
    expect(fresh.start.getSnapshot().restore).toEqual({ kind: "held" });
    expect(toasts).toHaveLength(1);
    expect(toasts[0]).toMatch(/needs 3 panes and 1 is free/u);
    await settle();
    expect(store.saved).toEqual(kept);

    // Room is made, and the same button works.
    for (const id of filler.slice(0, savedPanes)) fresh.workspace.closeTab(id);
    await fresh.restoreSession();
    expect(fresh.start.getSnapshot().restore).toEqual({ kind: "open" });
    expect(fresh.workspace.getSnapshot().tabs.length).toBe(tabsBefore - savedPanes + 2);
    expect(toasts).toHaveLength(1);
  });

  it("counts the unused launch shell as room, since Restore session closes it", async () => {
    const store = fakeWorkspace();
    const first = shell();
    await first.restoreWorkspace(store);
    first.workspace.newTab(HOME_TERMINAL);
    await settle();

    const fresh = shell();
    await fresh.restoreWorkspace(store, false);
    // Leave room for the 2 saved panes only by the launch shell giving way.
    while (fresh.workspace.paneCount < MAX_PANES - 1) {
      if (!fresh.workspace.newTab(HOME_TERMINAL).ok) break;
    }
    const toasts: string[] = [];
    fresh.onToast((message) => toasts.push(message));
    // Home first: the launch tab is the oldest, so it is not the active one.
    await fresh.restoreSession();
    expect(toasts).toEqual([]);
    expect(fresh.start.getSnapshot().restore).toEqual({ kind: "open" });
  });

  it("opens a pane whose host was deleted after launch in an error state on Restore session", async () => {
    const hosts = fakeHosts();
    await hosts.saveHost({ label: "db", address: "prompt.test" });
    const store = fakeWorkspace();
    const first = shell(hosts);
    await first.restoreWorkspace(store);
    const db = first.hosts.getSnapshot().view.hosts[0]!;
    first.workspace.newTab(HOME_TERMINAL, {
      kind: "host",
      hostId: db.id,
      label: db.label,
      target: db.target!,
    });
    await settle();

    const fresh = shell(hosts);
    await fresh.restoreWorkspace(store, false);
    // Launch connects nothing: the held host pane is not open.
    expect(fresh.workspace.getSnapshot().tabs).toHaveLength(1);
    expect(fresh.workspace.focusedSpec()).toEqual({ kind: "local", project: "home" });
    await fresh.hosts.deleteHost(db.id);
    await fresh.restoreSession();
    expect(fresh.workspace.focusedSpec()).toMatchObject({
      kind: "unavailable",
      saved: { kind: "host", hostId: db.id },
    });
    expect(fresh.hosts.getSnapshot().notice).toMatch(/1 saved host is gone/u);
  });

  it("keeps a held workspace that did not read whole, and saves nothing after Restore session", async () => {
    const store = fakeWorkspace();
    const first = shell();
    await first.restoreWorkspace(store);
    first.workspace.newTab(HOME_TERMINAL);
    await settle();
    const kept = structuredClone(store.saved);
    const saves = store.saves;
    const torn: WorkspacesClient = {
      ...store,
      load: async () => ({ ...(await store.load()), unreadableTabs: [kept!.tabs[0]!.id] }),
    };

    const fresh = shell();
    await fresh.restoreWorkspace(torn, false);
    expect(fresh.start.getSnapshot().restore).toEqual({ kind: "held" });
    await fresh.restoreSession();
    fresh.workspace.newTab(HOME_TERMINAL);
    await settle();
    expect(fresh.hosts.getSnapshot().notice).toMatch(/not saved/u);
    expect(store.saves).toBe(saves);
    expect(store.saved).toEqual(kept);
  });

  it("saves as usual when the person chose a new terminal and nothing was saved", async () => {
    const store = fakeWorkspace();
    const app = shell();
    await app.restoreWorkspace(store, false);
    expect(app.start.getSnapshot().restore).toEqual({ kind: "none" });
    app.workspace.newTab(HOME_TERMINAL);
    await settle();
    expect(store.saved?.tabs).toHaveLength(2);
    await app.restoreSession();
    expect(app.workspace.getSnapshot().tabs).toHaveLength(2);
  });

  it("says why Restore session cannot run", async () => {
    const store = fakeWorkspace();
    const first = shell();
    await first.restoreWorkspace(store);
    expect(first.start.getSnapshot().restore).toEqual({ kind: "none" });
    await settle();

    const restored = shell();
    await restored.restoreWorkspace(store);
    expect(restored.start.getSnapshot().restore).toEqual({ kind: "open" });

    const broken = shell();
    await broken.restoreWorkspace(
      { ...store, load: () => Promise.reject(new Error("state.db unavailable")) },
      false,
    );
    expect(broken.start.getSnapshot().restore).toEqual({
      kind: "failed",
      message: "state.db unavailable",
    });
    expect(broken.workspace.getSnapshot().tabs).toHaveLength(1);
    // What could not be read is not overwritten.
    broken.workspace.newTab(HOME_TERMINAL);
    await settle();
    expect(store.saved?.tabs).toHaveLength(1);
    expect(broken.hosts.getSnapshot().notice).toMatch(/not saved/u);
  });

  it("knows a first launch: nothing saved, nothing read wrong, no saved host", async () => {
    const empty = shell();
    const store = fakeWorkspace();
    await empty.restoreWorkspace(store);
    expect(empty.start.getSnapshot().firstLaunch).toBe(true);
    await settle();

    // The tab it opened is kept, so the next launch is not the first.
    const next = shell();
    await next.restoreWorkspace(store);
    expect(next.start.getSnapshot().firstLaunch).toBe(false);

    const hosts = fakeHosts();
    await hosts.saveHost({ label: "db", address: "prompt.test" });
    const withHosts = shell(hosts);
    await withHosts.restoreWorkspace(fakeWorkspace());
    expect(withHosts.start.getSnapshot().firstLaunch).toBe(false);

    const unreadable = shell();
    await unreadable.restoreWorkspace({
      ...fakeWorkspace(),
      load: () => Promise.reject(new Error("state.db unavailable")),
    });
    expect(unreadable.start.getSnapshot().firstLaunch).toBe(false);

    const hostsDown = shell({
      ...fakeHosts(),
      list: () => Promise.reject(new Error("hosts.toml unreadable")),
    });
    await hostsDown.restoreWorkspace(fakeWorkspace());
    expect(hostsDown.start.getSnapshot().firstLaunch).toBe(false);
  });

  it("opens a local tab when the backend is out of reach", async () => {
    const app = shell();
    await app.restoreWorkspace({
      load: () => Promise.reject(new Error("state.db unavailable")),
      save: () => Promise.reject(new Error("state.db unavailable")),
      importLegacy: () => Promise.reject(new Error("state.db unavailable")),
      onClose: () => Promise.reject(new Error("state.db unavailable")),
    });
    expect(app.workspace.focusedSpec()).toEqual({ kind: "local", project: "home" });
    expect(app.workspace.getSnapshot().tabs).toHaveLength(1);
    expect(app.hosts.getSnapshot().notice).toMatch(/could not be restored/u);
  });

  it("saves nothing after a restore that left kept tabs behind", async () => {
    const store = fakeWorkspace();
    const first = shell();
    await first.restoreWorkspace(store);
    first.workspace.newTab(HOME_TERMINAL);
    await settle();
    const kept = structuredClone(store.saved);
    const saves = store.saves;

    // The store refuses what it holds, or a tab does not read back.
    const restoreWith = async (client: WorkspacesClient) => {
      const fresh = shell();
      await fresh.restoreWorkspace(client);
      expect(fresh.workspace.getSnapshot().tabs.length).toBeGreaterThan(0);
      fresh.workspace.newTab(HOME_TERMINAL);
      await settle();
      expect(fresh.hosts.getSnapshot().notice).toMatch(/not saved/u);
    };
    await restoreWith({ ...store, load: () => Promise.reject(new Error("panes: at most 64")) });
    await restoreWith({
      ...store,
      load: async () => ({ ...(await store.load()), unreadableTabs: [kept!.tabs[0]!.id] }),
    });
    expect(store.saves).toBe(saves);
    expect(store.saved).toEqual(kept);
  });

  it("hands its last change to the backend before the window closes", async () => {
    const store = fakeWorkspace();
    const app = shell();
    await app.restoreWorkspace(store);
    await settle();
    // Changed, then closed in the same turn: the close waits for the save.
    app.workspace.newTab(HOME_TERMINAL);
    app.workspace.split("row");
    await store.close();
    expect(store.saved?.tabs).toHaveLength(2);
    expect(store.saved?.tabs[1]?.tree.kind).toBe("split");
  });

  it("closes only after the changes made while its last save was on its way", async () => {
    const store = fakeWorkspace();
    const app = shell();
    await app.restoreWorkspace(store);
    await settle();
    const releaseFirst = store.holdSaves();
    app.workspace.newTab(HOME_TERMINAL);
    await settle();
    // The close starts while that save is still with the backend, and the
    // layout changes once more before it lands.
    let closed = false;
    const closing = store.close().then(() => {
      closed = true;
    });
    const releaseSecond = store.holdSaves();
    app.workspace.split("row");
    releaseFirst();
    await settle();
    expect(closed).toBe(false);
    releaseSecond();
    await closing;
    expect(store.saved?.tabs).toHaveLength(2);
    expect(store.saved?.tabs[1]?.tree.kind).toBe("split");
  });

  it("does not save the tabs it closes when it goes away", async () => {
    const store = fakeWorkspace();
    const app = shell();
    await app.restoreWorkspace(store);
    await settle();
    const saves = store.saves;
    app.dispose();
    await settle();
    expect(store.saves).toBe(saves);
    expect(store.saved?.tabs).toHaveLength(1);
  });
});

describe("AppShell sync", () => {
  it("opens sync from the palette and retries a connect once reviews are done", async () => {
    const made = new AppShell({
      sessions: fakeSessions,
      hosts: fakeHosts(),
      vault: fakeVault(),
      sync: fakeSync(),
      userAgent: "test",
      storage: localStorage,
      root: document.documentElement,
      clipboard: undefined,
    });
    shells.push(made);
    expect(made.sync).toBeDefined();
    made.commands.run("sync.open");
    expect(made.legacy.isOpen("sync")).toBe(true);
    made.legacy.close("sync");
    let retried = 0;
    made.reviewSyncThen(() => (retried += 1), "db");
    expect(made.legacy.isOpen("sync")).toBe(true);
    // Another host accepted: the connect to `db` still waits.
    made.syncReviewed(["web"]);
    expect([made.legacy.isOpen("sync"), retried]).toEqual([true, 0]);
    made.syncReviewed(["web", "db"]);
    expect([made.legacy.isOpen("sync"), retried]).toEqual([false, 1]);
    // Closing without finishing drops the retry.
    made.reviewSyncThen(() => (retried += 1), "db");
    made.legacy.close("sync");
    made.syncReviewed(["db"]);
    expect(retried).toBe(1);
  });
});
