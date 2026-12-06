// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

// The editor chunk: everything that imports CodeMirror. The store loads it
// with `import()` on the first open, so a session that never opens a file
// pays nothing, and each language package loads with its own `import()` the
// first time a file of its type opens (ADR 0041; bundle.test.ts checks both).

import {
  defaultKeymap,
  history,
  historyKeymap,
  indentLess,
  indentMore,
  isolateHistory,
} from "@codemirror/commands";
import {
  StreamLanguage,
  bracketMatching,
  foldGutter,
  foldKeymap,
  indentOnInput,
  indentService,
  indentUnit,
  syntaxHighlighting,
} from "@codemirror/language";
import { highlightSelectionMatches, search, searchKeymap } from "@codemirror/search";
import {
  Compartment,
  EditorState,
  type Extension,
  Prec,
  type StateEffect,
  type Text,
  type Transaction,
  type TransactionSpec,
  countColumn,
} from "@codemirror/state";
import {
  type Command,
  EditorView,
  crosshairCursor,
  drawSelection,
  dropCursor,
  highlightActiveLine,
  highlightActiveLineGutter,
  highlightSpecialChars,
  keymap,
  lineNumbers,
  rectangularSelection,
} from "@codemirror/view";

import type { Indent, LanguageId } from "./languages.ts";
import { editorTheme, highlightStyle } from "./theme.ts";

/** Holds a document's language, which arrives after the document opens. */
const language = new Compartment();

/** Holds the content's accessible name, which Save as changes. */
const label = new Compartment();

function labelOf(name: string, readOnly: boolean): Extension {
  return EditorView.contentAttributes.of({
    "aria-label": name,
    ...(readOnly ? { "aria-readonly": "true" } : {}),
  });
}

/**
 * Replaces the whole text as one step of its own in the undo history, so
 * Ctrl+Z after Reload brings back the text as it was, and no more. O(text).
 */
export function replaceAll(state: EditorState, text: string): TransactionSpec {
  return {
    changes: { from: 0, to: state.doc.length, insert: text },
    annotations: isolateHistory.of("full"),
  };
}

/** The effect that names a writable document anew, after Save as moved it. */
export function relabelEffect(name: string): StateEffect<unknown> {
  return label.reconfigure(labelOf(name, false));
}

/**
 * Plain text has no grammar to ask, so Enter follows the line it breaks: its
 * indent, and one level more after an opening bracket. Only for a new line;
 * other indent questions get no answer here.
 */
