// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

/**
 * The Hosts page status of one host on three separate axes (spec 2.4-R1).
 *
 * Connection reads the link's connection axis alone; Telnet and Mosh hosts
 * keep no link, so theirs reads the panes open on them. Runtime takes each
 * persistent runtime from its newest observation, the live link snapshot or
 * a session scan, and while the link is down reads the last known one as
 * Unverifiable. Freshness says whether the facts are live or when they were
 * last read, so cached facts after a disconnect carry their time. A host
 * state the link could not read (an unreadable agent journal: Connected, a
 * failed runtime check and no live freshness) is reported on its own line.
 */

import type { HostRuntimeView, LinkView } from "@/ipc/index.ts";

import { liveState } from "./host-status.ts";
import type { HostInventory } from "./inventory-store.ts";

export interface HostAxes {
  readonly connection: string;
  readonly runtime: string;
  readonly freshness: string;
  /** Why the link could not read the host's state, apart from its runtimes. */
  readonly state?: string;
}

export interface HostAxesInput {
  /** `null` for This computer. */
  readonly protocol: string | null;
  readonly link: LinkView | undefined;
  /** The last snapshot of a live connection, kept after it is lost. */
  readonly lastLive?: LiveSnapshot | undefined;
  /** The session inventory: the last scan the backend kept, on any link. */
  readonly inventory?: HostInventory | undefined;
  /** What the host's open panes observe; read for Telnet and Mosh, which keep no link. */
  readonly sessions?: HostSessions | undefined;
  /** The current time, to tell today's times from older ones. */
  readonly nowMs: number;
}

const PROTOCOL_NAMES: Readonly<Record<string, string>> = { mosh: "Mosh", telnet: "Telnet" };
const RUNTIME_NAMES: Readonly<Record<string, string>> = { herdr: "Herdr", tmux: "tmux" };

const pad = (value: number) => String(value).padStart(2, "0");

/** `HH:MM` for a time today, `YYYY-MM-DD HH:MM` for an older one. */
export function observedAt(ms: number, nowMs: number): string {
  const date = new Date(ms);
  const now = new Date(nowMs);
  const clock = `${pad(date.getHours())}:${pad(date.getMinutes())}`;
  const sameDay =
    date.getFullYear() === now.getFullYear() &&
    date.getMonth() === now.getMonth() &&
    date.getDate() === now.getDate();
  return sameDay
    ? clock
    : `${date.getFullYear()}-${pad(date.getMonth() + 1)}-${pad(date.getDate())} ${clock}`;
}

function runtimeList(names: readonly string[]): string {
  const shown = names.map((name) => RUNTIME_NAMES[name] ?? name);
  return shown.length < 2
    ? shown.join("")
    : `${shown.slice(0, -1).join(", ")} and ${shown.at(-1) ?? ""}`;
}

export function sshConnectionText(link: LinkView | undefined, nowMs: number): string {
  if (link?.kind === "removed") return "Saved host removed";
  if (link === undefined) return "Status unknown";
  const { connection } = link;
  switch (connection.kind) {
    case "connecting":
      return connection.syncing ? "Connecting, reading host state" : "Connecting";
    case "connected":
      // SSH is up even when the state could not be read: that is a runtime issue.
      return "Connected";
    case "reconnecting":
      return `Reconnecting, attempt ${connection.attempt}${
        connection.retryAtMs === null ? "" : `, next try ${observedAt(connection.retryAtMs, nowMs)}`
      }: ${connection.reason}`;
    case "needsAttention":
      return `Needs attention: ${connection.reason}`;
    case "unreachable":
      return `Unreachable${
        connection.sinceMs === null ? "" : ` since ${observedAt(connection.sinceMs, nowMs)}`
      }: ${connection.reason}`;
    default:
      return "Disabled";
  }
}

