// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

// The open documents, outside React (ADR 0041). Each project has at most one,
// shown over its work area. The text, its undo history and the view live in
// CodeMirror objects this store keeps privately; the snapshot React reads
// holds the file's identity, the dirty flag and the save state, never text.

// Type imports only: CodeMirror itself arrives with the editor chunk.
import type { EditorState, StateEffect, Text } from "@codemirror/state";
import type { EditorView } from "@codemirror/view";

import type {
  BaselineView,
  InspectorClient,
  InspectorExpected,
  InspectorReadScope,
  InspectorSaveView,
  RangeVersion,
} from "@/ipc/inspector.ts";
import type { FsEntryView, LineEndingSpec, MetadataReasonSpec } from "@/ipc/project-files.ts";
import { SessionCommandError } from "@/ipc/sessions.ts";

// The editor chunk's shape; its code arrives with `import()` below.
import type * as Chunk from "./codemirror.ts";
import { type Indent, type Language, PLAIN, detectIndent, languageOf } from "./languages.ts";
import { AUTO_SAVE_DELAY_MS, autoSave, saveAsNameError } from "./save-state.ts";

type Editor = typeof Chunk;

/** What the editor reads and saves with: the Inspector's scoped commands. */
export type EditorFiles = Pick<InspectorClient, "read" | "readRange" | "searchRange" | "write">;

/** A file to open over a project's work area. */
export interface OpenRequest {
  readonly projectId: string;
  readonly projectName: string;
  /** Where the project lives: "This computer" or the saved host's name. */
  readonly host: string;
  /** The saved host's id; null on This computer. */
  readonly hostId: string | null;
  /** The scope the Inspector reads in; a save is refused once it changed. */
  readonly scope: InspectorReadScope;
  readonly files: EditorFiles;
  readonly download?: () => Promise<void>;
  readonly openInTerminal?: () => void | Promise<void>;
  readonly path: string;
}

export type DocBody =
  | { readonly kind: "loading" }
  | { readonly kind: "image"; readonly blob: Blob }
  | {
      readonly kind: "text";
      /** Why the text cannot be edited; absent when it can. */
      readonly readOnly?: string;
      readonly rangeSize?: number;
      readonly rangeOffset?: number;
      readonly rangeVersion?: RangeVersion;
      readonly encodingProvisional?: boolean;
      readonly displayedFrom?: number;
      readonly displayedTo?: number;
      readonly indent: Indent;
      /** Absent for a large file shown in part, whose bytes are not decoded by the backend. */
      readonly encoding?: string;
      readonly bom: boolean;
      readonly lineEnding?: LineEndingSpec;
      readonly mixed: boolean;
    }
  /** Nothing to show as text: a binary or private key file, or a read that failed. */
  | {
      readonly kind: "none";
      readonly reason: string;
      readonly entry?: FsEntryView;
      readonly metadata?: MetadataReasonSpec;
    };

/** One open document as React sees it. */
export interface EditorDoc {
  readonly projectId: string;
  readonly projectName: string;
  readonly host: string;
  readonly path: string;
  readonly language: Language;
  readonly body: DocBody;
  /** The text differs from what was opened or last saved. */
  readonly dirty: boolean;
  readonly saving: boolean;
  /** When the host last confirmed a save of this document, in ms since the epoch. */
  readonly savedAt?: number;
  /** Why the last save failed. A save that succeeds clears it. */
  readonly error?: string | undefined;
  /**
   * The file changed on the host since it was opened or last saved: what it
   * holds now. Reload, Compare and Overwrite answer it; a save clears it.
   */
  readonly conflict?: BaselineView | undefined;
  /** The file is gone from the host: Recreate or Save as. */
  readonly gone?: boolean;
  /** The Save as field is open. */
  readonly saveAsDraft?: { readonly name?: string; readonly error?: string } | undefined;
  /** The conflict dialog is open; Keep editing closes it and leaves the conflict. */
  readonly resolving?: boolean;
  /** The file as the host holds it now, beside the text, while Compare shows. */
  readonly comparing?: boolean;
  /** What Compare shows of the host's file, once read. Overwrite approves only that. */
  readonly compared?: BaselineView | undefined;
  /** Counts the reads Compare makes again when a newer conflict replaces what it showed. */
  readonly compareRound?: number;
  /**
   * A save failed (an error, a conflict or a gone file): auto save stays off
   * until a manual save succeeds. Reload and Keep editing leave it so.
   */
  readonly paused?: boolean;
  /** Automatic saves run: the setting is on and nothing below keeps them off. */
  readonly autoSave?: boolean;
  /** Why the file saves only by hand while the setting is on: the host, or a failed save. */
  readonly manual?: string | undefined;
  /** Why the file shows as plain text: its language package did not load. */
  readonly plainBecause?: string | undefined;
  /** Counts opens, so a view never shows another open's state. */
  readonly generation: number;
}

/** How the project's Inspector answers the editor's Reveal in tree and View diff. */
export interface Navigator {
  readonly reveal: (path: string) => void;
  readonly diff: (path: string) => void;
  /** Files with a tracked change whose diff the Inspector can show. */
  readonly changed: ReadonlySet<string>;
}

export interface EditorSnapshot {
  /** The open document of each project, by project id. */
  readonly docs: ReadonlyMap<string, EditorDoc>;
  /**
   * Unsaved text is about to go: the document's project, and the path that
   * would open in its place, or none when the editor would close.
   */
  readonly asking?: { readonly projectId: string; readonly next?: string } | undefined;
  readonly navigators: ReadonlyMap<string, Navigator>;
}

/** What the unsaved question's answer did. */
export type Answer = "kept" | "closed" | "replaced";

/** The first range of a file over 10 MiB, which opens read-only. */
const RANGE_BYTES = 1024 * 1024;

