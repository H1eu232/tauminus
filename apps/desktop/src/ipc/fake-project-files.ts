// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { notifyGitRefresh } from "./git-refresh.ts";
import type {
  BaselineView,
  InspectorAction,
  InspectorReadScope,
  InspectorSaveView,
} from "./bindings.ts";
import type { InspectorExpected } from "./inspector.ts";
import type {
  CreateKindSpec,
  FsEntryView,
  FsListingView,
  FsRangeResult,
  FsReadResult,
  FsWriteOptions,
  FsWriteView,
  MetadataReasonSpec,
  ProjectFilesClient,
} from "./project-files.ts";
import { SessionCommandError } from "./sessions.ts";

interface FakeNode {
  kind: "file" | "dir";
  bytes: Uint8Array;
}

const encoder = new TextEncoder();

/**
 * Stands in for SHA-256: FNV-1a over the bytes, as hex. The fake compares
 * contents the way the backend does, by size and digest.
 */
function digest(bytes: Uint8Array): string {
  let hash = 0x81_1c_9d_c5;
  for (const byte of bytes) hash = Math.imul(hash ^ byte, 0x01_00_01_93) >>> 0;
  return `${hash.toString(16).padStart(8, "0")}:${bytes.byteLength}`;
}

/** What a save compares: the fake has no times. */
function identity(node: FakeNode): BaselineView {
  return { size: node.bytes.byteLength, modified: null, sha256: digest(node.bytes) };
}

const MAX_EDIT_BYTES = 10 * 1024 * 1024;
const MAX_READ_BYTES = 100 * 1024 * 1024;
const RANGE_BYTES = 1024 * 1024;

function requireParent(tree: ReadonlyMap<string, FakeNode>, key: string) {
  const parent = key.slice(0, Math.max(0, key.lastIndexOf("/")));
  const dir = tree.get(parent);
  if (!dir) {
    throw new SessionCommandError({
      code: "not_found",
      message: "Parent directory does not exist",
    });
  }
  if (dir.kind !== "dir") {
    throw new SessionCommandError({
      code: "invalid_argument",
      message: "Parent is not a directory",
    });
  }
}

function requireReplaceable(
  existing: FakeNode | undefined,
  kind: FakeNode["kind"],
  replace: boolean,
) {
  if (!existing) return;
  if (existing.kind === "dir" || kind === "dir") {
    throw new SessionCommandError({
      code: "invalid_argument",
      message: "Cannot replace or merge a directory",
    });
  }
  if (!replace) {
    throw new SessionCommandError({
      code: "already_exists",
      message: "Destination already exists",
    });
  }
}

function metadataReason(name: string, node: FakeNode): MetadataReasonSpec | null {
  if (node.kind !== "file") return "notRegularFile";
  if (
    /^(?:id_(?:rsa|dsa|ecdsa(?:_sk)?|ed25519(?:_sk)?)|identity)$/i.test(name) ||
    /\.(?:key|ppk|p12|pfx)$/i.test(name)
  )
    return "privateKey";
  const { bytes } = node;
  if (bytes.length > MAX_READ_BYTES) return "tooLarge";
  const utf16le = bytes[0] === 0xff && bytes[1] === 0xfe;
  const utf16be = bytes[0] === 0xfe && bytes[1] === 0xff;
  const decoder = new TextDecoder(utf16le ? "utf-16le" : utf16be ? "utf-16be" : "utf-8");
  const first = decoder
    .decode(bytes.subarray(0, 512))
    .split(/[\r\n]/)
    .map((line) => line.trim())
    .find((line) => line !== "" && !line.startsWith("#"));
  if (
    first &&
    (/^-----BEGIN .*PRIVATE KEY/.test(first) ||
      first.startsWith("PuTTY-User-Key-File-") ||
      first.startsWith("AGE-SECRET-KEY-"))
  ) {
    return "privateKey";
  }
  const sniff = bytes.length > MAX_EDIT_BYTES ? bytes.subarray(0, 8192) : bytes;
  return !utf16le && !utf16be && sniff.includes(0) ? "binary" : null;
}

function rejectContent(reason: MetadataReasonSpec): never {
  const code =
    reason === "tooLarge"
      ? "limit_reached"
      : reason === "notRegularFile"
        ? "invalid_argument"
        : "not_allowed";
  throw new SessionCommandError({ code, message: `Cannot read project file: ${reason}` });
}

function normalize(path: string): string {
  const parts = path.split("/").filter((p) => p.length > 0 && p !== ".");
  if (parts.includes("..")) {
    throw new SessionCommandError({
      code: "invalid_argument",
      message: "path escapes project root",
    });
  }
  return parts.join("/");
}

function entryView(path: string, node: FakeNode): FsEntryView {
  const name = path.split("/").pop() ?? path;
  return {
    rawName: name,
    name,
    kind: node.kind,
    size: node.bytes.byteLength,
    modified: null,
    mode: node.kind === "dir" ? 0o755 : 0o644,
    uid: null,
    gid: null,
    owner: null,
    group: null,
    sizeClass:
      node.kind === "dir"
        ? null
        : node.bytes.length > MAX_READ_BYTES
          ? "metadataOnly"
          : node.bytes.length > MAX_EDIT_BYTES
            ? "readOnlyRange"
            : "editable",
  };
}

