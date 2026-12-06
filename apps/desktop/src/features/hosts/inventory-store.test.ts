// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { describe, expect, it } from "vitest";

import { FAKE_SESSIONS, FakeSessionInventory } from "@/ipc/fake-inventory.ts";
import type {
  ConnectionView,
  HostLinkClient,
  HostRuntimeView,
  LinkView,
  SessionInventoryClient,
  SessionInventoryView,
} from "@/ipc/index.ts";
import { SessionCommandError } from "@/ipc/sessions.ts";

import {
  InventoryStore,
  SEEN_MAX,
  linkIsUp,
  lostSessions,
  rescanReason,
  scanSummary,
  sessionKey,
} from "./inventory-store.ts";

/** A link status with `connection` and the runtime the check gave. */
function linkStatus(
  connection: ConnectionView,
  runtime: HostRuntimeView = { kind: "unchecked" },
): LinkView {
  return {
    kind: "status",
    connection,
    runtime,
    freshness: { kind: "live", atMs: 1 },
    runtimes: [],
    survivesLogout: "unknown",
    survivesReboot: "unknown",
  };
}
const CONNECTED = linkStatus({ kind: "connected" });
const STATE_UNAVAILABLE = linkStatus({ kind: "connected" }, { kind: "checkFailed", reason: "x" });

/** A link client the test drives: `emit` sends a status to every watcher of a host. */
class Links implements HostLinkClient {
  readonly watchers = new Map<string, Set<(link: LinkView) => void>>();
  readonly current = new Map<string, LinkView>();

  subscribe(id: string, status: (link: LinkView) => void): () => void {
    const set = this.watchers.get(id) ?? new Set();
    this.watchers.set(id, set);
    set.add(status);
    const now = this.current.get(id);
    if (now) status(now);
    return () => set.delete(status);
  }

  emit(id: string, link: LinkView): void {
    this.current.set(id, link);
    for (const watcher of this.watchers.get(id) ?? []) watcher(link);
  }

  reconnect = () => Promise.resolve();
  cancel = () => Promise.resolve();
  disable = () => Promise.resolve();
}

function fake(fail: (string | null)[] = []): FakeSessionInventory {
  const client = new FakeSessionInventory();
  client.script = () => ({ fail, delayMs: 0 });
  return client;
}

async function settle(): Promise<void> {
  for (let i = 0; i < 10; i++) {
    // oxlint-disable-next-line no-await-in-loop -- each turn lets the chained promises run
    await Promise.resolve();
  }
  await new Promise((resolve) => setTimeout(resolve, 0));
}

/** A good scan that lists the sessions with these ids, whatever their order. */
function listing(scannedMs: number, ...ids: string[]): SessionInventoryView {
  const base = view(scannedMs, ids);
  return {
    ...base,
    sessions: base.sessions.map((s, i) => Object.assign({}, s, { id: ids[i] ?? s.id })),
  };
}

function view(scannedMs: number, names: string[] = []): SessionInventoryView {
  return {
    scanning: false,
    scannedMs,
    runtimes: [{ kind: "tmux", state: "running", version: "3.4", reason: null }],
    sessions: names.map((name, i) => ({
      runtime: "tmux",
      instance: "tmux:1:2",
      id: `$${i}`,
      witness: 1_700_000_000 + i,
      name,
      attached: 0,
      space: null,
      metadataUnavailable: false,
      windows: [],
      paneDirectories: [],
      placement: { kind: "unassigned", reason: "Window 0 has no working directory" },
    })),
    skipped: 0,
    unassigned: null,
    new: 0,
    spaces: [],
    failure: null,
  };
}

