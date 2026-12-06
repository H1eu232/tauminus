// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { afterEach, expect, it, vi } from "vitest";
import { render } from "vitest-browser-react";
import { fakeSessions } from "@/ipc/fake.ts";
import { fakeHosts } from "@/ipc/fake-hosts.ts";
import { fakeRuntimeClient, fakeRuntimeControls } from "@/ipc/fake-runtime.ts";
import { fakeSettings } from "@/ipc/fake-settings.ts";
import { fakeSnippets } from "@/ipc/fake-snippets.ts";
import { fakeUpdates } from "@/ipc/fake-updates.ts";
import { fakeVault } from "@/ipc/fake-vault.ts";
import { fakeWorkspace } from "@/ipc/fake-workspace.ts";
import type { SessionClient } from "@/ipc/index.ts";
import { Root } from "./Root.tsx";
import { AppShell, specFor } from "./shell.ts";
import "./styles.css";

let app: AppShell;
afterEach(() => app?.dispose());

function makeShell(
  hosts: ReturnType<typeof fakeHosts>,
  sessions: SessionClient,
  snippets = fakeSnippets(() => []),
) {
  app = new AppShell({
    hosts,
    sessions,
    snippets,
    vault: fakeVault(),
    runtime: fakeRuntimeClient,
    settings: fakeSettings(),
    updates: {
      ...fakeUpdates(undefined),
      version: async () => ({
        current: "0.1.0",
        startupError: null,
        startupUnresolved: false,
        ready: { current: "0.1.0", version: "0.2.0", postponed: false, error: null },
      }),
    },
    storage: undefined,
    root: document.documentElement,
    userAgent: "test",
    clipboard: undefined,
  });
}

it.each(["ssh", "mosh"] as const)(
  "opening a named %s workspace skips the host's startup snippet",
  async (protocol) => {
    const hosts = fakeHosts();
    const snippets = fakeSnippets(() => ["snippet-1"]);
    await snippets.save({ name: "Agent", body: "start-agent" });
    const startup = vi.spyOn(snippets, "startup");
    const {
      hosts: [host],
    } = await hosts.saveHost({
      label: "Build",
      address: "reconnect.test",
      protocol,
      startup: ["snippet-1"],
    });
    const store = fakeWorkspace();
    const hostId = host!.id;
    await store.saveNamed("Remote", {
      tabs: [
        {
          id: "work",
          title: "Work",
          kind: "terminal",
          projectId: "build",
          hostId,
          tree: { kind: "pane", launch: { kind: "host", hostId, transport: protocol } },
        },
      ],
      activeTab: "work",
    });
    makeShell(hosts, fakeSessions, snippets);
    await app.restoreWorkspace(store);
    const view = await render(<Root shell={app} />);
    app.setWorkspaceAction("open");
    await view.getByRole("button", { name: "Open", exact: true }).click();
    await vi.waitFor(() => {
      expect(app.activeController()?.spec.kind).toBe(protocol === "ssh" ? "host" : "mosh");
      expect(app.activeController()?.getStatus().kind).toBe("running");
    });
    expect(startup).not.toHaveBeenCalled();
    // The same host and snippet execute on an intentional new connection.
    const spec = specFor(host!);
    if (typeof spec === "string") throw new Error(spec);
    app.connect(spec);
    await vi.waitFor(() => expect(startup).toHaveBeenCalledWith(hostId));
  },
);

