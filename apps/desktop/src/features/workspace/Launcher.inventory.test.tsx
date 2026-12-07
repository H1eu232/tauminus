// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { expect, it, vi } from "vitest";
import { fakeHosts } from "@/ipc/fake-hosts.ts";
import { fakeSessions } from "@/ipc/fake.ts";
import { fakeSettings } from "@/ipc/fake-settings.ts";
import { fakeVault } from "@/ipc/fake-vault.ts";
import { FAKE_SESSIONS } from "@/ipc/fake-inventory.ts";
import type { SessionInventoryView } from "@/ipc/index.ts";
import { FakeInventory } from "@/ipc/fake-preflight.ts";
import { render } from "vitest-browser-react";
import { tauriAgents } from "@/ipc/agents.ts";
import { AppShell } from "@/app/shell.ts";
import { agentRows, Launcher } from "./Launcher.tsx";

it("lists the installed executable and discloses missing agents with their setup action", async () => {
  const inventory = await new FakeInventory().run(null);
  const toggle = vi.fn<() => void>();
  const setup = vi.fn<(url: string) => void>();
  const collapsed = agentRows(inventory, false, toggle, setup);
  expect(collapsed.find((row) => row.label === "Codex")?.hint).toBe("/usr/bin/codex");
  expect(collapsed.find((row) => row.label === "Claude Code")).toBeUndefined();
  const disclosure = collapsed.find((row) => row.expanded === false)!;
  disclosure.run!();
  expect(toggle).toHaveBeenCalledOnce();
  const expanded = agentRows(inventory, true, toggle, setup);
  expect(expanded.find((row) => row.label === "Claude Code")).toMatchObject({
    reason: "Not installed",
  });
  expanded.find((row) => row.label === "Setup Claude Code")!.run!();
  expect(setup).toHaveBeenCalledExactlyOnceWith("https://code.claude.com/docs/en/setup");
});
it("retries attachment after a stale shared scan and a full workspace without starting twice", async () => {
  const preflight = new FakeInventory();
  await preflight.run("build-id");
  type Key = { hostId: string; instance: string; runtimeId: string };
  let finish!: (key: Key) => void;
  const opened = new Promise<Key>((resolve) => {
    finish = resolve;
  });
  const start = vi.spyOn(tauriAgents, "start").mockReturnValueOnce(opened);
  let releaseScan!: (view: SessionInventoryView) => void;
  const older = new Promise<SessionInventoryView>((resolve) => {
    releaseScan = resolve;
  });
  const empty: SessionInventoryView = {
    scanning: false,
    scannedMs: 41,
    runtimes: [{ kind: "tmux", state: "running", reason: null, version: "3.4" }],
    sessions: [],
    skipped: 0,
    unassigned: 0,
    new: 0,
    failure: null,
    spaces: [],
  };
  const scan = vi
    .fn<(host: string) => Promise<SessionInventoryView>>()
    .mockReturnValueOnce(older)
    .mockResolvedValue({
      ...empty,
      scannedMs: 42,
      skipped: 1,
      sessions: [
        { ...FAKE_SESSIONS[0]!, instance: "other", id: "1", witness: 2 },
        { ...FAKE_SESSIONS[0]!, instance: "tmux", id: "1", witness: 17 },
      ],
    });
  const settings = fakeSettings();
  await settings.override("build-id", "agents.defaultRuntime", "tmux");
  await settings.set("agents.codexArgs", '["--model","default"]');
  await settings.override("build-id", "agents.codexArgs", '["--model","my model"]');
  const shell = new AppShell({
    settings,
    sessions: fakeSessions,
    hosts: fakeHosts(),
    vault: fakeVault(),
    preflight,
    inventory: { scan, get: async () => empty },
    userAgent: "test",
    storage: undefined,
    root: document.documentElement,
    clipboard: undefined,
  });
  const store = shell.inventory!;
  const earlierScan = store.scan("build-id");
  const observeScans = vi.spyOn(store, "scan");
  const attachRuntimeSession = vi
    .spyOn(shell, "attachRuntimeSession")
    .mockReturnValue({ ok: false, reason: "Pane limit" });
  const notify = vi.spyOn(shell.hosts, "notify");
  let folder = "/work";
  vi.spyOn(shell, "launchPlace").mockImplementation(() => ({
    host: "build",
    hostId: "build-id",
    path: folder,
    unavailable: undefined,
  }));
  try {
    const view = await render(
      <Launcher
        shell={shell}
        launcher={{
          at: { x: 0, y: 0, opener: document.body },
          target: {
            kind: "project",
            project: {
              id: "proj",
              host: "build-id",
              hostKnown: true,
              path: "/work",
              name: "work",
              origin: { kind: "manual" },
              order: 1,
              home: false,
            },
          },
          menuId: undefined,
          fromStrip: true,
        }}
      />,
    );
    await view.getByRole("menuitem", { name: "Codex", exact: true }).click();
    expect(start).toHaveBeenCalledExactlyOnceWith({
      hostId: "build-id",
      cli: "codex",
      args: ["--model", "my model"],
      projectId: "proj",
      folder: "/work",
      executable: null,
    });
    expect(observeScans).not.toHaveBeenCalled();
    finish({ hostId: "build-id", instance: "tmux", runtimeId: "1" });
    await vi.waitFor(() => expect(observeScans).toHaveBeenCalledOnce());
    expect(scan).toHaveBeenCalledOnce();
    releaseScan(empty);
    await earlierScan;
    await vi.waitFor(() =>
      expect(notify).toHaveBeenCalledWith(expect.stringContaining("retry attaching")),
    );
    expect(attachRuntimeSession).not.toHaveBeenCalled();
    await view.getByRole("menuitem", { name: "Codex", exact: true }).click();
    await vi.waitFor(() =>
      expect(attachRuntimeSession).toHaveBeenCalledExactlyOnceWith(
        "build-id",
        { instance: "tmux", runtimeId: "1" },
        17,
        { host: "build-id", project: "proj", kind: "agent" },
      ),
    );
    expect(scan.mock.calls).toEqual([["build-id"], ["build-id"]]);
    const retryAfter = async (inconclusive: SessionInventoryView) => {
      notify.mockClear();
      scan.mockResolvedValueOnce(inconclusive);
      await view.getByRole("menuitem", { name: "Codex", exact: true }).click();
      await vi.waitFor(() =>
        expect(notify).toHaveBeenCalledWith(expect.stringContaining("retry attaching")),
      );
      expect(attachRuntimeSession).toHaveBeenCalledTimes(1);
      expect(start).toHaveBeenCalledOnce();
    };
    await retryAfter({ ...empty, skipped: 1 });
    await retryAfter({
      ...empty,
      runtimes: [{ ...empty.runtimes[0]!, sessionListComplete: false }],
    });
    await retryAfter({
      ...empty,
      runtimes: [{ kind: "tmux", state: "unconfirmed", reason: "timeout", version: null }],
    });
    await view.getByRole("menuitem", { name: "Codex", exact: true }).click();
    await vi.waitFor(() => expect(attachRuntimeSession).toHaveBeenCalledTimes(2));
    expect(start).toHaveBeenCalledOnce();
    scan.mockResolvedValueOnce({
      ...empty,
      skipped: 1,
      runtimes: [{ ...empty.runtimes[0]!, sessionListComplete: true }],
    });
    await view.getByRole("menuitem", { name: "Codex", exact: true }).click();
    await vi.waitFor(() =>
      expect(notify).toHaveBeenCalledWith(expect.stringContaining("session has ended")),
    );
    expect(start).toHaveBeenCalledOnce();
    start.mockResolvedValue({ hostId: "build-id", instance: "tmux", runtimeId: "1" });
    await view.getByRole("menuitem", { name: "Codex", exact: true }).click();
    await vi.waitFor(() => expect(attachRuntimeSession).toHaveBeenCalledTimes(3));
    expect(start).toHaveBeenCalledTimes(2);
    folder = "/moved";
    await view.getByRole("menuitem", { name: "Codex", exact: true }).click();
    await vi.waitFor(() => expect(attachRuntimeSession).toHaveBeenCalledTimes(4));
    expect(start).toHaveBeenCalledTimes(3);
    expect(start.mock.calls.at(-1)?.[0].folder).toBe("/moved");
    await settings.clearOverride("build-id", "agents.codexArgs");
    await view.getByRole("menuitem", { name: "Codex", exact: true }).click();
    await vi.waitFor(() => expect(start).toHaveBeenCalledTimes(4));
    expect(start.mock.calls.at(-1)?.[0].args).toEqual(["--model", "default"]);
  } finally {
    start.mockRestore();
    shell.dispose();
  }
});
