// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

// Where a tab's session runs, when the strip's project does not already say
// it: a tmux or Herdr session, a serial port, or a connection to another
// machine. A
// shell of the tab's own host has no origin mark; a saved SSH session of
// another host has one.

import { formatEndpoint } from "@/features/ssh/destination.ts";
import type { SessionSpec } from "@/ipc/index.ts";

/** The shape of an origin mark. */
export type OriginKind = "tmux" | "herdr" | "serial" | "remote";

export interface TabOrigin {
  readonly kind: OriginKind;
  /** The mark's accessible name and tooltip. */
  readonly label: string;
}

/**
 * What a Herdr tab's origin mark says: the session and its space, and the
 * host it runs on (spec 5-R6). A session with no space says so; a tab whose
 * session is not known yet says only its address.
 */
export function herdrLabel(session: string, space: string | undefined, host: string): string {
  return space === undefined
    ? `Herdr session ${session}, in no space, on ${host}`
    : `Herdr session ${session} in space ${space} on ${host}`;
}

/**
 * The origin of one pane's session, or none for a plain shell. `placeHost`
 * is the saved host the tab is shown under, null for this computer: a saved
 * SSH session of that host needs no mark. O(1).
 */
export function originOf(
  spec: SessionSpec | undefined,
  placeHost: string | null,
): TabOrigin | undefined {
  switch (spec?.kind) {
    case "runtime":
      return spec.key.instance.startsWith("herdr:")
        ? {
            kind: "herdr",
            label:
              spec.session === undefined
                ? `Herdr session ${spec.key.runtimeId}, space not known, on ${spec.label}`
                : herdrLabel(spec.session, spec.space, spec.label),
          }
        : { kind: "tmux", label: `tmux session on ${spec.label}` };
    case "runtime-new":
      return { kind: "tmux", label: `tmux session on ${spec.label}` };
    case "serial":
      return { kind: "serial", label: `Serial port ${spec.port.path}` };
    case "ssh":
      return { kind: "remote", label: `SSH to ${formatEndpoint(spec.target.destination)}` };
    case "telnet":
      return { kind: "remote", label: `Telnet to ${spec.label}` };
    case "mosh":
      return { kind: "remote", label: `Mosh to ${spec.label}` };
    case "host":
      return spec.hostId === placeHost
        ? undefined
        : { kind: "remote", label: `SSH to ${spec.label}` };
    case undefined:
    case "local":
    case "unavailable":
    default:
      return undefined;
  }
}

/**
 * The origin of a tab shown under `placeHost`: that of its first pane that
 * has one. O(p) for p panes.
 */
export function tabOriginOf(
  specs: readonly (SessionSpec | undefined)[],
  placeHost: string | null,
): TabOrigin | undefined {
  for (const spec of specs) {
    const origin = originOf(spec, placeHost);
    if (origin) return origin;
  }
  return undefined;
}

/**
 * What ends a session (spec 6.4-R4). A plain terminal ends with its process
 * or its connection and never implies persistence; a runtime session keeps
 * running on the host when the tab detaches or the link is lost.
 */
export type Lifecycle = "process" | "connection" | "persistent";

/** The lifecycle of one pane's session; none for a pane that opens nothing. O(1). */
export function lifecycleOf(spec: SessionSpec | undefined): Lifecycle | undefined {
  switch (spec?.kind) {
    case undefined:
    case "local":
      return "process";
    case "ssh":
    case "host":
    case "mosh":
    case "telnet":
    case "serial":
      return "connection";
    case "runtime":
    case "runtime-new":
      return "persistent";
    case "unavailable":
    default:
      return undefined;
  }
}

/** The words that say how a session ends, for the tab's description. */
export const LIFECYCLE_LABEL: Record<Lifecycle, string> = {
  process: "Ends with its process",
  connection: "Ends with its connection",
  persistent: "Keeps running on the host",
};

/** The lifecycle of a tab: that of its first pane that has one. O(p). */
export function tabLifecycleOf(specs: readonly (SessionSpec | undefined)[]): Lifecycle | undefined {
  for (const spec of specs) {
    const lifecycle = lifecycleOf(spec);
    if (lifecycle) return lifecycle;
  }
  return undefined;
}
