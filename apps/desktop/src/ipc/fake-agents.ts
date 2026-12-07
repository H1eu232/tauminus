// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

// An in-memory Agents list for the e2e build and the unit tests. It keeps
// the rules of the backend that the view depends on: every start is a
// session of its own and two never merge, a lost link marks a host's rows
// stale and removes none, a host where nothing reports status lists its
// sessions as Unknown and says so, at most 64 sessions are attached at
// once, and the list streams every row first, then one change per update.

import {
  type AgentKeyView,
  type AgentListEventView,
  type AgentRowView,
  type AgentsClient,
  type AgentStartView,
  agentKeyId,
} from "./agents.ts";
import type { AgentCapabilitiesView, ErrorCode, HostFamilyView } from "./bindings.ts";
import { SessionCommandError } from "./sessions.ts";
import { createFakeAgentSession } from "./fake-runtime.ts";

/** Sessions attached at once, as the backend caps them. */
export const MAX_ATTACHED = 64;

/** What the backend says of a host where nothing reports status. */
export const NOTHING_TRACKED =
  "Nothing reports agent status on this host: the sessions Tauminus started or attached are listed, as Unknown";
export const HOOKS_TRACKED = "Hook events report status on this host";

const INSTANCE = "tmux:4242:1700000000";

function failure(code: ErrorCode, message: string): SessionCommandError {
  return new SessionCommandError({ code, message });
}

export class FakeAgents implements AgentsClient {
  readonly #createSession: typeof createFakeAgentSession | undefined;
  constructor(createSession?: typeof createFakeAgentSession) {
    this.#createSession = createSession;
  }
  readonly #rows = new Map<string, AgentRowView>();
  readonly #listeners = new Set<(event: AgentListEventView) => void>();
  /** Hosts whose hooks report; `null` is this computer. */
  readonly #hooks = new Set<string | null>();
  #next = 0;
  now = 1_700_000_000_000;
  /** Every start asked for, in order, and every cancel. */
  readonly starts: AgentStartView[] = [];
  readonly cancels: AgentKeyView[] = [];
  capabilityRows: AgentCapabilitiesView[] = [];

  /** Fake terminal streams have no native agent attachment. */
  gateInput() {
    return { kind: "allowed" } as const;
  }

  reset(): void {
    this.#rows.clear();
    this.#listeners.clear();
    this.#hooks.clear();
    this.#next = 0;
    this.starts.length = 0;
    this.cancels.length = 0;
  }

  capabilities(_family?: HostFamilyView): Promise<AgentCapabilitiesView[]> {
    return Promise.resolve(this.capabilityRows);
  }

  start(request: AgentStartView): Promise<AgentKeyView> {
    this.starts.push(request);
    return Promise.resolve(this.#add(request, null));
  }

  openPlain(request: AgentStartView): AgentKeyView {
    this.starts.push(request);
    return this.#add(request, null, true);
  }

  list(onEvent: (event: AgentListEventView) => void): Promise<() => void> {
    this.#listeners.add(onEvent);
    onEvent({ kind: "rows", rows: [...this.#rows.values()] });
    return Promise.resolve(() => {
      this.#listeners.delete(onEvent);
    });
  }

  cancel(key: AgentKeyView): Promise<void> {
    this.#row(key);
    this.cancels.push(key);
    return Promise.resolve();
  }

  resume(key: AgentKeyView): Promise<AgentKeyView> {
    const row = this.#row(key);
    if (row.cli === null || row.conversation === null) {
      return Promise.reject(failure("not_allowed", "this session has no conversation to resume"));
    }
    const request: AgentStartView = {
      hostId: key.hostId,
      cli: row.cli,
      args: [],
      projectId: row.projectId,
      folder: null,
      executable: null,
    };
    this.starts.push(request);
    return Promise.resolve(this.#add(request, row.conversation));
  }

  seen(key: AgentKeyView): Promise<void> {
    this.#change(key, { unseen: false });
    return Promise.resolve();
  }

  /** Hook events report status on `hostId` from now on. */
  trackHooks(hostId: string | null): void {
    this.#hooks.add(hostId);
    for (const row of this.#rows.values()) {
      if (row.key.hostId === hostId) this.#change(row.key, { tracked: HOOKS_TRACKED });
    }
  }

  /** Evidence arrived for `key`: the fields it changed. */
  report(key: AgentKeyView, patch: Partial<AgentRowView>): void {
    this.#change(key, { stale: false, changedMs: this.now, ...patch });
  }

  /** The link to `hostId` was lost: its rows are stale, and none goes. */
  loseLink(hostId: string | null): void {
    for (const row of this.#rows.values()) {
      if (row.key.hostId === hostId) this.#change(row.key, { stale: true });
    }
  }

  /** Attaches `key`; past {@link MAX_ATTACHED} it is refused with the cap. */
  attach(key: AgentKeyView): void {
    const row = this.#row(key);
    if (row.attached) return;
    const attached = [...this.#rows.values()].filter((each) => each.attached).length;
    if (attached >= MAX_ATTACHED) {
      throw failure(
        "limit_reached",
        `at most ${MAX_ATTACHED} agent sessions can be attached at once: detach one first`,
      );
    }
    this.#change(key, { attached: true });
  }

  /** The stream of `key` ended: the row stays, stale. */
  detach(key: AgentKeyView): void {
    this.#change(key, { attached: false, stale: true });
  }

  /** The runtime confirmed the session is gone. */
  remove(key: AgentKeyView): void {
    this.#row(key);
    this.#rows.delete(agentKeyId(key));
    this.#emit({ kind: "removed", key });
  }

  rows(): AgentRowView[] {
    return [...this.#rows.values()];
  }

  #add(request: AgentStartView, conversation: string | null, plain = false): AgentKeyView {
    this.#next += 1;
    const key = plain
      ? { hostId: request.hostId, instance: "plain:" + this.#next, runtimeId: "pty" }
      : request.hostId && this.#createSession
        ? this.#createSession(request.hostId, request.cli, request.folder)
        : { hostId: request.hostId, instance: INSTANCE, runtimeId: `$${this.#next}` };
    const hooks = this.#hooks.has(request.hostId);
    const row: AgentRowView = {
      key,
      cli: request.cli,
      projectId: request.projectId,
      activity: plain || hooks ? "starting" : "unknown",
      inputKind: null,
      result: null,
      source: null,
      stale: false,
      changedMs: this.now,
      attached: plain,
      unseen: false,
      conversation,
      tracked: hooks ? HOOKS_TRACKED : NOTHING_TRACKED,
    };
    this.#rows.set(agentKeyId(key), row);
    this.#emit({ kind: "row", row });
    return key;
  }

  #row(key: AgentKeyView): AgentRowView {
    const row = this.#rows.get(agentKeyId(key));
    if (!row) throw failure("not_found", "no agent session has this key");
    return row;
  }

  #change(key: AgentKeyView, patch: Partial<AgentRowView>): void {
    const row = { ...this.#row(key), ...patch, key: this.#row(key).key };
    this.#rows.set(agentKeyId(key), row);
    this.#emit({ kind: "row", row });
  }

  #emit(event: AgentListEventView): void {
    for (const listener of this.#listeners) listener(event);
  }
}

export const fakeAgents = new FakeAgents(createFakeAgentSession);
