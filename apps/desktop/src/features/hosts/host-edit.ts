// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

// What the Host tools edit form reads and sends, apart from React.

import type {
  EncodingSpec,
  EnvSpec,
  ForwardSpec,
  GroupView,
  GuardSpec,
  HostView,
  IdentityView,
  ProtocolSpec,
  SettingsSpec,
} from "@/ipc/index.ts";

import { type RuleRow, ruleRow } from "@/features/forwards/rules.ts";
import { isUserName } from "@/features/ssh/destination.ts";

import {
  MAX_LIST,
  RUST_WORDS,
  USER_RULE,
  agentProblem,
  hostProblem,
  jumpsProblem,
  labelProblem,
  rustTrim,
} from "./add-host.ts";
import { PROD_TAG } from "./hosts-store.ts";

/** `a, b ,c` → `["a", "b", "c"]`; blank → `undefined`, meaning inherit. */
export function list(text: string): string[] | undefined {
  const items = text
    .split(",")
    .map((item) => item.trim())
    .filter(Boolean);
  return items.length > 0 ? items : undefined;
}

export function port(text: string): number | null | undefined {
  if (text.trim() === "") return undefined;
  const value = Number(text);
  return Number.isInteger(value) ? value : null;
}

/**
 * The form's fields over `base`, keeping settings the form does not edit,
 * such as a route or auth methods. `direct` means no jump hosts, even if a
 * group has some. A blank file list inherits, except over one `base` set
 * empty: that is Add host's choice of the vault key alone, kept as it is.
 */
export function withEdits(
  base: SettingsSpec,
  fields: {
    user: string;
    port: string;
    jumps: string;
    direct?: boolean;
    identityFiles?: string;
    identityAgent?: string;
  },
): SettingsSpec {
  const settings: SettingsSpec = { ...base };
  settings.user = fields.user.trim() || null;
  settings.port = port(fields.port) ?? null;
  settings.jumps = fields.direct ? [] : (list(fields.jumps) ?? null);
  if (fields.identityFiles !== undefined)
    settings.identityFiles =
      list(fields.identityFiles) ?? (base.identityFiles?.length === 0 ? [] : null);
  if (fields.identityAgent !== undefined)
    settings.identityAgent = fields.identityAgent.trim() || null;
  return settings;
}

export type GuardChoice = "inherit" | "on" | "off";

export interface GuardFieldsState {
  enabled: GuardChoice;
  /** One pattern per line. */
  allow: string;
  deny: string;
}

export function guardFields(guard: GuardSpec | null | undefined): GuardFieldsState {
  return {
    enabled: guard?.enabled == null ? "inherit" : guard.enabled ? "on" : "off",
    allow: (guard?.allow ?? []).join("\n"),
    deny: (guard?.deny ?? []).join("\n"),
  };
}

function lines(text: string): string[] {
  return text
    .split("\n")
    .map((line) => line.trim())
    .filter(Boolean);
}

export function guardChoice(value: string): GuardChoice {
  return value === "on" || value === "off" ? value : "inherit";
}

/** The guard fields over `base`; nothing set means no guard settings at all. */
export function withGuard(base: SettingsSpec, fields: GuardFieldsState): SettingsSpec {
  const guard: GuardSpec = {
    enabled: fields.enabled === "inherit" ? null : fields.enabled === "on",
    allow: lines(fields.allow),
    deny: lines(fields.deny),
  };
  const empty = guard.enabled === null && guard.allow?.length === 0 && guard.deny?.length === 0;
  return { ...base, guard: empty ? null : guard };
}

/** The character sets a host's shell may speak, with what each is for. */
export const ENCODINGS: readonly (readonly [EncodingSpec, string])[] = [
  ["UTF-8", "UTF-8"],
  ["windows-1252", "Western (Windows-1252, ISO-8859-1)"],
  ["ISO-8859-2", "Central European (ISO-8859-2)"],
  ["windows-1251", "Cyrillic (Windows-1251)"],
  ["KOI8-R", "Cyrillic (KOI8-R)"],
  ["Shift_JIS", "Japanese (Shift_JIS)"],
  ["EUC-JP", "Japanese (EUC-JP)"],
  ["gb18030", "Simplified Chinese (GB18030, GBK)"],
  ["Big5", "Traditional Chinese (Big5)"],
  ["EUC-KR", "Korean (EUC-KR)"],
];

export function encodingChoice(value: string): EncodingSpec | "inherit" {
  return ENCODINGS.find(([spec]) => spec === value)?.[0] ?? "inherit";
}

