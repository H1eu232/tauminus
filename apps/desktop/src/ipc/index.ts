// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

// The only entry point to the backend. Lint forbids importing @tauri-apps/*
// anywhere else, so every IPC call goes through a typed port here.
import type { AgentsClient } from "./agents.ts";
import type { InspectorClient } from "./inspector.ts";
import type { HostLinkClient } from "./host-links.ts";
import type { ClipboardGateClient, TextClipboard } from "./clipboard.ts";
import type { FilesClient } from "./files.ts";
import type { GitClient } from "./git.ts";
import type { ProjectFilesClient } from "./project-files.ts";
import type { FakeRules, ForwardsClient } from "./forwards.ts";
import type { PreviewClient } from "./preview.ts";
import type { FakeRule } from "./fake-preview.ts";
import type { SerialClient } from "./serial.ts";
import type { HostDependenciesClient } from "./host-dependencies.ts";
import type { PreflightClient } from "./preflight.ts";
import type { InstallClient } from "./runtime-install.ts";
import type { SessionInventoryClient } from "./inventory.ts";
import type { ProjectsClient } from "./projects.ts";
import type { WorkspacesClient } from "./workspaces.ts";
import type { LayoutClient } from "./layout.ts";
import type { LifecycleClient } from "./lifecycle.ts";
import type { RecentsClient } from "./recents.ts";
import type { SnippetsClient } from "./snippets.ts";
import type { TriggersClient } from "./triggers.ts";
import type { HistoryClient } from "./history.ts";
import type { SyncClient } from "./sync.ts";
import type { VaultClient } from "./vault.ts";
import type { SettingsClient } from "./settings.ts";
import type { UpdatesClient } from "./updates.ts";
import type { HostsClient } from "./hosts.ts";
import type { LinkOpener } from "./links.ts";
import type { ZmodemClient } from "./zmodem.ts";
import type { RecordingsClient } from "./recordings.ts";
import type { MigrationNoticeClient } from "./migration-notice.ts";
import type { RuntimeClient, SessionClient } from "./sessions.ts";

