// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import {
  useCallback,
  useEffect,
  useEffectEvent,
  useMemo,
  useId,
  useRef,
  useState,
  useSyncExternalStore,
  type KeyboardEvent,
} from "react";
import { useFrame } from "@/app/Frame.tsx";
import { Button } from "@/design/Button.tsx";
import { Menu, type MenuEntry } from "@/design/Menu.tsx";
import { ChevronRight, File, Folder, FolderOpen, Locked } from "@/design/icons.tsx";
import { ProjectDialog } from "@/features/hosts/ProjectDialog.tsx";
import { PromptDialog } from "@/features/ssh/PromptDialog.tsx";
import type { PromptKind, AnswerSpec } from "@/ipc/index.ts";
import type { AppShell } from "@/app/shell.ts";
import type { ProjectView } from "@/ipc/projects.ts";
import type { EditorStore } from "@/features/editor/editor-store.ts";
import type { InspectorStore, ProjectTree } from "./inspector-store.ts";
import {
  CANDIDATE_LIMIT,
  filterLimited,
  flatten,
  parentOf,
  traversable,
  type Row,
} from "./tree.ts";
import { useFileActions } from "./file-actions.tsx";
import { ChangesPanel } from "./ChangesPanel.tsx";
import type { GitClient, GitStatusView } from "@/ipc/git.ts";
import "./inspector.css";

import { gitRoot } from "./git-root.ts";

export function Inspector({
  store,
  project,
  shell,
  visible,
  editor,
  onOpenFile,
}: {
  onOpenFile?: () => void;
  store: InspectorStore;
  project: ProjectView | undefined;
  shell: AppShell;
  visible: boolean;
  /** Where a file opens. Without one, a file opens in the read-only preview. */
  editor?: EditorStore;
}) {
  const frame = useFrame();
  const active = visible && (frame.inspectorVisible ?? true);
  const [adding, setAdding] = useState(false);
  const hostSnapshot = useSyncExternalStore(shell.hosts.subscribe, shell.hosts.getSnapshot);
  const vaultSnapshot = useSyncExternalStore(shell.vault.subscribe, shell.vault.getSnapshot);
  const connectionFeed = useMemo(
    () => shell.settings.connectionScope(project?.host ?? null),
    [shell, project?.host],
  );
  const settingsScope = useSyncExternalStore(connectionFeed.subscribe, connectionFeed.current);
  const [contextTick, setContextTick] = useState(0);
  const requestKey = JSON.stringify([
    contextTick,
    project?.id,
    project?.host,
    project?.path,
    hostSnapshot.view,
    vaultSnapshot.identities.map((i) => [i.id, i.user]),
    settingsScope,
  ]);
  const [resolved, setResolved] = useState<{ key: string; context: string } | undefined>();
  const [contextError, setContextError] = useState<{ key: string; reason: string } | undefined>();
  useEffect(() => {
    if (!active || !project) return undefined;
    let current = true;
    void store.client
      .context(project.id)
      .then((context) => {
        if (current) setResolved({ key: requestKey, context });
      })
      .catch((error: unknown) => {
        if (current)
          setContextError({
            key: requestKey,
            reason:
              error instanceof Error
                ? error.message
                : "The connection context could not be verified.",
          });
      });
    return () => {
      current = false;
    };
  }, [active, project, requestKey, store]);
  const context = resolved?.key === requestKey ? resolved.context : undefined;
  const tree = project && context !== undefined ? store.tree(project, context) : undefined;
  return (
    <section className="inspector" aria-label="Project Inspector">
      {!project?.path ? (
        <div className="inspector-note">
          <p>Select a project folder to inspect its files.</p>
          <Button size="sm" onClick={() => setAdding(true)}>
            Open folder
          </Button>
        </div>
      ) : !tree ? (
        <p className="inspector-note">
          {contextError?.key === requestKey
            ? contextError.reason
            : "Verifying connection context..."}
        </p>
      ) : (
        <TreePane
          key={JSON.stringify([project.id, project.host, project.path, context])}
          gitClient={store.git}
          tree={tree}
          shell={shell}
          visible={active}
          refreshContext={() => setContextTick((t) => t + 1)}
          {...(onOpenFile ? { onOpenFile } : {})}
          {...(editor ? { editor } : {})}
        />
      )}
      {adding && (
        <ProjectDialog
          shell={shell}
          mode={{ kind: "add", host: null }}
          onClose={() => setAdding(false)}
        />
      )}
    </section>
  );
}