export interface SessionFieldsState {
  forwardAgent: GuardChoice;
  history: GuardChoice;
  /** The shell's character set, or `inherit`. */
  encoding: EncodingSpec | "inherit";
  /** One `NAME=value` per line. */
  env: string;
}

export function sessionFields(settings: SettingsSpec | undefined): SessionFieldsState {
  const agent = settings?.forwardAgent;
  const history = settings?.history;
  return {
    forwardAgent: agent == null ? "inherit" : agent ? "on" : "off",
    history: history == null ? "inherit" : history ? "on" : "off",
    encoding: settings?.encoding ?? "inherit",
    env: (settings?.env ?? []).map((v) => `${v.name}=${v.value}`).join("\n"),
  };
}

/** Most variables, name length and value length the backend's `EnvVar` and `env_list` take. */
const MAX_ENV = 32;
const MAX_ENV_VALUE = 1024;
/** 1 to 64 ASCII letters, digits or `_`, not starting with a digit. */
const ENV_NAME = /^[A-Za-z_][A-Za-z0-9_]{0,63}$/u;

/** The `NAME=value` lines of an environment field: line endings and blank lines go. */
function envLines(text: string): string[] {
  return text
    .split("\n")
    .map((line) => line.replace(/\r$/u, ""))
    .filter((line) => line.trim() !== "");
}

/**
 * One `NAME=value` line as the backend's `EnvVar::parse` takes it, or why
 * it does not. The name is trimmed; the value keeps its spaces and may hold
 * a tab but no other control character. O(n) in the line.
 */
export function envEntry(line: string): EnvSpec | string {
  const at = line.indexOf("=");
  if (at < 0) return `"${line}" is not NAME=value`;
  const name = line.slice(0, at).trim();
  if (name === "") return `"${line}" has no name before =`;
  if (!ENV_NAME.test(name)) {
    return `"${name}" must be 1 to 64 letters, digits or _, not starting with a digit`;
  }
  const value = line.slice(at + 1);
  // Code points, as Rust's `chars().count()` counts them.
  if (Array.from(value).length > MAX_ENV_VALUE || /\p{Cc}/u.test(value.replaceAll("\t", ""))) {
    return `The value of ${name} must be at most ${MAX_ENV_VALUE} characters, with no control characters but tab`;
  }
  return { name, value };
}

/**
 * An environment field's lines (`entries`) as the backend's `env_vars` takes
 * the list, checked in its order: more than 32 lines, then the first line
 * `envEntry` refuses, then a name listed twice. O(n) in the text.
 */
export function envList(entries: readonly string[]): EnvSpec[] | string {
  if (entries.length > MAX_ENV) return `At most ${MAX_ENV} environment variables`;
  const env: EnvSpec[] = [];
  for (const line of entries) {
    const entry = envEntry(line);
    if (typeof entry === "string") return entry;
    env.push(entry);
  }
  const names = new Set<string>();
  for (const { name } of env) {
    if (names.has(name)) return `"${name}" is listed twice`;
    names.add(name);
  }
  return env;
}

/**
 * The session fields over `base`, or the message `envList` gives for the
 * environment field.
 */
export function withSession(base: SettingsSpec, fields: SessionFieldsState): SettingsSpec | string {
  const env = envList(envLines(fields.env));
  if (typeof env === "string") return env;
  return {
    ...base,
    forwardAgent: fields.forwardAgent === "inherit" ? null : fields.forwardAgent === "on",
    history: fields.history === "inherit" ? null : fields.history === "on",
    encoding: fields.encoding === "inherit" ? null : fields.encoding,
    env: env.length > 0 ? env : null,
  };
}

/** A form field a failed save names, with the message shown under it. */
export type ProblemField =
  | "label"
  | "address"
  | "user"
  | "port"
  | "tags"
  | "jumps"
  | "identityFiles"
  | "identityAgent"
  | "env"
  | "deny"
  | "allow";
export type Problems = Partial<Record<ProblemField, string>>;

/** Most tags on a host (`MAX_TAGS`) and bytes in one tag (`MAX_TAG`). */
const MAX_TAGS = 32;
const MAX_TAG = 32;
/** Longest key file path the backend takes, in bytes (`MAX_PATH`). */
const MAX_PATH = 4096;
/** Most patterns in one guard list, characters and `*` in one pattern. */
const MAX_PATTERNS = 100;
const MAX_PATTERN = 256;
const MAX_STARS = 16;

export function portProblem(text: string): string | undefined {
  const number = port(text);
  return number === null || (number !== undefined && (number < 1 || number > 65_535))
    ? "Port must be 1 to 65535"
    : undefined;
}

