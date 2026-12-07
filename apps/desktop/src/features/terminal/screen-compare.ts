// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { Unicode11Addon } from "@xterm/addon-unicode11";
import { Terminal as Headless } from "@xterm/headless";

import type { HerdrScreen } from "@/ipc/index.ts";
import { hardenParser } from "./repeat-guard.ts";

/**
 * A terminal as far as the comparison reads it: `@xterm/xterm`'s and
 * `@xterm/headless`'s both are one.
 */
export interface ComparedScreen {
  readonly cols: number;
  readonly rows: number;
  readonly buffer: { readonly active: ComparedBuffer };
  readonly modes: ComparedModes;
}

interface ComparedBuffer {
  readonly type: "normal" | "alternate";
  readonly cursorX: number;
  readonly cursorY: number;
  readonly baseY: number;
  getLine(y: number): { getCell(x: number): ComparedCell | undefined } | undefined;
}

interface ComparedCell {
  getChars(): string;
  getWidth(): number;
  getFgColorMode(): number;
  getFgColor(): number;
  getBgColorMode(): number;
  getBgColor(): number;
  isBold(): number;
  isItalic(): number;
  isDim(): number;
  isUnderline(): number;
  isBlink(): number;
  isInverse(): number;
  isInvisible(): number;
  isStrikethrough(): number;
  isOverline(): number;
}

interface ComparedModes {
  readonly applicationCursorKeysMode: boolean;
  readonly applicationKeypadMode: boolean;
  readonly bracketedPasteMode: boolean;
  readonly insertMode: boolean;
  readonly mouseTrackingMode: string;
  readonly originMode: boolean;
  readonly reverseWraparoundMode: boolean;
  readonly wraparoundMode: boolean;
}

/**
 * The modes compared. Focus reporting is left out: `hc attach` turns it on
 * for itself whatever the program asked. Synchronized output is a state of
 * the stream, never of the screen.
 */
const MODES = [
  "applicationCursorKeysMode",
  "applicationKeypadMode",
  "bracketedPasteMode",
  "insertMode",
  "mouseTrackingMode",
  "originMode",
  "reverseWraparoundMode",
  "wraparoundMode",
] as const satisfies readonly (keyof ComparedModes)[];

/**
 * Parses `screen`'s paint into a terminal of its size, with the parser the
 * pane's own terminal has: the same emulator and the same Unicode widths.
 * The caller disposes it. O(paint).
 */
export function paintScreen(screen: HerdrScreen): Promise<Headless> {
  const term = new Headless({
    cols: screen.cols,
    rows: screen.rows,
    scrollback: 0,
    allowProposedApi: true,
  });
  term.loadAddon(new Unicode11Addon());
  term.unicode.activeVersion = "11";
  hardenParser(term);
  return new Promise((resolve) => term.write(screen.paint, () => resolve(term)));
}

/**
 * Whether `shown` shows what `painted` does: the same size and active
 * buffer, every cell of the visible screen (its characters, width, colours
 * and attributes), the cursor, the modes that change what keys send, and
 * whether the cursor is hidden where the emulator says. Scrollback is not
 * compared: the paint holds none. An empty cell and a space are the same.
 * O(cols × rows).
 */
export function sameScreen(painted: ComparedScreen, shown: ComparedScreen): boolean {
  if (painted.cols !== shown.cols || painted.rows !== shown.rows) return false;
  const a = painted.buffer.active;
  const b = shown.buffer.active;
  if (a.type !== b.type || a.cursorX !== b.cursorX || a.cursorY !== b.cursorY) return false;
  if (MODES.some((mode) => painted.modes[mode] !== shown.modes[mode])) return false;
  if (cursorHidden(painted) !== cursorHidden(shown)) return false;
  for (let y = 0; y < painted.rows; y += 1) {
    const lineA = a.getLine(a.baseY + y);
    const lineB = b.getLine(b.baseY + y);
    if (!lineA || !lineB) return false;
    for (let x = 0; x < painted.cols; x += 1) {
      const cellA = lineA.getCell(x);
      const cellB = lineB.getCell(x);
      if (!cellA || !cellB || !sameCell(cellA, cellB)) return false;
    }
  }
  return true;
}

function sameCell(a: ComparedCell, b: ComparedCell): boolean {
  return (
    (a.getChars() || " ") === (b.getChars() || " ") &&
    a.getWidth() === b.getWidth() &&
    a.getFgColorMode() === b.getFgColorMode() &&
    a.getFgColor() === b.getFgColor() &&
    a.getBgColorMode() === b.getBgColorMode() &&
    a.getBgColor() === b.getBgColor() &&
    a.isBold() === b.isBold() &&
    a.isItalic() === b.isItalic() &&
    a.isDim() === b.isDim() &&
    a.isUnderline() === b.isUnderline() &&
    a.isBlink() === b.isBlink() &&
    a.isInverse() === b.isInverse() &&
    a.isInvisible() === b.isInvisible() &&
    a.isStrikethrough() === b.isStrikethrough() &&
    a.isOverline() === b.isOverline()
  );
}

/**
 * Whether the emulator hides the cursor (DECTCEM), read from its core: the
 * public API has no such field. `undefined` on both sides when the core
 * does not have it, which compares equal.
 */
function cursorHidden(term: ComparedScreen): boolean | undefined {
  const core: unknown = Reflect.get(term, "_core");
  if (typeof core !== "object" || core === null) return undefined;
  const service: unknown = Reflect.get(core, "coreService");
  if (typeof service !== "object" || service === null) return undefined;
  const hidden: unknown = Reflect.get(service, "isCursorHidden");
  return typeof hidden === "boolean" ? hidden : undefined;
}
