// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { useSyncExternalStore } from "react";

import type { Keymap } from "@/features/keymap/keymap.ts";

import type { AppShell } from "./shell.ts";

/**
 * The key bindings in effect, read so the view renders again when Settings
 * changes one. A label read from `shell.keymap` during render would be cached
 * by the compiler and keep showing the old key.
 */
export function useKeymap(shell: Pick<AppShell, "subscribe" | "getState">): Keymap {
  return useSyncExternalStore(shell.subscribe, () => shell.getState().keymap);
}
