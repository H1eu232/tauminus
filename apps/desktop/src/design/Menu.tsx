// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import {
  type KeyboardEvent,
  type MouseEvent,
  type ReactNode,
  useEffect,
  useId,
  useLayoutEffect,
  useRef,
  useState,
} from "react";
import { createPortal } from "react-dom";

import { cx, uniqueKeys } from "./cx.ts";
import { composing, LAYER_ATTR } from "./focus.ts";
import { clampToWindow } from "./position.ts";
import { describedBy } from "./reason.tsx";

export interface MenuItem {
  label: string;
  icon?: ReactNode;
  /** Absent means the item is unavailable. */
  run?: () => void;
  /** Why the item is unavailable. Shown beside the label, together with `hint`. */
  reason?: string;
  danger?: boolean;
  /** Text at the right edge, such as a shortcut. */
  hint?: string;
}
export type MenuEntry = MenuItem | "sep";

export interface MenuProps {
  id?: string;
  focusDisabled?: boolean;
  x: number;
  y: number;
  label: string;
  items: readonly MenuEntry[];
  /** `refocus` is true when focus should go back to the element that opened it. */
  onClose: (refocus: boolean) => void;
  /** The element that opened the menu. A press on it is not "outside": the opener toggles the menu. */
  opener?: HTMLElement;
}

const ITEM = '[role="menuitem"]';

/**
 * A menu at a point. Up and Down move and wrap, Home and End jump, Escape
 * closes and returns focus to the opener. An unavailable item stays in the
 * list and shows its reason; a menu with no available item takes focus
 * itself, so Escape still closes it. The box is clamped 8 px inside the window.
 */
export function Menu({
  id,
  x,
  y,
  label,
  items,
  onClose,
  opener,
  focusDisabled = false,
}: MenuProps) {
  const ref = useRef<HTMLDivElement>(null);
  const baseId = useId();
  const focusable = focusDisabled ? ITEM : `${ITEM}:not([aria-disabled="true"])`;
  const keys = uniqueKeys(items.map((it) => (it === "sep" ? "\u0000sep" : it.label)));

  useLayoutEffect(() => {
    const el = ref.current;
    if (!el) return;
    // Cut to the window so a long menu scrolls instead of overflowing it.
    el.style.maxHeight = `${window.innerHeight - 16}px`;
    // The used size keeps its fraction of a pixel, which offsetWidth rounds away
    // (text is fractionally wide on some platforms), and ignores the pop-in
    // transform, which getBoundingClientRect would include.
    const used = getComputedStyle(el);
    const at = clampToWindow(
      x,
      y,
      { w: parseFloat(used.width), h: parseFloat(used.height) },
      { w: window.innerWidth, h: window.innerHeight },
    );
    el.style.left = `${at.left}px`;
    el.style.top = `${at.top}px`;
    el.style.visibility = "visible";
    (el.querySelector<HTMLElement>(focusable) ?? el).focus();
  }, [focusable, x, y]);

  useEffect(() => {
    const away = (e: PointerEvent) => {
      const t = e.target;
      if (t instanceof Node && (ref.current?.contains(t) || opener?.contains(t))) return;
      onClose(false);
    };
    const blur = () => onClose(false);
    document.addEventListener("pointerdown", away);
    window.addEventListener("resize", blur);
    window.addEventListener("blur", blur);
    return () => {
      document.removeEventListener("pointerdown", away);
      window.removeEventListener("resize", blur);
      window.removeEventListener("blur", blur);
    };
  }, [onClose, opener]);

  const onKeyDown = (e: KeyboardEvent<HTMLDivElement>) => {
    if (composing(e.nativeEvent)) return;
    const els = Array.from(ref.current?.querySelectorAll<HTMLElement>(focusable) ?? []);
    const i = els.findIndex((el) => el === document.activeElement);
    const move = (to: number) => {
      e.preventDefault();
      if (els.length > 0) els[((to % els.length) + els.length) % els.length]?.focus();
    };
    if (e.key === "Escape") {
      e.preventDefault();
      e.stopPropagation();
      onClose(true);
    } else if (e.key === "ArrowDown") move(i + 1);
    else if (e.key === "ArrowUp") move(i < 0 ? -1 : i - 1);
    else if (e.key === "Home") move(0);
    else if (e.key === "End") move(-1);
    else if (e.key === "Tab") onClose(true);
  };

  return createPortal(
    <div
      ref={ref}
      id={id}
      className="tm-menu"
      role="menu"
      aria-label={label}
      tabIndex={-1}
      // Measured at 0,0 first: a box placed at a far x would shrink to its
      // minimum width and be clamped using that width.
      style={{ left: 0, top: 0, visibility: "hidden" }}
      {...{ [LAYER_ATTR]: "" }}
      onKeyDown={onKeyDown}
    >
      {items.map((it, i) => {
        if (it === "sep") {
          // oxlint-disable-next-line jsx-a11y/control-has-associated-label -- a separator has no label
          return <div key={keys[i]} className="tm-menu-sep" role="separator" />;
        }
        const off = !it.run;
        const reason = off ? it.reason : undefined;
        return (
          <button
            key={keys[i]}
            type="button"
            role="menuitem"
            className={cx("tm-menu-item", it.danger && "tm-menu-danger")}
            aria-disabled={off || undefined}
            aria-labelledby={`${baseId}-l${i}`}
            aria-describedby={describedBy(
              reason ? `${baseId}-${i}` : undefined,
              it.hint ? `${baseId}-h${i}` : undefined,
            )}
            tabIndex={-1}
            data-reason={it.reason}
            onClick={() => {
              if (off) return;
              onClose(true);
              it.run?.();
            }}
          >
            {it.icon}
            <span
              id={`${baseId}-l${i}`}
              className={focusDisabled ? "max-w-[65%] shrink-0 wrap-break-word" : undefined}
            >
              {it.label}
            </span>
            {reason || it.hint ? (
              <span className={cx("tm-menu-note", focusDisabled && "min-w-0 wrap-anywhere")}>
                {reason ? <small id={`${baseId}-${i}`}>{reason}</small> : null}
                {it.hint ? <small id={`${baseId}-h${i}`}>{it.hint}</small> : null}
              </span>
            ) : null}
          </button>
        );
      })}
    </div>,
    document.body,
  );
}

