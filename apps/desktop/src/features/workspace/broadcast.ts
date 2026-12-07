// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import type { PaneId } from "./layout.ts";

/**
 * The panes that type together: what the user types in one of them goes
 * to the others too. Outside React; at most `MAX_PANES` ids.
 */
export class Broadcast {
  #panes: ReadonlySet<PaneId> = new Set();
  #desired = new Set<PaneId>();
  readonly #pending = new Map<PaneId, { acknowledgement?: Promise<void> }>();
  readonly #membership = new Map<PaneId, number>();
  #generation = 0;
  readonly #invalidate: ((pane: PaneId) => void | Promise<void>) | undefined;
  readonly #onError: ((reason: unknown) => void) | undefined;
  constructor(
    invalidate?: (pane: PaneId) => void | Promise<void>,
    onError?: (reason: unknown) => void,
  ) {
    this.#invalidate = invalidate;
    this.#onError = onError;
  }

  /** Changes when a pane leaves the group and later rejoins it. */
  membership(pane: PaneId): number | undefined {
    return this.#membership.get(pane);
  }
  readonly #listeners = new Set<() => void>();

  subscribe = (listener: () => void): (() => void) => {
    this.#listeners.add(listener);
    return () => this.#listeners.delete(listener);
  };

  getSnapshot = (): ReadonlySet<PaneId> => this.#panes;

  has(pane: PaneId): boolean {
    return this.#panes.has(pane);
  }

  /** Adds `pane`, or takes it out. */
  toggle(pane: PaneId): void {
    const next = new Set(this.#desired);
    if (!next.delete(pane)) next.add(pane);
    this.#set(next);
  }

  /** Exactly these panes, or none when given fewer than two: one pane has no one to type to. */
  set(panes: Iterable<PaneId>): void {
    const next = new Set(panes);
    this.#set(next.size < 2 ? new Set() : next);
  }

  remove(pane: PaneId): void {
    if (!this.#desired.has(pane)) return;
    const next = new Set(this.#desired);
    next.delete(pane);
    this.#set(next);
  }

  clear(): void {
    if (this.#desired.size > 0) this.#set(new Set());
  }

  /** A live terminal may leave the active layout only after its last removal was acknowledged. */
  clearForLayoutChange(): Promise<void> | undefined {
    this.clear();
    if (this.#pending.size === 0) return undefined;
    const acknowledgements = [...this.#pending.values()].flatMap(
      (change) => change.acknowledgement ?? [],
    );
    return Promise.all(acknowledgements).then(() => {});
  }

  /** A pane can be closed while its request to join is still pending. */
  retain(open: ReadonlySet<PaneId>): void {
    for (const pane of this.#desired) if (!open.has(pane)) this.remove(pane);
  }

  /** The others `from` types into: none unless `from` is one of them. O(P). */
  targets(from: PaneId): PaneId[] {
    return this.#membership.has(from) ? [...this.#membership.keys()].filter((p) => p !== from) : [];
  }

  #set(panes: Set<PaneId>): void {
    const previous = this.#desired;
    this.#desired = panes;
    for (const pane of new Set([...previous, ...panes])) {
      const joining = panes.has(pane);
      if (previous.has(pane) === joining) continue;
      const generation = ++this.#generation;
      const change: { acknowledgement?: Promise<void> } = {};
      this.#pending.set(pane, change);
      // Stop routing new keys as soon as the user changes the selection.
      // The badge describes the native decision and changes only after its acknowledgement.
      this.#membership.delete(pane);
      const apply = () => {
        if (this.#pending.get(pane) !== change) return;
        this.#pending.delete(pane);
        if (joining) this.#membership.set(pane, generation);
        const confirmed = new Set(this.#panes);
        if (joining) confirmed.add(pane);
        else confirmed.delete(pane);
        this.#panes = confirmed;
        for (const listener of this.#listeners) listener();
      };
      const acknowledgement = this.#invalidate?.(pane);
      if (acknowledgement) {
        change.acknowledgement = acknowledgement;
        void acknowledgement.then(apply, (error: unknown) => {
          if (this.#pending.get(pane) !== change) return;
          this.#pending.delete(pane);
          if (this.#panes.has(pane)) {
            this.#desired.add(pane);
            this.#membership.set(pane, generation);
          } else this.#desired.delete(pane);
          this.#onError?.(error);
        });
      } else apply();
    }
  }
}

/**
 * Replies the terminal sends for itself, which belong to one pane: cursor,
 * device, mode (DECRPM), and window reports, focus in and out, mouse reports, and OSC or DCS
 * answers. Everything else came from the user's keys or a paste.
 */
const TERMINAL_REPLY =
  // oxlint-disable-next-line no-control-regex -- the replies are escape sequences
  /^(?:\u001b\[[?>]?[\d;]*(?:[Rcnt]|\$y)|\u001b\[[IO]|\u001b\[<[\d;]+[Mm]|\u001b\[M[\s\S]{3}|\u001b\][\s\S]*(?:\u0007|\u001b\\)|\u001bP[\s\S]*\u001b\\)$/u;

export function typedByUser(data: string): boolean {
  return !TERMINAL_REPLY.test(data);
}
