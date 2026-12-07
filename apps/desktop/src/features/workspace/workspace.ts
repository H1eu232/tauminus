// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import type { GitDiffScopeSpec } from "@/ipc/git.ts";
import { PaneRatios } from "./pane-ratios.ts";
import type { LayoutClass, LayoutClient } from "@/ipc/layout.ts";

import {
  type Direction,
  type LayoutNode,
  type PaneId,
  type Side,
  type Template,
  balanced,
  closePane,
  countPanes,
  dropPane,
  fromTemplate,
  neighbor,
  pane,
  paneIds,
  paneReceivingSpace,
  renamePane,
  resizeSplit,
  splitPane,
  templatePanes,
  toTemplate,
} from "./layout.ts";

/** What the workspace needs from a terminal; `TerminalController` satisfies it. */
export interface PaneTerminal {
  getStatus(): { kind: string; code?: unknown };
  subscribe(listener: () => void): () => void;
  focus(): void;
  dispose(): void;
  /** Settles once the terminal's session is closed, after `dispose`. */
  readonly closed?: Promise<void>;
  /** Holds the first open until the other pane's session is closed. */
  holdOpenUntil?(until: Promise<unknown>): void;
}

/** What a tab shows. */
export type TabKind = "terminal" | "agent" | "preview" | "diff";

/** The project every shell of This computer opens in unless one is chosen. */
export const HOME_PROJECT = "home";

/** Where a tab belongs: a host (`null` for This computer), a project and a kind. */
export interface Placement {
  readonly host: string | null;
  readonly project: string;
  readonly kind: TabKind;
}

/** A terminal tab in Home on This computer. */
export const HOME_TERMINAL: Placement = { host: null, project: HOME_PROJECT, kind: "terminal" };

export interface Tab extends Placement {
  /** Saved tunnel this preview tab uses. */
  readonly previewRule?: string;
  readonly folder?: string;
  readonly diff?: {
    revision: number;
    path: string;
    scope: GitDiffScopeSpec;
    editorPath?: string;
    root: string;
  };
  readonly id: string;
  readonly root: LayoutNode;
  readonly focused: PaneId;
  /** The name the user gave the tab. Absent, the tab takes its focused pane's title. */
  readonly name?: string;
  /** The tab that was active when this one opened: the one shown again when it closes. */
  readonly opener?: string;
}

/** Tabs a strip shows together: the same host and project. O(1). */
export function placeGroup(tab: Placement): string {
  return `${tab.host === null ? "local" : `host:${tab.host}`}\u0000${tab.project}`;
}

/** UTF-8 bytes a tab name keeps: the store's bound for a tab title. */
export const MAX_TAB_NAME_BYTES = 1024;

const GRAPHEMES = new Intl.Segmenter(undefined, { granularity: "grapheme" });
const UTF8 = new TextEncoder();

/**
 * A name as a tab keeps it: trimmed, cut at a character boundary to at most
 * `MAX_TAB_NAME_BYTES` bytes of UTF-8. O(n).
 */
export function tabName(name: string): string {
  let kept = "";
  let bytes = 0;
  for (const { segment } of GRAPHEMES.segment(name.trim())) {
    bytes += UTF8.encode(segment).length;
    if (bytes > MAX_TAB_NAME_BYTES) break;
    kept += segment;
  }
  return kept.trim();
}

/** `tab` with `name`, or with none when it is blank. O(1). */
function withName(tab: Tab, name: string): Tab {
  const next: Tab = {
    ...(tab.diff ? { diff: tab.diff } : {}),
    ...(tab.previewRule ? { previewRule: tab.previewRule } : {}),
    id: tab.id,
    ...(tab.folder !== undefined ? { folder: tab.folder } : {}),
    host: tab.host,
    project: tab.project,
    kind: tab.kind,
    root: tab.root,
    focused: tab.focused,
    ...(tab.opener === undefined ? {} : { opener: tab.opener }),
  };
  return name ? { ...next, name } : next;
}