function TreePane({
  gitClient,
  tree,
  shell,
  visible,
  refreshContext,
  editor,
  onOpenFile,
}: {
  onOpenFile?: () => void;
  gitClient: GitClient | undefined;
  refreshContext: () => void;
  tree: ProjectTree;
  shell: AppShell;
  visible: boolean;
  editor?: EditorStore;
}) {
  const frame = useFrame();
  const [tab, setTab] = useState<"files" | "changes" | "ports">("files");
  const state = useSyncExternalStore(tree.subscribe, tree.getSnapshot);
  const panelId = useId();
  const [changesError, setChangesError] = useState("Checking Git repository...");
  const [repository, setRepository] = useState<GitStatusView>();
  const probeRevision = useRef({ revision: 0 });
  const probeRepository = useCallback(async () => {
    const revision = ++probeRevision.current.revision;
    if (!gitClient) {
      setChangesError("Git is unavailable for this folder.");
      return;
    }
    setChangesError("Checking Git repository...");
    try {
      const status = await gitClient.status(tree.project.id, "manual");
      if (revision === probeRevision.current.revision) {
        setRepository(status.stale ? undefined : status);
        setChangesError("");
      }
    } catch (error) {
      if (revision === probeRevision.current.revision)
        setChangesError(error instanceof Error ? error.message : "Git unavailable.");
    }
  }, [gitClient, tree]);
  // Changes reads its own status on open and reports availability from that request.
  const changesIsOpen = useEffectEvent(() => tab === "changes");
  useEffect(() => {
    if (!visible) return undefined;
    const probe = probeRevision.current;
    let active = true;
    queueMicrotask(() => {
      if (active && !changesIsOpen()) void probeRepository();
    });
    return () => {
      active = false;
      probe.revision++;
    };
  }, [visible, probeRepository]);
  const [query, setQuery] = useState("");
  const [hidden, setHidden] = useState(false);
  const [selected, setSelected] = useState("");
  const [scroll, setScroll] = useState(0);
  const [menu, setMenu] = useState<
    { row?: Row; x: number; y: number; opener: HTMLElement } | undefined
  >();
  const [preview, setPreview] = useState<{ path: string; diff: boolean } | undefined>();
  const [path, setPath] = useState("");
  const [prompt, setPrompt] = useState<
    { prompt: PromptKind; answer: (a: AnswerSpec) => void } | undefined
  >();
  const [connecting, setConnecting] = useState(false);
  const promptRef = useRef<typeof prompt>(undefined);
  useEffect(() => {
    promptRef.current = prompt;
  }, [prompt]);
  useEffect(
    () => () => {
      promptRef.current?.answer({ kind: "cancel" });
    },
    [],
  );
  const list = useRef<HTMLDivElement>(null);
  const [height, setHeight] = useState(600);
  useEffect(() => {
    if (tab !== "files") return undefined;
    const element = list.current;
    if (!element) return undefined;
    const observer = new ResizeObserver(() => setHeight(element.clientHeight));
    observer.observe(element);
    return () => observer.disconnect();
  }, [tab]);
  const rows = useMemo(
    () => flatten(state.folders, state.open, hidden, query, state.index),
    [state.folders, state.open, hidden, query, state.index],
  );
  const limited = useMemo(
    () => filterLimited(state.index, query, hidden),
    [state.index, query, hidden],
  );
  // A failed Git refresh keeps the reason and Retry action visible on Changes, but
  // disabled tabs cannot own the keyboard's only entry point into the tab list.
  const tabbableTab = tab === "changes" && !!changesError ? "files" : tab;
  const root = state.folders.get("");
  const host = tree.project.host
    ? (shell.hosts.getSnapshot().view.hosts.find((h) => h.id === tree.project.host)?.label ??
      "Saved host")
    : "This computer";
  useEffect(() => {
    if (visible && tab === "files") void tree.load();
    else if (visible) tree.suspend();
    else tree.deactivate();
  }, [tree, visible, tab]);
  useEffect(() => () => tree.deactivate(), [tree]);
  useEffect(() => {
    if (visible && tab === "ports") void shell.forwards?.refresh();
  }, [visible, tab, shell]);
  const fileActions = useFileActions(tree, host, (text) => shell.toast(text));
  // A file opens over the work area in the editor; a narrow window's sheet
  // goes away so it shows. Without an editor it opens in the preview.
  const openFile = (file: string) => {
    if (!editor) {
      setPreview({ path: file, diff: false });
      return;
    }
    setPreview(undefined);
    onOpenFile?.();
    editor.open({
      projectId: tree.project.id,
      projectName: tree.project.name,
      host,
      hostId: tree.project.host,
      scope: { host: tree.project.host, root: tree.project.path, context: tree.context },
      files: tree.client,
      path: file,
      openInTerminal: async () => {
        const { project } = tree;
        const generation = editor.getSnapshot().docs.get(project.id)?.generation;
        const pane = shell.workspace.activeTab;
        const reader = await tree.client.preparePager?.(project.id, {
          host: project.host,
          root: project.path,
          context: tree.context,
        });
        const current = editor.getSnapshot().docs.get(project.id);
        if (
          !current ||
          current.generation !== generation ||
          shell.workspace.activeTab?.id !== pane?.id ||
          shell.workspace.activeTab?.focused !== pane?.focused
        )
          return;
        const opened = shell.openFileInTerminal(project, file, reader ?? null);
        if (opened.ok) await editor.close(project.id);
      },
      ...(tree.client.download
        ? {
            download: async () => {
              const id = await tree.client.download!(tree.project.id, file, {
                host: tree.project.host,
                root: tree.project.path,
                context: tree.context,
              });
              if (id != null) shell.toast("Download queued.");
            },
          }
        : {}),
    });
    frame.dismiss();
  };
  const metadata = rows.find((row) => row.path === selected)?.entry;
  // Filtering/collapse may remove the focused row. Keep roving focus on a visible ancestor.
  const focusPath = rows.some((r) => r.path === selected)
    ? selected
    : (rows.find((r) => selected.startsWith(`${r.path}/`))?.path ?? rows[0]?.path);
  const focus = (index: number) => {
    const row = rows[Math.max(0, Math.min(rows.length - 1, index))];
    if (!row) return;
    setSelected(row.path);
    if (list.current) {
      const top = index * 28;
      if (top < list.current.scrollTop) list.current.scrollTop = top;
      else if (top + 28 > list.current.scrollTop + list.current.clientHeight)
        list.current.scrollTop = top + 28 - list.current.clientHeight;
      setScroll(list.current.scrollTop);
    }
    const existing = list.current?.querySelector<HTMLElement>(
      `[data-file-path="${CSS.escape(row.path)}"]`,
    );
    if (existing) existing.focus();
    else
      requestAnimationFrame(() =>
        list.current
          ?.querySelector<HTMLElement>(`[data-file-path="${CSS.escape(row.path)}"]`)
          ?.focus(),
      );
  };
  // Filtering may expose cached descendants of a collapsed folder or hide all
  // children of an expanded one. Toggle only when it matches the displayed action.
  const canToggle = (row: Row) =>
    !query || row.open === (state.open.has(row.path) && traversable(state.folders.get(row.path)));
  const open = (row: Row) => {
    setSelected(row.path);
    if (row.entry.kind === "noAccess") {
      shell.toast("Permission denied. Refresh or Retry the containing folder.");
      return;
    }
    if (row.entry.kind === "link") {
      const current = tree.captureIntent();
      void tree.client
        .linkTarget(tree.project.id, row.path)
        .then(async (target) => {
          if (!current(target.path)) return;
          if (target.directory) {
            if (!target.path) {
              setQuery("");
              tree.collapse();
              shell.toast("Link opens the project root.");
              return;
            }
            if (await tree.openDirectory(target.path, current)) showRevealed(target.path);
          } else openFile(row.path);
        })
        .catch((error: unknown) =>
          shell.toast(
            error instanceof Error ? error.message : "The link target could not be opened.",
          ),
        );
    } else if (row.entry.kind === "dir") {
      if (canToggle(row)) void tree.toggle(row.path);
    } else openFile(row.path);
  };
  const key = (event: KeyboardEvent<HTMLElement>, index: number) => {
    const row = rows[index];
    if (!row) return;
    const keys = ["ArrowDown", "ArrowUp", "ArrowRight", "ArrowLeft", "Home", "End", "Enter"];
    if (keys.includes(event.key)) event.preventDefault();
    if (event.key === "F2") {
      event.preventDefault();
      fileActions.name("Rename", parentOf(row.path), row);
    } else if (event.key === "ArrowDown") focus(index + 1);
    else if (event.key === "ArrowUp") focus(index - 1);
    else if (event.key === "Home") focus(0);
    else if (event.key === "End") focus(rows.length - 1);
    else if (event.key === "ArrowRight" && row.entry.kind === "dir") {
      if (row.open) {
        if ((rows[index + 1]?.depth ?? 0) > row.depth) focus(index + 1);
      } else if (canToggle(row)) void tree.toggle(row.path);
    } else if (event.key === "ArrowLeft") {
      if (row.open && canToggle(row)) void tree.toggle(row.path);
      else {
        const parent = rows.findIndex((r) => r.path === parentOf(row.path));
        if (parent >= 0) focus(parent);
      }
    } else if (event.key === "Enter") open(row);
    else if (event.key === "ContextMenu" || (event.key === "F10" && event.shiftKey)) {
      event.preventDefault();
      const rect = event.currentTarget.getBoundingClientRect();
      setMenu({ row, x: rect.left, y: rect.bottom, opener: event.currentTarget });
    }
  };
  const notify = (error: unknown) =>
    shell.toast(error instanceof Error ? error.message : "The action could not finish.");
  const reconnect = async (failedPath: string) => {
    if (!tree.project.host) return;
    const current = tree.captureIntent();
    setConnecting(true);
    try {
      await shell.projects.connect(
        tree.project.host,
        (question) =>
          new Promise<AnswerSpec>((answer) =>
            setPrompt({
              prompt: question,
              answer: (a) => {
                setPrompt(undefined);
                answer(a);
              },
            }),
          ),
      );
      if (!current(failedPath)) return;
      const context = await tree.client.context(tree.project.id);
      if (!current(failedPath)) return;
      if (context !== tree.context) refreshContext();
      else if (await tree.relist(failedPath)) {
        if (failedPath && current(failedPath) && !tree.getSnapshot().open.has(failedPath))
          await tree.openDirectory(failedPath, current);
      }
    } catch (error) {
      notify(error);
    } finally {
      setConnecting(false);
    }
  };
  const showRevealed = (value: string) => {
    // Dotfiles are only switched on when the target itself lives under a dot-prefixed segment.
    const needsHidden = value.split("/").some((part) => part.startsWith("."));
    const showHidden = hidden || needsHidden;
    setTab("files");
    setQuery("");
    if (needsHidden) setHidden(true);
    setSelected(value);
    requestAnimationFrame(() => {
      const revealedRows = flatten(
        tree.getSnapshot().folders,
        tree.getSnapshot().open,
        showHidden,
        "",
        tree.getSnapshot().changes,
      );
      const i = revealedRows.findIndex((r) => r.path === value);
      if (list.current && i >= 0) {
        list.current.scrollTop = i * 28;
        setScroll(i * 28);
        requestAnimationFrame(() =>
          list.current
            ?.querySelector<HTMLElement>(`[data-file-path="${CSS.escape(value)}"]`)
            ?.focus(),
        );
      }
    });
  };
  const revealTree = async (value: string) => {
    try {
      if (await tree.reveal(value)) showRevealed(value);
    } catch (error) {
      notify(error);
    }
  };
  // While this tree shows, the editor's Reveal in tree and View diff come here.
  const changed = useMemo(
    () =>
      new Set(
        state.git === "ready"
          ? state.changes.filter((c) => c.status !== "??").map((c) => c.path)
          : [],
      ),
    [state.git, state.changes],
  );
  const openDiff = (file: string) => {
    const repo = repository?.repoRoot;
    if (!gitClient) {
      setPreview({ path: file, diff: true });
      return;
    }
    if (!repo || changesError) {
      shell.toast(changesError || "Refresh Git status to open this diff.");
      return;
    }
    const full = gitRoot(tree.project.path) + "/" + file;
    const prefix = gitRoot(repo) + "/";
    if (!full.startsWith(prefix)) {
      shell.toast("The file is outside this Git repository.");
      return;
    }
    const repoPath = full.slice(prefix.length);
    shell.workspace.openDiff(tree.project, repoPath, "head", file);
  };
  const navigate = useRef({ reveal: revealTree, diff: (_file: string) => {} });
  useEffect(() => {
    navigate.current = {
      reveal: revealTree,
      diff: openDiff,
    };
  });
  const projectId = tree.project.id;
  useEffect(() => {
    if (!editor || !visible) return undefined;
    const id = projectId;
    editor.setNavigator(id, {
      reveal: (file) => void navigate.current.reveal(file),
      diff: (file) => navigate.current.diff(file),
      changed,
    });
    return () => editor.setNavigator(id, undefined);
  }, [editor, projectId, visible, changed, navigate]);
  const actions = (row: Row): MenuEntry[] => [
    // oxlint-disable-next-line react-hooks-js/refs -- The menu invokes this handler on click.
    { label: "Open", run: () => open(row) },
    {
      label: "Open diff",
      ...(state.git === "ready" &&
      state.changes.some((c) => c.path === row.path && c.status !== "??") &&
      row.entry.kind !== "dir"
        ? { run: () => openDiff(row.path) }
        : { reason: state.git === "ready" ? "No tracked change for this file." : state.gitReason }),
    },
    "sep",
    ...fileActions.actions(row.entry.kind === "dir" ? row.path : parentOf(row.path), row),
    "sep",
    { label: "Copy relative path", run: () => shell.copyText(row.path) },
    {
      label: "Copy absolute path",
      run: () =>
        shell.copyText(
          tree.project.path.includes("\\")
            ? `${tree.project.path.replace(/[\\/]$/u, "")}\\${row.path.replaceAll("/", "\\")}`
            : `${tree.project.path.replace(/[\\/]$/u, "")}/${row.path}`,
        ),
    },
    {
      label: "Reveal in file manager",
      ...(tree.project.host
        ? { reason: "Reveal works on This computer only" }
        : {
            run: () => {
              void tree.client.reveal(tree.project.id, row.path).catch(notify);
            },
          }),
    },
  ];
  const virtual = rows.length > 500;
  const start = virtual
    ? Math.min(Math.max(0, rows.length - 1), Math.max(0, Math.floor(scroll / 28) - 10))
    : 0;
  const end = virtual ? Math.min(rows.length, start + Math.ceil(height / 28) + 20) : rows.length;
  const tabFocusPath = rows.slice(start, end).some((row) => row.path === focusPath)
    ? focusPath
    : rows[start]?.path;
  const errors = useMemo(() => {
    const paths = ["", ...rows.map((row) => row.path)];
    return paths.flatMap((failedPath) => {
      const folder = state.folders.get(failedPath);
      return folder?.state === "failed" ? [[failedPath, folder] as const] : [];
    });
  }, [rows, state.folders]);
  return (
    <>
      <div
        className="inspector-tabs"
        role="tablist"
        tabIndex={-1}
        aria-label="Inspector"
        onKeyDown={(e) => {
          if (e.key === "ArrowRight" || e.key === "ArrowLeft") {
            e.preventDefault();
            const buttons = Array.from(
              e.currentTarget.querySelectorAll<HTMLButtonElement>("button:not(:disabled)"),
            );
            const i = e.target instanceof HTMLButtonElement ? buttons.indexOf(e.target) : -1;
            buttons[
              (i + (e.key === "ArrowRight" ? 1 : buttons.length - 1)) % buttons.length
            ]?.click();
            buttons[
              (i + (e.key === "ArrowRight" ? 1 : buttons.length - 1)) % buttons.length
            ]?.focus();
          }
        }}
      >
        {(["files", "changes", "ports"] as const).map((t) => (
          <button
            key={t}
            role="tab"
            tabIndex={tabbableTab === t ? 0 : -1}
            aria-selected={tab === t}
            aria-controls={panelId}
            aria-describedby={
              t === "changes" && !!changesError ? `${panelId}-git-reason` : undefined
            }
            disabled={t === "changes" && !!changesError}
            aria-disabled={t === "changes" && !!changesError ? true : undefined}
            title={t === "changes" && !!changesError ? changesError : undefined}
            onClick={() => setTab(t)}
          >
            {t.charAt(0).toUpperCase() + t.slice(1)}
          </button>
        ))}
      </div>
      <div
        role="tabpanel"
        id={panelId}
        aria-label={tab.charAt(0).toUpperCase() + tab.slice(1)}
        className="inspector-panel"
      >
        <header className="inspector-head">
          <nav aria-label="Current folder" title={`${host}: ${tree.project.path}`}>
            {host}
            <span>{tree.project.path}</span>
          </nav>
          <output>
            {root?.state === "loading"
              ? "Listing…"
              : root?.offline
                ? "Offline; showing the last listing."
                : root?.state === "ready"
                  ? `Listed ${rows.length} visible files`
                  : "Not listed"}
          </output>
          <p id={`${panelId}-git-reason`}>
            {changesError ||
              (state.git === "ready"
                ? `${state.branch ?? "Detached HEAD"}, ${state.changes.length} raw-byte changes; ${state.skipped} working files not inspected`
                : state.git === "unknown"
                  ? "Git repository"
                  : state.gitReason)}
          </p>
        </header>
        {state.notice && <output className="inspector-note">{state.notice}</output>}
        {tab === "ports" ? (
          <Ports shell={shell} host={tree.project.host} />
        ) : tab === "changes" && gitClient ? (
          visible && (
            <ChangesPanel
              projectRoot={tree.project.path}
              reveal={(value) => void revealTree(value)}
              onUnavailable={setChangesError}
              git={gitClient}
              project={tree.project.id}
              toast={(message) => shell.toast(message)}
              open={(file, scope, editorPath) =>
                shell.workspace.openDiff(tree.project, file, scope, editorPath)
              }
            />
          )
        ) : tab === "changes" ? (
          <div className="inspector-note inspector-scroll">
            <Button size="sm" busy={state.git === "loading"} onClick={() => void tree.git()}>
              Refresh Git status
            </Button>
            {state.git !== "ready" ? (
              <p>{state.gitReason}</p>
            ) : state.changes.length === 0 ? (
              <p>No proven raw-byte changes. {state.skipped} working files not inspected.</p>
            ) : (
              <ul>
                {state.changes.map((c) => (
                  <li key={c.path}>
                    <button
                      onClick={() =>
                        c.status === "??"
                          ? openFile(c.path)
                          : setPreview({ path: c.path, diff: true })
                      }
                    >
                      {c.status} {display(c.path)}
                    </button>
                    <button onClick={() => void revealTree(c.path)}>Reveal in tree</button>
                  </li>
                ))}
              </ul>
            )}
          </div>
        ) : (
          <>
            <div
              className="inspector-tools"
              onDragOver={fileActions.dragOver}
              onDrop={(e) => fileActions.drop(e, "")}
            >
              <Button
                size="sm"
                aria-label="Project folder actions"
                onClick={(e) => {
                  const rect = e.currentTarget.getBoundingClientRect();
                  setMenu({ x: rect.left, y: rect.bottom, opener: e.currentTarget });
                }}
              >
                Folder actions
              </Button>
              <Button
                size="sm"
                onClick={() => {
                  void tree.refresh();
                  void probeRepository();
                }}
              >
                Refresh
              </Button>
              <Button size="sm" onClick={() => tree.collapse()}>
                Collapse all
              </Button>
              <Button size="sm" aria-pressed={hidden} onClick={() => setHidden(!hidden)}>
                {hidden ? "Hide hidden" : "Show hidden"}
              </Button>
            </div>
            <input
              className="inspector-filter"
              aria-label="Filter listed files"
              placeholder="Filter listed files"
              value={query}
              onChange={(e) => setQuery(e.target.value)}
              onKeyDown={(e) => {
                if (e.key === "Escape" && query) {
                  e.preventDefault();
                  e.stopPropagation();
                  setQuery("");
                }
              }}
            />
            {limited && (
              <output className="inspector-note">
                Filter checked the first {CANDIDATE_LIMIT.toLocaleString("en-US")} listed names.
                Type more to narrow it.
              </output>
            )}
            <form
              className="inspector-path"
              onSubmit={(e) => {
                e.preventDefault();
                openFile(path);
              }}
            >
              <input
                aria-label="Open relative path"
                placeholder="Open relative path"
                value={path}
                onChange={(e) => setPath(e.target.value)}
              />
              <Button size="sm" type="submit" disabled={!path}>
                Open
              </Button>
            </form>
            {fileActions.editAnchor &&
              !rows.slice(start, end).some((row) => row.path === fileActions.editAnchor) &&
              fileActions.editor}
            {fileActions.confirmation}
            {errors.length > 0 && (
              <section className="inspector-errors" aria-label="Folder errors">
                {errors.map(([failedPath, folder]) => (
                  <div key={failedPath} className="inspector-error">
                    <strong>{failedPath ? display(failedPath) : host}</strong>
                    <p>{folder.error}</p>
                    {folder.offline && tree.project.host ? (
                      <Button
                        size="sm"
                        busy={connecting}
                        onClick={() => void reconnect(failedPath)}
                      >
                        Reconnect
                      </Button>
                    ) : (
                      <Button
                        size="sm"
                        onClick={() =>
                          void (failedPath ? tree.toggle(failedPath) : tree.relist(""))
                        }
                      >
                        Retry
                      </Button>
                    )}
                  </div>
                ))}
              </section>
            )}
            <div
              ref={list}
              className="inspector-tree"
              role="tree"
              aria-label={`Files in ${tree.project.name}`}
              onScroll={(e) => setScroll(e.currentTarget.scrollTop)}
            >
              {fileActions.editAnchor === "" && fileActions.editor}
              {!rows.length && root?.state === "ready" && (
                <p className="inspector-note">
                  {query ? "No listed file matches." : "Empty folder."}
                </p>
              )}
              <div style={{ height: virtual ? rows.length * 28 : undefined, position: "relative" }}>
                {rows.slice(start, end).map((row, offset) => (
                  <div
                    key={row.path}
                    role="treeitem"
                    aria-level={row.depth + 1}
                    aria-expanded={row.entry.kind === "dir" ? row.open : undefined}
                    aria-selected={focusPath === row.path}
                    tabIndex={tabFocusPath === row.path ? 0 : -1}
                    data-file-path={row.path}
                    className="inspector-row"
                    style={{
                      paddingLeft: 8 + row.depth * 14,
                      ...(virtual
                        ? { position: "absolute", top: (start + offset) * 28, width: "100%" }
                        : {}),
                    }}
                    draggable={fileActions.editAnchor !== row.path}
                    onDragStart={(e) => fileActions.dragStart(e, row)}
                    onDragEnd={fileActions.dragEnd}
                    onDragOver={row.entry.kind === "dir" ? fileActions.dragOver : undefined}
                    onDrop={
                      row.entry.kind === "dir" ? (e) => fileActions.drop(e, row.path) : undefined
                    }
                    onClick={() => open(row)}
                    onFocus={() => setSelected(row.path)}
                    onKeyDown={(e) => key(e, start + offset)}
                    onContextMenu={(e) => {
                      e.preventDefault();
                      setSelected(row.path);
                      setMenu({ row, x: e.clientX, y: e.clientY, opener: e.currentTarget });
                    }}
                  >
                    {Array.from({ length: row.depth }, (_, i) => (
                      <span key={i} className="inspector-guide" style={{ left: 14 + i * 14 }} />
                    ))}
                    <span className="inspector-chevron">
                      {row.entry.kind === "dir" && (
                        <ChevronRight
                          style={{ transform: row.open ? "rotate(90deg)" : undefined }}
                        />
                      )}
                    </span>
                    {row.entry.kind === "noAccess" ||
                    (state.folders.get(row.path)?.state === "failed" &&
                      !state.folders.get(row.path)?.offline) ? (
                      <Locked aria-label="Permission denied" />
                    ) : row.entry.kind === "dir" ? (
                      row.open ? (
                        <FolderOpen />
                      ) : (
                        <Folder />
                      )
                    ) : (
                      <File />
                    )}
                    {fileActions.editAnchor === row.path ? (
                      fileActions.editor
                    ) : (
                      <span className="inspector-name" title={row.entry.name}>
                        {row.entry.name}
                        {row.entry.kind === "link" ? " ↗" : ""}
                      </span>
                    )}
                    {row.emptyLabel && <span>{row.emptyLabel}</span>}
                    {state.folders.get(parentOf(row.path))?.offline && (
                      <span aria-label="Cached offline listing">Cached</span>
                    )}
                    {row.mark ? (
                      <span
                        aria-label={`${state.git === "ready" ? "Git" : "Last known Git"} ${row.mark}`}
                      >
                        {row.mark}
                      </span>
                    ) : row.entry.kind === "dir" && !row.open && row.count > 0 ? (
                      <span aria-label={`${row.count} changed files inside`}>{row.count}</span>
                    ) : null}
                    {state.folders.get(row.path)?.state === "loading" && <span>Loading…</span>}
                    <button
                      tabIndex={-1}
                      aria-label={`Actions for ${row.entry.name}`}
                      onClick={(e) => {
                        e.stopPropagation();
                        const r = e.currentTarget.getBoundingClientRect();
                        setMenu({ row, x: r.left, y: r.bottom, opener: e.currentTarget });
                      }}
                    >
                      …
                    </button>
                  </div>
                ))}
              </div>
            </div>
            <div className="inspector-metadata" aria-label="Selected file information">
              {metadata && (
                <>
                  <span>
                    Size{" "}
                    {metadata.kind !== "file"
                      ? "unavailable"
                      : tree.project.host && metadata.size === 0
                        ? "0 B or unavailable"
                        : metadata.size + " B"}
                  </span>
                  <span>
                    Modified{" "}
                    {metadata.modified === null
                      ? "unavailable"
                      : new Date(metadata.modified * 1000).toLocaleString()}
                  </span>
                  <span>
                    Permissions{" "}
                    {metadata.mode === null
                      ? "unavailable"
                      : (metadata.mode & 0o7777).toString(8).padStart(3, "0")}
                  </span>
                  <span>Owner {metadata.owner ?? metadata.uid ?? "unavailable"}</span>
                </>
              )}
            </div>
            {[...state.folders].some(([, f]) => (f.more ?? 0) > 0) && (
              <p className="inspector-note">
                Only the first 5,000 entries per folder are listed. Filter searches listed files.
              </p>
            )}
          </>
        )}
      </div>
      {menu && (
        <Menu
          label={menu.row ? `Actions for ${menu.row.entry.name}` : "Project folder actions"}
          x={menu.x}
          y={menu.y}
          items={menu.row ? actions(menu.row) : fileActions.actions("")}
          opener={menu.opener}
          onClose={(refocus) => {
            if (refocus) menu.opener.focus();
            setMenu(undefined);
          }}
        />
      )}
      {preview && visible && (
        <Preview
          tree={tree}
          path={preview.path}
          diff={preview.diff}
          key={JSON.stringify([preview.path, preview.diff])}
          onClose={() => setPreview(undefined)}
          onReveal={() => {
            setPreview(undefined);
            void revealTree(preview.path);
          }}
        />
      )}
      {prompt && <PromptDialog prompt={prompt.prompt} onAnswer={prompt.answer} />}
    </>
  );
}

