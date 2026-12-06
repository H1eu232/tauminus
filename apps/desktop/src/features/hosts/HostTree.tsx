// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

// The Hosts region's tree (spec 7.4, 7.5): This computer and the saved
// hosts, their projects under a faint guide, and a project's tabs under
// the project. A click on a host shows or hides its projects; a click on
// a project selects it; only a project's chevron shows or hides its tabs.
// Opening or closing a branch closes no tab and no session.
//
// The rows are one flat list of treeitems with their level, place and set
// size, so the tree reads as a tree and a virtual list can drop the rows
// out of view: above 500 visible rows only the rows in view, plus a few,
// are in the DOM. One row takes focus (roving tabindex); Up, Down, Left,
// Right, Home and End move it, also from a row's buttons, and Enter and
// Space act on it. The buttons in a row stay out of the tab order: the
// menu key opens a row's menu and Left and Right do what its chevron
// does, so the tree is one tab stop. The focused row stays in the DOM when
// it scrolls out of the virtual slice, and when it vanishes, as a collapse
// hides it, its nearest shown ancestor takes over.
//
// The tree selects one row at most (aria-selected): the selected project,
// which Enter or a click on a project sets. The tab the workspace shows is
// marked current (aria-current="page"), as it stays shown while its
// project is selected or another project is picked.
//
// A tab outside a listed project shows under its host in a place row (No
// project or Missing project), so no tab drops out of the tree (rule S6).

import {
  type KeyboardEvent,
  type PointerEvent as ReactPointerEvent,
  type ReactNode,
  type RefObject,
  useEffect,
  useEffectEvent,
  useId,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
  useSyncExternalStore,
} from "react";
import { flushSync } from "react-dom";

import { Button, IconButton, Spinner } from "@/design/Button.tsx";
import { cx } from "@/design/cx.ts";
import { describedBy } from "@/design/reason.tsx";
import {
  ChevronRight,
  Folder,
  FolderPlus,
  HerdrMark,
  Layers,
  LinuxMark,
  MacMark,
  More,
  Plus,
  Server,
  TerminalMark,
  Warning,
  WindowsMark,
} from "@/design/icons.tsx";
import { type MenuProps, useMenu } from "@/design/Menu.tsx";
import { Pill } from "@/design/Pill.tsx";
import { TabRenameField } from "@/features/workspace/TabActions.tsx";
import type { HostMoveTarget, ProjectView } from "@/ipc/index.ts";
import type { LocalOs } from "@/app/shell.ts";

import {
  type HostNode,
  type PlaceKind,
  type Row,
  type TabRef,
  firstVisible,
  indexTree,
  keyAction,
  projectsOf,
  rowOffsets,
  treeRows,
} from "./host-tree.ts";
import { type MoveOutcome, reorderAnnouncement } from "./reorder.ts";
import type { AvatarStore } from "./avatar-store.ts";
import { ProjectIcon } from "./ProjectIcon.tsx";
import {
  type SessionIndex,
  type SessionList,
  type SessionRef,
  sessionAttachReason,
  sessionDetail,
} from "./session-rows.ts";
import type { TreeState } from "./tree-state.ts";
import { useTreeReorder } from "./use-tree-reorder.ts";

/** Above this many visible rows only the rows in view are in the DOM. */
export const VIRTUAL_AT = 500;
/** Rows kept above and below the view, so a fast scroll shows no gap. */
const OVERSCAN = 10;
/** The view's height before it is measured. */
const FALLBACK_HEIGHT = 800;

/** The names of the place rows under a host. */
export const PLACE_LABEL: Readonly<Record<PlaceKind, string>> = {
  none: "No project",
  missing: "Missing project",
};

const COARSE_QUERY = "(pointer: coarse)";

/** Follows the pointer kind, which changes when a touch screen is attached or detached. */
function subscribeCoarse(listener: () => void): () => void {
  const query = window.matchMedia?.(COARSE_QUERY);
  query?.addEventListener("change", listener);
  return () => query?.removeEventListener("change", listener);
}

const coarseNow = () => window.matchMedia?.(COARSE_QUERY).matches ?? false;

/** A tab's title as its terminal keeps it. */
export interface TitleSource {
  subscribe: (listener: () => void) => () => void;
  readonly title: string;
  readonly defaultTitle: string;
}

