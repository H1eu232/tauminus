// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

// The sidebar's host tree as a flat list of visible rows (spec 7.4, 7.5):
// This computer first, then saved hosts; a host's projects under it; a
// project's tabs under the project, and the tabs outside a listed project
// in a place row under their host. Each row knows its level, its place
// among its siblings and its parent row, which is what an ARIA tree with
// flat rows and a virtual list both need.
//
// Cost: `indexTree` is O(P + T) for P projects and T tabs. `treeRows` is
// O(H + V) for H hosts and V visible rows: a closed branch costs nothing
// below it. `keyAction` and `revealOf` are O(1), `firstVisible` O(log n)
// and `unlistedHosts` O(T).

import type { HostView, ProjectView } from "@/ipc/index.ts";

import { type NodeKey, hostKey, projectKey } from "./tree-state.ts";

/**
 * A host row: This computer has no id and no saved host behind it. `gone`
 * says why a host that holds tabs is not in the saved hosts, such as a
 * deleted host; such a row has no actions.
 */
export interface HostNode {
  readonly id: string | null;
  readonly label: string;
  readonly guarded: boolean;
  readonly saved: HostView | undefined;
  readonly gone?: string | undefined;
}

/**
 * What the tree needs of a tab: the host its sessions run on and its
 * project there. `project` is null for a tab that runs on a saved host and
 * belongs to no project of it, such as a connection opened from the host's
 * menu before the host has projects.
 */
export interface TabRef {
  readonly id: string;
  readonly host: string | null;
  readonly project: string | null;
}

/**
 * A row under a host that holds tabs outside its listed projects: `none`
 * for tabs with no project on the host, `missing` for tabs whose project is
 * not in the list (removed, or the list could not be read). It is always
 * open, so such a tab is never out of reach.
 */
export type PlaceKind = "none" | "missing";

interface RowBase {
  readonly key: string;
  readonly level: 1 | 2 | 3;
  /** 1-based place among the rows that share its parent. */
  readonly pos: number;
  readonly size: number;
  /** Index of the parent row in the list; -1 for a host. */
  readonly parent: number;
}

export type Row =
  | (RowBase & { readonly kind: "host"; readonly host: HostNode; readonly open: boolean })
  | (RowBase & {
      readonly kind: "project";
      readonly host: HostNode;
      readonly project: ProjectView;
      readonly open: boolean;
      readonly tmux: boolean;
    })
  | (RowBase & {
      readonly kind: "place";
      readonly host: HostNode;
      readonly place: PlaceKind;
      readonly open: true;
    })
  | (RowBase & {
      readonly kind: "tab";
      readonly host: HostNode;
      readonly project: ProjectView | undefined;
      readonly tab: TabRef;
    })
  | (RowBase & { readonly kind: "addProject"; readonly host: HostNode })
  | (RowBase & {
      readonly kind: "newTerminal";
      readonly host: HostNode;
      readonly project: ProjectView;
    });

/** A row's height on a coarse pointer, where its buttons are 40 px targets. */
export const COARSE_ROW = 44;

/** Row heights in pixels by level: host 32, project 30, tab 28. */
export const ROW_HEIGHT = { 1: 32, 2: 30, 3: 28 } as const;

/**
 * A row's height in pixels, for the virtual list: by its level, and 44 for
 * every row on a coarse pointer. The rows draw the same heights in px.
 */
export function rowHeight(row: Row, coarse = false): number {
  return coarse ? COARSE_ROW : ROW_HEIGHT[row.level];
}

/**
 * Projects by host, and tabs by where they go: a listed project, no
 * project on their host, or a project that is not listed. Built once per
 * change.
 */
export interface TreeIndex {
  readonly projects: ReadonlyMap<string, readonly ProjectView[]>;
  readonly tabs: ReadonlyMap<string, readonly TabRef[]>;
  /** `host/project` of every listed project. */
  readonly listed: ReadonlySet<string>;
  /** Tabs by host, for each place. */
  readonly places: Readonly<Record<PlaceKind, ReadonlyMap<string, readonly TabRef[]>>>;
}

const where = (host: string | null, project: string) => `${host ?? ""}/${project}`;

