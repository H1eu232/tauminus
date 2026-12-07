// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

// Pure Quit impact summary (spec 10-R13, 25.3).
//
// Computes what stops on This computer (local terminal and agent tabs, active
// port forwards, active transfers, plain SSH sessions per host) and what
// happens on remote hosts with tmux or Herdr (kept only when connected and
// confirmed by current per-runtime evidence; offline or rescanning hosts
// retain their last confirmed runtime and state last seen / unknown).

import { type LiveState, connectionOf, liveState } from "@/features/hosts/host-status.ts";
import type { HostInventory } from "@/features/hosts/inventory-store.ts";
import { paneIds } from "@/features/workspace/layout.ts";
import type { Tab } from "@/features/workspace/workspace.ts";
import type { HostView, LinkView, SessionSpec, TransferView } from "@/ipc/index.ts";

export type PersistentRuntime = "tmux" | "herdr";

export interface LastConfirmedRuntime {
  readonly runtime: PersistentRuntime;
  readonly observedMs: number;
}

export type QuitTransfersState =
  | { readonly kind: "loading" }
  | { readonly kind: "ready"; readonly transfers: readonly TransferView[] }
  | { readonly kind: "error"; readonly message: string };

export interface PlainSshHostImpact {
  readonly hostId: string;
  readonly hostName: string;
  readonly count: number;
}

export interface KeepingHostImpact {
  readonly hostId: string;
  readonly hostName: string;
  readonly runtime: PersistentRuntime;
}

export interface UnknownHostImpact {
  readonly hostId: string;
  readonly hostName: string;
  readonly runtime: PersistentRuntime;
  /** Formatted status line, e.g. `last seen 14:32, state unknown until reconnect`. */
  readonly text: string;
}

export interface QuitImpact {
  readonly localTabs: number;
  readonly activeForwards: number;
  readonly activeTransfers: number;
  readonly transfersStatus:
    | { readonly kind: "loading" }
    | { readonly kind: "ready" }
    | { readonly kind: "error"; readonly message: string };
  readonly plainSshByHost: readonly PlainSshHostImpact[];
  readonly keeping: readonly KeepingHostImpact[];
  readonly unknown: readonly UnknownHostImpact[];
}

export interface QuitImpactInput {
  readonly tabs: readonly Tab[];
  readonly specOf: (paneId: string) => SessionSpec | undefined;
  /** Live processes whose tabs were detached during a workspace switch. */
  readonly retained?: readonly { tab: Tab; terminal: { readonly spec: SessionSpec } }[];
  readonly hosts: readonly HostView[];
  readonly links: ReadonlyMap<string, LinkView>;
  readonly inventory: ReadonlyMap<string, HostInventory>;
  /** Last confirmed persistent runtime per host (for offline Herdr/tmux retention). */
  readonly lastConfirmed?: ReadonlyMap<string, LastConfirmedRuntime>;
  readonly activeForwards: number;
  readonly transfers: readonly TransferView[] | QuitTransfersState;
  /** Custom formatter for `last seen <time>` timestamps (defaults to local HH:MM). */
  readonly formatTime?: (ms: number) => string;
}

/** Formats a Unix millisecond timestamp as 24-hour `HH:MM` in local time. */
export function formatLastSeenTime(ms: number): string {
  const date = new Date(ms);
  const hours = String(date.getHours()).padStart(2, "0");
  const minutes = String(date.getMinutes()).padStart(2, "0");
  return `${hours}:${minutes}`;
}

/**
 * Formats the honest offline message for a host with a persistent runtime.
 * Never claims sessions kept running when the host cannot confirm them.
 */
export function formatOfflineHostText(
  lastSeenMs: number | null | undefined,
  formatTime: (ms: number) => string = formatLastSeenTime,
): string {
  const when = lastSeenMs != null ? formatTime(lastSeenMs) : "earlier";
  return `last seen ${when}, state unknown until reconnect`;
}

