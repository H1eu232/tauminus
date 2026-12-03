// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

// Add project, Change path and Rename. A project is a folder on a host: the
// dialog lists the host's folders one opened folder at a time, and checks a
// typed path with the backend before anything is saved. The webview sends
// only a host id and a path; the backend lists and checks over SFTP or the
// local file system and never builds a command from them.

import {
  type FormEvent,
  type KeyboardEvent,
  useEffect,
  useEffectEvent,
  useId,
  useRef,
  useState,
  useSyncExternalStore,
} from "react";

import type { AppShell } from "@/app/shell.ts";
import { Button, IconButton } from "@/design/Button.tsx";
import { cx, uniqueKeys } from "@/design/cx.ts";
import { Dialog } from "@/design/Dialog.tsx";
import { Field, TextInput } from "@/design/Field.tsx";
import { ArrowUp, ChevronRight, Folder, Locked, Offline } from "@/design/icons.tsx";
import { Select, type SelectOption } from "@/design/Select.tsx";
import {
  type BrowseView,
  type CheckFor,
  type FamilyView,
  type FolderView,
  type PathCheckView,
  type ProjectView,
  SessionCommandError,
  errorField,
} from "@/ipc/index.ts";

import { THIS_COMPUTER } from "./host-nodes.ts";
import { messageOf } from "./hosts-store.ts";
import type { ProjectsStore } from "./projects-store.ts";
import {
  CHECK_DELAY_MS,
  type FieldWords,
  checkWords,
  examplePath,
  familyOfText,
  parentOf,
  projectNameFrom,
} from "./project-dialog.ts";
import { hostKey } from "./tree-state.ts";

export type ProjectDialogMode =
  | { readonly kind: "add"; readonly host: string | null }
  | { readonly kind: "rename"; readonly project: ProjectView }
  | { readonly kind: "path"; readonly project: ProjectView };

/** Why a Telnet host has no folders to pick. */
export const TELNET_NO_FOLDERS = "Telnet has no file access, so its folders cannot be listed";

const LOCAL = "";

/** The text of an error without the field prefix the backend puts on it. */
function bare(error: unknown): string {
  return messageOf(error).replace(/^(?:path|name): /u, "");
}

export function ProjectDialog({
  shell,
  mode,
  onClose,
}: {
  shell: AppShell;
  mode: ProjectDialogMode;
  onClose: () => void;
}) {
  return mode.kind === "rename" ? (
    <RenameDialog shell={shell} project={mode.project} onClose={onClose} />
  ) : (
    <FolderDialog shell={shell} mode={mode} onClose={onClose} />
  );
}

function RenameDialog({
  shell,
  project,
  onClose,
}: {
  shell: AppShell;
  project: ProjectView;
  onClose: () => void;
}) {
  const [name, setName] = useState(project.name);
  const [error, setError] = useState<string>();
  const [pending, setPending] = useState(false);
  const trimmed = name.trim();
  const reason = !trimmed
    ? "Enter a name"
    : trimmed === project.name
      ? "The name is unchanged"
      : undefined;
  const save = async (event?: FormEvent) => {
    event?.preventDefault();
    if (reason || pending) return;
    setPending(true);
    try {
      await shell.projects.rename(project.id, trimmed);
      onClose();
    } catch (failure) {
      setError(bare(failure));
      setPending(false);
    }
  };
  return (
    <Dialog
      size="sm"
      title={`Rename ${project.name}`}
      dirty={name !== project.name}
      onClose={onClose}
      footer={
        <>
          <Button disabled={pending} onClick={onClose}>
            Cancel
          </Button>
          <Button
            variant="primary"
            type="submit"
            form="project-rename"
            disabled={Boolean(reason)}
            {...(reason && { reason })}
            busy={pending}
          >
            Save
          </Button>
        </>
      }
    >
      <form id="project-rename" onSubmit={(e) => void save(e)}>
        <Field label="Name" error={error}>
          {(control) => (
            <TextInput
              {...control}
              data-autofocus
              value={name}
              placeholder="Folder name"
              onChange={(e) => {
                setName(e.target.value);
                setError(undefined);
              }}
            />
          )}
        </Field>
      </form>
    </Dialog>
  );
}

/** The backend's answer for one text on one host, or why it gave none. */
interface Verdict {
  readonly host: string | null;
  readonly text: string;
  readonly answer: { readonly view: PathCheckView } | { readonly failed: string };
}

