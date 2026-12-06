// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

// The current workspace in memory for tests and the `e2e` build. It keeps
// the backend's bounds (64 panes, 16 per tab, unique tab ids, a selection
// names a tab of its own project, a Home tab is on This computer) and holds
// what was saved last. A kept tab without a project or a kind, or a Home tab
// on a saved host, fails to load with the reason, as in the backend, and
// every save after that load writes it back after the view's tabs, under a
// free `kept-N` id when the view now uses its id. A failed tab whose row the
// store would refuse (a blank id, project, kind or host) is reported with
// `kept: false` and dropped by the next save. A tab that loads but whose tree
// does not read holds one placeholder and is listed in `unreadableTabs`; a
// failed tab never is. The `e2e` build keeps it in session storage, so a
// reload restores the tabs as the app does. The legacy import only counts what it is given: the real parser
// and its tests live in the backend.

import { SessionCommandError } from "./sessions.ts";
import type {
  FailedTabView,
  LegacyImportView,
  LoadedWorkspaceView,
  PaneTreeSpec,
  SavedTabSpec,
  WorkspaceSpec,
  WorkspacesClient,
} from "./workspaces.ts";

const MAX_PANES = 64;
const MAX_PANES_PER_TAB = 16;
const KEY = "tauminus.e2e.workspace";
const KINDS: ReadonlySet<unknown> = new Set(["terminal", "agent", "preview", "diff"]);

export interface FakeWorkspaceOptions {
  /** Keeps the workspace across reloads; absent keeps it in memory only. */
  storage?: Storage;
  /** Saved hosts that no longer exist. */
  missingHosts?: () => readonly string[];
}

export interface FakeWorkspace extends WorkspacesClient {
  /** How many saves the client took, for tests. */
  readonly saves: number;
  /** The last workspace saved, for tests. */
  readonly saved: WorkspaceSpec | undefined;
  /** Closes the window as the backend does: drains the view first. */
  close(): Promise<void>;
  /**
   * Holds the saves that start from now on until the returned function is
   * called, as a slow backend would.
   */
  holdSaves(): () => void;
}

function panes(tree: PaneTreeSpec): number {
  return tree.kind === "pane" ? 1 : tree.children.reduce((sum, c) => sum + panes(c), 0);
}

function hosts(tree: PaneTreeSpec, into: Set<string>): Set<string> {
  if (tree.kind === "split") {
    for (const child of tree.children) hosts(child, into);
  } else if (tree.launch.kind === "host") {
    into.add(tree.launch.hostId);
  }
  return into;
}

function invalid(message: string): SessionCommandError {
  return new SessionCommandError({ code: "invalid_argument", message });
}

function check(workspace: WorkspaceSpec): void {
  const ids = new Set<string>();
  let total = 0;
  for (const tab of workspace.tabs) {
    if (ids.has(tab.id)) throw invalid("tab id: it is used twice");
    ids.add(tab.id);
    if (tab.projectId === "home" && tab.hostId !== null) {
      throw invalid("tab: the Home project is on This computer only");
    }
    const count = panes(tab.tree);
    if (count > MAX_PANES_PER_TAB) {
      throw new SessionCommandError({ code: "limit_reached", message: "panes in a tab" });
    }
    total += count;
  }
  if (total > MAX_PANES) {
    throw new SessionCommandError({ code: "limit_reached", message: "panes" });
  }
  const projects = new Set<string>();
  for (const selection of workspace.selections ?? []) {
    const tab = workspace.tabs.find((t) => t.id === selection.tabId);
    if (projects.has(selection.projectId) || tab?.projectId !== selection.projectId) {
      throw invalid("selection: it names a tab of another project");
    }
    projects.add(selection.projectId);
  }
}

/** Why a kept tab does not load, as the backend says it. */
function failure(tab: Partial<SavedTabSpec>): string | undefined {
  if (typeof tab.projectId !== "string") return "it has no project";
  if (tab.kind === undefined || tab.kind === null) return "it has no kind";
  if (!KINDS.has(tab.kind)) return `its kind ${JSON.stringify(tab.kind)} is not known`;
  if (tab.projectId === "home" && tab.hostId !== null && tab.hostId !== undefined) {
    return "tab is not valid: the Home project is on This computer only";
  }
  return undefined;
}

/** Whether a stored id field is absent, or one the store takes. */
function idFits(value: unknown): boolean {
  return typeof value !== "string" || (value.trim() !== "" && !value.includes("\0"));
}

/** Whether the store takes a failed tab's row back, as the backend checks it. */
function rowFits(tab: Partial<SavedTabSpec>): boolean {
  return (
    typeof tab.id === "string" &&
    idFits(tab.id) &&
    [tab.hostId, tab.projectId, tab.kind].every(idFits)
  );
}

/** Whether a stored tree reads as a pane tree. */
function readable(tree: unknown): boolean {
  if (typeof tree !== "object" || tree === null || !("kind" in tree)) return false;
  if (tree.kind === "pane") {
    return "launch" in tree && typeof tree.launch === "object" && tree.launch !== null;
  }
  return (
    tree.kind === "split" &&
    "children" in tree &&
    Array.isArray(tree.children) &&
    tree.children.length > 0 &&
    tree.children.every(readable)
  );
}

