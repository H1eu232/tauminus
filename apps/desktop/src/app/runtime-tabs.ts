// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

// The tabs of persistent sessions (spec 6.4, ADR 0044). One tab holds one
// session, found by its key (host, runtime instance, session id), never by
// its name. Through control mode a session's windows show as one pane, as two
// to four panes of the tab, or, past four, as one pane under a window bar. A
// session attached with tmux's own client is one pane that tmux draws itself.
//
// Invariants, each tested in runtime-tabs.test.ts against a model:
//   1. One live tab per key. Attaching an open key selects its tab and sends
//      nothing to the backend.
//   2. Nothing here ever creates a session on its own. Only `newSession`,
//      which a person chose, sends `runtime-new`.
//   3. A tab that closes detaches: a control client is told to detach, a
//      tmux client ends with its terminal.
//   4. The panes a tab shows follow the windows the host has: they never
//      hold a window that is gone, and a window that is shown again draws what
//      it showed before (the backend reads it back from tmux).

import { SessionCommandError } from "@/ipc/index.ts";
import type { TerminalController } from "@/features/terminal/controller.ts";
import { visibleText } from "@/features/terminal/visible-text.ts";
import { type PaneId, paneIds } from "@/features/workspace/layout.ts";
import { shownWindows, windowLayout } from "@/features/workspace/runtime-layout.ts";
import type { AttachState, RuntimeSessionState } from "@/features/workspace/session-info.ts";
import type { Opened, Placement, Tab, Workspace } from "@/features/workspace/workspace.ts";
import type {
  PromptHandler,
  RuntimeAttached,
  RuntimeClient,
  RuntimeEvents,
  SessionKeyView,
  SessionSpec,
  TabWindowView,
  TopologyView,
} from "@/ipc/index.ts";

type RuntimeSpec = Extract<SessionSpec, { kind: "runtime" }>;
type RuntimeNewSpec = Extract<SessionSpec, { kind: "runtime-new" }>;
type Workspace_ = Workspace<TerminalController, SessionSpec>;

/** What a window bar shows for one tab. */
export interface RuntimeBar {
  readonly label: string;
  readonly windows: readonly { readonly window: number; readonly name: string }[];
  readonly active: number;
  /** Windows the session has that the bar does not list: reached through the overflow list. */
  readonly more: number;
  /**
   * The control client this bar drives: the session and its client id. What
   * the overflow list offers belongs to this client, and an action carries
   * the key it was offered under.
   */
  readonly client: string;
}

export type RuntimeBars = ReadonlyMap<string, RuntimeBar>;

/** What ending a runtime session reported. */
export type EndOutcome =
  | { readonly kind: "requested" }
  | { readonly kind: "alreadyGone" }
  | { readonly kind: "none" }
  | { readonly kind: "cancelled" }
  | { readonly kind: "failed"; readonly message: string };

/** What the tabs ask of the app around them. */
export interface RuntimeTabsHost {
  readonly workspace: Workspace_;
  readonly client: RuntimeClient | undefined;
  notify(message: string): void;
  /** App-wide toast shown regardless of sidebar state; falls back to `notify` if absent. */
  toast?(message: string): void;
  /** The folder of the project a tab is placed in on its host, if it has one. */
  folderOf(tab: Tab, hostId: string): string | undefined;
}

interface Record {
  readonly hostId: string;
  readonly label: string;
  key: SessionKeyView;
  witness: number;
  /** The pane that opened the session. */
  primary: PaneId;
  control: number | undefined;
  path: "control" | "pty" | undefined;
  windows: TabWindowView[];
  /** How many windows the session has: more than `windows` lists past 256. */
  total: number;
  /** The window shown under a window bar. */
  active: number | undefined;
  /** The pane each shown window has. */
  shown: Map<number, PaneId>;
  /**
   * The selection that started last: each choice of a window takes the next
   * number, and what a lookup for an older one answers is discarded.
   */
  selection: number;
  ended: boolean;
  /**
   * The windows another client split that still hold several panes, each
   * with whether the person dismissed its notice. A window leaves when it
   * holds one pane again or closes, and a window that splits again is new.
   */
  splits?: Map<number, { dismissed: boolean }> | undefined;
  /** What waits for the control client to end: the full tmux view attaches after it. */
  endWaiters?: (() => void)[] | undefined;
  /** The person ended the session via End process: never reattach when `%exit` arrives. */
  endedByUs?: boolean;
  /** The pane that is attaching the key again after its link returned. */
  reattaching?: PaneId | undefined;
  /**
   * The session is coming back after its link returned: every pane made for
   * it stays locked until its own session sent a fresh screen, as the cached
   * pane it stands in for was (spec 4.6-R7). Cleared once no pane it shows
   * waits for one.
   */
  recovering?: boolean;
  /**
   * Not every window could be shown as a pane (no slot was free): the tab
   * keeps one pane under a bar until capacity frees and all of them fit.
   */
  degraded?: boolean;
  /**
   * The person chose Detach: the control client ends on purpose, and the
   * tab stays detached until they attach it again.
   */
  detached?: boolean;
}

/** Most characters of a window name or a reason the host gave that are shown. */
const MAX_TEXT = 256;
/** Most windows one tab tracks: more are counted by the backend, not shown. */
const MAX_WINDOWS = 256;

/**
 * Text the host wrote, as it is shown: control and bidi characters appear
 * as `<U+XXXX>`, and it is cut at [`MAX_TEXT`]. O(min(n, MAX_TEXT)).
 */
function hostText(text: string): string {
  return visibleText(text, MAX_TEXT).replace(/[\n\t]/g, " ");
}

/** A window as the tab keeps it: its name cleaned. */
function cleaned(window: TabWindowView): TabWindowView {
  return { window: window.window, pane: window.pane, name: hostText(window.name) };
}

/** The session and the control client a record drives now: empty with none. */
function clientKey(record: Record): string {
  return record.control === undefined
    ? ""
    : `${keyText(record.hostId, record.key)}\u0000${record.control}`;
}

/** `host`, instance and id: the identity of a session. */
export function keyText(hostId: string, key: SessionKeyView): string {
  return `${hostId}\u0000${key.instance}\u0000${key.runtimeId}`;
}

/** Whether a controller still holds, or is getting, a session. */
function holds(terminal: TerminalController | undefined): boolean {
  const kind = terminal?.getStatus().kind;
  return kind === "starting" || kind === "running" || kind === "cached";
}

/** Whether a controller is a Herdr session that waits for the person. */
function waits(terminal: TerminalController | undefined): boolean {
  const status = terminal?.getStatus();
  return status?.kind === "failed" && status.waiting === true;
}