export interface MenuAnchor {
  x: number;
  y: number;
  opener: HTMLElement;
}

/**
 * State and handlers for an element that has a menu. Right-click opens at the
 * pointer; Shift+F10, the Menu key and a button open under the element, and the
 * same button closes it again. Spread `triggerProps` on the row, call
 * `openAt(button)` from a button and pass `at.opener` to `<Menu opener>`.
 * Spread `triggerProps` on a row (right-click, Shift+F10, the Menu key,
 * aria-haspopup="menu") and `buttonProps` on a button (aria-haspopup,
 * aria-expanded and the click that opens and closes the menu).
 */
export function useMenu() {
  const [at, setAt] = useState<MenuAnchor | null>(null);
  const openAt = (el: HTMLElement, x?: number, y?: number) => {
    if (at?.opener === el && x === undefined) {
      setAt(null);
      return;
    }
    const r = el.getBoundingClientRect();
    setAt({ x: x ?? r.left + 16, y: y ?? r.bottom + 2, opener: el });
  };
  const triggerProps = {
    /** For a row: announces a menu behind it. A row gets no aria-expanded, which would mean tree expansion; a button uses `buttonProps`. */
    "aria-haspopup": "menu" as const,
    onContextMenu: (e: MouseEvent<HTMLElement>) => {
      e.preventDefault();
      e.stopPropagation();
      openAt(e.currentTarget, e.clientX, e.clientY);
    },
    onKeyDown: (e: KeyboardEvent<HTMLElement>) => {
      if (e.key === "ContextMenu" || (e.key === "F10" && e.shiftKey)) {
        e.preventDefault();
        e.stopPropagation();
        openAt(e.currentTarget);
      }
    },
  };
  /** For a button that opens the menu: announces the menu, its open state, and opens or closes it. */
  const buttonProps = {
    "aria-haspopup": "menu" as const,
    "aria-expanded": at !== null,
    onClick: (e: MouseEvent<HTMLElement>) => openAt(e.currentTarget),
  };
  const close = (refocus: boolean) => {
    const opener = at?.opener;
    setAt(null);
    if (refocus) opener?.focus();
  };
  return { at, openAt, triggerProps, buttonProps, close };
}
