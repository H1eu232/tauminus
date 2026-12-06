// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { notifyGitRefresh } from "./git-refresh.ts";
import { Channel, invoke } from "@tauri-apps/api/core";

import {
  type CommandError,
  type CreateKindSpec,
  type ErrorCode,
  type FsEntryView,
  type FsListingView,
  type FsRangeView,
  type FsReadView,
  type FsWriteView,
  type LineEndingSpec,
  type MetadataReasonSpec,
  type SizeClassSpec,
  commands,
} from "./bindings.ts";
import { SessionCommandError } from "./sessions.ts";

export type {
  CreateKindSpec,
  FsEntryView,
  FsListingView,
  FsRangeView,
  FsReadView,
  FsWriteView,
  LineEndingSpec,
  MetadataReasonSpec,
  SizeClassSpec,
};

export type FsReadResult =
  | (Extract<FsReadView, { kind: "text" | "image" }> & { readonly bytes: Uint8Array })
  | Extract<FsReadView, { kind: "readOnlyRange" }>
  | Extract<FsReadView, { kind: "metadataOnly" }>;

export interface FsRangeResult extends FsRangeView {
  readonly bytes: Uint8Array;
}

export interface FsWriteOptions {
  readonly encoding?: string;
  readonly bom?: boolean;
  readonly lineEnding?: LineEndingSpec;
  readonly replace?: boolean;
}

