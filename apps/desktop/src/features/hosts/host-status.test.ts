// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { describe, expect, it } from "vitest";

import type {
  ConnectionView,
  ErrorClassView,
  FreshnessView,
  HostRuntimeView,
  LinkView,
} from "@/ipc/index.ts";

import {
  ERROR_CLASSES,
  type HostStatusView,
  connectionIssues,
  errorClassOf,
  freshnessText,
  liveState,
  offlineText,
  reconnectingText,
  rowFix,
  rowStatus,
  runtimeFix,
  runtimeText,
  statusLines,
} from "./host-status.ts";

function status(
  connection: ConnectionView,
  runtime: HostRuntimeView = { kind: "running", version: "3.6a" },
  freshness: FreshnessView = { kind: "live", atMs: 1 },
): HostStatusView {
  return {
    kind: "status",
    connection,
    runtime,
    freshness,
    runtimes: [],
    survivesLogout: "unknown",
    survivesReboot: "unknown",
  };
}

const CLASSES: ErrorClassView[] = [
  "networkOrDns",
  "timeout",
  "authentication",
  "hostKey",
  "proxyOrJump",
  "missingPermission",
  "runtimeNeedsUpdate",
  "unsupportedPlatform",
];

describe("host status", () => {
  it("changes connection, runtime and freshness independently", () => {
    const base = status({ kind: "connected" });
    const runtimeOnly = {
      ...base,
      runtime: { kind: "needsUpdate", name: "tmux", version: "2.9", reason: null } as const,
    };
    const cachedOnly = { ...base, freshness: { kind: "cached", atMs: 1_000 } as const };
    const lines = statusLines(base);
    const runtimeLines = statusLines(runtimeOnly);
    const cachedLines = statusLines(cachedOnly);
    // Each changed axis changes only its own line.
    expect(runtimeLines[0]).toBe(lines[0]);
    expect(runtimeLines[1]).not.toBe(lines[1]);
    expect(runtimeLines[2]).toBe(lines[2]);
    expect(cachedLines[0]).toBe(lines[0]);
    expect(cachedLines[1]).toBe(lines[1]);
    expect(cachedLines[2]).not.toBe(lines[2]);
    expect(freshnessText(base)).toBe("Live");
    expect(freshnessText(cachedOnly)).toMatch(/^Cached at /);
    expect(freshnessText({ ...base, freshness: { kind: "neverRead" } })).toBe("Not read yet");
  });

  it("gives each of the eight error classes its own message and action", () => {
    expect(Object.keys(ERROR_CLASSES).toSorted()).toEqual(CLASSES.toSorted());
    const messages = new Set(CLASSES.map((c) => ERROR_CLASSES[c].message));
    expect(messages.size).toBe(8);
    // Network and timeout both offer Reconnect; every other class has its own action.
    const actions = new Set(CLASSES.map((c) => ERROR_CLASSES[c].action));
    expect(actions.size).toBe(7);
    expect(ERROR_CLASSES.hostKey.action).toBe("reviewHostKey");
    for (const klass of CLASSES) {
      const row = rowStatus(
        status({ kind: "needsAttention", reason: "x", retryAtMs: null, class: klass }),
      );
      expect(row).toEqual({
        kind: "attention",
        action: ERROR_CLASSES[klass].action,
        label: "Needs attention",
      });
    }
  });

  it("keeps a connected host connected when its terminal cannot open", () => {
    const row = rowStatus(
      status({ kind: "connected" }, { kind: "checkFailed", reason: "tmux: not found" }),
    );
    expect(row).toEqual({
      kind: "dot",
      name: "Connected",
      tone: "live",
      runtimeIssue: "Check failed: tmux: not found",
    });
  });

  it("warns of a missing tmux on a connected host, and not of a stopped server", () => {
    const reason = "tmux is not installed, or not on the login shell's PATH";
    expect(rowStatus(status({ kind: "connected" }, { kind: "notInstalled", reason }))).toEqual({
      kind: "dot",
      name: "Connected",
      tone: "live",
      runtimeIssue: reason,
    });
    expect(rowStatus(status({ kind: "connected" }, { kind: "notRunning" }))).toEqual({
      kind: "dot",
      name: "Connected",
      tone: "live",
    });
  });

  it("shows Reconnect when unreachable and the word Disabled", () => {
    expect(
      rowStatus(
        status({ kind: "unreachable", sinceMs: 0, reason: "refused", class: "networkOrDns" }),
      ),
    ).toEqual({ kind: "reconnect", name: "Unreachable" });
    expect(rowStatus(status({ kind: "disabled" }))).toEqual({ kind: "disabled" });
    expect(rowStatus(status({ kind: "connecting", syncing: true }))).toMatchObject({
      kind: "dot",
      name: "Connecting",
      tone: "pending",
    });
  });

  it("offers a refused jump host its fix beside Reconnect while it retries or is down", () => {
    const refused = {
      kind: "unreachable",
      sinceMs: 0,
      reason: "the jump host refused forwarding",
      class: "proxyOrJump",
    } as const;
    const fix = { action: "editJumpHosts", label: "Check jump hosts" };
    expect(rowStatus(status(refused))).toEqual({ kind: "reconnect", name: "Unreachable", fix });
    expect(
      rowStatus(
        status({
          kind: "reconnecting",
          attempt: 2,
          retryAtMs: 0,
          reason: "x",
          class: "proxyOrJump",
        }),
      ),
    ).toMatchObject({ kind: "dot", name: "Reconnecting", fix });
    // Network and timeout are fixed by Reconnect alone.
    expect(
      rowFix({ kind: "unreachable", sinceMs: 0, reason: "x", class: "timeout" }),
    ).toBeUndefined();
    expect(rowFix({ kind: "connected" })).toBeUndefined();
  });

  it("puts attempt, next try and reason in the detail", () => {
    const [detail, reason] = statusLines(
      status({
        kind: "reconnecting",
        attempt: 3,
        retryAtMs: Date.UTC(2026, 0, 1, 12),
        reason: "The SSH link stopped answering",
        class: "timeout",
      }),
    );
    expect(detail).toMatch(
      /^Reconnecting, attempt 3, next try .+: The host did not answer in time\.$/,
    );
    expect(reason).toBe("The SSH link stopped answering");
  });

  it("puts each pane failure code in its class", () => {
    expect(errorClassOf("connect_failed")).toBe("networkOrDns");
    expect(errorClassOf("host_key_changed")).toBe("hostKey");
    expect(errorClassOf("host_key_revoked")).toBe("hostKey");
    expect(errorClassOf("secret_unavailable")).toBe("authentication");
    expect(errorClassOf("vault_locked")).toBe("authentication");
    expect(errorClassOf("not_allowed")).toBe("missingPermission");
    expect(errorClassOf("unsupported_platform")).toBe("unsupportedPlatform");
    // Something this host cannot do here, or a missing runtime, is no platform.
    expect(errorClassOf("unsupported")).toBeUndefined();
    expect(errorClassOf("runtime_missing")).toBeUndefined();
    expect(errorClassOf("cancelled")).toBeUndefined();
    expect(errorClassOf(undefined)).toBeUndefined();
  });

  it("reads runtime values as text", () => {
    expect(runtimeText({ kind: "running", version: null })).toBe("Running");
    expect(runtimeText({ kind: "notRunning" })).toBe("Not running");
    expect(runtimeText({ kind: "notInstalled", reason: "no tmux" })).toBe("no tmux");
    expect(runtimeText({ kind: "unchecked" })).toBe("Runtime not checked yet");
  });

  it("counts hosts offline and reconnecting with their names", () => {
    const hosts: { name: string; status: LinkView | undefined }[] = [
      { name: "web", status: status({ kind: "connected" }) },
      { name: "off", status: status({ kind: "disabled" }) },
      {
        name: "db",
        status: status({ kind: "unreachable", sinceMs: 0, reason: "x", class: "timeout" }),
      },
      {
        name: "mac",
        status: status({ kind: "needsAttention", reason: "x", retryAtMs: null, class: "hostKey" }),
      },
      {
        name: "edge",
        status: status({
          kind: "reconnecting",
          attempt: 1,
          retryAtMs: 0,
          reason: "x",
          class: "proxyOrJump",
        }),
      },
      { name: "gone", status: { kind: "removed" } },
      { name: "new", status: undefined },
    ];
    expect(connectionIssues(hosts)).toEqual({ offline: ["db", "mac"], reconnecting: ["edge"] });
    expect(offlineText(1)).toBe("1 host offline");
    expect(offlineText(2)).toBe("2 hosts offline");
    expect(reconnectingText(1)).toBe("1 reconnecting");
  });

  it("keeps a connected host Connected and explains a tmux too old to create a session", () => {
    const reason =
      "tmux 3.1c needs an update: new tmux sessions need tmux 3.2 or later. Its running sessions still open.";
    const old = status(
      { kind: "connected" },
      { kind: "needsUpdate", name: "tmux", version: "3.1c", reason },
    );
    expect(rowStatus(old)).toEqual({
      kind: "dot",
      name: "Connected",
      tone: "live",
      runtimeIssue: reason,
    });
    expect(statusLines(old)).toContain(reason);
    // Only a Herdr core that needs an update keeps its terminals from being read.
    expect(liveState(old)?.herdrNeedsUpdate).toBe(false);
    const herdr = status(
      { kind: "connected" },
      { kind: "needsUpdate", name: "herdr", version: "0.1.20", reason: null },
    );
    expect(liveState(herdr)?.herdrNeedsUpdate).toBe(true);
  });

  it("gives the runtime axis its own fix, from each of its states", () => {
    // One of each state, keyed by it: a new state fails to compile until it
    // has a row.
    const runtimes: { [K in HostRuntimeView["kind"]]: Extract<HostRuntimeView, { kind: K }> } = {
      unchecked: { kind: "unchecked" },
      running: { kind: "running", version: "3.6a" },
      notRunning: { kind: "notRunning" },
      notInstalled: {
        kind: "notInstalled",
        reason: "tmux is not installed, or not on the login shell's PATH",
      },
      needsUpdate: { kind: "needsUpdate", name: "herdr", version: "0.1.20", reason: null },
      checkFailed: { kind: "checkFailed", reason: "the read failed" },
    };
    const offered = Object.values(runtimes).map((runtime) => {
      const fix = runtimeFix(runtime);
      return [runtime.kind, fix && { heading: fix.heading, action: fix.action, label: fix.label }];
    });
    expect(Object.fromEntries(offered)).toEqual({
      unchecked: undefined,
      running: undefined,
      notRunning: undefined,
      notInstalled: { heading: "Install a runtime", action: "openUpdates", label: "Open updates" },
      needsUpdate: { heading: "Update the runtime", action: "openUpdates", label: "Open updates" },
      checkFailed: undefined,
    });
  });
});
