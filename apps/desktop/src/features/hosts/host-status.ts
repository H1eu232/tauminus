// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

/**
 * How a saved host's status reads in the view (spec 2.4, 4.3, 4.6).
 *
 * Connection, runtime and freshness are separate axes: each comes from its
 * own field of the stream and changes without the others.
 */

import type {
  ConnectionView,
  ErrorClassView,
  ErrorCode,
  KnownView,
  LinkView,
  HostRuntimeView,
} from "@/ipc/index.ts";

export type HostStatusView = Extract<LinkView, { kind: "status" }>;

/** The connection axis of a stream value; `undefined` before the first value and after removal. */
export function connectionOf(link: LinkView | undefined): ConnectionView | undefined {
  return link?.kind === "status" ? link.connection : undefined;
}

/** A host's live state: when it was read, and the persistent runtimes it confirmed running. */
export interface LiveState {
  /** `null` only when the backend could not give the time. */
  readonly atMs: number | null;
  readonly runtimes: readonly string[];
  /** The host's Herdr core is outside the supported range: it was not asked for its terminals. */
  readonly herdrNeedsUpdate: boolean;
}

/** The live state of a connected host whose state is fresh, if it is. */
export function liveState(link: LinkView | undefined): LiveState | undefined {
  if (link?.kind !== "status" || link.connection.kind !== "connected") return undefined;
  if (link.freshness.kind !== "live") return undefined;
  return {
    atMs: link.freshness.atMs,
    runtimes: link.runtimes,
    herdrNeedsUpdate: link.runtime.kind === "needsUpdate" && link.runtime.name === "herdr",
  };
}

/** What the user can do about a failure. */
export type FixAction =
  | "reconnect"
  | "editJumpHosts"
  | "reviewSignIn"
  | "reviewHostKey"
  | "reviewPermission"
  | "openUpdates"
  | "showRequirements";

interface ClassCopy {
  readonly message: string;
  readonly action: FixAction;
  readonly label: string;
}

/** Each of the eight classes has its own message and action (spec 4.3-R1). */
export const ERROR_CLASSES: Readonly<Record<ErrorClassView, ClassCopy>> = {
  networkOrDns: {
    message: "The host name did not resolve or the network did not reach the host.",
    action: "reconnect",
    label: "Reconnect",
  },
  timeout: {
    message: "The host did not answer in time.",
    action: "reconnect",
    label: "Reconnect",
  },
  proxyOrJump: {
    message: "The proxy or jump host did not pass the connection on.",
    action: "editJumpHosts",
    label: "Check jump hosts",
  },
  authentication: {
    message: "Sign-in failed or needs you.",
    action: "reviewSignIn",
    label: "Sign in",
  },
  hostKey: {
    message: "The host key does not match the one on record.",
    action: "reviewHostKey",
    label: "Review host key",
  },
  missingPermission: {
    message: "This device is not allowed to open the connection.",
    action: "reviewPermission",
    label: "Review access",
  },
  runtimeNeedsUpdate: {
    message: "The runtime on the host needs an update.",
    action: "openUpdates",
    label: "Open updates",
  },
  unsupportedPlatform: {
    message: "The host's platform is not supported.",
    action: "showRequirements",
    label: "Show requirements",
  },
};

export type ConnectionName =
  | "Connecting"
  | "Connected"
  | "Reconnecting"
  | "Needs attention"
  | "Unreachable"
  | "Disabled";

const CONNECTION_NAMES: Readonly<Record<ConnectionView["kind"], ConnectionName>> = {
  connecting: "Connecting",
  connected: "Connected",
  reconnecting: "Reconnecting",
  needsAttention: "Needs attention",
  unreachable: "Unreachable",
  disabled: "Disabled",
};

export function connectionName(connection: ConnectionView): ConnectionName {
  return CONNECTION_NAMES[connection.kind];
}

function clock(ms: number | null): string | undefined {
  return ms === null ? undefined : new Date(ms).toLocaleTimeString();
}

