// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import type { Action } from "@/features/keymap/keymap.ts";
import { paneIds } from "@/features/workspace/layout.ts";
import type { ImportKind, RuntimeClient } from "@/ipc/index.ts";
import { messageOf } from "@/features/hosts/hosts-store.ts";

import type { LegacyDialog } from "./legacy-bridge.ts";
import type { AppShell } from "./shell.ts";

/** Where the palette lists a command. Legacy dialogs sit under "Host tools" until M9-12. */
export type CommandGroup =
  | "Navigate"
  | "Terminal & agents"
  | "Project & sessions"
  | "Host tools"
  | "Settings";

export interface Command {
  /** A keymap action id, or a dotted id for a command no key is bound to. */
  id: string;
  label: string;
  /** Words the palette matches besides the label. */
  keywords: readonly string[];
  target?: string;
  group: CommandGroup;
  /** `undefined` when the command can run, else why it cannot. Read again on every run. */
  available?: () => string | undefined;
  run: () => void | Promise<void>;
}

export type CommandResult =
  | { status: "ran" }
  | { status: "unavailable"; reason: string }
  | { status: "unknown" };

/**
 * Every command the window offers. One `run` serves keys, the palette, the
 * menu and buttons: it checks availability first and never runs a command
 * that reports a reason. O(1) per lookup, O(n) to list.
 */
export class CommandRegistry {
  readonly #commands = new Map<string, Command>();

