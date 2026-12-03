// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { type KeyboardEvent, useEffect, useId, useMemo, useRef, useState } from "react";

import { Button, IconButton, TextInput } from "@/design/index.ts";
import { AppMark, TerminalMark, Undo, WarningCircle } from "@/design/icons.tsx";
import {
  ACTIONS,
  type Action,
  type Platform,
  TERMINAL_SHORTCUTS,
  displayChord,
  isAction,
} from "@/features/keymap/keymap.ts";
import {
  defaultsOf,
  isChanged,
  isShellKey,
  loadKeymap,
  type Plan,
  plan,
  recordKey,
  withBindings,
  withoutPlatform,
} from "@/features/keymap/editing.ts";

/** What the editor needs from the app: the platform and each action's name. */
export interface ShortcutsSetup {
  platform: Platform;
  /** The name the palette shows for an action. */
  labelOf: (action: Action) => string;
}

export interface ShortcutsPageProps extends ShortcutsSetup {
  /** The saved bindings, as the store holds them. */
  text: string | undefined;
  /**
   * Saves a change. `next` gets the saved text as the store holds it when
   * the write runs, and returns the text to save (`undefined` resets the
   * setting). Rejects when the store did not take it.
   */
  update: (next: (text: string | undefined) => string | undefined) => Promise<void>;
}

/** A change that waits for the person: it takes a key from another action or from the shell. */
interface Prompt {
  action: Action;
  chords: readonly string[];
  clashes: { chord: string; owner: Action }[];
  shellKeys: string[];
}

const TERMINAL_ROWS = Object.entries(TERMINAL_SHORTCUTS) as [string, string][];

function message(error: unknown): string {
  return error instanceof Error ? error.message : String(error);
}

/**
 * The Keyboard shortcuts group (spec 22.1-R3, ADR 0040). Every app action
 * with its keys, a recorder and a reset per row, and the keys passed to the
 * terminal as rows that cannot change. The rows show the keymap built from
 * the saved text by the same function the shell matches keys with, so what
 * the list shows is what a key press runs.
 */