export interface HostTreeProps {
  hosts: readonly HostNode[];
  projects: readonly ProjectView[];
  tabs: readonly TabRef[];
  tree: TreeState;
  /** Tabs that hold a tmux pane. */
  sessionTabs?: ReadonlySet<string>;
  /** The discovered sessions of each host: proposed under their project, or waiting. */
  sessions?: SessionIndex;
  /** Tabs whose session the last scan no longer lists: they stay, marked lost. */
  lostTabs?: ReadonlySet<string>;
  /** Whether a host with no project shows Add project; off while the projects are not in. */
  addProject?: boolean;
  /** Why tabs sit in Missing project: the project was removed, or the list is not in. */
  missingReason?: string;
  activeTab: string | undefined;
  selectedProject: string | undefined;
  localOs: LocalOs;
  titleOf: (tabId: string) => TitleSource | undefined;
  onSelectProject: (project: ProjectView) => void;
  onActivateTab: (tabId: string) => void;
  onNewTerminal: (project: ProjectView) => void;
  /**
   * Attaches a session by its verified key: in `project`'s tabs for a proposed
   * row, in the host's own tabs for one that waits. Nothing is stored.
   */
  onAssignSession?: (session: SessionRef) => void;
  onAttachSession?: (session: SessionRef, project: ProjectView | undefined) => void;
  /** Shows the next page of a host's proposed sessions or of its Unassigned list. */
  onShowMoreSessions?: (host: HostNode, list: SessionList) => void;
  /** Opens Add project with the host chosen. */
  onAddProject: (host: HostNode) => void;
  /** Scans the host's sessions again, from the note a failed scan leaves. */
  onRetryScan?: (host: HostNode) => void;
  /** Clears any host filter before a reveal scrolls to the tab. */
  onRevealStart?: () => void;
  /** A reveal asked for a tab that has no row. */
  onRevealMissed?: (tabId: string) => void;
  renderHostMenu: (host: HostNode, menu: MenuPresentation) => ReactNode;
  renderHostStatus?: (host: HostNode, descriptionId: string) => ReactNode;
  renderProjectMenu?: (project: ProjectView, host: HostNode, menu: MenuPresentation) => ReactNode;
  renderTabMenu?: (tabId: string, menu: MenuPresentation, rename: () => void) => ReactNode;
  renderSessionMenu?: (
    session: SessionRef,
    project: ProjectView | undefined,
    menu: MenuPresentation,
  ) => ReactNode;
  onRenameTab?: (id: string, name: string, unchanged: boolean) => void;
  /** Moves a saved host relative to another host (or after This computer). Absent disables host reorder. */
  onMoveHost?:
    | ((
        id: string,
        target: HostMoveTarget,
      ) => Promise<MoveOutcome | undefined> | MoveOutcome | undefined)
    | undefined;
  /** Moves a saved host one step up/down by keyboard; falls back to `onMoveHost` when omitted. */
  onStepHost?:
    | ((id: string, delta: -1 | 1) => Promise<MoveOutcome | undefined> | MoveOutcome | undefined)
    | undefined;
  /** Moves a stored project before/after `targetId` (or after Home when `null`). Absent disables project reorder. */
  onMoveProject?:
    | ((
        id: string,
        targetId: string | null,
        after: boolean,
      ) => Promise<MoveOutcome | undefined> | MoveOutcome | undefined)
    | undefined;
  /** Moves a stored project one step up/down by keyboard; falls back to `onMoveProject` when omitted. */
  onStepProject?:
    | ((id: string, delta: -1 | 1) => Promise<MoveOutcome | undefined> | MoveOutcome | undefined)
    | undefined;
  /** Each project's forge mark and owner avatar; absent: the folder icon. */
  avatars?: AvatarStore;
}

const NO_TMUX: ReadonlySet<string> = new Set();
const NO_SESSIONS: SessionIndex = new Map();
const noop = () => {};

/** The event started in the row's own DOM, not in a portal it renders. */
function inRow(event: { currentTarget: Element; target: EventTarget }): boolean {
  return event.target instanceof Node && event.currentTarget.contains(event.target);
}

/**
 * The event started on a button inside the row. A disabled button runs no
 * handler of its own, so the row has to tell its click from a click on it.
 */
function onButton(event: { currentTarget: Element; target: EventTarget }): boolean {
  const button = event.target instanceof Element ? event.target.closest("button") : null;
  return button !== null && event.currentTarget.contains(button);
}

/** The keys of the row at `at` and of its ancestors, nearest first. O(depth). */
function pathOf(rows: readonly Row[], at: number): string[] {
  const path: string[] = [];
  for (let i = at; i >= 0; i = rows[i]?.parent ?? -1) {
    const row = rows[i];
    if (!row) break;
    path.push(row.key);
  }
  return path;
}

