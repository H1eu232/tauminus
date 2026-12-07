// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

// What the host tree knows of each saved host's sessions: the last answer of
// the backend, whether a scan is running, and why the last one failed (spec
// 6.1, ADR 0044). The backend owns the data. This store only asks, keeps the
// last answer and shows it.
//
// Rules, tested in inventory-store.test.ts including every order of reads and
// scans over one host:
//
//   1. A failed scan keeps the sessions of the last good one. The backend
//      sends both, and a scan call that did not answer at all leaves the last
//      answer as it was and only adds its cause.
//   2. One scan per host at a time: a scan asked while one runs joins it.
//   3. A scan runs after each connect: the link going from not usable to
//      usable (connection `connected`, whatever the runtime check says, so
//      also when SSH is up and only the host state is missing). Staying usable runs nothing, and a link that
//      goes down and up again runs one more. Nothing else starts a scan but
//      Rescan and Retry.
//   4. A read (`get`) during which a scan started or ended is dropped, since
//      the backend may have answered it before that scan's result was kept.
//      So the sessions shown never go back to an older scan.
//   5. An answer for a host the tree no longer lists is dropped.
//
// Cost: every operation is O(1) in the number of hosts. A link change costs
// one map lookup, and one scan call when rule 3 says so.

import {
  type HostLinkClient,
  type LinkView,
  type SessionKeyView,
  type SessionInventoryClient,
  type SessionInventoryView,
  SessionCommandError,
} from "@/ipc/index.ts";

import { connectionOf } from "./host-status.ts";

export interface HostInventory {
  readonly scanning: boolean;
  /** Timestamp of a successful scan on this link. A cached read cannot establish absence. */
  readonly confirmedScanMs?: number | undefined;
  /** The last answer of the backend; kept when a scan fails. */
  readonly view: SessionInventoryView | undefined;
  /** Why a scan call did not answer at all; a failed scan is in `view.failure`. */
  readonly error: string | undefined;
  /**
   * The keys of the sessions a good scan has listed: the ones it listed last,
   * the ones an open tab holds (`pin`) and the newest of the ones that left
   * since, so at most [`SEEN_MAX`] plus the keys of the last scan and the
   * pinned ones. A session that was listed once and is not in the last good
   * scan is lost (rule 6).
   */
  readonly seen: ReadonlySet<string>;
}

const NONE: HostInventory = {
  scanning: false,
  view: undefined,
  error: undefined,
  seen: new Set(),
};

/**
 * Most session keys a host remembers having seen, not counting the keys of its
 * last good scan and the keys an open tab holds: those are never forgotten.
 */
export const SEEN_MAX = 1024;

/**
 * The key of a session on a host: the host, the server instance and the
 * session's id, never its name. It is the key the runtime tabs use for the
 * same session, so a tab and a row tell their session apart the same way.
 */
export function sessionKey(host: string, instance: string, id: string): string {
  return `${host}\u0000${instance}\u0000${id}`;
}

/**
 * What `seen` holds after `view`: only a scan that read the host teaches it.
 * The history is cut at `max` by dropping the oldest keys, but never a key
 * the scan just listed or one a tab holds (`pinned`): a tab's session that
 * left the host stays lost however many scans follow. O(seen).
 */
function seenAfter(
  before: ReadonlySet<string>,
  host: string,
  view: SessionInventoryView,
  pinned: ReadonlySet<string>,
  max: number,
): ReadonlySet<string> {
  if (view.failure !== null || view.scannedMs === null) return before;
  const next = new Set(before);
  const live = new Set<string>();
  for (const session of view.sessions) {
    const key = sessionKey(host, session.instance, session.id);
    live.add(key);
    // Listed again: it moves to the newest end.
    next.delete(key);
    next.add(key);
  }
  for (const oldest of next) {
    if (next.size <= max) break;
    if (!live.has(oldest) && !pinned.has(oldest)) next.delete(oldest);
  }
  return next;
}

/**
 * The sessions of `state` that a good scan listed and the last good scan no
 * longer does. Empty while a scan runs or when the last one failed: the
 * sessions shown are then the last known, and none is called lost on a scan
 * that did not read the host. O(seen).
 */
export function lostSessions(state: HostInventory): ReadonlySet<string> {
  const view = state.view;
  if (!view || state.scanning || view.failure !== null || view.scannedMs === null) return new Set();
  return lostIn(state.seen, view);
}

const lostIn = (seen: ReadonlySet<string>, view: SessionInventoryView): ReadonlySet<string> => {
  const present = new Set(view.sessions.map((s) => `${s.instance}\u0000${s.id}`));
  const lost = new Set<string>();
  for (const key of seen) {
    const [, instance = "", id = ""] = key.split("\u0000");
    if (!present.has(`${instance}\u0000${id}`)) lost.add(key);
  }
  return lost;
};

