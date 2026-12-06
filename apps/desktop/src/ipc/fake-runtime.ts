// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

// An in-memory tmux for the e2e build and the unit tests. It keeps the rules
// of the backend the view depends on: an attach checks the runtime instance,
// the session id and the witness before it opens anything; a key is held by
// one client at a time; a session whose windows hold one pane attaches in
// control mode and any other uses tmux's own client; a window that is shown
// again draws what it showed before; and every command is recorded, so a test
// can assert that nothing but an explicit create ever creates.

import { readSeed, type FakeSession, type FakeWindow } from "./fake-seed.ts";
export type { FakeSession, FakeWindow } from "./fake-seed.ts";
import type { MigrationNoticeClient } from "./migration-notice.ts";
import { fakeHostAddress } from "./fake-hosts.ts";
import { FAKE_SESSIONS, OUTSIDE, registerFakeRuntimeInventory } from "./fake-inventory.ts";
import { fakeHostAuth, fakeShellMarks } from "./fake.ts";
import {
  type EndView,
  type GridSize,
  type PromptHandler,
  type RuntimeClient,
  SessionCommandError,
  type SessionEvents,
  type SessionSpec,
  type TabWindowView,
  type TerminalSession,
  type TopologyView,
} from "./sessions.ts";
import type { CommandError, SessionInventoryView } from "./bindings.ts";

/** The pane a window shows now: its first, or the one that replaced it. */
const paneOf = (w: FakeWindow): number => w.pane ?? w.index + 1;

interface HostState {
  instance: string;
  running: boolean;
  nextId: number;
  clock: number;
  sessions: FakeSession[];
  /** What each window drew, by session id and window index. */
  transcripts: Map<string, string>;
  /** The session each creation token made. */
  tokens: Map<string, string>;
}

interface Client {
  host: string;
  session: string;
  topology: ((event: TopologyView) => void) | undefined;
  /** Panes shown now. */
  shown: Set<number>;
  /** Windows past the first 256 that a page or a lookup made trackable, oldest first. */
  extras: number[];
  /** Attaches of a pane another session still shows, waiting for it to go. */
  waiting: Map<number, Set<() => void>>;
  alive: boolean;
}

declare global {
  /** Controls of the fake tmux for tests: set up by this module in the e2e build. */
  var tauminusFakeRuntime: typeof fakeRuntimeControls | undefined;
}

const hosts = new Map<string, HostState>();
/** Keys with a live client: `host key`. */
const held = new Map<string, () => void>();
/** The backend's grace with no pane shown while windows remain. */
const UNSEEN_GRACE_MS = 10_000;
/** How long the backend waits for the session showing a pane to close. */
const PANE_RELEASE_WAIT_MS = 5_000;
/** The round trip between a detach and tmux's `%exit` that ends the client. */
const EXIT_DELAY_MS = 15;
const graceTimers = new Set<ReturnType<typeof setTimeout>>();
/** What ends each live pane of a host when its link is lost, by host. */
const losers = new Map<string, Set<() => void>>();

function onLoss(hostId: string, lose: () => void): () => void {
  let set = losers.get(hostId);
  if (!set) {
    set = new Set();
    losers.set(hostId, set);
  }
  set.add(lose);
  return () => set.delete(lose);
}
/** A Herdr terminal of the fake host, by its address. */
export interface FakeHerdrTerminal {
  id: string;
  name: string;
  /** The Herdr space its label names. */
  space?: string;
  /** Its creation time, in milliseconds, as Herdr reports it. */
  witness: number;
}
/** The Herdr core of each host that has one: its instance and terminals. */
const herdrCores = new Map<string, { instance: string; terminals: FakeHerdrTerminal[] }>();
const controls = new Map<number, Client>();
let nextControl = 1;
/** One entry per command the app sent, in order: `attach $0`, `create work`, and so on. */
const log: string[] = [];
let checkFailure: string | null = null;
/** Window lookups wait for `releaseResolves`. */
let holdingResolves = false;
/** Runs between a pane being chosen for a window and the attach, as another client acts then. */
let beforeAttach: ((control: number, window: number) => void) | undefined;
const resolveWaiters: (() => void)[] = [];
/** Page requests wait for `releasePages`. */
let holdingPages = false;
const pageWaiters: (() => void)[] = [];
/** The next create makes its session, and its reply is lost. */
let loseCreateReply = false;
let createReplyGate: Promise<void> | undefined;
/** The next detach request is sent, and its end never arrives. */
let loseDetach = false;
/** Detach ends are held, as tmux's `%exit` that comes late, until released. */
let holdingEnds = false;
const heldEnds: (() => void)[] = [];
/** The next create's first pane fails to attach, after its reply came. */
let failFirstPaneAttach = false;
/** One-shot override for the next `end` call: `alreadyGone` or a command error. */
let endOverride: "alreadyGone" | { code: CommandError["code"]; message: string } | null = null;

