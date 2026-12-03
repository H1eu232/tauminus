// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

// What each project row shows as its icon. The backend reads the forge of
// the project's `origin` remote (`forge`), and fetches and caches a GitHub
// owner's avatar (`ownerAvatar`); this store asks each once and shares the
// answers: a forge per project and folder, an image per owner, so ten
// projects of one owner hold one image and wait on one request.
//
// Two queues of at most 4 requests each keep a host with hundreds of
// projects from sending a burst, and a slow image never holds up a forge
// mark. A lookup is one map probe, O(1).
//
// The store holds only what the current project list needs. `retain` runs
// on every list the backend sends and drops the forge and snapshot of any
// project and path not in it (a removed project, or the old path of one
// that moved), then every image no remaining forge names. A forge answer
// that names another owner drops the old owner's image the same way. So
// the forges and snapshots hold at most one entry per listed project (at
// most MAX_PROJECTS, 2 000), and the images at most one per owner those
// forges name, never more than the forges. `retain` is O(P + F + I) for P
// listed projects, F forges and I images, run once per list change.
//
// An answer is asked again when a row asks after it went stale: an
// unknown forge (a host not connected) or a missing image after 1 minute,
// anything else after 1 hour. An unknown forge never replaces a known one,
// so a host that drops off keeps its rows' marks and owners. A host that
// answers replaces it, so a remote moved off GitHub drops the owner and its
// image. Every image answer replaces the last one: the backend fetches it
// without the host, so `null` (a failed fetch, the setting off) or a failed
// command means no image, and the row shows the folder icon again. The
// backend keeps its own cache, so a repeat costs a lookup there, not a
// fetch.

import type { ProjectForge, ProjectsClient } from "@/ipc/index.ts";

/** Requests in flight at once, per queue. */
export const AVATAR_REQUESTS = 4;
/** When an answer that told nothing is asked again. */
export const RETRY_MS = 60_000;
/** When any other answer is asked again. */
export const RECHECK_MS = 3_600_000;

/** What a row knows. `undefined` while it is asked or not known yet. */
export interface AvatarSnapshot {
  /** Show repository avatars; `undefined` until the settings are read. */
  readonly enabled: boolean | undefined;
  readonly forge: ProjectForge | undefined;
  /** The owner's avatar as a `data:` URL, or `null` for none. */
  readonly image: string | null | undefined;
}

type Client = Pick<ProjectsClient, "forge" | "ownerAvatar">;

interface Answer<T> {
  value: T | undefined;
  at: number;
  asking: boolean;
}

/** A failed request: the forge is unknown, as from a host not connected. */
const UNKNOWN_FORGE: ProjectForge = { forge: null, owner: null, reachable: false };

/** At most `AVATAR_REQUESTS` jobs at once, the rest in order. */
class Queue {
  #waiting: Array<() => Promise<void>> = [];
  #running = 0;

  push(job: () => Promise<void>): void {
    this.#waiting.push(job);
    this.#pump();
  }

  #pump(): void {
    while (this.#running < AVATAR_REQUESTS) {
      const job = this.#waiting.shift();
      if (job === undefined) return;
      this.#running += 1;
      void job().finally(() => {
        this.#running -= 1;
        this.#pump();
      });
    }
  }
}

/** The host was not asked; a reachable `forge: null` is a real answer. */
const unknownForge = (view: ProjectForge) => !view.reachable;

/**
 * Records a forge answer. An unknown one (a host not connected) never
 * replaces a known one: the row keeps its mark and owner, and it is asked
 * again sooner.
 */
function settleForge(answer: Answer<ProjectForge>, value: ProjectForge, now: number): void {
  const known = answer.value;
  answer.asking = false;
  if (unknownForge(value) && known !== undefined && !unknownForge(known)) {
    // Due again after RETRY_MS, as an unknown answer would be.
    answer.at = now - RECHECK_MS + RETRY_MS;
    return;
  }
  answer.value = value;
  answer.at = now;
}

/** No image: asked again after RETRY_MS. */
const noImage = (image: string | null) => image === null;

/** A path holds no NUL, so the pair cannot collide. */
function keyOf(id: string, path: string): string {
  return `${id}\u0000${path}`;
}

export class AvatarStore {
  readonly #client: Client | undefined;
  readonly #now: () => number;
  readonly #listeners = new Set<() => void>();
  readonly #forges = new Map<string, Answer<ProjectForge>>();
  readonly #images = new Map<string, Answer<string | null>>();
  readonly #snapshots = new Map<string, AvatarSnapshot>();
  readonly #forgeQueue = new Queue();
  readonly #imageQueue = new Queue();
  #enabled: boolean | undefined;

  constructor(client?: Client, now: () => number = Date.now) {
    this.#client = client;
    this.#now = now;
  }

