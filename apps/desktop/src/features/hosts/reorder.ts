// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

// Pure ordering and drag-drop decision helpers for hosts and projects (spec 7.4-R1).
// Both `reorder` and `applyOrder` run in O(n) without sorting.

import type { HostMoveTarget, HostView, ProjectView } from "@/ipc/index.ts";

import type { Row } from "./host-tree.ts";

export type { HostMoveTarget };

/** 0-based saved position and count among movable siblings after a completed reorder. */
export interface MoveOutcome {
  readonly index: number;
  readonly total: number;
}

/**
 * Moves `id` before `target` (or after `target` when `after`).
 * Unknown ids, moves onto self, or moves that leave the order unchanged
 * return `list` itself. O(n).
 */
export function reorder<T extends { readonly id: string }>(
  list: readonly T[],
  id: string,
  target: string,
  after = false,
): readonly T[] {
  if (id === target) return list;
  const from = list.findIndex((item) => item.id === id);
  const to = list.findIndex((item) => item.id === target);
  if (from < 0 || to < 0) return list;
  const item = list[from];
  if (!item) return list;
  const without = [...list.slice(0, from), ...list.slice(from + 1)];
  const targetAt = from < to ? to - 1 : to;
  const insertAt = targetAt + (after ? 1 : 0);
  if (insertAt === from) return list;
  return [...without.slice(0, insertAt), item, ...without.slice(insertAt)];
}

/**
 * Places items listed in `order` first (deduping and skipping unknown ids),
 * then appends the remaining items in their existing order. O(n + k).
 */
export function applyOrder<T extends { readonly id: string }>(
  list: readonly T[],
  order: readonly string[] | undefined,
): readonly T[] {
  if (!order || order.length === 0 || list.length <= 1) return list;
  const byId = new Map<string, T>();
  for (const item of list) byId.set(item.id, item);
  const out: T[] = [];
  const seen = new Set<string>();
  for (const id of order) {
    if (seen.has(id)) continue;
    const item = byId.get(id);
    if (!item) continue;
    seen.add(id);
    out.push(item);
  }
  for (const item of list) {
    if (!seen.has(item.id)) out.push(item);
  }
  return out;
}

function cmpCodeUnits(a: string, b: string): number {
  return a < b ? -1 : a > b ? 1 : 0;
}

const HOST_COLLATOR = new Intl.Collator(undefined);

/**
 * Locale-aware host fallback order for hosts with no saved order:
 * `Intl.Collator` label order (matching `localeCompare`), tie-break by id.
 */
export function fallbackCompareHosts(
  a: Pick<HostView, "id" | "label">,
  b: Pick<HostView, "id" | "label">,
): number {
  return HOST_COLLATOR.compare(a.label, b.label) || cmpCodeUnits(a.id, b.id);
}

/**
 * Places hosts named in `order` first (deduping and skipping unknown ids),
 * then sorts the unordered tail using the user's locale (`Intl.Collator`).
 */
export function orderHosts<T extends Pick<HostView, "id" | "label">>(
  hosts: readonly T[],
  order: readonly string[] | undefined,
): readonly T[] {
  if (hosts.length <= 1) return hosts;
  if (!order || order.length === 0) return hosts.toSorted(fallbackCompareHosts);
  const byId = new Map<string, T>();
  for (const host of hosts) byId.set(host.id, host);
  const head: T[] = [];
  const seen = new Set<string>();
  for (const id of order) {
    if (seen.has(id)) continue;
    const host = byId.get(id);
    if (!host) continue;
    seen.add(id);
    head.push(host);
  }
  const tail: T[] = [];
  for (const host of hosts) {
    if (!seen.has(host.id)) tail.push(host);
  }
  tail.sort(fallbackCompareHosts);
  return [...head, ...tail];
}

/**
 * Resolves a host drag over `row`. This computer accepts drops only after itself;
 * deleted/gone hosts, self, and non-host rows reject the drop.
 */
export function hostDropTarget(
  row: Row,
  draggedHostId: string,
  after: boolean,
): { readonly target: HostMoveTarget; readonly after: boolean } | undefined {
  if (row.kind !== "host" || row.host.gone !== undefined) return undefined;
  if (row.host.id === null) {
    return { target: { kind: "afterLocal" }, after: true };
  }
  if (row.host.id === draggedHostId) return undefined;
  return {
    target: after ? { kind: "after", id: row.host.id } : { kind: "before", id: row.host.id },
    after,
  };
}

/**
 * Resolves a project drag over `row`. Only projects on the same host accept
 * the drop; Home is locked and accepts local-project drops only after itself
 * (`targetId: null`). Resolving the numeric index happens inside the store
 * queue against the latest snapshot so overlapping drags stay consistent.
 */
export function projectDropTarget(
  row: Row,
  dragged: ProjectView,
  after: boolean,
): { readonly targetId: string | null; readonly after: boolean } | undefined {
  if (dragged.home || row.kind !== "project") return undefined;
  if (row.project.host !== dragged.host || row.project.id === dragged.id) return undefined;
  if (row.project.home) {
    return { targetId: null, after: true };
  }
  return { targetId: row.project.id, after };
}

/** Screen reader announcement for a completed reorder. */
export function reorderAnnouncement(name: string, index: number, total: number): string {
  return `Moved ${name} to position ${index + 1} of ${total}`;
}