function fail(code: CommandError["code"], message: string): SessionCommandError {
  return new SessionCommandError({ code, message });
}

function seeded(): FakeSession[] {
  return FAKE_SESSIONS.map((s) => ({
    id: s.id,
    name: s.name,
    witness: s.witness ?? 0,
    attached: s.attached,
    windows: s.windows.map((w) => ({
      index: w.index,
      name: w.name,
      panes: w.panes,
      startDir: w.startDir,
      currentDir: w.currentDir,
    })),
  }));
}

function host(id: string): HostState {
  let state = hosts.get(id);
  if (!state) {
    const seed = readSeed()?.runtimes?.[id];
    state = {
      instance: seed?.instance ?? "tmux:4242:1700000000",
      running: true,
      nextId: 10,
      clock: 1_700_000_200,
      sessions: seed ? structuredClone(seed.sessions) : seeded(),
      transcripts: new Map(),
      tokens: new Map(),
    };
    hosts.set(id, state);
  }
  return state;
}

const keyOf = (hostId: string, instance: string, id: string) =>
  `${hostId}\u0000${instance}\u0000${id}`;

/** A saved host's terminal and agent launchers create sessions in the same runtime. */
function createSession(state: HostState, name: string, folder?: string): FakeSession {
  if (state.sessions.some((session) => session.name === name))
    throw fail("already_exists", `a tmux session named ${name} exists`);
  state.running = true;
  const session: FakeSession = {
    id: `$${state.nextId++}`,
    name,
    witness: ++state.clock,
    windows: [
      {
        index: 0,
        name: "shell",
        panes: 1,
        ...(folder ? { startDir: folder, currentDir: folder } : {}),
      },
    ],
  };
  state.sessions.push(session);
  return session;
}

export function createFakeAgentSession(hostId: string, cli: string, folder: string | null) {
  const state = host(hostId);
  const session = createSession(state, `tauminus-${cli}-${state.nextId}`, folder ?? undefined);
  return { hostId, instance: state.instance, runtimeId: session.id };
}

/** Most windows the backend tracks and lists for the bar; the rest are paged. */
const MAX_WINDOWS = 256;
/** Most windows one page holds. */
const MAX_PAGE = 100;
/** Most windows past the first 256 a client tracks at once. */
const EXTRA_TRACKED = 128;

/**
 * As the backend: a window past the first 256 is tracked once a page offered
 * it or a lookup found it, the oldest that is not shown making room. A pane
 * that is not tracked cannot be shown.
 */
function trackExtra(client: Client, index: number) {
  if (index < MAX_WINDOWS || client.extras.includes(index)) return;
  client.extras.push(index);
  while (client.extras.length > EXTRA_TRACKED) {
    const at = client.extras.findIndex((n) => !client.shown.has(n));
    if (at < 0) break;
    client.extras.splice(at, 1);
  }
}

/** The windows the bar lists: the first 256, as the backend's attach gives them. */
function windowViews(session: FakeSession): TabWindowView[] {
  return session.windows
    .slice(0, MAX_WINDOWS)
    .map((w) => ({ window: w.index, pane: paneOf(w), name: w.name }));
}