function push<T>(map: Map<string, T[]>, key: string, value: T): void {
  const list = map.get(key);
  if (list) list.push(value);
  else map.set(key, [value]);
}

/** Groups projects by host, keeping their order, and tabs by where they go. O(P + T). */
export function indexTree(projects: readonly ProjectView[], tabs: readonly TabRef[]): TreeIndex {
  const byHost = new Map<string, ProjectView[]>();
  const listed = new Set<string>();
  for (const project of projects) {
    push(byHost, project.host ?? "", project);
    listed.add(where(project.host, project.id));
  }
  const byProject = new Map<string, TabRef[]>();
  const none = new Map<string, TabRef[]>();
  const missing = new Map<string, TabRef[]>();
  for (const tab of tabs) {
    const host = tab.host ?? "";
    if (tab.project === null) push(none, host, tab);
    else if (listed.has(where(tab.host, tab.project))) {
      push(byProject, where(tab.host, tab.project), tab);
    } else push(missing, host, tab);
  }
  return { projects: byHost, tabs: byProject, listed, places: { none, missing } };
}

export function projectsOf(index: TreeIndex, host: string | null): readonly ProjectView[] {
  return index.projects.get(host ?? "") ?? [];
}

export function tabsOf(index: TreeIndex, project: ProjectView): readonly TabRef[] {
  return index.tabs.get(where(project.host, project.id)) ?? [];
}

/**
 * What a reveal of `tab` opens: its host, and its project when the tab
 * sits in a listed project. A tab in a place needs only its host. O(1).
 */
export function revealOf(
  index: TreeIndex,
  tab: TabRef,
): { readonly host: string | null; readonly project: string | undefined } {
  const listed = tab.project !== null && index.listed.has(where(tab.host, tab.project));
  return { host: tab.host, project: listed ? (tab.project ?? undefined) : undefined };
}

/**
 * The saved hosts that tabs run on but that are not in `saved`, each once,
 * in tab order. O(T).
 */
export function unlistedHosts(saved: ReadonlySet<string>, tabs: readonly TabRef[]): string[] {
  const seen = new Set<string>();
  for (const tab of tabs) {
    if (tab.host !== null && !saved.has(tab.host)) seen.add(tab.host);
  }
  return [...seen];
}

export interface TreeOptions {
  /** Tabs that hold a tmux pane. */
  readonly tmuxTabs?: ReadonlySet<string>;
  /**
   * Whether a host with no project shows Add project. Off while the
   * projects are not in, since a host's projects are then unknown.
   */
  readonly addProject?: boolean;
}

const NONE: ReadonlySet<string> = new Set();
const PLACES: readonly PlaceKind[] = ["none", "missing"];

/**
 * The visible rows. A host with no project shows Add project; an open
 * project with no tab shows New terminal. Tabs outside a listed project
 * show under their host in a place row, so no tab drops out of the tree.
 */
