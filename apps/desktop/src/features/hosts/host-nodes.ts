// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

// The hosts the sidebar lists, shared by the tree and the icon rail: This
// computer, the saved hosts, and the hosts that hold tabs but are not
// saved, or not read yet, each under a row that says why.

import { useMemo, useSyncExternalStore } from "react";

import type { AppShell } from "@/app/shell.ts";
import type { HostView } from "@/ipc/index.ts";

import type { HostNode, TabRef } from "./host-tree.ts";
import { unlistedHosts } from "./host-tree.ts";
import type { HostsState } from "./hosts-store.ts";

export const THIS_COMPUTER = "This computer";

export const LOCAL: HostNode = {
  id: null,
  label: THIS_COMPUTER,
  guarded: false,
  saved: undefined,
};

/**
 * Each open tab where the shell places it (rule H1), and the name each
 * unsaved host had in its panes. O(panes) per change of the tabs.
 */
export function useTabRefs(shell: AppShell): {
  tabRefs: readonly TabRef[];
  hostLabels: ReadonlyMap<string, string>;
} {
  const { tabs } = useSyncExternalStore(shell.workspace.subscribe, shell.workspace.getSnapshot);
  return useMemo(() => {
    const labels = new Map<string, string>();
    const refs = tabs.map((tab): TabRef => {
      const { host, project, hostLabel } = shell.tabPlace(tab);
      if (host !== null && hostLabel !== undefined && !labels.has(host)) {
        labels.set(host, hostLabel);
      }
      return { id: tab.id, host, project };
    });
    return { tabRefs: refs, hostLabels: labels };
  }, [tabs, shell]);
}

/** Why a host that holds tabs has no saved entry to show. */
export function goneReason(state: Pick<HostsState, "status" | "error">): string {
  if (state.status === "ready") return "This saved host was deleted";
  if (state.status === "failed") {
    return `Saved hosts are unavailable: ${state.error ?? "unknown error"}`;
  }
  return "The saved hosts are loading";
}

/**
 * This computer when `local`, then `listed` in their order, then every
 * host a tab runs on that `saved` lacks, when `unlisted`. O(H + T).
 */
export function hostNodes({
  local,
  listed,
  saved,
  tabs,
  hostLabels,
  state,
  unlisted,
}: {
  local: boolean;
  listed: readonly HostView[];
  saved: readonly HostView[];
  tabs: readonly TabRef[];
  hostLabels: ReadonlyMap<string, string>;
  state: Pick<HostsState, "status" | "error">;
  unlisted: boolean;
}): HostNode[] {
  const why = goneReason(state);
  const gone = unlisted
    ? unlistedHosts(new Set(saved.map((host) => host.id)), tabs).map((id): HostNode => ({
        id,
        label: hostLabels.get(id) ?? "Saved host",
        guarded: false,
        saved: undefined,
        gone: why,
      }))
    : [];
  return [
    ...(local ? [LOCAL] : []),
    ...listed.map((host): HostNode => ({
      id: host.id,
      label: host.label,
      guarded: host.guarded,
      saved: host,
    })),
    ...gone,
  ];
}
