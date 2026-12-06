// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

// Compare, for a file that changed on the host while it was edited (ADR 0041):
// the file as the host holds it on the left, the text on the right, both
// read-only. A chunk of its own, loaded with `import()` the first time it shows.

import { MergeView } from "@codemirror/merge";
import { EditorState } from "@codemirror/state";
import { EditorView, lineNumbers } from "@codemirror/view";
import { syntaxHighlighting } from "@codemirror/language";

import { editorTheme, highlightStyle } from "./theme.ts";

export interface CompareSides {
  /** The file as the host holds it now. */
  readonly host: string;
  /** The text in the editor. */
  readonly text: string;
  /** The file's path, for the two sides' accessible names. */
  readonly label: string;
}

const side = (text: string, label: string) => ({
  doc: text,
  extensions: [
    lineNumbers(),
    EditorState.readOnly.of(true),
    EditorView.editable.of(false),
    EditorView.contentAttributes.of({ "aria-label": label }),
    syntaxHighlighting(highlightStyle),
    editorTheme,
  ],
});

/** Shows both sides in `parent`; returns the destroy. O(lines of both). */
export function mountCompare(parent: HTMLElement, sides: CompareSides): () => void {
  const view = new MergeView({
    a: side(sides.host, `${sides.label} on the host`),
    b: side(sides.text, `${sides.label} as edited`),
    parent,
    gutter: true,
    highlightChanges: true,
  });
  return () => view.destroy();
}
