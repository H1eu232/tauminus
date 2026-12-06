// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

// The discovered sessions of each saved host as tree rows (spec 6.3, 6.4,
// ADR 0044). The backend places every session: a project that takes it, or
// the reason it waits. This module only sorts what the last scan left into
// the rows the tree draws:
//
//   - a session a project takes is a proposed row under that project;
//   - every other session is a row in the host's Unassigned group, with its
//     reason. The group lists sessions that wait. It is not a project.
//
// What is shown is bounded, and nothing is out of reach. The proposed rows of
// a host and the rows of its Unassigned group are paged apart, PAGE_SIZE
// (256) rows to a page, so a host that lists thousands of sessions costs the
// tree a bounded number of rows, and a session that waits shows in its group
// whatever the proposed rows come to. A list with a remainder ends in a
// "Show N more" row, which asks for its next page: the page a host and a list
// have reached is state of the view (`Pages`), never stored. The group's
// count is the true number of sessions that wait, shown or not. Names and
// reasons come from the host or carry its path text, so control and bidi
// characters are shown as `<U+XXXX>` and long text is cut (`visibleText`).
//
// A session that is open as a tab is the tab's, not a row's: it is left out
// here, and the tab stays where it is. Nothing here is stored.
//
// Cost: O(S + P) per host for S sessions and P projects of the host.

import { visibleText } from "@/features/terminal/visible-text.ts";
import type { ProjectView, SessionInventoryView } from "@/ipc/index.ts";

import { type InventorySnapshot, sessionKey } from "./inventory-store.ts";

/** Rows in a page of one list of one host: its proposed rows, or its Unassigned group. */
export const PAGE_SIZE = 256;
/** Most characters of a session name that are shown. */
const MAX_NAME = 64;
/** Most characters of a reason that are shown. */
const MAX_REASON = 160;

/** One discovered session as a row. `reason` is set when it is unassigned. */
export interface SessionRef {
  /** The session's identity on its host: host, server instance and id. Never its name. */
  readonly key: string;
  readonly host: string;
  readonly runtime: "tmux" | "herdr";
  readonly instance: string;
  readonly id: string;
  /** The creation second the runtime reported; `null` when it did not say. */
  readonly witness: number | null;
  readonly name: string;
  readonly confirmed?: boolean;
  readonly windows: number;
  readonly reason?: string | undefined;
  /** The Herdr space of a Herdr terminal. */
  readonly space?: string | undefined;
  /** Only the session's identity could be read; it can still be attached by hand. */
  readonly metadataUnavailable: boolean;
}

/** The two lists of a host that are paged. */
export type SessionList = "proposed" | "unassigned";

/** How many pages of each list a host shows; a host with no entry shows the first. */
export interface Pages {
  readonly proposed: number;
  readonly unassigned: number;
}

/** The first page of each list. */
export const FIRST_PAGE: Pages = { proposed: 1, unassigned: 1 };

/** The pages each host shows, by host id. */
export type PageState = ReadonlyMap<string, Pages>;

/** What one host's session rows are. */
export interface HostSessions {
  /** The proposed sessions shown, by the id of the project that takes them. */
  readonly proposed: ReadonlyMap<string, readonly SessionRef[]>;
  /** The sessions no project takes that are shown, in scan order. */
  readonly unassigned: readonly SessionRef[];
  /** Proposed sessions the pages shown leave out. */
  readonly moreProposed: number;
  /** Sessions that wait that the pages shown leave out. */
  readonly moreUnassigned: number;
  /** Every session that waits, shown or not: the group's count. */
  readonly waiting: number;
}

/** The session rows of each host by its id. A host with none is not in it. */
export type SessionIndex = ReadonlyMap<string, HostSessions>;

const text = (value: string, max: number) => visibleText(value, max).replace(/[\n\t]/g, " ");

