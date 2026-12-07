// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import type { GuardClass, GuardFinding, GuardVerdict } from "@/ipc/index.ts";

/** Where the guard's answers come from: the saved host behind a terminal. */
export interface GuardSource {
  /** Whether commands are checked now. Follows the host's tags and settings. */
  active(): boolean;
  /** Whether the host carries the `prod` tag now. */
  prod(): boolean;
  /** The host's name as the host list shows it now: what the user types to confirm. */
  name(): string;
  subscribe(listener: () => void): () => void;
  /** Checks several readings of one line in one call; `incomplete` comes from the first. */
  check(lines: string[]): Promise<GuardVerdict>;
}

/** What the user is asked to confirm. */
export interface GuardRequest {
  readonly kind: "command" | "paste";
  /** The exact text: the command line as the screen shows it, or the paste. */
  readonly text: string;
  readonly findings: readonly GuardFinding[];
  /** The host's name when the question was asked. */
  readonly host: string;
  /**
   * The verdict is high impact (ADR 0006): a finding on a host tagged
   * `prod`. The user types the host's name to run it.
   */
  readonly typed: boolean;
}

/** One row of the screen, as xterm.js's `IBufferLine` provides it. */
export interface ScreenLine {
  readonly isWrapped: boolean;
  translateToString(trimRight?: boolean, startColumn?: number, endColumn?: number): string;
}

/** The active buffer, as xterm.js's `IBuffer` provides it. */
export interface Screen {
  readonly type: "normal" | "alternate";
  readonly cursorX: number;
  readonly cursorY: number;
  readonly baseY: number;
  /** Rows in the buffer, scrollback included. */
  readonly length: number;
  getLine(y: number): ScreenLine | undefined;
}

/** A row that follows scrolling, as xterm.js's `IMarker`; -1 once trimmed. */
export interface Marker {
  readonly line: number;
  dispose(): void;
}

export interface GuardDelivery {
  send(data: string): Promise<boolean>;
  drop(): void;
}

type GuardSend = (data: string, accepted?: () => void) => Promise<void>;

export interface GuardHost {
  send(data: string): void;
  screen(): Screen;
  /** Marks the cursor's row. */
  mark(): Marker | undefined;
  /** Asks the user; true runs the command or the paste. */
  ask(request: GuardRequest): Promise<boolean>;
  /** Counts the times the terminal finished parsing output. */
  parsed(): number;
  /** Resolves true at the next parse, or false after `ms`. */
  nextParse(ms: number): Promise<boolean>;
}

/** Where the user started typing: after the prompt. */
interface Anchor {
  readonly marker: Marker | undefined;
  readonly x: number;
  readonly buffer: Screen["type"];
}

/**
 * Keys that make a shell run the line: Enter, keypad Enter, Ctrl+J,
 * Alt+Enter, and bash's Ctrl+O (operate-and-get-next).
 */
export const SUBMIT = new Set(["\r", "\u001bOM", "\n", "\u001b\r", "\u000f"]);
/** Ctrl+X Ctrl+E: bash and zsh open the line in an editor and run what it saves. */
const EDIT_PREFIX = "\u0018";
const EDIT_KEY = "\u0005";
/** Escape then `v` does the same in vi editing mode. */
const VI_EDIT = "v";
/** Alt+#: bash comments the line out, or with an argument back in, and runs it. */
const COMMENT_AND_RUN = "\u001b#";
/**
 * A prompt for a secret: the keys typed after it never echo, or echo as
 * `*` (sudo's pwfeedback), and they are not a command. What follows the
 * keyword may hold `:` itself, as git's `Password for 'https://…': ` does,
 * and a hint in parentheses may follow, as sudo-rs's does. A keyword right
 * after `/` or `\` is a path, as in a shell prompt `~/k8s/secrets> ` or
 * `PS C:\tokens> `, not a question. The backend refuses automatic input
 * with the same rule (`tauminus_domain::secret_prompt`); both are tested on
 * `crates/tauminus-domain/tests/secret_prompt/lines.txt`.
 */