const UNREADABLE: PaneTreeSpec = {
  kind: "pane",
  launch: { kind: "unavailable", label: "This tab could not be read", reason: "notRestorable" },
};

export function fakeWorkspace(options: FakeWorkspaceOptions = {}): FakeWorkspace {
  let saved: WorkspaceSpec | undefined;
  try {
    const kept = options.storage?.getItem(KEY);
    // A test fake: what it wrote itself is taken as it is.
    const parsed: WorkspaceSpec | null = kept ? JSON.parse(kept) : null;
    saved = parsed ?? undefined;
  } catch {
    saved = undefined;
  }
  type Named = { id: string; name: string; workspace: WorkspaceSpec };
  const namedKey = KEY + ".named";
  let named: Named[] = JSON.parse(options.storage?.getItem(namedKey) ?? "[]");
  const keepNamed = (next: Named[]) => {
    options.storage?.setItem(namedKey, JSON.stringify(next));
    named = next;
  };
  let saves = 0;
  let kept: SavedTabSpec[] = [];
  let drain: (() => Promise<void>) | undefined;
  let held: Promise<void> | undefined;
  return {
    async listNamed() {
      return named.map(({ id, name }) => ({ id, name }));
    },
    async saveNamed(name, workspace) {
      check(workspace);
      if (!name.trim() || Array.from(name).length > 64) throw new Error("Use 1 to 64 characters.");
      if (named.some((w) => w.name === name))
        throw new Error("A workspace already uses this name.");
      if (named.length >= 50) throw new Error("The limit is 50 named workspaces.");
      keepNamed([
        ...named,
        { id: crypto.randomUUID(), name, workspace: structuredClone(workspace) },
      ]);
    },
    async loadNamed(id) {
      const found = named.find((w) => w.id === id);
      if (!found) throw new Error("No such named workspace.");
      const copy = fakeWorkspace(
        options.missingHosts ? { missingHosts: options.missingHosts } : {},
      );
      await copy.save(found.workspace);
      return copy.load();
    },
    async deleteNamed(id) {
      if (!named.some((w) => w.id === id)) throw new Error("No such named workspace.");
      keepNamed(named.filter((w) => w.id !== id));
    },
    holdSaves() {
      const release: { done?: () => void } = {};
      const promise = new Promise<void>((done) => {
        release.done = done;
      });
      held = promise;
      return () => {
        if (held === promise) held = undefined;
        release.done?.();
      };
    },
    async onClose(handler) {
      drain = handler;
    },
    async close() {
      await drain?.();
    },
    get saves() {
      return saves;
    },
    get saved() {
      return saved;
    },
    async load(): Promise<LoadedWorkspaceView> {
      const workspace = structuredClone(saved ?? { tabs: [], activeTab: null, selections: [] });
      const failedTabs: FailedTabView[] = [];
      const unreadableTabs: string[] = [];
      kept = [];
      workspace.tabs = workspace.tabs.filter((tab) => {
        const why = failure(tab);
        if (why !== undefined) {
          const fits = rowFits(tab);
          failedTabs.push({ id: tab.id, why, kept: fits });
          if (fits) kept.push(tab);
          return false;
        }
        // Only a placeholder that enters the workspace counts as unreadable.
        if (!readable(tab.tree)) {
          unreadableTabs.push(tab.id);
          tab.tree = structuredClone(UNREADABLE);
        }
        return true;
      });
      const failed = new Set(failedTabs.map((f) => f.id));
      workspace.selections = (workspace.selections ?? []).filter((s) => !failed.has(s.tabId));
      const listedHosts = new Set<string>();
      for (const tab of workspace.tabs) hosts(tab.tree, listedHosts);
      const gone = new Set(options.missingHosts?.() ?? []);
      return {
        workspace,
        missingHosts: [...listedHosts].filter((h) => gone.has(h)),
        unreadableTabs,
        failedTabs,
      };
    },
    async save(workspace) {
      check(workspace);
      if (held) await held;
      saves += 1;
      saved = structuredClone(workspace);
      const views = new Set(workspace.tabs.map((t) => t.id));
      const used = new Set([...views, ...kept.map((t) => t.id)]);
      let next = 0;
      for (const tab of kept) {
        let id = tab.id;
        if (views.has(id)) {
          do {
            next += 1;
            id = `kept-${next}`;
          } while (used.has(id));
          used.add(id);
        }
        saved.tabs.push({ ...structuredClone(tab), id });
      }
      try {
        options.storage?.setItem(KEY, JSON.stringify(saved));
      } catch {
        // A full storage keeps the copy in memory.
      }
    },
    async importLegacy(raw): Promise<LegacyImportView> {
      let names: string[];
      try {
        const parsed: unknown = JSON.parse(raw);
        if (!Array.isArray(parsed)) throw new Error("not a list");
        names = parsed.map((w: unknown, i) =>
          typeof w === "object" && w !== null && "name" in w && typeof w.name === "string"
            ? w.name
            : `Workspace ${i + 1}`,
        );
      } catch (error) {
        return {
          deleteKey: false,
          imported: [],
          skipped: [],
          converted: [],
          kept: `the saved workspaces could not be read: ${String(error)}`,
        };
      }
      return { deleteKey: true, imported: names, skipped: [], converted: [], kept: null };
    },
  };
}
