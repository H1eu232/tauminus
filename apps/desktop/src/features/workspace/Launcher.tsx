// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

// The New tab launcher (spec 7.2): a menu anchored under the New tab button,
// not a second command palette. Its head says where a new tab opens, the
// host and the folder; three groups follow, Terminal, Coding agents, and
// Preview & settings. There is no Open file and no Open diff (7.2-R7).
// Unavailable rows stay, and Up, Down, Home and End stop on them so their
// reasons are read (24-R4).

import { useEffect, useState, useSyncExternalStore } from "react";

import { type AppShell, type LaunchPlace, type TabLauncher, sessionHost } from "@/app/shell.ts";
import { AgentMark, Settings, TerminalMark, WebPage } from "@/design/icons.tsx";
import { Menu, type MenuEntry } from "@/design/Menu.tsx";
import type { LocalShellView } from "@/ipc/index.ts";

/** Why the Coding agents rows wait: agents start from New tab with M5-07 (#154). */
export const NO_AGENTS = "Coding agents need agent launch, which this build does not have yet";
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
    { label: "Coding agent", icon: <AgentMark />, reason: NO_AGENTS },
    { heading: "Preview & settings" },
    { label: "Web preview", icon: <WebPage />, reason: NO_PREVIEW },
    { label: "Host settings", icon: <Settings />, hint: place.host, ...settings },
  ];
}

/** The same launcher opens under the tab strip button or a project row's opener. */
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
      items={launcherEntries(place, shells, actions)}
      focusDisabled
      refocusOnOutside
      onClose={(refocus) => shell.closeTabLauncher(refocus)}
    />
  );
}
