// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

// Which branches of the host tree are open on this device. Hosts start
// open and tab lists closed. A branch the user opened or closed by itself
// is kept as flipped from its default; Collapse all and Expand all change
// the defaults and clear the flipped set, so they cost O(1) whatever the
// number of hosts and projects. At most 512 nodes stay flipped: the
// oldest goes back to its default first. The backend keeps the state in
// state.db (ADR 0042); a change saves it, in order, one save at a time.
// A run of failing saves reports once, until a save succeeds again. A
// change made while the saved state loads is kept as asked, even when it
// matches the defaults, and applied on top of what the load read; the
// save waits for the load, so it never writes the defaults over the
// saved state.
//
// Opening or closing a branch only changes what the tree shows. It closes
// no tab and no session.
//
// Cost: `isOpen` is O(1); a change is O(1) plus a save of O(F) for
// F <= 512 flipped nodes. A load replays the C changes made during it,
// O(C).

import { MAX_FLIPPED, type LayoutClient, type OpenBranchesSpec } from "@/ipc/index.ts";

/** A branch of the tree: `h:` and a host id (none for This computer), or `p:` and a project id. */
export type NodeKey = string;

export const hostKey = (id: string | null): NodeKey => `h:${id ?? ""}`;
export const projectKey = (id: string): NodeKey => `p:${id}`;

function toSpec(key: NodeKey): OpenBranchesSpec["flipped"][number] {
  const id = key.slice(2);
  return key.startsWith("h:") ? { kind: "host", id: id || null } : { kind: "project", id };
}

function fromSpec(node: OpenBranchesSpec["flipped"][number]): NodeKey {
  return node.kind === "host" ? hostKey(node.id) : projectKey(node.id);
}

/** What the tree reads: a new object after every change, so a view can memoize on it. */
export interface OpenView {
  isOpen(key: NodeKey): boolean;
}

/** A change, as a load replays it. */
type Change =
  | { readonly kind: "set"; readonly key: NodeKey; readonly open: boolean }
  | { readonly kind: "reveal"; readonly keys: readonly NodeKey[] }
  | { readonly kind: "reset"; readonly hostsOpen: boolean; readonly projectsOpen: boolean };

export class TreeState {
  readonly #client: LayoutClient | undefined;
  readonly #onError: (message: string) => void;
  readonly #listeners = new Set<() => void>();
  readonly #revealListeners = new Set<(tabId: string) => void>();
  #hostsOpen = true;
  #projectsOpen = false;
  /** Insertion order is age: the first entry is the oldest. */
  #flipped = new Set<NodeKey>();
  #view: OpenView = this.#newView();
  #saving: Promise<void> = Promise.resolve();
  /** The last save failed, so the next failure says nothing new. */
  #saveFailed = false;
  /** The changes made while a load runs, to apply on top of what it read. */
  #journal: Change[] | undefined;

  constructor(client?: LayoutClient, onError: (message: string) => void = () => {}) {
    this.#client = client;
    this.#onError = onError;
  }

  subscribe = (listener: () => void): (() => void) => {
    this.#listeners.add(listener);
    return () => this.#listeners.delete(listener);
  };

  /** A new object on every change of an open branch. */
  getSnapshot = (): OpenView => this.#view;

  /** Hears which tab a reveal asks the view to bring into sight. */
  onReveal = (listener: (tabId: string) => void): (() => void) => {
    this.#revealListeners.add(listener);
    return () => this.#revealListeners.delete(listener);
  };

