// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import type {
  ConnectionView,
  FreshnessView,
  HostLinkClient,
  HostRuntimeView,
  LinkView,
} from "./host-links.ts";
import { type SessionClient, SessionCommandError } from "./sessions.ts";

interface FakeLink {
  status: LinkView;
  listeners: Set<(status: LinkView) => void>;
  retry: ReturnType<typeof setTimeout> | undefined;
}

const hosts = new Map<string, FakeLink>();

/**
 * A status as the backend's tracker builds it: live while a fresh state is
 * in, cached from the moment it left that, and never read before the first.
 */
function view(previous: LinkView, connection: ConnectionView, runtime?: HostRuntimeView): LinkView {
  const before = previous.kind === "status" ? previous : undefined;
  const live = connection.kind === "connected" && runtime?.kind === "running";
  const was = before?.freshness ?? { kind: "neverRead" };
  const freshness: FreshnessView = live
    ? { kind: "live", atMs: Date.now() }
    : was.kind === "live"
      ? { kind: "cached", atMs: Date.now() }
      : was;
  return {
    kind: "status",
    connection,
    runtime: runtime ?? before?.runtime ?? { kind: "unchecked" },
    freshness,
    runtimes: [],
    survivesLogout: "unknown",
    survivesReboot: "unknown",
  };
}

function connectionOf(link: FakeLink): ConnectionView["kind"] | undefined {
  return link.status.kind === "status" ? link.status.connection.kind : undefined;
}

function linkFor(id: string): FakeLink {
  const current = hosts.get(id);
  if (current) return current;
  const link: FakeLink = {
    status: view({ kind: "removed" }, { kind: "connecting", syncing: false }),
    listeners: new Set(),
    retry: undefined,
  };
  hosts.set(id, link);
  return link;
}

function publish(link: FakeLink, connection: ConnectionView, runtime?: HostRuntimeView): void {
  clearTimeout(link.retry);
  link.retry = undefined;
  link.status = view(link.status, connection, runtime);
  for (const listener of link.listeners) listener(link.status);
}

/** Connected, but the host's state is not readable: the runtime axis says why. */
function restored(link: FakeLink): void {
  publish(
    link,
    { kind: "connected" },
    { kind: "checkFailed", reason: "Current remote state is unavailable." },
  );
}

export const fakeHostLinks: HostLinkClient = {
  subscribe(id, listener) {
    const link = linkFor(id);
    link.listeners.add(listener);
    listener(link.status);
    return () => link.listeners.delete(listener);
  },
  async reconnect(id) {
    const link = linkFor(id);
    if (connectionOf(link) !== "disabled") restored(link);
  },
  async cancel(id) {
    publish(linkFor(id), {
      kind: "unreachable",
      sinceMs: Date.now(),
      reason: "Connection cancelled",
      class: "networkOrDns",
    });
  },
  async disable(id, disabled) {
    publish(linkFor(id), disabled ? { kind: "disabled" } : { kind: "connecting", syncing: false });
  },
};

export function observeFakeSessions(sessions: SessionClient): SessionClient {
  return {
    ...sessions,
    async open(spec, size, events) {
      if (spec.kind !== "host" && spec.kind !== "runtime" && spec.kind !== "runtime-new") {
        return sessions.open(spec, size, events);
      }
      const link = linkFor(spec.hostId);
      if (connectionOf(link) === "disabled") {
        throw new SessionCommandError({ code: "not_allowed", message: "This host is disabled" });
      }
      const session = await sessions.open(spec, size, {
        ...events,
        onExit: (code, lost) => {
          if (lost && connectionOf(link) !== "disabled") {
            publish(link, {
              kind: "reconnecting",
              attempt: 1,
              retryAtMs: Date.now() + 500,
              reason: "The SSH link stopped answering",
              class: "timeout",
            });
            link.retry = setTimeout(() => restored(link), 500);
          }
          events.onExit(code, lost);
        },
      });
      if (connectionOf(link) === "connecting") restored(link);
      return session;
    },
  };
}
