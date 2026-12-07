// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later
// Broadcast at authentication prompts, against the fake shell's real screens:
// no getter is mocked, so each test proves one rule of ADR 0012 on its own.
import { connectedLink, reconnectingLink } from "@/features/hosts/test-support.ts";
import "@/app/styles.css";
import { afterEach, describe, expect, it, vi } from "vitest";
import { userEvent } from "vitest/browser";
import { render } from "vitest-browser-react";
import { HOME_TERMINAL } from "@/features/workspace/workspace.ts";
import { paneIds } from "@/features/workspace/layout.ts";
import { PaneTree } from "@/features/workspace/PaneTree.tsx";
import { fakeSessions } from "@/ipc/fake.ts";
import { fakeWorkspace } from "@/ipc/fake-workspace.ts";
import { fakeHistory } from "@/ipc/fake-history.ts";
import { fakeHosts } from "@/ipc/fake-hosts.ts";
import { fakeSnippets } from "@/ipc/fake-snippets.ts";
import { fakeVault } from "@/ipc/fake-vault.ts";
import type {
  AgentInputGuardView,
  AgentsClient,
  HostLinkClient,
  LinkView,
  SessionClient,
  SessionSpec,
  WorkspacesClient,
} from "@/ipc/index.ts";
import { AppShell } from "./shell.ts";

const shells: AppShell[] = [];
afterEach(() => {
  for (const app of shells.splice(0)) app.dispose();
  vi.useRealTimers();
});

async function twoPanes(
  gateInput: AgentsClient["gateInput"] = () => ({ kind: "allowed" }),
  options: {
    sessions?: SessionClient;
    spec?: SessionSpec;
    hostLinks?: HostLinkClient;
    workspace?: WorkspacesClient;
  } = {},
) {
  const app = new AppShell({
    gateInput,
    sessions: options.sessions ?? fakeSessions,
    ...(options.hostLinks ? { hostLinks: options.hostLinks } : {}),
    hosts: fakeHosts(),
    vault: fakeVault(),
    snippets: fakeSnippets(() => []),
    userAgent: "test",
    storage: localStorage,
    root: document.documentElement,
    clipboard: undefined,
  });
  shells.push(app);
  if (options.workspace) await app.restoreWorkspace(options.workspace);
  app.workspace.newTab(HOME_TERMINAL, options.spec);
  expect(app.workspace.split("row", { kind: "local", project: "home" }).ok).toBe(true);
  const [left, right] = paneIds(app.workspace.activeTab!.root);
  await render(
    <div style={{ width: 1200, height: 800 }}>
      <PaneTree
        workspace={app.workspace}
        tab={app.workspace.activeTab!}
        broadcast={app.broadcast}
      />
    </div>,
  );
  const one = app.workspace.terminal(left!)!;
  const two = app.workspace.terminal(right!)!;
  for (const pane of [one, two]) {
    // oxlint-disable-next-line no-await-in-loop -- each pane starts on its own
    await vi.waitFor(() =>
      expect(pane.terminal.buffer.active.getLine(0)?.translateToString()).toContain("$"),
    );
  }
  return { app, one, two };
}
/** Starts the broadcast, and proves the command ran: a negative assertion must not pass because it was unavailable. */
function broadcastTab(app: AppShell) {
  expect(app.commands.run("broadcast.tab")).toEqual({ status: "ran" });
}
const write = (
  pane: { terminal: { write: (s: string, done: () => void) => void } },
  text: string,
) =>
  new Promise<void>((resolve) => {
    pane.terminal.write(text, resolve);
  });

const identity = (shell: string) => "\x1b]1337;ShellIntegrationVersion=25;shell=" + shell + "\x07";
const ghost = () => document.querySelector(".terminal-history-suggestion")?.textContent;

/**
 * Streams whose native write waits until the test answers it: taken, or busy
 * (the transport could not take it at once and sent nothing). A write the
 * transport takes is refused, as the backend refuses it, when a pane it was
 * decided on reported a newer input epoch first.
 */
