// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { Channel } from "@tauri-apps/api/core";

import {
  type FailedTabView,
  type LegacyConversionView,
  type LegacyImportView,
  type LegacySkipView,
  type LoadedWorkspaceView,
  type PaneLaunchSpec,
  type PaneTreeSpec,
  type ProjectSelectionSpec,
  type SavedTabSpec,
  type SplitDirectionSpec,
  type TransportSpec,
  type UnavailableReasonSpec,
  type WorkspaceSpec,
  commands,
} from "./bindings.ts";
import { SessionCommandError } from "./sessions.ts";

export type {
  FailedTabView,
  LegacyConversionView,
  LegacyImportView,
  LegacySkipView,
  LoadedWorkspaceView,
  PaneLaunchSpec,
  PaneTreeSpec,
  ProjectSelectionSpec,
  SavedTabSpec,
  SplitDirectionSpec,
  TransportSpec,
  UnavailableReasonSpec,
  WorkspaceSpec,
};

/**
 * The current workspace, kept by the backend in `state.db`. The view sends
 * the whole workspace on each change; the backend checks it at once and
 * writes at most twice a second. A failed command throws a
 * `SessionCommandError`.
 */
export interface WorkspacesClient {
  listNamed(): Promise<{ id: string; name: string }[]>;
  saveNamed(name: string, workspace: WorkspaceSpec): Promise<void>;
  loadNamed(id: string): Promise<LoadedWorkspaceView>;
  deleteNamed(id: string): Promise<void>;
  /** The workspace saved last; no tabs when none was saved. */
  load(): Promise<LoadedWorkspaceView>;
  save(workspace: WorkspaceSpec): Promise<void>;
  /**
   * Imports the old saved workspaces from the exact text of their key.
   * Delete the key only when the result says `deleteKey`.
   */
  importLegacy(raw: string): Promise<LegacyImportView>;
  /**
   * Runs `drain` when the window is about to close; it closes once `drain`
   * settles (or after two seconds), after writing what the backend holds.
   */
  onClose(drain: () => Promise<void>): Promise<void>;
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

export const tauriWorkspaces: WorkspacesClient = {
  listNamed: () => unwrap(commands.workspaceNamedList()),
  saveNamed: async (name, workspace) => {
    await unwrap(commands.workspaceNamedSave(name, workspace));
  },
  loadNamed: (id) => unwrap(commands.workspaceNamedLoad(id)),
  deleteNamed: async (id) => {
    await unwrap(commands.workspaceNamedDelete(id));
  },
  load: () => unwrap(commands.workspaceLoad()),
  save: async (workspace) => {
    await unwrap(commands.workspaceSave(workspace));
  },
  importLegacy: (raw) => unwrap(commands.workspaceImportLegacy(raw)),
  async onClose(drain) {
    const closing = new Channel<null>();
    closing.onmessage = () => {
      void drain()
        .catch(() => {})
        .finally(() => {
          commands.workspaceClosed().catch(() => {});
        });
    };
    await commands.workspaceOnClose(closing);
  },
};
