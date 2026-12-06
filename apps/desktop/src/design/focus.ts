// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { type RefObject, useEffect, useEffectEvent, useState } from "react";

/** Elements the Tab key can reach. A control with aria-disabled stays reachable so its reason can show. */
export const FOCUSABLE =
  'a[href],button:not([disabled]),input:not([disabled]):not([type="hidden"]),select:not([disabled]),textarea:not([disabled]),[tabindex]:not([tabindex="-1"])';

/** Marks a control that focuses its own input when pressed, such as a terminal. */
export const PRESS_FOCUS_ATTR = "data-tm-press-focus";

/** Marks the root of a dialog, sheet, menu or listbox: focus inside any layer is never pulled back. */
export const LAYER_ATTR = "data-tm-layer";

/** A destructive dialog ignores Enter for this long after it opens, so the Enter that opened it cannot confirm. */
export const ENTER_GUARD_MS = 300;

/** True while a dialog, sheet, menu or listbox is open. Global shortcuts check it. */
export function layerOpen(): boolean {
  return document.querySelector(`[${LAYER_ATTR}]`) !== null;
}

/** An input method is composing: Escape and Enter belong to it, not to the layer. */
export function composing(e: { isComposing?: boolean; keyCode?: number }): boolean {
  return e.isComposing === true || e.keyCode === 229;
}

function shown(el: HTMLElement): boolean {
  return el.getClientRects().length > 0;
}

export function focusables(root: HTMLElement): HTMLElement[] {
  return Array.from(root.querySelectorAll<HTMLElement>(FOCUSABLE)).filter(shown);
}

/**
 * Where focus goes when a dialog opens: the element marked data-autofocus,
 * else the first field of the body, else the primary button of the footer,
 * else the first focusable element. A destructive dialog skips the primary
 * button and lands on Cancel instead.
 */
export function initialFocusTarget(root: HTMLElement, destructive = false): HTMLElement | null {
  const visible = (selector: string) =>
    Array.from(root.querySelectorAll<HTMLElement>(selector)).find(shown) ?? null;
  const marked = visible("[data-autofocus]");
  if (marked) return marked;
  if (destructive) {
    const cancel = visible(".tm-dialog-foot .tm-btn:not(.tm-btn-primary):not(.tm-btn-danger)");
    if (cancel) return cancel;
  }
  return (
    visible(
      '.tm-dialog-body input:not([disabled]):not([type="hidden"]),.tm-dialog-body textarea:not([disabled]),.tm-dialog-body select:not([disabled]),.tm-dialog-body [data-field]',
    ) ??
    visible(".tm-dialog-foot .tm-btn-primary") ??
    focusables(root)[0] ??
    null
  );
}

/** Tab and Shift+Tab wrap inside `root`. */
export function trapTab(e: KeyboardEvent, root: HTMLElement): void {
  if (e.key !== "Tab") return;
  const els = focusables(root);
  const first = els[0];
  const last = els[els.length - 1];
  if (!first || !last) {
    e.preventDefault();
    root.focus();
    return;
  }
  const active = document.activeElement;
  if (e.shiftKey && (active === first || active === root)) {
    e.preventDefault();
    last.focus();
  } else if (!e.shiftKey && active === last) {
    e.preventDefault();
    first.focus();
  } else if (!(active instanceof Node && root.contains(active))) {
    e.preventDefault();
    first.focus();
  }
}

/** Open modal roots, innermost last. Only the innermost traps Tab and takes Escape. */
const layers: HTMLElement[] = [];

function captureOpener(): HTMLElement | null {
  const active = document.activeElement;
  return active instanceof HTMLElement && active !== document.body ? active : null;
}

/** Where focus goes when the opener has been removed: the main landmark. */
function fallbackTarget(): HTMLElement | null {
  const main = document.querySelector<HTMLElement>("main, [role='main']");
  if (main && !main.hasAttribute("tabindex")) main.setAttribute("tabindex", "-1");
  return main;
}

