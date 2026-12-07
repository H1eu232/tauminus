// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

// Add host, steps 1 and 2 (spec 4.4): Connection, where Quick connect fills
// the form, and Verify identity, where the user compares the host's key
// before anything signs in. A try opens one connection and closes it
// (host_test); the host is saved only by Save host or after a try that
// signed in. A try that signed in goes on to steps 3 to 5, Preflight,
// Choose environment and Ready (AddHostEnvironment.tsx).

import {
  type FormEvent,
  type KeyboardEvent,
  type ReactNode,
  useEffect,
  useId,
  useMemo,
  useRef,
  useState,
} from "react";

import type { AppShell } from "@/app/shell.ts";
import { Button } from "@/design/Button.tsx";
import { cx } from "@/design/cx.ts";
import { Dialog } from "@/design/Dialog.tsx";
import { Field, TextInput, Textarea } from "@/design/Field.tsx";
import { Check, ChevronDown, ChevronRight, Warning, WarningCircle } from "@/design/icons.tsx";
import { Select, type SelectOption } from "@/design/Select.tsx";
import { PromptDialog } from "@/features/ssh/PromptDialog.tsx";
import type {
  AnswerSpec,
  HostInput,
  HostLoginView,
  HostTestView,
  HostView,
  IdentityView,
  KeyReplacementSpec,
  PromptHandler,
  PromptKind,
} from "@/ipc/index.ts";

import {
  ADD_HOST_MODES,
  ADVANCED_FIELDS,
  AUTH_METHODS,
  type AddHostMode,
  type Failure,
  type FieldErrors,
  type FormField,
  type HostForm,
  KEY_FILE,
  LIMIT_SETTINGS,
  STEPS,
  STEP_LABEL,
  type Step,
  applyQuick,
  authMethod,
  emptyForm,
  failureOf,
  identitiesFor,
  importedCommand,
  limitsOf,
  otherIdentities,
  triedIdentity,
  savedMessage,
  type SignsAs,
  keyFirst,
  agentOrKeyFile,
  inheritedPassword,
  savedForm,
  signsAs,
  toInput,
  validate,
  withAuth,
  withChoice,
  withIdentity,
  withIdentityUser,
} from "./add-host.ts";
import { leftMessage } from "./add-host-environment.ts";
import { type AddedHost, useEnvironmentSteps } from "./AddHostEnvironment.tsx";
import { useFileOrCloudImport } from "./FileOrCloudImport.tsx";
import { messageOf } from "./hosts-store.ts";
import { useSshConfigImport } from "./SshConfigImport.tsx";

const CANCEL: AnswerSpec = { kind: "cancel" };
/** A wrong field inside Advanced shows only with Advanced open. */
const insideAdvanced = (found: FieldErrors) => ADVANCED_FIELDS.some((field) => found[field]);
/** How long the form rests before who it signs in as is read again. */
const LOGIN_DELAY_MS = 150;

type Changed = Extract<HostTestView, { kind: "hostKeyChanged" }>;
type NewKey = Extract<PromptKind, { kind: "unknownHostKey" }>;

/** The backend's answer to who the form signs in as, and the form it read. */
interface LoginLookup {
  readonly draft: HostInput;
  readonly login: HostLoginView | undefined;
}

/** What Verify identity shows: a first key to trust, or a changed one. */
type Verify =
  | { kind: "new"; prompt: NewKey; answer: (answer: AnswerSpec) => void }
  | { kind: "changed"; view: Changed };

interface Asking {
  prompt: PromptKind;
  answer: (answer: AnswerSpec) => void;
}

export interface AddHostDialogProps {
  shell: AppShell;
  /** Vault identities; empty while the vault is locked. */
  identities: readonly IdentityView[];
  /**
   * A saved host to check, as an imported one, instead of a new host: its
   * fields start filled, and an imported ProxyCommand shows read-only.
   */
  host?: HostView;
  /**
   * Connects the saved host as the dialog opens, for its Verify identity
   * step: a changed host key shows the saved and presented keys to compare,
   * and is replaced only on the person's decision.
   */
  verifyNow?: boolean;
  /** The host connected and was saved: a changed key the person accepted is in place. */
  onVerified?: () => void;
  /** Return to the picker with the new saved host selected. */
  onSaved?: (id: string) => void;
  inHostTools?: boolean;
  /** The mode a new host's dialog opens in; Create connection when absent. */
  mode?: AddHostMode;
  onClose: () => void;
}

