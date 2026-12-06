// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

// The Hosts region of the sidebar: its header with Collapse all and its
// menu, the search box, the host tree, the first-run card, and the editors
// for hosts and groups. The hosts come from the hosts store, the projects
// from the projects store, the tabs from the workspace, and the open
// branches from the tree state, so a collapse here closes no tab.

import {
  type ComponentProps,
  type ReactNode,
  useDeferredValue,
  useEffect,
  useMemo,
  useRef,
  useState,
  useSyncExternalStore,
} from "react";

import { Button, IconButton } from "@/design/Button.tsx";
import { focusFellBack } from "@/design/focus.ts";
import {
  Close,
  CollapseAll,
  Copy,
  ExpandAll,
  FolderPlus,
  Info,
  More,
  Plus,
  Power,
  Refresh,
  RemoteMark,
  Reveal,
  Search,
  Settings,
  TerminalMark,
  Trash,
} from "@/design/icons.tsx";
import { type MenuEntry, Menu, useMenu } from "@/design/Menu.tsx";
import { paneIds } from "@/features/workspace/layout.ts";
import { tabActions } from "@/features/workspace/TabActions.tsx";
import { useKeymap } from "@/app/use-keymap.ts";
import { HOME_PROJECT } from "@/features/workspace/workspace.ts";
import type {
  HostView,
  LinkView,
  IdentityView,
  ProjectView,
  SnippetView,
  TriggerSetView,
} from "@/ipc/index.ts";
import type { AppShell } from "@/app/shell.ts";

import { AddHostDialog } from "./AddHostDialog.tsx";
import { CloudImportDialog } from "./CloudImportDialog.tsx";
import { type Editing, EditorDialog } from "./HostEditor.tsx";
import { THIS_COMPUTER, hostNodes, useTabRefs } from "./host-nodes.ts";
import type { HostNode } from "./host-tree.ts";
import { HostTree } from "./HostTree.tsx";
import { HostFixDialog, HostLinkStatus, useHostLink, useHostReconnect } from "./HostLinkStatus.tsx";
import { type HostStatusView, connectionOf } from "./host-status.ts";
import {
  type InventorySnapshot,
  discoveryOf,
  lostSessions,
  rescanReason,
} from "./inventory-store.ts";
import {
  FIRST_PAGE,
  type PageState,
  type SessionList,
  type SessionRef,
  HERDR_CLIENTS,
  herdrAttachCommand,
  indexSessions,
  isSpaceProject,
  sessionAttachReason,
  spaceProjects,
} from "./session-rows.ts";
import { projectKey } from "./tree-state.ts";
import { messageOf } from "./hosts-store.ts";
import { ImportMenu } from "./ImportMenu.tsx";
import { AssignSessionDialog, DiscoveredSessionInfo } from "./AssignSessionDialog.tsx";
import { HerdrAttachDialog } from "./HerdrAttachDialog.tsx";
import { ProjectDialog, type ProjectDialogMode } from "./ProjectDialog.tsx";
import { NEEDS_HOST_LINK, ProjectRowMenu, RemoveProjectDialog } from "./ProjectRowMenu.tsx";
import { orderHosts } from "./reorder.ts";
import { searchHosts } from "./search.ts";

export { THIS_COMPUTER };
/** Why Reveal active tab is unavailable. */
export const NO_OPEN_TAB = "No tab is open";
/** What Reveal active tab says when the tab has no row. */
export const NO_TAB_ROW = "The active tab has no row in the host tree";

/** Frames a panel waits to be in the page when Open in Host tools asks it for an editor. */
const HOST_TOOLS_FRAMES = 30;

const NO_IDENTITIES: readonly IdentityView[] = [];
const noop = () => {};
/** For a shell with no session inventory: nothing to follow, nothing to show. */
const NO_INVENTORY: InventorySnapshot = new Map();
const noSubscribe = () => noop;
const noSnapshot = () => NO_INVENTORY;
const NO_KEYS: ReadonlySet<string> = new Set();
const NO_TAB_SESSIONS: ReadonlyMap<string, string> = new Map();
/** Ending a discovered session is a separate runtime action. */
const END_SESSION_LATER = "Ending a discovered session is unavailable";
/** Why a Herdr space shown as a project opens no tab until it is kept. */
export const SPACE_NOT_KEPT = "Keep this Herdr space as a project to open tabs in it";

interface HostsPanelProps {
  shell: AppShell;
  /** Connects to a saved host. */
  onConnect: (host: HostView) => void;
  /** Runs after the tree opened or showed a tab, so a sheet can put itself away. */
  onDone?: () => void;
  onOpenVault?: () => void;
  onOpenSync?: () => void;
  /** Opens a host's files; without it the host menu has no Files. */
  onFiles?: (host: HostView) => void;
  identities?: readonly IdentityView[];
  snippets?: readonly SnippetView[] | undefined;
  highlightSets?: readonly TriggerSetView[] | undefined;
  /** Controls at the start of the bottom bar, such as Settings. */
  footer?: ReactNode;
}

