// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { useCallback, useEffect, useId, useRef, useState } from "react";

import { Button } from "@/design/Button.tsx";
import { Dialog } from "@/design/Dialog.tsx";
import { PromptDialog } from "@/features/ssh/PromptDialog.tsx";
import type { AnswerSpec, HostLinkClient, LinkView, PromptKind } from "@/ipc/index.ts";

import {
  ERROR_CLASSES,
  type HostStatusView,
  type RowFix,
  connectionDetail,
  freshnessText,
  knownText,
  rowStatus,
  runtimeFix,
  runtimeText,
  statusLines,
} from "./host-status.ts";

export function useHostLink(
  client: HostLinkClient | undefined,
  id: string | undefined,
): LinkView | undefined {
  const [snapshot, setSnapshot] = useState<{ id: string; view: LinkView }>();
  useEffect(() => {
    if (!client || id === undefined) return undefined;
    return client.subscribe(
      id,
      (view) => setSnapshot({ id, view }),
      () => setSnapshot(undefined),
    );
  }, [client, id]);
  return snapshot?.id === id ? snapshot?.view : undefined;
}

/** Statuses of several saved hosts, for the status bar's counts. */
export function useHostLinks(
  client: HostLinkClient | undefined,
  ids: readonly string[],
): ReadonlyMap<string, LinkView> {
  const [views, setViews] = useState<ReadonlyMap<string, LinkView>>(new Map());
  const key = ids.join("\n");
  useEffect(() => {
    if (!client) return undefined;
    const list = key === "" ? [] : key.split("\n");
    const stops = list.map((id) =>
      client.subscribe(
        id,
        (view) => setViews((current) => new Map(current).set(id, view)),
        () =>
          setViews((current) => {
            const next = new Map(current);
            next.delete(id);
            return next;
          }),
      ),
    );
    return () => {
      for (const stop of stops) stop();
    };
  }, [client, key]);
  // A host no longer listed may keep its last value in state; only listed
  // hosts are read.
  return new Map(
    ids.flatMap((id) => {
      const view = views.get(id);
      return view === undefined ? [] : [[id, view] as const];
    }),
  );
}

interface Pending {
  prompt: PromptKind;
  answer: (answer: AnswerSpec) => void;
}

/**
 * Reconnects a saved host by hand. Questions the sign-in asks (an unknown
 * host key, a password) show as a dialog.
 */
export function useHostReconnect(client: HostLinkClient | undefined) {
  const [pending, setPending] = useState<Pending>();
  const reconnect = useCallback(
    (id: string): Promise<void> => {
      if (!client) return Promise.resolve();
      return client.reconnect(
        id,
        (prompt, withdrawn) =>
          new Promise<AnswerSpec>((resolve) => {
            const entry: Pending = {
              prompt,
              answer: (answer) => {
                setPending((current) => (current === entry ? undefined : current));
                resolve(answer);
              },
            };
            withdrawn?.addEventListener("abort", () =>
              setPending((current) => (current === entry ? undefined : current)),
            );
            setPending(entry);
          }),
      );
    },
    [client],
  );
  const prompt = pending ? (
    <PromptDialog prompt={pending.prompt} onAnswer={pending.answer} />
  ) : null;
  return { reconnect, prompt };
}

/**
 * A saved host's status on its row (spec 2.4-R1 to 2.4-R3): a dot with a name
 * while it connects or is connected, Reconnect when it is unreachable, Needs
 * attention when the user must fix something, and the word Disabled. A
 * failure whose class has its own fix (a refused jump host) also offers that
 * fix while it retries or is unreachable.
 */
