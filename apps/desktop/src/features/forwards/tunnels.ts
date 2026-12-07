// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import type { ForwardSpec, ForwardState } from "@/ipc/index.ts";

import { opensToNetwork } from "./rules.ts";

const isLocal = (host: string) => ["localhost", "loopback", "127.0.0.1", "::1"].includes(host);
const address = (name: string, port: number) =>
  (name.includes(":") ? "[" + name + "]" : name) + ":" + port;

/** Show the active route while a saved edit is awaiting Apply. */
export function tunnelRoute(rule: ForwardSpec, host: string, state?: ForwardState) {
  const shape = state?.running ?? rule;
  const port = state?.port ?? shape.port;
  const listener = address(
    isLocal(shape.bind) ? "localhost" : shape.bind === "any" ? "*" : shape.bind,
    port,
  );
  if (shape.kind === "dynamic") return "SOCKS " + listener + " via " + host;
  const target = shape.toHost ?? "localhost";
  const destination = address(target, shape.toPort ?? 0);
  if (shape.kind === "remote") return address(host, port) + " → " + destination;
  return (
    listener +
    " → " +
    (isLocal(target) ? address(host, shape.toPort ?? 0) : host + " → " + destination)
  );
}

export function tunnelUrl(rule: ForwardSpec, state?: ForwardState) {
  if (state?.port == null) return undefined;
  const shape = state.running ?? rule;
  if (shape.kind === "dynamic" || (shape.kind === "remote" && !opensToNetwork(shape.bind)))
    return undefined;
  if (shape.kind === "remote" && ["any", "0.0.0.0", "::"].includes(shape.bind)) return undefined;
  const host = isLocal(shape.bind) || shape.bind === "any" ? "localhost" : shape.bind;
  return "http://" + address(host, state.port);
}

export function pendingChanges(rule: ForwardSpec, state?: ForwardState): boolean {
  const active = state?.running;
  return (
    !!active &&
    (active.kind !== rule.kind ||
      active.bind !== rule.bind ||
      active.port !== rule.port ||
      active.toHost !== (rule.toHost ?? null) ||
      active.toPort !== (rule.toPort ?? null))
  );
}

export function validPort(value: string) {
  return /^\d{1,5}$/.test(value) && Number(value) >= 1 && Number(value) <= 65535;
}
