// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

// The save state machine of ADR 0041, as pure functions: what the header says
// and whether an automatic save may start. No I/O; the store and the pane call
// these with what they hold, and the backend still decides every save.

import type { PillTone } from "@/design/Pill.tsx";

/** How long after the last change an automatic save starts (ADR 0041). */
export const AUTO_SAVE_DELAY_MS = 900;

/** What the save state depends on. None of it is text. */
export interface SaveFacts {
  /** The file can only be saved to a new path, or not at all. */
  readonly readOnly: boolean;
  /** The text differs from what was opened or last saved. */
  readonly dirty: boolean;
  /** A write is in flight. */
  readonly saving: boolean;
  /** When the host last confirmed a save, in ms since the epoch. */
  readonly savedAt?: number | undefined;
  /** The last save did not go through: an error, a conflict or a gone file. */
  readonly failed: boolean;
}

/** "14:05": the local time of a save. */
function clock(at: number): string {
  return new Date(at).toTimeString().slice(0, 5);
}

/**
 * The header's pill (spec 11-R14): Saved with the time, Saving, Unsaved or
 * Not saved, and Read-only for a file that cannot be written. Saved shows
 * only once the host confirmed a save, or for a file not changed since it opened.
 */
export function savePill(facts: SaveFacts): { readonly tone: PillTone; readonly text: string } {
  if (facts.readOnly) return { tone: "neutral", text: "Read-only" };
  if (facts.saving) return { tone: "busy", text: "Saving" };
  if (facts.failed) return { tone: "err", text: "Not saved" };
  if (facts.dirty) return { tone: "warn", text: "Unsaved" };
  return {
    tone: "ok",
    text: facts.savedAt === undefined ? "Saved" : `Saved ${clock(facts.savedAt)}`,
  };
}

/** Why the editor saves only by hand while auto save is on. */
export const FAILED_SAVE = "Auto save is off until a save by hand succeeds.";

/**
 * Whether automatic saves run for a document (spec 11-R12, 11-R13), and why
 * not when the setting is on: the host's policy (guarded or production), or a
 * save that failed, which keeps auto save off until a manual save succeeds.
 * A read-only file is never saved in place.
 */
export function autoSave(input: {
  /** The `files.autoSave` setting. */
  readonly setting: boolean;
  readonly readOnly: boolean;
  /** Why the host saves by hand, as the host list says; none when it may auto save. */
  readonly hostManual?: string | undefined;
  readonly failed: boolean;
}): { readonly on: boolean; readonly manual?: string } {
  if (!input.setting || input.readOnly) return { on: false };
  if (input.hostManual !== undefined) return { on: false, manual: input.hostManual };
  if (input.failed) return { on: false, manual: FAILED_SAVE };
  return { on: true };
}

/**
 * Why a Save as name cannot be used, or none. The rules and words of the file
 * tree's New file and Rename; the backend checks the name again and refuses a
 * file that exists.
 */
export function saveAsNameError(name: string, current: string): string | undefined {
  if (!name.trim()) return "A name is required.";
  if (
    name === "." ||
    name === ".." ||
    /[\\/<>:"|?*\p{Cc}\u2028\u2029\u202a-\u202e\u2066-\u2069]/u.test(name)
  )
    return "The name contains forbidden characters.";
  if (name === current) return "That is this file's name. Choose a new one.";
  return undefined;
}