export function HostTree({
  hosts,
  projects,
  tabs,
  tree,
  sessionTabs = NO_TMUX,
  sessions = NO_SESSIONS,
  lostTabs = NO_TMUX,
  addProject = true,
  missingReason = "The project of these tabs is not in the list",
  activeTab,
  selectedProject,
  localOs,
  titleOf,
  onSelectProject,
  onActivateTab,
  onNewTerminal,
  onAttachSession,
  onAssignSession,
  onShowMoreSessions,
  onAddProject,
  onRetryScan,
  onRevealStart = noop,
  onRevealMissed = noop,
  renderHostMenu,
  renderHostStatus,
  renderProjectMenu,
  renderTabMenu,
  renderSessionMenu,
  onRenameTab,
  onMoveHost,
  onStepHost,
  onMoveProject,
  onStepProject,
  avatars,
}: HostTreeProps) {
  const open = useSyncExternalStore(tree.subscribe, tree.getSnapshot);
  const index = useMemo(() => indexTree(projects, tabs), [projects, tabs]);
  const rows = useMemo(
    () => treeRows(hosts, index, (key) => open.isOpen(key), { sessionTabs, addProject, sessions }),
    [hosts, index, open, sessionTabs, addProject, sessions],
  );
  // Row index and lookup by key, for the tab stop, keys and drag hit-testing. O(V) per change.
  const at = useMemo(() => new Map(rows.map((row, i) => [row.key, i])), [rows]);
  const rowsByKey = useMemo(() => new Map(rows.map((row) => [row.key, row])), [rows]);
  const box = useRef<HTMLDivElement>(null);
  const notesId = useId();
  const [view, setView] = useState({ top: 0, height: 0 });
  const [announcement, setAnnouncement] = useState("");
  const lastAnnouncement = useRef("");
  const pendingFocus = useRef<string | null>(null);
  const [movedSeq, setMovedSeq] = useState(0);
  const hasLocalHost = hosts.some((host) => host.id === null);

  const announce = (label: string, outcome: MoveOutcome, anchorOffset: number) => {
    const text = reorderAnnouncement(
      label,
      outcome.index + anchorOffset,
      outcome.total + anchorOffset,
    );
    if (text === lastAnnouncement.current) {
      setAnnouncement("");
      requestAnimationFrame(() => setAnnouncement(text));
    } else {
      lastAnnouncement.current = text;
      setAnnouncement(text);
    }
  };

  const drag = useTreeReorder({
    scroller: box,
    rows,
    rowsByKey,
    index,
    onMoveHost,
    onMoveProject,
    onAnnounce: announce,
    hasLocalHost,
    onMovedKey: noop,
  });
  // The focused row's key, and its ancestors' keys nearest first, as of
  // when it took the focus.
  const [focus, setFocus] = useState<{ key: string; path: readonly string[] } | undefined>();
  const focusKey = focus?.key;
  // A row had focus last; a row that vanishes then hands focus on.
  const hadFocus = useRef(false);

  // A coarse pointer makes every row taller; the virtual list must know.
  const coarse = useSyncExternalStore(subscribeCoarse, coarseNow);
  const virtual = rows.length > VIRTUAL_AT;
  const offsets = useMemo(() => (virtual ? rowOffsets(rows, coarse) : []), [rows, virtual, coarse]);
  let start = 0;
  let end = rows.length;
  if (virtual) {
    const height = view.height || FALLBACK_HEIGHT;
    start = Math.max(0, firstVisible(offsets, view.top) - OVERSCAN);
    end = Math.min(rows.length, firstVisible(offsets, view.top + height) + 1 + OVERSCAN);
  }

  // The row that holds the tab stop: the focused one; when it is gone, as
  // a collapse hides it, its nearest ancestor still shown; else the first.
  const focusShown = focusKey !== undefined && at.has(focusKey);
  let focusAt = focusKey === undefined ? undefined : at.get(focusKey);
  for (const key of focus?.path ?? []) {
    if (focusAt !== undefined) break;
    focusAt = at.get(key);
  }
  focusAt ??= 0;

  // The focused row is gone: when the focus went with it, its stand-in
  // takes the focus, and its onFocus then makes it the focused row.
  useLayoutEffect(() => {
    if (focusShown || !hadFocus.current) return;
    const active = document.activeElement;
    if (active !== null && active !== document.body) return;
    box.current?.querySelector<HTMLElement>('[role="treeitem"][tabindex="0"]')?.focus();
  });

  useEffect(() => {
    const el = box.current;
    if (!el) return undefined;
    const measure = () => setView({ top: el.scrollTop, height: el.clientHeight });
    measure();
    const observer = new ResizeObserver(measure);
    observer.observe(el);
    return () => observer.disconnect();
  }, []);

  // A scroll while the list draws every row records nothing, so the list
  // reads where it is scrolled to when it turns virtual. O(1).
  useLayoutEffect(() => {
    const el = box.current;
    if (virtual && el) setView({ top: el.scrollTop, height: el.clientHeight });
  }, [virtual]);

  // What the last render drew, for the handlers that run after a change.
  const drawn = useRef({ at, offsets });
  useLayoutEffect(() => {
    drawn.current = { at, offsets };
  });

  /**
   * Makes `key` the tab stop, brings its row into view and, when asked,
   * focuses it. A virtual list renders the row first: it scrolls to the
   * row's offset and renders before it looks for the row. Returns whether
   * the row exists.
   */
  const bringIntoView = (key: string, andFocus: boolean, before?: () => void): boolean => {
    // Renders any change of the tree first, such as the branches a reveal opened.
    flushSync(() => {
      before?.();
      setFocus((old) => ({ key, path: old?.key === key ? old.path : [] }));
    });
    const el = box.current;
    const row = drawn.current.at.get(key);
    if (!el || row === undefined) return false;
    const find = () => el.querySelector<HTMLElement>(`[data-key="${CSS.escape(key)}"]`);
    let node = find();
    const top = drawn.current.offsets[row];
    if (!node && top !== undefined) {
      el.scrollTop = Math.max(0, top - el.clientHeight / 2);
      flushSync(() => setView({ top: el.scrollTop, height: el.clientHeight }));
      node = find();
    }
    node?.scrollIntoView?.({ block: "nearest" });
    if (andFocus) node?.focus();
    return true;
  };

  // A reveal asks for a tab's row; the branches it opened render first.
  // One subscription per tree; the ref reads this render's handlers.
  const onReveal = useRef((_tabId: string) => {});
  useLayoutEffect(() => {
    onReveal.current = (tabId) => {
      if (!bringIntoView(`t:${tabId}`, false, onRevealStart)) onRevealMissed(tabId);
    };
  });
  useEffect(() => tree.onReveal((tabId) => onReveal.current(tabId)), [tree]);

  // After a keyboard reorder commits, keep focus on the moved row (even across virtual slices)
  // unless the user already moved focus to another row or to a control outside the tree.
  const canRefocusMoved = (key: string): boolean => {
    const el = box.current;
    const active = document.activeElement;
    if (active && active !== document.body) {
      if (!el?.contains(active)) return false;
      const activeRow =
        active instanceof Element ? active.closest<HTMLElement>("[data-key]") : null;
      if (activeRow) return activeRow.dataset["key"] === key;
    }
    return focusKey === undefined || focusKey === key;
  };
  const refocusMoved = useEffectEvent(() => {
    const key = pendingFocus.current;
    if (!key) return;
    pendingFocus.current = null;
    if (!canRefocusMoved(key)) return;
    const node = box.current?.querySelector<HTMLElement>(`[data-key="${CSS.escape(key)}"]`);
    if (node) {
      node.scrollIntoView?.({ block: "nearest" });
      node.focus();
      return;
    }
    // Outside the virtual slice: bringIntoView uses flushSync, so run it after commit.
    queueMicrotask(() => {
      if (canRefocusMoved(key)) bringIntoView(key, true);
    });
  });
  useLayoutEffect(() => {
    if (movedSeq === 0) return;
    refocusMoved();
  }, [movedSeq]);

  const moveTo = (to: number) => {
    const row = rows[to];
    if (row) bringIntoView(row.key, true);
  };

  const activate = (row: Row) => {
    switch (row.kind) {
      case "host":
        tree.toggle(row.key);
        return;
      case "project":
        onSelectProject(row.project);
        return;
      case "tab":
        onActivateTab(row.tab.id);
        return;
      case "newTerminal":
        onNewTerminal(row.project);
        return;
      case "addProject":
        onAddProject(row.host);
        return;
      case "note":
        // Enter on a failed scan's note is its Retry.
        if (row.discovery.kind === "failed") onRetryScan?.(row.host);
        return;
      case "session":
        onAttachSession?.(row.session, row.project);
        return;
      case "unassignedSession":
        onAttachSession?.(row.session, undefined);
        return;
      case "moreSessions":
        onShowMoreSessions?.(row.host, row.list);
        return;
      // The Unassigned list is no project: it is never selected, and Enter on
      // it does nothing.
      case "unassigned":
      case "place":
        return;
    }
  };

  const reorderByKey = (row: Row, delta: -1 | 1): boolean => {
    if (row.kind === "host" && (onStepHost || onMoveHost)) {
      if (row.host.id === null || row.host.gone !== undefined) return true;
      const id = row.host.id;
      const run = () => {
        if (onStepHost) return onStepHost(id, delta);
        const movable = hosts.filter((h) => h.id !== null && h.gone === undefined);
        const from = movable.findIndex((h) => h.id === id);
        const neighbor = movable[from + delta];
        if (!neighbor?.id || !onMoveHost) return undefined;
        return onMoveHost(
          id,
          delta < 0 ? { kind: "before", id: neighbor.id } : { kind: "after", id: neighbor.id },
        );
      };
      void Promise.resolve(run()).then(
        (outcome) => {
          if (!outcome) return;
          pendingFocus.current = row.key;
          setMovedSeq((n) => n + 1);
          announce(row.host.label, outcome, hasLocalHost ? 1 : 0);
        },
        () => {},
      );
      return true;
    }
    if (row.kind === "project" && (onStepProject || onMoveProject)) {
      if (row.project.home) return true;
      const hostProjects = projectsOf(index, row.project.host);
      const hasHome = hostProjects.some((p) => p.home);
      const run = () => {
        if (onStepProject) return onStepProject(row.project.id, delta);
        const stored = hostProjects.filter((p) => !p.home);
        const from = stored.findIndex((p) => p.id === row.project.id);
        const neighbor = stored[from + delta];
        if (!neighbor || !onMoveProject) return undefined;
        return onMoveProject(row.project.id, neighbor.id, delta > 0);
      };
      void Promise.resolve(run()).then(
        (outcome) => {
          if (!outcome) return;
          pendingFocus.current = row.key;
          setMovedSeq((n) => n + 1);
          announce(row.project.name, outcome, hasHome ? 1 : 0);
        },
        () => {},
      );
      return true;
    }
    return false;
  };

  const onKeyDown = (event: KeyboardEvent<HTMLElement>) => {
    if (event.defaultPrevented || event.ctrlKey || event.metaKey) return;
    const from = at.get(event.currentTarget.dataset["key"] ?? "") ?? -1;
    if (event.altKey && !event.shiftKey && (event.key === "ArrowUp" || event.key === "ArrowDown")) {
      const row = rows[from];
      if (row && reorderByKey(row, event.key === "ArrowUp" ? -1 : 1)) {
        // Always consume Alt+Up/Down on reorderable row kinds (including boundaries
        // and locked anchors) so global pane-focus shortcuts do not steal focus.
        event.preventDefault();
      }
      return;
    }
    if (event.altKey) return;
    // Enter and Space on a row's button press the button; the keys that
    // move or toggle act on the row, so a click on a button leaves the
    // arrows working.
    const fromButton = event.target !== event.currentTarget;
    if (fromButton && (event.key === "Enter" || event.key === " ")) return;
    const action = keyAction(rows, from, event.key);
    if (!action) return;
    event.preventDefault();
    const row = rows[action.index];
    if (!row) return;
    if (action.kind === "focus") moveTo(action.index);
    else if (action.kind === "toggle") {
      tree.toggle(row.key);
      if (fromButton) moveTo(action.index);
    } else activate(row);
  };

  // Descriptions live outside the rows, so a row's text is its name only.
  const notes: ReactNode[] = [];
  const note = (id: string, text: string) => {
    notes.push(
      <span key={id} id={id}>
        {text}
      </span>,
    );
    return id;
  };

  // The row with the tab stop stays in the DOM out of view, at its own
  // offset, so a scroll keeps both the focus and the way back into the tree.
  const outside = virtual && (focusAt < start || focusAt >= end);
  const order: { i: number; floating?: number }[] = [];
  if (outside && focusAt < start) order.push({ i: focusAt, floating: offsets[focusAt] ?? 0 });
  for (let i = start; i < end; i++) order.push({ i });
  if (outside && focusAt >= end) order.push({ i: focusAt, floating: offsets[focusAt] ?? 0 });
  const items: ReactNode[] = [];
  for (const { i, floating } of order) {
    const row = rows[i];
    if (!row) continue;
    const noteId = `${notesId}-${row.key}`;
    const dropSide: "before" | "after" | undefined =
      drag.drop?.key === row.key ? (drag.drop.after ? "after" : "before") : undefined;
    const common = {
      row,
      focusable: i === focusAt,
      floating,
      dropSide,
      dragging: drag.draggingKey === row.key,
      onFocus: () => setFocus({ key: row.key, path: pathOf(rows, i) }),
      onKeyDown,
      onPointerDown: (event: ReactPointerEvent<HTMLElement>) => drag.onRowPointerDown(row, event),
      consumeSuppressedClick: drag.consumeSuppressedClick,
    };
    switch (row.kind) {
      case "host": {
        const statusId = `${noteId}-status`;
        const status = renderHostStatus?.(row.host, statusId);
        items.push(
          <HostRow
            key={row.key}
            {...common}
            row={row}
            description={describedBy(
              row.host.gone && note(`${noteId}-gone`, row.host.gone),
              status ? statusId : undefined,
            )}
            localOs={localOs}
            addProject={addProject}
            onAddProject={() => onAddProject(row.host)}
            menu={renderHostMenu}
            status={status}
            onToggle={() => tree.toggle(row.key)}
          />,
        );
        break;
      }
      case "project": {
        // Marks say what a closed tab list holds; an open one shows it.
        const herdr = !row.open && row.project.origin.kind === "herdr";
        const tmux = !row.open && row.tmux;
        items.push(
          <ProjectRow
            key={row.key}
            {...common}
            row={row}
            herdr={herdr ? `From Herdr on ${row.host.label}` : undefined}
            tmux={tmux ? "Has tmux tabs" : undefined}
            description={describedBy(
              herdr && note(`${noteId}-herdr`, `From Herdr on ${row.host.label}`),
              tmux && note(`${noteId}-tmux`, "Has tmux tabs"),
            )}
            selected={row.project.id === selectedProject}
            {...(renderProjectMenu && {
              menu: (props: MenuPresentation) => renderProjectMenu(row.project, row.host, props),
            })}
            avatars={avatars}
            onSelect={() => onSelectProject(row.project)}
            onToggle={() => tree.toggle(row.key)}
          />,
        );
        break;
      }
      case "place": {
        const why =
          row.place === "none"
            ? `These tabs run on ${row.host.label} and belong to no project there`
            : missingReason;
        items.push(
          <Item
            key={row.key}
            {...common}
            label={PLACE_LABEL[row.place]}
            expanded
            description={note(`${noteId}-why`, why)}
            className={row.place === "missing" ? "text-error" : "text-muted"}
          >
            <span className="w-3.5 shrink-0" />
            {row.place === "missing" ? (
              <Warning className="shrink-0" />
            ) : (
              <Folder className="shrink-0 text-faint" />
            )}
            <span className="min-w-0 truncate" data-tip={why}>
              {PLACE_LABEL[row.place]}
            </span>
          </Item>,
        );
        break;
      }
      case "tab":
        items.push(
          <TabRow
            key={row.key}
            {...common}
            row={row}
            active={row.tab.id === activeTab}
            lost={lostTabs.has(row.tab.id)}
            source={titleOf(row.tab.id)}
            {...(renderTabMenu && {
              menu: (props: MenuPresentation, rename: () => void) =>
                renderTabMenu(row.tab.id, props, rename),
            })}
            {...(onRenameTab && {
              onRename: (name: string, unchanged: boolean) =>
                onRenameTab(row.tab.id, name, unchanged),
            })}
            onActivate={() => onActivateTab(row.tab.id)}
          />,
        );
        break;
      case "session":
      case "unassignedSession": {
        const project = row.kind === "session" ? row.project : undefined;
        const why = row.session.reason;
        items.push(
          <SessionRow
            key={row.key}
            {...common}
            row={row}
            session={row.session}
            projectName={project?.name}
            description={why && note(`${noteId}-why`, why)}
            {...(renderSessionMenu && {
              menu: (props: MenuPresentation) => renderSessionMenu(row.session, project, props),
            })}
            onAttach={() => onAttachSession?.(row.session, project)}
            onAssign={onAssignSession && (() => onAssignSession(row.session))}
            canAttach={onAttachSession !== undefined}
          />,
        );
        break;
      }
      case "unassigned": {
        const why = `Sessions on ${row.host.label} that wait for a project. This list is not a project`;
        items.push(
          <Item
            key={row.key}
            {...common}
            label={`Unassigned, ${row.count} ${row.count === 1 ? "session" : "sessions"}`}
            expanded
            description={note(`${noteId}-why`, why)}
            className="text-muted"
          >
            <span className="w-3.5 shrink-0" />
            <Layers className="shrink-0 text-faint" size={14} />
            <span className="min-w-0 truncate" data-tip={why}>
              Unassigned
            </span>
            <span className="shrink-0 text-xs text-faint">{row.count}</span>
          </Item>,
        );
        break;
      }
      case "moreSessions": {
        const text = `Show ${row.count} more ${row.list === "unassigned" ? "unassigned" : "proposed"} ${
          row.count === 1 ? "session" : "sessions"
        }`;
        items.push(
          <Item
            key={row.key}
            {...common}
            label={text}
            onActivate={() => activate(row)}
            className="text-muted"
          >
            <span className="w-3.5 shrink-0" />
            <Plus className="shrink-0 text-faint" size={14} />
            <span className="min-w-0 truncate">{text}</span>
          </Item>,
        );
        break;
      }
      case "note": {
        const failed = row.discovery.kind === "failed";
        const text = failed ? row.discovery.message : "Scanning sessions\u2026";
        items.push(
          <Item
            key={row.key}
            {...common}
            label={failed ? `Session scan failed: ${text}` : "Scanning sessions"}
            onActivate={() => activate(row)}
            className={failed ? "text-error" : "text-muted"}
          >
            <span className="w-3.5 shrink-0" />
            {failed ? <Warning className="shrink-0" /> : <Spinner className="shrink-0" />}
            <span className="min-w-0 flex-1 truncate" data-tip={failed ? text : undefined}>
              {text}
            </span>
            {failed && onRetryScan && (
              <Button size="sm" variant="ghost" tabIndex={-1} onClick={() => onRetryScan(row.host)}>
                Retry
              </Button>
            )}
          </Item>,
        );
        break;
      }
      case "addProject":
        items.push(
          <Item key={row.key} {...common} label="Add project" onActivate={() => activate(row)}>
            <FolderPlus className="shrink-0" />
            <span className="truncate">Add project</span>
          </Item>,
        );
        break;
      case "newTerminal":
        items.push(
          <Item key={row.key} {...common} label="New terminal" onActivate={() => activate(row)}>
            <Plus className="shrink-0" />
            <span className="truncate">New terminal</span>
          </Item>,
        );
        break;
    }
  }

  const total = virtual ? (offsets[rows.length] ?? 0) : undefined;
  return (
    <div
      ref={box}
      className="min-h-0 flex-1 overflow-y-auto px-1.5 pb-3"
      onScroll={(event) => {
        if (!virtual) return;
        const el = event.currentTarget;
        setView({ top: el.scrollTop, height: el.clientHeight });
      }}
    >
      <div
        role="tree"
        aria-label="Hosts and projects"
        tabIndex={-1}
        data-virtual={virtual || undefined}
        className="relative flex flex-col outline-none"
        onFocus={() => {
          hadFocus.current = true;
        }}
        onBlur={(event) => {
          const next = event.relatedTarget;
          if (next instanceof Node && !event.currentTarget.contains(next)) hadFocus.current = false;
        }}
        style={
          total === undefined
            ? undefined
            : { height: total, paddingTop: offsets[start] ?? 0, boxSizing: "border-box" }
        }
      >
        {items}
      </div>
      <div aria-live="polite" aria-atomic="true" className="tm-sr">
        {announcement}
      </div>
      <div hidden>{notes}</div>
    </div>
  );
}

