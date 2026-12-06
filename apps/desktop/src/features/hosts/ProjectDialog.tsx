// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

// Add project, Change path and Rename. A project is a folder on a host: the
// dialog lists the host's folders one opened folder at a time, and checks a
// typed path with the backend before anything is saved. The webview sends
// only a host id and a path; the backend lists over SFTP or the local file
// system, and runs no command the webview wrote.

import {
  type FocusEvent,
  type FormEvent,
  type KeyboardEvent,
  memo,
  type MouseEvent,
  type SyntheticEvent,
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
import { PromptDialog } from "@/features/ssh/PromptDialog.tsx";
import {
  type AnswerSpec,
  type BrowseView,
  type FamilyView,
  type FolderView,
  type ProjectView,
  type PromptKind,
  SessionCommandError,
  errorField,
} from "@/ipc/index.ts";

import { HostLinks, NO_LINK, failedListing, relistFor } from "./host-links.ts";
import { THIS_COMPUTER } from "./host-nodes.ts";
import { messageOf } from "./hosts-store.ts";
import { PickController } from "./project-pick-controller.ts";
import {
  type Answer,
  NOT_CONNECTED,
  type PickEvent,
  type PickState,
  type Token,
  canSave,
  rowsOf,
  shownOf,
  initialPick,
  pathKey,
} from "./project-pick.ts";
import type { ProjectsStore } from "./projects-store.ts";
import {
  type FieldWords,
  checkWords,
  displayName,
  examplePath,
  familyOfText,
  parentOf,
  projectNameFrom,
  skippedLinksWords,
} from "./project-dialog.ts";
import { hostKey } from "./tree-state.ts";

export type ProjectDialogMode =
  | { readonly kind: "add"; readonly host: string | null }
  | { readonly kind: "rename"; readonly project: ProjectView }
  | { readonly kind: "path"; readonly project: ProjectView; readonly onPathConfirmed?: () => void };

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

/** What the path field says when nothing is typed. */
const EMPTY_ANSWER: Answer = { view: { kind: "invalid", reason: "empty", message: "" } };

/** Errors the backend gave on submit, for the edit they were about. */
interface Errors {
  readonly at: number;
  readonly path?: string;
  readonly name?: string;
  readonly form?: string;
}
const NO_ERRORS: Errors = { at: -1 };

/** A row's note from its parts: the project that uses it, and the mode-bit hint. */
function noteOf(project: string | undefined, hint: string | null): string | undefined {
  if (project && hint) return `${project}, ${hint}`;
  return project ?? hint ?? undefined;
}

/** The question an attempt to log in to `host` has open. */
interface Asking {
  readonly attempt: number;
  readonly host: string;
  readonly prompt: PromptKind;
  readonly answer: (answer: AnswerSpec) => void;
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
  // The path, its verdict and every way of changing them: see project-pick.ts.
  const [controller] = useState(
    () =>
      new PickController(
        store,
        changing?.id,
        initialPick(mode.kind === "path" ? mode.project.host : mode.host, changing?.path ?? ""),
        (host) =>
          shell.hosts.getSnapshot().view.hosts.find((h) => h.id === host)?.protocol !== "telnet",
        bare,
      ),
  );
  useEffect(() => {
    controller.start();
    return () => controller.stop();
  }, [controller]);
  const pick = useSyncExternalStore(controller.subscribe, controller.snapshot);
  const { host, text } = pick;
  const [typedName, setTypedName] = useState<string>();
  const [listed, setListed] = useState<FamilyView>();
  const [pending, setPending] = useState(false);
  const [errorsAt, setErrors] = useState<Errors>(NO_ERRORS);
  const errors = errorsAt.at === pick.edit ? errorsAt : NO_ERRORS;
  const formId = useId();
  const hostLabelId = useId();
  // Every Reconnect is an attempt: a number from one counter, the host it
  // logs in to, and the question it has open. A question belongs to its
  // attempt, so a login that ends takes only its own question away, and the
  // dialog shows the question of the host it is on. Switching hosts leaves
  // another host's attempt running (its question waits, parked, until that
  // host is selected again); a newer attempt on the same host replaces the
  // older one, which is declined.
  const [links] = useState(() => new HostLinks());
  const [asking, setAsking] = useState<readonly Asking[]>([]);
  const prompt = asking.find((open) => open.host === host);
  // Open questions of every attempt, to decline them all when the dialog closes.
  const openAnswers = useRef(new Map<number, (answer: AnswerSpec) => void>());
  useEffect(
    () => () => {
      for (const respond of openAnswers.current.values()) respond({ kind: "cancel" });
    },
    [],
  );

  const saved = hosts.find((h) => h.id === host);
  const hostLabel = host === null ? THIS_COMPUTER : (saved?.label ?? host);
  const telnet = saved?.protocol === "telnet";
  const family: FamilyView =
    listed ??
    (host === null ? (shell.localOs === "Windows" ? "windows" : "posix") : familyOfText(text));
  // Unsaved input comes from the user's edits and selections, never from an answer.
  const touched = pick.dirty;

  // Nothing typed, or the check for this edit still out: no answer yet.
  const fieldShows = shownOf(pick);
  const answer: Answer | undefined = text.trim()
    ? fieldShows === "checking"
      ? undefined
      : fieldShows
    : EMPTY_ANSWER;
  const words: FieldWords | undefined =
    answer === undefined
      ? undefined
      : "failed" in answer
        ? { kind: "error", error: answer.failed }
        : checkWords(answer.view, hostLabel, family);
  const current = words && { words };
  // I1: only a verdict ok for this edit, with no denial and no pending check.
  const okPath =
    canSave(pick) && pick.verdict && "view" in pick.verdict && pick.verdict.view.kind === "ok"
      ? pick.verdict.view.path
      : undefined;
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
  // I4: a host known to be disconnected, maybe after its folders were listed:
  // the browser offers Reconnect.
  const disconnected = pick.dropped
    ? pick.verdict &&
      "view" in pick.verdict &&
      pick.verdict.view.kind === "problem" &&
      pick.verdict.view.problem.kind === "unreachable"
      ? pick.verdict.view.problem.message
      : NOT_CONNECTED
    : undefined;

  const reason = telnet
    ? TELNET_NO_FOLDERS
    : !text.trim()
      ? "Enter a folder path"
      : !current
        ? "Checking the folder"
        : current.words.kind !== "ok"
          ? current.words.error
          : mode.kind === "path" &&
              !mode.onPathConfirmed &&
              okPath !== undefined &&
              pathKey(okPath) === pathKey(mode.project.path)
            ? "Choose another folder"
            : undefined;

  // Logs in to `to` with its questions shown here; a browse never asks. The
  // outcome is the host's (`links`): whichever browser is mounted for `to`
  // reads it, so this does not depend on the one that asked.
  const connect = async (to: string): Promise<void> => {
    const { id: attempt, replaced } = links.begin(to);
    // The attempt this one replaces is declined, and its login ends.
    if (replaced !== undefined) openAnswers.current.get(replaced)?.({ kind: "cancel" });
    const mine = () => links.isCurrent(to, attempt);
    try {
      await store.connect(
        to,
        (question, withdrawn) =>
          new Promise<AnswerSpec>((resolve) => {
            if (!mine()) {
              resolve({ kind: "cancel" });
              return;
            }
            const respond = (reply: AnswerSpec) => {
              openAnswers.current.delete(attempt);
              setAsking((list) => list.filter((open) => open.attempt !== attempt));
              resolve(reply);
            };
            openAnswers.current.set(attempt, respond);
            withdrawn?.addEventListener("abort", () => respond({ kind: "cancel" }), {
              once: true,
            });
            setAsking((list) => [
              ...list.filter((open) => open.attempt !== attempt),
              { attempt, host: to, prompt: question, answer: respond },
            ]);
          }),
      );
      // A login that finished after a newer attempt says nothing. Otherwise
      // the host's epoch moves, and a browser listing under an older one lists
      // again; the field is told only when the dialog is still on this host.
      if (links.succeed(to, attempt) && controller.snapshot().host === to) {
        controller.dispatch({ kind: "host", change: { kind: "reconnected" } });
      }
    } catch (failure) {
      links.fail(to, attempt, bare(failure));
    } finally {
      openAnswers.current.delete(attempt);
      setAsking((list) => list.filter((open) => open.attempt !== attempt));
    }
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
        if (pathKey(okPath) !== pathKey(changing.path)) await store.setPath(changing.id, okPath);
        if (mode.kind === "path" && mode.onPathConfirmed) {
          mode.onPathConfirmed();
          return;
        }
      } else {
        const trimmed = name.trim();
        const { added } = await store.add({ host, path: okPath, name: trimmed || null });
        shell.selectProject(added);
        shell.tree.setOpen(hostKey(host), true);
      }
      onClose();
    } catch (failure) {
      const field = errorField(failure);
      setErrors({ at: pick.edit, [field ?? "form"]: bare(failure) });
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
      <div className="relative">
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
                  controller.dispatch({
                    kind: "host",
                    change: { kind: "changed", host: value === LOCAL ? null : value },
                  });
                  setListed(undefined);
                  setTypedName(undefined);
                  setErrors(NO_ERRORS);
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
              pick={pick}
              dispatch={controller.dispatch}
              register={controller.onList}
              links={links}
              connect={host === null ? null : connect}
              offline={disconnected}
              onListed={(view) => setListed(view.family)}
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
                onChange={(e) => {
                  controller.dispatch({ kind: "edit", text: e.target.value });
                }}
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
                    setErrors(NO_ERRORS);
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
        {/* Outside the form: the prompt has a form of its own. */}
        {prompt && (
          <PromptDialog key={prompt.attempt} prompt={prompt.prompt} onAnswer={prompt.answer} />
        )}
      </div>
    </Dialog>
  );
}