export function AddHostDialog({
  shell,
  identities,
  host,
  verifyNow = false,
  onVerified,
  mode: opening = "create",
  onClose,
  onSaved,
  inHostTools = false,
}: AddHostDialogProps) {
  // A saved host is only checked: the import modes are for new hosts.
  const [mode, setMode] = useState<AddHostMode>(host ? "create" : opening);
  // A saved host's form as it opened: a save writes only what changed from it.
  const [saved] = useState(() => (host ? savedForm(host, identities) : undefined));
  // A new host's empty User name takes the chosen identity's user, which
  // signs in anyway. A saved host shows its own, or none when it inherits.
  const [form, setForm] = useState<HostForm>(
    () => saved?.shown ?? withIdentityUser(emptyForm(identities), identities),
  );
  const draft = useMemo(() => toInput(form, saved), [form, saved]);
  // Who the form signs in as, read from the backend a moment after each
  // change: an identity a group or the Connections settings give applies too.
  // Kept with the form it was read for: until the form as it shows has its
  // answer, what an empty identity inherits is not known.
  const [lookup, setLookup] = useState<LoginLookup>();
  const login = lookup?.login;
  const loginKnown = lookup?.draft === draft && login !== undefined;
  useEffect(() => {
    let current = true;
    const timer = setTimeout(() => {
      shell.hosts.login(draft).then(
        (read) => current && setLookup({ draft, login: read }),
        // A form the backend cannot read yet says nothing of its login.
        () => current && setLookup({ draft, login: undefined }),
      );
    }, LOGIN_DELAY_MS);
    return () => {
      current = false;
      clearTimeout(timer);
    };
  }, [shell, draft]);
  const [initial] = useState(form);
  const [touched, setTouched] = useState<ReadonlySet<FormField>>(new Set());
  const [submitted, setSubmitted] = useState(false);
  const [step, setStep] = useState<Extract<Step, "connection" | "verify">>("connection");
  const [verify, setVerify] = useState<Verify>();
  const [failure, setFailure] = useState<Failure>();
  const [busy, setBusy] = useState<string>();
  // A replacement try may write the new key from the moment it is sent until
  // it ends: nothing closes the dialog in that time, as a closed dialog
  // cannot take the write back.
  const [replacing, setReplacing] = useState(false);
  // What `close` reads: a Discard question opened before the try was sent
  // keeps the callback of its own render, which must still find it sent.
  const sent = useRef(false);
  const sending = (now: boolean) => {
    sent.current = now;
    setReplacing(now);
  };
  const [asking, setAsking] = useState<Asking>();
  // The host a try signed in to and saved: steps 3 to 5 run for it, and a
  // later try or save writes to it rather than adding the host again.
  const [savedId, setSavedId] = useState<string>();
  const [added, setAdded] = useState<AddedHost>();
  const hostInput = useMemo(
    () => (savedId === undefined ? draft : { ...draft, id: savedId }),
    [draft, savedId],
  );
  const environment = useEnvironmentSteps({
    shell,
    host: added,
    onBack: () => {
      setAdded(undefined);
      setFailure(undefined);
      setStep("connection");
    },
    onDone: () => (added && onSaved ? onSaved(added.id) : onClose()),
  });
  const [advanced, setAdvanced] = useState(
    () => form.jump !== "" || form.options !== "" || importedCommand(host) !== undefined,
  );
  const formId = useId();
  const tabsId = useId();

  // The dialog focuses [data-autofocus] as it opens; each view after that
  // does the same as it shows, so Cancel takes a stray Enter on a changed key.
  const content = useRef<HTMLDivElement>(null);
  const showing = environment?.step ?? verify?.kind ?? step;
  const lastShowing = useRef(showing);
  useEffect(() => {
    if (lastShowing.current === showing) return;
    lastShowing.current = showing;
    const main = content.current?.closest(".tm-dialog-main") ?? content.current;
    main?.querySelector<HTMLElement>("[data-autofocus]")?.focus();
  }, [showing]);

  // Each try or save has a number, taken before the login is read: one that
  // is not the latest, or goes on after the dialog closed, starts nothing and
  // changes nothing. The open question is answered `cancel` when the dialog
  // goes, so the backend stops signing in.
  const attempt = useRef(0);
  const open = useRef<(answer: AnswerSpec) => void>(undefined);
  useEffect(
    () => () => {
      attempt.current += 1;
      open.current?.(CANCEL);
    },
    [],
  );
  /**
   * Closes the dialog, and with it any try or save not under way yet. Never
   * once a key replacement was sent: it may write the key until it ends.
   */
  const close = () => {
    if (sent.current) return;
    attempt.current += 1;
    open.current?.(CANCEL);
    // Saved already: the toast says so, and where its check goes on.
    if (added) {
      shell.toast(leftMessage(added.label, environment?.step === "ready" && !environment.failed));
    }
    onClose();
  };
  // The one way out of a dirty dialog. An import mode leaves through it, by
  // its Cancel or Done or once an import saved, so a draft in Create
  // connection, out of sight, asks Keep editing or Discard first. Create
  // connection's own Cancel, under the draft, discards it, as any Cancel.
  const leave = useRef<((then: () => void) => void) | null>(null);
  const exit = () => (leave.current ? leave.current(close) : close());
  const sshConfig = useSshConfigImport({ shell, onClose: exit, onImported: exit });
  const fileOrCloud = useFileOrCloudImport({ shell, onClose: exit, onImported: exit });

  const errors = validate(form, identities, { saved, login });
  const shown = (field: FormField) => (submitted || touched.has(field) ? errors[field] : undefined);
  const touch = (field: FormField) => () =>
    setTouched((seen) => (seen.has(field) ? seen : new Set(seen).add(field)));
  const set = (patch: Partial<HostForm>) => setForm((f) => ({ ...f, ...patch }));
  /** `user@host:port` as the host signs in: the identity's user first (ADR 0007). */
  const targetOf = (read: HostLoginView | undefined) => {
    const user = signsAs(draft, identities, read)?.user ?? (form.user.trim() || read?.user || "");
    return `${user}@${form.host.trim()}:${form.port.trim() || String(read?.port ?? "")}`;
  };
  const target = targetOf(login);

  /**
   * Checks every field, then who the form signs in as, read again now: an
   * identity's user that differs stops the try or save at User name. The
   * form stays read-only from here until the try or save ends. The login
   * read, or undefined when the form may not go on.
   */
  const ready = async (): Promise<{ login: HostLoginView | undefined } | undefined> => {
    setSubmitted(true);
    setFailure(undefined);
    if (insideAdvanced(errors)) setAdvanced(true);
    if (Object.keys(errors).length > 0) return undefined;
    setBusy("Checking who signs in…");
    const read = await shell.hosts.login(draft).catch(() => undefined);
    setLookup({ draft, login: read });
    const found = validate(form, identities, { saved, login: read });
    if (Object.keys(found).length > 0) {
      if (insideAdvanced(found)) setAdvanced(true);
      setBusy(undefined);
      return undefined;
    }
    return { login: read };
  };

  const ask =
    (mine: number): PromptHandler =>
    (prompt, withdrawn) =>
      new Promise<AnswerSpec>((resolve) => {
        if (mine !== attempt.current) {
          resolve(CANCEL);
          return;
        }
        const respond = (answer: AnswerSpec) => {
          if (open.current === respond) open.current = undefined;
          setAsking((current) => (current?.answer === respond ? undefined : current));
          resolve(answer);
        };
        open.current = respond;
        withdrawn?.addEventListener("abort", () => respond(CANCEL), { once: true });
        if (prompt.kind === "unknownHostKey") {
          setBusy(undefined);
          setVerify({ kind: "new", prompt, answer: respond });
          setStep("verify");
        } else {
          setAsking({ prompt, answer: respond });
        }
      });

  /**
   * Saves `input`, then the limits Advanced set for it, and closes; with
   * `checkAs`, the target a try signed in to, it goes on to Preflight
   * instead. A save under way when the dialog closed still finishes, and
   * says so.
   */
  const save = async (
    input: HostInput,
    mine: number,
    connected: boolean,
    checkAs?: string,
  ): Promise<void> => {
    const id = await shell.hosts.saveHost(input);
    const continuing = checkAs !== undefined && id !== undefined && mine === attempt.current;
    const name = input.label;
    const limits = limitsOf(form);
    const client = shell.settings.client;
    try {
      if (id && limits && client) {
        for (const key of ["timeout", "keepalive"] as const) {
          const value = limits[key];
          // oxlint-disable-next-line no-await-in-loop -- two writes, one after the other
          if (value !== null) await client.override(id, LIMIT_SETTINGS[key], value);
        }
      }
      if (!continuing) shell.toast(savedMessage(name));
    } catch (error) {
      // The host is saved: saying so keeps Save host from adding it twice.
      shell.toast(
        `Saved ${name}, but its keepalive and timeout could not be set: ${messageOf(error)}`,
      );
    }
    // A try connected with this host: a changed key the person accepted is
    // in place, and the caller may reconnect the host's own link.
    if (connected) onVerified?.();
    if (continuing && id !== undefined && mine === attempt.current) {
      setSavedId(id);
      setVerify(undefined);
      setAdded({ id, label: name, target: checkAs });
      return;
    }
    if (mine === attempt.current) {
      if (onSaved && id) onSaved(id);
      else onClose();
    }
  };

  /** {@link save}, or back on Connection saying why the save failed. */
  const persist = async (
    input: HostInput,
    mine: number,
    connected: boolean,
    checkAs?: string,
  ): Promise<void> => {
    setBusy(`Saving ${input.label}…`);
    try {
      await save(input, mine, connected, checkAs);
    } catch (error) {
      if (mine !== attempt.current) return;
      setBusy(undefined);
      setVerify(undefined);
      setStep("connection");
      setFailure({ kind: "other", title: "Could not save the host", message: messageOf(error) });
    }
  };

  const connect = async (replace: KeyReplacementSpec | null = null): Promise<void> => {
    if (busy !== undefined) return;
    const mine = ++attempt.current;
    const checked = await ready();
    if (!checked || mine !== attempt.current) return;
    setBusy(`Connecting to ${targetOf(checked.login)}…`);
    sending(replace !== null);
    try {
      const result = await shell.hosts
        .test(hostInput, limitsOf(form), replace, ask(mine))
        .finally(() => sending(false));
      if (mine !== attempt.current) return;
      if (result.kind === "hostKeyChanged") {
        setVerify({ kind: "changed", view: result });
        setStep("verify");
        return;
      }
      // The form was read-only throughout, so what was tried is what it shows.
      // With preflight in this build, the host goes on to its environment.
      await persist(hostInput, mine, true, shell.preflight ? targetOf(checked.login) : undefined);
    } catch (error) {
      if (mine !== attempt.current) return;
      // Offline, a refused credential or a cancel: back on Connection with
      // every entry kept (4.4-R5, 4.4-R6).
      setVerify(undefined);
      setStep("connection");
      setFailure(failureOf(error));
    } finally {
      if (mine === attempt.current) {
        setBusy(undefined);
        setAsking(undefined);
      }
    }
  };

  // Verify identity from a host's review: the try starts as the dialog
  // opens. A try left behind by a remount is not the latest, and stops.
  const verifyOnOpen = useRef(verifyNow);
  useEffect(() => {
    if (verifyOnOpen.current) void connect();
    // oxlint-disable-next-line react-hooks-js/exhaustive-deps, react/exhaustive-effect-dependencies -- once, as it opens
  }, []);

  const saveOnly = async (): Promise<void> => {
    if (busy !== undefined) return;
    const mine = ++attempt.current;
    if (!(await ready()) || mine !== attempt.current) return;
    await persist(hostInput, mine, false);
  };

  const back = () => {
    if (verify?.kind === "new") {
      // The try ends as cancelled and comes back to Connection.
      verify.answer(CANCEL);
      return;
    }
    // Back is disabled while a replacement runs. Should one not have taken
    // its number yet, it is no longer the latest, so it starts nothing.
    attempt.current += 1;
    setVerify(undefined);
    setStep("connection");
  };

  const submit = (event: FormEvent) => {
    event.preventDefault();
    void connect();
  };

  let body: ReactNode;
  let footer: ReactNode;
  if (environment) {
    body = environment.body;
    footer = environment.footer;
  } else if (step === "verify" && verify?.kind === "new") {
    body = <FirstKey prompt={verify.prompt} />;
    footer = (
      <>
        <Button onClick={back}>Back</Button>
        <Button
          variant="primary"
          data-autofocus
          onClick={() => {
            setBusy(`Signing in to ${target}…`);
            setVerify(undefined);
            verify.answer({ kind: "trustHostKey", remember: true });
          }}
        >
          Trust and continue
        </Button>
      </>
    );
  } else if (step === "verify" && verify?.kind === "changed") {
    const { view } = verify;
    const reason = view.replaceable
      ? undefined
      : view.shared
        ? "A saved line pins other hosts too, so Tauminus leaves it to you"
        : `The saved key is in ${fileOf(view.recorded)}, which Tauminus never edits`;
    body = <ChangedKey view={view} />;
    // Once Replace is pressed, Back waits for the try to end: leaving now
    // would let it replace the key and save the host behind Connection.
    // Cancel waits too once the try is sent, as it may write the key.
    footer = (
      <>
        <Button disabled={busy !== undefined} reason="Replacing the saved key" onClick={back}>
          Back
        </Button>
        <Button
          variant="primary"
          data-autofocus
          disabled={replacing}
          reason="Replacing the saved key"
          onClick={close}
        >
          Cancel
        </Button>
        <Button
          variant="danger"
          disabled={!view.replaceable || busy !== undefined}
          {...(reason && { reason })}
          busy={busy !== undefined}
          onClick={() =>
            void connect({ host: view.host, port: view.port, fingerprint: view.fingerprint })
          }
        >
          Replace saved key and continue
        </Button>
      </>
    );
  } else if (mode !== "create") {
    ({ body, footer } = mode === "sshConfig" ? sshConfig : fileOrCloud);
  } else if (step === "verify") {
    // Trusted: signing in, with any question in the prompt dialog.
    body = (
      <output className="block text-sm text-muted">{busy ?? `Signing in to ${target}…`}</output>
    );
    footer = (
      <Button disabled reason="Signing in" data-autofocus>
        Back
      </Button>
    );
  } else {
    body = (
      <ConnectionStep
        form={form}
        draft={draft}
        set={set}
        setForm={setForm}
        touch={touch}
        shown={shown}
        failure={failure}
        identities={identities}
        login={login}
        loginKnown={loginKnown}
        saved={host}
        imported={importedCommand(host)}
        advanced={advanced}
        setAdvanced={setAdvanced}
        busy={busy}
        onRetry={(next) => {
          setForm(next);
          setFailure(undefined);
        }}
        formId={formId}
        onSubmit={submit}
      />
    );
    footer = (
      <>
        <Button disabled={busy !== undefined} onClick={close}>
          Cancel
        </Button>
        <Button disabled={busy !== undefined} onClick={() => void saveOnly()}>
          Save host
        </Button>
        <Button variant="primary" type="submit" form={formId} busy={busy !== undefined}>
          {failure ? "Connect again" : "Connect & check environment"}
        </Button>
      </>
    );
  }

  const dirty = !added && edited(form, initial);
  const savingImport = sshConfig.saving || fileOrCloud.saving;
  // The modes are offered on Connection, before anything was tried, and
  // never for a saved host (spec 4.4: the switch shows on step 1 only).
  const switchable =
    environment === undefined &&
    host === undefined &&
    step === "connection" &&
    failure === undefined;
  // Once saved, closing loses nothing, so it asks nothing.
  const [stepNow, stepFailed]: [Step, boolean] = environment
    ? [environment.step, environment.failed]
    : [step, failure !== undefined && step === "connection"];
  const stepsShown = environment !== undefined || step !== "connection" || failure !== undefined;

  return (
    <Dialog
      size={inHostTools ? "lg" : "md"}
      {...(inHostTools ? { className: "tm-host-tools", label: "Host tools" } : {})}
      title={inHostTools ? "Host tools" : host ? `Check ${host.label}` : "Add host"}
      description={
        host
          ? "Connect, verify its identity, and save what you changed."
          : "Connect over SSH, check the environment, then open it as a host."
      }
      dirty={dirty && !replacing}
      dismissBlocked={savingImport ? "Waiting for the import result" : undefined}
      leaveRef={leave}
      onClose={close}
      footer={footer}
    >
      <div ref={content} className="relative">
        {inHostTools && <h3 className="mb-3 font-semibold">Add host</h3>}
        {switchable && (
          <ModeTabs
            id={tabsId}
            mode={mode}
            onMode={setMode}
            // An import that is saving ends on the mode that started it.
            disabled={busy !== undefined || savingImport || fileOrCloud.holdsMode === true}
          />
        )}
        {/* Always there, so the first step change is read out too (4.4-R5). */}
        {mode === "create" && (
          <output className="sr-only">
            {stepsShown
              ? `Step ${STEPS.indexOf(stepNow) + 1} of ${STEPS.length}: ${STEP_LABEL[stepNow]}${stepFailed ? ", stopped at a failure" : ""}`
              : ""}
          </output>
        )}
        {mode === "create" && stepsShown && <Steps now={stepNow} failed={stepFailed} />}
        <div
          role={switchable ? "tabpanel" : undefined}
          aria-labelledby={switchable ? `${tabsId}-${mode}` : undefined}
        >
          {body}
        </div>
        {/* Outside the form: the prompt has a form of its own. */}
        {asking && <PromptDialog prompt={asking.prompt} onAnswer={asking.answer} />}
      </div>
    </Dialog>
  );
}