export const SECRET_PROMPT =
  /(?:(?<![/\\])\b(?:password|passphrase|pass phrase|passcode|passwort|pin|token|secret|otp|one-time code|verification code|authenticator code|mfa code|2fa code|unseal key|api key|access key|secret key|private key|credential)s?\b|mot de passe|contraseña|senha|mật khẩu|パスワード|密码).{0,120}[:>?](?:\s*\([^)]{0,80}\))?[\s*•●]*$/iu;
/**
 * sudo's prompt and its translations, and OpenSSH's two: the prompts that
 * say whose login they ask for, the only ones the vault fills. The
 * backend decides with the same rules and checks the user and machine
 * against the session's login (`tauminus_domain::password_prompt`); this
 * keeps the pane from asking about every line. A bare `Password:` says
 * nothing of whose password it wants, so it gets nothing.
 */
const SUDO_PROMPT =
  /^\[sudo\] (?:password|passwort|kennwort|mot de passe|contraseña|senha|mật khẩu|パスワード|密码) ?(?:for|für|de|para|pour|cho|の|，)? ?[A-Za-z0-9._][A-Za-z0-9._-]*\s?[:：]\s*$/iu;
const SSH_PROMPT =
  /^(?:[A-Za-z0-9._][A-Za-z0-9._-]*@[A-Za-z0-9.\-:[\]%]+'s password|\([A-Za-z0-9._][A-Za-z0-9._-]*@[A-Za-z0-9.\-:[\]%]+\) password)\s?:\s*$/iu;

/** Whether `line`, the end of the cursor's line, asks for a login password. */
export function isPasswordPrompt(line: string): boolean {
  const text = line.trimStart();
  return SUDO_PROMPT.test(text) || SSH_PROMPT.test(text);
}

/** Whether the cursor's line asks for a secret, whose keys are not a command. */
export function atSecretPrompt(screen: Screen): boolean {
  // The pattern ends the line and spans at most about 140 characters, so
  // the tail decides it, however long the wrapped line.
  return SECRET_PROMPT.test(readLine(screen, undefined).whole.slice(-256));
}

/** Most rows read for one line; past `MAX_LINE` the backend refuses it anyway. */
export const MAX_ROWS = 512;
/** How long a check may take before the user is asked instead. */
export const CHECK_TIMEOUT_MS = 3000;
/** Most texts one check sends; the backend accepts no more. */
const MAX_READINGS = 8;

const INTERRUPT = "\u0003";
const ERASE = new Set(["\u007f", "\b"]);
const KILL_LINE = "\u0015";
const KILL_WORD = "\u0017";
/**
 * How long Enter waits for the echo of the keys before it, when none has
 * arrived: on a slow link the screen lags the shell's line, and the screen
 * is what gets checked.
 */
export const ECHO_WAIT_MS = 500;
/** A gap in output this long ends a burst of echo. */
export const ECHO_QUIET_MS = 30;
const PASTE_START = "\u001b[200~";
const PASTE_END = "\u001b[201~";

/** Classes from least to most asked, as the domain orders them. */
const RANK: Record<GuardClass, number> = { clean: 0, ask: 1, unread: 2, highImpact: 3 };

/**
 * The class `findings` give on a host with or without the `prod` tag, as
 * the domain's `VerdictClass::of` gives it: the pane's own findings
 * (`unchecked`, `edit-and-run`, ...) count as the backend's do. O(f).
 */
export function classOf(findings: readonly GuardFinding[], prod: boolean): GuardClass {
  if (findings.length === 0) return "clean";
  if (prod) return "highImpact";
  return findings.some((f) => f.rule === "unreadable" || f.rule === UNCHECKED.rule)
    ? "unread"
    : "ask";
}

/** The class that asks more. */
function higher(a: GuardClass, b: GuardClass): GuardClass {
  return RANK[a] >= RANK[b] ? a : b;
}

/** Shown when the backend could not check a line; the user decides. */
const UNCHECKED: GuardFinding = {
  rule: "unchecked",
  reason: "could not be checked",
  command: "",
};
const EDIT: GuardFinding = {
  rule: "edit-and-run",
  reason: "opens the line in an editor, and what the editor saves runs without a check",
  command: "",
};
const COMMENTED: GuardFinding = {
  rule: "comment-and-run",
  reason: "toggles a comment on the line and runs it",
  command: "",
};
const CONTROLS: GuardFinding = {
  rule: "control-characters",
  reason: "holds control characters, such as Ctrl+C or Escape, that the shell reads as keys",
  command: "",
};

/**
 * The prod guard in the terminal: holds back a submitted line until the
 * backend has checked it, and asks the user when the check finds a reason.
 *
 * The line is read from the screen, not rebuilt from keystrokes, so history
 * recall, completion, and editing keys all count: it runs from where the
 * user started typing to the end of the cursor's wrapped line. When that
 * start is lost, the whole line is read, prompt included, and both are
 * checked. A line the shell will continue (an open quote, a trailing `|`)
 * is kept and checked again with the next one.
 *
 * The rows with text right below the cursor's line are checked too: a
 * recalled multi-line command may run on past the cursor.
 *
 * On a slow link the screen lags: Enter waits up to 500 ms for the echo of
 * the keys before it, and the printable keys typed since the prompt are
 * checked as well, so a line typed faster than it echoes is still seen.
 *
 * Input stays in order: while a check or a question is pending, later input
 * waits behind it. A multi-line paste always asks, with its findings.
 */
export class CommandGuard {
  readonly #source: GuardSource;
  readonly #host: GuardHost;
  #tail: Promise<void> = Promise.resolve();
  #queued = 0;
  #anchor: Anchor | undefined;
  /** Lines the shell is still waiting to complete. */
  #pending = "";
  /** Printable keys typed since the prompt, while only such keys and erasing were used. */
  #typed = "";
  #typedValid = true;
  /** `parsed()` when the last key went out; equal means its echo has not arrived. */
  #sentParse: number | undefined;
  #lastKey = "";
  #disposed = false;
  /** Counts interrupts: input queued before one is dropped, as the shell would drop it. */
  #epoch = 0;
  readonly #deliveries = new Set<GuardDelivery>();

  constructor(source: GuardSource, host: GuardHost) {
    this.#source = source;
    this.#host = host;
  }

  /** Whether a check or confirmation is currently queued in this guard. */
  get pending(): boolean {
    return this.#queued > 0;
  }

  /** Input from the terminal: keystrokes, pastes, and terminal replies. */
  input(data: string, onSent?: () => void, delivery?: GuardDelivery): void {
    if (this.#disposed) {
      delivery?.drop();
      return;
    }
    if (this.#queued === 0 && !this.#source.active()) {
      this.#forget();
      if (delivery) {
        void delivery.send(data).then((sent) => {
          if (sent) onSent?.();
        });
      } else {
        this.#host.send(data);
        onSent?.();
      }
      return;
    }
    if (delivery) this.#deliveries.add(delivery);
    const epoch = this.#epoch;
    const send: GuardSend = async (text, accepted) => {
      if (delivery) {
        if (
          !this.#deliveries.delete(delivery) ||
          !(await delivery.send(text)) ||
          epoch !== this.#epoch
        )
          return;
        accepted?.();
      } else {
        accepted?.();
        this.#host.send(text);
      }
      onSent?.();
    };
    this.#queued += 1;
    this.#tail = this.#tail
      .then(() => (epoch === this.#epoch ? this.#handle(data, send) : undefined))
      .catch((error: unknown) => console.error("prod guard failed:", errorKind(error)))
      .finally(() => {
        this.#queued -= 1;
        if (delivery && this.#deliveries.delete(delivery)) delivery.drop();
      });
  }

  #cancelPending(): void {
    this.#epoch += 1;
    for (const delivery of this.#deliveries) delivery.drop();
    this.#deliveries.clear();
  }

  /**
   * Ctrl+C at once, ahead of any input waiting on a check: the shell
   * clears the line, so what waited is dropped, not sent after it. A
   * question already shown stays for the user to answer.
   */
  interrupt(delivery?: GuardDelivery): void {
    if (this.#disposed) {
      delivery?.drop();
      return;
    }
    this.#cancelPending();
    if (delivery) {
      const epoch = this.#epoch;
      const sent = delivery.send(INTERRUPT).then((accepted) => {
        if (accepted && this.#epoch === epoch) this.#forget();
      });
      this.#tail = Promise.all([this.#tail, sent]).then(() => {});
    } else {
      this.#forget();
      this.#host.send(INTERRUPT);
    }
  }

  /**
   * The session went away: input waiting on a check is dropped and the
   * typed line forgotten, as for Ctrl+C, but nothing is sent.
   */
  reset(): void {
    if (this.#disposed) return;
    this.#cancelPending();
    this.#forget();
  }

  /** Settles when every input so far has been sent or dropped. For tests. */
  settled(): Promise<void> {
    return this.#tail;
  }

  dispose(): void {
    this.#disposed = true;
    this.#cancelPending();
    this.#forget();
  }

  async #handle(data: string, send: GuardSend): Promise<void> {
    if (this.#disposed) return;
    if (!this.#source.active()) {
      await send(data, () => this.#forget());
      return;
    }
    const edits =
      (data === EDIT_KEY && this.#lastKey === EDIT_PREFIX) ||
      (data === VI_EDIT && this.#lastKey === "\u001b") ||
      data === `\u001b${VI_EDIT}`;
    if (SUBMIT.has(data) || edits || data === COMMENT_AND_RUN) {
      const always = edits ? [EDIT] : data === COMMENT_AND_RUN ? [COMMENTED] : [];
      await this.#submit(data, always, send);
    } else if (pasted(unbracketed(data))) {
      await this.#paste(data, send);
    } else {
      if (data === INTERRUPT) await send(data, () => this.#forget());
      else await this.#sendKeys(data, send, () => this.#type(data));
    }
  }

  /** Capture the line before its echo arrives, and track only keys the shell accepted. */
  async #sendKeys(data: string, send: GuardSend, track: () => void): Promise<void> {
    const anchor = this.#anchor ? undefined : this.#mark();
    const parsed = this.#host.parsed();
    let kept = false;
    try {
      await send(data, () => {
        this.#anchor ??= anchor;
        kept = true;
        this.#lastKey = data;
        this.#sentParse = parsed;
        track();
      });
    } finally {
      if (!kept) anchor?.marker?.dispose();
    }
  }

  /** Follows the keys a line editor treats alike; anything else makes the copy unusable. */
  #type(data: string): void {
    if (ERASE.has(data)) {
      this.#typed = Array.from(this.#typed).slice(0, -1).join("");
    } else if (data === KILL_LINE) {
      this.#typed = "";
    } else if (data === KILL_WORD) {
      this.#typed = this.#typed.replace(/\S*\s*$/u, "");
    } else if (data !== "" && !ANY_CONTROL.test(data)) {
      this.#typed += data;
    } else {
      this.#typedValid = false;
    }
  }

  /** Waits for the echo of the last key, then for its burst to end. At most about 0.8 s. */
  async #settle(): Promise<void> {
    if (this.#sentParse === undefined || this.#host.parsed() !== this.#sentParse) return;
    if (!(await this.#host.nextParse(ECHO_WAIT_MS))) return;
    for (let burst = 0; burst < 10; burst += 1) {
      // oxlint-disable-next-line no-await-in-loop -- each wait depends on the one before
      if (!(await this.#host.nextParse(ECHO_QUIET_MS))) return;
    }
  }

  /** `always` are findings that ask whatever the check says. */
  async #submit(key: string, always: GuardFinding[], send: GuardSend): Promise<void> {
    const epoch = this.#epoch;
    await this.#settle();
    if (this.#disposed || epoch !== this.#epoch) return;
    const { anchored, whole, below } = readLine(this.#host.screen(), this.#anchorPosition());
    // A secret typed at a prompt that hides it: only printable keys, none of
    // them shown even after the echo wait. Recalled or pasted lines, which
    // could be commands typed before the prompt redrew, are still checked.
    const secret =
      always.length === 0 &&
      anchored === "" &&
      this.#typedValid &&
      this.#typed !== "" &&
      SECRET_PROMPT.test(whole);
    if (secret) {
      await send(key, () => this.#forget());
      return;
    }
    const prefix = this.#pending ? `${this.#pending}\n` : "";
    const text = prefix + anchored;
    const typed = this.#typedValid && this.#typed.trim() !== "" ? prefix + this.#typed : "";
    // The first candidate decides whether the shell waits for more.
    // Without a start of typing, what follows each prompt ending stands in
    // for it; with one, those endings would be read out of quoted text.
    const lost = this.#anchorPosition() === undefined ? afterPrompts(whole) : [];
    const candidates = [...new Set([text, whole, below, typed, ...lost])]
      .filter((c) => c.trim() !== "")
      .slice(0, MAX_READINGS);
    const [first] = candidates;
    if (first === undefined && always.length === 0) {
      await send(key, () => this.#forget());
      return;
    }
    const verdict = await this.#check(candidates);
    // Ctrl+C while it was checked: the line is gone, so nothing is asked or sent.
    if (this.#disposed || epoch !== this.#epoch) return;
    const findings = merge([...always, ...verdict.findings]);
    if (
      findings.length > 0 &&
      !(await this.#host.ask(this.#request("command", first ?? "", findings, verdict.class)))
    ) {
      // The line stays on screen for the user to edit or clear.
      return;
    }
    // Ctrl+C while the question was open cleared the line it was about.
    if (this.#disposed || epoch !== this.#epoch) return;
    const pending = first !== undefined && verdict.incomplete ? first : "";
    await send(key, () => {
      this.#forget();
      this.#pending = pending;
    });
  }

  async #paste(data: string, send: GuardSend): Promise<void> {
    const epoch = this.#epoch;
    const bracketed = data.startsWith(PASTE_START) && data.endsWith(PASTE_END);
    const inner = bracketed ? data.slice(PASTE_START.length, -PASTE_END.length) : data;
    const lines = inner.replaceAll("\r\n", "\n").replaceAll("\r", "\n");
    // A paste that ends a line runs what was on it before the paste too:
    // that is checked and shown with it, as Enter would read it.
    const text = lines.includes("\n") ? (await this.#lineSoFar()) + lines : lines;
    if (this.#disposed) return;
    // A control such as Ctrl+C acts as a key: the shell drops what came
    // before it. Each piece between them is checked as its own line.
    const controls = hasControl(text);
    const all = splitAtControls(text).filter((p) => p.trim() !== "");
    // The backend reads at most `MAX_READINGS` texts; the rest go in the last.
    const pieces = [
      ...all.slice(0, MAX_READINGS - 1),
      ...(all.length >= MAX_READINGS ? [all.slice(MAX_READINGS - 1).join("\n")] : []),
    ];
    const verdict = pieces.length > 0 ? await this.#check(pieces) : undefined;
    if (this.#disposed || epoch !== this.#epoch) return;
    const findings = merge([...(controls ? [CONTROLS] : []), ...(verdict?.findings ?? [])]);
    if (await this.#host.ask(this.#request("paste", text, findings, verdict?.class ?? "clean"))) {
      // Ctrl+C meanwhile: the text shown is no longer what would run.
      if (this.#disposed || epoch !== this.#epoch) return;
      // Where typing started still counts: the next Enter reads from there,
      // not from the whole line, whose prompt could hide the command.
      await this.#sendKeys(data, send, () => {
        this.#typedValid = false;
      });
    }
  }

  /** What the shell holds before the cursor's line ends: continued lines and the line typed so far. */
  async #lineSoFar(): Promise<string> {
    await this.#settle();
    // The keys typed are exact, trailing spaces included; a recalled or
    // edited line is read from the screen.
    const position = this.#anchorPosition();
    const line =
      this.#typedValid && this.#typed !== ""
        ? this.#typed
        : position !== undefined
          ? readLine(this.#host.screen(), position).anchored
          : "";
    return this.#pending ? `${this.#pending}\n${line}` : line;
  }

  /**
   * The question for `findings`: the typed host name when the backend's
   * class or the findings, read with the host's `prod` tag as it is now,
   * make it high impact. Either source can only raise the class.
   */
  #request(
    kind: GuardRequest["kind"],
    text: string,
    findings: readonly GuardFinding[],
    checked: GuardClass,
  ): GuardRequest {
    const prod = this.#source.prod();
    const level = higher(checked, classOf(findings, prod));
    return { kind, text, findings, host: this.#source.name(), typed: level === "highImpact" };
  }

  async #check(lines: string[]): Promise<GuardVerdict> {
    let timer: ReturnType<typeof setTimeout> | undefined;
    const timeout = new Promise<never>((_, reject) => {
      timer = setTimeout(() => reject(new Error("the check timed out")), CHECK_TIMEOUT_MS);
    });
    try {
      return await Promise.race([this.#source.check(lines), timeout]);
    } catch (error) {
      // Only the kind of error: its message may quote the line, which can
      // hold a secret typed on the command line.
      console.error("prod guard check failed:", errorKind(error));
      return {
        findings: [{ ...UNCHECKED, command: (lines[0] ?? "").slice(0, 200) }],
        incomplete: false,
        // As the domain's `pane_decision` treats a failed check: a person
        // decides, with the typed host name on a prod host.
        class: this.#source.prod() ? "highImpact" : "unread",
      };
    } finally {
      clearTimeout(timer);
    }
  }

  #mark(): Anchor {
    const screen = this.#host.screen();
    return { marker: this.#host.mark(), x: screen.cursorX, buffer: screen.type };
  }

  #anchorPosition(): { line: number; x: number } | undefined {
    const anchor = this.#anchor;
    if (!anchor?.marker || anchor.marker.line < 0) return undefined;
    if (anchor.buffer !== this.#host.screen().type) return undefined;
    return { line: anchor.marker.line, x: anchor.x };
  }

  #forget(): void {
    this.#lastKey = "";
    this.#anchor?.marker?.dispose();
    this.#anchor = undefined;
    this.#pending = "";
    this.#typed = "";
    this.#typedValid = true;
  }
}

/**
 * The cursor's line, unwrapped: from `anchor` when it lies on that line and
 * before the cursor (`anchored`), and whole (`whole`). `below` runs from the
 * same start through the rows with text right after the line, one line per
 * unwrapped line: a recalled multi-line command shows there.
 * O(r·c) for r ≤ `MAX_ROWS` rows of c columns.
 */
export function readLine(
  screen: Screen,
  anchor: { line: number; x: number } | undefined,
): { anchored: string; whole: string; below: string } {
  const row = screen.baseY + screen.cursorY;
  let start = row;
  while (start > 0 && row - start < MAX_ROWS && screen.getLine(start)?.isWrapped) start -= 1;
  let end = row;
  while (end - start < MAX_ROWS && screen.getLine(end + 1)?.isWrapped) end += 1;
  let last = end;
  while (
    last + 1 < screen.length &&
    last - start < MAX_ROWS &&
    (screen.getLine(last + 1)?.translateToString(true) ?? "") !== ""
  ) {
    last += 1;
  }
  const read = (fromRow: number, fromX: number, toRow: number) => {
    let text = "";
    for (let y = fromRow; y <= toRow; y += 1) {
      const line = screen.getLine(y);
      if (!line) continue;
      if (y > fromRow && !line.isWrapped) text = `${text.trimEnd()}\n`;
      // Wrapped rows keep their trailing spaces: the text runs on.
      const next = screen.getLine(y + 1);
      text += line.translateToString(!next?.isWrapped, y === fromRow ? fromX : 0);
    }
    return text.trimEnd();
  };
  const whole = read(start, 0, end);
  const usable =
    anchor !== undefined &&
    anchor.line >= start &&
    anchor.line <= end &&
    (anchor.line < row || (anchor.line === row && anchor.x <= screen.cursorX));
  const from = usable ? { row: anchor.line, x: anchor.x } : { row: start, x: 0 };
  return {
    anchored: usable ? read(anchor.line, anchor.x, end) : whole,
    whole,
    // Full-screen programs fill the rows below with their own text.
    below: last > end && screen.type === "normal" ? read(from.row, from.x, last) : "",
  };
}

/**
 * What failed, without the message: an error's message may quote the line
 * checked. A backend error's code, else the error's name. O(1).
 */
export function errorKind(error: unknown): string {
  if (typeof error === "object" && error !== null) {
    const code = (error as { code?: unknown }).code;
    if (typeof code === "string") return code;
    if (error instanceof Error) return error.name;
  }
  return typeof error;
}

/** Findings without repeats, in the order the backend gave them. */
function merge(findings: readonly GuardFinding[]): GuardFinding[] {
  const seen = new Set<string>();
  return findings.filter((f) => {
    const key = `${f.rule}\u0000${f.command}`;
    if (seen.has(key)) return false;
    seen.add(key);
    return true;
  });
}

/**
 * C0 controls and DEL. A pasted line keeps tab and newline as text, and a
 * line editor reads the rest as keys.
 */
/** C0 controls and DEL, but tab and newline: what acts as a key, not text. */
// oxlint-disable-next-line no-control-regex -- matching controls is the point
const CONTROL = /[\u0000-\u0008\u000b-\u001f\u007f]/u;
/** The same, tab and newline included. */
// oxlint-disable-next-line no-control-regex -- matching controls is the point
const ANY_CONTROL = /[\u0000-\u001f\u007f]/u;

/** One regex pass: a 1 MiB paste costs milliseconds, in each guarded pane it reaches. */
function hasControl(text: string): boolean {
  return CONTROL.test(text);
}

/**
 * One escape sequence, as a key or a terminal reply sends it: ESC and
 * printable characters (CSI, SS3), or OSC, DCS, APC, PM, and SOS with a
 * printable body up to BEL or ST.
 */
function isSequence(data: string): boolean {
  if (!data.startsWith("\u001b")) return false;
  // Alt with any key, including Alt+Backspace and Ctrl+Alt+letter.
  if (Array.from(data).length === 2) return true;
  const body = data.slice(1);
  if (!hasControl(body)) return true;
  const end = body.endsWith("\u0007") ? 1 : body.endsWith("\u001b\\") ? 2 : 0;
  return end > 0 && "]P_^X".includes(body.charAt(0)) && !hasControl(body.slice(0, -end));
}

/**
 * Input that did not come from one key: a paste, or a chunk the shell would
 * read as several keys. A newline runs a line; any other control would act
 * as an editing key.
 */
function pasted(data: string): boolean {
  if (data.includes("\r") || data.includes("\n")) return true;
  return data.length > 1 && hasControl(data) && !isSequence(data);
}

/** The text of a bracketed paste, or `data` itself. */
function unbracketed(data: string): string {
  return data.startsWith(PASTE_START) && data.endsWith(PASTE_END)
    ? data.slice(PASTE_START.length, -PASTE_END.length)
    : data;
}

/** The text between controls other than tab and newline. */
function splitAtControls(text: string): string[] {
  return text.split(CONTROL);
}

/** Endings of common prompts: `# ` for root, `$ `, `% ` for zsh, `> `. */
const PROMPT_ENDS = ["# ", "$ ", "% ", "> "];
/** Most prompt endings read on one line. */
const MAX_PROMPT_ENDS = 4;

/**
 * What follows each prompt-like ending on the line, for when the start of
 * typing is lost: read whole, `/ # rm -rf /srv` is a comment and
 * `prod> rm -rf /srv` a redirect, while the shell runs `rm -rf /srv`.
 */
export function afterPrompts(line: string): string[] {
  const found: string[] = [];
  // From the right: the prompt's own ending is the last one before the
  // command, however many come earlier.
  for (let at = line.length - 1; at >= 0 && found.length < MAX_PROMPT_ENDS; at -= 1) {
    const end = PROMPT_ENDS.find((p) => line.startsWith(p, at));
    if (end) found.push(line.slice(at + end.length));
  }
  return found;
}
