// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

// The tab strip above the work area: the tabs of the shown project only,
// each with its menu and Close button, then New tab and Split pane. A
// vertical wheel scrolls the strip sideways; the selected tab is kept in
// view. Tabs reorder by drag and drop within the strip, and the order is
// saved with the workspace (ADR 0042).

import {
  type KeyboardEvent,
  useCallback,
  useEffect,
  useRef,
  useState,
  useSyncExternalStore,
} from "react";

import { IconButton } from "@/design/Button.tsx";
import { cx } from "@/design/cx.ts";
import {
  type IconProps,
  AsksInput,
  Close,
  Dot,
  Info,
  Layers,
  Maximize,
  More,
  Pencil,
  Plus,
  RemoteMark,
  Restore,
  SerialMark,
  Share,
  SplitPane,
  TerminalMark,
  Warning,
} from "@/design/icons.tsx";
import { type MenuEntry, Menu, useMenu } from "@/design/Menu.tsx";
import { Pill } from "@/design/Pill.tsx";
import { displayChord } from "@/features/keymap/keymap.ts";
import { type Activity, mostUrgent } from "@/features/terminal/controller.ts";
import type { AppShell } from "@/app/shell.ts";

import { paneIds } from "./layout.ts";
import { type OriginKind, tabOriginOf } from "./origin.ts";
import { MAX_TAB_NAME_BYTES, type Tab } from "./workspace.ts";

/** Why Share session is unavailable (D23). */
export const NO_RELAY = "Sharing needs a relay, which this build does not have";
export const ONE_PANE = "Only one pane in this tab";
export const ONE_PANE_CLOSE = "Only one pane; close the tab instead";

/** Each mark has its own shape and name, so none is told apart by color alone (D29). */
const MARKS: Record<
  Exclude<Activity, "idle">,
  { label: string; icon: (id: string) => React.ReactNode }
> = {
  unread: {
    label: "New output",
    icon: (id) => (
      <Dot {...named(id, "New output")} weight="fill" size={8} className="text-accent" />
    ),
  },
  waiting: {
    label: "Asks for input",
    icon: (id) => (
      <AsksInput
        {...named(id, "Asks for input")}
        weight="fill"
        size={12}
        className="text-status-attention"
      />
    ),
  },
  error: {
    label: "Error",
    icon: (id) => (
      <Warning {...named(id, "Error")} weight="fill" size={12} className="text-danger" />
    ),
  },
};

/** The origin marks: each kind its own shape, with its words as the name. */
const ORIGIN_ICONS: Record<OriginKind, (props: IconProps) => React.ReactNode> = {
  tmux: (props) => <Layers {...props} />,
  serial: (props) => <SerialMark {...props} />,
  remote: (props) => <RemoteMark {...props} />,
};

/** The production mark's name: the pill reads prod, this says what it means. */
export const PROD_LABEL = "Production host, commands are checked before they run";

/** An icon read as an image with a name, for the marks that carry meaning. */
function named(id: string, label: string) {
  return { id, role: "img", "aria-hidden": false, "aria-label": label } as const;
}

interface TabStripProps {
  shell: AppShell;
}

