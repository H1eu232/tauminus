// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { afterEach, describe, expect, it, vi } from "vitest";
import { render } from "vitest-browser-react";

import { FakeGitClient } from "@/ipc/fake-git.ts";
import { fakeProjects } from "@/ipc/fake-projects.ts";
import { tauriInspector } from "@/ipc/inspector.ts";
import { InspectorStore } from "@/features/inspector/inspector-store.ts";
import { Root } from "@/app/Root.tsx";
import { HOME_TERMINAL, MAX_PANES } from "@/features/workspace/workspace.ts";
import { restoreNote, restoreUnavailable } from "@/features/start/start-store.ts";
import { fakeSessions } from "@/ipc/fake.ts";
import { fakeRuntimeClient, fakeRuntimeControls } from "@/ipc/fake-runtime.ts";
import { fakeHosts } from "@/ipc/fake-hosts.ts";
import { fakeSnippets } from "@/ipc/fake-snippets.ts";
import { fakeSync } from "@/ipc/fake-sync.ts";
import { fakeVault } from "@/ipc/fake-vault.ts";
import { fakeWorkspace } from "@/ipc/fake-workspace.ts";
import type { RuntimeClient, SessionClient, WorkspacesClient } from "@/ipc/index.ts";
import { SessionCommandError } from "@/ipc/index.ts";
import "@/app/styles.css";

import { AppShell } from "./shell.ts";

const shells: AppShell[] = [];
afterEach(() => {
  for (const made of shells.splice(0)) made.dispose();
});

function shell(
  hosts = fakeHosts(),
  sessions: SessionClient = fakeSessions,
  runtime?: RuntimeClient,
  projects?: ReturnType<typeof fakeProjects>,
  snippets = fakeSnippets(() => []),
): AppShell {
  const made = new AppShell({
    sessions,
    ...(projects ? { projects } : {}),
    ...(runtime ? { runtime } : {}),
    hosts,
    vault: fakeVault(),
    snippets,
    userAgent: "test",
    storage: localStorage,
    root: document.documentElement,
    clipboard: undefined,
  });
  shells.push(made);
  return made;
}

/** The Herdr commands the fake host was sent, in order. */
const herdr = () => fakeRuntimeControls.commands().filter((c) => c.startsWith("herdr"));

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

const attaches = () => fakeRuntimeControls.commands().filter((c) => c.startsWith("attach"));