/** Why `UserName::parse` refuses the user the form sends (`trim() || null`), or undefined. */
export function userProblem(text: string): string | undefined {
  const sent = text.trim();
  return sent === "" || isUserName(sent) ? undefined : USER_RULE;
}

/**
 * Why the backend refuses the tags the form sends for `text`, or undefined:
 * at most 32, then each as `Tag::parse` reads it (Rust trim, ASCII lower
 * case, 1 to 32 of `a-z 0-9 - _ .`). O(n).
 */
export function tagsProblem(text: string): string | undefined {
  const tags = list(text) ?? [];
  if (tags.length > MAX_TAGS) return `At most ${MAX_TAGS} tags`;
  const bad = tags.find((tag) => {
    const parsed = rustTrim(tag).replace(/[A-Z]/gu, (c) => c.toLowerCase());
    return !new RegExp(`^[a-z0-9._-]{1,${MAX_TAG}}$`, "u").test(parsed);
  });
  return bad === undefined
    ? undefined
    : `${bad}: a tag is 1 to ${MAX_TAG} letters, digits, dot, dash or underscore`;
}

/** Why the backend's `settings` refuses the key files sent for `text`, or undefined. O(n). */
export function keyFilesProblem(text: string): string | undefined {
  const files = list(text) ?? [];
  if (files.length > MAX_LIST) return `At most ${MAX_LIST} key files`;
  const encoder = new TextEncoder();
  const long = files.find((file) => encoder.encode(file).length > MAX_PATH);
  return long === undefined ? undefined : `A key file path is at most ${MAX_PATH} bytes`;
}

/**
 * Why the backend refuses the agent socket the form sends (`trim() || null`),
 * or undefined. One that Rust's trim leaves blank is dropped, as `settings`
 * does. O(n).
 */
export function identityAgentProblem(text: string): string | undefined {
  const sent = text.trim();
  return rustTrim(sent) === "" ? undefined : agentProblem(sent);
}

/**
 * Why the backend refuses one guard list's lines, or undefined: at most 100
 * patterns, each as `Pattern::parse` takes it, and for `allow` a first word
 * with no wildcard (`GuardSettings::new`). O(n).
 */
export function patternsProblem(text: string, allow: boolean): string | undefined {
  const patterns = lines(text);
  if (patterns.length > MAX_PATTERNS) return `At most ${MAX_PATTERNS} patterns`;
  for (const line of patterns) {
    const pattern = rustTrim(line);
    if (
      pattern === "" ||
      Array.from(pattern).length > MAX_PATTERN ||
      /\p{Cc}/u.test(pattern) ||
      pattern.split("*").length - 1 > MAX_STARS
    ) {
      return `${line}: a pattern is 1 to ${MAX_PATTERN} characters with no control characters and at most ${MAX_STARS} *`;
    }
    if (allow && /[*?]/u.test(pattern.split(RUST_WORDS)[0] ?? "")) {
      return `${line}: an allow pattern starts with a command name, such as rm -rf /tmp/*`;
    }
  }
  return undefined;
}

/**
 * What a host or group form sends, as text. A field left out (hidden by the
 * protocol, or not on the form) is not checked.
 */
export interface CheckedFields {
  readonly label: string;
  /** The message for a blank name. */
  readonly emptyLabel: string;
  readonly address?: string | undefined;
  readonly tags?: string | undefined;
  readonly port: string;
  readonly user?: string | undefined;
  readonly jumps?: string | undefined;
  readonly identityFiles?: string | undefined;
  readonly identityAgent?: string | undefined;
  readonly guard: GuardFieldsState;
  /** The saved route is a `ProxyCommand`, which takes no jump hosts. */
  readonly proxyCommand: boolean;
}

/**
 * Each field the backend would refuse, with the reason, using the same check
 * Add host uses for that field. O(n) in the text.
 */
export function problemsOf(fields: CheckedFields): Problems {
  const found: Problems = {};
  const add = (field: ProblemField, problem: string | undefined) => {
    if (problem !== undefined) found[field] = problem;
  };
  add("label", labelProblem(fields.label, fields.emptyLabel));
  if (fields.address !== undefined) add("address", hostProblem(fields.address));
  if (fields.tags !== undefined) add("tags", tagsProblem(fields.tags));
  add("port", portProblem(fields.port));
  if (fields.user !== undefined) add("user", userProblem(fields.user));
  if (fields.jumps !== undefined) {
    add("jumps", jumpsProblem(list(fields.jumps) ?? [], fields.proxyCommand));
  }
  if (fields.identityFiles !== undefined) {
    add("identityFiles", keyFilesProblem(fields.identityFiles));
  }
  if (fields.identityAgent !== undefined) {
    add("identityAgent", identityAgentProblem(fields.identityAgent));
  }
  add("deny", patternsProblem(fields.guard.deny, false));
  add("allow", patternsProblem(fields.guard.allow, true));
  return found;
}