/** What tests may change in, or read from, the fake tmux. */
export const fakeRuntimeControls = {
  /** Every command sent, in order. */
  commands: () => [...log],
  reset() {
    hosts.clear();
    herdrCores.clear();
    held.clear();
    for (const timer of graceTimers) clearTimeout(timer);
    graceTimers.clear();
    losers.clear();
    controls.clear();
    log.length = 0;
    checkFailure = null;
    loseCreateReply = false;
    createReplyGate = undefined;
    loseDetach = false;
    holdingEnds = false;
    heldEnds.length = 0;
    failFirstPaneAttach = false;
    holdingPages = false;
    pageWaiters.length = 0;
    holdingResolves = false;
    beforeAttach = undefined;
    resolveWaiters.length = 0;
    endOverride = null;
    nextControl = 1;
    fakeShellMarks.reset();
  },
  /** Panes that open from here on hold their first screen's mark. */
  holdMarks: () => fakeShellMarks.hold(),
  /** The marks held go out, in the order the panes drew. */
  releaseMarks: () => fakeShellMarks.release(),
  /** The host runs a Herdr core with `terminals`; its instance is `herdr:core`. */
  herdr(hostId: string, terminals: FakeHerdrTerminal[]) {
    herdrCores.set(hostId, { instance: "herdr:core", terminals: terminals.map((t) => ({ ...t })) });
  },
  /** The server restarts: another instance, no sessions, ids from `$0` again. */
  restart(hostId: string) {
    const state = host(hostId);
    const pid = Number(state.instance.split(":")[1]) + 1;
    state.instance = `tmux:${pid}:${1_700_000_000 + pid}`;
    state.sessions = [];
    state.nextId = 0;
    state.running = true;
  },
  /** Every host's server restarts. */
  restartAll() {
    for (const id of hosts.keys()) fakeRuntimeControls.restart(id);
  },
  /** A session ends on the host. */
  end(hostId: string, id: string) {
    const state = host(hostId);
    state.sessions = state.sessions.filter((s) => s.id !== id);
    if (state.sessions.length === 0) state.running = false;
  },
  /** Another session takes the id of the one that was there. */
  replace(hostId: string, id: string, name: string, windows: FakeWindow[]) {
    const state = host(hostId);
    state.clock += 1;
    state.sessions = [
      ...state.sessions.filter((s) => s.id !== id),
      { id, name, witness: state.clock, windows },
    ];
  },
  /** A session of the test's own on the host. */
  add(hostId: string, session: FakeSession) {
    const state = host(hostId);
    state.sessions = [...state.sessions.filter((s) => s.id !== session.id), session];
    state.running = true;
  },
  /**
   * The SSH link of a host drops: every client of it ends as the backend
   * ends them, with the link lost. The sessions stay on the host.
   */
  loseLink(hostId: string) {
    const lose = [...(losers.get(hostId) ?? [])];
    losers.delete(hostId);
    for (const end of lose) end();
  },
  /** A window of a control's session is renamed on the host. */
  remoteRename(control: number, window: number, name: string) {
    const client = controls.get(control);
    if (!client?.alive) return;
    const shown = host(client.host)
      .sessions.find((s) => s.id === client.session)
      ?.windows.find((w) => w.index === window);
    if (shown) shown.name = name;
    client.topology?.({ kind: "renamed", window, name });
  },
  /** A window of a control's session is closed on the host. */
  remoteClose(control: number, window: number) {
    const client = controls.get(control);
    if (!client?.alive) return;
    const session = host(client.host).sessions.find((s) => s.id === client.session);
    if (session) session.windows = session.windows.filter((w) => w.index !== window);
    client.topology?.({ kind: "closed", window });
    client.topology?.({ kind: "total", total: session?.windows.length ?? 0 });
  },
  /** A window closes on the host and the view is not told, as for one the backend does not track. */
  vanish(control: number, window: number) {
    const client = controls.get(control);
    const session = client
      ? host(client.host).sessions.find((s) => s.id === client.session)
      : undefined;
    if (session) session.windows = session.windows.filter((w) => w.index !== window);
  },
  /**
   * Another tmux client splits a window: it holds a second pane, which is the
   * active one, and the pane the view shows stays in it. The backend tells the
   * view once and keeps the pane attached, as the fake does.
   */
  splitWindow(control: number, window: number, newPane: number) {
    const client = controls.get(control);
    if (!client?.alive) return;
    const found = host(client.host)
      .sessions.find((s) => s.id === client.session)
      ?.windows.find((w) => w.index === window);
    if (!found) return;
    const shown = paneOf(found);
    found.panes = 2;
    client.topology?.({ kind: "windowSplit", window, panes: [shown, newPane], shown });
  },
  /** The other client closes the added pane: the window holds one pane again. */
  collapseWindow(control: number, window: number) {
    const client = controls.get(control);
    if (!client) return;
    const found = host(client.host)
      .sessions.find((s) => s.id === client.session)
      ?.windows.find((w) => w.index === window);
    if (!found) return;
    found.panes = 1;
    // A client that ended hears nothing: the host changed on its own.
    if (client.alive) client.topology?.({ kind: "windowUnsplit", window });
  },
  /**
   * Another tmux client replaces the pane of a window and keeps the window. The
   * view is told only when `announce` is set, as for a window the backend does
   * not track: otherwise it holds the pane it had.
   */
  replacePane(control: number, window: number, pane: number, announce = false) {
    const client = controls.get(control);
    if (!client?.alive) return;
    const found = host(client.host)
      .sessions.find((s) => s.id === client.session)
      ?.windows.find((w) => w.index === window);
    if (!found) return;
    found.pane = pane;
    // The backend ends the session of the retired pane, so the new one does not
    // wait for it to close.
    client.shown.delete(window);
    for (const free of client.waiting.get(window) ?? []) free();
    client.waiting.delete(window);
    if (announce) client.topology?.({ kind: "window", window, pane, name: found.name });
  },
  /**
   * Another tmux client swaps the panes of two windows (`swap-pane`): each
   * keeps its place and takes the other's pane. Nothing tells the view.
   */
  swapPanes(control: number, windowA: number, windowB: number) {
    const client = controls.get(control);
    if (!client?.alive) return;
    const windows = host(client.host).sessions.find((s) => s.id === client.session)?.windows;
    const a = windows?.find((w) => w.index === windowA);
    const b = windows?.find((w) => w.index === windowB);
    if (!a || !b) return;
    const paneA = paneOf(a);
    a.pane = paneOf(b);
    b.pane = paneA;
    for (const index of [windowA, windowB]) {
      client.shown.delete(index);
      for (const free of client.waiting.get(index) ?? []) free();
      client.waiting.delete(index);
    }
  },
  /**
   * Gives a session of the host `count` windows in all, named `w<index>`:
   * before it is attached, to test a session past the bar's limit.
   */
  growSession(hostId: string, sessionId: string, count: number, prefix = "w") {
    const session = host(hostId).sessions.find((s) => s.id === sessionId);
    if (!session) return;
    const first = Math.max(-1, ...session.windows.map((w) => w.index)) + 1;
    for (let index = first; session.windows.length < count; index += 1) {
      session.windows.push({ index, name: `${prefix}${index}`, panes: 1 });
    }
  },
  /** Page requests wait, as a slow host answers, until `releasePages`. */
  holdPages(hold: boolean) {
    holdingPages = hold;
    if (!hold) fakeRuntimeControls.releasePages();
  },
  /** Window lookups wait, as a slow host answers, until `releaseResolves`. */
  holdResolves(hold: boolean) {
    holdingResolves = hold;
    if (!hold) fakeRuntimeControls.releaseResolves();
  },
  releaseResolves() {
    for (const answer of resolveWaiters.splice(0)) answer();
  },
  /** `hook` runs once per attach, before the host checks the window's pane. */
  onAttach(hook: ((control: number, window: number) => void) | undefined) {
    beforeAttach = hook;
  },
  /** Answers only the `nth` lookup that waits, in request order, so replies can arrive reversed. */
  releaseResolve(nth: number) {
    resolveWaiters.splice(nth, 1)[0]?.();
  },
  /** How many lookups wait. */
  waitingResolves(): number {
    return resolveWaiters.length;
  },
  /** Answers every page request that waited. */
  releasePages() {
    for (const answer of pageWaiters.splice(0)) answer();
  },
  /** The next create makes its session on the host, and its reply never arrives. */
  loseNextCreateReply() {
    loseCreateReply = true;
  },
  /** The end of a detached client arrives late: held until `releaseEnds`. */
  holdEnds(hold: boolean) {
    holdingEnds = hold;
  },
  /** The held ends of detached clients arrive now. */
  releaseEnds() {
    for (const end of heldEnds.splice(0)) end();
  },
  /** Holds the next new session's reply after the session already exists. */
  holdNextCreateReply(until: Promise<void>) {
    createReplyGate = until;
  },
  /** The next Detach is sent, then the link drops: its end never arrives. */
  loseNextDetach() {
    loseDetach = true;
  },
  /** The link drops after the next create answered, before its first pane attaches. */
  failNextFirstPaneAttach() {
    failFirstPaneAttach = true;
  },
  /** The next check cannot run: it fails with `message`, once. */
  failNextCheck(message: string | null) {
    checkFailure = message;
  },
  /** The next `end` answers with `alreadyGone` or fails with `outcome`, once. */
  failNextEnd(outcome: "alreadyGone" | { code: CommandError["code"]; message: string } | null) {
    endOverride = outcome;
  },
  instance: (hostId: string) => host(hostId).instance,
  sessions: (hostId: string) => host(hostId).sessions.map((s) => Object.assign({}, s)),
  /** The host's server ends a session: its key no longer attaches. */
  endSession(hostId: string, sessionId: string) {
    const state = host(hostId);
    state.sessions = state.sessions.filter((s) => s.id !== sessionId);
  },
  /** The live inventory of `hostId` as a scan sees it. */
  inventory(hostId: string): {
    running: boolean;
    sessions: SessionInventoryView["sessions"];
  } {
    const state = host(hostId);
    return {
      running: state.running,
      sessions: state.sessions.map((s) => ({
        runtime: "tmux",
        instance: state.instance,
        id: s.id,
        witness: s.witness,
        name: s.name,
        attached: held.has(keyOf(hostId, state.instance, s.id)) ? 1 : (s.attached ?? 0),
        windows: s.windows.map((w) => ({
          index: w.index,
          id: w.index,
          name: w.name,
          panes: w.panes,
          startDir: w.startDir === undefined ? "/home/me" : w.startDir,
          currentDir: w.currentDir === undefined ? "/home/me" : w.currentDir,
        })),
        placement: s.placement ?? OUTSIDE,
        space: null,
        metadataUnavailable: false,
        paneDirectories: s.windows
          .filter((w) => w.panes === 1)
          .map((w) => ({
            id: `%${paneOf(w)}`,
            startDir: w.startDir === undefined ? "/home/me" : w.startDir,
            currentDir: w.currentDir === undefined ? "/home/me" : w.currentDir,
          })),
      })),
    };
  },
  /** The fake client of a control, to end the session from the host's side. */
  hostEnds(control: number) {
    const client = controls.get(control);
    client?.topology?.({ kind: "ended", reason: null, lost: false });
  },
};

