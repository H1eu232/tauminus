// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import {
  useCallback,
  useEffect,
  useLayoutEffect,
  useRef,
  useState,
  useSyncExternalStore,
} from "react";
import {
  Group,
  useGroupRef,
  type Layout,
  type LayoutChangedMeta,
  Panel,
  Separator,
} from "react-resizable-panels";
import type { SessionSpec } from "@/ipc/index.ts";

import { cx } from "@/design/cx.ts";
import {
  type Activity,
  type TerminalController,
  mostUrgent,
} from "@/features/terminal/controller.ts";
import { TerminalView } from "@/features/terminal/TerminalView.tsx";

import { type Direction, type LayoutNode, type PaneId, minSpan, paneIds } from "./layout.ts";
import type { Broadcast } from "./broadcast.ts";
import { PaneSize } from "./PaneSize.tsx";
import type { Tab, Workspace } from "./workspace.ts";

interface PaneTreeProps {
  workspace: Workspace<TerminalController, SessionSpec>;
  tab: Tab;
  /** The panes that type together; without it none are marked. */
  broadcast?: Broadcast | undefined;
  /**
   * The focused pane fills the tab. The other panes stay mounted with their
   * sizes, inert and hidden, so every terminal keeps its session, screen and
   * grid, and the saved ratios do not change.
   */
  maximized?: boolean;
  onUnlockVault?: ((retry: () => void) => void) | undefined;
  onReview?: ((retry: () => void, host: string | undefined) => void) | undefined;
  /** Opens where the host's runtime is updated, for a core too old to use. */
  onUpdateRuntime?: ((host: string | undefined) => void) | undefined;
  /** Shows every pane again; offered while a maximised tab hides one that needs the user. */
  onRestore?: (() => void) | undefined;
  /** The room the panes have, in px, each time it changes. */
  onSpace?: ((space: { width: number; height: number }) => void) | undefined;
  /** The folder of a pane's own project, which the prod guard's question names. */
  projectOf?: ((paneId: PaneId) => string | undefined) | undefined;
}

/** What a separator says it moves, by the direction of its split. */
export const SEPARATOR_LABEL = {
  row: "Resize panes side by side",
  column: "Resize panes top and bottom",
} as const;

/**
 * Renders one tab's layout in one rounded container: nested resizable
 * groups joined by 1 px lines, with a terminal in each leaf. Panes without
 * focus are dimmed once the tab holds more than one.
 */
export function PaneTree({
  workspace,
  tab,
  broadcast,
  maximized = false,
  onUnlockVault,
  onReview,
  onUpdateRuntime,
  onRestore,
  onSpace,
  projectOf,
}: PaneTreeProps) {
  const split = tab.root.kind === "split";
  const filling = maximized && split ? tab.focused : undefined;
  const container = useRef<HTMLDivElement>(null);
  useEffect(() => {
    const element = container.current;
    if (!element || !onSpace) return undefined;
    const observer = new ResizeObserver(([entry]) => {
      if (entry) onSpace({ width: entry.contentRect.width, height: entry.contentRect.height });
    });
    observer.observe(element);
    return () => observer.disconnect();
  }, [onSpace]);
  return (
    <div
      ref={container}
      data-split-root
      data-maximized={filling !== undefined}
      className={cx(
        "relative h-full w-full overflow-hidden rounded-[var(--tm-radius)] border bg-terminal",
        split ? "border-line" : "border-transparent",
      )}
    >
      <Node
        workspace={workspace}
        tab={tab}
        node={tab.root}
        filling={filling}
        broadcast={broadcast}
        onUnlockVault={onUnlockVault}
        onReview={onReview}
        onUpdateRuntime={onUpdateRuntime}
        projectOf={projectOf}
      />
      {filling !== undefined && (
        <HiddenMark
          workspace={workspace}
          hidden={paneIds(tab.root).filter((id) => id !== filling)}
          onRestore={onRestore}
        />
      )}
    </div>
  );
}

/** What the hidden panes of a maximised tab ask for, by how urgent it is. */
const HIDDEN_TONE: Record<Exclude<Activity, "idle">, string> = {
  unread: "border-line bg-surface-3 text-foreground",
  waiting: "border-warn-line bg-warn-bg text-foreground",
  error: "border-danger-line bg-danger-bg text-foreground",
};

function isActivity(value: string): value is Activity {
  return value === "idle" || value === "unread" || value === "waiting" || value === "error";
}

/** "1 hidden pane needs you", or "New output in 2 hidden panes". */
export function hiddenLabel(activity: Exclude<Activity, "idle">, count: number): string {
  const panes = `${String(count)} hidden pane${count === 1 ? "" : "s"}`;
  if (activity === "unread") return `New output in ${panes}`;
  return `${panes} ${count === 1 ? "needs" : "need"} you`;
}

/**
 * The most urgent mark of the panes a maximised tab hides, on the pane that
 * fills it: the tab's own mark is not drawn while the tab is selected.
 * Pressing it shows every pane. O(h) per change, h hidden panes.
 */
