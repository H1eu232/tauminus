// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

// What each tab is called where it shows: the strip and the host tree. A
// tab takes the name the user gave it, else its focused pane's title, else
// what the pane runs. Tabs of one strip with the same name are told apart
// the way terminals do: "pwsh", "pwsh (2)", "pwsh (3)" (spec 7.1).

import type { PaneTerminal, Tab, Workspace } from "./workspace.ts";

/** What a tab's name is read from: its focused pane's terminal. */
export interface TitledTerminal extends PaneTerminal {
  readonly title: string;
  readonly defaultTitle: string;
}

/** A number the strip put after a name, which a repeat does not count again. */
const NUMBERED = / \(\d+\)$/u;

/**
 * `names` with each repeat numbered from 2 in order: "pwsh", "pwsh (2)".
 * A repeat is numbered from its name without such a number, so a second
 * "pwsh (2)" becomes "pwsh (3)". A number already taken by another name,
 * such as a tab the user named "pwsh (2)", is skipped. O(n) expected for n
 * names: each base's counter only moves forward, so the skips over all
 * bases add up to at most n.
 */
export function dedupeNames(names: readonly string[]): string[] {
  const taken = new Set(names);
  const seen = new Set<string>();
  const next = new Map<string, number>();
  return names.map((name) => {
    if (!seen.has(name)) {
      seen.add(name);
      return name;
    }
    const base = name.replace(NUMBERED, "");
    let n = next.get(base) ?? 2;
    let numbered = `${base} (${n})`;
    while (taken.has(numbered) || seen.has(numbered)) {
      n += 1;
      numbered = `${base} (${n})`;
    }
    next.set(base, n + 1);
    seen.add(numbered);
    return numbered;
  });
}

/** A tab's own name before repeats are numbered. */
function baseName(tab: Tab, terminal: TitledTerminal | undefined): string {
  return tab.name ?? (terminal?.title || terminal?.defaultTitle || "Terminal");
}

/**
 * Every tab's shown name, kept current as tabs change and programs set
 * titles. Each tab's focused terminal is watched; a change recomputes all
 * names in O(t) for t tabs and notifies only when a name changed.
 */
export class TabNames<T extends TitledTerminal, S> {
  readonly #workspace: Workspace<T, S>;
  readonly #listeners = new Set<() => void>();
  /** The terminal each tab is watched through, with its unsubscribe. */
  readonly #watched = new Map<string, { terminal: T; stop: () => void }>();
  #names: ReadonlyMap<string, string> = new Map();
  readonly #stopWorkspace: () => void;

  constructor(workspace: Workspace<T, S>) {
    this.#workspace = workspace;
    this.#stopWorkspace = workspace.subscribe(() => this.#refresh());
    this.#refresh();
  }

  subscribe = (listener: () => void): (() => void) => {
    this.#listeners.add(listener);
    return () => this.#listeners.delete(listener);
  };

  /** Tab id to shown name. Replaced, never changed in place. */
  getSnapshot = (): ReadonlyMap<string, string> => this.#names;

  /** The name `tabId` shows, or "" for a tab that is gone. */
  nameOf(tabId: string): string {
    return this.#names.get(tabId) ?? "";
  }

  dispose(): void {
    this.#stopWorkspace();
    for (const { stop } of this.#watched.values()) stop();
    this.#watched.clear();
    this.#listeners.clear();
  }

  #refresh(): void {
    const { tabs } = this.#workspace.getSnapshot();
    this.#watch(tabs);
    const groups = new Map<string, Tab[]>();
    for (const tab of tabs) {
      const key = this.#workspace.groupKey(tab);
      const group = groups.get(key);
      if (group) group.push(tab);
      else groups.set(key, [tab]);
    }
    const names = new Map<string, string>();
    for (const group of groups.values()) {
      const shown = dedupeNames(
        group.map((tab) => baseName(tab, this.#workspace.terminal(tab.focused))),
      );
      group.forEach((tab, i) => names.set(tab.id, shown[i] ?? ""));
    }
    if (sameNames(names, this.#names)) return;
    this.#names = names;
    for (const listener of this.#listeners) listener();
  }

  /** Watches each tab's focused terminal, and stops watching the rest. O(t). */
  #watch(tabs: readonly Tab[]): void {
    const open = new Set<string>();
    for (const tab of tabs) {
      open.add(tab.id);
      const terminal = this.#workspace.terminal(tab.focused);
      const current = this.#watched.get(tab.id);
      if (current?.terminal === terminal) continue;
      current?.stop();
      if (terminal) {
        this.#watched.set(tab.id, {
          terminal,
          stop: terminal.subscribe(() => this.#refresh()),
        });
      } else {
        this.#watched.delete(tab.id);
      }
    }
    for (const [id, { stop }] of this.#watched) {
      if (!open.has(id)) {
        stop();
        this.#watched.delete(id);
      }
    }
  }
}

function sameNames(a: ReadonlyMap<string, string>, b: ReadonlyMap<string, string>): boolean {
  if (a.size !== b.size) return false;
  for (const [id, name] of a) if (b.get(id) !== name) return false;
  return true;
}