/** Bytes are written to a read-only DOM document; React holds only path and metadata. */
function Preview({
  tree,
  path,
  diff,
  onClose,
  onReveal,
}: {
  tree: ProjectTree;
  path: string;
  diff: boolean;
  onClose: () => void;
  onReveal: () => void;
}) {
  const doc = useRef<HTMLTextAreaElement>(null);
  const [status, setStatus] = useState("Loading…");
  useEffect(() => {
    let active = true;
    const document = doc.current;
    const load = async () => {
      try {
        const scope = { host: tree.project.host, root: tree.project.path, context: tree.context };
        let bytes: Uint8Array;
        if (diff) {
          const change = tree.getSnapshot().changes.find((c) => c.path === path);
          bytes = await tree.client.diff(tree.project.id, path, change?.status[1] === " ");
        } else {
          const file = await tree.client.read(tree.project.id, path, scope);
          if (!active) return;
          if (file.kind === "image") {
            setStatus("Image file. Open it in the editor to preview.");
            return;
          }
          if (file.kind === "metadataOnly") {
            if (active) setStatus(`Metadata only: ${file.reason}.`);
            return;
          }
          if (file.kind === "readOnlyRange") {
            const range = await tree.client.readRange(tree.project.id, path, 0, 1024 * 1024, scope);
            if (active && document) {
              if (
                range.bom !== file.bom ||
                range.entry.size !== file.entry.size ||
                range.entry.modified !== file.entry.modified
              )
                throw new Error("The file changed. Reopen it to continue reading.");
              // A range may end midway through a character. Only a malformed
              // sequence within the range confirms the BOM-less fallback.
              const decoder = new TextDecoder(file.encoding, { fatal: file.encodingProvisional });
              try {
                document.value = decoder.decode(range.bytes, { stream: !range.eof });
              } catch (error) {
                if (!file.encodingProvisional) throw error;
                document.value = new TextDecoder("windows-1252").decode(range.bytes);
              }
              setStatus(`Read-only first ${range.length ?? 0} bytes of ${file.entry.size ?? 0}.`);
            }
            return;
          }
          bytes = file.bytes;
        }
        if (active && document) {
          document.value = new TextDecoder().decode(bytes);
          setStatus(diff ? "Read-only snapshot comparison (changed span)" : "Read-only preview");
        }
      } catch (error) {
        if (active)
          setStatus(error instanceof Error ? error.message : "The file could not be read.");
      }
    };
    void load();
    return () => {
      active = false;
      if (document) document.value = "";
    };
  }, [tree, path, diff]);
  return (
    <section
      className="inspector-preview"
      aria-label={`${diff ? "Diff" : "Preview"} ${display(path)}`}
    >
      <header>
        <strong>{display(path)}</strong>
        <Button size="sm" onClick={onReveal}>
          Reveal in tree
        </Button>
        <Button size="sm" onClick={onClose}>
          Close preview
        </Button>
      </header>
      <output>{status}</output>
      <textarea ref={doc} readOnly spellCheck={false} aria-label="Read-only file contents" />
    </section>
  );
}

