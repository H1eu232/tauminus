// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { afterEach, describe, expect, it, vi } from "vitest";

import type {
  AnswerSpec,
  CommandError,
  PromptRequest,
  TmuxOpenedView,
  TopologyView,
  commands as wireCommands,
} from "./bindings.ts";
import type { SessionEvents, SessionSpec, TmuxEvents } from "./sessions.ts";

const replies = vi.hoisted(() => [] as [number, AnswerSpec][]);
const commands = vi.hoisted(() => ({
  hostOpenBegin: vi.fn<typeof wireCommands.hostOpenBegin>(),
  hostOpenCancel: vi.fn<typeof wireCommands.hostOpenCancel>().mockResolvedValue(true),
  hostConnect: vi
    .fn<typeof wireCommands.hostConnect>()
    .mockResolvedValue({ status: "ok", data: 44 }),
  tmuxOpen: vi.fn<typeof wireCommands.tmuxOpen>(),
  tmuxPaneAttach: vi.fn<typeof wireCommands.tmuxPaneAttach>(),
  tmuxDetach: vi
    .fn<typeof wireCommands.tmuxDetach>()
    .mockResolvedValue({ status: "ok", data: null }),
  sessionClose: vi
    .fn<typeof wireCommands.sessionClose>()
    .mockResolvedValue({ status: "ok", data: null }),
}));
const shells = vi.hoisted(() => [] as [string, string | null][]);

vi.mock("@tauri-apps/api/core", () => ({
  Channel: class {
    onmessage: (message: unknown) => void = () => {};
  },
}));

vi.mock("./bindings.ts", () => ({
  commands: {
    ...commands,
    sshPromptReply: (id: number, answer: AnswerSpec) => {
      replies.push([id, answer]);
      return Promise.resolve(true);
    },
    sessionOpen: (project: string, _size: unknown, shell: string | null) => {
      shells.push([project, shell]);
      return Promise.resolve({ status: "ok", data: 1 });
    },
  },
}));

const { promptChannel, tauriSessions } = await import("./sessions.ts");

const SAVED: Extract<SessionSpec, { kind: "host" }> = {
  kind: "host",
  hostId: "db",
  label: "DB",
  target: { destination: { user: "u", host: "db", port: 22 }, route: { kind: "direct" } },
};
const TMUX: SessionSpec = { kind: "tmux", hostId: "db", label: "DB" };
const FIRST_WINDOW = { window: 1, pane: 2, name: "shell" };
const SIZE = { cols: 80, rows: 24 };

function deferred<T>() {
  let resolve!: (value: T) => void;
  const promise = new Promise<T>((settle) => {
    resolve = settle;
  });
  return { promise, resolve };
}

type Reply<T> = { status: "ok"; data: T } | { status: "error"; error: CommandError };

function ok<T>(data: T): Reply<T> {
  return { status: "ok", data };
}

function savedOpen(spec: SessionSpec) {
  const abort = new AbortController();
  const tmux = {
    opened: vi.fn<TmuxEvents["opened"]>(),
    topology: vi.fn<TmuxEvents["topology"]>(),
    fellBack: vi.fn<TmuxEvents["fellBack"]>(),
  };
  const opened = tauriSessions.open(spec, SIZE, {
    onOutput: vi.fn<SessionEvents["onOutput"]>(),
    onExit: vi.fn<SessionEvents["onExit"]>(),
    signal: abort.signal,
    tmux,
  });
  return { abort, opened, tmux };
}