/** In-memory fake for Vitest and Playwright tests. */
export class FakeProjectFilesClient implements ProjectFilesClient {
  private readonly trees = new Map<string, Map<string, FakeNode>>();

  constructor(files: readonly { project: string; name: string; bytes: readonly number[] }[] = []) {
    for (const file of files) {
      this.tree(file.project).set(normalize(file.name), {
        kind: "file",
        bytes: Uint8Array.from(file.bytes),
      });
    }
  }

  private tree(projectId: string): Map<string, FakeNode> {
    let t = this.trees.get(projectId);
    if (!t) {
      t = new Map<string, FakeNode>([["", { kind: "dir", bytes: new Uint8Array() }]]);
      this.trees.set(projectId, t);
    }
    return t;
  }

  async list(projectId: string, path: string): Promise<FsListingView> {
    const dir = normalize(path);
    const t = this.tree(projectId);
    const prefix = dir === "" ? "" : `${dir}/`;
    const entries: FsEntryView[] = [];
    for (const [k, node] of t) {
      if (k === "" || !k.startsWith(prefix)) continue;
      const rest = k.slice(prefix.length);
      if (rest.length > 0 && !rest.includes("/")) {
        entries.push(entryView(k, node));
      }
    }
    entries.sort((a, b) => {
      if ((a.kind === "dir") !== (b.kind === "dir")) return a.kind === "dir" ? -1 : 1;
      return a.name.toLowerCase().localeCompare(b.name.toLowerCase());
    });
    return { path: dir === "" ? "/" : `/${dir}`, entries };
  }

  async stat(projectId: string, path: string): Promise<FsEntryView> {
    const key = normalize(path);
    const node = this.tree(projectId).get(key);
    if (!node) throw new SessionCommandError({ code: "not_found", message: `not found: ${path}` });
    return entryView(key, node);
  }

  async read(projectId: string, path: string, encoding?: string): Promise<FsReadResult> {
    const key = normalize(path);
    const node = this.tree(projectId).get(key);
    if (!node) throw new SessionCommandError({ code: "not_found", message: `not found: ${path}` });
    const entry = entryView(key, node);
    const reason = metadataReason(entry.rawName, node);
    if (
      reason === "binary" &&
      [0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a].every((byte, i) => node.bytes[i] === byte)
    ) {
      return {
        kind: "image",
        entry,
        mime: "image/png",
        bytes: node.bytes.slice(),
        byteLength: node.bytes.length,
      };
    }
    if (reason) return { kind: "metadataOnly", entry, reason };
    if (entry.sizeClass === "readOnlyRange") {
      return {
        kind: "readOnlyRange",
        encoding: "utf-8",
        encodingProvisional: true,
        bom: "none",
        entry,
        rangeSize: RANGE_BYTES,
      };
    }
    return {
      kind: "text",
      entry,
      bytes: new Uint8Array(node.bytes),
      encoding: encoding ?? "UTF-8",
      bom: false,
      lineEnding: "lf",
      mixedLineEndings: false,
      sha256: digest(node.bytes),
      byteLength: node.bytes.byteLength,
    };
  }

  async readRange(
    projectId: string,
    path: string,
    offset: number,
    length: number,
  ): Promise<FsRangeResult> {
    const key = normalize(path);
    const node = this.tree(projectId).get(key);
    if (!node) throw new SessionCommandError({ code: "not_found", message: `not found: ${path}` });
    const entry = entryView(key, node);
    const reason = metadataReason(entry.rawName, node);
    if (reason) rejectContent(reason);
    if (
      !Number.isSafeInteger(offset) ||
      offset < 0 ||
      !Number.isSafeInteger(length) ||
      length < 0
    ) {
      throw new SessionCommandError({ code: "invalid_argument", message: "Invalid file range" });
    }
    const slice = node.bytes.slice(offset, offset + Math.min(length, RANGE_BYTES));
    return {
      entry,
      offset,
      length: slice.byteLength,
      bom: "none",
      eof: offset + slice.byteLength >= node.bytes.byteLength,
      bytes: slice,
    };
  }

  async write(
    projectId: string,
    path: string,
    text: string,
    options?: FsWriteOptions,
  ): Promise<FsWriteView> {
    const key = normalize(path);
    const t = this.tree(projectId);
    requireParent(t, key);
    const existing = t.get(key);
    requireReplaceable(existing, "file", options?.replace ?? true);
    if (existing) {
      const reason = metadataReason(entryView(key, existing).rawName, existing);
      if (reason) rejectContent(reason);
      if (existing.bytes.length > MAX_EDIT_BYTES) rejectContent("tooLarge");
    }
    const bytes = encoder.encode(text);
    const node: FakeNode = { kind: "file", bytes };
    t.set(key, node);
    notifyGitRefresh(projectId, "editorSaved");
    return { entry: entryView(key, node), sha256: digest(bytes), bytesWritten: bytes.byteLength };
  }

