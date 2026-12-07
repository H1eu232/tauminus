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

/**
 * A 64-bit key of what `sameScreen` compares in `screen`: two screens it
 * calls the same have the same key. `seed` is the pane's own random
 * number, so output cannot aim at a collision with keys it never sees.
 * Two screens that differ share a key with a chance near 2^-64.
 * O(cols × rows).
 */
export function screenKey(screen: ComparedScreen, seed: number): string {
  let h1 = 0x9e3779b9 ^ seed;
  let h2 = 0x85ebca6b ^ Math.imul(seed, 0x27d4eb2f);
  const mix = (n: number) => {
    h1 = Math.imul(h1 ^ n, 0x9e3779b1);
    h1 = (h1 << 13) | (h1 >>> 19);
    h2 = Math.imul(h2 ^ n, 0x85ebca77);
    h2 = (h2 << 17) | (h2 >>> 15);
  };
  const text = (value: string) => {
    for (let i = 0; i < value.length; i += 1) mix(value.charCodeAt(i));
    // The end of the text, so "ab" "c" and "a" "bc" differ.
    mix(0x110000);
  };
  const buffer = screen.buffer.active;
  mix(screen.cols);
  mix(screen.rows);
  mix(buffer.type === "normal" ? 0 : 1);
  mix(buffer.cursorX);
  mix(buffer.cursorY);
  for (const mode of MODES) {
    const value = screen.modes[mode];
    if (typeof value === "string") text(value);
    else mix(value ? 1 : 0);
  }
  const hidden = cursorHidden(screen);
  mix(hidden === undefined ? 2 : Number(hidden));
  for (let y = 0; y < screen.rows; y += 1) {
    const line = buffer.getLine(buffer.baseY + y);
    for (let x = 0; x < screen.cols; x += 1) {
      const cell = line?.getCell(x);
      if (!cell) {
        mix(0x110001);
        continue;
      }
      text(cell.getChars() || " ");
      mix(cell.getWidth());
      mix(cell.getFgColorMode());
      mix(cell.getFgColor());
      mix(cell.getBgColorMode());
      mix(cell.getBgColor());
      mix(
        Number(cell.isBold() !== 0) |
          (Number(cell.isItalic() !== 0) << 1) |
          (Number(cell.isDim() !== 0) << 2) |
          (Number(cell.isUnderline() !== 0) << 3) |
          (Number(cell.isBlink() !== 0) << 4) |
          (Number(cell.isInverse() !== 0) << 5) |
          (Number(cell.isInvisible() !== 0) << 6) |
          (Number(cell.isStrikethrough() !== 0) << 7) |
          (Number(cell.isOverline() !== 0) << 8),
      );
    }
  }
  h1 = Math.imul(h1 ^ (h1 >>> 16), 0x85ebca6b) ^ Math.imul(h2 ^ (h2 >>> 13), 0xc2b2ae35);
  h2 = Math.imul(h2 ^ (h2 >>> 16), 0x85ebca6b) ^ Math.imul(h1 ^ (h1 >>> 13), 0xc2b2ae35);
  return `${(h1 >>> 0).toString(16)}:${(h2 >>> 0).toString(16)}`;
}

/**
 * The last `limit` screen keys added, oldest dropped first. `add` and `has`
 * are O(1); it holds O(limit) keys.
 */
export class ScreenKeys {
  readonly #limit: number;
  readonly #order: string[] = [];
  #oldest = 0;
  /** How many times each key is in `#order`: a screen may come back. */
  readonly #count = new Map<string, number>();

  constructor(limit: number) {
    this.#limit = limit;
  }

  add(key: string): void {
    if (this.#order.length < this.#limit) {
      this.#order.push(key);
    } else {
      const dropped = this.#order[this.#oldest]!;
      const left = (this.#count.get(dropped) ?? 1) - 1;
      if (left) this.#count.set(dropped, left);
      else this.#count.delete(dropped);
      this.#order[this.#oldest] = key;
      this.#oldest = (this.#oldest + 1) % this.#limit;
    }
    this.#count.set(key, (this.#count.get(key) ?? 0) + 1);
  }

  has(key: string): boolean {
    return this.#count.has(key);
  }
}