describe("opening a saved host", () => {
  afterEach(() => vi.clearAllMocks());

  it("cancels a ticket received after the owner aborts without starting a dial", async () => {
    const ticket = deferred<Reply<number>>();
    commands.hostOpenBegin.mockReturnValueOnce(ticket.promise);
    const { abort, opened } = savedOpen(SAVED);
    expect(commands.hostOpenBegin).toHaveBeenCalledWith("db", "shell");
    abort.abort();
    ticket.resolve(ok(10));

    await expect(opened).rejects.toMatchObject({ code: "cancelled" });
    expect(commands.hostOpenCancel).toHaveBeenCalledWith(10);
    expect(commands.hostConnect).not.toHaveBeenCalled();
  });

  it("cancels an in-flight dial and closes a shell when success beats the cancellation", async () => {
    const reply = deferred<Reply<number>>();
    commands.hostOpenBegin.mockResolvedValueOnce(ok(11));
    commands.hostConnect.mockReturnValueOnce(reply.promise);
    const { abort, opened } = savedOpen(SAVED);
    await vi.waitFor(() => expect(commands.hostConnect).toHaveBeenCalledOnce());
    abort.abort();
    expect(commands.hostOpenCancel).toHaveBeenCalledWith(11);
    reply.resolve(ok(45));

    await expect(opened).rejects.toMatchObject({ code: "cancelled" });
    expect(commands.sessionClose).toHaveBeenCalledWith(45);
  });

  it("stops listening for cancellation after handing over a session", async () => {
    commands.hostOpenBegin.mockResolvedValueOnce(ok(12));
    commands.hostConnect.mockResolvedValueOnce(ok(46));
    const { abort, opened } = savedOpen(SAVED);
    await expect(opened).resolves.toMatchObject({ id: 46 });
    abort.abort();
    expect(commands.hostOpenCancel).not.toHaveBeenCalled();
    expect(commands.sessionClose).not.toHaveBeenCalled();
  });

  it("uses the normal saved-host ticket for an explicit plain shell", async () => {
    commands.hostOpenBegin.mockResolvedValueOnce(ok(19));
    commands.hostConnect.mockResolvedValueOnce(ok(51));
    const { opened } = savedOpen({ ...SAVED, plain: true });
    await expect(opened).resolves.toMatchObject({ id: 51 });
    expect(commands.hostOpenBegin).toHaveBeenCalledWith("db", "shell");
    expect(commands.hostConnect.mock.calls[0]?.slice(0, 4)).toEqual(["db", 19, true, SIZE]);
  });

  it("detaches a late tmux control without publishing windows or opening a pane", async () => {
    const reply = deferred<Reply<TmuxOpenedView>>();
    commands.hostOpenBegin.mockResolvedValueOnce(ok(13));
    commands.tmuxOpen.mockReturnValueOnce(reply.promise);
    const { abort, opened, tmux } = savedOpen(TMUX);
    await vi.waitFor(() => expect(commands.tmuxOpen).toHaveBeenCalledOnce());
    abort.abort();
    expect(commands.hostOpenCancel).toHaveBeenCalledWith(13);
    reply.resolve(ok({ control: 5, windows: [FIRST_WINDOW] }));

    await expect(opened).rejects.toMatchObject({ code: "cancelled" });
    expect(commands.tmuxDetach).toHaveBeenCalledWith(5);
    expect(commands.tmuxPaneAttach).not.toHaveBeenCalled();
    expect(tmux.opened).not.toHaveBeenCalled();
  });

  it("detaches a control on abort during attach and closes a late pane", async () => {
    const reply = deferred<Reply<number>>();
    commands.hostOpenBegin.mockResolvedValueOnce(ok(14));
    commands.tmuxOpen.mockResolvedValueOnce(ok({ control: 6, windows: [FIRST_WINDOW] }));
    commands.tmuxPaneAttach.mockReturnValueOnce(reply.promise);
    const { abort, opened, tmux } = savedOpen(TMUX);
    await vi.waitFor(() => expect(commands.tmuxPaneAttach).toHaveBeenCalledOnce());
    const topology = commands.tmuxOpen.mock.calls[0]?.[4];
    topology?.onmessage({ kind: "closed", window: 2 });
    abort.abort();
    topology?.onmessage({ kind: "renamed", window: 1, name: "late" });
    expect(commands.tmuxDetach).toHaveBeenCalledWith(6);
    reply.resolve(ok(47));

    await expect(opened).rejects.toMatchObject({ code: "cancelled" });
    expect(commands.sessionClose).toHaveBeenCalledWith(47);
    expect(tmux.opened).not.toHaveBeenCalled();
    expect(tmux.topology).not.toHaveBeenCalled();
  });

  it("publishes tmux windows and topology only after attaching the first pane", async () => {
    const openReply = deferred<Reply<TmuxOpenedView>>();
    const attachReply = deferred<Reply<number>>();
    commands.hostOpenBegin.mockResolvedValueOnce(ok(17));
    commands.tmuxOpen.mockReturnValueOnce(openReply.promise);
    commands.tmuxPaneAttach.mockReturnValueOnce(attachReply.promise);
    const { opened, tmux } = savedOpen(TMUX);
    await vi.waitFor(() => expect(commands.tmuxOpen).toHaveBeenCalledOnce());
    const topology = commands.tmuxOpen.mock.calls[0]?.[4];
    const early: TopologyView = { kind: "renamed", window: 1, name: "before open reply" };
    topology?.onmessage(early);
    openReply.resolve(ok({ control: 7, windows: [FIRST_WINDOW] }));
    await vi.waitFor(() => expect(commands.tmuxPaneAttach).toHaveBeenCalledOnce());
    const event: TopologyView = { kind: "renamed", window: 1, name: "during attach" };
    topology?.onmessage(event);
    expect(tmux.opened).not.toHaveBeenCalled();
    expect(tmux.topology).not.toHaveBeenCalled();
    attachReply.resolve(ok(49));

    await expect(opened).resolves.toMatchObject({ id: 49 });
    expect(tmux.opened).toHaveBeenCalledWith(7, FIRST_WINDOW, []);
    expect(tmux.topology.mock.calls).toEqual([[early], [event]]);
    expect(commands.tmuxDetach).not.toHaveBeenCalled();
  });

  it("detaches when events overflow during a stalled tmux attach", async () => {
    const attachReply = deferred<Reply<number>>();
    commands.hostOpenBegin.mockResolvedValueOnce(ok(19));
    commands.tmuxOpen.mockResolvedValueOnce(ok({ control: 9, windows: [FIRST_WINDOW] }));
    commands.tmuxPaneAttach.mockReturnValueOnce(attachReply.promise);
    const { opened, tmux } = savedOpen(TMUX);
    await vi.waitFor(() => expect(commands.tmuxPaneAttach).toHaveBeenCalledOnce());
    const topology = commands.tmuxOpen.mock.calls[0]?.[4];
    for (let n = 0; n < 257; n += 1) topology?.onmessage({ kind: "closed", window: n });
    expect(commands.tmuxDetach).toHaveBeenCalledWith(9);
    attachReply.resolve(ok(51));

    await expect(opened).rejects.toMatchObject({ code: "busy" });
    expect(commands.sessionClose).toHaveBeenCalledWith(51);
    expect(tmux.opened).not.toHaveBeenCalled();
    expect(tmux.topology).not.toHaveBeenCalled();
  });

  it("keeps an adopted tmux control when its first pane closes during publication", async () => {
    commands.hostOpenBegin.mockResolvedValueOnce(ok(18));
    commands.tmuxOpen.mockResolvedValueOnce(ok({ control: 8, windows: [FIRST_WINDOW] }));
    commands.tmuxPaneAttach.mockResolvedValueOnce(ok(50));
    const { abort, opened, tmux } = savedOpen(TMUX);
    tmux.opened.mockImplementationOnce(() => abort.abort());

    await expect(opened).rejects.toMatchObject({ code: "cancelled" });
    const event: TopologyView = { kind: "renamed", window: 1, name: "active" };
    commands.tmuxOpen.mock.calls[0]?.[4].onmessage(event);
    expect(tmux.topology).toHaveBeenCalledWith(event);
    expect(commands.sessionClose).toHaveBeenCalledWith(50);
    expect(commands.tmuxDetach).not.toHaveBeenCalled();
  });

  it("never falls back to a create-capable connection after an explicit reattach fails", async () => {
    commands.hostOpenBegin.mockResolvedValueOnce(ok(19));
    commands.tmuxOpen.mockResolvedValueOnce({
      status: "error",
      error: { code: "unsupported", message: "cannot show this tmux session" },
    });
    const { opened, tmux } = savedOpen({ ...TMUX, reattach: "tmux" });

    await expect(opened).rejects.toMatchObject({ code: "unsupported" });
    expect(commands.tmuxOpen.mock.calls[0]?.slice(0, 3)).toEqual(["db", 19, true]);
    expect(commands.hostConnect).not.toHaveBeenCalled();
    expect(commands.tmuxPaneAttach).not.toHaveBeenCalled();
    expect(tmux.fellBack).not.toHaveBeenCalled();
  });

  it("claims another ticket for the plain shell fallback", async () => {
    commands.hostOpenBegin.mockResolvedValueOnce(ok(15)).mockResolvedValueOnce(ok(16));
    commands.tmuxOpen.mockResolvedValueOnce({
      status: "error",
      error: { code: "unsupported", message: "tmux too old" },
    });
    commands.hostConnect.mockResolvedValueOnce(ok(48));
    const { opened, tmux } = savedOpen(TMUX);

    await expect(opened).resolves.toMatchObject({ id: 48 });
    expect(commands.hostOpenBegin.mock.calls).toEqual([
      ["db", "tmux"],
      ["db", "shell"],
    ]);
    expect(commands.tmuxOpen.mock.calls[0]?.slice(0, 2)).toEqual(["db", 15]);
    expect(commands.hostConnect.mock.calls[0]?.slice(0, 2)).toEqual(["db", 16]);
    expect(tmux.fellBack).toHaveBeenCalledWith("tmux too old");
  });
});

