// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

// The open tabs as the backend keeps them (ADR 0042), and back. A tab is
// kept with its host, project and kind. A pane is kept by how it was launched: a saved host by id, a serial port by its
// settings, a local shell. A connection typed in by hand is kept as an
// unavailable pane with a fixed label: its endpoint, jump hosts and proxy
// command are never written, so nothing read back can connect anywhere.

import type {
  LegacyImportView,
  PaneLaunchSpec,
  PaneTreeSpec,
  SessionSpec,
  WorkspaceSpec,
  WorkspacesClient,
} from "@/ipc/index.ts";

import { type LayoutNode, type PaneId, type Template, paneIds } from "./layout.ts";
import type { WorkspaceSnapshot } from "./workspace.ts";

/** What a pane opened over a typed-in connection is called once kept. */
export const NOT_SAVED_LABEL = "SSH connection typed in by hand";

/** How a pane was launched, as the backend keeps it. O(1). */
export function launchOf(spec: SessionSpec | undefined): PaneLaunchSpec {
  switch (spec?.kind) {
    case undefined:
    case "local":
      return { kind: "local" };
    case "host":
      return { kind: "host", hostId: spec.hostId, transport: spec.plain ? "plainSsh" : "ssh" };
    case "telnet":
      return { kind: "host", hostId: spec.hostId, transport: "telnet" };
    case "mosh":
      return { kind: "host", hostId: spec.hostId, transport: "mosh" };
    case "tmux":
      return spec.control === undefined
        ? { kind: "host", hostId: spec.hostId, transport: spec.reattach ?? "tmux" }
        : { kind: "unavailable", label: spec.label, reason: "notRestorable" };
    case "serial":
      return { kind: "serial", port: spec.port };
    case "ssh":
      return { kind: "unavailable", label: NOT_SAVED_LABEL, reason: "connectionNotSaved" };
    case "unavailable":
      return spec.saved;
    default:
      return { kind: "local" };
  }
}

function treeOf(root: LayoutNode, launch: (pane: PaneId) => PaneLaunchSpec): PaneTreeSpec {
  if (root.kind === "pane") return { kind: "pane", launch: launch(root.id) };
  return {
    kind: "split",
    direction: root.direction,
    sizes: [...root.sizes],
    children: root.children.map((child) => treeOf(child, launch)),
  };
}

function tmuxWindow(spec: SessionSpec | undefined) {
  if (spec?.kind !== "tmux" || spec.control === undefined) return undefined;
  return { hostId: spec.hostId, control: spec.control, primaryPane: spec.primaryPane };
}

/**
 * The open tabs as the backend keeps them, each with its placement. No
 * project's selection is kept yet. O(P) for P panes.
 */
export function workspaceSpecOf(
  snapshot: WorkspaceSnapshot,
  specOf: (pane: PaneId) => SessionSpec | undefined,
): WorkspaceSpec {
  const paneTabs = new Map<PaneId, string>();
  const windows = new Map<PaneId, NonNullable<ReturnType<typeof tmuxWindow>>>();
  const active = snapshot.tabs.find((tab) => tab.id === snapshot.activeTabId);
  for (const tab of snapshot.tabs) {
    for (const pane of paneIds(tab.root)) {
      paneTabs.set(pane, tab.id);
      const window = tmuxWindow(specOf(pane));
      if (window) windows.set(pane, window);
    }
  }
  // A control client's windows are listed again on attach. Keep one way back
  // to that session even after its first pane closes.
  const anchors = new Map<number, PaneId>();
  for (const [pane, window] of windows) {
    const primary = window.primaryPane;
    if (primary !== undefined && paneTabs.has(primary)) {
      anchors.set(window.control, primary);
    } else if (pane === active?.focused || !anchors.has(window.control)) {
      anchors.set(window.control, pane);
    }
  }
  const tabs = snapshot.tabs.filter(({ root }) => {
    if (root.kind !== "pane") return true;
    const window = windows.get(root.id);
    return !window || anchors.get(window.control) === root.id;
  });
  const activeWindow = active?.root.kind === "pane" ? windows.get(active.root.id) : undefined;
  const activeAnchor = activeWindow && anchors.get(activeWindow.control);
  const activeTab = (activeAnchor && paneTabs.get(activeAnchor)) ?? active?.id;
  return {
    tabs: tabs.map((tab) => {
      return {
        id: tab.id,
        // Only a name the user gave is kept. A tab without one is named by
        // what runs in it, which for a typed-in connection is its endpoint.
        title: tab.name ?? "",
        hostId: tab.host,
        projectId: tab.project,
        kind: tab.kind,
        folder: null,
        tree: treeOf(tab.root, (pane) => {
          const window = windows.get(pane);
          return window && anchors.get(window.control) === pane
            ? { kind: "host", hostId: window.hostId, transport: "tmux" }
            : launchOf(specOf(pane));
        }),
      };
    }),
    activeTab: tabs.some((tab) => tab.id === activeTab) ? (activeTab ?? null) : null,
    selections: [],
  };
}