export type MenuPresentation = Omit<MenuProps, "items"> & { opener: HTMLElement };

interface RowProps {
  focusable: boolean;
  /** The row's offset when it is drawn out of the virtual slice. */
  floating?: number | undefined;
  dropSide?: "before" | "after" | undefined;
  dragging?: boolean | undefined;
  onFocus: () => void;
  onKeyDown: (event: KeyboardEvent<HTMLElement>) => void;
  onPointerDown?: (event: ReactPointerEvent<HTMLElement>) => void;
  consumeSuppressedClick?: () => boolean;
}

interface ItemProps extends RowProps {
  row: Row;
  label: string;
  /** Ids of the elements that describe the row. */
  description?: string | false | undefined;
  onActivate?: (() => void) | undefined;
  disabledReason?: string;
  expanded?: boolean;
  /** The tree's one selection: the selected project. */
  selected?: boolean;
  /** The tab the workspace shows, which the selection does not move. */
  current?: boolean;
  className?: string;
  menu?: ((props: MenuPresentation) => ReactNode) | undefined;
  rowRef?: RefObject<HTMLDivElement | null>;
  rowActions?: ReactNode;
  children: ReactNode;
}

/**
 * Row heights in px, so the rows keep the heights the virtual list sums
 * (`rowHeight` in host-tree.ts) at any root font size.
 */
