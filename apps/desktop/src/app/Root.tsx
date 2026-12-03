// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { useEffect, useMemo, useSyncExternalStore } from "react";

import { Button } from "@/design/Button.tsx";
import { type MenuEntry } from "@/design/Menu.tsx";
import { Power, Settings, StartScreen, TerminalMark } from "@/design/icons.tsx";
import { layerOpen } from "@/design/focus.ts";
import { ToastProvider, useToast } from "@/design/Toast.tsx";
import { TooltipLayer } from "@/design/Tooltip.tsx";
import { HostsPanel } from "@/features/hosts/HostsPanel.tsx";
import { isProd } from "@/features/hosts/hosts-store.ts";
import { type Action, displayChord } from "@/features/keymap/keymap.ts";
import { SettingsMount } from "@/features/settings-dialog/controller.tsx";
import { FirstLaunchHint } from "@/features/start/FirstLaunchHint.tsx";
import { StartScreen as Start } from "@/features/start/StartScreen.tsx";
import { Rail } from "@/features/sidebar/Rail.tsx";
import type { PaneId } from "@/features/workspace/layout.ts";
import { PaneTree } from "@/features/workspace/PaneTree.tsx";
import { TabDialogs } from "@/features/workspace/TabDialogs.tsx";
import { TabStrip } from "@/features/workspace/TabStrip.tsx";
import { UpdateBanner } from "@/features/updates/UpdateBanner.tsx";
import type { HostView } from "@/ipc/index.ts";

import { Palette } from "./Palette.tsx";
import { useKeymap } from "./use-keymap.ts";
import { Frame, useFrame } from "./Frame.tsx";
import { statusHostOf } from "./frame.ts";
import { Icon } from "./icons.tsx";
import { LegacyDialogs } from "./LegacyDialogs.tsx";
import { type AppShell, paneProjectPath, sessionHost } from "./shell.ts";

/** The reason the Inspector's toggle is off until the Inspector exists. */
const NO_INSPECTOR = "The Inspector arrives with M7-03";

/**
 * The window's content: the frame, its sidebar, the tab bar and panes in the
 * work area, the palette and the old dialogs. The shell and every terminal
 * live outside React, so mounting this twice, as StrictMode does, opens and
 * closes no session.
 */