function FolderDialog({
  shell,
  mode,
  onClose,
}: {
  shell: AppShell;
  mode: Exclude<ProjectDialogMode, { kind: "rename" }>;
  onClose: () => void;
}) {
  const store = shell.projects;
  const { hosts } = useSyncExternalStore(shell.hosts.subscribe, shell.hosts.getSnapshot).view;
  const changing = mode.kind === "path" ? mode.project : undefined;
  const [host, setHost] = useState<string | null>(
    mode.kind === "path" ? mode.project.host : mode.host,
  );
  const [text, setText] = useState(changing?.path ?? "");
  const [touched, setTouched] = useState(false);
  const [typedName, setTypedName] = useState<string>();
  const [listed, setListed] = useState<FamilyView>();
  const [verdict, setVerdict] = useState<Verdict>();
  const [pending, setPending] = useState(false);
  const [errors, setErrors] = useState<{ path?: string; name?: string; form?: string }>({});
  const formId = useId();
  const hostLabelId = useId();

  const saved = hosts.find((h) => h.id === host);
  const hostLabel = host === null ? THIS_COMPUTER : (saved?.label ?? host);
  const telnet = saved?.protocol === "telnet";
  const family: FamilyView =
    listed ??
    (host === null ? (shell.localOs === "Windows" ? "windows" : "posix") : familyOfText(text));

  // The check runs once typing pauses; only the answer for the text and
  // host shown now lands, so a late answer for an older text is dropped,
  // also after the dialog closed. One call per pause, none for an empty field.
  const changingId = changing?.id;
  const asked = useRef(0);
  useEffect(() => {
    const ask = ++asked.current;
    if (telnet || !text.trim()) return undefined;
    const target: CheckFor =
      changingId === undefined ? { kind: "host", host } : { kind: "project", id: changingId };
    const timer = setTimeout(() => {
      store.checkPath(target, text).then(
        (view) => {
          if (ask === asked.current) setVerdict({ host, text, answer: { view } });
        },
        (failure: unknown) => {
          if (ask === asked.current) setVerdict({ host, text, answer: { failed: bare(failure) } });
        },
      );
    }, CHECK_DELAY_MS);
    return () => {
      clearTimeout(timer);
      asked.current += 1;
    };
  }, [changingId, host, text, telnet, store]);

  const answer = text.trim()
    ? verdict?.host === host && verdict.text === text
      ? verdict.answer
      : undefined
    : ({ view: { kind: "invalid", reason: "empty", message: "" } } as const);
  const words: FieldWords | undefined =
    answer === undefined
      ? undefined
      : "failed" in answer
        ? { kind: "error", error: answer.failed }
        : checkWords(answer.view, hostLabel, family);
  const current = words && { words };
  const okPath =
    answer && "view" in answer && answer.view.kind === "ok" ? answer.view.path : undefined;
  const name = typedName ?? projectNameFrom(okPath ?? text, family);
  const shown = touched || Boolean(changing);
  const pathError =
    errors.path ??
    (telnet
      ? TELNET_NO_FOLDERS
      : shown && current && current.words.kind !== "ok"
        ? current.words.error
        : undefined);
  const takenBy = current?.words.kind === "taken" ? current.words.project : undefined;

  const reason = telnet
    ? TELNET_NO_FOLDERS
    : !text.trim()
      ? "Enter a folder path"
      : !current
        ? "Checking the folder"
        : current.words.kind !== "ok"
          ? current.words.error
          : changing && okPath === changing.path
            ? "Choose another folder"
            : undefined;

  const pick = (path: string) => {
    setText(path);
    setTouched(true);
    setErrors({});
  };

  const openProject = (id: string) => {
    const project = store.getSnapshot().projects.find((p) => p.id === id);
    if (!project) return;
    shell.selectProject(project);
    shell.tree.setOpen(hostKey(project.host), true);
    onClose();
  };

  const submit = async (event?: FormEvent) => {
    event?.preventDefault();
    if (reason || pending || okPath === undefined) return;
    setPending(true);
    try {
      if (changing) {
        await store.setPath(changing.id, okPath);
      } else {
        const trimmed = name.trim();
        const { added } = await store.add({ host, path: okPath, name: trimmed || null });
        shell.selectProject(added);
        shell.tree.setOpen(hostKey(host), true);
      }
      onClose();
    } catch (failure) {
      const field = errorField(failure);
      setErrors({ [field ?? "form"]: bare(failure) });
      setPending(false);
    }
  };

  const options: SelectOption[] = [
    { value: LOCAL, label: THIS_COMPUTER },
    ...hosts
      .toSorted((a, b) => a.label.localeCompare(b.label))
      .map((h) =>
        h.protocol === "telnet"
          ? { value: h.id, label: h.label, disabled: true, reason: TELNET_NO_FOLDERS }
          : { value: h.id, label: h.label },
      ),
  ];

  return (
    <Dialog
      size="md"
      title={changing ? `Change path of ${changing.name}` : "Add project"}
      description={
        changing
          ? "Open tabs keep running in their current folder."
          : "A project is a folder on a host. Tauminus never creates or deletes the folder."
      }
      dirty={touched || typedName !== undefined}
      onClose={onClose}
      footer={
        <>
          <Button disabled={pending} onClick={onClose}>
            Cancel
          </Button>
          <Button
            variant="primary"
            type="submit"
            form={formId}
            disabled={Boolean(reason)}
            {...(reason && { reason })}
            busy={pending}
          >
            {changing ? "Save" : "Add project"}
          </Button>
        </>
      }
    >
      <form id={formId} className="flex flex-col gap-3" onSubmit={(e) => void submit(e)}>
        {!changing && (
          <div className="tm-field">
            <span id={hostLabelId} className="tm-field-label">
              Host
            </span>
            <Select
              aria-labelledby={hostLabelId}
              value={host ?? LOCAL}
              options={options}
              onChange={(value) => {
                setHost(value === LOCAL ? null : value);
                setListed(undefined);
                setText("");
                setTouched(false);
                setTypedName(undefined);
                setErrors({});
              }}
            />
          </div>
        )}
        {telnet ? null : (
          <FolderBrowser
            key={host ?? LOCAL}
            store={store}
            host={host}
            hostLabel={hostLabel}
            start={changing ? changing.path : null}
            selected={okPath ?? text}
            onListed={(view, navigated) => {
              setListed(view.family);
              if (navigated) pick(view.path);
            }}
            onPick={pick}
          />
        )}
        <Field
          label="Folder"
          error={
            pathError &&
            (takenBy && !errors.path ? (
              <>
                {pathError}.{" "}
                <button
                  type="button"
                  className="underline underline-offset-2"
                  onClick={() => openProject(takenBy)}
                >
                  Open it
                </button>
              </>
            ) : (
              pathError
            ))
          }
          hint={
            !pathError && current?.words.kind === "ok"
              ? current.words.hint
              : !pathError && text.trim() && !current
                ? "Checking…"
                : undefined
          }
        >
          {(control) => (
            <TextInput
              {...control}
              data-autofocus
              className="font-mono"
              spellCheck={false}
              autoComplete="off"
              value={text}
              placeholder={examplePath(family)}
              onChange={(e) => pick(e.target.value)}
            />
          )}
        </Field>
        {!changing && (
          <Field label="Name" error={errors.name}>
            {(control) => (
              <TextInput
                {...control}
                value={name}
                placeholder="Folder name"
                onChange={(e) => {
                  setTypedName(e.target.value);
                  setErrors({});
                }}
              />
            )}
          </Field>
        )}
        {errors.form && (
          <p role="alert" className="text-error">
            {errors.form}
          </p>
        )}
      </form>
    </Dialog>
  );
}

