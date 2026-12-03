// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import type { HostLinkClient, LinkView } from "./host-links.ts";
import { type SessionClient, SessionCommandError } from "./sessions.ts";

interface FakeLink {
  status: LinkView;
  listeners: Set<(status: LinkView) => void>;
  retry: ReturnType<typeof setTimeout> | undefined;
}

const hosts = new Map<string, FakeLink>();

function linkFor(id: string): FakeLink {
  const current = hosts.get(id);
  if (current) return current;
  const link: FakeLink = { status: { kind: "idle" }, listeners: new Set(), retry: undefined };
  hosts.set(id, link);
  return link;
}

function publish(link: FakeLink, status: LinkView): void {
  clearTimeout(link.retry);
  link.retry = undefined;
  link.status = status;
  for (const listener of link.listeners) listener(status);
}

function restored(link: FakeLink): void {
  publish(link, { kind: "stateUnavailable", reason: "Current remote state is unavailable." });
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
    if (link.status.kind !== "disabled") restored(link);
  },
  async cancel(id) {
    publish(linkFor(id), {
      kind: "unreachable",
      sinceMs: Date.now(),
      reason: "Connection cancelled",
    });
  },
  async disable(id, disabled) {
    publish(linkFor(id), { kind: disabled ? "disabled" : "idle" });
  },
};

export function observeFakeSessions(sessions: SessionClient): SessionClient {
  return {
    ...sessions,
    async open(spec, size, events) {
      if (spec.kind !== "host" && spec.kind !== "tmux") return sessions.open(spec, size, events);
      const link = linkFor(spec.hostId);
      if (link.status.kind === "disabled") {
        throw new SessionCommandError({ code: "not_allowed", message: "This host is disabled" });
      }
      const session = await sessions.open(spec, size, {
        ...events,
        onExit: (code, lost) => {
          if (lost && link.status.kind !== "disabled") {
            publish(link, { kind: "reconnecting", attempt: 1, retryAtMs: Date.now() + 500 });
            link.retry = setTimeout(() => restored(link), 500);
          }
          events.onExit(code, lost);
        },
      });
      if (link.status.kind === "idle") restored(link);
      return session;
    },
  };
}
