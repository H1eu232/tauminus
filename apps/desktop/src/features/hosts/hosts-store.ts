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
  SshConfigImported,
  SshConfigPreview,
} from "@/ipc/index.ts";

import { type MoveOutcome, orderHosts } from "./reorder.ts";

export interface HostsState {
  readonly view: HostsView;
  readonly pendingDeletes: ReadonlyMap<string, Promise<void>>;
  /**
   * Group saves and deletes without a reply yet. Each can save member hosts
   * again (a delete copies the group's settings onto them), so a host draft
   * waits for them before it saves.
   */
  readonly groupWrites: number;
  readonly sshImport?:
    | { kind: "finalizing" }
    | { kind: "complete"; done: SshConfigImported; count: number }
    | { kind: "failed"; message: string }
    | undefined;
  /**
   * A file or cloud import that runs without holding Add host open: one
   * started detached, or while an SSH write was finalizing.
   */
  readonly backgroundImport?:
    | { kind: "pending"; text: string }
    | { kind: "report"; text: string; partial: boolean }
    | { kind: "failed"; text: string }
    | undefined;
  readonly status: "loading" | "ready" | "failed";
  /** Why the list could not load; the sidebar shows it instead of hosts. */
  readonly error: string | undefined;
  /** Hosts `~/.ssh/config` names, for the import offer. */
  readonly configAliases: number;
  /** The result of the last import, until dismissed. */
  readonly notice: string | undefined;
}

const EMPTY: HostsView = { groups: [], hosts: [], order: [], revision: 0 };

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

