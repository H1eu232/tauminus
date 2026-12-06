// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { afterEach, describe, expect, it, vi } from "vitest";
import { render } from "vitest-browser-react";

import {
  type ClipboardAccess,
  type ClipboardGateClient,
  type GridSize,
  type SessionClient,
  type SessionEvents,
  type SessionSpec,
  type TerminalSession,
  settingFromSpec,
} from "@/ipc/index.ts";
import { fakeSettings } from "@/ipc/fake-settings.ts";

import "@/app/styles.css";

import type { GuardSource } from "./command-guard.ts";
import { type ConfigFeed, DEFAULT_TERMINAL_CONFIG, type TerminalConfig } from "./config.ts";
import { OutputScheduler } from "./output-scheduler.ts";
import { TerminalController } from "./controller.ts";
import { MAX_OSC52_PAYLOAD } from "./paste.ts";
import { TerminalView } from "./TerminalView.tsx";

type Policy = "deny" | "write" | "both";

function grant(policy: Policy, access: ClipboardAccess): Policy {
  if (policy === "both" || access === "read") return "both";
  return "write";
}

function merge(a: Policy, b: Policy): Policy {
  if (a === "both" || b === "both") return "both";
  if (a === "write" || b === "write") return "write";
  return "deny";
}

/**
 * Mirrors the backend `ClipboardGate` + OS clipboard for browser-level tests:
 * per-host decisions are stored in `fakeSettings`, per-session decisions in
 * memory only, and the OS clipboard is touched only when allowed.
 */
class FakeClipboardBackend {
  systemClipboard = "initial-clipboard";
  readonly settings = fakeSettings();
  readonly #sessionHosts = new Map<number, string | null>();
  readonly #sessionGrants = new Map<number, Policy>();

  registerSession(sessionId: number, hostId: string | null): void {
    this.#sessionHosts.set(sessionId, hostId);
  }

  async #policyFor(sessionId: number): Promise<{ policy: Policy; hostId: string | null }> {
    const hostId = this.#sessionHosts.get(sessionId) ?? null;
    const views = await this.settings.list(hostId ?? undefined);
    const entry = views.find((v) => v.id === "terminal.clipboard");
    const raw = entry ? settingFromSpec(entry.value) : "deny";
    const hostPolicy: Policy = raw === "write" || raw === "both" ? raw : "deny";
    const sessionPolicy = this.#sessionGrants.get(sessionId) ?? "deny";
    return { policy: merge(hostPolicy, sessionPolicy), hostId };
  }

  readonly client: ClipboardGateClient = {
    osc52Write: async (sessionId, payload) => {
      if (payload.length > MAX_OSC52_PAYLOAD) throw new Error("OSC 52 payload is over 1 MiB");
      const { policy, hostId } = await this.#policyFor(sessionId);
      if (policy !== "write" && policy !== "both") {
        return { kind: "denied", hostId };
      }
      this.systemClipboard = atob(payload);
      return { kind: "allowed" };
    },
    osc52Read: async (sessionId) => {
      const { policy, hostId } = await this.#policyFor(sessionId);
      if (policy !== "both") {
        return { kind: "denied", hostId };
      }
      return { kind: "allowed", payload: btoa(this.systemClipboard) };
    },
    allowSession: async (sessionId, access) => {
      const current = this.#sessionGrants.get(sessionId) ?? "deny";
      this.#sessionGrants.set(sessionId, grant(current, access));
    },
    allowHost: async (sessionId, access) => {
      const hostId = this.#sessionHosts.get(sessionId);
      if (!hostId) throw new Error("no saved host");
      const { policy } = await this.#policyFor(sessionId);
      const next = grant(policy, access);
      const settings = await this.settings.override(hostId, "terminal.clipboard", next);
      return { hostId, settings };
    },
  };
}

class FakeSessions implements SessionClient {
  #nextId = 1;
  readonly writes = new Map<number, string[]>();

  open(_spec: SessionSpec, _size: GridSize, _events: SessionEvents): Promise<TerminalSession> {
    const id = this.#nextId++;
    this.writes.set(id, []);
    const session: TerminalSession = {
      id,
      write: async (data) => {
        this.writes.get(id)?.push(data);
      },
      writeBytes: async () => {},
      resize: async () => {},
      acknowledge: async () => {},
      close: async () => {},
    };
    return Promise.resolve(session);
  }
}

