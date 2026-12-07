// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { afterEach, describe, expect, it, vi } from "vitest";

import type {
  AnswerSpec,
  CommandError,
  PromptRequest,
  RuntimeAttachedView,
  TopologyView,
  commands as wireCommands,
} from "./bindings.ts";
import type { RuntimeEvents, SessionEvents, SessionSpec } from "./sessions.ts";

const replies = vi.hoisted(() => [] as [number, AnswerSpec][]);
const commands = vi.hoisted(() => ({
  agentOpenPlain: vi.fn<typeof wireCommands.agentOpenPlain>(),
  hostOpenBegin: vi.fn<typeof wireCommands.hostOpenBegin>(),
  hostOpenCancel: vi.fn<typeof wireCommands.hostOpenCancel>().mockResolvedValue(true),
  hostConnect: vi
    .fn<typeof wireCommands.hostConnect>()
    .mockResolvedValue({ status: "ok", data: 44 }),
  runtimeAttach: vi.fn<typeof wireCommands.runtimeAttach>(),
  runtimeCreate: vi.fn<typeof wireCommands.runtimeCreate>(),
  runtimePaneAttach: vi.fn<typeof wireCommands.runtimePaneAttach>(),
  runtimeWindowResolve: vi.fn<typeof wireCommands.runtimeWindowResolve>(),
  runtimeDetach: vi
    .fn<typeof wireCommands.runtimeDetach>()
    .mockResolvedValue({ status: "ok", data: null }),
  runtimeEnd: vi.fn<typeof wireCommands.runtimeEnd>(),
  runtimeScreenCheck: vi
    .fn<typeof wireCommands.runtimeScreenCheck>()
    .mockResolvedValue({ status: "ok", data: null }),
  runtimeHerdrScreen: vi.fn<typeof wireCommands.runtimeHerdrScreen>(),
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

const { promptChannel, tauriRuntime, tauriSessions } = await import("./sessions.ts");

const SAVED: Extract<SessionSpec, { kind: "host" }> = {
  kind: "host",
  hostId: "db",
  label: "DB",
  target: { destination: { user: "u", host: "db", port: 22 }, route: { kind: "direct" } },
};
const KEY = { instance: "tmux:4242:1700000000", runtimeId: "$3" };
const TMUX: SessionSpec = {
  kind: "runtime",
  hostId: "db",
  label: "DB",
  key: KEY,
  witness: 1700000005,
};
const FIRST_WINDOW = { window: 1, pane: 2, name: "shell" };
/** What the backend answers for a session attached through control mode. */
const control = (id: number, windows = [FIRST_WINDOW]): RuntimeAttachedView => ({
  path: "control",
  key: KEY,
  witness: 1700000005,
  control: id,
  windows,
  total: windows.length,
});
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
    attached: vi.fn<RuntimeEvents["attached"]>(),
    topology: vi.fn<RuntimeEvents["topology"]>(),
    created: vi.fn<RuntimeEvents["created"]>(),
  };
  const opened = tauriSessions.open(spec, SIZE, {
    onOutput: vi.fn<SessionEvents["onOutput"]>(),
    onExit: vi.fn<SessionEvents["onExit"]>(),
    signal: abort.signal,
    runtime: tmux,
  });
  return { abort, opened, tmux };
}

it("opens a foreground agent on its own PTY and returns its agent key", async () => {
  const request = {
    hostId: null,
    projectId: null,
    folder: "/work",
    cli: "codex",
    args: [],
    executable: null,
  };
  const key = { hostId: null, instance: "plain:1", runtimeId: "pty" };
  commands.agentOpenPlain.mockResolvedValueOnce({ status: "ok", data: { session: 70, key } });
  const { opened } = savedOpen({
    kind: "plain-agent",
    hostId: null,
    hostLabel: "This computer",
    label: "Codex",
    takeRequest: () => request,
  });
  await expect(opened).resolves.toMatchObject({ id: 70, agentKey: key });
  expect(commands.agentOpenPlain).toHaveBeenCalledExactlyOnceWith(
    request,
    SIZE,
    expect.anything(),
    expect.anything(),
  );
  expect(commands.runtimeCreate).not.toHaveBeenCalled();
});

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
    const reply = deferred<Reply<RuntimeAttachedView>>();
    commands.hostOpenBegin.mockResolvedValueOnce(ok(13));
    commands.runtimeAttach.mockReturnValueOnce(reply.promise);
    const { abort, opened, tmux } = savedOpen(TMUX);
    await vi.waitFor(() => expect(commands.runtimeAttach).toHaveBeenCalledOnce());
    abort.abort();
    expect(commands.hostOpenCancel).toHaveBeenCalledWith(13);
    reply.resolve(ok(control(5)));

    await expect(opened).rejects.toMatchObject({ code: "cancelled" });
    expect(commands.runtimeDetach).toHaveBeenCalledWith(5);
    expect(commands.runtimePaneAttach).not.toHaveBeenCalled();
    expect(tmux.attached).not.toHaveBeenCalled();
  });

  it("detaches a control on abort during attach and closes a late pane", async () => {
    const reply = deferred<Reply<number>>();
    commands.hostOpenBegin.mockResolvedValueOnce(ok(14));
    commands.runtimeAttach.mockResolvedValueOnce(ok(control(6)));
    commands.runtimePaneAttach.mockReturnValueOnce(reply.promise);
    const { abort, opened, tmux } = savedOpen(TMUX);
    await vi.waitFor(() => expect(commands.runtimePaneAttach).toHaveBeenCalledOnce());
    const topology = commands.runtimeAttach.mock.calls[0]?.[5];
    topology?.onmessage({ kind: "closed", window: 2 });
    abort.abort();
    topology?.onmessage({ kind: "renamed", window: 1, name: "late" });
    expect(commands.runtimeDetach).toHaveBeenCalledWith(6);
    reply.resolve(ok(47));

    await expect(opened).rejects.toMatchObject({ code: "cancelled" });
    expect(commands.sessionClose).toHaveBeenCalledWith(47);
    expect(tmux.attached).not.toHaveBeenCalled();
    expect(tmux.topology).not.toHaveBeenCalled();
  });

  it("publishes tmux windows and topology only after attaching the first pane", async () => {
    const openReply = deferred<Reply<RuntimeAttachedView>>();
    const attachReply = deferred<Reply<number>>();
    commands.hostOpenBegin.mockResolvedValueOnce(ok(17));
    commands.runtimeAttach.mockReturnValueOnce(openReply.promise);
    commands.runtimePaneAttach.mockReturnValueOnce(attachReply.promise);
    const { opened, tmux } = savedOpen(TMUX);
    await vi.waitFor(() => expect(commands.runtimeAttach).toHaveBeenCalledOnce());
    const topology = commands.runtimeAttach.mock.calls[0]?.[5];
    const early: TopologyView = { kind: "renamed", window: 1, name: "before open reply" };
    topology?.onmessage(early);
    openReply.resolve(ok(control(7)));
    await vi.waitFor(() => expect(commands.runtimePaneAttach).toHaveBeenCalledOnce());
    const event: TopologyView = { kind: "renamed", window: 1, name: "during attach" };
    topology?.onmessage(event);
    expect(tmux.attached).not.toHaveBeenCalled();
    expect(tmux.topology).not.toHaveBeenCalled();
    attachReply.resolve(ok(49));

    await expect(opened).resolves.toMatchObject({ id: 49 });
    expect(tmux.attached).toHaveBeenCalledWith(control(7));
    expect(tmux.topology.mock.calls).toEqual([[early], [event]]);
    expect(commands.runtimeDetach).not.toHaveBeenCalled();
  });

  it("detaches when events overflow during a stalled tmux attach", async () => {
    const attachReply = deferred<Reply<number>>();
    commands.hostOpenBegin.mockResolvedValueOnce(ok(19));
    commands.runtimeAttach.mockResolvedValueOnce(ok(control(9)));
    commands.runtimePaneAttach.mockReturnValueOnce(attachReply.promise);
    const { opened, tmux } = savedOpen(TMUX);
    await vi.waitFor(() => expect(commands.runtimePaneAttach).toHaveBeenCalledOnce());
    const topology = commands.runtimeAttach.mock.calls[0]?.[5];
    for (let n = 0; n < 257; n += 1) topology?.onmessage({ kind: "closed", window: n });
    expect(commands.runtimeDetach).toHaveBeenCalledWith(9);
    attachReply.resolve(ok(51));

    await expect(opened).rejects.toMatchObject({ code: "busy" });
    expect(commands.sessionClose).toHaveBeenCalledWith(51);
    expect(tmux.attached).not.toHaveBeenCalled();
    expect(tmux.topology).not.toHaveBeenCalled();
  });

  it("keeps an adopted tmux control when its first pane closes during publication", async () => {
    commands.hostOpenBegin.mockResolvedValueOnce(ok(18));
    commands.runtimeAttach.mockResolvedValueOnce(ok(control(8)));
    commands.runtimePaneAttach.mockResolvedValueOnce(ok(50));
    const { abort, opened, tmux } = savedOpen(TMUX);
    tmux.attached.mockImplementationOnce(() => abort.abort());

    await expect(opened).rejects.toMatchObject({ code: "cancelled" });
    const event: TopologyView = { kind: "renamed", window: 1, name: "active" };
    commands.runtimeAttach.mock.calls[0]?.[5].onmessage(event);
    expect(tmux.topology).toHaveBeenCalledWith(event);
    expect(commands.sessionClose).toHaveBeenCalledWith(50);
    expect(commands.runtimeDetach).not.toHaveBeenCalled();
  });

  it("never creates, and never opens a plain shell, when an attach fails", async () => {
    for (const code of [
      "session_changed",
      "session_gone",
      "check_failed",
      "unsupported",
      "runtime_missing",
      "runtime_failed",
    ] as const) {
      commands.hostOpenBegin.mockResolvedValueOnce(ok(19));
      commands.runtimeAttach.mockResolvedValueOnce({
        status: "error",
        error: { code, message: "no" },
      });
      const { opened, tmux } = savedOpen(TMUX);
      // oxlint-disable-next-line no-await-in-loop -- each failure is its own open
      await expect(opened).rejects.toMatchObject({ code });
      expect(tmux.attached).not.toHaveBeenCalled();
    }
    expect(commands.runtimeCreate).not.toHaveBeenCalled();
    expect(commands.hostConnect).not.toHaveBeenCalled();
    expect(commands.runtimePaneAttach).not.toHaveBeenCalled();
    expect(commands.hostOpenBegin.mock.calls.every(([, kind]) => kind === "runtime")).toBe(true);
  });

  it("returns the session of a tmux client on a PTY and attaches no pane", async () => {
    commands.hostOpenBegin.mockResolvedValueOnce(ok(20));
    commands.runtimeAttach.mockResolvedValueOnce(
      ok({
        path: "pty",
        key: KEY,
        witness: 1700000005,
        session: 61,
        herdr: null,
        firstScreenMark: true,
        screenCheck: false,
        screenRead: false,
      }),
    );
    const { opened, tmux } = savedOpen(TMUX);
    await expect(opened).resolves.toMatchObject({ id: 61 });
    expect(tmux.attached).toHaveBeenCalledWith({
      path: "pty",
      key: KEY,
      witness: 1700000005,
      firstScreenMark: true,
    });
    expect(commands.runtimePaneAttach).not.toHaveBeenCalled();
  });

  it("passes on a screen check that asks the attached client's tmux", async () => {
    commands.hostOpenBegin.mockResolvedValueOnce(ok(24));
    commands.runtimeAttach.mockResolvedValueOnce(
      ok({
        path: "pty",
        key: KEY,
        witness: 1700000005,
        session: 65,
        herdr: null,
        firstScreenMark: false,
        screenCheck: true,
        screenRead: false,
      }),
    );
    const { opened, tmux } = savedOpen(TMUX);
    await opened;
    const info = tmux.attached.mock.calls[0]?.[0];
    if (info?.path !== "pty" || !info.checkScreen) throw new Error("no screen check");
    await info.checkScreen();
    expect(commands.runtimeScreenCheck).toHaveBeenCalledWith("db", 65);
    commands.runtimeScreenCheck.mockResolvedValueOnce({
      status: "error",
      error: { code: "unavailable", message: "The host is not connected." },
    });
    await expect(info.checkScreen()).rejects.toThrow("The host is not connected.");
  });

  it("passes on a screen read of a Herdr client, bound to its session", async () => {
    commands.hostOpenBegin.mockResolvedValueOnce(ok(25));
    commands.runtimeAttach.mockResolvedValueOnce(
      ok({
        path: "pty",
        key: KEY,
        witness: 1700000005,
        session: 66,
        herdr: { session: "train", space: null },
        firstScreenMark: false,
        screenCheck: false,
        screenRead: true,
      }),
    );
    const { opened, tmux } = savedOpen(TMUX);
    await opened;
    const info = tmux.attached.mock.calls[0]?.[0];
    if (info?.path !== "pty" || !info.readScreen) throw new Error("no screen read");
    expect(info.checkScreen).toBeUndefined();
    commands.runtimeHerdrScreen.mockResolvedValueOnce(
      ok({ cols: 80, rows: 24, paint: [0x18, 0x24, 0x20] }),
    );
    await expect(info.readScreen()).resolves.toEqual({
      cols: 80,
      rows: 24,
      paint: Uint8Array.from([0x18, 0x24, 0x20]),
    });
    expect(commands.runtimeHerdrScreen).toHaveBeenCalledWith("db", 66);
    commands.runtimeHerdrScreen.mockResolvedValueOnce({
      status: "error",
      error: {
        code: "check_failed",
        message: "The Herdr core's paint of the screen did not arrive whole.",
      },
    });
    await expect(info.readScreen()).rejects.toThrow("did not arrive whole");
  });

  it("passes on the name and space a Herdr attach verified", async () => {
    commands.hostOpenBegin.mockResolvedValueOnce(ok(23));
    commands.runtimeAttach.mockResolvedValueOnce(
      ok({
        path: "pty",
        key: KEY,
        witness: 1700000005,
        session: 64,
        herdr: { session: "train", space: null },
        firstScreenMark: false,
        screenCheck: false,
        screenRead: false,
      }),
    );
    const { opened, tmux } = savedOpen(TMUX);
    await opened;
    expect(tmux.attached).toHaveBeenCalledWith({
      path: "pty",
      key: KEY,
      witness: 1700000005,
      herdr: { session: "train" },
      firstScreenMark: false,
    });
  });

  it("sends the key and witness to an attach and a ticket of the runtime kind", async () => {
    commands.hostOpenBegin.mockResolvedValueOnce(ok(21));
    commands.runtimeAttach.mockResolvedValueOnce(
      ok({
        path: "pty",
        key: KEY,
        witness: 1700000005,
        session: 62,
        herdr: null,
        firstScreenMark: true,
        screenCheck: false,
        screenRead: false,
      }),
    );
    await savedOpen(TMUX).opened;
    expect(commands.hostOpenBegin).toHaveBeenCalledWith("db", "runtime");
    expect(commands.runtimeAttach.mock.calls[0]?.slice(0, 5)).toEqual([
      "db",
      21,
      KEY,
      1700000005,
      SIZE,
    ]);
    expect(commands.runtimeCreate).not.toHaveBeenCalled();
  });

  it("creates only for an explicit new-session spec", async () => {
    commands.hostOpenBegin.mockResolvedValueOnce(ok(22));
    commands.runtimeCreate.mockResolvedValueOnce({
      status: "ok",
      data: {
        path: "pty",
        key: KEY,
        witness: 1700000006,
        session: 63,
        herdr: null,
        firstScreenMark: true,
        screenCheck: false,
        screenRead: false,
      },
    });
    const { opened } = savedOpen({
      kind: "runtime-new",
      hostId: "db",
      label: "DB",
      name: "work",
      folder: "/srv/app",
    });
    await expect(opened).resolves.toMatchObject({ id: 63 });
    expect(commands.runtimeAttach).not.toHaveBeenCalled();
    expect(commands.runtimeCreate.mock.calls[0]?.slice(0, 4)).toEqual([
      "db",
      22,
      { name: "work", folder: "/srv/app", token: null },
      SIZE,
    ]);
  });

  it("hands the key of a session a failed create made to its opener", async () => {
    commands.hostOpenBegin.mockResolvedValueOnce(ok(23));
    commands.runtimeCreate.mockResolvedValueOnce({
      status: "error",
      error: {
        code: "connect_failed",
        message: "link dropped",
        created: { key: KEY, witness: 1700000007 },
      },
    });
    const { opened, tmux } = savedOpen({
      kind: "runtime-new",
      hostId: "db",
      label: "DB",
      name: "work",
    });
    await expect(opened).rejects.toMatchObject({ code: "connect_failed" });
    expect(tmux.created).toHaveBeenCalledWith({ key: KEY, witness: 1700000007 });
    expect(tmux.attached).not.toHaveBeenCalled();
  });

  it("reports a cancelled create that was sent and not answered as unconfirmed", async () => {
    commands.hostOpenBegin.mockResolvedValueOnce(ok(26));
    const { opened, abort } = savedOpen({
      kind: "runtime-new",
      hostId: "db",
      label: "DB",
      token: "0123456789abcdef0123456789abcdef",
    });
    commands.runtimeCreate.mockImplementationOnce(() => {
      abort.abort();
      return Promise.resolve({
        status: "error" as const,
        error: { code: "unconfirmed" as const, message: "not known", created: null },
      });
    });
    await expect(opened).rejects.toMatchObject({ code: "unconfirmed" });
  });

  it("keeps a plain cancel a cancel", async () => {
    commands.hostOpenBegin.mockResolvedValueOnce(ok(27));
    const { opened, abort } = savedOpen({ kind: "runtime-new", hostId: "db", label: "DB" });
    commands.runtimeCreate.mockImplementationOnce(() => {
      abort.abort();
      return Promise.resolve({
        status: "error" as const,
        error: { code: "cancelled" as const, message: "cancelled", created: null },
      });
    });
    await expect(opened).rejects.toMatchObject({ code: "cancelled" });
  });

  it("hands over the key of a created session before the first window attaches", async () => {
    commands.hostOpenBegin.mockResolvedValueOnce(ok(25));
    commands.runtimeCreate.mockResolvedValueOnce({
      status: "ok",
      data: {
        path: "control",
        key: KEY,
        witness: 1700000008,
        control: 7,
        windows: [{ window: 0, pane: 1, name: "shell" }],
        total: 1,
      },
    });
    const order: string[] = [];
    // The link drops before the first window attaches.
    commands.runtimePaneAttach.mockImplementationOnce(async () => {
      order.push("pane");
      return { status: "error", error: { code: "connect_failed", message: "link dropped" } };
    });
    const { opened, tmux } = savedOpen({
      kind: "runtime-new",
      hostId: "db",
      label: "DB",
      token: "0123456789abcdef0123456789abcdef",
    });
    tmux.created.mockImplementation(() => order.push("created"));
    await expect(opened).rejects.toMatchObject({ code: "connect_failed" });
    // The pane had the identity first, and the token went with the create.
    expect(order).toEqual(["created", "pane"]);
    expect(tmux.created).toHaveBeenCalledWith({ key: KEY, witness: 1700000008 });
    expect(commands.runtimeCreate.mock.calls[0]?.[2]).toMatchObject({
      token: "0123456789abcdef0123456789abcdef",
    });
  });

  it("hands nothing over when a create failed before it made the session", async () => {
    commands.hostOpenBegin.mockResolvedValueOnce(ok(24));
    commands.runtimeCreate.mockResolvedValueOnce({
      status: "error",
      error: { code: "already_exists", message: "name taken", created: null },
    });
    const { opened, tmux } = savedOpen({ kind: "runtime-new", hostId: "db", label: "DB" });
    await expect(opened).rejects.toMatchObject({ code: "already_exists" });
    expect(tmux.created).not.toHaveBeenCalled();
  });

  it("attaches the pane of a window with the control it names", async () => {
    commands.runtimePaneAttach.mockResolvedValueOnce(ok(64));
    const spec: SessionSpec = {
      ...TMUX,
      control: 5,
      window: 2,
      pane: 3,
    };
    await expect(
      tauriSessions.open(spec, SIZE, { onOutput: () => {}, onExit: () => {} }),
    ).resolves.toMatchObject({ id: 64 });
    expect(commands.runtimePaneAttach.mock.calls[0]?.slice(0, 4)).toEqual([5, 2, 3, SIZE]);
    expect(commands.hostOpenBegin).not.toHaveBeenCalled();
  });

  it("resolves the window again once when the backend finds another pane in it", async () => {
    commands.runtimePaneAttach
      .mockResolvedValueOnce({
        status: "error",
        error: { code: "window_changed", message: "swapped" },
      })
      .mockResolvedValueOnce(ok(65));
    commands.runtimeWindowResolve.mockResolvedValueOnce(ok({ window: 2, pane: 9, name: "w" }));
    const spec: SessionSpec = { ...TMUX, control: 5, window: 2, pane: 3 };
    await expect(
      tauriSessions.open(spec, SIZE, { onOutput: () => {}, onExit: () => {} }),
    ).resolves.toMatchObject({ id: 65 });
    expect(commands.runtimeWindowResolve.mock.calls).toEqual([[5, 2]]);
    expect(commands.runtimePaneAttach.mock.calls.map((c) => c.slice(0, 3))).toEqual([
      [5, 2, 3],
      [5, 2, 9],
    ]);
  });

  it("fails with window_gone when the window closed after the swap", async () => {
    commands.runtimePaneAttach.mockResolvedValueOnce({
      status: "error",
      error: { code: "window_changed", message: "swapped" },
    });
    commands.runtimeWindowResolve.mockResolvedValueOnce({
      status: "error",
      error: { code: "window_gone", message: "gone" },
    });
    const spec: SessionSpec = { ...TMUX, control: 5, window: 2, pane: 3 };
    await expect(
      tauriSessions.open(spec, SIZE, { onOutput: () => {}, onExit: () => {} }),
    ).rejects.toMatchObject({ code: "window_gone" });
    expect(commands.runtimePaneAttach).toHaveBeenCalledOnce();
  });

  it("does not retry twice when the second attach also finds another pane", async () => {
    const changed = { status: "error", error: { code: "window_changed", message: "x" } } as const;
    commands.runtimePaneAttach.mockResolvedValueOnce(changed).mockResolvedValueOnce(changed);
    commands.runtimeWindowResolve.mockResolvedValueOnce(ok({ window: 2, pane: 9, name: "w" }));
    const spec: SessionSpec = { ...TMUX, control: 5, window: 2, pane: 3 };
    await expect(
      tauriSessions.open(spec, SIZE, { onOutput: () => {}, onExit: () => {} }),
    ).rejects.toMatchObject({ code: "window_changed" });
    expect(commands.runtimePaneAttach).toHaveBeenCalledTimes(2);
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
    commands.hostOpenBegin
      .mockResolvedValueOnce(ok(23))
      .mockResolvedValueOnce(ok(24))
      .mockResolvedValueOnce(ok(25))
      .mockResolvedValueOnce(ok(26));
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
    await tauriSessions.open({ ...host, project: "api", restoreProjectFolder: true }, size, events);
    await tauriSessions.open({ ...host, project: "api", folder: "/fixed" }, size, events);
    expect(commands.hostConnect.mock.calls.map((args) => args.slice(0, 6))).toEqual([
      ["web", 23, null, size, "api", null],
      ["web", 24, null, size, null, null],
      ["web", 25, null, size, "api", { kind: "project" }],
      ["web", 26, null, size, "api", { kind: "path", path: "/fixed" }],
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

describe("tauriRuntime.end", () => {
  afterEach(() => vi.clearAllMocks());

  it("forwards key, witness and SSH prompts to commands.runtimeEnd", async () => {
    replies.length = 0;
    commands.runtimeEnd.mockImplementationOnce(async (_id, _key, _witness, channel) => {
      channel.onmessage({ id: 5, prompt: { kind: "password", endpoint: "u@db" } });
      await vi.waitFor(() => expect(replies).toContainEqual([5, { kind: "secret", value: "pw" }]));
      return ok("requested");
    });
    const result = await tauriRuntime.end("db", KEY, 1700000005, async () => ({
      kind: "secret",
      value: "pw",
    }));
    expect(result).toBe("requested");
    expect(commands.runtimeEnd.mock.calls[0]?.slice(0, 3)).toEqual(["db", KEY, 1700000005]);
  });

  it("returns alreadyGone and turns command errors into SessionCommandError", async () => {
    commands.runtimeEnd.mockResolvedValueOnce(ok("alreadyGone"));
    await expect(tauriRuntime.end("db", KEY, 1700000005)).resolves.toBe("alreadyGone");

    commands.runtimeEnd.mockResolvedValueOnce({
      status: "error",
      error: { code: "unconfirmed", message: "not confirmed" },
    });
    await expect(tauriRuntime.end("db", KEY, 1700000005)).rejects.toMatchObject({
      code: "unconfirmed",
      message: "not confirmed",
    });
  });
});