/**
 * Create connection, Import from SSH config, File or cloud: tabs whose
 * arrows, Home and End move the choice, as a tab list does.
 */
function ModeTabs({
  id,
  mode,
  onMode,
  disabled,
}: {
  id: string;
  mode: AddHostMode;
  onMode: (mode: AddHostMode) => void;
  disabled: boolean;
}) {
  const list = useRef<HTMLDivElement>(null);
  const pick = (next: AddHostMode) => {
    if (disabled) return;
    onMode(next);
    list.current?.querySelector<HTMLElement>(`#${CSS.escape(`${id}-${next}`)}`)?.focus();
  };
  const move = (event: KeyboardEvent<HTMLButtonElement>) => {
    const at = ADD_HOST_MODES.findIndex(([value]) => value === mode);
    const last = ADD_HOST_MODES.length - 1;
    const to =
      event.key === "ArrowRight"
        ? (at + 1) % ADD_HOST_MODES.length
        : event.key === "ArrowLeft"
          ? (at + last) % ADD_HOST_MODES.length
          : event.key === "Home"
            ? 0
            : event.key === "End"
              ? last
              : undefined;
    const next = to === undefined ? undefined : ADD_HOST_MODES[to]?.[0];
    if (next === undefined) return;
    event.preventDefault();
    pick(next);
  };
  return (
    <div
      ref={list}
      role="tablist"
      aria-label="Add host mode"
      className="mb-3 flex gap-0.5 rounded-md border border-line p-0.5"
    >
      {ADD_HOST_MODES.map(([value, label]) => (
        <button
          key={value}
          id={`${id}-${value}`}
          type="button"
          role="tab"
          aria-selected={mode === value}
          aria-disabled={disabled || undefined}
          tabIndex={mode === value ? 0 : -1}
          className={cx(
            "min-h-6 flex-1 rounded-sm px-2 text-xs whitespace-nowrap",
            mode === value
              ? "bg-select font-semibold text-foreground"
              : "text-muted hover:bg-hover hover:text-foreground",
          )}
          onClick={() => pick(value)}
          onKeyDown={move}
        >
          {label}
        </button>
      ))}
    </div>
  );
}