function HiddenMark({
  workspace,
  hidden,
  onRestore,
}: {
  workspace: Workspace<TerminalController, SessionSpec>;
  hidden: PaneId[];
  onRestore: (() => void) | undefined;
}) {
  const key = hidden.join(",");
  const subscribe = useCallback(
    (listener: () => void) => {
      const stops = key
        .split(",")
        .map((id) => workspace.terminal(id)?.subscribe(listener) ?? (() => {}));
      return () => {
        for (const stop of stops) stop();
      };
    },
    [workspace, key],
  );
  // A string snapshot: it compares equal while nothing changed.
  const activities = useSyncExternalStore(subscribe, () =>
    key
      .split(",")
      .map((id) => workspace.terminal(id)?.getActivity() ?? "idle")
      .join(","),
  );
  const list = activities.split(",").filter(isActivity);
  const most = mostUrgent(list);
  if (most === "idle") return null;
  const count = list.filter((activity) =>
    most === "unread" ? activity !== "idle" : activity === "waiting" || activity === "error",
  ).length;
  return (
    <button
      type="button"
      data-hidden-mark={most}
      data-tip="Restore panes"
      className={cx(
        "absolute top-2 left-1/2 z-20 -translate-x-1/2 rounded-full border px-2 py-0.5 text-[length:var(--tm-fs-xs)] font-medium",
        HIDDEN_TONE[most],
      )}
      onClick={onRestore}
    >
      {hiddenLabel(most, count)}
    </button>
  );
}

type NodeProps = Omit<PaneTreeProps, "maximized"> & {
  node: LayoutNode;
  /** The pane that fills the tab, when one is maximised. */
  filling: PaneId | undefined;
};

function Node({
  workspace,
  tab,
  node,
  filling,
  broadcast,
  onUnlockVault,
  onReview,
  onUpdateRuntime,
  projectOf,
}: NodeProps) {
  if (node.kind === "pane") {
    return (
      <TerminalPane
        workspace={workspace}
        paneId={node.id}
        tabName={tab.name}
        focused={tab.focused === node.id}
        split={tab.root.kind !== "pane"}
        filling={filling}
        broadcast={broadcast}
        onUnlockVault={onUnlockVault}
        onReview={onReview}
        onUpdateRuntime={onUpdateRuntime}
        projectOf={projectOf}
      />
    );
  }
  // Only what the user does is kept: a window too small for the minimum
  // sizes, or a group mounting, reflows the panes but leaves the ratios.
  const onLayoutChanged = (layout: Layout, meta: LayoutChangedMeta) => {
    if (!meta.isUserInteraction) return;
    const sizes = node.children.map((child) => layout[child.id] ?? 0);
    workspace.resize(tab.id, node.id, sizes);
  };
  const hidden = filling !== undefined;
  return (
    <SplitGroup
      // A new child set remounts the group so it picks up the tree's sizes.
      key={node.children.map((child) => child.id).join(",")}
      workspace={workspace}
      tab={tab}
      node={node}
      filling={filling}
      broadcast={broadcast}
      onUnlockVault={onUnlockVault}
      onReview={onReview}
      onUpdateRuntime={onUpdateRuntime}
      projectOf={projectOf}
      hidden={hidden}
      onLayoutChanged={onLayoutChanged}
    />
  );
}

/**
 * The percentage each panel keeps when the group has no room for the pixel
 * minimums: the separators still report and move by honest values.
 */
export function fallbackMinimum(children: number): string {
  return `${String(Math.min(8, 50 / children))}%`;
}

function SplitGroup({
  workspace,
  tab,
  node,
  filling,
  broadcast,
  onUnlockVault,
  onReview,
  onUpdateRuntime,
  projectOf,
  hidden,
  onLayoutChanged,
}: NodeProps & {
  node: LayoutNode & { kind: "split" };
  hidden: boolean;
  onLayoutChanged: (layout: Layout, meta: LayoutChangedMeta) => void;
}) {
  const element = useRef<HTMLDivElement | null>(null);
  const room = useRoom(element, node.direction, minSpan(node, node.direction));
  const group = useGroupRef();
  useLayoutEffect(() => {
    if (group.current) {
      const sizes = Object.fromEntries(
        node.children.map((child, index) => [child.id, node.sizes[index] ?? 0]),
      );
      group.current.setLayout(sizes);
    }
  }, [group, node.sizes, node.children]);
  return (
    <Group
      elementRef={element}
      groupRef={group}
      id={node.id}
      orientation={node.direction === "row" ? "horizontal" : "vertical"}
      onLayoutChanged={onLayoutChanged}
      className="h-full w-full"
    >
      {node.children.map((child, index) => (
        <ChildPanel
          key={child.id}
          index={index}
          label={SEPARATOR_LABEL[node.direction]}
          hidden={hidden}
        >
          <Panel
            id={child.id}
            defaultSize={`${node.sizes[index] ?? 0}%`}
            // Pixels: 260 per pane side by side, 120 stacked, summed through
            // nested splits; a percentage when the group is smaller than that.
            minSize={room ? minSpan(child, node.direction) : fallbackMinimum(node.children.length)}
          >
            <Node
              workspace={workspace}
              tab={tab}
              node={child}
              filling={filling}
              broadcast={broadcast}
              onUnlockVault={onUnlockVault}
              onReview={onReview}
              onUpdateRuntime={onUpdateRuntime}
              projectOf={projectOf}
            />
          </Panel>
        </ChildPanel>
      ))}
    </Group>
  );
}

