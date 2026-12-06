// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { useCallback, useEffect, useRef, useState } from "react";

import { uniqueKeys } from "@/design/cx.ts";
import { Button, Dialog, Field, TextInput } from "@/design/index.ts";
import { LogTail } from "./logTail.ts";
import type {
  InstallClient,
  InstallEvent,
  InstallPlanView,
  InstallRuntime,
  InstallStatusView,
  RefusalView,
} from "@/ipc/index.ts";

/** Silence after which a running install says so. */
export const STILL_RUNNING_MS = 120_000;
/** How often a dialog opened on a running install asks the backend for its state. */
const POLL_MS = 1000;

type View =
  | { step: "loading" }
  | { step: "refused"; refusal: RefusalView }
  | { step: "review"; plan: InstallPlanView }
  | { step: "running"; plan: InstallPlanView | null; index: number; total: number; command: string }
  | {
      step: "holding";
      plan: InstallPlanView | null;
      note: string;
      held: boolean;
      since: number | null;
    }
  | { step: "ended"; status: InstallStatusView }
  | { step: "failed"; message: string };

const NAME: Record<InstallRuntime, string> = { tmux: "tmux", "herdr-core": "Herdr Core" };

const message = (error: unknown): string =>
  error instanceof Error ? error.message : String(error);

/** The phases of the install slot, as the backend names them. */
const PHASES = ["idle", "offered", "running", "stopping", "held", "ended"] as const;
type Phase = (typeof PHASES)[number];

const phaseOf = (status: InstallStatusView): Phase | undefined =>
  PHASES.find((phase) => phase === status.phase);

/** What a dialog that waits on a run does with the status it just read. */
type Polled = { kind: "keep" } | { kind: "show"; view: View; ended: boolean } | { kind: "replan" };

/**
 * Every phase has its own answer, and the compiler checks that none is missing. A slot that
 * went idle is not this endpoint's run any more (the host was pointed elsewhere, or the run
 * ended and was closed): the stale view goes and the plan is loaded again.
 */
function polled(status: InstallStatusView): Polled {
  const phase = phaseOf(status);
  // A phase this build does not know: keep what is shown.
  if (phase === undefined) return { kind: "keep" };
  switch (phase) {
    case "idle":
      return { kind: "replan" };
    case "offered":
      return status.plan ? { kind: "show", view: viewOf(status), ended: false } : { kind: "keep" };
    case "running":
    case "stopping":
    case "held":
      return { kind: "show", view: viewOf(status), ended: false };
    case "ended":
      return { kind: "show", view: viewOf(status), ended: true };
    default: {
      const unreachable: never = phase;
      return unreachable;
    }
  }
}

function viewOf(status: InstallStatusView): View {
  if (status.phase === "offered" && status.plan) return { step: "review", plan: status.plan };
  if (status.phase === "running") {
    return {
      step: "running",
      plan: status.plan,
      index: status.step?.index ?? 0,
      total: status.step?.total ?? 0,
      command: status.plan?.commands[(status.step?.index ?? 1) - 1] ?? "",
    };
  }
  if (status.phase === "stopping" || status.phase === "held") {
    return {
      step: "holding",
      plan: status.plan,
      note: status.note ?? "",
      held: status.phase === "held",
      since: status.sinceMs,
    };
  }
  if (status.phase === "ended") return { step: "ended", status };
  return { step: "loading" };
}

/**
 * Installs a runtime on one host, only on the user's action (ADR 0043). It shows the host, the
 * account, the permission, what changes and the exact commands, and runs them after one click
 * (and the host name typed, on a guarded host). The log is a collapsed, bounded view; the
 * result is the backend's, checked by a fresh probe.
 */