if (import.meta.env.MODE === "e2e") globalThis.tauminusFakeRuntime = fakeRuntimeControls;
registerFakeRuntimeInventory((hostId) => fakeRuntimeControls.inventory(hostId));

function release(client: Client, key: string) {
  client.alive = false;
  held.delete(key);
}

/**
 * The client's end reaches the view after a round trip, as tmux's `%exit`
 * does: its key is free at once, and the end is announced later.
 */
function announceEnd(client: Client, event: TopologyView) {
  const end = () => {
    client.alive = false;
    setTimeout(() => client.topology?.(event), EXIT_DELAY_MS);
  };
  if (holdingEnds && event.kind === "ended" && event.reason === "detached") heldEnds.push(end);
  else end();
}

/**
 * As the backend's attach of a pane: a pane another session still shows
 * is waited for until that session closes, then refused.
 */
async function paneFree(client: Client, window: number): Promise<void> {
  if (!client.shown.has(window)) return;
  await new Promise<void>((resolve, reject) => {
    const waiters = client.waiting.get(window) ?? new Set();
    client.waiting.set(window, waiters);
    const free = () => {
      clearTimeout(timer);
      resolve();
    };
    const timer = setTimeout(() => {
      waiters.delete(free);
      reject(fail("not_found", "no such tmux pane"));
    }, PANE_RELEASE_WAIT_MS);
    waiters.add(free);
  });
}