  /**
   * Reads the saved branches. The changes the user made while it reads are
   * applied on top of them, in order, and the result is saved. Of two
   * overlapping loads only the later one lands.
   */
  async load(): Promise<void> {
    if (!this.#client) return;
    // A load that starts over an unsettled one keeps that one's changes.
    const journal: Change[] = [...(this.#journal ?? [])];
    this.#journal = journal;
    let saved: OpenBranchesSpec;
    try {
      saved = await this.#client.openBranches();
    } catch (error) {
      this.#onError(`The open hosts and projects could not be read: ${messageOf(error)}`);
      if (this.#journal !== journal) return;
      this.#journal = undefined;
      // The saves held back for the load run now.
      if (journal.length > 0) this.#commit();
      return;
    }
    if (this.#journal !== journal) return;
    this.#journal = undefined;
    this.#hostsOpen = saved.hostsOpen;
    this.#projectsOpen = saved.projectsOpen;
    this.#flipped = new Set(saved.flipped.map(fromSpec));
    for (const change of journal) {
      if (change.kind === "reset") {
        this.#hostsOpen = change.hostsOpen;
        this.#projectsOpen = change.projectsOpen;
        this.#flipped = new Set();
      } else if (change.kind === "reveal") {
        this.#openAll(change.keys);
      } else if (this.isOpen(change.key) !== change.open) {
        this.#flip(change.key, change.open);
      }
    }
    if (journal.length > 0) this.#commit();
    else this.#changed();
  }

  isOpen(key: NodeKey): boolean {
    const fallback = key.startsWith("h:") ? this.#hostsOpen : this.#projectsOpen;
    return fallback !== this.#flipped.has(key);
  }

  toggle(key: NodeKey): void {
    this.setOpen(key, !this.isOpen(key));
  }

  setOpen(key: NodeKey, open: boolean): void {
    // While loading, the defaults may not be what the load reads.
    this.#journal?.push({ kind: "set", key, open });
    if (this.isOpen(key) === open) return;
    this.#flip(key, open);
    this.#commit();
  }

  /** Closes every host and every tab list. */
  collapseAll(): void {
    this.#reset(false, false);
  }

  /** Opens every host and every tab list. */
  expandAll(): void {
    this.#reset(true, true);
  }

  /**
   * Opens exactly the host and the project of a tab; nothing else changes.
   * A tab outside a listed project has no project to open. With a tab, the
   * view then brings that tab's row into sight.
   */
  reveal(host: string | null, project: string | undefined, tabId?: string): void {
    const wanted = project === undefined ? [hostKey(host)] : [hostKey(host), projectKey(project)];
    this.#journal?.push({ kind: "reveal", keys: wanted });
    if (this.#openAll(wanted)) this.#commit();
    // A copy: a listener's render may unsubscribe and subscribe again, and a
    // Set walk would reach the new entry and call it once more, forever.
    if (tabId !== undefined)
      for (const listener of Array.from(this.#revealListeners)) listener(tabId);
  }

  /**
   * Opens every key and keeps each one open through the cap: a key open by
   * a flip becomes the newest flip, so opening the others evicts none of
   * them. Returns whether the flipped set changed. O(keys).
   */
  #openAll(keys: readonly NodeKey[]): boolean {
    let changed = false;
    for (const key of keys) {
      if (this.isOpen(key) && this.#flipped.has(key)) {
        this.#flipped.delete(key);
        this.#flipped.add(key);
        changed = true;
      }
    }
    for (const key of keys) {
      if (this.isOpen(key)) continue;
      this.#flip(key, true, keys);
      changed = true;
    }
    return changed;
  }

  /** Flips `key`; past the cap the oldest flip not in `keep` goes back to its default. */
  #flip(key: NodeKey, open: boolean, keep: readonly NodeKey[] = []): void {
    const fallback = key.startsWith("h:") ? this.#hostsOpen : this.#projectsOpen;
    this.#flipped.delete(key);
    if (open !== fallback) this.#flipped.add(key);
    for (const oldest of this.#flipped) {
      if (this.#flipped.size <= MAX_FLIPPED) break;
      if (!keep.includes(oldest)) this.#flipped.delete(oldest);
    }
  }

  #reset(hostsOpen: boolean, projectsOpen: boolean): void {
    this.#journal?.push({ kind: "reset", hostsOpen, projectsOpen });
    if (
      this.#hostsOpen === hostsOpen &&
      this.#projectsOpen === projectsOpen &&
      this.#flipped.size === 0
    ) {
      return;
    }
    this.#hostsOpen = hostsOpen;
    this.#projectsOpen = projectsOpen;
    this.#flipped = new Set();
    this.#commit();
  }

  #commit(): void {
    this.#changed();
    const client = this.#client;
    // A load replays the change and saves once it settles.
    if (!client || this.#journal) return;
    const spec: OpenBranchesSpec = {
      hostsOpen: this.#hostsOpen,
      projectsOpen: this.#projectsOpen,
      flipped: [...this.#flipped].map(toSpec),
    };
    this.#saving = this.#saving
      .then(() => client.saveOpenBranches(spec))
      .then(
        () => {
          this.#saveFailed = false;
        },
        (error: unknown) => {
          if (!this.#saveFailed) {
            this.#onError(`The open hosts and projects could not be saved: ${messageOf(error)}`);
          }
          this.#saveFailed = true;
        },
      );
  }

  /** Settles once every save asked for so far has finished, for tests. */
  settled(): Promise<void> {
    return this.#saving;
  }

  #newView(): OpenView {
    return { isOpen: (key) => this.isOpen(key) };
  }

  #changed(): void {
    this.#view = this.#newView();
    for (const listener of this.#listeners) listener();
  }
}

function messageOf(error: unknown): string {
  return error instanceof Error ? error.message : String(error);
}
