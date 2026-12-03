// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { expect, it, vi } from "vitest";

import type { LinkView, commands as wireCommands } from "./bindings.ts";

const commands = vi.hoisted(() => ({
  linkStatus: vi.fn<typeof wireCommands.linkStatus>(),
  linkStatusRelease: vi.fn<typeof wireCommands.linkStatusRelease>(),
}));

vi.mock("@tauri-apps/api/core", () => ({
  Channel: class {
    onmessage: (value: unknown) => void = () => {};
  },
}));

vi.mock("./bindings.ts", () => ({ commands }));

const { tauriHostLinks } = await import("./host-links.ts");

it("shares a host stream and releases its own token after a replacement subscribes", async () => {
  let registerOld!: (reply: { status: "ok"; data: number }) => void;
  commands.linkStatus
    .mockReturnValueOnce(
      new Promise((resolve) => {
        registerOld = resolve;
      }),
    )
    .mockResolvedValueOnce({ status: "ok", data: 2 });
  commands.linkStatusRelease.mockResolvedValue({ status: "ok", data: null });

  const onOld = vi.fn<(value: LinkView) => void>();
  const onPeer = vi.fn<(value: LinkView) => void>();
  const onNext = vi.fn<(value: LinkView) => void>();
  const failed = vi.fn<(error: unknown) => void>();
  const stopOld = tauriHostLinks.subscribe("db", onOld, failed);
  const stopPeer = tauriHostLinks.subscribe("db", onPeer, failed);
  expect(commands.linkStatus).toHaveBeenCalledTimes(1);
  commands.linkStatus.mock.calls[0]?.[1].onmessage({ kind: "idle" });
  expect(onOld).toHaveBeenCalledWith({ kind: "idle" });
  expect(onPeer).toHaveBeenCalledWith({ kind: "idle" });
  stopOld();
  expect(commands.linkStatusRelease).not.toHaveBeenCalled();
  stopPeer();

  const stopNext = tauriHostLinks.subscribe("db", onNext, failed);
  expect(commands.linkStatus).toHaveBeenCalledTimes(2);
  registerOld({ status: "ok", data: 1 });
  await vi.waitFor(() => expect(commands.linkStatusRelease).toHaveBeenCalledWith("db", 1));
  commands.linkStatus.mock.calls[0]?.[1].onmessage({ kind: "disabled" });
  commands.linkStatus.mock.calls[1]?.[1].onmessage({ kind: "connecting" });
  expect(onNext.mock.calls).toEqual([[{ kind: "connecting" }]]);
  stopNext();
  await vi.waitFor(() => expect(commands.linkStatusRelease).toHaveBeenCalledWith("db", 2));
  expect(failed).not.toHaveBeenCalled();
});

it("retires listeners for a removed host without swallowing a recreated host's stream", async () => {
  commands.linkStatus.mockClear();
  commands.linkStatusRelease.mockClear().mockResolvedValue({ status: "ok", data: null });
  commands.linkStatus
    .mockResolvedValueOnce({ status: "ok", data: 3 })
    .mockResolvedValueOnce({ status: "ok", data: 4 });
  const failed = vi.fn<(error: unknown) => void>();
  const old = vi.fn<(value: LinkView) => void>();
  const next = vi.fn<(value: LinkView) => void>();
  const stopOld = tauriHostLinks.subscribe("db", old, failed);
  commands.linkStatus.mock.calls[0]?.[1].onmessage({ kind: "removed" });
  expect(old).toHaveBeenCalledWith({ kind: "removed" });

  const stopNext = tauriHostLinks.subscribe("db", next, failed);
  stopOld();
  commands.linkStatus.mock.calls[0]?.[1].onmessage({ kind: "connected" });
  commands.linkStatus.mock.calls[1]?.[1].onmessage({ kind: "idle" });
  expect(next.mock.calls).toEqual([[{ kind: "idle" }]]);
  expect(old.mock.calls).toEqual([[{ kind: "removed" }]]);
  stopNext();
  await vi.waitFor(() =>
    expect(commands.linkStatusRelease.mock.calls).toEqual([
      ["db", 3],
      ["db", 4],
    ]),
  );
});