const TOUCH: PromptRequest = {
  id: 7,
  prompt: { kind: "securityKeyTouch", keyPath: "~/.ssh/id_ed25519_sk" },
};

describe("promptChannel", () => {
  it("aborts a withdrawn question and sends no answer for it", async () => {
    replies.length = 0;
    let seen: AbortSignal | undefined;
    const channel = promptChannel(
      (_, withdrawn) =>
        new Promise<AnswerSpec>((resolve) => {
          seen = withdrawn;
          withdrawn?.addEventListener("abort", () => resolve({ kind: "cancel" }));
        }),
    );
    channel.onmessage(TOUCH);
    expect(seen?.aborted).toBe(false);
    channel.onmessage({ id: 7, prompt: { kind: "withdrawn" } });
    expect(seen?.aborted).toBe(true);
    await vi.waitFor(() => expect(seen?.aborted).toBe(true));
    await new Promise((resolve) => setTimeout(resolve, 10));
    expect(replies).toEqual([]);

    // A withdrawal for a question it never had changes nothing.
    channel.onmessage({ id: 99, prompt: { kind: "withdrawn" } });
    expect(replies).toEqual([]);
  });

  it("sends an answered question's answer, and a cancel when asking fails", async () => {
    replies.length = 0;
    const channel = promptChannel(async (prompt) =>
      prompt.kind === "password" ? { kind: "secret", value: "pw" } : Promise.reject(new Error()),
    );
    channel.onmessage({ id: 1, prompt: { kind: "password", endpoint: "a@db" } });
    channel.onmessage(TOUCH);
    await vi.waitFor(() => expect(replies).toHaveLength(2));
    expect(replies).toContainEqual([1, { kind: "secret", value: "pw" }]);
    expect(replies).toContainEqual([7, { kind: "cancel" }]);
    // Withdrawn after it was answered: nothing more is sent.
    channel.onmessage({ id: 1, prompt: { kind: "withdrawn" } });
    await new Promise((resolve) => setTimeout(resolve, 10));
    expect(replies).toHaveLength(2);
  });
});