/** What the host row says about its discovery, if anything. */
export type Discovery =
  | { readonly kind: "scanning" }
  | { readonly kind: "failed"; readonly message: string };

export type InventorySnapshot = ReadonlyMap<string, HostInventory>;

/** What a host row says about its sessions in `snapshot`. O(1). */
export function discoveryOf(snapshot: InventorySnapshot, host: string): Discovery | undefined {
  const state = snapshot.get(host) ?? NONE;
  if (state.scanning) return { kind: "scanning" };
  const message = state.error ?? state.view?.failure?.message;
  return message === undefined ? undefined : { kind: "failed", message };
}

/** A link on which a scan can run: SSH is up, whatever its runtime check says. */
export function linkIsUp(link: LinkView | undefined): boolean {
  return connectionOf(link)?.kind === "connected";
}

/**
 * The link state a scan is confirmed on: the connection kind, with Connected
 * split by whether the host state read. A scan made before the state became
 * unreadable is not confirmed after it, and the reverse.
 */
function linkStateOf(link: LinkView): string {
  if (link.kind === "removed") return "removed";
  const { connection, freshness, runtime } = link;
  return connection.kind === "connected" &&
    freshness.kind !== "live" &&
    runtime.kind === "checkFailed"
    ? "stateUnavailable"
    : connection.kind;
}

/** Why Rescan sessions is off, or `undefined` when it can run. */
export function rescanReason(link: LinkView | undefined, scanning: boolean): string | undefined {
  if (scanning) return "A scan of this host is already running";
  if (link?.kind === "removed") return "This saved host was removed";
  const connection = connectionOf(link);
  switch (connection?.kind) {
    case "connected":
      return undefined;
    case "connecting":
      return connection.syncing ? "The host state is being read" : "The host is connecting";
    case "reconnecting":
      return "The host is reconnecting";
    case "disabled":
      return "This host is disabled";
    default:
      return "Connect to this host first";
  }
}

/**
 * What a runtime's state adds after its name and version. A core that needs
 * an update or a read that failed says why, so neither reads as an empty
 * running runtime.
 */
function runtimeNote(runtime: SessionInventoryView["runtimes"][number]): string {
  switch (runtime.state) {
    case "notRunning":
      return " (no server)";
    case "needsUpdate":
      return ` (needs an update: ${runtime.reason ?? "outside the supported range"})`;
    case "unconfirmed":
      return ` (not confirmed: ${runtime.reason ?? "its last read failed"})`;
    default:
      return "";
  }
}

/** The line a Rescan leaves in the notices: runtimes, sessions, new and unassigned. */
export function scanSummary(label: string, view: SessionInventoryView): string {
  const runtimes = view.runtimes
    .filter((r) => r.state !== "absent")
    .map((r) => `${r.kind} ${r.version ?? ""}`.trim() + runtimeNote(r));
  const count = view.sessions.length;
  const sessions = `${count} session${count === 1 ? "" : "s"}`;
  const unassigned = view.unassigned === null ? "" : `, ${view.unassigned} unassigned`;
  return `${label}: ${runtimes.join(", ") || "no tmux"}, ${sessions}; ${view.new} new${unassigned}`;
}

interface Watch {
  unsubscribe: () => void;
  up: boolean;
}

export class InventoryStore {
  readonly #client: SessionInventoryClient;
  readonly #links: HostLinkClient | undefined;
  readonly #notify: ((message: string) => void) | undefined;
  readonly #listeners = new Set<() => void>();
  #state: InventorySnapshot = new Map();
  readonly #flights = new Map<string, Promise<void>>();
  readonly #flightGeneration = new Map<string, number | undefined>();
  // A restore reads each host once, even if several projects refer to that desktop.
  readonly #spaceChecks = new Map<string, { names?: Set<string> }>();
  readonly #attempted = new Set<string>();
  /** Each host's link state (`linkStateOf`), and how often it changed. */
  readonly #linkStates = new Map<string, { kind: string; generation: number }>();
  /** Counts the starts and ends of scans per host: rule 4. */
  readonly #activity = new Map<string, number>();
  /** Counts the times a host left the tree: rule 5. */
  readonly #epoch = new Map<string, number>();
  readonly #watch = new Map<string, Watch>();
  readonly #seenMax: number;
  /** The keys of the sessions open as tabs: never dropped from `seen`. */
  #pinned: ReadonlySet<string> = new Set();