/** `~/.ssh/known_hosts` from `~/.ssh/known_hosts:3`. */
const fileOf = (recorded: string) => recorded.replace(/:\d+$/, "");
/** `3` from `~/.ssh/known_hosts:3`. */
const lineOf = (recorded: string) => /:(\d+)$/.exec(recorded)?.[1] ?? "";
/** `text` in single quotes, as a POSIX shell reads it. */
const quoted = (text: string) => `'${text.replaceAll("'", "'\\''")}'`;
/** `text` for a POSIX shell: as it is when safe, else quoted, with a leading `~/` outside. */
const shellWord = (text: string) => {
  if (/^[\w./:@%+=,~-]+$/.test(text) && !/^~[^/]/.test(text)) return text;
  return text.startsWith("~/") ? `~/${quoted(text.slice(2))}` : quoted(text);
};

function Steps({ now, failed }: { now: Step; failed: boolean }) {
  const at = STEPS.indexOf(now);
  return (
    <ol
      aria-label="Add host steps"
      className="m-0 mb-3 flex list-none flex-wrap gap-3 border-b border-line p-0 pb-2"
    >
      {STEPS.map((step, i) => {
        const done = i < at;
        const current = i === at;
        return (
          <li
            key={step}
            aria-current={current ? "step" : undefined}
            className={cx(
              "inline-flex items-center gap-1 text-xs",
              done && "text-muted",
              current && (failed ? "font-semibold text-danger" : "font-semibold text-foreground"),
              !done && !current && "text-faint",
            )}
          >
            {done ? (
              <Check className="size-3 text-ok" aria-hidden />
            ) : current && failed ? (
              <WarningCircle className="size-3" aria-hidden />
            ) : (
              <span
                aria-hidden
                className="inline-grid size-[15px] place-items-center rounded-full border border-current text-[9px]"
              >
                {i + 1}
              </span>
            )}
            {STEP_LABEL[step]}
          </li>
        );
      })}
    </ol>
  );
}

