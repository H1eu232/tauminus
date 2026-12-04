// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { useCallback, useEffect, useRef, useState } from "react";

import { Button } from "@/design/Button.tsx";
import { Dialog } from "@/design/Dialog.tsx";
import { PromptDialog } from "@/features/ssh/PromptDialog.tsx";
import type { AnswerSpec, HostLinkClient, LinkView, PromptKind } from "@/ipc/index.ts";

import {
  ERROR_CLASSES,
  type HostStatusView,
  connectionDetail,
  rowStatus,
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
 * attention when the user must fix something, and the word Disabled.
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
  switch (row.kind) {
    case "reconnect":
      return (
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
 * The fix for a host that needs attention (spec 2.4-R2, 4.3-R1). A changed
 * host key opens this review, never a toast; the Verify identity step of
 * Add host replaces the key review when it lands.
 */
export function HostFixDialog({
  name,
  status,
  onReconnect,
  onEditHost,
  onClose,
}: {
  name: string;
  status: HostStatusView;
  onReconnect: () => Promise<void>;
  onEditHost: () => void;
  onClose: () => void;
}) {
  const connection = status.connection;
  const klass = "class" in connection ? connection.class : undefined;
  const copy = klass ? ERROR_CLASSES[klass] : undefined;
  const action = copy?.action ?? "reconnect";
  const [busy, setBusy] = useState(false);
  const [failure, setFailure] = useState<string>();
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
  const canConnect =
    action === "reconnect" ||
    action === "reviewSignIn" ||
    action === "reviewHostKey" ||
    action === "reviewPermission";
  return (
    <Dialog
      title={`${HEADINGS[action]}: ${name}`}
      size="sm"
      onClose={onClose}
      footer={
        <>
          <Button onClick={onClose}>Close</Button>
          {action === "editJumpHosts" && (
            <Button
              variant="primary"
              onClick={() => {
                onEditHost();
                onClose();
              }}
            >
              Edit host
            </Button>
          )}
          {canConnect && (
            <Button variant="primary" busy={busy} onClick={reconnect}>
              Review and connect
            </Button>
          )}
        </>
      }
    >
      <div className="flex flex-col gap-2 text-sm">
        {copy && <p>{copy.message}</p>}
        {"reason" in connection && connection.reason && (
          <p className="font-mono text-xs break-words text-muted">{connection.reason}</p>
        )}
        {failure && (
          <p role="alert" className="text-error">
            {failure}
          </p>
        )}
      </div>
    </Dialog>
  );
}