const HEIGHT = { 1: "h-[32px]", 2: "h-[30px]", 3: "h-[28px]" } as const;

/** One treeitem: its indent, the guides of its parents, and its content. */
function Item({
  row,
  focusable,
  floating,
  dropSide,
  dragging,
  onFocus,
  onKeyDown,
  onPointerDown,
  consumeSuppressedClick,
  label,
  description,
  onActivate,
  disabledReason,
  expanded,
  selected,
  current,
  className,
  menu,
  rowRef,
  rowActions,
  children,
}: ItemProps) {
  const reasonId = useId();
  const actions = useMenu();
  return (
    <div
      ref={rowRef}
      role="treeitem"
      data-key={row.key}
      data-drop={dropSide}
      data-dragging={dragging ? "true" : undefined}
      aria-level={row.level}
      aria-posinset={row.pos}
      aria-setsize={row.size}
      aria-label={label}
      aria-describedby={describedBy(description || undefined, disabledReason && reasonId)}
      aria-expanded={expanded}
      aria-selected={selected}
      aria-current={current ? "page" : undefined}
      aria-disabled={disabledReason ? true : undefined}
      data-reason={disabledReason}
      tabIndex={focusable ? 0 : -1}
      // Focus on a row's button makes the row the focused one too.
      onFocus={(event) => {
        if (inRow(event)) onFocus();
      }}
      onPointerDown={(event) => {
        if (inRow(event) && !onButton(event)) onPointerDown?.(event);
      }}
      // The row's menu renders in a portal, and React bubbles its events
      // here: only events from the row's own DOM act on the row. A click
      // on a row's button, disabled or not, is not a click on the row.
      onClick={(event) => {
        if (consumeSuppressedClick?.()) return;
        if (inRow(event) && !onButton(event)) onActivate?.();
      }}
      aria-haspopup={menu && actions.triggerProps["aria-haspopup"]}
      onContextMenu={(event) => {
        if (menu && inRow(event)) {
          event.currentTarget.focus();
          actions.triggerProps.onContextMenu(event);
        }
      }}
      onKeyDown={(event) => {
        if (!inRow(event)) return;
        if (menu) actions.triggerProps.onKeyDown(event);
        onKeyDown(event);
      }}
      className={cx(
        "group relative flex shrink-0 cursor-default items-center gap-2 rounded-md pr-1 outline-none select-none",
        "hover:bg-hover focus-visible:outline-2 focus-visible:-outline-offset-2 focus-visible:outline-focus-border",
        (selected || current) && "bg-select",
        disabledReason && "text-faint",
        HEIGHT[row.level],
        "pointer-coarse:h-[44px]",
        className,
      )}
      style={{
        paddingLeft: 6 + (row.level - 1) * 16,
        ...(floating === undefined
          ? {}
          : { position: "absolute", top: floating, left: 0, right: 0 }),
      }}
    >
      {row.level > 1 && <Guide left={13} />}
      {row.level > 2 && <Guide left={29} />}
      {children}
      {menu && (
        <RowActions>
          {rowActions}
          <IconButton
            size="sm"
            tabIndex={-1}
            label={`More actions for ${label}`}
            icon={<More />}
            {...actions.buttonProps}
          />
        </RowActions>
      )}
      {menu &&
        actions.at &&
        menu({
          focusDisabled: true,
          x: actions.at.x,
          y: actions.at.y,
          label: `Actions for ${label}`,
          opener: actions.at.opener,
          onClose: (refocus) => {
            actions.close(false);
            if (refocus) actions.at?.opener.closest<HTMLElement>('[role="treeitem"]')?.focus();
          },
        })}
      {disabledReason && (
        <span id={reasonId} className="tm-sr">
          {disabledReason}
        </span>
      )}
    </div>
  );
}

