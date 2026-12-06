// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import type { CommandError, HostTestView } from "./bindings.ts";
import { FAKE_FINGERPRINT, FAKE_PASSWORD } from "./fake.ts";
import type { HostInput, KeyReplacementSpec, LinkLimitsSpec } from "./hosts.ts";
import { type PromptHandler, SessionCommandError } from "./sessions.ts";

/** The key `changed.test` and `changed-ssh.test` present instead of the saved one. */
export const FAKE_NEW_FINGERPRINT = "SHA256:q3Lw9nXbV0aRk7uZ1fP2yT8cH5mD4sJ6eG0iA9oN3wE";

function fail(code: CommandError["code"], message: string): SessionCommandError {
  return new SessionCommandError({ code, message });
}

/**
 * `host_test` for the fake IPC, by address, as the fake SSH hosts behave:
 * `prompt.test` asks to trust its key, then a password; `kbd.test` a
 * keyboard-interactive code; `auth.test` refuses keys but lets the agent or
 * a vault identity in; `changed.test` presents a changed key Tauminus saved
 * and may replace, `changed-ssh.test` one saved in `~/.ssh`, and
 * `changed-shared.test` one on a `~/.ssh` line other hosts share; `offline.test`
 * times out; `vault.test` needs the vault unlocked; anything else cannot be
 * resolved.
 */
export async function fakeHostTest(
  input: HostInput,
  limits: LinkLimitsSpec | null,
  replace: KeyReplacementSpec | null,
  ask: PromptHandler,
): Promise<HostTestView> {
  const settings = input.settings ?? {};
  if (settings.route?.kind === "proxyCommand" && !input.id) {
    throw fail("invalid_argument", "a ProxyCommand can only come from importing ~/.ssh/config");
  }
  const host = input.address;
  const port = settings.port ?? 22;
  const endpoint = `${settings.user || "me"}@${host}`;
  if (host === "offline.test") {
    throw fail(
      "connect_failed",
      `${host}:${port} did not answer within ${limits?.timeout ?? 15} s`,
    );
  }
  if (host === "vault.test") {
    const { sharedFakeVault } = await import("./fake-vault.ts");
    if (!sharedFakeVault().unlocked()) throw fail("vault_locked", "the vault is locked");
    return { kind: "connected" };
  }
  if (host === "changed.test" || host === "changed-ssh.test" || host === "changed-shared.test") {
    const replaceable = host === "changed.test";
    if (
      replaceable &&
      replace?.host === host &&
      replace.port === port &&
      replace.fingerprint === FAKE_NEW_FINGERPRINT
    ) {
      return { kind: "connected" };
    }
    return {
      kind: "hostKeyChanged",
      host,
      port,
      algorithm: "ssh-ed25519",
      fingerprint: FAKE_NEW_FINGERPRINT,
      savedAlgorithm: "ssh-ed25519",
      savedFingerprint: FAKE_FINGERPRINT,
      recorded: replaceable ? "~/.config/tauminus/known_hosts:1" : "~/.ssh/known_hosts:3",
      replaceable,
      shared: host === "changed-shared.test",
    };
  }
  if (host !== "prompt.test" && host !== "kbd.test" && host !== "auth.test") {
    throw fail("connect_failed", `could not resolve ${host}`);
  }
  const trust = await ask({
    kind: "unknownHostKey",
    host,
    port,
    algorithm: "ssh-ed25519",
    fingerprint: FAKE_FINGERPRINT,
    certificateExpected: false,
  });
  if (trust.kind !== "trustHostKey") {
    throw fail("cancelled", `the host key for ${host}:${port} was not trusted`);
  }
  if (host === "auth.test") {
    const agent = settings.methods?.length === 1 && settings.methods[0] === "agent";
    // As the real sign-in: a vault key is offered only when the methods
    // take a key (`publicKey` or `agent`).
    const keys = settings.methods?.some((m) => m === "publicKey" || m === "agent") ?? true;
    if (agent || (settings.identity && keys)) return { kind: "connected" };
    throw fail("auth_failed", `authentication to ${endpoint} failed after trying public key`);
  }
  if (host === "kbd.test") {
    const answer = await ask({
      kind: "keyboardInteractive",
      endpoint,
      name: "Two-factor",
      instructions: "Enter the code from your app",
      fields: [{ text: "Code: ", echo: true }],
    });
    if (answer.kind !== "responses" || answer.values[0] !== "123456") {
      throw fail(
        "auth_failed",
        `authentication to ${endpoint} failed after trying keyboard-interactive`,
      );
    }
    return { kind: "connected" };
  }
  for (let attempt = 0; attempt < 3; attempt += 1) {
    // oxlint-disable-next-line no-await-in-loop -- each attempt waits for the user's answer
    const answer = await ask({ kind: "password", endpoint });
    if (answer.kind !== "secret") throw fail("cancelled", "cancelled");
    if (answer.value === FAKE_PASSWORD) return { kind: "connected" };
  }
  throw fail("auth_failed", `authentication to ${endpoint} failed after trying password`);
}
