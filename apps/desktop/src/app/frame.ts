// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { formatEndpoint } from "@/features/ssh/destination.ts";
import type { SessionSpec } from "@/ipc/index.ts";

/** The narrowest work area the frame keeps beside its panels, in CSS px. */
export const MAIN_MIN = 520;
/** The tree's default width, which sets where the window turns narrow. */
export const SIDEBAR_WIDTH = 256;
/** Width of the docked Inspector. */
export const INSPECTOR_WIDTH = 320;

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
  if (!spec || spec.kind === "local") return { kind: "local" };
  if (spec.kind === "ssh") {
    return { kind: "remote", name: formatEndpoint(spec.target.destination) };
  }
  if (spec.kind === "serial") return { kind: "remote", name: `Serial ${spec.port.path}` };
  return { kind: "remote", name: spec.label };
}