function InfoList({ rows }: { rows: readonly (readonly [string, ReactNode])[] }) {
  return (
    <dl className="m-0 mb-3 grid">
      {rows.map(([term, value]) => (
        <div
          key={term}
          className="grid grid-cols-[150px_1fr] gap-3 border-b border-line py-1.5 text-sm"
        >
          <dt className="text-muted">{term}</dt>
          <dd className="m-0 break-all">{value}</dd>
        </div>
      ))}
    </dl>
  );
}

function FirstKey({ prompt }: { prompt: NewKey }) {
  const host = prompt.port === 22 ? prompt.host : `[${prompt.host}]:${prompt.port}`;
  return (
    <>
      <p className="mb-3 text-sm">
        First connection to <strong>{host}</strong>. Compare this fingerprint with the one the host
        owner gave you.
      </p>
      {prompt.certificateExpected && (
        <p
          role="alert"
          className="mb-3 rounded-md border border-danger-line bg-danger-bg px-3 py-2 text-sm text-danger"
        >
          A certificate authority is configured for this host, but the host did not present a
          certificate it signed. Someone may be intercepting the connection. Go back unless you know
          why.
        </p>
      )}
      <InfoList
        rows={[
          ["Key type", prompt.algorithm],
          [
            "Fingerprint",
            <code key="f" className="font-mono text-xs" data-testid="host-key-fingerprint">
              {prompt.fingerprint}
            </code>,
          ],
        ]}
      />
    </>
  );
}

