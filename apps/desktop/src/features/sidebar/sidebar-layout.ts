// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

// The sidebar's two forms and the rules for moving between them (spec
// 7.4-R5). The bounds match `tauminus_domain::sidebar`, which clamps a
// saved width the same way. Every function is O(1).

/** Width of the icon rail in CSS px. */
export const RAIL_WIDTH = 60;
/** Narrowest tree in CSS px. */
export const MIN_WIDTH = 184;
/** Widest tree in CSS px. */
export const MAX_WIDTH = 420;
/** The tree's width on a device that saved none. */
export const DEFAULT_WIDTH = 256;
/** A drag of the tree's edge below this switches to the rail. */
export const COLLAPSE_AT = 120;
/** A drag of the rail's edge above this switches to the tree. */
export const EXPAND_AT = 200;
/** How far one arrow key moves the edge. */
export const KEY_STEP = 16;

export type SidebarForm = "tree" | "rail";

/** The sidebar of this device: its form, and the tree's width, kept while the rail shows. */
export interface SidebarLayout {
  readonly form: SidebarForm;
  readonly width: number;
}

export const DEFAULT_SIDEBAR: SidebarLayout = { form: "tree", width: DEFAULT_WIDTH };

/** `width` rounded into [`MIN_WIDTH`, `max`]; a width that is not a number takes the default. */
export function clampWidth(width: number, max: number = MAX_WIDTH): number {
  const top = Math.max(MIN_WIDTH, Math.min(MAX_WIDTH, max));
  if (!Number.isFinite(width)) return Math.min(DEFAULT_WIDTH, top);
  return Math.min(top, Math.max(MIN_WIDTH, Math.round(width)));
}

/**
 * A saved sidebar as the backend or an old build left it: a known form and
 * a clamped width, else nothing, so a corrupt value never hides the sidebar.
 */
export function sanitize(value: unknown): SidebarLayout | undefined {
  if (typeof value !== "object" || value === null) return undefined;
  const v: { form?: unknown; width?: unknown } = value;
  if (v.form !== "tree" && v.form !== "rail") return undefined;
  return { form: v.form, width: clampWidth(typeof v.width === "number" ? v.width : Number.NaN) };
}

/**
 * Where a drag of the sidebar's edge to `x` px from its left leaves it.
 * The switch has hysteresis: the tree turns into the rail below
 * `COLLAPSE_AT` and the rail back into the tree above `EXPAND_AT`, so an
 * edge held near one threshold does not flicker. `max` is the widest tree
 * the window allows. The rail keeps `keep` as the tree's width for the way
 * back: the width the drag started from, since the drag itself passed
 * through the narrowest tree on its way down.
 */
export function dragTo(
  from: SidebarLayout,
  x: number,
  max: number = MAX_WIDTH,
  keep: number = from.width,
): SidebarLayout {
  if (from.form === "rail") {
    return x > EXPAND_AT ? { form: "tree", width: clampWidth(x, max) } : from;
  }
  if (x < COLLAPSE_AT) return { form: "rail", width: keep };
  return { form: "tree", width: clampWidth(x, max) };
}

/**
 * The sidebar after a key on its edge, or undefined for a key the edge
 * does not take. Left and Right move the edge `KEY_STEP` px; Left at the
 * narrowest tree turns it into the rail, Right on the rail brings the
 * tree back. Home and End go to the narrowest and the widest tree.
 */
export function keyTo(
  from: SidebarLayout,
  key: string,
  max: number = MAX_WIDTH,
): SidebarLayout | undefined {
  const top = clampWidth(MAX_WIDTH, max);
  switch (key) {
    case "ArrowLeft":
      if (from.form === "rail") return from;
      if (from.width <= MIN_WIDTH) return { form: "rail", width: from.width };
      return { form: "tree", width: clampWidth(from.width - KEY_STEP, max) };
    case "ArrowRight":
      if (from.form === "rail") return { form: "tree", width: clampWidth(from.width, max) };
      return { form: "tree", width: clampWidth(from.width + KEY_STEP, max) };
    case "Home":
      return { form: "tree", width: MIN_WIDTH };
    case "End":
      return { form: "tree", width: top };
    default:
      return undefined;
  }
}