export function ShortcutsPage({ platform, labelOf, text, update }: ShortcutsPageProps) {
  const [query, setQuery] = useState("");
  const [recording, setRecording] = useState<Action>();
  const [hint, setHint] = useState<string>();
  const [prompt, setPrompt] = useState<Prompt>();
  const [errors, setErrors] = useState<Partial<Record<Action, string>>>({});
  const [status, setStatus] = useState("");
  const [asking, setAsking] = useState(false);
  const keys = useRef(new Map<Action, HTMLButtonElement>());
  const promptCancel = useRef<HTMLButtonElement>(null);
  const askCancel = useRef<HTMLButtonElement>(null);
  const resetButton = useRef<HTMLButtonElement>(null);
  const wasAsking = useRef(false);
  const hintId = useId();
  const { keymap, problems } = useMemo(() => loadKeymap(text, platform), [text, platform]);
  const show = (chord: string) => displayChord(chord, platform);
  const showAll = (chords: readonly string[]) =>
    chords.length > 0 ? chords.map(show).join(", ") : "Unassigned";

  const troubled = new Set<string>(problems.map((p) => p.action));
  const changed = ACTIONS.filter((action) => isChanged(keymap, action, platform)).length;
  const needle = query.trim().toLowerCase();
  const matches = (words: string) => needle === "" || words.toLowerCase().includes(needle);
  const rows = ACTIONS.map((action) => ({ action, label: labelOf(action) })).filter(
    ({ action, label }) => matches(`${label} app ${showAll(keymap.chords(action))}`),
  );
  const terminalRows = TERMINAL_ROWS.filter(([chord, label]) =>
    matches(`${label} terminal ${show(chord)}`),
  );

  // A prompt or a confirm takes focus when it opens; a closed confirm gives it back.
  useEffect(() => {
    if (prompt) promptCancel.current?.focus();
  }, [prompt]);
  useEffect(() => {
    if (asking) askCancel.current?.focus();
    else if (wasAsking.current) resetButton.current?.focus();
    wasAsking.current = asking;
  }, [asking]);

  const focusKey = (action: Action) => keys.current.get(action)?.focus();
  const setError = (action: Action, error: string | undefined) =>
    setErrors((now) => {
      const { [action]: _gone, ...rest } = now;
      return error === undefined ? rest : { ...rest, [action]: error };
    });

  /**
   * Saves `chords` for `action`, planned again against the saved text the
   * write reads, so a change made meanwhile is not undone. Every clash of
   * that fresh plan must be one the person was shown and agreed to, the
   * same chord taken from the same owner (`agreed`); any other clash stops
   * the write. O(c * k) for c fresh clashes and k agreed ones, both at most
   * the chords of one action.
   */
  const commit = async (action: Action, chords: readonly string[], agreed: Plan["clashes"]) => {
    setError(action, undefined);
    let done: { before: readonly string[]; plan: Plan } | undefined;
    try {
      await update((saved) => {
        const now = loadKeymap(saved, platform).keymap;
        const fresh = plan(now, platform, action, chords);
        const unseen = fresh.clashes.find(
          (c) => !agreed.some((a) => a.chord === c.chord && a.owner === c.owner),
        );
        if (unseen) {
          throw new Error(`${show(unseen.chord)} is now used by ${labelOf(unseen.owner)}.`);
        }
        done = { before: now.chords(action), plan: fresh };
        return withBindings(saved, platform, fresh.changes);
      });
    } catch (error) {
      setError(action, `Not saved. ${message(error)}`);
      setStatus("");
      return;
    }
    if (!done) return;
    const { before, plan: made } = done;
    const label = labelOf(action);
    const dropped = before.filter((chord) => !chords.includes(chord));
    const taken = made.clashes.map(({ owner }) => {
      const left = made.changes.get(owner) ?? defaultsOf(owner, platform);
      return left.length > 0
        ? `${labelOf(owner)} keeps ${showAll(left)}.`
        : `${labelOf(owner)} is unassigned.`;
    });
    setStatus(
      [
        chords.length === 0 ? `${label} is unassigned.` : `${showAll(chords)} now runs ${label}.`,
        ...(chords.length > 0 && dropped.length > 0
          ? [`${showAll(dropped)} no longer ${dropped.length === 1 ? "does" : "do"}.`]
          : []),
        ...taken,
      ].join(" "),
    );
  };

  /** Gives `action` the chords, asking first when that takes a key from someone. */
  const propose = (action: Action, chords: readonly string[]) => {
    const next = plan(keymap, platform, action, chords);
    if (next.clashes.length > 0 || next.shellKeys.length > 0) {
      setPrompt({ action, chords, clashes: next.clashes, shellKeys: next.shellKeys });
      setStatus("");
      return;
    }
    void commit(action, chords, []);
  };

  const startRecording = (action: Action) => {
    // Only the key button reads keys while recording, and a click does not
    // always focus a button (macOS WebKit leaves focus where it was), so
    // focus it here: the chord and Escape then reach the recorder.
    focusKey(action);
    setPrompt(undefined);
    setHint(undefined);
    setError(action, undefined);
    setRecording(action);
    // The key button's name says it is recording; the status line clears.
    setStatus("");
  };

  const stopRecording = (note: string) => {
    setRecording(undefined);
    setHint(undefined);
    setStatus(note);
  };

  const onKey = (action: Action) => (e: KeyboardEvent<HTMLButtonElement>) => {
    if (recording !== action) return;
    const got = recordKey(e, platform);
    if (got.kind === "leave") {
      stopRecording("Recording cancelled.");
      return;
    }
    e.preventDefault();
    e.stopPropagation();
    if (got.kind === "wait") return;
    if (got.kind === "cancel") {
      stopRecording("Recording cancelled.");
      return;
    }
    if (got.kind === "refused") {
      setHint(got.reason);
      return;
    }
    setRecording(undefined);
    setHint(undefined);
    const now = keymap.chords(action);
    if (now.length === 1 && now[0] === got.chord) {
      setStatus(`${show(got.chord)} already runs ${labelOf(action)}.`);
      return;
    }
    propose(action, [got.chord]);
  };

  const answer = async (use: boolean) => {
    const asked = prompt;
    setPrompt(undefined);
    if (!asked) return;
    focusKey(asked.action);
    if (!use) {
      setStatus("Nothing changed.");
      return;
    }
    await commit(asked.action, asked.chords, asked.clashes);
  };

  const resetAll = async () => {
    setAsking(false);
    setPrompt(undefined);
    try {
      await update((saved) => withoutPlatform(saved, platform));
      setErrors({});
      setStatus("Keyboard shortcuts reset to defaults.");
    } catch (error) {
      setStatus(`Could not reset Keyboard shortcuts. ${message(error)}`);
    }
  };

  const promptFor = (action: Action) => {
    if (prompt?.action !== action) return null;
    const label = labelOf(action);
    return (
      <fieldset className="tm-kbd-clash" aria-label={`Change the shortcut for ${label}?`}>
        <WarningCircle />
        <div className="tm-kbd-clash-text" role="alert">
          {prompt.clashes.map(({ chord, owner }) => (
            <p key={chord}>
              <kbd>{show(chord)}</kbd> is already used by <strong>{labelOf(owner)}</strong>.
            </p>
          ))}
          {prompt.shellKeys.map((chord) => (
            <p key={chord}>
              <kbd>{show(chord)}</kbd> is a key the shell uses for editing. The terminal will no
              longer receive it.
            </p>
          ))}
        </div>
        <Button
          size="sm"
          ref={promptCancel}
          onKeyDown={(e) => onEscape(e, () => void answer(false))}
          onClick={() => void answer(false)}
        >
          Cancel
        </Button>
        <Button
          size="sm"
          variant="primary"
          onKeyDown={(e) => onEscape(e, () => void answer(false))}
          onClick={() => void answer(true)}
        >
          {prompt.clashes.length > 0 ? "Use here, unassign other" : `Use for ${label}`}
        </Button>
      </fieldset>
    );
  };

  return (
    <div className="tm-set-page">
      <div className="tm-set-head">
        <div>
          <h2>Keyboard shortcuts</h2>
          <p>
            Saved on this device. Showing {platform === "mac" ? "macOS" : "Windows and Linux"} keys.
          </p>
        </div>
        {asking ? (
          <fieldset className="tm-set-confirm" aria-label="Confirm reset">
            <span>Reset Keyboard shortcuts to defaults?</span>
            <Button
              size="sm"
              ref={askCancel}
              onKeyDown={(e) => onEscape(e, () => setAsking(false))}
              onClick={() => setAsking(false)}
            >
              Cancel
            </Button>
            <Button
              size="sm"
              variant="danger"
              onKeyDown={(e) => onEscape(e, () => setAsking(false))}
              onClick={() => void resetAll()}
            >
              Reset
            </Button>
          </fieldset>
        ) : (
          <Button
            size="sm"
            ref={resetButton}
            disabled={changed === 0 && problems.length === 0}
            {...(changed === 0 && problems.length === 0
              ? { reason: "Nothing changed in this group" }
              : {})}
            onClick={() => setAsking(true)}
          >
            Reset group
          </Button>
        )}
      </div>
      <TextInput
        type="search"
        className="tm-kbd-search"
        aria-label="Search shortcuts"
        placeholder="Search shortcuts"
        value={query}
        onChange={(e) => {
          setQuery(e.currentTarget.value);
          // A prompt whose row the filter could hide is dropped, not kept out of sight.
          setPrompt(undefined);
        }}
      />
      <p className="tm-set-desc">
        App keys are handled by Tauminus first. Terminal keys go to the shell in the focused pane
        and cannot be changed.
      </p>
      {problems.length > 0 ? (
        <div className="tm-set-note tm-kbd-problems">
          <p>
            {problems.length === 1
              ? "One saved entry could not be used. Reset group clears it."
              : `${problems.length} saved entries could not be used. Reset group clears them.`}
          </p>
          <ul>
            {problems.map((p, i) => (
              // oxlint-disable-next-line no-array-index-key -- problems have no id and never reorder
              <li key={i}>
                {isAction(p.action) ? labelOf(p.action) : p.action}: {p.binding} ({p.reason})
              </li>
            ))}
          </ul>
        </div>
      ) : null}
      <output className="tm-kbd-status">{status}</output>
      <ul className="tm-kbd-list" aria-label="Shortcuts">
        {rows.map(({ action, label }) => {
          const chords = keymap.chords(action);
          const defaults = defaultsOf(action, platform);
          const isRecording = recording === action;
          // A row with a saved entry that could not be used can be reset too, which removes it.
          const rowChanged = isChanged(keymap, action, platform) || troubled.has(action);
          const shellKeys = chords.filter(isShellKey);
          const error = errors[action];
          return (
            <li key={action} data-clash={prompt?.action === action || undefined}>
              <span className="tm-set-trunc">{label}</span>
              <span className="tm-kbd-to">
                <AppMark /> App
              </span>
              <button
                type="button"
                ref={(el) => {
                  if (el) keys.current.set(action, el);
                  else keys.current.delete(action);
                }}
                className="tm-kbd-key"
                data-recording={isRecording || undefined}
                aria-label={
                  isRecording
                    ? `Recording a shortcut for ${label}. Press the keys, or Escape to cancel.`
                    : `Edit shortcut for ${label}, now ${showAll(chords)}`
                }
                aria-describedby={isRecording ? hintId : undefined}
                onClick={() => {
                  if (!isRecording) startRecording(action);
                }}
                onKeyDown={onKey(action)}
                onBlur={() => {
                  if (isRecording) stopRecording("Recording cancelled.");
                }}
              >
                {isRecording ? (
                  <span>Press keys. Esc cancels</span>
                ) : chords.length > 0 ? (
                  chords.map((chord) => <kbd key={chord}>{show(chord)}</kbd>)
                ) : (
                  <kbd>Unassigned</kbd>
                )}
              </button>
              <IconButton
                size="sm"
                icon={<Undo />}
                label={
                  rowChanged ? `Reset ${label} to ${showAll(defaults)}` : `Reset ${label} shortcut`
                }
                disabled={!rowChanged}
                {...(rowChanged ? {} : { reason: "Already the default" })}
                onClick={() => {
                  setStatus("");
                  setRecording(undefined);
                  propose(action, defaults);
                }}
              />
              {isRecording ? (
                // Mounted with the recorder, so a refusal is read out when it appears.
                <output id={hintId} className="tm-kbd-note">
                  {hint}
                </output>
              ) : null}
              {error ? (
                <p className="tm-kbd-note tm-set-error" role="alert">
                  {error}
                </p>
              ) : null}
              {shellKeys.length > 0 && !isRecording ? (
                <p className="tm-kbd-note tm-set-warn">
                  The terminal no longer receives {showAll(shellKeys)}.
                </p>
              ) : null}
              {promptFor(action)}
            </li>
          );
        })}
        {terminalRows.map(([chord, label]) => (
          <li key={chord} data-terminal>
            <span className="tm-set-trunc">{label}</span>
            <span className="tm-kbd-to" data-terminal>
              <TerminalMark /> Terminal
            </span>
            <span
              className="tm-kbd-fixed"
              aria-label={`${label}, ${show(chord)}, passed to the terminal`}
            >
              <kbd>{show(chord)}</kbd>
            </span>
            <span />
          </li>
        ))}
      </ul>
      {rows.length === 0 && terminalRows.length === 0 ? (
        <p className="tm-set-empty">No shortcut matches “{query.trim()}”.</p>
      ) : null}
    </div>
  );
}

/**
 * Escape on a prompt button answers Cancel and keeps Settings open:
 * design/focus.ts offers Escape to the focused control first and leaves the
 * dialog open when the control calls preventDefault.
 */
function onEscape(e: KeyboardEvent, cancel: () => void) {
  if (e.key !== "Escape") return;
  e.preventDefault();
  cancel();
}