export function HostsPanel({
  shell,
  onConnect,
  onDone = noop,
  onOpenVault,
  onOpenSync,
  onFiles,
  identities = NO_IDENTITIES,
  snippets,
  highlightSets,
  footer,
}: HostsPanelProps) {
  const store = shell.hosts;
  const state = useSyncExternalStore(store.subscribe, store.getSnapshot);
  const keymap = useKeymap(shell);
  const projects = useSyncExternalStore(shell.projects.subscribe, shell.projects.getSnapshot);
  const { tabs, activeTabId } = useSyncExternalStore(
    shell.workspace.subscribe,
    shell.workspace.getSnapshot,
  );
  // Picking a project with no tab changes the shell's state, not the workspace's.
  const { maximized, pickedProject, addingHost, treeFocus } = useSyncExternalStore(
    shell.subscribe,
    shell.getState,
  );
  // The sessions each saved host holds, and the scans that read them.
  const inventory = useSyncExternalStore(
    shell.inventory?.subscribe ?? noSubscribe,
    shell.inventory?.getSnapshot ?? noSnapshot,
  );
  // The sessions open as tabs, and which tab shows which: a session that is
  // open is its tab's, and a tab whose session the host stopped listing is lost.
  const openKeys = useSyncExternalStore(shell.runtimeTabs.subscribe, shell.runtimeTabs.getKeys);
  const tabSessions = useSyncExternalStore(
    shell.runtimeTabs.subscribe,
    shell.runtimeTabs.getTabSessions,
  );
  // A tab that waits for the person attached nothing: its row stays, and its
  // Attach rescans that tab.
  const waitingKeys = useSyncExternalStore(
    shell.runtimeTabs.subscribe,
    shell.runtimeTabs.getWaitingKeys,
  );
  const [query, setQuery] = useState("");
  const [editing, setEditing] = useState<Editing | undefined>();
  const [cloud, setCloud] = useState(false);
  const [removing, setRemoving] = useState<{ project: ProjectView; host: string }>();
  const [sessionDialog, setSessionDialog] = useState<{
    kind: "assign" | "info";
    session: SessionRef;
  }>();
  const selected = sessionDialog?.session;
  const selectedSession =
    selected &&
    inventory
      .get(selected.host)
      ?.view?.sessions.find((s) => s.instance === selected.instance && s.id === selected.id);
  const closeSessionDialog = () => {
    setSessionDialog(undefined);
    requestAnimationFrame(() => {
      if (!aside.current?.contains(document.activeElement)) {
        aside.current?.querySelector<HTMLElement>('[role="treeitem"][tabindex="0"]')?.focus();
      }
    });
  };
  const [projectDialog, setProjectDialog] = useState<ProjectDialogMode>();
  const [fixing, setFixing] = useState<{ host: HostView; status: HostStatusView }>();
  // The dialog follows the host's status while it is open.
  const fixingLink = useHostLink(shell.hostLinks, fixing?.host.id);
  const fixingStatus = fixingLink?.kind === "status" ? fixingLink : fixing?.status;
  // Open in Host tools shows the host's live status above its settings.
  const editingLink = useHostLink(
    shell.hostLinks,
    editing?.kind === "host" ? editing.host?.id : undefined,
  );
  const hostReconnect = useHostReconnect(shell.hostLinks);
  const reconnectHost = (host: HostView) =>
    hostReconnect
      .reconnect(host.id)
      .catch((error: unknown) =>
        store.notify(`Could not reconnect ${host.label}: ${messageOf(error)}`),
      );
  const [herdrAttach, setHerdrAttach] = useState<{
    session: SessionRef;
    project: ProjectView | undefined;
  }>();
  // Until the list is in, a new project could not be told from one it holds.
  const projectsReady = projects.status === "ready";
  const NOT_READY =
    projects.status === "failed" ? "Projects are unavailable" : "The projects are loading";
  const deferred = useDeferredValue(query);
  // Clearing the search shows every host at once, so a reveal finds its row.
  const deferredQuery = query.trim() ? deferred : "";
  const { hosts: saved, order: hostOrder } = state.view;
  const canReorder = query.trim() === "";

  // Search narrows the hosts, best match first; without one they follow saved order.
  // O(H) without search, O(H log H) with search.
  const matches = useMemo(
    () =>
      deferredQuery.trim()
        ? searchHosts(saved, deferredQuery, store.groupName).map((m) => m.host)
        : orderHosts(saved, hostOrder),
    [saved, hostOrder, deferredQuery, store],
  );
  // Each tab goes where the shell places it (rule H1), the place a
  // project's selection follows too. O(panes).
  const { tabRefs, hostLabels } = useTabRefs(shell);

  // Every saved SSH host is followed, also one the search hides: a scan runs
  // after each connect whatever the tree shows. The store keeps the list in step.
  const hosts = useMemo<HostNode[]>(() => {
    const needle = deferredQuery.trim().toLowerCase();
    const nodes = hostNodes({
      local: !needle || THIS_COMPUTER.toLowerCase().includes(needle),
      listed: matches,
      saved,
      tabs: tabRefs,
      hostLabels,
      state: { status: state.status, error: state.error },
      // A host that holds tabs but is not saved, or not read yet, keeps its
      // tabs in reach under a row that says why.
      unlisted: !needle,
    });
    // A saved SSH host's row carries what its last scan left to say.
    return nodes.map((node) => {
      const discovery =
        node.saved?.protocol === "ssh" && node.id !== null
          ? discoveryOf(inventory, node.id)
          : undefined;
      return discovery ? Object.assign({}, node, { discovery }) : node;
    });
  }, [matches, deferredQuery, saved, tabRefs, hostLabels, state.status, state.error, inventory]);

  // Add host chosen on the rail: the frame docks this tree (or opens its
  // sheet), then Add host opens here, where its dialog is in the page.
  const aside = useRef<HTMLElement>(null);
  const addFromRail = useRef(false);
  const [adding, setAdding] = useState(false);
  // A saved host Add host checks: its fields filled, its ProxyCommand read-only.
  const [checking, setChecking] = useState<HostView>();
  // A host whose changed key is verified: its Check dialog connects at once.
  const [verifying, setVerifying] = useState<HostView>();
  useEffect(() => {
    if (!addingHost || addFromRail.current || !aside.current?.isConnected) return;
    addFromRail.current = true;
    setAdding(true);
  }, [addingHost]);
  // Open in Host tools in Settings: the shown tree opens the host's editor. A
  // sheet that has just opened is not in the page yet, so the panel looks for
  // itself on the next frames. A host that is not saved (any more) opens nothing.
  useEffect(() => {
    let frame = 0;
    const stop = shell.onHostTools((id) => {
      const attempt = (left: number) => {
        if (aside.current?.isConnected) {
          const view = store.getSnapshot().view.hosts.find((h) => h.id === id);
          if (view) setEditing({ kind: "host", host: view });
        } else if (left > 0) {
          frame = requestAnimationFrame(() => attempt(left - 1));
        }
      };
      attempt(HOST_TOOLS_FRAMES);
    });
    return () => {
      stop();
      cancelAnimationFrame(frame);
    };
  }, [shell, store]);
  // The tree was asked to take the keyboard as it showed: its search does.
  const search = useRef<HTMLInputElement>(null);
  const focusSeen = useRef(treeFocus);
  useEffect(() => {
    if (treeFocus === focusSeen.current) return;
    focusSeen.current = treeFocus;
    if (search.current?.isConnected) search.current.focus();
  }, [treeFocus]);
  const closeAdd = () => {
    setAdding(false);
    if (addFromRail.current) {
      addFromRail.current = false;
      shell.addHostDone();
      // The dialog gives focus back to what opened it: a row, or the pane the
      // palette focused before it ran Add host. When that is gone, focus
      // falls to the page: it goes to the pane, or the view over it, as
      // after a Host tools dialog.
      requestAnimationFrame(() => {
        if (focusFellBack()) shell.focusActivePane();
      });
    }
  };
  // A pane's session kind never changes, so the set follows the tabs. O(panes).
  const sessionTabs = useMemo(
    () =>
      new Set(
        tabs
          .filter((tab) =>
            paneIds(tab.root).some((id) => {
              const spec = shell.workspace.terminal(id)?.spec;
              // A Herdr session attaches by key too, and is no tmux tab.
              return (
                spec?.kind === "runtime-new" ||
                (spec?.kind === "runtime" && !spec.key.instance.startsWith("herdr:"))
              );
            }),
          )
          .map((tab) => tab.id),
      ),
    [tabs, shell],
  );

  // A tab's session is remembered as long as the tab is open, so it stays lost
  // however many scans follow.
  useEffect(() => {
    shell.inventory?.pin(openKeys ?? NO_KEYS);
  }, [shell, openKeys]);
  // Each discovered session, placed by the backend: proposed under its project,
  // or in the host's Unassigned list. Nothing shows before the projects are read.
  // The pages of each list each host shows: view state, never stored. A page
  // is 256 rows, and Show more rows ask for the next.
  const [pages, setPages] = useState<PageState>(new Map());
  const showMoreSessions = (host: HostNode, list: SessionList) => {
    const id = host.id;
    if (id === null) return;
    setPages((before) => {
      const now = before.get(id) ?? FIRST_PAGE;
      return new Map(before).set(id, { ...now, [list]: now[list] + 1 });
    });
  };
  // The tree's projects: the stored ones, then the live Herdr spaces no project
  // holds, each shown as a project of its host and stored only when kept.
  const treeProjects = useMemo(
    () => (projectsReady ? [...projects.projects, ...spaceProjects(inventory)] : projects.projects),
    [projects.projects, projectsReady, inventory],
  );
  const attachedKeys = useMemo(() => {
    const open = openKeys ?? NO_KEYS;
    if (!waitingKeys || waitingKeys.size === 0) return open;
    return new Set([...open].filter((key) => !waitingKeys.has(key)));
  }, [openKeys, waitingKeys]);
  const sessionRows = useMemo(
    () => indexSessions(inventory, treeProjects, attachedKeys, projectsReady, pages),
    [inventory, treeProjects, attachedKeys, projectsReady, pages],
  );
  const lostTabs = useMemo(() => {
    const lost = new Set<string>();
    const byHost = new Map<string, ReadonlySet<string>>();
    for (const [tabId, key] of tabSessions ?? NO_TAB_SESSIONS) {
      const host = key.split("\u0000")[0] ?? "";
      let gone = byHost.get(host);
      if (!gone) {
        const hostState = inventory.get(host);
        gone = hostState ? lostSessions(hostState) : NO_KEYS;
        byHost.set(host, gone);
      }
      if (gone.has(key)) lost.add(tabId);
    }
    return lost;
  }, [tabSessions, inventory]);

  /**
   * Attaches a discovered session by the key and creation time the scan read:
   * the host's server checks both before anything attaches, so a session that
   * ended, was renamed over or came back under another server attaches nothing
   * else. An open key selects its tab. A proposed row opens in its project's
   * tabs, a waiting one in the host's own; no mapping is stored for either.
   */
  const attachSession = (session: SessionRef, project: ProjectView | undefined) => {
    if (session.witness === null || sessionAttachReason(session) !== undefined) return;
    const key = { instance: session.instance, runtimeId: session.id };
    // A Herdr attach runs the Herdr command, which starts a stopped core: it
    // asks first (ADR 0044). A tab that holds the terminal is only selected.
    if (session.runtime === "herdr" && !shell.runtimeTabs.openTab(session.host, key)) {
      setHerdrAttach({ session, project });
      return;
    }
    attachNow(session, project);
  };

  const attachNow = (session: SessionRef, project: ProjectView | undefined) => {
    if (session.witness === null) return;
    // A Herdr space that is not kept holds no tabs (`SPACE_NOT_KEPT`): its
    // terminal opens where a session no project takes does, and its origin
    // mark names the space.
    const place = project && !isSpaceProject(project.id) ? project : undefined;
    const result = shell.attachRuntimeSession(
      session.host,
      { instance: session.instance, runtimeId: session.id },
      session.witness,
      place && { host: place.host, project: place.id, kind: "terminal" },
      session.runtime === "herdr"
        ? {
            session: session.name,
            ...(session.space === undefined ? {} : { space: session.space }),
          }
        : undefined,
    );
    if (result.ok) onDone();
  };

  const sessionActions = (session: SessionRef): MenuEntry[] => [
    {
      label: "Assign\u2026",
      icon: <FolderPlus />,
      run: () => setSessionDialog({ kind: "assign", session }),
    },
    "sep",
    {
      label: "Session info",
      icon: <Info />,
      run: () => setSessionDialog({ kind: "info", session }),
    },
    { label: "End session", icon: <Power />, danger: true, reason: END_SESSION_LATER },
  ];

  const sessionEntries = (session: SessionRef, project: ProjectView | undefined): MenuEntry[] =>
    session.runtime === "herdr" ? herdrEntries(session, project) : tmuxEntries(session, project);

  const herdrEntries = (session: SessionRef, project: ProjectView | undefined): MenuEntry[] => {
    const reason = sessionAttachReason(session);
    return [
      reason === undefined
        ? { label: "Attach…", icon: <TerminalMark />, run: () => attachSession(session, project) }
        : { label: "Attach…", icon: <TerminalMark />, reason },
      // Which name the host has is not known here: both are offered.
      ...HERDR_CLIENTS.map((client): MenuEntry => ({
        label: `Copy ${client} attach command`,
        icon: <Copy />,
        run: () => shell.copyText(herdrAttachCommand(session, client)),
      })),
      ...sessionActions(session),
    ];
  };

  /** Keeps a Herdr space the tree shows as a stored project with origin Herdr. */
  const keepSpace = (project: ProjectView) => {
    if (project.origin.kind !== "herdr") return;
    void shell.projects
      .add({
        host: project.host,
        path: project.path,
        name: project.name,
        origin: "herdr",
        space: project.origin.space,
      })
      // A read places the sessions again: the stored project now holds the
      // folder, so the space stops showing beside it.
      .then(() => (project.host === null ? undefined : shell.inventory?.read(project.host)))
      .catch((error: unknown) => {
        store.notify(`Could not keep ${project.name} as a project: ${messageOf(error)}`);
      });
  };

  const spaceEntries = (project: ProjectView): MenuEntry[] => [
    { label: "Keep as project", icon: <FolderPlus />, run: () => keepSpace(project) },
    { label: "New terminal", icon: <TerminalMark />, reason: SPACE_NOT_KEPT },
    "sep",
    { label: "Copy folder path", icon: <Copy />, run: () => shell.copyText(project.path) },
  ];

  const tmuxEntries = (session: SessionRef, project: ProjectView | undefined): MenuEntry[] => [
    session.witness === null
      ? {
          label: "Attach",
          icon: <TerminalMark />,
          reason: "This session has no creation time to check before it attaches",
        }
      : { label: "Attach", icon: <TerminalMark />, run: () => attachSession(session, project) },
    ...sessionActions(session),
  ];

  const home = projects.projects.find((p) => p.host === null && p.id === HOME_PROJECT);
  const newTerminal = (project: ProjectView) => {
    if (isSpaceProject(project.id)) {
      store.notify(SPACE_NOT_KEPT);
      return;
    }
    if (shell.newTerminalIn(project).ok) onDone();
  };

  // Rescan sessions: runs one scan of the host, and says why it cannot while
  // the host is not connected or a scan is already running.
  const rescanEntry = (view: HostView, link: LinkView | undefined): MenuEntry => {
    const base = { label: "Rescan sessions", icon: <Refresh /> };
    if (!shell.inventory || view.protocol !== "ssh") {
      return { ...base, reason: "Available for saved SSH hosts" };
    }
    const reason = rescanReason(link, shell.inventory.state(view.id).scanning);
    return reason === undefined
      ? { ...base, run: () => void shell.inventory?.scan(view.id, { label: view.label }) }
      : { ...base, reason };
  };

  const hostMenuEntries = (host: HostNode, link?: LinkView): MenuEntry[] => {
    const view = host.saved;
    const openSettings = () =>
      shell.settings.controller.open({
        group: "terminal",
        ...(view && { host: view.id }),
      });
    const settings = {
      label: view ? "Host settings" : "Settings for This computer",
      icon: <Settings />,
      ...(shell.settings.client ? { run: openSettings } : { reason: "Settings are unavailable" }),
    };
    const entries: MenuEntry[] = [
      {
        label: "Add project…",
        icon: <FolderPlus />,
        ...(projectsReady
          ? { run: () => setProjectDialog({ kind: "add", host: host.id }) }
          : { reason: NOT_READY }),
      },
      {
        label: "New terminal",
        icon: <TerminalMark />,
        ...(view
          ? { reason: NEEDS_HOST_LINK }
          : { run: () => (home ? newTerminal(home) : void shell.newLocalTerminal()) }),
      },
      "sep",
    ];
    if (!view) return [...entries, settings];

    const user = view.target?.destination.user || view.settings.user;
    const address = user ? `${user}@${view.address}` : view.address;
    entries.push(
      { label: "Reconnect", icon: <RemoteMark />, reason: NEEDS_HOST_LINK },
      {
        label: "Connection details…",
        ...(link?.kind === "status"
          ? { run: () => setFixing({ host: view, status: link }) }
          : { reason: "The connection status is not known yet" }),
      },
      rescanEntry(view, link),
      { label: "Copy address", icon: <Copy />, run: () => shell.copyText(address) },
      "sep",
      settings,
      {
        label: "Duplicate host",
        icon: <Copy />,
        run: () => {
          void store
            .duplicateHost(view.id)
            .catch((error: unknown) =>
              store.notify(`Could not duplicate ${view.label}: ${messageOf(error)}`),
            );
        },
      },
      {
        label: connectionOf(link)?.kind === "disabled" ? "Enable host" : "Disable host",
        icon: <Power />,
        ...(shell.hostLinks && view.protocol === "ssh"
          ? {
              run: () => {
                void shell.hostLinks
                  ?.disable(view.id, connectionOf(link)?.kind !== "disabled")
                  .catch((error: unknown) =>
                    store.notify(`Could not change ${view.label}: ${messageOf(error)}`),
                  );
              },
            }
          : { reason: "Available for saved SSH hosts" }),
      },
      {
        label: "Delete host…",
        icon: <Trash />,
        danger: true,
        reason: "Available with the delete host dialog",
      },
      "sep",
      {
        label: "Connect",
        ...(connectionOf(link)?.kind === "disabled"
          ? { reason: "This host is disabled" }
          : { run: () => onConnect(view) }),
      },
    );
    if (onFiles && view.protocol !== "telnet") {
      entries.push({ label: "Files", run: () => onFiles(view) });
    }
    if (view.protocol !== "telnet") {
      entries.push({
        label: "Check environment…",
        ...(connectionOf(link)?.kind === "disabled"
          ? { reason: "This host is disabled" }
          : { run: () => setChecking(view) }),
      });
    }
    entries.push({
      label: "Edit host",
      run: () => setEditing({ kind: "host", host: view }),
    });
    const group = state.view.groups.find((g) => g.id === view.group);
    if (group)
      entries.push({ label: "Edit group", run: () => setEditing({ kind: "group", group }) });
    return entries;
  };

  const headerMenu = useMenu();
  const active = tabRefs.find((tab) => tab.id === activeTabId);
  const headerEntries: MenuEntry[] = [
    { label: "Expand all", icon: <ExpandAll />, run: () => shell.tree.expandAll() },
    {
      label: "Reveal active tab",
      icon: <Reveal />,
      ...(active ? { run: () => shell.revealTab(active.id) } : { reason: NO_OPEN_TAB }),
    },
  ];

  const sidebarMenu = useMenu();
  const groups = state.view.groups.toSorted((a, b) => a.name.localeCompare(b.name));
  const sidebarEntries: MenuEntry[] = [
    // Sizes only: tabs, sessions and the open branches stay (spec 7.5-R2).
    { label: "Reset layout", hint: "sizes only", run: () => shell.commands.run("layout.reset") },
    "sep",
    ...(onOpenVault ? [{ label: "Vault", run: onOpenVault }] : []),
    ...(onOpenSync ? [{ label: "Sync", run: onOpenSync }] : []),
    { label: "New group", run: () => setEditing({ kind: "group", group: undefined }) },
    // The tree shows no groups, so every group is edited, or deleted, from
    // here, also one that holds no host. O(G log G).
    ...(groups.length > 0 ? ["sep" as const] : []),
    ...groups.map((group) => ({
      label: `Edit group ${group.name}`,
      run: () => setEditing({ kind: "group", group }),
    })),
  ];

  // O(H log H), once per Enter.
  const bestMatch = (text: string) => searchHosts(saved, text, store.groupName)[0]?.host;

  return (
    <aside
      ref={aside}
      aria-label="Hosts"
      className="flex min-h-0 w-full flex-1 shrink-0 flex-col border-r border-line bg-surface-1 text-[13px]"
    >
      <div className="flex h-11 items-center gap-0.5 pr-2 pl-3.5">
        <h2 className="flex-1 text-[13px] font-semibold tracking-[-0.005em]">Hosts</h2>
        <IconButton
          size="sm"
          label="Collapse all hosts and projects"
          icon={<CollapseAll />}
          onClick={() => shell.tree.collapseAll()}
        />
        <IconButton
          size="sm"
          label="More host actions"
          icon={<More />}
          {...headerMenu.buttonProps}
        />
        {headerMenu.at && (
          <Menu
            x={headerMenu.at.x}
            y={headerMenu.at.y}
            label="Host actions"
            items={headerEntries}
            onClose={headerMenu.close}
            opener={headerMenu.at.opener}
          />
        )}
      </div>
      <div className="relative px-2.5 pb-2">
        <Search className="pointer-events-none absolute top-1/2 left-5 size-3.5 -translate-y-[calc(50%+4px)] text-faint" />
        <input
          ref={search}
          type="search"
          data-autofocus
          aria-label="Search hosts"
          placeholder="Search name, address, tag"
          value={query}
          onChange={(e) => setQuery(e.target.value)}
          onKeyDown={(e) => {
            // The best match of what the box holds now: the list may still
            // show an older query, as the search's update is deferred.
            const best = e.key === "Enter" && query.trim() ? bestMatch(query) : undefined;
            if (best) {
              // The connect can open a prompt that takes focus before this
              // key's default action runs; without this, Enter would land on
              // the prompt's focused button.
              e.preventDefault();
              onConnect(best);
            }
            // Escape clears a query; with none it is left to whatever holds the list.
            if (e.key === "Escape" && query) {
              e.preventDefault();
              setQuery("");
            }
          }}
          className="field !min-h-8 bg-background pl-8 text-[13px]"
        />
      </div>
      {state.notice && (
        <output className="mx-2.5 mb-2 flex items-start gap-2 rounded-lg border border-line bg-surface-2 py-2 pr-1 pl-2.5 text-xs">
          <span className="flex-1 pt-0.5">{state.notice}</span>
          <IconButton
            size="sm"
            label="Dismiss"
            icon={<Close />}
            onClick={() => store.dismissNotice()}
          />
        </output>
      )}
      {state.status === "loading" && <p className="px-4 text-faint">Loading…</p>}
      {state.status === "failed" && (
        <p role="alert" className="px-4 text-error">
          Saved hosts are unavailable: {state.error}. The file is left as it is.
        </p>
      )}
      {projects.status === "failed" && (
        <div className="mx-2.5 mb-2 flex items-start gap-2 text-xs">
          <p role="alert" className="flex-1 pt-1 text-error">
            Projects are unavailable: {projects.error}
          </p>
          <Button onClick={() => void shell.projects.load()}>Retry</Button>
        </div>
      )}
      {query.trim() && matches.length === 0 && (
        <p className="px-4 py-2 text-faint">No host matches.</p>
      )}
      <HostTree
        hosts={hosts}
        projects={treeProjects}
        tabs={tabRefs}
        tree={shell.tree}
        avatars={shell.avatars}
        sessionTabs={sessionTabs}
        sessions={sessionRows}
        lostTabs={lostTabs}
        onAttachSession={attachSession}
        onAssignSession={(session) => setSessionDialog({ kind: "assign", session })}
        onShowMoreSessions={showMoreSessions}
        addProject={projectsReady}
        missingReason={
          projects.status === "ready"
            ? "The project of these tabs was removed"
            : projects.status === "failed"
              ? `Projects are unavailable: ${projects.error ?? "unknown error"}`
              : "The projects are loading"
        }
        activeTab={activeTabId}
        selectedProject={pickedProject ?? active?.project ?? undefined}
        localOs={shell.localOs}
        // The names the strip shows, repeats numbered the same way.
        titleOf={(tabId) => ({
          subscribe: shell.tabNames.subscribe,
          get title() {
            return shell.tabNames.nameOf(tabId);
          },
          defaultTitle: "Terminal",
        })}
        onSelectProject={(project) => {
          // A space shown as a project has no tabs to show until it is kept.
          if (isSpaceProject(project.id)) {
            shell.tree.toggle(projectKey(project.id));
            return;
          }
          shell.selectProject(project);
          onDone();
        }}
        onActivateTab={(tabId) => {
          shell.showTab(tabId);
          onDone();
        }}
        onNewTerminal={newTerminal}
        onAddProject={(host) => setProjectDialog({ kind: "add", host: host.id })}
        onRetryScan={(host) => {
          if (host.id !== null) void shell.inventory?.scan(host.id, { label: host.label });
        }}
        onRevealStart={() => setQuery("")}
        onRevealMissed={() => store.notify(NO_TAB_ROW)}
        renderHostMenu={(host, props) => (
          <HostMenu shell={shell} host={host} items={hostMenuEntries} menu={props} />
        )}
        renderHostStatus={(host, descriptionId) =>
          shell.hostLinks && host.saved?.protocol === "ssh" ? (
            <HostLinkStatus
              client={shell.hostLinks}
              id={host.saved.id}
              name={host.label}
              descriptionId={descriptionId}
              onReconnect={() => {
                if (host.saved) void reconnectHost(host.saved);
              }}
              onNeedsAttention={(status) => {
                if (host.saved) setFixing({ host: host.saved, status });
              }}
            />
          ) : undefined
        }
        renderProjectMenu={(project, host, props) =>
          isSpaceProject(project.id) ? (
            <Menu {...props} items={spaceEntries(project)} />
          ) : (
            <ProjectRowMenu
              key={project.id}
              shell={shell}
              project={project}
              menu={props}
              onOpenTerminal={() => newTerminal(project)}
              onRename={() => setProjectDialog({ kind: "rename", project })}
              onChangePath={() => setProjectDialog({ kind: "path", project })}
              onRemove={() => setRemoving({ project, host: host.label })}
            />
          )
        }
        renderSessionMenu={(session, project, props) => (
          <Menu {...props} items={sessionEntries(session, project)} />
        )}
        renderTabMenu={(id, props, rename) => {
          const tab = tabs.find((entry) => entry.id === id);
          return (
            tab && (
              <Menu {...props} items={tabActions(shell, keymap, tab, id === maximized, rename)} />
            )
          );
        }}
        onRenameTab={(id, name, unchanged) => {
          if (!unchanged) shell.workspace.renameTab(id, name);
        }}
        onMoveHost={
          canReorder
            ? (id, target) =>
                store.moveHost(id, target).catch((error: unknown) => {
                  store.notify(`Could not save host order: ${messageOf(error)}`);
                  return undefined;
                })
            : undefined
        }
        onStepHost={
          canReorder
            ? (id, delta) =>
                store.stepHost(id, delta).catch((error: unknown) => {
                  store.notify(`Could not save host order: ${messageOf(error)}`);
                  return undefined;
                })
            : undefined
        }
        onMoveProject={
          canReorder
            ? (id, targetId, after) =>
                isSpaceProject(id) || (targetId !== null && isSpaceProject(targetId))
                  ? Promise.resolve(undefined)
                  : shell.projects.moveRelative(id, targetId, after).catch((error: unknown) => {
                      store.notify(`Could not save project order: ${messageOf(error)}`);
                      return undefined;
                    })
            : undefined
        }
        onStepProject={
          canReorder
            ? (id, delta) =>
                isSpaceProject(id)
                  ? Promise.resolve(undefined)
                  : shell.projects.step(id, delta).catch((error: unknown) => {
                      store.notify(`Could not save project order: ${messageOf(error)}`);
                      return undefined;
                    })
            : undefined
        }
      />
      <div className="flex shrink-0 items-center gap-0.5 border-t border-line p-1.5">
        {footer}
        <span className="flex-1" />
        <div className="flex shrink-0 items-center gap-0.5">
          <IconButton size="sm" label="Add host" icon={<Plus />} onClick={() => setAdding(true)} />
          <ImportMenu
            onImport={(kind) => {
              if (kind === "cloud") {
                setCloud(true);
                return;
              }
              const run = kind === "sshConfig" ? store.importConfig() : store.importFrom(kind);
              run.catch((error: unknown) => store.notify(`Import failed: ${messageOf(error)}`));
            }}
          />
          <IconButton
            size="sm"
            label="More sidebar actions"
            icon={<More />}
            {...sidebarMenu.buttonProps}
          />
          {sidebarMenu.at && (
            <Menu
              x={sidebarMenu.at.x}
              y={sidebarMenu.at.y}
              label="Sidebar actions"
              items={sidebarEntries}
              onClose={sidebarMenu.close}
              opener={sidebarMenu.at.opener}
            />
          )}
        </div>
      </div>
      {fixing && fixingStatus && (
        <HostFixDialog
          name={fixing.host.label}
          status={fixingStatus}
          onReconnect={() => hostReconnect.reconnect(fixing.host.id)}
          onVerifyIdentity={() => setVerifying(fixing.host)}
          onEditHost={() => setEditing({ kind: "host", host: fixing.host })}
          onClose={() => setFixing(undefined)}
        />
      )}
      {hostReconnect.prompt}
      {removing && (
        <RemoveProjectDialog
          shell={shell}
          project={removing.project}
          host={removing.host}
          onClose={() => setRemoving(undefined)}
          onRemoved={() => {
            setRemoving(undefined);
            requestAnimationFrame(() =>
              aside.current?.querySelector<HTMLElement>('[role="treeitem"][tabindex="0"]')?.focus(),
            );
          }}
        />
      )}
      {sessionDialog &&
        selected &&
        shell.inventory &&
        (sessionDialog.kind === "assign" ? (
          <AssignSessionDialog
            shell={shell}
            inventory={shell.inventory}
            host={selected.host}
            session={selectedSession}
            name={selected.name}
            projects={projects.projects}
            onClose={closeSessionDialog}
          />
        ) : (
          <DiscoveredSessionInfo
            inventory={shell.inventory}
            host={selected.host}
            session={selectedSession}
            name={selected.name}
            projects={projects.projects}
            onClose={closeSessionDialog}
          />
        ))}
      {herdrAttach && (
        <HerdrAttachDialog
          session={herdrAttach.session}
          host={
            saved.find((h) => h.id === herdrAttach.session.host)?.label ?? herdrAttach.session.host
          }
          onClose={() => setHerdrAttach(undefined)}
          onAttach={() => {
            setHerdrAttach(undefined);
            attachNow(herdrAttach.session, herdrAttach.project);
          }}
        />
      )}
      {projectDialog && (
        <ProjectDialog
          shell={shell}
          mode={projectDialog}
          onClose={() => {
            setProjectDialog(undefined);
            // A dialog opened from a menu has no opener left to go back to.
            requestAnimationFrame(() => {
              if (aside.current?.contains(document.activeElement)) return;
              aside.current?.querySelector<HTMLElement>('[role="treeitem"][tabindex="0"]')?.focus();
            });
          }}
        />
      )}
      {cloud && <CloudImportDialog store={store} onClose={() => setCloud(false)} />}
      {editing && (
        <EditorDialog
          store={store}
          editing={editing}
          identities={identities}
          {...(snippets ? { snippets } : {})}
          {...(highlightSets ? { highlightSets } : {})}
          status={editingLink?.kind === "status" ? editingLink : undefined}
          onClose={() => setEditing(undefined)}
        />
      )}
      {adding && <AddHostDialog shell={shell} identities={identities} onClose={closeAdd} />}
      {checking && (
        <AddHostDialog
          shell={shell}
          identities={identities}
          host={checking}
          onClose={() => setChecking(undefined)}
        />
      )}
      {verifying && (
        <AddHostDialog
          shell={shell}
          identities={identities}
          host={verifying}
          verifyNow
          // The host-key failure is not retried by itself: once the person
          // accepted the key and the check passed, the host's own link
          // connects again, and its panes with it. Cancel leaves it waiting.
          onVerified={() => {
            hostReconnect.reconnect(verifying.id).catch(() => {});
          }}
          onClose={() => setVerifying(undefined)}
        />
      )}
    </aside>
  );
}

function HostMenu({
  shell,
  host,
  items,
  menu,
}: {
  shell: AppShell;
  host: HostNode;
  items: (host: HostNode, link?: LinkView) => MenuEntry[];
  menu: Omit<ComponentProps<typeof Menu>, "items">;
}) {
  const link = useHostLink(
    shell.hostLinks,
    host.saved?.protocol === "ssh" ? host.saved.id : undefined,
  );
  return <Menu {...menu} items={items(host, link)} />;
}