function heldWrites(invalidate?: (apply: () => void) => void | Promise<void>) {
  const writes = new Map<number, string[]>();
  const calls = new Map<number, number>();
  const guarded = new Map<number, (readonly AgentInputGuardView[])[]>();
  const epochs = new Map<number, number>();
  const held = new Map<number, { answer: (take?: boolean) => void }>();
  const sessions: SessionClient = {
    async open(spec, size, events) {
      const stream = await fakeSessions.open(spec, size, events);
      const bytes: string[] = [];
      writes.set(stream.id, bytes);
      stream.write = async (data) => {
        bytes.push(data);
      };
      stream.inputChanged = (epoch) => {
        const apply = () => {
          epochs.set(stream.id, Math.max(epochs.get(stream.id) ?? 0, epoch));
        };
        return invalidate ? invalidate(apply) : apply();
      };
      stream.writeAutomatic = (data, _confirmed, guards) => {
        calls.set(stream.id, (calls.get(stream.id) ?? 0) + 1);
        guarded.set(stream.id, [...(guarded.get(stream.id) ?? []), guards]);
        return new Promise((resolve) => {
          held.set(stream.id, {
            answer: (take = true) => {
              held.delete(stream.id);
              if (take && guards.some((g) => (epochs.get(g.session) ?? 0) > g.epoch))
                resolve({
                  kind: "skipped",
                  reason: "the pane's broadcast or sign-in state changed before the input was sent",
                  confirmation: null,
                  busy: false,
                });
              else if (take) {
                bytes.push(data);
                resolve({ kind: "allowed" });
              } else
                resolve({
                  kind: "skipped",
                  reason: "the terminal input queue is busy",
                  confirmation: null,
                  busy: true,
                });
            },
          });
        });
      };
      return stream;
    },
  };
  return { sessions, writes, calls, guarded, held };
}

