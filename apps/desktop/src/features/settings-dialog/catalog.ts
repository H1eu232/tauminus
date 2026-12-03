// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

/** The twelve groups of spec 22.1-R3, in their fixed order. */
export const GROUPS = [
  { id: "appearance", label: "Appearance", fills: null },
  { id: "workspace", label: "Workspace & navigation", fills: null },
  { id: "terminal", label: "Terminal", fills: "M3 Hosts and connections" },
  { id: "connections", label: "Connections & hosts", fills: "M3 Hosts and connections" },
  { id: "agents", label: "Agents & sessions", fills: "M5 Agents and the Agents list" },
  { id: "files", label: "Files & transfers", fills: "M7 Files, editor and Git" },
  { id: "notifications", label: "Notifications", fills: "M5 Agents and the Agents list" },
  { id: "shortcuts", label: "Keyboard shortcuts", fills: null },
  { id: "security", label: "Security, vault & sync", fills: "M9 Host tools, Settings and updates" },
  { id: "history", label: "History & recordings", fills: "M9 Host tools, Settings and updates" },
  { id: "updates", label: "Updates & dependencies", fills: "M9 Host tools, Settings and updates" },
  { id: "about", label: "About & diagnostics", fills: "M9 Host tools, Settings and updates" },
] as const;

export type GroupId = (typeof GROUPS)[number]["id"];

/** What the dialog shows about one setting. The store owns the value, the kind and the flags. */
export interface Entry {
  /** The store's setting id. */
  readonly id: string;
  readonly group: GroupId;
  readonly label: string;
  readonly description: string;
  /** Extra words the search matches besides the label, description and group. */
  readonly keywords?: string;
  /** Display text of a choice, by value. A value without one shows as is. */
  readonly optionLabels?: Readonly<Record<string, string>>;
  /** Choices that cannot be picked yet, by value, with the reason. */
  readonly unavailableOptions?: Readonly<Record<string, string>>;
  /** The control shows a font family: a missing one shows its fallback. */
  readonly font?: boolean;
  readonly unit?: string;
}

const TRAY_REASON =
  "Needs the tray, which arrives with milestone M4 Runtimes and session discovery";

/** The settings this build shows. A group without entries names the milestone that fills it. */
export const CATALOG: readonly Entry[] = [
  {
    id: "appearance.theme",
    group: "appearance",
    label: "Theme",
    description: "System follows the OS setting and changes with it.",
    keywords: "dark light mode colour color",
    optionLabels: { system: "System", dark: "Dark", light: "Light" },
  },
  {
    id: "appearance.uiFont",
    group: "appearance",
    label: "Interface font",
    description: "Used for menus, labels and dialogs. Separate from the terminal font.",
    keywords: "typeface",
    font: true,
  },
  {
    id: "appearance.uiSize",
    group: "appearance",
    label: "Interface text size",
    description: "Scales interface text. Terminal size is set under Terminal.",
    keywords: "font size zoom",
    optionLabels: { small: "Small", default: "Default", large: "Large" },
  },
  {
    id: "appearance.density",
    group: "appearance",
    label: "Density",
    description: "Row and control height in lists, tabs and menus.",
    keywords: "spacing compact",
    optionLabels: { compact: "Compact", default: "Default", comfortable: "Comfortable" },
  },
  {
    id: "appearance.motion",
    group: "appearance",
    label: "Reduced motion",
    description: "System follows the OS accessibility setting.",
    keywords: "animation accessibility",
    optionLabels: { system: "System", reduce: "Reduce", full: "Full motion" },
  },
  {
    id: "appearance.avatars",
    group: "appearance",
    label: "Show repository avatars",
    description:
      "Shows the GitHub owner's avatar on a project. Tauminus fetches it, so GitHub learns which owners you work with.",
    keywords: "github avatar owner organisation organization logo privacy",
  },
  {
    id: "workspace.onLaunch",
    group: "workspace",
    label: "On launch",
    description: "What opens when Tauminus starts on this device.",
    keywords: "restore startup",
    optionLabels: { restore: "Restore last workspace", terminal: "New local terminal" },
  },
  {
    id: "workspace.railLabels",
    group: "workspace",
    label: "Names under rail icons",
    description: "Short names under each host icon in the collapsed sidebar.",
    keywords: "rail sidebar collapsed labels",
  },
  {
    id: "workspace.agentsRegion",
    group: "workspace",
    label: "Agents region in the sidebar",
    description:
      "The cross-host agent list below Hosts. The rail keeps its Agents button either way.",
    keywords: "agents sidebar",
  },
  {
    id: "workspace.closeButton",
    group: "workspace",
    label: "Close button",
    description: "Quit closes the window and the app. Terminals and transfers on this device end.",
    keywords: "tray quit window",
    optionLabels: { quit: "Quit", tray: "Close to tray" },
    unavailableOptions: { tray: TRAY_REASON },
  },
  {
    id: "workspace.minimizeButton",
    group: "workspace",
    label: "Minimize button",
    description: "Where the window goes when it is minimized.",
    keywords: "window tray taskbar",
    optionLabels: { taskbar: "Taskbar", tray: "Tray" },
    unavailableOptions: { tray: TRAY_REASON },
  },
  {
    id: "files.concurrent",
    group: "files",
    label: "Concurrent transfers",
    description:
      "How many transfers run at once on this device, from 1 to 8. Each uses a session of its own on the host, and a server allows only so many. Lowering it interrupts nothing.",
    keywords: "queue parallel upload download sftp",
    unit: "transfers",
  },
  {
    id: "files.historyKeep",
    group: "files",
    label: "Transfers kept in history",
    description:
      "How many finished transfers the queue keeps listed once you have seen them, from 0 to 200. A failed transfer stays with its cause and Retry until you retry, cancel or clear it, up to 1000. Clearing the history removes rows and never a transferred file.",
    keywords: "queue finished clear",
    unit: "transfers",
  },
];