/** A kept tab as a template to open, each pane through `open`. O(n). */
export function templateOf(
  tree: PaneTreeSpec,
  open: (launch: PaneLaunchSpec) => SessionSpec,
): Template<SessionSpec> {
  if (tree.kind === "pane") return { kind: "pane", spec: open(tree.launch) };
  return {
    kind: "split",
    direction: tree.direction,
    // A share the backend could not keep comes back as `null`: an equal one.
    sizes: tree.sizes.map((size) => size ?? 1),
    children: tree.children.map((child) => templateOf(child, open)),
  };
}

/**
 * Saves at most once per task: a burst of changes in one turn of the event
 * loop sends one copy, the last. Copies go one after another, so the
 * backend never takes an older one after a newer; it spaces the writes.
 */
export class WorkspaceSaver {
  readonly #client: WorkspacesClient;
  readonly #current: () => WorkspaceSpec;
  #queued = false;
  #sending: Promise<void> = Promise.resolve();

  constructor(client: WorkspacesClient, current: () => WorkspaceSpec) {
    this.#client = client;
    this.#current = current;
  }

  changed(): void {
    if (this.#queued) return;
    this.#queued = true;
    queueMicrotask(() => {
      if (this.#queued) this.#send();
    });
  }

  /**
   * Sends what is queued and resolves once the backend has every copy,
   * including copies of changes made while it waited.
   */
  async drain(): Promise<void> {
    if (this.#queued) this.#send();
    const sending = this.#sending;
    await sending;
    if (this.#queued || sending !== this.#sending) await this.drain();
  }

  #send(): void {
    this.#queued = false;
    const workspace = this.#current();
    this.#sending = this.#sending
      .then(() => this.#client.save(workspace))
      .catch((error: unknown) => {
        console.warn("could not save the workspace", error);
      });
  }
}

/** The key the webview kept its saved workspaces under, before `state.db`. */
const LEGACY_KEY = "tauminus.workspaces";

/**
 * Imports the old saved workspaces once. The key is removed only when the
 * backend has stored and read back its exact text, and only if the text is
 * still the same; otherwise it stays and the reason is returned. Returns
 * what to tell the user, or undefined when there is nothing to tell.
 */
export async function importLegacyWorkspaces(
  storage: Storage | undefined,
  client: WorkspacesClient,
): Promise<string | undefined> {
  let raw: string | null = null;
  try {
    raw = storage?.getItem(LEGACY_KEY) ?? null;
  } catch {
    return undefined;
  }
  if (raw === null) return undefined;
  let report: LegacyImportView;
  try {
    report = await client.importLegacy(raw);
  } catch (error) {
    return `Saved workspaces were not imported: ${error instanceof Error ? error.message : String(error)}`;
  }
  if (report.deleteKey) {
    try {
      if (storage?.getItem(LEGACY_KEY) === raw) storage.removeItem(LEGACY_KEY);
    } catch {
      // The next start finds the same text and removes it then.
    }
  }
  return legacyNotice(report);
}

/** What an import tells the user, or undefined when it did nothing to tell. */
export function legacyNotice(report: LegacyImportView): string | undefined {
  const notes: string[] = [];
  if (report.imported.length > 0) {
    const n = report.imported.length;
    notes.push(`Imported ${n} saved workspace${n === 1 ? "" : "s"}: ${report.imported.join(", ")}`);
  }
  if (report.converted.length > 0) {
    const endpoints = report.converted.map((c) => `${c.endpoint} (${c.workspace})`);
    notes.push(
      `connections typed in by hand are not kept; choose a saved host for ${endpoints.join(", ")}`,
    );
  }
  for (const skip of report.skipped) notes.push(`${skip.workspace} was skipped: ${skip.why}`);
  if (report.kept) notes.push(`Saved workspaces were not imported: ${report.kept}`);
  return notes.length > 0 ? notes.join("; ") : undefined;
}
