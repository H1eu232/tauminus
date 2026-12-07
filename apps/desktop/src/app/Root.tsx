// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { useCallback, useEffect, useMemo, useState, useSyncExternalStore } from "react";
import { EditorPane } from "@/features/editor/EditorPane.tsx";
import type { EditorStore } from "@/features/editor/editor-store.ts";
import { GitDiffTab } from "@/features/inspector/GitDiffTab.tsx";
import { Inspector } from "@/features/inspector/Inspector.tsx";
import type { InspectorStore } from "@/features/inspector/inspector-store.ts";

import { Button, IconButton } from "@/design/Button.tsx";
import { type MenuEntry } from "@/design/Menu.tsx";
import { Layers, Power, Settings, StartScreen, TerminalMark } from "@/design/icons.tsx";
import { layerOpen } from "@/design/focus.ts";
import { AutoInputReport } from "@/features/terminal/AutoInputReport.tsx";
import { ToastProvider, useToast } from "@/design/Toast.tsx";
import { TooltipLayer } from "@/design/Tooltip.tsx";
import { HostToolsDialog } from "@/features/hosts/HostToolsDialog.tsx";
import { HostsPanel } from "@/features/hosts/HostsPanel.tsx";
import { connectionOf } from "@/features/hosts/host-status.ts";
import { isProd, messageOf } from "@/features/hosts/hosts-store.ts";
import { type Action, displayChord } from "@/features/keymap/keymap.ts";
import { SettingsMount } from "@/features/settings-dialog/controller.tsx";
import { FirstLaunchHint } from "@/features/start/FirstLaunchHint.tsx";
import { MigrationBanner } from "./MigrationBanner.tsx";
import { StartScreen as Start } from "@/features/start/StartScreen.tsx";
import { Rail } from "@/features/sidebar/Rail.tsx";
import type { PaneId } from "@/features/workspace/layout.ts";
import { PaneTree } from "@/features/workspace/PaneTree.tsx";
import { ProjectDialog } from "@/features/hosts/ProjectDialog.tsx";
import { SplitBanner, WindowBar } from "@/features/workspace/WindowBar.tsx";
import { NamedWorkspaceDialog } from "@/features/workspace/NamedWorkspaceDialog.tsx";
import { TabDialogs } from "@/features/workspace/TabDialogs.tsx";
import { TabStrip } from "@/features/workspace/TabStrip.tsx";
import { QuitDialog } from "@/features/lifecycle/QuitDialog.tsx";
import { computeQuitImpact } from "@/features/lifecycle/quit-impact.ts";
import { UpdateStatusMark } from "@/features/updates/UpdateStatusMark.tsx";
import type { HostView, ProjectView } from "@/ipc/index.ts";

import { Palette } from "./Palette.tsx";
import { WindowControls } from "./WindowControls.tsx";
import { useKeymap } from "./use-keymap.ts";
import { Frame, useFrame } from "./Frame.tsx";
import { statusHostOf } from "./frame.ts";
import { Icon } from "./icons.tsx";
import { LegacyDialogs } from "./LegacyDialogs.tsx";
import { type AppShell, paneProjectPath, sessionHost } from "./shell.ts";
import { ConnectionCounts } from "@/features/hosts/ConnectionCounts.tsx";

/**
 * The window's content: the frame, its sidebar, the tab bar and panes in the
 * work area, the palette and the old dialogs. The shell and every terminal
 * live outside React, so mounting this twice, as StrictMode does, opens and
 * closes no session.
 */