export function describeRoute(route: NonNullable<SettingsSpec["route"]>): string {
  switch (route.kind) {
    case "proxyCommand":
      return `ProxyCommand ${route.command}`;
    case "socks5":
      return `SOCKS5 proxy ${route.host}:${route.port}`;
    case "httpConnect":
      return `HTTP proxy ${route.host}:${route.port}`;
    default:
      return "a direct connection";
  }
}

/** Groups by their path, `Prod / EU`, for a select. O(G · d). */
export function groupPaths(groups: readonly GroupView[]): { id: string; path: string }[] {
  const byId = new Map(groups.map((g) => [g.id, g]));
  const path = (group: GroupView): string => {
    const names = [group.name];
    let parent = group.parent ? byId.get(group.parent) : undefined;
    for (let depth = 0; parent && depth < 16; depth += 1) {
      names.unshift(parent.name);
      parent = parent.parent ? byId.get(parent.parent) : undefined;
    }
    return names.join(" / ");
  };
  return groups
    .map((g) => ({ id: g.id, path: path(g) }))
    .toSorted((a, b) => a.path.localeCompare(b.path));
}

/** Nearest group providing each connection field in the currently selected ancestry. */
export function inheritedConnection(
  groups: readonly GroupView[],
  groupId: string,
  identities: readonly IdentityView[],
) {
  const byId = new Map(groups.map((group) => [group.id, group]));
  const seen = new Set<string>();
  const inherited: Partial<
    Record<"user" | "port" | "jumps" | "identityFiles" | "identityAgent", string>
  > = {};
  let identity: string | undefined;
  let forwarding: { group: string; enabled: boolean } | undefined;
  let history: { group: string; enabled: boolean } | undefined;
  let encoding: { group: string; encoding: EncodingSpec } | undefined;
  let reached = false;
  // As `Inventory::session` merges them: from the root down, a nearer group's
  // value for a name winning. Walking up, the first group to name one wins.
  const env = new Map<string, InheritedEnv>();
  let group = byId.get(groupId);
  while (group && !seen.has(group.id)) {
    seen.add(group.id);
    if (!history && group.settings.history != null) {
      history = { group: group.name, enabled: group.settings.history };
    }
    if (!encoding && group.settings.encoding != null) {
      encoding = { group: group.name, encoding: group.settings.encoding };
    }
    for (const variable of group.settings.env ?? []) {
      if (!env.has(variable.name)) env.set(variable.name, { ...variable, group: group.name });
    }
    if (identity === undefined && group.settings.identity) {
      const identityId = group.settings.identity;
      const name = identities.find((item) => item.id === identityId)?.name ?? "Saved identity";
      identity = `Inherited from ${group.name}: ${name}`;
    }
    if (!forwarding && group.settings.forwardAgent != null) {
      forwarding = { group: group.name, enabled: group.settings.forwardAgent };
    }
    for (const key of ["user", "port", "identityFiles", "identityAgent"] as const) {
      const value = group.settings[key];
      if (inherited[key] === undefined && value != null) {
        inherited[key] =
          `Inherited from ${group.name}: ${Array.isArray(value) ? value.join(", ") || "None" : value}`;
      }
    }
    // As `Inventory::resolve_route` picks them: jump hosts and the route are
    // one choice, both from the nearest level that sets either.
    if (!reached && (group.settings.jumps != null || group.settings.route != null)) {
      reached = true;
      inherited.jumps = `Inherited from ${group.name}: ${pathText(group.settings)}`;
    }
    group = group.parent ? byId.get(group.parent) : undefined;
  }
  const variables = [...env.values()].toSorted((a, b) => (a.name < b.name ? -1 : 1));
  return { ...inherited, identity, forwarding, history, encoding, env: variables };
}

/** How one level's jump hosts and route reach the server. */
function pathText(settings: SettingsSpec): string {
  const hops = settings.jumps?.join(", ") ?? "";
  const route =
    settings.route && settings.route.kind !== "direct" ? describeRoute(settings.route) : "";
  if (hops && route) return `${hops}, then ${route}`;
  return hops || route || "None";
}

/**
 * Whether a host's own settings choose how to reach the server, as
 * `Inventory::resolve_route` reads them: its jump hosts, "connect directly"
 * (an empty list), or any route of its own, a `ProxyCommand` from
 * ~/.ssh/config among them. Then no group's jump hosts apply.
 */
