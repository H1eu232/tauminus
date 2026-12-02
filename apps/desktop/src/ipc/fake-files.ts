// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

// Files in memory for end-to-end tests. Only the `e2e` build loads it. Each
// side is a tree of folders and files; a transfer copies a file between
// them over a few ticks, and a drop can be simulated through
// `window.tauminusTestDrop(paths)`.

import type {
  ChangeSpec,
  DroppedFiles,
  EntryView,
  FilesClient,
  Listing,
  TransferView,
} from "./files.ts";

interface Node {
  dir: boolean;
  size: number;
  mode: number;
}

type Tree = Map<string, Node>;

function tree(entries: [string, Node][]): Tree {
  return new Map(entries);
}

const FILE = (size: number): Node => ({ dir: false, size, mode: 0o644 });
const DIR: Node = { dir: true, size: 0, mode: 0o755 };

function parentOf(path: string): string | null {
  if (path === "/") return null;
  const at = path.lastIndexOf("/");
  return at <= 0 ? "/" : path.slice(0, at);
}

function join(dir: string, name: string): string {
  return dir.endsWith("/") ? `${dir}${name}` : `${dir}/${name}`;
}

function nameOf(path: string): string {
  return path.slice(path.lastIndexOf("/") + 1);
}

function listing(nodes: Tree, path: string): Listing {
  const node = nodes.get(path);
  if (!node?.dir) throw new Error(`no folder ${path}`);
  const entries: EntryView[] = [];
  for (const [p, n] of nodes) {
    if (p !== path && parentOf(p) === path) {
      entries.push({
        name: nameOf(p),
        kind: n.dir ? "dir" : "file",
        size: n.size,
        modified: 0,
        mode: n.mode,
      });
    }
  }
  return { path, parent: parentOf(path), entries };
}

declare global {
  interface Window {
    tauminusTestDrop?: (paths: string[]) => void;
  }
}

/** How the in-memory queue behaves. */
export interface FakeFilesOptions {
  /** Transfers moving at once, as `files.concurrent` sets it; 3 by default. */
  readonly concurrent?: number;
  /** Milliseconds between steps of a running transfer; 100 by default. */
  readonly tickMs?: number;
  /** Steps a file takes from nothing to whole; 4 by default. */
  readonly steps?: number;
  /** Names of files whose first transfer fails half way; a retry goes through. */
  readonly failOnce?: readonly string[];
  /** Names of files whose every transfer fails half way, a retry included. */
  readonly failAlways?: readonly string[];
  /** The warning a cancelled transfer that had moved bytes gets once its cleanup ends, as when its part file could not be removed. */
  readonly leftoverOnCancel?: string;
  /**
   * Finished rows kept after the view acknowledged them, as `files.historyKeep`
   * sets it; 200 by default. A row stays until acknowledged, and a Failed row
   * until retried, cancelled or cleared, as the backend does.
   */
  readonly historyKeep?: number;
}

/** A transfer the fake runs: its view and what it needs to land the file. */
interface Job {
  view: TransferView;
  source: Node;
  to: Tree;
  target: string;
  /** Steps taken so far; kept across a pause as the part file is. */
  step: number;
  /** When the current run began, in ms, for the speed. */
  since: number;
  doneAtStart: number;
}

const SPEED_AFTER_MS = 3000;

/** A promise for the outcome of `work`, rejected when it throws. */
function settled<T>(work: () => T): Promise<T> {
  try {
    return Promise.resolve(work());
  } catch (error) {
    return Promise.reject(error instanceof Error ? error : new Error(String(error)));
  }
}

const attempt = (work: () => void): Promise<void> => settled(work);