/** The faint line a branch's children hang from. */
function Guide({ left }: { left: number }) {
  return (
    <span
      aria-hidden="true"
      data-guide
      className="pointer-events-none absolute top-0 bottom-0 border-l border-line"
      style={{ left }}
    />
  );
}

/** Buttons at a row's end: shown on hover, on focus, with a menu open and on a coarse pointer. */
function RowActions({ children }: { children: ReactNode }) {
  return (
    <span
      data-row-actions
      className="ml-auto flex shrink-0 items-center opacity-0 group-focus-within:opacity-100 group-hover:opacity-100 has-[[aria-expanded=true]]:opacity-100 pointer-coarse:opacity-100"
    >
      {children}
    </span>
  );
}

/**
 * A branch's arrow: hidden at rest, faint while the pointer is over the
 * tree, full on its row's hover or focus and always on a coarse pointer.
 */
function Chevron({ open }: { open: boolean }) {
  return (
    <ChevronRight
      size={12}
      data-chevron
      className={cx(
        "shrink-0 text-faint opacity-0 transition-[opacity,transform]",
        // The tree's hover has no weight, so a row's hover or focus wins over it.
        "[:where([role=tree]:hover)_&]:opacity-55 group-hover:opacity-100 group-focus-within:opacity-100 pointer-coarse:opacity-100",
        open && "rotate-90",
      )}
    />
  );
}