/** Advance only when the cut is inside a valid scalar. Malformed source bytes remain visible. */
function scalarBoundary(bytes: Uint8Array, cut: number, encoding: string, base: number): number {
  if (cut <= 0 || cut >= bytes.length) return cut;
  if (encoding === "windows-1252") return cut;
  if (encoding !== "utf-8") {
    const aligned = Math.min(bytes.length, cut + ((base + cut) % 2));
    if (aligned < 2 || aligned + 1 >= bytes.length) return aligned;
    const view = new DataView(bytes.buffer, bytes.byteOffset, bytes.byteLength);
    const prev = view.getUint16(aligned - 2, encoding === "utf-16le");
    const next = view.getUint16(aligned, encoding === "utf-16le");
    return prev >= 0xd800 && prev <= 0xdbff && next >= 0xdc00 && next <= 0xdfff
      ? aligned + 2
      : aligned;
  }
  if ((bytes[cut]! & 0xc0) !== 0x80) return cut;
  let start = cut - 1;
  while (start > 0 && cut - start <= 3 && (bytes[start]! & 0xc0) === 0x80) start--;
  const lead = bytes[start]!;
  const width =
    lead >= 0xc2 && lead <= 0xdf
      ? 2
      : lead >= 0xe0 && lead <= 0xef
        ? 3
        : lead >= 0xf0 && lead <= 0xf4
          ? 4
          : 0;
  if (start + width <= cut || start + width > bytes.length) return cut;
  try {
    new TextDecoder("utf-8", { fatal: true }).decode(bytes.subarray(start, start + width));
    return start + width;
  } catch {
    return cut;
  }
}

async function readWindow(
  request: OpenRequest,
  offset: number,
  version: RangeVersion,
  encoding: string,
) {
  const read = async (start: number, length: number) => {
    const range = await request.files.readRange(
      request.projectId,
      request.path,
      start,
      length,
      request.scope,
    );
    if (
      range.entry.size !== version.size ||
      range.entry.modified !== version.modified ||
      range.bom !== version.bom ||
      range.offset !== start ||
      range.bytes.length !== length
    )
      throw new Error("The file changed. Reopen it to continue reading.");
    return range.bytes;
  };
  const end = Math.min(version.size, offset + RANGE_BYTES);
  const main = await read(offset, end - offset);
  const wide = encoding.startsWith("utf-16");
  const utf8 = encoding === "utf-8";
  const left = wide || (utf8 && ((main[0] ?? 0) & 0xc0) === 0x80);
  const right = wide || (utf8 && (main.at(-1) ?? 0) >= 0x80);
  const base = left ? Math.max(0, offset - 4) : offset;
  const stop = right ? Math.min(version.size, end + 4) : end;
  if (base === offset && stop === end) return { bytes: main, base, offset, end };
  const bytes = new Uint8Array(stop - base);
  bytes.set(main, offset - base);
  if (base < offset) bytes.set(await read(base, offset - base));
  if (end < stop) bytes.set(await read(end, stop - end), end - base);
  return { bytes, base, offset, end };
}

type RangeWindow = Awaited<ReturnType<typeof readWindow>>;

function decodeWindow(
  { bytes, base, offset, end }: RangeWindow,
  encoding: string,
  provisional: boolean,
): {
  text: string;
  from: number;
  to: number;
  data: Uint8Array;
  encoding: string;
  provisional: boolean;
} {
  const from = scalarBoundary(bytes, offset - base, encoding, base);
  const to = scalarBoundary(bytes, end - base, encoding, base);
  const data = bytes.subarray(from, to);
  try {
    const decoder = new TextDecoder(encoding, { ignoreBOM: base + from !== 0, fatal: provisional });
    return {
      text: decoder.decode(data),
      from: base + from,
      to: base + to,
      data,
      encoding,
      provisional,
    };
  } catch (error) {
    if (!provisional) throw error;
    // In a single-byte encoding the page also owns its original boundary bytes.
    return decodeWindow({ bytes, base, offset, end }, "windows-1252", false);
  }
}

/** Why a file shows no text, by the backend's reason, for a project on `host`. */
const NO_TEXT: Readonly<Record<MetadataReasonSpec, (host: string) => string>> = {
  tooLarge: (host) => `Over 100 MiB, too large to open here. Open it in a terminal on ${host}.`,
  binary: (host) => `Binary file. Open it in a terminal on ${host}.`,
  privateKey: () => "Private key contents are never shown.",
  notRegularFile: () => "Not a regular file, so it is not opened.",
};

function message(error: unknown, fallback: string): string {
  return error instanceof Error && error.message ? error.message : fallback;
}

/** No one may write a file whose mode has no write bit. Absent mode: unknown, so editable. */
function modeReadOnly(mode: number | null): string | undefined {
  return mode !== null && (mode & 0o222) === 0
    ? "Read-only: the file's permissions allow no writes."
    : undefined;
}

/** What the store asks the rest of the app, read at the moment it decides. */
export interface EditorStoreOptions {
  /** The `files.autoSave` setting. Off when not given. */
  readonly autoSave?: () => boolean;
  /**
   * Why a host saves only by hand (guarded or production), as the host list
   * says now; none when it may auto save. The backend checks again.
   */
  readonly hostManual?: (hostId: string | null) => string | undefined;
  /**
   * Calls back when what `hostManual` says may have changed, such as a host
   * turning guarded. The store reads both again on every change of its own,
   * and once more when an automatic save is due.
   */
  readonly watch?: (changed: () => void) => unknown;
}

/** A save's trigger. An automatic one passes the host's policy in the backend. */
type Trigger = "auto" | "manual";

/** What one write sends, taken when it starts. */
interface Writing {
  readonly source: OpenRequest;
  readonly body: Extract<DocBody, { kind: "text" }>;
  readonly generation: number;
  readonly written: Text;
}

/** The baseline a read gives: its size, time and hash. */
function baselineOf(entry: { size: number | null; modified: number | null }, sha256: string) {
  return { kind: "baseline", size: entry.size, modified: entry.modified, sha256 } as const;
}

/** A text whose every byte is loaded: one shown in ranges has no whole text to save. */
function whole(body: DocBody | undefined): boolean {
  return body?.kind === "text" && body.rangeSize === undefined;
}

/** The last save did not go through: the pill reads Not saved. */
export function saveFailed(doc: EditorDoc): boolean {
  return doc.error !== undefined || doc.conflict !== undefined || doc.gone === true;
}

function sameVersion(a: BaselineView | undefined, b: BaselineView | undefined): boolean {
  return (
    a !== undefined &&
    b !== undefined &&
    a.size === b.size &&
    a.modified === b.modified &&
    a.sha256 === b.sha256
  );
}

/**
 * Whether Overwrite may approve the conflict now. While Compare shows, it
 * approves what Compare shows, and nothing until Compare shows the file as
 * the conflict found it.
 */
export function overwriteReady(doc: EditorDoc): boolean {
  if (doc.conflict === undefined) return false;
  return doc.comparing !== true || sameVersion(doc.compared, doc.conflict);
}

