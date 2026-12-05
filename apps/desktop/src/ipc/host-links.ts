// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { Channel } from "@tauri-apps/api/core";

import {
  type CommandError,
  type ConnectionView,
  type ErrorClassView,
  type FreshnessView,
  type KnownView,
  type LinkView,
  type HostRuntimeView,
  commands,
} from "./bindings.ts";
import { type PromptHandler, SessionCommandError, promptChannel } from "./sessions.ts";

export type { ConnectionView, ErrorClassView, FreshnessView, HostRuntimeView, KnownView, LinkView };

export interface HostLinkClient {
  subscribe(
    id: string,
    status: (value: LinkView) => void,
    failed: (error: unknown) => void,
  ): () => void;
  reconnect(id: string, prompt: PromptHandler): Promise<void>;
  cancel(id: string): Promise<void>;
  disable(id: string, disabled: boolean): Promise<void>;
}

interface Listener {
  status: (value: LinkView) => void;
  failed: (error: unknown) => void;
}

interface Stream {
  readonly listeners: Set<Listener>;
  readonly registration: Promise<number>;
  current?: LinkView;
  error?: { reason: unknown };
}

async function unwrap<T>(
  call: Promise<{ status: "ok"; data: T } | { status: "error"; error: CommandError }>,
): Promise<T> {
  const result = await call;
  if (result.status === "error") throw new SessionCommandError(result.error);
  return result.data;
}

const streams = new Map<string, Stream>();

export const tauriHostLinks: HostLinkClient = {
  subscribe(id, status, failed) {
    const listener = { status, failed };
    let stream = streams.get(id);
    if (stream) {
      stream.listeners.add(listener);
      if (stream.current) status(stream.current);
      if (stream.error) failed(stream.error.reason);
    } else {
      const channel = new Channel<LinkView>();
      const registration = unwrap(commands.linkStatus(id, channel));
      const created: Stream = { listeners: new Set([listener]), registration };
      stream = created;
      streams.set(id, created);
      channel.onmessage = (value) => {
        if (streams.get(id) !== created) return;
        if (value.kind === "removed") streams.delete(id);
        created.current = value;
        for (const watcher of created.listeners) watcher.status(value);
      };
      void registration.catch((reason: unknown) => {
        created.error = { reason };
        for (const watcher of created.listeners) watcher.failed(reason);
      });
    }
    const subscribed = stream;
    return () => {
      if (!subscribed.listeners.delete(listener) || subscribed.listeners.size > 0) return;
      if (streams.get(id) === subscribed) streams.delete(id);
      void subscribed.registration.then(
        async (token) => {
          try {
            await unwrap(commands.linkStatusRelease(id, token));
          } catch (error) {
            console.warn("link status cleanup failed", error);
          }
        },
        () => {},
      );
    };
  },
  async reconnect(id, prompt) {
    await unwrap(commands.linkReconnect(id, promptChannel(prompt)));
  },
  async cancel(id) {
    await unwrap(commands.linkCancel(id));
  },
  async disable(id, disabled) {
    await unwrap(commands.linkDisable(id, disabled));
  },
};
