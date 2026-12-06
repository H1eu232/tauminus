// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { ERROR_CLASSES, errorClassOf } from "@/features/hosts/host-status.ts";
import type { ErrorClassView, ErrorCode } from "@/ipc/index.ts";

interface PaneFailureProps {
  target: string;
  code: ErrorCode | undefined;
  /** The class the backend named; without it, the code's usual class. */
  errorClass?: ErrorClassView | undefined;
  message: string;
  onRetry: () => void;
  docked?: boolean;
  /** Starts a new session in place of one that is gone; an explicit choice. */
  onNewSession?: () => void;
  /** Opens the vault, then retries; for a host whose identity is in it. */
  onUnlockVault?: (retry: () => void) => void;
  /** Shows what another device changed, then retries once it is accepted. */
  onReview?: (retry: () => void) => void;
  /** Reads the host's sessions again, to see what an unconfirmed request did. */
  onRescan?: () => void;
  /**
   * Opens where the host's runtime is installed or updated: for a tmux that
   * is missing or too old to use.
   */
  onFixRuntime?: () => void;
  /**
   * The pane attaches a session already on the host, which a failed tmux
   * client leaves there, and does not create one.
   */
  sessionOnHost?: boolean;
  /**
   * The session is a Herdr one: its check ran the Herdr command, which starts
   * a stopped core, and a new session in its place is a tmux one.
   */
  herdr?: boolean;
}

/**
 * Why a pane's connection failed, by error class (spec 4.3), and what to do
 * next. A changed or revoked host key offers no way around it.
 */
export function PaneFailure({
  target,
  code,
  errorClass,
  message,
  onRetry,
  docked = false,
  onNewSession,
  onUnlockVault,
  onReview,
  onRescan,
  onFixRuntime,
  sessionOnHost = false,
  herdr = false,
}: PaneFailureProps) {
  const klass = errorClass ?? errorClassOf(code);
  const danger = klass === "hostKey";
  // A session that is gone cannot be attached by trying again.
  const gone = code === "session_changed" || code === "session_gone";
  // A request was sent and its result is not known: it is never sent again by
  // trying, and a rescan of the host's sessions decides.
  const unconfirmed = code === "unconfirmed";
  return (
    <div
      className={
        docked
          ? "border-t border-line bg-background p-2"
          : "absolute inset-0 flex items-center justify-center bg-background p-4"
      }
    >
      <div
        role="alert"
        data-class={klass}
        className={`w-[min(560px,100%)] rounded-lg border p-4 text-sm ${
          danger ? "border-red-500/60 bg-red-500/10" : "border-current/15"
        }`}
      >
        <h2 className="mb-2 font-semibold">{heading(code, klass, target, sessionOnHost)}</h2>
        {klass && <p className="mb-2">{ERROR_CLASSES[klass].message}</p>}
        <p className="mb-2 opacity-80">
          {(herdr && herdrAdvice(code)) || advice(code, klass, sessionOnHost)}
        </p>
        <p className="mb-4 font-mono text-xs break-words opacity-70">{message}</p>
        {code === "vault_locked" && onUnlockVault && (
          <button
            type="button"
            onClick={() => onUnlockVault(onRetry)}
            className="btn btn-primary mr-2"
          >
            Unlock the vault
          </button>
        )}
        {code === "needs_review" && onReview && (
          <button type="button" onClick={() => onReview(onRetry)} className="btn btn-primary mr-2">
            Review the change
          </button>
        )}
        {klass === "runtimeNeedsUpdate" && onFixRuntime && (
          <button type="button" onClick={onFixRuntime} className="btn btn-primary mr-2">
            Update the runtime
          </button>
        )}
        {code === "runtime_missing" && onFixRuntime && (
          <button type="button" onClick={onFixRuntime} className="btn btn-primary mr-2">
            Install tmux
          </button>
        )}
        {unconfirmed && onRescan && (
          <button type="button" onClick={onRescan} className="btn btn-primary">
            Rescan sessions
          </button>
        )}
        {!danger && !gone && !unconfirmed && (
          <button type="button" onClick={onRetry} className="btn">
            {code === "check_failed" ? "Retry" : "Try again"}
          </button>
        )}
        {gone && onNewSession && (
          <button type="button" onClick={onNewSession} className="btn btn-primary">
            {herdr ? "New tmux session" : "New session"}
          </button>
        )}
      </div>
    </div>
  );
}

