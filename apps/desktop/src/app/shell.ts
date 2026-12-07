// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { AutomaticInput } from "@/features/terminal/auto-input.ts";
import { filePagerCommand } from "./file-pager.ts";
import { agentsClient, tauriAgents, type AgentsClient, type AgentStartView } from "@/ipc/index.ts";
import { notifyGitRefresh } from "@/ipc/git-refresh.ts";
import { type Keymap, type Platform, detectPlatform } from "@/features/keymap/keymap.ts";
import type { MenuAnchor } from "@/design/Menu.tsx";
import { loadKeymap } from "@/features/keymap/editing.ts";
import { ringBell } from "@/features/terminal/bell.ts";
import { connectionOf, linkReason, liveState } from "@/features/hosts/host-status.ts";
import { RestoreFolderError, TerminalController } from "@/features/terminal/controller.ts";
import type { RecordedCommand } from "@/features/terminal/recorder.ts";
import { ZmodemHub } from "@/features/terminal/zmodem.ts";
import type { ZmodemClient } from "@/ipc/zmodem.ts";
import {
  suggestibleShell,
  type HistorySuggestionSource,
} from "@/features/complete/history-suggestion.ts";
import { environmentSummary } from "./preflight-summary.ts";
import type { RendererPreference } from "@/features/terminal/renderer.ts";
import { Broadcast, typedByUser } from "@/features/workspace/broadcast.ts";
import { WorkspaceSaver, templateOf, workspaceSpecOf } from "@/features/workspace/persist.ts";
import {
  type ClosingPane,
  type CloseImpact,
  closeImpact,
  isLive,
} from "@/features/workspace/close-tab.ts";
import { TabNames } from "@/features/workspace/tab-names.ts";
import {
  type Direction,
  type PaneId,
  minSpan,
  paneIds,
  splitPane as splitLayout,
} from "@/features/workspace/layout.ts";
import {
  HOME_PROJECT,
  HOME_TERMINAL,
  MAX_PANES,
  MAX_PANES_PER_TAB,
  type Opened,
  type Placement,
  type Tab,
  Workspace,
} from "@/features/workspace/workspace.ts";
import { type HostSessions, type LiveSnapshot, snapshotOf } from "@/features/hosts/host-axes.ts";
import type { AddHostMode } from "@/features/hosts/add-host.ts";
import { THIS_COMPUTER } from "@/features/hosts/host-nodes.ts";
import { indexTree, revealOf } from "@/features/hosts/host-tree.ts";
import { HostsStore, messageOf } from "@/features/hosts/hosts-store.ts";
import { InventoryStore } from "@/features/hosts/inventory-store.ts";
import { AvatarStore } from "@/features/hosts/avatar-store.ts";
import { ProjectsStore } from "@/features/hosts/projects-store.ts";
import { TreeState } from "@/features/hosts/tree-state.ts";
import {
  DEFAULT_SIDEBAR,
  type SidebarForm,
  type SidebarLayout,
  clampWidth,
  sanitize,
} from "@/features/sidebar/sidebar-layout.ts";
import { VaultStore } from "@/features/vault/vault-store.ts";
import { SyncStore } from "@/features/sync/sync-store.ts";
import { UpdatesStore } from "@/features/updates/updates-store.ts";
import { ForwardsStore } from "@/features/forwards/forwards-store.ts";
import { FilesStore } from "@/features/files/files-store.ts";
import { SnippetsStore } from "@/features/snippets/snippets-store.ts";
import { TriggersStore } from "@/features/triggers/triggers-store.ts";
import { type Capture, CapturesStore, SendLimiter } from "@/features/triggers/captures-store.ts";
import type { FiredBatch, TriggerSource } from "@/features/terminal/trigger-watcher.ts";
import { visibleText } from "@/features/terminal/visible-text.ts";
import type { HighlightSource } from "@/features/terminal/highlighter.ts";
import type {
  AnswerSpec,
  ConnectionView,
  FilesClient,
  ForwardsClient,
  HistoryClient,
  HostView,
  HostLinkClient,
  SessionInventoryClient,
  HostsClient,
  LayoutClient,
  LifecycleClient,
  LifecycleStatus,
  LinkOpener,
  LinkView,
  LoadedWorkspaceView,
  LocalShellView,
  PaneLaunchSpec,
  PaneTreeSpec,
  ProjectView,
  ProjectsClient,
  PromptKind,
  RecentsClient,
  InstallClient,
  HostDependenciesClient,
  PreflightClient,
  SessionClient,
  SessionSpec,
  RecordingsClient,
  SerialClient,
  SerialSpec,
  SnippetsClient,
  SyncClient,
  MigrationNoticeClient,
  PromptHandler,
  RuntimeClient,
  SessionKeyView,
  TriggersClient,
  UpdatesClient,
  WorkspacesClient,
  FiredView,
  ClipboardGateClient,
  TextClipboard,
  VaultClient,
  SettingsClient,
  AgentInputGuardView,
} from "@/ipc/index.ts";
import { SessionCommandError } from "@/ipc/index.ts";

import { type FrameMode, INSPECTOR_WIDTH, clampInspector } from "./frame.ts";
import { CommandRegistry, registerCommands } from "./commands.ts";
import { LatestSave } from "./latest-save.ts";
import { LegacyBridge } from "./legacy-bridge.ts";
import { MigrationNoticeStore } from "./migration-notice-store.ts";
import { RuntimeTabs } from "./runtime-tabs.ts";
import { SettingsHub } from "@/features/settings-dialog/hub.ts";
import {
  type EffectiveCloseBehavior,
  type MinimizeBehavior,
  effectiveCloseBehavior,
  effectiveMinimizeBehavior,
} from "@/features/settings-dialog/readers.ts";
import {
  type LastConfirmedRuntime,
  type QuitImpact,
  type QuitTransfersState,
  computeQuitImpact,
} from "@/features/lifecycle/quit-impact.ts";
import { StartStore } from "@/features/start/start-store.ts";

/** How long keys typed after a line wait for a prompt to show. */
const HOLD_MS = 500;
/** Characters of a fired line the app's notice shows. */
const NOTICE_CHARS = 160;
/** Enter, Ctrl+C, or Ctrl+D: the end of a secret typed at a prompt. */
// oxlint-disable-next-line no-control-regex -- these keys are controls
const ENDS_SECRET = /[\r\n\u0003\u0004]/u;

/**
 * Where a typed key may be mirrored, fixed when the key arrives: a key held
 * past a restore or a broadcast change still goes only where it could go
 * when it was typed.
 */
interface Route {
  /** The panes the key may reach: none while a maximised tab pauses broadcast. */
  readonly peers: ReadonlyMap<
    PaneId,
    { session: number | undefined; membership: number | undefined }
  >;
  readonly sourceMembership: number | undefined;
  readonly sourceSession: number | undefined;
  readonly sourceAdmission?: Promise<boolean>;
  readonly acceptance?: boolean;
  /** The source's output parsed when a completion was accepted: its line. */
  readonly sourceSeen?: number;
}

/** A key held after a line went out, with the route it had when typed. */
interface HeldKey {
  readonly data: string;
  readonly route: Route;
}

/**
 * The webview key an older build kept "sidebar hidden" in, read through
 * the settings as `layout.sidebarOpen`. Only a device with no saved sidebar
 * reads it, once: a hidden sidebar becomes the rail.
 */
const LEGACY_SIDEBAR_KEY = "tauminus.sidebar";

export type PaletteScope = "all" | "projects";

/** Explicit user answer to the close-tab / close-pane dialog. */
export type CloseChoice = "cancel" | "detach" | "end" | "close";

export interface ClosePrompt {
  readonly prompt: PromptKind;
  readonly answer: (answer: AnswerSpec) => void;
}

export type WorkspaceAction = "save" | "open" | "delete" | "retained";

interface ShellState {
  /**
   * Host tools, at `host` or This computer. `edit` opens the host's edit
   * form; `group` opens the group form, a group's id or `null` for a new one.
   */
  hostTools?:
    | { host: string | null; edit: boolean; group?: string | null; section?: "Tunnels" }
    | undefined;
  workspaceAction?: WorkspaceAction | undefined;
  restorePath?: { project: ProjectView; pane: PaneId } | undefined;
  paletteOpen: boolean;
  paletteScope: PaletteScope;
  tabLauncher: TabLauncher | undefined;
  /** The sidebar's form and the tree's width, saved per device in `state.db`. */
  sidebar: SidebarLayout;
  /** The Inspector's width, saved per device in `state.db`. */
  inspectorWidth: number;
  /** The layout the frame is in; a narrow window shows the rail and the tree as a sheet. */
  frameMode: FrameMode;
  /** Whether the narrow window's tree sheet is open. Never saved. */
  navSheet: boolean;
  /**
   * Add host was chosen where the tree is not shown, such as on the rail:
   * the tree shows until its editor closes. Never saved.
   */
  addingHost: boolean;
  /** The mode that Add host opens in, as `addHost` asked. Never saved. */
  addHostMode: AddHostMode;
  /**
   * Bumped when the tree should take the keyboard as it shows, such as
   * after Pin on a rail flyout whose button went away. Never saved.
   */
  treeFocus: number;
  /**
   * The project picked in the host tree that has no tab to show; unset,
   * the active tab's project is the selected one. Never saved.
   */
  pickedProject: string | undefined;
  /**
   * The saved host whose tabs with no project all closed, so its strip
   * stays empty and New tab connects to it. `label` is the host's name as
   * its panes knew it. Never saved.
   */
  pickedHost: { readonly id: string; readonly label: string | undefined } | undefined;
  /**
   * The tab, or the one pane of it, whose close waits for the user's
   * answer, with what it would end.
   */
  closing:
    | {
        readonly tabId: string;
        readonly paneId?: PaneId;
        readonly impact: CloseImpact;
        readonly endPanes: readonly PaneId[];
        /** True while End process asks the host to stop the session. */
        readonly ending?: boolean;
        /** SSH host-key or authentication prompt raised while ending. */
        readonly prompt?: ClosePrompt;
      }
    | undefined;
  /** The tab whose focused pane fills the work area; its layout is kept. */
  maximized: string | undefined;
  /** The tab whose Session info shows. */
  sessionInfo: string | undefined;
  /**
   * The key bindings in effect: the defaults with the overrides saved in
   * the settings store. A new object after each change, so a view that
   * shows a key reads it again.
   */
  keymap: Keymap;
  /** Whether the Quit confirmation overlay is open. */
  quitDialogOpen: boolean;
  /** Whether the OS window is maximized. */
  windowMaximized: boolean;
  /** System tray availability reported by the backend. */
  lifecycleStatus: LifecycleStatus;
  /** Effective Close button behaviour in effect right now. */
  closeBehavior: EffectiveCloseBehavior;
  /** Effective Minimize button behaviour in effect right now. */
  minimizeBehavior: MinimizeBehavior;
  /** Latest host link statuses by host id, for the Quit impact list. */
  hostLinks: ReadonlyMap<string, LinkView>;
  /** Last confirmed persistent runtime per host, kept so offline Herdr/tmux hosts show last seen. */
  lastConfirmedRuntimes: ReadonlyMap<string, LastConfirmedRuntime>;
  /**
   * Each host's last live connection snapshot, kept after a disconnect so
   * Host tools can say what was last seen and how old it is.
   */
  lastLive: ReadonlyMap<string, LiveSnapshot>;
  /** Current transfer lookup state while the Quit dialog is open. */
  quitTransfers: QuitTransfersState;
}

/**
 * Where the host tree lists a tab: a host and a project there, or no
 * project. `hostLabel` is the host's name as the tab's panes know it, for
 * a host the hosts store does not list.
 */
export interface TabPlace {
  readonly host: string | null;
  readonly project: string | null;
  readonly hostLabel?: string;
}

/** Where New tab opens, as the launcher's head shows it (spec 7.2). */
export interface LaunchPlace {
  /** The host's name: This computer, or a saved host's label. */
  readonly host: string;
  /** The saved host; null for This computer. */
  readonly hostId: string | null;
  /** The folder a terminal opens in; undefined for a host's tabs with no project. */
  readonly path: string | undefined;
  /** Why nothing opens there, such as "web is deleted"; undefined when it can. */
  readonly unavailable: string | undefined;
}

export interface TabLauncher {
  readonly at: MenuAnchor;
  readonly target: NewTabTarget;
  readonly menuId: string | undefined;
  readonly fromStrip: boolean;
}

/** The system This computer runs, for its mark in the host tree. */
export type LocalOs = "macOS" | "Windows" | "Linux";

/**
 * The app outside React: the workspace and its terminals, the stores, the
 * keymap, and UI state that shortcuts change. Every action, whether from a
 * key, the palette, the menu or a button, runs through `commands`.
 */
export class AppShell {
  /** Every command, keyed by id; see `commands.ts`. */
  readonly commands = new CommandRegistry();
  /** The old dialogs, until M9-12. */
  readonly legacy: LegacyBridge;
  readonly workspace: Workspace<TerminalController, SessionSpec>;
  /** What each tab is called in the strip and the host tree. */
  readonly tabNames: TabNames<TerminalController, SessionSpec>;
  readonly hosts: HostsStore;
  readonly hostLinks: HostLinkClient | undefined;
  readonly lifecycle: LifecycleClient | undefined;
  /** The tmux sessions of each saved host, and the scans that read them. */
  readonly inventory: InventoryStore | undefined;
  /** The projects the host tree shows. */
  readonly projects: ProjectsStore;
  /** Each project row's forge mark and GitHub owner avatar. */
  readonly avatars: AvatarStore;
  /** Which branches of the host tree are open on this device. */
  readonly tree: TreeState;
  readonly localOs: LocalOs;
  /** The tab each project showed last, keyed by host and project. */
  readonly #lastTab = new Map<string, string>();
  /** The last `hostSessions` answer per host and protocol, returned again while the counts hold. O(H). */
  readonly #sessionsSeen = new Map<string, HostSessions>();
  readonly vault: VaultStore;
  /** Sync with other devices, when this window has a backend for it. */
  readonly sync: SyncStore | undefined;
  /** A connect waiting for the user to review a synced host. */
  #afterReview: { retry: () => void; host: string | undefined } | undefined;
  /** Files on hosts, when this window has a backend for them. */
  readonly files: FilesClient | undefined;
  /** Port forwarding, when this window has a backend for it. */
  readonly forwards: ForwardsStore | undefined;
  /** Saved snippets, when this window has a backend for them. */
  readonly snippets: SnippetsStore | undefined;
  /** Highlight sets, when this window has a backend for them. */
  readonly triggers: TriggersStore | undefined;
  /** Lines capture rules kept. */
  readonly captures = new CapturesStore();
  readonly updates: UpdatesStore | undefined;
  /** The notice for settings this build dropped, until it is dismissed. */
  readonly migration: MigrationNoticeStore | undefined;
  /** The Settings dialog's controller, and the settings the shell reads. */
  readonly settings: SettingsHub;
  readonly #sends = new SendLimiter();
  readonly #notices = new SendLimiter(5000, Number.POSITIVE_INFINITY, false);
  /** As the backend limits system notifications, so most calls are not made. */
  readonly #systemNotices = new SendLimiter(30_000, Number.POSITIVE_INFINITY, false);
  /** The panes that type together. */
  readonly broadcast = new Broadcast(
    (pane) => this.workspace.terminal(pane)?.invalidateInput(),
    (error) => this.hosts.notify(`Broadcast selection could not be updated: ${messageOf(error)}`),
  );
  readonly automaticInput: AutomaticInput;
  /** Stops saving the open tabs, once restoring started it. */
  #workspaceClient: WorkspacesClient | undefined;
  #drainWorkspace: (() => Promise<void>) | undefined;
  #stopSaving: (() => void) | undefined;
  /** Tells the saver that what is kept of a pane changed by itself. */
  #specChanged: (() => void) | undefined;
  /** Cancels an active SSH prompt raised by End process if the tab closes or disposes. */
  #cancelClosePrompt: (() => void) | undefined;
  /** The saved workspace held for Restore session, and the tab launch opened instead. */
  #heldWorkspace: HeldWorkspace | undefined;
  /** What launch did with the saved workspace, for Start and the first-launch hint. */
  readonly start = new StartStore();
  /** Serial ports, when this window can reach them. */
  readonly serial: SerialClient | undefined;
  /** Session recordings, when this window keeps them. */
  readonly recordings: RecordingsClient | undefined;
  /** Files hosts send with `sz`, for every pane. */
  readonly zmodem: ZmodemHub | undefined;
  /** Attached persistent sessions, when this window can reach them. */
  readonly runtime: RuntimeClient | undefined;
  /** The tabs of persistent sessions: one live tab per key, and the window bars. */
  readonly runtimeTabs: RuntimeTabs;
  /**
   * What New terminal makes on a host. No setting stores a host's default
   * runtime yet (spec 22.2, a host-scope setting), so a window without a
   * resolver opens a plain terminal. `tmux` makes a detached session and
   * attaches it.
   */
  readonly #defaultRuntime: (hostId: string) => "plain" | "tmux";
  /** Settles once a host pane's session is up and its startup snippets typed. */
  readonly #ready = new WeakMap<
    TerminalController,
    {
      promise: Promise<number | undefined>;
    }
  >();
  /** When each kind of skipped-input notice was last shown, so each shows at most every 2 s. */
  readonly #heldBackAt = new Map<string, number>();
  /**
   * Panes where the user is typing a secret, with the screen row it is typed
   * on. It ends at Enter, Ctrl+C or Ctrl+D, or once the cursor leaves that row:
   * a `*` echo stays on the prompt's row, a timed-out prompt or a new shell
   * prompt does not.
   */
  readonly #secret = new Map<PaneId, number>();
  /** A prompt can appear and disappear while a native gate check is in flight. */
  readonly #authRevision = new WeakMap<TerminalController, number>();
  /**
   * Keys held after a line went out, with whether the source showed an
   * authentication prompt at any moment while they were held.
   */
  readonly #held = new Map<
    PaneId,
    {
      keys: HeldKey[];
      timer: ReturnType<typeof setTimeout>;
      secret: boolean;
      stop: () => void;
    }
  >();
  /** False from each start of a host pane's session until its startup snippets are typed. */
  readonly #startupTyped = new WeakMap<TerminalController, boolean>();
  /** A connect waiting for the vault to unlock. */
  #afterUnlock: (() => void) | undefined;
  readonly #projects: ProjectsClient | undefined;
  readonly #sessions: SessionClient;
  readonly #recents: RecentsClient | undefined;
  readonly preflight: PreflightClient | undefined;
  readonly agents: () => Promise<AgentsClient>;
  readonly dependencies: HostDependenciesClient | undefined;
  readonly installs: InstallClient | undefined;
  readonly platform: Platform;
  readonly #listeners = new Set<() => void>();
  #state: ShellState;

