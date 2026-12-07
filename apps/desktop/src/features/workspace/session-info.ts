// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

// Builds the Session info view model and spec-10 survival rows for a tab
// (spec 6.4, 10, 25.3). Pure: no React and no Tauri.

import type { TerminalStatus } from "@/features/terminal/controller.ts";
import type {
  ProjectOriginView,
  ProjectView,
  SessionInventoryView,
  SessionKeyView,
  SessionSpec,
  TabWindowView,
} from "@/ipc/index.ts";

import type { PaneId } from "./layout.ts";
import { LIFECYCLE_LABEL, tabLifecycleOf, tabOriginOf } from "./origin.ts";

/** The four runtime columns of the spec 10 survival table. */
export type SurvivalKind = "plain-local" | "plain-ssh" | "tmux" | "herdr";

export interface SurvivalRow {
  readonly event: string;
  readonly outcome: string;
}

const SURVIVAL_TABLE: Record<SurvivalKind, readonly SurvivalRow[]> = {
  "plain-local": [
    { event: "Network lost", outcome: "Unaffected" },
    { event: "Quit the app", outcome: "Process lost" },
    { event: "Runtime restart", outcome: "Not applicable" },
    { event: "Host reboot", outcome: "Process lost" },
  ],
  "plain-ssh": [
    { event: "Network lost", outcome: "Connection lost; remote process unverified" },
    { event: "Quit the app", outcome: "Connection closed; remote process unverified" },
    { event: "Runtime restart", outcome: "Not applicable" },
    { event: "Host reboot", outcome: "Process lost" },
  ],
  tmux: [
    { event: "Network lost", outcome: "Keeps running" },
    { event: "Quit the app", outcome: "Keeps running" },
    { event: "Runtime restart", outcome: "Lost" },
    { event: "Host reboot", outcome: "Lost" },
  ],
  herdr: [
    { event: "Network lost", outcome: "Keeps running" },
    { event: "Quit the app", outcome: "Keeps running" },
    { event: "Runtime restart", outcome: "Depends on the runtime, announced first" },
    { event: "Host reboot", outcome: "Lost; a new shell can open in the old folder" },
  ],
};

/**
 * What disconnect, quit, runtime restart and host reboot do to a session of
 * `kind`, matching the survival table in spec section 10. O(1).
 */
export function survivalRows(kind: SurvivalKind): readonly SurvivalRow[] {
  return SURVIVAL_TABLE[kind];
}

/** A pane's state in words. O(1). */
export function statusText(status: TerminalStatus): string {
  switch (status.kind) {
    case "starting":
      return "Starting";
    case "running":
      return "Running";
    case "exited":
      return status.code === null ? "Ended" : `Ended with code ${status.code}`;
    case "cached":
      return "Cached";
    case "failed":
    default:
      return `Failed: ${status.message}`;
  }
}

/** Where a project came from, in the words of spec 5 / 1-R2. O(1). */
export function projectOriginLabel(origin: ProjectOriginView): string {
  switch (origin.kind) {
    case "manual":
      return "Added manually";
    case "herdr":
      return "Discovered via Herdr";
    case "assignSession":
      return "Created from Assign session";
    default:
      return "Added manually";
  }
}

export type AttachState =
  | "Attached"
  | "Detached"
  | "Disconnected"
  | "Ended"
  | "Reattaching"
  | "Attaching"
  | "Failed"
  | "Unknown";

export interface RuntimeSessionState {
  readonly hostId: string;
  readonly label: string;
  readonly key: SessionKeyView;
  readonly witness: number;
  readonly path: "control" | "pty" | undefined;
  readonly control: number | undefined;
  readonly windows: readonly TabWindowView[];
  readonly total: number;
  readonly active: number | undefined;
  readonly shownWindows: readonly { readonly window: number; readonly pane: PaneId }[];
  readonly attachState: AttachState;
}

export interface SessionPaneInput {
  readonly id: PaneId;
  readonly label: string;
  readonly spec: SessionSpec | undefined;
  readonly status: TerminalStatus | undefined;
  readonly cwd?: string | undefined;
}

export interface SessionInfoInput {
  readonly tabName: string;
  readonly hostId: string | null;
  readonly hostLabel: string;
  readonly project: ProjectView | undefined;
  readonly projectId: string | null;
  readonly panes: readonly SessionPaneInput[];
  readonly focusedPaneId?: PaneId | undefined;
  readonly runtime?: RuntimeSessionState | undefined;
  readonly inventory?: SessionInventoryView | undefined;
}

export interface SessionWindowInfo {
  readonly id: number;
  readonly name: string;
  readonly active: boolean;
  readonly cwd: string | undefined;
}