describe("a failed scan keeps the last sessions", () => {
  it("shows the cause beside the sessions of the scan before, and clears it on success", async () => {
    const client = fake([null, "The host did not answer within 15 s"]);
    const store = new InventoryStore(client);
    await store.scan("web");
    expect(store.state("web").view?.sessions.map((s) => s.name)).toEqual(["build", "logs", "ops"]);
    expect(store.discovery("web")).toBeUndefined();

    await store.scan("web");
    expect(store.discovery("web")).toEqual({
      kind: "failed",
      message: "The host did not answer within 15 s",
    });
    expect(store.state("web").view?.sessions.map((s) => s.name)).toEqual(["build", "logs", "ops"]);
    expect(store.state("web").view?.scannedMs).not.toBeNull();

    // Retry runs the same scan and a good answer clears the cause.
    await store.scan("web");
    expect(store.discovery("web")).toBeUndefined();
  });

  it("keeps the last answer when the scan call itself does not answer", async () => {
    let calls = 0;
    const client: SessionInventoryClient = {
      get: () => Promise.resolve(view(0)),
      scan: () => {
        calls += 1;
        return calls === 2
          ? Promise.reject(new SessionCommandError({ code: "store_failed", message: "disk full" }))
          : Promise.resolve(view(5, ["build"]));
      },
    };
    const store = new InventoryStore(client);
    await store.scan("web");
    await store.scan("web");
    expect(store.state("web").view?.sessions.map((s) => s.name)).toEqual(["build"]);
    expect(store.discovery("web")).toEqual({ kind: "failed", message: "disk full" });
    await store.scan("web");
    expect(store.state("web").error).toBeUndefined();
  });

  it("asks the backend again when a scan was busy or the saved host changed under it", async () => {
    for (const code of ["busy", "cancelled"] as const) {
      let reads = 0;
      const client: SessionInventoryClient = {
        get: () => {
          reads += 1;
          return Promise.resolve(view(7, ["kept"]));
        },
        scan: () => Promise.reject(new SessionCommandError({ code, message: "x" })),
      };
      const store = new InventoryStore(client);
      // oxlint-disable-next-line no-await-in-loop -- one case settles before the next
      await store.scan("web");
      // oxlint-disable-next-line no-await-in-loop -- one case settles before the next
      await settle();
      expect(store.discovery("web")).toBeUndefined();
      expect(store.state("web").view?.sessions.map((s) => s.name)).toEqual(["kept"]);
      expect(reads).toBe(1);
    }
  });
});

describe("one scan per host", () => {
  it("joins a scan asked while one runs and shows Scanning meanwhile", async () => {
    let release: ((value: SessionInventoryView) => void) | undefined;
    let calls = 0;
    const client: SessionInventoryClient = {
      get: () => Promise.resolve(view(0)),
      scan: () => {
        calls += 1;
        return new Promise((resolve) => {
          release = resolve;
        });
      },
    };
    const store = new InventoryStore(client);
    const first = store.scan("web");
    const second = store.scan("web");
    expect(second).toBe(first);
    expect(calls).toBe(1);
    expect(store.discovery("web")).toEqual({ kind: "scanning" });
    release?.(view(9, ["a"]));
    await first;
    expect(store.discovery("web")).toBeUndefined();
    expect(store.state("web").scanning).toBe(false);
  });
});

describe("a scan runs after each connect", () => {
  it("scans when the link becomes usable, not while it stays usable, and again after a loss", async () => {
    const client = fake();
    const links = new Links();
    const store = new InventoryStore(client, links);
    store.sync(["web"]);
    for (const syncing of [false, true])
      links.emit("web", linkStatus({ kind: "connecting", syncing }));
    await settle();
    expect(client.scans).toEqual([]);

    links.emit("web", CONNECTED);
    await settle();
    expect(client.scans).toEqual(["web"]);
    // Staying connected, whatever the runtime check says, scans nothing.
    links.emit("web", STATE_UNAVAILABLE);
    links.emit("web", CONNECTED);
    await settle();
    expect(client.scans).toEqual(["web"]);

    links.emit(
      "web",
      linkStatus({ kind: "reconnecting", attempt: 1, retryAtMs: 5, reason: "x", class: "timeout" }),
    );
    links.emit("web", CONNECTED);
    await settle();
    expect(client.scans).toEqual(["web", "web"]);
    links.emit("web", linkStatus({ kind: "disabled" }));
    links.emit("web", { kind: "removed" });
    await settle();
    expect(client.scans).toHaveLength(2);
  });

  it("scans a host whose link is already usable when the tree first lists it", async () => {
    const client = fake();
    const links = new Links();
    links.emit("web", CONNECTED);
    const store = new InventoryStore(client, links);
    store.sync(["web"]);
    await settle();
    expect(client.scans).toEqual(["web"]);
    // Listing it again changes nothing.
    store.sync(["web"]);
    await settle();
    expect(client.scans).toEqual(["web"]);
  });

  it("stops following a host the tree drops and ignores what was still on its way", async () => {
    let release: ((value: SessionInventoryView) => void) | undefined;
    const client: SessionInventoryClient = {
      get: () => Promise.resolve(view(0)),
      scan: () =>
        new Promise((resolve) => {
          release = resolve;
        }),
    };
    const links = new Links();
    const store = new InventoryStore(client, links);
    store.sync(["web"]);
    links.emit("web", CONNECTED);
    await settle();
    expect(store.state("web").scanning).toBe(true);
    store.sync([]);
    expect(links.watchers.get("web")?.size).toBe(0);
    expect(store.state("web").view).toBeUndefined();
    release?.(view(5, ["late"]));
    await settle();
    expect(store.state("web").view).toBeUndefined();
    expect(store.getSnapshot().size).toBe(0);
  });

  it("notes the summary of a Rescan and not of a scan after connect", async () => {
    const notes: string[] = [];
    const store = new InventoryStore(fake(), undefined, (message) => notes.push(message));
    await store.scan("web");
    expect(notes).toEqual([]);
    await store.scan("web", { label: "web-1" });
    expect(notes).toEqual(["web-1: tmux 3.4, 3 sessions; 0 new, 3 unassigned"]);
  });
});

