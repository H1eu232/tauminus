// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { Channel } from "@tauri-apps/api/core";

import {
  type AgentKeyView,
  type AgentStartView,
  type AnswerSpec,
  type AgentInputGateView,
  type AgentInputConfirmationView,
  type AgentInputGuardView,
  type CommandError,
  type EndpointSpec,
  type EndView,
  type ErrorClassView,
  type ErrorCode,
  type GridSize,
  type HostOpenKind,
  type LocalShellView,
  type PaneLaunchSpec,
  type PromptKind,
  type PromptRequest,
  type RouteSpec,
  type SessionExit,
  type SshTargetSpec,
  type SerialSpec,
  type RuntimeAttachedView,
  type SessionKeyView,
  type TabWindowView,
  type TopologyView,
  commands,
} from "./bindings.ts";

export type {
  AnswerSpec,
  EndpointSpec,
  EndView,
  ErrorCode,
  GridSize,
  LocalShellView,
  PromptKind,
  RouteSpec,
  SessionKeyView,
  SshTargetSpec,
  TabWindowView,
  TopologyView,
};

/**
 * What a session runs: a shell of This computer in a project's folder, or a
 * saved host. A saved host connects by id, so its settings, including a
 * ProxyCommand, come from the store and never from the view; `target` is
 * for showing where it goes.
 */
export type SessionSpec =
  | {
      kind: "plain-agent";
      /** The agent's name. */
      label: string;
      hostId: string | null;
      /** The host's name, This computer for a local agent. */
      hostLabel: string;
      takeRequest?: () => AgentStartView | undefined;
      key?: AgentKeyView;
    }

  /**
   * `project` is a project of This computer; `home` is Home. `shell` is the
   * path of a shell `localShells` listed, for this session only; absent, the
   * default shell. It is not kept: a restored pane starts the default.
   */
  | { kind: "local"; project: string; shell?: string; folder?: string }
  | {
      kind: "host";
      hostId: string;
      label: string;
      target: SshTargetSpec;
      plain?: boolean;
      project?: string;
      folder?: string;
      /** A restored project shell must actually enter its saved directory. */
      restoreProjectFolder?: boolean;
    }
  /** A saved Telnet host: clear text, no host key, no prompts. */
  | { kind: "telnet"; hostId: string; label: string }
  /** A saved host signed in to over SSH, its terminal carried by Mosh. */
  | { kind: "mosh"; hostId: string; label: string }
  /** A serial port and its line settings. */
  | { kind: "serial"; port: SerialSpec }
  /**
   * A persistent session on a saved host, attached by its key (ADR 0044).
   * The backend checks the runtime instance, the session id and the witness
   * before it attaches, and never creates a session for this spec. Without
   * `control`, it attaches the session and shows its first window; with it,
   * the pane of one window that attach showed.
   */
  | {
      kind: "runtime";
      hostId: string;
      label: string;
      key: SessionKeyView;
      /** The creation second kept beside the key. */
      witness: number;
      /**
       * Restored from a tab the person had detached: it opens nothing and
       * shows the tab detached, until they attach it.
       */
      detached?: boolean;
      project?: string;
      control?: number;
      window?: number;
      pane?: number;
      /** The session's name when it was attached, for the tab's origin mark. */
      session?: string;
      /** The Herdr space of a Herdr session, for the tab's origin mark. */
      space?: string;
      /**
       * A Herdr session restored on launch, or whose link came back: it opens
       * nothing and runs no Herdr command, which could start a stopped core,
       * until the person chooses Rescan or Start core (ADR 0044).
       */
      waiting?: boolean;
    }
  /**
   * An explicit create: a detached session is made on the host and attached.
   * Once it is attached the pane's spec becomes the `runtime` spec of the
   * session it made, so a reconnect only attaches.
   */
  | {
      kind: "runtime-new";
      hostId: string;
      label: string;
      name?: string;
      folder?: string;
      /**
       * 32 lowercase hex digits naming this create. The pane makes one on its
       * first try and keeps it, so a try whose reply was lost finds the
       * session it made instead of making another.
       */
      token?: string;
      project?: string;
    }
  /**
   * A restored pane that opens nothing: its connection was typed in and
   * not kept, its saved host is gone, or it did not read. Opening it fails
   * with `message`; `saved` is what the workspace keeps for it.
   */
  | { kind: "unavailable"; label: string; message: string; saved: PaneLaunchSpec };