  constructor(options: {
    gateInput?: AgentsClient["gateInput"];
    agents?: () => Promise<AgentsClient>;
    preflight?: PreflightClient | undefined;
    dependencies?: HostDependenciesClient | undefined;
    installs?: InstallClient | undefined;
    sessions: SessionClient;
    hosts: HostsClient;
    hostLinks?: HostLinkClient;
    /** The session inventory; without it the host tree scans nothing. */
    inventory?: SessionInventoryClient;
    vault: VaultClient;
    links?: LinkOpener;
    userAgent: string;
    storage: Storage | undefined;
    root: HTMLElement;
    clipboard: TextClipboard | undefined;
    /** Backend-enforced OSC 52 clipboard policy gate. */
    clipboardGate?: ClipboardGateClient | undefined;
    /** Where commands are recorded; none keeps no history. */
    history?: HistoryClient;
    /** The projects; without them a new local terminal takes its tab's project as it is. */
    projects?: ProjectsClient;
    /** The device layout; without it the host tree's open branches are not kept. */
    layout?: LayoutClient;
    /** Window lifecycle and system tray; without it Close/Quit run in-page only. */
    lifecycle?: LifecycleClient;
    forwards?: ForwardsClient;
    files?: FilesClient;
    snippets?: SnippetsClient;
    sync?: SyncClient;
    triggers?: TriggersClient;
    serial?: SerialClient;
    recordings?: RecordingsClient;
    runtime?: RuntimeClient;
    /** The notice for settings this build dropped, shown once at start. */
    migrationNotice?: MigrationNoticeClient;
    /** What New terminal makes on a host; plain when absent. */
    defaultRuntime?: (hostId: string) => "plain" | "tmux";
    zmodem?: ZmodemClient;
    renderer?: RendererPreference;
    /** New versions; none never looks. */
    updates?: UpdatesClient;
    /** The settings store; without it Settings is unavailable and the appearance stays as it is. */
    settings?: SettingsClient;
    /** The recent projects; without them Start lists none and nothing is noted. */
    recents?: RecentsClient;
  }) {
    this.automaticInput = new AutomaticInput(options.gateInput ?? tauriAgents.gateInput);
    this.platform = detectPlatform(options.userAgent);
    this.#layout = options.layout;
    this.#clipboard = options.clipboard;
    this.#history = options.history;
    this.#projects = options.projects;
    this.#sessions = options.sessions;
    this.#recents = options.recents;
    this.preflight = options.preflight;
    this.agents = options.agents ?? agentsClient;
    this.dependencies = options.dependencies;
    this.installs = options.installs;
    this.hosts = new HostsStore(options.hosts);
    this.hostLinks = options.hostLinks;
    this.lifecycle = options.lifecycle;
    this.inventory = options.inventory
      ? new InventoryStore(options.inventory, options.hostLinks, (message) =>
          this.hosts.notify(message),
        )
      : undefined;
    this.projects = new ProjectsStore(options.projects);
    this.avatars = new AvatarStore(options.projects);
    // Each list the backend sends drops the avatars of projects and paths
    // it no longer has. A list that failed shows Home only and keeps them.
    this.projects.subscribe(() => {
      const { status, projects } = this.projects.getSnapshot();
      if (status === "ready") this.avatars.retain(projects);
    });
    this.tree = new TreeState(options.layout, (message) => this.hosts.notify(message));
    this.localOs = localOsOf(options.userAgent);
    this.vault = new VaultStore(options.vault, undefined, options.storage);
    this.files = options.files;
    this.forwards = options.forwards
      ? new ForwardsStore(options.forwards, (retry) => this.unlockVaultThen(retry))
      : undefined;
    this.snippets = options.snippets ? new SnippetsStore(options.snippets) : undefined;
    // A sync may have brought other devices' hosts, projects and snippets.
    this.sync = options.sync
      ? new SyncStore(options.sync, () => {
          void this.hosts.load();
          void this.projects.load();
          void this.snippets?.load();
        })
      : undefined;
    this.triggers = options.triggers
      ? new TriggersStore(options.triggers, () => this.#refreshHighlights())
      : undefined;
    // A host or group may name other sets now.
    let hostsSeen = this.hosts.getSnapshot().view;
    this.hosts.subscribe(() => {
      const { view } = this.hosts.getSnapshot();
      if (view === hostsSeen) return;
      hostsSeen = view;
      this.#refreshHighlights();
      // A reload of the host file may have found settings this build drops.
      void this.migration?.load();
    });
    this.updates = options.updates ? new UpdatesStore(options.updates, options.storage) : undefined;
    void this.updates?.loadVersion();
    this.serial = options.serial;
    this.recordings = options.recordings;
    this.zmodem = options.zmodem ? new ZmodemHub(options.zmodem) : undefined;
    this.runtime = options.runtime;
    this.#defaultRuntime = options.defaultRuntime ?? (() => "plain");
    this.#state = {
      paletteOpen: false,
      paletteScope: "all",
      tabLauncher: undefined,
      sidebar: legacySidebar(options.storage),
      inspectorWidth: INSPECTOR_WIDTH,
      frameMode: "wide",
      navSheet: false,
      addingHost: false,
      addHostMode: "create",
      treeFocus: 0,
      pickedProject: undefined,
      pickedHost: undefined,
      closing: undefined,
      maximized: undefined,
      sessionInfo: undefined,
      // The defaults until the settings store is read.
      keymap: loadKeymap(undefined, this.platform).keymap,
      quitDialogOpen: false,
      windowMaximized: false,
      lifecycleStatus: { trayAvailable: true, linuxTrayFallback: false, maximized: false },
      closeBehavior: "tray",
      minimizeBehavior: "taskbar",
      hostLinks: new Map(),
      lastConfirmedRuntimes: new Map(),
      lastLive: new Map(),
      quitTransfers: { kind: "ready", transfers: [] },
    };
    this.settings = new SettingsHub(
      options.settings,
      options.root,
      () => {
        this.workspace.forEachTerminal((terminal) => terminal.refreshTheme());
        this.avatars.setEnabled(this.settings.showAvatars);
        this.#syncWindowBehaviors();
      },
      (text) => this.#takeKeymap(text),
    );
    if (options.lifecycle) {
      this.#stopLifecycle = options.lifecycle.watch((event) => {
        if (event.kind === "quitRequested") {
          this.openQuitDialog();
        } else if (event.kind === "maximizedChanged") {
          if (this.#state.windowMaximized !== event.maximized) {
            this.#set({
              ...this.#state,
              windowMaximized: event.maximized,
              lifecycleStatus: {
                ...this.#state.lifecycleStatus,
                maximized: event.maximized,
              },
            });
          }
        } else if (event.kind === "trayAvailabilityChanged") {
          this.#applyTrayAvailability(event.trayAvailable, event.linuxTrayFallback);
        }
      });
      void options.lifecycle.status().then(
        (status) => this.#applyLifecycleStatus(status),
        (error: unknown) => console.warn("lifecycle status failed", error),
      );
    }
    this.#syncHostLinks();
    this.hosts.subscribe(() => {
      this.#syncHostLinks();
    });
    this.legacy = new LegacyBridge(() => this.focusActivePane());
    this.legacy.whenClosed("sync", () => {
      this.#afterReview = undefined;
    });
    this.legacy.whenClosed("vault", () => {
      this.#afterUnlock = undefined;
    });
    // Loaded at start and kept current by each change; a failed load retries.
    this.legacy.whenOpened("snippets", () => {
      if (!this.snippets?.getSnapshot().loaded) void this.snippets?.load();
    });
    this.legacy.whenOpened("triggers", () => {
      if (!this.triggers?.getSnapshot().loaded) void this.triggers?.load();
    });
    // Under "system" the OS can switch light and dark at any time; the
    // terminals re-read their colors then, as they do for a chosen theme.
    const scheme = options.root.ownerDocument.defaultView?.matchMedia?.(
      "(prefers-color-scheme: dark)",
    );
    if (scheme) {
      const onScheme = () => {
        if (this.settings.theme === "system") {
          this.workspace.forEachTerminal((terminal) => terminal.refreshTheme());
        }
      };
      scheme.addEventListener("change", onScheme);
      this.#stopScheme = () => scheme.removeEventListener("change", onScheme);
    }

    this.workspace = new Workspace<TerminalController, SessionSpec>(
      (paneId, spec) => {
        const links = options.links;
        const saved =
          spec?.kind === "host" ||
          spec?.kind === "runtime" ||
          spec?.kind === "runtime-new" ||
          spec?.kind === "unavailable"
            ? sessionHost(spec)
            : undefined;
        // Set once the controller exists: triggers fire only after output.
        let created: TerminalController | undefined;
        const restoredProject =
          (spec?.kind === "host" || spec?.kind === "local") &&
          (this.#openingSaved || spec.folder !== undefined)
            ? spec.project
            : undefined;
        const chooseProjectFolder =
          restoredProject && restoredProject !== HOME_PROJECT && options.projects
            ? () => {
                const project = this.projects
                  .getSnapshot()
                  .projects.find((p) => p.id === restoredProject);
                if (project) this.#set({ ...this.#state, restorePath: { project, pane: paneId } });
                else this.hosts.notify("The saved project is unavailable.");
              }
            : undefined;
        const controller = new TerminalController(options.sessions, {
          restoredLocal: this.#openingSaved && spec?.kind === "local",
          ...(chooseProjectFolder ? { chooseFolder: chooseProjectFolder } : {}),
          ...((spec?.kind === "host" && (spec.folder !== undefined || spec.restoreProjectFolder)) ||
          (spec?.kind === "local" && spec.folder !== undefined && !chooseProjectFolder)
            ? {
                changeSavedFolder: (folder: string) => this.#repairFolder(paneId, folder),
              }
            : {}),
          ...(spec?.kind === "local" &&
          spec.folder === undefined &&
          restoredProject &&
          restoredProject !== HOME_PROJECT &&
          options.projects
            ? {
                checkRestoreFolder: async () => {
                  const checked = await options.projects!.check(restoredProject);
                  checkRestoredProblem(checked.problem);
                },
              }
            : {}),
          suggestions: this.#suggestionsFor(paneId, spec),
          onCommandEnded: () => {
            const owner = this.workspace
              .getSnapshot()
              .tabs.find((tab) => paneIds(tab.root).includes(paneId));
            if (owner) notifyGitRefresh(owner.project, "commandEnded");
          },
          ...(this.hostLinks ? { hostLinks: this.hostLinks } : {}),
          ...(saved && {
            openFresh: () => {
              const host = this.hosts
                .getSnapshot()
                .view.hosts.find((current) => current.id === saved.id);
              const fresh = host && plainSshSpec(host);
              if (fresh) {
                const tab = this.workspace
                  .getSnapshot()
                  .tabs.find((candidate) => paneIds(candidate.root).includes(paneId));
                if (tab?.host === saved.id && tab.project !== null) {
                  const placement = {
                    host: saved.id,
                    project: tab.project,
                    kind: "terminal",
                  } as const;
                  this.#opened(
                    this.workspace.newTab(placement, { ...fresh, project: tab.project }),
                  );
                } else {
                  this.connect(fresh);
                }
              } else {
                this.hosts.notify(`${saved.label}: a new SSH terminal is unavailable`);
              }
            },
          }),
          ...(options.renderer ? { renderer: options.renderer } : {}),
          // The Terminal settings for this pane's host, and what they act through.
          config: this.settings.terminalFeed(savedHostId(spec) ?? null),
          copy: (text: string) => this.copyText(text),
          ring: ringBell,
          ...(options.clipboardGate
            ? {
                clipboardGate: options.clipboardGate,
                onClipboardHostAllowed: (hostId, settings) => this.settings.take(settings, hostId),
              }
            : {}),
          ...(spec ? { spec } : {}),
          ...(savedHostId(spec) ? { guard: this.hosts.guardFor(savedHostId(spec) ?? "") } : {}),
          ...(this.#history ? { record: this.#recorderFor(spec) } : {}),
          ...(this.triggers
            ? {
                highlights: this.#highlightsFor(spec),
                triggers: {
                  source: this.#highlightsFor(spec),
                  fired: (batch) => {
                    if (created) this.#onTriggers(paneId, created, spec, batch);
                  },
                },
              }
            : {}),
          mac: this.platform === "mac",
          ...(this.zmodem ? { zmodem: this.zmodem } : {}),
          specChanged: () => this.#specChanged?.(),
          ...(spec?.kind === "runtime"
            ? { mayReattach: () => this.runtimeTabs.mayReattach(paneId) }
            : {}),
          ...(spec?.kind === "runtime" && spec.control !== undefined
            ? {
                reattach: () => this.runtimeTabs.reattach(paneId),
                retryByKey: () => this.runtimeTabs.retryPane(paneId),
              }
            : {}),
          ...((spec?.kind === "runtime" && spec.control === undefined) ||
          spec?.kind === "runtime-new"
            ? {
                runtime: this.runtimeTabs.events(paneId, spec),
                newSession: () => this.#newSessionFrom(paneId, spec),
                rescan: () => void this.inventory?.scan(spec.hostId),
              }
            : {}),
          ...(spec?.kind === "runtime" &&
          spec.key.instance.startsWith("herdr:") &&
          this.runtime?.startHerdr
            ? {
                startHerdr: (ask: PromptHandler) =>
                  this.runtime?.startHerdr?.(spec.hostId, ask) ?? Promise.resolve(),
              }
            : {}),
          ...(links
            ? {
                openLink: (url: string) => {
                  links
                    .open(url)
                    .catch((error: unknown) => console.warn("could not open link", error));
                },
              }
            : {}),
        });
        created = controller;
        if (spec?.kind === "runtime" && spec.control === undefined) {
          this.runtimeTabs.register(paneId, spec);
        }
        controller.setKeyHandler((event) => this.handleKey(event));
        controller.terminal.onWriteParsed(() => {
          if (this.broadcast.has(paneId) && controller.atSecretPrompt) {
            this.#authRevision.set(controller, (this.#authRevision.get(controller) ?? 0) + 1);
            void controller.invalidateInput();
          }
        });
        controller.setInputListener(
          (data) => this.#broadcastFrom(paneId, data),
          (data, valid, deliver, validated) => {
            if (!this.#acceptTarget(paneId, true)) return undefined;
            const { reached, paused } = this.#reachOf(paneId);
            const route = this.#inputRoute(paneId, paused ? [] : reached, true);
            const session = controller.sessionId;
            // The native write refuses it once the line it was accepted on
            // is gone, as `valid` does here.
            const sourceAdmission = this.automaticInput.send(
              controller,
              "Completion",
              deliver,
              () => valid() && this.#acceptTarget(paneId, true),
              false,
              false,
              false,
              undefined,
              session === undefined
                ? []
                : [{ session, epoch: controller.inputEpoch, seen: route.sourceSeen ?? null }],
            );
            // Peers type the suffix only once it reached this pane's shell
            // at the prompt it was accepted for.
            this.#route(paneId, data, { ...route, sourceAdmission: validated });
            return sourceAdmission;
          },
        );
        // A secret typed into a session that went away ends with it: the next
        // session starts at its own prompt.
        controller.subscribe(() => {
          if (controller.getStatus().kind !== "running") this.#forget(paneId);
          this.#surface(paneId);
          if (spec?.kind === "runtime") this.#alreadyOpen(paneId, spec, controller);
        });
        // Not over Telnet: it reports running once TCP connects, and the text
        // would go to the device's login prompt.
        // Restoring the layout must not replay a startup snippet that launches an agent.
        if (
          !this.#openingSaved &&
          (spec?.kind === "host" || spec?.kind === "mosh" || spec?.kind === "runtime-new")
        )
          this.#startupOn(controller, spec.hostId);
        return controller;
      },
      // A strip shows the tabs the host tree lists together (rule T1).
      (tab) => groupKey(this.tabPlace(tab)),
    );
    if (options.layout)
      this.workspace.usePaneRatios(options.layout, (why) =>
        this.hosts.notify(`Pane sizes could not be stored or read: ${why}`),
      );
    this.runtimeTabs = new RuntimeTabs({
      workspace: this.workspace,
      client: this.runtime,
      notify: (message) => this.hosts.notify(message),
      toast: (message) => this.#toast(message),
      folderOf: (tab, hostId) =>
        tab.host === hostId
          ? this.projects
              .getSnapshot()
              .projects.find((p) => p.id === tab.project && p.host === tab.host)?.path
          : undefined,
    });
    this.migration = options.migrationNotice
      ? new MigrationNoticeStore(options.migrationNotice)
      : undefined;
    void this.migration?.load();
    this.tabNames = new TabNames(this.workspace);
    this.workspace.subscribe(() => this.#syncWatched());
    // A closed pane leaves the broadcast. Read from the layout, which
    // changes before the pane is disposed. O(P), P ≤ 64.
    this.workspace.subscribe(() => {
      const open = new Set(this.workspace.getSnapshot().tabs.flatMap((t) => paneIds(t.root)));
      this.broadcast.retain(open);
      for (const pane of this.#secret.keys()) if (!open.has(pane)) this.#secret.delete(pane);
    });
    // The tab each project showed last, and a picked project gives way to
    // the active tab once another tab becomes active. Closing the last tab
    // of a project leaves that project picked, so its strip stays empty
    // instead of showing another project's tabs; closing the last tab a
    // host lists with no project leaves that host picked. O(1) per change.
    let activeSeen: string | undefined;
    let placeSeen: TabPlace | undefined;
    this.workspace.subscribe(() => {
      const active = this.workspace.activeTab;
      if (active?.id === activeSeen) return;
      const left = this.workspace.getSnapshot().tabs.some((t) => t.id === activeSeen)
        ? undefined
        : placeSeen;
      activeSeen = active?.id;
      // Keyed by where the tree lists the tab, as selectProject looks it up.
      const place = active ? this.tabPlace(active) : undefined;
      placeSeen = place;
      if (active && place && place.project !== null) {
        this.#lastTab.set(placeKey(place.host, place.project), active.id);
      }
      const picked = active === undefined ? (left?.project ?? undefined) : undefined;
      const host =
        active === undefined && left?.project === null && left.host !== null
          ? { id: left.host, label: left.hostLabel }
          : undefined;
      if (this.#state.pickedProject !== picked || this.#state.pickedHost?.id !== host?.id) {
        this.#set({ ...this.#state, pickedProject: picked, pickedHost: host });
      }
    });
    // A maximised pane, a close question or Session info ends with its tab,
    // and a pane's close question with its pane; a maximised tab left with
    // one pane shows it as it is, and one whose focus moved to another pane
    // shows all its panes again. O(t + p) per change.
    this.workspace.subscribe(() => {
      const { closing, maximized, sessionInfo } = this.#state;
      const tabOf = (id: string | undefined) =>
        id === undefined ? undefined : this.workspace.getSnapshot().tabs.find((t) => t.id === id);
      const max = tabOf(maximized);
      const asked = closing && tabOf(closing.tabId);
      const next = {
        closing:
          asked && (closing.paneId === undefined || paneIds(asked.root).includes(closing.paneId))
            ? closing
            : undefined,
        maximized:
          max && max.root.kind === "split" && max.focused === this.#maximizedPane
            ? maximized
            : undefined,
        sessionInfo: tabOf(sessionInfo) ? sessionInfo : undefined,
      };
      if (
        next.closing !== closing ||
        next.maximized !== maximized ||
        next.sessionInfo !== sessionInfo
      ) {
        if (closing && !next.closing) this.#cancelClosePrompt?.();
        this.#set({ ...this.#state, ...next });
      }
    });
    // Start gives way to the work it led to: another active tab, or a
    // picked project or host. The project shown is noted as recent.
    // O(1) per change, and O(P) to place a newly active tab.
    let startTab = this.workspace.getSnapshot().activeTabId;
    this.workspace.subscribe(() => {
      const active = this.workspace.activeTab;
      if (active?.id === startTab) return;
      startTab = active?.id;
      if (!this.#keepStart) this.closeStart();
      const project = active ? this.tabPlace(active).project : null;
      if (project !== null && !this.#openingSaved) this.#noteRecent(project);
    });
    let startPicked = [this.#state.pickedProject, this.#state.pickedHost?.id];
    this.subscribe(() => {
      const picked = [this.#state.pickedProject, this.#state.pickedHost?.id];
      if (picked[0] === startPicked[0] && picked[1] === startPicked[1]) return;
      startPicked = picked;
      if ((picked[0] !== undefined || picked[1] !== undefined) && !this.#keepStart) {
        this.closeStart();
      }
    });
    registerCommands(this);
  }

  /**
   * Shows Start in place of the sidebar and the work area, and reads the
   * recent projects again. The tabs stay open behind it.
   */
  openStart(): void {
    if (this.start.getSnapshot().open) return;
    if (this.#state.navSheet) this.#set({ ...this.#state, navSheet: false });
    this.start.setOpen(true);
    void this.#readRecents();
  }

  /** Puts Start away and, with `focus`, hands the keyboard to the active pane. */
  closeStart(focus = true): void {
    if (!this.start.getSnapshot().open) return;
    this.start.setOpen(false);
    if (focus) this.focusActivePane();
  }

  async #readRecents(): Promise<void> {
    const client = this.#recents;
    if (!client) {
      this.start.setRecents({ kind: "ready", ids: [] });
      return;
    }
    try {
      // A project noted a moment ago is still on its way to state.db: read
      // after it, so Start lists it first and not the list from before.
      await Promise.allSettled(this.#recentWrites);
      this.start.setRecents({ kind: "ready", ids: await client.projects() });
    } catch (error) {
      this.start.setRecents({ kind: "failed", message: messageOf(error) });
    }
  }

  /** Saved tabs are opening; each one turns active, which is not a use. */
  #openingSaved = false;
  /** The project noted last, so showing it again writes nothing. */
  #notedRecent: string | undefined;

  /** Puts a project first among the recent ones. Home is not noted. */
  #noteRecent(project: string): void {
    if (!this.#recents || project === HOME_PROJECT || project === this.#notedRecent) return;
    this.#notedRecent = project;
    const write = this.#recents
      .noteProject(project)
      .catch((error: unknown) => {
        // Shown next time it is noted; Start lists what was kept.
        if (this.#notedRecent === project) this.#notedRecent = undefined;
        console.warn("could not note a recent project", error);
      })
      .finally(() => this.#recentWrites.delete(write));
    this.#recentWrites.add(write);
  }

  /** Notes on their way to state.db; a read of the recents waits for them. */
  readonly #recentWrites = new Set<Promise<void>>();

  /** Only tabs in the saved workspace can supply session identities for recovery. */
  readonly #restoredProjects = new Map<
    string,
    { host: string | null; tmux: Map<string, { key: SessionKeyView; witness: number }> }
  >();
  readonly #dismissedSpaces = new Set<string>();

  canCheckRestoredSpace(project: ProjectView): boolean {
    if (
      !this.inventory ||
      !project.host ||
      project.origin.kind !== "herdr" ||
      this.#dismissedSpaces.has(project.id) ||
      this.#restoredProjects.get(project.id)?.host !== project.host
    )
      return false;
    const link = this.#state.hostLinks.get(project.host);
    // A cold link reads as connecting: the check opens it.
    const connection = connectionOf(link)?.kind;
    return !this.hostLinks || connection === "connected" || connection === "connecting";
  }

  checkRestoredSpace(project: ProjectView): void {
    if (project.host && this.canCheckRestoredSpace(project))
      void this.inventory?.checkRestoredSpaces(project.host);
  }

  missingSpaceSessions(
    project: ProjectView,
  ): readonly { key: SessionKeyView; witness: number }[] | undefined {
    if (!this.canCheckRestoredSpace(project) || !project.host || project.origin.kind !== "herdr")
      return undefined;
    const saved = this.#restoredProjects.get(project.id);
    const space = project.origin.space;
    const view = this.inventory?.inventoryForMissingSpace(project.host, space);
    if (
      !saved ||
      !view ||
      view.skipped !== 0 ||
      view.sessions.some((s) => s.runtime === "herdr" && s.space === space)
    )
      return undefined;
    if (!view.runtimes.some((r) => r.kind === "tmux" && r.state === "running")) return [];
    return view.sessions.flatMap((session) => {
      if (session.runtime !== "tmux" || session.witness === null) return [];
      const kept = saved.tmux.get(JSON.stringify([session.instance, session.id]));
      return kept?.witness === session.witness ? [kept] : [];
    });
  }

  dismissMissingSpace(project: ProjectView): void {
    this.#dismissedSpaces.add(project.id);
    this.#set({ ...this.#state });
  }

  get canForgetRecent(): boolean {
    return this.#recents !== undefined;
  }

  freshTerminalForMissingSpace(project: ProjectView): void {
    if (this.missingSpaceSessions(project) && this.newTerminalIn(project).ok)
      this.dismissMissingSpace(project);
  }

  reopenMissingSpaceTmux(project: ProjectView): void {
    const sessions = this.missingSpaceSessions(project);
    if (!project.host || !sessions?.length) return;
    const placement: Placement = { host: project.host, project: project.id, kind: "terminal" };
    let allOpened = true;
    for (const { key, witness } of sessions) {
      if (!this.attachRuntimeSession(project.host, key, witness, placement).ok) allOpened = false;
    }
    if (allOpened) this.dismissMissingSpace(project);
  }

  async forgetMissingSpace(project: ProjectView): Promise<void> {
    if (!this.#recents || !this.missingSpaceSessions(project)) return;
    try {
      await Promise.allSettled(this.#recentWrites);
      await this.#recents.forgetProject(project.id);
      this.dismissMissingSpace(project);
      await this.#readRecents();
    } catch (error) {
      this.hosts.notify(
        `Could not remove ${project.name} from recent projects: ${messageOf(error)}`,
      );
    }
  }

  readonly #layout: LayoutClient | undefined;
  /** The user changed the sidebar, so a load that finishes later keeps the change. */
  #sidebarTouched = false;
  /** Writes the sidebar one save at a time; a failed save is written again. */
  readonly #sidebarSave = new LatestSave<SidebarLayout>(
    async (sidebar) => {
      await this.#layout?.saveSidebar({ form: sidebar.form, width: sidebar.width });
    },
    (error) => this.hosts.notify(`The sidebar layout could not be saved: ${messageOf(error)}`),
  );
  /** As for the sidebar: a change the user made wins over a late load, and saves run one at a time. */
  #inspectorTouched = false;
  readonly #inspectorSave = new LatestSave<number>(
    async (width) => {
      await this.#layout?.saveInspector({ width });
    },
    (error) => this.hosts.notify(`The Inspector layout could not be saved: ${messageOf(error)}`),
  );
  /** The pane that fills the maximised tab: focus on another pane restores the tab. */
  #maximizedPane: PaneId | undefined;
  /** Broadcast panes the maximised tab hid while their source was typed into. */
  readonly #missed = new Set<PaneId>();
  readonly #toastListeners = new Set<(message: string) => void>();
  /** Toast messages raised before a view listened. */
  readonly #toastsHeld: string[] = [];
  /** The room the panes of the shown tab have, once a tab has been drawn. */
  #workArea: { width: number; height: number } | undefined;
  #stopScheme: (() => void) | undefined;
  #stopLifecycle: (() => void) | undefined;
  #quitRefreshTimer: ReturnType<typeof setInterval> | undefined;
  #quitDialogEpoch = 0;
  #quitTransferInFlight = false;
  readonly #linkUnsubs = new Map<string, () => void>();
  readonly #clipboard: TextClipboard | undefined;
  readonly #history: HistoryClient | undefined;

  subscribe = (listener: () => void): (() => void) => {
    this.#listeners.add(listener);
    return () => this.#listeners.delete(listener);
  };

  getState = (): ShellState => this.#state;

  /** The key bindings in effect. A view reads them with `useKeymap` so it shows a change. */
  get keymap(): Keymap {
    return this.#state.keymap;
  }

  /** The saved bindings changed: build the keymap again. O(a + b). */
  #takeKeymap(text: string | undefined): void {
    const { keymap, problems } = loadKeymap(text, this.platform);
    for (const problem of problems) {
      console.warn(
        `ignoring key binding ${problem.binding} for ${problem.action}: ${problem.reason}`,
      );
    }
    this.#set({ ...this.#state, keymap });
  }

  /** Runs the action bound to a key event. Returns true when it handled the key. */
  handleKey(event: KeyboardEvent): boolean {
    const action = this.keymap.match(event);
    if (!action) {
      return false;
    }
    event.preventDefault();
    const result = this.commands.run(action);
    if (result.status === "unavailable") this.hosts.notify(result.reason);
    return true;
  }

  setPaletteOpen(open: boolean, scope: PaletteScope = "all"): void {
    if (this.#state.paletteOpen !== open || this.#state.paletteScope !== scope) {
      this.#set({ ...this.#state, paletteOpen: open, paletteScope: scope });
    }
  }

  /** Shows the hosts other devices changed, then runs `retry` once the
   * user accepts `host`, or any host when it is not known. */
  reviewSyncThen(retry: () => void, host?: string): void {
    this.#afterReview = { retry, host };
    this.legacy.open("sync");
  }

  /** The sync dialog accepted `hosts`: run what waited for one of them. */
  syncReviewed(hosts: readonly string[]): void {
    const after = this.#afterReview;
    if (!after || hosts.length === 0) return;
    if (after.host !== undefined && !hosts.includes(after.host)) return;
    this.legacy.close("sync");
    after.retry();
  }

  /** Opens the files of a saved host, closing any others first. */
  openFiles(host: HostView): void {
    if (!this.files) return;
    this.legacy.getState().files?.store.close();
    const store = new FilesStore(this.files, host.id, (retry) => this.unlockVaultThen(retry));
    this.legacy.change({ files: { host, store } });
    void store.open();
  }

  openFileInTerminal(project: ProjectView, path: string, reader: string | null = null): Opened {
    // No control sequence or command separator may come from a filename.
    if (/[\p{Cc}\p{Cf}]/u.test(path))
      return this.#say({ ok: false, reason: "This path contains terminal control characters." });
    if (project.host !== null) {
      const host = this.hosts.getSnapshot().view.hosts.find((h) => h.id === project.host);
      const launch = host && specFor(host);
      if (!launch || typeof launch === "string" || launch.kind !== "host")
        return this.#say({ ok: false, reason: "This file needs a project SSH terminal." });
    }
    const opened = this.newTerminalIn(project);
    const pane = this.activeController();
    if (!opened.ok || !pane) return opened;
    // Encode filename bytes as data. The user's shell sees a fixed command
    // and an ASCII argument, even for quotes, dollar signs and spaces.
    const tab = this.workspace.activeTab;
    let cancelled = false;
    const stopFocus = this.workspace.subscribe(() => {
      if (this.workspace.activeTab?.id !== tab?.id || this.activeController() !== pane) {
        cancelled = true;
        stopFocus();
        stopStatus?.();
      }
    });
    let stopStatus: (() => void) | undefined;
    const send = (text: string) => {
      stopFocus();
      stopStatus?.();
      const current = this.projects?.getSnapshot().projects.find((p) => p.id === project.id);
      if (
        !cancelled &&
        this.activeController() === pane &&
        tab?.host === project.host &&
        current?.path === project.path &&
        current.host === project.host &&
        pane.getStatus().kind === "running" &&
        !pane.used &&
        !pane.atSecretPrompt
      )
        pane.type(text + "\r");
    };
    const ready = this.#ready.get(pane);
    let preparing = false;
    const whenRunning = () => {
      if (preparing || cancelled) return;
      preparing = true;
      void filePagerCommand(project.path, path, reader).then(send, () => {
        stopFocus();
        stopStatus?.();
        this.toast("Could not prepare the file pager.");
      });
    };
    stopStatus = pane.subscribe(() => {
      const status = pane.getStatus().kind;
      if (status === "failed" || status === "exited" || status === "cached") {
        cancelled = true;
        stopFocus();
        stopStatus?.();
      } else if (!ready && status === "running") whenRunning();
    });
    if (ready)
      void ready.promise.then((up) => {
        if (up !== undefined && pane.sessionId === up) whenRunning();
        else {
          stopFocus();
          stopStatus?.();
        }
      });
    else if (pane.getStatus().kind === "running") whenRunning();
    return opened;
  }

  closeFiles(): void {
    this.legacy.getState().files?.store.close();
    this.legacy.change({ files: undefined });
  }

  /** Starts or stops a saved rule, with the forwarding list open to show it. */
  toggleForward(hostId: string, ruleId: string): void {
    if (!this.forwards) return;
    this.openHostTools(hostId, false, "Tunnels");
    void this.forwards.toggle(hostId, ruleId);
  }

  /**
   * A pane the backend refused because its key is open already: the tab that
   * holds the key is selected, and this pane, which opened nothing, closes.
   * Only the pane goes: its siblings in a restored split stay, with the
   * space the pane held given to its neighbour, and the tab stays while any
   * pane is left. The last pane closes the tab.
   */
  #alreadyOpen(paneId: PaneId, spec: SessionSpec, controller: TerminalController): void {
    const status = controller.getStatus();
    if (spec.kind !== "runtime" || status.kind !== "failed" || status.code !== "already_exists") {
      return;
    }
    const tab = this.runtimeTabs.openTab(spec.hostId, spec.key);
    const own = this.workspace.getSnapshot().tabs.find((t) => paneIds(t.root).includes(paneId));
    if (!tab || tab.id === own?.id) {
      this.hosts.notify(`${spec.label}: this session is already open`);
      return;
    }
    queueMicrotask(() => {
      this.workspace.closePane(paneId, true);
      this.workspace.activateTab(tab.id);
      this.focusActivePane();
    });
  }

  /** A new session where a session that is gone was, an explicit choice. */
  #newSessionFrom(paneId: PaneId, spec: SessionSpec): void {
    if (spec.kind !== "runtime" && spec.kind !== "runtime-new") return;
    this.#opened(this.runtimeTabs.newSession(paneId, spec.hostId, spec.label));
  }

  /**
   * Attaches the session `key` names on a saved host, in a tab. A key that is
   * open selects its tab and sends nothing to the backend. Never creates.
   * `placement` is where the tab belongs: the host's tabs by default. Says why
   * when it cannot open one. `origin` names the Herdr session and space the
   * tab came from, for its origin mark.
   */
  attachRuntimeSession(
    hostId: string,
    key: SessionKeyView,
    witness: number,
    placement?: Placement,
    origin?: { readonly session?: string; readonly space?: string },
  ): Opened {
    const host = this.hosts.getSnapshot().view.hosts.find((h) => h.id === hostId);
    if (!host) return this.#say({ ok: false, reason: "The saved host is gone" });
    if (!Number.isSafeInteger(witness) || witness < 0) {
      return this.#say({ ok: false, reason: `${host.label}: the session is not one` });
    }
    const opened = this.runtimeTabs.open(
      hostId,
      host.label,
      key,
      witness,
      placement ?? HOME_TERMINAL,
      origin,
    );
    if (opened.selected) this.focusActivePane();
    return opened.selected ? opened : this.#opened(opened);
  }

  /** Makes a detached session on a host and attaches it, an explicit choice. */
  newRuntimeSession(
    hostId: string,
    options: { name?: string; project?: ProjectView } = {},
  ): Opened {
    const host = this.hosts.getSnapshot().view.hosts.find((h) => h.id === hostId);
    if (!host) return this.#say({ ok: false, reason: "The saved host is gone" });
    const spec = this.#newSessionSpec(host, options.project);
    return this.#opened(
      this.workspace.newTab(
        options.project
          ? { host: options.project.host, project: options.project.id, kind: "terminal" }
          : HOME_TERMINAL,
        options.name === undefined ? spec : { ...spec, name: options.name },
      ),
    );
  }

  #newSessionSpec(
    host: HostView,
    project: ProjectView | undefined,
  ): Extract<SessionSpec, { kind: "runtime-new" }> {
    return {
      kind: "runtime-new",
      hostId: host.id,
      label: host.label,
      ...(project?.path ? { folder: project.path } : {}),
      ...(project ? { project: project.id } : {}),
    };
  }

  /**
   * What a new terminal on a saved host opens: a plain connection, or, where
   * the host's default runtime is tmux, a detached session that is made and
   * attached.
   */
  #terminalSpec(
    host: HostView,
    project?: ProjectView,
    runtime?: "plain" | "tmux",
  ): SessionSpec | string {
    const plain = specFor(host);
    if (typeof plain === "string" || plain.kind !== "host") return plain;
    if ((runtime ?? this.#defaultRuntime(host.id)) !== "tmux") return plain;
    return this.#newSessionSpec(host, project);
  }

  agentRuntime(host: string | null, configured?: string): "plain" | "tmux" {
    if (host === null) return "plain";
    return configured === "plain" || configured === "tmux"
      ? configured
      : this.#defaultRuntime(host);
  }

  openPlainAgent(request: AgentStartView, label: string, hostLabel: string): Opened {
    // Pane splits and retries can copy this spec. Only the first open may start a process.
    let pending: AgentStartView | undefined = request;
    return this.#opened(
      this.workspace.newTab(
        { host: request.hostId, project: request.projectId ?? HOME_PROJECT, kind: "agent" },
        {
          kind: "plain-agent",
          hostId: request.hostId,
          hostLabel,
          label,
          takeRequest() {
            const first = pending;
            pending = undefined;
            return first;
          },
        },
      ),
    );
  }

  /** The control client of the focused pane, or `pty` when tmux draws it. */
  focusedRuntime(): { kind: "control"; control: number } | { kind: "pty" } | undefined {
    return this.runtimeTabs.focused();
  }

  /** Detach the focused control-mode tab on purpose; it stays, detached. */
  detachRuntime(): void {
    const focused = this.workspace.activeTab?.focused;
    const done = focused === undefined ? undefined : this.runtimeTabs.detach(focused);
    done?.catch((error: unknown) => this.hosts.notify(`tmux: ${messageOf(error)}`));
  }

  /** Open full tmux view for the focused control-mode tab: tmux's own client in a PTY. */
  openFullTmuxView(): void {
    const tab = this.workspace.activeTab;
    if (!tab) return;
    this.runtimeTabs
      .openFullView(tab.id)
      .catch((error: unknown) => this.hosts.notify(`tmux: ${messageOf(error)}`));
  }

  /** The focused tab is a detached session: it can attach again. */
  focusedDetached(): boolean {
    const focused = this.workspace.activeTab?.focused;
    return focused !== undefined && this.runtimeTabs.detachedPane(focused) !== undefined;
  }

  /** Attach the focused detached tab again, by its key and witness. */
  attachRuntimeAgain(): void {
    const focused = this.workspace.activeTab?.focused;
    if (focused !== undefined) this.runtimeTabs.attachAgain(focused);
  }

  /** The saved host the focused pane opened over SSH or Mosh, if any. */
  focusedHost(): HostView | undefined {
    const spec = this.workspace.focusedSpec();
    return spec?.kind === "host" || spec?.kind === "mosh"
      ? this.hosts.getSnapshot().view.hosts.find((h) => h.id === spec.hostId)
      : undefined;
  }

  /** The focused pane types its host's password, after an unlock if need be. */
  fillPassword(): void {
    const controller = this.activeController();
    if (!controller) return;
    void controller.fillPassword().then((outcome) => {
      if (outcome === "locked") this.unlockVaultThen(() => void controller.fillPassword());
    });
  }

  /**
   * Does what the triggers one scan fired ask. Notify shows the app's
   * notice once a rule a scan, with the line (secrets hidden), at most every
   * 5 s, and asks the backend for a system one, which it words itself, at
   * most every 30 s. Capture keeps the lines. Send types its text as the
   * user would, at most every 2 s and five times a minute per rule and
   * pane, and only where `sendFromTrigger` may type.
   */
  #onTriggers(
    paneId: string,
    controller: TerminalController,
    spec: SessionSpec | undefined,
    { prepared, fired, stillWaiting }: FiredBatch,
  ): void {
    const pane = controller.defaultTitle;
    const now = Date.now();
    const kept: Omit<Capture, "id">[] = [];
    // The last line each notify rule matched in this scan.
    const notified = new Map<number, FiredView>();
    for (const one of fired) {
      const trigger = prepared.triggers[one.rule];
      if (!trigger) continue;
      const { action } = trigger;
      const key = `${paneId}/${one.rule}/${trigger.name}`;
      if (action.kind === "notify") {
        notified.set(one.rule, one);
      } else if (action.kind === "capture") {
        kept.push({ at: now, rule: trigger.name, pane, text: one.text });
      } else if (action.kind === "send" && controller.canSendFromTrigger) {
        void this.automaticInput.send(
          controller,
          "Trigger",
          () => {
            if (!controller.canSendFromTrigger) return;
            // Counted only when it could be sent.
            const allowed = this.#sends.allow(key, Date.now());
            if (allowed === "off") {
              this.hosts.notify(
                `${trigger.name} sent too often on ${pane}; it is off in that pane until the rules change`,
              );
            }
            if (allowed === true)
              controller.sendFromTrigger(`${action.text}${action.enter ? "\r" : ""}`);
          },
          () => (stillWaiting?.() ?? true) && controller.canSendFromTrigger,
        );
      }
    }
    if (kept.length > 0) this.captures.addMany(kept);
    for (const [rule, one] of notified) {
      const name = prepared.triggers[rule]?.name ?? "";
      const key = `${paneId}/${rule}/${name}`;
      if (this.#notices.allow(key, now) === true) {
        const line = visibleText(one.text.slice(0, NOTICE_CHARS));
        // Quoted: the line is the host's, not the app's.
        this.hosts.notify(`${name} on ${pane}: “${line}”`);
      }
      if (this.#systemNotices.allow(key, now) === true) {
        void this.triggers?.client
          .notify(savedHostId(spec) ?? null, prepared.handle, rule)
          .catch((error: unknown) => console.warn("could not notify", error));
      }
    }
  }

  /** Where a pane's highlight rules come from: its saved host's, or the defaults. */
  #highlightsFor(spec: SessionSpec | undefined): HighlightSource & TriggerSource {
    const client = this.triggers?.client;
    const host = savedHostId(spec) ?? null;
    return {
      prepare: async () => {
        if (!client) return { handle: 0, styles: [], triggers: [] };
        try {
          return await client.prepare(host);
        } catch (error) {
          // A host deleted while its pane is open: the pane is a session
          // with no saved host now, and gets the defaults.
          if (host !== null && error instanceof SessionCommandError && error.code === "not_found") {
            return client.prepare(null);
          }
          throw error;
        }
      },
      scan: (handle, lines) => client?.scan(handle, lines) ?? Promise.resolve([]),
      fire: (handle, lines) => client?.fire(handle, lines) ?? Promise.resolve([]),
    };
  }

  /** Every pane matches again with the rules saved now. */
  #refreshHighlights(): void {
    this.#sends.reset();
    this.#notices.reset();
    this.#systemNotices.reset();
    this.workspace.forEachTerminal((controller) => controller.refreshHighlights());
  }

  /**
   * Runs a snippet in the focused pane, or on `hosts` when given, asking
   * first for its placeholders.
   */
  chooseSnippet(id: string, hosts?: readonly string[]): void {
    const snippet = this.snippets?.find(id);
    if (!snippet) return;
    // The form opened next focuses itself; the pane must not take the keyboard first.
    const closed = {
      close: ["snippets"],
      snippetHosts: undefined,
      refocus: false,
    } as const;
    if (snippet.variables.length > 0) {
      this.legacy.change({ ...closed, snippetToFill: { snippet, hosts } });
      return;
    }
    this.legacy.change(closed);
    void this.runSnippet(id, {}, hosts);
  }

  /** Asks which saved hosts to run a snippet on. */
  chooseSnippetHosts(id: string): void {
    const snippet = this.snippets?.find(id);
    if (!snippet) return;
    this.legacy.change({
      close: ["snippets"],
      snippetHosts: snippet,
      refocus: false,
    });
  }

  closeSnippetHosts(): void {
    if (this.legacy.getState().snippetHosts === undefined) return;
    this.legacy.change({ snippetHosts: undefined });
  }

  closeSnippetForm(): void {
    if (this.legacy.getState().snippetToFill === undefined) return;
    this.legacy.change({ snippetToFill: undefined });
  }

  /**
   * Types a snippet into the focused pane as keys, through the prod guard
   * on a guarded host, which asks before it runs.
   */
  async runSnippet(
    id: string,
    values: Record<string, string>,
    hosts?: readonly string[],
  ): Promise<void> {
    const snippets = this.snippets;
    const controller = this.activeController();
    this.closeSnippetForm();
    if (!snippets) return;
    if (hosts) {
      await this.#runOnHosts(snippets, id, values, hosts);
      return;
    }
    if (!controller) {
      this.hosts.notify("Open a terminal to run a snippet in");
      return;
    }
    try {
      const session = controller.sessionId;
      const text = await snippets.client.command(id, values);
      await this.automaticInput.send(
        controller,
        "Snippet",
        () => controller.type(text),
        () =>
          session !== undefined && controller.sessionId === session && this.#takesKeys(controller),
        true,
      );
    } catch (error) {
      this.hosts.notify(`Snippet: ${error instanceof Error ? error.message : String(error)}`);
    }
    this.focusActivePane();
  }

  /**
   * Opens `hosts` in a new tab, one pane each, and
   * types the snippet into each once its session is up and its startup
   * snippets typed. A host that cannot connect is left out and named.
   */
  async #runOnHosts(
    snippets: SnippetsStore,
    id: string,
    values: Record<string, string>,
    hosts: readonly string[],
  ): Promise<void> {
    let text: string;
    try {
      text = await snippets.client.command(id, values);
    } catch (error) {
      this.hosts.notify(`Snippet: ${error instanceof Error ? error.message : String(error)}`);
      return;
    }
    const saved = this.hosts.getSnapshot().view.hosts;
    const specs: SessionSpec[] = [];
    const unable: string[] = [];
    for (const hostId of hosts) {
      const host = saved.find((h) => h.id === hostId);
      const spec = host ? specFor(host) : "deleted";
      if (typeof spec === "string") {
        this.automaticInput.skipped(host?.label ?? hostId, undefined, "Snippet", spec);
        unable.push(`${host?.label ?? hostId} (${spec})`);
        continue;
      }
      specs.push(spec);
    }
    const { panes, reason } = this.#openGrid(specs);
    for (const spec of specs.slice(panes.length)) {
      if (spec.kind === "host" || spec.kind === "telnet" || spec.kind === "mosh") {
        this.automaticInput.skipped(
          spec.label,
          undefined,
          "Snippet",
          reason ?? "No room for more panes",
        );
        unable.push(`${spec.label} (${reason ?? "no room for more panes"})`);
      }
    }
    // One notice: each would replace the one before.
    if (unable.length > 0) this.hosts.notify(`Not run on ${unable.join(", ")}`);
    for (const pane of panes) {
      const controller = this.workspace.terminal(pane);
      if (!controller) continue;
      const ready = this.#ready.get(controller);
      if (!ready) {
        this.automaticInput.skipped(
          controller.defaultTitle,
          controller.sessionId,
          "Snippet",
          controller.spec.kind === "telnet"
            ? "Sign in on the Telnet session first"
            : "Session unavailable",
        );
        continue;
      }
      void ready.promise.then((up) => {
        if (up !== undefined) {
          void this.automaticInput.send(
            controller,
            "Snippet",
            () => controller.type(text),
            () => controller.sessionId === up && this.#takesKeys(controller),
            true,
            true,
          );
        } else {
          this.automaticInput.skipped(
            controller.defaultTitle,
            undefined,
            "Snippet",
            "Did not connect",
          );
          this.hosts.notify(`${controller.defaultTitle}: did not connect; the snippet did not run`);
        }
      });
    }
    this.focusActivePane();
  }

  /**
   * One new tab with a pane per spec, in a grid of about √n columns.
   * Stops at the pane limit. Returns the panes opened, and the reason it
   * stopped when it did.
   */
  #openGrid(specs: readonly SessionSpec[]): { panes: PaneId[]; reason?: string } {
    const [first, ...rest] = specs;
    if (!first) return { panes: [] };
    const tab = this.workspace.newTab(HOME_TERMINAL, first);
    if (!tab.ok) return { panes: [], reason: tab.reason };
    try {
      return this.#fillGrid(specs.length, rest);
    } finally {
      // A grid opened at once has equal panes; halving each split would not.
      this.workspace.balance();
    }
  }

  /** The panes after the first, row then columns; see {@link #openGrid}. */
  #fillGrid(count: number, rest: readonly SessionSpec[]): { panes: PaneId[]; reason?: string } {
    const focused = () => this.workspace.activeTab?.focused;
    const opened: PaneId[] = [];
    const head = focused();
    if (head) opened.push(head);
    const columns = Math.ceil(Math.sqrt(count));
    const rows = Math.ceil(count / columns);
    const heads = head ? [head] : [];
    let next = 0;
    // The first row, left to right.
    for (let c = 1; c < columns && next < rest.length; c += 1) {
      const split = this.workspace.split("row", rest[next]);
      if (!split.ok) return { panes: opened, reason: split.reason };
      next += 1;
      const pane = focused();
      if (pane) {
        opened.push(pane);
        heads.push(pane);
      }
    }
    // Then down each column.
    for (const top of heads) {
      this.workspace.focusPane(top);
      for (let r = 1; r < rows && next < rest.length; r += 1) {
        const split = this.workspace.split("column", rest[next]);
        if (!split.ok) return { panes: opened, reason: split.reason };
        next += 1;
        const pane = focused();
        if (pane) opened.push(pane);
      }
    }
    if (head) this.workspace.focusPane(head);
    return { panes: opened };
  }

  /**
   * Sends what the user typed in `from` to the other panes of its tab it
   * broadcasts with. For half a second after any line, keys wait: a
   * password typed ahead of its prompt must be judged once the prompt
   * shows, and broadcast may come on before it does. Ctrl+C never waits,
   * and drops what did.
   */
  #broadcastFrom(from: PaneId, data: string): void {
    if (!typedByUser(data)) return;
    const { reached, paused } = this.#reachOf(from);
    // Panes a maximised tab hides miss this key: the restore says so.
    if (paused) for (const pane of reached) this.#missed.add(pane);
    this.#route(from, data, this.#inputRoute(from, paused ? [] : reached));
  }

  #inputRoute(from: PaneId, peers: readonly PaneId[], acceptance = false): Route {
    const source = this.workspace.terminal(from);
    const pending = source?.pendingCompletion;
    return {
      peers: new Map(
        peers.map((pane) => [
          pane,
          {
            session: this.workspace.terminal(pane)?.sessionId,
            membership: this.broadcast.membership(pane),
          },
        ]),
      ),
      sourceMembership: this.broadcast.membership(from),
      sourceSession: source?.sessionId,
      ...(pending ? { sourceAdmission: pending } : {}),
      ...(acceptance && source ? { sourceSeen: source.outputSeen } : {}),
      acceptance,
    };
  }

  /**
   * The panes of `from`'s tab it broadcasts to now, and whether a maximised
   * tab pauses them. No side effects. O(P).
   */
  #reachOf(from: PaneId): { reached: PaneId[]; paused: boolean } {
    const tab = this.workspace.getSnapshot().tabs.find((t) => paneIds(t.root).includes(from));
    if (!tab) return { reached: [], paused: false };
    const inTab = new Set(paneIds(tab.root));
    const reached = this.broadcast.targets(from).filter((pane) => inTab.has(pane));
    return { reached, paused: this.#state.maximized === tab.id };
  }

  /** Completion belongs to the focused terminal and its selected peers. */
  #acceptTarget(pane: PaneId, source: boolean): boolean {
    const tab = this.workspace.activeTab;
    const controller = this.workspace.terminal(pane);
    if (
      (tab?.kind === "terminal" || tab?.kind === "agent") &&
      paneIds(tab.root).includes(pane) &&
      (!source || tab.focused === pane) &&
      controller &&
      this.#takesKeys(controller) &&
      !this.#latched(pane) &&
      !controller.atSecretPrompt
    )
      return true;
    this.#toast(`Skipped ${controller?.title || pane} (${pane}): unavailable for completion`);
    return false;
  }

  /** The panes a key `route` allowed can reach now. O(P). */
  #targetsOf(from: PaneId, route: Route): PaneId[] {
    const { reached, paused } = this.#reachOf(from);
    return paused ? [] : reached.filter((pane) => route.peers.has(pane));
  }

  /** Sends or holds `data` along `route`, the route it had when it was typed. */
  #route(from: PaneId, data: string, route: Route): void {
    const held = this.#held.get(from);
    if (data === "\u0003") {
      if (held) {
        clearTimeout(held.timer);
        held.stop();
        this.#held.delete(from);
      }
    } else if (held) {
      // Judged on arrival too: the screen before this key's echo may show a
      // prompt that is gone by the time the hold ends.
      if (this.#latched(from) || this.workspace.terminal(from)?.atSecretPrompt) held.secret = true;
      held.keys.push({ data, route });
      return;
    }
    this.#deliver(from, data, route);
  }

  /**
   * A prompt that echoes `*` may stop matching after the first key, so
   * authentication input stays local until the user finishes that line.
   */
  #deliver(from: PaneId, data: string, route: Route): void {
    // Only panes it could reach both when typed and now.
    const { reached, paused } = this.#reachOf(from);
    const targets = paused ? [] : reached.filter((pane) => route.peers.has(pane));
    // A key held past a maximise misses the peers it could reach when typed.
    if (paused) for (const pane of reached) if (route.peers.has(pane)) this.#missed.add(pane);
    const line = /[\r\n]/u.test(data);
    const interrupt = data === "\u0003";
    const ends = ENDS_SECRET.test(data);
    const source = this.workspace.terminal(from);
    const secret = this.#latched(from) || source?.atSecretPrompt === true;
    if (secret && !ends) this.#latch(from);
    if (ends) this.#secret.delete(from);
    if (secret && targets.length > 0) {
      this.#authenticationHeldBack(
        "source",
        "Broadcast held a secret back: input stayed in its own pane",
      );
    }
    for (const pane of secret ? [] : targets) {
      const controller = this.workspace.terminal(pane);
      if (!controller) {
        this.broadcast.remove(pane);
      } else if (this.#latched(pane) || controller.atSecretPrompt) {
        this.automaticInput.skipped(
          controller.title || controller.defaultTitle,
          controller.sessionId,
          route.acceptance ? "Completion" : "Broadcast",
          "Authentication prompt",
        );
        if (route.acceptance) this.#acceptTarget(pane, false);
        this.#authenticationHeldBack(
          `target:${pane}`,
          `Broadcast skipped ${controller.title || "a pane"}: waiting for authentication`,
        );
      } else {
        const sourceSession = route.sourceSession;
        const sourceRevision = source && this.#authRevision.get(source);
        const targetRevision = this.#authRevision.get(controller);
        // What `valid` reads, as the backend checks it where the transport
        // takes the write: each pane's broadcast and sign-in changes, and
        // for a completion the source's line.
        const guards: AgentInputGuardView[] = [];
        if (controller.sessionId !== undefined)
          guards.push({ session: controller.sessionId, epoch: controller.inputEpoch, seen: null });
        if (source && sourceSession !== undefined)
          guards.push({
            session: sourceSession,
            epoch: source.inputEpoch,
            seen: route.sourceSeen ?? null,
          });
        const valid = () =>
          source !== undefined &&
          sourceSession !== undefined &&
          this.#authRevision.get(source) === sourceRevision &&
          this.#authRevision.get(controller) === targetRevision &&
          this.workspace.terminal(from)?.sessionId === sourceSession &&
          this.#targetsOf(from, route).includes(pane) &&
          route.sourceMembership === this.broadcast.membership(from) &&
          route.peers.get(pane)?.membership === this.broadcast.membership(pane) &&
          route.peers.get(pane)?.session === controller.sessionId &&
          !this.#latched(from) &&
          !source?.atSecretPrompt &&
          !this.#latched(pane) &&
          (interrupt || this.#takesKeys(controller)) &&
          (!route.acceptance || this.#acceptTarget(pane, false));
        if (interrupt)
          void this.automaticInput.interrupt(
            controller,
            "Broadcast interrupt",
            () => controller.interrupt(),
            valid,
            guards,
          );
        else
          void this.automaticInput.send(
            controller,
            "Broadcast",
            () => controller.typeShared(data),
            valid,
            false,
            false,
            false,
            route.sourceAdmission,
            guards,
          );
      }
    }
    // Any line, whatever its route: what comes next may be a password, a
    // retry or a second factor for a prompt not drawn yet, and broadcast
    // may come on, or a restore come, before it shows. The keys a hold
    // keeps back from peers are already in their own pane.
    if (line) this.#hold(from);
  }

  /**
   * Holds `from`'s keys for {@link HOLD_MS}. They are sent only if the source
   * showed no authentication prompt while they were held: checked as each key
   * arrives, on every screen update, and at release. A batch that met a prompt
   * stays in its pane whole, and its secret latch follows its last key.
   */
  #hold(from: PaneId): void {
    const prev = this.#held.get(from);
    if (prev) {
      clearTimeout(prev.timer);
      prev.stop();
    }
    const source = this.workspace.terminal(from);
    const watch = source?.terminal.onWriteParsed(() => {
      if (source.atSecretPrompt) held.secret = true;
    });
    const held = {
      keys: prev?.keys ?? ([] as HeldKey[]),
      secret: prev?.secret ?? false,
      stop: () => watch?.dispose(),
      timer: setTimeout(() => {
        this.#held.delete(from);
        held.stop();
        if (held.secret || this.workspace.terminal(from)?.atSecretPrompt) {
          if (held.keys.length === 0) return;
          for (const { data } of held.keys) {
            if (ENDS_SECRET.test(data)) this.#secret.delete(from);
            else this.#latch(from);
          }
          if (held.keys.some(({ route }) => this.#targetsOf(from, route).length > 0)) {
            this.#authenticationHeldBack(
              "source",
              "Broadcast held a secret back: a password prompt showed while keys were held",
            );
          }
          // A held line, broadcast or not, may be a password that meets a
          // retry prompt.
          if (held.keys.some(({ data }) => /[\r\n]/u.test(data))) this.#hold(from);
          return;
        }
        const [next, ...rest] = held.keys;
        if (next === undefined) return;
        this.#deliver(from, next.data, next.route);
        for (const key of rest) this.#route(from, key.data, key.route);
      }, HOLD_MS),
    };
    this.#held.set(from, held);
  }

  /**
   * A pane takes broadcast keys while its session runs, once that start's
   * startup snippets were typed: keys sent while it connects would wait and
   * arrive before them.
   */
  #takesKeys(controller: TerminalController): boolean {
    return (
      controller.getStatus().kind === "running" && this.#startupTyped.get(controller) !== false
    );
  }

  /** The absolute buffer row of `pane`'s cursor, or undefined without a terminal. */
  #cursorRow(pane: PaneId): number | undefined {
    const buffer = this.workspace.terminal(pane)?.terminal.buffer.active;
    return buffer ? buffer.baseY + buffer.cursorY : undefined;
  }

  #latch(pane: PaneId): void {
    if (this.#secret.has(pane)) return;
    const row = this.#cursorRow(pane);
    if (row === undefined) return;
    this.#secret.set(pane, row);
    void this.workspace.terminal(pane)?.invalidateInput();
  }

  /** Whether `pane` is still in the secret it started: same row, not ended. */
  #latched(pane: PaneId): boolean {
    const row = this.#secret.get(pane);
    if (row === undefined) return false;
    if (this.#cursorRow(pane) === row) return true;
    this.#secret.delete(pane);
    return false;
  }

  /** Drops `pane`'s secret latch and any keys held for it. */
  #forget(pane: PaneId): void {
    this.#secret.delete(pane);
    const held = this.#held.get(pane);
    if (held) {
      clearTimeout(held.timer);
      held.stop();
      this.#held.delete(pane);
    }
  }

  #authenticationHeldBack(kind: string, message: string): void {
    const now = Date.now();
    if (now - (this.#heldBackAt.get(kind) ?? 0) < 2000) return;
    this.#heldBackAt.set(kind, now);
    this.hosts.notify(message);
  }

  /**
   * Startup belongs to the first connection attempt. A lookup from that
   * stream cannot send its result after a reconnect.
   */
  #startupOn(controller: TerminalController, hostId: string): void {
    const ready = deferred<number | undefined>();
    this.#ready.set(controller, ready);
    const snippets = this.snippets;
    let started = false;
    const stop = controller.subscribe(() => {
      const status = controller.getStatus().kind;
      if (status === "cached" || status === "failed" || status === "exited") {
        stop();
        this.#startupTyped.delete(controller);
        ready.done(undefined);
        return;
      }
      const session = controller.sessionId;
      if (started || status !== "running" || session === undefined) return;
      started = true;
      const host = this.hosts.getSnapshot().view.hosts.find((h) => h.id === hostId);
      if (!snippets || !host || host.startup.length === 0) {
        stop();
        ready.done(session);
        return;
      }
      this.#startupTyped.set(controller, false);
      snippets.client
        .startup(hostId)
        .then(async ({ text, skipped }) => {
          if (controller.sessionId !== session || controller.getStatus().kind !== "running") return;
          if (text)
            await this.automaticInput.send(
              controller,
              "Startup snippet",
              () => controller.type(text),
              () => controller.sessionId === session,
              true,
            );
          for (const s of skipped) {
            const name = snippets.find(s.id)?.name ?? s.id;
            this.hosts.notify(`${host.label}: startup snippet ${name} skipped: ${s.reason}`);
          }
        })
        .catch((error: unknown) =>
          this.hosts.notify(
            `${host.label}: startup snippets did not run: ${error instanceof Error ? error.message : String(error)}`,
          ),
        )
        .finally(() => {
          stop();
          this.#startupTyped.delete(controller);
          ready.done(controller.sessionId === session ? session : undefined);
        });
    });
  }

  /**
   * Starts recording the focused pane, from what it shows now, or stops.
   * The very first recording makes the vault's recordings key, so a locked
   * vault is opened first; without a vault there is nothing to seal to.
   */
  async toggleRecording(): Promise<void> {
    const client = this.recordings;
    const pane = this.workspace.activeTab?.focused;
    const controller = pane ? this.workspace.terminal(pane) : undefined;
    if (!client || !controller) return;
    const session = controller.sessionId;
    if (session === undefined || controller.getStatus().kind !== "running") {
      this.hosts.notify("Only a running session can be recorded");
      return;
    }
    if (controller.getRecording()) {
      await client.stop(session).catch(() => null);
      controller.setRecording(undefined);
      return;
    }
    const spec = this.workspace.focusedSpec();
    try {
      const recording = await client.start(
        session,
        { cols: controller.terminal.cols, rows: controller.terminal.rows },
        controller.defaultTitle,
        savedHostId(spec) ?? null,
        controller.screenSnapshot(),
      );
      // The session may have ended meanwhile; its recording did with it.
      if (controller.sessionId === session && controller.getStatus().kind === "running") {
        controller.setRecording(recording);
        this.#watchRecordings();
      }
    } catch (error) {
      if (error instanceof SessionCommandError && error.code === "vault_locked") {
        this.unlockVaultThen(() => void this.toggleRecording());
      } else if (error instanceof SessionCommandError && error.code === "not_found") {
        this.hosts.notify("Recordings are sealed to the vault: create one first (Open the vault)");
      } else {
        this.hosts.notify(`Could not start recording: ${messageOf(error)}`);
      }
    }
  }

  #recordingWatch: ReturnType<typeof setInterval> | undefined;

  /**
   * While a pane records, checks every few seconds that it still does: the
   * backend stops a recording the disk cannot keep up with, or one that
   * reached its size, and the pane's badge should say so.
   */
  #watchRecordings(): void {
    if (this.#recordingWatch !== undefined || !this.recordings) return;
    const client = this.recordings;
    this.#recordingWatch = setInterval(() => {
      const recording: TerminalController[] = [];
      this.workspace.forEachTerminal((controller) => {
        if (controller.getRecording()) recording.push(controller);
      });
      if (recording.length === 0) {
        clearInterval(this.#recordingWatch);
        this.#recordingWatch = undefined;
        return;
      }
      client
        .active()
        .then((active) => {
          const live = new Set(active.map((a) => a.session));
          for (const controller of recording) {
            if (controller.sessionId === undefined || !live.has(controller.sessionId)) {
              controller.setRecording(undefined);
            }
          }
        })
        .catch(() => {});
    }, 3000);
  }

  /** Opens a serial port in a new tab. */
  openSerial(port: SerialSpec): void {
    this.legacy.close("serial");
    this.connect({ kind: "serial", port });
  }

  /**
   * Reads the workspace the backend kept, then opens it, or with `restore`
   * false (the person chose a new terminal at launch) opens one terminal in
   * Home and holds it for Restore session. A held workspace stays in the
   * store as it was: nothing in this window is saved until Restore session
   * opens it, so a later launch or Restore session still finds it. With
   * nothing kept, or the backend out of reach, one terminal tab opens in
   * Home; see `#openSaved` for how the kept tabs open.
   */
  async restoreWorkspace(client: WorkspacesClient, restore = true): Promise<void> {
    this.#workspaceClient = client;
    // An empty list while it loads would read every saved host as deleted.
    if (this.hosts.getSnapshot().status === "loading") await this.hosts.load();
    let loaded: LoadedWorkspaceView | undefined;
    let failed: string | undefined;
    try {
      loaded = await client.load();
    } catch (error) {
      failed = messageOf(error);
    }
    const saved =
      loaded !== undefined &&
      (loaded.workspace.tabs.length > 0 ||
        loaded.failedTabs.length > 0 ||
        loaded.unreadableTabs.length > 0);
    const hosts = this.hosts.getSnapshot();
    // A device that has hosts was used before, even with no tab kept.
    this.start.setFirstLaunch(
      failed === undefined && !saved && hosts.status === "ready" && hosts.view.hosts.length === 0,
    );
    this.#markHint();
    this.#stopSaving?.();
    this.#stopSaving = undefined;
    this.#heldWorkspace = undefined;
    if (!restore && loaded !== undefined && saved) {
      let launched: string | undefined;
      if (this.workspace.getSnapshot().tabs.length === 0) {
        this.workspace.newTab(HOME_TERMINAL, { kind: "local", project: HOME_PROJECT });
        launched = this.workspace.getSnapshot().activeTabId;
      }
      this.#heldWorkspace = { client, launched };
      this.start.setRestore({ kind: "held" });
      return;
    }
    this.start.setRestore(
      failed === undefined
        ? { kind: saved ? "open" : "none" }
        : { kind: "failed", message: failed },
    );
    const result = this.#openSaved(loaded, failed);
    // What came of the restore is decided before any save is queued.
    const usable =
      saved || failed !== undefined
        ? this.#settleRestore(client, failed, result, result.fallback)
        : true;
    if (usable && result.saving) this.#startSaving(client);
  }

  /**
   * Says on Start what the restore left. Everything opened: the workspace is
   * open. Some tabs did not come back: the rest is open and Start lists
   * what stayed saved. Nothing usable opened, or the workspace could not be
   * read: the window keeps a Home terminal, the saved copy stays as it is,
   * and Restore session stays available to try again. Returns whether
   * something usable is open.
   */
  #settleRestore(
    client: WorkspacesClient,
    failed: string | undefined,
    result: OpenedSaved,
    launched: string | undefined,
  ): boolean {
    if (failed !== undefined) {
      this.#heldWorkspace = { client, launched };
      this.start.setRestore({ kind: "failed", message: failed });
      return false;
    }
    if (result.usable.length === 0) {
      // Placeholders would be all the window shows: they go, and a terminal
      // takes their place so the window is usable while the snapshot waits.
      for (const id of result.opened) this.workspace.closeTab(id);
      let home = launched;
      if (this.workspace.getSnapshot().tabs.length === 0) {
        this.workspace.newTab(HOME_TERMINAL, { kind: "local", project: HOME_PROJECT });
        home = this.workspace.getSnapshot().activeTabId;
      }
      this.#heldWorkspace = { client, launched: home };
      this.start.setRestore({
        kind: "unusable",
        message: `Nothing in the last workspace could be opened: ${this.#missingNote(result)}. Tabs in this window are not saved until it opens`,
      });
      return false;
    }
    this.start.setRestore(
      result.missing.length === 0
        ? { kind: "open" }
        : {
            kind: "partial",
            message: `Part of the last workspace is open: ${this.#missingNote(result)}. The rest stays saved${
              result.saving ? "" : ", and changes in this window are not saved for now"
            }`,
          },
    );
    return true;
  }

  #missingNote(result: OpenedSaved): string {
    return result.notes.join("; ") || "nothing was kept";
  }

  /**
   * Decides whether the first-launch hint shows in this window, and marks
   * it shown on the device the first time it does, so it shows once: a
   * later launch that again finds nothing saved does not bring it back.
   * Settings that could not be read keep it hidden, since the mark is
   * unknown. A mark that cannot be saved is tried again on dismissal.
   */
  #markHint(): void {
    const show =
      this.start.getSnapshot().firstLaunch && this.settings.read && !this.settings.hintShown;
    this.start.setHintHidden(!show);
    if (show) {
      this.#keepHintShown().catch((error: unknown) =>
        console.warn("the first-launch hint could not be marked shown", error),
      );
    }
  }

  async #keepHintShown(): Promise<void> {
    const client = this.settings.client;
    if (!client) return;
    this.settings.take(await client.set("start.hintShown", true));
  }

  /**
   * Closes the first-launch hint. It hides at once; the mark that keeps it
   * closed on later launches is saved again in case the launch's save
   * failed, and a failure is reported.
   */
  async dismissHint(): Promise<void> {
    this.start.setHintHidden(true);
    if (this.settings.hintShown) return;
    try {
      await this.#keepHintShown();
    } catch (error) {
      this.#toast(`The hint may show again on the next launch: ${messageOf(error)}`);
    }
  }

  /**
   * Restore session: opens the workspace held at launch next to the tabs
   * open now, shows its active tab, and from then on saves the open tabs as
   * a restore at launch does. Does nothing when no workspace is held.
   */
  async restoreSession(): Promise<void> {
    const held = this.#heldWorkspace;
    if (!held) return;
    if (this.hosts.getSnapshot().status === "loading") await this.hosts.load();
    // The workspace is read again: a retry finds what was repaired since.
    let loaded: LoadedWorkspaceView;
    try {
      loaded = await held.client.load();
    } catch (error) {
      if (this.#heldWorkspace !== held) return;
      this.start.setRestore({ kind: "failed", message: messageOf(error) });
      return;
    }
    // A second press while the workspace loaded found it taken already.
    if (this.#heldWorkspace !== held) return;
    // Room is checked before either workspace changes: tabs that cannot all
    // open would leave the saved ones half open, and Start would call them
    // open with no way to try again once the person closes panes.
    const free = this.#roomForSaved(held, loaded);
    if (free !== undefined) {
      this.#toast(free);
      return;
    }
    this.#heldWorkspace = undefined;
    // Start stays up while the tabs open, so a restore that opens nothing
    // usable can say why on the screen the person clicked Restore on.
    this.#keepStart = true;
    let usable: boolean;
    let result: OpenedSaved;
    try {
      this.#closeUnusedLaunchTab(held.launched);
      result = this.#openSaved(loaded, undefined);
      usable = this.#settleRestore(
        held.client,
        undefined,
        result,
        result.fallback ?? held.launched,
      );
    } finally {
      this.#keepStart = false;
    }
    if (usable) {
      if (result.saving) this.#startSaving(held.client);
      this.closeStart();
    }
  }

  /** Start stays open while Restore session opens tabs and decides its outcome. */
  #keepStart = false;

  #repairFolder(pane: PaneId, folder: string): string | undefined {
    const terminal = this.workspace.terminal(pane);
    return terminal?.retryInFolder(folder, () => {
      this.workspace.confirmPaneFolder(
        pane,
        terminal.spec,
        terminal.spec.kind === "local" ? folder : undefined,
      );
    });
  }

  finishRestorePath(confirmed = false): void {
    const repair = this.#state.restorePath;
    this.#set({ ...this.#state, restorePath: undefined });
    if (!repair || !confirmed) return;
    const saved = this.projects.getSnapshot().projects.find((p) => p.id === repair.project.id);
    if (!saved?.path || saved.host !== repair.project.host) return;
    const terminal = this.workspace.terminal(repair.pane);
    const spec = terminal?.spec;
    if ((spec?.kind === "local" || spec?.kind === "host") && spec.folder !== undefined) {
      this.#repairFolder(repair.pane, saved.path);
    } else terminal?.retryInProjectFolder();
  }

  /**
   * Why the held workspace cannot open now, or undefined when it can. The
   * panes it needs are those of every tab that can fit a tab at all, and
   * the window gives up the launch terminal when Restore session would
   * close it. A tab over the per-tab limit never fits, so it does not
   * count: retrying would not help. O(T + P) for T saved tabs, P panes.
   */
  #roomForSaved(held: HeldWorkspace, loaded: LoadedWorkspaceView): string | undefined {
    const need = loaded.workspace.tabs
      .map((tab) => (tab.kind === "diff" ? 0 : paneCountOf(tab.tree)))
      .filter((count) => count <= MAX_PANES_PER_TAB)
      .reduce((sum, count) => sum + count, 0);
    const tab = this.workspace.getSnapshot().tabs.find((t) => t.id === held.launched);
    const unused =
      tab?.root.kind === "pane" &&
      this.workspace.terminal(tab.root.id)?.used === false &&
      this.workspace.terminal(tab.root.id)?.spec.kind === "local"
        ? 1
        : 0;
    const left = MAX_PANES - (this.workspace.paneCount - unused);
    if (need <= left) return undefined;
    return `The saved workspace needs ${String(need)} panes and ${String(Math.max(left, 0))} ${
      left === 1 ? "is" : "are"
    } free. Close some panes, then choose Restore session again`;
  }

  /**
   * Closes the terminal launch opened when it is still as launch left it:
   * one pane in which nothing was typed. Restore session then brings back
   * the kept tabs in its place, so each launch and restore does not add
   * one more Home terminal to what is kept. A tab that was split, or a
   * pane that was used, stays open. O(P) for P panes of that tab.
   */
  #closeUnusedLaunchTab(tabId: string | undefined): void {
    const tab = this.workspace.getSnapshot().tabs.find((t) => t.id === tabId);
    if (!tab || tab.root.kind !== "pane") return;
    const terminal = this.workspace.terminal(tab.root.id);
    if (terminal?.used !== false || terminal.spec.kind !== "local") return;
    this.workspace.closeTab(tab.id);
  }

  /**
   * Opens the tabs the backend kept and reports what came back. It saves
   * nothing and starts no saver: the caller settles the outcome first, then
   * calls `#startSaving` only when something usable is open. A pane of a saved host opens as the host is saved now; one
   * whose host is gone, or that cannot be opened again, shows why and
   * opens nothing, never a local shell in its place. Each tab opens where it
   * was placed. A pane of that host starts in the tab's project, and a local
   * pane in a remote tab starts in Home. With no tab open after that, one terminal
   * tab opens in Home. A tab that did not load stays in the store, which
   * writes it back on every save, so saving may go on. When other kept tabs
   * did not come back (the load failed, a tab did not read, or tabs did not
   * fit), `saving` is false, so the store keeps them.
   */
  #openSaved(
    loaded: LoadedWorkspaceView | undefined,
    failed: string | undefined,
    serialPanes?: ReadonlyMap<string, PaneId>,
  ): OpenedSaved {
    const ready = this.hosts.getSnapshot().status === "ready";
    const hosts = this.hosts.getSnapshot().view.hosts;
    const missing = new Set(loaded?.missingHosts ?? []);
    const gone = new Set<string>();
    this.#restoredProjects.clear();
    this.#dismissedSpaces.clear();
    const open = (
      launch: PaneLaunchSpec,
      placement: Placement,
      tabFolder: string | null | undefined,
    ): SessionSpec => {
      switch (launch.kind) {
        case "diff":
          return unavailablePane("Diff", "A diff opens in its own tab.", launch);
        case "local": {
          const folder = launch.folder ?? (placement.host === null ? tabFolder : undefined);
          return {
            kind: "local",
            ...(folder != null ? { folder } : {}),
            project: placement.host === null ? (placement.project ?? HOME_PROJECT) : HOME_PROJECT,
          };
        }
        case "serial":
          return { kind: "serial", port: launch.port };
        case "unavailable":
          return unavailablePane(
            launch.label,
            launch.reason === "connectionNotSaved"
              ? "This pane was opened over a connection typed in by hand, which is not kept. Choose a saved host to open it."
              : "This pane could not be opened again.",
            launch,
          );
        default: {
          if (!ready) {
            return unavailablePane("Saved host", "The saved hosts could not be read.", launch);
          }
          const host = missing.has(launch.hostId)
            ? undefined
            : hosts.find((h) => h.id === launch.hostId);
          if (!host) {
            gone.add(launch.hostId);
            return unavailablePane(
              "Deleted host",
              "The saved host this pane opened is gone.",
              launch,
            );
          }
          if (launch.kind === "session") {
            // A restore only attaches: the host is asked whether this key still
            // holds, and a tab whose key does not read stays as a placeholder.
            const readable =
              launch.instance !== "" &&
              launch.runtimeId !== "" &&
              launch.witness !== null &&
              Number.isSafeInteger(launch.witness) &&
              launch.witness >= 0;
            if (!readable) {
              return unavailablePane(host.label, "This session's key could not be read.", launch);
            }
            if (
              placement.host === launch.hostId &&
              launch.witness !== null &&
              launch.instance.startsWith("tmux:")
            ) {
              this.#restoredProjects
                .get(placement.project)
                ?.tmux.set(JSON.stringify([launch.instance, launch.runtimeId]), {
                  key: { instance: launch.instance, runtimeId: launch.runtimeId },
                  witness: launch.witness,
                });
            }
            return {
              kind: "runtime",
              hostId: host.id,
              label: host.label,
              key: { instance: launch.instance, runtimeId: launch.runtimeId },
              witness: launch.witness ?? 0,
              ...(launch.detached === true ? { detached: true } : {}),
              // A Herdr tab waits for the person's Rescan or Start core: a
              // restore runs no Herdr command, which could start a stopped core.
              ...(launch.detached !== true && launch.instance.startsWith("herdr:")
                ? { waiting: true }
                : {}),
              ...(placement.host === host.id && placement.project !== null
                ? { project: placement.project }
                : {}),
            };
          }
          const folder =
            launch.folder ?? (placement.host === launch.hostId ? tabFolder : undefined);
          const spec =
            launch.transport === "plainSsh"
              ? (plainSshSpec(host) ?? "This host has no SSH target.")
              : specFor(host);
          if (typeof spec === "string") return unavailablePane(host.label, spec, launch);
          if (
            spec.kind === "host" &&
            placement.host === spec.hostId &&
            placement.project !== null
          ) {
            return {
              ...spec,
              project: placement.project,
              ...(folder == null && placement.project !== HOME_PROJECT
                ? { restoreProjectFolder: true }
                : {}),
              ...(folder != null ? { folder } : {}),
            };
          }
          if (folder != null) {
            return spec.kind === "host"
              ? { ...spec, folder }
              : unavailablePane(
                  host.label,
                  "This transport cannot restore the saved working directory.",
                  launch,
                );
          }
          return spec;
        }
      }
    };
    let active: string | undefined;
    const restoredIds = new Map<string, string>();
    const diffOpeners = new Map<string, string | undefined>();
    let skipped = 0;
    const unreadableIds = new Set(loaded?.unreadableTabs ?? []);
    const opened: string[] = [];
    const usable: string[] = [];
    const notBack: string[] = [];
    this.#openingSaved = true;
    for (const tab of loaded?.workspace.tabs ?? []) {
      const placement: Placement = { host: tab.hostId, project: tab.projectId, kind: tab.kind };
      if (!this.#restoredProjects.has(tab.projectId)) {
        this.#restoredProjects.set(tab.projectId, { host: tab.hostId, tmux: new Map() });
      }
      if (tab.kind === "diff") {
        if (tab.tree.kind !== "pane" || tab.tree.launch.kind !== "diff") {
          skipped++;
          notBack.push(tab.id);
          continue;
        }
        const document = tab.tree.launch;
        const scope = document.scope ?? "head";
        if (scope !== "head" && scope !== "staged" && scope !== "unstaged") {
          skipped++;
          notBack.push(tab.id);
          continue;
        }
        const id = this.workspace.openDiff(
          { id: tab.projectId, host: tab.hostId, path: document.root },
          document.path,
          scope,
          document.editorPath ?? undefined,
          {
            restored: true,
            savedId: tab.id,
            name: tab.title,
            ...(document.opener ? { opener: document.opener } : {}),
          },
        );
        if (id === undefined) {
          skipped++;
          notBack.push(tab.id);
          continue;
        }
        restoredIds.set(tab.id, id);
        diffOpeners.set(id, document.opener ?? undefined);
        opened.push(id);
        usable.push(id);
        if (tab.id === loaded?.workspace.activeTab) active = id;
        continue;
      }
      const template = templateOf(tab.tree, (launch) => open(launch, placement, tab.folder));
      if (
        this.workspace.openTemplate(
          template,
          placement,
          {
            name: tab.title,
            restored: true,
            savedId: tab.id,
            ...(tab.folder != null ? { folder: tab.folder } : {}),
          },
          serialPanes
            ? (spec) =>
                spec?.kind === "serial" ? serialPanes.get(serialDevice(spec.port.path)) : undefined
            : undefined,
        ).ok
      ) {
        const id = this.workspace.activeTab?.id;
        if (id !== undefined) {
          restoredIds.set(tab.id, id);
          opened.push(id);
          if (unreadableIds.has(tab.id)) notBack.push(tab.id);
          else usable.push(id);
        }
        if (tab.id === loaded?.workspace.activeTab) active = id;
      } else {
        skipped += 1;
        notBack.push(tab.id);
      }
    }
    for (const [id, opener] of diffOpeners)
      this.workspace.restoreDiffOpener(id, opener ? restoredIds.get(opener) : undefined);
    if (active) this.workspace.activateTab(active);
    this.#openingSaved = false;
    const shown = this.workspace.activeTab;
    const shownProject = shown ? this.tabPlace(shown).project : null;
    if (shownProject !== null) this.#noteRecent(shownProject);
    let fallback: string | undefined;
    if (this.workspace.getSnapshot().tabs.length === 0) {
      this.workspace.newTab(HOME_TERMINAL, { kind: "local", project: HOME_PROJECT });
      fallback = this.workspace.getSnapshot().activeTabId;
    }
    const failedTabs = loaded?.failedTabs ?? [];
    notBack.push(...failedTabs.map((f) => f.id));
    const result = (saving: boolean): OpenedSaved => ({
      usable,
      opened,
      missing: notBack,
      notes,
      fallback,
      saving,
    });
    const keptTabs = failedTabs.filter((f) => f.kept).length;
    const droppedTabs = failedTabs.length - keptTabs;
    const unreadable = loaded?.unreadableTabs.length ?? 0;
    const notes = [
      ...(gone.size > 0
        ? [`${gone.size} saved host${gone.size === 1 ? " is" : "s are"} gone`]
        : []),
      ...(unreadable > 0 ? [`${tabCount(unreadable)} could not be read`] : []),
      ...(keptTabs > 0
        ? [`${tabCount(keptTabs)} did not load and ${keptTabs === 1 ? "is" : "are"} kept as saved`]
        : []),
      ...(droppedTabs > 0
        ? [
            `${tabCount(droppedTabs)} could not be kept by the store and ${droppedTabs === 1 ? "stays" : "stay"} as saved`,
          ]
        : []),
      ...(skipped > 0 ? [`${tabCount(skipped)} did not fit under the pane limit`] : []),
    ];
    this.#stopSaving?.();
    this.#stopSaving = undefined;
    // What did not come back is still in the store. Saving now would replace
    // it, so this window keeps its changes to itself. Unreadable tabs are
    // only those whose placeholder entered the workspace. A failed tab the
    // store can hold is written back by the backend and does not turn saving
    // off; one it refuses (`kept` false) would be dropped by the next save,
    // so it does.
    if (failed !== undefined || unreadable > 0 || skipped > 0 || droppedTabs > 0) {
      const why =
        failed === undefined
          ? `Restored tabs: ${notes.join("; ")}`
          : `The open tabs could not be restored: ${failed}`;
      this.hosts.notify(
        `${why}. Tabs in this window are not saved, so the kept ones stay as they are`,
      );
      return result(false);
    }
    if (notes.length > 0) this.hosts.notify(`Restored tabs: ${notes.join("; ")}`);
    return result(true);
  }

  /**
   * Saves the open tabs on every change, from now on. Called once a restore
   * is settled and only when something usable is open: a snapshot held for
   * retry (nothing usable opened, or unreadable) is never written over, and
   * a save is never queued before that is known.
   */
  #startSaving(client: WorkspacesClient): void {
    this.#stopSaving?.();
    this.#stopSaving = undefined;
    const saver = new WorkspaceSaver(client, () =>
      workspaceSpecOf(
        this.workspace.getSharedSnapshot(),
        (pane) => this.workspace.terminal(pane)?.spec,
        (pane) => this.runtimeTabs.isDetached(pane),
      ),
    );
    this.#drainWorkspace = () => saver.drain();
    const stop = this.workspace.subscribe(() => saver.changed());
    this.#specChanged = () => saver.changed();
    this.runtimeTabs.onKeptChange = this.#specChanged;
    this.#stopSaving = () => {
      stop();
      this.#specChanged = undefined;
      this.#drainWorkspace = undefined;
      this.runtimeTabs.onKeptChange = undefined;
    };
    saver.changed();
    // A change still on its way when the window closes reaches the backend
    // before its last write.
    client
      .onClose(async () => {
        await Promise.all([saver.drain(), this.workspace.drainPaneRatios()]);
      })
      .catch((error: unknown) => {
        console.warn("could not watch for the window closing", error);
      });
  }

  get namedWorkspaces(): WorkspacesClient | undefined {
    return this.#workspaceClient;
  }

  setWorkspaceAction(action: WorkspaceAction | undefined): void {
    this.#set({ ...this.#state, workspaceAction: action });
  }

  async saveNamedWorkspace(name: string): Promise<void> {
    if (!this.#workspaceClient) throw new Error("Workspace storage is unavailable.");
    await this.#workspaceClient.saveNamed(
      name,
      workspaceSpecOf(
        this.workspace.getSharedSnapshot(),
        (pane) => this.workspace.terminal(pane)?.spec,
        (pane) => this.runtimeTabs.isDetached(pane),
      ),
    );
  }

  #switchingNamed = false;

  async openNamedWorkspace(id: string): Promise<void> {
    if (this.#switchingNamed) throw new Error("Another workspace is opening.");
    this.#switchingNamed = true;
    try {
      const client = this.#workspaceClient;
      if (!client) throw new Error("Workspace storage is unavailable.");
      const loaded = await client.loadNamed(id);
      if (loaded.failedTabs.length) throw new Error(loaded.failedTabs[0]!.why);
      await this.#drainWorkspace?.();
      if (this.#workspaceClient !== client || this.#state.workspaceAction !== "open") return;
      this.#planNamedSwitch(loaded);
      const opening: Promise<void>[] = [];
      this.workspace.forEachTerminal((terminal) => opening.push(terminal.waitForRuntimeOpen()));
      try {
        await Promise.all(opening);
      } catch (error) {
        // A prompt can arrive after the user hid the tab that owns it. Reveal it
        // before detaching anything so its original connection can finish.
        for (const tab of this.workspace.getSnapshot().tabs) {
          const pending = paneIds(tab.root).find((paneId) => {
            const pane = this.workspace.terminal(paneId);
            return (
              (pane?.spec.kind === "runtime" || pane?.spec.kind === "runtime-new") &&
              pane.getPrompt()
            );
          });
          if (pending) {
            this.setWorkspaceAction(undefined);
            this.showTab(tab.id);
            this.workspace.focusPane(pending);
            this.#toast("Answer the SSH prompt, then open the workspace again.");
            return;
          }
        }
        throw error;
      }
      await this.runtimeTabs.detachForWorkspaceSwitch();
      const releasing: Promise<void>[] = [];
      this.workspace.forEachTerminal((terminal) =>
        releasing.push(terminal.releaseRuntimeForSwitch()),
      );
      const outcomes = await Promise.allSettled(releasing);
      const failure = outcomes.find((outcome) => outcome.status === "rejected");
      if (failure)
        throw new Error(`Could not detach the current session: ${messageOf(failure.reason)}`);
      if (this.#workspaceClient !== client || this.#state.workspaceAction !== "open") return;
      // A process can exit or a tab can change while the backend detaches its client.
      for (
        let pending = this.broadcast.clearForLayoutChange();
        pending;
        pending = this.broadcast.clearForLayoutChange()
      ) {
        // oxlint-disable-next-line no-await-in-loop -- a pane may rejoin while a previous removal is pending.
        await pending;
        if (this.#workspaceClient !== client || this.#state.workspaceAction !== "open") return;
      }
      const reuse = this.#planNamedSwitch(loaded);
      this.#stopSaving?.();
      this.#heldWorkspace = undefined;
      this.workspace.leaveLayout(keepTerminalOnSwitch);
      const result = this.#openSaved(loaded, undefined, reuse);
      if (result.saving) this.#startSaving(client);
      this.start.setRestore({ kind: "open" });
      this.closeStart();
    } finally {
      this.#switchingNamed = false;
    }
  }

  #planNamedSwitch(loaded: LoadedWorkspaceView): ReadonlyMap<string, PaneId> {
    const ports = new Map<
      string,
      { id: PaneId; port: Extract<SessionSpec, { kind: "serial" }>["port"] }
    >();
    const remember = (id: PaneId, controller: TerminalController) => {
      const spec = controller.spec;
      if (spec.kind === "serial" && keepTerminalOnSwitch(controller)) {
        ports.set(serialDevice(spec.port.path), { id, port: spec.port });
      }
    };
    for (const { paneId, terminal } of this.workspace.getRetainedTerminals())
      remember(paneId, terminal);
    for (const tab of this.workspace.getSharedSnapshot().tabs) {
      for (const id of paneIds(tab.root)) {
        const terminal = this.workspace.terminal(id);
        if (terminal) remember(id, terminal);
      }
    }
    // An empty snapshot opens a fresh Home terminal.
    let need = loaded.workspace.tabs.length === 0 ? 1 : 0;
    const requested = new Set<string>();
    const reuse = new Map<string, PaneId>();
    const visit = (tree: PaneTreeSpec) => {
      if (tree.kind === "split") {
        tree.children.forEach(visit);
        return;
      }
      need++;
      if (tree.launch.kind !== "serial") return;
      const port = tree.launch.port;
      const device = serialDevice(port.path);
      if (requested.has(device))
        throw new Error(`The saved workspace opens ${port.path} more than once.`);
      requested.add(device);
      const existing = ports.get(device);
      if (!existing) return;
      const current = existing.port;
      if (
        current.baud !== port.baud ||
        current.dataBits !== port.dataBits ||
        current.parity !== port.parity ||
        current.stopBits !== port.stopBits ||
        current.flow !== port.flow ||
        (current.encoding ?? null) !== (port.encoding ?? null)
      ) {
        throw new Error(
          `The running terminal on ${port.path} uses different settings. Return to that terminal and close it before opening this workspace.`,
        );
      }
      reuse.set(device, existing.id);
    };
    for (const tab of loaded.workspace.tabs) if (tab.kind !== "diff") visit(tab.tree);
    if (need - reuse.size + this.workspace.retainedCount(keepTerminalOnSwitch) > MAX_PANES) {
      throw new Error(
        "The saved workspace and the running terminals exceed the pane limit. Close a terminal before opening this workspace.",
      );
    }
    return reuse;
  }

  /** The history client, when this window keeps one. */
  get history(): HistoryClient | undefined {
    return this.#history;
  }

  /** Types `text` into the focused terminal without running it. */
  insertText(text: string): void {
    // Bracketed paste: a shell takes it as text, not as keys to run.
    this.activeController()?.terminal.paste(text);
    this.focusActivePane();
  }

  /** Opens the vault, then runs `retry` once it is unlocked. Retries at
   * once when the vault is already open, for example from another pane. */
  unlockVaultThen(retry: () => void): void {
    void this.vault.retryOrAsk(retry, () => {
      this.#afterUnlock = retry;
      this.legacy.open("vault");
    });
  }

  /** The vault dialog unlocked the vault: run what waited for it. */
  vaultUnlocked(): void {
    const retry = this.#afterUnlock;
    if (!retry) return;
    this.legacy.close("vault");
    retry();
  }

  /**
   * Where the host tree lists a tab: under the host its sessions run on
   * (rule H1). A tab kept in Home whose panes all reach one saved host
   * lists under that host, with no project there. The tab model needs a
   * project, and Home is on This computer only, so a connection keeps Home
   * as its placement until the host has projects (M2-08). O(panes).
   */
  tabPlace(tab: Tab): TabPlace {
    if (tab.host !== null) return { host: tab.host, project: tab.project };
    const reached = paneIds(tab.root).map((id) => sessionHost(this.workspace.terminal(id)?.spec));
    const first = reached[0];
    if (!first || reached.some((host) => host?.id !== first.id)) {
      return { host: null, project: tab.project };
    }
    return { host: first.id, project: null, hostLabel: first.label };
  }

  /**
   * Selects a project from the host tree: shows the tab it showed last, else
   * its first tab, else marks it picked. A project's tabs are the ones the
   * tree lists under it. O(P) for P panes.
   */
  selectProject(project: ProjectView): void {
    const { tabs } = this.workspace.getSnapshot();
    const mine = tabs.filter((t) => {
      const place = this.tabPlace(t);
      return place.host === project.host && place.project === project.id;
    });
    const last = this.#lastTab.get(placeKey(project.host, project.id));
    const tab = mine.find((t) => t.id === last) ?? mine[0];
    if (tab) {
      this.showTab(tab.id);
      return;
    }
    this.#noteRecent(project.id);
    // Its strip is empty, so no tab of another project stays shown, or
    // takes the keys meant for the shown one.
    this.workspace.deactivate();
    this.#set({ ...this.#state, pickedProject: project.id, pickedHost: undefined });
  }

  /**
   * Shows a tab the user chose and focuses its pane. A picked project gives
   * way, also when the tab was active already and the workspace sees no
   * change.
   */
  showTab(tabId: string): void {
    this.workspace.activateTab(tabId);
    if (this.workspace.activeTab?.id !== tabId) return;
    if (this.#state.pickedProject !== undefined) {
      this.#set({ ...this.#state, pickedProject: undefined });
    }
    this.focusActivePane();
  }

  showTabFromPalette(tabId: string): void {
    this.showTab(tabId);
    if (this.workspace.activeTab?.id !== tabId) return;
    this.revealTab(tabId);
  }

  /** Opens the branches containing the tab and scrolls its row into view. */
  revealTab(tabId: string): void {
    const tab = this.workspace.getSnapshot().tabs.find((entry) => entry.id === tabId);
    if (!tab) return;
    const place = this.tabPlace(tab);
    const index = indexTree(this.projects.getSnapshot().projects, []);
    const { host, project } = revealOf(index, { id: tabId, ...place });
    this.tree.reveal(host, project, tabId);
  }

  /**
   * Where a tab runs, as the close question and Session info say it: its
   * host, then its project's folder, else the project's name. O(H + P).
   */
  placeLabel(tab: Tab): string {
    const place = this.tabPlace(tab);
    const host =
      place.host === null
        ? "This computer"
        : (this.hosts.getSnapshot().view.hosts.find((h) => h.id === place.host)?.label ??
          place.hostLabel ??
          "Saved host");
    const project = this.projects
      .getSnapshot()
      .projects.find((p) => p.id === place.project && p.host === place.host);
    const where = project ? project.path || project.name : undefined;
    return where ? `${host}: ${where}` : host;
  }

  /**
   * Closes a tab, first asking when that ends or detaches what runs in it.
   * A tab whose sessions all ended or never opened closes at once. O(p).
   */
  requestCloseTab(tabId: string): void {
    const tab = this.workspace.getSnapshot().tabs.find((t) => t.id === tabId);
    if (!tab) return;
    const impact = this.tabCloseImpact(tab);
    if (!impact.ask) {
      this.workspace.closeTab(tabId);
      this.focusActivePane();
      return;
    }
    const endPanes = this.#runtimeEndPanes(paneIds(tab.root));
    this.#set({ ...this.#state, closing: { tabId, impact, endPanes } });
  }

  /**
   * Closes the focused pane of the active tab, first asking as Close tab
   * does when that ends or detaches what runs in it. The last pane closes
   * its tab, so that question is Close tab's. O(p).
   */
  requestClosePane(): void {
    const tab = this.workspace.activeTab;
    if (!tab) return;
    if (tab.root.kind === "pane") {
      this.requestCloseTab(tab.id);
      return;
    }
    const paneId = tab.focused;
    const impact = closeImpact([this.#closingPane(paneId)], "pane");
    if (!impact.ask) {
      this.workspace.closePane(paneId);
      this.focusActivePane();
      return;
    }
    const endPanes = this.#runtimeEndPanes([paneId]);
    this.#set({ ...this.#state, closing: { tabId: tab.id, paneId, impact, endPanes } });
  }

  tabCloseImpact(tab: Tab): CloseImpact {
    return closeImpact(paneIds(tab.root).map((id) => this.#closingPane(id)));
  }

  /** Saves the removal before closing the tabs the user confirmed. */
  async removeProject(project: ProjectView, confirmedTabs: readonly string[]): Promise<void> {
    await this.projects.remove(project.id);
    for (const tab of this.workspace.getSnapshot().tabs) {
      if (!confirmedTabs.includes(tab.id)) continue;
      const place = this.tabPlace(tab);
      if (place.host === project.host && place.project === project.id) {
        this.workspace.closeTab(tab.id);
      }
    }
    this.#lastTab.delete(placeKey(project.host, project.id));
    if (this.#state.pickedProject === project.id) {
      this.#set({ ...this.#state, pickedProject: undefined });
    }
  }

  /** One pane as the close question sees it. O(1). */
  #closingPane(paneId: PaneId): ClosingPane {
    const terminal = this.workspace.terminal(paneId);
    const status = terminal?.getStatus();
    const detached =
      this.runtimeTabs.isDetached(paneId) ||
      (terminal?.spec?.kind === "runtime" && terminal.spec.detached === true);
    return {
      spec: terminal?.spec,
      live: isLive(status?.kind),
      cached: status?.kind === "cached" || (status?.kind === "failed" && status.afterLoss === true),
      ...(detached ? { detached: true } : {}),
    };
  }

  /**
   * Answers the close question: `cancel` keeps everything open, `detach` or
   * `close` closes the tab or pane (detaching persistent sessions), and `end`
   * ends each distinct live runtime session on the host before closing.
   */
  async answerCloseTab(choice: CloseChoice): Promise<void> {
    const closing = this.#state.closing;
    if (!closing || closing.ending) return;
    if (choice === "cancel") {
      this.#set({ ...this.#state, closing: undefined });
      this.focusActivePane();
      return;
    }
    const finishClose = () => {
      if (closing.paneId !== undefined) this.workspace.closePane(closing.paneId);
      else this.workspace.closeTab(closing.tabId);
      this.focusActivePane();
    };
    if (choice === "detach" || choice === "close") {
      this.#set({ ...this.#state, closing: undefined });
      finishClose();
      return;
    }
    const tab = this.workspace.getSnapshot().tabs.find((t) => t.id === closing.tabId);
    const currentPanes =
      tab === undefined
        ? []
        : this.#runtimeEndPanes(
            closing.paneId === undefined ? paneIds(tab.root) : [closing.paneId],
          );
    const targets = new Set([...currentPanes, ...closing.endPanes]);
    if (targets.size === 0) {
      this.#set({ ...this.#state, closing: undefined });
      finishClose();
      return;
    }
    this.#set({ ...this.#state, closing: { ...closing, ending: true } });
    const stillMine = () => this.#state.closing?.endPanes === closing.endPanes;
    try {
      const seen = new Set<string>();
      for (const paneId of targets) {
        if (!stillMine()) return;
        const terminal = this.workspace.terminal(paneId);
        if (terminal?.spec.kind === "runtime-new") {
          const { label } = terminal.spec;
          // oxlint-disable-next-line no-await-in-loop -- a create may already own a host session
          await terminal.waitForOpenOrPrompt();
          if (!stillMine()) return;
          if (terminal.spec.kind === "runtime-new") {
            this.#toast(`${label}: could not confirm the session ended; the next scan decides`);
            this.#set({ ...this.#state, closing: undefined });
            this.focusActivePane();
            return;
          }
        }
        const key = this.runtimeTabs.sessionKeyOf(paneId);
        if (key === undefined || seen.has(key)) continue;
        seen.add(key);
        // oxlint-disable-next-line no-await-in-loop -- end sessions sequentially so SSH prompts never overlap
        const outcome = await this.runtimeTabs.end(paneId, (prompt, withdrawn) =>
          this.#askClosePrompt(closing, prompt, withdrawn),
        );
        if (outcome.kind === "cancelled" || outcome.kind === "failed") {
          if (stillMine()) {
            this.#set({ ...this.#state, closing: undefined });
            this.focusActivePane();
          }
          return;
        }
      }
      if (!stillMine()) return;
      this.#set({ ...this.#state, closing: undefined });
      finishClose();
    } finally {
      if (stillMine() && this.#state.closing?.ending) {
        this.#cancelClosePrompt?.();
        this.#set({ ...this.#state, closing: undefined });
      }
    }
  }

  /**
   * Live runtime panes, including creates whose verified key has yet to arrive. O(p).
   */
  #runtimeEndPanes(candidates: readonly PaneId[]): PaneId[] {
    const targets: PaneId[] = [];
    for (const paneId of candidates) {
      const terminal = this.workspace.terminal(paneId);
      const spec = terminal?.spec;
      if (!terminal || !isLive(terminal.getStatus().kind)) continue;
      if (spec?.kind !== "runtime" && spec?.kind !== "runtime-new") continue;
      if (
        this.runtimeTabs.isDetached(paneId) ||
        (spec.kind === "runtime" && spec.detached === true)
      ) {
        continue;
      }
      targets.push(paneId);
    }
    return targets;
  }

  #askClosePrompt(
    token: { readonly tabId: string; readonly paneId?: PaneId },
    prompt: PromptKind,
    withdrawn?: AbortSignal,
  ): Promise<AnswerSpec> {
    const current = this.#state.closing;
    if (
      withdrawn?.aborted ||
      !current ||
      current.tabId !== token.tabId ||
      current.paneId !== token.paneId
    ) {
      return Promise.resolve({ kind: "cancel" });
    }
    return new Promise((resolve) => {
      let settled = false;
      const respond = (answer: AnswerSpec) => {
        if (settled) return;
        settled = true;
        if (this.#cancelClosePrompt === cancel) this.#cancelClosePrompt = undefined;
        const state = this.#state.closing;
        if (
          state &&
          state.tabId === token.tabId &&
          state.paneId === token.paneId &&
          state.prompt?.answer === respond
        ) {
          const { prompt: _cleared, ...rest } = state;
          this.#set({ ...this.#state, closing: rest });
        }
        resolve(answer);
      };
      const cancel = () => respond({ kind: "cancel" });
      this.#cancelClosePrompt = cancel;
      withdrawn?.addEventListener("abort", cancel, { once: true });
      this.#set({
        ...this.#state,
        closing: { ...current, prompt: { prompt, answer: respond } },
      });
    });
  }

  /**
   * Shows only the focused pane of a split tab, or all its panes again. The
   * layout, its sizes and every session stay as they are. O(1).
   */
  toggleMaximize(tabId: string | undefined = this.workspace.activeTab?.id): void {
    if (tabId === undefined) return;
    const tab = this.workspace.getSnapshot().tabs.find((t) => t.id === tabId);
    if (!tab) return;
    if (this.#state.maximized === tabId) {
      this.#set({ ...this.#state, maximized: undefined });
    } else if (tab.root.kind === "split") {
      // A question in a pane it would hide would go unseen.
      const asking = paneIds(tab.root).some(
        (pane) => pane !== tab.focused && asksUser(this.workspace.terminal(pane)),
      );
      if (asking) {
        this.#toast("Another pane in this tab is waiting for an answer");
        return;
      }
      this.#maximizedPane = tab.focused;
      this.#set({ ...this.#state, maximized: tabId });
    }
    this.focusActivePane();
  }

  /** Shows the Session info of a tab, or hides it with `undefined`. */
  showSessionInfo(tabId: string | undefined): void {
    if (this.#state.sessionInfo === tabId) return;
    this.#set({ ...this.#state, sessionInfo: tabId });
    if (tabId === undefined) this.focusActivePane();
  }

  /**
   * Opens a terminal tab in a project: a shell of This computer in its
   * folder, or a connection to its saved host. `shell`, a path
   * {@link localShells} listed, starts that shell instead of the default
   * on This computer, for this session only. Says why when it cannot.
   */
  newTerminalIn(project: ProjectView, shell?: string, runtime?: "plain" | "tmux"): Opened {
    const placement: Placement = { host: project.host, project: project.id, kind: "terminal" };
    if (project.host === null) {
      return this.#opened(this.workspace.newTab(placement, localSpec(project.id, shell)));
    }
    const host = this.hosts.getSnapshot().view.hosts.find((h) => h.id === project.host);
    const spec = host ? this.#terminalSpec(host, project, runtime) : "the host was deleted";
    if (typeof spec === "string") {
      const opened: Opened = { ok: false, reason: `${host?.label ?? project.name}: ${spec}` };
      return this.#say(opened);
    }
    return this.#opened(
      this.workspace.newTab(
        placement,
        spec.kind === "host" || spec.kind === "runtime-new"
          ? { ...spec, project: project.id }
          : spec,
      ),
    );
  }

  /**
   * New tab in the strip's place: a terminal in the shown project, a new
   * connection for a host's tabs listed with no project, also once the last
   * of them closed, else a local terminal. `shell` picks a shell of This
   * computer for this session only, as {@link newTerminalIn} does. Says why
   * when it cannot open one. O(H + P).
   */
  async newTabHere(shell?: string): Promise<Opened> {
    return this.#openTabTarget(this.#newTabTarget(), shell);
  }

  async #openTabTarget(target: NewTabTarget, shell?: string): Promise<Opened> {
    if (target.kind === "project") return this.newTerminalIn(target.project, shell);
    if (target.kind === "host") {
      const host = this.hosts.getSnapshot().view.hosts.find((h) => h.id === target.hostId);
      const spec = host ? this.#terminalSpec(host) : "the host was deleted";
      if (typeof spec === "string") {
        return this.#say({ ok: false, reason: `${host?.label ?? target.hostLabel}: ${spec}` });
      }
      return this.connect(spec);
    }
    return this.newLocalTerminal(shell);
  }

  openTabLauncher(opener: HTMLElement, project?: ProjectView, menuId?: string): void {
    if (this.#state.tabLauncher?.at.opener === opener) {
      this.closeTabLauncher(true);
      return;
    }
    const rect = opener.getBoundingClientRect();
    const at = { x: rect.left + 16, y: rect.bottom + 2, opener };
    const target = project ? ({ kind: "project", project } as const) : this.#newTabTarget();
    this.#set({ ...this.#state, tabLauncher: { at, target, menuId, fromStrip: !project } });
  }

  closeTabLauncher(refocus: boolean): void {
    const launcher = this.#state.tabLauncher;
    if (!launcher) return;
    this.#set({ ...this.#state, tabLauncher: undefined });
    if (refocus) launcher.at.opener.focus();
  }

  /** Opens in the context named when the launcher was opened, checked again at activation. */
  async openLauncherShell(target: NewTabTarget, shell?: string): Promise<Opened> {
    const { unavailable } = this.launchPlace(target);
    if (unavailable) return this.#say({ ok: false, reason: unavailable });
    return this.#openTabTarget(target, shell);
  }

  /**
   * Where New tab opens, for the launcher's head (spec 7.2): the host, the
   * folder, and why nothing opens there when it cannot. O(H + P).
   */
  launchPlace(target: NewTabTarget): LaunchPlace {
    if (target.kind === "local") {
      const home = this.projects.getSnapshot().projects.find((p) => p.id === HOME_PROJECT);
      return { host: THIS_COMPUTER, hostId: null, path: home?.path, unavailable: undefined };
    }
    const project = target.kind === "project" ? this.#currentProject(target.project) : undefined;
    const missing = target.kind === "project" && !project ? "This project was removed" : undefined;
    const hostId = target.kind === "project" ? target.project.host : target.hostId;
    const path = project?.path;
    if (hostId === null) {
      return { host: THIS_COMPUTER, hostId, path, unavailable: missing };
    }
    const { view, status } = this.hosts.getSnapshot();
    const host = view.hosts.find((h) => h.id === hostId);
    if (!host) {
      const label = (target.kind === "host" ? target.hostLabel : undefined) ?? "Saved host";
      const state =
        status === "ready" ? "deleted" : status === "failed" ? "unavailable" : "loading";
      return { host: label, hostId, path, unavailable: `${label} is ${state}` };
    }
    const spec = specFor(host);
    const reason = typeof spec === "string" ? spec : this.disconnectedReason(hostId);
    const unavailable = reason === undefined ? missing : `${host.label}: ${reason}`;
    return { host: host.label, hostId, path, unavailable };
  }

  #currentProject(project: ProjectView): ProjectView | undefined {
    return this.projects
      .getSnapshot()
      .projects.find((p) => p.id === project.id && p.host === project.host);
  }

  /**
   * What the open panes of saved host `hostId` over `protocol` observe of
   * its connection. A pane opened over another protocol, before the host's
   * protocol changed, is not one of them:
   * how many run, how many are opening, whether one lost its connection,
   * whether one failed to connect, and how many failed panes a retry can
   * open again. The same counts return the same object, so a view can read
   * it as a store snapshot. O(T) for T terminals.
   */
  hostSessions(hostId: string, protocol: PaneProtocol): HostSessions {
    let live = 0;
    let opening = 0;
    let lost = false;
    let failed = false;
    let retryable = 0;
    this.workspace.forEachTerminal((terminal) => {
      if (!paneOf(terminal.spec, hostId, protocol)) return;
      const status = terminal.getStatus();
      if (status.kind === "failed") retryable += 1;
      if (status.kind === "running") live += 1;
      else if (status.kind === "starting") opening += 1;
      else if (
        status.kind === "cached" ||
        (status.kind === "exited" && status.lost) ||
        (status.kind === "failed" && status.afterLoss)
      ) {
        lost = true;
      } else if (status.kind === "failed") {
        failed = true;
      }
    });
    const key = `${protocol}\n${hostId}`;
    const seen = this.#sessionsSeen.get(key);
    if (
      seen?.live === live &&
      seen.opening === opening &&
      seen.lost === lost &&
      seen.failed === failed &&
      seen.retryable === retryable
    ) {
      return seen;
    }
    const next = { live, opening, lost, failed, retryable };
    this.#sessionsSeen.set(key, next);
    return next;
  }

  /**
   * Opens again every pane of saved host `hostId` over `protocol` whose
   * session failed or lost its connection, through that pane's own open. A pane after
   * a loss keeps its screen. Running, opening and ended panes are left as
   * they are, and the keyboard stays where it is. Returns how many it
   * started. O(T) for T terminals.
   */
  retryFailedPanes(hostId: string, protocol: PaneProtocol): number {
    let started = 0;
    this.workspace.forEachTerminal((terminal) => {
      if (!paneOf(terminal.spec, hostId, protocol)) return;
      if (terminal.getStatus().kind !== "failed") return;
      terminal.retry({ focus: false });
      if (terminal.getStatus().kind === "starting") started += 1;
    });
    return started;
  }

  /**
   * Calls `listener` when a pane of `hostId` over `protocol` changes status
   * or the panes change. The panes watched follow the workspace. O(T) per
   * workspace change.
   */
  watchHostSessions(hostId: string, protocol: PaneProtocol, listener: () => void): () => void {
    let panes: (() => void)[] = [];
    const watchPanes = () => {
      for (const stop of panes) stop();
      panes = [];
      this.workspace.forEachTerminal((terminal) => {
        if (paneOf(terminal.spec, hostId, protocol)) panes.push(terminal.subscribe(listener));
      });
    };
    watchPanes();
    const stopWorkspace = this.workspace.subscribe(() => {
      watchPanes();
      listener();
    });
    return () => {
      stopWorkspace();
      for (const stop of panes) stop();
    };
  }

  /**
   * Why a saved host is not connected. The host link decides when a pane
   * watches it; otherwise a live pane outweighs a failed one, and an
   * ordinary exit gives no connection evidence.
   */
  disconnectedReason(hostId: string): string | undefined {
    let link: ConnectionView | undefined;
    this.workspace.forEachTerminal((terminal) => {
      if (savedHostId(terminal.spec) === hostId) link ??= connectionOf(terminal.hostLink);
    });
    if (link) return linkReason(link);
    let connected = false;
    let reason: string | undefined;
    this.workspace.forEachTerminal((terminal) => {
      if (savedHostId(terminal.spec) !== hostId) return;
      const status = terminal.getStatus();
      if (status.kind === "running") connected = true;
      if (status.kind === "cached") {
        const connection = connectionOf(status.link);
        if (connection?.kind === "connected") {
          connected = true;
        } else if (connection?.kind === "connecting" || connection?.kind === "reconnecting") {
          reason = "disconnected, reconnecting";
        } else {
          reason ??=
            connection?.kind === "disabled" ? "the host is disabled" : "the connection was lost";
        }
      }
      if (status.kind === "exited" && status.lost) reason ??= "the connection was lost";
      if (
        status.kind === "failed" &&
        (status.afterLoss ||
          status.code === "connect_failed" ||
          status.code === "auth_failed" ||
          status.code === "host_key_changed" ||
          status.code === "host_key_revoked")
      ) {
        reason ??= status.message;
      }
    });
    return connected ? undefined : reason;
  }

  /**
   * The shells a new terminal on This computer may start, the default
   * first (spec 7.2-R2). Read whenever the launcher opens, so preflight
   * refreshes and default changes are visible immediately. Empty
   * when they cannot be read: the default shell still opens.
   */
  localShells(): Promise<LocalShellView[]> {
    return (this.#sessions.localShells?.() ?? Promise.resolve([])).catch(() => []);
  }

  /** Checks only after this explicit Host tools action. Cached reads never run probes. */
  async checkEnvironment(host: string | null, label: string): Promise<void> {
    if (!this.preflight) return;
    try {
      const inventory = await this.preflight.run(host);
      this.hosts.notify(environmentSummary(label, inventory.probes));
    } catch (error) {
      this.hosts.notify(`${label}: Check failed: ${messageOf(error)}`);
    }
  }

  /** Opens Settings on the Terminal group, scoped to a saved host; App for This computer. */
  openHostSettings(hostId: string | null): void {
    this.settings.open({ group: "terminal", ...(hostId === null ? {} : { host: hostId }) });
  }

  /** Where New tab opens. O(H + P). */
  #newTabTarget(): NewTabTarget {
    const active = this.workspace.activeTab;
    const { pickedProject: picked, pickedHost } = this.#state;
    const projects = this.projects.getSnapshot().projects;
    const shown = projects.find((p) => p.id === picked);
    const place: TabPlace | undefined = active
      ? this.tabPlace(active)
      : shown
        ? { host: shown.host, project: shown.id }
        : pickedHost && {
            host: pickedHost.id,
            project: null,
            ...(pickedHost.label === undefined ? {} : { hostLabel: pickedHost.label }),
          };
    const project =
      place?.project === null
        ? undefined
        : projects.find((p) => p.id === place?.project && p.host === place.host);
    if (project) return { kind: "project", project };
    if (place && place.project === null && place.host !== null) {
      return { kind: "host", hostId: place.host, hostLabel: place.hostLabel };
    }
    return { kind: "local" };
  }

  /** Connects to a saved host in a new tab, or says why it cannot. */
  connectHost(host: HostView): Opened {
    const spec = this.#terminalSpec(host);
    if (typeof spec === "string") {
      this.hosts.notify(`${host.label}: ${spec}`);
      return { ok: false, reason: spec };
    }
    return this.connect(spec);
  }

  /**
   * Loads this device's sidebar from `state.db`. A device with none keeps
   * the form an older build left and saves it, so the choice moves into
   * `state.db` once. A change the user made while it loaded wins. A failed
   * load keeps the sidebar showing as it is and says why.
   */
  async loadSidebar(): Promise<void> {
    if (!this.#layout) return;
    let saved: unknown;
    try {
      saved = await this.#layout.sidebar();
    } catch (error) {
      this.hosts.notify(`The sidebar layout could not be read: ${messageOf(error)}`);
      return;
    }
    if (this.#sidebarTouched) return;
    const sidebar = sanitize(saved);
    if (sidebar) this.#set({ ...this.#state, sidebar });
    else void this.#saveSidebar(this.#state.sidebar);
  }

  /**
   * Sets the sidebar's form and the tree's width, the width clamped, and
   * saves them for this device. O(1); saves run one at a time and only the
   * latest waiting one is written. The same layout again saves nothing,
   * unless the last save failed: then it is written again.
   */
  setSidebar(next: SidebarLayout): void {
    const sidebar = { form: next.form, width: clampWidth(next.width) };
    this.#sidebarTouched = true;
    const now = this.#state.sidebar;
    const same = now.form === sidebar.form && now.width === sidebar.width;
    if (same && !this.#sidebarSave.unsaved) return;
    if (!same) this.#set({ ...this.#state, sidebar });
    void this.#saveSidebar(sidebar);
  }

  setSidebarForm(form: SidebarForm): void {
    this.setSidebar({ ...this.#state.sidebar, form });
  }

  /** Resolves whether `sidebar` is stored; true when there is no store to write to. */
  #saveSidebar(sidebar: SidebarLayout): Promise<boolean> {
    return this.#layout ? this.#sidebarSave.save(sidebar) : Promise.resolve(true);
  }

  /**
   * Loads this device's Inspector width from `state.db`. A device with none
   * keeps the default. A change the user made while it loaded wins. A failed
   * load keeps the default and says why.
   */
  async loadInspector(): Promise<void> {
    if (!this.#layout) return;
    let saved: { width?: unknown } | null;
    try {
      saved = await this.#layout.inspector();
    } catch (error) {
      this.hosts.notify(`The Inspector layout could not be read: ${messageOf(error)}`);
      return;
    }
    if (this.#inspectorTouched || typeof saved?.width !== "number") return;
    this.#set({ ...this.#state, inspectorWidth: clampInspector(saved.width) });
  }

  /**
   * Sets the Inspector's width, clamped to 200 to 460 px, and saves it for
   * this device. O(1); saves run one at a time and only the latest waiting
   * one is written. The same width again saves nothing, unless the last save
   * failed: then it is written again.
   */
  setInspectorWidth(width: number): void {
    const next = clampInspector(width);
    this.#inspectorTouched = true;
    const same = this.#state.inspectorWidth === next;
    if (same && !this.#inspectorSave.unsaved) return;
    if (!same) this.#set({ ...this.#state, inspectorWidth: next });
    void this.#saveInspector(next);
  }

  /** Resolves whether `width` is stored; true when there is no store to write to. */
  #saveInspector(width: number): Promise<boolean> {
    return this.#layout ? this.#inspectorSave.save(width) : Promise.resolve(true);
  }

  /**
   * Reset layout (spec 7.5-R2): the sidebar back to the tree at its default
   * width, the Inspector at its default width, every split of every tab
   * even, and a maximised pane back among its tab's. Sizes only: every tab
   * and session stays, and so do the open branches of the tree. Both panel
   * widths are written for this device whatever the panels show, so Reset
   * again retries a write that failed. A toast says what was reset once both
   * are stored, or that a restart would bring the old sizes back. A panel
   * changed before the writes end wins, and the toast is left out: it would
   * describe sizes the panels no longer have. O(n) in the panes of all tabs.
   */
  async resetLayout(): Promise<void> {
    this.#sidebarTouched = true;
    this.#inspectorTouched = true;
    this.#set({
      ...this.#state,
      sidebar: DEFAULT_SIDEBAR,
      inspectorWidth: INSPECTOR_WIDTH,
      maximized: undefined,
    });
    const layoutRevision = this.workspace.layoutRevision;
    const saved = await Promise.all([
      this.workspace.balanceAll().then(
        () => true,
        () => false,
      ),
      this.#saveSidebar(DEFAULT_SIDEBAR),
      this.#saveInspector(INSPECTOR_WIDTH),
    ]);
    // A later change replaced a default before it was written, and its own
    // save says if it fails.
    const { sidebar, inspectorWidth } = this.#state;
    const moved =
      this.workspace.layoutRevision !== layoutRevision ||
      sidebar.form !== DEFAULT_SIDEBAR.form ||
      sidebar.width !== DEFAULT_SIDEBAR.width ||
      inspectorWidth !== INSPECTOR_WIDTH;
    if (moved) return;
    this.#toast(
      saved.every(Boolean)
        ? "Layout reset: the sidebar, the Inspector and every split are back to their default sizes. Your tabs stay open."
        : "Layout reset for now, but the panel sizes could not be saved, so a restart brings the old ones back. Choose Reset layout again to retry.",
    );
  }

  /** The frame's layout changed. A sheet that no longer applies closes. */
  setFrameMode(mode: FrameMode): void {
    if (this.#state.frameMode === mode) return;
    this.workspace.setLayoutClass(mode === "narrow" ? "phone" : "desktop");
    this.#set({
      ...this.#state,
      frameMode: mode,
      navSheet: mode === "narrow" && this.#state.navSheet,
    });
  }

  setNavSheet(open: boolean): void {
    if (this.#state.navSheet === open) return;
    this.#set({ ...this.#state, navSheet: open });
  }

  /**
   * Shows the tree where the user sees it: the sheet of a narrow window,
   * which saves nothing, else the docked tree, which is saved. With
   * `focus`, the tree's search takes the keyboard.
   */
  showTree(focus = false): void {
    if (this.#state.frameMode === "narrow") this.setNavSheet(true);
    else this.setSidebarForm("tree");
    if (focus) this.#set({ ...this.#state, treeFocus: this.#state.treeFocus + 1 });
  }

  /**
   * `hosts.toggle`: a narrow window opens or closes the tree's sheet over
   * the rail; else the sidebar switches between the tree and the rail. The
   * sidebar never disappears.
   */
  toggleSidebar(): void {
    const { frameMode, navSheet, sidebar } = this.#state;
    if (frameMode === "narrow") this.setNavSheet(!navSheet);
    else this.setSidebarForm(sidebar.form === "tree" ? "rail" : "tree");
  }

  /**
   * Add host from where the tree is not shown: the tree shows, in the
   * sheet of a narrow window, and its dialog opens in `mode`.
   */
  addHost(mode: AddHostMode = "create"): void {
    if (this.#state.addingHost) return;
    this.#set({
      ...this.#state,
      addingHost: true,
      addHostMode: mode,
      navSheet: this.#state.frameMode === "narrow" || this.#state.navSheet,
    });
  }

  openHostTools(id: string | null, edit = false, section?: "Tunnels"): void {
    if (id !== null && !this.hosts.getSnapshot().view.hosts.some((host) => host.id === id)) return;
    this.settings.controller.close();
    this.#set({ ...this.#state, hostTools: { host: id, edit, ...(section && { section }) } });
  }

  /**
   * Opens Host tools at the form of group `id`, or of a new group when `id`
   * is null, with `host` as the target. A group with no host is reached here.
   */
  editGroupInHostTools(id: string | null, host: string | null = null): void {
    const { view } = this.hosts.getSnapshot();
    if (id !== null && !view.groups.some((group) => group.id === id)) return;
    if (host !== null && !view.hosts.some((item) => item.id === host)) return;
    this.settings.controller.close();
    this.#set({ ...this.#state, hostTools: { host, edit: false, group: id } });
  }

  closeHostTools(): void {
    this.#set({ ...this.#state, hostTools: undefined });
  }

  /** The editor that `addHost` opened closed. */
  addHostDone(): void {
    if (!this.#state.addingHost) return;
    this.#set({ ...this.#state, addingHost: false });
  }

  /**
   * Opens a session in a new tab in Home on This computer. At the pane
   * limit it opens nothing and says why.
   */
  connect(spec: SessionSpec): Opened {
    return this.#opened(this.workspace.newTab(HOME_TERMINAL, spec));
  }

  /**
   * Opens a shell of This computer in Home, whatever tab is active: the
   * Start row promises the home folder. At the pane limit it opens nothing
   * and says why.
   */
  openHomeTerminal(): Opened {
    return this.connect({ kind: "local", project: HOME_PROJECT });
  }

  /**
   * Opens a shell of This computer in a new terminal tab: in the active
   * tab's project when that tab is on This computer and the project is
   * still in the list, else in Home. A list that cannot be read leaves the
   * choice to the backend, which refuses a project that is gone. At the
   * pane limit it opens nothing and says why. The active tab is read again
   * once the list is in, since another tab may be active by then. Cost: one
   * list read, O(P) for P projects, when the tab is in a project other than
   * Home.
   */
  async newLocalTerminal(shell?: string): Promise<Opened> {
    const activeProject = (): string => {
      const active = this.workspace.activeTab;
      return active?.host === null ? active.project : HOME_PROJECT;
    };
    let project = activeProject();
    if (project !== HOME_PROJECT && this.#projects) {
      const listed = await this.#projects.list().then(
        (projects) => projects,
        () => null,
      );
      project = activeProject();
      const gone =
        listed !== null &&
        project !== HOME_PROJECT &&
        !listed.some((p) => p.id === project && p.host === null);
      if (gone) project = HOME_PROJECT;
    }
    const placement: Placement = { host: null, project, kind: "terminal" };
    return this.#opened(this.workspace.newTab(placement, localSpec(project, shell)));
  }

  /**
   * Splits the focused pane. At the pane limit it opens nothing and says
   * why.
   */
  splitPane(direction: Direction): Opened {
    const tab = this.workspace.activeTab;
    if (tab && this.#workArea) {
      // The panes keep their minimum sizes: a split they cannot fit opens nothing.
      const next = splitLayout(tab.root, tab.focused, direction, "\u0000pane", "\u0000split");
      const room = direction === "row" ? this.#workArea.width : this.#workArea.height;
      if (minSpan(next, direction) > room) {
        return this.#say({ ok: false, reason: NO_ROOM[direction] });
      }
    }
    // The new pane shows beside the others, so a maximised pane gives way.
    if (this.#state.maximized !== undefined) this.#set({ ...this.#state, maximized: undefined });
    return this.#opened(this.workspace.split(direction));
  }

  #opened(opened: Opened): Opened {
    if (opened.ok) this.focusActivePane();
    return this.#say(opened);
  }

  /** Where the panes of the shown tab are drawn, in px; splits are judged against it. */
  setWorkArea = (space: { width: number; height: number }): void => {
    this.#workArea = space;
  };

  /**
   * A pane is watched while the user can see it: in the shown tab, and not
   * hidden by a maximised pane. The others collect activity. O(P), P ≤ 64.
   */
  #syncWatched(): void {
    const { tabs, activeTabId } = this.workspace.getSnapshot();
    const { maximized } = this.#state;
    for (const tab of tabs) {
      for (const pane of paneIds(tab.root)) {
        this.workspace
          .terminal(pane)
          ?.setWatched(tab.id === activeTabId && (maximized !== tab.id || pane === tab.focused));
      }
    }
  }

  /**
   * A pane hidden by a maximised tab that asks a question (a password, a
   * failed connect, a production check) shows every pane again, so the
   * question is seen and can take focus. Focus stays where it was. O(p).
   */
  #surface(paneId: PaneId): void {
    const { maximized } = this.#state;
    if (maximized === undefined) return;
    const tab = this.workspace.getSnapshot().tabs.find((t) => t.id === maximized);
    if (!tab || tab.focused === paneId || !paneIds(tab.root).includes(paneId)) return;
    if (asksUser(this.workspace.terminal(paneId))) {
      this.#set({ ...this.#state, maximized: undefined });
    }
  }

  /**
   * Hands the app-wide toast a message about the workspace, which shows
   * whatever form the sidebar has. Held until a view listens, the last
   * four, as the toast shows. O(l) listeners.
   */
  #toast(message: string): void {
    if (this.#toastListeners.size === 0) {
      this.#toastsHeld.push(message);
      this.#toastsHeld.splice(0, this.#toastsHeld.length - TOASTS_HELD);
      return;
    }
    for (const listener of this.#toastListeners) listener(message);
  }

  /** Shows `message` in the app-wide toast, as Settings does for a choice it saved. */
  toast(message: string): void {
    this.#toast(message);
  }

  /** Calls `listener` with each workspace message for the toast, held ones first. */
  onToast = (listener: (message: string) => void): (() => void) => {
    this.#toastListeners.add(listener);
    for (const message of this.#toastsHeld.splice(0)) listener(message);
    return () => {
      this.#toastListeners.delete(listener);
    };
  };

  /** Says why an open was refused. */
  #say(opened: Opened): Opened {
    if (!opened.ok) this.#toast(opened.reason);
    return opened;
  }

  dispose(): void {
    this.automaticInput.dispose();
    this.#workspaceClient = undefined;
    // Closing the tabs below is not a change to keep.
    this.#cancelClosePrompt?.();
    this.#stopSaving?.();
    clearInterval(this.#recordingWatch);
    this.#stopQuitRefresh();
    this.#stopScheme?.();
    this.#stopLifecycle?.();
    for (const unsub of this.#linkUnsubs.values()) unsub();
    this.#linkUnsubs.clear();
    this.inventory?.dispose();
    this.tabNames.dispose();
    this.workspace.dispose();
    this.#listeners.clear();
  }

  #applyLifecycleStatus(status: LifecycleStatus): void {
    const closeBehavior = effectiveCloseBehavior(this.settings.views, status.trayAvailable);
    const minimizeBehavior = effectiveMinimizeBehavior(this.settings.views, status.trayAvailable);
    this.#set({
      ...this.#state,
      lifecycleStatus: status,
      windowMaximized: status.maximized,
      closeBehavior,
      minimizeBehavior,
    });
  }

  /** Updates tray availability without overwriting live window maximize state. */
  #applyTrayAvailability(trayAvailable: boolean, linuxTrayFallback: boolean): void {
    const closeBehavior = effectiveCloseBehavior(this.settings.views, trayAvailable);
    const minimizeBehavior = effectiveMinimizeBehavior(this.settings.views, trayAvailable);
    this.#set({
      ...this.#state,
      lifecycleStatus: {
        ...this.#state.lifecycleStatus,
        trayAvailable,
        linuxTrayFallback,
        maximized: this.#state.windowMaximized,
      },
      closeBehavior,
      minimizeBehavior,
    });
  }

  #syncWindowBehaviors(): void {
    const trayAvailable = this.#state.lifecycleStatus.trayAvailable;
    const closeBehavior = effectiveCloseBehavior(this.settings.views, trayAvailable);
    const minimizeBehavior = effectiveMinimizeBehavior(this.settings.views, trayAvailable);
    if (
      closeBehavior !== this.#state.closeBehavior ||
      minimizeBehavior !== this.#state.minimizeBehavior
    ) {
      this.#set({ ...this.#state, closeBehavior, minimizeBehavior });
    }
  }

  #syncHostLinks(): void {
    const hosts = this.hosts.getSnapshot().view.hosts;
    const activeIds = new Set(hosts.filter((h) => h.protocol === "ssh").map((h) => h.id));
    this.inventory?.sync([...activeIds]);
    if (!this.hostLinks) return;
    for (const [id, unsub] of this.#linkUnsubs) {
      if (!activeIds.has(id)) {
        unsub();
        this.#linkUnsubs.delete(id);
        if (this.#state.hostLinks.has(id)) {
          const next = new Map(this.#state.hostLinks);
          next.delete(id);
          this.#set({ ...this.#state, hostLinks: next });
        }
      }
    }
    for (const id of activeIds) {
      if (this.#linkUnsubs.has(id)) continue;
      const unsub = this.hostLinks.subscribe(
        id,
        (link) => {
          const next = new Map(this.#state.hostLinks);
          next.set(id, link);
          let lastConfirmedRuntimes = this.#state.lastConfirmedRuntimes;
          let lastLive = this.#state.lastLive;
          const snapshot = snapshotOf(link);
          if (snapshot) {
            const kept = new Map(lastLive);
            kept.set(id, snapshot);
            lastLive = kept;
          }
          const live = liveState(link);
          if (live && live.runtimes.length > 0) {
            const runtime = live.runtimes.includes("herdr")
              ? "herdr"
              : live.runtimes.includes("tmux")
                ? "tmux"
                : undefined;
            if (runtime) {
              const updated = new Map(lastConfirmedRuntimes);
              updated.set(id, { runtime, observedMs: live.atMs ?? Date.now() });
              lastConfirmedRuntimes = updated;
            }
          }
          this.#set({ ...this.#state, hostLinks: next, lastConfirmedRuntimes, lastLive });
        },
        () => {},
      );
      this.#linkUnsubs.set(id, unsub);
    }
  }

  #impactWatchers = 0;

  #watchingImpact(): boolean {
    return this.#state.quitDialogOpen || this.#impactWatchers > 0;
  }

  #stopQuitRefresh(): void {
    this.#quitDialogEpoch += 1;
    this.#quitTransferInFlight = false;
    if (this.#quitRefreshTimer !== undefined) {
      clearInterval(this.#quitRefreshTimer);
      this.#quitRefreshTimer = undefined;
    }
  }

  #refreshQuitTransfers(): void {
    if (!this.files || this.#quitTransferInFlight) return;
    const epoch = this.#quitDialogEpoch;
    this.#quitTransferInFlight = true;
    void this.files
      .transfers()
      .then(
        (transfers) => {
          if (epoch !== this.#quitDialogEpoch || !this.#watchingImpact()) return;
          this.#set({ ...this.#state, quitTransfers: { kind: "ready", transfers } });
        },
        (error: unknown) => {
          if (epoch !== this.#quitDialogEpoch || !this.#watchingImpact()) return;
          this.#set({
            ...this.#state,
            quitTransfers: { kind: "error", message: messageOf(error) },
          });
        },
      )
      .finally(() => {
        if (epoch === this.#quitDialogEpoch) this.#quitTransferInFlight = false;
      });
  }

  /**
   * Keeps live host links, port forwards, and SFTP transfers refreshed while an
   * impact view (such as the app-update restart confirmation) is visible.
   */
  watchQuitImpact(): () => void {
    this.#impactWatchers += 1;
    if (this.#impactWatchers === 1 && !this.#state.quitDialogOpen) {
      this.#stopQuitRefresh();
      const quitTransfers: QuitTransfersState = this.files
        ? { kind: "loading" }
        : { kind: "ready", transfers: [] };
      this.#set({ ...this.#state, quitTransfers });
      this.#syncHostLinks();
      void this.forwards?.refresh();
      this.#refreshQuitTransfers();
      if (this.files || this.forwards) {
        this.#quitRefreshTimer = setInterval(() => {
          if (!this.#watchingImpact()) {
            this.#stopQuitRefresh();
            return;
          }
          void this.forwards?.refresh();
          this.#refreshQuitTransfers();
        }, 1000);
      }
    }
    let stopped = false;
    return () => {
      if (stopped) return;
      stopped = true;
      this.#impactWatchers = Math.max(0, this.#impactWatchers - 1);
      if (!this.#watchingImpact()) {
        this.#stopQuitRefresh();
        this.#set({ ...this.#state, quitTransfers: { kind: "ready", transfers: [] } });
      }
    };
  }

  /**
   * Requests Quit through the native lifecycle cancellation path (same as tray
   * Quit) so any pending Close probe is invalidated before opening the Quit
   * confirmation dialog.
   */
  requestQuit(): void {
    if (this.lifecycle) {
      void this.lifecycle.requestQuit().catch(() => {
        this.openQuitDialog();
      });
      return;
    }
    this.openQuitDialog();
  }

  /** Opens the Quit impact confirmation dialog and refreshes active forwards and transfers. */
  openQuitDialog(): void {
    this.#stopQuitRefresh();
    const quitTransfers: QuitTransfersState = this.files
      ? { kind: "loading" }
      : { kind: "ready", transfers: [] };
    this.#set({ ...this.#state, quitDialogOpen: true, quitTransfers });
    this.#syncHostLinks();
    void this.forwards?.refresh();
    this.#refreshQuitTransfers();
    if (this.files || this.forwards) {
      this.#quitRefreshTimer = setInterval(() => {
        if (!this.#state.quitDialogOpen) {
          this.#stopQuitRefresh();
          return;
        }
        void this.forwards?.refresh();
        this.#refreshQuitTransfers();
      }, 1000);
    }
  }

  closeQuitDialog(): void {
    if (!this.#state.quitDialogOpen) return;
    this.#stopQuitRefresh();
    this.#set({
      ...this.#state,
      quitDialogOpen: false,
      quitTransfers: { kind: "ready", transfers: [] },
    });
    this.focusActivePane();
  }

  confirmQuit(): void {
    this.#stopQuitRefresh();
    this.#set({
      ...this.#state,
      quitDialogOpen: false,
      quitTransfers: { kind: "ready", transfers: [] },
    });
    void this.lifecycle?.confirmQuit().catch((error: unknown) => {
      console.warn("quit confirm failed", error);
    });
  }

  minimizeWindow(): void {
    void this.lifecycle?.minimize().catch((error: unknown) => {
      console.warn("window minimize failed", error);
    });
  }

  toggleWindowMaximize(): void {
    if (!this.lifecycle) return;
    void this.lifecycle.toggleMaximize().then(
      (windowMaximized) =>
        this.#set({
          ...this.#state,
          windowMaximized,
          lifecycleStatus: {
            ...this.#state.lifecycleStatus,
            maximized: windowMaximized,
          },
        }),
      (error: unknown) => console.warn("window maximize failed", error),
    );
  }

  requestCloseWindow(): void {
    if (this.lifecycle) {
      void this.lifecycle.requestClose().catch((error: unknown) => {
        console.warn("window close request failed", error);
      });
      return;
    }
    if (this.#state.closeBehavior === "quit") {
      this.openQuitDialog();
    }
  }

  /** Computes the current Quit impact summary for the Quit dialog. */
  quitImpact(formatTime?: (ms: number) => string): QuitImpact {
    let activeForwards = 0;
    if (this.forwards) {
      for (const forward of this.forwards.getSnapshot().running.values()) {
        if (forward.port !== null) activeForwards += 1;
      }
    }
    return computeQuitImpact({
      tabs: this.workspace.getSnapshot().tabs,
      retained: this.workspace.getRetainedTerminals(),
      specOf: (paneId) => this.workspace.terminal(paneId)?.spec,
      hosts: this.hosts.getSnapshot().view.hosts,
      links: this.#state.hostLinks,
      inventory: this.inventory?.getSnapshot() ?? new Map(),
      lastConfirmed: this.#state.lastConfirmedRuntimes,
      activeForwards,
      transfers: this.#state.quitTransfers,
      ...(formatTime ? { formatTime } : {}),
    });
  }

  activeController(): TerminalController | undefined {
    const tab = this.workspace.activeTab;
    return tab ? this.workspace.terminal(tab.focused) : undefined;
  }

  focusActivePane(): void {
    // Wait a frame: a split or new tab mounts its view first.
    requestAnimationFrame(() => this.focusShownPane());
  }

  /**
   * Focuses the active pane, or the view over it such as the editor, now:
   * for a view already in the page, as the palette's before it runs a
   * command, so a dialog that command opens has that view as its opener.
   */
  focusShownPane(): void {
    if (this.#cover?.()) return;
    this.activeController()?.focus();
  }

  #cover: (() => boolean) | undefined;

  /**
   * A view over the work area, such as the editor, takes the focus meant for
   * the terminal it covers: `focus` moves focus into it and says whether it
   * did. Returns the call that ends the cover.
   */
  coverWorkArea(focus: () => boolean): () => void {
    this.#cover = focus;
    return () => {
      if (this.#cover === focus) this.#cover = undefined;
    };
  }

  #suggestionsFor(pane: PaneId, spec: SessionSpec | undefined): HistorySuggestionSource {
    const host = spec?.kind === "host" ? spec.hostId : "";
    const local = !spec || spec.kind === "local";
    // A default may have changed since launch. Without an explicit local
    // choice use only the running shell's integration announcement.
    const selected = spec?.kind === "local" ? spec.shell : undefined;
    return {
      current: (integratedShell) => {
        const tab = this.workspace.activeTab;
        if (
          !this.#history?.recentCommands ||
          (!local && spec?.kind !== "host") ||
          !suggestibleShell(integratedShell ?? selected) ||
          !this.vault.getSnapshot().status?.unlocked ||
          tab?.kind !== "terminal" ||
          tab.focused !== pane ||
          this.#startupTyped.get(this.workspace.terminal(pane)!) === false
        )
          return undefined;
        return host;
      },
      read: async () => {
        const history = await this.#history!.recentCommands!(host);
        const ids = new Set(
          this.hosts.getSnapshot().view.hosts.find((h) => h.id === host)?.startup,
        );
        const library = this.snippets?.getSnapshot();
        if (ids.size && library && !library.loaded && !library.error) await this.snippets?.load();
        const snippets =
          this.snippets
            ?.getSnapshot()
            .snippets.filter((s) => ids.has(s.id) && !s.variables.length)
            .map((s) => s.body) ?? [];
        return { history, snippets };
      },
      subscribe: (listener) => {
        // The workspace is constructed before its first pane.
        const stops = [
          this.vault.subscribe(listener),
          this.hosts.subscribe(listener),
          this.workspace.subscribe(listener),
        ];
        if (this.snippets) stops.push(this.snippets.subscribe(listener));
        return () => {
          for (const stop of stops) stop();
        };
      },
    };
  }

  /** Where one terminal's commands go: the saved host's id, or none. */
  #recorderFor(spec: SessionSpec | undefined): (entry: RecordedCommand) => void {
    const host = savedHostId(spec) ?? null;
    const label =
      spec?.kind === "host" ||
      spec?.kind === "telnet" ||
      spec?.kind === "mosh" ||
      spec?.kind === "runtime" ||
      spec?.kind === "runtime-new"
        ? spec.label
        : "Local";
    return (entry) => {
      this.#history
        ?.record({
          host,
          label,
          command: entry.command,
          output: entry.output,
          exit: entry.exit,
          started: Math.floor(entry.startedMs / 1000),
        })
        .catch((error: unknown) => console.warn("history record failed", error));
    };
  }

  /** Puts `text` on the system clipboard. */
  copyText(text: string): void {
    this.#clipboard?.writeText(text).catch((error: unknown) => console.warn("copy failed", error));
  }

  copySelection(): void {
    const selection = this.activeController()?.terminal.getSelection();
    if (selection) {
      this.#clipboard
        ?.writeText(selection)
        .catch((error: unknown) => console.warn("copy failed", error));
    }
  }

  pasteClipboard(): void {
    const controller = this.activeController();
    this.#clipboard
      ?.readText()
      // `paste` applies bracketed paste mode, so a shell does not run pasted lines.
      .then((text) => controller?.terminal.paste(text))
      .catch((error: unknown) => console.warn("paste failed", error));
  }

  #set(state: ShellState): void {
    const before = this.#state.maximized;
    this.#state = state;
    if (before !== state.maximized) this.#maximizeChanged(before);
    for (const listener of this.#listeners) listener();
  }

  /**
   * Hidden panes stop or start being watched, and a restore says once when
   * broadcast panes missed input while they were hidden. O(P).
   */
  #maximizeChanged(before: string | undefined): void {
    this.#syncWatched();
    if (before !== undefined) {
      const open = [...this.#missed].filter((pane) => this.workspace.terminal(pane));
      if (open.length > 0) {
        const count = open.length;
        this.#toast(
          `Broadcast resumed. Input lines differ in ${String(count)} pane${count === 1 ? "" : "s"}`,
        );
      }
    }
    this.#missed.clear();
  }
}