function refOf(
  host: string,
  session: SessionInventoryView["sessions"][number],
  reason?: string,
): SessionRef {
  return {
    key: sessionKey(host, session.instance, session.id),
    host,
    runtime: session.runtime === "herdr" ? "herdr" : "tmux",
    instance: session.instance,
    id: session.id,
    witness: session.witness,
    name: text(session.name, MAX_NAME),
    windows: session.windows.length,
    ...(session.placement.kind === "project" && session.placement.confirmed && { confirmed: true }),
    metadataUnavailable: session.metadataUnavailable,
    ...(session.space === null ? {} : { space: text(session.space, MAX_NAME) }),
    ...(reason === undefined ? {} : { reason: text(reason, MAX_REASON) }),
  };
}

const NO_PAGES: PageState = new Map();

/** The words for a session whose project is no longer one the host lists. */
export const PROJECT_GONE = "The project that took this session is not in the list";

/**
 * Sorts one host's sessions into proposed rows and the Unassigned group, each
 * list cut at its pages (`size` rows to a page, in scan order) with the rest
 * counted. `open` holds the keys of the sessions that are open as tabs: they
 * are left out, and take no room in a page. A session a project takes that the
 * host's project list does not hold (removed since the scan) waits in
 * Unassigned with that reason. O(S), and only the rows shown are built.
 */
export function hostSessions(
  host: string,
  view: SessionInventoryView,
  projects: ReadonlySet<string>,
  open: ReadonlySet<string>,
  pages: Pages = FIRST_PAGE,
  size = PAGE_SIZE,
): HostSessions | undefined {
  const proposed = new Map<string, SessionRef[]>();
  const unassigned: SessionRef[] = [];
  const room = { proposed: size * pages.proposed, unassigned: size * pages.unassigned };
  let proposedSeen = 0;
  let waiting = 0;
  for (const session of view.sessions) {
    if (open.has(sessionKey(host, session.instance, session.id))) continue;
    const { placement } = session;
    const takenBy =
      placement.kind === "project"
        ? placement.projectId
        : placement.kind === "space"
          ? spaceProjectId(host, placement.spaceId)
          : undefined;
    if (takenBy !== undefined && projects.has(takenBy)) {
      proposedSeen += 1;
      if (proposedSeen > room.proposed) continue;
      const list = proposed.get(takenBy);
      const ref = refOf(host, session);
      if (list) list.push(ref);
      else proposed.set(takenBy, [ref]);
    } else {
      waiting += 1;
      if (waiting > room.unassigned) continue;
      unassigned.push(
        refOf(host, session, placement.kind === "unassigned" ? placement.reason : PROJECT_GONE),
      );
    }
  }
  if (proposedSeen === 0 && waiting === 0) return undefined;
  return {
    proposed,
    unassigned,
    moreProposed: Math.max(0, proposedSeen - room.proposed),
    moreUnassigned: Math.max(0, waiting - room.unassigned),
    waiting,
  };
}

/**
 * The session rows of every host the inventory knows. `projects` are the
 * projects the tree lists; `ready` says the list was read (before that no
 * session can be placed, so none is shown). `open` is the set of session keys
 * that are open as tabs, and `pages` the pages of each list each host shows.
 * O(S + P).
 */
export function indexSessions(
  inventory: InventorySnapshot,
  projects: readonly ProjectView[],
  open: ReadonlySet<string>,
  ready: boolean,
  pages: PageState = NO_PAGES,
  size = PAGE_SIZE,
): SessionIndex {
  const index = new Map<string, HostSessions>();
  if (!ready) return index;
  const byHost = new Map<string, Set<string>>();
  for (const project of projects) {
    if (project.host === null) continue;
    const ids = byHost.get(project.host);
    if (ids) ids.add(project.id);
    else byHost.set(project.host, new Set([project.id]));
  }
  for (const [host, state] of inventory) {
    if (!state.view) continue;
    const rows = hostSessions(
      host,
      state.view,
      byHost.get(host) ?? new Set(),
      open,
      pages.get(host) ?? FIRST_PAGE,
      size,
    );
    if (rows) index.set(host, rows);
  }
  return index;
}