export {
  type GroupInput,
  type EncodingSpec,
  type EnvSpec,
  type ProtocolSpec,
  type GroupView,
  type GuardClass,
  type GuardFinding,
  type GuardSpec,
  type GuardVerdict,
  type HostInput,
  type HostLoginView,
  type LoginIdentityView,
  type HostMoveResult,
  type HostMoveTarget,
  type HostTestView,
  type HostView,
  type HostsClient,
  type HostsView,
  type ImportKind,
  type SshConfigHost,
  type SshConfigImported,
  type SshConfigPreview,
  type SshConfigState,
  type ImportResult,
  type KeyReplacementSpec,
  type LinkLimitsSpec,
  type SettingsSpec,
  type CloudAsk,
  type CloudPreview,
  type CloudResult,
  tauriHosts,
} from "./hosts.ts";
export {
  type ClipboardAccess,
  type ClipboardGateClient,
  type ClipboardHostAllow,
  type Osc52ReadOutcome,
  type Osc52WriteOutcome,
  type TextClipboard,
  tauriClipboard,
  tauriClipboardGate,
} from "./clipboard.ts";
export {
  type HostOverrides,
  type LegacyEntryInput,
  type LegacyReportView,
  type SettingValue,
  type SettingView,
  type SettledView,
  type SettingsClient,
  LEGACY_KEYS,
  fromSpec as settingFromSpec,
  toSpec as settingToSpec,
} from "./settings.ts";
export type {
  ReadyUpdateView,
  UpdateCheckView,
  UpdatesClient,
  UpdateStatusView,
  UpdateView,
} from "./updates.ts";
export {
  type GitBranchView,
  type GitClient,
  type GitCommitView,
  type GitDiffContentView,
  type GitDiffHunkView,
  type GitDiffLineKindSpec,
  type GitDiffLineView,
  type GitDiffScopeSpec,
  type GitDiffStatsView,
  type GitDiffView,
  type GitFileStateSpec,
  type GitRefreshTriggerSpec,
  type GitStatusEntryView,
  type GitStatusView,
  tauriGit,
} from "./git.ts";
export {
  type CreateKindSpec,
  type FsEntryView,
  type FsListingView,
  type FsRangeResult,
  type FsRangeView,
  type FsReadResult,
  type FsReadView,
  type FsWriteOptions,
  type FsWriteView,
  type LineEndingSpec,
  type MetadataReasonSpec,
  type ProjectFilesClient,
  type SizeClassSpec,
  tauriProjectFiles,
} from "./project-files.ts";
export {
  type ChangeSpec,
  type DroppedFiles,
  type EntryView,
  type FilesClient,
  type Listing,
  type ResumeSpec,
  type SftpHandle,
  type TransferAck,
  type TransferView,
  tauriFiles,
} from "./files.ts";
export {
  type ForwardFailure,
  type ForwardKindSpec,
  type ForwardShape,
  type ForwardSpec,
  type ForwardState,
  type ForwardsClient,
  type ServiceSpec,
  tauriForwards,
} from "./forwards.ts";
export {
  type PreviewAvailability,
  type PreviewBounds,
  type PreviewClient,
  type PreviewEventSpec,
  type PreviewFailureClass,
  type PreviewOpenInput,
  type PreviewOpenedSpec,
  tauriPreview,
} from "./preview.ts";
export {
  type FlowSpec,
  type ParitySpec,
  type SerialClient,
  type SerialPortView,
  type SerialPortsView,
  type SerialSpec,
  describePort,
  tauriSerial,
} from "./serial.ts";
export {
  type AddOrigin,
  type AddedProjectView,
  type ForgeView,
  type BrowseView,
  type CheckFor,
  type CrumbView,
  type FamilyView,
  type FolderView,
  type GitView,
  type PathCheckView,
  type PathReason,
  type ProblemKind,
  type ProblemView,
  type ProjectAddInput,
  type ProjectCheck,
  type ProjectMoveResult,
  type ProjectMoveTarget,
  type ProjectForge,
  type ProjectMarkView,
  type ProjectOriginView,
  type ProjectView,
  type ProjectsClient,
  BROWSE_LIMIT,
  MAX_PATH_BYTES,
  MAX_PROJECTS,
  MAX_PROJECTS_PER_HOST,
  errorField,
  tauriProjects,
} from "./projects.ts";
export {
  type LegacyImportView,
  type LoadedWorkspaceView,
  type PaneLaunchSpec,
  type PaneTreeSpec,
  type SavedTabSpec,
  type WorkspaceSpec,
  type WorkspacesClient,
  tauriWorkspaces,
} from "./workspaces.ts";
export {
  type LayoutClient,
  type OpenBranchesSpec,
  type TreeNodeSpec,
  MAX_FLIPPED,
  tauriLayout,
} from "./layout.ts";
export {
  type LifecycleClient,
  type LifecycleEvent,
  type LifecycleStatus,
  tauriLifecycle,
} from "./lifecycle.ts";
export {
  type AgentInputConfirmationView,
  type AgentInputGateView,
  type AgentInputGuardView,
  type AgentKeyView,
  type AgentListEventView,
  type AgentRowView,
  type AgentStartView,
  type AgentsClient,
  agentKeyId,
  applyAgentEvent,
  tauriAgents,
} from "./agents.ts";
export { type RecentsClient, tauriRecents } from "./recents.ts";
export {
  type SkippedView,
  type SnippetInput,
  type SnippetView,
  type SnippetsClient,
  type StartupView,
  type VariableView,
  tauriSnippets,
} from "./snippets.ts";
export {
  type ActionSpec,
  type FiredView,
  type HitView,
  type PreparedView,
  type RuleSpec,
  type StyleSpec,
  type TriggerSetInput,
  type TriggerSetView,
  type TriggerView,
  type TriggersClient,
  tauriTriggers,
} from "./triggers.ts";
export {
  type ExitFilterSpec,
  type HistoryClient,
  type HistoryHitSpec,
  type HistoryQuerySpec,
  type HistoryRecordSpec,
  tauriHistory,
} from "./history.ts";
export {
  type ClashView,
  type ExposedView,
  type ReportView,
  type ReviewView,
  type ReviewsView,
  type S3Input,
  type SeenInput,
  type SetupSpec,
  type SyncClient,
  type SyncStatusView,
  type TargetInput,
  type TargetKind,
  tauriSync,
} from "./sync.ts";
export {
  type IdentityEdit,
  type IdentityView,
  type KeychainSpec,
  type KeyKindSpec,
  type SecretRefSpec,
  type SecretRefsSpec,
  type VaultClient,
  type VaultStatusSpec,
  tauriVault,
} from "./vault.ts";
export { type LinkOpener, tauriLinks } from "./links.ts";
export {
  type ActiveRecording,
  type BookmarkSpec,
  type RecordingView,
  type RecordingsClient,
  tauriRecordings,
} from "./recordings.ts";
export {
  type AnswerSpec,
  type EndpointSpec,
  type EndView,
  type ErrorCode,
  type GridSize,
  type LocalShellView,
  type PromptHandler,
  type PromptKind,
  type RouteSpec,
  type SessionClient,
  SessionCommandError,
  type SessionEvents,
  type SessionSpec,
  type SshTargetSpec,
  type TabWindowView,
  type TerminalSession,
  type HerdrScreen,
  type RuntimeAttached,
  type RuntimeClient,
  type WindowPage,
  type RuntimeEvents,
  type SessionKeyView,
  type TopologyView,
  tauriRuntime,
  tauriSessions,
} from "./sessions.ts";

