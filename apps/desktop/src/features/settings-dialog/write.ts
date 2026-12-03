// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { SETTLE_TOTAL_MS } from "@/app/settings-storage.ts";
import { SessionCommandError, type SettingView, type SettingsClient } from "@/ipc/index.ts";

/** Wait before asking again when the `settled` call itself failed. */
const RETRY_MS = 2000;

/** The store answered Busy: it may still commit the change it was given. */
export function isBusy(error: unknown): boolean {
  return error instanceof SessionCommandError && error.code === "busy";
}

/** A conditional write found a value other than the one read: nothing was saved. */
export function isStale(error: unknown): boolean {
  return error instanceof SessionCommandError && error.code === "stale";
}

/**
 * After a Busy answer: asks the backend's completion signal while a change is
 * pending (the same wait `SettingsStorage` uses, bounded by `SETTLE_TOTAL_MS`),
 * then reads the scope, so the caller sees what was committed and nothing
 * else. O(1) calls in the common case.
 */
export async function settleThenRead(
  client: SettingsClient,
  host: string | undefined,
): Promise<SettingView[]> {
  const started = Date.now();
  /* oxlint-disable no-await-in-loop */
  while (Date.now() - started < SETTLE_TOTAL_MS) {
    try {
      const answer = await client.settled();
      if (!answer.pending) break;
    } catch (error) {
      console.warn("could not wait for the settings store", error);
      await new Promise((resolve) => setTimeout(resolve, RETRY_MS));
    }
  }
  /* oxlint-enable no-await-in-loop */
  return client.list(host);
}

/**
 * Runs `op`, and when the store answers Busy waits for the change to settle
 * and returns the scope's list as it then is.
 */
export async function runSettled(
  client: SettingsClient,
  host: string | undefined,
  op: () => Promise<SettingView[]>,
): Promise<SettingView[]> {
  try {
    return await op();
  } catch (error) {
    if (!isBusy(error)) throw error;
    return settleThenRead(client, host);
  }
}