export interface SessionPaneInfo {
  readonly id: PaneId;
  readonly number: number;
  readonly label: string;
  readonly status: string;
  readonly windowId: number | undefined;
  readonly windowName: string | undefined;
  readonly cwd: string;
  readonly startDir: string | undefined;
}

export interface SessionInfoModel {
  readonly title: string;
  readonly host: string;
  readonly project: string;
  readonly projectOrigin: string | undefined;
  readonly tabOrigin: string | undefined;
  readonly runtime: string;
  readonly runtimeVersion: string | undefined;
  readonly isPersistent: boolean;
  readonly sessionId: string | undefined;
  readonly sessionName: string | undefined;
  readonly runtimeInstance: string | undefined;
  readonly attachState: AttachState | undefined;
  readonly lifecycle: string | undefined;
  readonly windows: readonly SessionWindowInfo[];
  readonly totalWindows: number;
  readonly panes: readonly SessionPaneInfo[];
  readonly survival: readonly SurvivalRow[];
}

function runtimeVersionOf(
  inventory: SessionInventoryView | undefined,
  kind: "tmux" | "herdr",
): string {
  const version = inventory?.runtimes.find((r) => r.kind === kind)?.version?.trim();
  return version ? version : "Unknown";
}

function nonEmpty(value: string | null | undefined): string | undefined {
  const trimmed = value?.trim();
  return trimmed ? trimmed : undefined;
}

function runtimeClassification(
  primarySpec: SessionSpec | undefined,
  persistentKind: "tmux" | "herdr" | undefined,
): { runtime: string; survivalKind: SurvivalKind | undefined } {
  if (persistentKind !== undefined) {
    return {
      runtime: persistentKind === "herdr" ? "Herdr" : "tmux",
      survivalKind: persistentKind,
    };
  }
  switch (primarySpec?.kind) {
    case undefined:
    case "local":
      return { runtime: "Plain local terminal", survivalKind: "plain-local" };
    case "host":
      return { runtime: "Plain SSH", survivalKind: "plain-ssh" };
    case "telnet":
      return { runtime: "Telnet", survivalKind: "plain-ssh" };
    case "mosh":
      return { runtime: "Mosh", survivalKind: "plain-ssh" };
    case "serial":
      return { runtime: "Serial port", survivalKind: "plain-local" };
    case "plain-agent":
      return primarySpec.hostId === null
        ? { runtime: "Plain PTY", survivalKind: "plain-local" }
        : { runtime: "Plain PTY over SSH", survivalKind: "plain-ssh" };
    case "unavailable":
      return { runtime: "Unavailable", survivalKind: undefined };
    case "runtime":
    case "runtime-new":
    default:
      return { runtime: "tmux", survivalKind: "tmux" };
  }
}

function fallbackAttachState(
  primarySpec: SessionSpec | undefined,
  panes: readonly SessionPaneInput[],
): AttachState {
  if (primarySpec?.kind === "runtime" && primarySpec.detached === true) return "Detached";
  if (panes.some((p) => p.status?.kind === "running")) return "Attached";
  if (panes.some((p) => p.status?.kind === "exited")) return "Ended";
  if (panes.some((p) => p.status?.kind === "starting")) return "Attaching";
  if (panes.some((p) => p.status?.kind === "failed")) return "Failed";
  return "Unknown";
}

/**
 * Turns a tab's placement, panes, runtime-tabs record and host inventory into
 * the view model that SessionInfoDialog renders. O(P + W) for P panes and W windows.
 */