export function ownsPath(fields: {
  jumps: string;
  direct: boolean;
  route: SettingsSpec["route"];
}): boolean {
  return fields.direct || fields.route != null || list(fields.jumps) !== undefined;
}

/** A pattern a host gets from a group, and that group's name. */
export interface InheritedPattern {
  readonly pattern: string;
  readonly group: string;
}

/** The guard a host or group gets from the groups above it. */
export interface InheritedGuard {
  /** The nearest group that turns the guard on or off. */
  readonly enabled: { readonly on: boolean; readonly group: string } | undefined;
  readonly allow: readonly InheritedPattern[];
  readonly deny: readonly InheritedPattern[];
}

/**
 * The guard settings of `groupId` and the groups above it, as
 * `Inventory::guarded` and `guard_policy` read them: the nearest level's
 * on or off wins, and the patterns of every level apply. O(d·p).
 */
export function inheritedGuard(groups: readonly GroupView[], groupId: string): InheritedGuard {
  const byId = new Map(groups.map((group) => [group.id, group]));
  const seen = new Set<string>();
  let enabled: InheritedGuard["enabled"];
  const allow: InheritedPattern[] = [];
  const deny: InheritedPattern[] = [];
  let group = byId.get(groupId);
  while (group && !seen.has(group.id)) {
    seen.add(group.id);
    const guard = group.settings.guard;
    if (!enabled && guard?.enabled != null) enabled = { on: guard.enabled, group: group.name };
    for (const pattern of guard?.allow ?? []) allow.push({ pattern, group: group.name });
    for (const pattern of guard?.deny ?? []) deny.push({ pattern, group: group.name });
    group = group.parent ? byId.get(group.parent) : undefined;
  }
  return { enabled, allow, deny };
}

/**
 * What "inherit" means for a host's guard, as `Inventory::guarded` decides:
 * the nearest group that turns it on or off, else on when the host is
 * tagged `prod`. Tags compare as `Tag::parse` stores them, lower case.
 */
export function inheritedGuardText(inherited: InheritedGuard, tags: string): string {
  if (inherited.enabled)
    return `Inherit: ${inherited.enabled.on ? "On" : "Off"} (from ${inherited.enabled.group})`;
  const prod = (list(tags) ?? []).some((tag) => tag.toLowerCase() === PROD_TAG);
  return prod ? "Inherit: On (tagged prod)" : "Inherit: Off (not tagged prod)";
}

/** What "inherit" means for a group's guard: its parents', else the hosts' tags. */
export function inheritedGroupGuardText(inherited: InheritedGuard): string {
  return inherited.enabled
    ? `Inherit: ${inherited.enabled.on ? "On" : "Off"} (from ${inherited.enabled.group})`
    : "Inherit: On for hosts tagged prod";
}

/** A highlight set a level gets from a group, and that group's name. */
export interface InheritedSet {
  readonly id: string;
  readonly group: string;
}

/**
 * The highlight sets the groups from `groupId` up add to a level's `own`,
 * as `Inventory::triggers` lists them: each group's from the nearest up,
 * each set once, after the level's own. O(d·k).
 */
export function inheritedHighlightSets(
  groups: readonly GroupView[],
  groupId: string,
  own: readonly string[],
): InheritedSet[] {
  const byId = new Map(groups.map((group) => [group.id, group]));
  const seen = new Set<string>();
  const listed = new Set(own);
  const out: InheritedSet[] = [];
  let group = byId.get(groupId);
  while (group && !seen.has(group.id)) {
    seen.add(group.id);
    for (const id of group.settings.triggers ?? []) {
      if (!listed.has(id)) {
        listed.add(id);
        out.push({ id, group: group.name });
      }
    }
    group = group.parent ? byId.get(group.parent) : undefined;
  }
  return out;
}

/** An environment variable a host gets from a group, and that group's name. */
export interface InheritedEnv {
  readonly name: string;
  readonly value: string;
  readonly group: string;
}

/** The names a `NAME=value` list sets, as `withSession` reads it. */
export function ownEnvNames(text: string): Set<string> {
  const names = new Set<string>();
  for (const line of text.split("\n")) {
    const at = line.indexOf("=");
    if (at > 0) names.add(line.slice(0, at).trim());
  }
  return names;
}

/**
 * Why a connect would refuse the host's environment once its groups' is
 * added, or undefined. `Inventory::session` merges the names of every level
 * and refuses more than 32; each level alone may hold 32. O(n + m).
 */