class Feed implements ConfigFeed {
  config: TerminalConfig;
  listeners = new Set<() => void>();
  constructor(config: Partial<TerminalConfig> = {}) {
    this.config = { ...DEFAULT_TERMINAL_CONFIG, ...config };
  }
  current = () => this.config;
  subscribe = (listener: () => void) => {
    this.listeners.add(listener);
    return () => this.listeners.delete(listener);
  };
}

const controllers: TerminalController[] = [];
afterEach(() => {
  for (const controller of controllers.splice(0)) controller.dispose();
});

const hostSpec = (hostId: string, label: string): SessionSpec => ({
  kind: "host",
  hostId,
  label,
  target: {
    destination: { user: "ops", host: label, port: 22 },
    route: { kind: "direct" },
  },
});

const clipboardSequence = (text: string) =>
  new TextEncoder().encode(`\u001b]52;c;${btoa(text)}\u0007`);

const writeOut = (controller: TerminalController, text: string) =>
  new Promise<void>((resolve) => {
    controller.terminal.write(text, resolve);
  });

describe("OSC 52 clipboard policy", () => {
  it("authorizes a startup write only after the opening session is identified", async () => {
    const backend = new FakeClipboardBackend();
    const sessions = new FakeSessions();
    const regular = sessions.open.bind(sessions);
    let finish!: () => void;
    vi.spyOn(sessions, "open").mockImplementation(async (...args) => {
      const session = await regular(...args);
      backend.registerSession(session.id, "h-1");
      await new Promise<void>((resolve) => {
        finish = resolve;
      });
      return session;
    });
    const gate = vi.spyOn(backend.client, "osc52Write");
    const controller = new TerminalController(sessions, {
      spec: hostSpec("h-1", "app-box"),
      clipboardGate: backend.client,
    });
    controllers.push(controller);
    await render(
      <div style={{ width: 640, height: 320 }}>
        <TerminalView controller={controller} className="h-full w-full" />
      </div>,
    );
    await vi.waitUntil(() => Boolean(finish));
    await writeOut(controller, `\u001b]52;c;${btoa("startup")}\u0007`);
    await writeOut(controller, `\u001b]52;c;${btoa("second")}\u0007`);
    expect(gate).not.toHaveBeenCalled();
    finish();
    await vi.waitFor(() => expect(controller.getClipboardBlocked()?.hostId).toBe("h-1"));
    expect(gate.mock.calls).toEqual([
      [controller.sessionId, btoa("startup")],
      [controller.sessionId, btoa("second")],
    ]);
    expect(controller.getClipboardBlocked()?.count).toBe(2);
    expect(backend.systemClipboard).toBe("initial-clipboard");
  });

  it.each(["end", "dispose", "fail"])("discards a startup write on %s", async (outcome) => {
    const backend = new FakeClipboardBackend();
    const sessions = new FakeSessions();
    const regular = sessions.open.bind(sessions);
    let finish!: () => void;
    let events!: SessionEvents;
    vi.spyOn(sessions, "open").mockImplementation(async (...args) => {
      events = args[2];
      const session = await regular(...args);
      await new Promise<void>((resolve, reject) => {
        finish = outcome === "fail" ? () => reject(new Error("opening failed")) : resolve;
      });
      return session;
    });
    const gate = vi.spyOn(backend.client, "osc52Write");
    const controller = new TerminalController(sessions, {
      spec: hostSpec("h-1", "app-box"),
      clipboardGate: backend.client,
    });
    controllers.push(controller);
    await render(
      <div style={{ width: 640, height: 320 }}>
        <TerminalView controller={controller} className="h-full w-full" />
      </div>,
    );
    await vi.waitUntil(() => Boolean(finish));
    events.onOutput(new TextEncoder().encode(`\u001b]52;c;${btoa("old")}\u0007`));
    await writeOut(controller, "x");
    if (outcome === "end") events.onExit(0, false);
    if (outcome === "dispose") controller.dispose();
    finish();
    await Promise.resolve();
    await Promise.resolve();
    expect(gate).not.toHaveBeenCalled();
    expect(backend.systemClipboard).toBe("initial-clipboard");
  });

  it("drops native clipboard output parsed after reconnect and authorizes the new session's write", async () => {
    const backend = new FakeClipboardBackend();
    const sessions = new FakeSessions();
    const regular = sessions.open.bind(sessions);
    const events: SessionEvents[] = [];
    vi.spyOn(sessions, "open").mockImplementation(async (...args) => {
      events.push(args[2]);
      const session = await regular(...args);
      backend.registerSession(session.id, "h-1");
      return session;
    });
    const tasks: (() => void)[] = [];
    const output = new OutputScheduler({
      slice: 1024,
      direct: 1,
      turnMs: 1000,
      stallMs: 5000,
      post: (task) => tasks.push(task),
      hidden: () => false,
    });
    const gate = vi.spyOn(backend.client, "osc52Write");
    const controller = new TerminalController(sessions, {
      // A remote session whose lost connection waits for Retry: a saved SSH
      // host's reconnects through its link instead.
      spec: { kind: "telnet", hostId: "h-1", label: "test" },
      clipboardGate: backend.client,
      output,
    });
    controllers.push(controller);
    await render(
      <div style={{ width: 640, height: 320 }}>
        <TerminalView controller={controller} className="h-full w-full" />
      </div>,
    );
    await vi.waitFor(() => expect(controller.status.kind).toBe("running"));
    const oldId = controller.sessionId;

    events[0]!.onOutput(clipboardSequence("old"));
    expect(tasks).toHaveLength(1);
    events[0]!.onExit(1, true);
    controller.retry();
    await vi.waitFor(() => expect(controller.status.kind).toBe("running"));
    expect(controller.sessionId).not.toBe(oldId);
    events[1]!.onOutput(clipboardSequence("new"));
    tasks.shift()!();
    await vi.waitFor(() => expect(gate.mock.calls).toEqual([[controller.sessionId, btoa("new")]]));
    expect(backend.systemClipboard).toBe("initial-clipboard");
  });

  it.each(["count", "bytes"])(
    "applies the newest permitted startup write under %s pressure",
    async (pressure) => {
      const backend = new FakeClipboardBackend();
      const sessions = new FakeSessions();
      const regular = sessions.open.bind(sessions);
      let finish!: () => void;
      vi.spyOn(sessions, "open").mockImplementation(async (...args) => {
        const session = await regular(...args);
        backend.registerSession(session.id, "host");
        await backend.client.allowSession(session.id, "write");
        await new Promise<void>((resolve) => {
          finish = resolve;
        });
        return session;
      });
      const write = backend.client.osc52Write.bind(backend.client);
      let release!: () => void;
      const hold = new Promise<void>((resolve) => {
        release = resolve;
      });
      const gate = vi
        .spyOn(backend.client, "osc52Write")
        .mockImplementation(async (id, payload) => {
          await hold;
          return write(id, payload);
        });
      const controller = new TerminalController(sessions, {
        spec: hostSpec("host", "test"),
        clipboardGate: backend.client,
      });

      controllers.push(controller);
      await render(
        <div style={{ width: 640, height: 320 }}>
          <TerminalView controller={controller} className="h-full w-full" />
        </div>,
      );
      await vi.waitUntil(() => Boolean(finish));
      const values =
        pressure === "count"
          ? Array.from({ length: 65 }, (_, i) => String(i))
          : ["a".repeat(500000), "b".repeat(500000)];
      // oxlint-disable-next-line no-await-in-loop -- Finish parsing each complete request before sending the next one.
      for (const value of values) await writeOut(controller, `\u001b]52;c;${btoa(value)}\u0007`);
      expect(gate).not.toHaveBeenCalled();
      finish();
      await vi.waitFor(() => expect(gate).toHaveBeenCalledTimes(1));
      expect(controller.getClipboardSkipped()).toEqual({
        sessionId: controller.sessionId,
        count: 1,
      });
      release();
      await vi.waitFor(() => expect(backend.systemClipboard === values.at(-1)).toBe(true));
      expect(gate.mock.calls.map(([id, payload]) => [id, payload.length])).toEqual(
        values.slice(1).map((value) => [controller.sessionId, btoa(value).length]),
      );
      expect(
        gate.mock.calls.every(([, payload], index) => atob(payload) === values[index + 1]),
      ).toBe(true);
    },
  );

  it("denies OSC 52 write by default and leaves the system clipboard unchanged", async () => {
    const backend = new FakeClipboardBackend();
    const sessions = new FakeSessions();
    const controller = new TerminalController(sessions, {
      spec: hostSpec("h-1", "app-box"),
      clipboardGate: backend.client,
    });
    controllers.push(controller);

    await render(
      <div style={{ width: 640, height: 320 }}>
        <TerminalView controller={controller} className="h-full w-full" />
      </div>,
    );
    await vi.waitFor(() => expect(controller.status.kind).toBe("running"));
    backend.registerSession(controller.sessionId!, "h-1");

    await writeOut(controller, `\u001b]52;c;${btoa("stolen-or-pushed")}\u0007`);

    await vi.waitFor(() => expect(controller.getClipboardBlocked()).toBeDefined());
    expect(backend.systemClipboard).toBe("initial-clipboard");
    expect(controller.getClipboardBlocked()?.hostId).toBe("h-1");
  });

  it("allowing one session does not allow another session on the same host and stays in memory only", async () => {
    const backend = new FakeClipboardBackend();
    const sessions = new FakeSessions();
    const c1 = new TerminalController(sessions, {
      spec: hostSpec("h-1", "app-box"),
      clipboardGate: backend.client,
    });
    const c2 = new TerminalController(sessions, {
      spec: hostSpec("h-1", "app-box"),
      clipboardGate: backend.client,
    });
    controllers.push(c1, c2);

    await render(
      <div style={{ width: 640, height: 320 }}>
        <TerminalView controller={c1} className="h-1/2 w-full" />
        <TerminalView controller={c2} className="h-1/2 w-full" />
      </div>,
    );
    await vi.waitFor(() => {
      expect(c1.status.kind).toBe("running");
      expect(c2.status.kind).toBe("running");
    });
    backend.registerSession(c1.sessionId!, "h-1");
    backend.registerSession(c2.sessionId!, "h-1");

    // First attempt on c1 is denied and surfaces the quiet mark.
    await writeOut(c1, `\u001b]52;c;${btoa("from-s1")}\u0007`);
    await vi.waitFor(() => expect(c1.getClipboardBlocked()).toBeDefined());
    expect(backend.systemClipboard).toBe("initial-clipboard");

    // Allow for session c1 only.
    await c1.allowClipboard("session");
    expect(c1.getClipboardBlocked()).toBeUndefined();

    // c1 can now write to the system clipboard.
    await writeOut(c1, `\u001b]52;c;${btoa("from-s1")}\u0007`);
    await vi.waitFor(() => expect(backend.systemClipboard).toBe("from-s1"));

    // Settings still hold default deny (session allow is in memory only).
    const hostSettings = await backend.settings.list("h-1");
    expect(settingFromSpec(hostSettings.find((v) => v.id === "terminal.clipboard")!.value)).toBe(
      "deny",
    );

    // Another session c2 on the same host is still denied.
    await writeOut(c2, `\u001b]52;c;${btoa("from-s2")}\u0007`);
    await vi.waitFor(() => expect(c2.getClipboardBlocked()).toBeDefined());
    expect(backend.systemClipboard).toBe("from-s1");
  });

  it("stores Allow for this host in settings so other sessions on that host can write", async () => {
    const backend = new FakeClipboardBackend();
    const sessions = new FakeSessions();
    const c1 = new TerminalController(sessions, {
      spec: hostSpec("h-1", "app-box"),
      clipboardGate: backend.client,
    });
    const c2 = new TerminalController(sessions, {
      spec: hostSpec("h-1", "app-box"),
      clipboardGate: backend.client,
    });
    controllers.push(c1, c2);

    await render(
      <div style={{ width: 640, height: 320 }}>
        <TerminalView controller={c1} className="h-1/2 w-full" />
        <TerminalView controller={c2} className="h-1/2 w-full" />
      </div>,
    );
    await vi.waitFor(() => {
      expect(c1.status.kind).toBe("running");
      expect(c2.status.kind).toBe("running");
    });
    backend.registerSession(c1.sessionId!, "h-1");
    backend.registerSession(c2.sessionId!, "h-1");

    await writeOut(c1, `\u001b]52;c;${btoa("first")}\u0007`);
    await vi.waitFor(() => expect(c1.getClipboardBlocked()).toBeDefined());

    await c1.allowClipboard("host");
    const hostSettings = await backend.settings.list("h-1");
    const entry = hostSettings.find((v) => v.id === "terminal.clipboard")!;
    expect(settingFromSpec(entry.value)).toBe("write");
    expect(entry.source).toBe("host");

    // Second session on the same host is now allowed to write.
    await writeOut(c2, `\u001b]52;c;${btoa("from-s2")}\u0007`);
    await vi.waitFor(() => expect(backend.systemClipboard).toBe("from-s2"));
  });

  it("refuses OSC 52 read queries by default and sends no clipboard content", async () => {
    const backend = new FakeClipboardBackend();
    const sessions = new FakeSessions();
    const controller = new TerminalController(sessions, {
      spec: hostSpec("h-1", "app-box"),
      clipboardGate: backend.client,
    });
    controllers.push(controller);

    await render(
      <div style={{ width: 640, height: 320 }}>
        <TerminalView controller={controller} className="h-full w-full" />
      </div>,
    );
    await vi.waitFor(() => expect(controller.status.kind).toBe("running"));
    backend.registerSession(controller.sessionId!, "h-1");

    await writeOut(controller, "\u001b]52;c;?\u0007");
    await new Promise((r) => setTimeout(r, 30));
    expect(sessions.writes.get(controller.sessionId!)).toEqual([]);

    // Once host policy is set to "both", the read query receives the encoded clipboard.
    await backend.settings.override("h-1", "terminal.clipboard", "both");
    await writeOut(controller, "\u001b]52;c;?\u0007");
    await vi.waitFor(() =>
      expect(sessions.writes.get(controller.sessionId!)).toContain(
        `\u001b]52;c;${btoa("initial-clipboard")}\u001b\\`,
      ),
    );
  });
});

