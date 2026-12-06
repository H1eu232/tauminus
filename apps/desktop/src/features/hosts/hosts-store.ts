// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import type { GuardSource } from "@/features/terminal/command-guard.ts";
import type {
  CloudAsk,
  CloudPreview,
  GroupInput,
  HostInput,
  HostLoginView,
  HostMoveTarget,
  HostTestView,
  HostView,
  HostsClient,
  HostsView,
  ImportKind,
  ImportResult,
  KeyReplacementSpec,
  LinkLimitsSpec,
  PromptHandler,
} from "@/ipc/index.ts";

import { type MoveOutcome, orderHosts } from "./reorder.ts";

export interface HostsState {
  readonly view: HostsView;
  readonly status: "loading" | "ready" | "failed";
  /** Why the list could not load; the sidebar shows it instead of hosts. */
  readonly error: string | undefined;
  /** Hosts `~/.ssh/config` names, for the import offer. */
  readonly configAliases: number;
  /** The result of the last import, until dismissed. */
  readonly notice: string | undefined;
}

const EMPTY: HostsView = { groups: [], hosts: [], order: [] };

/** The tag that marks a production host, as the domain's `PROD_TAG` names it. */
export const PROD_TAG = "prod";

/** Whether `host` carries the `prod` tag. Tags are stored in lower case. O(t). */
export function isProd(host: Pick<HostView, "tags">): boolean {
  return host.tags.includes(PROD_TAG);
}

/** Each importer's name, as the menu and the notice say it. */
export const IMPORT_SOURCES: Record<ImportKind, string> = {
  csv: "a CSV file",
  putty: "PuTTY",
  puttyExport: "a PuTTY .reg export",
  mobaXterm: "MobaXterm",
  secureCrt: "SecureCRT",
};

function importNotice(result: ImportResult, from: string): string {
  const skipped = result.skippedCount;
  const unlisted = skipped - result.skipped.length;
  const listed = result.skipped.map((s) => `${s.alias} (${s.reason})`).join(", ");
  return (
    `Imported ${result.added} ${result.added === 1 ? "host" : "hosts"} from ${from}` +
    (skipped > 0 ? `; skipped ${skipped}: ${listed}` : "") +
    (unlisted > 0 ? `, and ${unlisted} more` : "")
  );
}

/**
 * The saved hosts as the UI sees them, outside React. Each change goes to
 * the backend and the list it returns replaces this one, so the view never
 * shows a change that was not saved. Lookups by id are O(1) through maps
 * rebuilt once per list.
 */