describe("named workspaces", () => {
  it("saves and deletes a named layout from the palette and reports an invalid name in its field", async () => {
    const store = fakeWorkspace();
    const app = shell();
    await app.restoreWorkspace(store);
    const screen = await render(<Root shell={app} />);
    app.setPaletteOpen(true);
    await screen.getByRole("option", { name: /Save workspace as/u }).click();
    await screen.getByRole("button", { name: "Save", exact: true }).click();
    await expect
      .element(screen.getByText("Enter a workspace name of 1 to 64 characters.", { exact: true }))
      .toBeVisible();
    await screen.getByRole("textbox", { name: "Workspace name" }).fill("Development");
    await screen.getByRole("button", { name: "Save", exact: true }).click();
    await vi.waitFor(async () => expect(await store.listNamed()).toHaveLength(1));
    app.setPaletteOpen(true);
    await screen.getByRole("option", { name: /Delete workspace/u }).click();
    await screen.getByRole("button", { name: "Delete", exact: true }).click();
    await vi.waitFor(async () => expect(await store.listNamed()).toEqual([]));
    expect(app.workspace.getSharedSnapshot().tabs).toHaveLength(1);
  });

  it("repairs a named workspace's missing folder while retaining the old shell and original snapshot", async () => {
    sessionStorage.clear();
    const store = fakeWorkspace({ storage: sessionStorage });
    let confirm!: () => void;
    const pending = new Promise<void>((resolve) => {
      confirm = resolve;
    });
    const made = shell(undefined, {
      ...fakeSessions,
      async open(spec, size, events) {
        if (spec.kind === "local" && (spec.folder === "/gone" || spec.folder === "/wrong")) {
          throw new SessionCommandError({
            code: "folder_unavailable",
            message: `Saved folder ${spec.folder} no longer exists.`,
          });
        }
        if (spec.kind === "local" && spec.folder === "/fixed") await pending;
        return fakeSessions.open(spec, size, events);
      },
    });
    await made.restoreWorkspace(store);
    const view = await render(<Root shell={made} />);
    const old = made.activeController()!;
    await vi.waitFor(() => expect(old.getStatus().kind).toBe("running"));
    await store.saveNamed("Analysis", {
      activeTab: "analysis",
      tabs: [
        {
          id: "analysis",
          hostId: null,
          projectId: "home",
          kind: "terminal",
          title: "Analysis",
          folder: "/gone",
          tree: { kind: "pane", launch: { kind: "local" } },
        },
      ],
    });
    const id = (await store.listNamed())[0]!.id;
    made.setWorkspaceAction("open");
    await made.openNamedWorkspace(id);
    made.setWorkspaceAction(undefined);
    await expect.element(view.getByText("Saved folder /gone no longer exists.")).toBeVisible();
    const field = view.getByRole("textbox", { name: "New folder" });
    await field.fill("/wrong");
    await view.getByRole("button", { name: "Open in this folder" }).click();
    await expect.element(view.getByText("Saved folder /wrong no longer exists.")).toBeVisible();
    await made.saveNamedWorkspace("After failure");
    await field.fill("/fixed");
    await view.getByRole("button", { name: "Open in this folder" }).click();
    await vi.waitFor(() => expect(made.activeController()?.getStatus().kind).toBe("starting"));
    await made.saveNamedWorkspace("Pending confirmation");
    confirm();
    await vi.waitFor(() => expect(made.activeController()?.getStatus().kind).toBe("running"));
    await vi.waitFor(() => expect(store.saved?.tabs[0]?.folder).toBe("/fixed"));
    expect((await store.loadNamed(id)).workspace.tabs[0]?.folder).toBe("/gone");
    expect(old.getStatus().kind).toBe("running");
    await made.saveNamedWorkspace("Confirmed");
    await view.unmount();
    made.dispose();

    const reloaded = fakeWorkspace({ storage: sessionStorage });
    const names = await reloaded.listNamed();
    const copy = async (name: string) => {
      const item = names.find((entry) => entry.name === name)!;
      return (await reloaded.loadNamed(item.id)).workspace.tabs[0];
    };
    expect((await copy("Analysis"))?.folder).toBe("/gone");
    const unconfirmed = await Promise.all([copy("After failure"), copy("Pending confirmation")]);
    for (const snapshot of unconfirmed) {
      expect(snapshot).toMatchObject({
        folder: "/gone",
        tree: { launch: { folder: "/gone" } },
      });
    }
    expect(await copy("Confirmed")).toMatchObject({
      folder: "/fixed",
      tree: { launch: { folder: "/fixed" } },
    });
    expect((await reloaded.load()).workspace.tabs[0]?.folder).toBe("/fixed");
    sessionStorage.clear();
  });

  it("recovers a deleted local project folder after opening its named snapshot from the palette", async () => {
    const projects = fakeProjects({
      home: "/home",
      folders: [
        { host: null, path: "/deleted" },
        { host: null, path: "/replacement" },
      ],
    });
    const { added: project } = await projects.add({
      host: null,
      name: "Reports",
      path: "/deleted",
    });
    const store = fakeWorkspace();
    await store.saveNamed("Report review", {
      activeTab: "reports",
      tabs: [
        {
          id: "reports",
          title: "Report shell",
          hostId: null,
          projectId: project.id,
          folder: "/deleted",
          kind: "terminal",
          tree: { kind: "pane", launch: { kind: "local" } },
        },
      ],
    });
    const open = vi.fn<SessionClient["open"]>(async (spec, size, events) => {
      if (spec.kind === "local" && spec.folder === "/deleted") {
        throw new SessionCommandError({
          code: "folder_unavailable",
          message: "The saved project folder no longer exists.",
        });
      }
      return fakeSessions.open(spec, size, events);
    });
    const app = shell(undefined, { ...fakeSessions, open }, undefined, projects);
    await app.projects.load();
    await app.restoreWorkspace(store);
    const view = await render(<Root shell={app} />);
    app.setPaletteOpen(true);
    await view.getByRole("option", { name: /Open workspace/u }).click();
    await view.getByRole("button", { name: "Open", exact: true }).click();
    await expect
      .element(view.getByText("The saved project folder no longer exists."))
      .toBeVisible();
    expect(open.mock.lastCall?.[0]).toMatchObject({
      kind: "local",
      project: project.id,
      folder: "/deleted",
    });
    const recovery = view.getByRole("button", { name: "Choose another folder" });
    await expect.element(recovery).toBeVisible();
    await recovery.click();
    await expect
      .element(view.getByRole("dialog", { name: "Change path of Reports" }))
      .toBeVisible();
    await view.getByRole("textbox", { name: "Folder", exact: true }).fill("/replacement");
    await view.getByRole("button", { name: "Save", exact: true }).click();
    await vi.waitFor(() => expect(app.activeController()?.getStatus().kind).toBe("running"));
    expect(open.mock.lastCall?.[0]).toMatchObject({
      kind: "local",
      project: project.id,
      folder: "/replacement",
    });
    await vi.waitFor(() => expect(store.saved?.tabs[0]?.folder).toBe("/replacement"));
    expect(
      (await store.loadNamed((await store.listNamed())[0]!.id)).workspace.tabs[0]?.folder,
    ).toBe("/deleted");
  });

  it.each(["SSH", "local"])(
    "returns and splits a %s pane whose repair completed in the background",
    async (kind) => {
      const hosts = fakeHosts();
      const hostId = (await hosts.saveHost({ label: "Build", address: "reconnect.test" })).hosts[0]!
        .id;
      const store = fakeWorkspace();
      const launch =
        kind === "SSH"
          ? ({ kind: "host", hostId, transport: "plainSsh" } as const)
          : ({ kind: "local" } as const);
      await store.save({
        tabs: [
          {
            id: "repair",
            title: "Repair",
            hostId: kind === "SSH" ? hostId : null,
            projectId: kind === "SSH" ? "api" : "home",
            kind: "terminal",
            folder: "/gone",
            tree: { kind: "pane", launch },
          },
        ],
      });
      await store.saveNamed("Empty", { tabs: [] });
      let confirm!: () => void;
      const pending = new Promise<void>((resolve) => {
        confirm = resolve;
      });
      const open = vi.fn<SessionClient["open"]>(async (spec, size, events) => {
        if (spec.kind === "local" || spec.kind === "host") {
          if (spec.folder === "/gone")
            throw new SessionCommandError({
              code: "folder_unavailable",
              message: "Folder disappeared",
            });
          if (spec.folder === "/fixed") await pending;
        }
        return fakeSessions.open(spec, size, events);
      });
      const app = shell(hosts, { ...fakeSessions, open });
      await app.restoreWorkspace(store);
      const view = await render(<Root shell={app} />);
      const original = app.activeController()!;
      await view.getByRole("textbox", { name: "New folder" }).fill("/fixed");
      await view.getByRole("button", { name: "Open in this folder" }).click();
      await vi.waitFor(() => expect(open.mock.lastCall?.[0]).toMatchObject({ folder: "/fixed" }));
      app.setWorkspaceAction("open");
      await app.openNamedWorkspace((await store.listNamed())[0]!.id);
      app.setWorkspaceAction(undefined);
      const retained = app.workspace
        .getRetainedTerminals()
        .find((entry) => entry.terminal === original)!;
      expect(retained.terminal.getStatus().kind).toBe("starting");
      confirm();
      await vi.waitFor(() => expect(original.getStatus().kind).toBe("running"));
      app.setPaletteOpen(true);
      await view.getByRole("option", { name: /Return to running terminal/u }).click();
      await view.getByRole("button", { name: new RegExp(retained.paneId, "u") }).click();
      expect(app.activeController()).toBe(original);
      expect(app.workspace.split("row").ok).toBe(true);
      await vi.waitFor(() => expect(app.activeController()?.getStatus().kind).toBe("running"));
      expect(open.mock.lastCall?.[0]).toMatchObject({ kind: launch.kind, folder: "/fixed" });
      expect(app.workspace.activeTab?.folder).toBe(kind === "local" ? "/fixed" : "/gone");
    },
  );

  it("returns a retained shell to a visible tab and closes that original process", async () => {
    const app = shell();
    const store = fakeWorkspace();
    await app.restoreWorkspace(store);
    const screen = await render(<Root shell={app} />);
    const original = app.activeController()!;
    await vi.waitFor(() => expect(original.getStatus().kind).toBe("running"));
    await store.saveNamed("Empty", { tabs: [] });
    app.setWorkspaceAction("open");
    await app.openNamedWorkspace((await store.listNamed())[0]!.id);
    app.setWorkspaceAction(undefined);
    const [retained] = app.workspace.getRetainedTerminals();
    expect(retained?.terminal).toBe(original);
    app.setPaletteOpen(true);
    await screen.getByRole("option", { name: /Return to running terminal/u }).click();
    await screen.getByRole("button", { name: new RegExp(retained!.paneId, "u") }).click();
    expect(app.activeController()).toBe(original);
    expect(app.workspace.getRetainedTerminals()).toHaveLength(0);
    const close = vi.spyOn(original, "dispose");
    app.workspace.closeTab(app.workspace.activeTab!.id);
    expect(close).toHaveBeenCalledOnce();
  });

  it("reuses a pending exclusive serial controller across repeated opens and rejects incompatible line settings", async () => {
    const store = fakeWorkspace();
    const port = {
      path: "/dev/ttyUSB0",
      baud: 9600,
      dataBits: 8,
      parity: "none",
      stopBits: 1,
      flow: "none",
    } as const;
    const serial = {
      tabs: [
        {
          id: "serial",
          projectId: "home",
          hostId: null,
          kind: "terminal" as const,
          title: "Cable",
          tree: { kind: "pane" as const, launch: { kind: "serial" as const, port } },
        },
      ],
    };
    await store.save(serial);
    await store.saveNamed("Cable", serial);
    let release!: () => void;
    const waiting = new Promise<void>((resolve) => {
      release = resolve;
    });
    const open = vi.fn<SessionClient["open"]>(async (spec, size, events) => {
      if (spec.kind === "serial") await waiting;
      return fakeSessions.open(spec, size, events);
    });
    const app = shell(undefined, { ...fakeSessions, open });
    await app.restoreWorkspace(store);
    await render(<Root shell={app} />);
    const original = app.activeController()!;
    await vi.waitFor(() => expect(open).toHaveBeenCalledTimes(1));
    const id = (await store.listNamed())[0]!.id;
    app.setWorkspaceAction("open");
    await app.openNamedWorkspace(id);
    expect(app.activeController()).toBe(original);
    release();
    await vi.waitFor(() => expect(original.getStatus().kind).toBe("running"));
    await app.openNamedWorkspace(id);
    expect(app.activeController()).toBe(original);
    expect(app.workspace.getRetainedTerminals()).toHaveLength(0);
    expect(app.workspace.paneCount).toBe(1);
    expect(open).toHaveBeenCalledTimes(1);
    await store.saveNamed("Other settings", {
      tabs: [
        {
          ...serial.tabs[0]!,
          tree: { kind: "pane", launch: { kind: "serial", port: { ...port, baud: 115200 } } },
        },
      ],
    });
    const incompatible = (await store.listNamed()).find((item) => item.name === "Other settings")!;
    await expect(app.openNamedWorkspace(incompatible.id)).rejects.toThrow("different settings");
    expect(app.activeController()).toBe(original);
  });

  it("returns to an inactive tab when its SSH prompt arrives during Open workspace", async () => {
    const hosts = fakeHosts();
    const host = (await hosts.saveHost({ label: "work", address: "reconnect.test" })).hosts[0]!.id;
    const store = fakeWorkspace();
    let ask!: () => void;
    const beforePrompt = new Promise<void>((resolve) => {
      ask = resolve;
    });
    const open = vi.fn<SessionClient["open"]>(async (spec, size, events) => {
      if (spec.kind !== "runtime") return fakeSessions.open(spec, size, events);
      await beforePrompt;
      await events.onPrompt!({ kind: "password", endpoint: "me@work" });
      return fakeSessions.open({ kind: "local", project: "home" }, size, events);
    });
    const app = shell(hosts, { ...fakeSessions, open });
    await app.restoreWorkspace(store);
    const view = await render(<Root shell={app} />);
    const localTab = app.workspace.activeTab!.id;
    await store.saveNamed("Local", {
      activeTab: "local",
      tabs: [
        {
          id: "local",
          title: "Local",
          kind: "terminal",
          hostId: null,
          projectId: "home",
          tree: { kind: "pane", launch: { kind: "local" } },
        },
      ],
    });
    app.connect({
      kind: "runtime",
      label: "work",
      hostId: host,
      key: { instance: "tmux:1:2", runtimeId: "$0" },
      witness: 11,
    });
    const tab = app.workspace.activeTab!;
    const terminal = app.activeController()!;
    await vi.waitFor(() =>
      expect(open.mock.calls.some(([spec]) => spec.kind === "runtime")).toBe(true),
    );
    app.showTab(localTab);
    const waiting = vi.spyOn(terminal, "waitForRuntimeOpen");
    app.setWorkspaceAction("open");
    await view.getByRole("button", { name: "Open", exact: true }).click();
    await vi.waitFor(() => expect(waiting).toHaveBeenCalled());
    ask();
    await vi.waitFor(() => {
      expect(app.getState().workspaceAction).toBeUndefined();
      expect(app.workspace.activeTab?.id).toBe(tab.id);
      expect(app.activeController()?.getPrompt()?.kind).toBe("password");
    });
    expect(app.workspace.getSnapshot().tabs).toHaveLength(2);
    await expect.element(view.getByLabelText("Password", { exact: true })).toBeVisible();
  });

  it("waits for an opening runtime PTY, keeps the layout on close failure and waits for a successful retry", async () => {
    const hosts = fakeHosts();
    const host = (await hosts.saveHost({ label: "work", address: "reconnect.test" })).hosts[0]!.id;
    const store = fakeWorkspace();
    await store.save({
      tabs: [
        {
          id: "old",
          hostId: host,
          projectId: "project",
          kind: "terminal",
          title: "Old",
          tree: {
            kind: "pane",
            launch: {
              kind: "session",
              hostId: host,
              instance: "tmux:1:2",
              runtimeId: "$0",
              witness: 11,
            },
          },
        },
      ],
    });
    await store.saveNamed("New", {
      tabs: [
        {
          id: "new",
          hostId: null,
          projectId: "home",
          kind: "terminal",
          title: "New",
          tree: { kind: "pane", launch: { kind: "local" } },
        },
      ],
    });
    let allowOpening!: () => void;
    const opening = new Promise<void>((done) => {
      allowOpening = done;
    });
    let allowClose!: () => void;
    const closing = new Promise<void>((done) => {
      allowClose = done;
    });
    const close = vi
      .fn<() => Promise<void>>()
      .mockRejectedValueOnce(new Error("detach refused"))
      .mockImplementation(async () => closing);
    const open = vi.fn<SessionClient["open"]>(async (spec, size, events) => {
      if (spec.kind !== "runtime") return fakeSessions.open(spec, size, events);
      await opening;
      const session = await fakeSessions.open({ kind: "local", project: "home" }, size, events);
      vi.spyOn(session, "close").mockImplementation(close);
      return session;
    });
    const app = shell(hosts, { ...fakeSessions, open });
    await app.restoreWorkspace(store);
    await render(<Root shell={app} />);
    await vi.waitFor(() => expect(open).toHaveBeenCalledTimes(1));
    const old = app.activeController()!;
    const waiting = vi.spyOn(old, "waitForRuntimeOpen");
    app.setWorkspaceAction("open");
    const id = (await store.listNamed())[0]!.id;
    const failed = app.openNamedWorkspace(id).catch((error: unknown) => error);
    await vi.waitFor(() => expect(waiting).toHaveBeenCalled());
    expect(close).not.toHaveBeenCalled();
    allowOpening();
    expect(await failed).toEqual(new Error("Could not detach the current session: detach refused"));
    expect(app.activeController()).toBe(old);
    expect(open).toHaveBeenCalledTimes(1);
    const retry = app.openNamedWorkspace(id);
    await vi.waitFor(() => expect(close).toHaveBeenCalledTimes(2));
    expect(app.activeController()).toBe(old);
    allowClose();
    await retry;
    await vi.waitFor(() => expect(app.activeController()?.getStatus().kind).toBe("running"));
    expect(app.activeController()).not.toBe(old);
    expect(open).toHaveBeenCalledTimes(2);
  });

  it("waits for the old tmux client to end before the incoming snapshot attaches", async () => {
    fakeRuntimeControls.reset();
    const hosts = fakeHosts();
    const host = (await hosts.saveHost({ label: "work", address: "reconnect.test" })).hosts[0]!.id;
    const store = fakeWorkspace();
    const layout = {
      tabs: [
        {
          id: "build",
          hostId: host,
          projectId: "project",
          kind: "terminal" as const,
          title: "Build",
          tree: {
            kind: "pane" as const,
            launch: {
              kind: "session" as const,
              hostId: host,
              instance: fakeRuntimeControls.instance(host),
              runtimeId: "$0",
              witness: 1_700_000_100,
            },
          },
        },
      ],
    };
    await store.save(layout);
    await store.saveNamed("Build", layout);
    const app = shell(hosts, fakeSessions, fakeRuntimeClient);
    await app.restoreWorkspace(store);
    await render(<Root shell={app} />);
    await vi.waitFor(() => expect(app.activeController()?.getStatus().kind).toBe("running"));
    fakeRuntimeControls.holdEnds(true);
    try {
      app.setWorkspaceAction("open");
      const switching = app.openNamedWorkspace((await store.listNamed())[0]!.id);
      await vi.waitFor(() =>
        expect(fakeRuntimeControls.commands().some((c) => c.startsWith("detach "))).toBe(true),
      );
      expect(attaches()).toEqual(["attach $0"]);
      fakeRuntimeControls.releaseEnds();
      await switching;
      await vi.waitFor(() => expect(attaches()).toEqual(["attach $0", "attach $0"]));
    } finally {
      fakeRuntimeControls.holdEnds(false);
      fakeRuntimeControls.releaseEnds();
    }
  });

  it.each([
    ["$0", "running"],
    ["$99", "failed"],
  ] as const)(
    "opens the saved agent tab by the tmux key %s and leaves the previous shell running",
    async (runtimeId, status) => {
      fakeRuntimeControls.reset();
      const hosts = fakeHosts();
      await hosts.saveHost({ label: "work", address: "reconnect.test" });
      const store = fakeWorkspace();
      const closed = vi.fn<() => void>();
      const app = shell(
        hosts,
        {
          ...fakeSessions,
          open: async (spec, size, events) => {
            const session = await fakeSessions.open(spec, size, events);
            if (spec.kind === "local")
              vi.spyOn(session, "close").mockImplementation(async () => {
                closed();
              });
            return session;
          },
        },
        fakeRuntimeClient,
      );
      await app.restoreWorkspace(store);
      const screen = await render(<Root shell={app} />);
      const old = app.activeController()!;
      await vi.waitFor(() => expect(old.getStatus().kind).toBe("running"));
      const host = app.hosts.getSnapshot().view.hosts[0]!.id;
      await store.saveNamed("Build", {
        tabs: [
          {
            id: "build",
            hostId: host,
            projectId: "project",
            title: "Build",
            kind: "agent",
            tree: {
              kind: "pane",
              launch: {
                kind: "session",
                hostId: host,
                instance: fakeRuntimeControls.instance(host),
                runtimeId,
                witness: 1_700_000_100,
              },
            },
          },
        ],
        activeTab: "build",
      });
      app.setPaletteOpen(true);
      await screen.getByRole("option", { name: /Open workspace/u }).click();
      await screen.getByRole("button", { name: "Open", exact: true }).click();
      await vi.waitFor(() => expect(app.workspace.activeTab?.kind).toBe("agent"));
      await vi.waitFor(() => expect(app.activeController()?.getStatus().kind).toBe(status));
      expect(fakeRuntimeControls.commands()).toContain(`attach ${runtimeId}`);
      expect(fakeRuntimeControls.commands().filter((c) => /create|start/u.test(c))).toEqual([]);
      expect(old.getStatus().kind).toBe("running");
      expect(closed).not.toHaveBeenCalled();
      expect(app.workspace.getSharedSnapshot().tabs).toHaveLength(1);
    },
  );
});

