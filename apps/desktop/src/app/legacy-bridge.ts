// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

// Temporary. The old dialogs stay reachable from the palette through this
// bridge until each moves into the new design. M9-12 deletes this file.

import type { FilesStore } from "@/features/files/files-store.ts";
import type { HostView, SnippetView } from "@/ipc/index.ts";

/** The old dialogs that open by a flag. The files view and the two snippet forms carry data, so they have their own fields. */
export type LegacyDialog =
  | "vault"
  | "sync"
  | "history"
  | "forwards"
  | "snippets"
  | "serial"
  | "recordings"
  | "triggers"
  | "captures";

export interface LegacyState {
  readonly open: ReadonlySet<LegacyDialog>;
  /**
   * A snippet waiting for its placeholders to be filled in, and the saved
   * hosts to run it on, if it runs on hosts rather than the focused pane.
   */
  readonly snippetToFill:
    | { snippet: SnippetView; hosts: readonly string[] | undefined }
    | undefined;
  /** A snippet waiting for the hosts to run it on. */
  readonly snippetHosts: SnippetView | undefined;
  /** The host whose files are open, if any. */
  readonly files: { host: HostView; store: FilesStore } | undefined;
}

/** One atomic change: dialogs to close and open, and the dialogs with data to set. */
export interface LegacyChange {
  close?: readonly LegacyDialog[];
  open?: readonly LegacyDialog[];
  snippetToFill?: LegacyState["snippetToFill"];
  snippetHosts?: LegacyState["snippetHosts"];
  files?: LegacyState["files"];
  /** False when another dialog opens in the same change and takes the keyboard itself. */
  refocus?: boolean;
}

/**
 * Which old dialog is open. It replaces the eleven `*Open` flags of the
 * shell: a dialog is open when its id is in the set. Closing one hands the
 * keyboard back to the focused pane.
 */
export class LegacyBridge {
  readonly #listeners = new Set<() => void>();
  readonly #onOpen = new Map<LegacyDialog, () => void>();
  readonly #onClose = new Map<LegacyDialog, () => void>();
  readonly #focus: () => void;
  #state: LegacyState = {
    open: new Set(),
    snippetToFill: undefined,
    snippetHosts: undefined,
    files: undefined,
  };

  constructor(focus: () => void) {
    this.#focus = focus;
  }

  subscribe = (listener: () => void): (() => void) => {
    this.#listeners.add(listener);
    return () => this.#listeners.delete(listener);
  };

  getState = (): LegacyState => this.#state;

  isOpen(dialog: LegacyDialog): boolean {
    return this.#state.open.has(dialog);
  }

  /** Whether any old dialog or form is on screen, so global keys stay out of it. */
  anyOpen(): boolean {
    const s = this.#state;
    return (
      s.open.size > 0 ||
      s.snippetToFill !== undefined ||
      s.snippetHosts !== undefined ||
      s.files !== undefined
    );
  }

  /** Runs `fn` each time `dialog` goes from closed to open. */
  whenOpened(dialog: LegacyDialog, fn: () => void): void {
    this.#onOpen.set(dialog, fn);
  }

  /** Runs `fn` each time `dialog` goes from open to closed. */
  whenClosed(dialog: LegacyDialog, fn: () => void): void {
    this.#onClose.set(dialog, fn);
  }

  open(dialog: LegacyDialog): void {
    this.change({ open: [dialog] });
  }

  close(dialog: LegacyDialog): void {
    this.change({ close: [dialog] });
  }

  /** Applies a change in one notification. Focus returns to the pane when something closed. */
  change(change: LegacyChange): void {
    const before = this.#state;
    const open = new Set(before.open);
    const opened: LegacyDialog[] = [];
    const closed: LegacyDialog[] = [];
    for (const dialog of change.close ?? []) if (open.delete(dialog)) closed.push(dialog);
    for (const dialog of change.open ?? []) {
      if (!open.has(dialog)) {
        open.add(dialog);
        opened.push(dialog);
      }
    }
    const next: LegacyState = {
      open,
      snippetToFill: "snippetToFill" in change ? change.snippetToFill : before.snippetToFill,
      snippetHosts: "snippetHosts" in change ? change.snippetHosts : before.snippetHosts,
      files: "files" in change ? change.files : before.files,
    };
    const dataClosed =
      (before.snippetToFill !== undefined && next.snippetToFill === undefined) ||
      (before.snippetHosts !== undefined && next.snippetHosts === undefined) ||
      (before.files !== undefined && next.files === undefined);
    if (
      opened.length === 0 &&
      closed.length === 0 &&
      next.snippetToFill === before.snippetToFill &&
      next.snippetHosts === before.snippetHosts &&
      next.files === before.files
    ) {
      return;
    }
    for (const dialog of opened) this.#onOpen.get(dialog)?.();
    this.#state = next;
    for (const listener of this.#listeners) listener();
    for (const dialog of closed) this.#onClose.get(dialog)?.();
    if ((closed.length > 0 || dataClosed) && change.refocus !== false) this.#focus();
  }
}
