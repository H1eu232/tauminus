// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import {
  type KeyboardEvent,
  useCallback,
  useMemo,
  useRef,
  useState,
  useSyncExternalStore,
} from "react";

import { useFrame } from "@/app/Frame.tsx";
import type { AppShell } from "@/app/shell.ts";
import { IconButton } from "@/design/Button.tsx";
import { cx } from "@/design/cx.ts";
import { AsksInput, Layers, PanelLeft, Plus, Search, Settings, Warning } from "@/design/icons.tsx";
import { type MenuEntry, Menu, useMenu } from "@/design/Menu.tsx";
import { hostNodes, useTabRefs } from "@/features/hosts/host-nodes.ts";
import { displayChord } from "@/features/keymap/keymap.ts";
import { indexTree } from "@/features/hosts/host-tree.ts";
import { ProjectDialog, type ProjectDialogMode } from "@/features/hosts/ProjectDialog.tsx";
import { ProjectRowMenu, RemoveProjectDialog } from "@/features/hosts/ProjectRowMenu.tsx";
import { tabActions } from "@/features/workspace/TabActions.tsx";
import { useKeymap } from "@/app/use-keymap.ts";
import { OsMark } from "@/features/hosts/HostTree.tsx";
import { orderHosts } from "@/features/hosts/reorder.ts";
import type { ProjectView } from "@/ipc/index.ts";

import { HostFlyout } from "./HostFlyout.tsx";
import { flyoutEntries, railHosts, railKey, railLabel } from "./rail.ts";

/** Why the Agents button is off until the Agents list exists. */
export const NO_AGENTS = "The Agents list arrives with M5-08";

const HOST = "[data-rail-host]";

export interface RailProps {
  shell: AppShell;
  /** The shortcut that switches between the tree and the rail, as shown. */
  toggleChord?: string;
  /** The palette's shortcut, as shown. */
  searchChord?: string;
}

/**
 * The sidebar as an icon rail, 60 px wide (spec 7.4-R6): Expand and
 * Search, a button per host with projects, Agents, then Host tools,
 * Settings and Add host. A host button opens a flyout of that host's
 * projects and tabs. The host buttons are one Tab stop, moved through
 * with Up, Down, Home and End. O(H + P + T) per change of the hosts,
 * projects or tabs.
 */