describe("AppShell restore outcome", () => {
  it.each(["pane", "tab"])(
    "preserves an explicit saved %s folder through failure and lets the user repair it",
    async (source) => {
      const store = fakeWorkspace();
      await store.save({
        activeTab: "kept",
        tabs: [
          {
            id: "kept",
            title: "Analysis",
            projectId: "home",
            hostId: null,
            kind: "terminal",
            ...(source === "tab" ? { folder: "/gone" } : {}),
            tree: {
              kind: "pane",
              launch: { kind: "local", ...(source === "pane" ? { folder: "/gone" } : {}) },
            },
          },
        ],
      });
      const open = vi.fn<SessionClient["open"]>(async (spec, size, events) => {
        if (spec.kind === "local" && spec.folder === "/gone") {
          throw new SessionCommandError({
            code: "folder_unavailable",
            message: "Saved folder /gone no longer exists.",
          });
        }
        return fakeSessions.open(spec, size, events);
      });
      const made = shell(undefined, { ...fakeSessions, open });
      await made.restoreWorkspace(store);
      const view = await render(<Root shell={made} />);
      await expect.element(view.getByText("Saved folder /gone no longer exists.")).toBeVisible();
      expect(made.workspace.activeTab?.id).toBe("kept");
      expect(open.mock.calls.map(([spec]) => spec)).toEqual([
        { kind: "local", project: "home", folder: "/gone" },
      ]);
      await view.getByRole("textbox", { name: "New folder" }).fill("/fixed");
      await view.getByRole("button", { name: "Open in this folder" }).click();
      await vi.waitFor(() =>
        expect(made.workspace.terminal(made.workspace.activeTab!.focused)?.getStatus().kind).toBe(
          "running",
        ),
      );
      await expect
        .element(view.getByText("The previous local shell ended. A new shell is running."))
        .toBeVisible();
      expect(made.workspace.activeTab?.id).toBe("kept");
      await vi.waitFor(() =>
        expect(store.saved?.tabs[0]?.tree).toMatchObject({
          launch: { kind: "local", folder: "/fixed" },
        }),
      );
      await vi.waitFor(() => expect(store.saved?.tabs[0]?.folder).toBe("/fixed"));
      made.dispose();
      await view.unmount();
      const again = shell(undefined, { ...fakeSessions, open });
      await again.restoreWorkspace(store);
      const reopened = await render(<Root shell={again} />);
      await expect
        .element(reopened.getByText("The previous local shell ended. A new shell is running."))
        .toBeVisible();
      expect(open.mock.lastCall?.[0]).toEqual({
        kind: "local",
        project: "home",
        folder: "/fixed",
      });
    },
  );

  it.each(["/old", "/fixed"])(
    "repairs an explicit folder when the current project path is %s",
    async (projectPath) => {
      const projects = fakeProjects({
        home: "/home",
        folders: [
          { host: null, path: "/old" },
          { host: null, path: "/fixed" },
        ],
      });
      const { added: project } = await projects.add({
        host: null,
        path: projectPath,
        name: "Work",
      });
      const store = fakeWorkspace();
      await store.save({
        activeTab: "work",
        tabs: [
          {
            id: "work",
            title: "Work",
            projectId: project.id,
            hostId: null,
            kind: "terminal",
            folder: "/old",
            tree: { kind: "pane", launch: { kind: "local" } },
          },
        ],
      });
      const open = vi.fn<SessionClient["open"]>(async (spec, size, events) => {
        if (spec.kind === "local" && spec.folder === "/old")
          throw new SessionCommandError({
            code: "folder_unavailable",
            message: "Saved project folder is gone",
          });
        return fakeSessions.open(spec, size, events);
      });
      const make = () => shell(undefined, { ...fakeSessions, open }, undefined, projects);
      const first = make();
      await first.projects.load();
      await first.restoreWorkspace(store);
      const view = await render(<Root shell={first} />);
      await view.getByRole("button", { name: "Choose another folder" }).click();
      await expect.element(view.getByRole("dialog", { name: "Change path of Work" })).toBeVisible();
      // Cancelling must not apply the existing project path to the saved pane.
      await view.getByRole("button", { name: "Cancel", exact: true }).click();
      expect(open.mock.lastCall?.[0]).toMatchObject({ folder: "/old" });
      await view.getByRole("button", { name: "Choose another folder" }).click();
      const folder = view.getByRole("textbox", { name: "Folder", exact: true });
      await folder.fill("/fixed");
      await view.getByRole("button", { name: "Save", exact: true }).click();
      await vi.waitFor(() =>
        expect(open.mock.lastCall?.[0]).toMatchObject({ folder: "/fixed", project: project.id }),
      );
      await vi.waitFor(() =>
        expect(store.saved?.tabs[0]).toMatchObject({
          folder: "/fixed",
          tree: { launch: { folder: "/fixed" } },
        }),
      );
      first.dispose();
      await view.unmount();
      const second = make();
      await second.projects.load();
      await second.restoreWorkspace(store);
      const next = await render(<Root shell={second} />);
      await expect
        .element(next.getByText("The previous local shell ended. A new shell is running."))
        .toBeVisible();
      expect(open.mock.lastCall?.[0]).toEqual({
        kind: "local",
        folder: "/fixed",
        project: project.id,
      });
    },
  );

  it("persists an SSH repair only after native open, while other workspace changes keep saving", async () => {
    const hosts = fakeHosts();
    const hostId = (await hosts.saveHost({ label: "Build", address: "reconnect.test" })).hosts[0]!
      .id;
    const store = fakeWorkspace();
    await store.save({
      activeTab: "kept",
      tabs: [
        {
          id: "kept",
          title: "Build",
          hostId,
          projectId: "api",
          kind: "terminal",
          folder: "/legacy",
          tree: {
            kind: "pane",
            launch: { kind: "host", hostId, transport: "plainSsh", folder: "/original" },
          },
        },
      ],
    });
    let confirm!: () => void;
    const pending = new Promise<void>((done) => {
      confirm = done;
    });
    const open = vi.fn<SessionClient["open"]>(async (spec, size, events) => {
      if (spec.kind === "host") {
        if (spec.folder !== "/correct")
          throw new SessionCommandError({
            code: "folder_unavailable",
            message: `Could not enter ${spec.folder}`,
          });
        await pending;
      }
      return fakeSessions.open(spec, size, events);
    });
    const app = shell(hosts, { ...fakeSessions, open });
    await app.restoreWorkspace(store);
    const view = await render(<Root shell={app} />);
    const field = view.getByRole("textbox", { name: "New folder" });
    const submit = view.getByRole("button", { name: "Open in this folder" });
    await expect.element(field).toBeVisible();
    const overlong = "/" + "\u754c".repeat(1366);
    await field.fill(overlong);
    await submit.click();
    const input = field.element();
    expect(input instanceof HTMLInputElement && input.validationMessage).toContain(
      "4096 UTF-8 bytes",
    );
    expect(open).toHaveBeenCalledTimes(1);

    await field.fill("/still-gone");
    await submit.click();
    await expect.element(view.getByText("Could not enter /still-gone")).toBeVisible();
    const saved = (title: string, folder: string) =>
      expect(store.saved?.tabs[0]).toMatchObject({
        title,
        folder: "/legacy",
        tree: { launch: { folder } },
      });
    app.workspace.renameTab("kept", "After failure");
    await vi.waitFor(() => saved("After failure", "/original"));
    await field.fill("/correct");
    await submit.click();
    await vi.waitFor(() => expect(open).toHaveBeenCalledTimes(3));
    app.workspace.renameTab("kept", "While opening");
    await vi.waitFor(() => saved("While opening", "/original"));
    confirm();
    await vi.waitFor(() => saved("While opening", "/correct"));
    await view.unmount();
    app.dispose();
    const next = shell(hosts, { ...fakeSessions, open });
    await next.restoreWorkspace(store);
    await render(<Root shell={next} />);
    await vi.waitFor(() => expect(open).toHaveBeenCalledTimes(4));
    expect(open.mock.lastCall?.[0]).toMatchObject({ kind: "host", hostId, folder: "/correct" });
  });

  it.each([false, true])(
    "uses the confirmed project folder after an inline SSH repair failed (explicit folder: %s)",
    async (explicit) => {
      const hosts = fakeHosts();
      const hostId = (await hosts.saveHost({ label: "Build", address: "reconnect.test" })).hosts[0]!
        .id;
      const projects = fakeProjects({
        hosts: () => [hostId],
        folders: ["/old", "/fixed", "/moved"].map((path) => ({ host: hostId, path })),
      });
      const { added: project } = await projects.add({ host: hostId, path: "/old", name: "Work" });
      const store = fakeWorkspace();
      const launch = { kind: "host", hostId, transport: "plainSsh" } as const;
      await store.save({
        activeTab: "work",
        tabs: [
          {
            id: "work",
            title: "Work",
            projectId: project.id,
            hostId,
            kind: "terminal",
            tree: { kind: "pane", launch: { ...launch, ...(explicit ? { folder: "/old" } : {}) } },
          },
        ],
      });
      const attempts: string[] = [];
      const open = vi.fn<SessionClient["open"]>(async (spec, size, events) => {
        if (spec.kind === "host") {
          const folder =
            spec.folder ?? (await projects.list()).find((p) => p.id === spec.project)!.path;
          attempts.push(folder);
          if (folder !== "/fixed" && folder !== "/moved") {
            throw new SessionCommandError({
              code: "folder_unavailable",
              message: "Missing " + folder,
            });
          }
        }
        return fakeSessions.open(spec, size, events);
      });
      const make = () => shell(hosts, { ...fakeSessions, open }, undefined, projects);
      const first = make();
      await first.projects.load();
      await first.restoreWorkspace(store);
      const view = await render(<Root shell={first} />);
      await view.getByRole("textbox", { name: "New folder" }).fill("/typo");
      await view.getByRole("button", { name: "Open in this folder" }).click();
      await expect.element(view.getByText("Missing /typo")).toBeVisible();
      const choose = view.getByRole("button", { name: "Choose another folder" });
      await choose.click();
      await view.getByRole("button", { name: "Cancel", exact: true }).click();
      await view.getByRole("button", { name: "Retry", exact: true }).click();
      await vi.waitFor(() => expect(attempts).toEqual(["/old", "/typo", "/typo"]));
      await choose.click();
      await view.getByRole("textbox", { name: "Folder", exact: true }).fill("/fixed");
      await view.getByRole("button", { name: "Save", exact: true }).click();
      await vi.waitFor(() => expect(attempts).toEqual(["/old", "/typo", "/typo", "/fixed"]));
      await vi.waitFor(() =>
        expect(
          first.workspace.terminal(first.workspace.activeTab!.focused)?.getStatus(),
        ).toMatchObject({ kind: "running" }),
      );
      await vi.waitFor(() =>
        expect(store.saved?.tabs[0]?.tree).toEqual({
          kind: "pane",
          launch: { ...launch, ...(explicit ? { folder: "/fixed" } : {}) },
        }),
      );
      first.dispose();
      await view.unmount();
      await projects.setPath(project.id, "/moved");
      const second = make();
      await second.projects.load();
      await second.restoreWorkspace(store);
      await render(<Root shell={second} />);
      await vi.waitFor(() => expect(attempts[4]).toBe(explicit ? "/fixed" : "/moved"));
    },
  );

  it("opens two cold SSH panes on their own channels and skips startup on folder repair", async () => {
    const hosts = fakeHosts();
    const snippets = fakeSnippets(() => ["snippet-1"]);
    await snippets.save({ name: "Agent", body: "start-agent" });
    const startup = vi.spyOn(snippets, "startup");
    const {
      hosts: [host],
    } = await hosts.saveHost({
      label: "Build",
      address: "reconnect.test",
      startup: ["snippet-1"],
    });
    const hostId = host!.id;
    const projects = fakeProjects({
      hosts: () => [hostId],
      folders: [{ host: hostId, path: "/fixed" }],
    });
    const { added: project } = await projects.add({
      host: hostId,
      path: "/fixed",
      name: "Build files",
    });
    const check = vi.spyOn(projects, "check").mockRejectedValue(new Error("SFTP is disabled"));
    const checkPath = vi
      .spyOn(projects, "checkPath")
      .mockRejectedValue(new Error("SFTP is disabled"));
    const store = fakeWorkspace();
    const pane = { kind: "pane", launch: { kind: "host", hostId, transport: "plainSsh" } } as const;
    await store.save({
      activeTab: "split",
      tabs: [
        {
          id: "split",
          title: "Remote",
          kind: "terminal",
          projectId: project.id,
          hostId,
          folder: "/gone",
          tree: { kind: "split", direction: "row", sizes: [0.5, 0.5], children: [pane, pane] },
        },
      ],
    });
    const open = vi.fn<SessionClient["open"]>(async (spec, size, events) => {
      if (spec.kind === "host" && spec.folder === "/gone") {
        throw new SessionCommandError({
          code: "folder_unavailable",
          message: "Could not enter /gone",
        });
      }
      return fakeSessions.open(spec, size, events);
    });
    const app = shell(hosts, { ...fakeSessions, open }, undefined, projects, snippets);
    await app.projects.load();
    await app.restoreWorkspace(store);
    const view = await render(<Root shell={app} />);
    await vi.waitFor(() => expect(open).toHaveBeenCalledTimes(2));
    const destination = { kind: "host", hostId, project: project.id };
    expect(open.mock.calls.map(([spec]) => spec)).toMatchObject([
      { ...destination, folder: "/gone" },
      { ...destination, folder: "/gone" },
    ]);
    expect(check).not.toHaveBeenCalled();
    expect(checkPath).not.toHaveBeenCalled();
    const repair = async (path: string, remaining: number) => {
      const fields = view.getByRole("textbox", { name: "New folder" });
      await vi.waitFor(() => expect(fields.elements()).toHaveLength(remaining));
      await fields.first().fill(path);
      await expect.element(fields.first()).toHaveFocus();
      await expect.element(fields.first()).toHaveValue(path);
      await view.getByRole("button", { name: "Open in this folder" }).first().click();
      await vi.waitFor(() =>
        expect(
          open.mock.calls.some(
            ([spec]) => spec.kind === "host" && spec.folder === path && spec.hostId === hostId,
          ),
        ).toBe(true),
      );
    };
    await repair("/one", 2);
    await vi.waitFor(() => {
      const statuses: string[] = [];
      app.workspace.forEachTerminal((terminal) => statuses.push(terminal.getStatus().kind));
      expect(statuses.toSorted()).toEqual(["failed", "running"]);
    });
    await repair("/two", 1);
    await vi.waitFor(() =>
      expect(store.saved?.tabs[0]?.tree).toMatchObject({
        children: [{ launch: { folder: "/one" } }, { launch: { folder: "/two" } }],
      }),
    );
    expect(check).not.toHaveBeenCalled();
    expect(checkPath).not.toHaveBeenCalled();
    app.dispose();
    await view.unmount();
    const next = shell(hosts, { ...fakeSessions, open }, undefined, projects, snippets);
    await next.projects.load();
    await next.restoreWorkspace(store);
    await render(<Root shell={next} />);
    await vi.waitFor(() =>
      expect(open.mock.calls.slice(-2).map(([spec]) => spec)).toMatchObject([
        { ...destination, folder: "/one" },
        { ...destination, folder: "/two" },
      ]),
    );
    expect(startup).not.toHaveBeenCalled();
  });

  it("starts a fresh local process and explains what happened to the previous shell", async () => {
    const store = fakeWorkspace();
    await store.save({
      tabs: [
        {
          id: "local-tab",
          title: "",
          hostId: null,
          projectId: "home",
          kind: "terminal",
          tree: { kind: "pane", launch: { kind: "local" } },
        },
      ],
    });
    const open = vi.fn<SessionClient["open"]>((...args) => fakeSessions.open(...args));
    const first = shell(undefined, { ...fakeSessions, open });
    await first.restoreWorkspace(store);
    const initial = await render(<Root shell={first} />);
    await expect
      .element(initial.getByText("The previous local shell ended. A new shell is running."))
      .toBeVisible();
    const firstSession = await open.mock.results[0]!.value;
    first.dispose();
    await initial.unmount();
    const second = shell(undefined, { ...fakeSessions, open });
    await second.restoreWorkspace(store);
    const reopened = await render(<Root shell={second} />);
    await expect
      .element(reopened.getByText("The previous local shell ended. A new shell is running."))
      .toBeVisible();
    expect((await open.mock.results[1]!.value).id).not.toBe(firstSession.id);
  });

  it("keeps an ended tmux session in its saved tab without sending a create or agent start", async () => {
    fakeRuntimeControls.reset();
    const hosts = fakeHosts();
    const { id: host } = (await hosts.saveHost({ label: "Work", address: "work.test" })).hosts[0]!;
    const store = fakeWorkspace();
    await store.save({
      activeTab: "ended",
      tabs: [
        {
          id: "ended",
          title: "Build",
          hostId: host,
          projectId: "project",
          kind: "terminal",
          tree: {
            kind: "pane",
            launch: {
              kind: "session",
              hostId: host,
              instance: fakeRuntimeControls.instance(host),
              runtimeId: "$99",
              witness: 1700000100,
            },
          },
        },
      ],
    });
    const made = shell(hosts, fakeSessions, fakeRuntimeClient);
    await made.restoreWorkspace(store);
    const view = await render(<Root shell={made} />);
    await expect
      .element(view.getByRole("heading", { name: "This session has ended on Work" }))
      .toBeVisible();
    await expect.element(view.getByRole("button", { name: "New session" })).toBeVisible();
    expect(made.workspace.activeTab?.id).toBe("ended");
    expect(fakeRuntimeControls.commands().filter((c) => /create|start|agent/iu.test(c))).toEqual(
      [],
    );
  });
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

  describe.each([
    ["launch restore", false],
    ["New local terminal, then Restore session", true],
  ])("one valid tab and one the store would drop (%s)", (_name, held) => {
    it("pauses saving, keeps the snapshot with the rejected row, and saves again after a repaired restore", async () => {
      localStorage.setItem(
        "tauminus.e2e.workspace",
        JSON.stringify({
          tabs: [row("good", "terminal"), row("bad", "")],
          activeTab: "good",
          selections: [],
        }),
      );
      try {
        const store = fakeWorkspace({ storage: localStorage });
        const kept = structuredClone(store.saved);
        expect(kept?.tabs.map((t) => t.id)).toEqual(["good", "bad"]);
        const app = shell();
        await app.restoreWorkspace(store, !held);
        if (held) await app.restoreSession();

        // The good tab is open and Start says what is left, and that saving waits.
        const state = app.start.getSnapshot().restore;
        expect(state.kind).toBe("partial");
        expect(restoreUnavailable(state)).toMatch(
          /1 tab could not be kept by the store and stays as saved\. The rest stays saved, and changes in this window are not saved for now$/u,
        );
        app.workspace.newTab(HOME_TERMINAL);
        app.workspace.split("row");
        await settle();
        await store.close();
        // Nothing was saved, and the snapshot, rejected row included, is whole.
        expect(store.saves).toBe(0);
        expect(store.saved).toEqual(kept);

        // After a repair, a later launch restores it and saving resumes.
        const repaired = fakeWorkspace();
        const seed = shell();
        await seed.restoreWorkspace(repaired);
        await settle();
        const next = shell();
        await next.restoreWorkspace(repaired);
        expect(next.start.getSnapshot().restore).toEqual({ kind: "open" });
        const saves = repaired.saves;
        next.workspace.newTab(HOME_TERMINAL);
        await settle();
        expect(repaired.saves).toBeGreaterThan(saves);
      } finally {
        localStorage.removeItem("tauminus.e2e.workspace");
      }
    });
  });

  it("keeps saving when the failed tabs are ones the store can hold", async () => {
    localStorage.setItem(
      "tauminus.e2e.workspace",
      JSON.stringify({
        tabs: [row("good", "terminal"), row("no-kind", null)],
        activeTab: "good",
        selections: [],
      }),
    );
    try {
      const store = fakeWorkspace({ storage: localStorage });
      const app = shell();
      await app.restoreWorkspace(store);
      const state = app.start.getSnapshot().restore;
      expect(state.kind).toBe("partial");
      expect(restoreUnavailable(state)).not.toMatch(/not saved/u);
      app.workspace.newTab(HOME_TERMINAL);
      await settle();
      expect(store.saves).toBeGreaterThan(0);
      // The tab that did not load is written back after the open ones.
      expect(store.saved?.tabs.map((t) => t.id).at(-1)).toBe("no-kind");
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
      /could not be read: state.db is locked\. Tabs in this window are not saved until it opens\. Restore tries again/u,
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

  it("restores a Herdr tab waiting for the person: no Herdr command runs until Rescan", async () => {
    fakeRuntimeControls.reset();
    const hosts = fakeHosts();
    await hosts.saveHost({ label: "work", address: "reconnect.test" });
    const store = fakeWorkspace();
    const first = shell(hosts, fakeSessions, fakeRuntimeClient);
    await first.restoreWorkspace(store);
    await render(<Root shell={first} />);
    const { id } = first.hosts.getSnapshot().view.hosts[0]!;
    const witness = 1_700_000_000_123;
    fakeRuntimeControls.herdr(id, [{ id: "t1", name: "train", witness }]);
    const key = { instance: "herdr:core", runtimeId: "t1" };
    first.attachRuntimeSession(id, key, witness, undefined, { session: "train", space: "s1" });
    await vi.waitFor(() => expect(herdr()).toEqual(["herdr attach t1"]));
    await settle();
    expect(store.saved!.tabs.at(-1)!.tree).toMatchObject({
      kind: "pane",
      launch: { kind: "session", hostId: id, ...key, witness },
    });
    first.dispose();

    // The app starts again: every Herdr command can start a stopped core, so
    // the tab says so and waits.
    const fresh = shell(hosts, fakeSessions, fakeRuntimeClient);
    await fresh.restoreWorkspace(store);
    const screen = await render(<Root shell={fresh} />);
    await expect
      .element(screen.getByText("Waiting for you. Rescan or start the Herdr core on work."))
      .toBeVisible();
    const pane = fresh.workspace.activeTab!.focused;
    expect(fresh.workspace.terminal(pane)?.getStatus()).toMatchObject({
      kind: "failed",
      waiting: true,
    });
    expect(herdr()).toEqual(["herdr attach t1"]);

    await screen.getByRole("button", { name: "Start core" }).click();
    await expect
      .element(screen.getByText("The Herdr core runs on work. Rescan to attach."))
      .toBeVisible();
    expect(herdr()).toEqual(["herdr attach t1", `herdr-start ${id}`]);

    await screen.getByRole("button", { name: "Rescan" }).click();
    await vi.waitFor(() =>
      expect(fresh.workspace.terminal(pane)?.getStatus().kind).toBe("running"),
    );
    expect(herdr()).toEqual(["herdr attach t1", `herdr-start ${id}`, "herdr attach t1"]);
  });

  it("attaches a waiting Herdr tab again when its terminal is attached from the tree", async () => {
    fakeRuntimeControls.reset();
    const hosts = fakeHosts();
    await hosts.saveHost({ label: "work", address: "reconnect.test" });
    const store = fakeWorkspace();
    const first = shell(hosts, fakeSessions, fakeRuntimeClient);
    await first.restoreWorkspace(store);
    await render(<Root shell={first} />);
    const { id } = first.hosts.getSnapshot().view.hosts[0]!;
    const witness = 1_700_000_000_123;
    fakeRuntimeControls.herdr(id, [{ id: "t1", name: "train", witness }]);
    const key = { instance: "herdr:core", runtimeId: "t1" };
    first.attachRuntimeSession(id, key, witness);
    await vi.waitFor(() => expect(fakeRuntimeControls.commands()).toContain("herdr attach t1"));
    await settle();
    first.dispose();

    const fresh = shell(hosts, fakeSessions, fakeRuntimeClient);
    await fresh.restoreWorkspace(store);
    await render(<Root shell={fresh} />);
    const pane = fresh.workspace.activeTab!.focused;
    await vi.waitFor(() =>
      expect(fresh.workspace.terminal(pane)?.getStatus()).toMatchObject({ waiting: true }),
    );
    const before = fresh.workspace.getSnapshot().tabs.length;
    // The person chose this terminal: its waiting tab attaches, no second tab.
    expect(fresh.attachRuntimeSession(id, key, witness).ok).toBe(true);
    await vi.waitFor(() =>
      expect(fresh.workspace.terminal(pane)?.getStatus().kind).toBe("running"),
    );
    expect(fresh.workspace.getSnapshot().tabs).toHaveLength(before);
    expect(fakeRuntimeControls.commands().filter((c) => c === "herdr attach t1")).toHaveLength(2);
  });

  it("restores a session pane by attaching its key and never creates", async () => {
    fakeRuntimeControls.reset();
    const hosts = fakeHosts();
    await hosts.saveHost({ label: "work", address: "reconnect.test" });
    const store = fakeWorkspace();
    const first = shell(hosts);
    await first.restoreWorkspace(store);
    await render(<Root shell={first} />);
    const { id } = first.hosts.getSnapshot().view.hosts[0]!;
    // `$0` has two windows with one pane each: it attaches through control mode.
    first.attachRuntimeSession(
      id,
      { instance: fakeRuntimeControls.instance(id), runtimeId: "$0" },
      1_700_000_100,
    );
    await vi.waitFor(() => expect(first.workspace.paneCount).toBe(3));
    await settle();
    // One pane per tab is kept: the session by its key, not one pane per window.
    const saved = store.saved!.tabs.at(-1)!;
    expect(saved.tree).toEqual({
      kind: "pane",
      launch: {
        kind: "session",
        hostId: id,
        instance: fakeRuntimeControls.instance(id),
        runtimeId: "$0",
        witness: 1_700_000_100,
      },
    });
    const before = fakeRuntimeControls.commands();
    first.dispose();

    const open = vi.fn<SessionClient["open"]>((...args) => fakeSessions.open(...args));
    const fresh = shell(hosts, { open });
    await fresh.restoreWorkspace(store);
    await render(<Root shell={fresh} />);
    expect(fresh.workspace.focusedSpec()).toMatchObject({ kind: "runtime", hostId: id });
    await vi.waitFor(() => expect(open).toHaveBeenCalled());
    // Restoring attached the session by its key.
    await vi.waitFor(() =>
      expect(fakeRuntimeControls.commands().slice(before.length)).toContain("attach $0"),
    );
    expect(fakeRuntimeControls.commands().join("\n")).not.toContain("create");
  });

  it("restores a tab the person detached as detached, and attaches nothing until they do", async () => {
    fakeRuntimeControls.reset();
    const hosts = fakeHosts();
    await hosts.saveHost({ label: "work", address: "reconnect.test" });
    const store = fakeWorkspace();
    const first = shell(hosts, fakeSessions, fakeRuntimeClient);
    await first.restoreWorkspace(store);
    await render(<Root shell={first} />);
    const { id } = first.hosts.getSnapshot().view.hosts[0]!;
    first.attachRuntimeSession(
      id,
      { instance: fakeRuntimeControls.instance(id), runtimeId: "$0" },
      1_700_000_100,
    );
    await vi.waitFor(() => expect(first.workspace.paneCount).toBe(3));
    await vi.waitFor(() => expect(first.runtimeTabs.focused()).toMatchObject({ kind: "control" }));
    first.commands.run("tmux.detach");
    await vi.waitFor(() => expect(first.focusedDetached()).toBe(true));
    await vi.waitFor(() =>
      expect(store.saved!.tabs.at(-1)!.tree).toMatchObject({
        kind: "pane",
        launch: { kind: "session", runtimeId: "$0", detached: true },
      }),
    );
    first.dispose();
    const before = attaches().length;

    // The app starts again: the tab is detached, and nothing attaches.
    const fresh = shell(hosts, fakeSessions, fakeRuntimeClient);
    await fresh.restoreWorkspace(store);
    await render(<Root shell={fresh} />);
    await vi.waitFor(() => expect(fresh.focusedDetached()).toBe(true));
    await new Promise((resolve) => setTimeout(resolve, 100));
    expect(attaches()).toHaveLength(before);
    const tab = fresh.workspace.activeTab!;
    expect(fresh.workspace.terminal(tab.focused)!.getStatus().kind).toBe("exited");
    // It keeps being saved as detached.
    expect(store.saved!.tabs.at(-1)!.tree).toMatchObject({ launch: { detached: true } });
    // The person attaches it: the same key, and the bit is gone.
    fresh.commands.run("tmux.attachAgain");
    await vi.waitFor(() => expect(attaches()).toHaveLength(before + 1));
    await vi.waitFor(() => expect(fresh.focusedDetached()).toBe(false));
    await vi.waitFor(() =>
      expect(store.saved!.tabs.at(-1)!.tree).not.toMatchObject({ launch: { detached: true } }),
    );
  });

  it("keeps the tab of a session whose server restarted, with the cause and New session", async () => {
    fakeRuntimeControls.reset();
    const hosts = fakeHosts();
    await hosts.saveHost({ label: "work", address: "reconnect.test" });
    const store = fakeWorkspace();
    const first = shell(hosts);
    await first.restoreWorkspace(store);
    const { id } = first.hosts.getSnapshot().view.hosts[0]!;
    first.attachRuntimeSession(
      id,
      { instance: fakeRuntimeControls.instance(id), runtimeId: "$1" },
      1_700_000_101,
    );
    await vi.waitFor(() => expect(first.workspace.paneCount).toBe(2));
    await settle();
    first.dispose();
    // The server restarts while the app is away.
    fakeRuntimeControls.restart(id);

    const fresh = shell(hosts);
    await fresh.restoreWorkspace(store);
    const tab = fresh.workspace.activeTab!;
    const controller = fresh.workspace.terminal(tab.focused)!;
    const view = await render(
      <div style={{ height: 600, width: 1200 }}>
        <Root shell={fresh} />
      </div>,
    );
    await expect
      .element(view.getByRole("heading", { name: /This session is gone from/u }))
      .toBeVisible();
    // Nothing attached, nothing created, and the tab is still here.
    expect(fakeRuntimeControls.commands().join("\n")).not.toContain("create");
    expect(fresh.workspace.getSnapshot().tabs.map(({ id: tabId }) => tabId)).toContain(tab.id);
    expect(controller.getStatus()).toMatchObject({ kind: "failed", code: "session_changed" });
    await view.getByRole("button", { name: "New session" }).click();
    // An explicit create, in a tab of its own; the old tab stays.
    await vi.waitFor(() =>
      expect(fakeRuntimeControls.commands().filter((c) => c.startsWith("create"))).toHaveLength(1),
    );
    expect(fresh.workspace.getSnapshot().tabs).toHaveLength(3);
    expect(fresh.workspace.getSnapshot().tabs.map(({ id: tabId }) => tabId)).toContain(tab.id);
  });

  it("keeps a session pane whose key does not read as a placeholder", async () => {
    const hosts = fakeHosts();
    await hosts.saveHost({ label: "work", address: "reconnect.test" });
    const store = fakeWorkspace();
    const first = shell(hosts);
    await first.restoreWorkspace(store);
    const { id } = first.hosts.getSnapshot().view.hosts[0]!;
    first.dispose();
    const hostile = [
      { instance: "", runtimeId: "$0", witness: 1 },
      { instance: "tmux:1:2", runtimeId: "", witness: 1 },
      { instance: "tmux:1:2", runtimeId: "$0", witness: -1 },
      { instance: "tmux:1:2", runtimeId: "$0", witness: 1.5 },
      { instance: "tmux:1:2", runtimeId: "$0", witness: null },
    ];
    for (const key of hostile) {
      const damaged: WorkspacesClient = {
        ...store,
        load: async () => {
          const view = await store.load();
          const tab = {
            id: "t1",
            title: "",
            hostId: id,
            projectId: "home",
            kind: "terminal" as const,
            folder: null,
            tree: {
              kind: "pane" as const,
              launch: { kind: "session" as const, hostId: id, ...key },
            },
          };
          return {
            ...view,
            workspace: { ...view.workspace, tabs: [tab], activeTab: "t1" },
          };
        },
      };
      const fresh = shell(hosts);
      // oxlint-disable-next-line no-await-in-loop -- each shell restores on its own
      await fresh.restoreWorkspace(damaged);
      expect(fresh.workspace.templates().at(-1)).toMatchObject({
        kind: "pane",
        spec: { kind: "unavailable" },
      });
    }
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

  it("restores one diff per project file and returns to the invoking tab", async () => {
    const store = fakeWorkspace();
    const app = shell();
    await app.restoreWorkspace(store);
    app.workspace.newTab(HOME_TERMINAL);
    const project = { id: HOME_TERMINAL.project, host: null, path: "/demo" };
    const source = app.workspace.activeTab!.id;
    app.workspace.openDiff(project, "file.ts", "staged", "file.ts");
    const original = app.workspace.activeTab!.id;
    app.workspace.newTab(HOME_TERMINAL);
    app.workspace.openDiff(project, "file.ts", "unstaged", "file.ts");
    expect(app.workspace.activeTab?.opener).toBe(source);
    app.workspace.moveTabTo(original, source);
    expect(app.workspace.activeTab!.id).toBe(original);
    expect(app.workspace.getSnapshot().tabs.filter((tab) => tab.diff)).toHaveLength(1);
    await settle();
    const projects = fakeProjects({ home: "/demo" });
    const fresh = shell(undefined, undefined, undefined, projects);
    await fresh.projects.load();
    const git = new FakeGitClient();
    let text = "before restoring";
    vi.spyOn(git, "diff").mockImplementation(async () => ({
      path: "file.ts",
      origPath: null,
      content: {
        kind: "patch",
        stats: { additions: 1, deletions: 0, binary: false },
        hunks: [
          {
            header: "@@ -0,0 +1 @@",
            oldStart: 0,
            oldCount: 0,
            newStart: 1,
            newCount: 1,
            lines: [{ kind: "addition", text, newLine: 1, oldLine: null, noNewline: false }],
          },
        ],
      },
    }));
    const inspector = new InspectorStore({ ...tauriInspector, context: async () => "test" }, git);
    const reused = fresh.workspace.openDiff(project, "file.ts", "unstaged", "file.ts")!;
    const view = await render(<Root shell={fresh} inspector={inspector} />);
    await expect.element(view.getByText("before restoring", { exact: true })).toBeVisible();
    text = "changed on disk";
    await fresh.restoreWorkspace(store);
    await expect.element(view.getByText("changed on disk", { exact: true })).toBeVisible();
    expect(fresh.workspace.activeTab).toMatchObject({
      id: reused,
      opener: source,
      diff: { path: "file.ts", scope: "unstaged", root: "/demo", editorPath: "file.ts" },
    });
    await expect
      .element(view.getByRole("button", { name: "Split pane", exact: true }))
      .toBeDisabled();
    await expect.element(view.getByRole("button", { name: "New tab", exact: true })).toBeDisabled();
    const before = fresh.workspace.activeTab!.root;
    fresh.commands.run("pane.splitRight");
    expect(fresh.workspace.activeTab!.root).toEqual(before);
    fresh.workspace.closeTab(reused);
    expect(fresh.workspace.activeTab!.id).toBe(source);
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
      ...fakeWorkspace(),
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