/** Attempt, next try and reason (spec 2.4-R1). */
export function connectionDetail(connection: ConnectionView): string {
  switch (connection.kind) {
    case "connecting":
      return connection.syncing ? "Connecting, reading host state" : "Connecting";
    case "connected":
      return "Connected";
    case "reconnecting": {
      const next = clock(connection.retryAtMs);
      return `Reconnecting, attempt ${connection.attempt}${next ? `, next try ${next}` : ""}: ${ERROR_CLASSES[connection.class].message}`;
    }
    case "needsAttention":
      return `Needs attention: ${ERROR_CLASSES[connection.class].message}`;
    case "unreachable": {
      const since = clock(connection.sinceMs);
      return `Unreachable${since ? ` since ${since}` : ""}: ${ERROR_CLASSES[connection.class].message}`;
    }
    default:
      return connectionName(connection);
  }
}

export function runtimeText(runtime: HostRuntimeView): string {
  switch (runtime.kind) {
    case "unchecked":
      return "Runtime not checked yet";
    case "running":
      return runtime.version ? `Running ${runtime.version}` : "Running";
    case "notRunning":
      return "Not running";
    case "notInstalled":
      return runtime.reason;
    case "needsUpdate":
      if (runtime.reason) return runtime.reason;
      return runtime.version ? `${runtime.version} needs update` : "Needs update";
    default:
      return `Check failed: ${runtime.reason}`;
  }
}

/** What the runtime axis offers to fix its issue. */
export interface RuntimeFix {
  readonly heading: string;
  readonly message: string;
  readonly action: "openUpdates";
  readonly label: string;
}

/**
 * The fix of a host's runtime axis, whatever its connection (spec 2.4-R3,
 * 4.3-R1). Updates and dependencies installs and updates tmux and Herdr
 * Core on the host, so it is where both issues are fixed. Down, the axis
 * is the runtime last read, and its fix still holds.
 *
 * | Runtime        | Fix                                       |
 * | -------------- | ----------------------------------------- |
 * | `unchecked`    | none                                      |
 * | `running`      | none                                      |
 * | `notRunning`   | none: a stopped server is no issue        |
 * | `notInstalled` | Open updates, to install a runtime        |
 * | `needsUpdate`  | Open updates, to update the runtime named |
 * | `checkFailed`  | none: the next read checks again          |
 */
export function runtimeFix(runtime: HostRuntimeView): RuntimeFix | undefined {
  switch (runtime.kind) {
    case "needsUpdate":
      return {
        heading: "Update the runtime",
        message: ERROR_CLASSES.runtimeNeedsUpdate.message,
        action: "openUpdates",
        label: ERROR_CLASSES.runtimeNeedsUpdate.label,
      };
    case "notInstalled":
      return {
        heading: "Install a runtime",
        message: "tmux is not on the host and Herdr does not run.",
        action: "openUpdates",
        label: ERROR_CLASSES.runtimeNeedsUpdate.label,
      };
    default:
      return undefined;
  }
}

/** The runtime issue that stops a terminal on a connected host (spec 2.4-R3). */
export function runtimeIssue(runtime: HostRuntimeView): string | undefined {
  return runtime.kind === "notInstalled" ||
    runtime.kind === "needsUpdate" ||
    runtime.kind === "checkFailed"
    ? runtimeText(runtime)
    : undefined;
}

export function freshnessText(status: HostStatusView): string {
  switch (status.freshness.kind) {
    case "live":
      return "Live";
    case "cached": {
      const at = clock(status.freshness.atMs);
      return at === undefined ? "Cached" : `Cached at ${at}`;
    }
    default:
      return "Not read yet";
  }
}

export function knownText(value: KnownView): string {
  return value === "yes" ? "Yes" : value === "no" ? "No" : "Unknown";
}

/** The tooltip and Host tools text: one line per axis (spec 2.4-R1, 4.6-R12). */
export function statusLines(status: HostStatusView): string[] {
  const lines = [connectionDetail(status.connection)];
  const reason =
    "reason" in status.connection && status.connection.reason
      ? status.connection.reason
      : undefined;
  if (reason) lines.push(reason);
  lines.push(runtimeText(status.runtime), freshnessText(status));
  lines.push(
    `Survives logout: ${knownText(status.survivesLogout)}. Survives reboot: ${knownText(status.survivesReboot)}.`,
  );
  return lines;
}

