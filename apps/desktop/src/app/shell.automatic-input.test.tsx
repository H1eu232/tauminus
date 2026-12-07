// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { connectedLink, reconnectingLink } from "@/features/hosts/test-support.ts";
import { afterEach, expect, it, vi } from "vitest";
import { render } from "vitest-browser-react";
import { paneIds } from "@/features/workspace/layout.ts";
import { PaneTree } from "@/features/workspace/PaneTree.tsx";
import { HOME_TERMINAL } from "@/features/workspace/workspace.ts";
import { fakeSessions } from "@/ipc/fake.ts";
import { fakeHosts } from "@/ipc/fake-hosts.ts";
import { fakeSnippets } from "@/ipc/fake-snippets.ts";
import { fakeVault } from "@/ipc/fake-vault.ts";
import type { AgentsClient } from "@/ipc/agents.ts";
import { fakeTriggers } from "@/ipc/fake-triggers.ts";
import type { HostLinkClient, LinkView, SessionClient } from "@/ipc/index.ts";
import { AppShell, specFor } from "./shell.ts";

const shells: AppShell[] = [];
afterEach(() => {
  for (const shell of shells.splice(0)) shell.dispose();
});
function make(
  gateInput: AgentsClient["gateInput"],
  hosts = fakeHosts(),
  snippets = fakeSnippets(() => []),
  sessions: SessionClient = fakeSessions,
  hostLinks?: HostLinkClient,
) {
  const shell = new AppShell({
    sessions,
    ...(hostLinks ? { hostLinks } : {}),
    hosts,
    snippets,
    triggers: fakeTriggers(() => []),
    vault: fakeVault(),
    gateInput,
    userAgent: "test",
    storage: localStorage,
    root: document.documentElement,
    clipboard: undefined,
  });
  shells.push(shell);
  return shell;
}
async function mount(shell: AppShell) {
  const tab = shell.workspace.activeTab!;
  await render(
    <div style={{ width: 1200, height: 800 }}>
      <PaneTree workspace={shell.workspace} tab={tab} broadcast={shell.broadcast} />
    </div>,
  );
  const controllers = paneIds(tab.root).map((id) => shell.workspace.terminal(id)!);
  await vi.waitFor(() =>
    expect(controllers.every((c) => c.getStatus().kind === "running")).toBe(true),
  );
  return controllers;
}
const allowed = { kind: "allowed" } as const;
it("broadcasts to two peers and names the third peer that now needs input", async () => {
  let denied: number | undefined;
  const shell = make((id) =>
    id === denied
      ? { kind: "skipped", reason: "Waiting for an answer", confirmation: null, busy: false }
      : allowed,
  );
  shell.workspace.newTab(HOME_TERMINAL);
  for (let i = 0; i < 3; i++) shell.commands.run("pane.splitRight");
  const [source, ...peers] = await mount(shell);
  const writes = peers.map((peer) => vi.spyOn(peer, "typeShared"));
  shell.commands.run("broadcast.tab");
  source!.terminal.input("x");
  await vi.waitFor(() => expect(writes.map((s) => s.mock.calls.length)).toEqual([1, 1, 1]));
  denied = peers[1]!.sessionId;
  await new Promise<void>((resolve) =>
    peers[1]!.terminal.write("\x1b]2;Review agent\x07", resolve),
  );
  source!.terminal.input("y");
  await vi.waitFor(() => expect(writes.map((s) => s.mock.calls.length)).toEqual([2, 1, 2]));
  expect(shell.automaticInput.getSnapshot()).toMatchObject([
    {
      session: denied,
      target: "Review agent",
      action: "Broadcast",
      reason: "Waiting for an answer",
      count: 1,
      confirmable: false,
    },
  ]);
});
it("reports each of four snippet targets and rechecks a single confirmation once", async () => {
  const hosts = fakeHosts();
  for (const label of ["alpha", "beta", "gamma", "delta"]) {
    // oxlint-disable-next-line no-await-in-loop -- saves update the same list
    await hosts.saveHost({ label, address: "reconnect.test" });
  }
  let denied: number | undefined;
  const token = { key: { hostId: null, instance: "agent", runtimeId: "1" }, stamp: "question-1" };
  const calls: number[] = [];
  const gate: AgentsClient["gateInput"] = (session) => {
    denied ??= session;
    return session === denied
      ? { kind: "skipped", reason: "Waiting for an answer", confirmation: token, busy: false }
      : allowed;
  };
  const sessions: SessionClient = {
    async open(spec, size, events) {
      const stream = await fakeSessions.open(spec, size, events);
      stream.writeAutomatic = async (data, confirmed) => {
        if (stream.id === denied && confirmed?.stamp !== token.stamp)
          return {
            kind: "skipped",
            reason: "Waiting for an answer",
            confirmation: token,
            busy: false,
          };
        if (confirmed) calls.push(stream.id);
        await stream.write(data);
        return allowed;
      };
      return stream;
    },
  };
  const shell = make(
    gate,
    hosts,
    fakeSnippets(() => []),
    sessions,
  );
  await shell.hosts.load();
  await shell.snippets!.save({ id: null, name: "up", folder: null, body: "uptime" });
  const ids = shell.hosts.getSnapshot().view.hosts.map((h) => h.id);
  await shell.runSnippet("snippet-1", {}, ids);
  await mount(shell);
  await vi.waitFor(() => expect(shell.automaticInput.getSnapshot()).toHaveLength(4));
  const reports = shell.automaticInput.getSnapshot();
  expect(reports.filter((r) => r.outcome === "sent")).toHaveLength(3);
  const report = reports.find((r) => r.outcome === "skipped")!;
  expect(report).toMatchObject({ session: denied, action: "Snippet", count: 1, confirmable: true });
  expect(await shell.automaticInput.confirm(report.id)).toBe(true);
  expect(await shell.automaticInput.confirm(report.id)).toBe(false);
  expect(calls).toEqual([denied]);
});
it("reports the current prompt when native admission refuses a snippet or its confirmation", async () => {
  const key = { hostId: null, instance: "instance", runtimeId: "agent" };
  const first = { key, stamp: "first" };
  const next = { key, stamp: "second" };
  const chunks: string[] = [];
  const admissions: (string | undefined)[] = [];
  const sessions: SessionClient = {
    async open(spec, size, events) {
      const session = await fakeSessions.open(spec, size, events);
      session.writeAutomatic = async (data, confirmed) => {
        admissions.push(confirmed?.stamp);
        if (!confirmed)
          return {
            kind: "skipped",
            reason: "Waiting for an answer",
            confirmation: first,
            busy: false,
          };
        if (confirmed.stamp !== next.stamp)
          return { kind: "skipped", reason: "Status changed", confirmation: next, busy: false };
        chunks.push(data);
        await session.write(data);
        return allowed;
      };
      return session;
    },
  };
  const shell = make(
    () => allowed,
    fakeHosts(),
    fakeSnippets(() => []),
    sessions,
  );
  shell.workspace.newTab(HOME_TERMINAL);
  await mount(shell);
  await shell.snippets!.save({ id: null, name: "status", folder: null, body: "pwd" });
  await shell.runSnippet("snippet-1", {});
  const [waiting] = shell.automaticInput.getSnapshot();
  expect(waiting).toMatchObject({ reason: "Waiting for an answer", confirmable: true });
  expect(await shell.automaticInput.confirm(waiting!.id)).toBe(false);
  expect(chunks).toEqual([]);
  const [changed] = shell.automaticInput.getSnapshot();
  expect(changed).toMatchObject({ reason: "Status changed", confirmable: true });
  expect(await shell.automaticInput.confirm(changed!.id)).toBe(true);
  expect(await shell.automaticInput.confirm(changed!.id)).toBe(false);
  expect(admissions).toEqual([undefined, "first", "second"]);
  expect(chunks).toEqual(["pwd\r"]);
});