/** A shell the fake draws a window in, by the fake shell factory of `fake.ts`. */
/** `drawn`: the shell marks its first screen, as tmux panes do; a Herdr one does not. */
export type NewShell = (
  banner: string,
  record: (text: string) => void,
  drawn?: boolean,
) => TerminalSession;

async function showWindow(
  hostId: string,
  clientId: number,
  window: number,
  pane: number | undefined,
  newShell: NewShell,
  events: SessionEvents,
): Promise<TerminalSession> {
  const client = controls.get(clientId);
  if (!client || !client.alive) throw fail("not_found", "the tmux session ended");
  // A pane another client replaced is retired: it cannot be shown. The log
  // names every pane asked for, so a test sees which was.
  const current = host(hostId)
    .sessions.find((s) => s.id === client.session)
    ?.windows.find((w) => w.index === window);
  log.push(`show ${clientId} ${window} %${pane ?? "?"}`);
  // The window must hold the pane asked for, as the backend checks under its
  // lock: a swap by another client shows as `window_changed`.
  if (current && pane !== undefined && pane !== paneOf(current)) {
    throw fail("window_changed", "that tmux window has another pane now");
  }
  if (window >= MAX_WINDOWS && !client.extras.includes(window)) {
    throw fail("not_found", "no such tmux pane");
  }
  await paneFree(client, window);
  if (!client.alive) throw fail("not_found", "the tmux session ended");
  const state = host(hostId);
  const session = state.sessions.find((s) => s.id === client.session);
  const shown = session?.windows.find((w) => w.index === window);
  if (!session || !shown) throw fail("not_found", "no such tmux pane");
  log.push(`pane ${clientId} ${window}`);
  const slot = `${session.id}\u0000${window}`;
  const before = state.transcripts.get(slot);
  const banner =
    before === undefined ? `window ${window}: ${shown.name}\r\n` : before.replace(/\$ $/, "");
  // The shell prints the banner, and that print is recorded: what it shows
  // again is what it showed, once.
  let text = "";
  client.shown.add(window);
  const inner = newShell(banner, (printed) => {
    text += printed;
    state.transcripts.set(slot, text);
  });
  let hidden = false;
  const hide = () => {
    if (hidden) return;
    hidden = true;
    client.shown.delete(window);
    for (const free of client.waiting.get(window) ?? []) free();
    client.waiting.delete(window);
    // As the backend does: with no pane shown the client stays while windows
    // remain, for a tab that shows another, and detaches when none is left.
    if (client.alive && client.shown.size === 0 && session.windows.length === 0) {
      log.push(`detach ${clientId} (no pane shown)`);
      release(client, keyOf(hostId, state.instance, session.id));
    } else if (client.alive && client.shown.size === 0) {
      // Windows remain: the backend waits its grace for a replacement, and
      // detaches the client if nothing is shown by then.
      const timer = setTimeout(() => {
        graceTimers.delete(timer);
        if (!client.alive || client.shown.size > 0) return;
        log.push(`detach ${clientId} (grace)`);
        release(client, keyOf(hostId, state.instance, session.id));
        announceEnd(client, { kind: "ended", reason: "detached", lost: false });
      }, UNSEEN_GRACE_MS);
      graceTimers.add(timer);
    }
  };
  const close = inner.close.bind(inner);
  inner.close = async () => {
    hide();
    await close();
  };
  const forget = onLoss(hostId, () => {
    hidden = true;
    client.shown.delete(window);
    for (const free of client.waiting.get(window) ?? []) free();
    client.waiting.delete(window);
    if (client.alive) {
      release(client, keyOf(hostId, state.instance, session.id));
      client.topology?.({ kind: "ended", reason: null, lost: true });
    }
    events.onExit(null, true);
  });
  const closing = inner.close.bind(inner);
  inner.close = async () => {
    forget();
    await closing();
  };
  return inner;
}