  constructor(
    client: SessionInventoryClient,
    links?: HostLinkClient,
    notify?: (message: string) => void,
    options: { readonly seenMax?: number } = {},
  ) {
    this.#client = client;
    this.#links = links;
    this.#notify = notify;
    this.#seenMax = options.seenMax ?? SEEN_MAX;
  }

  /**
   * Tells the store which sessions are open as tabs, by key (`sessionKey`):
   * the history never forgets them, so a tab whose session left the host
   * stays lost through any number of later scans. The owner calls it whenever
   * its open keys change; the set replaces the last one, so a key whose tab
   * closed can be forgotten again at the next scan. O(1).
   */
  pin(keys: ReadonlySet<string>): void {
    this.#pinned = keys;
  }

  readonly subscribe = (listener: () => void): (() => void) => {
    this.#listeners.add(listener);
    return () => {
      this.#listeners.delete(listener);
    };
  };

  readonly getSnapshot = (): InventorySnapshot => this.#state;

  state(host: string): HostInventory {
    return this.#state.get(host) ?? NONE;
  }

  /** What the host row says about its sessions: a scan running, or why the last failed. */
  discovery(host: string): Discovery | undefined {
    return discoveryOf(this.#state, host);
  }

  /**
   * Follows these hosts: reads what the backend kept for each new one, scans
   * after each connect, and forgets the ones no longer listed. O(H) per call.
   */
  sync(hosts: readonly string[]): void {
    const wanted = new Set(hosts);
    for (const [host, watch] of this.#watch) {
      if (wanted.has(host)) continue;
      watch.unsubscribe();
      this.#watch.delete(host);
      this.#forget(host);
    }
    for (const host of hosts) {
      if (this.#watch.has(host)) continue;
      const watch: Watch = { unsubscribe: () => {}, up: false };
      this.#watch.set(host, watch);
      void this.read(host);
      if (!this.#links) continue;
      // The link may answer at once, before `watch` holds its unsubscribe.
      watch.unsubscribe = this.#links.subscribe(
        host,
        (link) => this.#onLink(host, watch, link),
        () => {},
      );
    }
  }

  /** Stops following every host. */
  dispose(): void {
    this.sync([]);
  }

  #onLink(host: string, watch: Watch, link: LinkView): void {
    if (this.#watch.get(host) !== watch) return;
    const up = linkIsUp(link);
    const was = watch.up;
    watch.up = up;

    const before = this.#linkStates.get(host);
    const kind = linkStateOf(link);
    if (before?.kind === kind) return;
    this.#linkStates.set(host, { kind, generation: (before?.generation ?? 0) + 1 });
    if (before) {
      if (linkIsUp(link)) this.#attempted.delete(host);
      this.#spaceChecks.delete(host);
      this.#update(host, { confirmedScanMs: undefined });
    }
    if (up && !was) void this.scan(host);
  }

  #forget(host: string): void {
    this.#epoch.set(host, (this.#epoch.get(host) ?? 0) + 1);
    this.#activity.set(host, (this.#activity.get(host) ?? 0) + 1);
    this.#flights.delete(host);
    this.#spaceChecks.delete(host);
    this.#attempted.delete(host);
    this.#flightGeneration.delete(host);
    this.#linkStates.delete(host);
    const next = new Map(this.#state);
    next.delete(host);
    this.#set(next);
  }

  #set(next: InventorySnapshot): void {
    this.#state = next;
    for (const listener of this.#listeners) listener();
  }

  #update(host: string, change: Partial<Omit<HostInventory, "seen">>): void {
    const next = new Map(this.#state);
    const before = this.state(host);
    const seen = change.view
      ? seenAfter(before.seen, host, change.view, this.#pinned, this.#seenMax)
      : before.seen;
    next.set(host, { ...before, ...change, seen });
    this.#set(next);
  }

  #bump(host: string): number {
    const count = (this.#activity.get(host) ?? 0) + 1;
    this.#activity.set(host, count);
    return count;
  }

  /** Re-place the cached inventory locally, including after an overlapping scan. */
  async setMapping(host: string, key: SessionKeyView, project: string | null): Promise<void> {
    if (!this.#client.setMapping) throw new Error("Session mappings are unavailable");
    const epoch = this.#epoch.get(host) ?? 0;
    await this.#client.setMapping(host, key, project);
    await this.#flights.get(host);
    if ((this.#epoch.get(host) ?? 0) !== epoch) return;
    this.#bump(host);
    try {
      await this.#read(host);
    } catch (cause) {
      throw new Error("The mapping changed, but the session inventory could not be refreshed", {
        cause,
      });
    }
  }

  /** Reads what the backend kept, without asking the host. Rule 4 decides if it shows. */
  read(host: string): Promise<void> {
    return this.#read(host).catch(() => {});
  }

  async #read(host: string): Promise<void> {
    const epoch = this.#epoch.get(host) ?? 0;
    const activity = this.#activity.get(host) ?? 0;
    const view = await this.#client.get(host);
    if ((this.#epoch.get(host) ?? 0) !== epoch) return;
    if ((this.#activity.get(host) ?? 0) !== activity) return;
    this.#update(host, { view: { ...view, new: 0 } });
  }

  /** An idle restore may need the host's first inventory. A connect or an
   * existing scan supplies it otherwise. The separate desktop read never scans sessions. */
  async checkRestoredSpaces(host: string): Promise<void> {
    if (!this.#client.herdrSpaceIds || this.#spaceChecks.has(host)) return;
    const scanning = this.#attempted.has(host) ? this.#flights.get(host) : this.scan(host);
    const check: { names?: Set<string> } = {};
    this.#spaceChecks.set(host, check);
    await scanning;
    if (this.#spaceChecks.get(host) !== check || !this.#confirmed(host)) return;
    const spaces = await this.#client.herdrSpaceIds(host).catch(() => null);
    if (this.#spaceChecks.get(host) !== check || !spaces || !this.#confirmed(host)) return;
    check.names = new Set(spaces);
    this.#update(host, {});
  }

  #confirmed(host: string): boolean {
    const state = this.state(host);
    return (
      !state.scanning &&
      !state.error &&
      !!state.view &&
      !state.view.failure &&
      state.confirmedScanMs !== undefined &&
      state.confirmedScanMs === state.view.scannedMs
    );
  }

  inventoryForMissingSpace(host: string, space: string): SessionInventoryView | undefined {
    const names = this.#spaceChecks.get(host)?.names;
    return names && !names.has(space) && this.#confirmed(host) ? this.state(host).view : undefined;
  }

  /**
   * Asks the host for its sessions. A scan already running is joined. With
   * `announce` the result is noted in the notices under `label`.
   */
  scan(host: string, announce?: { readonly label: string }): Promise<void> {
    const generation = this.#linkStates.get(host)?.generation;
    const running = this.#flights.get(host);
    if (running) {
      if (this.#flightGeneration.get(host) === generation) return running;
      // A reconnect can race the tail of the previous connection's scan.
      return running.then(() => {
        if (this.#linkStates.get(host)?.generation === generation) return this.scan(host, announce);
        return undefined;
      });
    }
    this.#flightGeneration.set(host, generation);
    this.#attempted.add(host);
    this.#spaceChecks.delete(host);
    const epoch = this.#epoch.get(host) ?? 0;
    this.#bump(host);
    this.#update(host, { scanning: true, error: undefined, confirmedScanMs: undefined });
    const flight = this.#client.scan(host).then(
      (view) => this.#finish(host, epoch, { view }, announce, generation),
      (error: unknown) => this.#fail(host, epoch, error),
    );
    this.#flights.set(host, flight);
    return flight;
  }

  #finish(
    host: string,
    epoch: number,
    answer: { view: SessionInventoryView },
    announce: { readonly label: string } | undefined,
    generation: number | undefined,
  ): void {
    if ((this.#epoch.get(host) ?? 0) !== epoch) return;
    this.#flights.delete(host);
    this.#bump(host);
    const link = this.#linkStates.get(host);
    const sameLink =
      !this.#links ||
      (link?.generation === generation &&
        (link?.kind === "connected" ||
          link?.kind === "stateUnavailable" ||
          link?.kind === "connecting"));
    this.#update(host, {
      scanning: false,
      view: answer.view,
      error: undefined,
      confirmedScanMs:
        sameLink && !answer.view.failure ? (answer.view.scannedMs ?? undefined) : undefined,
    });
    if (announce && !answer.view.failure) {
      this.#notify?.(scanSummary(announce.label, answer.view));
    }
  }

  #fail(host: string, epoch: number, error: unknown): void {
    if ((this.#epoch.get(host) ?? 0) !== epoch) return;
    this.#flights.delete(host);
    this.#bump(host);
    const code = error instanceof SessionCommandError ? error.code : undefined;
    // Busy: a scan runs elsewhere. Cancelled: the saved host changed under the
    // scan and the backend kept nothing. Either way the backend knows best.
    if (code === "busy" || code === "cancelled") {
      this.#update(host, { scanning: false, error: undefined });
      void this.read(host);
      return;
    }
    const message = error instanceof Error ? error.message : "";
    this.#update(host, {
      scanning: false,
      error: message === "" ? "The scan could not run" : message,
    });
  }
}