export function mergedEnvProblem(
  own: readonly EnvSpec[],
  inherited: readonly InheritedEnv[],
): string | undefined {
  const names = new Set([...own, ...inherited].map((variable) => variable.name));
  return names.size > MAX_ENV
    ? `At most ${MAX_ENV} environment variables with those its groups set: this host would get ${names.size}`
    : undefined;
}

/** A group and everything below it, which cannot become its parent. */
export function descendants(groups: readonly GroupView[], id: string): Set<string> {
  const found = new Set([id]);
  let grew = true;
  while (grew) {
    grew = false;
    for (const group of groups) {
      if (group.parent && found.has(group.parent) && !found.has(group.id)) {
        found.add(group.id);
        grew = true;
      }
    }
  }
  return found;
}

/**
 * Which Session settings a connect over `protocol` reads; `undefined` (a
 * group, whose hosts may use any protocol) shows them all.
 *
 * - Agent forwarding and environment variables: only the SSH shell
 *   (`Connection::open_shell` in tauminus-ssh). Mosh signs in with a script
 *   run without them, and its terminal sets only the locale.
 * - Character set: the SSH shell and tmux attach, and `Inventory::telnet_target`.
 *   A Mosh terminal is always UTF-8.
 * - History: `records_history`, asked for every saved host's commands.
 */
export function sessionSettingsFor(protocol: ProtocolSpec | undefined): {
  readonly forwardAgent: boolean;
  readonly env: boolean;
  readonly encoding: boolean;
  readonly history: boolean;
} {
  const ssh = protocol === undefined || protocol === "ssh";
  return {
    forwardAgent: ssh,
    env: ssh,
    encoding: ssh || protocol === "telnet",
    history: true,
  };
}

/**
 * Which host fields a connect over `protocol` reads. The host form shows
 * these and checks only these; `withHiddenSaved` puts the rest back as
 * saved. Telnet signs in with no user, jump host, key or vault identity and
 * runs no forwards or startup snippets (`Inventory::telnet_target`).
 */
export function hostFieldsFor(protocol: ProtocolSpec): {
  readonly signIn: boolean;
  readonly forwards: boolean;
  readonly startup: boolean;
  readonly session: ReturnType<typeof sessionSettingsFor>;
} {
  const ssh = protocol !== "telnet";
  return { signIn: ssh, forwards: ssh, startup: ssh, session: sessionSettingsFor(protocol) };
}

/** The host fields a protocol can hide, as the host form holds them. */
export interface HostDraft {
  readonly user: string;
  readonly jumps: string;
  readonly direct: boolean;
  readonly identityFiles: string;
  readonly identityAgent: string;
  readonly identity: string;
  readonly session: SessionFieldsState;
  readonly startup: readonly string[];
}

export function hostDraft(host: HostView): HostDraft {
  return {
    user: host.settings.user ?? "",
    jumps: host.settings.jumps?.join(", ") ?? "",
    direct: host.settings.jumps?.length === 0,
    identityFiles: host.settings.identityFiles?.join(", ") ?? "",
    identityAgent: host.settings.identityAgent ?? "",
    identity: host.settings.identity ?? "",
    session: sessionFields(host.settings),
    startup: host.startup ?? [],
  };
}

/** Every field the host form edits, as the form holds it. */
export interface HostFields {
  readonly label: string;
  readonly address: string;
  readonly protocol: ProtocolSpec;
  readonly user: string;
  readonly port: string;
  readonly group: string;
  readonly tags: string;
  readonly notes: string;
  readonly jumps: string;
  readonly direct: boolean;
  readonly identityFiles: string;
  readonly identityAgent: string;
  readonly identity: string;
  readonly guard: GuardFieldsState;
  readonly session: SessionFieldsState;
  readonly rules: readonly RuleRow[];
  readonly startup: readonly string[];
  readonly triggers: readonly string[];
}

export function hostFields(host: HostView): HostFields {
  const draft = hostDraft(host);
  return {
    label: host.label ?? "",
    address: host.address ?? "",
    protocol: host.protocol ?? "ssh",
    user: draft.user,
    port: host.settings.port?.toString() ?? "",
    group: host.group ?? "",
    tags: host.tags.join(", "),
    notes: host.notes ?? "",
    jumps: draft.jumps,
    direct: draft.direct,
    identityFiles: draft.identityFiles,
    identityAgent: draft.identityAgent,
    identity: draft.identity,
    guard: guardFields(host.settings.guard),
    session: draft.session,
    rules: (host.forwards ?? []).map(ruleRow),
    startup: draft.startup,
    triggers: host.settings.triggers ?? [],
  };
}

