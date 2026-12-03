// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

// Pointer-event drag-and-drop for HostTree (spec 7.4-R1). Works with mouse,
// pen and touch: mouse/pen starts after DRAG_THRESHOLD px; touch requires a
// short hold (TOUCH_HOLD_MS) without scrolling so vertical touch scrolling
// stays native.

import {
  type PointerEvent as ReactPointerEvent,
  type RefObject,
  useEffect,
  useEffectEvent,
  useLayoutEffect,
  useRef,
  useState,
} from "react";

import type { ProjectView } from "@/ipc/index.ts";

import { type Row, type TreeIndex, projectsOf } from "./host-tree.ts";
import {
  type HostMoveTarget,
  type MoveOutcome,
  hostDropTarget,
  projectDropTarget,
} from "./reorder.ts";

/** Pointer movement in px before a mouse/pen press becomes a drag. */
export const DRAG_THRESHOLD = 5;
/** Touch hold duration in ms before touch drag arms; moving > TOUCH_SLOP cancels. */
export const TOUCH_HOLD_MS = 220;
const TOUCH_SLOP = 8;
/** Edge zone in px inside the scroll container that triggers auto-scroll while dragging. */
const AUTO_SCROLL_EDGE = 28;
const AUTO_SCROLL_STEP = 8;

type Dragged =
  | { readonly kind: "host"; readonly key: string; readonly id: string; readonly label: string }
  | {
      readonly kind: "project";
      readonly key: string;
      readonly project: ProjectView;
    };

type ResolvedDrop =
  | {
      readonly kind: "host";
      readonly key: string;
      readonly after: boolean;
      readonly target: HostMoveTarget;
    }
  | {
      readonly kind: "project";
      readonly key: string;
      readonly after: boolean;
      readonly targetId: string | null;
    };

export interface DropHint {
  readonly key: string;
  readonly after: boolean;
}

export interface UseTreeReorderOptions {
  scroller: RefObject<HTMLDivElement | null>;
  rows: readonly Row[];
  rowsByKey: ReadonlyMap<string, Row>;
  index: TreeIndex;
  onMoveHost?:
    | ((
        id: string,
        target: HostMoveTarget,
      ) => Promise<MoveOutcome | undefined> | MoveOutcome | undefined)
    | undefined;
  onMoveProject?:
    | ((
        id: string,
        targetId: string | null,
        after: boolean,
      ) => Promise<MoveOutcome | undefined> | MoveOutcome | undefined)
    | undefined;
  onAnnounce: (label: string, outcome: MoveOutcome, anchorOffset: number) => void;
  hasLocalHost: boolean;
  onMovedKey: (key: string) => void;
}

interface DragSession {
  pointerId: number;
  pointerType: string;
  startX: number;
  startY: number;
  lastX: number;
  lastY: number;
  dragged: Dragged;
  armed: boolean;
  active: boolean;
  drop: ResolvedDrop | null;
  holdTimer: ReturnType<typeof setTimeout> | undefined;
  scrollRaf: number | undefined;
}