export function HostLinkStatus({
  client,
  id,
  name,
  descriptionId,
  onReconnect,
  onNeedsAttention,
}: {
  client: HostLinkClient;
  id: string;
  name: string;
  descriptionId: string;
  onReconnect: () => void;
  onNeedsAttention: (status: HostStatusView) => void;
}) {
  const link = useHostLink(client, id);
  if (link?.kind !== "status") {
    const label =
      link?.kind === "removed" ? "Saved host removed" : "Host connection status unknown";
    return (
      <span
        id={descriptionId}
        data-tip={label}
        data-status="unknown"
        className="size-1.5 shrink-0 rounded-full bg-faint"
      >
        <span className="tm-sr">{label}</span>
      </span>
    );
  }
  const tip = statusLines(link).join("\n");
  const row = rowStatus(link);
  const fixButton = (fix: RowFix | undefined) =>
    fix && (
      <button
        type="button"
        className="btn btn-ghost btn-xs shrink-0 text-warn"
        aria-label={`${fix.label} for ${name}`}
        onClick={(event) => {
          event.stopPropagation();
          onNeedsAttention(link);
        }}
      >
        {fix.label}
      </button>
    );
  switch (row.kind) {
    case "reconnect":
      return (
        <span className="flex shrink-0 items-center gap-1">
          {fixButton(row.fix)}
          <button
            type="button"
            id={descriptionId}
            data-tip={tip}
            data-status="unreachable"
            className="btn btn-ghost btn-xs shrink-0"
            aria-label={`Reconnect ${name}. ${connectionDetail(link.connection)}`}
            onClick={(event) => {
              event.stopPropagation();
              onReconnect();
            }}
          >
            Reconnect
          </button>
        </span>
      );
    case "attention":
      return (
        <button
          type="button"
          id={descriptionId}
          data-tip={tip}
          data-status="needsAttention"
          className="btn btn-ghost btn-xs shrink-0 text-warn"
          aria-label={`${name}: ${connectionDetail(link.connection)}`}
          onClick={(event) => {
            event.stopPropagation();
            onNeedsAttention(link);
          }}
        >
          Needs attention
        </button>
      );
    case "disabled":
      return (
        <span
          id={descriptionId}
          data-tip={tip}
          data-status="disabled"
          className="shrink-0 text-xs text-muted"
        >
          Disabled
        </span>
      );
    default:
      // The dot's colour repeats what the name says; the name is the status.
      return (
        <span
          id={descriptionId}
          className="flex shrink-0 items-center gap-1.5"
          data-tip={tip}
          data-status={link.connection.kind}
        >
          {row.runtimeIssue && <span className="text-xs text-warn">{row.runtimeIssue}</span>}
          {fixButton(row.fix)}
          <span
            aria-hidden="true"
            className={`size-1.5 rounded-full ${
              row.runtimeIssue || row.tone === "pending" ? "bg-warn" : "bg-accent"
            } ${row.tone === "pending" ? "ring-1 ring-warn/40" : ""}`}
          />
          <span className="tm-sr">{row.name}</span>
        </span>
      );
  }
}

const HEADINGS = {
  reconnect: "Reconnect",
  editJumpHosts: "Check jump hosts",
  reviewSignIn: "Sign in",
  reviewHostKey: "Review host key",
  reviewPermission: "Review access",
  openUpdates: "Update the runtime",
  showRequirements: "Unsupported platform",
} as const;

/**
 * A host's connection details and the fixes its axes offer (spec 2.4-R1,
 * 2.4-R2, 2.4-R3, 4.3-R1): connection with attempt, next try and reason,
 * runtime, freshness and survival. A changed host key opens this review,
 * never a toast, and goes on only to Verify identity, which compares the
 * saved key with the one presented and replaces it only on the person's
 * decision: an ordinary reconnect would only meet the same changed key
 * again. Each axis gives its own actions, and the dialog offers all of
 * them, each once:
 *
 * | Axis       | State                                       | Actions |
 * | ---------- | ------------------------------------------- | ------- |
 * | connection | connecting                                  | Reconnect |
 * | connection | connected, disabled                         | none |
 * | connection | reconnecting, needsAttention, unreachable   | the class's action (`ERROR_CLASSES`); Reconnect too, except for a sign-in or access review, whose button reconnects, and a changed host key |
 * | runtime    | needsUpdate, notInstalled                   | Open updates (`runtimeFix`) |
 * | runtime    | unchecked, running, notRunning, checkFailed | none |
 * | freshness  | any                                         | none: a link that is up reads the host again |
 * | survival   | any                                         | none: a fact about the host |
 *
 * The heading names the connection's fix when it has one, else the
 * runtime's.
 */