  subscribe = (listener: () => void): (() => void) => {
    this.#listeners.add(listener);
    return () => this.#listeners.delete(listener);
  };

  /** A stable object per project and answer, for `useSyncExternalStore`. */
  snapshot(id: string, path: string): AvatarSnapshot {
    const key = keyOf(id, path);
    const forge = this.#forges.get(key)?.value;
    const owner = forge?.owner;
    const image = owner ? this.#images.get(owner)?.value : undefined;
    const known = this.#snapshots.get(key);
    if (
      known &&
      known.enabled === this.#enabled &&
      known.forge === forge &&
      known.image === image
    ) {
      return known;
    }
    const next = { enabled: this.#enabled, forge, image };
    this.#snapshots.set(key, next);
    return next;
  }

  /**
   * Asks for what the row lacks or holds stale: the forge, then, with the
   * setting on, the owner's image. Cheap to call on every render.
   */
  request(id: string, path: string): void {
    const client = this.#client;
    if (!client) return;
    const key = keyOf(id, path);
    const forge = this.#forges.get(key);
    if (this.#due(forge, unknownForge)) {
      const answer: Answer<ProjectForge> = forge ?? { value: undefined, at: 0, asking: true };
      answer.asking = true;
      this.#forges.set(key, answer);
      this.#forgeQueue.push(async () => {
        // Dropped by `retain` while it waited: nobody shows it.
        if (this.#forges.get(key) !== answer) return;
        const value = await client.forge(id).catch(() => UNKNOWN_FORGE);
        if (this.#forges.get(key) !== answer) return;
        const before = answer.value?.owner;
        settleForge(answer, value, this.#now());
        const owner = answer.value?.owner;
        if (before && before !== owner) this.#dropUnnamedImages();
        this.#notify();
        if (owner) this.#askImage(owner);
      });
      return;
    }
    const owner = forge?.value?.owner;
    if (owner) this.#askImage(owner);
  }

  /** Show repository avatars was read or changed: images are asked again. */
  setEnabled(enabled: boolean): void {
    if (enabled === this.#enabled) return;
    this.#enabled = enabled;
    this.#images.clear();
    this.#notify();
  }

  /**
   * Keeps only what `projects`, the current list, can show: the forge and
   * snapshot of each listed project and path, and the images their forges
   * name. O(P + F + I).
   */
  retain(projects: Iterable<{ readonly id: string; readonly path: string }>): void {
    const listed = new Set<string>();
    for (const project of projects) listed.add(keyOf(project.id, project.path));
    let dropped = false;
    for (const key of this.#forges.keys()) {
      if (!listed.has(key)) dropped = this.#forges.delete(key) || dropped;
    }
    for (const key of this.#snapshots.keys()) {
      if (!listed.has(key)) this.#snapshots.delete(key);
    }
    if (dropped) this.#dropUnnamedImages();
  }

  /** How many entries the store holds, for its bound. */
  held(): { forges: number; images: number; snapshots: number } {
    return {
      forges: this.#forges.size,
      images: this.#images.size,
      snapshots: this.#snapshots.size,
    };
  }

  /** Drops each image no held forge names. O(F + I). */
  #dropUnnamedImages(): void {
    const named = new Set<string>();
    for (const answer of this.#forges.values()) {
      const owner = answer.value?.owner;
      if (owner) named.add(owner);
    }
    for (const owner of this.#images.keys()) {
      if (!named.has(owner)) this.#images.delete(owner);
    }
  }

  #askImage(owner: string): void {
    const client = this.#client;
    if (!client || this.#enabled !== true) return;
    const known = this.#images.get(owner);
    if (!this.#due(known, noImage)) return;
    const answer: Answer<string | null> = known ?? { value: undefined, at: 0, asking: true };
    answer.asking = true;
    this.#images.set(owner, answer);
    this.#imageQueue.push(async () => {
      // Dropped while it waited, by the setting changing or by `retain`.
      if (this.#images.get(owner) !== answer) return;
      // A failed command counts as a failed fetch: no image.
      const value = await client.ownerAvatar(owner).catch(() => null);
      if (this.#images.get(owner) !== answer) return;
      // Replaces a shown image too: the row never keeps one the backend
      // no longer serves.
      answer.asking = false;
      answer.value = value;
      answer.at = this.#now();
      this.#notify();
    });
  }

  /** Not asked yet, or answered long enough ago; never while it is asked. */
  #due<T>(answer: Answer<T> | undefined, unknown: (value: T) => boolean): boolean {
    if (answer === undefined) return true;
    if (answer.asking || answer.value === undefined) return false;
    const age = this.#now() - answer.at;
    return age >= (unknown(answer.value) ? RETRY_MS : RECHECK_MS);
  }

  #notify(): void {
    for (const listener of this.#listeners) listener();
  }
}
