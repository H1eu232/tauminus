// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { afterEach, describe, expect, it, vi } from "vitest";
import { render } from "vitest-browser-react";

import { TerminalView } from "@/features/terminal/TerminalView.tsx";
import { HOME_TERMINAL } from "@/features/workspace/workspace.ts";
import { fakeSessions } from "@/ipc/fake.ts";
import { fakeHosts } from "@/ipc/fake-hosts.ts";
import { fakeSnippets } from "@/ipc/fake-snippets.ts";
import { fakeSync } from "@/ipc/fake-sync.ts";
import { fakeVault } from "@/ipc/fake-vault.ts";
import { fakeWorkspace } from "@/ipc/fake-workspace.ts";
import type { SessionClient, WorkspacesClient } from "@/ipc/index.ts";
import "@/app/styles.css";

import { AppShell } from "./shell.ts";

const shells: AppShell[] = [];
afterEach(() => {
  for (const made of shells.splice(0)) made.dispose();
});

function shell(hosts = fakeHosts(), sessions: SessionClient = fakeSessions): AppShell {
  const made = new AppShell({
    sessions,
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

  it.each(["tmux", "ssh"] as const)(
    "keeps the selected legacy %s pane when the existing tmux session cannot attach",
    async (transport) => {
      const hosts = fakeHosts();
      await hosts.saveHost({
        label: "work",
        address: "reconnect.test",
        settings: { tmux: "work", tmuxTabs: transport === "tmux" },
      });
      const store = fakeWorkspace();
      const first = shell(hosts);
      await first.restoreWorkspace(store);
      const { id, label, target } = first.hosts.getSnapshot().view.hosts[0]!;
      first.workspace.newTab(
        HOME_TERMINAL,
        transport === "tmux"
          ? { kind: "tmux", hostId: id, label }
          : { kind: "host", hostId: id, label, target: target! },
      );
      await settle();

      const open = vi.fn<SessionClient["open"]>((...args) => fakeSessions.open(...args));
      const fresh = shell(hosts, { open });
      await fresh.restoreWorkspace(store);
      const tab = fresh.workspace.activeTab!;
      expect(fresh.workspace.getSnapshot().tabs).toHaveLength(2);
      expect(fresh.workspace.focusedSpec()).toMatchObject({
        kind: "tmux",
        hostId: id,
        reattach: transport,
      });
      const controller = fresh.workspace.terminal(tab.focused)!;
      const view = await render(
        <TerminalView controller={controller} className="h-[300px] w-[600px]" />,
      );
      await expect
        .element(view.getByText(/It may differ from the session this tab showed/u))
        .toBeVisible();
      expect(open).not.toHaveBeenCalled();
      await view.getByRole("button", { name: "Reattach" }).click();
      await expect
        .element(view.getByText("No existing tmux session has the configured name."))
        .toBeVisible();
      expect(open).toHaveBeenCalledOnce();
      expect(fresh.workspace.activeTab?.id).toBe(tab.id);
      expect(fresh.workspace.activeTab?.focused).toBe(tab.focused);
      expect(fresh.workspace.getSnapshot().tabs).toHaveLength(2);
      expect(controller.terminal.options.disableStdin).toBe(true);
      await view.getByRole("button", { name: "New terminal" }).click();
      expect(fresh.workspace.getSnapshot().tabs.map(({ id: tabId }) => tabId)).toContain(tab.id);
      expect(fresh.workspace.focusedSpec()).toMatchObject({
        kind: "host",
        hostId: id,
        plain: true,
      });
      await settle();
      const again = shell(hosts);
      await again.restoreWorkspace(store);
      expect(again.workspace.getSnapshot().tabs).toHaveLength(3);
      expect(again.workspace.focusedSpec()).toMatchObject({
        kind: "host",
        hostId: id,
        plain: true,
      });
    },
  );

  it("keeps one tmux restore action in a split tab after its primary tab closes", async () => {
    const hosts = fakeHosts();
    await hosts.saveHost({
      label: "work",
      address: "tmux.test",
      settings: { tmux: "work", tmuxTabs: true },
    });
    const store = fakeWorkspace();
    const app = shell(hosts);
    await app.restoreWorkspace(store);
    const { id: hostId, label } = app.hosts.getSnapshot().view.hosts[0]!;
    app.workspace.newTab(HOME_TERMINAL, { kind: "tmux", hostId, label });
    const primary = app.workspace.activeTab!;
    app.workspace.newTab(HOME_TERMINAL, {
      kind: "tmux",
      hostId,
      label,
      primaryPane: primary.focused,
      control: 1,
      window: 7,
      pane: 2,
    });
    app.workspace.split("row");
    const secondary = app.workspace.activeTab!;
    app.workspace.closeTab(primary.id);
    await settle();
    expect(store.saved?.activeTab).toBe(secondary.id);
    expect(store.saved?.tabs.at(-1)?.tree).toMatchObject({
      kind: "split",
      children: [
        { launch: { kind: "unavailable", reason: "notRestorable" } },
        { launch: { kind: "host", hostId, transport: "tmux" } },
      ],
    });

    const revived = shell(hosts);
    await revived.restoreWorkspace(store);
    expect(revived.workspace.templates().at(-1)).toMatchObject({
      kind: "split",
      children: [{ spec: { kind: "unavailable" } }, { spec: { kind: "tmux", reattach: "tmux" } }],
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

  it.each([false, true])(
    "restores the saved project for SSH panes on its host, plain %s",
    async (plain) => {
      const hosts = fakeHosts();
      await hosts.saveHost({ label: "db", address: "db.test" });
      await hosts.saveHost({ label: "web", address: "web.test" });
      const store = fakeWorkspace();
      const first = shell(hosts);
      await first.restoreWorkspace(store);
      const [db, web] = first.hosts.getSnapshot().view.hosts;
      const project = "api";
      const dbSpec = {
        kind: "host",
        hostId: db!.id,
        label: db!.label,
        target: db!.target!,
        ...(plain ? { plain: true } : {}),
      } as const;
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
    },
  );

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

  it("opens one terminal instead when the person chose that at launch", async () => {
    const store = fakeWorkspace();
    const first = shell();
    await first.restoreWorkspace(store);
    first.workspace.newTab(HOME_TERMINAL);
    await settle();
    expect(store.saved?.tabs).toHaveLength(2);

    const fresh = shell();
    await fresh.restoreWorkspace(store, false);
    expect(fresh.workspace.getSnapshot().tabs).toHaveLength(1);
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
