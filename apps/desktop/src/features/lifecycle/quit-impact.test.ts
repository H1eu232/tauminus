// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { describe, expect, it } from "vitest";

import { connectedLink } from "@/features/hosts/test-support.ts";
import type { HostInventory } from "@/features/hosts/inventory-store.ts";
import type { Tab } from "@/features/workspace/workspace.ts";
import type { HostView, LinkView, SessionInventoryView, SessionSpec } from "@/ipc/index.ts";

import { computeQuitImpact } from "./quit-impact.ts";

const host: HostView = {
  id: "gpu",
  label: "gpu",
  address: "gpu.example",
  notes: "",
  favourite: false,
  group: null,
  tags: [],
  settings: {},
  target: null,
  problem: null,
  guarded: false,
  forwardsAgent: false,
  forwards: [],
  startup: [],
  protocol: "ssh",
};

const SCANNED_MS = 1_700_000_000_000;

const terminal = (id: string): SessionInventoryView["sessions"][number] => ({
  runtime: "herdr",
  instance: "herdr:core",
  id,
  witness: 1,
  name: id,
  attached: 0,
  space: "s1",
  metadataUnavailable: false,
  windows: [],
  placement: { kind: "unassigned", reason: "Window 0 is outside every project" },
  paneDirectories: [],
});

type HerdrFact = SessionInventoryView["runtimes"][number];

const unconfirmed: HerdrFact = {
  kind: "herdr",
  state: "unconfirmed",
  version: "0.1.22",
  reason: "The last read of this runtime failed",
};

// The core crashed: by default the connection's own snapshot no longer lists Herdr.
function impact(
  herdr: HerdrFact,
  {
    link = connectedLink([], 1),
    sessions = [terminal("t1"), terminal("t2")],
    failure = null,
    scanning = false,
  }: {
    link?: LinkView;
    sessions?: SessionInventoryView["sessions"];
    failure?: SessionInventoryView["failure"];
    scanning?: boolean;
  } = {},
) {
  const view: SessionInventoryView = {
    scanning,
    scannedMs: SCANNED_MS,
    // By default the tmux scan beside it succeeded: the inventory has no failure.
    runtimes: [{ kind: "tmux", state: "notRunning", version: "3.4", reason: null }, herdr],
    sessions,
    skipped: 0,
    unassigned: sessions.length,
    new: 0,
    spaces: [],
    failure,
  };
  const inventory: HostInventory = { scanning, view, error: undefined, seen: new Set() };
  return computeQuitImpact({
    tabs: [],
    specOf: () => undefined,
    hosts: [host],
    links: new Map([[host.id, link]]),
    inventory: new Map([[host.id, inventory]]),
    activeForwards: 0,
    transfers: [],
    formatTime: () => "16:45",
  });
}

const unknownHerdr = [
  expect.objectContaining({
    hostId: "gpu",
    runtime: "herdr",
    text: expect.stringMatching(/state unknown/u),
  }),
];

describe("a Herdr core whose last read failed", () => {
  it("is never said to keep its sessions running; their state is unknown", () => {
    const failed = impact(unconfirmed);
    expect(failed.keeping).toEqual([]);
    expect(failed.unknown).toEqual(unknownHerdr);
  });

  it("keeps its sessions running once a read confirms the core again", () => {
    const read = impact({ kind: "herdr", state: "running", version: "0.1.22", reason: null });
    expect(read.keeping).toEqual([{ hostId: "gpu", hostName: "gpu", runtime: "herdr" }]);
  });
});

describe("a Herdr read newer than the connection snapshot", () => {
  // Connected while Herdr ran: the snapshot still lists it, and it is older than the scan.
  const connectedWithHerdr: LinkView = connectedLink(["herdr"], SCANNED_MS - 1);

  it("that failed outranks the snapshot; the rows stay last-known", () => {
    const failed = impact(unconfirmed, { link: connectedWithHerdr });
    expect(failed.keeping).toEqual([]);
    expect(failed.unknown).toEqual(unknownHerdr);
  });

  it("that found no core outranks the snapshot; nothing is kept", () => {
    const absent = impact(
      { kind: "herdr", state: "absent", version: null, reason: null },
      { link: connectedWithHerdr, sessions: [] },
    );
    expect(absent.keeping).toEqual([]);
    expect(absent.unknown).toEqual([]);
  });

  it("is outranked by a snapshot taken after it", () => {
    const later: LinkView = connectedLink(["herdr"], SCANNED_MS + 1);
    const failed = impact(unconfirmed, { link: later });
    expect(failed.keeping).toEqual([{ hostId: "gpu", hostName: "gpu", runtime: "herdr" }]);
  });
});

describe("a Herdr core replaced by one that needs an update", () => {
  const needsUpdate: HerdrFact = {
    kind: "herdr",
    state: "needsUpdate",
    version: "0.1.20",
    reason: "Tauminus supports Herdr core protocol generation 1, version 0.1.22 or later",
  };

  it("does not vouch for the rows of the earlier read; their state is unknown", () => {
    const replaced = impact(needsUpdate);
    expect(replaced.keeping).toEqual([]);
    expect(replaced.unknown).toEqual(unknownHerdr);
  });

  it("outranks an older snapshot that listed Herdr", () => {
    const replaced = impact(needsUpdate, {
      link: connectedLink(["herdr"], SCANNED_MS - 1),
    });
    expect(replaced.keeping).toEqual([]);
    expect(replaced.unknown).toEqual(unknownHerdr);
  });

  it("runs terminals it was not asked for, so even with no rows their state is unknown", () => {
    const replaced = impact(needsUpdate, { sessions: [] });
    expect(replaced.keeping).toEqual([]);
    expect(replaced.unknown).toEqual(unknownHerdr);
  });
});