/**
 * The session client for this build. Vite replaces `import.meta.env.MODE` at
 * build time, so production bundles drop the fake shell entirely.
 */
export async function sessionClient(): Promise<SessionClient> {
  if (import.meta.env.MODE === "e2e") {
    const [{ fakeSessionsOver }, { fakeSeededProjects }, { observeFakeSessions }] =
      await Promise.all([
        import("./fake.ts"),
        import("./fake-seed.ts"),
        import("./fake-host-links.ts"),
      ]);
    return observeFakeSessions(fakeSessionsOver(await fakeSeededProjects()));
  }
  globalThis.addEventListener?.("online", wakeHostLinks);
  return (await import("./sessions.ts")).tauriSessions;
}

function wakeHostLinks(): void {
  void import("./bindings.ts").then(({ commands }) => commands.linkWake()).catch(() => undefined);
}

/** The agents client for this build; the `e2e` build keeps agent sessions in memory. */
export async function agentsClient(): Promise<AgentsClient> {
  if (import.meta.env.MODE === "e2e") {
    return (await import("./fake-agents.ts")).fakeAgents;
  }
  return (await import("./agents.ts")).tauriAgents;
}

export type {
  ConnectionView,
  ErrorClassView,
  FreshnessView,
  HostLinkClient,
  KnownView,
  LinkView,
  HostRuntimeView,
} from "./host-links.ts";

export async function hostLinksClient(): Promise<HostLinkClient> {
  if (import.meta.env.MODE === "e2e") {
    return (await import("./fake-host-links.ts")).fakeHostLinks;
  }
  return (await import("./host-links.ts")).tauriHostLinks;
}

/** The hosts client for this build; the `e2e` build keeps hosts in memory. */
export async function hostsClient(): Promise<HostsClient> {
  if (import.meta.env.MODE === "e2e") {
    const [{ fakeHosts }, { setFakeProjectHosts }] = await Promise.all([
      import("./fake-hosts.ts"),
      import("./fake-seed.ts"),
    ]);
    const client = fakeHosts(globalThis.sessionStorage);
    setFakeProjectHosts(() => client.ids());
    return client;
  }
  return (await import("./hosts.ts")).tauriHosts;
}

/** Opens links; the `e2e` build records them instead. */
export async function linkOpener(): Promise<LinkOpener> {
  if (import.meta.env.MODE === "e2e") {
    return (await import("./fake-links.ts")).fakeLinks;
  }
  return (await import("./links.ts")).tauriLinks;
}

/**
 * Settings; the `e2e` build keeps them in memory, and under one key of
 * `storage` so a reload finds them.
 */
export async function settingsClient(storage: Storage | undefined): Promise<SettingsClient> {
  if (import.meta.env.MODE === "e2e") {
    return (await import("./fake-settings.ts")).fakeSettings(storage);
  }
  return (await import("./settings.ts")).tauriSettings;
}

/** New versions; the `e2e` build offers one only when a test asks. */
export async function updatesClient(storage: Storage | undefined): Promise<UpdatesClient> {
  if (import.meta.env.MODE === "e2e") {
    return (await import("./fake-updates.ts")).fakeUpdates(storage);
  }
  return (await import("./updates.ts")).tauriUpdates;
}

