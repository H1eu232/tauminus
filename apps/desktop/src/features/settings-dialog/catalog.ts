// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { parseAgentArguments } from "@/ipc/agent-arguments.ts";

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
  /** The family a missing font falls back to, when it is not the interface fallback. */
  readonly fontFallback?: string;
  readonly unit?: string;
  readonly validateText?: (text: string) => string | undefined;
}

export const NO_TRAY_CLOSE_REASON =
  "No system tray is available on this desktop. Close falls back to minimizing the window.";
export const NO_TRAY_MINIMIZE_REASON =
  "No system tray is available on this desktop. Minimize goes to the taskbar.";

/** Annotates tray-dependent settings when the OS desktop provides no system tray. */
export function catalogForTray(
  entries: readonly Entry[],
  trayAvailable: boolean,
): readonly Entry[] {
  if (trayAvailable) return entries;
  return entries.map((entry) => {
    if (entry.id === "workspace.closeButton") {
      return {
        ...entry,
        description: `${entry.description} ${NO_TRAY_CLOSE_REASON}`,
        unavailableOptions: { ...entry.unavailableOptions, tray: NO_TRAY_CLOSE_REASON },
      };
    }
    if (entry.id === "workspace.minimizeButton") {
      return {
        ...entry,
        description: `${entry.description} ${NO_TRAY_MINIMIZE_REASON}`,
        unavailableOptions: { ...entry.unavailableOptions, tray: NO_TRAY_MINIMIZE_REASON },
      };
    }
    return entry;
  });
}