/** Which strip a tab shows in: where the host tree lists it. O(1). */
function groupKey(place: TabPlace): string {
  return `${place.host ?? ""}\u0000${place.project ?? ""}`;
}

/** A tab's host and project as one key. */
function placeKey(host: string | null, project: string): string {
  return `${host ?? ""}/${project}`;
}

/** The system This computer runs, read from the webview's user agent. */
function localOsOf(userAgent: string): LocalOs {
  if (/\bMac OS X\b|\bMacintosh\b/u.test(userAgent)) return "macOS";
  if (/\bWindows\b/u.test(userAgent)) return "Windows";
  return "Linux";
}

/** What opens a saved host, by its protocol, or why it cannot open. */
function serialDevice(path: string): string {
  return /^com[0-9]+$/iu.test(path) ? path.toUpperCase() : path;
}

function keepTerminalOnSwitch(terminal: TerminalController): boolean {
  return terminal.keepsProcessOnSwitch;
}

/** "1 tab", "2 tabs". */
function tabCount(count: number): string {
  return `${count} tab${count === 1 ? "" : "s"}`;
}

/** A shell of This computer in `project`'s folder; `shell` for this session only. */
/** The saved workspace held for Restore session, and the tab launch opened instead. */
interface HeldWorkspace {
  readonly client: WorkspacesClient;
  /** The tab launch opened in place of the workspace, when it is still the one to give up. */
  readonly launched: string | undefined;
}

