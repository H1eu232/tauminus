// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import type { ForwardKindSpec, ForwardSpec } from "@/ipc/index.ts";

import { isHostName, isIpAddress } from "@/features/hosts/add-host.ts";

/** Most rules one host keeps, as `MAX_FORWARDS` in tauminus-domain. */
export const MAX_FORWARDS = 64;
/** Longest rule name, in code points, as `MAX_LABEL` in tauminus-domain. */
const MAX_LABEL = 128;
/** The bind words `BindAddress::parse` takes besides an IP address. */
const BIND_WORDS = new Set(["loopback", "localhost", "any"]);

/** One rule as the host editor holds it: text fields, checked on save. */
export interface RuleRow {
  /** Keys the row in a list while it has no id. */
  readonly uid: number;
  /** `null` for a rule not saved yet. */
  id: string | null;
  label: string;
  kind: ForwardKindSpec;
  /** `loopback`, `any`, or an IP address. */
  bind: string;
  port: string;
  toHost: string;
  toPort: string;
  autoStart: boolean;
  project?: string;
}

let nextUid = 0;

export function ruleRow(spec: ForwardSpec): RuleRow {
  return {
    uid: nextUid++,
    id: spec.id ?? null,
    label: spec.label,
    kind: spec.kind,
    bind: spec.bind,
    port: String(spec.port),
    toHost: spec.toHost ?? "",
    toPort: spec.toPort == null ? "" : String(spec.toPort),
    autoStart: spec.autoStart ?? false,
    ...(spec.project ? { project: spec.project } : {}),
  };
}

export function newRow(kind: ForwardKindSpec): RuleRow {
  return {
    uid: nextUid++,
    id: null,
    label: "",
    kind,
    bind: "loopback",
    port: kind === "dynamic" ? "1080" : "",
    toHost: kind === "dynamic" ? "" : "localhost",
    toPort: "",
    autoStart: false,
  };
}

/** A port from text: 0 to 65535 for a listener, 1 up for a destination. */
function portOf(text: string, min: number): number | undefined {
  const trimmed = text.trim();
  if (!/^\d{1,5}$/.test(trimmed)) return undefined;
  const value = Number(trimmed);
  return value >= min && value <= 65_535 ? value : undefined;
}

/** A rule field `rulesToSave` checks. */
export type RuleField = "label" | "port" | "bind" | "toHost" | "toPort";

/**
 * The first problem `rulesToSave` found: the rule's index, its field, and
 * what to say there. Each call returns a new object, so a form that keys an
 * effect on it reveals the field again after every failed save.
 */
export interface RuleError {
  readonly index: number;
  readonly field: RuleField;
  readonly message: string;
}

/**
 * The rules to save, or the first problem found, naming the rule and the
 * field. It checks what the backend's `parse_rule` checks, so a rule it
 * refuses shows at its field: the name as `Label::parse`, the listen
 * address as `BindAddress::parse` (an IP address, `loopback`, `localhost`
 * or `any`, never a host name), and the destination as `HostName::parse`
 * and `Destination::new`. An empty custom listen address is refused here,
 * though the backend reads it as loopback: the person chose One address.
 * O(n) over the rules and their text.
 */
export function rulesToSave(rows: readonly RuleRow[]): ForwardSpec[] | RuleError {
  const specs: ForwardSpec[] = [];
  for (const [index, row] of rows.entries()) {
    const fail = (field: RuleField, message: string): RuleError => ({ index, field, message });
    const label = row.label.trim();
    if (!label) return fail("label", `Give rule ${index + 1} a name`);
    if (Array.from(label).length > MAX_LABEL || /\p{Cc}/u.test(label)) {
      return fail(
        "label",
        `Rule ${index + 1}: the name must be at most ${MAX_LABEL} characters, with no control characters`,
      );
    }
    const port = portOf(row.port, 0);
    if (port === undefined) return fail("port", `${label}: the listening port must be 0 to 65535`);
    const bind = row.bind.trim();
    if (!bind) return fail("bind", `${label}: choose where it listens`);
    if (!BIND_WORDS.has(bind) && !isIpAddress(bind)) {
      return fail("bind", `${label}: listen on an IP address, as 192.168.1.5, not a host name`);
    }
    if (row.kind === "dynamic") {
      specs.push({
        id: row.id,
        label,
        kind: row.kind,
        bind,
        port,
        toHost: null,
        toPort: null,
        autoStart: row.autoStart,
        ...(row.project ? { project: row.project } : {}),
      });
      continue;
    }
    const toHost = row.toHost.trim();
    if (!toHost) return fail("toHost", `${label}: give the destination host`);
    if (!isHostName(toHost)) {
      return fail("toHost", `${label}: the destination must be a host name or an IP address`);
    }
    const toPort = portOf(row.toPort, 1);
    if (toPort === undefined) {
      return fail("toPort", `${label}: the destination port must be 1 to 65535`);
    }
    specs.push({
      id: row.id,
      label,
      kind: row.kind,
      bind,
      port,
      toHost,
      toPort,
      autoStart: row.autoStart,
      ...(row.project ? { project: row.project } : {}),
    });
  }
  return specs;
}

/** True when the listener can be reached from other machines. */
export function opensToNetwork(bind: string): boolean {
  const value = bind.trim().toLowerCase();
  if (value === "loopback" || value === "localhost" || value === "::1") return false;
  return !/^(::ffff:)?127\.\d{1,3}\.\d{1,3}\.\d{1,3}$/.test(value);
}

function listener(bind: string, port: number, side: "here" | "server"): string {
  const where = bind === "loopback" ? (side === "here" ? "localhost" : "server's localhost") : bind;
  const shown = where.includes(":") ? `[${where}]` : where;
  return `${shown === "any" ? "*" : shown}:${port === 0 ? "auto" : port}`;
}

/** `localhost:15432 → db:5432`, as `ssh -L` would read it, for lists. */
export function describeRule(spec: ForwardSpec, port?: number | null): string {
  const listening = port ?? spec.port;
  const to = `${spec.toHost ?? ""}:${spec.toPort ?? ""}`;
  if (spec.kind === "local") {
    return `${listener(spec.bind, listening, "here")} → ${to} (from the server)`;
  }
  if (spec.kind === "remote") {
    return `${listener(spec.bind, listening, "server")} → ${to} (from here)`;
  }
  return `SOCKS proxy on ${listener(spec.bind, listening, "here")}`;
}

/** Narrows a `<select>` value to a rule kind. */
export function isKind(value: string): value is ForwardKindSpec {
  return value === "local" || value === "remote" || value === "dynamic";
}
