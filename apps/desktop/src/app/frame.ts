// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { KEY_STEP } from "@/features/sidebar/sidebar-layout.ts";
import type { SessionSpec } from "@/ipc/index.ts";

/** The narrowest work area the frame keeps beside its panels, in CSS px. */
export const MAIN_MIN = 520;
/** The tree's default width, which sets where the window turns narrow. */
export const SIDEBAR_WIDTH = 232;
/** The Inspector's width on a device that saved none, which sets where the window turns wide. */
export const INSPECTOR_WIDTH = 248;
/** Narrowest Inspector in CSS px; `tauminus_domain::inspector` clamps a saved width the same way. */
export const INSPECTOR_MIN = 200;
/** Widest Inspector in CSS px. */
export const INSPECTOR_MAX = 460;

/**
 * `width` rounded into [`INSPECTOR_MIN`, `max`]; a width that is not a
 * number takes the default. `max` never goes below `INSPECTOR_MIN`. O(1).
 */
export function clampInspector(width: number, max: number = INSPECTOR_MAX): number {
  const top = Math.max(INSPECTOR_MIN, Math.min(INSPECTOR_MAX, max));
  if (!Number.isFinite(width)) return Math.min(INSPECTOR_WIDTH, top);
  return Math.min(top, Math.max(INSPECTOR_MIN, Math.round(width)));
}

/**
 * The Inspector's width after a key on its edge, or undefined for a key the
 * edge does not take. The edge is the Inspector's left side and moves the
 * way the arrow points: Left widens the Inspector by `KEY_STEP` px and
 * Right narrows it. Home and End go to the narrowest and the widest the
 * window allows. O(1).
 */
export function inspectorKeyTo(
  width: number,
  key: string,
  max: number = INSPECTOR_MAX,
): number | undefined {
  switch (key) {
    case "ArrowLeft":
      return clampInspector(width + KEY_STEP, max);
    case "ArrowRight":
      return clampInspector(width - KEY_STEP, max);
    case "Home":
      return INSPECTOR_MIN;
    case "End":
      return clampInspector(INSPECTOR_MAX, max);
    default:
      return undefined;
  }
}

/**
 * How the body lays out its columns: `wide` docks the sidebar and the
 * Inspector beside the work area, `medium` docks the sidebar and shows the
 * Inspector as a sheet, `narrow` docks the icon rail and shows the tree and
 * the Inspector as sheets.
 */
export type FrameMode = "wide" | "medium" | "narrow";

/**
 * The mode for a body `width` px wide. Wide at `sidebar + inspector + 520`,
 * medium at `sidebar + 520`, narrow below. O(1).
 */
export function frameMode(
  width: number,
  sidebar: number = SIDEBAR_WIDTH,
  inspector: number = INSPECTOR_WIDTH,
): FrameMode {
  if (width >= sidebar + inspector + MAIN_MIN) return "wide";
  if (width >= sidebar + MAIN_MIN) return "medium";
  return "narrow";
}

/** What the status bar names for a pane, given its saved label if it opened a host. */
export type StatusHost = { kind: "local" } | { kind: "remote"; name: string };

/** The status bar's text: "Local shell" for This computer, else the host's name. */
export function statusText(host: StatusHost): string {
  return host.kind === "local" ? "Local shell" : host.name;
}

/**
 * The machine the focused pane runs on: This computer for a local shell and
 * when no pane is open, else the saved host's label, the typed address or
 * the serial port.
 */
export function statusHostOf(spec: SessionSpec | undefined): StatusHost {
  if (!spec || spec.kind === "local" || (spec.kind === "plain-agent" && spec.hostId === null))
    return { kind: "local" };
  if (spec.kind === "serial") return { kind: "remote", name: `Serial ${spec.port.path}` };
  if (spec.kind === "plain-agent") return { kind: "remote", name: spec.hostLabel };
  return { kind: "remote", name: spec.label };
}