export class EditorStore {
  readonly #load: () => Promise<Editor>;
  readonly #autoSave: () => boolean;
  readonly #hostManual: (hostId: string | null) => string | undefined;
  #editor: Promise<Editor> | undefined;
  readonly #listeners = new Set<() => void>();
  #snapshot: EditorSnapshot = { docs: new Map(), navigators: new Map() };
  // Private per project: none of it reaches a snapshot.
  readonly #states = new Map<string, EditorState>();
  readonly #saved = new Map<string, Text>();
  readonly #views = new Map<string, EditorView>();
  readonly #sources = new Map<string, OpenRequest>();
  readonly #next = new Map<string, OpenRequest>();
  readonly #focus = new Set<string>();
  /** The write in flight for a project, until it settles. */
  readonly #writing = new Map<string, Promise<boolean>>();
  /** Only the most recent navigation may resume after a project write. */
  readonly #waiting = new Map<string, symbol>();
  /** What a save compares the file with: the last confirmed save, or the open. */
  readonly #baselines = new Map<string, InspectorExpected>();
  /** A pending automatic save, 900 ms after the last change. */
  readonly #timers = new Map<string, ReturnType<typeof setTimeout>>();
  /** A save asked for while one was writing; it runs once the write returns. */
  readonly #again = new Map<string, Trigger>();
  /** The Compare view, while it shows. */
  readonly #compares = new Map<string, () => void>();
  /** The Compare read each document waits for: an older one changes nothing. */
  readonly #compareReads = new Map<string, symbol>();
  /** The Reload whose read may still land; a write that starts meanwhile drops it. */
  readonly #reloads = new Map<string, symbol>();
  #generation = 0;