export function TabStrip({ shell }: TabStripProps) {
  const { workspace } = shell;
  const { tabs: all, activeTabId } = useSyncExternalStore(
    workspace.subscribe,
    workspace.getSnapshot,
  );
  const names = useSyncExternalStore(shell.tabNames.subscribe, shell.tabNames.getSnapshot);
  const { maximized } = useSyncExternalStore(shell.subscribe, shell.getState);
  const active = all.find((t) => t.id === activeTabId);
  // Read from `all`, so a change to any tab of the strip renders it again.
  const group = active ? workspace.groupKey(active) : undefined;
  const tabs = group === undefined ? [] : all.filter((t) => workspace.groupKey(t) === group);
  const [renaming, setRenaming] = useState<string | undefined>();
  const [dragged, setDragged] = useState<string | undefined>();
  const list = useRef<HTMLDivElement>(null);

  // The selected tab stays in view, however far the strip scrolled: when
  // the selection changes, when tabs move or are renamed, when the strip
  // narrows with the window, and when a tab grows.
  const order = tabs.map((t) => `${t.id}\u0000${names.get(t.id) ?? ""}`).join("\u0001");
  useEffect(() => {
    const el = list.current;
    if (activeTabId === undefined || !el) return undefined;
    const reveal = () =>
      el
        .querySelector<HTMLElement>(`[data-tab-wrap="${activeTabId}"]`)
        ?.scrollIntoView?.({ block: "nearest", inline: "nearest" });
    reveal();
    if (typeof ResizeObserver === "undefined") return undefined;
    // A tab that grows, as when it gains a mark, can push the selection out
    // without the strip changing size, so each tab is watched too. O(t).
    const observer = new ResizeObserver(reveal);
    observer.observe(el);
    for (const wrapper of el.querySelectorAll("[data-tab-wrap]")) observer.observe(wrapper);
    return () => observer.disconnect();
    // oxlint-disable-next-line react/exhaustive-effect-dependencies -- `order` is the trigger: tabs moved or renamed
  }, [activeTabId, order]);

  const focusTab = (tabId: string) =>
    list.current?.querySelector<HTMLElement>(`[role="tab"][data-tab-id="${tabId}"]`)?.focus();

  const onKeyDown = (event: KeyboardEvent<HTMLElement>, index: number) => {
    const to =
      event.key === "ArrowRight"
        ? index + 1
        : event.key === "ArrowLeft"
          ? index - 1
          : event.key === "Home"
            ? 0
            : event.key === "End"
              ? tabs.length - 1
              : undefined;
    if (to !== undefined && tabs.length > 0) {
      event.preventDefault();
      const next = tabs[(to + tabs.length) % tabs.length];
      if (next) focusTab(next.id);
    }
  };

  const newTabHint = shell.keymap.chords("tab.new")[0];
  const splitReason = shell.commands.unavailableReason("pane.splitRight");
  const splitChord = shell.keymap.chords("pane.splitRight")[0];
  return (
    <div className="flex h-10 min-w-0 shrink-0 items-stretch border-b border-line bg-background pr-1.5 pl-1.5 text-[13px] select-none">
      <div
        ref={list}
        role="tablist"
        aria-label="Terminal tabs"
        data-testid="tab-strip"
        className="flex min-w-0 flex-1 items-end gap-0.5 overflow-x-auto overflow-y-hidden pt-1.5 [scrollbar-width:none]"
        onWheel={(event) => {
          // A vertical wheel scrolls the strip sideways; the page never does.
          const el = event.currentTarget;
          if (Math.abs(event.deltaY) > Math.abs(event.deltaX) && el.scrollWidth > el.clientWidth) {
            el.scrollLeft += event.deltaY;
          }
        }}
      >
        {tabs.map((tab, index) => (
          <TabItem
            key={tab.id}
            shell={shell}
            tab={tab}
            name={names.get(tab.id) || "Terminal"}
            selected={tab.id === activeTabId}
            maximized={maximized === tab.id}
            renaming={renaming === tab.id}
            dragging={dragged !== undefined}
            onRename={() => setRenaming(tab.id)}
            onRenamed={(name) => {
              if (name !== undefined) workspace.renameTab(tab.id, name);
              setRenaming(undefined);
              requestAnimationFrame(() => focusTab(tab.id));
            }}
            onKeyDown={(event) => onKeyDown(event, index)}
            onDragStart={() => setDragged(tab.id)}
            onDragEnd={() => setDragged(undefined)}
            onDrop={() => {
              if (dragged) workspace.moveTabTo(dragged, tab.id);
              setDragged(undefined);
            }}
          />
        ))}
      </div>
      <div className="flex shrink-0 items-center gap-0.5 pl-1">
        <IconButton
          size="sm"
          label="New tab"
          icon={<Plus />}
          {...(newTabHint
            ? { kbd: `${displayChord(newTabHint, shell.platform)} for a local terminal` }
            : {})}
          onClick={() => void shell.newTabHere()}
        />
        <IconButton
          size="sm"
          label="Split pane"
          icon={<SplitPane />}
          {...(splitReason ? { disabled: true, reason: splitReason } : {})}
          {...(splitChord ? { kbd: displayChord(splitChord, shell.platform) } : {})}
          onClick={() => shell.commands.run("pane.splitRight")}
        />
      </div>
    </div>
  );
}

const withHint = (hint: string | undefined) => (hint ? { hint } : {});