describe("tauriSessions", () => {
  it("passes the saved host and project ids when opening an SSH shell", async () => {
    commands.hostConnect.mockClear();
    commands.hostOpenBegin.mockResolvedValueOnce(ok(23)).mockResolvedValueOnce(ok(24));
    const events = { onOutput: () => {}, onExit: () => {} };
    const size = { cols: 80, rows: 24 };
    const host: SessionSpec = {
      kind: "host",
      hostId: "web",
      label: "Web",
      target: {
        destination: { host: "web.test", port: 22, user: "me" },
        route: { kind: "direct" },
      },
    };
    await tauriSessions.open({ ...host, project: "api" }, size, events);
    await tauriSessions.open(host, size, events);
    expect(commands.hostConnect.mock.calls.map((args) => args.slice(0, 5))).toEqual([
      ["web", 23, null, size, "api"],
      ["web", 24, null, size, null],
    ]);
  });

  it("opens a shell of This computer in its project's folder", async () => {
    shells.length = 0;
    const events = { onOutput: () => {}, onExit: () => {} };
    const size = { cols: 80, rows: 24 };
    await tauriSessions.open({ kind: "local", project: "api" }, size, events);
    await tauriSessions.open({ kind: "local", project: "home" }, size, events);
    expect(shells).toEqual([
      ["api", null],
      ["home", null],
    ]);
  });

  it("passes a shell picked for one session to the backend", async () => {
    shells.length = 0;
    const events = { onOutput: () => {}, onExit: () => {} };
    const size = { cols: 80, rows: 24 };
    await tauriSessions.open({ kind: "local", project: "api", shell: "/bin/zsh" }, size, events);
    expect(shells).toEqual([["api", "/bin/zsh"]]);
  });
});