/** A client whose reads and scans are answered when the test says. */
class Gated implements SessionInventoryClient {
  readonly reads: ((v: SessionInventoryView) => void)[] = [];
  readonly scans: ((v: SessionInventoryView) => void)[] = [];
  get(): Promise<SessionInventoryView> {
    return new Promise((resolve) => this.reads.push(resolve));
  }
  scan(): Promise<SessionInventoryView> {
    return new Promise((resolve) => this.scans.push(resolve));
  }
}

it("reads the committed mapping after a pending scan and ignores an older cached answer", async () => {
  const client = new Gated();
  const store = new InventoryStore({
    get: () => client.get(),
    scan: () => client.scan(),
    setMapping: () => Promise.resolve(),
  });
  const before = listing(1, "$0");
  const after = listing(1, "$0");
  after.sessions[0]!.placement = { kind: "project", projectId: "chosen", confirmed: true };
  const oldRead = store.read("web");
  const scan = store.scan("web");
  const save = store.setMapping("web", { instance: "tmux:10:20", runtimeId: "$0" }, "chosen");
  client.scans.shift()?.(before);
  await scan;
  await settle();
  expect(client.reads).toHaveLength(2);
  client.reads[1]?.(after);
  await save;
  client.reads[0]?.(before);
  await oldRead;
  expect(store.state("web").view?.sessions[0]?.placement).toEqual(after.sessions[0]?.placement);
});

it("reports a committed mapping whose updated inventory could not be read", async () => {
  const store = new InventoryStore({
    get: () => Promise.reject(new Error("device busy")),
    scan: () => Promise.resolve(view(0)),
    setMapping: () => Promise.resolve(),
  });
  await expect(
    store.setMapping("web", { instance: "tmux:10:20", runtimeId: "$0" }, null),
  ).rejects.toThrow("The mapping changed, but the session inventory could not be refreshed");
});

type Step = "readStart" | "readEnd" | "scanStart" | "scanEnd";
const STEPS: readonly Step[] = ["readStart", "readEnd", "scanStart", "scanEnd"];

function orders(length: number): Step[][] {
  let all: Step[][] = [[]];
  let frontier: Step[][] = [[]];
  for (let i = 0; i < length; i++) {
    frontier = frontier.flatMap((order) => STEPS.map((step) => order.concat(step)));
    all = all.concat(frontier);
  }
  return all;
}

/** Lets every promise the store chained run, without a timer. */
async function flush(): Promise<void> {
  for (let i = 0; i < 20; i++) {
    // oxlint-disable-next-line no-await-in-loop -- each turn lets the chained promises run
    await Promise.resolve();
  }
}

interface PendingRead {
  readonly release: (v: SessionInventoryView) => void;
  /** The backend's number when the read started: what a late answer carries. */
  readonly started: number;
  /** A scan started or ended while the read was out. */
  overlapped: boolean;
}

