// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

// The New tab launcher (spec 7.2): a menu anchored under the New tab button,
// not a second command palette. Its head says where a new tab opens, the
// host and the folder; three groups follow, Terminal, Coding agents, and
// Preview & settings. There is no Open file and no Open diff (7.2-R7).
// Unavailable rows stay, and Up, Down, Home and End stop on them so their
// reasons are read (24-R4).

import type { AgentKeyView } from "@/ipc/agents.ts";
import { parseAgentArguments } from "@/ipc/agent-arguments.ts";
import { HOME_PROJECT } from "./workspace.ts";
import { tauriLinks } from "@/ipc/links.ts";
import { useEffect, useState, useSyncExternalStore } from "react";

import { type AppShell, type LaunchPlace, type TabLauncher, sessionHost } from "@/app/shell.ts";
import { AgentMark, Settings, TerminalMark, WebPage } from "@/design/icons.tsx";
import { Menu, type MenuEntry, type MenuItem } from "@/design/Menu.tsx";
import type { InventoryView, LocalShellView } from "@/ipc/index.ts";

/** Why the Coding agents rows wait: agents start from New tab with M5-07 (#154). */
export const NO_AGENTS = "Agent inventory has not been checked";
/** Why Web preview waits: the preview tab arrives with M8-11 (#196). */
export const NO_PREVIEW = "Web preview needs the preview tab, which this build does not have yet";
/** Why Host settings waits in a window without the settings store. */
export const NO_SETTINGS = "Settings are not available in this window";

/** What the launcher's rows do. */
export interface LaunchActions {
  /** Opens a terminal tab with the shell at `path`, or the default shell for `undefined`. */
  openShell(path: string | undefined): void;
  /** Opens Settings on the Terminal group for the place's host. */
  openHostSettings(): void;
  /** Whether Settings can open in this window. */
  readonly settings: boolean;
}

/**
 * The launcher's rows for `place`. This computer lists `shells` with the
 * default marked; a saved host lists its login shell until the inventory
 * lists its shells (M3-04). When nothing can open at the place, its
 * terminal rows say why. O(s) for s shells.
 */
export function launcherEntries(
  place: LaunchPlace,
  shells: readonly LocalShellView[],
  actions: LaunchActions,
  agents?: MenuEntry[],
): MenuEntry[] {
  const why = place.unavailable;
  const runs = (run: () => void) => (why === undefined ? { run } : { reason: why });
  const terminals: MenuEntry[] =
    place.hostId === null && shells.length > 0
      ? shells.map((shell) => ({
          label: shell.name,
          icon: <TerminalMark />,
          ...(shell.default ? { hint: "default" } : {}),
          // The default starts as a tab with no pick would, with its login.
          ...runs(() => actions.openShell(shell.default ? undefined : shell.path)),
        }))
      : [
          {
            label: place.hostId === null ? "Default shell" : "Login shell",
            icon: <TerminalMark />,
            hint: "default",
            ...runs(() => actions.openShell(undefined)),
          },
        ];
  // Settings open whatever the host's state; a host no longer saved falls
  // back to App scope there, and the dialog says so.
  const settings = actions.settings
    ? { run: () => actions.openHostSettings() }
    : { reason: NO_SETTINGS };
  return [
    { heading: "Terminal" },
    ...terminals,
    { heading: "Coding agents" },
    ...(agents ?? [{ label: "Coding agent", icon: <AgentMark />, reason: NO_AGENTS }]),
    { heading: "Preview & settings" },
    { label: "Web preview", icon: <WebPage />, reason: NO_PREVIEW },
    { label: "Host settings", icon: <Settings />, hint: place.host, ...settings },
  ];
}

const agentTools = [
  ["claude", "Claude Code", "https://code.claude.com/docs/en/setup"],
  ["codex", "Codex", "https://developers.openai.com/codex/cli/"],
  ["opencode", "OpenCode", "https://opencode.ai/docs/"],
  ["gemini", "Gemini CLI", "https://geminicli.com/docs/get-started/installation/"],
] as const;