function activeTransferCount(transfers: readonly TransferView[]): number {
  let count = 0;
  for (const transfer of transfers) {
    if (
      transfer.status.kind === "transferring" ||
      transfer.status.kind === "queued" ||
      transfer.status.kind === "paused"
    ) {
      count += 1;
    }
  }
  return count;
}

/** Whether the exec scan reads tmux running, or holding sessions it listed. */
function inventoryHasTmux(view: NonNullable<HostInventory["view"]>): boolean {
  const hasSessions = view.sessions.some((s) => s.runtime === "tmux");
  return view.runtimes.some(
    (r) =>
      r.kind === "tmux" &&
      (r.state === "running" || (r.state !== "absent" && r.state !== "unconfirmed" && hasSessions)),
  );
}

type ConnectedLink = LiveState;

/** What the newest observation says of a host's Herdr core. */
type HerdrObservation = "running" | "absent" | "unknown";

/**
 * The newest Herdr observation for a connected host, ordered by time between
 * the inventory's Herdr fact and the connection's `HostSnapshot`.
 *
 * The Herdr fact carries its own read time (`observedMs`), failed reads
 * included, because the exec scan beside it may fail and leave `scannedMs`
 * old. A fact without one (written before it) is dated by its scan.
 * - A fact at or after the snapshot decides: only a `running` read with no
 *   later failed attempt is running, an `absent` read is absent, and anything
 *   else (`unconfirmed`, or `needsUpdate`, whose core was not asked for its
 *   terminals and whose rows are from an earlier read) is unknown.
 * - Otherwise the snapshot decides: Herdr listed is running, a core that needs
 *   an update is unknown, and with neither the older fact is last-known only.
 *
 * While a rescan is pending, a running result is unknown: the core may have
 * stopped since, and the rescan has not said (as tmux waits for it).
 */
function observedHerdr(
  link: ConnectedLink,
  inventory: HostInventory | undefined,
): HerdrObservation {
  const newest = newestHerdr(link, inventory);
  return newest === "running" && inventory?.scanning ? "unknown" : newest;
}

function newestHerdr(link: ConnectedLink, inventory: HostInventory | undefined): HerdrObservation {
  const view = inventory?.view;
  const fact = view?.runtimes.find((r) => r.kind === "herdr");
  const factMs = fact?.observedMs ?? view?.scannedMs ?? null;
  if (fact && view && factMs != null && (link.atMs === null || factMs >= link.atMs)) {
    if (fact.state === "absent") return "absent";
    if (fact.state !== "running") return "unknown";
    const failedMs = view.failure?.atMs;
    const laterFailure = inventory?.error !== undefined || (failedMs != null && failedMs > factMs);
    return laterFailure ? "unknown" : "running";
  }
  if (link.runtimes.includes("herdr")) return "running";
  if (link.herdrNeedsUpdate) return "unknown";
  return fact === undefined || fact.state === "absent" ? "absent" : "unknown";
}

/**
 * Whether `inventory.view` holds a **successful** scan observation made at or
 * after the connection's initial runtime snapshot (`link.atMs`).
 * A failed first scan has `scannedMs === null` and is NEVER newer than a
 * positive connection snapshot.
 */
function inventoryIsNewerOrEqual(
  link: ConnectedLink,
  view: NonNullable<HostInventory["view"]>,
): boolean {
  if (view.scannedMs == null) return false;
  if (link.atMs === null) return true;
  return view.scannedMs >= link.atMs;
}

/**
 * Affirmative current runtime evidence for a connected host, evaluated per
 * runtime and ordered by observation time:
 * - **Herdr:** confirmed only when its newest observation reads it running
 *   ([`observedHerdr`]). An absent or unknown newest read is never overruled by
 *   an older one, and rows kept from an earlier read stay last-known.
 * - **tmux:** ordered by timestamp between a successful `inventory.view`
 *   (`scannedMs != null`) and `link.atMs`.
 *   - A newer successful scan confirming no tmux server overrides an older
 *     connection snapshot, even if a later scan fails.
 *   - A failed first scan (`scannedMs == null`) never discards a positive tmux
 *     result from the current connection.
 */
