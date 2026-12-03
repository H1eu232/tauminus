// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { useEffect, useState } from "react";

/** How long the size stays after the last resize, in ms. */
export const PANE_SIZE_MS = 900;

/** What the badge needs from a terminal: xterm.js's resize event. */
export interface ResizeSource {
  onResize(listener: (size: { cols: number; rows: number }) => void): { dispose(): void };
}

/**
 * The terminal's grid, "80×24", in the pane's corner while the pane
 * resizes. Each resize restarts the 900 ms; the size the terminal had when
 * the badge mounted is not shown. Unmounting drops the listener and the timer.
 *
 * It is drawn only: a live region would read out every step of a drag, and
 * the separator already gives its value to a screen reader.
 */
export function PaneSize({ terminal }: { terminal: ResizeSource }) {
  const [size, setSize] = useState<{ cols: number; rows: number } | undefined>();
  useEffect(() => {
    let timer: ReturnType<typeof setTimeout> | undefined;
    const listener = terminal.onResize(({ cols, rows }) => {
      setSize({ cols, rows });
      clearTimeout(timer);
      timer = setTimeout(() => setSize(undefined), PANE_SIZE_MS);
    });
    return () => {
      listener.dispose();
      clearTimeout(timer);
    };
  }, [terminal]);
  return (
    <div
      aria-hidden
      data-pane-size
      className="pane-size pointer-events-none absolute right-2 bottom-2 z-20 rounded-[var(--tm-radius-sm)] border border-line bg-surface-3 px-[5px] py-[3px] font-mono text-[length:var(--tm-fs-2xs)] leading-none text-muted"
      data-shown={size !== undefined}
    >
      {size && `${size.cols}×${size.rows}`}
    </div>
  );
}
