// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import {
  commands,
  type BaselineView,
  type BranchSnapshot,
  type InspectorAction,
  type InspectorReadScope,
  type SearchPageView,
  type SearchVersion,
  type InspectorSaveView,
} from "./bindings.ts";
export type {
  BaselineView,
  BranchSnapshot,
  InspectorReadScope,
  InspectorSaveView,
} from "./bindings.ts";
export type RangeVersion = Omit<SearchVersion, "encoding">;
import {
  createByteCollector,
  rawWrite,
  type FsReadResult,
  type FsRangeResult,
  type FsListingView,
  type LineEndingSpec,
} from "./project-files.ts";
import { SessionCommandError } from "./sessions.ts";

export interface Change {
  readonly path: string;
  readonly status: string;
}
/**
 * What a save expects at its path (ADR 0041): a file that still matches a
 * baseline, or nothing, for Recreate.
 */
export type InspectorExpected =
  | ({ readonly kind: "baseline" } & BaselineView)
  | { readonly kind: "missing" };

/** How a save encodes text, as the file was read, and what the backend checks first. */
export interface InspectorWriteOptions {
  readonly encoding: string | null;
  readonly bom: boolean;
  readonly lineEnding: LineEndingSpec | null;
  /** An automatic save, which the host's policy may refuse. */
  readonly auto: boolean;
  /** What the file must still be. Null for Save as, which never replaces a file. */
  readonly expected: InspectorExpected | null;
}

export interface InspectorClient {
  mutate(
    this: void,
    project: string,
    scope: InspectorReadScope,
    action: InspectorAction,
  ): Promise<number>;
  context(this: void, project: string): Promise<string>;
  list(this: void, project: string, path: string): Promise<FsListingView>;
  read(this: void, project: string, path: string, scope: InspectorReadScope): Promise<FsReadResult>;
  readRange(
    this: void,
    project: string,
    path: string,
    offset: number,
    length: number,
    scope: InspectorReadScope,
  ): Promise<FsRangeResult>;
  preparePager?(project: string, scope: InspectorReadScope): Promise<string | null>;
  download?(project: string, path: string, scope: InspectorReadScope): Promise<number | null>;
  searchRange?(
    project: string,
    path: string,
    offset: number,
    query: string,
    scope: InspectorReadScope,
    encoding: string,
    version: RangeVersion,
  ): Promise<SearchPageView>;
  /**
   * Saves text in the scope the file was read in; refused once that scope
   * changed. A file that differs from `expected`, or is gone, is an answer.
   */
  write(
    this: void,
    project: string,
    scope: InspectorReadScope,
    path: string,
    text: string,
    options: InspectorWriteOptions,
  ): Promise<InspectorSaveView>;
  status(
    this: void,
    project: string,
  ): Promise<{
    readonly changes: readonly Change[];
    readonly branch: string | null;
    readonly skipped: number;
  }>;
  diff(this: void, project: string, path: string, staged: boolean): Promise<Uint8Array>;
  branches(this: void, project: string, root: string, context: string): Promise<BranchSnapshot>;
  saveBranches(
    this: void,
    project: string,
    paths: readonly string[],
    root: string,
    context: string,
  ): Promise<void>;
  linkTarget(
    this: void,
    project: string,
    path: string,
  ): Promise<{ readonly path: string; readonly directory: boolean }>;
  reveal(this: void, project: string, path: string): Promise<void>;
}

async function unwrap<T>(
  call: Promise<
    | { status: "ok"; data: T }
    | { status: "error"; error: ConstructorParameters<typeof SessionCommandError>[0] }
  >,
): Promise<T> {
  const out = await call;
  if (out.status === "error") throw new SessionCommandError(out.error);
  return out.data;
}

export const tauriInspector: InspectorClient = {
  preparePager: (project, scope) => unwrap(commands.inspectorPreparePager(project, scope)),
  mutate: (project, scope, action) => unwrap(commands.inspectorMutate(project, scope, action)),
  context: (project) => unwrap(commands.inspectorContext(project)),
  list: (project, path) => unwrap(commands.fsList(project, path, true)),
  read: async (project, path, scope) => {
    const collector = createByteCollector();
    try {
      const meta = await unwrap(commands.inspectorRead(project, scope, path, collector.channel));
      return meta.kind === "text" || meta.kind === "image"
        ? { ...meta, bytes: await collector.collect(meta.byteLength) }
        : meta;
    } finally {
      collector.dispose();
    }
  },
  readRange: async (project, path, offset, length, scope) => {
    const collector = createByteCollector();
    try {
      const meta = await unwrap(
        commands.inspectorReadRange(project, scope, path, { offset, length }, collector.channel),
      );
      return { ...meta, bytes: await collector.collect(meta.length) };
    } finally {
      collector.dispose();
    }
  },
  download: (project, path, scope) => unwrap(commands.inspectorDownload(project, scope, path)),
  searchRange: (project, path, offset, query, scope, encoding, version) =>
    unwrap(
      commands.inspectorSearchRange(project, scope, path, offset, query, { ...version, encoding }),
    ),
  write: (project, scope, path, text, options) =>
    rawWrite<InspectorSaveView>(
      "inspector_write",
      { projectId: project, scope, path, ...options },
      text,
    ),
  status: (project) => unwrap(commands.inspectorGitStatus(project)),
  diff: async (project, path, staged) => {
    const collector = createByteCollector();
    try {
      const length = await unwrap(
        commands.inspectorGitDiff(project, path, staged, collector.channel),
      );
      return await collector.collect(length);
    } finally {
      collector.dispose();
    }
  },
  branches: (project, root, context) =>
    unwrap(commands.inspectorBranchesGet(project, root, context)),
  saveBranches: async (project, paths, root, context) => {
    await unwrap(commands.inspectorBranchesSet(project, [...paths], root, context));
  },
  linkTarget: (project, path) => unwrap(commands.inspectorLinkTarget(project, path)),
  reveal: async (project, path) => {
    await unwrap(commands.inspectorReveal(project, path));
  },
};