it("counts trigger refusals without typing into an agent that needs input", async () => {
  const shell = make(() => ({
    kind: "skipped",
    reason: "Waiting for an answer",
    confirmation: null,
    busy: false,
  }));
  await shell.triggers!.save({
    name: "questions",
    rules: [
      {
        name: "Continue",
        pattern: "Continue now",
        enabled: true,
        action: { kind: "send", text: "yes", enter: false },
      },
    ],
  });
  await shell.triggers!.setDefault(shell.triggers!.getSnapshot().sets[0]!.id, true);
  shell.workspace.newTab({ ...HOME_TERMINAL, kind: "agent" });
  const [pane] = await mount(shell);
  const delivery = vi.spyOn(pane!, "sendFromTrigger");
  for (const count of [1, 2]) {
    pane!.terminal.write("\r\nContinue now?");
    // oxlint-disable-next-line no-await-in-loop -- each prompt must settle before another line arrives
    await vi.waitFor(
      () =>
        expect(shell.automaticInput.getSnapshot()).toMatchObject([
          { action: "Trigger", reason: "Waiting for an answer", count, confirmable: false },
        ]),
      { timeout: 3500 },
    );
  }
  expect(delivery).not.toHaveBeenCalled();
});

it("runs startup on a newly created runtime and reattaches after link recovery without rerunning it", async () => {
  const hosts = fakeHosts();
  const snippets = fakeSnippets(() => ["snippet-1"]);
  await snippets.save({ name: "Startup", body: "startup-probe" });
  const {
    hosts: [host],
  } = await hosts.saveHost({ label: "Build", address: "reconnect.test", startup: ["snippet-1"] });
  const key = { instance: "tmux:123:456", runtimeId: "$1" };
  let status: ((value: LinkView) => void) | undefined;
  let drop: (() => void) | undefined;
  const kinds: string[] = [];
  const attachedKeys: (typeof key)[] = [];
  const writes: number[] = [];
  const sessions: SessionClient = {
    async open(spec, size, events) {
      kinds.push(spec.kind);
      if (spec.kind === "runtime-new") events.runtime?.created({ key, witness: 500 });
      if (spec.kind === "runtime") attachedKeys.push(spec.key);
      const session = await fakeSessions.open({ kind: "local", project: "home" }, size, events);
      drop = () => events.onExit(null, true);
      session.writeAutomatic = async (data) => {
        if (data.includes("startup-probe")) writes.push(session.id);
        return allowed;
      };
      // A reattach's client marks its first screen, which opens a cached pane.
      if (spec.kind === "runtime") setTimeout(() => events.onOutput(new Uint8Array(0)), 0);
      return session;
    },
  };
  const startup = vi.spyOn(snippets, "startup");
  const shell = make(() => allowed, hosts, snippets, sessions, {
    subscribe: (_id, listener) => {
      status = listener;
      return () => {};
    },
    reconnect: async () => {},
    cancel: async () => {},
    disable: async () => {},
  });
  await shell.hosts.load();
  shell.workspace.newTab(HOME_TERMINAL, { kind: "runtime-new", hostId: host!.id, label: "Build" });
  const [pane] = await mount(shell);
  const first = pane!.sessionId;
  await vi.waitFor(() => expect(writes).toEqual([first]));
  drop!();
  expect(pane!.getStatus().kind).toBe("cached");
  status!(reconnectingLink(1, Date.now()));
  status!(connectedLink());
  await vi.waitFor(() => expect(pane!.getStatus().kind).toBe("running"));
  expect(pane!.sessionId).not.toBe(first);
  expect(kinds).toEqual(["runtime-new", "runtime"]);
  expect(attachedKeys).toEqual([key]);
  expect(startup).toHaveBeenCalledOnce();
  expect(writes).toEqual([first]);
});

