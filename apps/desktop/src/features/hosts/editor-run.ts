// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { useRef, useState } from "react";

/**
 * Numbers each editor a view opens. An editor's save or delete keeps the
 * number it started under, and when it resolves after that editor closed,
 * the number differs and the result leaves the current editor alone.
 */
export function useEditorRun() {
  const latest = useRef(0);
  const [run, setRun] = useState(0);
  return {
    /** The number of the editor on screen now, for its callbacks to keep. */
    run,
    /** Starts a new editor run: earlier runs' callbacks stop counting. */
    next() {
      latest.current += 1;
      setRun(latest.current);
    },
    /** Whether `started` is still the editor on screen. */
    current(started: number): boolean {
      return latest.current === started;
    },
  };
}
