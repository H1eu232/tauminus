// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

// Forwarding in memory for end-to-end tests. Only the `e2e` build loads it.
// A rule named `busy` fails to start, as a port already in use would. A
// rule named `down` runs, and its destination does not answer.

import type {
  FakeRules,
  ForwardShape,
  ForwardSpec,
  ForwardState,
  ForwardsClient,
  ServiceSpec,
} from "./forwards.ts";
import { SessionCommandError } from "./sessions.ts";

const key = (host: string, rule: string) => `${host}\u0000${rule}`;

/** Probes of one rule come at most this often, in milliseconds. */
const PROBE_FLOOR = 2000;
/** Longest rule name, in characters. */
const MAX_LABEL = 128;

const BUSY_MESSAGE = "could not listen on 127.0.0.1:1080: address in use";

const isLoopback = (bind: string) =>
  bind === "loopback" || bind === "localhost" || bind === "::1" || bind.startsWith("127.");

const shapeOf = (spec: ForwardSpec): ForwardShape => ({
  kind: spec.kind,
  bind: spec.bind,
  port: spec.port,
  toHost: spec.toHost ?? null,
  toPort: spec.toPort ?? null,
});

/**
 * A copy of `original` under `id` with a free name, `<name> copy` then
 * `<name> copy 2` and so on, that does not start with the host. As the
 * domain's `ForwardRule::duplicate`.
 */
export function duplicateRule(
  original: ForwardSpec,
  rules: readonly ForwardSpec[],
  id: string,
): ForwardSpec {
  const base = Array.from(original.label)
    .slice(0, MAX_LABEL - 8)
    .join("");
  let name = `${base} copy`;
  for (let n = 2; rules.some((r) => r.label === name); n += 1) name = `${base} copy ${n}`;
  return { ...original, id, label: name, autoStart: false };
}

export function fakeForwards(
  ruleLabel: (host: string, rule: string) => string,
  saved?: FakeRules,
): ForwardsClient {
  const states = new Map<string, ForwardState>();
  const lastProbe = new Map<string, number>();
  let nextPort = 41_000;
  let nextCopy = 1;
  const occupied = new Map<string, number>();

  const spec = (host: string, rule: string) => saved?.list(host).find((r) => r.id === rule);
  const answer = (host: string, rule: string): ServiceSpec =>
    ruleLabel(host, rule) === "down"
      ? { state: "notResponding", at: Date.now(), cause: "connection refused" }
      : { state: "answering", at: Date.now(), cause: null };
  const isBusy = (host: string, rule: string) => {
    if (ruleLabel(host, rule) !== "busy") return false;
    const port = spec(host, rule)?.port ?? 1080;
    const id = key(host, rule);
    if (!occupied.has(id)) occupied.set(id, port);
    return port === occupied.get(id);
  };
  const fail = (host: string, rule: string, code: "port_in_use", message: string) => {
    const failure: ForwardState["failure"] = {
      kind: "portInUse",
      message,
      port: occupied.get(key(host, rule)) ?? 1080,
      owner: null,
      suggestion:
        (occupied.get(key(host, rule)) ?? 1080) < 65535
          ? (occupied.get(key(host, rule)) ?? 1080) + 1
          : null,
    };
    const running = states.get(key(host, rule));
    if (running?.port != null) {
      // The old tunnel keeps running, with the failure beside it.
      states.set(key(host, rule), { ...running, failure });
    } else {
      states.set(key(host, rule), {
        host,
        rule,
        port: null,
        starting: false,
        open: 0,
        resets: 0,
        total: 0,
        ended: message,
        transportConnected: false,
        phase: "failed",
        failure,
        service: { state: "notChecked", at: null, cause: null },
        running: null,
        exposed: false,
        applying: false,
      });
    }
    return new SessionCommandError({ code, message });
  };
  /** A tunnel that became active: its first probe runs at once. */
  const activate = (host: string, rule: string, port: number) => {
    const current = spec(host, rule);
    const running = current ? shapeOf(current) : null;
    states.set(key(host, rule), {
      host,
      rule,
      port,
      starting: false,
      open: 0,
      total: 0,
      resets: 0,
      ended: null,
      transportConnected: true,
      phase: "active",
      failure: null,
      service: answer(host, rule),
      running,
      exposed: running !== null && !isLoopback(running.bind),
      applying: false,
    });
    lastProbe.set(key(host, rule), performance.now());
    return port;
  };

  return {
    status: () => Promise.resolve([...states.values()]),
    start: (host, rule) => {
      if (isBusy(host, rule)) {
        return Promise.reject(fail(host, rule, "port_in_use", BUSY_MESSAGE));
      }
      // Running keeps running as it started, whatever was saved since.
      const running = states.get(key(host, rule));
      if (running?.port != null) return Promise.resolve(running.port);
      const requested = spec(host, rule)?.port;
      return Promise.resolve(activate(host, rule, requested || nextPort++));
    },
    apply: (host, rule) => {
      if (isBusy(host, rule)) {
        return Promise.reject(fail(host, rule, "port_in_use", BUSY_MESSAGE));
      }
      const running = states.get(key(host, rule));
      if (running?.port == null) return Promise.resolve(activate(host, rule, nextPort++));
      // The saved bind and port take over; port 0 gets a new port each time.
      const wanted = spec(host, rule)?.port;
      const port = wanted === undefined || wanted === 0 ? nextPort++ : wanted;
      return Promise.resolve(activate(host, rule, port));
    },
    check: (host, rule) => {
      const running = states.get(key(host, rule));
      if (running?.port == null) {
        return Promise.reject(
          new SessionCommandError({ code: "not_allowed", message: "the tunnel is not running" }),
        );
      }
      const now = performance.now();
      const last = lastProbe.get(key(host, rule));
      // Inside the floor the answer held comes back and nothing is sent.
      if (last !== undefined && now - last < PROBE_FLOOR) return Promise.resolve(running.service);
      lastProbe.set(key(host, rule), now);
      const service = answer(host, rule);
      states.set(key(host, rule), { ...running, service });
      return Promise.resolve(service);
    },
    duplicate: async (host, rule) => {
      const rules = saved?.list(host) ?? [];
      const original = rules.find((r) => r.id === rule);
      if (!saved || !original) {
        throw new SessionCommandError({
          code: "invalid_argument",
          message: `no forwarding rule ${rule}`,
        });
      }
      const copy = duplicateRule(original, rules, `copy${nextCopy++}`);
      await saved.save(host, [...rules, copy]);
      return copy;
    },
    stop: (host, rule) => {
      const running = states.get(key(host, rule))?.port != null;
      states.delete(key(host, rule));
      lastProbe.delete(key(host, rule));
      return Promise.resolve(running);
    },
  };
}