/** One page of a session's windows. */
export interface WindowPage {
  /** Every window the session has. */
  total: number;
  /** How many match the query. */
  matched: number;
  windows: TabWindowView[];
}

/**
 * A Herdr terminal's screen as its core painted it for a new observer: its
 * size, and the paint from its start to the mode that ends it.
 */
export type HerdrScreen = { cols: number; rows: number; paint: Uint8Array };

/** How a session reached the view, once the backend confirmed its key. */
export type RuntimeAttached = {
  key: SessionKeyView;
  witness: number;
} & (
  | {
      path: "pty";
      /** A Herdr terminal's name and space, from the record its check read. */
      herdr?: { session: string; space?: string };
      /**
       * The stream marks where its first screen is complete. Not for tmux
       * before 3.2, a client whose terminal-overrides took `Sync` away, or a
       * Herdr client, which say nowhere where it ends.
       */
      firstScreenMark: boolean;
      /**
       * Asks tmux to draw this client's whole screen again and to mark the
       * stream once it has: the empty chunk on `onOutput`, after every byte
       * of that redraw. It resolves when tmux took the request; a mark that
       * never comes is a check to ask again. Only for tmux's own client
       * whose terminal the backend knows, never for Herdr.
       */
      checkScreen?: () => Promise<void>;
      /**
       * Reads a Herdr terminal's screen as its core paints it for a new
       * observer now: a request made after the call, bound to the core,
       * terminal and creation time the attach verified. It rejects when the
       * paint did not arrive whole. A view whose own screen matches it has a
       * whole screen. Only for a Herdr client.
       */
      readScreen?: () => Promise<HerdrScreen>;
    }
  | {
      path: "control";
      control: number;
      /** The first 256 windows of the session; the first one is shown in the pane that attached. */
      windows: TabWindowView[];
      /** How many windows the session has: past 256, the rest are found with `windowsPage`. */
      total: number;
    }
);

/** What an attached session tells the app that opened it. */
export interface RuntimeEvents {
  /** The session is attached and its first pane shows. */
  attached(info: RuntimeAttached): void;
  /** Windows that come, go or are renamed; the client ending. */
  topology(event: TopologyView): void;
  /**
   * A create made its session and a later step failed. The opener keeps this
   * key, so its retry attaches the session and never creates another.
   */
  created(info: { key: SessionKeyView; witness: number }): void;
}

/** Asks the user during a connect. Must settle: answer `cancel` rather than hang. */
/**
 * Answers a question an SSH connect raised. `withdrawn` aborts when the
 * backend no longer asks it (a security key answered, the connect gave
 * up): the view hides it, and its answer goes nowhere.
 */
export type PromptHandler = (prompt: PromptKind, withdrawn?: AbortSignal) => Promise<AnswerSpec>;

/**
 * A connect's prompt channel: each question goes to `ask`, its answer
 * back to the backend, and a `withdrawn` message aborts the one it names.
 * O(1) per message.
 */
export function promptChannel(ask: PromptHandler | undefined): Channel<PromptRequest> {
  const channel = new Channel<PromptRequest>();
  const open = new Map<number, AbortController>();
  channel.onmessage = ({ id, prompt }) => {
    if (prompt.kind === "withdrawn") {
      open.get(id)?.abort();
      open.delete(id);
      return;
    }
    const withdrawn = new AbortController();
    open.set(id, withdrawn);
    (ask ?? (async () => CANCEL))(prompt, withdrawn.signal)
      .catch(() => CANCEL)
      .then(async (answer) => {
        if (withdrawn.signal.aborted) return;
        open.delete(id);
        await commands.sshPromptReply(id, answer);
      })
      .catch((error: unknown) => console.warn("prompt reply failed", error));
  };
  return channel;
}