/** What opening the saved tabs left: how many tabs are usable, and what stayed behind. */
interface OpenedSaved {
  /** Ids of the tabs opened from the saved ones that are not placeholders. */
  readonly usable: readonly string[];
  /** Every tab opened from the saved ones, placeholders included. */
  readonly opened: readonly string[];
  /** Saved tab ids that did not come back: unreadable, not loaded, or not fitting. */
  readonly missing: readonly string[];
  /** Why each one did not, as the notice words it. */
  readonly notes: readonly string[];
  /** The Home terminal opened because no tab did, when that happened. */
  readonly fallback: string | undefined;
  /**
   * Whether this window may save its tabs once the restore is settled. False
   * when something saved did not come back whole: saving would replace it.
   */
  readonly saving: boolean;
}

function paneCountOf(tree: PaneTreeSpec): number {
  return tree.kind === "pane" ? 1 : tree.children.reduce((sum, c) => sum + paneCountOf(c), 0);
}

function localSpec(project: string, shell: string | undefined): SessionSpec {
  return shell === undefined ? { kind: "local", project } : { kind: "local", project, shell };
}

/** Where New tab opens: a project, a host's tabs with no project, or This computer. */
type NewTabTarget =
  | { kind: "project"; project: ProjectView }
  | { kind: "host"; hostId: string; hostLabel: string | undefined }
  | { kind: "local" };