function ChangedKey({ view }: { view: Changed }) {
  const name = view.port === 22 ? view.host : `[${view.host}]:${view.port}`;
  return (
    <div
      role="alert"
      className="mb-3 flex gap-2 rounded-md border border-danger-line bg-danger-bg px-3 py-2 text-sm"
    >
      <Warning className="mt-0.5 size-4 shrink-0 text-danger" aria-hidden />
      <div className="min-w-0">
        <strong>Host key changed for {name}</strong>
        <p className="mt-1 mb-2">
          The key differs from the one saved in known_hosts. This can mean the server was
          reinstalled, or that someone is intercepting the connection. Ask the host owner before
          accepting.
        </p>
        <InfoList
          rows={[
            [
              "Saved key",
              <code key="s" className="font-mono text-xs" data-testid="saved-host-key">
                {view.savedAlgorithm} {view.savedFingerprint}
              </code>,
            ],
            [
              "Presented key",
              <code key="p" className="font-mono text-xs" data-testid="presented-host-key">
                {view.algorithm} {view.fingerprint}
              </code>,
            ],
            [
              "Saved in",
              <span key="r" className="font-mono text-xs">
                {view.recorded}
              </span>,
            ],
          ]}
        />
        {!view.replaceable && <KeyAdvice view={view} name={name} />}
      </div>
    </div>
  );
}

/**
 * What to do about a saved key Tauminus does not replace: the file and line
 * that hold it, and a way to remove it that keeps other hosts' keys pinned.
 */
function KeyAdvice({ view, name }: { view: Changed; name: string }) {
  const file = fileOf(view.recorded);
  const line = lineOf(view.recorded);
  if (view.shared) {
    return (
      <p className="m-0 text-xs text-muted">
        {file} pins {name} on a line that names other hosts too, and <code>ssh-keygen -R</code>{" "}
        would unpin them as well. If the new key is right, edit the lines for {name} there, from
        line {line}, and take out only {name}, then connect again.
      </p>
    );
  }
  return (
    <p className="m-0 text-xs text-muted">
      Tauminus never edits {file}. If the new key is right, remove line {line} there, as{" "}
      <code className="font-mono" data-testid="remove-key-command">
        ssh-keygen -R {shellWord(name)} -f {shellWord(file)}
      </code>{" "}
      does, then connect again.
    </p>
  );
}

interface ConnectionStepProps {
  form: HostForm;
  /** What a try or a save sends now. */
  draft: HostInput;
  set: (patch: Partial<HostForm>) => void;
  setForm: (update: (form: HostForm) => HostForm) => void;
  touch: (field: FormField) => () => void;
  shown: (field: FormField) => string | undefined;
  failure: Failure | undefined;
  identities: readonly IdentityView[];
  /** Who the form signs in as, from the backend. */
  login: HostLoginView | undefined;
  /** Whether {@link login} is the backend's answer for the form as it shows. */
  loginKnown: boolean;
  /** The saved host being checked, whose inherited fields may stay empty. */
  saved: HostView | undefined;
  imported: string | undefined;
  advanced: boolean;
  setAdvanced: (open: boolean) => void;
  busy: string | undefined;
  onRetry: (next: HostForm) => void;
  formId: string;
  onSubmit: (event: FormEvent) => void;
}

