// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

// Where a tab's session runs, when the strip's project does not already say
// it: a tmux session, a serial port, or a connection to another machine. A
// shell of the tab's own host has no origin mark; a saved SSH session of
// another host has one.

import { formatEndpoint } from "@/features/ssh/destination.ts";
import type { SessionSpec } from "@/ipc/index.ts";

/** The shape of an origin mark. */
export type OriginKind = "tmux" | "serial" | "remote";

export interface TabOrigin {
  readonly kind: OriginKind;
  /** The mark's accessible name and tooltip. */
  readonly label: string;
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
    case "tmux":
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
