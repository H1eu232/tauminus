// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

// Host link statuses for tests, as the backend's status tracker sends them.

import type { ConnectionView, FreshnessView, HostRuntimeView, LinkView } from "@/ipc/index.ts";

function status(
  connection: ConnectionView,
  freshness: FreshnessView,
  runtime: HostRuntimeView = { kind: "unchecked" },
  runtimes: string[] = [],
): LinkView {
  return {
    kind: "status",
    connection,
    runtime,
    freshness,
    runtimes,
    survivesLogout: "unknown",
    survivesReboot: "unknown",
  };
}

/** Connected, with the host's state read at `atMs` and the runtimes it confirmed running. */
export function connectedLink(runtimes: string[] = [], atMs: number | null = 0): LinkView {
  return status(
    { kind: "connected" },
    { kind: "live", atMs },
    runtimes.length > 0 ? { kind: "running", version: null } : { kind: "unchecked" },
    runtimes,
  );
}

/** Connected, but the host's state could not be read. */
export function stateUnavailableLink(reason: string): LinkView {
  return status({ kind: "connected" }, { kind: "neverRead" }, { kind: "checkFailed", reason });
}

/** Connecting for the first time. */
export function connectingLink(): LinkView {
  return status({ kind: "connecting", syncing: false }, { kind: "neverRead" });
}

/** Connected and live, with the runtime axis reporting that `name` needs an update. */
export function needsUpdateLink(
  name: string,
  version: string | null,
  reason: string | null,
  atMs: number | null = null,
): LinkView {
  return status(
    { kind: "connected" },
    { kind: "live", atMs },
    { kind: "needsUpdate", name, version, reason },
  );
}

/** Lost, and trying again at `retryAtMs` when it is known. */
export function reconnectingLink(attempt: number, retryAtMs: number | null): LinkView {
  return status(
    {
      kind: "reconnecting",
      attempt,
      retryAtMs,
      reason: "The SSH link stopped answering",
      class: "timeout",
    },
    { kind: "neverRead" },
  );
}

/** Unreachable since `sinceMs`. */
export function unreachableLink(sinceMs: number, reason: string): LinkView {
  return status(
    { kind: "unreachable", sinceMs, reason, class: "networkOrDns" },
    { kind: "neverRead" },
  );
}