/** What a new tab starts with besides its placement. */
export interface TabOptions {
  readonly previewRule?: string;
  readonly folder?: string;
  readonly diff?: Tab["diff"];
  /** A name the user gave it, such as one kept in `state.db`. */
  readonly name?: string | undefined;
  /**
   * The tab is put back from `state.db`, which keeps no opener: the tab
   * active before it is not the one it was opened from, so it gets none.
   */
  readonly restored?: boolean;
  readonly savedId?: string;
  readonly opener?: string;
}

/** Whether a tab or pane opened, and why not when it did not. */
export type Opened = { readonly ok: true } | { readonly ok: false; readonly reason: string };

export interface WorkspaceSnapshot {
  readonly tabs: readonly Tab[];
  readonly activeTabId: string | undefined;
}

/** More than 16 panes stop being readable on one screen. */
export const MAX_PANES_PER_TAB = 16;
/** Matches the backend's session limit (`SessionConfig::max_sessions`). */
export const MAX_PANES = 64;

const OPENED: Opened = { ok: true };
const CLOSED: Opened = { ok: false, reason: "The workspace is closed" };
const EMPTY: Opened = { ok: false, reason: "The layout holds no pane" };
const NO_TAB: Opened = { ok: false, reason: "No tab is open" };
const TAB_FULL: Opened = {
  ok: false,
  reason: `A tab holds at most ${String(MAX_PANES_PER_TAB)} panes`,
};
const ALL_FULL: Opened = {
  ok: false,
  reason: `At most ${String(MAX_PANES)} terminals can be open at once`,
};

/**
 * Tabs, their pane layouts, and the terminal in each pane.
 *
 * Lives outside React: views read immutable snapshots through
 * `useSyncExternalStore`, and every change replaces the snapshot, so a view
 * re-renders only when what it reads has changed.
 *
 * Terminals are created on demand and disposed exactly once, when their pane
 * closes. A pane whose shell exits with code 0 closes itself, like a terminal
 * window; any other exit stays open so its message can be read.
 *
 * Each pane records what it was opened with (`S`, such as an SSH target), so
 * splitting a pane opens the same thing again.
 *
 * Every tab has a placement: its host, its project and its kind.
 *
 * Cost: finding a tab by id is O(1) through a map rebuilt on each change;
 * changes that copy the tab list are O(t) for t tabs; pane operations are
 * O(n) in the tab's layout (n <= 31); finding a pane's tab is O(P) for
 * P <= 64 panes in total; terminal lookup is O(1).
 */
export class Workspace<T extends PaneTerminal = PaneTerminal, S = undefined> {
  readonly #create: (paneId: PaneId, spec: S | undefined) => T;
  /** Which strip a tab shows in; tabs of one group cycle, move and close among themselves. */
  readonly #group: (tab: Tab) => string;
  readonly #terminals = new Map<
    PaneId,
    { terminal: T; spec: S | undefined; unsubscribe: () => void }
  >();
  readonly #background = new Map<
    PaneId,
    {
      paneId: PaneId;
      tab: Tab;
      /** Folder to restore when this pane returns as its own tab. */
      folder: string | undefined;
      terminal: T;
      spec: S | undefined;
      unsubscribe: () => void;
    }
  >();
  #retained: readonly { paneId: PaneId; tab: Tab; terminal: T }[] = [];
  readonly getRetainedTerminals = () => this.#retained;

