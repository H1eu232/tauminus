// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { Channel } from "@tauri-apps/api/core";

import {
  type ChangeSpec,
  type DroppedFiles,
  type EntryView,
  type Listing,
  type ResumeSpec,
  type SftpHandle,
  type TransferView,
  commands,
} from "./bindings.ts";
import { type PromptHandler, SessionCommandError, promptChannel } from "./sessions.ts";

export type { ChangeSpec, DroppedFiles, EntryView, Listing, ResumeSpec, SftpHandle, TransferView };

/** A finished transfer the view handled, as the revision of it that was applied. */
export interface TransferAck {
  readonly id: number;
  readonly revision: number;
}

/** Files on saved hosts and on this machine, and the transfers between them. */
export interface FilesClient {
  open(host: string, onPrompt: PromptHandler): Promise<SftpHandle>;
  close(id: number): Promise<void>;
  list(id: number, path: string): Promise<Listing>;
  change(id: number, change: ChangeSpec): Promise<void>;
  localList(path: string): Promise<Listing>;
  localHome(): Promise<string>;
  download(id: number, remote: string, into: string, overwrite: boolean): Promise<number>;
  upload(id: number, local: string, into: string, overwrite: boolean): Promise<number>;
  /**
   * Queues a copy of `path` on the host of session `from` into `into` on
   * the host of session `to`. The bytes stream through this machine and
   * touch no file on it.
   */
  copy(from: number, path: string, to: number, into: string, overwrite: boolean): Promise<number>;
  transfers(): Promise<TransferView[]>;
  /** Stops a transfer for good and removes its part files; false once it ended. */
  cancel(transfer: number): Promise<boolean>;
  /** Cancels each transfer of a group; how many were still cancellable. */
  cancelGroup(transfers: readonly number[]): Promise<number>;
  /** Keeps the part file and frees the slot, or holds a waiting transfer back. */
  pause(transfer: number): Promise<void>;
  /** Puts a paused transfer back in the queue at its old place. */
  resume(transfer: number): Promise<void>;
  /** Queues a failed transfer again; it resumes or starts over as the plan says. */
  retry(transfer: number): Promise<void>;
  /** Removes the finished rows from the list. No file is touched. */
  clearHistory(): Promise<number>;
  /**
   * Says the view handled the outcome of these finished transfers, each as
   * the revision of it that the view applied, so the history setting may drop
   * them. Until then a finished row stays listed: a view that closes before
   * it handles a read leaves the outcome for the next one. A row still being
   * cleaned, one that changed since the revision, and an unknown or
   * unfinished id are ignored.
   */
  ackTransfers(acks: readonly TransferAck[]): Promise<void>;
  /** Calls `onDrop` with each later drop of files on the window. */
  onDrop(onDrop: (files: DroppedFiles) => void): Promise<void>;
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

export const tauriFiles: FilesClient = {
  open: (host, onPrompt) => {
    const prompts = promptChannel(onPrompt);
    return unwrap(commands.sftpOpen(host, prompts));
  },
  close: (id) => commands.sftpClose(id).then(() => {}),
  list: (id, path) => unwrap(commands.sftpList(id, path)),
  change: (id, change) => unwrap(commands.sftpChange(id, change)).then(() => {}),
  localList: (path) => unwrap(commands.localList(path)),
  localHome: () => unwrap(commands.localHome()),
  download: (id, remote, into, overwrite) =>
    unwrap(commands.transferDownload(id, remote, into, overwrite)),
  upload: (id, local, into, overwrite) =>
    unwrap(commands.transferUpload(id, local, into, overwrite)),
  copy: (from, path, to, into, overwrite) =>
    unwrap(commands.transferCopy(from, path, to, into, overwrite)),
  transfers: () => commands.transfersStatus(),
  cancel: (transfer) => commands.transferCancel(transfer),
  cancelGroup: (transfers) => commands.transferCancelGroup([...transfers]),
  pause: (transfer) => unwrap(commands.transferPause(transfer)).then(() => {}),
  resume: (transfer) => unwrap(commands.transferResume(transfer)).then(() => {}),
  retry: (transfer) => unwrap(commands.transferRetry(transfer)).then(() => {}),
  clearHistory: () => commands.transfersClearHistory(),
  ackTransfers: (acks) => commands.transfersAck(acks.map((a) => ({ ...a }))),
  onDrop: (onDrop) => {
    const drops = new Channel<DroppedFiles>();
    drops.onmessage = onDrop;
    return commands.fileDrops(drops).then(() => {});
  },
};