export function Root({ shell }: { shell: AppShell }) {
  const { workspace } = shell;
  const { tabs, activeTabId } = useSyncExternalStore(workspace.subscribe, workspace.getSnapshot);
  const active = tabs.find((tab) => tab.id === activeTabId);
  // The compiler caches a call on `workspace` that no hook reads, so the focused pane is read through the store.
  const focusedSpec = useSyncExternalStore(workspace.subscribe, () => workspace.focusedSpec());
  const { sidebar, addingHost, navSheet, maximized, pickedProject, pickedHost } =
    useSyncExternalStore(shell.subscribe, shell.getState);
  const projects = useSyncExternalStore(shell.projects.subscribe, shell.projects.getSnapshot);
  const startOpen = useSyncExternalStore(
    shell.start.subscribe,
    () => shell.start.getSnapshot().open,
  );
  const picked = projects.projects.find((p) => p.id === pickedProject);
  // Typing and clicking keep an open vault from locking. Capture phase: the
  // terminal handles its keys before they would bubble here.
  useEffect(() => {
    const onActivity = () => shell.vault.activity();
    // The vault may have locked itself while the window was in the background.
    const onFocus = () => {
      shell.vault.refresh().catch((error: unknown) => console.warn("vault status failed", error));
    };
    onFocus();
    window.addEventListener("keydown", onActivity, true);
    window.addEventListener("pointerdown", onActivity, true);
    window.addEventListener("focus", onFocus);
    return () => {
      window.removeEventListener("keydown", onActivity, true);
      window.removeEventListener("pointerdown", onActivity, true);
      window.removeEventListener("focus", onFocus);
    };
  }, [shell]);

  // Shortcuts that arrive while focus is outside a terminal, such as on the tab bar.
  useEffect(() => {
    const onKeyDown = (event: KeyboardEvent) => {
      const modal = shell.getState().paletteOpen || shell.legacy.anyOpen();
      // A dialog, sheet, menu or listbox from the design primitives owns the keyboard.
      if (!event.defaultPrevented && !modal && !layerOpen()) {
        shell.handleKey(event);
      }
    };
    window.addEventListener("keydown", onKeyDown);
    return () => window.removeEventListener("keydown", onKeyDown);
  }, [shell]);

  const hostSnapshot = useSyncExternalStore(shell.hosts.subscribe, shell.hosts.getSnapshot);
  // The production cue follows the host list: the focused pane's saved host
  // carries the prod tag (ADR 0006, D30). O(H).
  const focusedHost = sessionHost(focusedSpec)?.id;
  const prod =
    focusedHost !== undefined &&
    hostSnapshot.view.hosts.some((h) => h.id === focusedHost && isProd(h));
  // Each pane names its own project in the guard's question: a split can
  // hold panes of other projects. O(P) per pane that renders.
  const projectOf = (pane: PaneId) =>
    active ? paneProjectPath(workspace.terminal(pane)?.spec, active, projects.projects) : undefined;
  const settingsHosts = useMemo(
    () => hostSnapshot.view.hosts.map((h) => ({ id: h.id, name: h.label })),
    [hostSnapshot.view.hosts],
  );

  const keymap = useKeymap(shell);
  const chord = (action: Action) => {
    const first = keymap.chords(action)[0];
    return first ? displayChord(first, shell.platform) : "";
  };

  // Built each render: an entry's availability is read when it is built.
  const menu: MenuEntry[] = [
    appEntry(shell, "app.startScreen", <StartScreen />),
    appEntry(shell, "app.settings", <Settings />),
    "sep",
    appEntry(shell, "app.quit", <Power />),
  ];

  return (
    <ToastProvider>
      <Frame
        status={statusHostOf(focusedSpec)}
        sidebarLayout={sidebar}
        onSidebarLayoutChange={(next) => shell.setSidebar(next)}
        treeHeld={addingHost}
        navSheet={navSheet}
        onNavSheetChange={(open) => shell.setNavSheet(open)}
        onModeChange={(mode) => shell.setFrameMode(mode)}
        menu={menu}
        onSearch={() => shell.commands.run("palette.open")}
        onDismiss={() => shell.focusActivePane()}
        inspectorReason={NO_INSPECTOR}
        shortcuts={{
          sidebar: chord("hosts.toggle"),
          palette: chord("palette.open"),
        }}
        banner={shell.updates && <UpdateBanner store={shell.updates} />}
        cover={startOpen ? <Start shell={shell} /> : undefined}
        sidebar={<HostSidebar shell={shell} />}
        rail={
          <Rail
            shell={shell}
            toggleChord={chord("hosts.toggle")}
            searchChord={chord("palette.open")}
          />
        }
      >
        {/* The work area never scrolls sideways; only the tab strip does. */}
        <div
          data-prod={prod}
          className="relative flex h-full min-h-0 min-w-0 flex-col overflow-hidden"
        >
          {prod && (
            // Over the strip's top edge, so showing it moves nothing.
            <div
              aria-hidden
              data-testid="prod-line"
              className="pointer-events-none absolute inset-x-0 top-0 z-10 h-0.5 bg-prod"
            />
          )}
          <TabStrip shell={shell} />
          <FirstLaunchHint shell={shell} />
          <div data-work-area className="min-h-0 min-w-0 flex-1 overflow-hidden p-2">
            {active ? (
              <PaneTree
                key={active.id}
                workspace={workspace}
                broadcast={shell.broadcast}
                tab={active}
                maximized={maximized === active.id}
                onRestore={() => shell.toggleMaximize(active.id)}
                onSpace={shell.setWorkArea}
                projectOf={projectOf}
                onUnlockVault={(retry) => shell.unlockVaultThen(retry)}
                {...(shell.sync
                  ? {
                      onReview: (retry: () => void, host: string | undefined) =>
                        shell.reviewSyncThen(retry, host),
                    }
                  : {})}
              />
            ) : picked ? (
              <ProjectEmpty
                message={`No open tabs in ${picked.name}`}
                place={`${picked.path} on ${
                  picked.host === null
                    ? "This computer"
                    : (hostSnapshot.view.hosts.find((h) => h.id === picked.host)?.label ??
                      "a deleted host")
                }`}
                onOpen={() => void shell.newTerminalIn(picked)}
                onNewTab={() => void shell.newTabHere()}
              />
            ) : pickedHost ? (
              <ProjectEmpty
                message={`No open tabs on ${
                  hostSnapshot.view.hosts.find((h) => h.id === pickedHost.id)?.label ??
                  pickedHost.label ??
                  "Saved host"
                }`}
                onOpen={() => void shell.newTabHere()}
              />
            ) : (
              <EmptyState shell={shell} chord={chord} />
            )}
          </div>
        </div>
      </Frame>
      {shell.settings.client ? (
        <SettingsMount
          controller={shell.settings.controller}
          client={shell.settings.client}
          hosts={settingsHosts}
          onChange={(views, host) => shell.settings.take(views, host)}
          shortcuts={{
            platform: shell.platform,
            labelOf: (id) => shell.commands.get(id)?.label ?? id,
          }}
        />
      ) : null}
      <TabDialogs shell={shell} />
      <Palette shell={shell} />
      <LegacyDialogs shell={shell} />
      <TooltipLayer />
      <ShellToasts shell={shell} />
    </ToastProvider>
  );
}

const noSubscribe = (): (() => void) => () => {};