/** The clipboard; the `e2e` build, in a plain browser, uses the browser's. */
export async function textClipboard(): Promise<TextClipboard | undefined> {
  if (import.meta.env.MODE === "e2e") {
    return globalThis.navigator?.clipboard;
  }
  return (await import("./clipboard.ts")).tauriClipboard;
}

/** The vault; the `e2e` build keeps one in memory. */
export async function vaultClient(): Promise<VaultClient> {
  if (import.meta.env.MODE === "e2e") {
    return (await import("./fake-vault.ts")).sharedFakeVault();
  }
  return (await import("./vault.ts")).tauriVault;
}

/** Sync; the `e2e` build pretends, with one other device behind it. */
export async function syncClient(): Promise<SyncClient> {
  if (import.meta.env.MODE === "e2e") {
    return (await import("./fake-sync.ts")).fakeSync();
  }
  return (await import("./sync.ts")).tauriSync;
}

/** The command history; the `e2e` build keeps one in memory. */
export async function historyClient(): Promise<HistoryClient> {
  if (import.meta.env.MODE === "e2e") {
    return (await import("./fake-history.ts")).fakeHistory();
  }
  return (await import("./history.ts")).tauriHistory;
}

/**
 * Port forwarding; the `e2e` build only pretends, naming rules by `ruleLabel`
 * and reading and saving a host's rules through `rules`.
 */
export async function forwardsClient(
  ruleLabel: (host: string, rule: string) => string,
  rules?: FakeRules,
): Promise<ForwardsClient> {
  if (import.meta.env.MODE === "e2e") {
    return (await import("./fake-forwards.ts")).fakeForwards(ruleLabel, rules);
  }
  return (await import("./forwards.ts")).tauriForwards;
}

/**
 * The isolated preview view; the `e2e` build keeps the backend's rules in
 * memory, reading a saved rule through `rules`.
 */
export async function previewClient(
  rules: (rule: string) => FakeRule | undefined,
): Promise<PreviewClient> {
  if (import.meta.env.MODE === "e2e") {
    return (await import("./fake-preview.ts")).fakePreview(rules);
  }
  return (await import("./preview.ts")).tauriPreview;
}

/** Serial ports; the `e2e` build lists two that do not exist. */
export async function serialClient(): Promise<SerialClient> {
  if (import.meta.env.MODE === "e2e") {
    return (await import("./fake-serial.ts")).fakeSerial();
  }
  return (await import("./serial.ts")).tauriSerial;
}

/** Saved snippets; the `e2e` build keeps them in memory. */
export async function snippetsClient(
  startupOf: (host: string) => readonly string[],
): Promise<SnippetsClient> {
  if (import.meta.env.MODE === "e2e") {
    return (await import("./fake-snippets.ts")).fakeSnippets(startupOf);
  }
  return (await import("./snippets.ts")).tauriSnippets;
}

/**
 * Projects; the `e2e` build keeps them in memory with This computer's
 * home folder and no other folder, so adding one fails with a path error.
 */
export async function projectsClient(): Promise<ProjectsClient> {
  if (import.meta.env.MODE === "e2e") {
    return (await import("./fake-seed.ts")).fakeSeededProjects();
  }
  return (await import("./projects.ts")).tauriProjects;
}

/**
 * The current workspace; the `e2e` build keeps it in session storage, so a
 * reload restores the tabs.
 */
export async function workspacesClient(): Promise<WorkspacesClient> {
  if (import.meta.env.MODE === "e2e") {
    return (await import("./fake-workspace.ts")).fakeWorkspace({ storage: sessionStorage });
  }
  return (await import("./workspaces.ts")).tauriWorkspaces;
}

/**
 * The device layout; the `e2e` build keeps it in session storage, so a
 * reload finds the open tree branches as a restart does.
 */
export async function layoutClient(): Promise<LayoutClient> {
  if (import.meta.env.MODE === "e2e") {
    return (await import("./fake-layout.ts")).fakeLayout({ storage: sessionStorage });
  }
  return (await import("./layout.ts")).tauriLayout;
}