export function InstallDialog({
  client,
  host,
  label,
  runtime,
  operation = "install",
  recover = false,
  blocked,
  onReleased,
  onClose,
  onEnded,
}: {
  client: InstallClient;
  /** A saved host id, or `null` for This computer. */
  host: string | null;
  label: string;
  runtime: InstallRuntime;
  operation?: "install" | "update";
  /** Reopen the host slot without requesting a new operation if it has gone away. */
  recover?: boolean | undefined;
  blocked?: string | undefined;
  onReleased?: () => void;
  onClose: () => void;
  /** Called when an install ended, whatever the outcome, so the inventory is read again. */
  onEnded: () => void;
}) {
  const [view, setView] = useState<View>({ step: "loading" });
  const [typed, setTyped] = useState("");
  // The log tail lives outside React state: a line costs O(1) amortised, not a copy of the log.
  const [tail] = useState(() => new LogTail());
  const [, rerender] = useState(0);
  const [logOpen, setLogOpen] = useState(false);
  // A look at a held install that the person asked for: running, and what it could not do.
  const [looking, setLooking] = useState(false);
  const [lookFailed, setLookFailed] = useState<string | null>(null);
  // Where the log shown came from: this dialog's own stream (the last 1 MiB) or the backend's
  // tail of it (the last 64 KiB), which a reopened dialog has only.
  const [logFrom, setLogFrom] = useState<"live" | "status">("live");
  const touch = useCallback(() => rerender((n) => n + 1), []);
  const frame = useRef<number | undefined>(undefined);
  const scheduleTouch = useCallback(() => {
    if (frame.current !== undefined) return;
    frame.current = requestAnimationFrame(() => {
      frame.current = undefined;
      touch();
    });
  }, [touch]);
  const replaceLog = useCallback(
    (status: InstallStatusView) => {
      setLogFrom("status");
      tail.clear();
      for (const line of status.log.split("\n")) if (line) tail.push(line);
      if (status.logCut) tail.markCut();
      touch();
    },
    [tail, touch],
  );
  const [quiet, setQuiet] = useState(false);
  const alive = useRef(true);
  const silence = useRef<ReturnType<typeof setTimeout>>(undefined);
  const shownPlan = view.step === "ended" ? view.status.plan : "plan" in view ? view.plan : null;
  const actual = shownPlan?.operation ?? operation;
  const name = shownPlan?.runtime === "tmux" ? "tmux" : NAME[runtime];

  const hear = () => {
    setQuiet(false);
    clearTimeout(silence.current);
    silence.current = setTimeout(() => setQuiet(true), STILL_RUNNING_MS);
  };

  const onEndedRef = useRef(onEnded);
  useEffect(() => {
    onEndedRef.current = onEnded;
  }, [onEnded]);

  /** Asks the backend for a plan, with the view as it is. */
  const ask = useCallback(
    (requested = operation) => {
      client.plan(host, runtime, requested).then(
        (reply) => {
          if (!alive.current) {
            if (reply.kind === "offered")
              void client.postpone(host, reply.plan.id).catch(() => undefined);
            return;
          }
          setView(
            reply.kind === "offered"
              ? { step: "review", plan: reply.plan }
              : { step: "refused", refusal: reply.refusal },
          );
        },
        (e: unknown) => {
          if (alive.current) setView({ step: "failed", message: message(e) });
        },
      );
    },
    [client, host, runtime, operation],
  );

  const gone = useCallback(
    () =>
      setView({
        step: "failed",
        message:
          "This operation is no longer active. Close this dialog to see the current host inventory.",
      }),
    [],
  );
  const plan = useCallback(
    (requested = operation) => {
      setView({ step: "loading" });
      setTyped("");
      ask(requested);
    },
    [ask, operation],
  );

  useEffect(() => {
    alive.current = true;
    // Herdr Core has no install, so its dialog is its own question about the host: the manual
    // way. The host's slot belongs to a tmux install and is never shown under this title.
    if (runtime === "herdr-core") {
      ask();
      return () => {
        alive.current = false;
        clearTimeout(silence.current);
      };
    }
    // A slot that already holds an offer, a run or a result opens as it is: the first run's dialog.
    client.status(host).then(
      (status) => {
        if (!alive.current) return;
        const shown = viewOf(status);
        if (shown.step === "loading") {
          if (recover) gone();
          else plan();
        } else {
          replaceLog(status);
          setView(shown);
          // A dialog reopened on a result tells the panel, which may have missed the end of it.
          if (status.phase === "ended") onEndedRef.current();
        }
      },
      (e: unknown) => {
        if (!alive.current) return;
        if (recover) setView({ step: "failed", message: message(e) });
        else plan();
      },
    );
    return () => {
      alive.current = false;
      clearTimeout(silence.current);
      if (frame.current !== undefined) cancelAnimationFrame(frame.current);
    };
  }, [client, host, runtime, plan, ask, replaceLog, recover, gone]);

  // A dialog reopened on a run it did not start has no event stream: it asks for the state.
  const running = view.step === "running" || view.step === "holding";
  // A dialog that started the run does not poll while its own call is open. It is state, so the
  // polling starts again when that call ends with the slot held.
  const [owning, setOwning] = useState(false);
  useEffect(() => {
    if (!running || owning) return undefined;
    let active = true;
    let pending = false;
    const timer = setInterval(() => {
      if (pending) return;
      pending = true;
      void client
        .status(host)
        .then(
          (status) => {
            if (!active || !alive.current) return;
            const next = polled(status);
            if (next.kind === "replan") {
              if (recover) gone();
              else plan();
            } else if (next.kind === "show") {
              replaceLog(status);
              setView(next.view);
              if (next.ended) onEndedRef.current();
            }
          },
          () => undefined,
        )
        .finally(() => {
          pending = false;
        });
    }, POLL_MS);
    return () => {
      active = false;
      clearInterval(timer);
    };
  }, [running, owning, client, host, replaceLog, plan, recover, gone]);

  const onEvent = (event: InstallEvent) => {
    if (!alive.current) return;
    hear();
    if (event.kind === "step") {
      setView((now) =>
        now.step === "running"
          ? { ...now, index: event.index, total: event.total, command: event.command }
          : now,
      );
    } else {
      // The backend sends lines in batches, one line to a row. A hundred thousand lines a second
      // from a hostile host are a few messages, and the view draws once a frame, not once a line.
      for (const line of event.line.split("\n")) tail.push(line);
      scheduleTouch();
    }
  };

  const run = (offered: InstallPlanView) => {
    setOwning(true);
    setLogFrom("live");
    tail.clear();
    touch();
    setView({
      step: "running",
      plan: offered,
      index: 0,
      total: offered.commands.length,
      command: "",
    });
    hear();
    client.run(host, offered.id, offered.confirmName === null ? null : typed, onEvent).then(
      (reply) => {
        clearTimeout(silence.current);
        setOwning(false);
        // The panel owns what a run changed, so it is told even when this dialog was hidden
        // while the run went on.
        onEndedRef.current();
        if (!alive.current) return;
        if (reply.kind === "ended") {
          // What this dialog heard is the whole log, up to 1 MiB. The backend's tail of it is
          // shorter, so it only stands in when nothing was heard (a result read back).
          if (tail.size === 0) replaceLog(reply.status);
          const shown = viewOf(reply.status);
          setView(shown.step === "loading" ? { step: "ended", status: reply.status } : shown);
        } else {
          setView({ step: "refused", refusal: reply.refusal });
        }
      },
      (e: unknown) => {
        clearTimeout(silence.current);
        setOwning(false);
        onEndedRef.current();
        if (!alive.current) return;
        setView({
          step: "failed",
          message: `The result is unknown. Check the host again. ${message(e)}`,
        });
      },
    );
  };

  /** Shows the slot as the backend reports it. `failed` is what to say if it is still held. */
  const show = (status: InstallStatusView, failed: string | null) => {
    const next = polled(status);
    if (next.kind === "replan") {
      if (recover) gone();
      else plan();
    } else if (next.kind === "show") {
      replaceLog(status);
      setView(next.view);
      if (next.ended) onEndedRef.current();
      if (next.view.step === "holding" && failed !== null) setLookFailed(failed);
    } else if (failed !== null) {
      setLookFailed(failed);
    }
  };

  const recheck = () => {
    setLooking(true);
    setLookFailed(null);
    client.recheck(host).then(
      (status) => {
        if (!alive.current) return;
        setLooking(false);
        show(status, null);
      },
      (e: unknown) => {
        // The watcher may have released the slot before the look reached the backend, and a refused
        // look says nothing of the slot: read it again, so that no stale warning stays.
        if (!alive.current) return;
        setLooking(false);
        client.status(host).then(
          (status) => {
            if (alive.current) show(status, message(e));
          },
          () => {
            if (alive.current) setLookFailed(message(e));
          },
        );
      },
    );
  };

  const leave = () => {
    // A result is read once: closing it frees the slot for the next install.
    if (view.step === "ended")
      void client
        .dismiss(host)
        .catch(() => undefined)
        .then(onReleased);
    if (view.step === "review")
      void client
        .postpone(host, view.plan.id)
        .catch(() => undefined)
        .then(onReleased);
    onClose();
  };

  const retry = () => {
    void client
      .dismiss(host)
      .catch(() => undefined)
      .then(() => {
        if (alive.current) plan(actual);
      });
  };

  const unidentified =
    !shownPlan &&
    (recover || view.step === "holding" || view.step === "ended" || view.step === "running");
  const title = unidentified
    ? `Runtime operation on ${label}`
    : `${actual === "update" ? "Update" : "Install"} ${name} on ${label}`;
  return (
    <Dialog
      title={title}
      size="md"
      onClose={leave}
      destructive={view.step === "review"}
      footer={
        <Footer
          view={view}
          typed={typed}
          blocked={blocked}
          unidentified={unidentified}
          operation={actual}
          onRun={run}
          onCancel={() => void client.cancel(host)}
          onRecheck={recheck}
          looking={looking}
          onRetry={retry}
          onClose={leave}
        />
      }
    >
      <div data-testid="install-dialog">
        {view.step === "loading" ? <output>Reading the host...</output> : null}
        {view.step === "refused" ? <Refused refusal={view.refusal} /> : null}
        {view.step === "failed" ? <p role="alert">{view.message}</p> : null}
        {view.step === "review" ? (
          <Review plan={view.plan} typed={typed} onTyped={setTyped} />
        ) : null}
        {view.step === "running" ? <Running view={view} quiet={quiet} /> : null}
        {view.step === "holding" ? (
          <>
            {view.held ? <p role="alert">{view.note}</p> : <output>{view.note}</output>}
            {lookFailed !== null ? <p role="alert">{lookFailed}</p> : null}
            {view.since !== null ? (
              <p>
                The {unidentified ? "operation" : actual} started at{" "}
                {new Date(view.since).toLocaleTimeString()}.
              </p>
            ) : null}
          </>
        ) : null}
        {view.step === "ended" ? <Ended status={view.status} unidentified={unidentified} /> : null}
        {tail.size > 0 &&
        (view.step === "running" || view.step === "holding" || view.step === "ended") ? (
          <details className="mt-3" onToggle={(event) => setLogOpen(event.currentTarget.open)}>
            <summary>Log</summary>
            {tail.cut ? (
              <output className="block">
                Earlier output was cut. This shows the last{" "}
                {logFrom === "live" ? "1 MiB" : "64 KiB"} of the log.
              </output>
            ) : null}
            {logOpen ? (
              <pre
                aria-label={actual === "update" ? "Update log" : "Install log"}
                className="max-h-48 overflow-auto rounded-lg border border-line bg-terminal p-2.5 font-mono text-xs break-all whitespace-pre-wrap"
              >
                {tail.text()}
              </pre>
            ) : null}
          </details>
        ) : null}
      </div>
    </Dialog>
  );
}