export function specFor(host: HostView): SessionSpec | string {
  if (host.protocol === "telnet") {
    if (host.problem) return host.problem;
    return { kind: "telnet", hostId: host.id, label: host.label };
  }
  if (host.protocol === "mosh") {
    // A routed host keeps its SSH target for files, not for Mosh.
    if (host.problem) return host.problem;
    if (!host.target) return "cannot connect";
    return { kind: "mosh", hostId: host.id, label: host.label };
  }
  if (!host.target) return host.problem ?? "cannot connect";
  return {
    kind: "host",
    hostId: host.id,
    label: host.label,
    target: host.target,
  };
}

function plainSshSpec(host: HostView): Extract<SessionSpec, { kind: "host" }> | undefined {
  if (host.protocol !== "ssh" || !host.target) return undefined;
  return { kind: "host", hostId: host.id, label: host.label, target: host.target, plain: true };
}

/** The protocols whose panes are a saved host's only connection. */
export type PaneProtocol = "telnet" | "mosh";

/** Whether `spec` is a pane of saved host `hostId` opened over `protocol`. O(1). */
function paneOf(spec: SessionSpec, hostId: string, protocol: PaneProtocol): boolean {
  return spec.kind === protocol && spec.hostId === hostId;
}

/** The saved host a pane opened, whatever its protocol. */
function savedHostId(spec: SessionSpec | undefined): string | undefined {
  if (spec?.kind === "plain-agent") return spec.hostId ?? undefined;
  return spec?.kind === "host" ||
    spec?.kind === "telnet" ||
    spec?.kind === "mosh" ||
    spec?.kind === "runtime" ||
    spec?.kind === "runtime-new"
    ? spec.hostId
    : undefined;
}