/** The settings this build shows. A group without entries names the milestone that fills it. */
export const CATALOG: readonly Entry[] = [
  {
    id: "agents.defaultRuntime",
    group: "agents",
    label: "Default runtime",
    description: "Choose how new agent sessions run on this host.",
    optionLabels: { plain: "Plain PTY", tmux: "tmux" },
  },
  ...Object.entries({
    claude: "Claude Code",
    codex: "Codex",
    opencode: "OpenCode",
    gemini: "Gemini CLI",
  }).map(([cli, name]): Entry => ({
    id: `agents.${cli}Args`,
    group: "agents",
    label: `${name} launch arguments`,
    validateText: (text) =>
      parseAgentArguments(text)
        ? undefined
        : "Enter a JSON array with up to 64 string arguments and 8192 bytes of text.",
    description:
      'Enter a JSON array such as ["--model", "my model"]. Each entry is passed as one argument at the next launch.',
  })),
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
    description:
      "Close to tray keeps connections, agents, transfers and forwards running. Quit asks first.",
    keywords: "tray quit window",
    optionLabels: { quit: "Quit", tray: "Close to tray" },
  },
  {
    id: "workspace.minimizeButton",
    group: "workspace",
    label: "Minimize button",
    description: "Where the window goes when it is minimized.",
    keywords: "window tray taskbar",
    optionLabels: { taskbar: "Taskbar", tray: "Tray" },
  },
  {
    id: "terminal.font",
    group: "terminal",
    label: "Terminal font",
    description:
      "Monospace font for terminals. A font missing on this device shows its fallback, and each device keeps its own.",
    keywords: "monospace typeface",
    font: true,
    fontFallback: "JetBrains Mono",
  },
  {
    id: "terminal.size",
    group: "terminal",
    label: "Font size",
    description: "Terminal text size, from 10 to 20 px. Open terminals resize at once.",
    keywords: "zoom text",
    unit: "px",
  },
  {
    id: "terminal.lineHeight",
    group: "terminal",
    label: "Line height",
    description: "Space between terminal lines, as a multiple of the font size.",
    keywords: "spacing",
  },
  {
    id: "terminal.ligatures",
    group: "terminal",
    label: "Font ligatures",
    description:
      "Joins characters such as => and != when the font has ligatures. Off shows commands as the bytes that run. A terminal with them on uses the DOM renderer.",
    keywords: "arrow font",
  },
  {
    id: "terminal.scheme",
    group: "terminal",
    label: "Colour scheme",
    description:
      "Follow app theme uses the Light or Dark palette. High contrast raises every colour to a contrast ratio of 7.",
    keywords: "color palette ansi contrast",
    optionLabels: { follow: "Follow app theme", contrast: "High contrast" },
  },
  {
    id: "terminal.cursor",
    group: "terminal",
    label: "Cursor style",
    description: "Shape of the terminal cursor.",
    optionLabels: { block: "Block", bar: "Bar", underline: "Underline" },
  },
  {
    id: "terminal.cursorBlink",
    group: "terminal",
    label: "Blinking cursor",
    description: "Off keeps the cursor steady.",
    keywords: "blink",
  },
  {
    id: "terminal.scrollback",
    group: "terminal",
    label: "Scrollback lines",
    description:
      "Lines of history kept per terminal, from 1000 to 100000. Terminals opened after Apply use it; open terminals keep theirs. A host can override it.",
    keywords: "history buffer",
    unit: "lines",
  },
  {
    id: "terminal.copyOnSelect",
    group: "terminal",
    label: "Copy on select",
    description: "Selecting text copies it to the system clipboard.",
    keywords: "clipboard",
  },
  {
    id: "terminal.paste",
    group: "terminal",
    label: "Multi-line paste",
    description:
      "Whether a paste of several lines asks first and shows the target. Production hosts always ask.",
    keywords: "clipboard confirm",
    optionLabels: { ask: "Ask first", always: "Paste without asking" },
  },
  {
    id: "terminal.clipboard",
    group: "terminal",
    label: "Clipboard access (OSC 52)",
    description:
      "Whether a session may write to or read from the system clipboard over OSC 52. Denied by default; a host can override it.",
    keywords: "osc 52 copy paste permission",
    optionLabels: { deny: "Deny", write: "Allow write only", both: "Allow read and write" },
  },
  {
    id: "terminal.bell",
    group: "terminal",
    label: "Bell",
    description: "What a terminal bell does. A host can override it.",
    keywords: "beep sound flash",
    optionLabels: { visual: "Mark the tab", sound: "Sound", off: "Off" },
  },
  {
    id: "terminal.historySuggestions",
    group: "terminal",
    label: "History suggestions",
    description: "Show inline suggestions from host history and snippets in bash and sh.",
    keywords: "shell command history suggestion",
  },
  {
    id: "terminal.shellIntegration",
    group: "terminal",
    label: "Shell integration",
    description:
      "Marks prompts and command results when the shell reports them. Terminals opened afterwards use it; open terminals keep theirs. A host can override it.",
    keywords: "prompt osc 133 marks",
  },
  {
    id: "connections.autoReconnect",
    group: "connections",
    label: "Auto-reconnect",
    description:
      "Retry with backoff after a dropped connection. Off leaves the host down until you choose Reconnect.",
    keywords: "retry drop",
  },
  {
    id: "connections.timeout",
    group: "connections",
    label: "Connect timeout",
    description: "Seconds a connection attempt may take before it fails, from 5 to 120.",
    keywords: "seconds wait",
    unit: "s",
  },
  {
    id: "connections.keepalive",
    group: "connections",
    label: "Keepalive interval",
    description:
      "Seconds between keepalive probes on a quiet link, from 0 to 300. 0 turns them off.",
    keywords: "serveraliveinterval idle",
    unit: "s",
  },
  {
    id: "connections.jump",
    group: "connections",
    label: "Jump host",
    description:
      "Hosts to reach the server through, as ProxyJump writes them, for example ops@bastion:2222. Only a host that sets no route of its own uses it.",
    keywords: "bastion proxyjump proxy",
  },
  {
    id: "connections.identity",
    group: "connections",
    label: "Identity",
    description:
      "Vault identity id offered at login by every host that has none of its own, so choose one you would give to any of them. Empty leaves each host to its own login or the SSH agent.",
    keywords: "key ssh vault login",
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
  {
    id: "files.autoSave",
    group: "files",
    label: "Auto save",
    description:
      "Saves a file in the editor 900 ms after you stop typing. Guarded and production hosts always save by hand, and so does a file whose last save did not go through, until you save it by hand.",
    keywords: "editor save automatic",
  },
];