/** A failed session command, carrying the stable code from the backend. */
export class SessionCommandError extends Error {
  readonly code: ErrorCode;
  /** For a failed connect, its class of spec 4.3, which the code alone does not tell. */
  readonly errorClass: ErrorClassView | undefined;

  constructor(error: CommandError) {
    super(error.message);
    this.name = "SessionCommandError";
    this.code = error.code;
    this.errorClass = error.class ?? undefined;
  }
}

export interface SessionEvents {
  /** Called with each batch of terminal output, in order. */
  onOutput(data: Uint8Array): void;
  /**
   * Called once when the session ends. `lost` says the connection went
   * away first: the remote shell may still be there to connect to again.
   */
  onExit(exitCode: number | null, lost?: boolean): void;
  /** Called for each question an SSH connect raises. Without it, every prompt is declined. */
  onPrompt?: PromptHandler;
  /** Stops a pending saved-host open. An opened session is closed separately. */
  signal?: AbortSignal;
  /** For a `runtime` session that starts a client of its own. */
  runtime?: RuntimeEvents;
}

export interface TerminalSession {
  readonly agentKey?: AgentKeyView;
  readonly id: number;
  write(data: string): Promise<void>;
  /**
   * Checks the current prompt and admits automatic input in one native
   * operation. It is sent only if its transport takes it at once and each
   * of `guards` still holds there; a `busy` refusal sent nothing, and the
   * caller checks its target again before it retries.
   */
  writeAutomatic?(
    data: string,
    confirmed: AgentInputConfirmationView | null,
    guards: readonly AgentInputGuardView[],
  ): Promise<AgentInputGateView>;
  /**
   * The pane's input epoch is now `epoch`: a write decided at an older one
   * is refused where its transport takes it.
   */
  inputChanged?(epoch: number): void | Promise<void>;
  /** Bytes that are not valid UTF-8, such as legacy mouse reports. */
  writeBytes(data: Uint8Array): Promise<void>;
  resize(size: GridSize): Promise<void>;
  /** Reports output bytes the terminal has parsed, so the backend can resume. */
  acknowledge(bytes: number): Promise<void>;
  close(): Promise<void>;
  /**
   * Whether the session's saved host has a login password the vault may
   * type, and the identity's name (`null` while the vault is locked);
   * `null` when it has none. Sessions without a saved host lack it.
   */
  fillOffer?(): Promise<{ identity: string | null; login: string } | null>;
  /**
   * Types that password, without Enter, if the session showed nothing
   * past the `seen` bytes of output the view has parsed (else it fails
   * as `cancelled`). The view never sees the password.
   */
  fillPassword?(seen: number): Promise<void>;
}

/** Opens terminal sessions. Components depend on this, never on Tauri. */
export interface SessionClient {
  open(spec: SessionSpec, size: GridSize, events: SessionEvents): Promise<TerminalSession>;
  /** The shells a terminal on This computer may start, the default first. */
  localShells?(): Promise<LocalShellView[]>;
}

type CommandResult<T> = Promise<
  { status: "ok"; data: T } | { status: "error"; error: CommandError }
>;

async function unwrap<T>(result: CommandResult<T>): Promise<T> {
  const outcome = await result;
  if (outcome.status === "error") {
    throw new SessionCommandError(outcome.error);
  }
  return outcome.data;
}

async function done(result: CommandResult<null>): Promise<void> {
  await unwrap(result);
}

const CANCEL: AnswerSpec = { kind: "cancel" };
const MAX_PENDING_TOPOLOGY = 256;

function openCancelled(): SessionCommandError {
  return new SessionCommandError({ code: "cancelled", message: "Connection cancelled" });
}

function topologyOverflow(): SessionCommandError {
  return new SessionCommandError({ code: "busy", message: "The tmux windows changed too quickly" });
}

function openCleanupFailed(error: unknown): void {
  console.warn("connection cleanup failed", error);
}