/**
 * The projects used last on this device; the `e2e` build keeps them in
 * session storage, so a reload finds them as a restart does.
 */
export async function recentsClient(): Promise<RecentsClient> {
  if (import.meta.env.MODE === "e2e") {
    return (await import("./fake-recents.ts")).fakeRecents({ storage: sessionStorage });
  }
  return (await import("./recents.ts")).tauriRecents;
}

/**
 * Highlight sets; the `e2e` build keeps them in memory. `triggersOf` gives
 * the sets a saved host and its groups name, nearest first.
 */
export async function triggersClient(
  triggersOf: (host: string) => readonly string[],
): Promise<TriggersClient> {
  if (import.meta.env.MODE === "e2e") {
    return (await import("./fake-triggers.ts")).fakeTriggers(triggersOf);
  }
  return (await import("./triggers.ts")).tauriTriggers;
}

/** Files on hosts and here; the `e2e` build keeps both sides in memory. */
export async function filesClient(): Promise<FilesClient> {
  if (import.meta.env.MODE === "e2e") {
    return (await import("./fake-files.ts")).fakeFiles();
  }
  return (await import("./files.ts")).tauriFiles;
}

/** Project-scoped files (local FS and SFTP); the `e2e` build uses an in-memory fake. */
export async function projectFilesClient(): Promise<ProjectFilesClient> {
  if (import.meta.env.MODE === "e2e") {
    const { FakeProjectFilesClient } = await import("./fake-project-files.ts");
    return new FakeProjectFilesClient();
  }
  return (await import("./project-files.ts")).tauriProjectFiles;
}

/** Project repository operations. */
export async function gitClient(): Promise<GitClient> {
  if (import.meta.env.MODE === "e2e") {
    const { sharedFakeGit } = await import("./fake-git.ts");
    return sharedFakeGit();
  }
  return (await import("./git.ts")).tauriGit;
}

/**
 * Session recordings; the `e2e` build keeps them in memory, sealed to the
 * fake vault, and offers `__tauminusSeedRecording(title, cast)` and
 * `__tauminusCutRecordings()` to tests.
 */
export async function recordingsClient(): Promise<RecordingsClient> {
  if (import.meta.env.MODE === "e2e") {
    const vault = (await import("./fake-vault.ts")).sharedFakeVault();
    const fake = (await import("./fake-recordings.ts")).fakeRecordings(() => !vault.unlocked());
    Reflect.set(globalThis, "__tauminusSeedRecording", (title: string, cast: string) =>
      fake.seed(title, cast),
    );
    Reflect.set(globalThis, "__tauminusCutRecordings", () => fake.cut());
    Reflect.set(globalThis, "__tauminusHourLongCast", async (bytes: number) =>
      (await import("./fake-recordings.ts")).fakeHourLongCast(bytes),
    );
    return fake;
  }
  return (await import("./recordings.ts")).tauriRecordings;
}

/** Files hosts send with `sz`; the `e2e` build's fake shell offers them. */
export async function zmodemClient(): Promise<ZmodemClient> {
  if (import.meta.env.MODE === "e2e") {
    return (await import("./fake.ts")).fakeZmodem;
  }
  return (await import("./zmodem.ts")).tauriZmodem;
}

/** Attached persistent sessions; the `e2e` build keeps them in memory. */
export async function runtimeClient(): Promise<RuntimeClient> {
  if (import.meta.env.MODE === "e2e") {
    return (await import("./fake-runtime.ts")).fakeRuntimeClient;
  }
  return (await import("./sessions.ts")).tauriRuntime;
}

export type { MigrationNoticeClient } from "./migration-notice.ts";

/** The notice for settings this build dropped; the `e2e` build has none unless a test sets one. */
export async function migrationNoticeClient(): Promise<MigrationNoticeClient> {
  if (import.meta.env.MODE === "e2e") {
    return (await import("./fake-runtime.ts")).fakeMigrationNotice;
  }
  return (await import("./migration-notice.ts")).tauriMigrationNotice;
}

export { type PreflightClient, type InventoryView, tauriPreflight } from "./preflight.ts";

/** OSC 52 clipboard policy gate; undefined in the plain-browser `e2e` build (fails closed). */
export async function clipboardGateClient(): Promise<ClipboardGateClient | undefined> {
  if (import.meta.env.MODE === "e2e") return undefined;
  return (await import("./clipboard.ts")).tauriClipboardGate;
}