export function OsMark({ host, localOs }: { host: HostNode; localOs: LocalOs }) {
  const props = { className: "shrink-0 text-muted", "data-os": host.id === null ? localOs : "" };
  if (host.id !== null) return <Server {...props} />;
  if (localOs === "macOS") return <MacMark {...props} />;
  if (localOs === "Windows") return <WindowsMark {...props} />;
  return <LinuxMark {...props} />;
}

/** A host's tooltip: a saved host names where it connects. */
export function hostTip(host: HostNode): string {
  const saved = host.saved;
  if (!saved) return host.label;
  // The user a connect would sign in as, with the group's applied.
  const user = saved.target?.destination.user || saved.settings.user;
  return `${host.label} at ${user ? `${user}@` : ""}${saved.address}`;
}

function HostRow({
  row,
  description,
  localOs,
  addProject,
  onAddProject,
  menu,
  status,
  onToggle,
  ...rest
}: RowProps & {
  row: Extract<Row, { kind: "host" }>;
  description: string | false | undefined;
  localOs: LocalOs;
  /** Whether the row offers Add project; off while the projects are not in. */
  addProject: boolean;
  onAddProject: () => void;
  menu: HostTreeProps["renderHostMenu"];
  status: ReactNode;
  onToggle: () => void;
}) {
  const { host } = row;
  const label = host.label;
  const gone = host.gone !== undefined;
  return (
    <Item
      {...rest}
      row={row}
      label={label}
      description={description}
      expanded={row.open}
      onActivate={onToggle}
      className="text-[14px]"
      {...(!gone && { menu: (props: MenuPresentation) => menu(host, props) })}
      rowActions={
        addProject &&
        !gone && (
          <IconButton
            size="sm"
            tabIndex={-1}
            label={`Add project on ${label}`}
            icon={<Plus />}
            onClick={onAddProject}
          />
        )
      }
    >
      <Chevron open={row.open} />
      {gone ? (
        <Warning className="shrink-0 text-error" />
      ) : (
        <OsMark host={host} localOs={localOs} />
      )}
      <span className="min-w-0 truncate font-semibold text-text-2" data-tip={hostTip(host)}>
        {label}
      </span>
      {host.guarded && (
        <Pill tone="prod" className="shrink-0">
          prod
        </Pill>
      )}
      {status ??
        (host.saved && (
          <span
            aria-hidden="true"
            data-status="unknown"
            className="size-1.5 shrink-0 rounded-full bg-faint"
          />
        ))}
    </Item>
  );
}

function ProjectRow({
  row,
  herdr,
  tmux,
  description,
  selected,
  avatars,
  onSelect,
  onToggle,
  ...rest
}: RowProps & {
  row: Extract<Row, { kind: "project" }>;
  /** The marks' words, for their tooltips; unset hides a mark. */
  herdr: string | undefined;
  tmux: string | undefined;
  description: string | undefined;
  selected: boolean;
  avatars: AvatarStore | undefined;
  onSelect: () => void;
  menu?: ItemProps["menu"];
  onToggle: () => void;
}) {
  const { project } = row;
  return (
    <Item
      {...rest}
      row={row}
      label={project.name}
      description={description}
      expanded={row.open}
      selected={selected}
      onActivate={onSelect}
      className="text-[13.5px]"
    >
      <button
        type="button"
        tabIndex={-1}
        aria-label={`${row.open ? "Hide" : "Show"} tabs in ${project.name}`}
        aria-expanded={row.open}
        onClick={onToggle}
        className="-mr-1 -ml-1 flex size-5 shrink-0 items-center justify-center rounded hover:bg-hover pointer-coarse:size-10"
      >
        <Chevron open={row.open} />
      </button>
      <ProjectIcon store={avatars} id={project.id} path={project.path} />
      <span className="min-w-0 truncate font-medium text-foreground">{project.name}</span>
      {herdr && (
        <Marker kind="herdr" text={herdr}>
          <HerdrMark size={12} />
        </Marker>
      )}
      {tmux && (
        <Marker kind="tmux" text={tmux}>
          <Layers size={12} />
        </Marker>
      )}
    </Item>
  );
}

