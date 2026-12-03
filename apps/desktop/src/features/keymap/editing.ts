// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

/**
 * What the shortcut editor in Settings needs beyond the keymap: the saved
 * form of the bindings, the recorder's rules, and the plan for a change.
 *
 * The bindings are one text setting (`input.keymap`) holding JSON, with a
 * section per platform of normalized chords:
 *
 *     {"other": {"tab.new": ["ctrl+alt+n"]}, "mac": {"pane.close": []}}
 *
 * An action missing from a section uses its default; `[]` unassigns it. The
 * first build kept one flat object (`{"tab.new": ["Ctrl+T"]}`) in the
 * webview, and the settings import moved it unchanged: entries outside the
 * platform sections are read as that device's own platform, and the first
 * write moves them into its section.
 *
 * Every function here is pure. Parsing is O(t) for t characters of saved
 * text; building the keymap is O(a + b) (see `buildKeymap`).
 */

import {
  ACTIONS,
  type Action,
  type Keymap,
  type KeymapProblem,
  type Platform,
  TERMINAL_SHORTCUTS,
  buildKeymap,
  chordOf,
  defaultBindings,
  displayChord,
  parseChord,
} from "./keymap.ts";

const PLATFORMS: readonly Platform[] = ["mac", "other"];

type Doc = Record<string, unknown>;