function Ports({ shell, host }: { shell: AppShell; host: string | null }) {
  const store = shell.forwards;
  if (!store) return <p className="inspector-note">Port forwarding is unavailable.</p>;
  return <PortRows shell={shell} host={host} store={store} />;
}
function PortRows({
  shell,
  host,
  store,
}: {
  shell: AppShell;
  host: string | null;
  store: NonNullable<AppShell["forwards"]>;
}) {
  const state = useSyncExternalStore(store.subscribe, store.getSnapshot);
  const rows = [...state.running.values()].filter((r) => r.host === host);
  return (
    <div className="inspector-note inspector-scroll">
      <p>Managed port forwards for this host. No port scan runs here.</p>
      {host === null ? (
        <p>Port forwarding needs a saved SSH host.</p>
      ) : (
        <>
          <Button size="sm" onClick={() => shell.legacy.open("forwards")}>
            Manage forwards
          </Button>
          {rows.length ? (
            <ul>
              {rows.map((r) => (
                <li key={r.rule}>
                  {r.port ?? "No listener"} {r.starting ? "Starting" : (r.ended ?? "Listening")}
                </li>
              ))}
            </ul>
          ) : (
            <p>No active forwards.</p>
          )}
        </>
      )}
    </div>
  );
}

function display(text: string): string {
  return text.replace(/[\p{Cc}\p{Cf}]/gu, "");
}
