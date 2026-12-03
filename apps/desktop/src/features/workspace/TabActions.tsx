// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { useRef, useState } from "react";

import { cx } from "@/design/cx.ts";
import { Close, Info, Maximize, Pencil, Restore, Share } from "@/design/icons.tsx";
import type { MenuEntry } from "@/design/Menu.tsx";
import { type Action, type Keymap, displayChord } from "@/features/keymap/keymap.ts";
import type { AppShell } from "@/app/shell.ts";

import { MAX_TAB_NAME_BYTES, type Tab } from "./workspace.ts";

/** Why Share session is unavailable (D23). */
export const NO_RELAY = "Sharing needs a relay, which this build does not have";
export const ONE_PANE = "Only one pane in this tab";
export const ONE_PANE_CLOSE = "Only one pane; close the tab instead";

const withHint = (hint: string | undefined) => (hint ? { hint } : {});

export function tabActions(
  shell: AppShell,
  keymap: Keymap,
  tab: Tab,
  maximized: boolean,
  onRename: () => void,
): MenuEntry[] {
  const split = tab.root.kind === "split";
  const chord = (action: Action) => {
    const first = keymap.chords(action)[0];
    return first ? displayChord(first, shell.platform) : undefined;
  };
  const showFirst = (then: () => void) => () => {
    shell.workspace.activateTab(tab.id);
    then();
  };
  return [
    {
      label: maximized ? "Restore panes" : "Maximise pane",
      icon: maximized ? <Restore /> : <Maximize />,
      ...withHint(chord("pane.maximize")),
      ...(split
        ? { run: showFirst(() => shell.commands.run("pane.maximize")) }
        : { reason: ONE_PANE }),
    },
    {
      label: "Close pane",
      icon: <Close />,
      ...withHint(chord("pane.close")),
      ...(split
        ? { run: showFirst(() => shell.commands.run("pane.close")) }
        : { reason: ONE_PANE_CLOSE }),
    },
    { label: "Share session…", icon: <Share />, reason: NO_RELAY },
    { label: "Session info", icon: <Info />, run: () => shell.showSessionInfo(tab.id) },
    { label: "Rename tab", icon: <Pencil />, hint: "F2", run: onRename },
    "sep",
    {
      // It asks first when that ends what runs in the tab.
      label: "Close tab…",
      icon: <Close />,
      ...withHint(chord("tab.close")),
      run: () => shell.requestCloseTab(tab.id),
    },
  ];
}

/**
 * The tab's name as a field: Enter or leaving keeps it, Escape drops it.
 * `onDone` also says whether the name is the one the field opened with.
 */
export function TabRenameField({
  initial,
  className,
  onDone,
}: {
  initial: string;
  className: string;
  onDone: (name: string | undefined, unchanged: boolean) => void;
}) {
  const done = useRef(false);
  // The name as it opened: a later title does not count as typed.
  const [opened] = useState(initial);
  const finish = (name: string | undefined) => {
    if (done.current) return;
    done.current = true;
    onDone(name, name !== undefined && name.trim() === opened.trim());
  };
  return (
    <input
      // oxlint-disable-next-line jsx-a11y/no-autofocus -- the field opens on the user's request
      autoFocus
      aria-label="Tab name"
      defaultValue={opened}
      maxLength={MAX_TAB_NAME_BYTES}
      className={cx(
        "h-6 min-w-0 rounded border border-focus-border bg-surface-1 px-1.5 text-[13px] text-foreground outline-none",
        className,
      )}
      onClick={(event) => event.stopPropagation()}
      onFocus={(event) => event.currentTarget.select()}
      onKeyDown={(event) => {
        event.stopPropagation();
        if (event.nativeEvent.isComposing) return;
        if (event.key === "Enter") {
          event.preventDefault();
          finish(event.currentTarget.value);
        } else if (event.key === "Escape") {
          event.preventDefault();
          finish(undefined);
        }
      }}
      onBlur={(event) => finish(event.currentTarget.value)}
    />
  );
}