/**
 * As the backend's Herdr attach (ADR 0044): the core is checked against the
 * key and the witness, then the Herdr client draws the terminal in a PTY.
 */
function herdrAttach(
  spec: Extract<SessionSpec, { kind: "runtime" }>,
  events: SessionEvents,
  newShell: NewShell,
): TerminalSession {
  log.push(`herdr attach ${spec.key.runtimeId}`);
  if (checkFailure !== null) {
    const message = checkFailure;
    checkFailure = null;
    throw fail("check_failed", message);
  }
  const core = herdrCores.get(spec.hostId);
  if (!core) throw fail("unsupported", "Herdr is not installed on this host.");
  if (core.instance !== spec.key.instance) {
    throw fail(
      "session_changed",
      "The Herdr core on this host was reset: it is another core now. This session is gone.",
    );
  }
  const found = core.terminals.find((t) => t.id === spec.key.runtimeId);
  if (!found) throw fail("session_gone", "Session ended on host.");
  if (found.witness !== spec.witness) {
    throw fail(
      "session_changed",
      "Another Herdr terminal now has this address. This session is gone.",
    );
  }
  const key = keyOf(spec.hostId, core.instance, found.id);
  if (held.has(key)) throw fail("already_exists", "this session is already open");
  const shell = newShell(`[herdr ${found.name}]\r\n`, () => {}, false);
  let live = true;
  const end = () => {
    live = false;
    held.delete(key);
  };
  held.set(key, end);
  const forget = onLoss(spec.hostId, () => {
    if (live) end();
    events.onExit(null, true);
  });
  const close = shell.close.bind(shell);
  shell.close = async () => {
    forget();
    if (live) end();
    await close();
  };
  events.runtime?.attached({
    path: "pty",
    key: { instance: core.instance, runtimeId: found.id },
    witness: found.witness,
    herdr: {
      session: found.name,
      ...(found.space === undefined ? {} : { space: found.space }),
    },
    firstScreenMark: false,
  });
  return shell;
}