  /** `load` brings in the editor chunk; tests may pass it in directly. */
  constructor(
    load: () => Promise<Editor> = () => import("./codemirror.ts"),
    options: EditorStoreOptions = {},
  ) {
    this.#load = load;
    this.#autoSave = options.autoSave ?? (() => false);
    this.#hostManual = options.hostManual ?? (() => undefined);
    options.watch?.(() => this.#refresh());
  }

  subscribe = (listener: () => void): (() => void) => {
    this.#listeners.add(listener);
    return () => this.#listeners.delete(listener);
  };

  getSnapshot = (): EditorSnapshot => this.#snapshot;

  #set(next: Partial<EditorSnapshot>): void {
    const snapshot = { ...this.#snapshot, ...next };
    this.#snapshot = { ...snapshot, docs: this.#withPolicy(snapshot.docs) };
    for (const listener of this.#listeners) listener();
  }

  /** Each document with whether it saves by itself now; the same map when none changed. */
  #withPolicy(docs: ReadonlyMap<string, EditorDoc>): ReadonlyMap<string, EditorDoc> {
    let next: Map<string, EditorDoc> | undefined;
    for (const [projectId, doc] of docs) {
      const { on, manual } = this.#autoSaveOf(doc);
      if (doc.autoSave === on && doc.manual === manual) continue;
      next ??= new Map(docs);
      next.set(projectId, { ...doc, autoSave: on, manual });
    }
    return next ?? docs;
  }

  /**
   * Tells React when the setting or a host's policy changed what a document
   * shows. A document with unsaved text that may save by itself now starts
   * its wait without another edit.
   */
  #refresh(): void {
    if (this.#withPolicy(this.#snapshot.docs) !== this.#snapshot.docs) this.#set({});
    for (const projectId of this.#snapshot.docs.keys()) this.#waitIfDue(projectId);
  }

  /** Starts the wait for unsaved text that may save by itself and has none running. */
  #waitIfDue(projectId: string): void {
    const doc = this.#snapshot.docs.get(projectId);
    if (doc?.dirty && doc.autoSave === true && !doc.saving && !this.#timers.has(projectId)) {
      this.#schedule(projectId);
    }
  }

  /**
   * After a write returns, with the text, path and baseline it left: a save
   * asked for meanwhile runs now, still as the write in flight, and other
   * unsaved text that may save by itself starts its wait.
   */
  #settle(projectId: string): void {
    const again = this.#again.get(projectId);
    this.#again.delete(projectId);
    const doc = this.#snapshot.docs.get(projectId);
    if (!doc?.dirty) return;
    if (again === "manual") void this.save(projectId);
    else if (again === "auto" && this.#autoSaveOf(doc).on) void this.save(projectId, "auto");
    else this.#waitIfDue(projectId);
  }

  #doc(projectId: string, change: Partial<EditorDoc>, generation?: number): void {
    const doc = this.#snapshot.docs.get(projectId);
    if (!doc || (generation !== undefined && doc.generation !== generation)) return;
    const docs = new Map(this.#snapshot.docs);
    docs.set(projectId, { ...doc, ...change });
    this.#set({ docs });
  }

  #editorChunk(): Promise<Editor> {
    this.#editor ??= this.#load().catch((error: unknown) => {
      // A failed chunk load may succeed later, after a reconnect or a retry.
      this.#editor = undefined;
      throw error;
    });
    return this.#editor;
  }

  /** Claim the pending navigation after a write, unless a later request replaced it. */
  #deferNavigation(projectId: string): () => boolean {
    const intent = Symbol();
    this.#waiting.set(projectId, intent);
    return () => {
      if (this.#waiting.get(projectId) !== intent) return false;
      this.#waiting.delete(projectId);
      return true;
    };
  }

  /**
   * Opens a file over its project's work area. The same file again only shows
   * it. Another file in place of one with unsaved text asks first.
   */
  open(request: OpenRequest): void {
    const current = this.#snapshot.docs.get(request.projectId);
    this.#waiting.delete(request.projectId);
    this.#focus.add(request.projectId);
    if (current?.path === request.path) {
      this.#views.get(request.projectId)?.focus();
      return;
    }
    // The write in flight may land text the user has undone since: the ask
    // waits for it, then the unsaved question applies to what the host holds.
    const writing = this.#writing.get(request.projectId);
    if (writing) {
      const latest = this.#deferNavigation(request.projectId);
      void writing.then(() => {
        if (latest()) this.open(request);
      });
      return;
    }
    if (current?.dirty) {
      this.#next.set(request.projectId, request);
      this.#set({ asking: { projectId: request.projectId, next: request.path } });
      return;
    }
    this.#replace(request);
  }

  #replace(request: OpenRequest, savedAt?: number): void {
    const { projectId, path } = request;
    this.#drop(projectId);
    const generation = ++this.#generation;
    const docs = new Map(this.#snapshot.docs);
    docs.set(projectId, {
      projectId,
      projectName: request.projectName,
      host: request.host,
      path,
      language: languageOf(path),
      body: { kind: "loading" },
      ...(savedAt !== undefined && { savedAt }),
      dirty: false,
      saving: false,
      generation,
    });
    this.#sources.set(projectId, request);
    this.#set({ docs });
    void this.#read(request, generation);
  }

  async #read(request: OpenRequest, generation: number): Promise<void> {
    const { projectId, path, files, scope } = request;
    const current = () => this.#snapshot.docs.get(projectId)?.generation === generation;
    try {
      const [editor, file] = await Promise.all([
        this.#editorChunk(),
        files.read(projectId, path, scope),
      ]);
      if (!current()) return;
      let text: string;
      let body: Extract<DocBody, { kind: "text" }>;
      const language = languageOf(path);
      if (file.kind === "image") {
        this.#doc(
          projectId,
          {
            body: {
              kind: "image",
              blob: new Blob([new Uint8Array(file.bytes)], { type: file.mime }),
            },
          },
          generation,
        );
        return;
      }
      if (file.kind === "metadataOnly") {
        const reason = NO_TEXT[file.reason](request.host);
        this.#doc(
          projectId,
          { body: { kind: "none", reason, entry: file.entry, metadata: file.reason } },
          generation,
        );
        return;
      }
      if (file.kind === "readOnlyRange") {
        const size = file.entry.size;
        if (size === null) throw new Error("Unknown file size.");
        const encoding = file.encoding.toLowerCase();
        const version = { size, modified: file.entry.modified, bom: file.bom };
        const window = await readWindow(request, 0, version, encoding);
        if (!current()) return;
        const range = decodeWindow(window, encoding, file.encodingProvisional);
        text = range.text;
        body = {
          kind: "text",
          readOnly: "Read-only: over 10 MiB. The file is shown in 1 MiB ranges.",
          encoding: range.encoding,
          encodingProvisional: range.provisional,
          rangeSize: size,
          rangeVersion: version,
          displayedFrom: range.from,
          displayedTo: range.to,
          indent: detectIndent(text, language.id),
          bom: file.bom !== "none",
          mixed: false,
        };
      } else {
        this.#baselines.set(projectId, baselineOf(file.entry, file.sha256));
        // The backend sends text as UTF-8 with LF endings, whatever the file's own.
        text = new TextDecoder().decode(file.bytes);
        const readOnly = modeReadOnly(file.entry.mode);
        body = {
          kind: "text",
          ...(readOnly ? { readOnly } : {}),
          indent: detectIndent(text, language.id),
          encoding: file.encoding,
          bom: file.bom,
          lineEnding: file.lineEnding,
          mixed: file.mixedLineEndings,
        };
      }
      const state = editor.createDocument({
        text,
        label: `Edit ${path}`,
        readOnly: body.readOnly !== undefined,
        indent: body.indent,
        save: () => {
          // A read-only file saves only to a new path (spec 11-R13).
          if (body.readOnly === undefined) void this.save(projectId);
          else if (file.kind === "text") this.openSaveAs(projectId);
        },
      });
      this.#states.set(projectId, state);
      this.#saved.set(projectId, state.doc);
      this.#doc(projectId, { body }, generation);
      if (language.id !== "plain") void this.#highlight(projectId, editor, language, generation);
    } catch (error) {
      if (current())
        this.#doc(
          projectId,
          { body: { kind: "none", reason: message(error, "The file could not be read.") } },
          generation,
        );
    }
  }

  /**
   * Loads the language package and applies it. The file remains visible with its original
   * permissions if the language package cannot load.
   */
  async #highlight(
    projectId: string,
    editor: Editor,
    language: Language,
    generation: number,
  ): Promise<void> {
    const current = () => this.#snapshot.docs.get(projectId)?.generation === generation;
    try {
      const effect = await editor.languageEffect(language.id);
      if (current()) this.#apply(projectId, effect);
    } catch {
      if (current())
        this.#doc(
          projectId,
          {
            language: PLAIN,
            plainBecause: `${language.label} highlighting could not load. The file is shown as plain text.`,
          },
          generation,
        );
    }
  }

  /** Applies an effect to the shown view, or to the kept state when none is shown. */
  #apply(projectId: string, effect: StateEffect<unknown>): void {
    const view = this.#views.get(projectId);
    if (view) view.dispatch({ effects: effect });
    else {
      const state = this.#states.get(projectId);
      if (state) this.#states.set(projectId, state.update({ effects: effect }).state);
    }
  }

  /**
   * Shows the project's document in `parent` and keeps every change it makes.
   * `caret` hears each change of the cursor or the text. Returns the detach,
   * which keeps the state (text, history, selection) for the next attach.
   */
  attach(
    projectId: string,
    parent: HTMLElement,
    caret: (position: { line: number; column: number }) => void,
    preview?: HTMLElement,
  ): () => void {
    const state = this.#states.get(projectId);
    const editor = this.#editor;
    if (!state || !editor) return () => {};
    let view: EditorView | undefined;
    let detached = false;
    let previewTimer: ReturnType<typeof setTimeout> | undefined;
    const updatePreview = () => {
      if (!preview) return;
      clearTimeout(previewTimer);
      previewTimer = setTimeout(() => {
        void import("./markdown-preview.ts").then(({ renderMarkdown }) => {
          if (!detached && view) renderMarkdown(preview, view.state.doc.toString());
        });
      }, 120);
    };
    void editor.then((cm) => {
      if (detached || this.#states.get(projectId) !== state) return;
      view = cm.mountView(parent, state, (shown, transactions) => {
        this.#states.set(projectId, shown.state);
        if (transactions.some((tr) => tr.docChanged)) {
          this.#changed(projectId, cm, shown.state);
          updatePreview();
        }
        if (transactions.some((tr) => tr.docChanged || tr.selection))
          caret(cm.caretOf(shown.state));
      });
      this.#views.set(projectId, view);
      caret(cm.caretOf(state));
      updatePreview();
      if (this.#focus.delete(projectId)) view.focus();
    });
    return () => {
      detached = true;
      clearTimeout(previewTimer);
      if (!view) return;
      if (this.#views.get(projectId) === view) {
        this.#states.set(projectId, view.state);
        this.#views.delete(projectId);
      }
      view.destroy();
    };
  }

  #changed(projectId: string, cm: Editor, state: EditorState): void {
    const saved = this.#saved.get(projectId);
    const dirty = saved === undefined || !cm.sameText(state.doc, saved);
    if (this.#snapshot.docs.get(projectId)?.dirty !== dirty) this.#doc(projectId, { dirty });
    if (dirty) this.#schedule(projectId);
    else this.#cancel(projectId);
  }

  /**
   * Whether automatic saves run for the project's document, and why not
   * while the setting is on: the host's policy, or a save that failed.
   */
  #autoSaveOf(doc: EditorDoc | undefined): { readonly on: boolean; readonly manual?: string } {
    const source = doc && this.#sources.get(doc.projectId);
    if (!doc || !source || doc.body.kind !== "text") return { on: false };
    return autoSave({
      setting: this.#autoSave(),
      readOnly: doc.body.readOnly !== undefined,
      hostManual: this.#hostManual(source.hostId),
      failed: saveFailed(doc) || doc.paused === true,
    });
  }

  /** Starts the 900 ms wait for an automatic save, again from now. */
  #schedule(projectId: string): void {
    this.#cancel(projectId);
    if (!this.#autoSaveOf(this.#snapshot.docs.get(projectId)).on) return;
    const timer = setTimeout(() => {
      this.#timers.delete(projectId);
      // Asked again when it is due: the host may have turned guarded meanwhile.
      if (this.#autoSaveOf(this.#snapshot.docs.get(projectId)).on)
        void this.save(projectId, "auto");
      else this.#refresh();
    }, AUTO_SAVE_DELAY_MS);
    this.#timers.set(projectId, timer);
  }

  #cancel(projectId: string): void {
    clearTimeout(this.#timers.get(projectId));
    this.#timers.delete(projectId);
  }

  metadataActions(doc: EditorDoc): Pick<OpenRequest, "download" | "openInTerminal"> {
    if (
      doc.body.kind !== "none" ||
      (doc.body.metadata !== "binary" && doc.body.metadata !== "tooLarge")
    )
      return {};
    const source = this.#sources.get(doc.projectId);
    return source ?? {};
  }

  /** Replace the read-only window without keeping earlier ranges or undo history. */
  async showRange(
    projectId: string,
    offset: number,
    match?: { from: number; query: string },
  ): Promise<void> {
    const doc = this.#snapshot.docs.get(projectId);
    const source = this.#sources.get(projectId);
    const view = this.#views.get(projectId);
    if (!doc || !source || !view || doc.body.kind !== "text" || !doc.body.rangeVersion) return;
    const window = await readWindow(
      source,
      offset,
      doc.body.rangeVersion,
      doc.body.rangeVersion.bom === "none" ? "utf-8" : (doc.body.encoding ?? "utf-8"),
    );
    const cm = await this.#editorChunk();
    const current = this.#snapshot.docs.get(projectId);
    if (
      current?.generation !== doc.generation ||
      current.body.kind !== "text" ||
      this.#views.get(projectId) !== view
    )
      return;
    this.#displayWindow(
      current,
      window,
      current.body.encoding ?? "utf-8",
      !!current.body.encodingProvisional,
      cm,
      match,
    );
  }

  #displayWindow(
    doc: EditorDoc,
    window: RangeWindow,
    encoding: string,
    provisional: boolean,
    cm: Editor,
    match?: { from: number; query: string },
  ) {
    if (doc.body.kind !== "text") return;
    const { projectId } = doc;
    const view = this.#views.get(projectId);
    const range = decodeWindow(window, encoding, provisional);
    const text = range.text;
    const from = match
      ? new TextDecoder(range.encoding, { ignoreBOM: range.from !== 0 })
          .decode(range.data.subarray(0, Math.max(0, match.from - range.from)))
          .replace(/\r\n?/gu, "\n").length
      : 0;
    const state = cm.createDocument({
      text,
      label: "Edit " + doc.path,
      readOnly: true,
      indent: doc.body.indent,
      save: () => {},
    });
    const needle = match?.query.replace(/\r\n?/gu, "\n") ?? "";
    if (
      match &&
      (match.from < range.from || state.doc.sliceString(from, from + needle.length) !== needle)
    ) {
      throw new Error("This match has changed. Find again.");
    }
    view?.setState(state);
    this.#states.set(projectId, state);
    this.#saved.set(projectId, state.doc);
    this.#doc(
      projectId,
      {
        body: {
          ...doc.body,
          rangeOffset: window.offset,
          encoding: range.encoding,
          encodingProvisional: range.provisional,
          displayedFrom: range.from,
          displayedTo: range.to,
        },
      },
      doc.generation,
    );
    if (!view) return;
    if (match)
      view.dispatch({
        selection: { anchor: from, head: from + needle.length },
        scrollIntoView: true,
      });
    else view.scrollDOM.scrollTop = 0;
  }

  async searchRanges(projectId: string, query: string, signal: AbortSignal): Promise<number[]> {
    const doc = this.#snapshot.docs.get(projectId);
    const source = this.#sources.get(projectId);
    if (!source || doc?.body.kind !== "text" || !doc.body.rangeVersion) return [];
    if (!source.files.searchRange) throw new Error("File search is unavailable.");
    const cm = await this.#editorChunk();
    if (signal.aborted || this.#sources.get(projectId) !== source) return [];
    const version = doc.body.rangeVersion;
    let hits: number[] = [];
    const fallbackHits: number[] = [];
    let encoding = version.bom === "none" ? "auto" : (doc.body.encoding ?? "utf-8");
    const refresh = async (detected: string) => {
      while (!signal.aborted && this.#sources.get(projectId) === source) {
        const current = this.#snapshot.docs.get(projectId);
        if (current?.body.kind !== "text" || current.generation !== doc.generation) return;
        if (current.body.encoding === detected) {
          if (current.body.encodingProvisional) {
            this.#doc(
              projectId,
              { body: { ...current.body, encodingProvisional: false } },
              current.generation,
            );
          }
          return;
        }
        const offset = current.body.rangeOffset ?? 0;
        // oxlint-disable-next-line no-await-in-loop -- navigation may change the visible page during this read
        const window = await readWindow(source, offset, version, detected);
        if (signal.aborted || this.#sources.get(projectId) !== source) return;
        const latest = this.#snapshot.docs.get(projectId);
        if (latest?.body.kind !== "text" || latest.generation !== doc.generation) return;
        if ((latest.body.rangeOffset ?? 0) !== offset) continue;
        this.#displayWindow(latest, window, detected, false, cm);
        return;
      }
    };
    for (let offset = 0; offset < version.size && !signal.aborted; offset += RANGE_BYTES) {
      // oxlint-disable-next-line no-await-in-loop -- one bounded range in flight; cancellation stops the scan
      const next = await source.files.searchRange(
        projectId,
        source.path,
        offset,
        query,
        source.scope,
        encoding,
        version,
      );
      if (signal.aborted || this.#sources.get(projectId) !== source) return [];
      hits.push(...next.matches.slice(0, 1000 - hits.length));
      if (encoding === "auto") {
        fallbackHits.push(...next.windows1252Matches.slice(0, 1000 - fallbackHits.length));
        if (next.invalidUtf8) {
          encoding = "windows-1252";
          hits = fallbackHits;
          // oxlint-disable-next-line no-await-in-loop -- refresh when the scan first rules out UTF-8
          await refresh(encoding);
        }
      }
      // A later page can still invalidate provisional UTF-8 matches, including
      // after the result limit is reached.
      if (encoding !== "auto" && hits.length === 1000) break;
    }
    if (signal.aborted || this.#sources.get(projectId) !== source) return [];
    if (encoding === "auto") await refresh("utf-8");
    if (signal.aborted || this.#sources.get(projectId) !== source) return [];
    return hits;
  }

  /** Moves focus into the shown document. False when there is none to focus. */
  focus(projectId: string): boolean {
    const view = this.#views.get(projectId);
    if (!view) return false;
    view.focus();
    return true;
  }

  /**
   * Writes the document's text in the scope it was read in, as the file's own
   * encoding, byte order mark and line endings, against its baseline. True
   * once the host confirms. One write per document at a time: a save asked
   * for meanwhile runs once more when it returns, with the text as it is
   * then. A read-only file is never written in place.
   */
  save(projectId: string, trigger: Trigger = "manual"): Promise<boolean> {
    return this.#write(projectId, trigger, this.#baselines.get(projectId) ?? null);
  }

  /** Saves over a file that changed on the host, approving what it held then. */
  overwrite(projectId: string): Promise<boolean> {
    const doc = this.#snapshot.docs.get(projectId);
    const observed = doc?.conflict;
    if (!doc || !observed || !overwriteReady(doc)) return Promise.resolve(false);
    return this.#write(projectId, "manual", { kind: "baseline", ...observed });
  }

  /** Writes a file that is gone from the host at its path again. */
  recreate(projectId: string): Promise<boolean> {
    if (!this.#snapshot.docs.get(projectId)?.gone) return Promise.resolve(false);
    return this.#write(projectId, "manual", { kind: "missing" });
  }

  /**
   * Starts a write, or notes the ask when one is in flight. Only a write that
   * starts is kept as the one in flight, which Close and another open wait for.
   */
  #write(
    projectId: string,
    trigger: Trigger,
    expected: InspectorExpected | null,
  ): Promise<boolean> {
    const doc = this.#snapshot.docs.get(projectId);
    const source = this.#sources.get(projectId);
    const state = this.#states.get(projectId);
    if (!doc || !source || !state) return Promise.resolve(false);
    const { body } = doc;
    if (body.kind !== "text" || body.readOnly !== undefined) return Promise.resolve(false);
    if (doc.saving) {
      // No second write while one is in flight; a manual ask outranks an automatic one.
      if (trigger === "manual" || !this.#again.has(projectId)) this.#again.set(projectId, trigger);
      return Promise.resolve(false);
    }
    const write = this.#run(projectId, trigger, expected, {
      source,
      body,
      generation: doc.generation,
      written: state.doc,
    });
    this.#writing.set(projectId, write);
    void write.then(() => {
      if (this.#writing.get(projectId) === write) this.#writing.delete(projectId);
    });
    return write;
  }

  async #run(
    projectId: string,
    trigger: Trigger,
    expected: InspectorExpected | null,
    { source, body, generation, written }: Writing,
  ): Promise<boolean> {
    this.#cancel(projectId);
    // A Reload still reading would put back the file as it was before this write.
    this.#reloads.delete(projectId);
    this.#doc(projectId, { saving: true });
    let result: InspectorSaveView;
    try {
      result = await source.files.write(projectId, source.scope, source.path, written.toString(), {
        encoding: body.encoding ?? null,
        bom: body.bom,
        lineEnding: body.lineEnding ?? null,
        auto: trigger === "auto",
        expected,
      });
    } catch (error) {
      if (this.#snapshot.docs.get(projectId)?.generation !== generation) return false;
      this.#doc(
        projectId,
        { saving: false, error: message(error, "The file could not be saved."), paused: true },
        generation,
      );
      // A policy refusal happened before publication. A manual save queued by
      // the user may proceed with the original baseline and the latest text.
      if (
        trigger === "auto" &&
        error instanceof SessionCommandError &&
        error.code === "auto_save_refused"
      ) {
        this.#settle(projectId);
      } else {
        this.#again.delete(projectId);
      }
      return false;
    }
    const after = this.#snapshot.docs.get(projectId);
    if (after?.generation !== generation) return result.kind === "saved";
    if (result.kind !== "saved") {
      this.#again.delete(projectId);
      // What Compare showed is not what the host holds now: it reads the file again.
      const compare =
        result.kind === "conflict" && after.comparing === true
          ? { compared: undefined, compareRound: (after.compareRound ?? 0) + 1 }
          : {};
      if (result.kind === "conflict" && after.comparing === true) this.#stopComparing(projectId);
      this.#doc(
        projectId,
        result.kind === "conflict"
          ? {
              saving: false,
              conflict: result.observed,
              resolving: true,
              gone: false,
              error: undefined,
              paused: true,
              ...compare,
            }
          : { saving: false, gone: true, conflict: undefined, error: undefined, paused: true },
        generation,
      );
      return false;
    }
    this.#saved.set(projectId, written);
    this.#baselines.set(projectId, baselineOf(result.entry, result.sha256));
    const cm = await this.#editorChunk();
    const now = this.#states.get(projectId);
    const dirty = now ? !cm.sameText(now.doc, written) : false;
    this.#stopComparing(projectId);
    this.#doc(
      projectId,
      {
        saving: false,
        dirty,
        savedAt: Date.now(),
        error: undefined,
        conflict: undefined,
        resolving: false,
        comparing: false,
        compared: undefined,
        gone: false,
        // Only a manual save that succeeds lets auto save run again.
        ...(trigger === "manual" && { paused: false }),
      },
      generation,
    );
    this.#settle(projectId);
    return true;
  }

  /**
   * Replaces the text with the file as the host holds it now, as one change
   * Ctrl+Z undoes, so the edits come back. The file becomes the baseline.
   */
  async reload(projectId: string): Promise<void> {
    // One conflict action at a time: every write in flight lands first, the
    // saves it starts when it returns too, and one that starts while the file
    // is read makes this read stale.
    await this.#written(projectId);
    const doc = this.#snapshot.docs.get(projectId);
    const source = this.#sources.get(projectId);
    if (!doc || !source || doc.body.kind !== "text") return;
    const { generation, body } = doc;
    const reload = Symbol();
    this.#reloads.set(projectId, reload);
    const current = () =>
      this.#reloads.get(projectId) === reload &&
      this.#snapshot.docs.get(projectId)?.generation === generation;
    try {
      const file = await source.files.read(projectId, source.path, source.scope);
      if (!current()) return;
      if (file.kind !== "text") {
        this.#reloads.delete(projectId);
        this.#doc(projectId, { error: "The file can no longer be opened as text." }, generation);
        return;
      }
      const text = new TextDecoder().decode(file.bytes);
      const cm = await this.#editorChunk();
      if (!current()) return;
      this.#reloads.delete(projectId);
      this.#stopComparing(projectId);
      const state = this.#replaceText(projectId, cm.replaceAll, text);
      if (state) this.#saved.set(projectId, state.doc);
      this.#baselines.set(projectId, baselineOf(file.entry, file.sha256));
      this.#cancel(projectId);
      this.#doc(
        projectId,
        {
          body: {
            ...body,
            encoding: file.encoding,
            bom: file.bom,
            lineEnding: file.lineEnding,
            mixed: file.mixedLineEndings,
          },
          dirty: false,
          conflict: undefined,
          gone: false,
          error: undefined,
          comparing: false,
          compared: undefined,
          resolving: false,
          // A save failed before: Undo brings the edits back, and only a
          // manual save that succeeds lets auto save write them.
        },
        generation,
      );
    } catch (error) {
      if (!current()) return;
      this.#reloads.delete(projectId);
      this.#doc(projectId, { error: message(error, "The file could not be read.") }, generation);
    }
  }

  /** Settles once no write is in flight, counting the saves a write starts as it returns. */
  async #written(projectId: string): Promise<void> {
    const writing = this.#writing.get(projectId);
    if (!writing) return;
    await writing;
    await this.#written(projectId);
  }

  /** One change from the whole text to `text`, through the view when one shows. */
  #replaceText(
    projectId: string,
    replaceAll: Editor["replaceAll"],
    text: string,
  ): EditorState | undefined {
    const view = this.#views.get(projectId);
    const state = view?.state ?? this.#states.get(projectId);
    if (!state) return undefined;
    const spec = replaceAll(state, text);
    if (view) {
      view.dispatch(spec);
      return view.state;
    }
    const next = state.update(spec).state;
    this.#states.set(projectId, next);
    return next;
  }

  /**
   * Shows the file as the host holds it now beside the text, both read-only,
   * in `parent`. Returns the detach. It changes nothing on the host. A read
   * for an older `round` than the document's shows nothing: a newer conflict
   * asked for another.
   */
  async compare(projectId: string, parent: HTMLElement, round?: number): Promise<() => void> {
    const doc = this.#snapshot.docs.get(projectId);
    const source = this.#sources.get(projectId);
    const state = this.#states.get(projectId);
    if (!doc || !source || !state) return () => {};
    const { generation } = doc;
    const compareRound = round ?? doc.compareRound;
    // Each Compare shown reads anew: a read for one turned off since changes nothing.
    const read = Symbol();
    this.#compareReads.set(projectId, read);
    const [view, file] = await Promise.all([
      import("./compare.ts"),
      source.files.read(projectId, source.path, source.scope),
    ]);
    const now = this.#snapshot.docs.get(projectId);
    // A newer conflict asked for another read, or Compare closed meanwhile.
    if (
      this.#compareReads.get(projectId) !== read ||
      now?.generation !== generation ||
      now.compareRound !== compareRound ||
      now.comparing !== true ||
      file.kind !== "text"
    ) {
      return () => {};
    }
    // Overwrite approves what Compare shows (ADR 0041): a file that changed
    // again since the conflict is the one to approve now.
    const seen = { size: file.entry.size, modified: file.entry.modified, sha256: file.sha256 };
    const { conflict } = now;
    const changed = conflict !== undefined && seen.size !== null && !sameVersion(conflict, seen);
    this.#doc(
      projectId,
      { ...(changed && { conflict: seen }), compared: seen.size === null ? undefined : seen },
      generation,
    );
    const destroy = view.mountCompare(parent, {
      host: new TextDecoder().decode(file.bytes),
      text: (this.#views.get(projectId)?.state ?? state).doc.toString(),
      label: source.path,
    });
    this.#compares.set(projectId, destroy);
    return () => {
      if (this.#compares.get(projectId) === destroy) this.#compares.delete(projectId);
      destroy();
    };
  }

  /** Shows Compare in place of the text, or the text again. */
  setComparing(projectId: string, comparing: boolean): void {
    if (!comparing) this.#stopComparing(projectId);
    this.#doc(projectId, { comparing, compared: undefined });
  }

  /**
   * Opens the conflict dialog again, or closes it and keeps editing: the
   * conflict stays, the state reads Not saved, and the next save meets it again.
   */
  setResolving(projectId: string, resolving: boolean): void {
    if (!this.#snapshot.docs.get(projectId)?.conflict) return;
    if (!resolving) this.#stopComparing(projectId);
    this.#doc(
      projectId,
      resolving ? { resolving } : { resolving, comparing: false, compared: undefined },
    );
  }

  #stopComparing(projectId: string): void {
    this.#compareReads.delete(projectId);
    this.#compares.get(projectId)?.();
    this.#compares.delete(projectId);
  }

  /** Opens the Save as field of a document with text. */
  openSaveAs(projectId: string): void {
    const doc = this.#snapshot.docs.get(projectId);
    if (doc && whole(doc.body) && !doc.saveAsDraft) this.#doc(projectId, { saveAsDraft: {} });
  }

  setSaveAsName(projectId: string, name: string): void {
    const doc = this.#snapshot.docs.get(projectId);
    if (doc?.saveAsDraft && !doc.saving) this.#doc(projectId, { saveAsDraft: { name } });
  }

  closeSaveAs(projectId: string): void {
    this.#doc(projectId, { saveAsDraft: undefined });
  }

  /**
   * Writes the text to a new file beside this one, never over a file, and
   * goes on editing that file. A read-only document opens the copy instead,
   * to edit it there. Answers why the name cannot be used, or nothing once
   * the host confirmed the write.
   */
  saveAs(projectId: string, name: string): Promise<string | undefined> {
    const doc = this.#snapshot.docs.get(projectId);
    const source = this.#sources.get(projectId);
    const state = this.#views.get(projectId)?.state ?? this.#states.get(projectId);
    if (!doc || !source || !state || doc.body.kind !== "text" || doc.saving) {
      return Promise.resolve("Wait for the file to finish loading or saving.");
    }
    if (!whole(doc.body))
      return Promise.resolve("A file shown in ranges has no whole text to save.");
    const slash = source.path.lastIndexOf("/");
    const problem = saveAsNameError(name, source.path.slice(slash + 1));
    if (problem) {
      if (doc.saveAsDraft) this.#doc(projectId, { saveAsDraft: { name, error: problem } });
      return Promise.resolve(problem);
    }
    const path = `${source.path.slice(0, slash + 1)}${name}`;
    // The write in flight until the copy opens: Close, another open and a
    // second Save as wait for all of it, as they wait for a save.
    const run = this.#saveAs(projectId, path, doc, source, state.doc, name);
    const write = run.then((refused) => refused === undefined);
    this.#writing.set(projectId, write);
    void write.then(() => {
      if (this.#writing.get(projectId) === write) this.#writing.delete(projectId);
    });
    return run;
  }

  async #saveAs(
    projectId: string,
    path: string,
    doc: EditorDoc,
    source: OpenRequest,
    written: Text,
    name: string,
  ): Promise<string | undefined> {
    if (doc.body.kind !== "text") return "Wait for the file to finish loading or saving.";
    const { body, generation } = doc;
    this.#cancel(projectId);
    this.#reloads.delete(projectId);
    this.#doc(projectId, { saving: true, ...(doc.saveAsDraft && { saveAsDraft: { name } }) });
    const refused = (error: string) => {
      if (this.#snapshot.docs.get(projectId)?.generation !== generation) return error;
      // A queued Close or Open would hide the failed copy, even for a clean
      // read-only file. Stay here until the user chooses what to do next.
      this.#waiting.delete(projectId);
      this.#doc(
        projectId,
        {
          saving: false,
          paused: true,
          ...(doc.saveAsDraft && { saveAsDraft: { name, error } }),
        },
        generation,
      );
      this.#settle(projectId);
      return error;
    };
    let result: InspectorSaveView;
    try {
      result = await source.files.write(projectId, source.scope, path, written.toString(), {
        encoding: body.encoding ?? null,
        bom: body.bom,
        lineEnding: body.lineEnding ?? null,
        auto: false,
        expected: null,
      });
    } catch (error) {
      // A failed write stops auto save until a manual save succeeds; a
      // manual save asked for meanwhile is for this file, which stays.
      return refused(
        error instanceof SessionCommandError && error.code === "already_exists"
          ? "That name already exists."
          : message(error, "The file could not be saved."),
      );
    }
    if (this.#snapshot.docs.get(projectId)?.generation !== generation) return undefined;
    if (result.kind !== "saved") return refused("That name already exists.");
    const savedAt = Date.now();
    if (body.readOnly !== undefined) {
      this.#replace({ ...source, path }, savedAt);
      return undefined;
    }
    const moved = { ...source, path };
    this.#sources.set(projectId, moved);
    this.#saved.set(projectId, written);
    this.#baselines.set(projectId, baselineOf(result.entry, result.sha256));
    const cm = await this.#editorChunk();
    this.#apply(projectId, cm.relabelEffect(`Edit ${path}`));
    const now = this.#views.get(projectId)?.state ?? this.#states.get(projectId);
    // A new extension may be another language.
    const language = languageOf(path);
    if (language.id !== doc.language.id) void this.#highlight(projectId, cm, language, generation);
    this.#doc(
      projectId,
      {
        path,
        language,
        plainBecause: undefined,
        saving: false,
        saveAsDraft: undefined,
        dirty: now ? !cm.sameText(now.doc, written) : false,
        savedAt,
        error: undefined,
        conflict: undefined,
        gone: false,
        // A manual save that succeeded, to a file of its own.
        paused: false,
      },
      generation,
    );
    // A save asked for while the copy was written goes to the copy.
    this.#settle(projectId);
    return undefined;
  }

  /**
   * Closes the project's document. A write in flight settles first, since it
   * may land text the user has undone since; then unsaved text asks first.
   * True once closed; false while it asks.
   */
  async close(projectId: string): Promise<boolean> {
    this.#waiting.delete(projectId);
    const writing = this.#writing.get(projectId);
    if (writing) {
      const latest = this.#deferNavigation(projectId);
      await writing;
      if (!latest()) return false;
      return this.close(projectId);
    }
    const doc = this.#snapshot.docs.get(projectId);
    if (!doc) return true;
    if (doc.dirty) {
      this.#next.delete(projectId);
      this.#set({ asking: { projectId } });
      return false;
    }
    this.#remove(projectId);
    return true;
  }

  /**
   * The answer to the unsaved question. Keep editing stays. Discard drops the
   * text. Save and close writes it first and stays, text and all, if the
   * write fails or the text changed while it ran. Then the editor closes, or
   * opens the file that asked.
   */
  async answer(choice: "keep" | "discard" | "save"): Promise<Answer> {
    const asking = this.#snapshot.asking;
    if (!asking) return "kept";
    const { projectId } = asking;
    const next = this.#next.get(projectId);
    this.#next.delete(projectId);
    this.#set({ asking: undefined });
    if (choice === "keep") return "kept";
    if (choice === "save") {
      const generation = this.#snapshot.docs.get(projectId)?.generation;
      const latest = this.#deferNavigation(projectId);
      const saved = await this.save(projectId);
      if (!latest() || !saved) return "kept";
      // Text typed while the write ran is not in the file: it stays, with the editor.
      const doc = this.#snapshot.docs.get(projectId);
      if (!doc || doc.generation !== generation || doc.dirty) return "kept";
    }
    if (next) {
      this.#replace(next);
      return "replaced";
    }
    this.#remove(projectId);
    return "closed";
  }

  #drop(projectId: string): void {
    this.#waiting.delete(projectId);
    this.#reloads.delete(projectId);
    this.#cancel(projectId);
    this.#again.delete(projectId);
    this.#baselines.delete(projectId);
    this.#stopComparing(projectId);
    this.#views.get(projectId)?.destroy();
    this.#views.delete(projectId);
    this.#states.delete(projectId);
    this.#saved.delete(projectId);
    this.#sources.delete(projectId);
  }

  #remove(projectId: string): void {
    this.#drop(projectId);
    this.#focus.delete(projectId);
    const docs = new Map(this.#snapshot.docs);
    docs.delete(projectId);
    this.#set({ docs });
  }

  /** The project's Inspector registers how it reveals a file and shows a diff. */
  setNavigator(projectId: string, navigator: Navigator | undefined): void {
    const navigators = new Map(this.#snapshot.navigators);
    if (navigator) navigators.set(projectId, navigator);
    else navigators.delete(projectId);
    this.#set({ navigators });
  }
}