const plainIndent = indentService.of((context, pos) => {
  if (context.simulatedBreak !== pos) return undefined;
  const line = context.lineAt(pos, -1);
  const base = context.lineIndent(line.from, -1);
  return /[([{]\s*$/u.test(line.text.slice(0, pos - line.from)) ? base + context.unit : base;
});

/**
 * Tab with a selection indents its lines; with none it inserts one indent
 * unit. Shift+Tab outdents. Escape then Tab is CodeMirror's own way out of the
 * editor: the keymap leaves that Tab to the browser, so focus moves on.
 */
const tab: Command = (view) => {
  if (view.state.readOnly) return false;
  if (view.state.selection.ranges.some((r) => !r.empty)) return indentMore(view);
  view.dispatch({
    ...view.state.replaceSelection(view.state.facet(indentUnit)),
    scrollIntoView: true,
    userEvent: "input",
  });
  return true;
};

export interface DocumentSetup {
  readonly text: string;
  /** The content's accessible name. */
  readonly label: string;
  readonly readOnly: boolean;
  readonly indent: Indent;
  /** Ctrl+S (Cmd+S on macOS), only while the editor has focus. */
  readonly save: () => void;
}

/** A document's state: its text, undo history and settings. O(text). */
export function createDocument(setup: DocumentSetup): EditorState {
  return EditorState.create({
    doc: setup.text,
    extensions: [
      Prec.highest(
        keymap.of([
          {
            key: "Mod-s",
            preventDefault: true,
            run: () => {
              setup.save();
              return true;
            },
          },
        ]),
      ),
      lineNumbers(),
      highlightActiveLineGutter(),
      foldGutter(),
      highlightSpecialChars(),
      history(),
      drawSelection(),
      dropCursor(),
      EditorState.allowMultipleSelections.of(true),
      indentOnInput(),
      bracketMatching(),
      rectangularSelection(),
      crosshairCursor(),
      highlightActiveLine(),
      highlightSelectionMatches(),
      search({ top: true }),
      keymap.of([
        ...searchKeymap,
        ...historyKeymap,
        ...foldKeymap,
        ...defaultKeymap,
        { key: "Tab", run: tab, shift: indentLess },
      ]),
      syntaxHighlighting(highlightStyle),
      editorTheme,
      indentUnit.of(setup.indent.tabs ? "\t" : " ".repeat(setup.indent.width)),
      EditorState.tabSize.of(setup.indent.width),
      EditorState.readOnly.of(setup.readOnly),
      label.of(labelOf(setup.label, setup.readOnly)),
      language.of(plainIndent),
    ],
  });
}

type Loader = () => Promise<Extension>;

const LOADERS: Readonly<Record<Exclude<LanguageId, "plain">, Loader>> = {
  typescript: async () =>
    (await import("@codemirror/lang-javascript")).javascript({ typescript: true }),
  tsx: async () =>
    (await import("@codemirror/lang-javascript")).javascript({ typescript: true, jsx: true }),
  javascript: async () => (await import("@codemirror/lang-javascript")).javascript(),
  jsx: async () => (await import("@codemirror/lang-javascript")).javascript({ jsx: true }),
  python: async () => (await import("@codemirror/lang-python")).python(),
  rust: async () => (await import("@codemirror/lang-rust")).rust(),
  go: async () => (await import("@codemirror/lang-go")).go(),
  shell: async () =>
    StreamLanguage.define((await import("@codemirror/legacy-modes/mode/shell")).shell),
  json: async () => (await import("@codemirror/lang-json")).json(),
  yaml: async () => (await import("@codemirror/lang-yaml")).yaml(),
  toml: async () =>
    StreamLanguage.define((await import("@codemirror/legacy-modes/mode/toml")).toml),
  markdown: async () => (await import("@codemirror/lang-markdown")).markdown(),
  css: async () => (await import("@codemirror/lang-css")).css(),
  html: async () => (await import("@codemirror/lang-html")).html(),
  sql: async () => (await import("@codemirror/lang-sql")).sql(),
};

/**
 * The effect that gives a document its language. The first call for a file
 * type loads its package; later ones reuse the loaded module.
 */
export async function languageExtension(id: LanguageId): Promise<Extension> {
  return id === "plain" ? plainIndent : LOADERS[id]();
}

export async function languageEffect(id: LanguageId): Promise<StateEffect<unknown>> {
  return language.reconfigure(await languageExtension(id));
}

/**
 * Shows a state in `parent`. Every transaction reaches `changed` after the
 * view has applied it, so the caller can keep the newest state.
 */
export function mountView(
  parent: HTMLElement,
  state: EditorState,
  changed: (view: EditorView, transactions: readonly Transaction[]) => void,
): EditorView {
  return new EditorView({
    state,
    parent,
    dispatchTransactions: (transactions, view) => {
      view.update(transactions);
      changed(view, transactions);
    },
  });
}

/** The main cursor's line and column, both from 1; a tab counts as its width. O(line length). */
export function caretOf(state: EditorState): { line: number; column: number } {
  const head = state.selection.main.head;
  const line = state.doc.lineAt(head);
  return {
    line: line.number,
    column: countColumn(line.text.slice(0, head - line.from), state.tabSize) + 1,
  };
}

/** Whether two texts hold the same characters. O(1) when the lengths differ, O(n) when not. */
export function sameText(a: Text, b: Text): boolean {
  return a.length === b.length && a.eq(b);
}