function Review({
  plan,
  typed,
  onTyped,
}: {
  plan: InstallPlanView;
  typed: string;
  onTyped: (value: string) => void;
}) {
  const sessionKeys = uniqueKeys(plan.sessions);
  return (
    <>
      <dl className="tm-install-facts">
        <dt>Host</dt>
        <dd>{plan.hostLabel}</dd>
        <dt>Account</dt>
        <dd>{plan.account}</dd>
        <dt>Permission</dt>
        <dd>{plan.permission}</dd>
        <dt>What changes</dt>
        <dd>{plan.changes}</dd>
      </dl>
      {plan.operation === "update" ? (
        <div className="tm-set-impact">
          <strong>Session impact</strong>
          <p>
            {plan.sessions.length === 0
              ? "No running sessions were found."
              : plan.sessionsAtRisk
                ? "These sessions would be lost:"
                : "These sessions will keep running:"}
          </p>
          {plan.sessions.length > 0 ? (
            <ul>
              {plan.sessions.map((session, index) => (
                <li key={sessionKeys[index]}>{session}</li>
              ))}
            </ul>
          ) : null}
          {plan.runtime === "tmux" ? (
            <p>The running tmux server stays on its current version.</p>
          ) : null}
        </div>
      ) : null}
      <p className="mt-3">
        These commands run in this order. The first one that fails stops the rest.
      </p>
      <pre
        aria-label="Commands"
        className="max-h-48 overflow-auto rounded-lg border border-line bg-terminal p-2.5 font-mono text-xs break-all whitespace-pre-wrap"
      >
        {plan.commands.join("\n")}
      </pre>
      <p className="mt-3">
        {plan.operation === "update"
          ? "The update runs only after you confirm. Use the package manager's history to inspect changes."
          : "Nothing is installed until you confirm. Tauminus does not undo an install; the package manager's own history does."}
      </p>
      {plan.confirmName !== null ? (
        <Field label={`Type ${plan.confirmName} to confirm`}>
          {(control) => (
            <TextInput
              {...control}
              autoComplete="off"
              autoCapitalize="off"
              autoCorrect="off"
              spellCheck={false}
              value={typed}
              onChange={(event) => onTyped(event.target.value)}
            />
          )}
        </Field>
      ) : null}
    </>
  );
}

