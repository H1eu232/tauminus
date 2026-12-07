// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { describe, expect, it } from "vitest";

import type { LinkView, SessionInventoryView } from "@/ipc/index.ts";

import { hostAxes, observedAt } from "./host-axes.ts";
import type { HostInventory } from "./inventory-store.ts";
import {
  connectedLink,
  connectingLink,
  needsUpdateLink,
  reconnectingLink,
  stateUnavailableLink,
  unreachableLink,
} from "./test-support.ts";

const at = (hours: number, minutes: number) => new Date(2026, 11, 6, hours, minutes).getTime();
const nowMs = at(15, 0);

type Fact = SessionInventoryView["runtimes"][number];
const tmux = (state: string): Fact => ({ kind: "tmux", state, version: "3.4", reason: null });
const herdr = (state: string): Fact => ({ kind: "herdr", state, version: null, reason: null });

function scanned(ms: number, runtimes: SessionInventoryView["runtimes"]): HostInventory {
  return {
    scanning: false,
    error: undefined,
    seen: new Set(),
    view: {
      scanning: false,
      scannedMs: ms,
      runtimes,
      sessions: [],
      skipped: 0,
      unassigned: null,
      new: 0,
      failure: null,
      spaces: [],
    },
  };
}

describe("hostAxes", () => {
  it("reads This computer as local and live", () => {
    expect(hostAxes({ protocol: null, link: undefined, nowMs })).toEqual({
      connection: "Local",
      runtime: "Local shells",
      freshness: "Live",
    });
  });

  it("keeps the runtime and its read time after a disconnect, as Unverifiable and Cached", () => {
    const live = hostAxes({
      protocol: "ssh",
      link: connectedLink(["herdr", "tmux"], at(14, 32)),
      nowMs,
    });
    expect(live).toEqual({
      connection: "Connected",
      runtime: "Running Herdr and tmux",
      freshness: "Live, read at 14:32",
    });
    const lost = hostAxes({
      protocol: "ssh",
      link: unreachableLink(at(14, 40), "Connection refused"),
      lastLive: { observedMs: at(14, 32), runtimes: ["herdr"] },
      nowMs,
    });
    expect(lost).toEqual({
      connection: "Unreachable since 14:40: Connection refused",
      runtime: "Unverifiable, last seen running Herdr",
      freshness: "Cached at 14:32",
    });
  });

  it("changes connection alone while reconnecting with the same cached facts", () => {
    const base = {
      protocol: "ssh",
      lastLive: { observedMs: at(14, 32), runtimes: ["tmux"] },
      nowMs,
    } as const;
    const first = hostAxes({
      ...base,
      link: reconnectingLink(1, null),
    });
    const second = hostAxes({
      ...base,
      link: reconnectingLink(2, at(14, 45)),
    });
    expect(first.connection).toBe("Reconnecting, attempt 1: The SSH link stopped answering");
    expect(second.connection).toBe(
      "Reconnecting, attempt 2, next try 14:45: The SSH link stopped answering",
    );
    expect(second.runtime).toBe(first.runtime);
    expect(second.freshness).toBe(first.freshness);
  });

  it("keeps Connected when the host state cannot be read and reports it on its own line", () => {
    expect(
      hostAxes({
        protocol: "ssh",
        link: stateUnavailableLink("Current remote state is unavailable."),
        lastLive: { observedMs: at(9, 5), runtimes: ["tmux"] },
        nowMs,
      }),
    ).toEqual({
      connection: "Connected",
      runtime: "Unverifiable, last seen running tmux",
      freshness: "Cached at 09:05",
      state: "Could not be read: Current remote state is unavailable.",
    });
  });

  it("reads a Rescan on the link while the host state stays unreadable", () => {
    const link: LinkView = stateUnavailableLink("The agent journal is malformed.");
    const rescan: HostInventory = {
      ...scanned(at(14, 50), [herdr("absent"), tmux("running")]),
      confirmedScanMs: at(14, 50),
    };
    const lastLive = { observedMs: at(9, 5), runtimes: ["herdr", "tmux"] };
    expect(hostAxes({ protocol: "ssh", link, lastLive, inventory: rescan, nowMs })).toEqual({
      connection: "Connected",
      runtime: "Running tmux",
      freshness: "Live, read at 14:50",
      state: "Could not be read: The agent journal is malformed.",
    });
    // A scan kept from an earlier link is not confirmed on this one.
    const earlier = scanned(at(14, 50), [tmux("running")]);
    expect(hostAxes({ protocol: "ssh", link, lastLive, inventory: earlier, nowMs })).toMatchObject({
      runtime: "Unverifiable, last seen running tmux",
      freshness: "Cached at 14:50",
    });
    // While the rescan runs the cached facts stay, marked as such.
    const running = { ...earlier, scanning: true };
    expect(hostAxes({ protocol: "ssh", link, lastLive, inventory: running, nowMs }).freshness).toBe(
      "Cached at 14:50, rescan running",
    );
  });

  it("reports a runtime that needs an update on a connected host", () => {
    const axes = hostAxes({
      protocol: "ssh",
      link: needsUpdateLink("herdr", "0.1.20", "Herdr 0.1.20 needs an update."),
      nowMs,
    });
    expect(axes).toEqual({
      connection: "Connected",
      runtime: "Herdr 0.1.20 needs an update.",
      freshness: "Live",
    });
  });

  it("reports a tmux the live runtime axis says needs an update or cannot start sessions", () => {
    const old = hostAxes({ protocol: "ssh", link: needsUpdateLink("tmux", "2.9", null), nowMs });
    expect(old.runtime).toBe("tmux 2.9 needs an update");
    const live = connectedLink([], at(14, 32));
    if (live.kind !== "status") throw new Error("expected a status");
    const failed: LinkView = {
      ...live,
      runtime: {
        kind: "checkFailed",
        reason: "tmux sessions are listed, but new ones cannot start",
      },
    };
    expect(hostAxes({ protocol: "ssh", link: failed, nowMs })).toEqual({
      connection: "Connected",
      runtime: "tmux sessions are listed, but new ones cannot start",
      freshness: "Live, read at 14:32",
    });
  });

  it("prefers a session scan newer than the last live snapshot after a disconnect", () => {
    const axes = hostAxes({
      protocol: "ssh",
      link: connectingLink(),
      lastLive: { observedMs: at(10, 0), runtimes: ["herdr"] },
      inventory: scanned(at(11, 0), [tmux("running"), herdr("absent")]),
      nowMs,
    });
    expect(axes.runtime).toBe("Unverifiable, last seen running tmux");
    expect(axes.freshness).toBe("Cached at 11:00");
  });

  it("prefers a live snapshot newer than an older scan after a disconnect", () => {
    const axes = hostAxes({
      protocol: "ssh",
      link: connectingLink(),
      lastLive: { observedMs: at(12, 0), runtimes: [] },
      inventory: scanned(at(11, 0), [herdr("running")]),
      nowMs,
    });
    expect(axes).toEqual({
      connection: "Connecting",
      runtime: "Unverifiable",
      freshness: "Cached at 12:00",
    });
  });

  it("follows a Rescan on the current link that finds Herdr gone while tmux stays", () => {
    const link: LinkView = connectedLink(["herdr", "tmux"], at(14, 32));
    const rescan = scanned(at(14, 50), [herdr("absent"), tmux("running")]);
    expect(hostAxes({ protocol: "ssh", link, inventory: rescan, nowMs })).toEqual({
      connection: "Connected",
      runtime: "Running tmux",
      freshness: "Live, read at 14:50",
    });
    const running = { ...rescan, scanning: true };
    expect(hostAxes({ protocol: "ssh", link, inventory: running, nowMs }).freshness).toBe(
      "Live, read at 14:50, rescan running",
    );
    const failed: HostInventory = {
      ...rescan,
      view: { ...rescan.view!, failure: { message: "The host did not answer", atMs: at(14, 55) } },
    };
    expect(hostAxes({ protocol: "ssh", link, inventory: failed, nowMs })).toEqual({
      connection: "Connected",
      runtime: "Running tmux",
      freshness: "Live, read at 14:50. Latest rescan failed: The host did not answer",
    });
  });

  it("keeps the current snapshot over a scan kept from an earlier link", () => {
    const axes = hostAxes({
      protocol: "ssh",
      link: connectedLink(["tmux"], at(14, 32)),
      inventory: scanned(at(9, 0), [herdr("running"), tmux("running")]),
      nowMs,
    });
    expect(axes.runtime).toBe("Running tmux");
    expect(axes.freshness).toBe("Live, read at 14:32");
  });

  it("dates each runtime by its own read and reports a core that needs an update", () => {
    const view = scanned(at(14, 0), [
      {
        ...herdr("needsUpdate"),
        version: "0.1.20",
        reason: "outside 0.1.22 or later",
        observedMs: at(14, 40),
      },
      tmux("running"),
    ]);
    const axes = hostAxes({
      protocol: "ssh",
      link: connectedLink(["herdr", "tmux"], at(14, 30)),
      inventory: view,
      nowMs,
    });
    // Herdr's own read (14:40) is newer than the snapshot; tmux's scan (14:00) is not.
    expect(axes.runtime).toBe(
      "Running tmux. Herdr 0.1.20 needs an update: outside 0.1.22 or later",
    );
    expect(axes.freshness).toBe("Live, read at 14:40");
  });

  it("says nothing was read for a host never connected", () => {
    expect(hostAxes({ protocol: "ssh", link: connectingLink(), nowMs })).toEqual({
      connection: "Connecting",
      runtime: "Not checked yet",
      freshness: "Not read yet",
    });
  });

  it("states that Telnet and Mosh hosts have no host link", () => {
    expect(hostAxes({ protocol: "telnet", link: undefined, nowMs })).toEqual({
      connection: "No open session. Connects when a terminal opens",
      runtime: "Not read for Telnet hosts",
      freshness: "Not read yet",
    });
    expect(hostAxes({ protocol: "mosh", link: undefined, nowMs }).runtime).toBe(
      "Not read for Mosh hosts",
    );
  });

  it("reads a Telnet or Mosh host's connection from its open panes", () => {
    const axes = (protocol: string, live: number, opening: number, lost: boolean, failed = false) =>
      hostAxes({
        protocol,
        link: undefined,
        sessions: { live, opening, lost, failed, retryable: 0 },
        nowMs,
      });
    expect(axes("telnet", 1, 0, false)).toEqual({
      connection: "Connected with 1 session",
      runtime: "Not read for Telnet hosts",
      freshness: "Live, from open terminals",
    });
    // A live pane outweighs one that lost its connection.
    expect(axes("telnet", 2, 0, true).connection).toBe("Connected with 2 sessions");
    expect(axes("telnet", 0, 1, false).connection).toBe("Connecting");
    expect(axes("telnet", 0, 0, true)).toEqual({
      connection: "Disconnected: the connection was lost",
      runtime: "Not read for Telnet hosts",
      freshness: "Live, from open terminals",
    });
    expect(axes("telnet", 0, 0, false).connection).toBe(
      "No open session. Connects when a terminal opens",
    );
    expect(axes("telnet", 0, 0, false, true).connection).toBe(
      "Not connected: the last attempt failed",
    );
    expect(axes("mosh", 1, 0, false).connection).toBe(
      "Mosh client running with 1 session. Remote health unknown",
    );
    expect(axes("mosh", 0, 0, true).connection).toBe("Disconnected: the connection was lost");
    // SSH reads its link, never its panes.
    expect(
      hostAxes({
        protocol: "ssh",
        link: connectingLink(),
        sessions: { live: 1, opening: 0, lost: false, failed: false, retryable: 0 },
        nowMs,
      }).connection,
    ).toBe("Connecting");
  });

  it("dates a time from another day", () => {
    expect(observedAt(new Date(2026, 11, 5, 23, 59).getTime(), nowMs)).toBe("2026-12-05 23:59");
  });
});