export const fakeRuntime = {
  async open(
    spec: Extract<SessionSpec, { kind: "runtime" | "runtime-new" }>,
    size: GridSize,
    events: SessionEvents,
    newShell: NewShell,
  ): Promise<TerminalSession> {
    void size;
    const state = host(spec.hostId);
    if (spec.kind === "runtime" && spec.control !== undefined && spec.window !== undefined) {
      const { control, window, pane } = spec;
      beforeAttach?.(control, window);
      try {
        return await showWindow(spec.hostId, control, window, pane, newShell, events);
      } catch (error) {
        // As the real client does once: the window is looked up again by its id
        // and the pane the host reports is attached.
        if (!(error instanceof SessionCommandError) || error.code !== "window_changed") throw error;
        const client = controls.get(control);
        const found = host(spec.hostId)
          .sessions.find((s) => s.id === client?.session)
          ?.windows.find((w) => w.index === window);
        log.push(`resolve ${control} ${window}`);
        if (!found) throw fail("window_gone", "that tmux window no longer exists");
        return await showWindow(spec.hostId, control, window, paneOf(found), newShell, events);
      }
    }
    // The backend answers after a round trip.
    await new Promise((resolve) => setTimeout(resolve, 5));
    const address = fakeHostAddress(spec.hostId);
    if (address !== undefined) {
      await fakeHostAuth({ user: "me", host: address, port: 22 }, events.onPrompt, true);
    }
    if (spec.kind === "runtime" && spec.key.instance.startsWith("herdr:")) {
      return herdrAttach(spec, events, newShell);
    }
    let session: FakeSession;
    let instance = state.instance;
    if (spec.kind === "runtime-new") {
      // Before a create, the host is asked whether an earlier try with this
      // token made the session. A check that cannot run makes nothing.
      if (checkFailure !== null) {
        const message = checkFailure;
        checkFailure = null;
        throw fail("check_failed", message);
      }
      const madeBefore = spec.token === undefined ? undefined : state.tokens.get(spec.token);
      const existing =
        madeBefore === undefined ? undefined : state.sessions.find((s) => s.id === madeBefore);
      if (existing) {
        log.push(`find ${spec.token}`);
        session = existing;
        instance = state.instance;
      } else {
        log.push(`create ${spec.name ?? "(unnamed)"}`);
        if (!state.running) {
          state.running = true;
          state.instance = fakeRuntimeControls.instance(spec.hostId);
        }
        const name = spec.name ?? `tauminus-${state.nextId}`;
        session = createSession(state, name);
        instance = state.instance;
        if (spec.token !== undefined) state.tokens.set(spec.token, session.id);
        const gate = createReplyGate;
        createReplyGate = undefined;
        if (gate) await gate;
        if (loseCreateReply) {
          loseCreateReply = false;
          throw fail("check_failed", "The host did not answer.");
        }
      }
    } else {
      log.push(`attach ${spec.key.runtimeId}`);
      if (checkFailure !== null) {
        const message = checkFailure;
        checkFailure = null;
        throw fail("check_failed", message);
      }
      if (!state.running) {
        throw fail(
          "session_gone",
          "tmux is not running on this host. The session no longer exists.",
        );
      }
      if (spec.key.instance !== state.instance) {
        throw fail(
          "session_changed",
          "The tmux server on this host restarted, or another session now has this id. This session is gone.",
        );
      }
      const found = state.sessions.find((s) => s.id === spec.key.runtimeId);
      if (!found) throw fail("session_gone", "Session ended on host.");
      if (found.witness !== spec.witness) {
        throw fail(
          "session_changed",
          "The tmux server on this host restarted, or another session now has this id. This session is gone.",
        );
      }
      session = found;
    }
    const key = keyOf(spec.hostId, instance, session.id);
    if (held.has(key)) throw fail("already_exists", "this session is already open");
    const info = {
      key: { instance, runtimeId: session.id },
      witness: session.witness,
    };
    if (spec.kind === "runtime-new") {
      // The reply is here: the pane keeps the key before anything attaches.
      events.runtime?.created({ key: info.key, witness: info.witness });
      if (failFirstPaneAttach) {
        failFirstPaneAttach = false;
        throw fail("connect_failed", "The link dropped before the window attached.");
      }
    }
    const split = session.windows.some((w) => w.panes > 1);
    if (split) {
      // tmux's own client draws its layout in one terminal.
      const shell = newShell(
        `[${session.name}] ${session.windows.map((w) => `${w.index}:${w.name}`).join(" ")}\r\n`,
        () => {},
      );
      let live = true;
      const end = () => {
        live = false;
        held.delete(key);
      };
      held.set(key, end);
      const forget = onLoss(spec.hostId, () => {
        if (live) end();
        events.onExit(null, true);
      });
      const close = shell.close.bind(shell);
      shell.close = async () => {
        forget();
        if (live) end();
        await close();
      };
      events.runtime?.attached({
        path: "pty",
        ...info,
        firstScreenMark: true,
        // tmux draws the screen again, then marks it.
        checkScreen: async () => {
          if (live) events.onOutput(new Uint8Array(0));
        },
      });
      return shell;
    }
    const control = nextControl;
    nextControl += 1;
    const client: Client = {
      host: spec.hostId,
      session: session.id,
      topology: events.runtime ? (event) => events.runtime?.topology(event) : undefined,
      shown: new Set(),
      extras: [],
      waiting: new Map(),
      alive: true,
    };
    controls.set(control, client);
    held.set(key, () => release(client, key));
    const windows = windowViews(session);
    const total = session.windows.length;
    const [first] = session.windows;
    if (!first) throw fail("not_found", "the tmux session has no window");
    const shell = await showWindow(
      spec.hostId,
      control,
      first.index,
      paneOf(first),
      newShell,
      events,
    );
    events.runtime?.attached({
      path: "control",
      ...info,
      control,
      windows,
      total,
    });
    return shell;
  },
};

