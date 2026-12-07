// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { Channel } from "@tauri-apps/api/core";

import {
  type CloudAsk,
  type CloudPreview,
  type CloudResult,
  type GroupInput,
  type EncodingSpec,
  type ProtocolSpec,
  type EnvSpec,
  type GroupView,
  type GuardClass,
  type GuardFinding,
  type GuardSpec,
  type GuardVerdict,
  type HostInput,
  type ForwardEditSpec,
  type HostLoginView,
  type HostMoveResult,
  type HostMoveTarget,
  type HostTestView,
  type HostView,
  type HostsView,
  type ImportKind,
  type ImportResult,
  type ImportSettlement,
  type KeyReplacementSpec,
  type LinkLimitsSpec,
  type LoginIdentityView,
  type SettingsSpec,
  type SshConfigHost,
  type SshConfigImported,
  type SshConfigPreview,
  type SshConfigState,
  commands,
} from "./bindings.ts";
import { type PromptHandler, SessionCommandError, promptChannel } from "./sessions.ts";

export type {
  CloudAsk,
  CloudPreview,
  CloudResult,
  EncodingSpec,
  ProtocolSpec,
  EnvSpec,
  GroupInput,
  GroupView,
  GuardClass,
  GuardFinding,
  GuardSpec,
  GuardVerdict,
  HostInput,
  HostMoveResult,
  HostMoveTarget,
  HostLoginView,
  LoginIdentityView,
  HostTestView,
  HostView,
  HostsView,
  ImportKind,
  ImportResult,
  KeyReplacementSpec,
  LinkLimitsSpec,
  SettingsSpec,
  SshConfigHost,
  SshConfigImported,
  SshConfigPreview,
  SshConfigState,
};

/** Saved hosts. Every change returns the whole list. */
export interface HostsClient {
  list(): Promise<HostsView>;
  saveHost(host: HostInput): Promise<HostsView>;
  editForward(id: string, edit: ForwardEditSpec): Promise<HostsView>;
  setFavourite(id: string, favourite: boolean): Promise<HostsView>;
  /**
   * Signs in to `host` once, as it would be saved, and closes the
   * connection; nothing is saved (spec 4.1-R5). Questions go to `ask`. A
   * changed host key comes back as a result; `replace` names the key the
   * user chose to replace it with.
   */
  test(
    host: HostInput,
    limits: LinkLimitsSpec | null,
    replace: KeyReplacementSpec | null,
    ask: PromptHandler,
  ): Promise<HostTestView>;
  /**
   * Who `host` signs in as, resolved as it would be saved: its user, port
   * and the vault identity that applies, without connecting. Nothing is
   * saved.
   */
  login(host: HostInput): Promise<HostLoginView>;
  duplicateHost(id: string): Promise<HostsView>;
  deleteHost(id: string): Promise<HostsView>;
  moveHost(
    id: string,
    target: HostMoveTarget,
    fallback?: readonly string[],
  ): Promise<HostMoveResult>;
  saveGroup(group: GroupInput): Promise<HostsView>;
  deleteGroup(id: string): Promise<HostsView>;
  /** How many hosts `~/.ssh/config` names. */
  configAliases(): Promise<number>;
  /**
   * Reads `~/.ssh/config` and says what importing each alias would do;
   * nothing is saved.
   */
  sshConfigPreview(): Promise<SshConfigPreview>;
  /**
   * Imports the aliases at `chosen`, positions in the preview `token`
   * showed; one a saved host now repeats is skipped and reported.
   */
  importSshConfig(
    token: number,
    chosen: readonly number[],
    onFinalizing?: () => void,
  ): Promise<SshConfigImported>;
  /**
   * Hosts from another client: from the file or folder the user picks in
   * the system's dialog, or PuTTY's own sessions. `null` when nothing was
   * picked.
   */
  importFrom(kind: ImportKind): Promise<ImportResult | null>;
  /**
   * Lists a cloud account through its provider's CLI and shows what an
   * import would do; nothing is saved.
   */
  cloudPreview(ask: CloudAsk): Promise<CloudPreview>;
  /** Imports what the preview with `token` showed. */
  cloudImport(token: number): Promise<CloudResult>;
  /**
   * Checks the readings of a command line about to run on a saved host
   * against its prod guard. `incomplete` comes from the first.
   */
  checkCommand(hostId: string, lines: string[]): Promise<GuardVerdict>;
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

export const tauriHosts: HostsClient = {
  list: () => unwrap(commands.hostsList()),
  saveHost: (host) => unwrap(commands.hostSave(host)),
  editForward: (id, edit) => unwrap(commands.hostEditForward(id, edit)),
  setFavourite: (id, favourite) => unwrap(commands.hostSetFavourite(id, favourite)),
  test: (host, limits, replace, ask) =>
    unwrap(commands.hostTest(host, limits, replace, promptChannel(ask))),
  login: (host) => unwrap(commands.hostLogin(host)),
  duplicateHost: (id) => unwrap(commands.hostDuplicate(id)),
  deleteHost: (id) => unwrap(commands.hostDelete(id)),
  moveHost: (id, target, fallback) =>
    unwrap(commands.hostMove(id, target, fallback ? [...fallback] : null)),
  saveGroup: (group) => unwrap(commands.groupSave(group)),
  deleteGroup: (id) => unwrap(commands.groupDelete(id)),
  configAliases: () => unwrap(commands.sshConfigAliases()),
  sshConfigPreview: () => unwrap(commands.sshConfigPreview()),
  importSshConfig: async (token, chosen, onFinalizing) => {
    const channel = new Channel<ImportSettlement>();
    // Completion can arrive on the channel before the initial IPC response.
    const settlement = new Promise<ImportSettlement>((resolve) => {
      channel.onmessage = resolve;
    });
    const immediate = await unwrap(
      commands.hostsImportSshConfigChosen(token, [...chosen], channel),
    );
    if (immediate) return immediate;
    onFinalizing?.();
    const outcome = await settlement;
    if (outcome.kind === "failed") throw new Error(outcome.error.message);
    return outcome.done;
  },
  importFrom: (kind) => unwrap(commands.hostsImportFrom(kind)),
  cloudPreview: (ask) => unwrap(commands.cloudPreview(ask)),
  cloudImport: (token) => unwrap(commands.cloudImport(token)),
  checkCommand: (hostId, lines) => unwrap(commands.guardCheck(hostId, lines)),
};
