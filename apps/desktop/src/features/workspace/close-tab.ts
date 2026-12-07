// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

// What closing a tab does to what runs in it, so the close dialog can say
// so before anything ends (spec 7.1: close tab, detach and end process are
// separate actions).

import type { SessionSpec } from "@/ipc/index.ts";

/** One pane as the close question sees it. */
export interface ClosingPane {
  readonly spec: SessionSpec | undefined;
  /** Whether a session runs or starts in it. */
  readonly live: boolean;
  /** A lost pane can still have screen contents worth keeping. */
  readonly cached?: boolean;
  /** A runtime pane that the person already detached: closing needs no ask. */
  readonly detached?: boolean;
}

/** What the question closes: a whole tab, or one pane of it. */
export type Closing = "tab" | "pane";

/** Which button starts focused when the close dialog opens. */
export type CloseDefault = "cancel" | "detach";

/**
 * Whether a pane in `status` still holds a session the close would end or
 * detach. O(1).
 */
export function isLive(status: string | undefined): boolean {
  return status !== undefined && status !== "exited" && status !== "failed" && status !== "cached";
}

/** What closing a tab would do. */
export interface CloseImpact {
  /** Some pane runs something the close ends or detaches: ask first. */
  readonly ask: boolean;
  /** Some live, attached runtime pane can detach separately: show Cancel / End process / Detach. */
  readonly detaches: boolean;
  /** Some non-persistent pane's process ends when the tab or pane closes. */
  readonly ends: boolean;
  /**
   * Some pane holds a serial port the close lets go of, and no process
   * ends: the confirm button is Close port, a danger.
   */
  readonly closesPort: boolean;
  /** Initial focus target: Detach for pure persistent sessions, Cancel when anything non-persistent ends. */
  readonly defaultAction: CloseDefault;
  /** One sentence per kind of live pane, in pane order, each once. */
  readonly lines: readonly string[];
}

function runtimeName(
  spec: Extract<SessionSpec, { kind: "runtime" | "runtime-new" }>,
): "tmux" | "Herdr" {
  return spec.kind === "runtime" && spec.key.instance.startsWith("herdr:") ? "Herdr" : "tmux";
}

type PaneEffect =
  | { readonly kind: "runtime"; readonly runtime: "tmux" | "Herdr"; readonly label: string }
  | {
      readonly kind: "other";
      readonly line: string;
      readonly ends: boolean;
      readonly closesPort?: true;
    };

/** What closing does to one live pane, and whether its process ends. O(1). */
function effectOf(pane: ClosingPane, what: Closing): PaneEffect | undefined {
  if (pane.cached) {
    return {
      kind: "other",
      line: `Closing this ${what} discards its cached terminal screen.`,
      ends: false,
    };
  }
  if (!pane.live) return undefined;
  switch (pane.spec?.kind) {
    case undefined:
    case "local":
      return {
        kind: "other",
        line: `This is a local shell. Closing the ${what} ends its process.`,
        ends: true,
      };
    case "host":
      return {
        kind: "other",
        line: "This is a plain SSH session. Closing ends the remote process.",
        ends: true,
      };
    // A plain PTY keeps nothing on the host: the agent ends with its tab.
    case "plain-agent":
      return pane.spec.hostId === null
        ? {
            kind: "other",
            line: `This is an agent in a local terminal. Closing the ${what} ends its process.`,
            ends: true,
          }
        : {
            kind: "other",
            line: "This is an agent over plain SSH. Closing ends the remote process.",
            ends: true,
          };
    case "mosh":
      return {
        kind: "other",
        line: "This is a Mosh session. Closing ends the remote process.",
        ends: true,
      };
    case "telnet":
      return {
        kind: "other",
        line: "This is a Telnet session. Closing ends what runs on the device.",
        ends: true,
      };
    case "serial":
      return {
        kind: "other",
        line: `This is a serial port. Closing the ${what} closes the port.`,
        ends: false,
        closesPort: true,
      };
    case "runtime":
    case "runtime-new":
      if (pane.detached === true || (pane.spec.kind === "runtime" && pane.spec.detached === true)) {
        return undefined;
      }
      return {
        kind: "runtime",
        runtime: runtimeName(pane.spec),
        label: pane.spec.label,
      };
    case "unavailable":
    default:
      return undefined;
  }
}

/**
 * What closing a tab, or one pane with `what` set to "pane", does to
 * `panes`. Sessions that all ended or never opened close without a
 * question. O(p) for p panes.
 */
export function closeImpact(panes: readonly ClosingPane[], what: Closing = "tab"): CloseImpact {
  const runtimes: { runtime: "tmux" | "Herdr"; label: string }[] = [];
  const seenRuntimes = new Set<string>();
  const otherLines: string[] = [];
  let ends = false;
  let port = false;
  for (const pane of panes) {
    const effect = effectOf(pane, what);
    if (!effect) continue;
    if (effect.kind === "runtime") {
      const key = `${effect.runtime}\u0000${effect.label}`;
      if (!seenRuntimes.has(key)) {
        seenRuntimes.add(key);
        runtimes.push({ runtime: effect.runtime, label: effect.label });
      }
      continue;
    }
    ends ||= effect.ends;
    port ||= effect.closesPort === true;
    if (!otherLines.includes(effect.line)) otherLines.push(effect.line);
  }
  const detaches = runtimes.length > 0;
  // A tab mixing persistent runtime panes with plain, serial or cached panes
  // shows all three buttons (Cancel, End process, Detach). Detach keeps the
  // runtime session(s) running and closes the tab, which ends the non-persistent
  // panes; End process stops everything. Because non-persistent panes still end
  // on Detach, Cancel keeps initial focus here while pure runtime focuses Detach.
  const mixed = detaches && otherLines.length > 0;
  const lines: string[] = detaches
    ? mixed
      ? [
          ...runtimes.map(
            ({ runtime, label }) =>
              `Detach keeps the ${runtime} session running on ${label}; you can reattach later.`,
          ),
          ...otherLines,
          "End process ends everything.",
        ]
      : runtimes.map(
          ({ runtime, label }) =>
            `Detach keeps the ${runtime} session running on ${label}; you can reattach later. End stops the process.`,
        )
    : otherLines;
  // End process ends a whole session, so a pane question says it reaches further.
  const wholeSession =
    detaches && what === "pane"
      ? ["End process ends the whole session, including its other windows."]
      : [];
  return {
    ask: lines.length > 0,
    detaches,
    ends,
    closesPort: port && !ends,
    defaultAction: detaches && !mixed ? "detach" : "cancel",
    lines: [...lines, ...wholeSession],
  };
}