export function buildSessionInfo(input: SessionInfoInput): SessionInfoModel {
  const specs = input.panes.map((p) => p.spec);
  const focusedSpec =
    input.focusedPaneId === undefined
      ? undefined
      : input.panes.find((p) => p.id === input.focusedPaneId)?.spec;
  const primarySpec = focusedSpec ?? specs.find((s) => s !== undefined);

  const projectLabel = input.project
    ? input.project.path
      ? `${input.project.name} (${input.project.path})`
      : input.project.name
    : input.projectId === null
      ? "No project"
      : "Missing project";
  const projectOrigin = input.project
    ? projectOriginLabel(input.project.origin)
    : input.projectId !== null
      ? "Unknown"
      : undefined;

  const isPersistent =
    primarySpec?.kind === "runtime" ||
    primarySpec?.kind === "runtime-new" ||
    input.runtime !== undefined;

  const origin = tabOriginOf(specs, input.hostId);
  const tabOrigin = origin && !(isPersistent && origin.kind === "tmux") ? origin.label : undefined;

  const sessionKey =
    input.runtime?.key ?? (primarySpec?.kind === "runtime" ? primarySpec.key : undefined);
  const witness =
    input.runtime?.witness ?? (primarySpec?.kind === "runtime" ? primarySpec.witness : undefined);
  const invSession =
    sessionKey && input.inventory
      ? input.inventory.sessions.find(
          (s) =>
            s.instance === sessionKey.instance &&
            s.id === sessionKey.runtimeId &&
            s.witness === witness,
        )
      : undefined;

  const persistentKind: "tmux" | "herdr" | undefined = isPersistent
    ? invSession?.runtime === "herdr" || sessionKey?.instance.startsWith("herdr:")
      ? "herdr"
      : "tmux"
    : undefined;

  const { runtime, survivalKind } = runtimeClassification(primarySpec, persistentKind);
  const runtimeVersion =
    persistentKind === undefined ? undefined : runtimeVersionOf(input.inventory, persistentKind);

  const lc = tabLifecycleOf(specs);
  const lifecycle =
    lc === "persistent"
      ? "Survives disconnects; reattach on reconnect"
      : lc === undefined
        ? undefined
        : LIFECYCLE_LABEL[lc];

  const attachState = isPersistent
    ? (input.runtime?.attachState ?? fallbackAttachState(primarySpec, input.panes))
    : undefined;

  const shownWindowByPane = new Map<PaneId, number>(
    (input.runtime?.shownWindows ?? []).map(({ pane, window }) => [pane, window]),
  );
  const activeWindowId =
    (input.focusedPaneId === undefined ? undefined : shownWindowByPane.get(input.focusedPaneId)) ??
    input.runtime?.active;

  const runtimeWindowsById = new Map((input.runtime?.windows ?? []).map((w) => [w.window, w]));
  const inventoryPanes = invSession?.paneDirectories ?? [];
  // The scan uses %<pane id>. A window ID and its inventory index can differ.
  const directoriesByPaneId = new Map(inventoryPanes.map((pane) => [pane.id, pane]));
  const onlyInventoryPane = inventoryPanes.length === 1 ? inventoryPanes[0] : undefined;
  let windows: SessionWindowInfo[] = [];
  let totalWindows = 0;
  if (isPersistent) {
    if (input.runtime && input.runtime.windows.length > 0) {
      windows = input.runtime.windows.map((w) => {
        const inv = directoriesByPaneId.get(`%${w.pane}`);
        return {
          id: w.window,
          name: w.name,
          active: w.window === activeWindowId,
          cwd: nonEmpty(inv?.currentDir),
        };
      });
      totalWindows = Math.max(input.runtime.total, windows.length);
    } else if (invSession) {
      windows = invSession.windows.flatMap((w) => {
        if (w.id === null) {
          return [];
        }
        return [
          {
            id: w.id,
            name: w.name,
            active: w.id === activeWindowId,
            cwd: nonEmpty(w.currentDir),
          },
        ];
      });
      totalWindows = invSession.windows.length;
    }
  }

  const windowById = new Map(windows.map((w) => [w.id, w]));
  const panes: SessionPaneInfo[] = input.panes.map((pane, index) => {
    const spec = pane.spec;
    const sameSession =
      spec?.kind === "runtime" &&
      spec.hostId === input.hostId &&
      spec.key.instance === invSession?.instance &&
      spec.key.runtimeId === invSession.id &&
      spec.witness === invSession.witness;
    const windowId =
      shownWindowByPane.get(pane.id) ??
      (spec?.kind === "runtime" ? spec.window : undefined) ??
      (sameSession && windows.length === 1 ? windows[0]?.id : undefined);
    const windowInfo = windowId === undefined ? undefined : windowById.get(windowId);
    const runtimePaneId =
      (windowId === undefined ? undefined : runtimeWindowsById.get(windowId)?.pane) ??
      (spec?.kind === "runtime" ? spec.pane : undefined);
    const directory = sameSession
      ? runtimePaneId === undefined
        ? onlyInventoryPane
        : directoriesByPaneId.get(`%${runtimePaneId}`)
      : undefined;
    return {
      id: pane.id,
      number: index + 1,
      label: pane.label,
      status: pane.status ? statusText(pane.status) : "Closed",
      windowId,
      windowName: windowInfo?.name,
      cwd: nonEmpty(pane.cwd) ?? nonEmpty(directory?.currentDir) ?? "Not reported",
      startDir: nonEmpty(spec?.kind === "runtime-new" ? spec.folder : directory?.startDir),
    };
  });

  return {
    title: input.tabName,
    host: input.hostLabel,
    project: projectLabel,
    projectOrigin,
    tabOrigin,
    runtime,
    runtimeVersion,
    isPersistent,
    sessionId: isPersistent ? (sessionKey?.runtimeId ?? "Pending") : undefined,
    sessionName: isPersistent ? nonEmpty(invSession?.name) : undefined,
    runtimeInstance: isPersistent ? (sessionKey?.instance ?? "Unknown") : undefined,
    attachState,
    lifecycle,
    windows,
    totalWindows,
    panes,
    survival: survivalKind ? survivalRows(survivalKind) : [],
  };
}