const HOST_FIELDS = [
  "label",
  "address",
  "protocol",
  "user",
  "port",
  "group",
  "tags",
  "notes",
  "jumps",
  "direct",
  "identityFiles",
  "identityAgent",
  "identity",
  "guard",
  "session",
  "rules",
  "startup",
  "triggers",
] as const satisfies readonly (keyof HostFields)[];

/**
 * Whether two field values hold the same thing. A forward row's `uid` only
 * keys it on screen, so two reads of one saved rule compare equal.
 */
const sameField = (a: unknown, b: unknown) =>
  JSON.stringify(a, uidless) === JSON.stringify(b, uidless);

function uidless(key: string, value: unknown): unknown {
  return key === "uid" ? undefined : value;
}

/** The fields `draft` changed from `base`. O(n) in the size of the fields. */
export function changedFields(draft: HostFields, base: HostFields): (keyof HostFields)[] {
  return HOST_FIELDS.filter((key) => !sameField(draft[key], base[key]));
}

/** One value three ways: the person's unless they left it as it was. */
function leaf<T>(base: T, ours: T, theirs: T): T {
  return sameField(ours, base) ? theirs : ours;
}

/**
 * A list three ways, entry by entry under `key`: the person's adds, removes
 * and edits against `base` go onto `theirs`, and every other entry is as
 * `theirs` has it. The person's order comes first, then what `theirs` added,
 * as `inherit` puts a host's own sets before its group's. O(n) over the
 * three lists.
 */
export function mergedEntries<T>(
  base: readonly T[],
  ours: readonly T[],
  theirs: readonly T[],
  key: (entry: T) => string,
): T[] {
  if (sameField(ours, base)) return [...theirs];
  if (sameField(theirs, base)) return [...ours];
  const before = new Map(base.map((entry) => [key(entry), entry]));
  const mine = new Set(ours.map(key));
  const now = new Map(theirs.map((entry) => [key(entry), entry]));
  const out: T[] = [];
  for (const entry of ours) {
    const id = key(entry);
    const was = before.get(id);
    const is = now.get(id);
    // An entry the person left alone follows `theirs`: kept, edited or gone.
    if (was !== undefined && sameField(entry, was)) {
      if (is !== undefined) out.push(is);
    } else out.push(entry);
  }
  for (const entry of theirs) {
    const id = key(entry);
    if (!mine.has(id) && !before.has(id)) out.push(entry);
  }
  return out;
}

/** A text of `separator`-joined entries three ways, as `mergedEntries`. */
function mergedText(
  base: string,
  ours: string,
  theirs: string,
  split: (text: string) => string[],
  key: (entry: string) => string,
  separator: string,
): string {
  if (ours === base) return theirs;
  if (theirs === base) return ours;
  return mergedEntries(split(base), split(ours), split(theirs), key).join(separator);
}

const same = (entry: string) => entry;

/** An environment line's name, or the line when it has none. */
function envKey(line: string): string {
  const entry = envEntry(line);
  return typeof entry === "string" ? line : entry.name;
}

const tagList = (text: string) => list(text) ?? [];

/**
 * The draft (`ours`) over the host as saved now (`theirs`), both from the
 * host the form loaded (`base`), a field at a time: deleting a group saves
 * what the host inherited onto it behind the form. A value the person left
 * as it was takes the saved one, and a value they changed keeps the change.
 * Lists merge entry by entry, so a pattern, variable, tag, forward rule,
 * snippet or highlight set the deletion copied stays beside the person's
 * own. O(n) in the size of the fields.
 */