export function agentRows(
  inventory: InventoryView,
  expanded: boolean,
  toggle: () => void,
  setup: (url: string) => void,
  unavailable?: string,
  launch?: (group: string) => void,
): MenuItem[] {
  const installed: MenuItem[] = [];
  const missing: MenuItem[] = [];
  for (const [group, label, url] of agentTools) {
    const probe = inventory.probes.find((p) => p.group === group);
    if (probe?.status === "notFound") {
      missing.push(
        { label, reason: "Not installed" },
        { label: "Setup " + label, run: () => setup(url) },
      );
    } else {
      installed.push({
        label,
        icon: <AgentMark />,
        ...(probe?.data[0] ? { hint: probe.data[0].path } : {}),
        ...(launch && !unavailable && probe?.status === "found" && probe.data.length
          ? { run: () => launch(group) }
          : {
              reason:
                unavailable ??
                (probe?.data.length ? "Agent launch is unavailable" : (probe?.reason ?? NO_AGENTS)),
            }),
      });
    }
  }
  return [
    ...installed,
    ...(missing.length
      ? [
          { label: missing.length / 2 + " more agents not installed", expanded, run: toggle },
          ...(expanded ? missing : []),
        ]
      : []),
  ];
}

/** The same launcher opens under the tab strip button or a project row's opener. */
const unclaimedStarts = new WeakMap<AppShell, Map<string, Promise<AgentKeyView>>>();