/** What the open panes of one saved host observe of its connection. */
export interface HostSessions {
  /** Panes whose session runs. */
  readonly live: number;
  /** Panes whose session is opening. */
  readonly opening: number;
  /** Whether a pane shows a session that lost its connection. */
  readonly lost: boolean;
  /** Whether a pane shows an attempt that failed to connect. */
  readonly failed: boolean;
  /** Panes in the failed state, which the pane's own retry opens again. */
  readonly retryable: number;
}

const sessionCount = (n: number) => `${n} session${n === 1 ? "" : "s"}`;

/**
 * Connection for a host reached only by its terminals, Telnet or Mosh, from
 * the panes open on it. A running Mosh client keeps its session through a
 * network loss, so its pane says nothing of the remote end.
 */
function sessionConnection(protocol: string, sessions: HostSessions | undefined): string {
  const { live = 0, opening = 0, lost = false, failed = false } = sessions ?? {};
  if (live > 0) {
    return protocol === "mosh"
      ? `Mosh client running with ${sessionCount(live)}. Remote health unknown`
      : `Connected with ${sessionCount(live)}`;
  }
  if (opening > 0) return "Connecting";
  if (lost) return "Disconnected: the connection was lost";
  if (failed) return "Not connected: the last attempt failed";
  return "No open session. Connects when a terminal opens";
}

/** What one live link snapshot said of the host's runtimes, and when. */
export interface LiveSnapshot {
  readonly observedMs: number | null;
  readonly runtimes: readonly string[];
  /** The runtime axis's issue on that snapshot, and the runtime it is about. */
  readonly issue?: { readonly runtime: string; readonly text: string } | undefined;
}

/**
 * The issue a live runtime axis reports: an update one runtime needs, or a
 * tmux version check that failed while its sessions list.
 */
function runtimeIssue(runtime: HostRuntimeView): LiveSnapshot["issue"] {
  if (runtime.kind === "needsUpdate") {
    const name = RUNTIME_NAMES[runtime.name] ?? runtime.name;
    const version = runtime.version ? ` ${runtime.version}` : "";
    return { runtime: runtime.name, text: runtime.reason ?? `${name}${version} needs an update` };
  }
  return runtime.kind === "checkFailed" ? { runtime: "tmux", text: runtime.reason } : undefined;
}

/** The snapshot of a connected link whose state is live; `undefined` otherwise. */
export function snapshotOf(link: LinkView | undefined): LiveSnapshot | undefined {
  const live = liveState(link);
  if (!live || link?.kind !== "status") return undefined;
  const issue = runtimeIssue(link.runtime);
  return { observedMs: live.atMs, runtimes: live.runtimes, ...(issue ? { issue } : {}) };
}

interface Evidence {
  readonly running: string[];
  readonly issues: string[];
  /** The newest read time among the facts used; `undefined` when none is dated. */
  readonly readMs: number | undefined;
}

const PERSISTENT = ["herdr", "tmux"] as const;

/**
 * Each persistent runtime from its newest observation: the session scan's fact
 * (dated by its own read, else by the scan) when it is at or after the link
 * snapshot, the snapshot otherwise. A Rescan that finds Herdr gone therefore
 * overrules the snapshot that listed it, and the snapshot that came after an
 * older scan overrules that scan. O(r) for r runtime facts.
 */
function runtimeEvidence(
  snapshot: LiveSnapshot | undefined,
  inventory: HostInventory | undefined,
): Evidence {
  const view = inventory?.view;
  const running: string[] = [];
  const issues: string[] = [];
  const times: number[] = [];
  const snapshotMs = snapshot?.observedMs ?? null;
  for (const kind of PERSISTENT) {
    const name = RUNTIME_NAMES[kind] ?? kind;
    const fact = view?.runtimes.find((r) => r.kind === kind);
    const factMs = fact?.observedMs ?? view?.scannedMs ?? null;
    if (view && factMs !== null && (snapshotMs === null || factMs >= snapshotMs)) {
      times.push(factMs);
      const version = fact?.version ? ` ${fact.version}` : "";
      const reason = fact?.reason ? `: ${fact.reason}` : "";
      if (fact?.state === "running") running.push(kind);
      else if (fact?.state === "needsUpdate")
        issues.push(`${name}${version} needs an update${reason}`);
      else if (fact?.state === "unconfirmed") issues.push(`${name} not confirmed${reason}`);
    } else if (snapshot) {
      if (snapshotMs !== null) times.push(snapshotMs);
      if (snapshot.runtimes.includes(kind)) running.push(kind);
      if (snapshot.issue?.runtime === kind) issues.push(snapshot.issue.text);
    }
  }
  return {
    running: PERSISTENT.filter((kind) => running.includes(kind)),
    issues,
    readMs: times.length === 0 ? undefined : Math.max(...times),
  };
}

