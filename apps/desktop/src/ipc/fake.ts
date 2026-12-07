// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

// An in-memory shell for end-to-end tests of the UI in a plain browser. Only
// the `e2e` build mode loads this module; production bundles do not contain it.

import type { CommandError, ZmodemView } from "./bindings.ts";
import type { FakeProjects } from "./fake-projects.ts";
import { FAKE_LOCAL_SHELLS, fakeInventory } from "./fake-preflight.ts";
import type { ZmodemClient } from "./zmodem.ts";
import {
  type EndpointSpec,
  type GridSize,
  type LocalShellView,
  type PromptHandler,
  type SessionClient,
  SessionCommandError,
  type SessionEvents,
  type SessionSpec,
  type TerminalSession,
} from "./sessions.ts";

declare global {
  interface Window {
    tauminusSentToHost?: string[];
  }
}

const encoder = new TextEncoder();
const PROMPT = "$ ";

/**
 * Lines it understands: `echo <text>`, `title <text>`, `exit [code]`,
 * `size`, `integrate`, after which prompts carry OSC 133 marks,
 * `later <text>`, which prints after 1 s, `sudo`, which reads a
 * password without echo, `ask <question>`, which waits on the question's
 * line for an answer and prints it, and `drop`, which loses the
 * connection. Ctrl+C drops the line.
 */
/** What fake sessions print, by session, for the fake recordings. */
export const fakeOutputTaps = new Map<number, (text: string) => void>();

/** The Zmodem handler, and each fake shell waiting in `sz` or `rz`. */
let receiveHandler: ((event: ZmodemView) => void) | undefined;
const offers = new Map<number, { name: string; protocol: "zmodem" | "trzsz"; done: () => void }>();

/**
 * Answers as the backend would. `sz NAME`: `NAME` comes, 3 MB, unless the
 * user declines. `rz`: the "dialog" picks `notes.txt` and it goes. `trz`:
 * as trzsz's `trz`, it waits, and the "dialog" picks three files.
 */
const TRZSZ_FILES = ["notes.txt", "todo.md", "photo.png"];
export const fakeZmodem: ZmodemClient = {
  async listen(handler) {
    receiveHandler = handler;
  },
  async choose(session) {
    const offer = offers.get(session);
    if (!offer) return false;
    offers.delete(session);
    const files = offer.protocol === "trzsz" ? TRZSZ_FILES : ["notes.txt"];
    receiveHandler?.({ kind: "started", session, folder: null });
    for (const name of files) {
      receiveHandler?.({ kind: "file", session, name, size: 2048 });
      receiveHandler?.({ kind: "progress", session, bytes: 2048, size: 2048 });
    }
    setTimeout(() => {
      receiveHandler?.({
        kind: "finished",
        session,
        folder: null,
        files,
        moreFiles: 0,
        skipped: [],
        moreSkipped: 0,
      });
      offer.done();
    }, 300);
    return true;
  },
  async receive(session, _offer, accept) {
    const offer = offers.get(session);
    if (!offer) return;
    offers.delete(session);
    if (!accept) {
      receiveHandler?.({ kind: "declined", session });
      offer.done();
      return;
    }
    const folder = "/home/me/Downloads/Tauminus";
    receiveHandler?.({ kind: "started", session, folder });
    receiveHandler?.({ kind: "file", session, name: offer.name, size: 3_000_000 });
    receiveHandler?.({ kind: "progress", session, bytes: 1_500_000, size: 3_000_000 });
    setTimeout(() => {
      receiveHandler?.({
        kind: "finished",
        session,
        folder,
        files: [offer.name],
        moreFiles: 0,
        skipped: [],
        moreSkipped: 0,
      });
      offer.done();
    }, 300);
  },
  async cancel(session) {
    const offer = offers.get(session);
    offers.delete(session);
    receiveHandler?.(
      offer ? { kind: "declined", session } : { kind: "failed", session, reason: "cancelled" },
    );
    offer?.done();
  },
  async reveal() {},
};

/** First-screen marks held back, while tests hold them. */
let holdingMarks = false;
const heldMarks: (() => void)[] = [];

/** Holds the first-screen marks of the shells that open, for tests. */
export const fakeShellMarks = {
  hold() {
    holdingMarks = true;
  },
  /** Sends every mark held, and holds no more. */
  release() {
    holdingMarks = false;
    for (const send of heldMarks.splice(0)) send();
  },
  reset() {
    holdingMarks = false;
    heldMarks.length = 0;
  },
};

class FakeShell implements TerminalSession {
  readonly id: number;
  readonly #events: SessionEvents;
  #line = "";
  /** Reading a password after `sudo`: keys do not echo. */
  #secret = false;
  /** Waiting on a question's line for its answer, after `ask`. */
  #asking = false;
  #size: GridSize;
  #ended = false;
  /** After `integrate`: prompts carry OSC 133 marks, as bash's integration. */
  #marked = false;