function heading(
  code: ErrorCode | undefined,
  klass: ErrorClassView | undefined,
  target: string,
  sessionOnHost: boolean,
): string {
  // One code covers several classes: the class names the cause.
  if (code === "connect_failed" && klass === "timeout") return `${target} did not answer in time`;
  if (code === "connect_failed" && klass === "proxyOrJump") {
    return `Could not reach ${target} through its jump host`;
  }
  if (klass === "runtimeNeedsUpdate") return `The runtime on ${target} needs an update`;
  switch (code) {
    case "host_key_changed":
      return `Warning: the host key for ${target} has changed`;
    case "host_key_revoked":
      return `The host key for ${target} is revoked`;
    case "auth_failed":
      return `Could not sign in to ${target}`;
    case "secret_unavailable":
      return `Could not read the secret to sign in to ${target}`;
    case "cancelled":
      return `Connection to ${target} cancelled`;
    case "connect_failed":
      return `Could not reach ${target}`;
    case "vault_locked":
      return `Unlock the vault to sign in to ${target}`;
    case "needs_review":
      return `Another device changed ${target}`;
    case "session_changed":
      return `This session is gone from ${target}`;
    case "session_gone":
      return `This session has ended on ${target}`;
    case "check_failed":
      return `Cannot check the sessions on ${target}`;
    case "unconfirmed":
      return `Not confirmed on ${target}`;
    case "runtime_missing":
      return `tmux is not installed on ${target}`;
    case "runtime_failed":
      return sessionOnHost
        ? `tmux on ${target} did not attach this session`
        : `tmux on ${target} did not start this session`;
    case "unsupported":
      return `${target} cannot open this session here`;
    default:
      return `Could not connect to ${target}`;
  }
}

/**
 * What a failed Herdr attach says in place of `advice`: its check ran the
 * Herdr command, which may have started a stopped core (ADR 0044), and a new
 * session is a tmux one. None for the failures of the connection itself.
 */
function herdrAdvice(code: ErrorCode | undefined): string | undefined {
  const started =
    "The Herdr command starts a stopped Herdr core, so the check may have started one.";
  switch (code) {
    case "check_failed":
      return `The tab stays here with what it showed. Nothing was attached. ${started} Retry runs it again.`;
    case "session_changed":
    case "session_gone":
      return `The tab stays here. Nothing was attached. ${started} A new tmux session is yours to start.`;
    default:
      return undefined;
  }
}

function advice(
  code: ErrorCode | undefined,
  klass: ErrorClassView | undefined,
  sessionOnHost: boolean,
): string {
  if (code === "connect_failed" && klass === "timeout") {
    return "The host was reached but did not finish the SSH sign-in in time. Check that it is up and not overloaded, then try again.";
  }
  if (code === "connect_failed" && klass === "proxyOrJump") {
    return "A jump host or proxy refused to pass the connection on. Check the jump hosts in this host's settings.";
  }
  if (klass === "runtimeNeedsUpdate") {
    return "The host's tmux is older than Tauminus supports. Nothing was attached or created. Update it on the host, then try again.";
  }
  switch (code) {
    case "host_key_changed":
      return (
        "Someone may be intercepting this connection, or the host was reinstalled. Tauminus will not " +
        "connect. Confirm the new fingerprint with the host's administrator, then remove the old " +
        "entry from the known_hosts file named below."
      );
    case "host_key_revoked":
      return "The key this host presented is marked @revoked in known_hosts. Tauminus will not connect.";
    case "auth_failed":
      return "Check the user name, and that your key is loaded in ssh-agent or listed for this host.";
    case "secret_unavailable":
      return "The identity reads it from a password manager, which did not give it, so that secret was not sent. Sign in to the manager as below, then try again.";
    case "cancelled":
      return "Nothing was sent to the server.";
    case "connect_failed":
      return "Check the host name and port, your network, and any proxy or jump host.";
    case "vault_locked":
      return "This host signs in with an identity kept in the vault.";
    case "needs_review":
      return "Sync brought a change to how this host connects. Nothing was sent; check what it runs and accept it first.";
    case "session_changed":
      return "The tab stays here. Nothing was attached and nothing was created. A new session is yours to start.";
    case "session_gone":
      return "The tab stays here. Nothing was created. A new session is yours to start.";
    case "check_failed":
      return "The tab stays here with what it showed. Nothing was attached or created; try the check again.";
    case "unconfirmed":
      return "The request was sent, and the link ended before the host answered, so it may have run. Nothing is sent again. Rescan the sessions to see what the host has.";
    case "runtime_missing":
      return "Sessions on this host run in tmux, which is missing or not on the login shell's PATH. Nothing was attached or created. Install tmux 3.2 or later on the host, then try again.";
    case "runtime_failed":
      return sessionOnHost
        ? "tmux is installed there, but its client ended while the session was set up. The session is on the host: Try again attaches it, and creates nothing."
        : "tmux is installed there, but its client ended while the session was set up. Nothing was created; Try again starts it again.";
    case "unsupported":
      return "Nothing was attached or created. The reason is below.";
    default:
      return "The server or a proxy ended the connection unexpectedly.";
  }
}