/** A mark on a project row, with its words in a tooltip; the row's description says them too. */
function Marker({ kind, text, children }: { kind: string; text: string; children: ReactNode }) {
  return (
    <span data-marker={kind} data-tip={text} className="flex shrink-0 text-faint">
      {children}
    </span>
  );
}

function TabRow({
  row,
  active,
  lost,
  source,
  menu,
  onRename,
  onActivate,
  onKeyDown,
  ...rest
}: RowProps & {
  row: Extract<Row, { kind: "tab" }>;
  active: boolean;
  /** The host no longer lists this tab's session: the tab stays and says so. */
  lost: boolean;
  source: TitleSource | undefined;
  menu?: (props: MenuPresentation, rename: () => void) => ReactNode;
  onRename?: (name: string, unchanged: boolean) => void;
  onActivate: () => void;
}) {
  const title = useSyncExternalStore(
    (listener) => source?.subscribe(listener) ?? (() => {}),
    () => source?.title ?? "",
  );
  const label = title || source?.defaultTitle || "Terminal";
  const [renaming, setRenaming] = useState(false);
  const rowRef = useRef<HTMLDivElement>(null);
  const rename = () => setRenaming(true);
  return (
    <Item
      {...rest}
      row={row}
      label={lost ? `${label}, session lost` : label}
      current={active}
      onActivate={onActivate}
      onKeyDown={(event) => {
        if (event.key === "F2" && onRename) {
          event.preventDefault();
          rename();
        } else onKeyDown(event);
      }}
      rowRef={rowRef}
      {...(menu && { menu: (props: MenuPresentation) => menu(props, rename) })}
      className="text-[13px] text-muted"
    >
      <TerminalMark size={15} className="shrink-0" />
      {renaming ? (
        <TabRenameField
          className="w-full"
          initial={label}
          onDone={(name, unchanged) => {
            if (name !== undefined) onRename?.(name, unchanged);
            setRenaming(false);
            requestAnimationFrame(() => {
              if (document.activeElement === document.body) rowRef.current?.focus();
            });
          }}
        />
      ) : (
        <span
          data-tab-id={row.tab.id}
          className={cx("min-w-0 truncate", active && "text-foreground")}
        >
          {label}
        </span>
      )}
      {lost && (
        <Pill tone="warn" className="ml-auto shrink-0" icon={<Warning size={11} />}>
          lost
        </Pill>
      )}
    </Item>
  );
}

/**
 * A discovered session: a proposed row under its project, or a row of the
 * host's Unassigned list with its reason. Its Attach opens the session by its
 * verified key, so a session that changed or ended since the scan fails the
 * way a stale attach does and attaches nothing else.
 */
function SessionRow({
  row,
  session,
  projectName,
  description,
  menu,
  onAttach,
  onAssign,
  canAttach,
  ...rest
}: RowProps & {
  row: Extract<Row, { kind: "session" | "unassignedSession" }>;
  session: SessionRef;
  projectName: string | undefined;
  description: string | false | undefined;
  menu?: ItemProps["menu"];
  onAttach: () => void;
  onAssign: (() => void) | undefined;
  canAttach: boolean;
}) {
  const waiting = row.kind === "unassignedSession";
  const detail = sessionDetail(session);
  const attachReason =
    sessionAttachReason(session) ?? (canAttach ? undefined : "Attaching is unavailable");
  const label = waiting
    ? `${session.runtime} session ${session.name}, ${detail}, waiting: ${session.reason ?? ""}`
    : `${session.runtime} session ${session.name}, ${detail}, ${session.confirmed ? "assigned to" : "proposed for"} ${projectName ?? "this project"}`;
  return (
    <Item
      {...rest}
      row={row}
      label={label}
      description={description}
      onActivate={attachReason === undefined ? onAttach : undefined}
      menu={menu}
      className="text-[13px] text-muted"
    >
      <span className="w-3.5 shrink-0" />
      {session.runtime === "herdr" ? (
        <HerdrMark size={14} className="shrink-0 text-faint" />
      ) : (
        <Layers size={14} className="shrink-0 text-faint" />
      )}
      <span
        className={cx(
          "truncate",
          !session.confirmed && "italic",
          waiting ? "max-w-[45%] shrink-0" : "min-w-0",
        )}
        data-tip={`${session.runtime} session ${session.name}, ${detail}`}
      >
        {session.name}
      </span>
      {waiting ? (
        <span
          data-testid="session-reason"
          className="min-w-0 flex-1 truncate text-xs text-faint"
          data-tip={session.reason}
        >
          {session.reason}
        </span>
      ) : (
        <span className="shrink-0 text-xs text-faint">{detail}</span>
      )}
      <span className="ml-auto flex shrink-0 items-center gap-0.5">
        {waiting && (
          <Button
            size="sm"
            variant="ghost"
            tabIndex={-1}
            disabled={!onAssign}
            onClick={onAssign}
            {...(!onAssign && { reason: "Session mappings are unavailable" })}
          >
            Assign
          </Button>
        )}
        <Button
          size="sm"
          variant="ghost"
          tabIndex={-1}
          disabled={attachReason !== undefined}
          {...(attachReason !== undefined && { reason: attachReason })}
          aria-label={`Attach ${session.runtime} session ${session.name}`}
          onClick={onAttach}
        >
          Attach
        </Button>
      </span>
    </Item>
  );
}