/**
 * Whether a project id is that of a Herdr space shown as a project: such a
 * project is derived from the sessions that run in it and is not stored, so
 * nothing that changes a stored project applies to it, and its branch in the
 * tree is never saved. A stored id never holds `#`. O(length).
 */
export function isSpaceProject(id: string): boolean {
  return id.includes("#");
}

/**
 * The tree id of the Herdr space `spaceId` of the saved host `host`. The host
 * is part of it: two saved hosts that reach one core show the space under
 * each, and each is its own row.
 */
export function spaceProjectId(host: string, spaceId: string): string {
  return `${host}/${spaceId}`;
}

/**
 * The live Herdr spaces of every host whose shared folder no project holds,
 * each as a project of its host with origin Herdr (spec 5-R4, 5-R5). They
 * last while the space is live and are stored only when the person keeps
 * one. Names and folders come from the host and are shown as `visibleText`.
 * O(G) for G spaces.
 */
export function spaceProjects(inventory: InventorySnapshot): ProjectView[] {
  const spaces: ProjectView[] = [];
  for (const [host, state] of inventory) {
    for (const [at, space] of (state.view?.spaces ?? []).entries()) {
      spaces.push({
        id: spaceProjectId(host, space.id),
        host,
        hostKnown: true,
        path: space.folder,
        name: text(space.name, MAX_NAME),
        origin: { kind: "herdr", space: space.space },
        // After the host's stored projects, in the order the scan found them.
        order: Number.MAX_SAFE_INTEGER - 4096 + at,
        home: false,
      });
    }
  }
  return spaces;
}

/**
 * Why a session row cannot attach, or `undefined` when it can. An attach is
 * checked against the creation time the scan read, so a session without one
 * has nothing to be checked against: a Herdr terminal whose metadata could not
 * be read is attached by hand with its attach command (ADR 0044).
 */
export function sessionAttachReason(session: SessionRef): string | undefined {
  if (session.runtime === "herdr" && (session.metadataUnavailable || !session.witness)) {
    return "Only this terminal's address could be read, so it cannot be checked before it attaches. Copy its attach command to attach it by hand";
  }
  if (session.witness === null) {
    return "This session has no creation time to check before it attaches";
  }
  return undefined;
}

/**
 * What a Herdr attach from the tree says before it runs the Herdr command on
 * the host (ADR 0044): the command starts the Herdr core when it is stopped.
 */
export const HERDR_ATTACH_NOTICE =
  "Tauminus runs the Herdr command on the host to check this terminal, then attaches it. The Herdr command starts the Herdr core when it is stopped.";

/**
 * The two names the Herdr client is installed under (ADR 0044): the installer
 * always installs `herdr-core`, and some hosts have it as `hc` only. Discovery
 * reads the core's socket and runs neither, so it cannot say which one a host
 * has: the row offers both.
 */
export const HERDR_CLIENTS = ["herdr-core", "hc"] as const;
export type HerdrClient = (typeof HERDR_CLIENTS)[number];

/**
 * The command that attaches a Herdr session by hand on its host with `client`
 * (ADR 0044). The id is the terminal's address, `t` and digits, so it needs no
 * quoting.
 */
export function herdrAttachCommand(session: SessionRef, client: HerdrClient): string {
  return `${client} attach ${session.id}`;
}

/** What a session row says after its name: its windows, or what a Herdr terminal has. */
export function sessionDetail(session: SessionRef): string {
  if (session.metadataUnavailable) return "metadata unavailable";
  if (session.runtime === "herdr") {
    return session.space === undefined ? "no Herdr space" : `space ${session.space}`;
  }
  return `${session.windows} ${session.windows === 1 ? "window" : "windows"}`;
}