/**
 * The saved host a pane's session runs on, with the name the pane knows it
 * by, also for a restored pane that could not open. This computer, a
 * serial port and a connection typed in by hand give nothing.
 */
export function sessionHost(
  spec: SessionSpec | undefined,
): { readonly id: string; readonly label: string } | undefined {
  const id = savedHostId(spec);
  if (id !== undefined && spec && "label" in spec) return { id, label: spec.label };
  if (spec?.kind === "unavailable" && spec.saved.kind === "host") {
    return { id: spec.saved.hostId, label: spec.label };
  }
  return undefined;
}

/**
 * The folder of the project a pane's session runs in, for the prod guard's
 * question. A shell of This computer records its project; a saved host's
 * session is in the tab's project only when the tab is placed on that
 * host. Any other pane has no project, and the tab's is never borrowed:
 * a split can hold panes of other projects. O(P).
 */
export function paneProjectPath(
  spec: SessionSpec | undefined,
  tab: { readonly host: string | null; readonly project: string },
  projects: readonly ProjectView[],
): string | undefined {
  let host: string | null;
  let id: string;
  if (spec?.kind === "local") {
    host = null;
    id = spec.project;
  } else {
    const saved = savedHostId(spec);
    if (saved === undefined || saved !== tab.host) return undefined;
    host = saved;
    id = tab.project;
  }
  return projects.find((p) => p.host === host && p.id === id)?.path || undefined;
}