it("counts retained shells in Quit and update Restart, then removes an exited shell", async () => {
  fakeRuntimeControls.reset();
  const hosts = fakeHosts();
  const {
    hosts: [host],
  } = await hosts.saveHost({ label: "Build", address: "reconnect.test" });
  const hostId = host!.id;
  const store = fakeWorkspace();
  let exitLocal: (() => void) | undefined;
  makeShell(hosts, {
    ...fakeSessions,
    async open(spec, size, events) {
      if (spec.kind === "local") exitLocal = () => events.onExit(0);
      return fakeSessions.open(spec, size, events);
    },
  });
  await app.restoreWorkspace(store);
  const view = await render(<Root shell={app} />);
  await vi.waitFor(() => expect(app.activeController()?.getStatus().kind).toBe("running"));
  const spec = specFor(host!);
  if (typeof spec === "string") throw new Error(spec);
  app.connect(spec);
  await vi.waitFor(() => expect(app.activeController()?.getStatus().kind).toBe("running"));
  app.connect({
    kind: "serial",
    port: {
      path: "COM4",
      baud: 9600,
      dataBits: 8,
      parity: "none",
      stopBits: 1,
      flow: "none",
      encoding: "UTF-8",
    },
  });
  await vi.waitFor(() => expect(app.activeController()?.getStatus().kind).toBe("running"));
  await store.saveNamed("Tmux", {
    activeTab: "tmux",
    tabs: [
      {
        id: "tmux",
        hostId,
        title: "Tmux",
        projectId: "build",
        kind: "terminal",
        tree: {
          kind: "pane",
          launch: {
            kind: "session",
            hostId,
            instance: fakeRuntimeControls.instance(hostId),
            runtimeId: "$0",
            witness: 1_700_000_100,
          },
        },
      },
    ],
  });
  app.setWorkspaceAction("open");
  await view.getByRole("button", { name: "Open", exact: true }).click();
  await vi.waitFor(() => expect(app.activeController()?.spec.kind).toBe("runtime"));
  app.openQuitDialog();
  const quit = view.getByRole("dialog", { name: "Quit tauminus?" });
  await expect
    .element(quit.getByText("2 local terminal and agent tabs", { exact: true }))
    .toBeVisible();
  await expect
    .element(quit.getByText("1 plain SSH session on Build", { exact: true }))
    .toBeVisible();
  await quit.getByRole("button", { name: "Keep running" }).click();
  app.settings.open({ group: "updates" });
  await view.getByRole("button", { name: "Restart…" }).click();
  const restart = view.getByRole("group", { name: "Restart impact" });
  await expect.element(restart.getByText(/2 local terminal and agent tabs stop/u)).toBeVisible();
  await expect.element(restart.getByText(/1 plain SSH session on Build end/u)).toBeVisible();
  exitLocal!();
  await expect
    .element(restart.getByText(/2 local terminal and agent tabs stop/u))
    .not.toBeInTheDocument();
  await expect.element(restart.getByText(/1 local terminal and agent tab stop/u)).toBeVisible();
  expect(app.quitImpact().localTabs).toBe(1);
});

it("counts each opening of the same saved local tab once, including its split panes", async () => {
  const store = fakeWorkspace();
  makeShell(fakeHosts(), fakeSessions);
  await app.restoreWorkspace(store);
  const view = await render(<Root shell={app} />);
  await vi.waitFor(() => expect(app.activeController()?.getStatus().kind).toBe("running"));
  const pane = { kind: "pane", launch: { kind: "local" } } as const;
  await store.saveNamed("Pair", {
    activeTab: "pair",
    tabs: [
      {
        id: "pair",
        hostId: null,
        projectId: "home",
        title: "Pair",
        kind: "terminal",
        tree: { kind: "split", direction: "row", sizes: [1, 1], children: [pane, pane] },
      },
    ],
  });
  const openPair = async () => {
    app.setWorkspaceAction("open");
    await view.getByRole("button", { name: "Open", exact: true }).click();
    await vi.waitFor(() => {
      expect(app.getState().workspaceAction).toBeUndefined();
      const statuses: string[] = [];
      app.workspace.forEachTerminal((terminal) => statuses.push(terminal.getStatus().kind));
      expect(statuses).toEqual(["running", "running"]);
    });
  };
  await openPair();
  await openPair();
  expect(app.workspace.getRetainedTerminals()).toHaveLength(3);
  app.openQuitDialog();
  const quit = view.getByRole("dialog", { name: "Quit tauminus?" });
  await expect
    .element(quit.getByText("3 local terminal and agent tabs", { exact: true }))
    .toBeVisible();
  await quit.getByRole("button", { name: "Keep running" }).click();
  app.settings.open({ group: "updates" });
  await view.getByRole("button", { name: "Restart…" }).click();
  const impact = view.getByRole("group", { name: "Restart impact" });
  await expect
    .element(impact.getByText("3 local terminal and agent tabs stop", { exact: true }))
    .toBeVisible();
});
