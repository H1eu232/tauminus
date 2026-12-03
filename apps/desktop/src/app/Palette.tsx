// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

/* oxlint-disable jsx-a11y/prefer-tag-over-role -- The editable combobox needs grouped options with separate targets and shortcuts. */

import {
  type KeyboardEvent,
  useEffect,
  useId,
  useRef,
  useState,
  useSyncExternalStore,
} from "react";
import { flushSync } from "react-dom";

import { Dialog } from "@/design/Dialog.tsx";
import { IconButton } from "@/design/Button.tsx";
import { Close, Search, Settings } from "@/design/icons.tsx";
import { composing } from "@/design/focus.ts";
import { displayChord } from "@/features/keymap/keymap.ts";

import { useKeymap } from "./use-keymap.ts";

import { groupCommands } from "./command-match.ts";
import { type Command, runCommand } from "./commands.ts";
import { Icon } from "./icons.tsx";
import { paletteCommands } from "./palette-commands.ts";
import type { AppShell, PaletteScope } from "./shell.ts";

const noSubscribe = () => () => {};

export function Palette({ shell }: { shell: AppShell }) {
  const { paletteOpen, paletteScope } = useSyncExternalStore(shell.subscribe, shell.getState);
  const [recent, setRecent] = useState<string[]>([]);
  return paletteOpen ? (
    <PaletteDialog
      key={paletteScope}
      shell={shell}
      scope={paletteScope}
      recent={recent}
      noteRecent={(id) =>
        setRecent((previous) => [id, ...previous.filter((item) => item !== id)].slice(0, 5))
      }
    />
  ) : null;
}