type Listing =
  | { readonly kind: "loading"; readonly view?: BrowseView; readonly at: string | null }
  | { readonly kind: "ready"; readonly view: BrowseView; readonly note?: string }
  | { readonly kind: "offline"; readonly at: string | null; readonly message: string }
  | { readonly kind: "failed"; readonly at: string | null; readonly message: string };

/**
 * The folders of one opened folder, as a listbox. Up and Down move, Home
 * and End jump, a click or Space picks a folder, a double click or Enter
 * opens it, Backspace goes up. One listing is asked at a time; only the
 * last one asked lands.
 */
function FolderBrowser({
  store,
  host,
  hostLabel,
  start,
  selected,
  onListed,
  onPick,
}: {
  store: ProjectsStore;
  host: string | null;
  hostLabel: string;
  /** The project's own path for Change path (its parent opens); `null` for the host's home. */
  start: string | null;
  selected: string;
  onListed: (view: BrowseView, navigated: boolean) => void;
  onPick: (path: string) => void;
}) {
  const [listing, setListing] = useState<Listing>({ kind: "loading", at: null });
  const [active, setActive] = useState(0);
  // Folders the host refused to open while browsing, with its reason.
  const [refused, setRefused] = useState<ReadonlyMap<string, string>>(new Map());
  const list = useRef<HTMLDivElement>(null);
  const asked = useRef(0);
  const view = listing.kind === "ready" || listing.kind === "loading" ? listing.view : undefined;

  const focusRow = (index: number) => {
    list.current?.querySelector<HTMLElement>(`[data-row="${index}"]`)?.focus();
  };

  const go = (path: string | null, navigated: boolean) => {
    setListing({ kind: "loading", at: path, ...(view && { view }) });
    load(path, navigated, false);
  };

  function load(path: string | null, navigated: boolean, fallback: boolean): void {
    const ask = ++asked.current;
    const refocus = list.current?.contains(document.activeElement) ?? false;
    store.browse(host, path).then(
      (next) => {
        if (ask !== asked.current) return;
        setListing({ kind: "ready", view: next });
        setActive(0);
        onListed(next, navigated);
        if (refocus) requestAnimationFrame(() => focusRow(0));
      },
      (failure: unknown) => {
        if (ask !== asked.current) return;
        const message = bare(failure);
        if (failure instanceof SessionCommandError && failure.code === "unavailable") {
          setListing({ kind: "offline", at: path, message });
        } else if (fallback) {
          load(null, false, false);
        } else if (view && path !== null) {
          setRefused((was) => new Map(was).set(path, message));
          setListing({ kind: "ready", view, note: `Cannot open ${path}: ${message}` });
        } else {
          setListing({ kind: "failed", at: path, message });
        }
      },
    );
  }

  // Change path opens the folder that holds the project's folder, or the
  // host's home when that one is gone. The browser is keyed by host, so this
  // runs once per host.
  const openFirst = useEffectEvent(() => {
    const first = start ? parentOf(start, familyOfText(start)) : null;
    load(first, false, first !== null);
  });
  useEffect(() => {
    openFirst();
    return () => {
      asked.current += 1;
    };
  }, []);

  if (listing.kind === "offline") {
    return (
      <div className="flex items-center gap-2 rounded-lg border border-line bg-surface-2 p-3 text-muted">
        <Offline className="shrink-0" />
        <p role="alert" className="flex-1">
          Cannot browse folders on {hostLabel}: {listing.message}
        </p>
        <Button size="sm" onClick={() => go(listing.at, false)}>
          Reconnect
        </Button>
      </div>
    );
  }
  if (listing.kind === "failed") {
    return (
      <div className="flex items-center gap-2 rounded-lg border border-line bg-surface-2 p-3 text-muted">
        <p role="alert" className="flex-1">
          Cannot list folders on {hostLabel}: {listing.message}
        </p>
        <Button size="sm" onClick={() => go(listing.at, false)}>
          Try again
        </Button>
      </div>
    );
  }

  const deniedOf = (folder: FolderView): string | null => {
    if (folder.denied !== null) return folder.denied;
    if (folder.path === null) return "This name cannot be opened from here";
    return refused.get(folder.path) ?? null;
  };
  const folders = view?.folders ?? [];
  // Two names the host wrote apart can read the same once decoded.
  const keys = uniqueKeys(folders.map((folder) => folder.name));
  const count = folders.length + (view ? 1 : 0);

  const onKeyDown = (event: KeyboardEvent<HTMLDivElement>) => {
    if (!view || event.altKey || event.ctrlKey || event.metaKey) return;
    const move = (to: number) => {
      event.preventDefault();
      const next = Math.max(0, Math.min(count - 1, to));
      setActive(next);
      focusRow(next);
    };
    const folder = active > 0 ? folders[active - 1] : undefined;
    const usable = folder && deniedOf(folder) === null ? folder.path : null;
    switch (event.key) {
      case "ArrowDown":
        return move(active + 1);
      case "ArrowUp":
        return move(active - 1);
      case "Home":
        return move(0);
      case "End":
        return move(count - 1);
      case " ":
        event.preventDefault();
        if (active === 0) onPick(view.path);
        else if (usable) onPick(usable);
        return;
      case "Enter":
        event.preventDefault();
        if (active === 0) onPick(view.path);
        else if (usable) go(usable, true);
        return;
      case "Backspace":
        event.preventDefault();
        if (view.parent !== null) go(view.parent, true);
        return;
    }
  };

  const loading = listing.kind === "loading";
  const note = listing.kind === "ready" ? listing.note : undefined;
  return (
    <div className="overflow-hidden rounded-lg border border-line bg-surface-2">
      <div className="flex h-[34px] items-center gap-1 border-b border-line px-1.5">
        <IconButton
          size="sm"
          label="Up one folder"
          icon={<ArrowUp />}
          disabled={!view || view.parent === null}
          {...(view?.parent === null && { reason: "This is the top folder" })}
          onClick={() => view?.parent && go(view.parent, true)}
        />
        <nav
          aria-label="Folder path"
          className="flex min-w-0 items-center overflow-x-auto font-mono text-xs"
        >
          {view?.crumbs.map((crumb, i, all) => (
            <span key={crumb.path} className="inline-flex shrink-0 items-center">
              {i > 0 && <ChevronRight className="size-3 text-faint" />}
              <button
                type="button"
                className={cx(
                  "h-[22px] rounded px-1 hover:bg-hover",
                  i === all.length - 1 ? "text-foreground" : "text-muted",
                )}
                {...(i === all.length - 1 && { "aria-current": "location" as const })}
                onClick={() => go(crumb.path, true)}
              >
                {crumb.name}
              </button>
            </span>
          ))}
        </nav>
      </div>
      <div
        ref={list}
        // oxlint-disable-next-line jsx-a11y/prefer-tag-over-role -- a <select> cannot show a folder's reason and note
        role="listbox"
        tabIndex={-1}
        aria-label={view ? `Folders in ${view.path}` : "Folders"}
        aria-busy={loading || undefined}
        className="h-[220px] overflow-y-auto p-1 outline-none"
      >
        {view && (
          <Row
            index={0}
            active={active === 0}
            selected={selected === view.path}
            icon={<Folder />}
            name="This folder"
            note={view.path}
            onFocus={() => setActive(0)}
            onClick={() => onPick(view.path)}
            onKeyDown={onKeyDown}
          />
        )}
        {folders.map((folder, i) => {
          const denied = deniedOf(folder);
          const path = denied === null ? folder.path : null;
          return (
            <Row
              key={keys[i]}
              index={i + 1}
              active={active === i + 1}
              selected={path !== null && selected === path}
              denied={denied}
              icon={denied === null ? <Folder /> : <Locked />}
              name={folder.name}
              note={denied ?? (folder.project ? `Project ${folder.project.name}` : undefined)}
              onFocus={() => setActive(i + 1)}
              onClick={() => path !== null && onPick(path)}
              onKeyDown={onKeyDown}
              onOpen={path === null ? undefined : () => go(path, true)}
            />
          );
        })}
      </div>
      <div className="border-t border-line px-3 py-1.5 text-xs text-faint">
        <output className="block">
          {loading
            ? "Loading folders…"
            : view && folders.length === 0 && view.more === 0 && view.complete
              ? "No folders inside. Choose This folder, or go up."
              : ""}
        </output>
        {view && view.more > 0 && (
          <p>
            {view.more.toLocaleString("en-US")} more folders are not shown. Type the path to use
            one.
          </p>
        )}
        {view && !view.complete && (
          <p>This folder holds too many entries to list them all. Type the path to use one.</p>
        )}
        {note && (
          <p role="alert" className="text-error">
            {note}
          </p>
        )}
      </div>
    </div>
  );
}