export function Root({
  shell,
  inspector,
  editor,
}: {
  shell: AppShell;
  inspector?: InspectorStore;
  editor?: EditorStore;
}) {
  const { workspace } = shell;
  const { tabs, activeTabId } = useSyncExternalStore(workspace.subscribe, workspace.getSnapshot);
  const active = tabs.find((tab) => tab.id === activeTabId);
  const focusedController = active ? workspace.terminal(active.focused) : undefined;
  // The compiler owns memoization; subscribing does not create or close a terminal.
  const subscribeFocused = (listener: () => void) =>
    focusedController?.subscribe(listener) ?? (() => {});
  const clipboardSkipped = useSyncExternalStore(subscribeFocused, () =>
    focusedController?.getClipboardSkipped(),
  );
  const clipboardBlocked = useSyncExternalStore(subscribeFocused, () =>
    focusedController?.getClipboardBlocked(),
  );
  // The compiler caches a call on `workspace` that no hook reads, so the focused pane is read through the store.
  const focusedSpec = useSyncExternalStore(workspace.subscribe, () => workspace.focusedSpec());
  const {
    sidebar,
    restorePath,
    inspectorWidth,
    addingHost,
    navSheet,
    maximized,
    pickedProject,
    pickedHost,
    workspaceAction,
    hostTools,
    quitDialogOpen,
    quitTransfers,
    hostLinks,
    lastConfirmedRuntimes,
    windowMaximized,
    lifecycleStatus,
    closeBehavior,
    minimizeBehavior,
  } = useSyncExternalStore(shell.subscribe, shell.getState);
  // Subscribe to forwards & inventory while the Quit dialog is open so counts stay live.
  const forwardsSnapshot = useSyncExternalStore(shell.forwards?.subscribe ?? noSubscribe, () =>
    quitDialogOpen ? shell.forwards?.getSnapshot() : undefined,
  );
  const inventorySnapshot = useSyncExternalStore(shell.inventory?.subscribe ?? noSubscribe, () =>
    quitDialogOpen ? shell.inventory?.getSnapshot() : undefined,
  );
  const projects = useSyncExternalStore(shell.projects.subscribe, shell.projects.getSnapshot);
  const startOpen = useSyncExternalStore(
    shell.start.subscribe,
    () => shell.start.getSnapshot().open,
  );
  const picked = projects.projects.find((p) => p.id === pickedProject);
  // The project the Inspector shows, and whose open file covers the work area.
  const project =
    picked ??
    projects.projects.find((p) => p.id === (active ? shell.tabPlace(active).project : undefined));
  const editing = useSyncExternalStore(
    editor?.subscribe ?? noSubscribe,
    () => project !== undefined && editor?.getSnapshot().docs.has(project.id) === true,
  );
  const diffKey = active?.diff ? JSON.stringify([active.id, active.diff.revision]) : undefined;
  const [fileOverDiff, setFileOverDiff] = useState<string>();
  if (fileOverDiff && fileOverDiff !== diffKey) setFileOverDiff(undefined);
  const suspended = diffKey !== undefined && fileOverDiff !== diffKey;
  const diffProject = active?.diff
    ? projects.projects.find((p) => p.id === active.project)
    : undefined;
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
  const retained = useSyncExternalStore(workspace.subscribe, workspace.getRetainedTerminals);
  const shutdownImpact = computeQuitImpact({
    tabs,
    retained,
    specOf: (paneId) => workspace.terminal(paneId)?.spec,
    hosts: hostSnapshot.view.hosts,
    links: hostLinks,
    inventory: inventorySnapshot ?? new Map(),
    lastConfirmed: lastConfirmedRuntimes,
    activeForwards: forwardsSnapshot
      ? Array.from(forwardsSnapshot.running.values()).filter((f) => f.port !== null).length
      : 0,
    transfers: quitTransfers,
  });
  const watchRestartImpact = useCallback(() => shell.watchQuitImpact(), [shell]);

  const sshHosts = useMemo(
    () =>
      hostSnapshot.view.hosts
        .filter((h) => h.protocol === "ssh")
        .map((h) => ({ id: h.id, name: h.label })),
    [hostSnapshot.view.hosts],
  );
  const settingsHosts = useMemo(
    () =>
      hostSnapshot.view.hosts.map((h) => ({
        id: h.id,
        name: h.label,
        ssh: h.protocol === "ssh",
        online: connectionOf(hostLinks.get(h.id))?.kind === "connected",
        endpoint: JSON.stringify([h.protocol, h.target, h.guarded]),
      })),
    [hostSnapshot.view.hosts, hostLinks],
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
        statusExtra={
          <>
            {shell.updates && (
              <UpdateStatusMark
                store={shell.updates}
                onOpenUpdates={() => shell.settings.open({ group: "updates" })}
              />
            )}
            <ConnectionCounts client={shell.hostLinks} hosts={sshHosts} />
            {clipboardSkipped && (
              <output>
                Skipped {clipboardSkipped.count} older clipboard
                {clipboardSkipped.count === 1 ? "write" : "writes"}
              </output>
            )}
            {clipboardBlocked && focusedController ? (
              <span
                data-testid="clipboard-blocked"
                className="flex items-center gap-2 text-[11px] text-muted"
              >
                <span>Clipboard write blocked</span>
                <button
                  type="button"
                  className="underline decoration-line-strong underline-offset-2 hover:text-foreground"
                  onClick={() => {
                    void focusedController
                      .allowClipboard("session")
                      .catch((error: unknown) => shell.toast(messageOf(error)));
                  }}
                >
                  Allow for this session
                </button>
                {clipboardBlocked.hostId !== null ? (
                  <button
                    type="button"
                    className="underline decoration-line-strong underline-offset-2 hover:text-foreground"
                    onClick={() => {
                      void focusedController
                        .allowClipboard("host")
                        .catch((error: unknown) => shell.toast(messageOf(error)));
                    }}
                  >
                    Allow for this host
                  </button>
                ) : null}
                <button
                  type="button"
                  aria-label="Dismiss clipboard notice"
                  className="hover:text-foreground"
                  onClick={() => focusedController.dismissClipboardNotice()}
                >
                  ×
                </button>
              </span>
            ) : undefined}
          </>
        }
        sidebarLayout={sidebar}
        onSidebarLayoutChange={(next) => shell.setSidebar(next)}
        inspectorWidth={inspectorWidth}
        onInspectorWidthChange={(width) => shell.setInspectorWidth(width)}
        treeHeld={addingHost}
        navSheet={navSheet}
        onNavSheetChange={(open) => shell.setNavSheet(open)}
        onModeChange={(mode) => shell.setFrameMode(mode)}
        menu={menu}
        onSearch={() => shell.commands.run("palette.open")}
        onDismiss={() => shell.focusActivePane()}
        inspector={
          inspector ? (
            <Inspector
              store={inspector}
              project={project}
              shell={shell}
              visible={!startOpen}
              onOpenFile={() => setFileOverDiff(diffKey)}
              {...(editor ? { editor } : {})}
            />
          ) : undefined
        }
        shortcuts={{
          sidebar: chord("hosts.toggle"),
          palette: chord("palette.open"),
        }}
        windowControls={
          <WindowControls
            minimizeBehavior={minimizeBehavior}
            closeBehavior={closeBehavior}
            maximized={windowMaximized}
            onMinimize={() => shell.minimizeWindow()}
            onToggleMaximize={() => shell.toggleWindowMaximize()}
            onClose={() => shell.requestCloseWindow()}
          />
        }
        banner={<>{shell.migration && <MigrationBanner store={shell.migration} />}</>}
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
          <AutoInputReport store={shell.automaticInput} />
          {project && <MissingSpaceBanner shell={shell} project={project} />}
          <div data-work-area className="relative min-h-0 min-w-0 flex-1 overflow-hidden p-2">
            {/* Under an open file the sessions keep running, out of reach of focus. */}
            <div className="contents" inert={editing && !suspended}>
              {active?.diff && inspector?.git ? (
                diffProject?.path === active.diff.root && diffProject.host === active.host ? (
                  <GitDiffTab
                    key={JSON.stringify([active.id, active.diff.revision])}
                    git={inspector.git}
                    project={active.project}
                    path={active.diff.path}
                    location={
                      (diffProject.host === null
                        ? "This computer"
                        : (hostSnapshot.view.hosts.find((h) => h.id === diffProject.host)?.label ??
                          "Saved host")) +
                      " / " +
                      diffProject.name
                    }
                    {...(editor && active.diff.editorPath
                      ? {
                          openFile: () => {
                            const path = active.diff!.editorPath!;
                            void inspector.client
                              .context(diffProject.id)
                              .then((context) => {
                                if (
                                  workspace.activeTab?.id !== active.id ||
                                  workspace.activeTab?.diff?.revision !== active.diff?.revision ||
                                  !shell.projects
                                    .getSnapshot()
                                    .projects.some(
                                      (p) =>
                                        p.id === diffProject.id &&
                                        p.host === diffProject.host &&
                                        p.path === diffProject.path,
                                    )
                                )
                                  return;
                                setFileOverDiff(diffKey);
                                editor.open({
                                  projectId: diffProject.id,
                                  projectName: diffProject.name,
                                  host:
                                    diffProject.host === null
                                      ? "This computer"
                                      : (hostSnapshot.view.hosts.find(
                                          (h) => h.id === diffProject.host,
                                        )?.label ?? "Saved host"),
                                  hostId: diffProject.host,
                                  scope: {
                                    host: diffProject.host,
                                    root: diffProject.path,
                                    context,
                                  },
                                  files: inspector.client,
                                  path,
                                });
                              })
                              .catch((e: unknown) =>
                                shell.toast(
                                  e instanceof Error ? e.message : "Could not open file.",
                                ),
                              );
                          },
                        }
                      : {})}
                    scope={active.diff.scope}
                  />
                ) : (
                  <p>The project folder changed. Reopen the diff from Changes.</p>
                )
              ) : active ? (
                <div className="flex h-full min-h-0 flex-col">
                  <SplitBanner shell={shell} tabId={active.id} />
                  <WindowBar shell={shell} tabId={active.id} />
                  <div className="min-h-0 flex-1">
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
                      onFixRuntime={(host) => shell.openHostSettings(host ?? null)}
                      {...(shell.sync
                        ? {
                            onReview: (retry: () => void, host: string | undefined) =>
                              shell.reviewSyncThen(retry, host),
                          }
                        : {})}
                    />
                  </div>
                </div>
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
            {editor && (
              <EditorPane
                suspended={suspended}
                store={editor}
                projectId={project?.id}
                shell={shell}
              />
            )}
          </div>
        </div>
      </Frame>
      {shell.settings.client ? (
        <SettingsMount
          controller={shell.settings.controller}
          client={shell.settings.client}
          hosts={settingsHosts}
          preflight={shell.preflight}
          installs={shell.installs}
          dependencies={shell.dependencies}
          onOpenHostTools={(id) => shell.openHostTools(id, true)}
          notify={(text) => shell.toast(text)}
          trayAvailable={lifecycleStatus.trayAvailable}
          updates={shell.updates}
          restartImpact={shutdownImpact}
          onWatchRestartImpact={watchRestartImpact}
          onChange={(views, host) => shell.settings.take(views, host)}
          shortcuts={{
            platform: shell.platform,
            labelOf: (id) => shell.commands.get(id)?.label ?? id,
          }}
        />
      ) : null}
      {quitDialogOpen && (
        <QuitDialog
          impact={shutdownImpact}
          onKeepRunning={() => shell.closeQuitDialog()}
          onConfirmQuit={() => shell.confirmQuit()}
        />
      )}
      {hostTools && (
        <HostToolsDialog
          shell={shell}
          initialHost={hostTools.host}
          initialEdit={hostTools.edit}
          initialGroup={hostTools.group}
          initialSection={hostTools.section}
          onClose={() => shell.closeHostTools()}
        />
      )}
      {workspaceAction && (
        <NamedWorkspaceDialog key={workspaceAction} action={workspaceAction} shell={shell} />
      )}
      <TabDialogs shell={shell} />
      {restorePath && (
        <ProjectDialog
          shell={shell}
          mode={{
            kind: "path",
            project: restorePath.project,
            onPathConfirmed: () => shell.finishRestorePath(true),
          }}
          onClose={() => shell.finishRestorePath()}
        />
      )}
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
      footer={
        <>
          <IconButton
            size="sm"
            label="Host tools"
            className="shrink-0"
            icon={<Layers />}
            onClick={() => shell.openHostTools(shell.focusedHost()?.id ?? null)}
          />
          <Button
            size="sm"
            variant="ghost"
            // The shortcut shows only when the label fits beside it; the palette lists it too.
            className="min-w-0 [&>kbd]:hidden @min-[10rem]:[&>kbd]:inline"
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
        </>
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
  chord: (action: "tab.new" | "hosts.add" | "palette.open") => string;
}) {
  const rows = [
    {
      label: "New local terminal",
      icon: "terminal",
      hint: chord("tab.new"),
      run: "tab.new",
    },
    {
      label: "Add host",
      icon: "server",
      hint: chord("hosts.add"),
      run: "hosts.add",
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

/** Restore choices stay in the affected project's work area. */
function MissingSpaceBanner({ shell, project }: { shell: AppShell; project: ProjectView }) {
  const subscribe = useCallback(
    (notify: () => void) => {
      const stops = [
        shell.subscribe(notify),
        shell.workspace.subscribe(notify),
        shell.inventory?.subscribe(notify),
      ];
      return () => {
        for (const stop of stops) stop?.();
      };
    },
    [shell],
  );
  const eligible = useSyncExternalStore(subscribe, () => shell.canCheckRestoredSpace(project));
  const link = useSyncExternalStore(subscribe, () =>
    project.host ? shell.getState().hostLinks.get(project.host) : undefined,
  );
  const inventory = useSyncExternalStore(subscribe, () =>
    project.host ? shell.inventory?.state(project.host) : undefined,
  );
  useEffect(() => {
    if (eligible && !inventory?.scanning) shell.checkRestoredSpace(project);
    // oxlint-disable-next-line react/exhaustive-effect-dependencies -- a new connection or inventory invalidates the previous desktop observation.
  }, [shell, project, eligible, link, inventory?.view, inventory?.scanning]);
  const count = useSyncExternalStore(subscribe, () => shell.missingSpaceSessions(project)?.length);
  if (count === undefined || project.origin.kind !== "herdr") return null;
  return (
    <section
      aria-label={`Restore ${project.name}`}
      className="flex shrink-0 flex-wrap items-center gap-2 border-b border-line px-3 py-2 text-sm"
    >
      <p className="mr-auto">
        <strong>
          Herdr space {project.origin.space} for {project.name} no longer exists.
        </strong>
      </p>
      <Button size="sm" onClick={() => shell.freshTerminalForMissingSpace(project)}>
        Open with fresh terminals
      </Button>
      {count > 0 && (
        <Button size="sm" onClick={() => shell.reopenMissingSpaceTmux(project)}>
          Reopen tmux tabs ({count})
        </Button>
      )}
      <Button
        size="sm"
        disabled={!shell.canForgetRecent}
        {...(!shell.canForgetRecent
          ? { reason: "Recent projects are unavailable in this window" }
          : {})}
        onClick={() => void shell.forgetMissingSpace(project)}
      >
        Remove from recent
      </Button>
      <Button size="sm" variant="ghost" onClick={() => shell.dismissMissingSpace(project)}>
        Dismiss
      </Button>
    </section>
  );
}