function ConnectionStep({
  form,
  draft,
  set,
  setForm,
  touch,
  shown,
  failure,
  identities,
  login,
  loginKnown,
  saved,
  imported,
  advanced,
  setAdvanced,
  busy,
  onRetry,
  formId,
  onSubmit,
}: ConnectionStepProps) {
  const methodId = useId();
  const identityId = useId();
  const advancedId = useId();
  const usable = identitiesFor(form.auth, identities);
  const inheritsPassword = inheritedPassword(form, login, identities);
  // Only the backend's answer for this form says that no identity applies.
  const asksOnly = !inheritsPassword && form.identity === "" && loginKnown;
  const identityOptions: SelectOption[] = [
    ...usable.map((i) => ({ value: i.id, label: i.name })),
    // A locked vault lists nothing: an identity already chosen stays shown.
    ...(form.identity !== "" &&
    form.identity !== KEY_FILE &&
    !usable.some((i) => i.id === form.identity)
      ? [{ value: form.identity, label: `${form.identity} (vault locked)` }]
      : []),
    form.auth === "password"
      ? {
          value: "",
          // With none chosen, an identity the host inherits signs in first.
          label: inheritsPassword
            ? `${inheritsPassword.name} (inherited)`
            : asksOnly
              ? "None: ask when connecting"
              : "Inherited identity, else ask when connecting",
        }
      : { value: KEY_FILE, label: "Key file on this computer" },
  ];
  const passwordOf =
    form.auth === "password" ? usable.find((i) => i.id === form.identity) : undefined;
  // The key the refused try offered, chosen or inherited, is not offered again.
  const others =
    failure?.kind === "auth"
      ? otherIdentities(triedIdentity(draft, login, identities), identities)
      : [];
  const signs = signsAs(draft, identities, login);
  // Until the backend reads the form as it shows, what it inherits is not
  // known: a vault key may still come before the agent or key file.
  const first = keyFirst(form, draft, identities, login);
  const order =
    first || (!loginKnown && agentOrKeyFile(form)) ? keyFirstHint(first, form) : undefined;
  // Read-only while a try or a save runs: what it sends is what shows.
  const locked = busy !== undefined;
  const lock = locked
    ? { disabled: true, reason: "Read-only while Tauminus connects or saves" }
    : {};
  const inherits = saved?.settings;
  return (
    <form id={formId} noValidate onSubmit={onSubmit}>
      {failure && (
        <div
          role="alert"
          className="mb-3 flex gap-2 rounded-md border border-danger-line bg-danger-bg px-3 py-2 text-sm"
        >
          <Warning className="mt-0.5 size-4 shrink-0 text-danger" aria-hidden />
          <div className="min-w-0">
            <strong>{failure.title}</strong>
            <p className="mt-1 mb-0 break-words">{failure.message}</p>
            {failure.kind === "offline" && (
              <p className="mt-1 mb-0 text-xs text-muted">
                Your entries are kept. Check the address, VPN or timeout and connect again.
              </p>
            )}
            {failure.kind === "auth" && (
              <div className="mt-2 flex flex-wrap items-center gap-1">
                <span className="text-xs text-muted">Try another identity:</span>
                {others.map((identity) => (
                  <Button
                    key={identity.id}
                    size="sm"
                    onClick={() =>
                      onRetry(withIdentityUser(withIdentity(form, identity), identities))
                    }
                  >
                    {identity.name}
                  </Button>
                ))}
                {form.auth !== "agent" && (
                  <Button size="sm" onClick={() => onRetry({ ...form, auth: "agent" })}>
                    SSH agent
                  </Button>
                )}
              </div>
            )}
          </div>
        </div>
      )}
      {busy && <output className="mb-3 block text-xs text-muted">{busy}</output>}
      <Field
        label="Quick connect"
        error={shown("quick")}
        hint="user@host[:port] fills the form below"
      >
        {(control) => (
          <TextInput
            {...control}
            readOnly={locked}
            data-autofocus
            className="font-mono"
            spellCheck={false}
            autoComplete="off"
            placeholder="vinh@build-01.internal:22"
            onBlur={touch("quick")}
            value={form.quick}
            onChange={(e) => {
              const quick = e.target.value;
              setForm((f) => applyQuick(f, quick));
            }}
          />
        )}
      </Field>
      <Fieldset legend="Connection">
        <div className="flex gap-3">
          <Field className="min-w-0 flex-1" label="Host name or IP" error={shown("host")}>
            {(control) => (
              <TextInput
                {...control}
                readOnly={locked}
                spellCheck={false}
                autoComplete="off"
                value={form.host}
                onBlur={touch("host")}
                onChange={(e) => set({ host: e.target.value })}
              />
            )}
          </Field>
          <Field className="w-[88px] shrink-0" label="Port" error={shown("port")}>
            {(control) => (
              <TextInput
                {...control}
                readOnly={locked}
                inputMode="numeric"
                {...(inherits?.port == null && login && { placeholder: String(login.port) })}
                value={form.port}
                onBlur={touch("port")}
                onChange={(e) => set({ port: e.target.value })}
              />
            )}
          </Field>
        </div>
        <div className="mt-3 flex gap-3">
          <Field
            className="min-w-0 flex-1"
            label="User name"
            {...(signsHint(signs) !== undefined && { hint: signsHint(signs) })}
            error={shown("user")}
          >
            {(control) => (
              <TextInput
                {...control}
                readOnly={locked}
                spellCheck={false}
                autoComplete="off"
                {...(inherits && inherits.user == null && login && { placeholder: login.user })}
                value={form.user}
                onBlur={touch("user")}
                onChange={(e) => set({ user: e.target.value })}
              />
            )}
          </Field>
          <Field
            className="min-w-0 flex-1"
            label="Name"
            hint="Shown in the sidebar"
            error={shown("name")}
          >
            {(control) => (
              <TextInput
                {...control}
                readOnly={locked}
                autoComplete="off"
                value={form.name}
                onBlur={touch("name")}
                onChange={(e) => set({ name: e.target.value })}
              />
            )}
          </Field>
        </div>
      </Fieldset>
      <Fieldset legend="Authentication">
        <div className="flex gap-3">
          <div className="tm-field min-w-0 flex-1">
            <span id={methodId} className="tm-field-label">
              Method
            </span>
            <Select
              aria-labelledby={methodId}
              {...lock}
              value={form.auth}
              options={AUTH_METHODS.map(([value, label]) => ({ value, label }))}
              onChange={(value) => {
                const method = authMethod(value);
                if (method)
                  setForm((f) => withIdentityUser(withAuth(f, method, identities), identities));
              }}
            />
            {shown("auth") && (
              <p className="tm-field-error" role="alert">
                {shown("auth")}
              </p>
            )}
          </div>
          {(form.auth === "key" || form.auth === "fido2" || form.auth === "password") && (
            <div className="tm-field min-w-0 flex-1">
              <span id={identityId} className="tm-field-label">
                Identity
              </span>
              <Select
                aria-labelledby={identityId}
                {...lock}
                value={form.identity}
                options={identityOptions}
                // A saved host that chooses none signs in as it inherits.
                placeholder={saved ? "As its group or Connections set it" : "Choose an identity"}
                onChange={(value) =>
                  setForm((f) => withIdentityUser(withChoice(f, value), identities))
                }
              />
              {shown("identity") && (
                <p className="tm-field-error" role="alert">
                  {shown("identity")}
                </p>
              )}
            </div>
          )}
        </div>
        {(form.auth === "key" || form.auth === "fido2") && form.identity === KEY_FILE && (
          <Field
            className="mt-3"
            label="Key file"
            error={shown("keyFile")}
            {...(order && !shown("identity") && { hint: order })}
          >
            {(control) => (
              <TextInput
                {...control}
                readOnly={locked}
                className="font-mono"
                spellCheck={false}
                autoComplete="off"
                value={form.keyFile}
                onBlur={touch("keyFile")}
                onChange={(e) => set({ keyFile: e.target.value })}
              />
            )}
          </Field>
        )}
        {form.auth === "password" && (
          <p className="mt-2 mb-0 text-xs text-muted">
            {passwordOf
              ? `${passwordOf.name}'s password, from the vault. Tauminus keeps no password in the host.`
              : inheritsPassword && !inheritsPassword.locked
                ? `${inheritsPassword.name}'s password, from the vault: this host inherits ${inheritsPassword.name} from its group or the Connections settings. Choose another identity to sign in with its password instead.`
                : inheritsPassword
                  ? `${inheritsPassword.name}, which this host inherits, signs in with its vault password if it holds one. Unlock the vault to see.`
                  : asksOnly || form.identity !== ""
                    ? "Asked when you connect. Tauminus keeps no password in the host."
                    : "An identity this host inherits from its group or the Connections settings signs in with its vault password, if it has one; else it is asked when you connect."}
          </p>
        )}
        {form.auth === "agent" && !shown("auth") && (
          <p className="mt-2 mb-0 text-xs text-muted">
            {order ?? "Uses keys loaded in the SSH agent on This computer."}
          </p>
        )}
      </Fieldset>
      <button
        type="button"
        aria-expanded={advanced}
        aria-controls={advancedId}
        className="mt-3 inline-flex items-center gap-1 text-xs text-muted"
        onClick={() => setAdvanced(!advanced)}
      >
        {advanced ? (
          <ChevronDown className="size-3" aria-hidden />
        ) : (
          <ChevronRight className="size-3" aria-hidden />
        )}
        Advanced
      </button>
      {advanced && (
        <div id={advancedId} className="mt-2 flex flex-col gap-3">
          {imported === undefined ? (
            <Field
              label="Jump host / proxy"
              hint="Hosts as ssh -J takes them, or a SOCKS5 or HTTP proxy with its port"
              error={shown("jump")}
            >
              {(control) => (
                <TextInput
                  {...control}
                  readOnly={locked}
                  className="font-mono"
                  spellCheck={false}
                  autoComplete="off"
                  placeholder="bastion or socks5://127.0.0.1:1080"
                  value={form.jump}
                  onBlur={touch("jump")}
                  onChange={(e) => set({ jump: e.target.value })}
                />
              )}
            </Field>
          ) : (
            <Field
              label="Proxy command"
              hint="Imported from ~/.ssh/config. Tauminus never adds or changes one."
            >
              {(control) => (
                <TextInput {...control} className="font-mono" readOnly value={imported} />
              )}
            </Field>
          )}
          <div className="flex gap-3">
            <Field
              className="min-w-0 flex-1"
              label="Keepalive (s)"
              hint="Empty uses the Connections setting"
              error={shown("keepalive")}
            >
              {(control) => (
                <TextInput
                  {...control}
                  readOnly={locked}
                  inputMode="numeric"
                  value={form.keepalive}
                  onBlur={touch("keepalive")}
                  onChange={(e) => set({ keepalive: e.target.value })}
                />
              )}
            </Field>
            <Field
              className="min-w-0 flex-1"
              label="Connect timeout (s)"
              hint="Empty uses the Connections setting"
              error={shown("timeout")}
            >
              {(control) => (
                <TextInput
                  {...control}
                  readOnly={locked}
                  inputMode="numeric"
                  value={form.timeout}
                  onBlur={touch("timeout")}
                  onChange={(e) => set({ timeout: e.target.value })}
                />
              )}
            </Field>
          </div>
          <Field
            label="Other options"
            hint="One per line: ForwardAgent, SetEnv or IdentityAgent"
            error={shown("options")}
          >
            {(control) => (
              <Textarea
                {...control}
                readOnly={locked}
                rows={2}
                className="font-mono"
                spellCheck={false}
                autoComplete="off"
                placeholder="ForwardAgent=yes"
                value={form.options}
                onBlur={touch("options")}
                onChange={(e) => set({ options: e.target.value })}
              />
            )}
          </Field>
        </div>
      )}
    </form>
  );
}