interface TabItemProps {
  shell: AppShell;
  tab: Tab;
  name: string;
  selected: boolean;
  maximized: boolean;
  renaming: boolean;
  /** A tab of this strip is being dragged. */
  dragging: boolean;
  onRename: () => void;
  /** The rename ended: with the typed name, or `undefined` when cancelled. */
  onRenamed: (name: string | undefined) => void;
  onKeyDown: (event: KeyboardEvent<HTMLElement>) => void;
  onDragStart: () => void;
  onDragEnd: () => void;
  onDrop: () => void;
}

function TabItem({
  shell,
  tab,
  name,
  selected,
  maximized,
  renaming,
  dragging,
  onRename,
  onRenamed,
  onKeyDown,
  onDragStart,
  onDragEnd,
  onDrop,
}: TabItemProps) {
  const { workspace } = shell;
  const menu = useMenu();
  // The most urgent thing that happened in any of its panes while hidden.
  const subscribePanes = useCallback(
    (listener: () => void) => {
      const stops = paneIds(tab.root).map(
        (id) => workspace.terminal(id)?.subscribe(listener) ?? (() => {}),
      );
      return () => {
        for (const stop of stops) stop();
      };
    },
    [workspace, tab.root],
  );
  const activity = useSyncExternalStore(subscribePanes, () =>
    mostUrgent(paneIds(tab.root).map((id) => workspace.terminal(id)?.getActivity() ?? "idle")),
  );
  const mark = selected || activity === "idle" ? undefined : MARKS[activity];
  const markId = `tab-mark-${tab.id}`;
  // Marked when any of its panes is on a production host, not just the focused one.
  const subscribeGuards = useCallback(
    (listener: () => void) => {
      const stops = paneIds(tab.root).map(
        (id) => workspace.terminal(id)?.subscribeGuard(listener) ?? (() => {}),
      );
      return () => {
        for (const stop of stops) stop();
      };
    },
    [workspace, tab.root],
  );
  const guarded = useSyncExternalStore(subscribeGuards, () =>
    paneIds(tab.root).some((id) => workspace.terminal(id)?.guarded ?? false),
  );
  const prodId = `tab-prod-${tab.id}`;
  const originId = `tab-origin-${tab.id}`;
  // A pane's session kind never changes, so the origin follows the layout
  // and the host the tab is shown under.
  const origin = tabOriginOf(
    paneIds(tab.root).map((id) => workspace.terminal(id)?.spec),
    shell.tabPlace(tab).host,
  );
  // The tab's name overrides what it holds, so the marks describe it.
  const described = [
    origin ? originId : undefined,
    guarded ? prodId : undefined,
    mark ? markId : undefined,
  ]
    .filter(Boolean)
    .join(" ");

  const split = tab.root.kind === "split";
  const chord = (action: Parameters<typeof shell.keymap.chords>[0]) => {
    const first = shell.keymap.chords(action)[0];
    return first ? displayChord(first, shell.platform) : undefined;
  };
  const closeChord = chord("tab.close");
  const showFirst = (then: () => void) => () => {
    workspace.activateTab(tab.id);
    then();
  };
  const items: MenuEntry[] = [
    {
      label: maximized ? "Restore panes" : "Maximise pane",
      icon: maximized ? <Restore /> : <Maximize />,
      ...(split ? { run: showFirst(() => shell.toggleMaximize(tab.id)) } : { reason: ONE_PANE }),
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

  return (
    <div
      role="presentation"
      data-tab-wrap={tab.id}
      data-selected={selected}
      data-guarded={guarded}
      draggable={!renaming}
      className={cx(
        "group relative flex h-full max-w-[220px] min-w-0 shrink-0 items-center rounded-t-lg transition-colors",
        selected
          ? "bg-terminal text-foreground shadow-[inset_0_1px_0_var(--line-strong),inset_1px_0_0_var(--line),inset_-1px_0_0_var(--line)]"
          : "text-muted hover:bg-hover hover:text-foreground",
      )}
      onDragStart={(event) => {
        event.dataTransfer.effectAllowed = "move";
        // Some engines start no drag without data.
        event.dataTransfer.setData("text/plain", name);
        onDragStart();
      }}
      onDragEnd={onDragEnd}
      onDragOver={(event) => {
        if (dragging) event.preventDefault();
      }}
      onDrop={(event) => {
        event.preventDefault();
        onDrop();
      }}
    >
      {guarded && (
        <span
          aria-hidden="true"
          className="pointer-events-none absolute inset-x-0 top-0 h-0.5 rounded-t-lg bg-prod"
        />
      )}
      {renaming ? (
        <RenameField
          initial={tab.name ?? name}
          // Kept as it opened, a name read from the pane is not frozen into the
          // tab, even when the program changed its title meanwhile.
          onDone={(typed, unchanged) =>
            onRenamed(unchanged && tab.name === undefined ? undefined : typed)
          }
        />
      ) : (
        <button
          type="button"
          role="tab"
          id={`tab-${tab.id}`}
          data-tab-id={tab.id}
          data-activity={activity}
          aria-selected={selected}
          aria-label={name}
          aria-describedby={described || undefined}
          tabIndex={selected ? 0 : -1}
          data-tip={name}
          className="flex h-full min-w-0 flex-1 items-center gap-2 pr-1 pl-3 outline-none focus-visible:ring-2 focus-visible:ring-focus-border focus-visible:ring-inset"
          {...menu.triggerProps}
          onClick={() => {
            workspace.activateTab(tab.id);
            shell.focusActivePane();
          }}
          // After the frame in which the click focuses the pane, or the
          // field would open and at once lose its focus to the pane.
          onDoubleClick={() => requestAnimationFrame(onRename)}
          // A middle press would start the browser's autoscroll.
          onMouseDown={(event) => {
            if (event.button === 1) event.preventDefault();
          }}
          onAuxClick={(event) => {
            if (event.button === 1) {
              event.preventDefault();
              shell.requestCloseTab(tab.id);
            }
          }}
          onKeyDown={(event) => {
            menu.triggerProps.onKeyDown(event);
            if (event.defaultPrevented) return;
            if (event.key === "F2") {
              event.preventDefault();
              onRename();
            } else if (event.key === "Enter" || event.key === " ") {
              event.preventDefault();
              workspace.activateTab(tab.id);
              shell.focusActivePane();
            } else {
              onKeyDown(event);
            }
          }}
        >
          <TerminalMark
            className={cx("size-3.5 shrink-0", selected ? "text-accent" : "text-faint")}
          />
          <span className="min-w-0 flex-1 truncate">{name}</span>
          {origin && (
            <span
              data-tip={origin.label}
              data-origin={origin.kind}
              className="flex size-3.5 shrink-0 items-center justify-center text-faint"
            >
              {ORIGIN_ICONS[origin.kind]({ size: 13, ...named(originId, origin.label) })}
            </span>
          )}
          {guarded && (
            <span data-tip={PROD_LABEL} data-prod className="flex shrink-0">
              <Pill tone="prod">prod</Pill>
              <span id={prodId} className="sr-only">
                {PROD_LABEL}
              </span>
            </span>
          )}
          {mark && (
            <span
              data-tip={mark.label}
              data-mark={activity}
              className="flex size-3 shrink-0 items-center justify-center"
            >
              {mark.icon(markId)}
            </span>
          )}
        </button>
      )}
      <span
        className={cx(
          "flex shrink-0 items-center pr-1",
          selected
            ? "opacity-100"
            : "opacity-0 group-focus-within:opacity-100 group-hover:opacity-100 has-[[aria-expanded=true]]:opacity-100 pointer-coarse:opacity-100",
        )}
      >
        <IconButton
          size="sm"
          tabIndex={selected ? 0 : -1}
          label={`More actions for ${name}`}
          icon={<More />}
          {...menu.buttonProps}
        />
        <IconButton
          size="sm"
          tabIndex={selected ? 0 : -1}
          label={`Close ${name}`}
          icon={<Close />}
          {...(closeChord ? { kbd: closeChord } : {})}
          onClick={() => shell.requestCloseTab(tab.id)}
        />
      </span>
      {menu.at && (
        <Menu
          x={menu.at.x}
          y={menu.at.y}
          label={`Actions for ${name}`}
          items={items}
          onClose={menu.close}
          opener={menu.at.opener}
        />
      )}
    </div>
  );
}

/**
 * The tab's name as a field: Enter or leaving keeps it, Escape drops it.
 * `onDone` also says whether the name is the one the field opened with.
 */
function RenameField({
  initial,
  onDone,
}: {
  initial: string;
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
      className="mx-2 h-6 w-36 min-w-0 rounded border border-focus-border bg-surface-1 px-1.5 text-[13px] text-foreground outline-none"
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