/** Explicit environment checks; the `e2e` build keeps an in-memory inventory. */
export async function preflightClient(): Promise<PreflightClient | undefined> {
  if (import.meta.env.MODE === "e2e") return (await import("./fake-preflight.ts")).fakePreflight();
  return (await import("./preflight.ts")).tauriPreflight();
}

export {
  type InstallClient,
  type InstallEvent,
  type InstallPlanView,
  type InstallRuntime,
  type InstallStatusView,
  type InterruptedView,
  type PlanReply,
  type RefusalView,
  type RunReply,
  tauriInstalls,
} from "./runtime-install.ts";

/** Installing a runtime on a host; the `e2e` build keeps an in-memory flow. */
export async function installClient(): Promise<InstallClient> {
  if (import.meta.env.MODE === "e2e") return (await import("./fake-install.ts")).fakeInstalls();
  return (await import("./runtime-install.ts")).tauriInstalls();
}

export type { HostDependenciesClient, HostDependencyView } from "./host-dependencies.ts";

export async function hostDependenciesClient(): Promise<HostDependenciesClient> {
  if (import.meta.env.MODE === "e2e")
    return (await import("./fake-host-dependencies.ts")).fakeHostDependencies;
  return (await import("./host-dependencies.ts")).tauriHostDependencies;
}

export type { SessionInventoryClient, SessionInventoryView } from "./inventory.ts";

/**
 * The tmux sessions of saved hosts; the `e2e` build keeps them in memory and
 * reads its script from `window.tauminusInventory`.
 */
export async function sessionInventoryClient(): Promise<SessionInventoryClient> {
  if (import.meta.env.MODE === "e2e") {
    const { FakeSessionInventory } = await import("./fake-inventory.ts");
    const fake = new FakeSessionInventory();
    fake.script = () => globalThis.tauminusInventory;
    return fake;
  }
  return (await import("./inventory.ts")).tauriSessionInventory();
}

/** Window lifecycle and system tray; the `e2e` build uses an in-memory fake. */
export async function lifecycleClient(): Promise<LifecycleClient> {
  if (import.meta.env.MODE === "e2e") {
    const { FakeLifecycle } = await import("./fake-lifecycle.ts");
    const lifecycle = new FakeLifecycle();
    globalThis.tauminusFakeLifecycle = lifecycle;
    return lifecycle;
  }
  return (await import("./lifecycle.ts")).tauriLifecycle;
}

/** Passive project Inspector. The fake never calls host processes. */
export async function inspectorClient(): Promise<InspectorClient> {
  if (import.meta.env.MODE !== "e2e") return (await import("./inspector.ts")).tauriInspector;
  const { FakeProjectFilesClient } = await import("./fake-project-files.ts");
  const { readSeed } = await import("./fake-seed.ts");
  const files = new FakeProjectFilesClient(readSeed()?.files);
  const branches = new Map<string, readonly string[]>();
  return {
    context: async (project) => project,
    mutate: (p, scope, action) => files.mutate(p, scope, action),
    list: (project, path) => files.list(project, path),
    read: (project, path) => files.read(project, path),
    readRange: (project, path, offset, length) => files.readRange(project, path, offset, length),
    // The fake keeps text as UTF-8 and ignores the encoding and line endings,
    // and it has no host policy: an automatic save runs as a manual one.
    write: (project, _scope, path, text, options) =>
      files.save(project, path, text, options.expected),
    status: async (project) => {
      const { sharedFakeGit } = await import("./fake-git.ts");
      const snapshot = await sharedFakeGit().status(project, "manual");
      return { branch: snapshot.branch.name, changes: [], skipped: 0 };
    },
    diff: async () => {
      throw new Error("No tracked diff is available.");
    },
    branches: async (project) => ({
      paths: [...(branches.get(project) ?? [])],
      maxCount: 512,
      maxPathBytes: 4096,
      maxPathsBytes: 16000,
    }),
    saveBranches: async (project, paths) => {
      branches.set(project, [...paths]);
    },
    linkTarget: async (_project, path) => ({ path, directory: false }),
    reveal: async () => {
      throw new Error("Reveal needs the desktop app.");
    },
  };
}