/**
 * Whether a closed layer left focus nowhere of its own: on the page body, or
 * on the main landmark it falls back to when its opener is gone.
 */
export function focusFellBack(): boolean {
  const active = document.activeElement;
  return active === null || active === document.body || active.matches("main, [role='main']");
}

export interface ModalFocusOptions {
  /** Escape was pressed in the innermost layer, also when focus had fallen to the page body. */
  onEscape: () => void;
  destructive?: boolean;
}

/**
 * Modal focus. The opener is read while rendering, before any child can take
 * focus with autoFocus. On mount focus moves in (unless a child already holds
 * it). One document listener per layer handles Tab and Escape for the
 * innermost layer only, so a nested dialog, or a menu or listbox opened from a
 * dialog, never reaches the outer trap. Focus that leaves for the page behind is
 * pulled back, and the opener gets focus again on unmount, or the main landmark
 * when the opener is gone; a layer closing under another leaves focus alone.
 */
export function useModalFocus(
  ref: RefObject<HTMLElement | null>,
  { onEscape, destructive = false }: ModalFocusOptions,
): void {
  const [opener] = useState(captureOpener);
  const escape = useEffectEvent(onEscape);
  useEffect(() => {
    const root = ref.current;
    if (!root) return undefined;
    const mounted = performance.now();
    layers.push(root);
    if (!root.contains(document.activeElement)) {
      (initialFocusTarget(root, destructive) ?? root).focus();
    }
    let offered: KeyboardEvent | undefined;
    const onEscapeUnhandled = (e: KeyboardEvent) => {
      if (offered !== e) return;
      offered = undefined;
      if (e.defaultPrevented) return;
      e.preventDefault();
      e.stopPropagation();
      escape();
    };
    const onKey = (e: KeyboardEvent) => {
      if (layers[layers.length - 1] !== root || composing(e)) return;
      const target = e.target;
      const inside = target instanceof Node && root.contains(target);
      // Focus that fell to the body (its element was removed) still belongs to the top layer.
      const loose = target === document.body || target === document.documentElement;
      if (!inside && !loose) return;
      // A native dialog opened from inside this layer owns its own keys.
      const nested = target instanceof Element ? target.closest("dialog") : null;
      if (nested && nested !== root && root.contains(nested)) return;
      if (e.key === "Enter" && destructive && performance.now() - mounted < ENTER_GUARD_MS) {
        e.preventDefault();
        e.stopPropagation();
      } else if (e.key === "Escape") {
        if (inside) {
          // A control inside the layer may use Escape first, as a search
          // field does to clear its query; the bubble listener below closes
          // the layer only when nothing did.
          offered = e;
          return;
        }
        e.preventDefault();
        e.stopPropagation();
        escape();
      } else if (e.key === "Tab") {
        trapTab(e, root);
      }
    };
    const guard = (e: FocusEvent) => {
      const target = e.target;
      if (layers[layers.length - 1] !== root || !(target instanceof Element)) return;
      if (root.contains(target) || target.closest(`[${LAYER_ATTR}]`)) return;
      (initialFocusTarget(root, destructive) ?? root).focus();
    };
    document.addEventListener("keydown", onKey, true);
    document.addEventListener("keydown", onEscapeUnhandled);
    document.addEventListener("focusin", guard);
    return () => {
      document.removeEventListener("keydown", onKey, true);
      document.removeEventListener("keydown", onEscapeUnhandled);
      document.removeEventListener("focusin", guard);
      const at = layers.lastIndexOf(root);
      if (at >= 0) layers.splice(at, 1);
      // A layer that closes under another, as a sheet does when the window
      // widens, leaves focus with the layer on top: moving it out would make
      // that layer pull it back to its first field.
      if (at >= 0 && at < layers.length) return;
      (opener?.isConnected ? opener : fallbackTarget())?.focus();
    };
  }, [ref, opener, destructive]);
}