/** The saved hosts, in the frame's sidebar slot. */
function HostSidebar({ shell }: { shell: AppShell }) {
  const { dismiss } = useFrame();
  const vault = useSyncExternalStore(shell.vault.subscribe, shell.vault.getSnapshot);
  const snippets = useSyncExternalStore(
    shell.snippets?.subscribe ?? noSubscribe,
    // Only a loaded library: an empty one would show every startup snippet as deleted.
    () => {
      const state = shell.snippets?.getSnapshot();
      return state?.loaded ? state.snippets : undefined;
    },
  );
  const highlightSets = useSyncExternalStore(
    shell.triggers?.subscribe ?? noSubscribe,
    // Only a loaded library: an empty one would show every set as deleted.
    () => {
      const state = shell.triggers?.getSnapshot();
      return state?.loaded ? state.sets : undefined;
    },
  );
  const reason = shell.commands.unavailableReason("app.settings");
  const keymap = useKeymap(shell);
  const settingsChord = keymap.chords("app.settings")[0];
  return (
    <HostsPanel
      shell={shell}
      onConnect={(host: HostView) => {
        shell.connectHost(host);
        // A sheet covers the terminal, so connecting puts it away.
        dismiss();
      }}
      onDone={dismiss}
      onOpenVault={() => shell.legacy.open("vault")}
      {...(shell.sync ? { onOpenSync: () => shell.legacy.open("sync") } : {})}
      {...(shell.files ? { onFiles: (host: HostView) => shell.openFiles(host) } : {})}
      identities={vault.identities}
      snippets={snippets}
      highlightSets={highlightSets}
      footer={
        <Button
          size="sm"
          variant="ghost"
          icon={<Settings />}
          {...(reason ? { disabled: true, reason } : {})}
          {...(settingsChord ? { kbd: displayChord(settingsChord, shell.platform) } : {})}
          onClick={() => {
            shell.commands.run("app.settings");
            // A sheet covers the dialog's opener, so opening Settings puts it away.
            dismiss();
          }}
        >
          Settings
        </Button>
      }
    />
  );
}

/** An app menu entry for a registered command: it runs it, or shows why it cannot. */
function appEntry(shell: AppShell, id: string, icon: React.ReactNode): MenuEntry {
  const command = shell.commands.get(id);
  if (!command) throw new Error(`command ${id} is not registered`);
  // Read when the menu opens: the menu is built per render, availability is not cached.
  const reason = shell.commands.unavailableReason(id);
  return {
    label: command.label,
    icon,
    ...(reason === undefined ? { run: () => shell.commands.run(id) } : { reason }),
  };
}

/**
 * A project picked in the host tree, or a host's tabs with no project, with
 * no open tab: its name, its folder and host, and the ways to open one. New
 * tab does what the strip's New tab does; a host with no project has only
 * Open terminal.
 */
function ProjectEmpty({
  message,
  place,
  onOpen,
  onNewTab,
}: {
  message: string;
  place?: string;
  onOpen: () => void;
  onNewTab?: () => void;
}) {
  return (
    <section
      aria-label={message}
      data-project-empty=""
      className="flex h-full flex-col items-center justify-center gap-1.5 p-6 text-center text-muted"
    >
      <p className="text-[length:var(--tm-fs-md)] font-medium text-foreground">{message}</p>
      {place && <p className="text-[length:var(--tm-fs-sm)]">{place}</p>}
      <span className="mt-3 flex items-center gap-2">
        <Button variant="primary" icon={<TerminalMark />} onClick={onOpen}>
          Open terminal
        </Button>
        {onNewTab && <Button onClick={onNewTab}>New tab</Button>}
      </span>
    </section>
  );
}

/** What the window shows with every tab closed: the ways to start. */
function EmptyState({
  shell,
  chord,
}: {
  shell: AppShell;
  chord: (action: "tab.new" | "ssh.connect" | "palette.open") => string;
}) {
  const rows = [
    {
      label: "New local terminal",
      icon: "terminal",
      hint: chord("tab.new"),
      run: "tab.new",
    },
    {
      label: "Connect to host",
      icon: "plug",
      hint: chord("ssh.connect"),
      run: "ssh.connect",
    },
    {
      label: "All commands",
      icon: "command",
      hint: chord("palette.open"),
      run: "palette.open",
    },
  ] as const;
  return (
    <div className="flex h-full flex-col items-center justify-center p-6">
      <div className="w-full max-w-sm">
        <div className="mb-5 flex items-center gap-3">
          <span className="flex size-10 items-center justify-center rounded-xl border border-line-strong bg-surface-2 font-mono text-lg font-semibold text-accent">
            τ
          </span>
          <div>
            <p className="font-semibold">No open terminals.</p>
            <p className="text-[13px] text-muted">Open a shell here or on a saved host.</p>
          </div>
        </div>
        <div className="flex flex-col gap-1">
          {rows.map((row) => (
            <button
              key={row.label}
              type="button"
              onClick={() => shell.commands.run(row.run)}
              className="group flex h-11 items-center gap-3 rounded-lg border border-line bg-surface-1 px-3 text-left text-[13px] font-medium transition-colors hover:border-line-strong hover:bg-surface-2"
            >
              <Icon name={row.icon} className="size-4 text-muted group-hover:text-accent" />
              <span className="flex-1">{row.label}</span>
              {row.hint && <kbd className="kbd">{row.hint}</kbd>}
            </button>
          ))}
        </div>
      </div>
    </div>
  );
}

/** Shows the shell's workspace messages in the app-wide toast. */
function ShellToasts({ shell }: { shell: AppShell }) {
  const toast = useToast();
  useEffect(() => shell.onToast((message) => toast(message)), [shell, toast]);
  return null;
}