/** A restored pane that opens nothing and says why. */
function unavailablePane(label: string, message: string, saved: PaneLaunchSpec): SessionSpec {
  return { kind: "unavailable", label, message, saved };
}

/** A promise and what settles it. */
function deferred<T>(): { promise: Promise<T>; done: (value: T) => void } {
  let done: ((value: T) => void) | undefined;
  const promise = new Promise<T>((resolve) => {
    done = resolve;
  });
  // The executor runs at once, so `done` is set here.
  return { promise, done: done ?? noop };
}

function noop(): void {}

/**
 * The sidebar a device with nothing in `state.db` starts with: the rail if
 * an older build saved the sidebar hidden, else the tree. O(1).
 */
function legacySidebar(storage: Storage | undefined): SidebarLayout {
  try {
    return storage?.getItem(LEGACY_SIDEBAR_KEY) === "0"
      ? { ...DEFAULT_SIDEBAR, form: "rail" }
      : DEFAULT_SIDEBAR;
  } catch {
    return DEFAULT_SIDEBAR;
  }
}

/** Toasts kept for a view that is not drawn yet: as many as the toast shows. */
const TOASTS_HELD = 4;

/** Why a split opens nothing when the panes would be under their minimum size. */
const NO_ROOM: Record<Direction, string> = {
  row: "No room for another pane side by side",
  column: "No room for another pane top and bottom",
};

/** Whether a pane shows a question: a password or host key, a failed connect, a production check. */
function asksUser(terminal: TerminalController | undefined): boolean {
  if (!terminal) return false;
  return (
    terminal.getPrompt() !== undefined ||
    terminal.getGuardRequest() !== undefined ||
    terminal.getStatus().kind === "failed"
  );
}

function checkRestoredProblem(problem: { kind: string; message: string } | null | undefined): void {
  if (!problem) return;
  if (["missing", "notADirectory", "unreadable"].includes(problem.kind))
    throw new RestoreFolderError(problem.message);
  throw new Error(problem.message);
}