function isObject(value: unknown): value is Doc {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

/** The saved text as an object. Text that is not a JSON object yields `{}` and a problem. */
function parseDoc(text: string | undefined): { doc: Doc; problem: KeymapProblem | undefined } {
  if (text === undefined || text.trim() === "") return { doc: {}, problem: undefined };
  let parsed: unknown;
  try {
    parsed = JSON.parse(text);
  } catch {
    return {
      doc: {},
      problem: { action: "*", binding: text.slice(0, 80), reason: "the saved text is not JSON" },
    };
  }
  if (!isObject(parsed)) {
    return {
      doc: {},
      problem: { action: "*", binding: text.slice(0, 80), reason: "overrides must be an object" },
    };
  }
  return { doc: parsed, problem: undefined };
}

/** The entries of the old flat form: every key that is not a platform section. */
function legacyEntries(doc: Doc): [string, unknown][] {
  return Object.entries(doc).filter(([key]) => !(PLATFORMS as readonly string[]).includes(key));
}

/**
 * The overrides saved for `platform`, as `buildKeymap` takes them, and what
 * could not be read. The platform's section wins over an old flat entry for
 * the same action.
 */
export function overridesFor(
  text: string | undefined,
  platform: Platform,
): { overrides: Doc; problems: KeymapProblem[] } {
  const { doc, problem } = parseDoc(text);
  const problems = problem ? [problem] : [];
  const section = doc[platform];
  if (section !== undefined && !isObject(section)) {
    problems.push({
      action: "*",
      binding: JSON.stringify(section) ?? "",
      reason: `the ${platform} section must be an object`,
    });
  }
  const overrides: Doc = Object.fromEntries(legacyEntries(doc));
  if (isObject(section)) Object.assign(overrides, section);
  return { overrides, problems };
}

/** The keymap in effect for the saved text: defaults, then the platform's overrides. */
export function loadKeymap(
  text: string | undefined,
  platform: Platform,
): { keymap: Keymap; problems: KeymapProblem[] } {
  const { overrides, problems } = overridesFor(text, platform);
  const built = buildKeymap(defaultBindings(platform), overrides);
  return { keymap: built.keymap, problems: [...problems, ...built.problems] };
}

/** The default chords of an action on a platform. */
export function defaultsOf(action: Action, platform: Platform): readonly string[] {
  return defaultBindings(platform)[action] ?? [];
}

function same(a: readonly string[], b: readonly string[]): boolean {
  return a.length === b.length && a.every((chord, i) => chord === b[i]);
}

/** Whether the chords in effect for `action` differ from its defaults. */
export function isChanged(keymap: Keymap, action: Action, platform: Platform): boolean {
  return !same(keymap.chords(action), defaultsOf(action, platform));
}

/** How many actions have chords other than their defaults. O(a). */
export function changedCount(text: string | undefined, platform: Platform): number {
  const { keymap } = loadKeymap(text, platform);
  return ACTIONS.filter((action) => isChanged(keymap, action, platform)).length;
}

/**
 * An old flat entry as the platform section keeps it: each chord in its
 * normalized form ("Ctrl+Alt+N" becomes "ctrl+alt+n"). A chord that does not
 * parse, or a value that is not a list of strings, stays as it was, so the
 * keymap still reports it.
 */
function normalizedEntry(value: unknown): unknown {
  if (!Array.isArray(value) || !value.every((item) => typeof item === "string")) return value;
  return value.map((chord: string) => parseChord(chord) ?? chord);
}

/**
 * The saved text after `changes`: each action gets its chords, or its
 * defaults when the value is `undefined`. Old flat entries move into the
 * platform's section with their chords normalized; the other platform's
 * section is kept as it is.
 * `undefined` when nothing is left to save, so the caller resets the setting.
 */
export function withBindings(
  text: string | undefined,
  platform: Platform,
  changes: ReadonlyMap<Action, readonly string[] | undefined>,
): string | undefined {
  const { doc } = parseDoc(text);
  const current = doc[platform];
  const section: Doc = {};
  for (const [key, value] of legacyEntries(doc)) {
    section[key] = normalizedEntry(value);
    delete doc[key];
  }
  if (isObject(current)) Object.assign(section, current);
  for (const [action, chords] of changes) {
    if (chords === undefined) delete section[action];
    else section[action] = [...chords];
  }
  if (Object.keys(section).length > 0) doc[platform] = section;
  else delete doc[platform];
  return Object.keys(doc).length > 0 ? JSON.stringify(doc) : undefined;
}

/** The saved text with every binding of `platform` back to its default. */
export function withoutPlatform(text: string | undefined, platform: Platform): string | undefined {
  const { doc } = parseDoc(text);
  for (const [key] of legacyEntries(doc)) delete doc[key];
  delete doc[platform];
  return Object.keys(doc).length > 0 ? JSON.stringify(doc) : undefined;
}

/**
 * Chords the shell uses for editing, which a terminal sends to the program
 * running in it (ADR 0040): Ctrl with a letter or `[ ] \ / space` (control
 * characters such as Ctrl+K, kill to the end of the line, and Ctrl+Backspace),
 * Ctrl+Left and Ctrl+Right (back and forward one word in the stock inputrc of
 * Debian and Fedora, and in zsh and fish), Ctrl+Delete (delete the next word
 * in fish and many inputrc files), and Alt with a letter, digit, punctuation,
 * Backspace or Delete (readline's Meta keys, such as Alt+B, back one word, and
 * Alt+Backspace, delete the word before the cursor). Ctrl+Shift, Ctrl+Alt,
 * Cmd, other arrows, page keys and function keys are left out: ADR 0040 gives Ctrl+Shift and Cmd to the app, and Ctrl+Alt
 * with a letter is a rare readline binding (Meta+Ctrl) and AltGr on some
 * layouts, which the recorder refuses on its own.
 */
export function isShellKey(chord: string): boolean {
  const parts = chord.split("+");
  const key = parts.pop() ?? "";
  const mods = new Set(parts);
  if (mods.has("meta")) return false;
  if (mods.has("ctrl")) {
    return (
      !mods.has("shift") &&
      !mods.has("alt") &&
      (/^[a-z]$/.test(key) ||
        [
          "bracketleft",
          "bracketright",
          "backslash",
          "slash",
          "space",
          "backspace",
          "delete",
          "arrowleft",
          "arrowright",
        ].includes(key))
    );
  }
  if (mods.has("alt")) {
    return (
      /^[a-z0-9]$/.test(key) ||
      [
        "period",
        "comma",
        "slash",
        "minus",
        "equal",
        "semicolon",
        "quote",
        "backquote",
        "bracketleft",
        "bracketright",
        "backslash",
        "backspace",
        "delete",
      ].includes(key)
    );
  }
  return false;
}

/**
 * Chords the operating system takes before the window sees them, so a
 * binding there would never run.
 */
const SYSTEM_KEYS: Readonly<Record<Platform, readonly string[]>> = {
  mac: ["meta+q", "meta+h", "meta+m", "meta+tab", "meta+space", "meta+alt+escape"],
  other: ["alt+tab", "alt+f4", "ctrl+alt+delete", "meta+l"],
};

export type Recorded =
  /** A chord the editor can bind. */
  | { kind: "chord"; chord: string }
  /** Escape: stop recording, change nothing. */
  | { kind: "cancel" }
  /** Tab or Shift+Tab: let focus move on, which stops recording. */
  | { kind: "leave" }
  /** A modifier on its own: keep waiting for the key. */
  | { kind: "wait" }
  /** A key the editor does not take, and why, for the person to read. */
  | { kind: "refused"; reason: string };

type RecordedEvent = Parameters<typeof chordOf>[0] & {
  getModifierState?: (key: "AltGraph") => boolean;
};

/**
 * What a key press in the recorder means. A chord needs Ctrl, Alt or Cmd
 * (Super on Linux and Windows), or is a function key on its own: a plain or
 * Shift key would take a character from the terminal. The terminal's own
 * keys (Ctrl+C, Ctrl+L, Ctrl+R) and the system's keys are refused.
 */
export function recordKey(event: RecordedEvent, platform: Platform): Recorded {
  const modified = event.ctrlKey || event.altKey || event.metaKey;
  if (event.key === "Escape") return { kind: "cancel" };
  if (event.key === "Tab" && !modified) return { kind: "leave" };
  if (["Control", "Alt", "Shift", "Meta", "OS", "AltGraph"].includes(event.key)) {
    return { kind: "wait" };
  }
  if (event.getModifierState?.("AltGraph")) {
    return { kind: "refused", reason: "AltGr types a character, so it cannot start a shortcut." };
  }
  const chord = chordOf(event);
  if (!chord) return { kind: "refused", reason: "This key cannot be part of a shortcut." };
  const bareFunctionKey = /^f([1-9]|1[0-2])$/.test(chord);
  if (!modified && !bareFunctionKey) {
    return {
      kind: "refused",
      reason:
        platform === "mac"
          ? "Use ⌘, ⌃ or ⌥ with a key, or a function key on its own."
          : "Use Ctrl or Alt with a key, or a function key on its own.",
    };
  }
  const shown = displayChord(chord, platform);
  const terminal = (TERMINAL_SHORTCUTS as Readonly<Record<string, string>>)[chord];
  if (terminal) {
    return { kind: "refused", reason: `${shown} stays with the terminal (${terminal}).` };
  }
  if (SYSTEM_KEYS[platform].includes(chord)) {
    return {
      kind: "refused",
      reason: `${shown} is taken by the system and never reaches Tauminus.`,
    };
  }
  return { kind: "chord", chord };
}

export interface Plan {
  /** What to save: each action's new chords, `undefined` for its defaults. */
  changes: Map<Action, readonly string[] | undefined>;
  /** Other actions that hold one of the chords now, and lose it. */
  clashes: { chord: string; owner: Action }[];
  /** Chords among the new ones that the shell uses for editing. */
  shellKeys: string[];
}

/**
 * The change that gives `action` the chords `chords` (its defaults on a
 * reset), and what it takes from others. Saving `changes` unassigns each
 * clashing chord from its owner, who keeps any other chords. O(c) for c
 * chords, plus the cost of `chords(owner)`.
 */
export function plan(
  keymap: Keymap,
  platform: Platform,
  action: Action,
  chords: readonly string[],
): Plan {
  const normal = (target: Action, next: readonly string[]) =>
    same(next, defaultsOf(target, platform)) ? undefined : next;
  const changes = new Map<Action, readonly string[] | undefined>([
    [action, normal(action, chords)],
  ]);
  const clashes: Plan["clashes"] = [];
  for (const chord of chords) {
    const owner = keymap.owner(chord);
    if (!owner || owner === action) continue;
    clashes.push({ chord, owner });
    const before = changes.has(owner)
      ? (changes.get(owner) ?? defaultsOf(owner, platform))
      : keymap.chords(owner);
    const kept = before.filter((c) => c !== chord);
    changes.set(owner, normal(owner, kept));
  }
  return { changes, clashes, shellKeys: chords.filter(isShellKey) };
}
