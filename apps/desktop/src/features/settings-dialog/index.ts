// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

export { SettingsController, SettingsMount } from "./controller.tsx";
export type { SettingsMountProps, SettingsRequest } from "./controller.tsx";
export { SettingsDialog } from "./SettingsDialog.tsx";
export type { HostChoice, SettingsDialogProps } from "./SettingsDialog.tsx";
export { applyAppearance, readAppearance } from "./appearance.ts";
export {
  readAgentsRegion,
  readCloseBehavior,
  readLaunchMode,
  readMinimizeBehavior,
  readRailLabels,
} from "./readers.ts";