  get #prompt(): string {
    return this.#marked ? `\u001b]133;A\u0007${PROMPT}\u001b]133;B\u0007` : PROMPT;
  }

  /**
   * `drawn`: as the backend's tmux panes, an empty chunk marks that the first
   * screen (the banner and the prompt) is complete.
   */
  constructor(id: number, size: GridSize, events: SessionEvents, banner = "", drawn = false) {
    this.id = id;
    this.#size = size;
    this.#events = events;
    queueMicrotask(() => {
      this.#print(banner + this.#prompt);
      if (!drawn) return;
      const mark = () => {
        if (!this.#ended) events.onOutput(new Uint8Array(0));
      };
      if (holdingMarks) heldMarks.push(mark);
      else mark();
    });
  }

  async writeAutomatic(data: string) {
    await this.write(data);
    return { kind: "allowed" } as const;
  }

  async write(data: string): Promise<void> {
    // What the host received, for e2e tests: `window.tauminusSentToHost`.
    window.tauminusSentToHost ??= [];
    window.tauminusSentToHost.push(data);
    for (const char of data) {
      if (this.#ended) return;
      if (char === "\r" && this.#secret) {
        this.#secret = false;
        this.#line = "";
        this.#print(`\r\nsudo: ok\r\n${this.#prompt}`);
      } else if (char === "\r" && this.#asking) {
        this.#asking = false;
        this.#print(`\r\nanswer: ${this.#line}\r\n${this.#prompt}`);
        this.#line = "";
      } else if (char === "\r") {
        this.#print(this.#marked ? "\r\n\u001b]133;C\u0007" : "\r\n");
        this.#run(this.#line.trim());
        this.#line = "";
      } else if (char === "\u0003") {
        // As a shell does: drop the line and show a new prompt.
        this.#line = "";
        this.#print(`^C\r\n${this.#prompt}`);
      } else if (char === "\u007f") {
        if (this.#line.length > 0) {
          this.#line = this.#line.slice(0, -1);
          this.#print("\b \b");
        }
      } else if (char >= " ") {
        this.#line += char;
        if (!this.#secret) this.#print(char);
      }
    }
  }

  async writeBytes(): Promise<void> {}

  async resize(size: GridSize): Promise<void> {
    this.#size = size;
  }

  async acknowledge(): Promise<void> {}

  async close(): Promise<void> {
    this.#exit(null);
  }

  #run(line: string) {
    const [command = "", ...rest] = line.split(" ");
    const argument = rest.join(" ");
    switch (command) {
      case "":
        break;
      case "ask":
        this.#asking = true;
        this.#print(`${argument} `);
        return;
      case "sudo":
        this.#secret = true;
        this.#print("[sudo] password for me: ");
        return;
      case "later":
        // Output that arrives a moment after the command, as from a build.
        setTimeout(() => this.#print(`${argument}\r\n${this.#prompt}`), 1000);
        return;
      case "echo":
        this.#print(`${argument}\r\n`);
        break;
      case "fail":
        // Reports its exit status as shells with OSC 133 integration do.
        this.#print(`failed: ${argument}\r\n\u001b]133;D;2\u0007`);
        break;
      case "integrate":
        this.#print("\u001b]1337;ShellIntegrationVersion=25;shell=bash\u0007");
        this.#marked = true;
        break;
      case "title":
        this.#print(`\u001b]0;${argument}\u0007`);
        break;
      case "size":
        this.#print(`${this.#size.cols}x${this.#size.rows}\r\n`);
        break;
      case "exit":
        this.#exit(Number.parseInt(argument || "0", 10));
        return;
      case "sz":
        // As `sz` does: it asks the terminal to receive, then waits.
        this.#print("rz\r");
        offers.set(this.id, {
          name: argument || "file.bin",
          protocol: "zmodem",
          done: () => this.#print(`\r\n${this.#prompt}`),
        });
        receiveHandler?.({
          kind: "offered",
          session: this.id,
          offer: 1,
          wants: "receive",
          protocol: "zmodem",
        });
        return;
      case "tsz":
        // As trzsz's `tsz` does: its trigger line, then it waits.
        this.#print("\x1b[s");
        offers.set(this.id, {
          name: argument || "file.bin",
          protocol: "trzsz",
          done: () => this.#print(`\r\n${this.#prompt}`),
        });
        receiveHandler?.({
          kind: "offered",
          session: this.id,
          offer: 1,
          wants: "receive",
          protocol: "trzsz",
        });
        return;
      case "rz":
        // As `rz` does: it says it waits, then waits for files.
        this.#print("rz waiting to receive.");
        offers.set(this.id, {
          name: "",
          protocol: "zmodem",
          done: () => this.#print(`\r\n${this.#prompt}`),
        });
        receiveHandler?.({
          kind: "offered",
          session: this.id,
          offer: 1,
          wants: "send",
          protocol: "zmodem",
        });
        return;
      case "trz":
        // As trzsz's `trz` does: its trigger line, then it waits for files.
        this.#print("\x1b[s");
        offers.set(this.id, {
          name: "",
          protocol: "trzsz",
          done: () => this.#print(`\r\n${this.#prompt}`),
        });
        receiveHandler?.({
          kind: "offered",
          session: this.id,
          offer: 1,
          wants: "send",
          protocol: "trzsz",
        });
        return;
      case "drop":
        // As a network going away: the session ends without an exit.
        this.#exit(null, true);
        return;
      default:
        this.#print(`${command}: command not found\r\n`);
    }
    this.#print(this.#prompt);
  }

  #print(text: string) {
    fakeOutputTaps.get(this.id)?.(text);
    const bytes = encoder.encode(text);
    this.#emitted += bytes.length;
    this.#events.onOutput(bytes);
  }

  #emitted = 0;
  /** The fake vault's identity logs in to it: `vault.test`. */
  vaultHost = false;

  async fillOffer(): Promise<{ identity: string | null; login: string } | null> {
    if (!this.vaultHost) return null;
    const { sharedFakeVault } = await import("./fake-vault.ts");
    return { identity: sharedFakeVault().unlocked() ? "deploy" : null, login: "me@vault.test" };
  }

  /** Types the fake identity's password as keys: echoed unless a prompt hides it. */
  async fillPassword(seen: number): Promise<void> {
    if (!this.vaultHost) throw fail("not_found", "this session is not a saved host's");
    const { sharedFakeVault } = await import("./fake-vault.ts");
    if (!sharedFakeVault().unlocked()) throw fail("vault_locked", "the vault is locked");
    if (this.#emitted > seen) throw fail("cancelled", "the session showed more since");
    await this.write(FAKE_IDENTITY_PASSWORD);
  }

  #exit(code: number | null, lost = false) {
    if (this.#ended) return;
    this.#ended = true;
    queueMicrotask(() => this.#events.onExit(code, lost));
  }
}

let nextId = 1;

/** The password every fake SSH host accepts. */
export const FAKE_PASSWORD = "secret";
/** The fake vault identity's password, which `fillPassword` types. */
export const FAKE_IDENTITY_PASSWORD = "hunter2";
/** The host key every fake SSH host presents on first contact. */
export const FAKE_FINGERPRINT = "SHA256:47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU";

function fail(code: CommandError["code"], message: string): SessionCommandError {
  return new SessionCommandError({ code, message });
}

/**
 * Hosts by name: `prompt.test` asks to trust its key and for a password;
 * `kbd.test` asks a keyboard-interactive code (`123456`); `changed.test`
 * has a changed host key; `vault.test` signs in with an identity, so it
 * needs the vault unlocked; anything else cannot be reached.
 */
/**
 * Runs fake SSH host-key and authentication prompts for the named test hosts.
 * When `allowUnknown` is true (used by saved-host runtime commands), unknown
 * hostnames pass without prompts rather than failing DNS resolution.
 */
export async function fakeHostAuth(
  destination: EndpointSpec,
  onPrompt: PromptHandler | undefined,
  allowUnknown = false,
): Promise<string> {
  const ask = onPrompt ?? (async () => ({ kind: "cancel" }) as const);
  const { host, port } = destination;
  const endpoint = `${destination.user || "me"}@${host}`;
  if (host === "reconnect.test") return `Welcome to ${host}\r\n`;
  if (host === "changed.test") {
    throw fail(
      "host_key_changed",
      `the host key for ${host}:${port} has changed (recorded at ~/.ssh/known_hosts:3)`,
    );
  }
  if (host === "locked-manager.test") {
    throw fail(
      "secret_unavailable",
      "Vault did not give the secret: permission denied; if it is locked, run vault login",
    );
  }
  if (host === "vault.test") {
    const { sharedFakeVault } = await import("./fake-vault.ts");
    if (!sharedFakeVault().unlocked()) throw fail("vault_locked", "the vault is locked");
    return `Welcome to ${host}, signed in from the vault\r\n`;
  }
  if (host !== "prompt.test" && host !== "kbd.test") {
    if (allowUnknown) return "";
    throw fail("connect_failed", `could not resolve ${host}`);
  }
  const trust = await ask({
    kind: "unknownHostKey",
    host,
    port,
    algorithm: "ssh-ed25519",
    fingerprint: FAKE_FINGERPRINT,
    certificateExpected: false,
  });
  if (trust.kind !== "trustHostKey")
    throw fail("cancelled", `the host key for ${host}:${port} was not trusted`);
  if (host === "kbd.test") {
    const answer = await ask({
      kind: "keyboardInteractive",
      endpoint,
      name: "Two-factor",
      instructions: "Enter the code from your app",
      fields: [{ text: "Code: ", echo: true }],
    });
    if (answer.kind !== "responses" || answer.values[0] !== "123456") {
      throw fail(
        "auth_failed",
        `authentication to ${endpoint} failed after trying keyboard-interactive`,
      );
    }
    return `Welcome to ${host}\r\n`;
  }
  for (let attempt = 0; attempt < 3; attempt += 1) {
    // oxlint-disable-next-line no-await-in-loop -- each attempt waits for the user's answer
    const answer = await ask({ kind: "password", endpoint });
    if (answer.kind !== "secret") throw fail("cancelled", "cancelled");
    if (answer.value === FAKE_PASSWORD) return `Welcome to ${host}\r\n`;
  }
  throw fail("auth_failed", `authentication to ${endpoint} failed after trying password`);
}

async function fakeSsh(
  spec: Exclude<
    SessionSpec,
    | { kind: "local" }
    | { kind: "plain-agent" }
    | { kind: "telnet" }
    | { kind: "mosh" }
    | { kind: "serial" }
    | { kind: "runtime" }
    | { kind: "runtime-new" }
    | { kind: "unavailable" }
  >,
  events: SessionEvents,
): Promise<string> {
  return fakeHostAuth(spec.target.destination, events.onPrompt);
}

/** Fake sessions that open a local shell in any project. */
export const FAKE_SHELLS: readonly LocalShellView[] = FAKE_LOCAL_SHELLS;

export const fakeSessions: SessionClient = {
  localShells: () => Promise.resolve(fakeInventory.localShells() ?? [...FAKE_SHELLS]),
  async open(spec, size, events) {
    if (spec.kind === "local") fakeInventory.recordLaunch(null, spec.shell);
    if (spec.kind === "host") fakeInventory.recordLaunch(spec.hostId);
    if (spec.kind === "unavailable") {
      throw new SessionCommandError({ code: "not_found", message: spec.message });
    }
    if (spec.kind === "runtime" || spec.kind === "runtime-new") {
      const { fakeRuntime } = await import("./fake-runtime.ts");
      return fakeRuntime.open(spec, size, events, (banner, record, drawn = true) => {
        const id = nextId;
        nextId += 1;
        fakeOutputTaps.set(id, record);
        return new FakeShell(id, size, events, banner, drawn);
      });
    }
    if (spec.kind === "plain-agent") {
      const request = spec.takeRequest?.();
      if (!request) throw fail("not_allowed", "Start this agent again from New tab.");
      const { fakeAgents } = await import("./fake-agents.ts");
      const key = fakeAgents.openPlain(request);
      const id = nextId++;
      const session = new FakeShell(id, size, {
        ...events,
        onExit(code, lost) {
          // A lost link leaves the agent's state unknown: its row stays, stale.
          if (lost) fakeAgents.detach(key);
          else fakeAgents.remove(key);
          events.onExit(code, lost);
        },
      });
      return Object.assign(session, { agentKey: key });
    }
    const banner =
      spec.kind === "local"
        ? spec.shell === undefined
          ? ""
          : `Started ${spec.shell}\r\n`
        : spec.kind === "telnet"
          ? `Connected to ${spec.label} over Telnet\r\n`
          : spec.kind === "mosh"
            ? `Connected to ${spec.label} over Mosh\r\n`
            : spec.kind === "serial"
              ? `Opened ${spec.port.path} at ${spec.port.baud} baud\r\n`
              : await fakeSsh(spec, events);
    const id = nextId;
    nextId += 1;
    const shell = new FakeShell(id, size, events, banner);
    shell.vaultHost = spec.kind === "host" && spec.target.destination.host === "vault.test";
    return shell;
  },
};

/**
 * Fake sessions that open a local shell only where the backend would: in
 * Home, or in a project of This computer whose folder is there now. Any
 * other is refused with the backend's error.
 */
export function fakeSessionsOver(projects: FakeProjects): SessionClient {
  return {
    async open(spec, size, events) {
      if (spec.kind === "local" && spec.folder !== undefined) {
        const checked = await projects.checkPath({ kind: "host", host: null }, spec.folder);
        if (checked.kind === "invalid") throw fail("folder_unavailable", checked.message);
        const problem =
          checked.kind === "taken"
            ? (await projects.check(checked.project.id)).problem
            : checked.kind === "problem"
              ? checked.problem
              : null;
        if (problem) throw fail("folder_unavailable", problem.message);
      } else if (spec.kind === "local") projects.shellFolder(spec.project);
      return fakeSessions.open(spec, size, events);
    },
    localShells: () => fakeSessions.localShells?.() ?? Promise.resolve([]),
  };
}