type Listing =
  | {
      readonly kind: "loading";
      readonly view?: BrowseView;
      /** The host epoch the rows of `view` were listed under. */
      readonly epoch?: number;
      readonly at: string | null;
    }
  | {
      readonly kind: "ready";
      readonly view: BrowseView;
      /** The host epoch the rows were listed under. */
      readonly epoch: number;
      readonly note?: string;
    }
  | {
      readonly kind: "offline";
      readonly at: string | null;
      readonly message: string;
    }
  | { readonly kind: "failed"; readonly at: string | null; readonly message: string };

/**
 * The folders of one opened folder, as a listbox. Up and Down move, Home
 * and End jump, a click or Space picks a folder, a double click or Enter
 * opens it, Backspace goes up. One listing is asked at a time; only the
 * last one asked lands. A listing that lands after the path was typed in
 * does not replace it.
 */
function FolderBrowser({
  store,
  host,
  hostLabel,
  start,
  selected,
  pick,
  dispatch,
  register,
  links,
  connect,
  offline,
  onListed,
}: {
  store: ProjectsStore;
  host: string | null;
  hostLabel: string;
  /** The project's own path for Change path (its parent opens); `null` for the host's home. */
  start: string | null;
  selected: string;
  /** The path state: refused rows, the last refusal. Changed only by `dispatch`. */
  pick: PickState;
  /** Every way of changing the path is an event; see project-pick.ts. */
  dispatch: (event: PickEvent) => void;
  /** Gives the controller the way to list the folder of a navigation. */
  register: (handler: (token: Token) => void) => void;
  /** The connection record of each host: its epoch, attempt and last failure. */
  links: HostLinks;
  /** Logs in to the saved host, asking what it needs; `null` on This computer. */
  connect: ((host: string) => Promise<void>) | null;
  /** Why the path check found the host disconnected, after the folders were listed. */
  offline: string | undefined;
  onListed: (view: BrowseView) => void;
}) {
  const [listing, setListing] = useState<Listing>({ kind: "loading", at: null });
  const [active, setActive] = useState(0);
  const list = useRef<HTMLDivElement>(null);
  const asked = useRef(0);
  const link = useSyncExternalStore(links.subscribe, () =>
    host === null ? NO_LINK : links.link(host),
  );
  // The epoch this browser's listing was asked under.
  const listedUnder = useRef(link.epoch);
  const held = listing.kind === "ready" || listing.kind === "loading" ? listing.view : undefined;
  // Rows count as current only when they were listed under the host's current
  // epoch (M4): after a login they are the answer of a connection that is gone.
  const view =
    held !== undefined &&
    listing.kind !== "offline" &&
    listing.kind !== "failed" &&
    listing.epoch === link.epoch
      ? held
      : undefined;

  const focusRow = (index: number) => {
    list.current?.querySelector<HTMLElement>(`[data-row="${index}"]`)?.focus();
  };

  const inList = () => list.current?.contains(document.activeElement) ?? false;

  // `token`: the listing of a navigation, whose outcome is an event.
  // `refresh`: the same folder asked again after the host's login moved on;
  // the rows of the earlier epoch are dropped, and a failure is the answer.
  const go = (path: string | null, token?: Token, refresh = false) => {
    setListing({
      kind: "loading",
      at: path,
      ...(view && !refresh && { view, epoch: link.epoch }),
    });
    load(path, false, token, refresh);
  };

  function load(path: string | null, fallback: boolean, token?: Token, refresh = false): void {
    const under = listedUnder.current;
    const ask = ++asked.current;
    // Focus follows the listing only while it stays in the list: a user who
    // moved to the path field and types there keeps the caret.
    const refocus = inList();
    store.browse(host, path).then(
      (next) => {
        if (ask !== asked.current) return;
        setListing({ kind: "ready", view: next, epoch: under });
        setActive(0);
        onListed(next);
        if (token) dispatch({ kind: "reply", token, result: { listing: "listed" } });
        if (refocus && inList()) {
          requestAnimationFrame(() => {
            // The row that held focus may be gone with the old rows.
            if (inList() || document.activeElement === document.body) focusRow(0);
          });
        }
      },
      (failure: unknown) => {
        if (ask !== asked.current) return;
        const message = bare(failure);
        const code = failure instanceof SessionCommandError ? failure.code : undefined;
        const outcome = failedListing({
          unavailable: code === "unavailable" && host !== null,
          timedOut: code === "timed_out",
          fallback,
          refresh,
          keepable: view !== undefined && path !== null,
        });
        if (outcome === "offline") {
          setListing({ kind: "offline", at: path, message });
          if (token) dispatch({ kind: "reply", token, result: { listing: "offline", message } });
        } else if (outcome === "parent") {
          load(null, false);
        } else if (outcome === "keep" && view) {
          // The folder refused to open: the rows of this epoch keep showing,
          // and the denial is an event, so it reaches the row and the field alike.
          setListing({ kind: "ready", view, epoch: under });
          if (token) dispatch({ kind: "reply", token, result: { listing: "denied", message } });
        } else {
          // Slow, a refused refresh or nothing to keep: the failure panel,
          // with the server's reason and Try again.
          setListing({ kind: "failed", at: path, message });
          if (token) dispatch({ kind: "reply", token, result: { listing: "failed" } });
        }
      },
    );
  }

  // Change path opens the folder that holds the project's folder, or the
  // host's home when that one is gone. The browser is keyed by host, so this
  // runs once per host.
  const openFirst = useEffectEvent(() => {
    const first = start ? parentOf(start, familyOfText(start)) : null;
    load(first, first !== null);
  });
  const listFor = useEffectEvent((token: Token) => go(token.path, token));
  useEffect(() => {
    register(listFor);
    openFirst();
    return () => {
      asked.current += 1;
    };
  }, [register]);

  // The host's login moved on since this browser listed: it lists again, from
  // the folder it showed. A browser mounted later starts from the epoch it
  // finds, so it never lists under an older one.
  const relist = useEffectEvent(() => {
    const at = held !== undefined ? held.path : listing.kind === "ready" ? null : listing.at;
    go(at, undefined, true);
  });
  useEffect(() => {
    const { epoch } = link;
    if (!relistFor(listedUnder.current, epoch)) return;
    listedUnder.current = epoch;
    relist();
  }, [link, listedUnder]);
  const connecting = link.attempt !== undefined;

  // Logs in with the questions shown. Browsing alone never asks, so a host
  // that needs a password stays offline until this. The result is the host's:
  // a success moves its epoch, and the effect above lists again, in this
  // browser or in the one mounted by then.
  const reconnect = () => {
    if (host === null || connect === null) return;
    void connect(host);
  };

  // A host confirmed disconnected, by any source, replaces whatever the
  // listing state is (ready, loading, timed out, failed) with Reconnect:
  // see project-browser.ts.
  const shown: Listing =
    offline !== undefined && listing.kind !== "offline"
      ? {
          kind: "offline",
          at: held !== undefined ? held.path : listing.kind === "ready" ? null : listing.at,
          message: offline,
        }
      : listing;
  if (shown.kind === "offline") {
    return (
      <div className="flex items-center gap-2 rounded-lg border border-line bg-surface-2 p-3 text-muted">
        <Offline className="shrink-0" />
        <p role="alert" className="flex-1">
          {connecting
            ? `Connecting to ${hostLabel}…`
            : `Cannot browse folders on ${hostLabel}: ${link.failure ?? shown.message}`}
        </p>
        <Button size="sm" busy={connecting} onClick={reconnect}>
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
        <Button size="sm" onClick={() => go(listing.at)}>
          Try again
        </Button>
      </div>
    );
  }

  const folders = view?.folders ?? [];
  // The rows the reducer refused, This folder and the children alike, from
  // the one function the model of the reducer is checked against.
  const refused =
    view && pick.denied.size > 0
      ? rowsOf(pick, [view.path, ...folders.map((folder) => folder.path ?? "")]).filter(
          (row) => row.disabled,
        )
      : [];
  const reasonAt = (path: string): string | null =>
    refused.find((row) => row.path === path)?.reason ?? null;
  const deniedOf = (folder: FolderView): string | null => {
    if (folder.denied !== null) return folder.denied;
    if (folder.path === null) return "This name cannot be opened from here";
    return reasonAt(folder.path);
  };
  // Two names the host wrote apart can read the same once decoded.
  const keys = uniqueKeys(folders.map((folder) => folder.name));
  const count = folders.length + (view ? 1 : 0);

  // Every way a folder becomes the selected path (click, Space, This folder,
  // Enter, a double click, Backspace, Up, a breadcrumb) is one event. The
  // controller asks the backend, applies the answer to the row and the field
  // under the rules of project-pick.ts, and for a navigation asks this
  // browser to list the folder, selecting it only if the listing lands.
  const select = (path: string, open = false) =>
    dispatch({ kind: open ? "navigate" : "pick", path });

  // The path a row picks or opens, or null for a denied row.
  const usableAt = (index: number): string | null => {
    if (!view) return null;
    if (index === 0) return reasonAt(view.path) === null ? view.path : null;
    const folder = folders[index - 1];
    return folder && deniedOf(folder) === null ? folder.path : null;
  };
  // The rows take no handlers of their own: the listbox handles each event
  // for the row it came from (rowOf), so a keystroke re-renders only the
  // rows whose state changed, not all 5 001.
  const onClick = (event: MouseEvent<HTMLDivElement>) => {
    const index = rowOf(event);
    if (index === null) return;
    const path = usableAt(index);
    if (path === null) return;
    if (index > 0 && event.target instanceof Element && event.target.closest("[data-open]")) {
      select(path, true);
    } else select(path);
  };
  const onDoubleClick = (event: MouseEvent<HTMLDivElement>) => {
    const index = rowOf(event);
    const path = index === null || index === 0 ? null : usableAt(index);
    if (path !== null) select(path, true);
  };
  const onFocus = (event: FocusEvent<HTMLDivElement>) => {
    const index = rowOf(event);
    if (index !== null) setActive(index);
  };

  const onKeyDown = (event: KeyboardEvent<HTMLDivElement>) => {
    if (!view || event.altKey || event.ctrlKey || event.metaKey) return;
    const move = (to: number) => {
      event.preventDefault();
      const next = Math.max(0, Math.min(count - 1, to));
      setActive(next);
      focusRow(next);
    };
    const usable = active > 0 ? usableAt(active) : null;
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
        if (active === 0) {
          const here = usableAt(0);
          if (here) select(here);
        } else if (usable) select(usable);
        return;
      case "Enter":
        event.preventDefault();
        if (active === 0) {
          const here = usableAt(0);
          if (here) select(here);
        } else if (usable) select(usable, true);
        return;
      case "Backspace":
        event.preventDefault();
        if (view.parent !== null) select(view.parent, true);
        return;
    }
  };

  const loading = listing.kind === "loading";
  const note =
    listing.kind !== "ready"
      ? undefined
      : pick.refusal
        ? `Cannot open ${displayName(pick.refusal.path)}: ${pick.refusal.message}`
        : listing.note;
  return (
    <div className="overflow-hidden rounded-lg border border-line bg-surface-2">
      <div className="flex h-[34px] items-center gap-1 border-b border-line px-1.5">
        <IconButton
          size="sm"
          label="Up one folder"
          icon={<ArrowUp />}
          disabled={!view || view.parent === null}
          {...(view?.parent === null && { reason: "This is the top folder" })}
          onClick={() => view?.parent && select(view.parent, true)}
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
                onClick={() => select(crumb.path, true)}
              >
                {displayName(crumb.name)}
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
        aria-label={view ? `Folders in ${displayName(view.path)}` : "Folders"}
        aria-busy={loading || undefined}
        className="h-[220px] overflow-y-auto p-1 outline-none"
        onClick={onClick}
        onDoubleClick={onDoubleClick}
        onFocus={onFocus}
        onKeyDown={onKeyDown}
      >
        {view && (
          <Row
            index={0}
            active={active === 0}
            selected={pathKey(selected) === pathKey(view.path)}
            denied={reasonAt(view.path)}
            name="This folder"
            note={
              reasonAt(view.path) ??
              (view.project
                ? `${displayName(view.path)} (Project ${displayName(view.project.name)})`
                : displayName(view.path))
            }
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
              selected={path !== null && pathKey(selected) === pathKey(path)}
              denied={denied}
              hint={folder.likelyDenied}
              name={displayName(folder.name)}
              note={
                denied ??
                noteOf(
                  folder.project ? `Project ${displayName(folder.project.name)}` : undefined,
                  folder.likelyDenied,
                )
              }
              opens={path !== null}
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
        {view && view.linksSkipped > 0 && <p>{skippedLinksWords(view.linksSkipped)}</p>}
        {note && (
          <p role="alert" className="text-error">
            {note}
          </p>
        )}
      </div>
    </div>
  );
}

/** The index of the row an event came from, or `null` outside the rows. */
function rowOf(event: SyntheticEvent): number | null {
  const row = event.target instanceof Element ? event.target.closest("[data-row]") : null;
  return row ? Number(row.getAttribute("data-row")) : null;
}

/** One option of the folder list. Props are plain values, so a row
 * re-renders only when its own state changes. */
const Row = memo(function Row({
  index,
  active,
  selected,
  denied = null,
  hint = null,
  name,
  note,
  opens = false,
}: {
  index: number;
  active: boolean;
  selected: boolean;
  denied?: string | null;
  /** The mode bits hint at no access: only a hint, so the row stays usable. */
  hint?: string | null;
  name: string;
  note?: string | undefined;
  opens?: boolean;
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
      data-hint={hint !== null || undefined}
      aria-describedby={note ? noteId : undefined}
      className={cx(
        "flex h-[30px] cursor-default items-center gap-2 rounded pr-1.5 pl-2 text-[13px] outline-none hover:bg-hover focus-visible:shadow-[inset_0_0_0_1px_var(--color-muted)]",
        selected ? "bg-select text-foreground" : "text-text-2",
        denied !== null && "text-faint",
      )}
    >
      <span className="shrink-0 text-muted">{denied === null ? <Folder /> : <Locked />}</span>
      <span className="min-w-0 flex-1 truncate whitespace-pre">{name}</span>
      {note && (
        <small id={noteId} className="max-w-[50%] shrink-0 truncate text-xs text-faint">
          {note}
        </small>
      )}
      {opens && (
        // For the pointer only: Enter opens the row from the keyboard.
        <span
          aria-hidden="true"
          data-open=""
          data-tip={`Open ${name}`}
          className="grid size-[22px] shrink-0 place-items-center rounded text-faint hover:bg-hover hover:text-foreground"
        >
          <ChevronRight className="size-3" />
        </span>
      )}
    </div>
  );
});