/** What an import did, in a sentence: what it added, and each skip and why. */
export function importNotice(result: ImportResult, from: string): string {
  const skipped = result.skippedCount;
  const unlisted = skipped - result.skipped.length;
  const listed = result.skipped.map((s) => `${s.alias} (${s.reason})`).join(", ");
  return (
    (result.durabilityWarning ? `${result.durabilityWarning} ` : "") +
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
    pendingDeletes: new Map(),
    groupWrites: 0,
    status: "loading",
    error: undefined,
    configAliases: 0,
    notice: undefined,
  };
  #groupNames = new Map<string, string>();
  #guarded = new Map<string, boolean>();
  #hosts = new Map<string, HostView>();
  #epoch = 0;
  #aliasEpoch = 0;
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
    const aliases = ++this.#aliasEpoch;
    await Promise.all([
      this.#loadView(),
      this.#client
        .configAliases()
        .catch((error: unknown) => {
          console.warn("could not read ~/.ssh/config", error);
          return 0;
        })
        .then((configAliases) => {
          if (aliases === this.#aliasEpoch) this.#set({ ...this.#state, configAliases });
        }),
    ]);
  }

  async #loadView(): Promise<void> {
    const epoch = ++this.#epoch;
    try {
      this.#setView(await this.#client.list());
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
    const view = await this.#write(() => this.#client.saveHost(host));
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
    await this.#write(() => this.#client.duplicateHost(id));
  }

  async editForward(id: string, edit: Parameters<HostsClient["editForward"]>[1]): Promise<void> {
    await this.#write(() => this.#client.editForward(id, edit));
  }

  async setFavourite(id: string, favourite: boolean): Promise<void> {
    await this.#write(() => this.#client.setFavourite(id, favourite));
  }

  /**
   * Runs one write and shows the list it returns. A write that failed may
   * still have saved, and a conflict reloads the backend's list, so the
   * list is read again before the error goes out: an open host draft then
   * rebases on what is stored before its Save is enabled again.
   */
  async #write(write: () => Promise<HostsView>): Promise<HostsView> {
    try {
      const view = await write();
      this.#setView(view);
      return view;
    } catch (error) {
      await this.#reread();
      throw error;
    }
  }

  /**
   * Shows the list as the backend holds it now. The same revision is the
   * list shown already, so it changes nothing, as a failed read does not.
   */
  async #reread(): Promise<void> {
    try {
      const view = await this.#client.list();
      if (view.revision > this.#state.view.revision) this.#setView(view);
    } catch {
      // The write's own error is the one to report.
    }
  }

  /**
   * Deletes host `id`. A second call while the first is pending joins it,
   * and `pendingDeletes` lists the hosts whose delete has not replied yet.
   */
  deleteHost(id: string): Promise<void> {
    const existing = this.#state.pendingDeletes.get(id);
    if (existing) return existing;
    const request = Promise.resolve()
      .then(() => this.#write(() => this.#client.deleteHost(id)))
      .then(() => undefined)
      .finally(() => {
        const pendingDeletes = new Map(this.#state.pendingDeletes);
        pendingDeletes.delete(id);
        this.#set({ ...this.#state, pendingDeletes });
      });
    this.#set({
      ...this.#state,
      pendingDeletes: new Map(this.#state.pendingDeletes).set(id, request),
    });
    return request;
  }

  /**
   * Moves saved host `id` to `target`, serialized so rapid moves apply in
   * order. Returns the new 0-based index among saved hosts and total saved
   * hosts when the order changed, or `undefined` on a no-op.
   */
  moveHost(id: string, target: HostMoveTarget): Promise<MoveOutcome | undefined> {
    return this.#enqueueMove(async () => {
      const fallback = this.orderedHosts().map((h) => h.id);
      const result = await this.#moved(() => this.#client.moveHost(id, target, fallback));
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
      const result = await this.#moved(() => this.#client.moveHost(id, target, fallback));
      if (!result.moved) return undefined;
      const updated = this.orderedHosts();
      const index = updated.findIndex((h) => h.id === id);
      return index < 0 ? undefined : { index, total: updated.length };
    });
  }

  /** A move, shown as `#write` shows a write. */
  async #moved<T extends { view: HostsView }>(move: () => Promise<T>): Promise<T> {
    try {
      const result = await move();
      this.#setView(result.view);
      return result;
    } catch (error) {
      await this.#reread();
      throw error;
    }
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

  saveGroup(group: GroupInput): Promise<void> {
    return this.#groupWrite(() => this.#client.saveGroup(group));
  }

  deleteGroup(id: string): Promise<void> {
    return this.#groupWrite(() => this.#client.deleteGroup(id));
  }

  /**
   * Runs one group save or delete, counted in `groupWrites` until its list is
   * shown. A failed write may still have saved, so the list is read again
   * before the count drops: a host draft then rebases on what is stored.
   */
  async #groupWrite(write: () => Promise<HostsView>): Promise<void> {
    this.#set({ ...this.#state, groupWrites: this.#state.groupWrites + 1 });
    try {
      await this.#write(write);
    } finally {
      this.#set({ ...this.#state, groupWrites: this.#state.groupWrites - 1 });
    }
  }

  /** What importing each alias of `~/.ssh/config` would do; nothing is saved. */
  sshConfigPreview(): Promise<SshConfigPreview> {
    return this.#client.sshConfigPreview();
  }

  /**
   * Imports the aliases at `chosen`, positions in the preview `token`
   * showed. The list shows the hosts saved; Add host reports the rest.
   */
  async importSshConfig(
    token: number,
    chosen: readonly number[],
    onFinalizing?: () => void,
  ): Promise<SshConfigImported> {
    if (this.#state.sshImport?.kind === "finalizing")
      throw new Error("An SSH config import is still finalizing");
    let finalizing = false;
    try {
      const done = await this.#client.importSshConfig(token, chosen, () => {
        finalizing = true;
        this.#set({ ...this.#state, sshImport: { kind: "finalizing" } });
        onFinalizing?.();
      });
      if (finalizing) {
        // Its list is shown only if no newer one is: see `#setView`.
        this.#setView(done.result.view, {
          sshImport: { kind: "complete", done, count: chosen.length },
          notice: [done.durabilityWarning, importNotice(done.result, "~/.ssh/config")]
            .filter(Boolean)
            .join(" "),
        });
      } else {
        this.#setView(
          done.result.view,
          done.durabilityWarning ? { notice: done.durabilityWarning } : {},
        );
      }
      return done;
    } catch (error) {
      if (finalizing) {
        const message = messageOf(error);
        this.#set({ ...this.#state, sshImport: { kind: "failed", message }, notice: message });
      }
      throw error;
    }
  }

  clearSshImportReport(): void {
    if (this.#state.sshImport && this.#state.sshImport.kind !== "finalizing")
      this.#set({ ...this.#state, sshImport: undefined });
  }

  /**
   * Imports from another client's file, which the backend asks the user
   * for; picking nothing changes nothing and gives `null`. A `detached`
   * import keeps its progress and result here, as `backgroundImport`, so
   * Add host can close while it runs: a file on a stalled mount must not
   * keep the dialog open, and the backend ends the import by its deadline.
   */
  async importFrom(kind: ImportKind, detached = false): Promise<ImportResult | null> {
    const from = IMPORT_SOURCES[kind] ?? kind;
    return this.#importOther(
      from,
      async () => {
        const result = await this.#client.importFrom(kind);
        return result && { result, notice: importNotice(result, from) };
      },
      detached,
    );
  }

  /** What importing a cloud account would do, as its CLI lists it now. */
  cloudPreview(ask: CloudAsk): Promise<CloudPreview> {
    return this.#client.cloudPreview(ask);
  }

  /**
   * Imports what the preview with `token` showed. A `detached` import keeps
   * its progress and result in `backgroundImport`, as a file import does, so
   * Add host can close while the save runs.
   */
  async cloudImport(token: number, from: string, detached = false): Promise<void> {
    await this.#importOther(
      from,
      async () => {
        const done = await this.#client.cloudImport(token);
        const changes = [
          done.moved > 0 ? `${done.moved} moved` : "",
          done.back > 0 ? `${done.back} back` : "",
          done.gone > 0 ? `${done.gone} gone from the account` : "",
        ].filter(Boolean);
        return {
          result: done.result,
          notice:
            importNotice(done.result, from) + (changes.length > 0 ? `; ${changes.join(", ")}` : ""),
        };
      },
      detached,
    );
  }

  /**
   * Runs one import and shows its result. Its list is shown only if no newer
   * one is (see `#setView`): a host saved or deleted while it ran keeps its
   * change in whichever order the replies arrive.
   */
  async #importOther(
    from: string,
    write: () => Promise<{ result: ImportResult; notice: string } | null>,
    detached = false,
  ): Promise<ImportResult | null> {
    if (this.#state.backgroundImport?.kind === "pending")
      throw new Error("Another import is still running");
    const finalizing = this.#state.sshImport?.kind === "finalizing";
    const background = finalizing || detached;
    if (background || this.#state.backgroundImport) {
      this.#set({
        ...this.#state,
        backgroundImport: background
          ? { kind: "pending", text: `Importing from ${from}… You can close this dialog.` }
          : undefined,
      });
    }
    try {
      const done = await write();
      if (!done) {
        if (background) this.#set({ ...this.#state, backgroundImport: undefined });
        return null;
      }
      const { result, notice } = done;
      const report = { kind: "report", text: notice, partial: result.skippedCount > 0 } as const;
      const shown: Partial<HostsState> = background
        ? { notice, backgroundImport: report }
        : { notice };
      this.#setView(result.view, shown);
      return result;
    } catch (error) {
      if (background) {
        const text = `Import from ${from} failed: ${messageOf(error)}`;
        this.#set({ ...this.#state, notice: text, backgroundImport: { kind: "failed", text } });
      }
      throw error;
    }
  }

  /** Shows `text` where import results appear, for example why a host cannot connect. */
  notify(text: string): void {
    this.#set({ ...this.#state, notice: text });
  }

  dismissNotice(): void {
    if (this.#state.notice !== undefined) this.#set({ ...this.#state, notice: undefined });
  }

  /**
   * Shows `view` with `extra`, unless the list shown has a later revision:
   * replies can arrive in another order than their changes were saved, and
   * an older list would undo a newer change. `extra` applies either way. A
   * shown list ends the wait of an earlier refresh, so its failure is not
   * reported.
   */
  #setView(view: HostsView, extra: Partial<HostsState> = {}): void {
    if (view.revision < this.#state.view.revision) {
      this.#set({ ...this.#state, ...extra });
      return;
    }
    this.#epoch += 1;
    this.#groupNames = new Map(view.groups.map((g) => [g.id, g.name]));
    this.#guarded = new Map(view.hosts.map((h) => [h.id, h.guarded]));
    this.#hosts = new Map(view.hosts.map((h) => [h.id, h]));
    this.#set({ ...this.#state, status: "ready", error: undefined, ...extra, view });
  }

  #set(state: HostsState): void {
    this.#state = state;
    for (const listener of this.#listeners) listener();
  }
}

export function messageOf(error: unknown): string {
  return error instanceof Error ? error.message : String(error);
}