export function merged(base: HostFields, ours: HostFields, theirs: HostFields): HostFields {
  const scalar = <K extends keyof HostFields>(name: K): HostFields[K] =>
    leaf(base[name], ours[name], theirs[name]);
  // Jump hosts and "connect directly" are one choice, as `resolve_route` reads them.
  const path = leaf(
    { jumps: base.jumps, direct: base.direct },
    { jumps: ours.jumps, direct: ours.direct },
    { jumps: theirs.jumps, direct: theirs.direct },
  );
  return {
    label: scalar("label"),
    address: scalar("address"),
    protocol: scalar("protocol"),
    user: scalar("user"),
    port: scalar("port"),
    group: scalar("group"),
    tags: mergedText(base.tags, ours.tags, theirs.tags, tagList, (tag) => tag.toLowerCase(), ", "),
    notes: scalar("notes"),
    jumps: path.jumps,
    direct: path.direct,
    identityFiles: scalar("identityFiles"),
    identityAgent: scalar("identityAgent"),
    identity: scalar("identity"),
    guard: {
      enabled: leaf(base.guard.enabled, ours.guard.enabled, theirs.guard.enabled),
      allow: mergedText(base.guard.allow, ours.guard.allow, theirs.guard.allow, lines, same, "\n"),
      deny: mergedText(base.guard.deny, ours.guard.deny, theirs.guard.deny, lines, same, "\n"),
    },
    session: {
      forwardAgent: leaf(
        base.session.forwardAgent,
        ours.session.forwardAgent,
        theirs.session.forwardAgent,
      ),
      history: leaf(base.session.history, ours.session.history, theirs.session.history),
      encoding: leaf(base.session.encoding, ours.session.encoding, theirs.session.encoding),
      env: mergedText(
        base.session.env,
        ours.session.env,
        theirs.session.env,
        envLines,
        envKey,
        "\n",
      ),
    },
    rules: mergedEntries(base.rules, ours.rules, theirs.rules, (row) =>
      row.id === null ? `new ${row.uid}` : row.id,
    ),
    startup: mergedEntries(base.startup, ours.startup, theirs.startup, same),
    triggers: mergedEntries(base.triggers, ours.triggers, theirs.triggers, same),
  };
}

function blank(text: string): boolean {
  return text.trim() === "";
}

/** A hidden field's value: the draft when it only clears the field, else as saved. */
function hidden<T>(draft: T, saved: T, cleared: boolean): T {
  return cleared ? draft : saved;
}

/**
 * The saved `NAME=value` lines whose names the draft still has. A draft
 * `envList` refuses keeps every saved line: a bad or repeated line may stand
 * where a saved one was, and the saved value wins. O(n + m).
 */
function keptEnv(draft: string, saved: string): string {
  const env = envList(envLines(draft));
  if (typeof env === "string") return saved;
  const names = new Set(env.map((entry) => entry.name));
  return envLines(saved)
    .filter((line) => {
      const entry = envEntry(line);
      return typeof entry !== "string" && names.has(entry.name);
    })
    .join("\n");
}

/**
 * The draft with each field `shown` leaves out put back as saved, so a hidden
 * field saves nothing the form did not check. A field cleared before the
 * protocol changed stays cleared: a host can drop its jump hosts on its way
 * to Telnet. Entries added or edited there are dropped, and an environment
 * list the backend would refuse keeps every saved variable. O(n + m) over
 * the environment lines and startup snippets.
 */
export function withHiddenSaved(
  draft: HostDraft,
  saved: HostDraft,
  shown: ReturnType<typeof hostFieldsFor>,
): HostDraft {
  const signIn = shown.signIn
    ? draft
    : {
        user: hidden(draft.user, saved.user, blank(draft.user)),
        jumps: hidden(draft.jumps, saved.jumps, blank(draft.jumps)),
        direct: hidden(draft.direct, saved.direct, draft.direct),
        identityFiles: hidden(draft.identityFiles, saved.identityFiles, blank(draft.identityFiles)),
        identityAgent: hidden(draft.identityAgent, saved.identityAgent, blank(draft.identityAgent)),
        identity: hidden(draft.identity, saved.identity, draft.identity === ""),
      };
  const { session } = draft;
  const savedStartup = new Set(saved.startup);
  return {
    ...signIn,
    session: {
      forwardAgent: shown.session.forwardAgent
        ? session.forwardAgent
        : hidden(
            session.forwardAgent,
            saved.session.forwardAgent,
            session.forwardAgent === "inherit",
          ),
      history: shown.session.history
        ? session.history
        : hidden(session.history, saved.session.history, session.history === "inherit"),
      encoding: shown.session.encoding
        ? session.encoding
        : hidden(session.encoding, saved.session.encoding, session.encoding === "inherit"),
      env: shown.session.env ? session.env : keptEnv(session.env, saved.session.env),
    },
    startup: shown.startup ? draft.startup : draft.startup.filter((id) => savedStartup.has(id)),
  };
}

/** The saved rules the draft still lists, as saved; rules not saved yet are dropped. O(n + m). */
export function savedForwards(
  rows: readonly RuleRow[],
  saved: readonly ForwardSpec[],
): ForwardSpec[] {
  const byId = new Map(saved.map((spec) => [spec.id, spec]));
  return rows.flatMap((row) => {
    const spec = row.id === null ? undefined : byId.get(row.id);
    return spec ? [spec] : [];
  });
}

/** `settings` with the highlight sets chosen; unchanged when the choice was not shown. */
export function withTriggers(
  settings: SettingsSpec,
  triggers: readonly string[] | undefined,
): SettingsSpec {
  return triggers === undefined ? settings : { ...settings, triggers: [...triggers] };
}