export function Launcher({ shell, launcher }: { shell: AppShell; launcher: TabLauncher }) {
  const { at, target, menuId } = launcher;
  useSyncExternalStore(shell.hosts.subscribe, shell.hosts.getSnapshot);
  useSyncExternalStore(shell.projects.subscribe, shell.projects.getSnapshot);
  const { workspace } = shell;
  useSyncExternalStore(workspace.subscribe, workspace.getSnapshot);
  const place = shell.launchPlace(target);
  const { hostId } = place;
  const windowsProject = hostId !== null && place.path !== undefined && !place.path.startsWith("/");
  const subscribe = (listener: () => void) => {
    const stops: (() => void)[] = [];
    if (hostId !== null) {
      workspace.forEachTerminal((terminal) => {
        if (sessionHost(terminal.spec)?.id === hostId) stops.push(terminal.subscribe(listener));
      });
    }
    return () => stops.forEach((stop) => stop());
  };
  useSyncExternalStore(subscribe, () =>
    hostId === null ? undefined : shell.disconnectedReason(hostId),
  );

  const [expanded, setExpanded] = useState(false);
  const [inventory, setInventory] = useState<{ host: string | null; value: InventoryView }>();
  useEffect(() => {
    let active = true;
    void shell.preflight?.get(hostId).then(
      (value) => {
        if (active) setInventory({ host: hostId, value });
      },
      () => {},
    );
    return () => {
      active = false;
    };
  }, [shell, hostId]);
  const [shells, setShells] = useState<LocalShellView[]>([]);
  useEffect(() => {
    if (hostId !== null) return undefined;
    let current = true;
    void shell.localShells().then((found) => {
      if (current) setShells(found);
    });
    return () => {
      current = false;
    };
  }, [hostId, shell]);

  const launch = async (group: string) => {
    const store = shell.inventory;
    const current = shell.launchPlace(target);
    if (current.hostId !== hostId || current.unavailable) return;
    const project = target.kind === "project" ? target.project.id : null;
    try {
      const settings = await shell.settings.client?.list(hostId ?? undefined);
      const saved = settings?.find((item) => item.id === `agents.${group}Args`)?.value;
      const args = parseAgentArguments(saved && "text" in saved ? saved.text : "");
      if (!args) throw new Error("Check the agent's launch arguments in Settings.");
      const placeNow = shell.launchPlace(target);
      if (placeNow.hostId !== hostId || placeNow.path !== current.path || placeNow.unavailable)
        throw new Error("The launch target changed before the agent could start.");
      const request = {
        hostId,
        projectId: project,
        folder: current.path ?? null,
        cli: group === "claude" ? "claude-code" : group === "gemini" ? "gemini-cli" : group,
        executable: null,
        args,
      };
      const defaultRuntime = settings?.find((item) => item.id === "agents.defaultRuntime")?.value;
      if (shell.agentRuntime(hostId, defaultRuntime?.text) === "plain") {
        shell.openPlainAgent(
          request,
          agentTools.find(([id]) => id === group)?.[1] ?? group,
          current.host,
        );
        return;
      }
      if (!hostId || !store) throw new Error("The tmux session inventory is unavailable.");
      const identity = JSON.stringify([hostId, project, current.path ?? null, group, args]);
      let pending = unclaimedStarts.get(shell);
      if (!pending) {
        pending = new Map();
        unclaimedStarts.set(shell, pending);
      }
      let start = pending.get(identity);
      if (!start) {
        start = shell.agents().then((client) => client.start(request));
        pending.set(identity, start);
        const attempts = pending;
        void start.catch(() => {
          if (attempts.get(identity) === start) attempts.delete(identity);
        });
      }
      const key = await start;
      if (key.hostId !== hostId) throw new Error("Started session belongs to another host");
      // A scan already underway may predate the successful start.
      const joined = store.state(hostId).scanning;
      await store.scan(hostId);
      const state = store.state(hostId);
      const row = state.view?.sessions.find(
        (item) => item.instance === key.instance && item.id === key.runtimeId,
      );
      const view = state.view;
      const confirmed =
        view !== undefined &&
        !view.scanning &&
        !state.scanning &&
        !state.error &&
        !view.failure &&
        state.confirmedScanMs !== undefined &&
        state.confirmedScanMs === view.scannedMs;
      // The native agent launcher starts tmux sessions. A scan can succeed
      // for another runtime while tmux itself is unconfirmed.
      const tmux = view?.runtimes.find((runtime) => runtime.kind === "tmux");
      const listed = tmux?.state === "running" || tmux?.state === "notRunning";
      if (
        !row &&
        confirmed &&
        listed &&
        (tmux.sessionListComplete ?? view.skipped === 0) &&
        !joined &&
        pending.get(identity) === start
      ) {
        pending.delete(identity);
        throw new Error(
          "The started agent session has ended. Select the agent again to start a new session.",
        );
      }
      if (!confirmed || tmux?.state !== "running" || row?.witness == null) {
        throw new Error(
          "Agent started. Select this agent again to retry attaching its existing session.",
        );
      }
      const latest = shell.launchPlace(target);
      if (latest.hostId !== hostId || latest.path !== current.path || latest.unavailable)
        throw new Error("The launch target changed before the agent could attach.");
      const attached = shell.attachRuntimeSession(
        hostId,
        { instance: key.instance, runtimeId: key.runtimeId },
        row.witness,
        { host: hostId, project: project ?? HOME_PROJECT, kind: "agent" },
      );
      if (attached.ok && pending.get(identity) === start) pending.delete(identity);
    } catch (error) {
      shell.hosts.notify(error instanceof Error ? error.message : String(error));
    }
  };
  const actions = {
    openShell: (path: string | undefined) => void shell.openLauncherShell(target, path),
    openHostSettings: () => shell.openHostSettings(hostId),
    settings: shell.settings.available,
  };
  return (
    <Menu
      {...(menuId === undefined ? {} : { id: menuId })}
      x={at.x}
      y={at.y}
      opener={at.opener}
      label={`New tab on ${place.host}`}
      head={
        <>
          <strong>{place.host}</strong>
          <span>{place.path ?? "No project"}</span>
          {windowsProject && <span>Terminals start in the host's default folder</span>}
        </>
      }
      items={launcherEntries(
        place,
        shells,
        actions,
        inventory?.host === hostId
          ? agentRows(
              inventory.value,
              expanded,
              () => setExpanded(!expanded),
              (url) => {
                void tauriLinks.open(url).catch((error) => shell.hosts.notify(String(error)));
              },
              place.unavailable,
              (group) => void launch(group),
            )
          : undefined,
      )}
      focusDisabled
      refocusOnOutside
      onClose={(refocus) => shell.closeTabLauncher(refocus)}
    />
  );
}
