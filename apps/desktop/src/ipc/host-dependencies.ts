// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import {
  commands,
  type CommandError,
  type HostDependenciesView,
  type HostDependencyView,
} from "./bindings.ts";
import { SessionCommandError } from "./sessions.ts";

export type { HostDependencyView };
export interface HostDependenciesClient {
  get(host: string | null): Promise<HostDependenciesView>;
  check(host: string | null): Promise<HostDependenciesView>;
}

async function inventory(
  job: Promise<
    { status: "ok"; data: HostDependenciesView } | { status: "error"; error: CommandError }
  >,
): Promise<HostDependenciesView> {
  const result = await job;
  if (result.status === "error") throw new SessionCommandError(result.error);
  return result.data;
}

export const tauriHostDependencies: HostDependenciesClient = {
  get: (host) => inventory(commands.hostDependenciesGet(host)),
  check: (host) => inventory(commands.hostDependenciesCheck(host)),
};