async function withHostOpen<T>(
  hostId: string,
  kind: HostOpenKind,
  signal: AbortSignal | undefined,
  open: (attempt: number) => CommandResult<T>,
): CommandResult<T> {
  if (signal?.aborted) throw openCancelled();
  const attempt = await unwrap(commands.hostOpenBegin(hostId, kind));
  const cancel = () => commands.hostOpenCancel(attempt).catch(openCleanupFailed);
  if (signal?.aborted) {
    await cancel();
    throw openCancelled();
  }
  const abort = () => void cancel();
  signal?.addEventListener("abort", abort, { once: true });
  try {
    return await open(attempt);
  } catch (error) {
    // The IPC call can fail before the backend claims this ticket.
    await cancel();
    throw error;
  } finally {
    signal?.removeEventListener("abort", abort);
  }
}

/**
 * Shows `pane` as the pane of `window`. When the window holds another pane by
 * now (another client moved it), the host is asked for the window by its id
 * once, and the pane it reports is shown. A window that closed since answers
 * `window_gone`.
 */
async function attachWindowPane(
  control: number,
  window: number,
  pane: number,
  size: GridSize,
  channels: () => readonly [Channel<ArrayBuffer>, Channel<SessionExit>],
): CommandResult<number> {
  const first = await commands.runtimePaneAttach(control, window, pane, size, ...channels());
  if (first.status === "ok" || first.error.code !== "window_changed") return first;
  const found = await commands.runtimeWindowResolve(control, window);
  if (found.status === "error") return { status: "error", error: found.error };
  return commands.runtimePaneAttach(control, window, found.data.pane, size, ...channels());
}

export const tauriSessions: SessionClient = {
  async open(spec, size, events) {
    if (spec.kind === "unavailable") {
      throw new SessionCommandError({ code: "not_found", message: spec.message });
    }
    const channels = () => {
      const output = new Channel<ArrayBuffer>();
      output.onmessage = (buffer) => events.onOutput(new Uint8Array(buffer));
      const exit = new Channel<SessionExit>();
      exit.onmessage = (event) => events.onExit(event.exitCode, event.lost);
      return [output, exit] as const;
    };
    const prompts = () => promptChannel(events.onPrompt);
    let opening: CommandResult<number>;
    let agentKey: AgentKeyView | undefined;
    if (spec.kind === "plain-agent") {
      const request = spec.takeRequest?.();
      if (!request) throw new Error("Start this agent again from New tab.");
      opening = commands.agentOpenPlain(request, size, ...channels()).then((result) => {
        if (result.status === "error") return result;
        agentKey = result.data.key;
        return { status: "ok", data: result.data.session };
      });
    } else if (spec.kind === "runtime" && spec.control !== undefined && spec.pane !== undefined) {
      // The window is named with its pane: the backend shows the pane only as
      // that window's.
      opening = attachWindowPane(spec.control, spec.window ?? 0, spec.pane, size, channels);
    } else if (spec.kind === "runtime" || spec.kind === "runtime-new") {
      opening = openRuntime(spec, size, channels, events);
    } else if (spec.kind === "local") {
      opening = commands.sessionOpen(
        spec.project,
        size,
        spec.shell ?? null,
        spec.folder ?? null,
        ...channels(),
      );
    } else if (spec.kind === "telnet") {
      opening = commands.telnetConnect(spec.hostId, size, ...channels());
    } else if (spec.kind === "serial") {
      opening = commands.serialOpen(spec.port, ...channels());
    } else if (spec.kind === "mosh") {
      opening = commands.moshConnect(spec.hostId, size, ...channels(), prompts());
    } else {
      opening = withHostOpen(spec.hostId, "shell", events.signal, (attempt) =>
        commands.hostConnect(
          spec.hostId,
          attempt,
          spec.plain ?? null,
          size,
          spec.project ?? null,
          spec.folder !== undefined
            ? { kind: "path", path: spec.folder }
            : spec.restoreProjectFolder
              ? { kind: "project" }
              : null,
          ...channels(),
          prompts(),
        ),
      );
    }
    const id = await unwrap(opening);
    if (
      events.signal?.aborted &&
      (spec.kind === "plain-agent" ||
        spec.kind === "host" ||
        spec.kind === "runtime" ||
        spec.kind === "runtime-new")
    ) {
      await commands.sessionClose(id).catch(openCleanupFailed);
      throw openCancelled();
    }
    return {
      id,
      ...(agentKey ? { agentKey } : {}),
      write: (data) => done(commands.sessionWrite(id, data)),
      writeAutomatic: (data, confirmed, guards) =>
        unwrap(commands.agentWriteInput(id, data, confirmed, [...guards])),
      inputChanged: (epoch) => commands.agentInputChanged(id, epoch),
      writeBytes: (data) => done(commands.sessionWriteBytes(id, [...data])),
      resize: (next) => done(commands.sessionResize(id, next)),
      acknowledge: (bytes) => done(commands.sessionAcknowledge(id, bytes)),
      close: () => done(commands.sessionClose(id)),
      fillOffer: () => unwrap(commands.sessionFillOffer(id)),
      fillPassword: (seen) => done(commands.sessionFillPassword(id, seen)),
    };
  },
  localShells: () => unwrap(commands.localShells()),
};

