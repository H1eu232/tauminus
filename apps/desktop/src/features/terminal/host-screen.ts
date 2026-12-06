// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

/**
 * What a session's runtime holds on its screen, read on the host apart from
 * the attach's own stream (`runtime_screen`), and whether a pane shows it.
 */
export interface HostScreen {
  /** The rows, top to bottom, right-trimmed. */
  readonly rows: readonly string[];
  /** The first column and row the client draws them at. */
  readonly left: number;
  readonly top: number;
  /** How many columns of a row are the session's; `0`: the whole width. */
  readonly width: number;
  /**
   * The rows are the last lines of the session's history and screen, its
   * blank rows at the end left out (Herdr): they end at the screen's last row
   * that holds anything, and where they start on it is not given.
   */
  readonly fromEnd: boolean;
}

/**
 * Whether the pane's screen shows what the host read: `rowText(row, start,
 * end)` is the text of screen row `row` from column `start` up to `end` (the
 * row's end when it is absent), and `rows` how many rows the screen has.
 *
 * tmux gives the active pane's rows and where its client draws them: each
 * must be there, cell for cell up to the trailing blanks. What the client
 * draws around them (status lines, borders, other panes) is not compared.
 *
 * Herdr gives text that ends at the screen's last row that holds anything,
 * with history above it in place of the screen's top when the screen's
 * bottom is blank. The pane's rows up to its own last row that holds
 * anything must be that text's last lines, all of them. An empty pane
 * matches only an empty text: a blank screen with history above it cannot
 * be told from a screen not drawn yet, and stays locked.
 *
 * O(rows × columns).
 */
export function showsHostScreen(
  rowText: (row: number, start?: number, end?: number) => string,
  rows: number,
  host: HostScreen,
): boolean {
  if (!host.fromEnd) {
    if (host.rows.length === 0 || host.top + host.rows.length > rows) return false;
    const end = host.width > 0 ? host.left + host.width : undefined;
    return host.rows.every(
      (expected, index) =>
        rowText(host.top + index, host.left, end).trimEnd() === expected.trimEnd(),
    );
  }
  const shown: string[] = [];
  for (let row = 0; row < rows; row += 1) shown.push(rowText(row).trimEnd());
  let drawn = shown.length;
  while (drawn > 0 && shown[drawn - 1] === "") drawn -= 1;
  const text = host.rows.map((row) => row.trimEnd());
  if (drawn === 0) return text.length === 0;
  if (drawn > text.length) return false;
  const tail = text.slice(text.length - drawn);
  return tail.every((expected, index) => shown[index] === expected);
}