it.each([false, true])(
  "runs startup once and discards a pending send on reconnect (pending=%s)",
  async (pending) => {
    const hosts = fakeHosts();
    const snippets = fakeSnippets(() => ["snippet-1"]);
    await snippets.save({ name: "Startup", body: "startup-probe" });
    const {
      hosts: [host],
    } = await hosts.saveHost({ label: "Build", address: "reconnect.test", startup: ["snippet-1"] });
    const spec = specFor(host!);
    if (typeof spec === "string") throw new Error(spec);
    const startup = vi.spyOn(snippets, "startup");
    let release!: (verdict: typeof allowed) => void;
    const held = new Promise<typeof allowed>((resolve) => {
      release = resolve;
    });
    const gate = vi.fn<AgentsClient["gateInput"]>(() => (pending ? held : allowed));
    let drop!: () => void;
    const writes: { session: number; text: string }[] = [];
    const sessions: SessionClient = {
      async open(target, size, events) {
        drop = () => events.onExit(null, true);
        const opened = await fakeSessions.open(target, size, events);
        const write = opened.write.bind(opened);
        opened.write = (text) => {
          writes.push({ session: opened.id, text });
          return write(text);
        };
        return opened;
      },
    };
    const reconnect = vi.fn<() => Promise<void>>(async () => {});
    const shell = make(gate, hosts, snippets, sessions, {
      subscribe: () => () => {},
      reconnect,
      cancel: async () => {},
      disable: async () => {},
    });
    await shell.hosts.load();
    shell.connect(spec);
    const [pane] = await mount(shell);
    const first = pane!.sessionId;
    await vi.waitFor(() => expect(gate).toHaveBeenCalledOnce());
    await vi.waitFor(() =>
      expect(
        writes.filter((w) => w.session === first && w.text.includes("startup-probe")),
      ).toHaveLength(pending ? 0 : 1),
    );
    drop();
    expect(pane!.getStatus().kind).toBe("cached");
    pane!.reconnectNow();
    expect(reconnect).toHaveBeenCalledOnce();
    release(allowed);
    await vi.waitFor(() =>
      expect(shell.automaticInput.getSnapshot()).toMatchObject(
        pending ? [{ session: first, action: "Startup snippet", outcome: "skipped" }] : [],
      ),
    );
    expect(writes.filter((w) => w.text.includes("startup-probe"))).toHaveLength(pending ? 0 : 1);
    expect(startup).toHaveBeenCalledOnce();
    expect(gate).toHaveBeenCalledOnce();
  },
);
