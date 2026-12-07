// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { Unicode11Addon } from "@xterm/addon-unicode11";
import { Terminal } from "@xterm/xterm";
import { describe, expect, it } from "vitest";

import { ScreenKeys, paintScreen, sameScreen, screenKey } from "./screen-compare.ts";

const COLS = 20;
const ROWS = 4;

/**
 * A screen as herdr-core's `Screen::paint` writes one for a new observer:
 * the fixed reset ending in a clear, the modes, the rows, the cursor, the
 * title, then the mode that ends the paint.
 */
function paint(body: string, modes = ""): string {
  return `\u0018\u001b[!p\u001b[?1004l\u001b[H\u001b[2J${modes}${body}\u001b]2;top\u001b\\\u001b[?9001l`;
}

/** Three rows, the cursor placed last, away from where the text ends. */
const ROWS_DRAWN = "$ top\r\n\u001b[1mload 3\u001b[0m\r\n\u001b[32mok\u001b[0m\u001b[2;1H";

/** The pane's own terminal, after the reset that discarded the cached screen. */
async function shown(...writes: string[]): Promise<Terminal> {
  const term = new Terminal({ cols: COLS, rows: ROWS, scrollback: 100, allowProposedApi: true });
  term.loadAddon(new Unicode11Addon());
  term.unicode.activeVersion = "11";
  for (const data of ["\u001bc\u001b[3J", ...writes]) {
    // oxlint-disable-next-line no-await-in-loop -- each write is parsed in order
    await new Promise<void>((resolve) => term.write(data, resolve));
  }
  return term;
}

async function compare(authority: string, ...writes: string[]): Promise<boolean> {
  const painted = await paintScreen({
    cols: COLS,
    rows: ROWS,
    paint: new TextEncoder().encode(authority),
  });
  const term = await shown(...writes);
  try {
    const same = sameScreen(painted, term);
    // The keys agree with the comparison, case by case, with any seed.
    for (const seed of [0, 1, 0x7fffffff, 0xdeadbeef]) {
      expect(screenKey(painted, seed) === screenKey(term, seed), `seed ${seed}`).toBe(same);
    }
    return same;
  } finally {
    painted.dispose();
    term.dispose();
  }
}

describe("sameScreen", () => {
  it("matches a live screen that got the whole redraw", async () => {
    // What `hc attach` wrote to the pane: its acknowledgement, then the paint
    // with the mode that ends it stripped.
    expect(await compare(paint(ROWS_DRAWN), `\u001b[?1004h${paint(ROWS_DRAWN)}`)).toBe(true);
    // Output above the screen, in the scrollback, is not compared.
    expect(await compare(paint(ROWS_DRAWN), "old\r\n".repeat(10), paint(ROWS_DRAWN))).toBe(true);
  });

  it("tells a partial redraw from the whole one, wherever it was cut", async () => {
    const whole = paint(ROWS_DRAWN);
    // Every cut before the cursor reached its place: a row or an attribute
    // short, or the cursor elsewhere.
    const end = whole.indexOf("\u001b[2;1H") + "\u001b[2;1H".length;
    for (let cut = 0; cut < end; cut += 1) {
      // oxlint-disable-next-line no-await-in-loop -- each cut is its own screen
      expect(await compare(whole, whole.slice(0, cut)), `cut at ${cut}`).toBe(false);
    }
  });

  it("matches an empty screen only to an empty one with the cursor home", async () => {
    const empty = paint("");
    expect(await compare(empty, empty)).toBe(true);
    expect(await compare(empty)).toBe(true);
    expect(await compare(empty, "\u001b[2;1H")).toBe(false);
    expect(await compare(empty, " x")).toBe(false);
    expect(await compare(paint("$ "), "")).toBe(false);
  });

  it("compares colours, attributes, the active screen, the modes and the cursor's visibility", async () => {
    const plain = paint("$ ls");
    expect(await compare(plain, "\u001b[1m$ ls")).toBe(false);
    expect(await compare(plain, "\u001b[31m$ ls")).toBe(false);
    expect(await compare(plain, "\u001b[7m$ ls")).toBe(false);
    expect(await compare(plain, "\u001b[?1049h$ ls")).toBe(false);
    expect(await compare(plain, "\u001b[?2004h$ ls")).toBe(false);
    expect(await compare(plain, "\u001b[?1h$ ls")).toBe(false);
    expect(await compare(plain, "\u001b[?1000h$ ls")).toBe(false);
    expect(await compare(plain, "\u001b[?25l$ ls")).toBe(false);
    expect(await compare(paint("$ ls", "\u001b[?2004h"), "\u001b[?2004h$ ls")).toBe(true);
    expect(await compare(paint("$ ls", "\u001b[?1049h"), "\u001b[?1049h$ ls")).toBe(true);
    // Focus reporting is the client's own: `hc attach` turns it on.
    expect(await compare(plain, "\u001b[?1004h$ ls")).toBe(true);
  });

  it("compares wide characters by their cells", async () => {
    expect(await compare(paint("日本"), "日本")).toBe(true);
    expect(await compare(paint("日本"), "日 ")).toBe(false);
  });

  it("never matches a screen of another size", async () => {
    const painted = await paintScreen({
      cols: COLS + 1,
      rows: ROWS,
      paint: new TextEncoder().encode(paint("")),
    });
    const term = await shown();
    expect(sameScreen(painted, term)).toBe(false);
    expect(screenKey(painted, 7)).not.toBe(screenKey(term, 7));
    painted.dispose();
    term.dispose();
  });
});

describe("screenKey", () => {
  it("changes with the seed, so output cannot know the key of a screen", async () => {
    const term = await shown(ROWS_DRAWN);
    expect(screenKey(term, 1)).toBe(screenKey(term, 1));
    expect(screenKey(term, 1)).not.toBe(screenKey(term, 2));
    term.dispose();
  });
});

describe("ScreenKeys", () => {
  it("keeps the last keys added, a key added twice until both went", () => {
    const keys = new ScreenKeys(3);
    for (const key of ["a", "b", "a", "c"]) keys.add(key);
    // "a" (the first) dropped, its second copy kept.
    expect(["a", "b", "c", "d"].map((key) => keys.has(key))).toEqual([true, true, true, false]);
    keys.add("d");
    expect(keys.has("b")).toBe(false);
    keys.add("e");
    expect(["a", "c", "d", "e"].map((key) => keys.has(key))).toEqual([false, true, true, true]);
  });

  it("holds no more than its limit however many keys come", () => {
    const keys = new ScreenKeys(128);
    for (let n = 0; n < 10_000; n += 1) keys.add(`k${n}`);
    expect(keys.has("k9871")).toBe(false);
    expect(keys.has("k9872")).toBe(true);
    expect(keys.has("k9999")).toBe(true);
  });
});