function Running({ view, quiet }: { view: Extract<View, { step: "running" }>; quiet: boolean }) {
  return (
    <output>
      <p>
        {view.total > 0 ? `Step ${view.index} of ${view.total}` : "Running"}
        {view.command ? `: ${view.command}` : ""}
      </p>
      {quiet ? <p>Still running. The package manager has printed nothing for 2 minutes.</p> : null}
    </output>
  );
}

function Ended({ status, unidentified }: { status: InstallStatusView; unidentified: boolean }) {
  const outcome = status.outcome;
  if (!outcome) return null;
  if (status.ready || !outcome.retry) return <output>{outcome.message}</output>;
  return (
    <div role="alert">
      <p>{outcome.message}</p>
      <p>
        {unidentified
          ? "Check dependencies again before choosing an operation."
          : "You can retry, use another runtime, or keep a plain terminal. Plain terminals work without tmux."}
      </p>
    </div>
  );
}

function Refused({ refusal }: { refusal: RefusalView }) {
  return (
    <div role="alert">
      <p>{refusal.message}</p>
      {refusal.manual ? (
        <>
          <p className="mt-3">To install it yourself, run this in a terminal tab:</p>
          <pre className="rounded-lg border border-line bg-terminal p-2.5 font-mono text-xs break-all whitespace-pre-wrap">
            {refusal.manual}
          </pre>
        </>
      ) : null}
      <p className="mt-3">You can also use another runtime, or keep a plain terminal.</p>
    </div>
  );
}