/** Resolves once a terminal stopped starting: it is up, or it failed. */
function settled(terminal: TerminalController): Promise<void> {
  return new Promise((resolve) => {
    const done = () => terminal.getStatus().kind !== "starting";
    if (done()) {
      resolve();
      return;
    }
    const stop = terminal.subscribe(() => {
      if (!done()) return;
      stop();
      resolve();
    });
  });
}

export class RuntimeTabs {
  readonly #host: RuntimeTabsHost;
  readonly #byKey = new Map<string, Record>();
  readonly #ending = new Map<string, Promise<EndOutcome>>();
  readonly #listeners = new Set<() => void>();
  #bars: RuntimeBars = new Map();
  #splits: ReadonlyMap<string, readonly number[]> = new Map();
  #keys: ReadonlySet<string> = new Set();
  #tabSessions: ReadonlyMap<string, string> = new Map();
  #waiting: ReadonlySet<string> = new Set();
  /** The terminals whose status changes are followed, for `#waiting`. */
  readonly #watched = new WeakSet<TerminalController>();
  #reconciling = false;
  /** The record whose pane is being replaced by one that attaches its key. */
  #adopting: Record | undefined;
  /** The panes of the workspace when a session was last put in order. */
  #lastPaneCount = 0;
  /**
   * Called when what is kept of a tab changes with no change to its panes:
   * the person detached it, or attached it again.
   */
  onKeptChange: (() => void) | undefined;

  constructor(host: RuntimeTabsHost) {
    this.#host = host;
    // A tab that closes detaches. Read from the layout, which changes first.
    host.workspace.subscribe(() => this.#prune());
  }

  /** The window bars, by tab; for `useSyncExternalStore`. */
  readonly subscribe = (listener: () => void): (() => void) => {
    this.#listeners.add(listener);
    return () => this.#listeners.delete(listener);
  };

  readonly getBars = (): RuntimeBars => this.#bars;

  /**
   * The window another client split, by tab: the notice and its action live
   * on the tab, with or without a window bar. For `useSyncExternalStore`.
   */
  readonly getSplits = (): ReadonlyMap<string, readonly number[]> => this.#splits;

  /**
   * The sessions open here: each session's key (`keyText`), whether or not a
   * client holds it now. The tree leaves these out of the sessions that wait
   * and marks a tab whose session the host no longer lists. For
   * `useSyncExternalStore`.
   */
  readonly getKeys = (): ReadonlySet<string> => this.#keys;

  /** The key of the session each tab shows, by tab id. For `useSyncExternalStore`. */
  readonly getTabSessions = (): ReadonlyMap<string, string> => this.#tabSessions;

  /**
   * The keys of `getKeys` whose tab waits for the person (a restored Herdr
   * session): nothing is attached, so the tree keeps their rows, whose
   * Attach rescans that tab. For `useSyncExternalStore`.
   */
  readonly getWaitingKeys = (): ReadonlySet<string> => this.#waiting;

  /** Whether `record`'s tab waits for the person and holds no client. O(P). */
  #waits(record: Record): boolean {
    const { workspace } = this.#host;
    const panes = [record.primary, ...record.shown.values()];
    return (
      !record.ended &&
      !this.#holdsClient(record) &&
      panes.some((pane) => waits(workspace.terminal(pane)))
    );
  }

  /**
   * Follows the status of `record`'s terminals, so a tab that starts or
   * stops waiting is published. A change is O(P) unless the waiting set
   * changes.
   */
  #watch(text: string, record: Record): void {
    const { workspace } = this.#host;
    for (const pane of [record.primary, ...record.shown.values()]) {
      const terminal = workspace.terminal(pane);
      if (!terminal || this.#watched.has(terminal)) continue;
      this.#watched.add(terminal);
      terminal.subscribe(() => {
        const current = this.#byKey.get(text);
        if (current !== undefined && this.#waits(current) !== this.#waiting.has(text)) {
          this.#publish();
        }
      });
    }
  }

  /** Whether a pane of `record` holds a client, or is getting one. O(P). */
  #holdsClient(record: Record): boolean {
    return [record.primary, ...record.shown.values()].some((pane) =>
      holds(this.#host.workspace.terminal(pane)),
    );
  }

  /** The tab holding a live client of this key, if one is open. O(P). */
  openTab(hostId: string, key: SessionKeyView): Tab | undefined {
    const record = this.#byKey.get(keyText(hostId, key));
    // A detached tab holds no client, even before the end of the old one
    // arrives: opening its key attaches it (`open`), and selects nothing.
    if (!record || record.ended || record.detached === true || !this.#holdsClient(record)) {
      return undefined;
    }
    const panes = new Set([record.primary, ...record.shown.values()]);
    return this.#host.workspace
      .getSnapshot()
      .tabs.find((tab) => paneIds(tab.root).some((pane) => panes.has(pane)));
  }

  /** The control client of the focused pane, or `pty` when tmux draws it. O(1). */
  focused(): { kind: "control"; control: number } | { kind: "pty" } | undefined {
    const tab = this.#host.workspace.activeTab;
    if (!tab) return undefined;
    for (const record of this.#byKey.values()) {
      if (record.ended) continue;
      const panes = [record.primary, ...record.shown.values()];
      if (!panes.includes(tab.focused)) continue;
      return record.control === undefined
        ? { kind: "pty" }
        : { kind: "control", control: record.control };
    }
    return undefined;
  }

  /**
   * A pane that attaches a session by its key was made. The first pane to
   * hold a key owns it: a later pane for the same key, such as a restored
   * one, takes it over only when the backend let it acquire the client
   * (`attached`). Until then the owner stays, so a refusal finds the
   * original tab. O(P).
   */
  register(paneId: PaneId, spec: RuntimeSpec): void {
    if (spec.control !== undefined) return;
    const text = keyText(spec.hostId, spec.key);
    const owner = this.#byKey.get(text);
    if (owner && !owner.ended && this.#holdsClient(owner)) return;
    // A pane made to replace one of the session's own, in the same tab, takes
    // over its record: the panes it still holds are found and closed when the
    // new client shows the windows, each exactly once.
    if (owner && this.#adopting === owner) return;
    this.#byKey.set(text, {
      hostId: spec.hostId,
      label: spec.label,
      key: spec.key,
      witness: spec.witness,
      primary: paneId,
      control: undefined,
      path: undefined,
      windows: [],
      total: 0,
      active: undefined,
      shown: new Map(),
      selection: 0,
      ended: false,
      ...(spec.detached === true ? { detached: true } : {}),
    });
    this.#publish();
  }

  /** Whether the person detached the session this pane belongs to. O(K). */
  isDetached(paneId: PaneId): boolean {
    return this.#recordOf(paneId)?.detached === true;
  }