/** What the User name field says of the identity that signs in, if any. */
/**
 * Says the identity the host inherits signs in before the agent or key file
 * chosen, or, with `first` not known yet, that one it may inherit does.
 */
function keyFirstHint(first: SignsAs | undefined, form: HostForm): string {
  const then = form.auth === "agent" ? "then the SSH agent" : "then the key file";
  if (!first) {
    return `A vault key this host inherits from its group or the Connections settings, if it has one, is tried first, ${then}`;
  }
  return first.key === undefined
    ? `${first.name}, which this host inherits, is in the locked vault: a key it holds is tried first, ${then}`
    : `${first.name}'s vault key, which this host inherits, is tried first, ${then}`;
}

function signsHint(signs: SignsAs | undefined): string | undefined {
  if (!signs) return undefined;
  const who = signs.inherited ? `${signs.name}, which this host inherits,` : signs.name;
  if (signs.locked) return `${who} is in the locked vault: a user it names signs in instead`;
  return signs.user === undefined ? undefined : `${who} signs in as ${signs.user}`;
}

/** Whether any field of the Connection form differs from how it opened. */
function edited(form: HostForm, initial: HostForm) {
  const was = new Map(Object.entries(initial));
  return Object.entries(form).some(([field, value]) => was.get(field) !== value);
}

function Fieldset({ legend, children }: { legend: string; children: ReactNode }) {
  return (
    <fieldset className="m-0 mt-3 border-0 border-t border-line p-0 pt-2">
      <legend className="pr-1 text-xs font-semibold text-muted">{legend}</legend>
      {children}
    </fieldset>
  );
}