describe("every order of reads and scans over one host", () => {
  it("never shows sessions older than a scan that ended", async () => {
    // The backend's truth is a number that grows when a scan ends. A read
    // answers with the number it had at its start (a stale answer that arrives
    // late); a scan answers with the new number. The tree must show the
    // largest number that any scan answered or any read that overlapped no scan
    // answered.
    let count = 0;
    for (const order of orders(6)) {
      count += 1;
      const client = new Gated();
      const store = new InventoryStore(client);
      const label = order.join(" > ");
      let truth = 0;
      let scanning = false;
      let expected = 0;
      const reads: PendingRead[] = [];
      for (const step of order) {
        if (step === "readStart") {
          void store.read("web");
          reads.push({
            release: client.reads[client.reads.length - 1]!,
            started: truth,
            // A read that starts inside a scan carries what the last scan left.
            overlapped: false,
          });
        } else if (step === "readEnd") {
          const next = reads.shift();
          if (!next) continue;
          next.release(view(next.started));
          // oxlint-disable-next-line no-await-in-loop -- the next step follows the settled one
          await flush();
          if (!next.overlapped) expected = Math.max(expected, next.started);
        } else if (step === "scanStart") {
          if (scanning) continue;
          scanning = true;
          for (const read of reads) read.overlapped = true;
          void store.scan("web");
        } else {
          if (!scanning) continue;
          scanning = false;
          truth += 1;
          for (const read of reads) read.overlapped = true;
          client.scans[client.scans.length - 1]!(view(truth));
          // oxlint-disable-next-line no-await-in-loop -- the next step follows the settled one
          await flush();
          expected = Math.max(expected, truth);
        }
        expect({
          order: label,
          shown: store.state("web").view?.scannedMs ?? 0,
          scanning: store.state("web").scanning,
        }).toEqual({ order: label, shown: expected, scanning });
      }
    }
    expect(count).toBe(1 + 4 + 16 + 64 + 256 + 1024 + 4096);
  }, 60_000);
});

describe("what the tree says", () => {
  it("names a usable link", () => {
    expect(linkIsUp(CONNECTED)).toBe(true);
    expect(linkIsUp(STATE_UNAVAILABLE)).toBe(true);
    expect(linkIsUp(linkStatus({ kind: "connecting", syncing: false }))).toBe(false);
    expect(linkIsUp(undefined)).toBe(false);
  });

  it("gives Rescan sessions a reason for every state it cannot run in", () => {
    const states: LinkView[] = [
      linkStatus({ kind: "connecting", syncing: false }),
      linkStatus({ kind: "connecting", syncing: true }),
      linkStatus({ kind: "reconnecting", attempt: 1, retryAtMs: 0, reason: "x", class: "timeout" }),
      linkStatus({ kind: "needsAttention", reason: "x", retryAtMs: null, class: "hostKey" }),
      linkStatus({ kind: "unreachable", sinceMs: 0, reason: "x", class: "networkOrDns" }),
      linkStatus({ kind: "disabled" }),
      { kind: "removed" },
    ];
    const reasons = states.map((link) => rescanReason(link, false));
    expect(reasons.every((reason) => typeof reason === "string" && reason.length > 0)).toBe(true);
    expect(new Set(reasons).size).toBeGreaterThan(5);
    expect(rescanReason(undefined, false)).toBe("Connect to this host first");
    expect(rescanReason(CONNECTED, false)).toBeUndefined();
    expect(rescanReason(STATE_UNAVAILABLE, false)).toBeUndefined();
    // A running scan wins over a usable link.
    expect(rescanReason(CONNECTED, true)).toBe("A scan of this host is already running");
  });

  it("writes the summary the way the reference does", () => {
    const base = view(1, ["a", "b"]);
    expect(scanSummary("web-1", { ...base, new: 1, unassigned: 2 })).toBe(
      "web-1: tmux 3.4, 2 sessions; 1 new, 2 unassigned",
    );
    expect(scanSummary("web-1", { ...base, sessions: [], runtimes: [] })).toBe(
      "web-1: no tmux, 0 sessions; 0 new",
    );
    expect(
      scanSummary("web-1", {
        ...base,
        sessions: base.sessions.slice(0, 1),
        runtimes: [{ kind: "tmux", state: "notRunning", version: "3.4", reason: null }],
        unassigned: 0,
      }),
    ).toBe("web-1: tmux 3.4 (no server), 1 session; 0 new, 0 unassigned");
    // A Herdr core that needs an update, or whose read failed, says why: it
    // never reads as an empty running core.
    expect(
      scanSummary("web-1", {
        ...base,
        sessions: [],
        runtimes: [
          { kind: "tmux", state: "running", version: "3.4", reason: null },
          { kind: "herdr", state: "needsUpdate", version: "0.1.20", reason: "range" },
        ],
      }),
    ).toBe("web-1: tmux 3.4, herdr 0.1.20 (needs an update: range), 0 sessions; 0 new");
    expect(
      scanSummary("web-1", {
        ...base,
        sessions: [],
        runtimes: [{ kind: "herdr", state: "unconfirmed", version: "0.1.22", reason: "failed" }],
      }),
    ).toBe("web-1: herdr 0.1.22 (not confirmed: failed), 0 sessions; 0 new");
    expect(FAKE_SESSIONS).toHaveLength(3);
  });
});