function confirmedRunningRuntime(
  linkView: LinkView | undefined,
  inventory: HostInventory | undefined,
): PersistentRuntime | undefined {
  const link = liveState(linkView);
  if (!link) return undefined;

  if (observedHerdr(link, inventory) === "running") return "herdr";

  // tmux: while a rescan is running, wait for it rather than claiming confirmed.
  if (inventory?.scanning) return undefined;

  // If a successful inventory scan exists at or after the connection snapshot,
  // it is the freshest authority for tmux.
  const view = inventory?.view;
  if (view && inventoryIsNewerOrEqual(link, view)) {
    if (!inventoryHasTmux(view)) {
      // Confirmed stopped at or after connect; never revive the older connection snapshot.
      return undefined;
    }
    // If a later scan failed, do not claim confirmed running.
    if (inventory?.error || view.failure) {
      return undefined;
    }
    return "tmux";
  }

  // No successful inventory scan is newer than the connection snapshot (including
  // when the first scan failed with `scannedMs: null`): trust the current connection.
  if (link.runtimes.includes("tmux")) return "tmux";
  return undefined;
}

/**
 * Whether a host has a persistent runtime that could hold sessions while
 * offline or rescanning (used only for the honest "state unknown" row).
 */
function knownPersistentRuntime(
  inventory: HostInventory | undefined,
  hasPersistentPane: boolean,
  lastConfirmed: LastConfirmedRuntime | undefined,
): PersistentRuntime | undefined {
  const runtimes = inventory?.view?.runtimes ?? [];
  const sessions = inventory?.view?.sessions ?? [];
  const hasTmux = sessions.some((s) => s.runtime === "tmux");
  // Any Herdr fact but `absent` leaves its sessions unknown, rows or none: a
  // running core may have stopped, a core that needs an update runs terminals
  // it was not asked for, and an unconfirmed read (even a first one, with
  // nothing kept) has not said whether a core runs.
  const herdr = runtimes.find((r) => r.kind === "herdr" && r.state !== "absent");
  if (herdr) return "herdr";
  const tmux = runtimes.find(
    (r) => r.kind === "tmux" && (r.state === "running" || (r.state !== "absent" && hasTmux)),
  );
  if (tmux) return "tmux";
  if (lastConfirmed) return lastConfirmed.runtime;
  if (hasPersistentPane) return "tmux";
  return undefined;
}

/** Whether a clean, settled connected scan affirmatively ruled out any running persistent server. */
function confirmedNoRunningServer(
  linkView: LinkView | undefined,
  inventory: HostInventory | undefined,
): boolean {
  const link = liveState(linkView);
  if (!link) return false;
  if (inventory?.scanning) return false;
  const view = inventory?.view;
  if (!view || view.sessions.length > 0) return false;
  // Herdr is ruled out only by its own newest observation, which may be newer
  // than the exec scan's.
  if (observedHerdr(link, inventory) !== "absent") return false;
  // Even if a later scan failed (attaching `view.failure`), a prior good scan
  // at or after `link.atMs` that confirmed no server is still newer than
  // the initial connection snapshot.
  if (!inventoryIsNewerOrEqual(link, view)) return false;
  return !view.runtimes.some((r) => r.kind === "tmux" && r.state === "running");
}

