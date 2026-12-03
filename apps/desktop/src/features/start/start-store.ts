// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

/**
 * What became of the saved workspace at launch, for Restore session:
 * nothing was saved, it is held for Restore session, it is open in this
 * window, or it could not be read.
 */
export type RestoreState =
  | { readonly kind: "none" }
  | { readonly kind: "held" }
  | { readonly kind: "open" }
  /** Some saved tabs opened; the rest stay saved and did not come back. */
  | { readonly kind: "partial"; readonly message: string }
  /** Nothing usable opened, though something was saved; Restore tries again. */
  | { readonly kind: "unusable"; readonly message: string }
  /** The saved workspace could not be read; Restore tries again. */
  | { readonly kind: "failed"; readonly message: string };

/** The recent projects Start lists: ids, newest first, or why none could be read. */
export type RecentsState =
  | { readonly kind: "loading" }
  | { readonly kind: "ready"; readonly ids: readonly string[] }
  | { readonly kind: "failed"; readonly message: string };

export interface StartState {
  /** Whether the Start screen shows in place of the sidebar and the work area. */
  readonly open: boolean;
  readonly restore: RestoreState;
  readonly recents: RecentsState;
  /**
   * This launch found nothing saved and no saved host: the first one on
   * this device, as far as the app can tell.
   */
  readonly firstLaunch: boolean;
  /**
   * The first-launch hint stays hidden in this window: it showed on an
   * earlier launch, the mark could not be read, or it was dismissed.
   */
  readonly hintHidden: boolean;
}

const INITIAL: StartState = {
  open: false,
  restore: { kind: "none" },
  recents: { kind: "loading" },
  firstLaunch: false,
  hintHidden: false,
};

/**
 * The Start screen's state, and the launch's outcome it and the
 * first-launch hint read.
 */
export class StartStore {
  readonly #listeners = new Set<() => void>();
  #state: StartState = INITIAL;

  subscribe = (listener: () => void): (() => void) => {
    this.#listeners.add(listener);
    return () => this.#listeners.delete(listener);
  };

  getSnapshot = (): StartState => this.#state;

  setOpen(open: boolean): void {
    if (this.#state.open !== open) this.#set({ open });
  }

  setRecents(recents: RecentsState): void {
    this.#set({ recents });
  }

  setRestore(restore: RestoreState): void {
    this.#set({ restore });
  }

  setFirstLaunch(firstLaunch: boolean): void {
    this.#set({ firstLaunch });
  }

  setHintHidden(hintHidden: boolean): void {
    if (this.#state.hintHidden !== hintHidden) this.#set({ hintHidden });
  }

  #set(change: Partial<StartState>): void {
    this.#state = { ...this.#state, ...change };
    for (const listener of this.#listeners) listener();
  }
}

/** Why Restore session cannot run now, or undefined when it can. */
export function restoreUnavailable(restore: RestoreState): string | undefined {
  switch (restore.kind) {
    case "held":
    case "unusable":
    case "failed":
      return undefined;
    case "none":
      return "No workspace was saved";
    case "open":
      return "The last workspace is already open";
    default:
      return restore.message;
  }
}

/**
 * What Start says under Restore session: why it cannot run, or what the
 * last restore left undone. Undefined when there is nothing to say.
 */
export function restoreNote(restore: RestoreState): string | undefined {
  switch (restore.kind) {
    case "held":
      return undefined;
    case "unusable":
      return `${restore.message}. Restore tries again`;
    case "failed":
      return `The last workspace could not be read: ${restore.message}. Restore tries again`;
    default:
      return restoreUnavailable(restore);
  }
}
