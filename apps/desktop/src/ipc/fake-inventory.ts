// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

// An in-memory session inventory for the e2e build and the unit tests. It
// keeps the rules of the backend that the view depends on: a failed scan
// answers with its fixed message beside the sessions of the last good scan,
// one scan runs per host at a time, and a scan never creates a project.

import type { SessionInventoryView, SessionKeyView } from "./bindings.ts";
import type { SessionInventoryClient } from "./inventory.ts";
import { SessionCommandError } from "./sessions.ts";

export interface LiveRuntimeInventory {
  readonly running: boolean;
  readonly sessions: SessionInventoryView["sessions"];
}

let liveInventory: ((hostId: string) => LiveRuntimeInventory) | undefined;

/** Connects `fake-runtime.ts` so fake scans reflect live ended/detached sessions without an import cycle. */
export function registerFakeRuntimeInventory(
  provider: (hostId: string) => LiveRuntimeInventory,
): void {
  liveInventory = provider;
}

/** What an e2e test sets on `window.tauminusInventory` before the page loads. */
export interface FakeInventoryScript {
  /** Milliseconds a scan takes; the tree shows Scanning sessions meanwhile. */
  delayMs?: number;
  /** One entry per scan, in order: a message makes that scan fail with it, null lets it succeed. */
  fail?: (string | null)[];
}

declare global {
  /** Set by a test's init script before the app loads. */
  var tauminusInventory: FakeInventoryScript | undefined;
}

/** Where the fake puts each session: no project takes it, as with a host that has none. */
export const OUTSIDE: SessionInventoryView["sessions"][number]["placement"] = {
  kind: "unassigned",
  reason: "Window 0 is outside every project",
};

export const FAKE_SESSIONS: SessionInventoryView["sessions"] = [
  {
    runtime: "tmux",
    instance: "tmux:4242:1700000000",
    id: "$0",
    witness: 1_700_000_100,
    name: "build",
    attached: 0,
    paneDirectories: [
      { id: "%1", startDir: "/srv/demo", currentDir: "/srv/demo/src" },
      { id: "%2", startDir: "/srv/demo", currentDir: "/srv/demo" },
    ],
    windows: [
      {
        index: 0,
        id: 0,
        name: "editor",
        panes: 1,
        startDir: "/srv/demo",
        currentDir: "/srv/demo/src",
      },
      { index: 1, id: 1, name: "shell", panes: 1, startDir: "/srv/demo", currentDir: "/srv/demo" },
    ],
    placement: OUTSIDE,
    space: null,
    metadataUnavailable: false,
  },
  {
    runtime: "tmux",
    instance: "tmux:4242:1700000000",
    id: "$1",
    witness: 1_700_000_101,
    name: "logs",
    attached: 1,
    paneDirectories: [],
    windows: [
      { index: 0, id: 0, name: "tail", panes: 2, startDir: "/var/log", currentDir: "/var/log" },
    ],
    placement: OUTSIDE,
    space: null,
    metadataUnavailable: false,
  },
  {
    runtime: "tmux",
    instance: "tmux:4242:1700000000",
    id: "$2",
    witness: 1_700_000_102,
    name: "ops",
    attached: 0,
    paneDirectories: [],
    // Six windows: more than fit as panes, so the tab shows a window bar.
    windows: ["editor", "shell", "logs", "build", "db", "notes"].map((name, index) => ({
      index,
      id: index,
      name,
      panes: 1,
      startDir: "/srv/ops",
      currentDir: "/srv/ops",
    })),
    placement: OUTSIDE,
    space: null,
    metadataUnavailable: false,
  },
];

function empty(): SessionInventoryView {
  return {
    scanning: false,
    scannedMs: null,
    runtimes: [],
    sessions: [],
    skipped: 0,
    unassigned: null,
    new: 0,
    spaces: [],
    failure: null,
  };
}

/** Device-local confirmed choices over a scripted inventory's automatic placements. */
export class FakeSessionMappings {
  readonly #confirmed = new Map<string, string>();

  set(host: string, key: SessionKeyView, project: string | null): void {
    const id = JSON.stringify([host, key.instance, key.runtimeId]);
    if (project === null) this.#confirmed.delete(id);
    else this.#confirmed.set(id, project);
  }

  place(host: string, view: SessionInventoryView): SessionInventoryView {
    const sessions = view.sessions.map((session) => {
      const projectId = this.#confirmed.get(JSON.stringify([host, session.instance, session.id]));
      return projectId === undefined
        ? session
        : {
            ...session,
            placement: { kind: "project" as const, projectId, confirmed: true },
          };
    });
    return {
      ...view,
      sessions,
      unassigned:
        view.unassigned === null
          ? null
          : sessions.filter((s) => s.placement.kind === "unassigned").length,
    };
  }
}

export class FakeSessionInventory implements SessionInventoryClient {
  #mappings = new FakeSessionMappings();
  readonly #views = new Map<string, SessionInventoryView>();
  readonly #running = new Map<string, Promise<SessionInventoryView>>();
  /** Every scan asked of the host, in order. */
  readonly scans: string[] = [];
  now = 1_700_000_000_000;
  script: () => FakeInventoryScript | undefined = () => undefined;
  #attempts = 0;

  reset(): void {
    this.#mappings = new FakeSessionMappings();
    this.#views.clear();
    this.#running.clear();
    this.scans.length = 0;
    this.#attempts = 0;
  }

  async setMapping(host: string, key: SessionKeyView, project: string | null): Promise<void> {
    this.#mappings.set(host, key, project);
  }

  get(hostId: string): Promise<SessionInventoryView> {
    const view = this.#views.get(hostId) ?? empty();
    return Promise.resolve(
      this.#mappings.place(hostId, { ...view, scanning: this.#running.has(hostId) }),
    );
  }

  scan(hostId: string): Promise<SessionInventoryView> {
    if (this.#running.has(hostId)) {
      return Promise.reject(
        new SessionCommandError({
          code: "busy",
          message: "a scan of this host is already running",
        }),
      );
    }
    this.scans.push(hostId);
    const script = this.script();
    const attempt = this.#attempts++;
    const run = new Promise<SessionInventoryView>((resolve) => {
      setTimeout(() => {
        this.#running.delete(hostId);
        this.now += 1000;
        const before = this.#views.get(hostId) ?? empty();
        const message = script?.fail?.[attempt] ?? null;
        let next: SessionInventoryView;
        if (message === null) {
          const { running, sessions } = liveInventory
            ? liveInventory(hostId)
            : {
                running: true,
                sessions: structuredClone(FAKE_SESSIONS),
              };
          const beforeIds = new Set(before.sessions.map((s) => s.id));
          next = {
            ...before,
            scannedMs: this.now,
            runtimes: [
              {
                kind: "tmux",
                state: running ? "running" : "notRunning",
                version: "3.4",
                reason: null,
              },
            ],
            sessions,
            new:
              before.scannedMs === null
                ? sessions.length
                : sessions.filter((s) => !beforeIds.has(s.id)).length,
            unassigned: sessions.filter((session) => session.placement.kind === "unassigned")
              .length,
            failure: null,
          };
        } else {
          next = { ...before, new: 0, failure: { message, atMs: this.now } };
        }
        this.#views.set(hostId, next);
        resolve(this.#mappings.place(hostId, { ...next, scanning: false }));
      }, script?.delayMs ?? 0);
    });
    this.#running.set(hostId, run);
    return run;
  }
}