function PaletteDialog({
  shell,
  scope,
  recent,
  noteRecent,
}: {
  shell: AppShell;
  scope: PaletteScope;
  recent: readonly string[];
  noteRecent: (id: string) => void;
}) {
  const [query, setQuery] = useState("");
  const [selectedId, setSelectedId] = useState<string>();
  const [reason, setReason] = useState<string>();
  const listId = useId();
  const selectedRef = useRef<HTMLButtonElement>(null);
  const { tabs } = useSyncExternalStore(shell.workspace.subscribe, shell.workspace.getSnapshot);
  const { view } = useSyncExternalStore(shell.hosts.subscribe, shell.hosts.getSnapshot);
  const snippets = useSyncExternalStore(shell.snippets?.subscribe ?? noSubscribe, () =>
    shell.snippets?.getSnapshot(),
  );
  useSyncExternalStore(shell.forwards?.subscribe ?? noSubscribe, () =>
    shell.forwards?.getSnapshot(),
  );

  const projects = useSyncExternalStore(shell.projects.subscribe, shell.projects.getSnapshot);
  const names = useSyncExternalStore(shell.tabNames.subscribe, shell.tabNames.getSnapshot);
  const keymap = useKeymap(shell);
  const projectStatus =
    projects.status === "loading"
      ? "Loading projects…"
      : projects.status === "failed"
        ? "Saved projects could not be loaded."
        : undefined;
  const status = reason ?? projectStatus;
  const scoped = scope === "projects";
  const commands = paletteCommands(
    shell,
    scope,
    tabs,
    view.hosts,
    projects.projects,
    names,
    snippets?.snippets ?? [],
  );
  const groups = groupCommands(commands, query, scoped ? [] : recent).map(
    ({ group, rows }, index) => ({
      group,
      headingId: `${listId}-group-${index}`,
      rows: rows.map((row) => ({
        ...row,
        id: `${listId}-${group === "Recent" ? "recent-" : ""}${encodeURIComponent(row.command.id)}`,
      })),
    }),
  );
  const rows = groups.flatMap((section) => section.rows);
  const selected = rows.find((row) => row.id === selectedId) ?? rows[0];

  const activeId = selected?.id;
  useEffect(() => {
    if (activeId) selectedRef.current?.scrollIntoView({ block: "nearest" });
  }, [activeId]);

  const close = () => shell.setPaletteOpen(false);
  const run = (command: Command) => {
    const result = runCommand(command, () => {
      // Close the modal and return focus before the command can open another dialog.
      flushSync(() => {
        noteRecent(command.id);
        close();
      });
      shell.activeController()?.focus();
    });
    if (result.status === "unavailable") setReason(result.reason);
  };
  const onKeyDown = (event: KeyboardEvent<HTMLInputElement>) => {
    if (composing(event.nativeEvent) || event.altKey || event.ctrlKey || event.metaKey) return;
    if (event.key === "ArrowDown" || event.key === "ArrowUp") {
      event.preventDefault();
      if (!selected) return;
      const offset = event.key === "ArrowDown" ? 1 : -1;
      const index = rows.indexOf(selected);
      setSelectedId(rows[(index + offset + rows.length) % rows.length]?.id);
      setReason(undefined);
    } else if (event.key === "Enter") {
      event.preventDefault();
      if (selected) run(selected.command);
    }
  };

  return (
    <Dialog
      size="palette"
      anchor="top"
      bare
      label={scoped ? "Find a project or tab" : "Command palette"}
      className="command-palette"
      onClose={close}
      footer={
        <div className="w-full text-[11px] text-muted">
          <output className="block">{status}</output>
          {!status && (
            <div aria-hidden="true" className="flex flex-wrap items-center gap-x-4 gap-y-1">
              <span className="flex items-center gap-1">
                <kbd className="kbd">↑</kbd>
                <kbd className="kbd">↓</kbd> Move
              </span>
              <span className="flex items-center gap-1">
                <kbd className="kbd">Enter</kbd> Run
              </span>
              <span className="flex items-center gap-1">
                <kbd className="kbd">Esc</kbd> Close
              </span>
            </div>
          )}
        </div>
      }
    >
      <div className="flex shrink-0 items-center gap-2 border-b border-line px-4">
        <Search className="size-4 shrink-0 text-muted" />
        <input
          data-autofocus
          role="combobox"
          aria-label={scoped ? "Find a project or tab" : "Search commands"}
          aria-autocomplete="list"
          aria-expanded="true"
          aria-controls={listId}
          aria-activedescendant={selected?.id}
          placeholder={scoped ? "Find a project or tab…" : "Type a command, host or project…"}
          className="h-12 min-w-0 flex-1 bg-transparent text-[15px] outline-none placeholder:text-muted focus-visible:outline-none pointer-coarse:text-[length:var(--tm-touch-field-text)]"
          value={query}
          onChange={(event) => {
            setQuery(event.target.value);
            setSelectedId(undefined);
            setReason(undefined);
          }}
          onKeyDown={onKeyDown}
        />
        <IconButton label="Close" icon={<Close />} onClick={close} />
      </div>
      <div
        id={listId}
        role="listbox"
        aria-label={scoped ? "Projects and tabs" : "Commands"}
        className="min-h-0 flex-1 overflow-y-auto p-1.5 [scroll-padding-block:6px]"
      >
        {groups.map(({ group, headingId, rows: items }) => (
          <div key={group} role="group" aria-labelledby={headingId}>
            <div id={headingId} className="px-3 pt-1.5 pb-0.5 text-[11px] font-semibold text-muted">
              {group}
            </div>
            {items.map(({ command, id, reason: unavailable }) => {
              const chord = keymap.chords(command.id)[0];
              const active = id === selected?.id;
              return (
                <button
                  type="button"
                  tabIndex={-1}
                  key={id}
                  id={id}
                  ref={active ? selectedRef : undefined}
                  role="option"
                  aria-selected={active}
                  aria-disabled={unavailable !== undefined ? true : undefined}
                  className="flex min-h-9 w-full cursor-pointer items-center gap-2 rounded-lg px-3 py-1 text-left text-[13px] text-foreground aria-disabled:text-muted aria-selected:bg-accent-soft pointer-coarse:min-h-[var(--tm-touch-target)]"
                  onMouseDown={(event) => event.preventDefault()}
                  onPointerMove={() => {
                    if (!active) {
                      setSelectedId(id);
                      setReason(undefined);
                    }
                  }}
                  onClick={() => {
                    setSelectedId(id);
                    run(command);
                  }}
                >
                  <CommandIcon command={command} />
                  <span className="min-w-0 flex-1">
                    <span className="block truncate">{command.label}</span>
                    {unavailable && (
                      <span className="block text-[11px] text-muted italic">{unavailable}</span>
                    )}
                  </span>
                  {command.target && (
                    <span className="max-w-[40%] truncate text-[11px] text-muted">
                      {command.target}
                    </span>
                  )}
                  {chord && (
                    <kbd className="kbd shrink-0">{displayChord(chord, shell.platform)}</kbd>
                  )}
                </button>
              );
            })}
          </div>
        ))}
      </div>
      {!rows.length && !projectStatus && (
        <output className="block px-3 py-6 text-center text-[13px] text-muted">
          {query.trim() ? (
            <>
              No {scoped ? "project or tab" : "command or project"} matches “{query.trim()}”.{" "}
              {scoped ? "Try a project or tab name." : "Try a host name, a project, or “terminal”."}
            </>
          ) : (
            "No projects or tabs are open."
          )}
        </output>
      )}
    </Dialog>
  );
}

function CommandIcon({ command }: { command: Command }) {
  const className = "size-4 shrink-0 text-muted";
  if (command.group === "Settings") return <Settings className={className} />;
  if (command.id.startsWith("nav.host.") || command.id === "hosts.add") {
    return <Icon name="server" className={className} />;
  }
  const icon = {
    Navigate: "command",
    "Terminal & agents": "terminal",
    "Project & sessions": "folder",
    "Host tools": "plug",
  } as const;
  return <Icon name={icon[command.group]} className={className} />;
}