export function Rail({ shell, toggleChord, searchChord }: RailProps) {
  const { mode } = useFrame();
  const keymap = useKeymap(shell);
  const hostsState = useSyncExternalStore(shell.hosts.subscribe, shell.hosts.getSnapshot);
  const projects = useSyncExternalStore(shell.projects.subscribe, shell.projects.getSnapshot);
  const { activeTabId, tabs } = useSyncExternalStore(
    shell.workspace.subscribe,
    shell.workspace.getSnapshot,
  );
  const { maximized, navSheet, pickedProject, pickedHost } = useSyncExternalStore(
    shell.subscribe,
    shell.getState,
  );
  // The shown names; read per tab, so the flyout follows a retitle.
  const names = useSyncExternalStore(shell.tabNames.subscribe, shell.tabNames.getSnapshot);
  const { tabRefs, hostLabels } = useTabRefs(shell);
  const { hosts: saved, order: hostOrder } = hostsState.view;

  const index = useMemo(() => indexTree(projects.projects, tabRefs), [projects.projects, tabRefs]);
  const hosts = useMemo(
    () =>
      railHosts(
        hostNodes({
          local: true,
          listed: orderHosts(saved, hostOrder),
          saved,
          tabs: tabRefs,
          hostLabels,
          state: { status: hostsState.status, error: hostsState.error },
          unlisted: true,
        }),
        index,
      ),
    [saved, hostOrder, tabRefs, hostLabels, hostsState.status, hostsState.error, index],
  );

  // The host of what the work area shows: the active tab's, else the picked project's or host's.
  const active = tabRefs.find((tab) => tab.id === activeTabId);
  const picked = projects.projects.find((p) => p.id === pickedProject);
  const currentKey = active
    ? (active.host ?? "")
    : picked
      ? (picked.host ?? "")
      : pickedHost
        ? pickedHost.id
        : undefined;

  const [removing, setRemoving] = useState<{ project: ProjectView; host: string }>();
  const [editing, setEditing] = useState<ProjectDialogMode>();
  const [fly, setFly] = useState<{ key: string; opener: HTMLElement } | null>(null);
  // The button whose flyout is open, read when it closes.
  const opener = useRef<HTMLElement | null>(null);
  const [focusKey, setFocusKey] = useState<string | undefined>();
  const list = useRef<HTMLUListElement>(null);
  const flyHost = fly ? hosts.find((host) => railKey(host) === fly.key) : undefined;
  // A host that leaves the rail, such as a deleted one whose tabs all
  // closed, takes its flyout with it, so it does not come back with the host.
  if (fly && !flyHost) setFly(null);

  const close = useCallback((refocus: boolean) => {
    const was = opener.current;
    opener.current = null;
    setFly(null);
    if (refocus && was?.isConnected) was.focus();
  }, []);
  const focusFirst = useCallback(() => {
    list.current?.querySelector<HTMLElement>(HOST)?.focus();
  }, []);

  const rovingKey =
    focusKey !== undefined && hosts.some((host) => railKey(host) === focusKey)
      ? focusKey
      : hosts[0] && railKey(hosts[0]);

  const onHostKey = (e: KeyboardEvent<HTMLButtonElement>) => {
    const buttons = Array.from(list.current?.querySelectorAll<HTMLElement>(HOST) ?? []);
    const i = buttons.findIndex((b) => b === document.activeElement);
    if (i < 0 || buttons.length === 0) return;
    const to =
      e.key === "ArrowDown"
        ? (i + 1) % buttons.length
        : e.key === "ArrowUp"
          ? (i - 1 + buttons.length) % buttons.length
          : e.key === "Home"
            ? 0
            : e.key === "End"
              ? buttons.length - 1
              : undefined;
    if (to === undefined) return;
    e.preventDefault();
    const next = buttons[to];
    setFocusKey(next?.dataset["railHost"]);
    next?.focus();
  };

  const narrow = mode === "narrow";
  const expandLabel = narrow ? (navSheet ? "Hide hosts" : "Show hosts") : "Expand sidebar";
  const settingsReason = shell.commands.unavailableReason("app.settings");
  const settingsChord = keymap.chords("app.settings")[0];
  const showLabels = shell.settings.railLabels;

  const tools = useMenu();
  // Built when the menu shows: each command's availability is read then.
  const toolEntries: MenuEntry[] = shell.commands
    .list()
    .filter((command) => command.group === "Host tools")
    .map((command): MenuEntry => {
      const reason = shell.commands.unavailableReason(command.id);
      return reason === undefined
        ? { label: command.label, run: () => shell.commands.run(command.id) }
        : { label: command.label, reason };
    });

  const pickProject = (project: ProjectView) => {
    const was = opener.current;
    close(false);
    shell.selectProject(project);
    // A project with no tab shows its empty state; the keyboard stays on the rail.
    if (!shell.workspace.activeTab) was?.focus();
  };

  return (
    <nav aria-label="Hosts (collapsed)" className={cx("tm-rail", !showLabels && "no-labels")}>
      <IconButton
        label={expandLabel}
        icon={<PanelLeft />}
        className="tm-rail-btn"
        {...(narrow ? { "aria-expanded": navSheet } : {})}
        {...(toggleChord ? { kbd: toggleChord } : {})}
        onClick={() => shell.toggleSidebar()}
      />
      <IconButton
        label="Search commands"
        icon={<Search />}
        className="tm-rail-btn"
        {...(searchChord ? { kbd: searchChord } : {})}
        onClick={() => shell.setPaletteOpen(true)}
      />
      <div className="tm-rail-sep" aria-hidden="true" />
      {projects.status === "loading" && <output className="sr-only">Projects are loading</output>}
      {projects.status === "failed" && (
        <IconButton
          label={`Projects are unavailable: ${projects.error ?? "unknown error"}. Retry`}
          icon={<Warning className="text-error" />}
          className="tm-rail-btn"
          onClick={() => void shell.projects.load()}
        />
      )}
      <ul ref={list} aria-label="Hosts with projects" className="tm-rail-hosts">
        {hosts.map((host) => {
          const key = railKey(host);
          const open = fly?.key === key;
          const current = currentKey === key;
          const label = railLabel(host);
          return (
            <li key={key} className="contents">
              <button
                type="button"
                data-rail-host={key}
                tabIndex={key === rovingKey ? 0 : -1}
                aria-label={label}
                // The name shows on the rail; the tooltip gives the whole label.
                data-tip={label}
                aria-haspopup="dialog"
                aria-expanded={open}
                aria-current={current ? "true" : undefined}
                data-status={
                  host.gone !== undefined ? "gone" : host.id === null ? "local" : "unknown"
                }
                className={cx(
                  "tm-rail-host",
                  current && "is-current",
                  open && "is-open",
                  host.guarded && "is-prod",
                )}
                onFocus={() => setFocusKey(key)}
                onKeyDown={onHostKey}
                onClick={(e) => {
                  if (open) {
                    close(false);
                    return;
                  }
                  opener.current = e.currentTarget;
                  setFly({ key, opener: e.currentTarget });
                }}
              >
                <span className="tm-rail-ico">
                  {host.gone !== undefined ? (
                    <Warning className="text-error" />
                  ) : (
                    <OsMark host={host} localOs={shell.localOs} />
                  )}
                  {host.id !== null && <span className="tm-rail-dot" aria-hidden="true" />}
                </span>
                <span className="tm-rail-name" aria-hidden="true">
                  {host.label}
                </span>
              </button>
            </li>
          );
        })}
      </ul>
      <div className="tm-rail-sep" aria-hidden="true" />
      <IconButton
        label="Agents"
        icon={<AsksInput />}
        className="tm-rail-btn"
        disabled
        reason={NO_AGENTS}
      />
      <div className="tm-rail-bottom">
        <IconButton
          label="Host tools"
          icon={<Layers />}
          className="tm-rail-btn"
          aria-haspopup="menu"
          aria-expanded={tools.at !== null}
          onClick={(e) => {
            if (tools.at) {
              tools.close(false);
              return;
            }
            const r = e.currentTarget.getBoundingClientRect();
            tools.openAt(e.currentTarget, r.right + 6, r.top);
          }}
        />
        <IconButton
          label="Settings"
          icon={<Settings />}
          className="tm-rail-btn"
          {...(settingsReason ? { disabled: true, reason: settingsReason } : {})}
          {...(settingsChord ? { kbd: displayChord(settingsChord, shell.platform) } : {})}
          onClick={() => shell.commands.run("app.settings")}
        />
        <IconButton
          label="Add host"
          icon={<Plus />}
          className="tm-rail-btn"
          onClick={() => shell.addHost()}
        />
      </div>
      {tools.at && (
        <Menu
          x={tools.at.x}
          y={tools.at.y}
          label="Host tools"
          items={toolEntries}
          onClose={tools.close}
          opener={tools.at.opener}
        />
      )}
      {fly && flyHost && (
        <HostFlyout
          key={fly.key}
          host={flyHost}
          opener={fly.opener}
          entries={flyoutEntries(index, flyHost)}
          activeTab={activeTabId}
          selectedProject={pickedProject ?? active?.project ?? undefined}
          projectsNote={
            projects.status === "loading"
              ? "Projects are loading"
              : projects.status === "failed"
                ? `Projects are unavailable: ${projects.error ?? "unknown error"}`
                : undefined
          }
          titleOf={(tabId) => names.get(tabId) ?? ""}
          onPickProject={pickProject}
          onPickTab={(tabId) => {
            close(false);
            shell.showTab(tabId);
          }}
          renderProjectMenu={(project, menu) => (
            <ProjectRowMenu
              key={project.id}
              shell={shell}
              project={project}
              menu={menu}
              onOpenTerminal={() => {
                if (shell.newTerminalIn(project).ok) close(false);
              }}
              onRename={() => {
                close(true);
                setEditing({ kind: "rename", project });
              }}
              onChangePath={() => {
                close(true);
                setEditing({ kind: "path", project });
              }}
              onRemove={() => {
                close(true);
                setRemoving({ project, host: flyHost.label });
              }}
            />
          )}
          renderTabMenu={(id, props, rename) => {
            const tab = tabs.find((entry) => entry.id === id);
            return (
              tab && (
                <Menu {...props} items={tabActions(shell, keymap, tab, id === maximized, rename)} />
              )
            );
          }}
          onRenameTab={(id, name) => shell.workspace.renameTab(id, name)}
          onPin={() => {
            close(false);
            // The rail goes away with the flyout's button: the tree's search takes the keyboard.
            shell.showTree(true);
          }}
          onClose={close}
          onFocusLost={focusFirst}
        />
      )}
      {editing && (
        <ProjectDialog shell={shell} mode={editing} onClose={() => setEditing(undefined)} />
      )}
      {removing && (
        <RemoveProjectDialog
          shell={shell}
          project={removing.project}
          host={removing.host}
          onClose={() => setRemoving(undefined)}
          onRemoved={() => setRemoving(undefined)}
        />
      )}
    </nav>
  );
}