function Footer({
  view,
  blocked,
  operation,
  unidentified,
  typed,
  onRun,
  onCancel,
  onRecheck,
  looking,
  onRetry,
  onClose,
}: {
  view: View;
  blocked?: string | undefined;
  operation: "install" | "update";
  unidentified: boolean;
  typed: string;
  onRun: (plan: InstallPlanView) => void;
  onCancel: () => void;
  onRecheck: () => void;
  looking: boolean;
  onRetry: () => void;
  onClose: () => void;
}) {
  if (view.step === "review") {
    const needsName = view.plan.confirmName !== null;
    const matches = !needsName || typed.trim() === view.plan.confirmName;
    return (
      <>
        <Button onClick={onClose}>{operation === "update" ? "Postpone" : "Cancel"}</Button>
        <Button
          variant="primary"
          disabled={Boolean(blocked) || !matches}
          reason={blocked ?? `Type ${view.plan.confirmName ?? ""} to confirm`}
          onClick={() => onRun(view.plan)}
        >
          {operation === "update"
            ? "Update now"
            : `Install ${view.plan.runtime === "tmux" ? "tmux" : "Herdr Core"}`}
        </Button>
      </>
    );
  }
  if (view.step === "holding") {
    return (
      <>
        <Button onClick={onClose}>Hide</Button>
        {view.held ? (
          <Button
            variant="primary"
            disabled={looking}
            reason="Looking at the host"
            onClick={onRecheck}
          >
            Check again
          </Button>
        ) : null}
      </>
    );
  }
  if (view.step === "running") {
    return (
      <>
        <Button onClick={onClose}>Hide</Button>
        <Button variant="danger" onClick={onCancel}>
          {operation === "update" ? "Cancel update" : "Cancel install"}
        </Button>
      </>
    );
  }
  if (view.step === "ended" && view.status.outcome?.retry && !unidentified) {
    return (
      <>
        <Button onClick={onClose}>Close</Button>
        <Button
          variant="primary"
          disabled={Boolean(blocked)}
          {...(blocked ? { reason: blocked } : {})}
          onClick={onRetry}
        >
          Retry
        </Button>
      </>
    );
  }
  return (
    <Button variant="primary" onClick={onClose}>
      {view.step === "ended" ? "Done" : "Close"}
    </Button>
  );
}