export const fakeRuntimeClient: RuntimeClient = {
  async startHerdr(hostId) {
    log.push(`herdr-start ${hostId}`);
    await new Promise((resolve) => setTimeout(resolve, 5));
  },
  async newWindow(control) {
    const client = controls.get(control);
    if (!client?.alive) throw fail("not_found", "the tmux session ended");
    log.push(`newWindow ${control}`);
    const state = host(client.host);
    const session = state.sessions.find((s) => s.id === client.session);
    if (!session) return;
    const index = Math.max(-1, ...session.windows.map((w) => w.index)) + 1;
    session.windows.push({ index, name: "new", panes: 1 });
    // As the backend: the count first, and the window only when it tracks it.
    client.topology?.({ kind: "total", total: session.windows.length });
    if (session.windows.length <= MAX_WINDOWS) {
      client.topology?.({ kind: "window", window: index, pane: index + 1, name: "new" });
    }
  },
  async resolveWindow(control, window) {
    const client = controls.get(control);
    if (!client?.alive) throw fail("not_found", "the tmux session ended");
    log.push(`resolve ${control} ${window}`);
    if (holdingResolves) await new Promise<void>((resolve) => resolveWaiters.push(resolve));
    const session = host(client.host).sessions.find((s) => s.id === client.session);
    const found = session?.windows.find((w) => w.index === window);
    if (!found) throw fail("window_gone", "that tmux window no longer exists");
    trackExtra(client, found.index);
    return { window: found.index, pane: paneOf(found), name: found.name };
  },
  async windowsPage(control, query, offset, limit) {
    const client = controls.get(control);
    if (!client?.alive) throw fail("not_found", "the tmux session ended");
    log.push(`windows ${control} ${JSON.stringify(query)} ${offset}`);
    const session = host(client.host).sessions.find((s) => s.id === client.session);
    const all = session?.windows ?? [];
    const needle = query.trim().toLowerCase();
    const matching = all.filter(
      (w) => needle === "" || w.name.toLowerCase().includes(needle) || String(w.index) === needle,
    );
    const page = matching
      .slice(offset, offset + Math.min(limit, MAX_PAGE))
      .filter((w) => w.panes === 1);
    if (holdingPages) await new Promise<void>((resolve) => pageWaiters.push(resolve));
    for (const w of page) trackExtra(client, w.index);
    return {
      total: all.length,
      matched: matching.length,
      windows: page.map((w) => ({ window: w.index, pane: paneOf(w), name: w.name })),
    };
  },
  async detach(control) {
    const client = controls.get(control);
    log.push(`detach ${control}`);
    if (loseDetach) {
      loseDetach = false;
      return;
    }
    if (!client?.alive) throw fail("not_found", "the tmux session ended");
    const state = host(client.host);
    // The key is free at once, as the backend marks the client closing; its
    // end comes with tmux's `%exit`, a round trip later.
    if (holdingEnds) {
      // The client lives until its end comes: the key is free, and a window
      // can still be looked up through it, as with the backend's closing flag.
      held.delete(keyOf(client.host, state.instance, client.session));
    } else {
      release(client, keyOf(client.host, state.instance, client.session));
    }
    announceEnd(client, { kind: "ended", reason: "detached", lost: false });
  },
  async end(hostId, key, witness, onPrompt?: PromptHandler): Promise<EndView> {
    log.push(`end ${key.runtimeId}`);
    await new Promise((resolve) => setTimeout(resolve, 5));
    if (endOverride !== null) {
      const next = endOverride;
      endOverride = null;
      if (next === "alreadyGone") return "alreadyGone";
      throw fail(next.code, next.message);
    }
    const address = fakeHostAddress(hostId);
    if (address !== undefined) {
      await fakeHostAuth({ user: "me", host: address, port: 22 }, onPrompt, true);
    }
    const state = host(hostId);
    if (!state.running) return "alreadyGone";
    if (key.instance !== state.instance) {
      throw fail(
        "session_changed",
        "This session changed on the host since it was checked. Nothing was done.",
      );
    }
    const found = state.sessions.find((s) => s.id === key.runtimeId);
    if (!found || found.witness !== witness) {
      throw fail(
        "session_changed",
        "This session changed on the host since it was checked. Nothing was done.",
      );
    }
    state.sessions = state.sessions.filter((s) => s.id !== key.runtimeId);
    if (state.sessions.length === 0) state.running = false;
    const fullKey = keyOf(hostId, state.instance, key.runtimeId);
    for (const client of controls.values()) {
      if (client.host === hostId && client.session === key.runtimeId && client.alive) {
        release(client, fullKey);
        announceEnd(client, { kind: "ended", reason: null, lost: false });
      }
    }
    held.get(fullKey)?.();
    held.delete(fullKey);
    return "requested";
  },
};

/** The migration notice a test sets: shown once, then dismissed. */
let notice: { text: string; identity: string; generation: string } | null = null;
export const fakeMigrationNoticeControls = {
  /** Stores a notice, as a report the backend wrote: `identity` names what it describes. */
  set(text: string | null, identity = text ?? "") {
    const generation = String(Number(notice?.generation ?? 0) + 1);
    notice = text === null ? null : { text, identity, generation };
    fakeMigrationNoticeControls.calls.length = 0;
  },
  calls: [] as string[],
};

export const fakeMigrationNotice: MigrationNoticeClient = {
  async get() {
    fakeMigrationNoticeControls.calls.push("get");
    return notice ? { ...notice } : null;
  },
  // Only the notice that was shown: a compare on its identity and generation.
  async dismiss(shown) {
    fakeMigrationNoticeControls.calls.push("dismiss");
    if (notice?.identity === shown.identity && notice.generation === shown.generation) {
      notice = null;
    }
  },
};