describe("broadcast at authentication prompts", () => {
  it("uses the saved SSH pane's live shell integration identity and drops history on lock", async () => {
    const recentCommands = vi.fn<(host: string) => Promise<string[]>>(async () => ["git status"]);
    const app = new AppShell({
      gateInput: () => ({ kind: "allowed" }),
      sessions: fakeSessions,
      hosts: fakeHosts(),
      vault: fakeVault(),
      history: { ...fakeHistory(), recentCommands },
      userAgent: "test",
      storage: localStorage,
      root: document.documentElement,
      clipboard: undefined,
    });
    shells.push(app);
    await app.vault.create("correct horse");
    app.connect({
      kind: "host",
      hostId: "db",
      label: "Database",
      target: {
        destination: { user: "ops", host: "reconnect.test", port: 22 },
        route: { kind: "direct" },
      },
    });
    const pane = app.activeController()!;
    await render(
      <div style={{ width: 1000, height: 800 }}>
        <PaneTree
          workspace={app.workspace}
          tab={app.workspace.activeTab!}
          broadcast={app.broadcast}
        />
      </div>,
    );
    await vi.waitFor(() => expect(pane.status.kind).toBe("running"));
    const prompt = "\r\n\x1b]133;A\x07$ \x1b]133;B\x07git";
    await write(pane, prompt);
    await write(pane, identity("fish") + prompt);
    expect(recentCommands).not.toHaveBeenCalled();
    await write(pane, identity("bash") + prompt);
    await vi.waitFor(() => expect(ghost()).toBe(" status"));
    expect(recentCommands).toHaveBeenCalledWith("db");
    await write(pane, identity("fish") + prompt);
    await vi.waitFor(() => expect(ghost()).toBeUndefined());
    await write(pane, identity("sh") + prompt);
    await vi.waitFor(() => expect(ghost()).toBe(" status"));
    await app.vault.lock();
    await vi.waitFor(() => expect(ghost()).toBeUndefined());
  });

  it.each(["terminal", "agent"] as const)(
    "checks eligible history at marked %s and password prompts",
    async (kind) => {
      const recentCommands = vi.fn<(host: string) => Promise<string[]>>(async () => [
        "Password: example",
      ]);
      const app = new AppShell({
        gateInput: () => ({ kind: "allowed" }),
        sessions: fakeSessions,
        hosts: fakeHosts(),
        vault: fakeVault(),
        history: { ...fakeHistory(), recentCommands },
        userAgent: "test",
        storage: localStorage,
        root: document.documentElement,
        clipboard: undefined,
      });
      shells.push(app);
      await app.vault.create("correct horse");
      app.workspace.newTab(
        { ...HOME_TERMINAL, kind },
        { kind: "local", project: "home", shell: "/bin/bash" },
      );
      const tab = app.workspace.activeTab!;
      const pane = app.activeController()!;
      await render(
        <div style={{ width: 1000, height: 800 }}>
          <PaneTree workspace={app.workspace} tab={tab} broadcast={app.broadcast} />
        </div>,
      );
      await vi.waitFor(() => expect(pane.status.kind).toBe("running"));
      // Running means open returned. Wait for xterm to parse the fake shell's
      // initial prompt before injecting a marked command line into its buffer.
      const buffer = pane.terminal.buffer.active;
      const currentLine = () =>
        buffer.getLine(buffer.baseY + buffer.cursorY)?.translateToString(true);
      await vi.waitFor(() => expect(currentLine()?.trimEnd()).toBe("$"), { timeout: 5000 });
      const screen = pane.terminal.element!.querySelector(".xterm-screen")!;
      await vi.waitFor(() => {
        expect(screen.getBoundingClientRect().height).toBeGreaterThan(100);
        expect(screen.getBoundingClientRect().width).toBeGreaterThan(200);
      });
      const decorated = vi.spyOn(pane.terminal, "registerDecoration");
      const live = () =>
        decorated.mock.results.flatMap(({ value }) => (value && !value.isDisposed ? [value] : []));
      await write(pane, "\r\n\x1b]133;A\x07$ \x1b]133;B\x07Pass");
      expect(currentLine()).toBe("$ Pass");
      expect(pane.atSecretPrompt).toBe(false);
      await vi.waitFor(() => expect(live()).toHaveLength(kind === "terminal" ? 1 : 0));
      expect(recentCommands.mock.calls.length > 0).toBe(kind === "terminal");
      const registrations = decorated.mock.calls.length;
      await write(pane, "word:");
      expect(pane.atSecretPrompt).toBe(true);
      await vi.waitFor(() => expect(live()).toHaveLength(0));
      expect(decorated.mock.calls).toHaveLength(registrations);
      const sent = vi.spyOn(pane, "type");
      pane.focus();
      await userEvent.keyboard("{End}");
      expect(sent.mock.calls.map(([key]) => key)).toContain("\x1b[F");
      expect(sent.mock.calls.map(([key]) => key)).not.toContain(" example");
    },
  );

  it("keeps a skipped source's list, then names a skipped authentication peer on accept", async () => {
    const { app, one, two } = await twoPanes();
    const [left, right] = paneIds(app.workspace.activeTab!.root);
    app.workspace.focusPane(left!);
    await write(one, "\r\n\x1b]133;A\x07$ \x1b]133;B\x07git sta");
    expect(await one.complete()).toBe(true);
    const entry = one.getCompletion()!.items.findIndex((item) => item.name === "status");
    expect(entry).toBeGreaterThanOrEqual(0);
    broadcastTab(app);
    const source = vi.spyOn(one, "type");
    const peer = vi.spyOn(two, "typeShared");
    const notices: string[] = [];
    app.onToast((message) => notices.push(message));
    app.workspace.focusPane(right!);
    one.acceptCompletion(entry);
    expect(source).not.toHaveBeenCalled();
    expect(peer).not.toHaveBeenCalled();
    expect(one.getCompletion()).toBeDefined();
    expect(notices.at(-1)).toContain(left);
    app.workspace.focusPane(left!);
    await write(two, "\r\n[sudo] password for me: ");
    one.acceptCompletion(entry);
    await vi.waitFor(() => expect(source).toHaveBeenCalledWith("tus "));
    await vi.waitFor(() => expect(notices.at(-1)).toContain(right));
    expect(peer).not.toHaveBeenCalled();
    expect(notices.at(-1)).toContain(right);
  });

  it.each(["source", "destination"])(
    "drops an in-flight key when a %s sign-in prompt comes and goes",
    async (where) => {
      let release!: (value: { kind: "allowed" }) => void;
      const gate = new Promise<{ kind: "allowed" }>((resolve) => {
        release = resolve;
      });
      const { app, one, two } = await twoPanes(() => gate);
      broadcastTab(app);
      const typed = vi.spyOn(two, "typeShared");
      one.terminal.input("x");
      const prompt = where === "source" ? one : two;
      await write(prompt, "\r\nPassword: ");
      await vi.waitFor(() => expect(prompt.atSecretPrompt).toBe(true));
      await write(prompt, "\r\n$ ");
      expect(prompt.atSecretPrompt).toBe(false);
      release({ kind: "allowed" });
      await vi.waitFor(() => expect(app.automaticInput.getSnapshot()).toHaveLength(1));
      expect(typed).not.toHaveBeenCalled();
    },
  );
  it.each(["source", "destination"])(
    "does not replay an in-flight key when the %s rejoins broadcast",
    async (where) => {
      let release!: (value: { kind: "allowed" }) => void;
      const check = new Promise<{ kind: "allowed" }>((resolve) => {
        release = resolve;
      });
      const { app, one, two } = await twoPanes(() => check);
      broadcastTab(app);
      const typed = vi.spyOn(two, "typeShared");
      one.terminal.input("x");
      const [left, right] = paneIds(app.workspace.activeTab!.root);
      const changed = where === "source" ? left! : right!;
      app.broadcast.toggle(changed);
      app.broadcast.toggle(changed);
      release({ kind: "allowed" });
      await vi.waitFor(() => expect(app.automaticInput.getSnapshot()).toHaveLength(1));
      expect(typed).not.toHaveBeenCalled();
      one.terminal.input("y");
      await vi.waitFor(() => expect(typed).toHaveBeenCalledExactlyOnceWith("y"));
    },
  );

  it("keeps the completion list open when its source gate refuses", async () => {
    const { app, one, two } = await twoPanes(() => ({
      kind: "skipped",
      reason: "Waiting for an answer",
      confirmation: null,
      busy: false,
    }));
    const [left] = paneIds(app.workspace.activeTab!.root);
    app.workspace.focusPane(left!);
    broadcastTab(app);
    await write(one, "\r\n\x1b]133;A\x07$ \x1b]133;B\x07git sta");
    expect(await one.complete()).toBe(true);
    const source = vi.spyOn(one, "type");
    const peer = vi.spyOn(two, "typeShared");
    one.acceptCompletion(one.getCompletion()!.items.findIndex((item) => item.name === "status"));
    await vi.waitFor(() =>
      expect(app.automaticInput.getSnapshot()).toMatchObject([
        { action: "Completion", session: one.sessionId, confirmable: false },
      ]),
    );
    expect(one.getCompletion()).toBeDefined();
    expect(source).not.toHaveBeenCalled();
    expect(peer).not.toHaveBeenCalled();
  });

  it.each(["same", "redrawn"] as const)(
    "orders source and peer bytes across a delayed completion probe (prompt %s)",
    async (prompt) => {
      let release!: () => void;
      const held = new Promise<void>((resolve) => {
        release = resolve;
      });
      const writes = new Map<number, string[]>();
      const sessions: SessionClient = {
        async open(spec, size, events) {
          const stream = await fakeSessions.open(spec, size, events);
          const bytes: string[] = [];
          writes.set(stream.id, bytes);
          stream.write = async (data) => {
            bytes.push(data);
          };
          stream.writeAutomatic = async (data) => {
            bytes.push(data);
            return { kind: "allowed" };
          };
          return stream;
        },
      };
      let waiting = false;
      const { app, one, two } = await twoPanes(
        async () => {
          waiting = true;
          await held;
          return { kind: "allowed" };
        },
        { sessions },
      );
      app.workspace.focusPane(paneIds(app.workspace.activeTab!.root)[0]!);
      broadcastTab(app);
      await write(one, "\r\n\x1b]133;A\x07$ \x1b]133;B\x07git sta");
      expect(await one.complete()).toBe(true);
      one.acceptCompletion(one.getCompletion()!.items.findIndex((item) => item.name === "status"));
      expect(waiting).toBe(true);
      one.terminal.input("x");
      one.terminal.input("\r");
      expect(writes.get(one.sessionId!)?.join("")).toBe("");
      if (prompt === "redrawn") await write(one, "\r\n\x1b]133;A\x07$ \x1b]133;B\x07git sta");
      release();
      const complete = () =>
        prompt === "redrawn"
          ? app.automaticInput.getSnapshot().some((row) => row.action === "Completion")
          : writes.get(two.sessionId!)?.join("") === "tus x\r";
      await vi.waitFor(() => expect(complete()).toBe(true));
      for (const pane of [one, two])
        expect(writes.get(pane.sessionId!)?.join("")).toBe(prompt === "same" ? "tus x\r" : "");
    },
  );

  it.each([false, true])(
    "orders completion before later peer input and discards it on source replacement (recovered=%s)",
    async (recovered) => {
      let release!: () => void;
      const held = new Promise<void>((resolve) => {
        release = resolve;
      });
      let sourceId: number | undefined;
      let drop: (() => void) | undefined;
      let status: ((value: LinkView) => void) | undefined;
      const writes: string[] = [];
      let awaitingReply = false;
      const sessions: SessionClient = {
        async open(spec, size, events) {
          if (spec.kind === "runtime-new")
            events.runtime?.created({
              key: { instance: "tmux:123:456", runtimeId: "$1" },
              witness: 500,
            });
          const stream = await fakeSessions.open({ kind: "local", project: "home" }, size, events);
          if (spec.kind === "runtime-new") {
            sourceId = stream.id;
            drop = () => events.onExit(null, true);
          }
          stream.writeAutomatic = async (data) => {
            if (stream.id === sourceId) {
              awaitingReply = true;
              await held;
            } else writes.push(data);
            return { kind: "allowed" };
          };
          // A reattach's client marks its first screen, which opens a cached pane.
          if (spec.kind === "runtime") setTimeout(() => events.onOutput(new Uint8Array(0)), 0);
          return stream;
        },
      };
      const { app, one } = await twoPanes(undefined, {
        sessions,
        spec: { kind: "runtime-new", hostId: "db", label: "Database" },
        hostLinks: {
          subscribe: (_host, listener) => {
            status = listener;
            return () => {};
          },
          reconnect: async () => {},
          cancel: async () => {},
          disable: async () => {},
        },
      });
      app.workspace.focusPane(paneIds(app.workspace.activeTab!.root)[0]!);
      broadcastTab(app);
      await write(one, "\r\n\x1b]133;A\x07$ \x1b]133;B\x07git sta");
      expect(await one.complete()).toBe(true);
      one.acceptCompletion(one.getCompletion()!.items.findIndex((item) => item.name === "status"));
      await vi.waitFor(() => expect(awaitingReply).toBe(true));
      if (recovered) {
        drop!();
        status!(reconnectingLink(1, Date.now()));
        status!(connectedLink());
      }
      await vi.waitFor(() => expect(one.getStatus().kind).toBe("running"));
      expect(one.sessionId === sourceId).toBe(!recovered);
      one.terminal.input("x");
      one.terminal.input("\r");
      expect(writes).toEqual([]);
      release();
      await vi.waitFor(() => expect(writes.join("")).toBe(recovered ? "x\r" : "tus x\r"));
    },
  );

  it("keeps a password typed at the source's real sudo prompt in that pane", async () => {
    const { app, one, two } = await twoPanes();
    one.terminal.input("sudo\r");
    await vi.waitFor(() => expect(one.atSecretPrompt).toBe(true));
    broadcastTab(app);
    const typed = vi.spyOn(two, "typeShared");
    for (const key of "hunter2\r") one.terminal.input(key);
    expect(typed).not.toHaveBeenCalled();
  });

  it("keeps the rest of a secret local once a * echo hides the prompt", async () => {
    const { app, one, two } = await twoPanes();
    await write(one, "\r\n[sudo] password for me: ");
    broadcastTab(app);
    vi.spyOn(one, "type").mockImplementation(() => {});
    const typed = vi.spyOn(two, "typeShared");
    one.terminal.input("h");
    await write(one, "*");
    await write(one, " no longer reads as a prompt");
    one.terminal.input("u");
    expect(typed).not.toHaveBeenCalled();
  });

  it("ends a pane's latch when its prompt goes away without Enter", async () => {
    const { app, one, two } = await twoPanes();
    await write(one, "\r\n[sudo] password for me: ");
    broadcastTab(app);
    one.terminal.input("p");
    await write(one, "\r\nsudo: timed out reading password\r\n$ ");
    expect(one.atSecretPrompt).toBe(false);
    const toOne = vi.spyOn(one, "typeShared");
    two.terminal.input("l");
    expect(toOne).toHaveBeenCalledWith("l");
    const toTwo = vi.spyOn(two, "typeShared");
    one.terminal.input("s");
    expect(toTwo).toHaveBeenCalledWith("s");
  });

  it("does not take a shell prompt in a folder named secrets for a password prompt", async () => {
    const { app, one, two } = await twoPanes();
    await write(two, "\r\n~/k8s/secrets> ");
    broadcastTab(app);
    const toTwo = vi.spyOn(two, "typeShared");
    one.terminal.input("l");
    expect(toTwo).toHaveBeenCalledWith("l");
  });

  it("keeps Ctrl+C at the source's prompt local, and skips a destination at one", async () => {
    const { app, one, two } = await twoPanes();
    one.terminal.input("sudo\r");
    await vi.waitFor(() => expect(one.atSecretPrompt).toBe(true));
    broadcastTab(app);
    const toTwo = vi.spyOn(two, "interrupt");
    one.terminal.input("\u0003");
    expect(toTwo).not.toHaveBeenCalled();
    await vi.waitFor(() => expect(one.atSecretPrompt).toBe(false));
    const toOne = vi.spyOn(one, "interrupt");
    await write(one, "\r\n[sudo] password for me: ");
    two.terminal.input("\u0003");
    expect(toOne).not.toHaveBeenCalled();
  });

  it("holds keys after a password line, so a retry typed ahead stays local", async () => {
    const { app, one, two } = await twoPanes();
    await write(one, "\r\n[sudo] password for me: ");
    broadcastTab(app);
    vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout"] });
    // xterm drains writes on timers, which are fake now: step them 1 ms at a
    // time, well inside the 500 ms hold.
    const step = async (text: string) => {
      const pending = { done: false };
      one.terminal.write(text, () => {
        pending.done = true;
      });
      // oxlint-disable-next-line no-await-in-loop -- one fake millisecond per step
      for (let i = 0; i < 100 && !pending.done; i++) await vi.advanceTimersByTimeAsync(1);
    };
    // Only the screen speaks for the host here, as sudo would: keep the
    // fake shell from running the password as a command.
    vi.spyOn(one, "type").mockImplementation(() => {});
    const typed = vi.spyOn(two, "typeShared");
    one.terminal.input("wrong\r");
    await step("\r\nSorry, try again.\r\n");
    one.terminal.input("right");
    await step("[sudo] password for me: ");
    await vi.advanceTimersByTimeAsync(600);
    one.terminal.input("\r");
    expect(typed).not.toHaveBeenCalled();
  });

  it("reports each kind of skip at most every 2 s, each on its own clock", async () => {
    const { app, one, two } = await twoPanes();
    two.terminal.input("sudo\r");
    await vi.waitFor(() => expect(two.atSecretPrompt).toBe(true));
    broadcastTab(app);
    const notes = vi.spyOn(app.hosts, "notify");
    let now = 10_000;
    const clock = vi.spyOn(Date, "now").mockImplementation(() => now);
    one.terminal.input("a");
    one.terminal.input("b");
    now += 1999;
    one.terminal.input("c");
    now += 1;
    one.terminal.input("d");
    clock.mockRestore();
    expect(notes.mock.calls.map(([message]) => message)).toEqual([
      expect.stringContaining("waiting for authentication"),
      expect.stringContaining("waiting for authentication"),
    ]);
  });

  it("keeps keys typed behind a refused completion when the prompt is unchanged", async () => {
    let refuse!: () => void;
    const held = new Promise<void>((resolve) => {
      refuse = resolve;
    });
    const writes = new Map<number, string[]>();
    const sessions: SessionClient = {
      async open(spec, size, events) {
        const stream = await fakeSessions.open(spec, size, events);
        const bytes: string[] = [];
        writes.set(stream.id, bytes);
        stream.write = async (data) => {
          bytes.push(data);
        };
        stream.writeAutomatic = async (data) => {
          bytes.push(data);
          return { kind: "allowed" };
        };
        return stream;
      },
    };
    // The gate refuses the completion only: the keys typed after it are
    // allowed on their own.
    let checks = 0;
    const { app, one, two } = await twoPanes(
      async () => {
        if (++checks > 1) return { kind: "allowed" };
        await held;
        return {
          kind: "skipped",
          reason: "Waiting for an answer",
          confirmation: null,
          busy: false,
        };
      },
      { sessions },
    );
    app.workspace.focusPane(paneIds(app.workspace.activeTab!.root)[0]!);
    broadcastTab(app);
    await write(one, "\r\n\x1b]133;A\x07$ \x1b]133;B\x07git sta");
    expect(await one.complete()).toBe(true);
    one.acceptCompletion(one.getCompletion()!.items.findIndex((item) => item.name === "status"));
    one.terminal.input("x");
    refuse();
    await vi.waitFor(() => expect(writes.get(one.sessionId!)?.join("")).toBe("x"));
    await vi.waitFor(() => expect(writes.get(two.sessionId!)?.join("")).toBe("x"));
    expect(one.getCompletion()).toBeUndefined();
    expect(app.automaticInput.getSnapshot()).toMatchObject([
      { action: "Completion", session: one.sessionId, reason: "Waiting for an answer" },
    ]);
  });

  it.each(["leaves the group", "shows a sign-in prompt"])(
    "sends nothing to a busy peer that %s before the retry",
    async (change) => {
      const { sessions, writes, calls, held } = heldWrites();
      const { app, one, two } = await twoPanes(undefined, { sessions });
      broadcastTab(app);
      one.terminal.input("x");
      await vi.waitFor(() => expect(held.has(two.sessionId!)).toBe(true));
      if (change === "leaves the group")
        app.broadcast.toggle(paneIds(app.workspace.activeTab!.root)[1]!);
      else await write(two, "\r\nPassword: ");
      held.get(two.sessionId!)!.answer(false);
      await vi.waitFor(() =>
        expect(app.automaticInput.getSnapshot()).toMatchObject([
          {
            action: "Broadcast",
            session: two.sessionId,
            reason: change === "leaves the group" ? "Session unavailable" : "Authentication prompt",
          },
        ]),
      );
      expect(calls.get(two.sessionId!)).toBe(1);
      expect(writes.get(two.sessionId!)).toEqual([]);
    },
  );

  it.each(["peer leaves the group", "peer shows a sign-in prompt", "source leaves the group"])(
    "refuses a first write at its handoff when the %s after it was asked",
    async (change) => {
      const { sessions, writes, calls, guarded, held } = heldWrites();
      const { app, one, two } = await twoPanes(undefined, { sessions });
      const [left, right] = paneIds(app.workspace.activeTab!.root);
      broadcastTab(app);
      one.terminal.input("x");
      await vi.waitFor(() => expect(held.has(two.sessionId!)).toBe(true));
      expect(guarded.get(two.sessionId!)).toEqual([
        [
          { session: two.sessionId, epoch: two.inputEpoch, seen: null },
          { session: one.sessionId, epoch: one.inputEpoch, seen: null },
        ],
      ]);
      // The renderer has handed the write over; only the backend can stop it.
      if (change === "peer leaves the group") app.broadcast.toggle(right!);
      else if (change === "source leaves the group") app.broadcast.toggle(left!);
      else await write(two, "\r\nPassword: ");
      // The writer becomes ready and takes it at once.
      held.get(two.sessionId!)!.answer(true);
      await vi.waitFor(() =>
        expect(app.automaticInput.getSnapshot()).toMatchObject([
          {
            action: "Broadcast",
            session: two.sessionId,
            reason: "the pane's broadcast or sign-in state changed before the input was sent",
          },
        ]),
      );
      expect(calls.get(two.sessionId!)).toBe(1);
      expect(writes.get(two.sessionId!)).toEqual([]);
    },
  );

  it.each(["writer first", "removal first"])(
    "publishes removal after the native broadcast handoff has decided: %s",
    async (order) => {
      let delay = false;
      let acknowledge: (() => void) | undefined;
      const { sessions, writes, held } = heldWrites((apply) => {
        if (!delay) return apply();
        return new Promise<void>((resolve) => {
          acknowledge = () => {
            apply();
            resolve();
          };
        });
      });
      const { app, one, two } = await twoPanes(undefined, { sessions });
      const [, peer] = paneIds(app.workspace.activeTab!.root);
      broadcastTab(app);
      one.terminal.input("x");
      await vi.waitFor(() => expect(held.has(two.sessionId!)).toBe(true));
      delay = true;
      app.broadcast.remove(peer!);
      expect(acknowledge).toBeTypeOf("function");
      expect(app.broadcast.getSnapshot().has(peer!)).toBe(true);
      expect(app.broadcast.targets(paneIds(app.workspace.activeTab!.root)[0]!)).not.toContain(peer);
      one.terminal.input("y");
      expect(document.querySelectorAll('[data-testid="broadcast-badge"]')).toHaveLength(2);
      if (order === "writer first") held.get(two.sessionId!)!.answer(true);
      acknowledge!();
      await vi.waitFor(() => expect(app.broadcast.getSnapshot().has(peer!)).toBe(false));
      if (order === "removal first") held.get(two.sessionId!)!.answer(true);
      expect(writes.get(two.sessionId!)).toEqual(order === "writer first" ? ["x"] : []);
      await vi.waitFor(() =>
        expect(document.querySelectorAll('[data-testid="broadcast-badge"]')).toHaveLength(1),
      );
    },
  );

  it("waits for broadcast withdrawal before hiding retained terminals in a named workspace switch", async () => {
    const releases: (() => void)[] = [];
    let holdRemoval = false;
    const { sessions, writes, held } = heldWrites((apply) => {
      if (!holdRemoval) return apply();
      return new Promise<void>((resolve) =>
        releases.push(() => {
          apply();
          resolve();
        }),
      );
    });
    const store = fakeWorkspace();
    const { app, one, two } = await twoPanes(undefined, { sessions, workspace: store });
    await store.saveNamed("Empty", { tabs: [] });
    const { id } = (await store.listNamed())[0]!;
    const oldTab = app.workspace.activeTab!.id;
    broadcastTab(app);
    one.terminal.input("x");
    await vi.waitFor(() => expect(held.has(two.sessionId!)).toBe(true));
    holdRemoval = true;
    app.setWorkspaceAction("open");
    const opening = app.openNamedWorkspace(id);
    await vi.waitFor(() =>
      expect(releases.length || app.workspace.activeTab?.id !== oldTab).toBeTruthy(),
    );
    expect(app.workspace.activeTab?.id).toBe(oldTab);
    expect(releases).toHaveLength(2);
    expect(app.workspace.getRetainedTerminals()).toHaveLength(0);
    for (const release of releases) release();
    await opening;
    expect(app.workspace.activeTab?.id).not.toBe(oldTab);
    expect(app.workspace.getRetainedTerminals().some(({ terminal }) => terminal === two)).toBe(
      true,
    );
    held.get(two.sessionId!)!.answer(true);
    expect(writes.get(two.sessionId!)).toEqual([]);
  });

  it("carries the source's parsed output with a completion and its peer copies", async () => {
    const { sessions, guarded, held } = heldWrites();
    const { app, one, two } = await twoPanes(undefined, { sessions });
    app.workspace.focusPane(paneIds(app.workspace.activeTab!.root)[0]!);
    broadcastTab(app);
    await write(one, "\r\n\x1b]133;A\x07$ \x1b]133;B\x07git sta");
    expect(await one.complete()).toBe(true);
    const seen = one.outputSeen;
    expect(seen).toBeGreaterThan(0);
    one.acceptCompletion(one.getCompletion()!.items.findIndex((item) => item.name === "status"));
    await vi.waitFor(() => expect(held.has(one.sessionId!)).toBe(true));
    const source = { session: one.sessionId, epoch: one.inputEpoch, seen };
    expect(guarded.get(one.sessionId!)).toEqual([[source]]);
    held.get(one.sessionId!)!.answer();
    await vi.waitFor(() => expect(held.has(two.sessionId!)).toBe(true));
    expect(guarded.get(two.sessionId!)).toEqual([
      [{ session: two.sessionId, epoch: two.inputEpoch, seen: null }, source],
    ]);
    held.get(two.sessionId!)!.answer();
  });

  it("sends nothing for a busy completion once the source's prompt changed and keeps it from peers", async () => {
    const { sessions, writes, calls, held } = heldWrites();
    const { app, one, two } = await twoPanes(undefined, { sessions });
    app.workspace.focusPane(paneIds(app.workspace.activeTab!.root)[0]!);
    broadcastTab(app);
    await write(one, "\r\n\x1b]133;A\x07$ \x1b]133;B\x07git sta");
    expect(await one.complete()).toBe(true);
    one.acceptCompletion(one.getCompletion()!.items.findIndex((item) => item.name === "status"));
    await vi.waitFor(() => expect(held.has(one.sessionId!)).toBe(true));
    // Another client advances the shell to a new prompt while the write is in flight.
    await write(one, "\r\n\x1b]133;A\x07$ \x1b]133;B\x07");
    held.get(one.sessionId!)!.answer(false);
    await vi.waitFor(() =>
      expect(app.automaticInput.getSnapshot()).toMatchObject([
        { action: "Completion", session: one.sessionId },
      ]),
    );
    expect(calls.get(one.sessionId!)).toBe(1);
    expect(held.has(two.sessionId!)).toBe(false);
    expect(writes.get(one.sessionId!)).toEqual([]);
    expect(writes.get(two.sessionId!)).toEqual([]);
  });

  it("releases peer copies only once the source's suffix is validated", async () => {
    const { sessions, writes, held } = heldWrites();
    const { app, one, two } = await twoPanes(undefined, { sessions });
    app.workspace.focusPane(paneIds(app.workspace.activeTab!.root)[0]!);
    broadcastTab(app);
    await write(one, "\r\n\x1b]133;A\x07$ \x1b]133;B\x07git sta");
    expect(await one.complete()).toBe(true);
    one.acceptCompletion(one.getCompletion()!.items.findIndex((item) => item.name === "status"));
    await vi.waitFor(() => expect(held.has(one.sessionId!)).toBe(true));
    expect(held.has(two.sessionId!)).toBe(false);
    held.get(one.sessionId!)!.answer();
    await vi.waitFor(() => expect(held.has(two.sessionId!)).toBe(true));
    held.get(two.sessionId!)!.answer();
    expect(writes.get(one.sessionId!)).toEqual(["tus "]);
    expect(writes.get(two.sessionId!)).toEqual(["tus "]);
  });
});