  /** What a pane that opens a session hears. */
  events(paneId: PaneId, spec: RuntimeSpec | RuntimeNewSpec): RuntimeEvents {
    // The control client belongs to the session's record from the moment it
    // attached. Switching the window bar replaces the pane that opened it, so
    // later changes are found through the record and never through the pane.
    let owned: Record | undefined;
    // The control client this channel belongs to, known once it attached. A
    // detached client releases its key before its last event arrives, and a
    // replacement may attach in between: what an old client says is applied
    // only while it is still the record's own, never to the replacement.
    let control: number | undefined;
    return {
      attached: (info) => {
        control = info.path === "control" ? info.control : undefined;
        owned = this.#attached(paneId, spec, info);
      },
      // The opening pane keeps the identity itself, for its retry.
      created: () => undefined,
      topology: (event) => {
        const record = owned ?? this.#recordOf(paneId);
        if (!record || !this.#owns(record)) return;
        if (control !== undefined && record.control !== control) {
          this.#ignored(`${event.kind} of control ${control}, the record's is ${record.control}`);
          return;
        }
        this.#topology(record, spec.hostId, event);
      },
    };
  }

  /** The newest events of an old control client that were ignored, for tests. */
  readonly staleEvents: string[] = [];

  #ignored(what: string): void {
    if (this.staleEvents.length >= 100) this.staleEvents.shift();
    this.staleEvents.push(what);
  }

  /** Whether `record` is still one of the open sessions. O(K). */
  #owns(record: Record): boolean {
    for (const known of this.#byKey.values()) if (known === record) return true;
    return false;
  }