/**
 * Attaches (or, for `runtime-new`, creates and attaches) a session. A `pty`
 * answer is the session itself. A `control` answer gives the windows, and the
 * first window's pane is attached here; the others are the app's to show.
 */
async function openRuntime(
  spec: Extract<SessionSpec, { kind: "runtime" | "runtime-new" }>,
  size: GridSize,
  channels: () => readonly [Channel<ArrayBuffer>, Channel<SessionExit>],
  { onPrompt, signal, runtime }: SessionEvents,
): CommandResult<number> {
  const publish = (event: TopologyView) => runtime?.topology(event);
  const pending: TopologyView[] = [];
  let overflow = false;
  const buffer = (event: TopologyView) => {
    if (pending.length === MAX_PENDING_TOPOLOGY) overflow = true;
    else pending.push(event);
  };
  let adopted = false;
  let receive: ((event: TopologyView) => void) | undefined = buffer;
  const deliver = (event: TopologyView) => {
    if (adopted || !signal?.aborted) receive?.(event);
  };
  const opened = await withHostOpen(spec.hostId, "runtime", signal, (attempt) => {
    const topology = new Channel<TopologyView>();
    topology.onmessage = deliver;
    const [output, exit] = channels();
    return spec.kind === "runtime"
      ? commands.runtimeAttach(
          spec.hostId,
          attempt,
          spec.key,
          spec.witness,
          size,
          topology,
          output,
          exit,
          promptChannel(onPrompt),
        )
      : commands
          .runtimeCreate(
            spec.hostId,
            attempt,
            { name: spec.name ?? null, folder: spec.folder ?? null, token: spec.token ?? null },
            size,
            topology,
            output,
            exit,
            promptChannel(onPrompt),
          )
          .then((result) => {
            if (result.status === "ok") return result;
            // The host made the session before this failed: the tab keeps
            // its key, so a retry attaches it and never creates another.
            const { created, ...rest } = result.error;
            const error: CommandError = rest;
            if (created && created.witness !== null) {
              runtime?.created({ key: created.key, witness: created.witness });
            }
            return { status: "error" as const, error };
          });
  });
  if (opened.status === "error") {
    receive = undefined;
    pending.length = 0;
    // A create that was sent and not answered may have made the session: that
    // is not a cancel, and the tab keeps its token for the next try.
    if (signal?.aborted && opened.error.code !== "unconfirmed") throw openCancelled();
    return opened;
  }
  const view: RuntimeAttachedView = opened.data;
  if (view.path === "pty") {
    receive = publish;
    adopted = true;
    const { herdr } = view;
    runtime?.attached({
      path: "pty",
      key: view.key,
      witness: view.witness ?? 0,
      firstScreenMark: view.firstScreenMark,
      ...(view.screenCheck
        ? { checkScreen: () => done(commands.runtimeScreenCheck(spec.hostId, view.session)) }
        : {}),
      ...(view.screenRead
        ? {
            readScreen: async () => {
              const screen = await unwrap(commands.runtimeHerdrScreen(spec.hostId, view.session));
              return { cols: screen.cols, rows: screen.rows, paint: Uint8Array.from(screen.paint) };
            },
          }
        : {}),
      ...(herdr
        ? {
            herdr: {
              session: herdr.session,
              ...(herdr.space === null ? {} : { space: herdr.space }),
            },
          }
        : {}),
    });
    return { status: "ok", data: view.session };
  }
  const { control, windows, total } = view;
  // The session exists from here on. Its key goes to the pane before the
  // first window attaches, so a link that drops in between leaves a retry
  // that attaches this session and never creates another.
  if (spec.kind === "runtime-new" && view.witness !== null) {
    runtime?.created({ key: view.key, witness: view.witness });
  }
  let detaching: Promise<unknown> | undefined;
  const detach = () => (detaching ??= commands.runtimeDetach(control).catch(openCleanupFailed));
  const abort = () => void detach();
  try {
    if (signal?.aborted) throw openCancelled();
    if (overflow) throw topologyOverflow();
    const [first] = windows;
    if (!first) {
      return {
        status: "error",
        error: { code: "not_found", message: "the tmux session has no window" },
      };
    }
    receive = (event) => {
      buffer(event);
      if (overflow) void detach();
    };
    signal?.addEventListener("abort", abort, { once: true });
    const attached = await attachWindowPane(control, first.window, first.pane, size, channels);
    if (signal?.aborted || overflow) {
      if (attached.status === "ok")
        await commands.sessionClose(attached.data).catch(openCleanupFailed);
      if (overflow) throw topologyOverflow();
      throw openCancelled();
    }
    if (attached.status === "ok") {
      signal?.removeEventListener("abort", abort);
      runtime?.attached({
        path: "control",
        key: view.key,
        witness: view.witness ?? 0,
        control,
        windows,
        total,
      });
      adopted = true;
      receive = publish;
      for (const event of pending) deliver(event);
    }
    return attached;
  } finally {
    signal?.removeEventListener("abort", abort);
    pending.length = 0;
    // A client no tab shows would stay attached, holding window sizes.
    if (!adopted) {
      receive = undefined;
      await detach();
    }
  }
}

