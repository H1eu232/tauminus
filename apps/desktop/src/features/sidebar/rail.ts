// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

// What the icon rail shows (spec 7.4-R6): one button per host that has
// projects, and what a host's flyout lists. Pure, so the rules are tested
// without a page.

import type { HostNode, PlaceKind, TabRef, TreeIndex } from "@/features/hosts/host-tree.ts";
import { projectsOf, tabsOf } from "@/features/hosts/host-tree.ts";
import type { ProjectView } from "@/ipc/index.ts";

/** A host's key on the rail: its id, or "" for This computer. */
export function railKey(host: Pick<HostNode, "id">): string {
  return host.id ?? "";
}

/**
 * The hosts the rail shows, in the tree's order: This computer, which
 * always has Home, each host with projects, and each host that holds tabs
 * outside its projects, so no open tab is out of reach. O(H).
 */
export function railHosts(hosts: readonly HostNode[], index: TreeIndex): HostNode[] {
  return hosts.filter((host) => {
    if (host.id === null) return true;
    const key = railKey(host);
    return (
      projectsOf(index, host.id).length > 0 ||
      index.places.none.has(key) ||
      index.places.missing.has(key)
    );
  });
}

/** What the rail says about a host's state; only This computer is known until M3 reports hosts. */
export function hostState(host: HostNode): string {
  if (host.gone !== undefined) return host.gone;
  if (host.id === null) return "local";
  return "status unknown";
}

/**
 * A host button's name and tooltip: the host, where it connects, and its
 * state, such as "web-1, deploy@10.0.0.5, status unknown". O(1).
 */
export function railLabel(host: HostNode): string {
  const saved = host.saved;
  if (!saved) return `${host.label}, ${hostState(host)}`;
  const user = saved.target?.destination.user || saved.settings.user;
  const at = `${user ? `${user}@` : ""}${saved.address}`;
  return `${host.label}, ${at}, ${hostState(host)}${host.guarded ? ", production" : ""}`;
}

export type FlyoutEntry =
  | { readonly kind: "project"; readonly project: ProjectView; readonly tabs: readonly TabRef[] }
  | { readonly kind: "place"; readonly place: PlaceKind; readonly tabs: readonly TabRef[] };

/**
 * A host's flyout: each project with its tabs, then the tabs with no
 * project and those whose project is gone. O(P + T) for the host.
 */
export function flyoutEntries(index: TreeIndex, host: Pick<HostNode, "id">): FlyoutEntry[] {
  const entries: FlyoutEntry[] = projectsOf(index, host.id).map((project) => ({
    kind: "project",
    project,
    tabs: tabsOf(index, project),
  }));
  for (const place of ["none", "missing"] as const) {
    const tabs = index.places[place].get(railKey(host));
    if (tabs && tabs.length > 0) entries.push({ kind: "place", place, tabs });
  }
  return entries;
}