  #refreshRetained(): void {
    this.#retained = [...this.#background.values()];
  }
  readonly #listeners = new Set<() => void>();
  #snapshot: WorkspaceSnapshot = { tabs: [], activeTabId: undefined };
  #byId = new Map<string, Tab>();
  #tabsIndexed: readonly Tab[] = [];
  #nextId = 1;
  #disposed = false;

  /**
   * `group` names the strip a tab shows in; by default its host and
   * project. It is read at the time of each call, so it may look at panes.
   */
  constructor(
    create: (paneId: PaneId, spec: S | undefined) => T,
    group: (tab: Tab) => string = placeGroup,
  ) {
    this.#create = create;
    this.#group = group;
  }

  /** The strip `tab` shows in. O(1) plus the group function's cost. */
  groupKey(tab: Tab): string {
    return this.#group(tab);
  }

  /** The tabs shown together with `tab`, in strip order. O(t). */
  groupOf(tab: Tab): Tab[] {
    const key = this.#group(tab);
    return this.#snapshot.tabs.filter((t) => this.#group(t) === key);
  }

  subscribe = (listener: () => void): (() => void) => {
    this.#listeners.add(listener);
    return () => this.#listeners.delete(listener);
  };

  #display = this.#snapshot;
  #displayById = new Map<string, Tab>();
  #layoutRevision = 0;

  get layoutRevision(): number {
    return this.#layoutRevision;
  }

  #ratios: PaneRatios | undefined;

  usePaneRatios(client: LayoutClient, failed: (message: string) => void): void {
    this.#ratios = new PaneRatios(client, () => this.#update(this.#snapshot), failed);
    this.#ratios.select("desktop");
  }

  setLayoutClass(device: LayoutClass): void {
    if (this.#ratios && this.#ratios.device !== device) {
      this.#layoutRevision++;
      this.#ratios.select(device);
    }
  }

  async drainPaneRatios(): Promise<void> {
    await this.#ratios?.drain();
  }

  getSharedSnapshot = (): WorkspaceSnapshot => this.#snapshot;
  getSnapshot = (): WorkspaceSnapshot => this.#display;

  /** The tab with `id`. O(1). */
  tab(id: string): Tab | undefined {
    return this.#displayById.get(id);
  }

  get activeTab(): Tab | undefined {
    const { activeTabId } = this.#snapshot;
    return activeTabId === undefined ? undefined : this.#displayById.get(activeTabId);
  }

  terminal(paneId: PaneId): T | undefined {
    return this.#terminals.get(paneId)?.terminal;
  }

  get paneCount(): number {
    return this.#terminals.size + this.#background.size;
  }

  /** What the focused pane of the active tab was opened with. O(1). */
  focusedSpec(): S | undefined {
    const tab = this.activeTab;
    return tab ? this.#terminals.get(tab.focused)?.spec : undefined;
  }

  /**
   * Opens a tab placed at `placement` with one pane and makes it active.
   * At the pane limit it opens nothing and says why.
   */
  openDiff(
    project: { id: string; host: string | null; path: string },
    path: string,
    scope: GitDiffScopeSpec = "head",
    editorPath?: string,
    options?: TabOptions,
  ): string | undefined {
    if (this.#disposed) return undefined;
    const existing = this.#snapshot.tabs.find(
      (tab) =>
        tab.project === project.id &&
        tab.host === project.host &&
        tab.diff?.root === project.path &&
        tab.diff.path === path,
    );
    if (existing) {
      if (existing.diff)
        this.#replaceTab({
          ...existing,
          diff: {
            ...existing.diff,
            scope,
            ...(editorPath === undefined ? {} : { editorPath }),
            revision: existing.diff.revision + 1,
          },
        });
      this.activateTab(existing.id);
      return existing.id;
    }
    const id = this.#id("diff");
    return this.#add({ host: project.host, project: project.id, kind: "diff" }, pane(id), id, {
      name: path.split("/").at(-1) + " - Diff",
      ...options,
      diff: {
        path,
        scope,
        ...(editorPath === undefined ? {} : { editorPath }),
        root: project.path,
        revision: 0,
      },
    });
  }

  restoreDiffOpener(id: string, opener?: string) {
    const tab = this.#byId.get(id);
    if (!tab?.diff) return;
    const { opener: previous, ...rest } = tab;
    if (previous !== opener) this.#replaceTab(opener === undefined ? rest : { ...rest, opener });
  }

  newTab(placement: Placement, spec?: S, options?: TabOptions): Opened {
    if (this.#disposed) return CLOSED;
    if (this.paneCount >= MAX_PANES) return ALL_FULL;
    const paneId = this.#newPane(spec);
    this.#add(placement, pane(paneId), paneId, options);
    return OPENED;
  }

  /**
   * Opens `template` as a new active tab placed at `placement`. When it
   * holds no pane or would pass a pane limit, it opens nothing and says why.
   */
  openTemplate(
    template: Template<S | undefined>,
    placement: Placement,
    options?: TabOptions,
    reuse?: (spec: S | undefined) => PaneId | undefined,
  ): Opened {
    const count = templatePanes(template);
    if (this.#disposed) return CLOSED;
    if (count === 0) return EMPTY;
    if (count > MAX_PANES_PER_TAB) return TAB_FULL;
    const fresh = new Map<PaneId, S | undefined>();
    const retained = new Set<PaneId>();
    const root = fromTemplate(
      template,
      (spec) => {
        const id = reuse?.(spec);
        if (id && this.#background.has(id) && !retained.has(id)) {
          retained.add(id);
          return id;
        }
        const created = this.#id("pane");
        fresh.set(created, spec);
        return created;
      },
      () => this.#id("split"),
    );
    const [first] = root ? paneIds(root) : [];
    if (!root || !first) return EMPTY;
    if (this.paneCount + fresh.size > MAX_PANES) return ALL_FULL;
    for (const [id, spec] of fresh) this.#newPane(spec, id);
    for (const id of retained) this.#resumePane(id);
    this.#add(placement, root, first, options);
    return OPENED;
  }

  /** Each tab's layout with what its panes were opened with, in tab order. O(P). */
  templates(): Template<S | undefined>[] {
    return this.#snapshot.tabs.map((tab) =>
      toTemplate(tab.root, (id) => this.#terminals.get(id)?.spec),
    );
  }

  /**
   * Closes a tab and disposes its terminals. When it was active, the tab it
   * was opened from becomes active if it is in the same group, else the
   * last tab of the group; a group left empty leaves no tab active. O(t).
   */
  closeTab(tabId: string): void {
    const { tabs, activeTabId } = this.#snapshot;
    const tab = this.#byId.get(tabId);
    if (!tab) {
      return;
    }
    const group = this.groupOf(tab).filter((t) => t.id !== tabId);
    const remaining = tabs.filter((t) => t.id !== tabId);
    const opener = group.find((t) => t.id === tab.opener);
    const nextActive =
      activeTabId === tabId ? (opener ?? group[group.length - 1])?.id : activeTabId;
    this.#update({ tabs: remaining, activeTabId: nextActive });
    for (const paneId of paneIds(tab.root)) {
      this.#disposePane(paneId);
    }
    // The layout changed before its terminals went: whoever keeps state for
    // them reads it again now that they are gone.
    for (const listener of this.#listeners) listener();
  }

  /** Shows no tab, as when a project with no tab of its own is picked. */
  deactivate(): void {
    if (this.#snapshot.activeTabId !== undefined) {
      this.#update({ ...this.#snapshot, activeTabId: undefined });
    }
  }

  /**
   * Gives a tab a name, trimmed and cut to `MAX_TAB_NAME_BYTES`. A
   * blank name gives the tab back its pane's title. O(t).
   */
  renameTab(tabId: string, name: string): void {
    const tab = this.#byId.get(tabId);
    if (!tab) return;
    const given = tabName(name);
    if ((tab.name ?? "") === given) return;
    this.#replaceTab(withName(tab, given));
  }

  activateTab(tabId: string): void {
    if (this.#byId.has(tabId)) {
      this.#update({ ...this.#snapshot, activeTabId: tabId });
    }
  }

  /** Activates the tab `delta` places away in the active tab's group, wrapping around. O(t). */
  cycleTab(delta: number): void {
    const active = this.activeTab;
    if (!active) return;
    const tabs = this.groupOf(active);
    const index = tabs.findIndex((tab) => tab.id === active.id);
    const next = tabs[(((index + delta) % tabs.length) + tabs.length) % tabs.length];
    if (next) this.activateTab(next.id);
  }

  /** Moves a tab to position `to` of the whole tab list, clamped to it. */
  moveTab(tabId: string, to: number): void {
    const tabs = [...this.#snapshot.tabs];
    const from = tabs.findIndex((tab) => tab.id === tabId);
    if (from < 0) return;
    if (!Number.isFinite(to)) return;
    const target = Math.max(0, Math.min(tabs.length - 1, Math.trunc(to)));
    if (target === from) return;
    const [tab] = tabs.splice(from, 1);
    if (tab) tabs.splice(target, 0, tab);
    this.#update({ ...this.#snapshot, tabs });
  }

  /**
   * Moves a tab to where `targetId` is, as a drop on that tab: after it when
   * moving right, before it when moving left. Only within one group. O(t).
   */
  moveTabTo(tabId: string, targetId: string): void {
    const tab = this.#byId.get(tabId);
    const target = this.#byId.get(targetId);
    if (!tab || !target || tab === target) return;
    if (this.#group(tab) !== this.#group(target)) return;
    this.moveTab(tabId, this.#snapshot.tabs.indexOf(target));
  }

  /** Moves the active tab `delta` places among the tabs of its group. O(t). */
  moveActiveTab(delta: number): void {
    const active = this.activeTab;
    if (!active) return;
    const tabs = this.groupOf(active);
    const index = tabs.findIndex((tab) => tab.id === active.id);
    const to = Math.max(0, Math.min(tabs.length - 1, index + Math.trunc(delta)));
    const target = tabs[to];
    if (target) this.moveTabTo(active.id, target.id);
  }

  /**
   * Splits the active tab's focused pane, opening `spec`, or what that pane
   * was opened with. The new pane gets focus. At the per-tab or total pane
   * limit it opens nothing and says why.
   */
  split(direction: Direction, spec?: S): Opened {
    const tab = this.#byId.get(this.#snapshot.activeTabId ?? "");
    if (!tab) return NO_TAB;
    if (tab.diff) return { ok: false, reason: "A diff tab cannot be split." };
    if (countPanes(tab.root) >= MAX_PANES_PER_TAB) return TAB_FULL;
    if (this.paneCount >= MAX_PANES) return ALL_FULL;
    const paneId = this.#newPane(spec ?? this.#terminals.get(tab.focused)?.spec);
    const root = splitPane(tab.root, tab.focused, direction, paneId, this.#id("split"));
    this.#replaceTab({ ...tab, root, focused: paneId });
    return OPENED;
  }

  /**
   * Adds a pane opening `spec` beside `target` in tab `tabId`, without taking
   * focus or the active tab. At a pane limit it opens nothing and says why.
   */
  splitIn(
    tabId: string,
    target: PaneId,
    direction: Direction,
    spec: S,
  ): Opened & { pane?: PaneId } {
    const tab = this.#byId.get(tabId);
    if (!tab || !paneIds(tab.root).includes(target)) return NO_TAB;
    if (countPanes(tab.root) >= MAX_PANES_PER_TAB) return TAB_FULL;
    if (this.paneCount >= MAX_PANES) return ALL_FULL;
    const paneId = this.#newPane(spec);
    const root = splitPane(tab.root, target, direction, paneId, this.#id("split"));
    this.#replaceTab({ ...tab, root });
    return { ok: true, pane: paneId };
  }

  /**
   * Shows `spec` where `paneId` is, with the same place and size. The old
   * terminal is disposed once `ready` says the new one is up (or failed), so
   * a session client that serves both never sees a moment with no pane
   * shown. Without `ready`, or at the pane limit, it is disposed at once and
   * the new one opens after its session closed. Returns the new pane.
   */
  replacePane(paneId: PaneId, spec: S, ready?: (fresh: T) => Promise<unknown>): PaneId | undefined {
    const tab = this.#tabOf(paneId);
    if (!tab || this.#disposed) return undefined;
    // At the pane limit a second terminal cannot exist beside the old one,
    // and the backend holds at most as many sessions as there are panes: the
    // old pane goes first, and the new one opens once its session is closed.
    const handoff = this.paneCount >= MAX_PANES;
    const old = this.#terminals.get(paneId)?.terminal;
    const fresh = this.#newPane(spec);
    const root = renamePane(tab.root, paneId, fresh);
    this.#replaceTab({ ...tab, root, focused: tab.focused === paneId ? fresh : tab.focused });
    const terminal = this.#terminals.get(fresh)?.terminal;
    if (handoff) {
      this.#disposePane(paneId);
      if (terminal && old?.closed) terminal.holdOpenUntil?.(old.closed);
    } else if (ready && terminal) {
      void ready(terminal)
        .catch(() => undefined)
        .finally(() => this.#disposePane(paneId));
    } else {
      this.#disposePane(paneId);
    }
    return fresh;
  }

  /**
   * Closes a pane, the focused one by default. Closing the last pane closes
   * its tab. With `keepShares` the other panes keep their shares in proportion
   * to each other, as for a pane that never showed anything.
   */
  closePane(paneId?: PaneId, keepShares = false): void {
    const tab = paneId ? this.#tabOf(paneId) : this.#byId.get(this.#snapshot.activeTabId ?? "");
    const target = paneId ?? tab?.focused;
    if (!tab || !target) return;
    const root = keepShares ? dropPane(tab.root, target) : closePane(tab.root, target);
    if (!root) {
      this.closeTab(tab.id);
      return;
    }
    const remaining = paneIds(root);
    // Focus follows the pane that grows into the freed space.
    const focused =
      tab.focused === target
        ? (paneReceivingSpace(tab.root, target) ?? remaining[0] ?? tab.focused)
        : tab.focused;
    this.#replaceTab({ ...tab, root, focused });
    this.#disposePane(target);
  }

  focusPane(paneId: PaneId): void {
    const tab = this.#tabOf(paneId);
    if (!tab) return;
    if (tab.focused !== paneId || this.#snapshot.activeTabId !== tab.id) {
      this.#update({
        tabs: this.#snapshot.tabs.map((t) => (t.id === tab.id ? { ...t, focused: paneId } : t)),
        activeTabId: tab.id,
      });
    }
    this.terminal(paneId)?.focus();
  }

  /** Moves focus to the pane on `side` of the focused one, if there is one. */
  focusNeighbor(side: Side): void {
    const tab = this.activeTab;
    if (!tab) return;
    const next = neighbor(tab.root, tab.focused, side);
    if (next) this.focusPane(next);
  }

  /** Gives every pane of a split in the active tab the same share. */
  balance(): void {
    const tab = this.activeTab;
    if (tab) void this.#balanceTab(tab).catch(() => {});
  }

  /**
   * Gives every pane of every split, in every tab, the same share, as Reset
   * layout does. Tabs and panes stay. O(n) in the panes of all tabs.
   */
  #balanceTab(tab: Tab): Promise<void> {
    const root = balanced(tab.root);
    if (!this.#ratios) {
      this.#replaceTab({ ...tab, root });
      return Promise.resolve();
    }
    const overrides = new Map<string, readonly number[]>();
    const collect = (node: LayoutNode) => {
      if (node.kind === "split") {
        overrides.set(node.id, node.sizes);
        node.children.forEach(collect);
      }
    };
    collect(root);
    return this.#ratios.set(tab, overrides);
  }

  async balanceAll(): Promise<void> {
    if (this.#ratios) {
      await Promise.all(
        this.#snapshot.tabs
          .filter((tab) => tab.root.kind === "split")
          .map((tab) => this.#balanceTab(tab)),
      );
      return;
    }
    const tabs: Tab[] = [];
    let changed = false;
    for (const tab of this.#snapshot.tabs) {
      if (tab.root.kind === "split") {
        tabs.push({ ...tab, root: balanced(tab.root) });
        changed = true;
      } else {
        tabs.push(tab);
      }
    }
    if (changed) this.#update({ ...this.#snapshot, tabs });
  }

  resize(tabId: string, splitId: string, sizes: readonly number[]): void {
    const tab = this.#byId.get(tabId);
    if (!tab) return;
    const root = resizeSplit(tab.root, splitId, sizes);
    if (root === tab.root) return;
    this.#layoutRevision++;
    if (!this.#ratios) {
      this.#replaceTab({ ...tab, root });
      return;
    }
    const collect = (node: LayoutNode): readonly number[] | undefined => {
      if (node.kind === "pane") return undefined;
      if (node.id === splitId) return node.sizes;
      for (const child of node.children) {
        const found = collect(child);
        if (found) return found;
      }
      return undefined;
    };
    const normalized = collect(root);
    if (normalized) void this.#ratios.set(tab, new Map([[splitId, normalized]])).catch(() => {});
  }

  forEachTerminal(visit: (terminal: T) => void): void {
    for (const { terminal } of this.#terminals.values()) visit(terminal);
  }

  retainedCount(keep: (terminal: T) => boolean): number {
    let n = this.#background.size;
    for (const { terminal } of this.#terminals.values()) if (keep(terminal)) n++;
    return n;
  }

  /** Unmounts the old layout. Retained processes keep their original placement and controller. */
  leaveLayout(keep: (terminal: T) => boolean): void {
    for (const [id, entry] of this.#terminals) {
      const tab = this.#tabOf(id);
      if (!tab || !keep(entry.terminal)) {
        this.#disposePane(id);
        continue;
      }
      this.#terminals.delete(id);
      entry.unsubscribe();
      const terminal = entry.terminal;
      const unsubscribe = terminal.subscribe(() => {
        const kind = terminal.getStatus().kind;
        if (kind === "exited" || kind === "failed") {
          this.#releaseBackground(id);
          this.#update(this.#snapshot);
        }
      });
      this.#background.set(id, {
        paneId: id,
        tab,
        folder: tab.folder,
        spec: entry.spec,
        terminal,
        unsubscribe,
      });
    }
    this.#refreshRetained();
    this.#update({ tabs: [], activeTabId: undefined });
  }

  /** Returns the running controller to a tab, where ordinary close and split actions work. */
  returnRetained(paneId: PaneId): void {
    const entry = this.#background.get(paneId);
    if (!entry) return;
    this.#resumePane(paneId);
    this.#add(entry.tab, pane(paneId), paneId, {
      name: entry.tab.name,
      ...(entry.folder !== undefined ? { folder: entry.folder } : {}),
    });
  }

  #resumePane(id: PaneId): void {
    const entry = this.#background.get(id)!;
    this.#background.delete(id);
    entry.unsubscribe();
    this.#watchPane(id, entry.terminal, entry.spec);
    this.#refreshRetained();
  }

  #releaseBackground(id: PaneId): void {
    const entry = this.#background.get(id);
    if (!entry) return;
    this.#background.delete(id);
    this.#refreshRetained();
    entry.unsubscribe();
    entry.terminal.dispose();
  }

  dispose(): void {
    this.#disposed = true;
    for (const id of this.#background.keys()) this.#releaseBackground(id);
    // Deleting the current entry while iterating a Map is safe in JavaScript.
    for (const paneId of this.#terminals.keys()) {
      this.#disposePane(paneId);
    }
    this.#update({ tabs: [], activeTabId: undefined });
    this.#listeners.clear();
  }

  #newPane(spec: S | undefined, paneId = this.#id("pane")): PaneId {
    this.#watchPane(paneId, this.#create(paneId, spec), spec);
    return paneId;
  }

  #watchPane(paneId: PaneId, terminal: T, spec: S | undefined): void {
    const unsubscribe = terminal.subscribe(() => {
      const status = terminal.getStatus();
      if (status.kind === "exited" && status.code === 0) {
        // Close after the current notification finishes.
        queueMicrotask(() => this.closePane(paneId));
      }
    });
    this.#terminals.set(paneId, { terminal, spec, unsubscribe });
  }

  /** Future splits inherit the confirmed launch. A local repair also updates the tab's legacy folder. */
  confirmPaneFolder(paneId: PaneId, spec: S, folder?: string): void {
    const retained = this.#background.get(paneId);
    if (retained) {
      retained.spec = spec;
      if (folder !== undefined) retained.folder = folder;
      return;
    }
    const entry = this.#terminals.get(paneId);
    if (!entry) return;
    entry.spec = spec;
    if (folder === undefined) return;
    const tab = this.#tabOf(paneId);
    if (tab && tab.folder !== folder) this.#replaceTab({ ...tab, folder });
  }

  #add(placement: Placement, root: LayoutNode, focused: PaneId, options?: TabOptions): string {
    const name = tabName(options?.name ?? "");
    let existing = this.#snapshot;
    const reserved = options?.savedId;
    if (reserved && this.#byId.has(reserved)) {
      // A live launch tab may predate the stored workspace. Keep its terminals
      // and give it a fresh ID before the saved tab takes its durable ID back.
      const replacement = crypto.randomUUID();
      existing = {
        tabs: existing.tabs.map((tab) => ({
          ...tab,
          id: tab.id === reserved ? replacement : tab.id,
          ...(tab.opener === reserved ? { opener: replacement } : {}),
        })),
        activeTabId: existing.activeTabId === reserved ? replacement : existing.activeTabId,
      };
      // The incoming saved tab owns the stored ratio record. Renaming the
      // launch tab is not a structural deletion of the persisted tab.
      this.#snapshot = existing;
    }
    const opener = options?.restored === true ? options.opener : existing.activeTabId;
    const tab: Tab = {
      ...(options?.diff ? { diff: options.diff } : {}),
      ...(placement.kind === "preview" && options?.previewRule
        ? { previewRule: options.previewRule }
        : {}),
      id: reserved ?? crypto.randomUUID(),
      ...(options?.folder !== undefined ? { folder: options.folder } : {}),
      host: placement.host,
      project: placement.project,
      kind: placement.kind,
      root,
      focused,
      ...(name ? { name } : {}),
      ...(opener === undefined ? {} : { opener }),
    };
    this.#update({ tabs: [...this.#snapshot.tabs, tab], activeTabId: tab.id });
    return tab.id;
  }

  #disposePane(paneId: PaneId): void {
    const entry = this.#terminals.get(paneId);
    if (!entry) return;
    this.#terminals.delete(paneId);
    entry.unsubscribe();
    entry.terminal.dispose();
  }

  #tabOf(paneId: PaneId): Tab | undefined {
    return this.#snapshot.tabs.find((tab) => paneIds(tab.root).includes(paneId));
  }

  #replaceTab(next: Tab): void {
    this.#update({
      ...this.#snapshot,
      tabs: this.#snapshot.tabs.map((tab) => (tab.id === next.id ? next : tab)),
    });
  }

  #update(snapshot: WorkspaceSnapshot): void {
    if (!this.#disposed && this.#ratios && this.#snapshot.tabs !== snapshot.tabs) {
      for (const previous of this.#snapshot.tabs) {
        this.#ratios.reconcile(
          previous,
          snapshot.tabs.find((tab) => tab.id === previous.id),
        );
      }
    }
    this.#snapshot = snapshot;
    this.#display = this.#ratios
      ? { ...snapshot, tabs: snapshot.tabs.map((t) => this.#ratios?.project(t) ?? t) }
      : snapshot;
    if (snapshot.tabs !== this.#tabsIndexed) {
      this.#byId = new Map(snapshot.tabs.map((tab) => [tab.id, tab]));
      this.#tabsIndexed = snapshot.tabs;
    }
    this.#displayById = this.#ratios
      ? new Map(this.#display.tabs.map((tab) => [tab.id, tab]))
      : this.#byId;
    for (const listener of this.#listeners) listener();
  }

  #id(prefix: string): string {
    const id = `${prefix}-${this.#nextId}`;
    this.#nextId += 1;
    return id;
  }
}