  /**
   * The editor's save, as `inspector_write` answers it: against a baseline,
   * a different file is a conflict and a missing one is gone; Recreate
   * (`missing`) finds a conflict in any file there; with no expectation it
   * never replaces a file (Save as).
   */
  async save(
    projectId: string,
    path: string,
    text: string,
    expected: InspectorExpected | null,
  ): Promise<InspectorSaveView> {
    const key = normalize(path);
    const t = this.tree(projectId);
    requireParent(t, key);
    const existing = t.get(key);
    if (expected?.kind === "baseline") {
      if (!existing) return { kind: "gone" };
      const observed = identity(existing);
      if (observed.size !== expected.size || observed.sha256 !== expected.sha256) {
        return { kind: "conflict", observed };
      }
    } else if (existing && existing.kind === "file" && expected?.kind === "missing") {
      return { kind: "conflict", observed: identity(existing) };
    }
    const saved = await this.write(projectId, path, text, {
      replace: expected?.kind === "baseline",
    });
    return { kind: "saved", ...saved };
  }

  async create(projectId: string, path: string, kind: CreateKindSpec): Promise<FsEntryView> {
    const key = normalize(path);
    const t = this.tree(projectId);
    requireParent(t, key);
    if (t.has(key)) {
      throw new SessionCommandError({ code: "already_exists", message: `already exists: ${path}` });
    }
    const node: FakeNode = { kind, bytes: new Uint8Array() };
    t.set(key, node);
    return entryView(key, node);
  }

  async rename(
    projectId: string,
    from: string,
    to: string,
    replace: boolean,
  ): Promise<FsEntryView> {
    const src = normalize(from);
    const dst = normalize(to);
    const t = this.tree(projectId);
    const node = t.get(src);
    if (!node) throw new SessionCommandError({ code: "not_found", message: `not found: ${from}` });
    requireParent(t, dst);
    requireReplaceable(t.get(dst), node.kind, replace);
    const prefix = `${src}/`;
    if (src === "" || dst.startsWith(prefix)) {
      throw new SessionCommandError({
        code: "invalid_argument",
        message: "Cannot move a directory into itself",
      });
    }
    if (node.kind === "dir") {
      const children = new Map<string, FakeNode>();
      for (const [path, child] of t) {
        if (path.startsWith(prefix)) {
          children.set(path, child);
        }
      }
      for (const [path, child] of children) {
        t.delete(path);
        t.set(`${dst}/${path.slice(prefix.length)}`, child);
      }
    }
    t.delete(src);
    t.set(dst, node);
    return entryView(dst, node);
  }

  async mutate(
    project: string,
    _scope: InspectorReadScope,
    action: InspectorAction,
  ): Promise<number> {
    if (action.kind === "create") {
      await this.create(project, action.path, action.entry);
      return 0;
    }
    if (!action.replace && this.tree(project).has(normalize(action.to))) {
      throw new SessionCommandError({
        code: "already_exists",
        message: "Destination already exists.",
      });
    }
    if (action.kind === "rename") {
      await this.rename(project, action.from, action.to, action.replace);
      return 0;
    }
    const source = await this.stat(project, action.from);
    if (source.kind !== "dir") {
      await this.copy(project, action.from, action.to, action.replace);
      return 1;
    }
    if (action.to === action.from || action.to.startsWith(action.from + "/"))
      throw new Error("Cannot copy into the source.");
    if (this.tree(project).has(normalize(action.to))) {
      throw new SessionCommandError({
        code: "invalid_argument",
        message: "Cannot replace a directory or merge into an existing directory.",
      });
    }
    await this.create(project, action.to, "dir");
    let count = 0;
    for (const child of (await this.list(project, action.from)).entries) {
      // oxlint-disable-next-line no-await-in-loop -- mirror ordered native traversal and partial failures.
      count += await this.mutate(project, _scope, {
        kind: "copy",
        from: action.from + "/" + child.rawName,
        to: action.to + "/" + child.rawName,
        replace: false,
      });
    }
    return count;
  }

  async copy(projectId: string, from: string, to: string, replace: boolean): Promise<FsEntryView> {
    const src = normalize(from);
    const dst = normalize(to);
    const t = this.tree(projectId);
    const node = t.get(src);
    if (!node) throw new SessionCommandError({ code: "not_found", message: `not found: ${from}` });
    requireParent(t, dst);
    if (node.kind === "dir" || src === dst) {
      throw new SessionCommandError({ code: "invalid_argument", message: "Invalid copy source" });
    }
    requireReplaceable(t.get(dst), node.kind, replace);
    const copied: FakeNode = { kind: node.kind, bytes: new Uint8Array(node.bytes) };
    t.set(dst, copied);
    return entryView(dst, copied);
  }
}