function Row({
  index,
  active,
  selected,
  denied = null,
  icon,
  name,
  note,
  onFocus,
  onClick,
  onKeyDown,
  onOpen,
}: {
  index: number;
  active: boolean;
  selected: boolean;
  denied?: string | null;
  icon: React.ReactNode;
  name: string;
  note?: string | undefined;
  onFocus: () => void;
  onClick: () => void;
  onKeyDown: (event: KeyboardEvent<HTMLDivElement>) => void;
  onOpen?: (() => void) | undefined;
}) {
  const noteId = useId();
  return (
    <div
      // oxlint-disable-next-line jsx-a11y/prefer-tag-over-role -- an <option> cannot hold the row's note
      role="option"
      data-row={index}
      tabIndex={active ? 0 : -1}
      aria-label={name}
      aria-selected={selected}
      aria-disabled={denied !== null || undefined}
      aria-describedby={note ? noteId : undefined}
      className={cx(
        "flex h-[30px] cursor-default items-center gap-2 rounded pr-1.5 pl-2 text-[13px] outline-none hover:bg-hover focus-visible:shadow-[inset_0_0_0_1px_var(--color-muted)]",
        selected ? "bg-select text-foreground" : "text-text-2",
        denied !== null && "text-faint",
      )}
      onFocus={onFocus}
      onClick={onClick}
      onKeyDown={onKeyDown}
      onDoubleClick={onOpen}
    >
      <span className="shrink-0 text-muted">{icon}</span>
      <span className="min-w-0 flex-1 truncate whitespace-pre">{name}</span>
      {note && (
        <small id={noteId} className="max-w-[50%] shrink-0 truncate text-xs text-faint">
          {note}
        </small>
      )}
      {onOpen && (
        // For the pointer only: Enter opens the row from the keyboard.
        <span
          aria-hidden="true"
          data-tip={`Open ${name}`}
          className="grid size-[22px] shrink-0 place-items-center rounded text-faint hover:bg-hover hover:text-foreground"
          onClick={(e) => {
            e.stopPropagation();
            onOpen();
          }}
        >
          <ChevronRight className="size-3" />
        </span>
      )}
    </div>
  );
}