export function useTreeReorder(options: UseTreeReorderOptions) {
  const [drop, setDrop] = useState<DropHint | null>(null);
  const [draggingKey, setDraggingKey] = useState<string | null>(null);

  const latest = useRef(options);
  useLayoutEffect(() => {
    latest.current = options;
  });

  const sessionRef = useRef<DragSession | null>(null);
  // Suppresses the synthetic click that follows a completed drag release.
  const suppressClickRef = useRef(false);

  const setDropIfChanged = (next: ResolvedDrop | null) => {
    const prev = sessionRef.current?.drop ?? null;
    if (sessionRef.current) sessionRef.current.drop = next;
    if (prev?.key === next?.key && prev?.after === next?.after) return;
    setDrop(next ? { key: next.key, after: next.after } : null);
  };

  const cleanupRef = useRef<(() => void) | null>(null);
  const clearClickCleanupRef = useRef<(() => void) | null>(null);

  const armClickSuppression = (buttonStillDown: boolean) => {
    clearClickCleanupRef.current?.();
    clearClickCleanupRef.current = null;
    suppressClickRef.current = true;
    const clearSoon = () => {
      const timer = setTimeout(() => {
        suppressClickRef.current = false;
      }, 0);
      clearClickCleanupRef.current = () => clearTimeout(timer);
    };
    if (buttonStillDown) {
      // Escape cancelled while the pointer button is still held: keep click
      // suppressed until the trailing pointerup finishes.
      const onTrailingUp = () => {
        clearClickCleanupRef.current = null;
        clearSoon();
      };
      window.addEventListener("pointerup", onTrailingUp, { once: true });
      clearClickCleanupRef.current = () => window.removeEventListener("pointerup", onTrailingUp);
    } else {
      clearSoon();
    }
  };

  const endSession = (commit: boolean, buttonStillDown = false) => {
    const session = sessionRef.current;
    if (!session) return;
    sessionRef.current = null;
    if (session.holdTimer !== undefined) clearTimeout(session.holdTimer);
    if (session.scrollRaf !== undefined) cancelAnimationFrame(session.scrollRaf);
    const scroller = latest.current.scroller.current;
    if (scroller && session.active) {
      try {
        if (scroller.hasPointerCapture?.(session.pointerId)) {
          scroller.releasePointerCapture(session.pointerId);
        }
      } catch {
        // Synthetic events in tests do not register a browser pointer capture.
      }
    }
    cleanupRef.current?.();
    cleanupRef.current = null;
    setDrop(null);
    setDraggingKey(null);

    if (!session.active) return;
    armClickSuppression(buttonStillDown);
    if (!commit) return;

    const resolved = session.drop;
    if (!resolved) return;
    const { dragged } = session;
    const { onMoveHost, onMoveProject, onAnnounce, hasLocalHost, index, onMovedKey } =
      latest.current;

    if (dragged.kind === "host" && resolved.kind === "host" && onMoveHost) {
      onMovedKey(dragged.key);
      void Promise.resolve(onMoveHost(dragged.id, resolved.target)).then(
        (outcome) => {
          if (outcome) onAnnounce(dragged.label, outcome, hasLocalHost ? 1 : 0);
        },
        () => {},
      );
    } else if (dragged.kind === "project" && resolved.kind === "project" && onMoveProject) {
      const hostProjects = projectsOf(index, dragged.project.host);
      const hasHome = hostProjects.some((p) => p.home);
      onMovedKey(dragged.key);
      void Promise.resolve(
        onMoveProject(dragged.project.id, resolved.targetId, resolved.after),
      ).then(
        (outcome) => {
          if (outcome) onAnnounce(dragged.project.name, outcome, hasHome ? 1 : 0);
        },
        () => {},
      );
    }
  };

  const hitTest = (session: DragSession, clientX: number, clientY: number) => {
    const scroller = latest.current.scroller.current;
    if (!scroller) {
      setDropIfChanged(null);
      return;
    }
    const el = document
      .elementFromPoint(clientX, clientY)
      ?.closest<HTMLElement>('[role="treeitem"]');
    if (!el || !scroller.contains(el)) {
      setDropIfChanged(null);
      return;
    }
    const key = el.dataset["key"];
    if (!key) {
      setDropIfChanged(null);
      return;
    }
    const row = latest.current.rowsByKey.get(key);
    if (!row) {
      setDropIfChanged(null);
      return;
    }
    const rect = el.getBoundingClientRect();
    const after = clientY > rect.top + rect.height / 2;

    if (session.dragged.kind === "host") {
      const target = hostDropTarget(row, session.dragged.id, after);
      setDropIfChanged(
        target ? { kind: "host", key: row.key, after: target.after, target: target.target } : null,
      );
      return;
    }
    const target = projectDropTarget(row, session.dragged.project, after);
    setDropIfChanged(
      target
        ? { kind: "project", key: row.key, after: target.after, targetId: target.targetId }
        : null,
    );
  };

  const startAutoScroll = (session: DragSession) => {
    if (session.scrollRaf !== undefined) return;
    const step = () => {
      if (sessionRef.current !== session || !session.active) {
        session.scrollRaf = undefined;
        return;
      }
      const scroller = latest.current.scroller.current;
      if (!scroller) {
        session.scrollRaf = undefined;
        return;
      }
      const rect = scroller.getBoundingClientRect();
      let delta = 0;
      if (session.lastY < rect.top + AUTO_SCROLL_EDGE) delta = -AUTO_SCROLL_STEP;
      else if (session.lastY > rect.bottom - AUTO_SCROLL_EDGE) delta = AUTO_SCROLL_STEP;
      if (delta !== 0) {
        const before = scroller.scrollTop;
        scroller.scrollTop += delta;
        if (scroller.scrollTop !== before) {
          hitTest(session, session.lastX, session.lastY);
        }
        session.scrollRaf = requestAnimationFrame(step);
      } else {
        session.scrollRaf = undefined;
      }
    };
    session.scrollRaf = requestAnimationFrame(step);
  };

  const activateDrag = (session: DragSession) => {
    if (session.active) return;
    session.active = true;
    setDraggingKey(session.dragged.key);
    const scroller = latest.current.scroller.current;
    if (scroller) {
      try {
        scroller.setPointerCapture?.(session.pointerId);
      } catch {
        // Synthetic events in tests may not have an active pointer id to capture.
      }
    }
  };

  const handleTouchMove = useEffectEvent((event: TouchEvent) => {
    const session = sessionRef.current;
    if (!session || session.pointerType !== "touch") return;
    if (!session.armed) return;
    if (event.cancelable) {
      event.preventDefault();
    } else {
      // The browser already claimed the gesture for scrolling; yield cleanly.
      endSession(false);
    }
  });
  const abortOnUnmount = useEffectEvent(() => {
    clearClickCleanupRef.current?.();
    clearClickCleanupRef.current = null;
    endSession(false);
  });

  // Native non-passive touchmove on the scroll viewport so armed touch drags
  // can prevent native scrolling while unarmed swipes remain native scroll.
  const { scroller: scrollerRef } = options;
  useEffect(() => {
    const scroller = scrollerRef.current;
    if (!scroller) return undefined;
    const onTouchMove = (event: TouchEvent) => handleTouchMove(event);
    scroller.addEventListener("touchmove", onTouchMove, { passive: false });
    return () => {
      scroller.removeEventListener("touchmove", onTouchMove);
      abortOnUnmount();
    };
  }, [scrollerRef]);

  const onRowPointerDown = (row: Row, event: ReactPointerEvent<HTMLElement>) => {
    clearClickCleanupRef.current?.();
    clearClickCleanupRef.current = null;
    suppressClickRef.current = false;
    if (sessionRef.current) return;
    if (event.pointerType === "mouse" && event.button !== 0) return;

    let dragged: Dragged | undefined;
    if (row.kind === "host" && row.host.id !== null && row.host.gone === undefined) {
      if (!latest.current.onMoveHost) return;
      dragged = { kind: "host", key: row.key, id: row.host.id, label: row.host.label };
    } else if (row.kind === "project" && !row.project.home) {
      if (!latest.current.onMoveProject) return;
      dragged = { kind: "project", key: row.key, project: row.project };
    } else {
      return;
    }

    const session: DragSession = {
      pointerId: event.pointerId,
      pointerType: event.pointerType,
      startX: event.clientX,
      startY: event.clientY,
      lastX: event.clientX,
      lastY: event.clientY,
      dragged,
      armed: event.pointerType !== "touch",
      active: false,
      drop: null,
      holdTimer: undefined,
      scrollRaf: undefined,
    };
    sessionRef.current = session;

    if (event.pointerType === "touch") {
      session.holdTimer = setTimeout(() => {
        if (sessionRef.current !== session) return;
        session.armed = true;
        activateDrag(session);
      }, TOUCH_HOLD_MS);
    }

    const onMove = (e: PointerEvent) => {
      if (sessionRef.current !== session || e.pointerId !== session.pointerId) return;
      session.lastX = e.clientX;
      session.lastY = e.clientY;
      const dist = Math.hypot(e.clientX - session.startX, e.clientY - session.startY);
      if (!session.armed) {
        if (dist > TOUCH_SLOP) endSession(false);
        return;
      }
      if (!session.active) {
        if (dist < DRAG_THRESHOLD) return;
        activateDrag(session);
      }
      hitTest(session, e.clientX, e.clientY);
      startAutoScroll(session);
    };

    const onUp = (e: PointerEvent) => {
      if (sessionRef.current !== session || e.pointerId !== session.pointerId) return;
      if (session.active) {
        session.lastX = e.clientX;
        session.lastY = e.clientY;
        hitTest(session, e.clientX, e.clientY);
      }
      endSession(true);
    };

    const onScroll = () => {
      if (sessionRef.current !== session || !session.active) return;
      hitTest(session, session.lastX, session.lastY);
    };

    const onCancel = (e: PointerEvent) => {
      if (sessionRef.current !== session || e.pointerId !== session.pointerId) return;
      endSession(false);
    };

    const onKey = (e: KeyboardEvent) => {
      if (e.key === "Escape" && sessionRef.current === session) {
        e.preventDefault();
        endSession(false, true);
      }
    };

    const onBlur = () => {
      if (sessionRef.current === session) endSession(false);
    };

    const onContextMenu = () => {
      if (sessionRef.current === session) endSession(false);
    };

    const scroller = latest.current.scroller.current;
    scroller?.addEventListener("scroll", onScroll, { passive: true });
    window.addEventListener("pointermove", onMove);
    window.addEventListener("pointerup", onUp);
    window.addEventListener("pointercancel", onCancel);
    window.addEventListener("keydown", onKey, true);
    window.addEventListener("blur", onBlur);
    window.addEventListener("contextmenu", onContextMenu, true);

    cleanupRef.current = () => {
      scroller?.removeEventListener("scroll", onScroll);
      window.removeEventListener("pointermove", onMove);
      window.removeEventListener("pointerup", onUp);
      window.removeEventListener("pointercancel", onCancel);
      window.removeEventListener("keydown", onKey, true);
      window.removeEventListener("blur", onBlur);
      window.removeEventListener("contextmenu", onContextMenu, true);
    };
  };

  return {
    drop,
    draggingKey,
    onRowPointerDown,
    consumeSuppressedClick: () => {
      if (!suppressClickRef.current) return false;
      suppressClickRef.current = false;
      return true;
    },
  };
}