describe("multi-line paste confirmation and targets", () => {
  it("shows target host, project and tab for a 3-line paste and sends nothing until confirmed", async () => {
    const sessions = new FakeSessions();
    const feed = new Feed({ paste: "ask" });
    const controller = new TerminalController(sessions, {
      spec: hostSpec("h-dev", "dev-box"),
      config: feed,
    });
    controllers.push(controller);

    const screen = await render(
      <div style={{ width: 640, height: 320 }}>
        <TerminalView
          controller={controller}
          project="/srv/api"
          tab="deploy"
          className="h-full w-full"
        />
      </div>,
    );
    await vi.waitFor(() => expect(controller.status.kind).toBe("running"));

    controller.terminal.paste("echo one\necho two\necho three");

    const dialog = screen.getByTestId("paste-dialog");
    await expect.element(dialog).toBeVisible();
    const target = screen.getByTestId("paste-target");
    await expect.element(target).toHaveTextContent("Target: dev-box / /srv/api / deploy");

    // Nothing has been sent before confirmation.
    expect(sessions.writes.get(controller.sessionId!)).toEqual([]);

    // Cancel sends nothing.
    await screen.getByRole("button", { name: "Cancel" }).click();
    await expect.element(dialog).not.toBeInTheDocument();
    expect(sessions.writes.get(controller.sessionId!)).toEqual([]);

    // Confirming sends the 3-line paste.
    controller.terminal.paste("echo one\necho two\necho three");
    await expect.element(screen.getByTestId("paste-dialog")).toBeVisible();
    await screen.getByRole("button", { name: "Paste" }).click();
    await vi.waitFor(() =>
      expect(sessions.writes.get(controller.sessionId!)?.join("")).toContain("echo one"),
    );
  });

  it("still asks for multi-line paste on a prod host even when terminal.paste is always", async () => {
    const sessions = new FakeSessions();
    const feed = new Feed({ paste: "always" });
    const guard: GuardSource = {
      active: () => true,
      prod: () => true,
      name: () => "prod-db",
      subscribe: () => () => {},
      check: async () => ({ class: "clean", findings: [], incomplete: false }),
    };
    const controller = new TerminalController(sessions, {
      spec: hostSpec("h-prod", "prod-db"),
      config: feed,
      guard,
    });
    controllers.push(controller);

    const screen = await render(
      <div style={{ width: 640, height: 320 }}>
        <TerminalView
          controller={controller}
          project="/srv/prod"
          tab="db-shell"
          className="h-full w-full"
        />
      </div>,
    );
    await vi.waitFor(() => expect(controller.status.kind).toBe("running"));

    controller.terminal.paste("echo one\necho two\necho three");

    const dialog = screen.getByTestId("guard-dialog");
    await expect.element(dialog).toBeVisible();
    const target = screen.getByTestId("paste-target");
    await expect.element(target).toHaveTextContent("Target: prod-db / /srv/prod / db-shell");

    // Nothing sent until confirmed.
    expect(sessions.writes.get(controller.sessionId!)).toEqual([]);
  });

  it("holds broadcast delivery to an unguarded peer until a prod paste is confirmed and cancels both", async () => {
    const sessions = new FakeSessions();
    const feed = new Feed({ paste: "always" });
    const guard: GuardSource = {
      active: () => true,
      prod: () => true,
      name: () => "prod-db",
      subscribe: () => () => {},
      check: async () => ({ class: "clean", findings: [], incomplete: false }),
    };
    const prod = new TerminalController(sessions, {
      spec: hostSpec("h-prod", "prod-db"),
      config: feed,
      guard,
    });
    const peer = new TerminalController(sessions, {
      spec: hostSpec("h-dev", "dev-box"),
      config: feed,
    });
    prod.setInputListener((data) => peer.typeShared(data));
    controllers.push(prod, peer);

    const screen = await render(
      <div style={{ width: 640, height: 320 }}>
        <TerminalView controller={prod} className="h-1/2 w-full" />
        <TerminalView controller={peer} className="h-1/2 w-full" />
      </div>,
    );
    await vi.waitFor(() => {
      expect(prod.status.kind).toBe("running");
      expect(peer.status.kind).toBe("running");
    });

    prod.terminal.paste("echo one\necho two\necho three");

    const dialog = screen.getByTestId("guard-dialog");
    await expect.element(dialog).toBeVisible();
    // Neither the prod session nor the unguarded broadcast peer received anything yet.
    expect(sessions.writes.get(prod.sessionId!)).toEqual([]);
    expect(sessions.writes.get(peer.sessionId!)).toEqual([]);

    // Cancelling leaves both sessions untouched.
    await screen.getByRole("button", { name: "Cancel" }).click();
    await expect.element(dialog).not.toBeInTheDocument();
    expect(sessions.writes.get(prod.sessionId!)).toEqual([]);
    expect(sessions.writes.get(peer.sessionId!)).toEqual([]);

    // Confirming delivers to prod and then broadcasts to peer.
    prod.terminal.paste("echo one\necho two\necho three");
    await expect.element(screen.getByTestId("guard-dialog")).toBeVisible();
    await screen.getByRole("button", { name: "Paste" }).click();
    await vi.waitFor(() => {
      expect(sessions.writes.get(prod.sessionId!)?.join("")).toContain("echo one");
      expect(sessions.writes.get(peer.sessionId!)?.join("")).toContain("echo one");
    });
  });

  it("keeps broadcast write order when Enter is pressed while a guarded paste check is pending", async () => {
    const sessions = new FakeSessions();
    const feed = new Feed({ paste: "always" });
    let resolveCheck: (() => void) | undefined;
    const guard: GuardSource = {
      active: () => true,
      prod: () => true,
      name: () => "prod-db",
      subscribe: () => () => {},
      check: () =>
        new Promise((resolve) => {
          resolveCheck = () => resolve({ class: "clean", findings: [], incomplete: false });
        }),
    };
    const prod = new TerminalController(sessions, {
      spec: hostSpec("h-prod", "prod-db"),
      config: feed,
      guard,
    });
    const peer = new TerminalController(sessions, {
      spec: hostSpec("h-dev", "dev-box"),
      config: feed,
    });
    prod.setInputListener((data) => peer.typeShared(data));
    controllers.push(prod, peer);

    const screen = await render(
      <div style={{ width: 640, height: 320 }}>
        <TerminalView controller={prod} className="h-1/2 w-full" />
        <TerminalView controller={peer} className="h-1/2 w-full" />
      </div>,
    );
    await vi.waitFor(() => {
      expect(prod.status.kind).toBe("running");
      expect(peer.status.kind).toBe("running");
    });

    prod.terminal.paste("echo one\necho two");
    // Press Enter while the guard check for the paste is still in flight.
    prod.terminal.input("\r");

    // Neither pane receives Enter ahead of the paste.
    expect(sessions.writes.get(prod.sessionId!)).toEqual([]);
    expect(sessions.writes.get(peer.sessionId!)).toEqual([]);

    await vi.waitFor(() => expect(resolveCheck).toBeDefined());
    resolveCheck!();

    await expect.element(screen.getByTestId("guard-dialog")).toBeVisible();
    expect(sessions.writes.get(peer.sessionId!)).toEqual([]);

    await screen.getByRole("button", { name: "Paste" }).click();
    // Resolve the guard check for the queued Enter as well, if it runs.
    await vi.waitFor(() => {
      if (resolveCheck) {
        const done = resolveCheck;
        resolveCheck = undefined;
        done();
      }
      expect(sessions.writes.get(prod.sessionId!)).toEqual(["echo one\recho two", "\r"]);
      expect(sessions.writes.get(peer.sessionId!)).toEqual(["echo one\recho two", "\r"]);
    });
  });

  it("discards queued Enter on a broadcast peer when the peer paste confirmation is cancelled", async () => {
    const sessions = new FakeSessions();
    const prodFeed = new Feed({ paste: "always" });
    const peerFeed = new Feed({ paste: "ask" });
    let resolveCheck: (() => void) | undefined;
    const guard: GuardSource = {
      active: () => true,
      prod: () => true,
      name: () => "prod-db",
      subscribe: () => () => {},
      check: () =>
        new Promise((resolve) => {
          resolveCheck = () => resolve({ class: "clean", findings: [], incomplete: false });
        }),
    };
    const prod = new TerminalController(sessions, {
      spec: hostSpec("h-prod", "prod-db"),
      config: prodFeed,
      guard,
    });
    const peer = new TerminalController(sessions, {
      spec: hostSpec("h-dev", "dev-box"),
      config: peerFeed,
    });
    prod.setInputListener((data) => peer.typeShared(data));
    controllers.push(prod, peer);

    const screen = await render(
      <div style={{ width: 640, height: 320 }}>
        <TerminalView controller={prod} className="h-1/2 w-full" />
        <TerminalView controller={peer} className="h-1/2 w-full" />
      </div>,
    );
    await vi.waitFor(() => {
      expect(prod.status.kind).toBe("running");
      expect(peer.status.kind).toBe("running");
    });

    prod.terminal.paste("echo one\necho two");
    // Press Enter while the source guard check is still pending.
    prod.terminal.input("\r");

    await vi.waitFor(() => expect(resolveCheck).toBeDefined());
    resolveCheck!();
    resolveCheck = undefined;

    // Approve the source paste; the peer queues its own paste confirmation and
    // holds the broadcast Enter behind it.
    await expect.element(screen.getByTestId("guard-dialog")).toBeVisible();
    await screen.getByRole("button", { name: "Paste" }).click();

    await vi.waitFor(() => {
      if (resolveCheck) {
        const done = resolveCheck;
        resolveCheck = undefined;
        done();
      }
      expect(sessions.writes.get(prod.sessionId!)).toEqual(["echo one\recho two", "\r"]);
    });

    // Cancel the peer's paste confirmation: neither the paste nor the queued
    // Enter should be sent to the peer.
    await expect.element(screen.getByTestId("paste-dialog")).toBeVisible();
    expect(sessions.writes.get(peer.sessionId!)).toEqual([]);
    await screen.getByRole("button", { name: "Cancel" }).click();
    await expect.element(screen.getByTestId("paste-dialog")).not.toBeInTheDocument();
    expect(sessions.writes.get(peer.sessionId!)).toEqual([]);
  });

  it("prompts for an unbracketed multi-line paste that begins with an escape character", async () => {
    const sessions = new FakeSessions();
    const feed = new Feed({ paste: "ask" });
    const controller = new TerminalController(sessions, {
      spec: hostSpec("h-dev", "dev-box"),
      config: feed,
    });
    controllers.push(controller);

    const screen = await render(
      <div style={{ width: 640, height: 320 }}>
        <TerminalView controller={controller} className="h-full w-full" />
      </div>,
    );
    await vi.waitFor(() => expect(controller.status.kind).toBe("running"));
    expect(controller.terminal.modes.bracketedPasteMode).toBe(false);

    controller.terminal.paste("\u001b[31mhello\necho two");

    await expect.element(screen.getByTestId("paste-dialog")).toBeVisible();
    expect(sessions.writes.get(controller.sessionId!)).toEqual([]);

    await screen.getByRole("button", { name: "Cancel" }).click();
    expect(sessions.writes.get(controller.sessionId!)).toEqual([]);
  });

  it("prompts for an unbracketed paste with leading blank lines without writing to the session", async () => {
    const sessions = new FakeSessions();
    const feed = new Feed({ paste: "ask" });
    const controller = new TerminalController(sessions, {
      spec: hostSpec("h-dev", "dev-box"),
      config: feed,
    });
    controllers.push(controller);

    const screen = await render(
      <div style={{ width: 640, height: 320 }}>
        <TerminalView controller={controller} className="h-full w-full" />
      </div>,
    );
    await vi.waitFor(() => expect(controller.status.kind).toBe("running"));
    expect(controller.terminal.modes.bracketedPasteMode).toBe(false);

    controller.terminal.paste("\n\necho pasted\n");

    await expect.element(screen.getByTestId("paste-dialog")).toBeVisible();
    expect(sessions.writes.get(controller.sessionId!)).toEqual([]);

    await screen.getByRole("button", { name: "Cancel" }).click();
    await expect.element(screen.getByTestId("paste-dialog")).not.toBeInTheDocument();
    expect(sessions.writes.get(controller.sessionId!)).toEqual([]);
  });

  it("runs multiple startup snippets on an unguarded host without queuing a paste confirmation", async () => {
    const sessions = new FakeSessions();
    const feed = new Feed({ paste: "ask" });
    const unguarded = new TerminalController(sessions, {
      spec: hostSpec("h-dev", "dev-box"),
      config: feed,
    });
    const guard: GuardSource = {
      active: () => true,
      prod: () => true,
      name: () => "prod-db",
      subscribe: () => () => {},
      check: async () => ({ class: "clean", findings: [], incomplete: false }),
    };
    const guarded = new TerminalController(sessions, {
      spec: hostSpec("h-prod", "prod-db"),
      config: feed,
      guard,
    });
    controllers.push(unguarded, guarded);

    const screen = await render(
      <div style={{ width: 640, height: 320 }}>
        <TerminalView controller={unguarded} className="h-1/2 w-full" />
        <TerminalView controller={guarded} className="h-1/2 w-full" />
      </div>,
    );
    await vi.waitFor(() => {
      expect(unguarded.status.kind).toBe("running");
      expect(guarded.status.kind).toBe("running");
    });

    // Startup snippets call controller.type(text) with two one-line commands joined by newline.
    unguarded.type("export A=1\nexport B=2\n");
    await vi.waitFor(() =>
      expect(sessions.writes.get(unguarded.sessionId!)?.join("")).toBe("export A=1\nexport B=2\n"),
    );
    expect(unguarded.getPasteRequest()).toBeUndefined();

    // Guarded host still checks startup snippets through the prod guard as before.
    guarded.type("export A=1\nexport B=2\n");
    await expect.element(screen.getByTestId("guard-dialog")).toBeVisible();
    expect(sessions.writes.get(guarded.sessionId!)).toEqual([]);
  });
});