  /** Adds a command. A second command under one id is a bug and throws. */
  register(command: Command): void {
    if (this.#commands.has(command.id))
      throw new Error(`command ${command.id} is registered twice`);
    this.#commands.set(command.id, command);
  }

  get(id: string): Command | undefined {
    return this.#commands.get(id);
  }

  has(id: string): boolean {
    return this.#commands.has(id);
  }

  /** In registration order. */
  list(): readonly Command[] {
    return [...this.#commands.values()];
  }

  /** The reason `id` cannot run now, `undefined` when it can or is unknown. */
  unavailableReason(id: string): string | undefined {
    return this.#commands.get(id)?.available?.();
  }

  /**
   * Runs `id` unless its availability check returns a reason. A handler that
   * returns a promise is not awaited: a failure is logged, since no caller
   * can act on it.
   */
  run(id: string): CommandResult {
    const command = this.#commands.get(id);
    if (!command) return { status: "unknown" };
    return runCommand(command);
  }
}

/** Contextual palette entries use the same execution check as registered commands. */
export function runCommand(command: Command, beforeRun?: () => void): CommandResult {
  const reason = command.available?.();
  if (reason !== undefined) return { status: "unavailable", reason };
  beforeRun?.();
  const done = command.run();
  if (done) done.catch((error: unknown) => console.warn(`command ${command.id} failed`, error));
  return { status: "ran" };
}

/** The palette's import commands, and the source each reads. */
const IMPORTS = {
  "hosts.importPutty": "putty",
  "hosts.importPuttyExport": "puttyExport",
  "hosts.importMobaXterm": "mobaXterm",
  "hosts.importSecureCrt": "secureCrt",
  "hosts.importCsv": "csv",
} as const satisfies Record<string, ImportKind>;

const NO_TAB = "No tab is open";
const NO_TERMINAL = "No terminal is open";

/** `undefined` when `have` is there, else the reason a command that needs it cannot run. */
const missing = (have: unknown, what: string) =>
  have ? undefined : `${what} is not available in this window`;

/**
 * Registers the keymap's actions and the frame's own commands on
 * `shell.commands`. The label of an action is the one the palette showed
 * before the registry; the handlers are the old `run` switch, one each.
 */
export function registerCommands(shell: AppShell): void {
  const { commands: registry, workspace: w, legacy } = shell;
  const add = (
    id:
      | Action
      | "app.startScreen"
      | "app.quit"
      | "palette.projects"
      | "layout.reset"
      | "workspace.saveAs"
      | "workspace.open"
      | "workspace.delete"
      | "workspace.retained",
    label: string,
    group: CommandGroup,
    keywords: readonly string[],
    run: Command["run"],
    available?: Command["available"],
    target?: string,
  ) =>
    registry.register({
      id,
      label,
      group,
      keywords,
      run,
      ...(available ? { available } : {}),
      ...(target ? { target } : {}),
    });
  const needTab = () => (w.activeTab ? undefined : NO_TAB);
  const needTerminal = () => (shell.activeController() ? undefined : NO_TERMINAL);
  /** Runs `act`, then hands the keyboard back to the pane, as every pane command did. */
  const refocus =
    (act: () => void): Command["run"] =>
    () => {
      act();
      shell.focusActivePane();
    };

  const needWorkspaces = () =>
    shell.namedWorkspaces ? undefined : "Workspace storage is unavailable";
  add(
    "workspace.saveAs",
    "Save workspace as",
    "Project & sessions",
    ["layout"],
    () => shell.setWorkspaceAction("save"),
    needWorkspaces,
  );
  add(
    "workspace.open",
    "Open workspace",
    "Project & sessions",
    ["layout", "restore"],
    () => shell.setWorkspaceAction("open"),
    needWorkspaces,
  );
  add(
    "workspace.delete",
    "Delete workspace",
    "Project & sessions",
    ["layout", "remove"],
    () => shell.setWorkspaceAction("delete"),
    needWorkspaces,
  );

  add(
    "workspace.retained",
    "Return to running terminal",
    "Project & sessions",
    ["workspace", "background", "previous", "close"],
    () => shell.setWorkspaceAction("retained"),
    () =>
      w.getRetainedTerminals().length
        ? undefined
        : "No terminals from previous workspaces are running",
  );

  add("palette.open", "Show all commands", "Navigate", ["search", "find"], () =>
    shell.setPaletteOpen(true),
  );
  add(
    "palette.projects",
    "Find a project or tab",
    "Navigate",
    ["switch project", "switch tab"],
    () => shell.setPaletteOpen(true, "projects"),
  );
  add(
    "hosts.toggle",
    "Switch the sidebar between tree and rail",
    "Navigate",
    ["sidebar", "panel", "collapse", "expand", "hosts"],
    () => shell.toggleSidebar(),
  );
  add(
    "layout.reset",
    "Reset layout",
    "Navigate",
    ["sizes", "sidebar width", "inspector width", "splits", "default"],
    () => shell.resetLayout(),
  );
  add(
    "app.startScreen",
    "Open start screen",
    "Navigate",
    ["start", "home", "restore", "recent"],
    () => shell.openStart(),
  );
  add(
    "app.settings",
    "Settings",
    "Settings",
    ["preferences", "options", "theme", "appearance"],
    () => shell.settings.open(),
    () => (shell.settings.available ? undefined : "Settings are not available in this window"),
    "App",
  );
  add("app.quit", "Quit Tauminus", "Navigate", ["exit", "close"], () => shell.requestQuit());

  add(
    "tab.new",
    "New local terminal",
    "Terminal & agents",
    ["tab", "terminal", "shell", "local", "new tab"],
    async () => {
      await shell.newLocalTerminal();
    },
    undefined,
    "This computer",
  );
  add(
    "tab.close",
    "Close tab",
    "Project & sessions",
    [],
    // Asks first when that ends what runs in the tab; the answer refocuses.
    () => {
      const tab = w.activeTab;
      if (tab) shell.requestCloseTab(tab.id);
    },
    needTab,
  );
  add(
    "tab.next",
    "Next tab",
    "Project & sessions",
    [],
    refocus(() => w.cycleTab(1)),
    needTab,
  );
  add(
    "tab.previous",
    "Previous tab",
    "Project & sessions",
    [],
    refocus(() => w.cycleTab(-1)),
    needTab,
  );
  add(
    "tab.moveLeft",
    "Move tab left",
    "Project & sessions",
    ["reorder"],
    refocus(() => w.moveActiveTab(-1)),
    needTab,
  );
  add(
    "tab.moveRight",
    "Move tab right",
    "Project & sessions",
    ["reorder"],
    refocus(() => w.moveActiveTab(1)),
    needTab,
  );

  const noSplit = () =>
    needTab() ??
    (w.activeTab?.diff ? "A diff tab cannot be split." : undefined) ??
    // A session's tab shows its windows itself; a split would attach it twice.
    (w.focusedSpec()?.kind === "runtime" || w.focusedSpec()?.kind === "runtime-new"
      ? "A tmux tab shows its windows itself: open another with New tmux window"
      : undefined);
  add(
    "pane.splitRight",
    "Split pane right",
    "Project & sessions",
    ["vertical"],
    refocus(() => void shell.splitPane("row")),
    noSplit,
  );
  add(
    "pane.splitDown",
    "Split pane down",
    "Project & sessions",
    ["horizontal"],
    refocus(() => void shell.splitPane("column")),
    noSplit,
  );
  registry.register({
    id: "pane.maximize" satisfies Action,
    get label() {
      const tab = w.activeTab;
      return tab && shell.getState().maximized === tab.id ? "Restore panes" : "Maximise pane";
    },
    group: "Project & sessions",
    keywords: ["full screen", "restore panes", "maximize", "maximise pane"],
    run: () => shell.toggleMaximize(),
    available: () =>
      needTab() ??
      (w.activeTab?.root.kind === "split" ? undefined : "Split the tab into panes first"),
  });
  add(
    "pane.close",
    "Close pane",
    "Project & sessions",
    [],
    // Asks first when that ends what runs in the pane; the answer refocuses.
    () => shell.requestClosePane(),
    needTab,
  );
  for (const [id, label, side] of [
    ["pane.focusLeft", "Focus pane on the left", "left"],
    ["pane.focusRight", "Focus pane on the right", "right"],
    ["pane.focusUp", "Focus pane above", "up"],
    ["pane.focusDown", "Focus pane below", "down"],
  ] as const) {
    add(id, label, "Project & sessions", ["move"], () => w.focusNeighbor(side), needTab);
  }

  add(
    "terminal.copy",
    "Copy selection",
    "Terminal & agents",
    ["clipboard"],
    () => shell.copySelection(),
    needTerminal,
  );
  add(
    "terminal.paste",
    "Paste",
    "Terminal & agents",
    ["clipboard"],
    () => shell.pasteClipboard(),
    needTerminal,
  );
  add(
    "terminal.clear",
    "Clear scrollback",
    "Terminal & agents",
    ["reset"],
    () => shell.activeController()?.terminal.clear(),
    needTerminal,
  );
  add(
    "terminal.fillPassword",
    "Type this host's password at its prompt",
    "Terminal & agents",
    ["secret", "login"],
    () => shell.fillPassword(),
    needTerminal,
  );
  add(
    "terminal.complete",
    "Complete the command being typed",
    "Terminal & agents",
    ["suggest", "autocomplete"],
    () => void shell.activeController()?.complete(),
    needTerminal,
  );
  add(
    "broadcast.toggle",
    "Broadcast input: add or remove this pane",
    "Terminal & agents",
    ["type together"],
    refocus(() => {
      const pane = w.activeTab?.focused;
      if (pane) shell.broadcast.toggle(pane);
    }),
    needTab,
  );
  add(
    "broadcast.tab",
    "Broadcast input to every pane in this tab",
    "Terminal & agents",
    ["type together"],
    refocus(() => {
      const tab = w.activeTab;
      if (tab) shell.broadcast.set(paneIds(tab.root));
    }),
    needTab,
  );
  add(
    "broadcast.off",
    "Stop broadcasting input",
    "Terminal & agents",
    ["type together"],
    refocus(() => shell.broadcast.clear()),
  );
  add(
    "recording.toggle",
    "Record this pane, or stop recording it",
    "Terminal & agents",
    ["capture"],
    () => shell.toggleRecording(),
    () => missing(shell.recordings, "Recording") ?? needTerminal(),
  );
  const noControl = () =>
    missing(shell.runtime, "tmux") ??
    (shell.focusedRuntime()?.kind === "control"
      ? undefined
      : "The focused pane is not a tmux session in control mode");
  const noRuntime = () =>
    missing(shell.runtime, "tmux") ??
    (shell.focusedRuntime() === undefined ? "The focused pane is not a tmux session" : undefined);
  const runtimeCall =
    (call: (client: RuntimeClient, control: number) => Promise<unknown>) => () => {
      const focused = shell.focusedRuntime();
      if (focused?.kind !== "control" || !shell.runtime) return;
      call(shell.runtime, focused.control).catch((error: unknown) =>
        shell.hosts.notify(`tmux: ${messageOf(error)}`),
      );
    };
  add(
    "tmux.newWindow",
    "New tmux window",
    "Terminal & agents",
    [],
    runtimeCall((client, control) => client.newWindow(control)),
    noControl,
  );
  add(
    "tmux.detach",
    "Detach from tmux, leaving its windows running",
    "Terminal & agents",
    [],
    () => {
      const focused = shell.focusedRuntime();
      if (focused?.kind === "pty") {
        // tmux's own client ends with its terminal, and the session goes on.
        const tab = shell.workspace.activeTab;
        if (tab) shell.workspace.closeTab(tab.id);
      } else {
        shell.detachRuntime();
      }
    },
    () => (shell.focusedDetached() ? "This tab is detached already" : noRuntime()),
  );
  add(
    "tmux.fullView",
    "Open full tmux view, with all the panes of a split window",
    "Terminal & agents",
    ["split", "panes"],
    () => shell.openFullTmuxView(),
    noControl,
  );
  add(
    "tmux.attachAgain",
    "Attach this tmux session again",
    "Terminal & agents",
    ["reattach"],
    () => shell.attachRuntimeAgain(),
    () => (shell.focusedDetached() ? undefined : "This tab is not detached"),
  );

  // ~/.ssh/config opens Add host on its list, where the hosts are chosen.
  add("hosts.import", "Import hosts from ~/.ssh/config", "Host tools", ["import", "migrate"], () =>
    shell.addHost("sshConfig"),
  );
  for (const [id, label] of [
    ["hosts.importPutty", "Import hosts from PuTTY on this computer"],
    ["hosts.importPuttyExport", "Import hosts from a PuTTY .reg export"],
    ["hosts.importMobaXterm", "Import hosts from MobaXterm"],
    ["hosts.importSecureCrt", "Import hosts from SecureCRT"],
    ["hosts.importCsv", "Import hosts from a CSV file"],
  ] as const) {
    add(id, label, "Host tools", ["import", "migrate"], () => {
      shell.showTree();
      return shell.hosts.importFrom(IMPORTS[id]).then(
        () => undefined,
        (error: unknown) => shell.hosts.notify(`Import failed: ${messageOf(error)}`),
      );
    });
  }

  // Legacy dialogs: each opens through the bridge M9-12 deletes.
  const dialog = (
    id: Action,
    label: string,
    keywords: readonly string[],
    which: LegacyDialog,
    available?: Command["available"],
  ) => add(id, label, "Host tools", keywords, () => legacy.open(which), available);
  add(
    "hosts.add",
    "Add host",
    "Host tools",
    ["new host", "connect", "ssh", "server", "remote"],
    () => shell.addHost(),
  );
  dialog("vault.open", "Open the vault", ["keys", "passwords", "identities"], "vault");
  add("vault.lock", "Lock the vault", "Host tools", ["keys", "passwords"], () => {
    shell.vault.lock().catch((error: unknown) => console.warn("lock failed", error));
  });
  dialog("sync.open", "Sync hosts and snippets with other devices", ["devices"], "sync", () =>
    missing(shell.sync, "Sync"),
  );
  dialog("history.open", "Search the command history", ["commands", "past"], "history", () =>
    missing(shell.history, "History"),
  );
  add(
    "forwards.open",
    "Port forwarding",
    "Host tools",
    ["tunnel", "ssh -L"],
    () => shell.openHostTools(shell.focusedHost()?.id ?? null, false, "Tunnels"),
    () => missing(shell.forwards, "Port forwarding"),
  );
  dialog("snippets.open", "Snippets", ["saved commands"], "snippets", () =>
    missing(shell.snippets, "Snippets"),
  );
  dialog("serial.open", "Open a serial port", ["com", "tty"], "serial", () =>
    missing(shell.serial, "Serial"),
  );
  dialog(
    "recordings.open",
    "Recordings: play back recorded sessions",
    ["replay"],
    "recordings",
    () => missing(shell.recordings, "Recordings"),
  );
  dialog("triggers.open", "Highlight sets and triggers", ["highlight", "rules"], "triggers", () =>
    missing(shell.triggers, "Highlight sets"),
  );
  dialog("captures.open", "Captured lines: what trigger rules kept", ["triggers"], "captures");
  add(
    "files.open",
    "Files on this host (SFTP)",
    "Host tools",
    ["sftp", "upload", "download"],
    () => {
      const host = shell.focusedHost();
      if (host) shell.openFiles(host);
    },
    () => {
      if (!shell.files) return "Files are not available in this window";
      if (w.focusedSpec()?.kind === "telnet") return "Telnet carries no files";
      return shell.focusedHost()
        ? undefined
        : "Open files from a saved host: its files button in the sidebar";
    },
  );
  add(
    "updates.check",
    "Check for updates",
    "Settings",
    ["version", "upgrade"],
    () => {
      if (shell.settings.available) shell.settings.open({ group: "updates" });
      void shell.updates?.check(true);
    },
    () => missing(shell.updates, "Updates"),
  );
  add(
    "updates.auto",
    "Check for updates at start: turn on or off",
    "Settings",
    ["version", "upgrade"],
    () => {
      const updates = shell.updates;
      if (!updates) return;
      const auto = !updates.getSnapshot().auto;
      updates.setAuto(auto);
      shell.hosts.notify(
        auto
          ? "Tauminus looks for a new version when it starts, once a day."
          : "Tauminus no longer looks for a new version when it starts.",
      );
    },
    () => missing(shell.updates, "Updates"),
  );
}