/** What Freshness adds about a scan running now or a newer scan that failed. */
function scanNote(inventory: HostInventory | undefined, readMs: number | undefined): string {
  if (inventory?.scanning) return ", rescan running";
  const failure = inventory?.error ?? inventory?.view?.failure?.message;
  if (failure === undefined) return "";
  const failedMs = inventory?.error === undefined ? inventory?.view?.failure?.atMs : null;
  if (failedMs != null && readMs !== undefined && failedMs < readMs) return "";
  return `. Latest rescan failed: ${failure}`;
}

/** Whether the inventory holds a successful scan made on the current link. */
function confirmedOnLink(inventory: HostInventory | undefined): boolean {
  const view = inventory?.view;
  return (
    inventory?.confirmedScanMs !== undefined &&
    !!view &&
    !view.failure &&
    view.scannedMs === inventory.confirmedScanMs
  );
}

export function hostAxes(input: HostAxesInput): HostAxes {
  const { protocol, link, nowMs, inventory } = input;
  if (protocol === null) return { connection: "Local", runtime: "Local shells", freshness: "Live" };
  if (protocol !== "ssh") {
    const name = PROTOCOL_NAMES[protocol] ?? protocol.toUpperCase();
    const { sessions } = input;
    const seen =
      !!sessions && (sessions.live > 0 || sessions.opening > 0 || sessions.lost || sessions.failed);
    return {
      connection: sessionConnection(protocol, sessions),
      runtime: `Not read for ${name} hosts`,
      freshness: seen ? "Live, from open terminals" : "Not read yet",
    };
  }
  const connection = sshConnectionText(link, nowMs);
  const snapshot = snapshotOf(link);
  // SSH is up but the host state did not read: a session scan still can.
  const unreadReason =
    link?.kind === "status" &&
    link.connection.kind === "connected" &&
    link.freshness.kind !== "live" &&
    link.runtime.kind === "checkFailed"
      ? link.runtime.reason
      : undefined;
  const unread = unreadReason !== undefined;
  const state = unread ? { state: `Could not be read: ${unreadReason}` } : {};
  if (snapshot || (unread && confirmedOnLink(inventory))) {
    const { running, issues, readMs } = runtimeEvidence(snapshot, inventory);
    const parts = running.length > 0 ? [`Running ${runtimeList(running)}`, ...issues] : issues;
    const runtime = parts.length > 0 ? parts.join(". ") : "No tmux or Herdr running";
    const at = readMs === undefined ? "Live" : `Live, read at ${observedAt(readMs, nowMs)}`;
    return { connection, runtime, freshness: at + scanNote(inventory, readMs), ...state };
  }
  const { running, readMs } = runtimeEvidence(input.lastLive, inventory);
  const cached = readMs === undefined ? "Not read yet" : `Cached at ${observedAt(readMs, nowMs)}`;
  // A lost link never proves a runtime stopped: it reads Unverifiable (spec 25).
  const runtime =
    running.length > 0
      ? `Unverifiable, last seen running ${runtimeList(running)}`
      : readMs === undefined
        ? "Not checked yet"
        : "Unverifiable";
  // With SSH up a rescan can run, so its progress or failure is news here too.
  const freshness = unread ? cached + scanNote(inventory, readMs) : cached;
  return { connection, runtime, freshness, ...state };
}