export function fakeFiles(options: FakeFilesOptions = {}): FilesClient {
  const limit = Math.min(8, Math.max(1, options.concurrent ?? 3));
  const tickMs = options.tickMs ?? 100;
  const steps = Math.max(1, options.steps ?? 4);
  const failing = new Set(options.failOnce ?? []);
  const local = tree([
    ["/", DIR],
    ["/home", DIR],
    ["/home/me", DIR],
    ["/home/me/notes.txt", FILE(1200)],
    ["/home/me/photos", DIR],
    ["/home/me/photos/cat.jpg", FILE(48_000)],
  ]);
  const remote = tree([
    ["/", DIR],
    ["/home", DIR],
    ["/home/ops", DIR],
    ["/home/ops/app.log", FILE(5_000_000)],
    ["/home/ops/deploy", DIR],
    ["/home/ops/deploy/run.sh", FILE(300)],
  ]);
  /** In queue order: ids only grow. */
  const jobs = new Map<number, Job>();
  /** Finished rows the view acknowledged. */
  const delivered = new Set<number>();
  const historyKeep = options.historyKeep ?? 200;
  let next = 1;
  const sessions = new Set<number>();
  let drop: ((files: DroppedFiles) => void) | undefined;
  let timer: ReturnType<typeof setInterval> | undefined;
  if (typeof window !== "undefined") {
    window.tauminusTestDrop = (paths) => drop?.({ paths, x: 0, y: 0 });
  }

  const kind = (job: Job) => job.view.status.kind;
  const set = (job: Job, patch: Partial<TransferView>) => {
    job.view = { ...job.view, ...patch, revision: job.view.revision + 1 };
  };

  /** Starts queued jobs, oldest first, while fewer than the limit run. */
  const schedule = () => {
    let running = [...jobs.values()].filter((j) => kind(j) === "transferring").length;
    for (const job of jobs.values()) {
      if (running >= limit) break;
      if (kind(job) !== "queued") continue;
      running += 1;
      set(job, { status: { kind: "transferring" }, resume: null, note: null });
      job.since = Date.now();
      job.doneAtStart = job.view.done ?? 0;
    }
  };

  const advance = (job: Job) => {
    const total = job.source.size;
    job.step += 1;
    const always = options.failAlways?.includes(job.view.name) === true;
    if ((always || failing.has(job.view.name)) && job.step >= Math.ceil(steps / 2)) {
      failing.delete(job.view.name);
      set(job, {
        status: { kind: "failed", reason: "the connection closed" },
        done: Math.ceil((total * job.step) / steps),
        resume: { kind: "from", offset: Math.ceil((total * job.step) / steps) },
        speed: null,
        secondsLeft: null,
      });
      return;
    }
    const done = Math.min(total, Math.ceil((total * job.step) / steps));
    if (done >= total) {
      job.to.set(job.target, { ...job.source });
      set(job, { done, status: { kind: "completed" }, speed: null, secondsLeft: null });
      return;
    }
    const elapsed = Date.now() - job.since;
    const known = elapsed >= SPEED_AFTER_MS && done > job.doneAtStart;
    const speed = known ? ((done - job.doneAtStart) * 1000) / elapsed : null;
    set(job, {
      done,
      speed,
      secondsLeft: speed === null ? null : Math.ceil((total - done) / speed),
    });
  };

  const tick = () => {
    for (const job of jobs.values()) if (kind(job) === "transferring") advance(job);
    schedule();
    const live = [...jobs.values()].some((j) => ["queued", "transferring"].includes(kind(j)));
    if (!live && timer !== undefined) {
      clearInterval(timer);
      timer = undefined;
    }
  };

  const run = () => {
    schedule();
    timer ??= setInterval(tick, tickMs);
  };

  const start = (
    id: number,
    direction: "download" | "upload" | "copy",
    from: Tree,
    path: string,
    to: Tree,
    into: string,
    overwrite: boolean,
  ): number => {
    if (!sessions.has(id)) throw new Error("no such file session");
    const source = from.get(path);
    if (!source || source.dir) throw new Error(`${path} is not a file`);
    const name = nameOf(path);
    const target = join(into, name);
    if (!overwrite && to.has(target)) throw new Error(`${target} already exists`);
    const taken = [...jobs.values()].some(
      (j) =>
        j.target === target &&
        j.to === to &&
        ["queued", "transferring", "paused"].includes(j.view.status.kind),
    );
    if (taken) throw new Error(`${target} is already being transferred`);
    const transfer = next++;
    const view: TransferView = {
      id: transfer,
      session: id,
      direction,
      name,
      source: path,
      destination: target,
      done: 0,
      total: source.size,
      resumedFrom: 0,
      status: { kind: "queued" },
      note: null,
      stopping: false,
      resume: null,
      speed: null,
      secondsLeft: null,
      leftover: null,
      cleaning: false,
      revision: 0,
    };
    jobs.set(transfer, { view, source, to, target, step: 0, since: 0, doneAtStart: 0 });
    run();
    return transfer;
  };

  /** Pause, resume and retry: what each state allows. */
  const move = (transfer: number, from: string[], to: "queued" | "paused", action: string) => {
    const job = jobs.get(transfer);
    if (!job) throw new Error("no such transfer");
    if (!from.includes(kind(job)))
      throw new Error(`a transfer that is ${kind(job)} cannot ${action}`);
    set(job, { status: { kind: to }, note: null, speed: null, secondsLeft: null });
    if (to === "paused") {
      const done = job.view.done ?? 0;
      set(job, { resume: done > 0 ? { kind: "from", offset: done } : null });
    } else {
      set(job, { resumedFrom: job.view.done ?? 0 });
    }
    run();
  };

  const cancel = (transfer: number): boolean => {
    const job = jobs.get(transfer);
    if (!job || !["queued", "transferring", "paused", "failed"].includes(kind(job))) return false;
    // The part file goes with it, but not before the call answers: the row
    // says it is being cleaned, and a later tick ends that and, when the
    // options say the file stayed, sets the warning.
    const cleaned = (job.view.done ?? 0) > 0;
    job.step = 0;
    set(job, {
      status: { kind: "cancelled" },
      done: 0,
      resume: null,
      note: null,
      speed: null,
      secondsLeft: null,
      cleaning: cleaned,
    });
    if (cleaned) {
      setTimeout(() => {
        set(job, { cleaning: false, leftover: options.leftoverOnCancel ?? null });
      }, tickMs * 3);
    }
    schedule();
    return true;
  };

  const change = (c: ChangeSpec) => {
    switch (c.kind) {
      case "mkdir":
        if (remote.has(c.path)) throw new Error(`${c.path} exists`);
        remote.set(c.path, DIR);
        return;
      case "removeFile":
      case "removeDir":
        if (!remote.delete(c.path)) throw new Error(`no ${c.path}`);
        return;
      case "rename": {
        const node = remote.get(c.from);
        if (!node) throw new Error(`no ${c.from}`);
        remote.delete(c.from);
        remote.set(c.to, node);
        return;
      }
      case "chmod": {
        const node = remote.get(c.path);
        if (!node) throw new Error(`no ${c.path}`);
        remote.set(c.path, { ...node, mode: c.mode });
        return;
      }
    }
  };

  return {
    open: (host) => {
      if (host === "") return Promise.reject(new Error("no host"));
      const id = next++;
      sessions.add(id);
      return Promise.resolve({ id, home: "/home/ops" });
    },
    // Transfers go on: they do not depend on the session that queued them.
    close: (id) => {
      sessions.delete(id);
      return Promise.resolve();
    },
    list: (_id, path) => {
      try {
        return Promise.resolve(listing(remote, path === "." ? "/home/ops" : path));
      } catch (error) {
        return Promise.reject(error instanceof Error ? error : new Error(String(error)));
      }
    },
    change: (_id, c) => {
      try {
        change(c);
        return Promise.resolve();
      } catch (error) {
        return Promise.reject(error instanceof Error ? error : new Error(String(error)));
      }
    },
    localList: (path) => {
      try {
        return Promise.resolve(listing(local, path));
      } catch (error) {
        return Promise.reject(error instanceof Error ? error : new Error(String(error)));
      }
    },
    localHome: () => Promise.resolve("/home/me"),
    download: (id, path, into, overwrite) =>
      settled(() => start(id, "download", remote, path, local, into, overwrite)),
    upload: (id, path, into, overwrite) =>
      settled(() => start(id, "upload", local, path, remote, into, overwrite)),
    // The fake has one remote tree: a copy goes from it into it.
    copy: (from, path, to, into, overwrite) => {
      if (!sessions.has(from)) return Promise.reject(new Error("no such file session"));
      return settled(() => start(to, "copy", remote, path, remote, into, overwrite));
    },
    // A read alone delivers nothing: a finished row stays until acknowledged.
    transfers: () => Promise.resolve([...jobs.values()].map((j) => j.view)),
    ackTransfers: (acks) => {
      for (const { id, revision } of acks) {
        const job = jobs.get(id);
        // A row still being cleaned, or changed since the revision, is not handled yet.
        if (
          job &&
          ["completed", "cancelled"].includes(kind(job)) &&
          !job.view.cleaning &&
          job.view.revision === revision
        ) {
          delivered.add(id);
        }
      }
      // What was acknowledged may go, beyond what the setting keeps.
      const gone = [...jobs.values()].filter((j) => delivered.has(j.view.id));
      for (const job of gone.slice(0, Math.max(0, gone.length - historyKeep))) {
        jobs.delete(job.view.id);
        delivered.delete(job.view.id);
      }
      return Promise.resolve();
    },
    cancel: (transfer) => Promise.resolve(cancel(transfer)),
    cancelGroup: (group) => Promise.resolve(group.filter((id) => cancel(id)).length),
    pause: (transfer) =>
      attempt(() => move(transfer, ["queued", "transferring"], "paused", "pause")),
    resume: (transfer) => attempt(() => move(transfer, ["paused"], "queued", "resume")),
    retry: (transfer) => attempt(() => move(transfer, ["failed"], "queued", "retry")),
    clearHistory: () => {
      let removed = 0;
      for (const [id, job] of jobs) {
        if (["completed", "failed", "cancelled"].includes(kind(job))) {
          jobs.delete(id);
          delivered.delete(id);
          removed += 1;
        }
      }
      return Promise.resolve(removed);
    },
    onDrop: (onDrop) => {
      drop = onDrop;
      return Promise.resolve();
    },
  };
}
