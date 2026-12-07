// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { expect, it, vi } from "vitest";
import { render } from "vitest-browser-react";
import { AppShell } from "@/app/shell.ts";
import { fakeSessions } from "@/ipc/fake.ts";
import { fakeAgents } from "@/ipc/fake-agents.ts";
import { fakeHosts } from "@/ipc/fake-hosts.ts";
import { FakeInventory } from "@/ipc/fake-preflight.ts";
import { fakeSettings } from "@/ipc/fake-settings.ts";
import { fakeVault } from "@/ipc/fake-vault.ts";
import type { SessionEvents } from "@/ipc/index.ts";
import { Launcher } from "./Launcher.tsx";
import { originOf } from "./origin.ts";

it.each([null, "build-id"])("opens one foreground PTY from New tab on %s", async (hostId) => {
  const preflight = new FakeInventory();
  await preflight.run(hostId);
  const settings = fakeSettings();
  if (hostId) await settings.override(hostId, "agents.codexArgs", '["--model","my model"]');
  const app = new AppShell({
    settings,
    sessions: fakeSessions,
    hosts: fakeHosts(),
    vault: fakeVault(),
    preflight,
    userAgent: "test",
    storage: undefined,
    root: document.documentElement,
    clipboard: undefined,
  });
  const target = hostId
    ? { kind: "host" as const, hostId, hostLabel: "build" }
    : { kind: "local" as const };
  const newTab = vi.spyOn(app.workspace, "newTab").mockReturnValue({ ok: true });
  vi.spyOn(app, "launchPlace").mockReturnValue({
    host: hostId ?? "This computer",
    hostId,
    path: "/work",
    unavailable: undefined,
  });
  try {
    const view = await render(
      <Launcher
        shell={app}
        launcher={{
          at: { x: 0, y: 0, opener: document.body },
          target,
          menuId: undefined,
          fromStrip: true,
        }}
      />,
    );
    await view.getByRole("menuitem", { name: "Codex", exact: true }).click();
    await vi.waitFor(() => expect(newTab).toHaveBeenCalledOnce());
    const [placement, spec] = newTab.mock.calls[0]!;
    expect(placement).toMatchObject({ host: hostId, kind: "agent" });
    if (spec?.kind !== "plain-agent") throw new Error("Expected the plain PTY spec");
    expect(originOf(spec, hostId)).toEqual({ kind: "plain", label: "Plain PTY" });
    const events = {
      onOutput: vi.fn<SessionEvents["onOutput"]>(),
      onExit: vi.fn<SessionEvents["onExit"]>(),
    };
    const opened = await fakeSessions.open(spec, { cols: 80, rows: 24 }, events);
    const row = fakeAgents.rows().find((item) => item.key === opened.agentKey);
    expect(row).toMatchObject({ activity: "starting", attached: true, cli: "codex" });
    expect(fakeAgents.starts.at(-1)).toMatchObject({
      hostId,
      folder: "/work",
      args: hostId ? ["--model", "my model"] : [],
    });
    await expect(fakeSessions.open(spec, { cols: 80, rows: 24 }, events)).rejects.toThrow(
      "New tab",
    );
    await opened.close();
    expect(fakeAgents.rows()).not.toContain(row);
  } finally {
    app.dispose();
  }
});