/** What the app asks of an attached session. */
export interface RuntimeClient {
  /** A new window, which comes back as a topology event. */
  newWindow(control: number): Promise<void>;
  /** Leaves the session running in tmux and stops showing it. */
  detach(control: number): Promise<void>;
  /**
   * A page of the session's windows whose name or number holds `query`, read
   * from tmux now: the way to a window the bar does not list. Each window on
   * the page can be shown.
   */
  windowsPage(control: number, query: string, offset: number, limit: number): Promise<WindowPage>;
  /**
   * Finds a window a page offered on the host now and tracks it, so showing
   * it works however many pages were read since. Rejects with `window_gone`
   * when it closed meanwhile.
   */
  resolveWindow(control: number, window: number): Promise<TabWindowView>;
  /**
   * Ends the session `key` on `hostId` if its server and `witness` still
   * match, forwarding any SSH prompts through `onPrompt`.
   */
  end(
    hostId: string,
    key: SessionKeyView,
    witness: number,
    onPrompt?: PromptHandler,
  ): Promise<EndView>;
  /**
   * Start core: runs `hc server start` on `hostId` (ADR 0044). Only a
   * person's click calls it. Absent where the backend has no Herdr client.
   */
  startHerdr?(hostId: string, onPrompt?: PromptHandler): Promise<void>;
}

export const tauriRuntime: RuntimeClient = {
  newWindow: (control) => done(commands.runtimeWindowNew(control)),
  detach: (control) => done(commands.runtimeDetach(control)),
  windowsPage: (control, query, offset, limit) =>
    unwrap(commands.runtimeWindows(control, query, offset, limit)),
  resolveWindow: (control, window) => unwrap(commands.runtimeWindowResolve(control, window)),
  end: (hostId, key, witness, onPrompt) =>
    unwrap(commands.runtimeEnd(hostId, key, witness, promptChannel(onPrompt))),
  startHerdr: (hostId, onPrompt) =>
    done(commands.runtimeHerdrStart(hostId, promptChannel(onPrompt))),
};