/**
 * Whether `element` has `need` px along `direction`. Only a change of the
 * answer renders again, so a drag that keeps the room costs nothing.
 */
function useRoom(
  element: React.RefObject<HTMLDivElement | null>,
  direction: Direction,
  need: number,
): boolean {
  const [room, setRoom] = useState(true);
  useEffect(() => {
    const target = element.current;
    if (!target) return undefined;
    let frame = 0;
    const observer = new ResizeObserver(([entry]) => {
      if (!entry) return;
      const span = direction === "row" ? entry.contentRect.width : entry.contentRect.height;
      // A group not laid out yet has no size to judge. The answer lands in
      // the next frame: new minimums move the panels, and a move inside this
      // callback would be a resize the observer cannot deliver.
      cancelAnimationFrame(frame);
      if (span > 0) frame = requestAnimationFrame(() => setRoom(span >= need));
    });
    observer.observe(target);
    return () => {
      observer.disconnect();
      cancelAnimationFrame(frame);
    };
  }, [element, direction, need]);
  return room;
}

/**
 * A separator before every panel but the first. Fragments keep panels direct
 * children of the group. While a pane is maximised the separators neither
 * move nor take focus.
 */
function ChildPanel({
  index,
  label,
  hidden,
  children,
}: {
  index: number;
  label: string;
  hidden: boolean;
  children: React.ReactNode;
}) {
  return (
    <>
      {index > 0 && (
        <Separator
          className={cx("pane-sep", hidden && "invisible")}
          aria-label={label}
          disabled={hidden}
          inert={hidden}
        />
      )}
      {children}
    </>
  );
}

function TerminalPane({
  workspace,
  paneId,
  tabName,
  focused,
  split,
  filling,
  broadcast,
  onUnlockVault,
  onReview,
  onUpdateRuntime,
  projectOf,
}: {
  workspace: Workspace<TerminalController, SessionSpec>;
  paneId: PaneId;
  tabName: string | undefined;
  focused: boolean;
  /** Whether the tab holds more than this pane; only then are panes dimmed. */
  split: boolean;
  filling: PaneId | undefined;
  broadcast: Broadcast | undefined;
  onUnlockVault: ((retry: () => void) => void) | undefined;
  onReview: ((retry: () => void, host: string | undefined) => void) | undefined;
  onUpdateRuntime: ((host: string | undefined) => void) | undefined;
  projectOf: ((paneId: PaneId) => string | undefined) | undefined;
}) {
  const controller = workspace.terminal(paneId);
  const title = useSyncExternalStore(
    (listener) => controller?.subscribe(listener) ?? (() => {}),
    () => controller?.title ?? "",
  );

  const guarded = useSyncExternalStore(
    (listener) => controller?.subscribeGuard(listener) ?? (() => {}),
    () => controller?.guarded ?? false,
  );

  const broadcasting = useSyncExternalStore(
    broadcast?.subscribe ?? noSubscribe,
    () => broadcast?.has(paneId) ?? false,
  );

  useEffect(() => {
    if (focused) controller?.focus();
  }, [focused, controller]);

  if (!controller) {
    return null;
  }
  const fills = filling === paneId;
  const hidden = filling !== undefined && !fills;
  return (
    <section
      aria-label={title || "Terminal"}
      data-pane-id={paneId}
      data-focused={focused}
      data-guarded={guarded}
      data-broadcast={broadcasting}
      data-maximized={fills}
      inert={hidden}
      className={cx(
        "flex min-h-0 min-w-0 flex-col bg-terminal",
        // The containing block is the tab's container: the groups between are static.
        fills ? "absolute inset-0 z-10" : "relative h-full",
        hidden && "invisible",
        split && !focused && !fills && "pane-dim",
      )}
      onPointerDown={() => workspace.focusPane(paneId)}
      onFocusCapture={() => {
        if (!focused) workspace.focusPane(paneId);
      }}
    >
      {broadcasting && (
        <span
          data-testid="broadcast-badge"
          className="pointer-events-none absolute top-2 right-3 z-10 rounded-full bg-warn px-2 py-0.5 text-[11px] font-semibold text-black"
        >
          {/* The panes it types to are hidden, so it types to none. */}
          {fills ? "Broadcast paused" : "Broadcast"}
        </span>
      )}
      <TerminalView
        controller={controller}
        className="min-h-0 flex-1"
        {...(onUnlockVault ? { onUnlockVault } : {})}
        {...(onReview ? { onReview } : {})}
        {...(onUpdateRuntime ? { onUpdateRuntime } : {})}
        project={projectOf?.(paneId)}
        tab={tabName ?? (title || controller.defaultTitle || "Terminal")}
      />
      <PaneSize terminal={controller.terminal} />
    </section>
  );
}

const noSubscribe = (): (() => void) => () => {};
