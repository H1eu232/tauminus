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
import {
  Close,
  CollapseAll,
  Copy,
  ExpandAll,
  FolderPlus,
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

import { CloudImportDialog } from "./CloudImportDialog.tsx";
import { type Editing, EditorDialog } from "./HostEditor.tsx";
import { THIS_COMPUTER, hostNodes, useTabRefs } from "./host-nodes.ts";
import type { HostNode } from "./host-tree.ts";
import { HostTree } from "./HostTree.tsx";
import { HostLinkStatus, useHostLink } from "./HostLinkStatus.tsx";
import { messageOf } from "./hosts-store.ts";
import { ImportMenu } from "./ImportMenu.tsx";
import {
  NEEDS_HOST_LINK,
  NEEDS_PROJECT_DIALOG,
  ProjectRowMenu,
  RemoveProjectDialog,
} from "./ProjectRowMenu.tsx";
import { orderHosts } from "./reorder.ts";
import { searchHosts } from "./search.ts";

export { THIS_COMPUTER };
/** Why Reveal active tab is unavailable. */
export const NO_OPEN_TAB = "No tab is open";
/** What Reveal active tab says when the tab has no row. */
export const NO_TAB_ROW = "The active tab has no row in the host tree";

const NO_IDENTITIES: readonly IdentityView[] = [];
const noop = () => {};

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
  const [query, setQuery] = useState("");
  const [editing, setEditing] = useState<Editing | undefined>();
  const [cloud, setCloud] = useState(false);
  const [removing, setRemoving] = useState<{ project: ProjectView; host: string }>();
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

  const hosts = useMemo<HostNode[]>(() => {
    const needle = deferredQuery.trim().toLowerCase();
    return hostNodes({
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
  }, [matches, deferredQuery, saved, tabRefs, hostLabels, state.status, state.error]);

  // Add host chosen on the rail: the frame docks this tree (or opens its
  // sheet), then the editor opens here, where its dialog is in the page.
  const aside = useRef<HTMLElement>(null);
  const addFromRail = useRef(false);
  useEffect(() => {
    if (!addingHost || addFromRail.current || !aside.current?.isConnected) return;
    addFromRail.current = true;
    setEditing({ kind: "host", host: undefined });
  }, [addingHost]);
  // The tree was asked to take the keyboard as it showed: its search does.
  const search = useRef<HTMLInputElement>(null);
  const focusSeen = useRef(treeFocus);
  useEffect(() => {
    if (treeFocus === focusSeen.current) return;
    focusSeen.current = treeFocus;
    if (search.current?.isConnected) search.current.focus();
  }, [treeFocus]);
  const closeEditor = () => {
    setEditing(undefined);
    if (addFromRail.current) {
      addFromRail.current = false;
      shell.addHostDone();
    }
  };
  // A pane's session kind never changes, so the set follows the tabs. O(panes).
  const tmuxTabs = useMemo(
    () =>
      new Set(
        tabs
          .filter((tab) =>
            paneIds(tab.root).some((id) => shell.workspace.terminal(id)?.spec.kind === "tmux"),
          )
          .map((tab) => tab.id),
      ),
    [tabs, shell],
  );

  const home = projects.projects.find((p) => p.host === null && p.id === HOME_PROJECT);
  const newTerminal = (project: ProjectView) => {
    if (shell.newTerminalIn(project).ok) onDone();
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
      { label: "Add project…", icon: <FolderPlus />, reason: NEEDS_PROJECT_DIALOG },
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
      { label: "Rescan sessions", icon: <Refresh />, reason: NEEDS_HOST_LINK },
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
        label: link?.kind === "disabled" ? "Enable host" : "Disable host",
        icon: <Power />,
        ...(shell.hostLinks && view.protocol === "ssh"
          ? {
              run: () => {
                void shell.hostLinks
                  ?.disable(view.id, link?.kind !== "disabled")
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
        ...(link?.kind === "disabled"
          ? { reason: "This host is disabled" }
          : { run: () => onConnect(view) }),
      },
    );
    if (onFiles && view.protocol !== "telnet") {
      entries.push({ label: "Files", run: () => onFiles(view) });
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
  const empty = state.status === "ready" && saved.length === 0 && state.view.groups.length === 0;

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
        projects={projects.projects}
        tabs={tabRefs}
        tree={shell.tree}
        avatars={shell.avatars}
        tmuxTabs={tmuxTabs}
        addProject={projects.status === "ready"}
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
          shell.selectProject(project);
          onDone();
        }}
        onActivateTab={(tabId) => {
          shell.showTab(tabId);
          onDone();
        }}
        onNewTerminal={newTerminal}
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
              descriptionId={descriptionId}
            />
          ) : undefined
        }
        renderProjectMenu={(project, host, props) => (
          <ProjectRowMenu
            key={project.id}
            shell={shell}
            project={project}
            menu={props}
            onOpenTerminal={() => newTerminal(project)}
            onRemove={() => setRemoving({ project, host: host.label })}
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
                shell.projects.moveRelative(id, targetId, after).catch((error: unknown) => {
                  store.notify(`Could not save project order: ${messageOf(error)}`);
                  return undefined;
                })
            : undefined
        }
        onStepProject={
          canReorder
            ? (id, delta) =>
                shell.projects.step(id, delta).catch((error: unknown) => {
                  store.notify(`Could not save project order: ${messageOf(error)}`);
                  return undefined;
                })
            : undefined
        }
      />
      {empty && !query.trim() && (
        <div className="px-1.5 pb-2">
          <FirstRun shell={shell} onAdd={() => setEditing({ kind: "host", host: undefined })} />
        </div>
      )}
      <div className="flex shrink-0 items-center gap-0.5 border-t border-line p-1.5">
        {footer}
        <span className="flex-1" />
        <div className="flex shrink-0 items-center gap-0.5">
          <IconButton
            size="sm"
            label="Add host"
            icon={<Plus />}
            onClick={() => setEditing({ kind: "host", host: undefined })}
          />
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
      {cloud && <CloudImportDialog store={store} onClose={() => setCloud(false)} />}
      {editing && (
        <EditorDialog
          store={store}
          editing={editing}
          identities={identities}
          {...(snippets ? { snippets } : {})}
          {...(highlightSets ? { highlightSets } : {})}
          onClose={closeEditor}
        />
      )}
    </aside>
  );
}

function FirstRun({ shell, onAdd }: { shell: AppShell; onAdd: () => void }) {
  const store = shell.hosts;
  const { configAliases } = useSyncExternalStore(store.subscribe, store.getSnapshot);
  const [error, setError] = useState<string | undefined>();
  return (
    <div className="m-1 rounded-xl border border-dashed border-line-strong p-4">
      <p className="mb-1 font-semibold">No saved hosts yet.</p>
      <p className="mb-3 text-xs text-muted">Save a host once, then connect with one click.</p>
      {configAliases > 0 && (
        <Button
          variant="primary"
          className="mb-2 w-full"
          onClick={() => {
            store.importConfig().catch((e: unknown) => setError(String(e)));
          }}
        >
          Import {configAliases} {configAliases === 1 ? "host" : "hosts"} from ~/.ssh/config
        </Button>
      )}
      {configAliases > 0 && (
        <p className="mb-3 text-xs text-faint">
          Each host is read with ssh -G, as ssh itself would: Match exec lines in your config run
          too.
        </p>
      )}
      <Button className="w-full" onClick={onAdd}>
        Add a host
      </Button>
      {error && (
        <p role="alert" className="mt-2 text-error">
          {error}
        </p>
      )}
    </div>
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
