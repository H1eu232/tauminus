// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import {
  type OpenBranchesSpec,
  type SidebarFormSpec,
  type SidebarSpec,
  type TreeNodeSpec,
  commands,
} from "./bindings.ts";
import { SessionCommandError } from "./sessions.ts";

export type { OpenBranchesSpec, SidebarFormSpec, SidebarSpec, TreeNodeSpec };

/** Most nodes `flipped` may hold, as the backend checks. */
export const MAX_FLIPPED = 512;

/**
 * The device layout, kept by the backend in `state.db` (ADR 0042): which
 * branches of the sidebar tree are open on this device, and the sidebar's
 * form and width. A failed command throws a `SessionCommandError`.
 */
export interface LayoutClient {
  /** Hosts open and tab lists closed when nothing was saved. */
  openBranches(): Promise<OpenBranchesSpec>;
  saveOpenBranches(branches: OpenBranchesSpec): Promise<void>;
  /** The saved form and width, the width clamped; null when none was saved. */
  sidebar(): Promise<SidebarSpec | null>;
  /** Saves the form and the width; the backend clamps the width. */
  saveSidebar(sidebar: SidebarSpec): Promise<void>;
}

type Result<T> = Promise<
  | { status: "ok"; data: T }
  | { status: "error"; error: { code: SessionCommandError["code"]; message: string } }
>;

async function unwrap<T>(result: Result<T>): Promise<T> {
  const outcome = await result;
  if (outcome.status === "error") throw new SessionCommandError(outcome.error);
  return outcome.data;
}

export const tauriLayout: LayoutClient = {
  openBranches: () => unwrap(commands.layoutOpenBranches()),
  saveOpenBranches: async (branches) => {
    await unwrap(commands.layoutSaveOpenBranches(branches));
  },
  sidebar: () => unwrap(commands.layoutSidebar()),
  saveSidebar: async (sidebar) => {
    await unwrap(commands.layoutSaveSidebar(sidebar));
  },
};