/** Project-scoped file operations over local FS or SFTP (issue #174). */
export interface ProjectFilesClient {
  list(projectId: string, path: string): Promise<FsListingView>;
  stat(projectId: string, path: string): Promise<FsEntryView>;
  read(projectId: string, path: string, encoding?: string): Promise<FsReadResult>;
  readRange(
    projectId: string,
    path: string,
    offset: number,
    length: number,
  ): Promise<FsRangeResult>;
  write(
    projectId: string,
    path: string,
    text: string,
    options?: FsWriteOptions,
  ): Promise<FsWriteView>;
  create(projectId: string, path: string, kind: CreateKindSpec): Promise<FsEntryView>;
  rename(projectId: string, from: string, to: string, replace: boolean): Promise<FsEntryView>;
  copy(projectId: string, from: string, to: string, replace: boolean): Promise<FsEntryView>;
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

function concatChunks(chunks: readonly Uint8Array[]): Uint8Array {
  let total = 0;
  for (const chunk of chunks) total += chunk.byteLength;
  const out = new Uint8Array(total);
  let offset = 0;
  for (const chunk of chunks) {
    out.set(chunk, offset);
    offset += chunk.byteLength;
  }
  return out;
}

const ERROR_CODES: ReadonlySet<string> = new Set<ErrorCode>([
  "invalid_argument",
  "not_found",
  "not_a_repository",
  "limit_reached",
  "launch_failed",
  "connect_failed",
  "host_key_changed",
  "host_key_revoked",
  "auth_failed",
  "secret_unavailable",
  "cancelled",
  "protocol_error",
  "store_failed",
  "vault_locked",
  "wrong_password",
  "unavailable",
  "unsupported",
  "not_allowed",
  "needs_review",
  "busy",
  "port_in_use",
  "bind_denied",
  "server_refused",
  "needs_confirmation",
  "unsupported_platform",
  "already_exists",
  "cannot_replace",
  "timed_out",
  "stale",
  "internal",
]);

function isErrorCode(value: string): value is ErrorCode {
  return ERROR_CODES.has(value);
}

function isCommandError(error: unknown): error is CommandError {
  if (typeof error !== "object" || error === null) return false;
  const code: unknown = Reflect.get(error, "code");
  const message: unknown = Reflect.get(error, "message");
  return typeof code === "string" && isErrorCode(code) && typeof message === "string";
}

export function asciiJsonHeader(value: unknown): string {
  // HTTP headers must be ASCII; escape non-ASCII characters as JSON `\uXXXX`
  // so Unicode file paths survive header transport and decode natively in serde_json.
  return JSON.stringify(value).replaceAll(/[^\x20-\x7E]/g, (ch) => {
    const code = ch.charCodeAt(0).toString(16).padStart(4, "0");
    return `\\u${code}`;
  });
}

const BYTE_COLLECTION_TIMEOUT_MS = 30_000;

export function createByteCollector(): {
  channel: Channel<ArrayBuffer>;
  collect(expectedBytes: number | null): Promise<Uint8Array>;
  dispose(): void;
} {
  const chunks: Uint8Array[] = [];
  let received = 0;
  let onProgress: (() => void) | undefined;
  const channel = new Channel<ArrayBuffer>((buffer) => {
    if (buffer.byteLength === 0) return;
    chunks.push(new Uint8Array(buffer));
    received += buffer.byteLength;
    onProgress?.();
  });
  function dispose() {
    channel.onmessage = () => {};
    onProgress = undefined;
    chunks.length = 0;
  }

  return {
    channel,
    dispose,
    async collect(expectedBytes) {
      let timer: ReturnType<typeof setTimeout> | undefined;
      try {
        if (expectedBytes === null || !Number.isSafeInteger(expectedBytes) || expectedBytes < 0) {
          throw new Error("Invalid project file byte count");
        }
        if (received < expectedBytes) {
          await new Promise<void>((resolve, reject) => {
            function armTimeout() {
              clearTimeout(timer);
              timer = setTimeout(
                () => reject(new Error("Project file byte channel timed out")),
                BYTE_COLLECTION_TIMEOUT_MS,
              );
            }
            onProgress = () => {
              if (received > expectedBytes) {
                reject(new Error("Project file byte channel overrun"));
              } else if (received === expectedBytes) {
                resolve();
              } else {
                armTimeout();
              }
            };
            armTimeout();
          });
        }
        if (received > expectedBytes) {
          throw new Error("Project file byte channel overrun");
        }
        return concatChunks(chunks);
      } finally {
        clearTimeout(timer);
        dispose();
      }
    },
  };
}

const textEncoder = new TextEncoder();

/**
 * Sends text as a raw request body with its metadata in the
 * `x-tauminus-fs-write` header: `fs_write`'s form, which `inspector_write`
 * shares.
 */
export async function rawWrite<T = FsWriteView>(
  command: "fs_write" | "inspector_write",
  meta: { projectId: string } & Record<string, unknown>,
  text: string,
): Promise<T> {
  try {
    const written = await invoke<T>(command, textEncoder.encode(text), {
      headers: { "x-tauminus-fs-write": asciiJsonHeader(meta) },
    });
    notifyGitRefresh(meta.projectId, "editorSaved");
    return written;
  } catch (error) {
    if (isCommandError(error)) {
      throw new SessionCommandError(error);
    }
    throw error;
  }
}

export const tauriProjectFiles: ProjectFilesClient = {
  list: (projectId, path) => unwrap(commands.fsList(projectId, path, null)),
  stat: (projectId, path) => unwrap(commands.fsStat(projectId, path, null)),
  read: async (projectId, path, encoding) => {
    const collector = createByteCollector();
    try {
      const meta = await unwrap(
        commands.fsRead(projectId, path, encoding ?? null, collector.channel, null),
      );
      if (meta.kind === "text" || meta.kind === "image") {
        const bytes = await collector.collect(meta.byteLength);
        return { ...meta, bytes };
      }
      return meta;
    } finally {
      collector.dispose();
    }
  },
  readRange: async (projectId, path, offset, length) => {
    const collector = createByteCollector();
    try {
      const meta = await unwrap(
        commands.fsReadRange(projectId, path, offset, length, collector.channel, null),
      );
      const bytes = await collector.collect(meta.length);
      return { ...meta, bytes };
    } finally {
      collector.dispose();
    }
  },
  write: (projectId, path, text, options) =>
    rawWrite(
      "fs_write",
      {
        projectId,
        path,
        encoding: options?.encoding ?? null,
        bom: options?.bom ?? false,
        lineEnding: options?.lineEnding ?? null,
        replace: options?.replace ?? true,
      },
      text,
    ),
  create: (projectId, path, kind) => unwrap(commands.fsCreate(projectId, path, kind)),
  rename: (projectId, from, to, replace) => unwrap(commands.fsRename(projectId, from, to, replace)),
  copy: (projectId, from, to, replace) => unwrap(commands.fsCopy(projectId, from, to, replace)),
};