/** A client whose scans answer the next view in the list. */
function scripted(...views: SessionInventoryView[]): SessionInventoryClient {
  let at = 0;
  return {
    get: () => Promise.resolve(view(0)),
    scan: () => Promise.resolve(views[Math.min(at++, views.length - 1)] ?? view(0)),
  };
}
const key = (i: number) => sessionKey("web", "tmux:1:2", `$${i}`);

/** Scan answers over `base` and 100 sessions no earlier scan listed, `rounds` times. */
function churn(rounds: number): SessionInventoryView[] {
  return Array.from({ length: rounds }, (_unused, round) =>
    listing(10 + round, "b", ...Array.from({ length: 100 }, (_also, i) => `n${round}-${i}`)),
  );
}

const NOTHING = () => {};

describe("sessions that left the host", () => {
  it("calls a session lost once a good scan listed it and the next good scan does not", async () => {
    const store = new InventoryStore(
      scripted(view(1, ["a", "b"]), view(2, ["a"]), view(3, ["a", "b"])),
    );
    await store.scan("web");
    expect(lostSessions(store.state("web"))).toEqual(new Set());
    await store.scan("web");
    expect(lostSessions(store.state("web"))).toEqual(new Set([key(1)]));
    // It is back (the same key): not lost any more.
    await store.scan("web");
    expect(lostSessions(store.state("web"))).toEqual(new Set());
  });

  it("calls none lost before a good scan has read the host, and never a session it never listed", async () => {
    const store = new InventoryStore(scripted(view(1, ["a"])));
    expect(lostSessions(store.state("web"))).toEqual(new Set());
    await store.scan("web");
    expect(lostSessions(store.state("web"))).toEqual(new Set());
    expect(store.state("web").seen).toEqual(new Set([key(0)]));
  });

  it("keeps the sessions as they were and calls none lost while the last scan failed", async () => {
    const failed = { ...view(2, []), failure: { message: "The host did not answer", atMs: 3 } };
    const store = new InventoryStore(scripted(view(1, ["a", "b"]), failed));
    await store.scan("web");
    await store.scan("web");
    expect(store.discovery("web")).toEqual({ kind: "failed", message: "The host did not answer" });
    expect(lostSessions(store.state("web"))).toEqual(new Set());
  });

  it("calls none lost while a scan runs, since the sessions shown are the last known", async () => {
    let release: () => void = NOTHING;
    const gate = new Promise<void>((resolve) => (release = resolve));
    let n = 0;
    const store = new InventoryStore({
      get: () => Promise.resolve(view(0)),
      scan: () =>
        n++ === 0 ? Promise.resolve(view(1, ["a", "b"])) : gate.then(() => view(2, ["a"])),
    });
    await store.scan("web");
    const pending = store.scan("web");
    expect(lostSessions(store.state("web"))).toEqual(new Set());
    release();
    await pending;
    expect(lostSessions(store.state("web"))).toEqual(new Set([key(1)]));
  });

  it("keeps every key of the last good scan and drops the oldest of the others beyond SEEN_MAX", async () => {
    const names = Array.from({ length: SEEN_MAX + 5 }, (_, i) => `s${i}`);
    const store = new InventoryStore(scripted(view(1, names), listing(2, "fresh")));
    await store.scan("web");
    // A scan that listed more than the history holds loses none of them.
    expect(store.state("web").seen.size).toBe(SEEN_MAX + 5);
    // The next scan lists one: the history is cut to SEEN_MAX, the oldest first.
    await store.scan("web");
    const seen = store.state("web").seen;
    expect(seen.size).toBe(SEEN_MAX);
    expect(seen.has(sessionKey("web", "tmux:1:2", "fresh"))).toBe(true);
    expect(seen.has(key(0))).toBe(false);
    expect(seen.has(key(SEEN_MAX + 4))).toBe(true);
  });

  it("keeps an open tab's session lost through 3000 later keys, and forgets it once the tab closed", async () => {
    const tab = sessionKey("web", "tmux:1:2", "a");
    const store = new InventoryStore(scripted(listing(1, "a", "b"), listing(2, "b"), ...churn(31)));
    store.pin(new Set([tab]));
    await store.scan("web");
    await store.scan("web");
    expect(lostSessions(store.state("web"))).toEqual(new Set([tab]));
    for (let round = 0; round < 30; round++) {
      // oxlint-disable-next-line no-await-in-loop -- each scan is one event
      await store.scan("web");
      const seen = store.state("web").seen;
      expect(lostSessions(store.state("web")).has(tab)).toBe(true);
      // The memory is bounded: the history, the pinned key and the last scan.
      expect(seen.size).toBeLessThanOrEqual(SEEN_MAX + 1 + 101);
    }
    // The tab closes: its key is the oldest and nothing holds it, so the next
    // scan forgets it.
    store.pin(new Set());
    await store.scan("web");
    expect(store.state("web").seen.has(tab)).toBe(false);
    expect(lostSessions(store.state("web")).has(tab)).toBe(false);
  });

  it("forgets a lost key beyond the history when no tab holds it, which is why a tab pins it", async () => {
    const tab = sessionKey("web", "tmux:1:2", "a");
    const store = new InventoryStore(scripted(listing(1, "a", "b"), listing(2, "b"), ...churn(12)));
    await store.scan("web");
    await store.scan("web");
    expect(lostSessions(store.state("web")).has(tab)).toBe(true);
    for (let round = 0; round < 12; round++) {
      // oxlint-disable-next-line no-await-in-loop -- one scan after another
      await store.scan("web");
    }
    expect(lostSessions(store.state("web")).has(tab)).toBe(false);
  });

  it("does not make a pinned key seen: a session no scan listed is never lost", async () => {
    const store = new InventoryStore(scripted(listing(1, "b")));
    store.pin(new Set([sessionKey("web", "tmux:1:2", "ghost")]));
    await store.scan("web");
    expect(lostSessions(store.state("web"))).toEqual(new Set());
    expect(store.state("web").seen.has(sessionKey("web", "tmux:1:2", "ghost"))).toBe(false);
  });

  it("forgets what a host that left the tree had listed", async () => {
    const store = new InventoryStore(scripted(view(1, ["a"])));
    await store.scan("web");
    store.sync(["web"]);
    store.sync([]);
    expect(store.state("web").seen.size).toBe(0);
  });
});

