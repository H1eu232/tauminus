// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { commands } from "./bindings.ts";
import { SessionCommandError } from "./sessions.ts";

/**
 * The projects used last on this device, kept by the backend in
 * `state.db` (ADR 0042). Ids only, newest first, at most 50; Home is never
 * listed. A failed command throws a `SessionCommandError`.
 */
export interface RecentsClient {
  projects(): Promise<string[]>;
  /** Puts a project first. Home is ignored. */
  noteProject(project: string): Promise<void>;
  forgetProject(project: string): Promise<void>;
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

export const tauriRecents: RecentsClient = {
  projects: () => unwrap(commands.recentProjects()),
  noteProject: async (project) => {
    await unwrap(commands.recentProjectNote(project));
  },
  forgetProject: async (project) => {
    await unwrap(commands.recentProjectForget(project));
  },
};
