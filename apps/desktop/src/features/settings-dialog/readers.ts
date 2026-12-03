// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import type { SettingView } from "@/ipc/index.ts";

import { valueOf } from "./appearance.ts";

// One reader per setting this dialog registers (EPIC decision D9). Each takes
// the list the store returns and answers with the typed value, or the
// default when the store does not hold the setting. The shell calls these.

export type LaunchMode = "restore" | "terminal";

/**
 * The saved key bindings (`input.keymap`), as the text the store holds, or
 * `undefined` when the store does not hold the setting. `features/keymap/editing.ts`
 * reads the text.
 */
export function readKeymap(views: readonly SettingView[]): string | undefined {
  const value = valueOf(views, "input.keymap");
  return typeof value === "string" ? value : undefined;
}

/** What opens when the app starts (`workspace.onLaunch`). */
export function readLaunchMode(views: readonly SettingView[]): LaunchMode {
  return valueOf(views, "workspace.onLaunch") === "terminal" ? "terminal" : "restore";
}

/** Whether the first-launch hint has shown on this device (`start.hintShown`). */
export function readHintShown(views: readonly SettingView[]): boolean {
  return valueOf(views, "start.hintShown") === true;
}

/** Whether the collapsed sidebar shows names under host icons (`workspace.railLabels`). */
export function readRailLabels(views: readonly SettingView[]): boolean {
  return valueOf(views, "workspace.railLabels") !== false;
}

/** Whether project rows show their GitHub owner's avatar (`appearance.avatars`). */
export function readShowAvatars(views: readonly SettingView[]): boolean {
  return valueOf(views, "appearance.avatars") !== false;
}

/** Whether the sidebar shows the Agents region (`workspace.agentsRegion`). */
export function readAgentsRegion(views: readonly SettingView[]): boolean {
  return valueOf(views, "workspace.agentsRegion") !== false;
}

export type CloseBehavior = "quit" | "tray";
export type MinimizeBehavior = "taskbar" | "tray";

/** The chosen Close button behaviour (`workspace.closeButton`). */
export function readCloseBehavior(views: readonly SettingView[]): CloseBehavior {
  return valueOf(views, "workspace.closeButton") === "tray" ? "tray" : "quit";
}

/** The chosen Minimize button behaviour (`workspace.minimizeButton`). */
export function readMinimizeBehavior(views: readonly SettingView[]): MinimizeBehavior {
  return valueOf(views, "workspace.minimizeButton") === "tray" ? "tray" : "taskbar";
}

/**
 * What Close does today. The tray arrives with M4-10, which reads the chosen
 * value above; until then the window quits whatever is chosen, and the dialog
 * offers no other choice.
 */
export function effectiveCloseBehavior(_views: readonly SettingView[]): CloseBehavior {
  return "quit";
}

/** What Minimize does today; see `effectiveCloseBehavior`. */
export function effectiveMinimizeBehavior(_views: readonly SettingView[]): MinimizeBehavior {
  return "taskbar";
}
