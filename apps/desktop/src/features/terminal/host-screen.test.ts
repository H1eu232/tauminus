// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { describe, expect, it } from "vitest";

import { type HostScreen, showsHostScreen } from "./host-screen.ts";

/** A pane's screen of `rows` rows, the first ones holding `lines`. */
function pane(lines: string[], rows = 5) {
  const all = [...lines, ...Array.from({ length: rows - lines.length }, () => "")];
  return (row: number, start?: number, end?: number) => (all[row] ?? "").slice(start ?? 0, end);
}

const tmux = (rows: string[], at: Partial<HostScreen> = {}): HostScreen => ({
  rows,
  left: 0,
  top: 0,
  width: 0,
  fromEnd: false,
  ...at,
});

const herdr = (rows: string[]): HostScreen => ({ rows, left: 0, top: 0, width: 0, fromEnd: true });

describe("showsHostScreen", () => {
  it("matches tmux's rows cell for cell where its client draws them", () => {
    expect(showsHostScreen(pane(["$ ls", "a b"]), 5, tmux(["$ ls", "a b", "", "", ""]))).toBe(true);
    // A row the pane has not drawn yet, or drew differently.
    expect(showsHostScreen(pane(["$ ls"]), 5, tmux(["$ ls", "a b"]))).toBe(false);
    expect(showsHostScreen(pane(["$ ls", "a c"]), 5, tmux(["$ ls", "a b"]))).toBe(false);
    // Below a status line, right of another pane: only the pane's cells count.
    const split = pane(["[0] bash", "left |right", "left |"]);
    expect(showsHostScreen(split, 5, tmux(["right", ""], { left: 6, top: 1, width: 5 }))).toBe(
      true,
    );
    // Rows past the screen, or none at all, match nothing.
    expect(showsHostScreen(pane([]), 2, tmux(["", "", ""]))).toBe(false);
    expect(showsHostScreen(pane([]), 2, tmux([]))).toBe(false);
  });

  it("matches a blank tmux pane only with a blank screen", () => {
    expect(showsHostScreen(pane([]), 5, tmux(["", "", "", "", ""]))).toBe(true);
    expect(showsHostScreen(pane(["$"]), 5, tmux(["", "", "", "", ""]))).toBe(false);
  });

  it("matches Herdr's text at the end of what the pane drew", () => {
    // History above the screen's prompt: only the last lines are the screen's.
    expect(showsHostScreen(pane(["herdr>"]), 5, herdr(["older", "herdr>"]))).toBe(true);
    expect(showsHostScreen(pane(["$ ls", "a b", "$"]), 5, herdr(["x", "$ ls", "a b", "$"]))).toBe(
      true,
    );
    // Not drawn yet, or partly: the pane's last row is not the text's.
    expect(showsHostScreen(pane([]), 5, herdr(["older", "herdr>"]))).toBe(false);
    expect(showsHostScreen(pane(["$ ls"]), 5, herdr(["$ ls", "a b", "$"]))).toBe(false);
    // More drawn than the text holds.
    expect(showsHostScreen(pane(["a", "b"]), 5, herdr(["b"]))).toBe(false);
    // An empty text is a blank screen with no history: only a blank pane.
    expect(showsHostScreen(pane([]), 5, herdr([]))).toBe(true);
    expect(showsHostScreen(pane(["$"]), 5, herdr([]))).toBe(false);
  });
});