/** A class-specific fix the row offers besides Reconnect. */
export interface RowFix {
  action: FixAction;
  label: string;
}

/** What the host row shows (spec 2.4-R1 to 2.4-R3). */
export type RowStatus =
  | {
      kind: "dot";
      name: ConnectionName;
      tone: "live" | "pending";
      runtimeIssue?: string;
      fix?: RowFix;
    }
  | { kind: "reconnect"; name: "Unreachable"; fix?: RowFix }
  | { kind: "attention"; action: FixAction; label: string }
  | { kind: "disabled" };

/**
 * The fix of a failure's class when it is more than Reconnect: a refused
 * jump host keeps retrying, yet its settings are where it is fixed (4.3-R1).
 */
export function rowFix(connection: ConnectionView): RowFix | undefined {
  if (!("class" in connection)) return undefined;
  const copy = ERROR_CLASSES[connection.class];
  return copy.action === "reconnect" ? undefined : { action: copy.action, label: copy.label };
}

export function rowStatus(status: HostStatusView): RowStatus {
  const connection = status.connection;
  const fix = rowFix(connection);
  switch (connection.kind) {
    case "unreachable":
      return { kind: "reconnect", name: "Unreachable", ...(fix ? { fix } : {}) };
    case "needsAttention": {
      const copy = ERROR_CLASSES[connection.class];
      return { kind: "attention", action: copy.action, label: "Needs attention" };
    }
    case "disabled":
      return { kind: "disabled" };
    case "connected": {
      const issue = runtimeIssue(status.runtime);
      return {
        kind: "dot",
        name: "Connected",
        tone: "live",
        ...(issue === undefined ? {} : { runtimeIssue: issue }),
      };
    }
    default:
      return {
        kind: "dot",
        name: connectionName(connection),
        tone: "pending",
        ...(fix ? { fix } : {}),
      };
  }
}

/** The status bar's connection counts with the names for its tooltip. */
export interface ConnectionIssues {
  offline: string[];
  reconnecting: string[];
}

export function connectionIssues(
  hosts: Iterable<{ name: string; status: LinkView | undefined }>,
): ConnectionIssues {
  const issues: ConnectionIssues = { offline: [], reconnecting: [] };
  for (const { name, status } of hosts) {
    if (status?.kind !== "status") continue;
    switch (status.connection.kind) {
      case "needsAttention":
      case "unreachable":
        issues.offline.push(name);
        break;
      case "reconnecting":
        issues.reconnecting.push(name);
        break;
      default:
        break;
    }
  }
  return issues;
}

export function offlineText(count: number): string {
  return `${count} ${count === 1 ? "host" : "hosts"} offline`;
}

export function reconnectingText(count: number): string {
  return `${count} reconnecting`;
}

/** Why a saved host is not connected, from its link; `undefined` when connected. */
export function linkReason(connection: ConnectionView): string | undefined {
  switch (connection.kind) {
    case "connected":
      return undefined;
    case "connecting":
    case "reconnecting":
      return "disconnected, reconnecting";
    case "disabled":
      return "the host is disabled";
    default:
      return connectionDetail(connection);
  }
}

/**
 * The class of a pane's connect failure (spec 4.3); `undefined` for codes
 * that are not a connection failure, such as a cancelled prompt.
 */
export function errorClassOf(code: ErrorCode | undefined): ErrorClassView | undefined {
  switch (code) {
    case "connect_failed":
      return "networkOrDns";
    case "host_key_changed":
    case "host_key_revoked":
      return "hostKey";
    case "auth_failed":
    case "secret_unavailable":
    case "vault_locked":
    case "wrong_password":
      return "authentication";
    case "not_allowed":
      return "missingPermission";
    // Only a platform the host cannot run on; a missing or old runtime, or an
    // action this host cannot take, is not one.
    case "unsupported_platform":
      return "unsupportedPlatform";
    default:
      return undefined;
  }
}