  /** The record a pane opened, found by pane and not by key: the key of a created session is new. */
  #recordOf(paneId: PaneId): Record | undefined {
    for (const record of this.#byKey.values()) {
      if (record.primary === paneId || [...record.shown.values()].includes(paneId)) return record;
    }
    return undefined;
  }

  #attached(paneId: PaneId, spec: RuntimeSpec | RuntimeNewSpec, info: RuntimeAttached): Record {
    const text = keyText(spec.hostId, info.key);
    let record = this.#byKey.get(text);
    if (!record) {
      record = {
        hostId: spec.hostId,
        label: spec.label,
        key: info.key,
        witness: info.witness,
        primary: paneId,
        control: undefined,
        path: undefined,
        windows: [],
        total: 0,
        active: undefined,
        shown: new Map(),
        selection: 0,
        ended: false,
      };
      this.#byKey.set(text, record);
    }
    // Panes of an earlier client of this key, cut off with its link: the new
    // client shows the windows again.
    const stale = [...record.shown.values()].filter((pane) => pane !== paneId);
    record.shown = new Map();
    for (const pane of stale) this.#host.workspace.closePane(pane);
    record.reattaching = undefined;
    record.key = info.key;
    record.witness = info.witness;
    record.primary = paneId;
    record.ended = false;
    record.endedByUs = false;
    if (record.detached === true) this.onKeptChange?.();
    record.detached = false;
    record.path = info.path;
    // Split notices belong to the control client that reported them. A new one
    // starts with none (it reports its own, and never starts on a session that
    // is split), and what the person dismissed for the old one is not carried
    // across: a window that is split again under the new client is told anew.
    record.splits = undefined;
    // The client the record had is no longer its own: what it says later (its
    // end, a round trip after it was detached) is ignored, whatever the path
    // that replaced it.
    if (info.path !== "control") record.control = undefined;
    if (info.path === "control") {
      record.control = info.control;
      record.windows = info.windows.slice(0, MAX_WINDOWS).map(cleaned);
      record.total = Math.max(info.total, record.windows.length);
      const [first] = info.windows;
      record.shown = new Map(first ? [[first.window, paneId]] : []);
      // The window the person had chosen stays when the session still has
      // it: a link that came back does not send them to the first.
      const kept = info.windows.find((w) => w.window === record.active);
      record.active = (kept ?? first)?.window;
      this.#reconcile(record);
    }
    this.#publish();
    return record;
  }

  #topology(record: Record, hostId: string, event: TopologyView): void {
    if (record.hostId !== hostId) return;
    if (event.kind === "window") {
      const known = record.windows.findIndex((w) => w.window === event.window);
      const view = cleaned({ window: event.window, pane: event.pane, name: event.name });
      if (known >= 0) {
        record.windows[known] = view;
        const pane = record.shown.get(event.window);
        // A window shown before whose pane changed: it shows the new pane.
        if (pane) this.#showAgain(record, event.window, pane);
      } else if (record.windows.length < MAX_WINDOWS) {
        record.windows.push(view);
      }
      this.#reconcile(record);
    } else if (event.kind === "windowSplit") {
      // The pane the tab shows is still in the window and stays attached: only
      // the person moves to tmux's own view of all its panes.
      const splits = (record.splits ??= new Map());
      if (!splits.has(event.window)) {
        splits.set(event.window, { dismissed: false });
        this.#host.notify(
          `${record.label}: window ${event.window} now has several panes. Still showing the pane you were in. Open full tmux view shows all of them.`,
        );
      }
    } else if (event.kind === "windowUnsplit") {
      // One pane again: the notice of that split goes, and the next one is new.
      // The other windows that are split keep theirs.
      record.splits?.delete(event.window);
    } else if (event.kind === "total") {
      const hadMore = record.total > record.windows.length;
      record.total = Math.max(event.total, record.windows.length);
      // Whether the session has windows the bar does not list changes the
      // layout rule, so the panes follow it.
      if (hadMore !== record.total > record.windows.length) this.#reconcile(record);
    } else if (event.kind === "renamed") {
      const window = record.windows.find((w) => w.window === event.window);
      if (window) window.name = hostText(event.name);
    } else if (event.kind === "closed") {
      const listed = record.windows.length;
      record.windows = record.windows.filter((w) => w.window !== event.window);
      // A window the tab lists closed: it is not one of the rest.
      if (record.windows.length < listed) {
        record.total = Math.max(record.windows.length, record.total - 1);
      }
      const pane = record.shown.get(event.window);
      record.shown.delete(event.window);
      record.splits?.delete(event.window);
      if (record.active === event.window) record.active = record.windows[0]?.window;
      // Other panes first, so that closing the one that went does not close the tab.
      this.#reconcile(record, pane);
    } else {
      // A lost link leaves the tab in place: it attaches the key again when
      // the link returns (`reattach`).
      const byUs =
        record.endedByUs === true || this.#ending.has(keyText(record.hostId, record.key));
      record.ended = !event.lost;
      record.control = undefined;
      for (const wake of record.endWaiters?.splice(0) ?? []) wake();
      if (event.lost) {
        this.#host.notify(`${record.label}: tmux connection lost`);
      } else if (record.detached === true) {
        // Asked for by the person: the tab stays as it is, detached.
        this.#host.notify(`${record.label}: detached, the session keeps running on the host`);
      } else if (byUs) {
        // Ended by the person via End process: leave ended without reattaching.
      } else if (this.#reattachEnded(record)) {
        // The control client ended while the tab is open, as after the
        // backend's grace with nothing shown: the tab attaches its key and
        // witness again, with a control of its own. Never the ended one.
      } else if (event.reason) {
        this.#host.notify(`${record.label}: tmux ${hostText(event.reason)}`);
      }
    }
    this.#publish();
  }

  /** The spec of the pane that shows `window` of a control client's session. */
  #specFor(record: Record, window: TabWindowView): SessionSpec {
    return {
      kind: "runtime",
      hostId: record.hostId,
      label: record.label,
      key: record.key,
      witness: record.witness,
      ...(record.control === undefined ? {} : { control: record.control }),
      window: window.window,
      pane: window.pane,
    };
  }

  #showAgain(record: Record, window: number, pane: PaneId): void {
    const view = record.windows.find((w) => w.window === window);
    if (!view) return;
    const fresh = this.#host.workspace.replacePane(pane, this.#specFor(record, view), (t) =>
      settled(t),
    );
    if (fresh) {
      this.#made(record, fresh);
      this.#swap(record, window, pane, fresh);
    }
  }

  /**
   * A pane was made for `record`'s windows: while the session recovers from
   * a lost link it is locked as the pane it took over from, so no key reaches
   * the session before xterm shows its screen. O(1).
   */
  #made(record: Record, pane: PaneId): void {
    if (record.recovering === true) this.#host.workspace.terminal(pane)?.lockUntilFreshScreen();
  }

  /** The session recovered once no pane it shows waits for a fresh screen. O(w). */
  #settleRecovery(record: Record): void {
    if (record.recovering !== true) return;
    const { workspace } = this.#host;
    const panes = [record.primary, ...record.shown.values()];
    if (panes.every((pane) => workspace.terminal(pane)?.awaitingFreshScreen !== true)) {
      record.recovering = false;
    }
  }

  #swap(record: Record, window: number, from: PaneId, to: PaneId): void {
    record.shown.set(window, to);
    if (record.primary === from) record.primary = to;
  }

  /**
   * Makes the panes of the tab the ones the windows call for: all of them for
   * one to four windows, the active one under a bar. New panes are added
   * before the ones that left are closed, so a tab never goes empty midway.
   * `gone` is a pane whose window closed. O(w).
   */
  #reconcile(record: Record, gone?: PaneId): void {
    const { workspace } = this.#host;
    const outer = this.#reconciling;
    this.#reconciling = true;
    this.#settleRecovery(record);
    // One function of the windows now and the room now: the layout is worked
    // out afresh at every change of either, and only a window that finds no
    // slot degrades it to one pane under a bar.
    record.degraded = false;
    let want = shownWindows(
      record.windows.map((w) => w.window),
      record.active,
      record.total > record.windows.length,
    );
    if (record.windows.length > 0 && record.active === undefined) record.active = want[0];
    const anchor =
      [...record.shown.values()].find((pane) => workspace.terminal(pane)) ??
      (gone && workspace.terminal(gone) ? gone : undefined);
    const tab = anchor
      ? workspace.getSnapshot().tabs.find((t) => paneIds(t.root).includes(anchor))
      : undefined;
    // The pane of a window that closed is handed to its replacement when no
    // slot is free to split into: one for one, so a pane limit never closes
    // the tab that has windows left to show.
    let goneUsed = false;
    if (tab && anchor) {
      let last = anchor;
      let flip = 0;
      for (const window of want) {
        if (record.shown.has(window)) continue;
        const view = record.windows.find((w) => w.window === window);
        if (!view) continue;
        const opened = workspace.splitIn(
          tab.id,
          last,
          flip % 2 === 0 ? "row" : "column",
          this.#specFor(record, view),
        );
        if (opened.ok && opened.pane) {
          this.#made(record, opened.pane);
          record.shown.set(window, opened.pane);
          last = opened.pane;
          flip += 1;
        } else if (gone !== undefined && !goneUsed && workspace.terminal(gone)) {
          const fresh = workspace.replacePane(gone, this.#specFor(record, view));
          if (fresh !== undefined) {
            this.#made(record, fresh);
            goneUsed = true;
            record.shown.set(window, fresh);
            if (record.primary === gone) record.primary = fresh;
            last = fresh;
          }
        }
      }
    }
    // Some window has no slot to be a pane in: the tab keeps a switcher, and
    // one pane, until capacity frees and all of them fit.
    const unfilled = want.some(
      (w) => !record.shown.has(w) && record.windows.some((x) => x.window === w),
    );
    if (unfilled && windowLayout(record.windows.length) !== "bar") {
      record.degraded = true;
      const [shownFirst] = record.shown.keys();
      record.active = shownFirst ?? record.active;
      want = shownWindows(
        record.windows.map((w) => w.window),
        record.active,
        true,
      );
    }
    for (const [window, pane] of record.shown) {
      if (want.includes(window)) continue;
      record.shown.delete(window);
      workspace.closePane(pane);
    }
    if (gone && !goneUsed) workspace.closePane(gone);
    this.#reconciling = outer;
    if (!outer) this.#lastPaneCount = workspace.paneCount;
    this.#publish();
  }

  /** Whether a session shows a window bar: too many windows, or too few slots. */
  #bar(record: Record): boolean {
    return (
      record.degraded === true ||
      windowLayout(record.windows.length) === "bar" ||
      record.total > record.windows.length
    );
  }

  /**
   * The link of a session returned. The pane that asks cannot attach by
   * itself, being a window of a client that is gone, so a pane that attaches
   * the key and the witness replaces it: `attach-session`, never a new
   * session. A server that restarted since answers with the changed-instance
   * error, and the tab offers New session. Once per client. O(P).
   */
  reattach(paneId: PaneId): void {
    const record = this.#recordOf(paneId);
    if (!record || !this.mayReattach(paneId)) return;
    const { workspace } = this.#host;
    if (record.reattaching !== undefined && holds(workspace.terminal(record.reattaching))) return;
    // The pane that opened the client attaches the key by itself. Only when
    // it is gone, as after a window bar switch, does another pane stand in.
    const opener = [record.primary, ...record.shown.values()].some((pane) => {
      const spec = workspace.terminal(pane)?.spec;
      return (
        pane !== paneId &&
        spec?.kind === "runtime" &&
        spec.control === undefined &&
        holds(workspace.terminal(pane))
      );
    });
    if (opener) return;
    for (const [window, pane] of record.shown) if (pane === paneId) record.shown.delete(window);
    this.#adopting = record;
    let fresh: PaneId | undefined;
    try {
      fresh = workspace.replacePane(
        paneId,
        {
          kind: "runtime",
          hostId: record.hostId,
          label: record.label,
          key: record.key,
          witness: record.witness,
        },
        (terminal) => settled(terminal),
      );
    } finally {
      this.#adopting = undefined;
    }
    if (fresh === undefined) return;
    // The pane it replaces was cached and locked: so is this one, until its
    // own session has sent a fresh screen, and so is every pane the tab makes
    // for the session's windows meanwhile. Keys typed before are never sent.
    record.recovering = true;
    this.#made(record, fresh);
    record.reattaching = fresh;
    if (record.primary === paneId) record.primary = fresh;
  }

  /**
   * Detach on purpose: the intent is recorded before the client is told, so
   * the end it causes is not mistaken for a handoff that ran out of time and
   * the tab does not attach itself again. The tab stays, detached, until
   * [`attachAgain`]. O(P).
   */
  detach(paneId: PaneId): Promise<unknown> | undefined {
    const record = this.#recordOf(paneId);
    const client = this.#host.client;
    if (!record || record.control === undefined || !client) return undefined;
    record.detached = true;
    this.onKeptChange?.();
    return client.detach(record.control);
  }

  /** A detach request is acknowledged before the native client actually ends.
   * Keep the old layout until its matching topology event releases the claim. */
  async detachForWorkspaceSwitch(): Promise<void> {
    const client = this.#host.client;
    if (!client) return;
    const work = [...this.#byKey.values()].map(async (record) => {
      const control = record.control;
      if (control === undefined || record.ended) return;
      const wasDetached = record.detached === true;
      record.detached = true;
      let wake!: () => void;
      const ended = new Promise<void>((resolve) => {
        wake = resolve;
      });
      (record.endWaiters ??= []).push(wake);
      let timer: ReturnType<typeof setTimeout> | undefined;
      try {
        await client.detach(control);
        await Promise.race([
          ended,
          new Promise<void>((_, reject) => {
            timer = setTimeout(
              () =>
                reject(
                  new Error("The previous tmux client has not confirmed detaching. Try again."),
                ),
              3000,
            );
          }),
        ]);
      } catch (error) {
        if (error instanceof SessionCommandError && error.code === "not_found") {
          if (record.control === control) {
            record.control = undefined;
            record.ended = true;
          }
          return;
        }
        if (record.control === control) record.detached = wasDetached;
        throw error;
      } finally {
        clearTimeout(timer);
        record.endWaiters = record.endWaiters?.filter((waiter) => waiter !== wake);
      }
    });
    const results = await Promise.allSettled(work);
    const failure = results.find((result) => result.status === "rejected");
    if (failure) throw failure.reason;
  }

  /**
   * The person dismissed the notice: for the windows split now. A window that
   * collapses and splits again is a new notice. O(w).
   */
  dismissSplit(tabId: string): void {
    const record = this.#recordOfTab(tabId);
    if (!record?.splits || record.splits.size === 0) return;
    for (const state of record.splits.values()) state.dismissed = true;
    this.#publish();
  }

  /**
   * Open full tmux view: the control client detaches and the session attaches
   * again, which picks tmux's own client in a PTY for a session with a split
   * window (ADR 0044, path B). It waits for the client to end first, so the
   * end it causes is not taken for one that needs a new attach. `false` when
   * the tab has no control client to detach. O(P).
   */
  async openFullView(tabId: string): Promise<boolean> {
    const record = this.#recordOfTab(tabId);
    const opener = record && this.#livePane(record);
    if (!record || opener === undefined || record.control === undefined) return false;
    const notice = record.splits && new Map(record.splits);
    // Window choices still waiting on the host are outdated from here: what
    // they answer later touches neither the panes nor the focus.
    record.selection += 1;
    record.splits?.clear();
    let wake: (() => void) | undefined;
    const ended = new Promise<void>((resolve) => {
      wake = resolve;
      (record.endWaiters ??= []).push(resolve);
    });
    const done = this.detach(opener);
    if (!done) {
      record.splits = notice;
      return false;
    }
    await done;
    // The client's end is announced a round trip later; a host that never
    // answers does not hold the person back for more than a moment, and the
    // wait stops when the end comes.
    let timer: ReturnType<typeof setTimeout> | undefined;
    const late = new Promise<void>((resolve) => {
      timer = setTimeout(resolve, 3000);
    });
    await Promise.race([ended, late]);
    clearTimeout(timer);
    record.endWaiters = record.endWaiters?.filter((w) => w !== wake);
    // The pane to attach again is the tab's now: a window chosen during the
    // wait may have replaced the one the handoff began with.
    const current = this.#owns(record) ? this.#livePane(record) : undefined;
    if (current === undefined || !this.attachAgain(current)) {
      record.splits = notice;
      this.#host.notify(
        `${record.label}: could not open the full tmux view, the tab changed meanwhile. Try Open full tmux view again.`,
      );
      this.#publish();
      return false;
    }
    return true;
  }

  /** A pane of `record` that holds a terminal now: the one that opened it, else a shown one. O(P). */
  #livePane(record: Record): PaneId | undefined {
    return [record.primary, ...record.shown.values()].find((p) => this.#host.workspace.terminal(p));
  }

  /**
   * The canonical key string (`hostId\0instance\0runtimeId`) of `paneId`'s
   * runtime session, so a multi-pane tab can deduplicate End calls. O(K).
   */
  sessionKeyOf(paneId: PaneId): string | undefined {
    const record = this.#recordOf(paneId);
    if (record) return keyText(record.hostId, record.key);
    const spec = this.#host.workspace.terminal(paneId)?.spec;
    return spec?.kind === "runtime" ? keyText(spec.hostId, spec.key) : undefined;
  }

  #report(message: string): void {
    if (this.#host.toast) this.#host.toast(message);
    else this.#host.notify(message);
  }

  /**
   * Ends the runtime session belonging to `paneId` using its verified key and
   * witness, guarding against duplicate ends of the same key. Never claims
   * success on `alreadyGone` or failed/unconfirmed outcomes. O(K).
   */
  async end(paneId: PaneId, onPrompt?: PromptHandler): Promise<EndOutcome> {
    const record = this.#recordOf(paneId);
    const spec = this.#host.workspace.terminal(paneId)?.spec;
    if (record?.detached) return { kind: "none" };
    // The old client's exit is not proof the current session ended: a reattach
    // in progress or failed leaves `ended` set from that old client, so End
    // still goes through the verified client.end path.
    if (record?.ended && record.reattaching === undefined) return { kind: "none" };
    const target = record
      ? { hostId: record.hostId, label: record.label, key: record.key, witness: record.witness }
      : spec?.kind === "runtime" && spec.detached !== true
        ? { hostId: spec.hostId, label: spec.label, key: spec.key, witness: spec.witness }
        : undefined;
    if (!target) return { kind: "none" };
    const id = keyText(target.hostId, target.key);
    const inflight = this.#ending.get(id);
    if (inflight) return inflight;
    const client = this.#host.client;
    if (!client) {
      const message = `${target.label}: could not confirm the session ended; the next scan decides`;
      this.#report(message);
      return { kind: "failed", message };
    }
    const run = (async (): Promise<EndOutcome> => {
      try {
        const view = await client.end(target.hostId, target.key, target.witness, onPrompt);
        if (view === "alreadyGone") {
          if (record) {
            record.ended = true;
            record.endedByUs = true;
          }
          this.#report(`${target.label}: the session had already ended on the host`);
          return { kind: "alreadyGone" };
        }
        if (record) {
          record.ended = true;
          record.endedByUs = true;
        }
        return { kind: "requested" };
      } catch (error: unknown) {
        if (error instanceof SessionCommandError && error.code === "cancelled") {
          return { kind: "cancelled" };
        }
        const message = `${target.label}: could not confirm the session ended; the next scan decides`;
        this.#report(message);
        return { kind: "failed", message };
      } finally {
        this.#ending.delete(id);
      }
    })();
    this.#ending.set(id, run);
    return run;
  }

  /**
   * The one question every way of attaching a session again asks first:
   * whether the person detached it on purpose. The intent lives on the tab's
   * record, and only the explicit Attach, or Try again, clears it. A pane's
   * own reconnect after a lost link, the handler for an ended client and the
   * return of a link all go through here. O(P).
   */
  mayReattach(paneId: PaneId): boolean {
    const record = this.#recordOf(paneId);
    return record?.detached !== true && record?.endedByUs !== true;
  }

  /** The pane of the focused tab that belongs to a detached session. */
  detachedPane(paneId: PaneId): PaneId | undefined {
    const record = this.#recordOf(paneId);
    return record?.detached === true ? paneId : undefined;
  }

  /**
   * The explicit Attach of a detached tab: the key and witness again. `false`
   * when it did not attach: a pane that belongs to no session says so, loudly,
   * and one whose session is not detached has nothing to attach.
   */
  attachAgain(paneId: PaneId): boolean {
    const record = this.#recordOf(paneId);
    if (!record) {
      this.#host.notify("tmux: this tab has no session to attach again");
      return false;
    }
    if (!record.detached) return false;
    record.detached = false;
    this.onKeptChange?.();
    this.reattach(paneId);
    return true;
  }

  /**
   * The control client of `record` ended and its tab is still open: the pane
   * that opened it, or the first one shown, is replaced by a pane that
   * attaches the key, so the next open uses a new control. `false` when the
   * tab has no pane left to replace. O(P).
   */
  #reattachEnded(record: Record): boolean {
    const { workspace } = this.#host;
    const pane = [record.primary, ...record.shown.values()].find((p) => workspace.terminal(p));
    if (pane === undefined) return false;
    this.reattach(pane);
    return record.reattaching !== undefined;
  }

  /**
   * A failed window pane asks to try again. Its client may have ended, and an
   * ended control is never opened again: the tab attaches its key instead.
   * `false` when the client is alive and the pane may simply open again.
   */
  retryPane(paneId: PaneId): boolean {
    const record = this.#recordOf(paneId);
    if (!record || record.control !== undefined) return false;
    // Try again on a detached session is the explicit attach.
    if (record.detached === true) this.onKeptChange?.();
    record.detached = false;
    this.reattach(paneId);
    return record.reattaching !== undefined;
  }

  /**
   * Shows `window` under a window bar, keeping the other windows' output in
   * tmux. The window is looked up by its id on the host first, and the pane
   * that answers is the one shown: the pane id a bar entry holds is a copy
   * that another client may have made stale, and is never used to attach.
   */
  switchWindow(
    tabId: string,
    window: number,
  ): Promise<"shown" | "gone" | "unavailable" | "superseded"> {
    return this.showWindow(tabId, { window });
  }

  /** Puts `window`, whose entry holds the pane as it is now, in the place of the one shown. O(w). */
  #show(record: Record, window: number): void {
    if (!this.#bar(record)) return;
    const view = record.windows.find((w) => w.window === window);
    const was = record.active;
    if (!view || was === undefined || was === window) return;
    const pane = record.shown.get(was);
    if (!pane) return;
    record.active = window;
    record.shown.delete(was);
    const fresh = this.#host.workspace.replacePane(pane, this.#specFor(record, view), (t) =>
      settled(t),
    );
    if (fresh) {
      this.#made(record, fresh);
      this.#swap(record, window, pane, fresh);
    } else {
      record.active = was;
      record.shown.set(was, pane);
    }
    this.#publish();
  }

  /** The tab of `key` that the person detached, and a pane of it. O(P). */
  /** The tab of a Herdr key that waits for the person, with its terminal. O(P). */
  #waitingTab(
    hostId: string,
    key: SessionKeyView,
  ): { tab: Tab; terminal: TerminalController } | undefined {
    const record = this.#byKey.get(keyText(hostId, key));
    if (!record || record.ended) return undefined;
    const { workspace } = this.#host;
    for (const pane of [record.primary, ...record.shown.values()]) {
      const terminal = workspace.terminal(pane);
      const status = terminal?.getStatus();
      if (!terminal || status?.kind !== "failed" || status.waiting !== true) continue;
      const tab = workspace.getSnapshot().tabs.find((t) => paneIds(t.root).includes(pane));
      if (tab) return { tab, terminal };
    }
    return undefined;
  }

  #detachedTab(hostId: string, key: SessionKeyView): { tab: Tab; pane: PaneId } | undefined {
    const record = this.#byKey.get(keyText(hostId, key));
    if (record?.detached !== true) return undefined;
    const { workspace } = this.#host;
    const pane = [record.primary, ...record.shown.values()].find((p) => workspace.terminal(p));
    if (pane === undefined) return undefined;
    const tab = workspace.getSnapshot().tabs.find((t) => paneIds(t.root).includes(pane));
    return tab ? { tab, pane } : undefined;
  }

  /**
   * A page of the windows of the session `tabId` shows, from the host now:
   * the list behind the bar's overflow control, for the windows it does not
   * list. `undefined` when the tab has no control client to ask. O(1).
   */
  async windowsPage(
    tabId: string,
    query: string,
    offset: number,
    limit: number,
    offered?: string,
  ): Promise<{ total: number; matched: number; windows: TabWindowView[] } | undefined> {
    const record = this.#recordOfTab(tabId);
    const client = this.#host.client;
    if (!record || record.control === undefined || !client) return undefined;
    // A list asks for the client it was opened under, and gets nothing from
    // another one.
    if (offered !== undefined && offered !== clientKey(record)) return undefined;
    const control = record.control;
    const page = await client.windowsPage(control, query, offset, limit);
    // The client may have been replaced while the host answered: its page is
    // not this one's.
    if (record.control !== control) return undefined;
    record.total = Math.max(page.total, record.windows.length);
    this.#publish();
    return {
      total: page.total,
      matched: page.matched,
      windows: page.windows.map(cleaned),
    };
  }

  /**
   * Shows a window the bar does not list, one a page offered. The tab keeps
   * at most 256 windows: the bar's last one that is not shown makes room, and
   * the window is then shown like any other. The host is asked first, and
   * tracks the window again if later pages dropped it: what a list offered is
   * shown, or the answer is `gone` and nothing changes. `unavailable` when the
   * tab has no client now. O(w).
   */
  async showWindow(
    tabId: string,
    offered: { window: number },
    from?: string,
  ): Promise<"shown" | "gone" | "unavailable" | "superseded"> {
    const record = this.#recordOfTab(tabId);
    const client = this.#host.client;
    if (!record || record.control === undefined || !client) return "unavailable";
    // The window was offered under a client. Under any other it is refused
    // before anything is asked or replaced: its pane id means nothing here.
    if (from !== undefined && from !== clientKey(record)) return "unavailable";
    const control = record.control;
    // Taken before anything is awaited: a later choice of any window, from the
    // bar or the list, outdates this one wherever it is when the host answers.
    record.selection += 1;
    const mine = record.selection;
    let view: TabWindowView;
    try {
      view = await client.resolveWindow(control, offered.window);
    } catch (error) {
      if (record.selection !== mine) return "superseded";
      if (error instanceof SessionCommandError && error.code === "window_gone") {
        // Closed on the host: its entry goes, and the count with it.
        const listed = record.windows.length;
        record.windows = record.windows.filter((w) => w.window !== offered.window);
        if (record.windows.length < listed) {
          record.total = Math.max(record.windows.length, record.total - 1);
        }
        this.#publish();
        return "gone";
      }
      throw error;
    }
    // A newer choice was made while the host answered: this answer touches
    // neither the record, the bar nor the focus.
    if (record.selection !== mine) return "superseded";
    // The client may have ended or been replaced while the host answered.
    if (record.control !== control || !this.#owns(record)) return "unavailable";
    // The entry takes the pane and the name the host answered with, whether it
    // was there or not: a copy made earlier may be of a pane that is retired.
    const known = record.windows.findIndex((w) => w.window === view.window);
    const fresh = cleaned(view);
    let replaced = false;
    if (known >= 0) {
      replaced = record.windows[known]?.pane !== fresh.pane;
      record.windows[known] = fresh;
    } else {
      if (record.windows.length >= MAX_WINDOWS) {
        const at = record.windows.findLastIndex(
          (w) => w.window !== record.active && !record.shown.has(w.window),
        );
        if (at < 0) return "unavailable";
        record.windows.splice(at, 1);
      }
      record.windows.push(fresh);
    }
    this.#publish();
    // The window is the one shown, under a pane that was replaced: it shows the
    // new pane in its place.
    const shownPane = record.shown.get(view.window);
    if (replaced && shownPane !== undefined) {
      this.#showAgain(record, view.window, shownPane);
      return "shown";
    }
    this.#show(record, view.window);
    return "shown";
  }

  /** The record whose panes are in tab `tabId`. O(K * P). */
  #recordOfTab(tabId: string): Record | undefined {
    const tab = this.#host.workspace.tab(tabId);
    if (!tab) return undefined;
    const inTab = new Set(paneIds(tab.root));
    return [...this.#byKey.values()].find((r) =>
      [...r.shown.values()].some((pane) => inTab.has(pane)),
    );
  }

  /** Opens a tab for a session by its key: attach only, never create. */
  open(
    hostId: string,
    label: string,
    key: SessionKeyView,
    witness: number,
    placement: Placement,
    origin: { readonly session?: string; readonly space?: string } = {},
  ): Opened & { selected: boolean } {
    const existing = this.openTab(hostId, key);
    if (existing) {
      this.#host.workspace.activateTab(existing.id);
      return { ok: true, selected: true };
    }
    // A Herdr tab of this key that waits for the person (ADR 0044) is the one
    // to attach: the person chose it, so it checks the session now.
    const waiting = this.#waitingTab(hostId, key);
    if (waiting) {
      this.#host.workspace.activateTab(waiting.tab.id);
      const { session, space } = origin;
      waiting.terminal.rescanHerdr(
        session === undefined ? undefined : { session, ...(space === undefined ? {} : { space }) },
      );
      return { ok: true, selected: true };
    }
    // The tab of this key that the person detached is the one to attach: a
    // second tab for the key would leave it behind, dead, beside the new one.
    const detached = this.#detachedTab(hostId, key);
    if (detached) {
      this.#host.workspace.activateTab(detached.tab.id);
      this.attachAgain(detached.pane);
      return { ok: true, selected: true };
    }
    const opened = this.#host.workspace.newTab(placement, {
      kind: "runtime",
      hostId,
      label,
      key,
      witness,
      ...(origin.session === undefined ? {} : { session: origin.session }),
      ...(origin.space === undefined ? {} : { space: origin.space }),
    });
    return { ...opened, selected: false };
  }

  /** The tab of a session that is already open, for a backend that said so. */
  select(hostId: string, key: SessionKeyView): boolean {
    const tab = this.openTab(hostId, key);
    if (!tab) return false;
    this.#host.workspace.activateTab(tab.id);
    return true;
  }

  /**
   * A new session in the place of the one that pane held: a new tab with the
   * same placement, in the folder of its project. The old tab stays.
   */
  newSession(paneId: PaneId, hostId: string, label: string): Opened {
    const { workspace } = this.#host;
    const tab = workspace.getSnapshot().tabs.find((t) => paneIds(t.root).includes(paneId));
    const folder = tab ? this.#host.folderOf(tab, hostId) : undefined;
    const placement: Placement = tab
      ? { host: tab.host, project: tab.project, kind: tab.kind }
      : { host: null, project: "home", kind: "terminal" };
    return workspace.newTab(placement, {
      kind: "runtime-new",
      hostId,
      label,
      ...(folder === undefined ? {} : { folder }),
    });
  }

  /** Closes what a closed tab opened: the client is told to detach. */
  #prune(): void {
    const { workspace } = this.#host;
    for (const [text, record] of this.#byKey) {
      const panes = [record.primary, ...record.shown.values()];
      if (panes.some((pane) => workspace.terminal(pane))) continue;
      this.#byKey.delete(text);
      const { control } = record;
      if (control !== undefined && !record.ended) {
        this.#host.client?.detach(control).catch(() => undefined);
      }
    }
    // Capacity freed: a session that could not show all its windows tries again.
    const count = workspace.paneCount;
    if (!this.#reconciling && count < this.#lastPaneCount) {
      this.#lastPaneCount = count;
      for (const record of this.#byKey.values()) {
        if (record.degraded !== true || record.ended) continue;
        record.degraded = false;
        this.#reconcile(record);
      }
    } else if (!this.#reconciling) {
      this.#lastPaneCount = count;
    }
    this.#publish();
  }

  #publish(): void {
    const next = new Map<string, RuntimeBar>();
    const { workspace } = this.#host;
    for (const record of this.#byKey.values()) {
      if (record.ended || !this.#bar(record)) continue;
      const panes = new Set(record.shown.values());
      const tab = workspace
        .getSnapshot()
        .tabs.find((t) => paneIds(t.root).some((pane) => panes.has(pane)));
      if (!tab || record.active === undefined) continue;
      next.set(tab.id, {
        label: record.label,
        windows: record.windows.map((w) => ({ window: w.window, name: w.name })),
        active: record.active,
        more: Math.max(0, record.total - record.windows.length),
        client: clientKey(record),
      });
    }
    const splits = new Map<string, readonly number[]>();
    for (const record of this.#byKey.values()) {
      if (record.ended || record.control === undefined || !record.splits) continue;
      const open = [...record.splits]
        .filter(([, state]) => !state.dismissed)
        .map(([window]) => window)
        .toSorted((a, b) => a - b);
      if (open.length === 0) continue;
      const panes = new Set([record.primary, ...record.shown.values()]);
      const tab = workspace
        .getSnapshot()
        .tabs.find((t) => paneIds(t.root).some((pane) => panes.has(pane)));
      if (tab) splits.set(tab.id, open);
    }
    const keys = new Set(this.#byKey.keys());
    const keysSame = keys.size === this.#keys.size && [...keys].every((k) => this.#keys.has(k));
    if (!keysSame) this.#keys = keys;
    const tabSessions = new Map<string, string>();
    {
      const tabs = workspace.getSnapshot().tabs;
      for (const [text, record] of this.#byKey) {
        const panes = new Set([record.primary, ...record.shown.values()]);
        const tab = tabs.find((t) => paneIds(t.root).some((pane) => panes.has(pane)));
        if (tab && !tabSessions.has(tab.id)) tabSessions.set(tab.id, text);
      }
    }
    const tabsSame =
      tabSessions.size === this.#tabSessions.size &&
      [...tabSessions].every(([id, text]) => this.#tabSessions.get(id) === text);
    if (!tabsSame) this.#tabSessions = tabSessions;
    const waiting = new Set<string>();
    for (const [text, record] of this.#byKey) {
      this.#watch(text, record);
      if (this.#waits(record)) waiting.add(text);
    }
    const waitingSame =
      waiting.size === this.#waiting.size && [...waiting].every((k) => this.#waiting.has(k));
    if (!waitingSame) this.#waiting = waiting;
    const splitsSame =
      this.#splits.size === splits.size &&
      [...splits].every(([id, windows]) => {
        const old = this.#splits.get(id);
        return old?.length === windows.length && old.every((w, i) => w === windows[i]);
      });
    if (!splitsSame) this.#splits = splits;
    const before = this.#bars;
    const same =
      before.size === next.size &&
      [...next].every(([id, bar]) => {
        const old = before.get(id);
        return (
          old !== undefined &&
          old.active === bar.active &&
          old.more === bar.more &&
          old.client === bar.client &&
          old.label === bar.label &&
          old.windows.length === bar.windows.length &&
          old.windows.every(
            (w, i) => w.name === bar.windows[i]?.name && w.window === bar.windows[i]?.window,
          )
        );
      });
    if (same && splitsSame && keysSame && tabsSame && waitingSame) return;
    this.#bars = same ? this.#bars : next;
    for (const listener of this.#listeners) listener();
  }

  /**
   * Read-only snapshot of `paneId`'s runtime session record for Session info.
   * O(K + P + W) for K records, P panes and W windows.
   */
  runtimeInfo(paneId: PaneId): RuntimeSessionState | undefined {
    let record: Record | undefined;
    for (const candidate of this.#byKey.values()) {
      if (
        candidate.primary === paneId ||
        candidate.reattaching === paneId ||
        [...candidate.shown.values()].includes(paneId)
      ) {
        record = candidate;
        break;
      }
    }
    if (!record) return undefined;
    const { workspace } = this.#host;
    const terminal =
      workspace.terminal(record.reattaching ?? record.primary) ?? workspace.terminal(paneId);
    const status = terminal?.getStatus().kind;
    let attachState: AttachState;
    if (record.detached === true) attachState = "Detached";
    else if (record.endedByUs === true) attachState = "Ended";
    else if (record.reattaching !== undefined && status === "starting") attachState = "Reattaching";
    else if (record.reattaching !== undefined && status === "failed") attachState = "Failed";
    else if (record.ended) attachState = "Ended";
    else if (status === "cached") attachState = "Disconnected";
    else if (record.control !== undefined || (record.path === "pty" && status === "running")) {
      attachState = "Attached";
    } else if (status === "starting") {
      attachState = record.path === undefined ? "Attaching" : "Reattaching";
    } else if (status === "failed") attachState = "Failed";
    else if (record.path === "control") attachState = "Disconnected";
    else if (status === "exited") attachState = "Ended";
    else attachState = "Unknown";

    // Control-mode data is control-only: on the PTY path the control client is
    // gone, so its windows would be stale. Report none, and Session info falls
    // through to the verified inventory.
    const pty = record.path === "pty";
    return {
      hostId: record.hostId,
      label: record.label,
      key: record.key,
      witness: record.witness,
      path: record.path,
      control: record.control,
      windows: pty ? [] : [...record.windows],
      total: pty ? 0 : record.total,
      active: pty ? undefined : record.active,
      shownWindows: pty
        ? []
        : [...record.shown.entries()].map(([window, pane]) => ({ window, pane })),
      attachState,
    };
  }
}