export function treeRows(
  hosts: readonly HostNode[],
  index: TreeIndex,
  isOpen: (key: NodeKey) => boolean,
  { tmuxTabs = NONE, addProject = true }: TreeOptions = {},
): Row[] {
  const rows: Row[] = [];
  hosts.forEach((host, h) => {
    const hostAt = rows.length;
    const open = isOpen(hostKey(host.id));
    rows.push({
      kind: "host",
      key: hostKey(host.id),
      level: 1,
      pos: h + 1,
      size: hosts.length,
      parent: -1,
      host,
      open,
    });
    if (!open) return;
    const projects = projectsOf(index, host.id);
    const places = PLACES.flatMap((place) => {
      const tabs = index.places[place].get(host.id ?? "");
      return tabs ? [{ place, tabs }] : [];
    });
    const adds = projects.length === 0 && addProject && host.gone === undefined ? 1 : 0;
    const size = projects.length + adds + places.length;
    let pos = 0;
    const pushTabs = (tabs: readonly TabRef[], parent: number, project?: ProjectView) => {
      tabs.forEach((tab, t) => {
        rows.push({
          kind: "tab",
          key: `t:${tab.id}`,
          level: 3,
          pos: t + 1,
          size: tabs.length,
          parent,
          host,
          project,
          tab,
        });
      });
    };
    if (adds === 1) {
      rows.push({
        kind: "addProject",
        key: `a:${host.id ?? ""}`,
        level: 2,
        pos: ++pos,
        size,
        parent: hostAt,
        host,
      });
    }
    for (const project of projects) {
      const projectAt = rows.length;
      const tabs = tabsOf(index, project);
      const projectOpen = isOpen(projectKey(project.id));
      rows.push({
        kind: "project",
        key: projectKey(project.id),
        level: 2,
        pos: ++pos,
        size,
        parent: hostAt,
        host,
        project,
        open: projectOpen,
        tmux: tabs.some((tab) => tmuxTabs.has(tab.id)),
      });
      if (!projectOpen) continue;
      if (tabs.length === 0) {
        rows.push({
          kind: "newTerminal",
          key: `n:${project.id}`,
          level: 3,
          pos: 1,
          size: 1,
          parent: projectAt,
          host,
          project,
        });
      } else pushTabs(tabs, projectAt, project);
    }
    for (const { place, tabs } of places) {
      const placeAt = rows.length;
      rows.push({
        kind: "place",
        key: `${place === "none" ? "x" : "m"}:${host.id ?? ""}`,
        level: 2,
        pos: ++pos,
        size,
        parent: hostAt,
        host,
        place,
        open: true,
      });
      pushTabs(tabs, placeAt);
    }
  });
  return rows;
}

/** What a key press on a row asks for. */
export type KeyAction =
  | { readonly kind: "focus"; readonly index: number }
  | { readonly kind: "toggle"; readonly index: number }
  | { readonly kind: "activate"; readonly index: number }
  | undefined;

/**
 * The tree's keys (WAI-ARIA tree view): Up and Down move a row, Home and
 * End go to the first and last row, Right opens a closed branch or moves
 * to its first child, Left closes an open branch or moves to the parent,
 * Enter and Space do what a click on the row does. O(1).
 */
export function keyAction(rows: readonly Row[], index: number, key: string): KeyAction {
  const row = rows[index];
  if (!row) return undefined;
  const last = rows.length - 1;
  // A place is always open: it has children but does not close.
  const toggles = row.kind === "host" || row.kind === "project";
  const branch = toggles || row.kind === "place";
  switch (key) {
    case "ArrowDown":
      return { kind: "focus", index: Math.min(index + 1, last) };
    case "ArrowUp":
      return { kind: "focus", index: Math.max(index - 1, 0) };
    case "Home":
      return { kind: "focus", index: 0 };
    case "End":
      return { kind: "focus", index: last };
    case "ArrowRight":
      if (!branch) return undefined;
      if (toggles && !row.open) return { kind: "toggle", index };
      return rows[index + 1]?.parent === index ? { kind: "focus", index: index + 1 } : undefined;
    case "ArrowLeft":
      if (toggles && row.open) return { kind: "toggle", index };
      return row.parent >= 0 ? { kind: "focus", index: row.parent } : undefined;
    case "Enter":
    case " ":
      return { kind: "activate", index };
    default:
      return undefined;
  }
}

/**
 * The first row whose bottom is below `top`, by binary search over the
 * rows' running offsets. O(log n).
 */
export function firstVisible(offsets: readonly number[], top: number): number {
  let lo = 0;
  // offsets holds one more entry than there are rows: the total height.
  let hi = Math.max(0, offsets.length - 2);
  while (lo < hi) {
    const mid = (lo + hi) >> 1;
    // offsets[mid + 1] is the bottom of row mid.
    if ((offsets[mid + 1] ?? Infinity) <= top) lo = mid + 1;
    else hi = mid;
  }
  return lo;
}

/** Running top offsets of the rows, with the total height last. O(n). */
export function rowOffsets(rows: readonly Row[], coarse = false): number[] {
  const offsets = Array.from<number>({ length: rows.length + 1 });
  offsets[0] = 0;
  rows.forEach((row, i) => {
    offsets[i + 1] = (offsets[i] ?? 0) + rowHeight(row, coarse);
  });
  return offsets;
}