export function HostFixDialog({
  name,
  status,
  onReconnect,
  onVerifyIdentity,
  onEditHost,
  onOpenUpdates,
  onClose,
}: {
  name: string;
  status: HostStatusView;
  onReconnect: () => Promise<void>;
  /** Opens the host's Verify identity step, which connects as it opens. */
  onVerifyIdentity: () => void;
  onEditHost: () => void;
  /** Opens Updates and dependencies for this host, where its runtime updates. */
  onOpenUpdates: () => void;
  onClose: () => void;
}) {
  const connection = status.connection;
  const klass = "class" in connection ? connection.class : undefined;
  const copy = klass ? ERROR_CLASSES[klass] : undefined;
  const action = copy?.action;
  const runtime = runtimeFix(status.runtime);
  const openUpdates = action === "openUpdates" || runtime !== undefined;
  const [busy, setBusy] = useState(false);
  const [failure, setFailure] = useState<string>();
  const [requirements, setRequirements] = useState(false);
  const requirementsId = useId();
  const alive = useRef(true);
  useEffect(
    () => () => {
      alive.current = false;
    },
    [],
  );
  const reconnect = () => {
    setBusy(true);
    setFailure(undefined);
    onReconnect().then(
      () => {
        if (alive.current) onClose();
      },
      (error: unknown) => {
        if (!alive.current) return;
        setBusy(false);
        setFailure(error instanceof Error ? error.message : String(error));
      },
    );
  };
  // Sign-in and access are reviewed by connecting: the prompts and the
  // connect check ask the person, so the class's own button runs the
  // reconnect under the class's label.
  const reviews = action === "reviewSignIn" || action === "reviewPermission";
  // Reconnect stays wherever the link is not up, beside a class's own fix.
  // A changed host key goes to Verify identity only.
  const canReconnect =
    !reviews &&
    action !== "reviewHostKey" &&
    connection.kind !== "connected" &&
    connection.kind !== "disabled";
  const leave = (open: () => void) => () => {
    open();
    onClose();
  };
  return (
    <Dialog
      title={
        action
          ? `${HEADINGS[action]}: ${name}`
          : runtime
            ? `${runtime.heading}: ${name}`
            : `Connection: ${name}`
      }
      size="sm"
      onClose={onClose}
      footer={
        <>
          <Button onClick={onClose}>Close</Button>
          {action === "editJumpHosts" && <Button onClick={leave(onEditHost)}>Edit host</Button>}
          {openUpdates && <Button onClick={leave(onOpenUpdates)}>Open updates</Button>}
          {action === "showRequirements" && (
            <Button
              aria-expanded={requirements}
              aria-controls={requirementsId}
              onClick={() => setRequirements((open) => !open)}
            >
              {requirements ? "Hide requirements" : "Show requirements"}
            </Button>
          )}
          {action === "reviewHostKey" && (
            <Button variant="primary" onClick={leave(onVerifyIdentity)}>
              Verify identity
            </Button>
          )}
          {reviews && copy && (
            <Button variant="primary" busy={busy} onClick={reconnect}>
              {copy.label}
            </Button>
          )}
          {canReconnect && (
            <Button variant="primary" busy={busy} onClick={reconnect}>
              Reconnect
            </Button>
          )}
        </>
      }
    >
      <div className="flex flex-col gap-2 text-sm">
        {copy && <p>{copy.message}</p>}
        {runtime && action !== "openUpdates" && <p>{runtime.message}</p>}
        {action === "showRequirements" && requirements && (
          <PlatformRequirements id={requirementsId} onEditHost={leave(onEditHost)} />
        )}
        <HostStatusDetails status={status} />
        {failure && (
          <p role="alert" className="text-error">
            {failure}
          </p>
        )}
      </div>
    </Dialog>
  );
}

/**
 * What a host needs for its link to be watched. The app watches the SSH
 * link of a saved SSH host; a host saved with another protocol fails the
 * check with an unsupported platform. No other page lists these, so the fix
 * dialog shows them in place.
 */
function PlatformRequirements({ id, onEditHost }: { id: string; onEditHost: () => void }) {
  return (
    <section id={id} aria-label="Platform requirements" className="flex flex-col gap-2">
      <ul className="list-disc pl-5">
        <li>The host is saved with the SSH protocol.</li>
        <li>Telnet and Mosh hosts open terminals, but the app does not watch their link.</li>
      </ul>
      <p>To watch this host, edit it and choose SSH as its protocol, then reconnect.</p>
      <div>
        <Button onClick={onEditHost}>Edit host</Button>
      </div>
    </section>
  );
}

/**
 * A host's status on its axes, as Host tools and the fix dialog show it
 * (spec 2.4-R1, 2.4-R2): connection with attempt, next try and reason,
 * runtime, freshness and survival.
 */
export function HostStatusDetails({ status }: { status: HostStatusView }) {
  const connection = status.connection;
  const reason = "reason" in connection && connection.reason ? connection.reason : undefined;
  return (
    <dl
      aria-label="Connection status"
      className="grid grid-cols-[auto_1fr] gap-x-3 gap-y-1 text-xs"
    >
      <dt className="text-muted">Connection</dt>
      <dd>{connectionDetail(connection)}</dd>
      {reason && (
        <>
          <dt className="text-muted">Reason</dt>
          <dd className="font-mono break-words">{reason}</dd>
        </>
      )}
      <dt className="text-muted">Runtime</dt>
      <dd>{runtimeText(status.runtime)}</dd>
      <dt className="text-muted">Freshness</dt>
      <dd>{freshnessText(status)}</dd>
      <dt className="text-muted">Survives logout</dt>
      <dd>{knownText(status.survivesLogout)}</dd>
      <dt className="text-muted">Survives reboot</dt>
      <dd>{knownText(status.survivesReboot)}</dd>
    </dl>
  );
}
