// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { MAX_PATH_BYTES } from "@/ipc/projects.ts";
import { FitAddon } from "@xterm/addon-fit";
import { SearchAddon } from "@xterm/addon-search";
import { Unicode11Addon } from "@xterm/addon-unicode11";
import { WebLinksAddon } from "@xterm/addon-web-links";
import type { WebglAddon } from "@xterm/addon-webgl";
import { type IMarker, type ITheme, Terminal } from "@xterm/xterm";

import { SerializeAddon } from "@xterm/addon-serialize";

import { snapshot } from "@/features/recording/snapshot.ts";
import type { RecordingView } from "@/ipc/recordings.ts";
import { describePort } from "@/ipc/serial.ts";
import { connectionOf } from "@/features/hosts/host-status.ts";
import { messageOf } from "@/features/hosts/hosts-store.ts";
import {
  type AgentStartView,
  type AnswerSpec,
  type ClipboardAccess,
  type ClipboardGateClient,
  type ErrorClassView,
  type ErrorCode,
  type GridSize,
  type HostLinkClient,
  type LinkView,
  type PromptKind,
  type SessionClient,
  SessionCommandError,
  type SessionSpec,
  type SettingView,
  type TerminalSession,
  type HerdrScreen,
  type RuntimeAttached,
  type RuntimeEvents,
} from "@/ipc/index.ts";

import { ACK_THRESHOLD_BYTES, AckBatcher } from "./ack-batcher.ts";
import {
  type ConfigFeed,
  type TerminalConfig,
  fixedFeed,
  planConfig,
  startOptions,
  takeConfig,
} from "./config.ts";
import {
  CommandGuard,
  type GuardDelivery,
  type GuardRequest,
  type GuardSource,
  atSecretPrompt,
  isPasswordPrompt,
} from "./command-guard.ts";
import type { AutomaticAdmission } from "./auto-input.ts";
import { CommandRecorder, type RecordedCommand } from "./recorder.ts";
import type { ZmodemHub, ZmodemState } from "./zmodem.ts";
import { ShellMarks } from "./shell-marks.ts";
import {
  historySuffix,
  suggestionWord,
  type HistorySuggestionSource,
} from "@/features/complete/history-suggestion.ts";
import { type Suggestion, suggest } from "@/features/complete/match.ts";
import { COMMANDS, loadSpec } from "@/features/complete/specs.ts";
import { tokenize } from "@/features/complete/tokenize.ts";
import { startUnannouncedCompositions } from "./ime.ts";
import { InputQueue, binaryStringToBytes } from "./input-queue.ts";
import { asksToOpen, isOpenableLink } from "./links.ts";
import { type Lane, type OutputScheduler, outputScheduler } from "./output-scheduler.ts";
import {
  MAX_OSC52_PAYLOAD,
  type PasteRequest,
  asPaste,
  defusePaste,
  isMultiLinePaste,
  parseOsc52,
  pasteBody,
  pasteLineCount,
  pastedText,
} from "./paste.ts";
import { type RendererPreference, chooseRenderer } from "./renderer.ts";
import { hardenParser } from "./repeat-guard.ts";
import { ScreenKeys, paintScreen, sameScreen, screenKey } from "./screen-compare.ts";
import { TextareaPin } from "./textarea-pin.ts";
import { webglBudget } from "./webgl-budget.ts";
import { type HighlightSource, Highlighter } from "./highlighter.ts";