/** Computes the Quit impact lists from current workspace, hosts, forwards, and transfers. */
export function computeQuitImpact(input: QuitImpactInput): QuitImpact {
  const hostById = new Map(input.hosts.map((h) => [h.id, h]));
  // A reopened snapshot can reuse tab IDs. Retained split panes share their original tab object.
  const localTabs = new Set<Tab>();
  const plainSshCounts = new Map<string, { hostName: string; count: number }>();
  const hostsWithPersistentPanes = new Set<string>();

  function countSession(spec: SessionSpec): void {
    if (spec.kind === "runtime" || spec.kind === "runtime-new") {
      hostsWithPersistentPanes.add(spec.hostId);
      return;
    }
    // A saved-host agent on a plain PTY holds an SSH channel as a shell does.
    if (spec.kind === "plain-agent" && spec.hostId !== null) {
      const entry = plainSshCounts.get(spec.hostId);
      if (entry) entry.count++;
      else
        plainSshCounts.set(spec.hostId, {
          hostName: hostById.get(spec.hostId)?.label ?? spec.hostId,
          count: 1,
        });
      return;
    }
    if (spec.kind !== "host") return;
    const key = spec.hostId;
    const fallback = spec.label;
    const entry = plainSshCounts.get(key);
    if (entry) entry.count++;
    else plainSshCounts.set(key, { hostName: hostById.get(key)?.label ?? fallback, count: 1 });
  }

  for (const tab of input.tabs) {
    if (tab.host === null && (tab.kind === "terminal" || tab.kind === "agent")) localTabs.add(tab);
    for (const paneId of paneIds(tab.root)) {
      const spec = input.specOf(paneId);
      if (spec) countSession(spec);
    }
  }
  for (const { tab, terminal } of input.retained ?? []) {
    if (
      terminal.spec.kind === "local" ||
      terminal.spec.kind === "serial" ||
      (terminal.spec.kind === "plain-agent" && terminal.spec.hostId === null)
    )
      localTabs.add(tab);
    countSession(terminal.spec);
  }

  const plainSshByHost: PlainSshHostImpact[] = Array.from(plainSshCounts, ([hostId, entry]) => ({
    hostId,
    hostName: entry.hostName,
    count: entry.count,
  }));

  const keeping: KeepingHostImpact[] = [];
  const unknown: UnknownHostImpact[] = [];
  const formatTime = input.formatTime ?? formatLastSeenTime;

  for (const host of input.hosts) {
    if (host.protocol !== "ssh") continue;
    const inv = input.inventory.get(host.id);
    const link = input.links.get(host.id);
    const hasPersistentPane = hostsWithPersistentPanes.has(host.id);
    const lastConfirmed = input.lastConfirmed?.get(host.id);

    const confirmed = confirmedRunningRuntime(link, inv);
    if (confirmed) {
      keeping.push({ hostId: host.id, hostName: host.label, runtime: confirmed });
      continue;
    }

    // If a clean settled connected scan confirmed no tmux/Herdr server is running,
    // never claim a restored placeholder pane keeps a session alive.
    if (confirmedNoRunningServer(link, inv)) {
      continue;
    }

    const runtime = knownPersistentRuntime(inv, hasPersistentPane, lastConfirmed);
    if (!runtime) continue;

    const connection = connectionOf(link);
    const sinceMs = connection?.kind === "unreachable" ? connection.sinceMs : null;
    const lastSeenMs = sinceMs ?? inv?.view?.scannedMs ?? lastConfirmed?.observedMs ?? null;
    unknown.push({
      hostId: host.id,
      hostName: host.label,
      runtime,
      text: formatOfflineHostText(lastSeenMs, formatTime),
    });
  }

  const transfersState: QuitTransfersState =
    "kind" in input.transfers ? input.transfers : { kind: "ready", transfers: input.transfers };

  const activeTransfers =
    transfersState.kind === "ready" ? activeTransferCount(transfersState.transfers) : 0;
  const transfersStatus =
    transfersState.kind === "error"
      ? { kind: "error" as const, message: transfersState.message }
      : transfersState.kind === "loading"
        ? { kind: "loading" as const }
        : { kind: "ready" as const };

  return {
    localTabs: localTabs.size,
    activeForwards: Math.max(0, input.activeForwards),
    activeTransfers,
    transfersStatus,
    plainSshByHost,
    keeping,
    unknown,
  };
}