describe("a Herdr read beside a failed tmux read", () => {
  // The tmux side failed after the connection snapshot, so the last good exec
  // scan (`scannedMs`) is older than the snapshot; the Herdr read of the same
  // rescan is dated on its own fact.
  const rescanMs = SCANNED_MS + 10;
  const tmuxFailed = { message: "The scan timed out", atMs: rescanMs };
  const connectedWithHerdr: LinkView = connectedLink(["herdr"], SCANNED_MS + 5);

  it("that failed outranks the older snapshot; the rows stay last-known", () => {
    const failed = impact(
      { ...unconfirmed, observedMs: rescanMs },
      { link: connectedWithHerdr, failure: tmuxFailed },
    );
    expect(failed.keeping).toEqual([]);
    expect(failed.unknown).toEqual(unknownHerdr);
  });

  it("that found no core outranks the older snapshot; nothing is kept", () => {
    const absent = impact(
      { kind: "herdr", state: "absent", version: null, reason: null, observedMs: rescanMs },
      { link: connectedWithHerdr, sessions: [], failure: tmuxFailed },
    );
    expect(absent.keeping).toEqual([]);
    expect(absent.unknown).toEqual([]);
  });

  it("that read the core running still keeps its sessions", () => {
    const running = impact(
      { kind: "herdr", state: "running", version: "0.1.22", reason: null, observedMs: rescanMs },
      { link: connectedWithHerdr, failure: tmuxFailed },
    );
    expect(running.keeping).toEqual([{ hostId: "gpu", hostName: "gpu", runtime: "herdr" }]);
  });

  it("that read the core running before a later failed attempt is unknown", () => {
    const stale = impact(
      { kind: "herdr", state: "running", version: "0.1.22", reason: null, observedMs: rescanMs },
      { link: connectedWithHerdr, failure: { ...tmuxFailed, atMs: rescanMs + 1 } },
    );
    expect(stale.keeping).toEqual([]);
    expect(stale.unknown).toEqual(unknownHerdr);
  });
});

describe("a Herdr core while a rescan is pending", () => {
  const running: HerdrFact = {
    kind: "herdr",
    state: "running",
    version: "0.1.22",
    reason: null,
  };

  it("read running before is unknown until the rescan says", () => {
    // Started after connecting and read running; stopped since, and a slow rescan runs.
    const pending = impact(running, { scanning: true });
    expect(pending.keeping).toEqual([]);
    expect(pending.unknown).toEqual(unknownHerdr);
  });

  it("listed by the connection snapshot is unknown until the rescan says", () => {
    const pending = impact(running, {
      link: connectedLink(["herdr"], SCANNED_MS + 1),
      scanning: true,
    });
    expect(pending.keeping).toEqual([]);
    expect(pending.unknown).toEqual(unknownHerdr);
  });
});

describe("a first Herdr read that failed", () => {
  it("keeps the host as unknown, with no rows and no earlier read", () => {
    const first = impact({ ...unconfirmed, version: null }, { sessions: [] });
    expect(first.keeping).toEqual([]);
    expect(first.unknown).toEqual(unknownHerdr);
  });
});

const agentTab = (id: string, hostId: string | null): Tab => ({
  id,
  host: hostId,
  project: "home",
  kind: "agent",
  root: { kind: "pane", id: `${id}-pane` },
  focused: `${id}-pane`,
});
const agent = (hostId: string | null): SessionSpec => ({
  kind: "plain-agent",
  label: "Codex",
  hostId,
  hostLabel: hostId ?? "This computer",
});

const quit = (tabs: Tab[], retained: { tab: Tab; terminal: { spec: SessionSpec } }[] = []) =>
  computeQuitImpact({
    tabs,
    specOf: (paneId) => agent(paneId.startsWith("remote") ? "gpu" : null),
    retained,
    hosts: [host],
    links: new Map(),
    inventory: new Map(),
    activeForwards: 0,
    transfers: [],
  });

describe("plain agents", () => {
  it("lists a saved-host agent as a plain SSH session on its host", () => {
    const result = quit([agentTab("remote1", "gpu"), agentTab("remote2", "gpu")]);
    expect(result.plainSshByHost).toEqual([{ hostId: "gpu", hostName: "gpu", count: 2 }]);
    expect(result.localTabs).toBe(0);
  });

  it("counts a local agent kept from another workspace as a local tab", () => {
    const result = quit(
      [],
      [
        { tab: agentTab("local1", null), terminal: { spec: agent(null) } },
        { tab: agentTab("remote1", "gpu"), terminal: { spec: agent("gpu") } },
      ],
    );
    expect(result.localTabs).toBe(1);
    expect(result.plainSshByHost).toEqual([{ hostId: "gpu", hostName: "gpu", count: 1 }]);
  });
});