it("shares the connection's session scan and Core layout across restored projects and revisits", async () => {
  const links = new Links();
  let scans = 0;
  let listings = 0;
  const client = {
    get: async () => listing(0),
    scan: async () => listing(++scans),
    herdrSpaceIds: async () => {
      listings++;
      return ["mod-only"];
    },
  };
  const store = new InventoryStore(client, links);
  store.sync(["h"]);
  links.emit("h", CONNECTED);
  await Promise.all([store.checkRestoredSpaces("h"), store.checkRestoredSpaces("h")]);
  expect(store.inventoryForMissingSpace("h", "mod-only")).toBeUndefined();
  expect(store.inventoryForMissingSpace("h", "first")?.scannedMs).toBe(1);
  await store.checkRestoredSpaces("h");
  expect(store.inventoryForMissingSpace("h", "second")?.scannedMs).toBe(1);
  expect([scans, listings]).toEqual([1, 1]);
});

it("drops a late desktop reply after disconnect and invalidates the last confirmed absence on a failed scan", async () => {
  const links = new Links();
  let finish!: (spaces: string[]) => void;
  let failed = false;
  const client = {
    get: async () => listing(0),
    scan: async () => {
      if (failed) throw new Error("offline");
      return listing(1);
    },
    herdrSpaceIds: async () =>
      new Promise<string[]>((resolve) => {
        finish = resolve;
      }),
  };
  const store = new InventoryStore(client, links);
  store.sync(["h"]);
  links.emit("h", CONNECTED);
  const first = store.checkRestoredSpaces("h");
  await settle();
  links.emit("h", linkStatus({ kind: "disabled" }));
  finish([]);
  await first;
  expect(store.inventoryForMissingSpace("h", "s1")).toBeUndefined();
  links.emit("h", CONNECTED);
  const next = store.checkRestoredSpaces("h");
  await settle();
  finish([]);
  await next;
  expect(store.inventoryForMissingSpace("h", "s1")?.scannedMs).toBe(1);
  failed = true;
  await store.scan("h");
  await store.checkRestoredSpaces("h");
  expect(store.inventoryForMissingSpace("h", "s1")).toBeUndefined();
});