/** What xterm.js sends back for a program's query (DA, DSR, OSC colours, DECRQM). */
const TERMINAL_REPLY =
  // oxlint-disable-next-line no-control-regex -- terminal replies are control sequences
  /^(?:\u001b\][^\u0007\u001b]*(?:\u0007|\u001b\\)|\u001bP[^\u001b]*\u001b\\|\u001b\[\??\d+;\d+R|\u001b\[[?>]?[\d;]*c|\u001b\[\??\d+;\d+\$y|\u001b\[0n)$/u;

/**
 * How many cursor position queries `data` holds, as `ESC [ 6 n` or
 * `ESC [ ? 6 n`, ending in its last 4 bytes or later. O(n).
 */
function cursorQueries(data: Uint8Array): number {
  let count = 0;
  for (let i = 0; i + 3 < data.length; i += 1) {
    if (data[i] !== 0x1b || data[i + 1] !== 0x5b) continue;
    const at = data[i + 2] === 0x3f ? i + 3 : i + 2;
    if (data[at] === 0x36 && data[at + 1] === 0x6e) count += 1;
  }
  return count;
}

interface PendingCompletion {
  result?: Promise<boolean>;
  /** Whether the keys typed while it waited were sent after it. */
  released?: Promise<boolean>;
  follow: (() => void)[];
}

/**
 * Sends an accepted completion. `validated` settles with whether the suffix
 * reached this pane's shell at the prompt it was accepted for: the result
 * peers wait on.
 */
export type AcceptListener = (
  data: string,
  valid: () => boolean,
  deliver: () => void,
  validated: Promise<boolean>,
) => Promise<boolean> | undefined;

/** The completion list a pane shows, at the cursor's cell. */
export interface CompletionState {
  items: Suggestion[];
  /** The line as it was read when the list opened. */
  line: string;
  selected: number;
  /** The word being completed, as typed. */
  current: string;
  column: number;
  row: number;
}

/** What a pane shows about filling a password; see `TerminalController.getFill`. */
export type FillState =
  /** The login identity's name (`null` while the vault is locked) and `user@address`. */
  | { readonly kind: "offer"; readonly identity: string | null; readonly login: string }
  /** The host showed what the last fill typed: it may not have asked for a password. */
  | { readonly kind: "echoed"; readonly line: string }
  /** Why the last fill did not happen. */
  | { readonly kind: "failed"; readonly message: string; readonly line: string };

/** How long after a fill the line is looked at for an echo, in ms. */
const ECHO_CHECK_MS = 400;
/** How long a prompt line must stand before it is offered, in ms. */
const OFFER_MS = 60;
/** Characters of the cursor's line a prompt is looked for in. */
const TAIL = 256;
import { type FiredBatch, type TriggerSource, TriggerWatcher } from "./trigger-watcher.ts";

/** Delay before retrying an acknowledgement whose IPC call failed. */
const ACK_RETRY_MS = 100;
/**
 * How long a marked attach over a cached screen waits for its first
 * screen's mark, in ms. tmux writes none to a client whose
 * terminal-overrides take `Sync` away; past this, the pane asks tmux to
 * draw the screen again and mark it (`checkScreen`). A client that cannot
 * be asked stays read only, and the bar says the mark may never come.
 */
const MARK_WAIT_MS = 2000;
/**
 * The first wait for a screen check's mark before asking again, in ms. It
 * doubles on each attempt up to `CHECK_MAX_MS`: a mark lost to a slow
 * terminal is asked for again with a longer message time on the host.
 */
const CHECK_RETRY_MS = 1500;
const CHECK_MAX_MS = 12_000;
/**
 * The live screens kept after a reset, one per write xterm parsed: a read
 * paints the session at one moment, and the pane may have parsed past it
 * (a screen that changes ten times a second) before the paint is in.
 */
const SEEN_SCREENS = 128;
/** The paints kept that the live screen did not reach yet. */
const PAINTS_KEPT = 8;

/**
 * What happened in a pane while no one looked at it, most urgent last:
 * output arrived, the shell asked for input (a new prompt or a bell), or
 * a command or the session failed.
 */
export type Activity = "idle" | "unread" | "waiting" | "error";

const ACTIVITY_RANK: Record<Activity, number> = { idle: 0, unread: 1, waiting: 2, error: 3 };

/** The most urgent of `activities`. */
export function mostUrgent(activities: Iterable<Activity>): Activity {
  let most: Activity = "idle";
  for (const activity of activities) {
    if (ACTIVITY_RANK[activity] > ACTIVITY_RANK[most]) most = activity;
  }
  return most;
}

export type TerminalStatus =
  | { kind: "starting" }
  | { kind: "running" }
  | { kind: "cached"; since: number; link: LinkView | undefined; error: string | undefined }
  | { kind: "exited"; code: number | null; lost?: true }
  | {
      kind: "failed";
      message: string;
      code: ErrorCode | undefined;
      /** For a failed connect, its class of spec 4.3 as the backend named it. */
      errorClass?: ErrorClassView;
      /** The screen holds the lost session's work. */
      afterLoss?: boolean;
      /**
       * A Herdr session waiting for the person: nothing was attached and no
       * Herdr command ran. Rescan or Start core is theirs to choose.
       */
      waiting?: true;
      projectFolder?: true;
      /**
       * A saved-host agent whose SSH connection dropped: its process may
       * still run, unverified. Only the person starts a new one.
       */
      agentLost?: true;
    };

/**
 * A reattach over a cached screen, as the Cached bar shows it: `offered`
 * (a client that marks no first screen and cannot be asked to: Show live
 * session), `comparable` (the same, for a client whose screen can be read
 * as its server paints it: input opens once the live screen matches it),
 * `comparing` (the live screen of such a client, read only until a read
 * matches it), `marking` (the live screen of a marked attach, waiting for
 * its mark), `checking` (tmux was asked to draw the screen again and mark
 * it: input opens on that mark), `unmarked` (the live screen of a client
 * that marks no first screen and cannot be asked to, or whose mark is
 * overdue: read only, since nothing verifies that its screen is complete).
 */
export type LiveSessionStep =
  | "offered"
  | "comparable"
  | "comparing"
  | "marking"
  | "checking"
  | "unmarked";

/** An inaccessible project folder prevents starting a restored pane in another directory. */
export class RestoreFolderError extends Error {}

const CANCEL: AnswerSpec = { kind: "cancel" };

/** Hands `request` out once: a copied spec never starts a second process. */
function once(request: AgentStartView): () => AgentStartView | undefined {
  let pending: AgentStartView | undefined = request;
  return () => {
    const first = pending;
    pending = undefined;
    return first;
  };
}
/** A shell of This computer in Home. */
const LOCAL: SessionSpec = { kind: "local", project: "home" };

/** Quiet status bar notice shown when an OSC 52 clipboard request was denied. */
export interface ClipboardBlocked {
  readonly sessionId: number;
  readonly hostId: string | null;
  readonly access: ClipboardAccess;
  readonly count: number;
}

type Listener = () => void;

/** 32 lowercase hex digits from the browser's random source. */
function creationToken(): string {
  const bytes = crypto.getRandomValues(new Uint8Array(16));
  return Array.from(bytes, (b) => b.toString(16).padStart(2, "0")).join("");
}

/** A session of a Herdr core, which attaches only after the person's Rescan. */
function isHerdr(spec: SessionSpec): boolean {
  return spec.kind === "runtime" && spec.key.instance.startsWith("herdr:");
}

/** The session name and space of a Herdr terminal, as a scan read them. */
export interface HerdrOrigin {
  readonly session: string;
  readonly space?: string;
}

/** `spec` marked with `origin`: its session and its space, or none. */
function withOrigin<T extends { session?: string; space?: string }>(
  spec: T,
  origin: HerdrOrigin,
): T {
  const next = { ...spec, session: origin.session };
  delete next.space;
  return origin.space === undefined ? next : { ...next, space: origin.space };
}

/** A link on which a session can attach: SSH is up, with or without the host state. */
function linkIsUp(link: LinkView | undefined): boolean {
  return connectionOf(link)?.kind === "connected";
}

/**
 * One terminal and the session behind it, independent of React.
 *
 * Views attach and detach; they never open or close the session. A pane can
 * move between tabs or splits, which remounts its view, without killing the
 * shell or losing the screen. The session opens on the first attach, once the
 * grid size is known, and closes only on `dispose`.
 *
 * Output bytes go from the session channel straight into xterm.js. Only the
 * coarse status is observable state.
 */
/**
 * Ends a stream's escape and link, leaves the alternate screen, and turns
 * off the modes a session sets: soft reset (margins, origin, insert mode),
 * mouse reports, application cursor keys and bracketed paste.
 */
function plainModes(terminal: Terminal): string {
  // Leaving the alternate screen also restores the cursor saved on
  // entering it; on the normal screen that would jump to the top.
  const alternate = terminal.buffer.active.type === "alternate" ? "\u001b[?1049l" : "";
  return `\u0018\u001b]8;;\u0007${alternate}\u001b[!p\u001b[?1000l\u001b[?1002l\u001b[?1003l\u001b[?1006l\u001b[?1l\u001b[?2004l`;
}

export class TerminalController {
  readonly terminal: Terminal;
  /** What the session opens: the runtime spec of a created session once it is attached. */
  #spec: SessionSpec;
  readonly #sessions: SessionClient;
  readonly #hostLinks: HostLinkClient | undefined;
  readonly #savedLinkHost: string | undefined;
  readonly openFresh: (() => void) | undefined;
  readonly restoredLocal: boolean;
  readonly chooseFolder: (() => void) | undefined;
  readonly changeSavedFolder: ((path: string) => string | undefined) | undefined;
  readonly #checkRestoreFolder: (() => Promise<void>) | undefined;
  /** Starts a new session after the key this pane held stopped answering. */
  readonly newSession: (() => void) | undefined;
  /** Reads the host's sessions again: what an unconfirmed request did. */
  readonly rescan: (() => void) | undefined;
  /** Start core on the host of a waiting Herdr session (ADR 0044). */
  readonly startHerdr: (() => Promise<void>) | undefined;
  readonly #reattach: (() => void) | undefined;
  readonly #retryByKey: (() => boolean) | undefined;
  readonly #mayReattach: (() => boolean) | undefined;
  readonly #specChanged: (() => void) | undefined;
  readonly #specListeners = new Set<Listener>();
  /** Settles once this terminal's session is closed; at once when it had none. */
  closed: Promise<void> = Promise.resolve();
  #openGate: Promise<unknown> | undefined;
  /** The close this terminal waited for before it opened, whether it has opened or not. */
  #heldUntil: Promise<unknown> | undefined;
  /** The open in flight, settled once it ended and, if it was stale, was closed. */
  #inflight: Promise<unknown> | undefined;
  /**
   * The link was seen down since this pane attached, or the user asked for
   * a reconnect. Kept whatever the order of the link and the loss, and
   * spent by the one reattach it allows.
   */
  #linkWasDown = false;
  #stopLink: (() => void) | undefined;
  #link: LinkView | undefined;
  #linkError: string | undefined;

  readonly #fit = new FitAddon();
  readonly #search = new SearchAddon();
  readonly #acks = new AckBatcher(ACK_THRESHOLD_BYTES);
  /** Output on its way to xterm.js, parsed in turns shared with other panes. */
  readonly #output: Lane;
  readonly #input: InputQueue;
  readonly #listeners = new Set<Listener>();
  readonly #openLink: ((url: string) => void) | undefined;
  readonly #runtime: RuntimeEvents | undefined;
  /** Whether this pane is a pane of a control-mode client, whose queries tmux answers itself. */
  #controlPane = false;
  /** Cursor position queries (DSR 6) a tmux pane's program sent, not yet answered. */
  #cursorQueries = 0;
  /** The last bytes of output, where a query may have started. */
  #queryTail = new Uint8Array(0);
  readonly #mac: boolean;
  #integratedShell: string | undefined;
  #accepting: PendingCompletion | undefined;
  #onAccept: AcceptListener | undefined;
  #onInput: ((data: string) => void) | undefined;
  /** Whether the pane is on screen; what happens then is seen. */
  #watched = true;
  #activity: Activity = "idle";
  #recording: RecordingView | undefined;
  #serialize: SerializeAddon | undefined;
  /** Counts opens; an open's callbacks act only while it is the latest. */
  #openEpoch = 0;
  #openingAbort: AbortController | undefined;
  /** The open in progress follows a lost session, whose screen stays. */
  #afterLoss = false;
  /**
   * The screen is a cached one: input stays locked until a session sends a
   * fresh screen, even once it is attached again (spec 4.6-R7).
   */
  #staleScreen = false;
  /** Bytes of the current session given to xterm, and those it parsed. */
  #sessionWritten = 0;
  #sessionParsed = 0;
  /**
   * Where the current session's first screen ends: the bytes written before
   * the backend's mark that it was complete. `undefined` before the mark.
   */
  #drawnAt: number | undefined;
  /** xterm has applied the current session's first screen. */
  #screenDrawn = false;
  /**
   * The current attach is a client on a PTY (tmux's own, or Herdr's). One
   * that cannot mark its first screen and cannot be asked to (`#unmarked`: a
   * Herdr client) gives no boundary to wait for: its output is held, the
   * cached screen stays, and the person may show the live session, read
   * only.
   */
  #ptyAttach = false;
  #unmarked = false;
  /** The current attach's client marks no first screen (tmux before 3.2). */
  #markless = false;
  /**
   * Asks tmux to draw the current attach's whole screen again and mark the
   * stream after it: the same empty chunk as a first screen's mark. Only for
   * tmux's own client on a PTY; a Herdr client cannot be asked.
   */
  #checkScreen: (() => Promise<void>) | undefined;
  /**
   * Reads the current attach's screen as its server paints it for a new
   * viewer now: a Herdr client's. A live screen that matches a read made
   * after it was shown is a whole screen.
   */
  #readScreen: (() => Promise<HerdrScreen>) | undefined;
  /** Screen reads run for the current attach, until its screen is fresh. */
  #comparing = false;
  /**
   * While reads compare: the keys of the live screen after each write
   * parsed since the reset (`#seen`), and of the paints no live screen
   * matched yet (`#paints`). A paint equal to a screen the pane showed, at
   * any of those writes, is a whole screen of the session.
   */
  #seen: ScreenKeys | undefined;
  /** Keys parsed during the current observer request, including local paint parsing.
   * Its response can arrive after the rolling history has advanced past its capture. */
  #duringRead: Set<string> | undefined;
  #paints: ScreenKeys | undefined;
  /** This pane's seed for `screenKey`. */
  readonly #keySeed = crypto.getRandomValues(new Uint32Array(1))[0]!;
  /** Screen checks run for the current attach, until its screen is fresh. */
  #checking = false;
  #checkTimer: ReturnType<typeof setTimeout> | undefined;
  readonly #checkRetryMs: number;
  /**
   * The output of an attach that opens over a cached screen, held until the
   * attach resolves and says whether it marks its first screen: only then is
   * it known whether the cached screen stays on show or goes first.
   */
  #held: Uint8Array[] | undefined;
  /** The next attach sets the cached screen aside, as the person asked. */
  #setAsideCache = false;
  /**
   * This attach moved the cached screen to the scrollback before its own
   * output: the screen holds only what the attach drew (the backend drops
   * what a login printed before the client ran).
   */
  #cacheAside = false;
  /**
   * Moves the cached screen aside once xterm has parsed every byte of the
   * streams before this attach. Old output may still wait in the output
   * lane: a reset written before it would leave that output on the screen
   * the person takes input over.
   */
  #asidePending: (() => void) | undefined;
  /**
   * xterm applied the reset that moved the cached screen aside: only from
   * then does the bar say the screen is the session's own. Until then the
   * old screen may still show, and the bar keeps its cached time.
   */
  #asideShown = false;
  /** The person asked to discard the cached screen and show the live session. */
  #discarding = false;
  /**
   * xterm applied the reset that discarded the cached screen: from then on
   * the screen holds only what the attach wrote, read only, and the bar says
   * so.
   */
  #discardShown = false;
  /** The live screen of a marked attach waited `#markWaitMs` for its mark in vain. */
  #markOverdue = false;
  #markTimer: ReturnType<typeof setTimeout> | undefined;
  readonly #markWaitMs: number;
  /** When the screen was cached, for the Cached bar. */
  #cachedSince: number | undefined;
  /**
   * The request this pane's plain agent was started with. Kept here, never in
   * the spec a split or a retry copies, for an explicit fresh launch only.
   */
  #agentRequest: AgentStartView | undefined;
  /** Set while a pointer event is being handled, so its keys stay here. */
  #fromPointer = false;
  /** What the shell's OSC 133 marks say. */
  readonly #marks: ShellMarks;
  readonly #suggestions: HistorySuggestionSource | undefined;
  #stopSuggestions: (() => void) | undefined;
  #suggestRevision = 0;
  #suggestCache:
    | {
        host: string;
        prompt: object;
        data: Promise<{ history: readonly string[]; snippets: readonly string[] }>;
      }
    | undefined;
  #ghost:
    | { host: string; prompt: object; line: string; rest: string; dispose: () => void }
    | undefined;
  #completion: CompletionState | undefined;
  #completionPrompt: ShellMarks["promptMarker"];
  #status: TerminalStatus = { kind: "starting" };
  #title = "";
  #session: TerminalSession | undefined;
  #opening = false;
  #startupClipboard: string[] = [];
  #startupClipboardBytes = 0;
  #coalescedClipboard = 0;
  #clipboardSkipped: { sessionId: number; count: number } | undefined;
  getClipboardSkipped = () => this.#clipboardSkipped;

  #clipboardWriterEpoch: number | undefined;
  // xterm parses asynchronously. Its callbacks consume scheduler chunks in write order.
  #lastSubmittedEpoch: number | undefined;
  readonly #submissionEpochs: { epoch: number; bytes: number }[] = [];
  readonly #outputEpochs: { epoch: number; bytes: number }[] = [];
  /**
   * Settles when the current open does: with the session, or undefined if
   * it failed or the pane went away. Input waits on it instead of being
   * dropped, because the shell may need an answer before `open` returns:
   * Windows' ConPTY asks for the cursor position at startup and holds the
   * shell until xterm.js replies.
   */
  #opened: Promise<TerminalSession | undefined> = Promise.resolve(undefined);
  #settleOpened: ((session: TerminalSession | undefined) => void) | undefined;
  /**
   * Set by the first attach. A view that remounts after the session ended
   * must show the ended session, not quietly start a new one; only `retry`
   * opens again.
   */
  #started = false;
  /** Checks commands before they run on a guarded host. */
  readonly #guard: CommandGuard | undefined;
  readonly #recorder: CommandRecorder | undefined;
  readonly #highlighter: Highlighter | undefined;
  readonly #watcher: TriggerWatcher | undefined;
  readonly #guardSource: GuardSource | undefined;
  /** Output parses so far, and who waits for the next; for the guard's echo wait. */
  #parses = 0;
  readonly #parseWaiters = new Set<() => void>();
  /** The guard's question, while the user decides. */
  #guardRequest: { request: GuardRequest; resolve: (run: boolean) => void } | undefined;
  /** Pending multi-line paste confirmations and input queued behind them, oldest first. */
  #pasteQueue: (
    | {
        readonly kind: "paste";
        readonly request: PasteRequest;
        readonly data: string;
        readonly delivery?: GuardDelivery;
        readonly broadcast?: () => void;
      }
    | {
        readonly kind: "input";
        readonly data: string;
        readonly delivery?: GuardDelivery;
        readonly broadcast?: () => void;
      }
  )[] = [];
  /** Backend OSC 52 clipboard policy gate; absent means fail closed. */
  readonly #clipboardGate: ClipboardGateClient | undefined;
  readonly #onClipboardHostAllowed:
    | ((hostId: string, settings: readonly SettingView[]) => void)
    | undefined;
  /** Quiet mark when this session's OSC 52 request was dropped by policy. */
  #clipboardBlocked: ClipboardBlocked | undefined;
  /** Questions from the connect, oldest first; the view shows the first. */
  #prompts: { prompt: PromptKind; resolve: (answer: AnswerSpec) => void }[] = [];
  #disposed = false;
  /**
   * Parsed bytes not yet acknowledged to the backend: waiting for `open` to
   * resolve, for the ack in flight to finish, or for a retry after a failure.
   * Never dropped, because a lost acknowledgement can leave the session
   * paused for good.
   */
  #unacknowledged = 0;
  #ackInFlight = false;
  #ackRetry: ReturnType<typeof setTimeout> | undefined;
  #host: HTMLElement | undefined;
  #webgl: WebglAddon | undefined;
  /**
   * Set once this terminal gives up WebGL, after a context loss or an
   * eviction from the budget. It stays on the DOM renderer from then on:
   * loading a second WebGL addon into the same terminal renders nothing on
   * WebKitGTK.
   */
  #webglRetired = false;
  #webglLoading = false;
  #observer: ResizeObserver | undefined;
  /** Removes the IME fix; set once the terminal has its textarea. */
  #stopImeFix: (() => void) | undefined;
  /** Holds the textarea still during bulk output; set with the textarea. */
  #pin: TextareaPin | undefined;
  #frame = 0;
  /** What the Terminal settings said for this pane's host when it last changed. */
  #config: TerminalConfig;
  readonly #feed: ConfigFeed;
  readonly #stopConfig: () => void;
  readonly #copy: ((text: string) => void) | undefined;
  readonly #ring: (() => void) | undefined;
  /**
   * The grid size the session last heard. Compared with the terminal's own
   * size, not with the host's: a remount refits the terminal before any
   * observer runs, and the session must still be told.
   */
  #sentSize: GridSize | undefined;

  constructor(
    sessions: SessionClient,
    options: {
      suggestions?: HistorySuggestionSource;
      onCommandEnded?: () => void;
      renderer?: RendererPreference;
      hostLinks?: HostLinkClient;
      openFresh?: () => void;
      restoredLocal?: boolean;
      chooseFolder?: () => void;
      changeSavedFolder?: (path: string) => string | undefined;
      checkRestoreFolder?: () => Promise<void>;
      spec?: SessionSpec;
      /** Opens a link the user Ctrl+clicked (Cmd+clicked on macOS). */
      openLink?: (url: string) => void;
      mac?: boolean;
      /** Shares parsing time with other panes; one per window by default. */
      output?: OutputScheduler;
      /** The prod guard for the saved host behind this terminal. */
      guard?: GuardSource;
      /** Where the commands this terminal runs are recorded. */
      record?: (entry: RecordedCommand) => void;
      /** The highlight rules for this pane's host, or the defaults. */
      highlights?: HighlightSource;
      /** The trigger rules for this pane's host, and what to do when one fires. */
      triggers?: { source: TriggerSource; fired: (batch: FiredBatch) => void };
      /** For a pane that attaches a persistent session. */
      runtime?: RuntimeEvents;
      /** Starts a new session in this pane's place, offered once its session is gone. */
      newSession?: () => void;
      rescan?: () => void;
      /** Runs Start core on the host of this pane's Herdr session, asking SSH questions through `ask`. */
      startHerdr?: (
        ask: (prompt: PromptKind, withdrawn?: AbortSignal) => Promise<AnswerSpec>,
      ) => Promise<void>;
      /**
       * For a pane of a session that is attached by its key: the app
       * reattaches the tab when the link returns. Used by panes that
       * cannot attach by themselves (a window's pane of a control client).
       */
      reattach?: () => void;
      /**
       * For a window's pane of a control client: Try again asks the app to
       * attach the session's key instead when that client has ended. `true`
       * when it did, `false` when the pane may open again as it was.
       */
      retryByKey?: () => boolean;
      /**
       * Asked before any reattach on its own: `false` while the person has
       * the session detached on purpose.
       */
      mayReattach?: () => boolean;
      /**
       * Called when the spec this terminal opens changes by itself, as when a
       * created session becomes an attach of its key: what is kept of the
       * pane changes with it, though no tab or pane did.
       */
      specChanged?: () => void;
      /** Files hosts send with `sz`, or take with `rz`. */
      zmodem?: ZmodemHub;
      /** The Terminal settings for this pane's host; the shipped values without it. */
      config?: ConfigFeed;
      /** Puts text on the system clipboard, for Copy on select. */
      copy?: (text: string) => void;
      /** Plays the bell sound, for a host whose Bell setting is Sound. */
      ring?: () => void;
      /** Backend-enforced OSC 52 clipboard policy gate. */
      clipboardGate?: ClipboardGateClient;
      /** How long a marked live screen waits for its mark; `MARK_WAIT_MS` by default. */
      markWaitMs?: number;
      /** The first wait for a screen check's mark; `CHECK_RETRY_MS` by default. */
      checkRetryMs?: number;
      /** Called after a per-host clipboard allow persists updated host settings. */
      onClipboardHostAllowed?: (hostId: string, settings: readonly SettingView[]) => void;
    } = {},
  ) {
    this.#sessions = sessions;
    this.#markWaitMs = options.markWaitMs ?? MARK_WAIT_MS;
    this.#checkRetryMs = options.checkRetryMs ?? CHECK_RETRY_MS;
    this.#zmodem = options.zmodem;
    this.#stopZmodem = options.zmodem?.subscribe(() => this.#notify());
    this.#spec = options.spec ?? LOCAL;
    this.#controlPane = this.#spec.kind === "runtime" && this.#spec.control !== undefined;
    this.#savedLinkHost =
      this.#spec.kind === "host" ||
      ((this.#spec.kind === "runtime" || this.#spec.kind === "runtime-new") && options.hostLinks)
        ? this.#spec.hostId
        : undefined;
    this.#hostLinks = options.hostLinks;
    this.openFresh = options.openFresh;
    this.restoredLocal = options.restoredLocal === true;
    this.chooseFolder = options.chooseFolder;
    this.changeSavedFolder = options.changeSavedFolder;
    this.#checkRestoreFolder = options.checkRestoreFolder;
    this.#runtime = options.runtime;
    this.newSession = options.newSession;
    this.rescan = options.rescan;
    const startHerdr = options.startHerdr;
    this.startHerdr = startHerdr
      ? () => startHerdr((prompt, withdrawn) => this.#ask(prompt, withdrawn))
      : undefined;
    this.#reattach = options.reattach;
    this.#retryByKey = options.retryByKey;
    this.#mayReattach = options.mayReattach;
    this.#specChanged = options.specChanged;
    this.#openLink = options.openLink;
    this.#suggestions = options.suggestions;
    this.#mac = options.mac ?? false;
    this.#webglRetired =
      chooseRenderer(options.renderer ?? "auto", globalThis.navigator?.userAgent ?? "") === "dom";
    this.#feed = options.config ?? fixedFeed();
    this.#config = this.#feed.current();
    // Only the DOM renderer draws ligatures.
    if (this.#config.ligatures) this.#webglRetired = true;
    this.#copy = options.copy;
    this.#ring = options.ring;
    this.#clipboardGate = options.clipboardGate;
    this.#onClipboardHostAllowed = options.onClipboardHostAllowed;
    this.terminal = new Terminal({ allowProposedApi: true, ...startOptions(this.#config) });
    this.#stopConfig = this.#feed.subscribe(() => this.#configChanged());
    this.#output = (options.output ?? outputScheduler).lane(
      (chunk, parsed) => {
        const source = this.#submissionEpochs[0];
        if (source) {
          // Terminate any unfinished escape sequence from an older session
          // before xterm parses the first bytes belonging to its replacement.
          if (this.#lastSubmittedEpoch !== undefined && this.#lastSubmittedEpoch !== source.epoch)
            this.terminal.write("\x18");
          this.#lastSubmittedEpoch = source.epoch;
          source.bytes -= chunk.byteLength;
          if (!source.bytes) this.#submissionEpochs.shift();
        }
        this.terminal.write(chunk, parsed);
      },
      (bytes) => {
        const first = this.#outputEpochs[0];
        if (first?.epoch === this.#openEpoch) {
          this.#sessionParsed += bytes;
          this.#checkDrawn();
          this.#keepSeen();
        }
        if (first) {
          first.bytes -= bytes;
          if (!first.bytes) this.#outputEpochs.shift();
        }
        if (this.#asidePending && this.#onlyCurrentOutput()) this.#asidePending();
        this.#parsedBytes += bytes;
        const ready = this.#acks.add(bytes);
        if (ready > 0) {
          this.#acknowledge(ready);
        }
      },
    );
    this.terminal.loadAddon(this.#fit);
    this.terminal.loadAddon(this.#search);
    this.terminal.loadAddon(new Unicode11Addon());
    // Plain URLs in the output, and OSC 8 hyperlinks a program declares.
    const hint = this.#mac ? "Cmd+click to open" : "Ctrl+click to open";
    this.terminal.loadAddon(
      new WebLinksAddon((event, url) => this.#activateLink(event, url), {
        hover: () => this.terminal.element?.setAttribute("title", hint),
        leave: () => this.terminal.element?.removeAttribute("title"),
      }),
    );
    this.terminal.options.linkHandler = {
      activate: (event, url) => this.#activateLink(event, url),
      hover: () => this.terminal.element?.setAttribute("title", hint),
      leave: () => this.terminal.element?.removeAttribute("title"),
      allowNonHttpProtocols: false,
    };
    this.terminal.unicode.activeVersion = "11";

    this.#input = new InputQueue(
      {
        writeText: async (data) => {
          const session = await this.#writable();
          if (session === this.#session) await session?.write(data);
        },
        writeBytes: async (data) => {
          const session = await this.#writable();
          if (session === this.#session) await session?.writeBytes(data);
        },
        fillPassword: async (seen) => {
          const session = await this.#writable();
          if (session !== this.#session) return;
          if (!session?.fillPassword) throw new Error("this session has no saved host");
          await session.fillPassword(seen);
        },
      },
      ignoreEndedSession,
    );
    this.terminal.onTitleChange((title) => {
      // Remote programs set the title; keep it short and printable.
      this.#title = sanitizeTitle(title);
      this.#notify();
    });
    hardenParser(this.terminal);
    this.#guardSource = options.guard;
    this.#guard = options.guard
      ? new CommandGuard(options.guard, {
          // The history hears what the guard lets through, not what it holds back.
          send: (data) => {
            this.#sent(data);
            this.#recorder?.input(data);
            this.#input.push({ kind: "text", data });
          },
          screen: () => this.terminal.buffer.active,
          mark: () => this.terminal.registerMarker(0),
          ask: (request) => this.#askGuard(request),
          parsed: () => this.#parses,
          nextParse: (ms) =>
            new Promise((resolve) => {
              const timer = setTimeout(() => {
                this.#parseWaiters.delete(done);
                resolve(false);
              }, ms);
              const done = () => {
                clearTimeout(timer);
                resolve(true);
              };
              this.#parseWaiters.add(done);
            }),
        })
      : undefined;
    this.#highlighter = options.highlights
      ? new Highlighter(this.terminal, options.highlights)
      : undefined;
    this.#watcher = options.triggers
      ? new TriggerWatcher(this.terminal, options.triggers.source, options.triggers.fired)
      : undefined;
    this.terminal.onWriteParsed(() => {
      this.#checkFill();
      this.#parses += 1;
      for (const waiter of this.#parseWaiters) waiter();
      this.#parseWaiters.clear();
    });
    const record = options.record;
    this.#recorder = record
      ? new CommandRecorder({
          screen: () => this.terminal.buffer.active,
          mark: () => this.terminal.registerMarker(0),
          record,
          now: () => Date.now(),
        })
      : undefined;
    // Shell integration (OSC 133): where prompts, commands, and output start,
    // and how each command ended. Other handlers still see the sequence.
    this.#marks = new ShellMarks(
      () => this.terminal.registerMarker(0),
      () => this.terminal.buffer.active.cursorX,
    );
    // The completion list's keys, until the app adds its own shortcuts.
    this.setKeyHandler(() => false);
    // Its place is a cell, which a resize moves.
    this.terminal.onResize(() => {
      this.#closeCompletion();
      if (this.#suggestions) void this.#refreshGhost();
    });
    if (this.#suggestions) {
      this.terminal.onWriteParsed(() => void this.#refreshGhost());
      this.#stopSuggestions = this.#suggestions.subscribe(() => {
        this.#suggestCache = undefined;
        void this.#refreshGhost();
      });
    }
    // iTerm2 shell integration identifies itself separately from its OSC 133
    // prompt marks. Remember only a bounded shell name for this session.
    this.terminal.parser.registerOscHandler(1337, (data) => {
      if (data.startsWith("ShellIntegrationVersion=")) {
        this.#integratedShell =
          data.length <= 96
            ? /^ShellIntegrationVersion=[0-9]+;shell=([a-zA-Z0-9_-]+)$/u.exec(data)?.[1]
            : undefined;
      }
      return false;
    });
    this.terminal.parser.registerOscHandler(133, (data) => {
      // Shell integration off for this session: its marks mean nothing here.
      if (!this.#config.shellIntegration) return false;
      this.#marks.handle(data);
      this.#recorder?.shellMark(data);
      // A new prompt waits for input; a command that ended with a
      // non-zero status failed.
      if (data === "A" || data.startsWith("A;")) this.#mark("waiting");
      if (data === "D" || /^D;-?\d+(?:;|$)/u.test(data)) options.onCommandEnded?.();
      const ended = /^D;(-?\d+)/u.exec(data);
      if (ended && Number(ended[1]) !== 0) this.#mark("error");
      return false;
    });
    this.terminal.onBell(() => {
      const { bell } = this.#config;
      if (bell === "off") return;
      this.#mark("waiting");
      if (bell === "sound") this.#ring?.();
    });
    this.terminal.onSelectionChange(() => {
      if (!this.#config.copyOnSelect) return;
      const text = this.terminal.getSelection();
      if (text !== "") this.#copy?.(text);
    });
    this.terminal.parser.registerOscHandler(52, (data) => {
      this.#handleOsc52(data);
      return true;
    });
    this.terminal.onData((raw) => {
      if (this.#inputLocked()) return;
      // tmux answers its panes' queries itself: an answer from here would
      // reach the program twice.
      if (this.#controlPane && this.#isReply(raw)) return;
      // While files come, keys would go into the protocol; the backend
      // refuses them too. Ctrl+C stops the transfer.
      if (this.#transferring()) {
        if (raw.includes("\u0003")) this.cancelZmodem();
        return;
      }
      const data = defusePaste(raw);
      if (!this.#accepting || data === "\u0003") {
        this.#clearGhost();
        this.#closeCompletion();
        this.#noteTyping(data);
        this.#checkFill();
      }
      // Wheel scrolling and Alt+click send arrow keys worked out from this
      // pane's screen; they mean nothing in another. Pastes that require
      // confirmation — and any input typed behind them while pending — hold
      // broadcast delivery until confirmed or dropped so peers stay in order.
      const broadcast = !this.#fromPointer;
      const holdBroadcast =
        broadcast &&
        data !== "\u0003" &&
        (this.#pasteQueue.length > 0 ||
          this.#guard?.pending === true ||
          (this.#guard !== undefined &&
            this.#guardSource?.active() === true &&
            (isMultiLinePaste(data) || pastedText(data) !== undefined)) ||
          ((this.#config.paste === "ask" || this.#guardSource?.prod() === true) &&
            isMultiLinePaste(data)));
      if (broadcast && !holdBroadcast) this.#onInput?.(data);
      if (data === "\u0003") this.interrupt();
      else this.type(data, { paste: true, broadcast: holdBroadcast });
    });
    this.terminal.onBinary((data) => {
      if (!this.#inputLocked()) {
        this.#used = true;
        const send = () => this.#input.push({ kind: "bytes", data: binaryStringToBytes(data) });
        if (this.#accepting) this.#accepting.follow.push(send);
        else send();
      }
    });
  }

  /** What happened here while it was off screen. For `useSyncExternalStore`. */
  getActivity = (): Activity => this.#activity;

  /** On screen or not: coming on screen marks everything seen. */
  setWatched(watched: boolean): void {
    if (this.#watched === watched) return;
    this.#watched = watched;
    if (!watched) this.#clearGhost();
    if (watched) this.#activity = "idle";
    this.#notify();
  }

  /** Raises the activity while off screen; O(1) per call, notifies on change only. */
  #mark(activity: Activity): void {
    if (this.#watched || ACTIVITY_RANK[activity] <= ACTIVITY_RANK[this.#activity]) return;
    this.#activity = activity;
    this.#notify();
  }

  #watchLink(): void {
    const host = this.#savedLinkHost;
    if (!host || this.#stopLink || !this.#hostLinks) return;
    this.#stopLink = this.#hostLinks.subscribe(
      host,
      (link) => {
        this.#link = link;
        this.#linkError = undefined;
        if (!linkIsUp(link)) this.#linkWasDown = true;
        this.#refreshCached();
        this.#linkChanged(link);
      },
      (error) => this.#linkFailed(error),
    );
  }

  /**
   * A session attached by its key does not stay cached when its link comes
   * back: it attaches the same key and witness again, with `attach-session`
   * and never `new-session`. The host is asked first, so a server that
   * restarted shows its error, with New session, and not a stale screen.
   * Only a link seen down since the pane was cached counts, or a reconnect
   * the user asked for. Input stays locked until the session sends a fresh
   * screen (spec 4.6-R7).
   */
  #linkChanged(link: LinkView): void {
    const spec = this.#spec;
    if (this.#disposed || this.#status.kind !== "cached" || spec.kind !== "runtime") return;
    if (!linkIsUp(link)) return;
    if (!this.#linkWasDown) return;
    // Detached on purpose: the link coming back attaches nothing.
    if (this.#mayReattach?.() === false) return;
    this.#linkWasDown = false;
    if (spec.control !== undefined) {
      this.#reattach?.();
      return;
    }
    // The screen is the user's work: it stays, as after any lost connection,
    // and so do the Cached bar and the lock until the fresh screen is in.
    this.#afterLoss = true;
    // A Herdr session runs no Herdr command by itself: it waits.
    if (isHerdr(spec)) this.#setSpec({ ...spec, waiting: true });
    this.#open();
  }

  /**
   * Keeps input locked until this pane's session has sent a fresh screen:
   * for a pane that takes the place of a cached one, whose keys must not
   * reach the session before it shows what is there (spec 4.6-R7).
   */
  lockUntilFreshScreen(): void {
    this.#staleScreen = true;
    this.terminal.options.disableStdin = this.#inputLocked();
  }

  /** Input waits for this pane's session to send a fresh screen. */
  get awaitingFreshScreen(): boolean {
    return this.#staleScreen;
  }

  /** The current session's first screen is in once xterm parsed up to its mark. */
  #checkDrawn(): void {
    if (this.#screenDrawn || this.#drawnAt === undefined) return;
    if (this.#sessionParsed < this.#drawnAt) return;
    this.#screenDrawn = true;
    this.#maybeFresh();
  }

  /**
   * A stale screen counts as fresh once the open after it resolved and xterm
   * applied that session's first screen up to the backend's mark. The pane's
   * own session is the authority for its screen: the host's inventory may
   * still be cached or unreadable, which its row says, and that keeps no
   * keys from a pane that shows what is there. What the session prints after
   * the mark does not matter.
   */
  #maybeFresh(): void {
    if (!this.#staleScreen || !this.#session || !this.#screenDrawn) return;
    this.#screenFresh();
  }

  /**
   * The attach is live on a PTY and its first screen's mark has not come:
   * the person may set the cached screen aside and attach again, to the live
   * screen alone. Input never opens over the cached screen without the mark.
   */
  get canShowLive(): boolean {
    return (
      !this.#disposed &&
      this.#staleScreen &&
      this.#ptyAttach &&
      !this.#unmarked &&
      !this.#cacheAside &&
      this.#session !== undefined &&
      !this.#opening
    );
  }

  /**
   * The person set the cached screen aside: it is in the scrollback, and the
   * screen shows this attach's output, read only until its first screen's
   * mark.
   */
  get liveReadOnly(): boolean {
    return (
      !this.#disposed &&
      this.#staleScreen &&
      this.#asideShown &&
      this.#session !== undefined &&
      !this.#opening
    );
  }

  /**
   * Attached again by a client that marks no first screen and cannot be
   * asked to (a Herdr client, or a tmux client whose terminal the backend
   * could not name). Nothing says when its screen is complete, so
   * the cached screen stays, input stays locked and the attach's output is
   * held, unparsed and unacknowledged, so the backend's flow control bounds
   * it. The person may discard the cached screen and show the session.
   */
  get canShowLiveSession(): boolean {
    return (
      !this.#disposed &&
      this.#staleScreen &&
      this.#unmarked &&
      !this.#discarding &&
      this.#held !== undefined &&
      this.#session !== undefined &&
      !this.#opening
    );
  }

  /**
   * Discards the cached screen, its scrollback too, and shows the session's
   * output from the attach's start: a full reset, then every byte the attach
   * wrote. The reset waits for the streams before this attach to be parsed,
   * so none of their output lands after it. Input stays locked: the client
   * says nowhere when its screen is complete, and a redraw may still be on
   * its way, so nothing verifies a fresh screen to open it over (spec
   * 4.6-R7, 4.6-R10). A client whose screen can be read (a Herdr client)
   * opens input once the live screen matches a read made after the reset
   * (`#startComparing`).
   */
  showLiveSession(): void {
    if (!this.canShowLiveSession) return;
    this.#discarding = true;
    const epoch = this.#openEpoch;
    const apply = () => {
      this.#asidePending = undefined;
      if (this.#disposed || epoch !== this.#openEpoch) return;
      this.terminal.write("\u001bc\u001b[3J", () => {
        if (epoch !== this.#openEpoch) return;
        this.#discardShown = true;
        // Every read from here on is asked for after the reset.
        this.#startComparing();
        this.#notify();
      });
      const waiting = this.#held ?? [];
      this.#held = undefined;
      for (const data of waiting) this.#write(data);
    };
    if (this.#onlyCurrentOutput()) apply();
    else this.#asidePending = apply;
    this.#notify();
    this.focus();
  }

  /**
   * A marked attach starts waiting for its mark. Past the bound the mark may
   * never come (a `Sync` that terminal-overrides took away): the pane asks
   * tmux for a screen check, or, for a client that cannot be asked, the bar
   * says the mark may never come. Input stays locked, and the mark still
   * opens it if it comes.
   */
  #waitForMark(): void {
    clearTimeout(this.#markTimer);
    const epoch = this.#openEpoch;
    this.#markTimer = setTimeout(() => {
      this.#markTimer = undefined;
      if (this.#disposed || !this.#staleScreen || epoch !== this.#openEpoch) return;
      this.#markOverdue = true;
      this.#startChecks();
      this.#notify();
    }, this.#markWaitMs);
  }

  /**
   * Asks tmux to draw the attach's whole screen again and to mark the stream
   * after it, and asks again until the screen is fresh. The host makes a new
   * token for each request, after this attach's output so far, and strips
   * it from the stream: the mark that comes is the redraw's end, and nothing
   * the pane printed before the request can stand for it. A request that
   * fails, or whose mark is lost to a slow terminal, is asked again later,
   * the wait doubling up to `CHECK_MAX_MS`.
   */
  #startChecks(): void {
    const check = this.#checkScreen;
    if (!check || this.#checking) return;
    this.#checking = true;
    const epoch = this.#openEpoch;
    let wait = this.#checkRetryMs;
    const ask = () => {
      this.#checkTimer = undefined;
      if (this.#disposed || epoch !== this.#openEpoch || !this.#staleScreen) return;
      if (this.#screenDrawn) return;
      void check()
        .catch(() => {
          // No live link, or the client went: the next attempt asks again.
        })
        .finally(() => {
          if (this.#disposed || epoch !== this.#openEpoch || !this.#staleScreen) return;
          this.#checkTimer = setTimeout(ask, wait);
          wait = Math.min(wait * 2, CHECK_MAX_MS);
        });
    };
    ask();
  }

  /**
   * Reads the attach's screen as its server paints it for a new viewer now,
   * and compares the pane's live screen with it, until they match or the
   * screen is fresh another way. Each read is asked for after the reset that
   * discarded the cached screen, so its paint is the session's screen at a
   * time after that reset; a live screen equal to it, every visible cell,
   * the cursor and the modes, shows a whole screen of the session, and
   * input opens. A partial redraw differs from it and stays locked. A read
   * that fails, a paint that did not arrive whole, or a screen that differs
   * (still drawing, or already changed) is asked again later, the wait
   * doubling up to `CHECK_MAX_MS`.
   */
  #startComparing(): void {
    const read = this.#readScreen;
    if (!read || this.#comparing) return;
    this.#comparing = true;
    this.#seen = new ScreenKeys(SEEN_SCREENS);
    this.#paints = new ScreenKeys(PAINTS_KEPT);
    const epoch = this.#openEpoch;
    let wait = this.#checkRetryMs;
    const current = () => !this.#disposed && epoch === this.#openEpoch && this.#staleScreen;
    const ask = () => {
      this.#checkTimer = undefined;
      if (!current() || this.#screenDrawn) return;
      const duringRead = new Set([screenKey(this.terminal, this.#keySeed)]);
      this.#duringRead = duringRead;
      void read()
        .then(async (screen) => {
          if (!current()) return;
          const painted = await paintScreen(screen);
          try {
            if (!current() || this.#screenDrawn) return;
            // The live screen as xterm parsed it now, or as it was after a
            // write since the reset: the paint is already in, so the
            // comparison waits for nothing.
            const key = screenKey(painted, this.#keySeed);
            if (sameScreen(painted, this.terminal) || duringRead.has(key) || this.#seen?.has(key)) {
              this.#screenDrawn = true;
              this.#maybeFresh();
            } else {
              // The live screen may reach it later.
              this.#paints?.add(key);
            }
          } finally {
            painted.dispose();
          }
        })
        .catch(() => {
          // No live link, the client went, or the paint was cut: the next
          // attempt asks again.
        })
        .finally(() => {
          if (this.#duringRead === duringRead) this.#duringRead = undefined;
          if (!current() || this.#screenDrawn) return;
          this.#checkTimer = setTimeout(ask, wait);
          wait = Math.min(wait * 2, CHECK_MAX_MS);
        });
    };
    ask();
  }

  /**
   * Keeps the key of the live screen after a write of the current attach
   * xterm parsed, while reads compare, and opens input when an earlier
   * paint showed it. A paint shows the session at one moment and the pane
   * parses the same output, write by write, so the pane's screen after
   * some write equals a paint read after the reset once the screen is
   * whole. O(cols × rows) per write while the screen is not fresh, nothing
   * after.
   */
  #keepSeen(): void {
    const seen = this.#seen;
    if (!seen || this.#screenDrawn || !this.#discardShown || !this.#staleScreen) return;
    const key = screenKey(this.terminal, this.#keySeed);
    if (this.#paints?.has(key)) {
      this.#screenDrawn = true;
      this.#maybeFresh();
      return;
    }
    seen.add(key);
    this.#duringRead?.add(key);
  }

  /**
   * The cached screen was discarded and the screen shows the session's own
   * output, read only: its client never says when its screen is complete.
   */
  get liveSessionReadOnly(): boolean {
    return (
      !this.#disposed &&
      this.#staleScreen &&
      this.#discarding &&
      this.#discardShown &&
      this.#session !== undefined &&
      !this.#opening
    );
  }

  /** Every byte xterm still has to parse is the current attach's. */
  #onlyCurrentOutput(): boolean {
    return this.#outputEpochs.every((queued) => queued.epoch === this.#openEpoch);
  }

  /**
   * Attaches the session again with the cached screen moved to the
   * scrollback first, so all the pane shows is what the new attach draws.
   */
  showLive(): void {
    if (!this.canShowLive) return;
    const session = this.#session;
    this.#session = undefined;
    // The new attach waits for this one's close, as a replacement does.
    this.#openGate = session?.close().catch(ignoreEndedSession);
    this.#setAsideCache = true;
    this.#open();
    // The bar's button goes; keys wait here, locked, for the new attach.
    this.focus();
  }

  /**
   * Moves the cached screen into the scrollback, where it stays readable,
   * and leaves an empty screen for the live one. Old output parsed after
   * the loss may have entered the alternate screen, set scroll margins or
   * turned modes on again: the normal screen with its full height is
   * restored first, or line feeds would scroll only a region of it and
   * leave old rows on the screen.
   */
  #setCacheAside(applied: () => void): void {
    const rows = this.terminal.rows;
    this.terminal.write(
      `${plainModes(this.terminal)}\u001b[r\u001b[${rows};1H${"\n".repeat(rows)}\u001b[H`,
      applied,
    );
  }

  /** Shows the Cached bar again over the stale screen, or brings it up to date. */
  #showCached(): void {
    if (this.#status.kind === "cached") {
      // A new status, so the view draws the bar again with Show live screen.
      this.#setStatus({ ...this.#status });
      return;
    }
    this.#setStatus({
      kind: "cached",
      since: this.#cachedSince ?? Date.now(),
      link: this.#link,
      error: this.#linkError,
    });
  }

  #screenFresh(): void {
    if (this.#disposed || !this.#staleScreen || !this.#session) return;
    this.#staleScreen = false;
    clearTimeout(this.#markTimer);
    this.#markTimer = undefined;
    clearTimeout(this.#checkTimer);
    this.#checkTimer = undefined;
    if (this.#status.kind === "cached") {
      this.#setStatus({ kind: "running" });
    } else {
      this.terminal.options.disableStdin = this.#inputLocked();
      this.#notify();
    }
  }

  /**
   * The person's Rescan of a waiting Herdr session: the backend reads the
   * core with the Herdr command, checks this key against it, and attaches.
   * The pane said beforehand that the command starts a stopped core.
   * `origin` is what the tree row the person attached from says of it.
   */
  rescanHerdr(origin?: HerdrOrigin): void {
    const spec = this.#spec;
    if (this.#status.kind !== "failed" || this.#status.waiting !== true) return;
    if (spec.kind !== "runtime") return;
    this.#setSpec({ ...(origin ? withOrigin(spec, origin) : spec), waiting: false });
    // The cached screen stays locked: a Herdr client marks no first screen,
    // so once attached the Cached bar asks the person to take input.
    this.retry();
  }

  #linkFailed(error: unknown): void {
    this.#linkError = errorMessage(error);
    this.#refreshCached();
  }

  #refreshCached(): void {
    if (this.#disposed || this.#status.kind !== "cached") return;
    this.#setStatus({ ...this.#status, link: this.#link, error: this.#linkError });
  }

  /** Reconnects the supervised host now. */
  reconnectNow(): void {
    if (this.#status.kind !== "cached" || !this.#savedLinkHost || !this.#hostLinks) return;
    this.#linkWasDown = true;
    void this.#hostLinks
      .reconnect(this.#savedLinkHost, (prompt, withdrawn) => this.#ask(prompt, withdrawn))
      .catch((error: unknown) => this.#linkFailed(error));
  }

  /** What this terminal opens: the spec it was made with, or the key of the session it made. */
  get spec(): SessionSpec {
    return this.#spec;
  }

  /** For `useSyncExternalStore`: changes when {@link spec} does, as when an attach names its session. */
  subscribeSpec = (listener: Listener): (() => void) => {
    this.#specListeners.add(listener);
    return () => {
      this.#specListeners.delete(listener);
    };
  };

  /** Replaces what this terminal opens, and tells the views that show it. */
  #setSpec(spec: SessionSpec): void {
    this.#spec = spec;
    for (const listener of this.#specListeners) listener();
  }

  /** Waits for the open reply, or yields so the pane can show its SSH prompt. */
  waitForOpenOrPrompt(): Promise<void> {
    const opening = this.#inflight;
    if (!opening || this.getPrompt()) return Promise.resolve();
    return new Promise((resolve) => {
      const finish = () => {
        stop();
        resolve();
      };
      const stop = this.subscribe(() => {
        if (this.getPrompt()) finish();
      });
      void opening.then(finish, finish);
    });
  }

  /**
   * The backend confirmed the session. A created session becomes an attach
   * of its key, so a reconnect or a retry can never create another.
   */
  #attached(info: RuntimeAttached): void {
    if (this.#disposed) return;
    this.#controlPane = info.path === "control";
    this.#ptyAttach = info.path === "pty";
    this.#checkScreen = info.path === "pty" ? info.checkScreen : undefined;
    this.#readScreen = info.path === "pty" ? info.readScreen : undefined;
    // A client tmux can be asked to mark a redraw of is never unmarked: the
    // screen check marks what its first screen does not.
    this.#unmarked = info.path === "pty" && !info.firstScreenMark && !info.checkScreen;
    this.#markless = info.path === "pty" && !info.firstScreenMark;
    const spec = this.#spec;
    if (spec.kind === "runtime-new") {
      this.#setSpec({
        kind: "runtime",
        hostId: spec.hostId,
        label: spec.label,
        key: info.key,
        witness: info.witness,
        ...(spec.project === undefined ? {} : { project: spec.project }),
      });
      this.#specChanged?.();
    } else if (spec.kind === "runtime" && isHerdr(spec) && info.path === "pty" && info.herdr) {
      // The names come from the record the attach's check verified.
      const { session, space } = info.herdr;
      if (spec.session !== session || spec.space !== space) {
        this.#setSpec(withOrigin(spec, info.herdr));
        this.#specChanged?.();
      }
    }
    this.#runtime?.attached(info);
  }

  /**
   * A create made its session and failed after that. The terminal turns into
   * an attach of that key, so Try again never creates a second session.
   */
  #created(info: Parameters<RuntimeEvents["created"]>[0]): void {
    if (this.#disposed) return;
    const spec = this.#spec;
    if (spec.kind !== "runtime-new") return;
    this.#setSpec({
      kind: "runtime",
      hostId: spec.hostId,
      label: spec.label,
      key: info.key,
      witness: info.witness,
      ...(spec.project === undefined ? {} : { project: spec.project }),
    });
    this.#specChanged?.();
  }

  /**
   * Holds the first open of this terminal until `until` settles. Called
   * right after it was made, by the pane that takes the place of one whose
   * session must close first.
   */
  holdOpenUntil(until: Promise<unknown>): void {
    this.#openGate = until.catch(() => undefined);
    this.#heldUntil = this.#openGate;
  }

  /** Cancels the supervised host's current reconnect. */
  stopReconnecting(): void {
    if (this.#status.kind !== "cached" || !this.#savedLinkHost || !this.#hostLinks) return;
    void this.#hostLinks
      .cancel(this.#savedLinkHost)
      .catch((error: unknown) => this.#linkFailed(error));
  }

  #inputLocked(): boolean {
    return this.#afterLoss || this.#staleScreen || this.#status.kind === "cached";
  }

  /** Hears what the user types here, for broadcast input. */
  setInputListener(listener: ((data: string) => void) | undefined, accept?: AcceptListener): void {
    this.#onAccept = accept;
    this.#onInput = listener;
  }

  #inputEpoch = 0;

  /**
   * Counts the changes to what this pane's automatic input was decided on:
   * a broadcast it left or joined, a sign-in prompt. A native write carries
   * the count it was decided at, and the backend refuses it once told of a
   * newer one.
   */
  get inputEpoch(): number {
    return this.#inputEpoch;
  }

  /** Bytes of this session's output the terminal has parsed. */
  get outputSeen(): number {
    return this.#parsedBytes;
  }

  /** Raises {@link inputEpoch} and tells the backend. O(1). */
  invalidateInput(): void | Promise<void> {
    this.#inputEpoch += 1;
    const acknowledgement = this.#session?.inputChanged?.(this.#inputEpoch);
    // Prompt changes also invalidate input without awaiting a UI transition.
    acknowledgement?.catch((error: unknown) =>
      console.warn("Could not report an input change", error),
    );
    return acknowledgement;
  }

  /** Whether the shell is asking for a password or another secret now. */
  get atSecretPrompt(): boolean {
    return atSecretPrompt(this.terminal.buffer.active);
  }

  /**
   * Types text a trigger sends, as `type` does (through the prod guard,
   * into the history, not broadcast), unless the shell is asking for a
   * secret or a full-screen program has the screen: there, keys would be a
   * password or an editor's commands. `false` when it was not sent.
   */
  sendFromTrigger(data: string): boolean {
    if (!this.canSendFromTrigger) return false;
    this.type(data);
    return true;
  }

  /**
   * Whether a command may go on the line: as for a trigger, and, where the
   * shell marks its prompts, at one.
   */
  get canInsertCommand(): boolean {
    return this.canSendFromTrigger && this.#marks.atPrompt !== false;
  }

  /**
   * Opens the completion list for the word being typed, from the command
   * specs: only where the shell marks its prompt (OSC 133) and waits at
   * it, on the normal screen, not at a password prompt, with the cursor at
   * the end of the line. `false` when there is nothing to offer.
   */
  async complete(): Promise<boolean> {
    this.#clearGhost();
    const prompt = this.#marks.promptMarker;
    let line = this.#typedLine();
    let typed = tokenize(line ?? "");
    let items: Suggestion[] = [];
    // The echo of the last keys may land while a spec loads: read again,
    // a few times, until the line holds still.
    for (let tries = 0; line !== undefined && tries < 3; tries += 1) {
      typed = tokenize(line);
      // oxlint-disable-next-line no-await-in-loop -- each try reads the line it waited for
      items = await suggest(typed, COMMANDS, loadSpec);
      const now = this.#typedLine();
      if (now === line) break;
      line = now;
      items = [];
    }
    if (
      this.#disposed ||
      this.#marks.promptMarker !== prompt ||
      line === undefined ||
      items.length === 0
    ) {
      this.#closeCompletion();
      return false;
    }
    const buffer = this.terminal.buffer.active;
    this.#clearGhost();
    this.#completionPrompt = prompt;
    this.#completion = {
      items,
      line,
      selected: 0,
      current: typed.current,
      column: buffer.cursorX,
      row: buffer.cursorY,
    };
    this.#notify();
    return true;
  }

  #clearGhost(): void {
    this.#suggestRevision++;
    this.#ghost?.dispose();
    this.#ghost = undefined;
  }
  #ghostHost(): string | undefined {
    if (
      this.#disposed ||
      this.#status.kind !== "running" ||
      this.#inputLocked() ||
      this.#transferring() ||
      !this.#config.historySuggestions ||
      this.#completion ||
      !this.#watched ||
      this.#guard?.pending ||
      this.#pasteQueue.length
    )
      return undefined;
    return this.#suggestions?.current(this.#integratedShell);
  }
  async #refreshGhost(): Promise<void> {
    this.#clearGhost();
    const host = this.#ghostHost();
    const prompt = this.#marks.promptMarker;
    const line = this.#typedLine();
    if (host === undefined || !prompt || !line || !this.#suggestions) {
      if (host === undefined || !prompt) this.#suggestCache = undefined;
      return;
    }
    const revision = this.#suggestRevision;
    if (this.#suggestCache?.host !== host || this.#suggestCache.prompt !== prompt) {
      this.#suggestCache = { host, prompt, data: this.#suggestions.read() };
    }
    try {
      const { history, snippets } = await this.#suggestCache.data;
      if (
        revision !== this.#suggestRevision ||
        this.#ghostHost() !== host ||
        this.#marks.promptMarker !== prompt ||
        this.#typedLine() !== line
      )
        return;
      const rest = historySuffix(line, history, snippets);
      const column = this.terminal.buffer.active.cursorX;
      if (!rest || column >= this.terminal.cols) return;
      const mark = this.terminal.registerMarker(0);
      if (!mark) return;
      const decoration = this.terminal.registerDecoration({
        marker: mark,
        x: column,
        width: this.terminal.cols - column,
        layer: "top",
      });
      if (!decoration) {
        mark.dispose();
        return;
      }
      decoration.onRender((element) => {
        element.textContent = rest;
        element.classList.add("terminal-history-suggestion");
        element.setAttribute("aria-hidden", "true");
      });
      this.#ghost = {
        host,
        prompt,
        line,
        rest,
        dispose: () => {
          decoration.dispose();
          mark.dispose();
        },
      };
    } catch {
      /* A locked or unreadable history offers no fallback. */
    }
  }
  #ghostKey(event: KeyboardEvent): boolean {
    const ghost = this.#ghost;
    if (!ghost || this.#accepting) return false;
    const plain = !event.altKey && !event.ctrlKey && !event.metaKey && !event.shiftKey;
    const word =
      event.key === "ArrowRight" &&
      !event.metaKey &&
      !event.shiftKey &&
      (this.#mac ? event.altKey && !event.ctrlKey : event.ctrlKey && !event.altKey);
    if (!word && !(plain && (event.key === "ArrowRight" || event.key === "End"))) return false;
    if (
      this.#ghostHost() !== ghost.host ||
      this.#marks.promptMarker !== ghost.prompt ||
      this.#typedLine() !== ghost.line
    )
      return false;
    const text = word ? suggestionWord(ghost.rest) : ghost.rest;
    // Valid while the host, prompt and typed line it was accepted for stand.
    // Output redraws the suggestion as a new object (a cursor shown or
    // hidden does), which changes none of them.
    this.#acceptText(
      text,
      () =>
        this.#suggestions?.current(this.#integratedShell) === ghost.host &&
        this.#marks.promptMarker === ghost.prompt &&
        this.#typedLine() === ghost.line,
      () => this.#clearGhost(),
    );
    event.preventDefault();
    return true;
  }
  /**
   * Later broadcast keys retain their original targets and wait for this
   * suffix: they go to peers when this pane sent them after it.
   */
  get pendingCompletion(): Promise<boolean> | undefined {
    return this.#accepting?.released;
  }

  #acceptText(text: string, valid: () => boolean, close: () => void): void {
    if (this.#status.kind !== "running" || this.#inputLocked() || this.atSecretPrompt) return;
    const deliver = () => this.type(text);
    if (this.#accepting) return;
    if (this.#onAccept) {
      // Reserve before the source probe. Both the prompt mark and the editable
      // line remain observable until the suffix reaches the original writer.
      const pending: PendingCompletion = { follow: [] };
      this.#accepting = pending;
      let settle!: (sent: boolean) => void;
      const validated = new Promise<boolean>((resolve) => {
        settle = resolve;
      });
      let release!: (sent: boolean) => void;
      pending.released = new Promise<boolean>((resolve) => {
        release = resolve;
      });
      const session = this.#session;
      const prompt = this.#marks.promptMarker;
      const probe = this.#onAccept(
        text,
        () => this.#accepting === pending && valid(),
        deliver,
        validated,
      );
      if (!probe) {
        this.#accepting = undefined;
        settle(false);
        release(false);
        return;
      }
      pending.result = probe.then(
        (sent) => sent && this.#accepting === pending && this.#marks.promptMarker === prompt,
        () => false,
      );
      void pending.result.then((sent) => {
        settle(sent);
        if (this.#accepting !== pending) {
          release(false);
          return;
        }
        this.#accepting = undefined;
        if (sent || pending.follow.length) close();
        // A refused suffix is dropped; keys typed after it still belong to
        // this prompt when the stream and the prompt are the same.
        const keep =
          sent ||
          (!this.#disposed && this.#session === session && this.#marks.promptMarker === prompt);
        release(keep);
        if (keep) for (const send of pending.follow) send();
      });
    } else if (valid()) {
      this.#onInput?.(text);
      deliver();
      close();
    }
  }

  /** The completion list showing, if any. For `useSyncExternalStore`. */
  getCompletion = (): CompletionState | undefined => this.#completion;

  /** Types the rest of suggestion `index`, and a space, without Enter. */
  acceptCompletion(index?: number): void {
    if (this.#inputLocked()) return;
    const open = this.#completion;
    const item = open?.items[index ?? open.selected];
    if (!open || !item || !item.name.startsWith(open.current)) return;
    // The host may have redrawn the line, or asked something else, since.
    if (this.#marks.promptMarker !== this.#completionPrompt || this.#typedLine() !== open.line) {
      this.#closeCompletion();
      return;
    }
    const rest = `${item.name.slice(open.current.length)} `;
    // oxlint-disable-next-line no-control-regex -- control characters are what it refuses
    if (/[\u0000-\u001f\u007f-\u009f]/u.test(rest)) return;
    // As if typed: panes typing together get it too, as they got the rest
    // of the word.
    const prompt = this.#marks.promptMarker;
    // As for a suggestion: the prompt and the line, whatever closed the list.
    this.#acceptText(
      rest,
      () => this.#marks.promptMarker === prompt && this.#typedLine() === open.line,
      () => this.#closeCompletion(),
    );
  }

  /** A cell's size on screen, in CSS pixels, to place the list at the cursor. */
  cellSize(): { width: number; height: number } {
    const screen = this.terminal.element?.querySelector(".xterm-screen");
    const width = screen ? screen.clientWidth / this.terminal.cols : 0;
    const height = screen ? screen.clientHeight / this.terminal.rows : 0;
    return { width, height };
  }

  /**
   * Keys on their way to the shell, past the guard: a line sent leaves the
   * prompt until the shell marks another, for a shell that sends no C mark.
   */
  #sent(data: string): void {
    if (/[\r\n]/u.test(data)) this.#marks.submitted();
  }

  /**
   * Whether `data` is what xterm.js answered to a program's query, not a
   * key: a cursor report only while one was asked for, since Shift+F3
   * sends the same bytes.
   */
  #isReply(data: string): boolean {
    if (!TERMINAL_REPLY.test(data)) return false;
    // oxlint-disable-next-line no-control-regex -- a cursor position report
    if (!/^\u001b\[\??\d+;\d+R$/u.test(data)) return true;
    if (this.#cursorQueries === 0) return false;
    this.#cursorQueries -= 1;
    return true;
  }

  #closeCompletion(): void {
    if (!this.#completion) return;
    this.#completion = undefined;
    this.#notify();
  }

  /** The keys the list takes while it shows; `true` when one was taken. */
  #completionKey(event: KeyboardEvent): boolean {
    const open = this.#completion;
    if (!open || this.#accepting) return false;
    if (["Shift", "Control", "Alt", "Meta"].includes(event.key)) return false;
    const plain = !event.ctrlKey && !event.altKey && !event.metaKey && !event.shiftKey;
    if (plain && (event.key === "ArrowDown" || event.key === "ArrowUp")) {
      const step = event.key === "ArrowDown" ? 1 : -1;
      const count = open.items.length;
      this.#completion = { ...open, selected: (open.selected + step + count) % count };
      this.#notify();
      event.preventDefault();
      return true;
    }
    if (plain && (event.key === "Enter" || event.key === "Tab")) {
      // The line moved on since the list opened: the key is the shell's.
      if (this.#marks.promptMarker !== this.#completionPrompt || this.#typedLine() !== open.line) {
        this.#closeCompletion();
        return false;
      }
      event.preventDefault();
      this.acceptCompletion();
      return true;
    }
    if (plain && event.key === "Escape") {
      event.preventDefault();
      this.#closeCompletion();
      return true;
    }
    // Anything else closes the list and goes to the shell as it would.
    this.#closeCompletion();
    return false;
  }

  /**
   * The command line typed so far, from where the shell said input starts
   * to the cursor, when the cursor ends it; `undefined` when completing
   * would guess.
   */
  #typedLine(): string | undefined {
    const screen = this.terminal.buffer.active;
    const input = this.#marks.input;
    if (screen.type === "alternate" || !input || this.atSecretPrompt) return undefined;
    const row = screen.baseY + screen.cursorY;
    if (input.line > row || row - input.line > 16) return undefined;
    let text = "";
    for (let y = input.line; y <= row; y += 1) {
      const line = screen.getLine(y);
      if (!line) return undefined;
      if (y > input.line && !line.isWrapped) return undefined;
      const from = y === input.line ? input.x : 0;
      const to = y === row ? screen.cursorX : this.terminal.cols;
      if (
        y === row &&
        (line.translateToString(true, to) !== "" || screen.getLine(y + 1)?.isWrapped)
      )
        return undefined;
      text += line.translateToString(false, from, to);
    }
    return text;
  }

  /**
   * Whether a trigger may type now: not at a password prompt, not into a
   * full-screen program, not over a line the user is typing (with Enter,
   * it would run).
   */
  get canSendFromTrigger(): boolean {
    return !(
      this.#inputLocked() ||
      this.terminal.buffer.active.type === "alternate" ||
      this.atSecretPrompt ||
      this.#typing
    );
  }

  /**
   * Whether the user has typed on the current line: keys since the last
   * Enter, Ctrl+C, Ctrl+D, or Ctrl+U.
   */
  #typing = false;
  #typingRevision = 0;

  #noteTyping(data: string): void {
    const end = Math.max(
      data.lastIndexOf("\r"),
      data.lastIndexOf("\n"),
      data.lastIndexOf("\u0003"),
      data.lastIndexOf("\u0004"),
      data.lastIndexOf("\u0015"),
    );
    const after = data.slice(end + 1);
    // Keys that type something: not a lone escape sequence such as an arrow.
    // oxlint-disable-next-line no-control-regex -- escape sequences are what is left out
    const typed = after.replaceAll(/\u001b(\[[0-9;?]*[ -/]*[@-~]|O.|.)/gu, "").length > 0;
    if (end >= 0 || typed) {
      this.#typing = typed;
      this.#typingRevision += 1;
    }
  }

  /**
   * Types keys another pane's user typed: a paste is bracketed or not as
   * this pane's shell asked, whatever the other one did.
   */
  typeShared(data: string): void {
    const pasted = pastedText(data);
    this.type(
      pasted === undefined ? data : asPaste(pasted, this.terminal.modes.bracketedPasteMode),
      { paste: true },
    );
  }

  /**
   * Whether anything was typed, pasted or interrupted in this pane: keys,
   * snippets, broadcast, mouse reports. Answers xterm.js gives to a
   * program's queries do not count. A pane nobody used can close without
   * losing anything the person did.
   */
  get used(): boolean {
    return this.#used;
  }
  #used = false;

  #automatic:
    | { admission: AutomaticAdmission; session: TerminalSession; claimed: boolean }
    | undefined;

  /** Capture one synchronous type/interrupt call; deferred stages own its delivery. */
  withAutomaticInput(admission: AutomaticAdmission, deliver: () => void): void {
    const session = this.#session;
    if (!session || this.#disposed || this.#status.kind !== "running" || this.#inputLocked()) {
      admission.finish(false);
      return;
    }
    const previous = this.#automatic;
    const operation = { admission, session, claimed: false };
    this.#automatic = operation;
    try {
      deliver();
    } finally {
      this.#automatic = previous;
      if (!operation.claimed) admission.finish(false);
    }
  }

  #claimDelivery(): GuardDelivery | undefined {
    const operation = this.#automatic;
    if (!operation) return undefined;
    operation.claimed = true;
    const { admission, session } = operation;
    const typingRevision = this.#typingRevision;
    return {
      drop: () => admission.finish(false),
      send: (data) =>
        new Promise<boolean>((resolve) => {
          this.#input.push({
            kind: "automatic",
            write: async () => {
              if (
                this.#session !== session ||
                this.#disposed ||
                this.#status.kind !== "running" ||
                this.#inputLocked()
              )
                return false;
              const sent = await admission.write(session, data);
              if (sent && this.#session === session && !this.#disposed) {
                // Keys typed while the write waited describe the newer line.
                if (this.#typingRevision === typingRevision) this.#noteTyping(data);
                this.#checkFill();
                this.#sent(data);
                this.#recorder?.input(data);
              }
              return sent;
            },
            finish: (sent) => {
              admission.finish(sent);
              resolve(sent);
            },
          });
        }),
    };
  }

  /** Ctrl+C at once, ahead of input the prod guard holds for a check. */
  interrupt(): void {
    if (this.#inputLocked() || this.#automatic?.claimed || (this.#automatic && !this.#input.idle))
      return;
    if (!this.#automatic) this.#accepting = undefined;
    const delivery = this.#claimDelivery();
    this.#used = true;
    this.#clearPasteQueue();
    if (this.#guard) {
      this.#guard.interrupt(delivery);
    } else if (delivery) {
      void delivery.send("\u0003");
    } else {
      this.#recorder?.input("\u0003");
      this.#input.push({ kind: "text", data: "\u0003" });
    }
  }

  /**
   * Sends `data` as typed keys: through the prod guard when the host has
   * one, which asks before anything with Enter in it runs, and into the
   * history as the user's own input would go. Multi-line paste input on
   * non-guarded hosts asks when `terminal.paste` is `"ask"` (and always on
   * production hosts); programmatic calls such as startup snippets are not
   * gated by `terminal.paste`. When `broadcast` is set, pastes are held from
   * broadcast peers until this pane confirms and delivers them.
   */
  type(data: string, options?: { paste?: boolean; broadcast?: boolean }): void {
    if (this.#inputLocked() || this.#automatic?.claimed || (this.#automatic && !data)) return;
    if (this.#accepting && !this.#automatic) {
      this.#accepting.follow.push(() => this.type(data, options));
      return;
    }
    const delivery = this.#claimDelivery();
    if (!TERMINAL_REPLY.test(data)) this.#used = true;
    // Broadcast keys and snippets type on the line as the user's own do.
    if (!delivery) {
      this.#noteTyping(data);
      this.#checkFill();
    }
    const fromPaste = options?.paste === true;
    const broadcast = options?.broadcast === true ? () => this.#onInput?.(data) : undefined;
    if (this.#pasteQueue.length > 0) {
      if (
        fromPaste &&
        (this.#config.paste === "ask" || this.#guardSource?.prod()) &&
        isMultiLinePaste(data)
      ) {
        this.#enqueuePaste(data, broadcast, delivery);
      } else {
        this.#pasteQueue.push({
          kind: "input",
          data,
          ...(delivery ? { delivery } : {}),
          ...(broadcast ? { broadcast } : {}),
        });
      }
      return;
    }
    if (this.#guard && this.#guardSource?.active()) {
      const defer =
        broadcast !== undefined &&
        (this.#guard.pending ||
          (fromPaste && (isMultiLinePaste(data) || pastedText(data) !== undefined)));
      if (defer) {
        this.#guard.input(data, broadcast, delivery);
      } else {
        broadcast?.();
        this.#guard.input(data, undefined, delivery);
      }
    } else if (
      fromPaste &&
      (this.#config.paste === "ask" || this.#guardSource?.prod()) &&
      isMultiLinePaste(data)
    ) {
      this.#enqueuePaste(data, broadcast, delivery);
    } else if (this.#guard) {
      broadcast?.();
      this.#guard.input(data, undefined, delivery);
    } else {
      broadcast?.();
      this.#deliver(data, delivery);
    }
  }

  #deliver(data: string, delivery?: GuardDelivery): void {
    if (delivery) {
      void delivery.send(data);
      return;
    }
    this.#sent(data);
    this.#recorder?.input(data);
    this.#input.push({ kind: "text", data });
  }

  #enqueuePaste(data: string, broadcast?: () => void, delivery?: GuardDelivery): void {
    const request: PasteRequest = {
      text: pasteBody(data),
      lines: pasteLineCount(data),
    };
    this.#pasteQueue.push({
      kind: "paste",
      request,
      data,
      ...(delivery ? { delivery } : {}),
      ...(broadcast ? { broadcast } : {}),
    });
    this.#notify();
  }

  #clearPasteQueue(): void {
    if (this.#pasteQueue.length === 0) return;
    for (const entry of this.#pasteQueue) entry.delivery?.drop();
    this.#pasteQueue = [];
    this.#notify();
  }

  /** Pending multi-line paste confirmation, if any. For `useSyncExternalStore`. */
  getPasteRequest = (): PasteRequest | undefined => {
    const head = this.#pasteQueue[0];
    return head?.kind === "paste" ? head.request : undefined;
  };

  /**
   * Answers the pending multi-line paste confirmation; true sends the paste
   * and any input queued behind it, false drops the paste and discards input
   * queued behind it so a follow-up Enter never submits an unrelated prompt.
   */
  answerPaste(paste: boolean): void {
    const pending = this.#pasteQueue.shift();
    if (!pending || pending.kind !== "paste") return;
    if (paste && !this.#disposed && !this.#inputLocked()) {
      this.#flushHeldInput(pending.data, pending.broadcast, pending.delivery);
    } else pending.delivery?.drop();
    while (this.#pasteQueue[0]?.kind === "input") {
      const next = this.#pasteQueue.shift();
      if (paste && next && !this.#disposed && !this.#inputLocked()) {
        this.#flushHeldInput(next.data, next.broadcast, next.delivery);
      } else next?.delivery?.drop();
    }
    this.#notify();
    if (this.#pasteQueue.length === 0) this.focus();
  }

  #flushHeldInput(data: string, broadcast?: () => void, delivery?: GuardDelivery): void {
    if (this.#guard && this.#guardSource?.active()) {
      this.#guard.input(data, broadcast, delivery);
    } else {
      broadcast?.();
      if (this.#guard) {
        this.#guard.input(data, undefined, delivery);
      } else {
        this.#deliver(data, delivery);
      }
    }
  }

  /** Quiet notice when an OSC 52 request was denied by clipboard policy. */
  getClipboardBlocked = (): ClipboardBlocked | undefined => this.#clipboardBlocked;

  /** Hides the quiet clipboard-blocked notice in the status bar. */
  dismissClipboardNotice(): void {
    if (!this.#clipboardBlocked) return;
    this.#clipboardBlocked = undefined;
    this.#notify();
  }

  /** Allows OSC 52 clipboard access for this session (in memory) or for this saved host (in settings). */
  async allowClipboard(scope: "session" | "host"): Promise<void> {
    const blocked = this.#clipboardBlocked;
    if (!blocked || !this.#clipboardGate) return;
    if (scope === "session") {
      await this.#clipboardGate.allowSession(blocked.sessionId, blocked.access);
    } else {
      const updated = await this.#clipboardGate.allowHost(blocked.sessionId, blocked.access);
      this.#onClipboardHostAllowed?.(updated.hostId, updated.settings);
    }
    if (this.#clipboardBlocked?.sessionId === blocked.sessionId) {
      this.#clipboardBlocked = undefined;
      this.#notify();
    }
  }

  #handleOsc52(raw: string): void {
    const parsing = this.#outputEpochs[0];
    if (this.#disposed || (parsing && parsing.epoch !== this.#openEpoch)) return;
    const parsed = parseOsc52(raw);
    if (!parsed || parsed.payload.length > MAX_OSC52_PAYLOAD) return;
    const sessionId = this.#session?.id;
    const gate = this.#clipboardGate;
    if (parsed.payload === "?") {
      if (sessionId === undefined || !gate) return;
      void gate
        .osc52Read(sessionId)
        .then((outcome) => {
          if (this.#disposed || this.#session?.id !== sessionId) return;
          if (outcome.kind === "allowed") {
            const reply = `\u001b]52;${parsed.selection};${outcome.payload}\u001b\\`;
            this.#input.push({ kind: "text", data: reply });
          }
        })
        .catch(() => {});
      return;
    }
    if (!gate || (sessionId === undefined && !this.#opening)) return;
    // Only the payload is needed for writes. Retain a bounded suffix, so
    // the last permissible clipboard value is never replaced by an older one.
    while (
      this.#startupClipboard.length >= 64 ||
      this.#startupClipboardBytes + parsed.payload.length > MAX_OSC52_PAYLOAD
    ) {
      const removed = this.#startupClipboard.shift();
      if (removed === undefined) break;
      this.#startupClipboardBytes -= removed.length;
      this.#coalescedClipboard++;
    }
    this.#startupClipboard.push(parsed.payload);
    this.#startupClipboardBytes += parsed.payload.length;
    if (sessionId !== undefined) void this.#drainClipboard(sessionId);
  }

  async #drainClipboard(sessionId: number): Promise<void> {
    const epoch = this.#openEpoch;
    if (this.#clipboardWriterEpoch === epoch || !this.#clipboardGate) return;
    this.#clipboardWriterEpoch = epoch;
    const current = () =>
      !this.#disposed && this.#openEpoch === epoch && this.#session?.id === sessionId;
    try {
      while (current()) {
        if (this.#coalescedClipboard) {
          this.#clipboardSkipped = {
            sessionId,
            count: this.#coalescedClipboard + (this.#clipboardSkipped?.count ?? 0),
          };
          this.#notify();
          this.#coalescedClipboard = 0;
        }
        const payload = this.#startupClipboard.shift();
        if (payload === undefined) return;
        this.#startupClipboardBytes -= payload.length;
        try {
          // oxlint-disable-next-line no-await-in-loop -- Clipboard writes must complete in arrival order.
          const outcome = await this.#clipboardGate.osc52Write(sessionId, payload);
          if (!current()) return;
          if (outcome.kind === "allowed") {
            if (this.#clipboardBlocked) {
              this.#clipboardBlocked = undefined;
              this.#notify();
            }
          } else {
            const prev = this.#clipboardBlocked;
            this.#clipboardBlocked = {
              sessionId,
              hostId: outcome.hostId,
              access: "write",
              count: prev?.sessionId === sessionId ? prev.count + 1 : 1,
            };
            this.#notify();
          }
        } catch {
          /* Continue processing later requests when the clipboard is unavailable. */
        }
      }
    } finally {
      if (this.#clipboardWriterEpoch === epoch) this.#clipboardWriterEpoch = undefined;
    }
  }

  get status(): TerminalStatus {
    return this.#status;
  }

  /** The saved host's link status once this pane watches it: the source of host state. */
  get hostLink(): LinkView | undefined {
    return this.#link;
  }

  /** The backend's id for the session running now, if one is. */
  get sessionId(): number | undefined {
    return this.#session?.id;
  }

  /**
   * What the pane shows about filling a password: an offer at a prompt
   * (the saved host's login identity, its name `null` while the vault is
   * locked), a warning that the host showed what was typed, or why a fill
   * did not happen. For `useSyncExternalStore`.
   */
  getFill = (): FillState | undefined => this.#fill;

  /** Files the host sends: an offer, progress, or how it ended. For `useSyncExternalStore`. */
  getZmodem = (): ZmodemState | undefined => this.#zmodem?.state(this.#session?.id);

  #transferring(): boolean {
    const state = this.getZmodem();
    return state?.kind === "offered" || state?.kind === "moving";
  }

  /** The user's answer to the host's offer. */
  answerZmodem(accept: boolean): void {
    const id = this.#session?.id;
    if (id === undefined || !this.#zmodem) return;
    this.#zmodem.answer(id, accept).catch(ignoreEndedSession);
    this.focus();
  }

  cancelZmodem(): void {
    const id = this.#session?.id;
    if (id === undefined || !this.#zmodem) return;
    this.#zmodem.client.cancel(id).catch(ignoreEndedSession);
  }

  revealReceived(): void {
    this.#zmodem?.client.reveal().catch(ignoreEndedSession);
  }

  /** Hides how the last transfer ended. */
  dismissZmodem(): void {
    const id = this.#session?.id;
    if (id !== undefined) this.#zmodem?.dismiss(id);
    this.focus();
  }

  readonly #zmodem: ZmodemHub | undefined;
  readonly #stopZmodem: (() => void) | undefined;

  /**
   * Types the saved host's login password at the prompt the pane shows,
   * without Enter: the backend checks the prompt itself and sends it, the
   * view never sees it. In turn with keys already queued. `"locked"` when
   * the vault must be unlocked first.
   */
  async fillPassword(): Promise<"filled" | "locked" | "failed" | "none"> {
    const prompt = this.#fillPrompt();
    if (this.#fill?.kind !== "offer" || prompt === undefined || prompt.key !== this.#offered) {
      return "none";
    }
    this.#used = true;
    const seen = this.#parsedBytes;
    try {
      await new Promise<void>((resolve, reject) =>
        this.#input.push({
          kind: "secret",
          seen,
          done: (error) => (error === undefined ? resolve() : reject(error)),
        }),
      );
    } catch (error) {
      if (error instanceof SessionCommandError && error.code === "vault_locked") return "locked";
      if (error instanceof SessionCommandError && error.code === "cancelled") {
        // Output came since the prompt was read: look again, and offer
        // again if it still stands.
        this.#offered = undefined;
        this.#checkFill();
        return "failed";
      }
      this.#fill = { kind: "failed", message: messageOf(error), line: prompt.key };
      this.#notify();
      return "failed";
    }
    this.#filled?.dispose();
    this.#filled = this.#markRow(prompt.row);
    this.#filledKey = prompt.key;
    this.#fill = undefined;
    this.#notify();
    // A real password prompt shows nothing of what is typed (or `*`s). A
    // host that shows it was not asking for a password: the user should
    // know, and clear the line (Ctrl+U) before pressing Enter.
    setTimeout(() => {
      if (this.#disposed) return;
      const now = this.#cursorTail();
      const added = now.text.startsWith(prompt.text)
        ? now.text.slice(prompt.text.length)
        : now.text;
      // The prompt's own row, by its marker: with scrollback full, another
      // line comes to sit at the same index.
      const filled = this.#filled;
      const same = filled !== undefined && !filled.isDisposed && filled.line === now.row;
      if (same && /[^\s*•●]/u.test(added)) {
        this.#fill = { kind: "echoed", line: this.#cursorTail().key };
        this.#notify();
      }
    }, ECHO_CHECK_MS);
    return "filled";
  }

  /** Bytes of the current session's output parsed so far. */
  #parsedBytes = 0;
  #fill: FillState | undefined;
  /** The prompt the offer is for. */
  #offered: string | undefined;
  /** The prompt last filled, by a marker on its row: not offered again. */
  #filled: IMarker | undefined;
  #filledKey: string | undefined;
  #offerTimer: ReturnType<typeof setTimeout> | undefined;

  #markRow(row: number): IMarker | undefined {
    const buffer = this.terminal.buffer.active;
    return this.terminal.registerMarker(row - (buffer.baseY + buffer.cursorY));
  }

  /**
   * The last [`TAIL`] characters of the cursor's line, where it starts,
   * and a key for it. Reads only the rows the tail is in, however long the
   * line: O(TAIL + rows to its start).
   */
  #cursorTail(): { key: string; text: string; row: number } {
    const buffer = this.terminal.buffer.active;
    const cursor = buffer.baseY + buffer.cursorY;
    let start = cursor;
    for (let back = 0; back < 512 && start > 0 && buffer.getLine(start)?.isWrapped; back += 1) {
      start -= 1;
    }
    let text = "";
    for (let row = cursor; row >= start && text.length < TAIL; row -= 1) {
      text = (buffer.getLine(row)?.translateToString(row === cursor) ?? "") + text;
    }
    text = text.slice(-TAIL);
    return { key: `${start}:${text}`, text, row: start };
  }

  /** The prompt the vault may fill now, if the pane shows one. */
  #fillPrompt(): { key: string; text: string; row: number } | undefined {
    if (
      !this.#session?.fillOffer ||
      this.#status.kind !== "running" ||
      this.terminal.buffer.active.type !== "normal" ||
      this.#typing
    ) {
      return undefined;
    }
    const tail = this.#cursorTail();
    if (!isPasswordPrompt(tail.text)) return undefined;
    // The same prompt, filled already: its row's marker still there.
    const filled = this.#filled;
    if (
      filled !== undefined &&
      !filled.isDisposed &&
      filled.line === tail.row &&
      this.#filledKey === tail.key
    ) {
      return undefined;
    }
    return tail;
  }

  /**
   * Offers, or takes back the offer, as the cursor's line changes. The
   * backend is asked once the line has stood for [`OFFER_MS`]: a prompt
   * waits for its answer, a log line scrolling past does not. A warning
   * or a failure stays until the line changes. O(tail).
   */
  #checkFill(): void {
    const prompt = this.#fillPrompt();
    const line = prompt?.key ?? this.#cursorTail().key;
    if (this.#fill !== undefined && this.#fill.kind !== "offer" && this.#fill.line !== line) {
      this.#fill = undefined;
      this.#notify();
    }
    if (
      prompt === undefined &&
      this.#filled !== undefined &&
      this.#cursorTail().row !== this.#filled.line
    ) {
      // The cursor left the filled prompt: a later one, however alike, is new.
      this.#filled.dispose();
      this.#filled = undefined;
      this.#filledKey = undefined;
    }
    const key = prompt?.key;
    if (key === this.#offered) return;
    this.#offered = key;
    clearTimeout(this.#offerTimer);
    if (this.#fill?.kind === "offer") {
      this.#fill = undefined;
      this.#notify();
    }
    const session = this.#session;
    if (key === undefined || !session?.fillOffer) return;
    this.#offerTimer = setTimeout(() => {
      if (this.#offered !== key || this.#fillPrompt()?.key !== key) return;
      session
        .fillOffer?.()
        .then((offer) => {
          if (this.#offered !== key || !offer) return;
          this.#fill = { kind: "offer", identity: offer.identity, login: offer.login };
          this.#notify();
        })
        .catch(() => {});
    }, OFFER_MS);
  }

  /** The recording of this pane in progress, if any. For `useSyncExternalStore`. */
  getRecording = (): RecordingView | undefined => this.#recording;

  /** Marks the pane as recording, or not, for its badge. */
  setRecording(recording: RecordingView | undefined): void {
    if (this.#recording === recording) return;
    this.#recording = recording;
    this.#notify();
  }

  /**
   * The screen as it is now, as text that draws it again: where a recording
   * begun now starts. The screen only: scrollback from before the user
   * asked to record stays out of it. O(screen).
   */
  screenSnapshot(): string {
    if (!this.#serialize) {
      this.#serialize = new SerializeAddon();
      this.terminal.loadAddon(this.#serialize);
    }
    // Between escape sequences, the state that follows is exact; in the
    // middle of one, the screen alone is still the best start there is.
    return (
      snapshot(this.terminal, this.#serialize, 0) ?? this.#serialize.serialize({ scrollback: 0 })
    );
  }

  get search(): SearchAddon {
    return this.#search;
  }

  get rendererKind(): "webgl" | "dom" {
    return this.#webgl ? "webgl" : "dom";
  }

  /** For `useSyncExternalStore`. */
  subscribe = (listener: Listener): (() => void) => {
    this.#listeners.add(listener);
    return () => this.#listeners.delete(listener);
  };

  getStatus = (): TerminalStatus => this.#status;

  /**
   * Where a reattach over a cached screen stands for the Cached bar, as a
   * primitive for `useSyncExternalStore`. The view reads it through the
   * store, since a getter read in memoized JSX goes stale.
   */
  getLiveSession = (): LiveSessionStep | undefined => {
    if (this.canShowLiveSession) return this.#readScreen ? "comparable" : "offered";
    if (this.liveSessionReadOnly) return this.#readScreen ? "comparing" : "unmarked";
    if (this.#checking && this.#staleScreen && this.#session && !this.#opening) return "checking";
    if (!this.liveReadOnly) return undefined;
    return this.#markOverdue ? "unmarked" : "marking";
  };

  /** The question waiting for the user, if any. For `useSyncExternalStore`. */
  getPrompt = (): PromptKind | undefined => this.#prompts[0]?.prompt;

  /** Whether the prod guard checks this terminal's commands now. */
  get guarded(): boolean {
    return this.#guardSource?.active() ?? false;
  }

  /** For `useSyncExternalStore`: changes when the host's guard is turned on or off. */
  subscribeGuard = (listener: Listener): (() => void) =>
    this.#guardSource?.subscribe(listener) ?? (() => {});

  /** The prod guard's question, if any. For `useSyncExternalStore`. */
  getGuardRequest = (): GuardRequest | undefined => this.#guardRequest?.request;

  /** Answers the question `getGuardRequest` returned; true runs it. */
  answerGuard(run: boolean): void {
    const pending = this.#guardRequest;
    if (!pending) return;
    this.#guardRequest = undefined;
    pending.resolve(run);
    this.#notify();
    this.focus();
  }

  /** Answers the question `getPrompt` returned. */
  answer(answer: AnswerSpec): void {
    const pending = this.#prompts.shift();
    if (!pending) return;
    pending.resolve(answer);
    this.#notify();
    if (this.#prompts.length === 0) this.focus();
  }

  #folderTrial:
    | {
        spec: Extract<SessionSpec, { kind: "local" | "host" }> & { folder: string };
        confirmed: () => void;
      }
    | undefined;

  get repairFolder(): string {
    const spec = this.#folderTrial?.spec ?? this.spec;
    return spec.kind === "host" || spec.kind === "local" ? (spec.folder ?? "") : "";
  }

  /** A candidate is sent only to the opener. Workspace saves still see the last
   * persisted specification until that native open succeeds. */
  retryInFolder(folder: string, confirmed: () => void): string | undefined {
    if (new TextEncoder().encode(folder).length > MAX_PATH_BYTES) {
      return `Enter a folder of at most ${MAX_PATH_BYTES} UTF-8 bytes.`;
    }
    if (
      (this.#spec.kind !== "host" && this.#spec.kind !== "local") ||
      this.#status.kind !== "failed" ||
      this.#opening ||
      this.#disposed
    )
      return undefined;
    this.#folderTrial = { spec: { ...this.#spec, folder }, confirmed };
    this.retry();
    return undefined;
  }

  /**
   * Opens the session again after it failed to start or lost its
   * connection. `focus: false` leaves the keyboard where it is, for a retry
   * started from outside the pane.
   */
  retry(options?: { readonly focus?: boolean }): void {
    // A lost agent starts again only through [`startNewAgent`].
    if (this.#status.kind === "failed" && this.#status.agentLost === true) return;
    this.#reopen(options);
  }

  #reopen(options?: { readonly focus?: boolean }): void {
    if (this.#disposed || this.#status.kind !== "failed" || this.#opening) return;
    // A window of a client that ended is never opened again with its control.
    if (this.#spec.kind === "runtime" && this.#spec.control !== undefined && this.#retryByKey?.()) {
      return;
    }
    // After a lost connection the screen is the user's work: keep it,
    // through as many retries as it takes.
    this.#afterLoss = this.#status.afterLoss === true;
    if (!this.#afterLoss) this.terminal.reset();
    this.#setStatus({ kind: "starting" });
    this.#open();
    if (options?.focus !== false) this.focus();
  }

  /** The project picker confirmed a new path. Let the opener resolve it from the project. */
  retryInProjectFolder(): void {
    this.#folderTrial = undefined;
    this.retry();
  }

  /** What to call this terminal before a program sets a title. */
  get defaultTitle(): string {
    switch (this.spec.kind) {
      case "plain-agent":
        return this.spec.label;
      case "host":
      case "telnet":
      case "mosh":
      case "runtime":
      case "runtime-new":
        return this.spec.label;
      case "serial":
        return describePort(this.spec.port);
      case "unavailable":
        return this.spec.label;
      default:
        return "Terminal";
    }
  }

  /** The title the shell or program set with OSC 0 or 2, or "" if none. */
  get title(): string {
    return this.#title;
  }

  /**
   * Lets the app handle its own shortcuts before xterm.js sees the key.
   * `handle` returns true when it consumed the event.
   */
  setKeyHandler(handle: (event: KeyboardEvent) => boolean): void {
    this.terminal.attachCustomKeyEventHandler(
      (event) =>
        !(
          event.type === "keydown" &&
          (this.#completionKey(event) || this.#ghostKey(event) || handle(event))
        ),
    );
  }

  /** The highlight sets, or the host's list of them, changed. */
  refreshHighlights(): void {
    this.#highlighter?.refresh();
    this.#watcher?.refresh();
  }

  /**
   * The Terminal settings of this pane's host changed. Font, size, line
   * height, cursor and colour scheme apply now; the options that change the
   * cell size are set together and followed by one fit, so the session hears
   * one resize. Scrollback and shell integration stay what the session
   * started with (see `takeConfig`).
   */
  #configChanged(): void {
    if (this.#disposed) return;
    const next = takeConfig(this.#config, this.#feed.current(), this.#started);
    const plan = planConfig(this.#config, next);
    this.#config = next;
    if (this.#suggestions) void this.#refreshGhost();
    Object.assign(this.terminal.options, plan.options);
    this.#markLigatures();
    if (plan.domRenderer) this.#retireWebgl();
    if (plan.refit && this.#host) {
      this.#fit.fit();
      this.#resizeSession();
    }
  }

  /** Lets the stylesheet draw ligatures, or not, on this terminal. */
  #markLigatures(): void {
    this.terminal.element?.setAttribute("data-ligatures", this.#config.ligatures ? "on" : "off");
  }

  /** Re-reads the theme tokens, after the app switches light or dark. */
  refreshTheme(): void {
    if (this.#host) {
      this.terminal.options.theme = themeFrom(this.#host);
    }
  }

  /**
   * Marks the keys a pointer event makes, so they are not broadcast: only
   * while that event is dispatched. Capture sets the flag before xterm.js
   * turns the event into keys, and bubbling clears it after, so text an
   * IME commits on its own timer just before a click is still broadcast.
   * A timer clears it too, in case xterm.js stops the event.
   */
  #watchPointer(): void {
    const element = this.terminal.element;
    if (!element) return;
    const set = () => {
      this.#fromPointer = true;
      setTimeout(clear, 0);
    };
    const clear = () => {
      this.#fromPointer = false;
    };
    for (const type of ["wheel", "mousedown", "mouseup", "click"]) {
      element.addEventListener(type, set, { capture: true, passive: true });
      element.addEventListener(type, clear, { passive: true });
    }
  }

  /** Shows the terminal in `host`. Opens the session on the first call. */
  attach(host: HTMLElement): void {
    if (this.#disposed) {
      return;
    }
    if (this.#host && this.#host !== host) {
      this.detach();
    }
    this.#host = host;
    this.terminal.options.theme = themeFrom(host);
    if (this.terminal.element) {
      host.append(this.terminal.element);
    } else {
      this.terminal.open(host);
      this.#markLigatures();
      this.#watchPointer();
      const { textarea } = this.terminal;
      if (textarea) {
        this.#stopImeFix = startUnannouncedCompositions(textarea);
        if (this.terminal.element) this.#pin = new TextareaPin(this.terminal.element, textarea);
      }
    }
    this.#acquireWebgl();
    this.#highlighter?.wake();
    this.#fit.fit();
    this.#resizeSession();
    this.#observer = new ResizeObserver(() => this.#scheduleFit());
    this.#observer.observe(host);
    if (!this.#started) {
      this.#started = true;
      this.#open();
    }
  }

  /** An ordinary shell, serial connection or agent process stays alive after its tab leaves the view.
   * Runtime clients attach to persistent sessions and may release that attachment. */
  get keepsProcessOnSwitch(): boolean {
    return (
      this.#started &&
      this.#spec.kind !== "runtime" &&
      this.#spec.kind !== "runtime-new" &&
      ["starting", "running", "cached"].includes(this.getStatus().kind)
    );
  }

  /** A pending attach can acquire a control client. Wait until its callbacks have registered it. */
  async waitForRuntimeOpen(): Promise<void> {
    if (this.#spec.kind !== "runtime" && this.#spec.kind !== "runtime-new") return;
    await this.waitForOpenOrPrompt();
    if (this.getPrompt()) throw new Error("Answer the SSH prompt before opening a workspace.");
  }

  /** Releases this runtime client's permit and attachment claim before the next layout starts.
   * A failed detach leaves the live handle available for another attempt. */
  async releaseRuntimeForSwitch(): Promise<void> {
    if (this.#spec.kind !== "runtime" && this.#spec.kind !== "runtime-new") return;
    await this.waitForRuntimeOpen();
    const session = this.#session;
    if (!session) return;
    try {
      await session.close();
    } catch (error) {
      if (!isEndedSession(error)) throw error;
    }
    if (this.#session === session) {
      this.#session = undefined;
      this.#setStatus({ kind: "exited", code: null });
    }
  }

  /** Removes the terminal from its host. The session keeps running. */
  detach(): void {
    this.#observer?.disconnect();
    this.#observer = undefined;
    cancelAnimationFrame(this.#frame);
    this.terminal.element?.remove();
    this.#host = undefined;
  }

  /** Focuses the terminal, unless a prompt is open: the prompt keeps focus. */
  focus(): void {
    if (this.#prompts.length > 0 || this.#guardRequest || this.#pasteQueue.length > 0) return;
    this.terminal.focus();
  }

  /** Closes the session and frees the terminal. The controller is unusable after. */
  dispose(): void {
    if (this.#disposed) {
      return;
    }
    this.#disposed = true;
    clearTimeout(this.#markTimer);
    clearTimeout(this.#checkTimer);
    this.#accepting = undefined;
    this.#stopSuggestions?.();
    this.#clearGhost();
    this.#suggestCache = undefined;
    this.#stopConfig();
    this.#stopLink?.();
    this.#marks.dispose();
    this.#stopZmodem?.();
    this.detach();
    clearTimeout(this.#ackRetry);
    this.#openEpoch += 1;
    this.#startupClipboard = [];
    this.#startupClipboardBytes = 0;
    this.#coalescedClipboard = 0;
    this.#clipboardSkipped = undefined;
    this.#openingAbort?.abort();
    this.#retireWebgl();
    this.#guard?.dispose();
    this.#highlighter?.dispose();
    this.#watcher?.dispose();
    // A tab closed with a command running keeps what it printed so far.
    this.#recorder?.flush();
    this.#recorder?.dispose();
    this.#guardRequest?.resolve(false);
    this.#guardRequest = undefined;
    this.#clearPasteQueue();
    this.#clipboardBlocked = undefined;
    this.#input.close();
    this.#stopImeFix?.();
    this.#pin?.dispose();
    this.#output.close();
    for (const pending of this.#prompts.splice(0)) pending.resolve(CANCEL);
    if (this.#session) this.#zmodem?.dismiss(this.#session.id);
    const closing = this.#session?.close().catch(ignoreEndedSession);
    // Everything this terminal still owes the session limit: the close it
    // waited for before it opened, an open in flight that will be closed, and
    // its own session's close. A replacement waits for all of them, so a
    // chain of switches never reserves before the oldest permit is back.
    this.closed = Promise.all([this.#heldUntil, this.#inflight, closing]).then(() => undefined);
    this.#session = undefined;
    this.#settleOpened?.(undefined);
    this.terminal.dispose();
    this.#listeners.clear();
  }

  /** The session to send input to, waiting for one that is still opening. */
  async #writable(): Promise<TerminalSession | undefined> {
    // Keys typed at a lost session were meant for it, not for the next.
    if (this.#inputLocked()) return undefined;
    const epoch = this.#openEpoch;
    const pending = this.#opening ? this.#opened : undefined;
    const session = this.#session ?? (await pending);
    return epoch === this.#openEpoch && !this.#disposed && session === this.#session
      ? session
      : undefined;
  }

  #open(): void {
    // Restored from a tab the person had detached: nothing attaches, and the
    // pane shows it so, as it did when they detached it. The explicit attach
    // replaces this pane with one that opens the key.
    if (this.#spec.kind === "runtime" && this.#spec.detached === true) {
      this.#setStatus({ kind: "exited", code: null });
      return;
    }
    // A Herdr session waits for the person: any Herdr command may start a
    // stopped core, so none runs until they choose (ADR 0044).
    if (this.#spec.kind === "runtime" && this.#spec.waiting === true) {
      this.#setStatus({
        kind: "failed",
        code: undefined,
        message: `Waiting for you. Rescan or start the Herdr core on ${this.#spec.label}.`,
        waiting: true,
        ...(this.#afterLoss ? { afterLoss: true } : {}),
      });
      return;
    }
    // A create keeps one token for all its tries.
    if (this.#spec.kind === "runtime-new" && this.#spec.token === undefined) {
      this.#setSpec({ ...this.#spec, token: creationToken() });
    }
    const abort = new AbortController();
    this.#openingAbort = abort;
    const release = () => {
      if (this.#openingAbort === abort) this.#openingAbort = undefined;
    };
    this.#startupClipboard = [];
    this.#startupClipboardBytes = 0;
    this.#coalescedClipboard = 0;
    this.#clipboardSkipped = undefined;
    this.#integratedShell = undefined;
    const epoch = ++this.#openEpoch;
    const current = () => epoch === this.#openEpoch && !this.#disposed;
    /** This session already ended, perhaps before `open` returned. */
    let ended = false;
    this.#opening = true;
    this.#opened = new Promise((settle) => {
      this.#settleOpened = settle;
    });
    this.#sentSize = { cols: this.terminal.cols, rows: this.terminal.rows };
    // The backend counts output per session, from its first byte, which
    // may be parsed before `open` returns.
    this.#parsedBytes = 0;
    // The new session's first screen is its own to mark.
    this.#sessionWritten = 0;
    this.#sessionParsed = 0;
    this.#drawnAt = undefined;
    this.#screenDrawn = false;
    this.#ptyAttach = false;
    this.#unmarked = false;
    this.#markless = false;
    this.#checkScreen = undefined;
    this.#readScreen = undefined;
    this.#comparing = false;
    this.#duringRead = undefined;
    this.#seen = undefined;
    this.#paints = undefined;
    this.#checking = false;
    clearTimeout(this.#checkTimer);
    this.#checkTimer = undefined;
    this.#cacheAside = false;
    this.#asidePending = undefined;
    this.#asideShown = false;
    this.#discarding = false;
    this.#discardShown = false;
    this.#markOverdue = false;
    clearTimeout(this.#markTimer);
    this.#markTimer = undefined;
    // Over a cached screen, this attach's output waits for its answer.
    this.#held = this.#staleScreen ? [] : undefined;
    // A pane that took the place of another waits for that one's session to
    // close first, so the two never hold the session limit at once.
    const gate = this.#openGate;
    this.#openGate = undefined;
    const trial = this.#folderTrial;
    const checkFolder =
      trial || (this.#spec.kind === "local" && this.#spec.folder !== undefined)
        ? undefined
        : this.#checkRestoreFolder;
    const sessions: Pick<SessionClient, "open"> =
      gate || checkFolder
        ? {
            open: async (...args) => {
              await gate;
              // Gone while it waited: nothing is opened, so nothing is left
              // to close for the pane that took this one's place.
              if (!current()) throw new Error("the pane was replaced before it opened");
              await checkFolder?.();
              if (!current()) throw new Error("the pane was replaced before it opened");
              return this.#sessions.open(...args);
            },
          }
        : this.#sessions;
    this.#inflight = sessions
      .open(this.#withAgentRequest(trial?.spec ?? this.spec), this.#sentSize, {
        runtime: {
          attached: (info) => this.#attached(info),
          created: (info) => this.#created(info),
          topology: (event) => this.#runtime?.topology(event),
        },
        signal: abort.signal,
        onPrompt: (prompt, withdrawn) =>
          current() ? this.#ask(prompt, withdrawn) : Promise.resolve(CANCEL),
        onOutput: (data) => {
          if (current()) this.#write(data);
        },
        onExit: (code, lost) => {
          ended = true;
          if (!current()) return;
          this.#session = undefined;
          this.#clipboardSkipped = undefined;
          this.#recorder?.flush();
          if (
            lost &&
            (this.#savedLinkHost ||
              this.spec.kind === "telnet" ||
              (this.spec.kind === "plain-agent" && this.spec.hostId !== null))
          ) {
            this.#lost();
          } else {
            this.#afterLoss = false;
            const hostLinkLost = lost && this.spec.kind === "mosh";
            this.#setStatus({ kind: "exited", code, ...(hostLinkLost ? { lost: true } : {}) });
          }
        },
      })
      .then((opened) => {
        release();
        if (!current()) {
          // Stopped or gone while connecting.
          // The pane that took this one's place waits for this close too.
          return opened.close().catch(ignoreEndedSession);
        }
        this.#opening = false;
        const held = this.#held ?? [];
        this.#held = undefined;
        const setAside = this.#setAsideCache;
        this.#setAsideCache = false;
        if (ended) {
          this.#startupClipboard = [];
          this.#startupClipboardBytes = 0;
          this.#coalescedClipboard = 0;
          // The exit callback already handled this session.
          this.#settleOpened?.(undefined);
          return undefined;
        }
        if (trial) {
          this.#folderTrial = undefined;
          this.#setSpec(trial.spec);
          trial.confirmed();
          this.#specChanged?.();
        }
        if (this.#spec.kind === "plain-agent" && opened.agentKey) {
          this.#setSpec({
            kind: "plain-agent",
            label: this.#spec.label,
            hostId: this.#spec.hostId,
            hostLabel: this.#spec.hostLabel,
            key: opened.agentKey,
          });
        }
        this.#session = opened;
        void this.#drainClipboard(opened.id);
        this.#settleOpened?.(opened);
        // A new client: the link counts as down only from here on.
        this.#linkWasDown = false;
        this.#watchLink();
        if (this.#afterLoss) {
          this.terminal.write("\u001b[2m[connected again]\u001b[0m\r\n");
          this.#afterLoss = false;
        }
        if (this.#staleScreen && this.#ptyAttach && this.#unmarked) {
          // Attached again by a client that marks no first screen and
          // cannot be asked to: nothing says when its screen is complete.
          // The cached screen stays, input stays locked and the output stays
          // held until the person shows the live session
          // (`showLiveSession`), which stays read only unless a screen read
          // matches it.
          this.#held = held;
          this.#showCached();
        } else if (this.#staleScreen && this.#ptyAttach && setAside) {
          // Attached again by a client with no first screen to wait for, or
          // the person set the cached screen aside: it goes to the
          // scrollback, and the screen shows the session's own output alone.
          // Input stays locked until the mark. The output stays held until
          // the streams before this one are parsed, so none of theirs lands
          // after the cached screen went.
          this.#cacheAside = true;
          this.#held = held;
          this.#asidePending = () => {
            this.#asidePending = undefined;
            if (!current()) return;
            const waiting = this.#held ?? [];
            this.#held = undefined;
            this.#setCacheAside(() => {
              if (!current()) return;
              this.#asideShown = true;
              this.#waitForMark();
              this.#showCached();
            });
            for (const data of waiting) this.#write(data);
          };
          this.#showCached();
          if (this.#onlyCurrentOutput()) this.#asidePending();
        } else if (this.#staleScreen) {
          // Attached again: the Cached bar and the lock stay until the
          // session's own screen is in.
          for (const data of held) this.#write(data);
          if (this.#status.kind !== "cached") this.#setStatus({ kind: "running" });
          else this.#showCached();
          this.#maybeFresh();
          if (this.#staleScreen && this.#ptyAttach) {
            // A client that marks no first screen is asked at once; a marked
            // one only once its mark is overdue.
            if (this.#markless) this.#startChecks();
            else this.#waitForMark();
          }
        } else {
          this.#setStatus({ kind: "running" });
        }
        this.#flushAcknowledgements();
        // The grid may have changed while the session was opening.
        this.#resizeSession();
        return undefined;
      })
      .catch((error: unknown) => {
        release();
        if (!current()) return undefined;
        this.#opening = false;
        this.#held = undefined;
        this.#setAsideCache = false;
        this.#startupClipboard = [];
        this.#startupClipboardBytes = 0;
        this.#coalescedClipboard = 0;
        this.#settleOpened?.(undefined);
        // Questions the connect left unanswered no longer matter.
        for (const pending of this.#prompts.splice(0)) pending.resolve(CANCEL);
        const code = error instanceof SessionCommandError ? error.code : undefined;
        const errorClass = error instanceof SessionCommandError ? error.errorClass : undefined;
        const message = errorMessage(error);
        this.#setStatus({
          kind: "failed",
          message,
          code,
          ...(errorClass ? { errorClass } : {}),
          ...(error instanceof RestoreFolderError || code === "folder_unavailable"
            ? { projectFolder: true }
            : {}),
          ...(this.#afterLoss ? { afterLoss: true } : {}),
          // A new agent after a lost one failed: the person may start
          // another, with a new request, when they choose.
          ...(this.#afterLoss && this.#spec.kind === "plain-agent" && this.#agentRequest
            ? { agentLost: true }
            : {}),
        });
        return undefined;
      });
  }

  /** Keep the screen and close terminal modes and pending work from the old stream. */
  #lost(): void {
    this.terminal.write(`${plainModes(this.terminal)}\r\n\u001b[2m[connection lost]\u001b[0m\r\n`);
    this.#guardRequest?.resolve(false);
    this.#guardRequest = undefined;
    this.#clearPasteQueue();
    this.#clipboardBlocked = undefined;
    this.#guard?.reset();
    this.#closeCompletion();
    this.#input.clear();
    const now = Date.now();
    if (this.#savedLinkHost) {
      this.#watchLink();
      if (!linkIsUp(this.#link)) this.#linkWasDown = true;
      this.lockUntilFreshScreen();
      this.#cachedSince = now;
      this.#setStatus({ kind: "cached", since: now, link: this.#link, error: this.#linkError });
      // The link may have gone down and come back before this loss arrived.
      if (this.#link) this.#linkChanged(this.#link);
      return;
    }
    this.#afterLoss = true;
    if (this.#spec.kind === "plain-agent") {
      this.#setStatus({
        kind: "failed",
        message: `The connection to ${this.#spec.hostLabel} was lost. The agent may still be running there; Tauminus cannot confirm that it ended.`,
        code: "connect_failed",
        afterLoss: true,
        agentLost: true,
      });
      return;
    }
    this.#setStatus({
      kind: "failed",
      message: "The connection was lost.",
      code: "connect_failed",
      afterLoss: true,
    });
  }

  /**
   * Takes a plain agent's one-shot request for this open and keeps it for
   * [`startNewAgent`]. A spec whose request was taken opens nothing new.
   */
  #withAgentRequest(spec: SessionSpec): SessionSpec {
    if (spec.kind !== "plain-agent") return spec;
    const request = spec.takeRequest?.();
    if (!request) return spec;
    this.#agentRequest = request;
    return { ...spec, takeRequest: once(request) };
  }

  /**
   * Starts a new agent from the same request after the connection to the
   * last one was lost. The person asks for it: the earlier process may
   * still run, and nothing replays the request on its own. Each call hands
   * the open one new request; a failed attempt leaves this action offered.
   */
  startNewAgent(): void {
    const request = this.#agentRequest;
    if (
      this.#disposed ||
      this.#opening ||
      this.#spec.kind !== "plain-agent" ||
      this.#status.kind !== "failed" ||
      this.#status.agentLost !== true ||
      !request
    )
      return;
    this.#setSpec({
      kind: "plain-agent",
      label: this.#spec.label,
      hostId: this.#spec.hostId,
      hostLabel: this.#spec.hostLabel,
      takeRequest: once(request),
    });
    this.#reopen();
  }

  /** Output is whatever a remote program printed: open only what passes. */
  #activateLink(event: MouseEvent, url: string): void {
    if (asksToOpen(event, this.#mac) && isOpenableLink(url)) this.#openLink?.(url);
  }

  #ask(prompt: PromptKind, withdrawn?: AbortSignal): Promise<AnswerSpec> {
    if (this.#disposed || withdrawn?.aborted) return Promise.resolve(CANCEL);
    return new Promise((resolve) => {
      const pending = { prompt, resolve };
      this.#prompts.push(pending);
      // The backend no longer asks it, as when a security key answered.
      withdrawn?.addEventListener(
        "abort",
        () => {
          const at = this.#prompts.indexOf(pending);
          if (at < 0) return;
          this.#prompts.splice(at, 1);
          resolve(CANCEL);
          // Nothing waits on the user now: the tab shows what it showed
          // before this question raised it.
          if (this.#prompts.length === 0 && this.#activity === "waiting") {
            this.#activity = before;
          }
          this.#notify();
        },
        { once: true },
      );
      // A connect waiting on a password or a host key waits on the user.
      const before = this.#activity;
      this.#mark("waiting");
      this.#notify();
    });
  }

  #askGuard(request: GuardRequest): Promise<boolean> {
    if (this.#disposed) return Promise.resolve(false);
    return new Promise((resolve) => {
      this.#guardRequest = { request, resolve };
      this.#mark("waiting");
      this.#notify();
    });
  }

  #write(data: Uint8Array): void {
    if (this.#disposed) {
      return;
    }
    if (this.#held) {
      this.#held.push(data);
      return;
    }
    // An empty chunk is the backend's mark that the session's first screen
    // is complete in what came before it (a tmux pane's redraw).
    if (data.byteLength === 0) {
      this.#drawnAt ??= this.#sessionWritten;
      this.#checkDrawn();
      return;
    }
    this.#sessionWritten += data.byteLength;
    if (this.#controlPane) {
      // A query may straddle two chunks: the end of the last goes first.
      const seen = new Uint8Array(this.#queryTail.length + data.length);
      seen.set(this.#queryTail);
      seen.set(data, this.#queryTail.length);
      this.#cursorQueries += cursorQueries(seen);
      this.#queryTail = seen.slice(Math.max(0, seen.length - 3));
    }
    this.#mark("unread");
    this.#pin?.output(data.byteLength);
    if (data.byteLength > 0) {
      for (const queue of [this.#submissionEpochs, this.#outputEpochs]) {
        const last = queue.at(-1);
        if (last?.epoch === this.#openEpoch) last.bytes += data.byteLength;
        else queue.push({ epoch: this.#openEpoch, bytes: data.byteLength });
      }
      this.#output.push(data);
    }
  }

  #acknowledge(bytes: number): void {
    this.#unacknowledged += bytes;
    this.#flushAcknowledgements();
  }

  /** Sends everything unacknowledged, with at most one ack call in flight. */
  #flushAcknowledgements(): void {
    const session = this.#session;
    if (!session || this.#ackInFlight || this.#unacknowledged === 0 || this.#disposed) {
      return;
    }
    const bytes = this.#unacknowledged;
    this.#unacknowledged = 0;
    this.#ackInFlight = true;
    session.acknowledge(bytes).then(
      () => {
        this.#ackInFlight = false;
        this.#flushAcknowledgements();
      },
      (error: unknown) => {
        this.#ackInFlight = false;
        if (isEndedSession(error)) {
          return;
        }
        console.error("acknowledgement failed; retrying", error);
        this.#unacknowledged += bytes;
        clearTimeout(this.#ackRetry);
        this.#ackRetry = setTimeout(() => this.#flushAcknowledgements(), ACK_RETRY_MS);
      },
    );
  }

  /** Takes a WebGL slot from the shared budget, loading the addon on first use. */
  #acquireWebgl(): void {
    if (this.#webglRetired) {
      return;
    }
    if (this.#webgl) {
      webglBudget.acquire(this, () => this.#retireWebgl());
      return;
    }
    if (this.#webglLoading) {
      return;
    }
    // Loaded on demand: webviews that use the DOM renderer never fetch or
    // parse the addon.
    this.#webglLoading = true;
    import("@xterm/addon-webgl")
      .then(({ WebglAddon }) => {
        this.#webglLoading = false;
        if (this.#disposed || this.#webglRetired || this.#webgl) {
          return;
        }
        this.#webgl = this.#loadWebgl(WebglAddon);
        if (this.#webgl) {
          webglBudget.acquire(this, () => this.#retireWebgl());
        }
      })
      .catch((error: unknown) => {
        this.#webglLoading = false;
        this.#webglRetired = true;
        console.warn("WebGL renderer unavailable; using the DOM renderer", error);
      });
  }

  #loadWebgl(Addon: typeof WebglAddon): WebglAddon | undefined {
    try {
      const webgl = new Addon();
      webgl.onContextLoss(() => this.#retireWebgl());
      this.terminal.loadAddon(webgl);
      return webgl;
    } catch {
      // No WebGL2 context: xterm.js keeps the DOM renderer.
      this.#webglRetired = true;
      return undefined;
    }
  }

  /** Moves this terminal to the DOM renderer for good. Idempotent. */
  #retireWebgl(): void {
    webglBudget.release(this);
    this.#webglRetired = true;
    const webgl = this.#webgl;
    this.#webgl = undefined;
    webgl?.dispose();
  }

  /** Resize events arrive in bursts while a window is dragged; apply one per frame. */
  #scheduleFit(): void {
    cancelAnimationFrame(this.#frame);
    this.#frame = requestAnimationFrame(() => {
      const proposed = this.#fit.proposeDimensions();
      if (!proposed) return;
      if (proposed.cols !== this.terminal.cols || proposed.rows !== this.terminal.rows) {
        this.#fit.fit();
      }
      this.#resizeSession();
    });
  }

  /** Tells the session the grid size, once per change. */
  #resizeSession(): void {
    const session = this.#session;
    const { cols, rows } = this.terminal;
    if (!session || (this.#sentSize?.cols === cols && this.#sentSize.rows === rows)) return;
    this.#sentSize = { cols, rows };
    session.resize({ cols, rows }).catch(ignoreEndedSession);
  }

  #setStatus(status: TerminalStatus): void {
    this.#status = status;
    if (status.kind !== "running") {
      this.#accepting = undefined;
      this.#clearGhost();
      this.#suggestCache = undefined;
    }
    this.terminal.options.disableStdin = this.#inputLocked();
    // A recording ends with the session it records.
    if (status.kind !== "running") {
      this.#recording = undefined;
      this.#fill = undefined;
      this.#offered = undefined;
      clearTimeout(this.#offerTimer);
    }
    if (status.kind === "failed" || (status.kind === "exited" && status.code !== 0)) {
      this.#mark("error");
    }
    this.#notify();
  }

  #notify(): void {
    for (const listener of this.#listeners) {
      listener();
    }
  }
}

function themeFrom(element: HTMLElement): ITheme {
  const style = getComputedStyle(element);
  const read = (name: string) => style.getPropertyValue(name).trim() || undefined;
  const theme: ITheme = {};
  const background = read("--terminal-background");
  const foreground = read("--terminal-foreground");
  const cursor = read("--terminal-cursor");
  const selection = read("--terminal-selection");
  if (background) theme.background = background;
  if (foreground) theme.foreground = foreground;
  if (cursor) theme.cursor = cursor;
  if (selection) theme.selectionBackground = selection;
  for (const key of ANSI_KEYS) {
    const color = read(`--terminal-${key.replace(/[A-Z]/gu, (c) => `-${c.toLowerCase()}`)}`);
    if (color) theme[key] = color;
  }
  return theme;
}

/** The 16 ANSI colors, each read from --terminal-<name> (brightRed is --terminal-bright-red). */
const ANSI_KEYS = [
  "black",
  "red",
  "green",
  "yellow",
  "blue",
  "magenta",
  "cyan",
  "white",
  "brightBlack",
  "brightRed",
  "brightGreen",
  "brightYellow",
  "brightBlue",
  "brightMagenta",
  "brightCyan",
  "brightWhite",
] as const satisfies readonly (keyof ITheme)[];

/**
 * Writes and acknowledgements race with session exit, so `not_found` is
 * expected and ignored. Anything else is a bug worth seeing in the console.
 */
function ignoreEndedSession(error: unknown): void {
  if (isEndedSession(error)) {
    return;
  }
  console.error("terminal session command failed", error);
}

function isEndedSession(error: unknown): boolean {
  return error instanceof SessionCommandError && error.code === "not_found";
}

/** Strips C0 and C1 control characters and caps the length; titles come from untrusted output. O(n). */
export function sanitizeTitle(title: string): string {
  let clean = "";
  for (const char of title) {
    const code = char.codePointAt(0) ?? 0;
    if (code >= 0x20 && !(code >= 0x7f && code <= 0x9f)) clean += char;
  }
  return clean.trim().slice(0, 120);
}

function errorMessage(error: unknown): string {
  return error instanceof Error ? error.message : String(error);
}
