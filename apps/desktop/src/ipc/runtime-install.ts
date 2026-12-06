// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { Channel } from "@tauri-apps/api/core";

import {
  type CommandError,
  type InstallEvent,
  type InstallPlanView,
  type InstallStatusView,
  type InterruptedView,
  type PlanReply,
  type RefusalView,
  type RunReply,
  commands,
} from "./bindings.ts";
import { SessionCommandError } from "./sessions.ts";

export type {
  InstallEvent,
  InstallPlanView,
  InstallStatusView,
  InterruptedView,
  PlanReply,
  RefusalView,
  RunReply,
};

/** What a person can ask to install. Herdr Core is refused with its reason. */
export type InstallRuntime = "tmux" | "herdr-core";

/**
 * Installing a runtime on a host (ADR 0043). Every call starts from a click and names the host;
 * the commands, the account and the name to type come from the backend, never from here.
 */
export interface InstallClient {
  /** Reads the host and offers one plan. Changes nothing on the host. */
  plan(
    hostId: string | null,
    runtime: InstallRuntime,
    operation?: "install" | "update",
  ): Promise<PlanReply>;
  /** Runs the confirmed plan. `onEvent` streams the steps and the sanitized log. */
  run(
    hostId: string | null,
    planId: string,
    typedName: string | null,
    onEvent: (event: InstallEvent) => void,
  ): Promise<RunReply>;
  status(hostId: string | null): Promise<InstallStatusView>;
  /** Withdraws only the displayed, unclaimed approval. */
  postpone(hostId: string | null, planId: string): Promise<void>;
  cancel(hostId: string | null): Promise<void>;
  /** Looks again at a held install now: a host whose installer is gone is released. */
  recheck(hostId: string | null): Promise<InstallStatusView>;
  dismiss(hostId: string | null): Promise<void>;
}

async function unwrap<T>(
  result: Promise<{ status: "ok"; data: T } | { status: "error"; error: CommandError }>,
): Promise<T> {
  const settled = await result;
  if (settled.status === "error") throw new SessionCommandError(settled.error);
  return settled.data;
}

export function tauriInstalls(): InstallClient {
  return {
    plan: (hostId, runtime, operation) =>
      unwrap(
        operation === "update"
          ? commands.runtimeUpdatePlan(hostId, runtime)
          : commands.runtimeInstallPlan(hostId, runtime),
      ),
    run(hostId, planId, typedName, onEvent) {
      const channel = new Channel<InstallEvent>();
      channel.onmessage = onEvent;
      return unwrap(commands.runtimeInstall(hostId, planId, typedName, channel));
    },
    status: (hostId) => unwrap(commands.runtimeInstallStatus(hostId)),
    postpone: (hostId, planId) =>
      unwrap(commands.runtimeInstallPostpone(hostId, planId)).then(() => undefined),
    cancel: (hostId) => unwrap(commands.runtimeInstallCancel(hostId)).then(() => undefined),
    recheck: (hostId) => unwrap(commands.runtimeInstallRecheck(hostId)),
    dismiss: (hostId) => unwrap(commands.runtimeInstallDismiss(hostId)).then(() => undefined),
  };
}