export class HostsStore {
  readonly #client: HostsClient;
  readonly #listeners = new Set<() => void>();
  #state: HostsState = {
    view: EMPTY,
    status: "loading",
    error: undefined,
    configAliases: 0,
    notice: undefined,
  };
  #groupNames = new Map<string, string>();
  #guarded = new Map<string, boolean>();
  #hosts = new Map<string, HostView>();
  #epoch = 0;
  #moveQueue: Promise<unknown> = Promise.resolve();

  constructor(client: HostsClient) {
    this.#client = client;
  }

  /** Saved hosts in display order (saved `order` first, locale-sorted tail after). */
  orderedHosts(): readonly HostView[] {
    return orderHosts(this.#state.view.hosts, this.#state.view.order);
  }

  subscribe = (listener: () => void): (() => void) => {
    this.#listeners.add(listener);
    return () => this.#listeners.delete(listener);
  };

  getSnapshot = (): HostsState => this.#state;

  async load(): Promise<void> {
    const epoch = ++this.#epoch;
    try {
      const [view, configAliases] = await Promise.all([
        this.#client.list(),
        this.#client.configAliases().catch((error: unknown) => {
          // The import offer is optional; the list still loads.
          console.warn("could not read ~/.ssh/config", error);
          return 0;
        }),
      ]);
      // A mutation or newer load already landed while aliases were probing;
      // keep the newer host list and update only the alias count.
      if (epoch !== this.#epoch) {
        this.#set({ ...this.#state, configAliases });
        return;
      }
      this.#setView(view, { status: "ready", error: undefined, configAliases }, false);
    } catch (error) {
      if (epoch !== this.#epoch) return;
      this.#set({ ...this.#state, status: "failed", error: messageOf(error) });
    }
  }

  /**
   * The prod guard for a terminal connected to `hostId`. It follows the
   * host's tags and settings as they change. A host deleted while connected
   * keeps the guard it last had.
   */
  guardFor(hostId: string): GuardSource {
    let last = this.#guarded.get(hostId) ?? false;
    let host = this.#host(hostId);
    const current = () => {
      host = this.#host(hostId) ?? host;
      return host;
    };
    return {
      active: () => {
        last = this.#guarded.get(hostId) ?? last;
        return last;
      },
      prod: () => {
        const known = current();
        return known ? isProd(known) : false;
      },
      name: () => current()?.label ?? "",
      subscribe: this.subscribe,
      check: (lines) => this.#client.checkCommand(hostId, lines),
    };
  }

  #host(hostId: string): HostView | undefined {
    return this.#hosts.get(hostId);
  }

  /** The host's group name, or "" when it has none. */
  groupName = (host: HostView): string =>
    host.group ? (this.#groupNames.get(host.group) ?? "") : "";

  /**
   * Saves `host` and returns its id: the one it had, or for a new host the
   * one the saved list gave it, found as the host with its name and address
   * that was not listed before.
   */
  async saveHost(host: HostInput): Promise<string | undefined> {
    const before = new Set(this.#hosts.keys());
    const view = await this.#client.saveHost(host);
    this.#setView(view);
    if (host.id) return host.id;
    return view.hosts.find(
      (h) => !before.has(h.id) && h.label === host.label && h.address === host.address,
    )?.id;
  }

  /** Tries `host` before it is saved; see {@link HostsClient.test}. */
  test(
    host: HostInput,
    limits: LinkLimitsSpec | null,
    replace: KeyReplacementSpec | null,
    ask: PromptHandler,
  ): Promise<HostTestView> {
    return this.#client.test(host, limits, replace, ask);
  }

  /** Who `host` signs in as; see {@link HostsClient.login}. */
  login(host: HostInput): Promise<HostLoginView> {
    return this.#client.login(host);
  }

  async duplicateHost(id: string): Promise<void> {
    this.#setView(await this.#client.duplicateHost(id));
  }

  async deleteHost(id: string): Promise<void> {
    this.#setView(await this.#client.deleteHost(id));
  }

  /**
   * Moves saved host `id` to `target`, serialized so rapid moves apply in
   * order. Returns the new 0-based index among saved hosts and total saved
   * hosts when the order changed, or `undefined` on a no-op.
   */
  moveHost(id: string, target: HostMoveTarget): Promise<MoveOutcome | undefined> {
    return this.#enqueueMove(async () => {
      const fallback = this.orderedHosts().map((h) => h.id);
      const result = await this.#client.moveHost(id, target, fallback);
      this.#setView(result.view);
      if (!result.moved) return undefined;
      const updated = this.orderedHosts();
      const index = updated.findIndex((h) => h.id === id);
      return index < 0 ? undefined : { index, total: updated.length };
    });
  }

  /**
   * Moves saved host `id` one slot up (`-1`) or down (`1`), sending the
   * direction through IPC so the backend resolves the adjacent host under the
   * inventory lock. Returns the new 0-based index among saved hosts and total
   * saved hosts, or `undefined` when already at the boundary or unchanged.
   */
  stepHost(id: string, delta: -1 | 1): Promise<MoveOutcome | undefined> {
    return this.#enqueueMove(async () => {
      const ordered = this.orderedHosts();
      if (!ordered.some((h) => h.id === id)) return undefined;
      const fallback = ordered.map((h) => h.id);
      const target: HostMoveTarget = delta < 0 ? { kind: "stepUp" } : { kind: "stepDown" };
      const result = await this.#client.moveHost(id, target, fallback);
      this.#setView(result.view);
      if (!result.moved) return undefined;
      const updated = this.orderedHosts();
      const index = updated.findIndex((h) => h.id === id);
      return index < 0 ? undefined : { index, total: updated.length };
    });
  }

  #enqueueMove<T>(task: () => Promise<T>): Promise<T> {
    const run = this.#moveQueue.then(task, task);
    // Keep the queue alive even if one save fails.
    this.#moveQueue = run.then(
      () => undefined,
      () => undefined,
    );
    return run;
  }

  async saveGroup(group: GroupInput): Promise<void> {
    this.#setView(await this.#client.saveGroup(group));
  }

  async deleteGroup(id: string): Promise<void> {
    this.#setView(await this.#client.deleteGroup(id));
  }

  async importConfig(): Promise<void> {
    const result = await this.#client.importConfig();
    this.#setView(result.view, { notice: importNotice(result, "~/.ssh/config") });
  }

  /**
   * Imports from another client's file, which the backend asks the user
   * for; picking nothing changes nothing.
   */
  async importFrom(kind: ImportKind): Promise<void> {
    const result = await this.#client.importFrom(kind);
    if (!result) return;
    this.#setView(result.view, { notice: importNotice(result, IMPORT_SOURCES[kind] ?? kind) });
  }

  /** What importing a cloud account would do, as its CLI lists it now. */
  cloudPreview(ask: CloudAsk): Promise<CloudPreview> {
    return this.#client.cloudPreview(ask);
  }

  /** Imports what the preview with `token` showed. */
  async cloudImport(token: number, from: string): Promise<void> {
    const done = await this.#client.cloudImport(token);
    const changes = [
      done.moved > 0 ? `${done.moved} moved` : "",
      done.back > 0 ? `${done.back} back` : "",
      done.gone > 0 ? `${done.gone} gone from the account` : "",
    ].filter(Boolean);
    this.#setView(done.result.view, {
      notice:
        importNotice(done.result, from) + (changes.length > 0 ? `; ${changes.join(", ")}` : ""),
    });
  }

  /** Shows `text` where import results appear, for example why a host cannot connect. */
  notify(text: string): void {
    this.#set({ ...this.#state, notice: text });
  }

  dismissNotice(): void {
    if (this.#state.notice !== undefined) this.#set({ ...this.#state, notice: undefined });
  }

  #setView(view: HostsView, extra: Partial<HostsState> = {}, bumpEpoch = true): void {
    if (bumpEpoch) this.#epoch += 1;
    this.#groupNames = new Map(view.groups.map((g) => [g.id, g.name]));
    this.#guarded = new Map(view.hosts.map((h) => [h.id, h.guarded]));
    this.#hosts = new Map(view.hosts.map((h) => [h.id, h]));
    this.#set({ ...this.#state, ...extra, view });
  }

  #set(state: HostsState): void {
    this.#state = state;
    for (const listener of this.#listeners) listener();
  }
}

export function messageOf(error: unknown): string {
  return error instanceof Error ? error.message : String(error);
}
