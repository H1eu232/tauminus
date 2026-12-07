// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

// Add host (spec 4.4): the form behind Create connection, Quick connect that
// fills it, the check of each field, what a save sends, and how a failed try
// reads. Pure, so the dialog only renders it and the rules are tested
// without a view.

import {
  type HostInput,
  type HostLoginView,
  type HostView,
  type ImportResult,
  type SshConfigHost,
  type IdentityView,
  SessionCommandError,
  type SettingsSpec,
} from "@/ipc/index.ts";
import {
  formatEndpoint,
  isUserName,
  parseDestination,
  parseJumps,
} from "@/features/ssh/destination.ts";

/** The steps of Add host, in order (4.4-R5). */
export const STEPS = ["connection", "verify", "preflight", "environment", "ready"] as const;
export type Step = (typeof STEPS)[number];

export const STEP_LABEL: Record<Step, string> = {
  connection: "Connection",
  verify: "Verify identity",
  preflight: "Preflight",
  environment: "Choose environment",
  ready: "Ready",
};

/**
 * How the host signs the user in. A key and a security key name one
 * identity, so nothing else is tried in its place (spec 18.1-R8).
 */
export type AuthMethod = "key" | "agent" | "password" | "fido2";

/** `value` as a method, when it names one. */
export const authMethod = (value: string): AuthMethod | undefined =>
  AUTH_METHODS.find(([method]) => method === value)?.[0];

export const AUTH_METHODS: readonly (readonly [AuthMethod, string])[] = [
  ["key", "Private key"],
  ["agent", "SSH agent"],
  ["password", "Password"],
  ["fido2", "Security key (FIDO2)"],
];

/** The identity choice that means a key file on this computer. */
export const KEY_FILE = ":file";

/** What the person typed, as typed: every value stays editable (4.4-R1). */
export interface HostForm {
  quick: string;
  name: string;
  host: string;
  port: string;
  user: string;
  auth: AuthMethod;
  /** A vault identity's id, {@link KEY_FILE}, or "" for none chosen. */
  identity: string;
  keyFile: string;
  /** Jump hosts as `ssh -J` takes them, or `socks5://` or `http://` proxy. */
  jump: string;
  /** Seconds; empty keeps the Connections setting. */
  keepalive: string;
  timeout: string;
  /** Other options, one `Name value` per line: see {@link parseOptions}. */
  options: string;
}

/** A field that can be wrong, so its message shows at it (4.4-R4). */
export type FormField =
  | "quick"
  | "name"
  | "host"
  | "port"
  | "user"
  | "auth"
  | "identity"
  | "keyFile"
  | "jump"
  | "keepalive"
  | "timeout"
  | "options";
export type FieldErrors = Partial<Record<FormField, string>>;

/** The fields inside Advanced: a submit with one wrong opens it. */
export const ADVANCED_FIELDS: readonly FormField[] = ["jump", "keepalive", "timeout", "options"];

const SECURITY_KEY = /^sk-/;

/** Whether `identity` signs with a security key (`sk-` public key). */
export const isSecurityKey = (identity: IdentityView): boolean =>
  SECURITY_KEY.test(identity.publicKey ?? "");

/**
 * The identities a method can use: keys, for FIDO2 only security keys, and
 * for a password those that hold one (ADR 0007).
 */
export function identitiesFor(auth: AuthMethod, identities: readonly IdentityView[]) {
  if (auth === "password") return identities.filter((i) => i.hasPassword);
  if (auth !== "key" && auth !== "fido2") return [];
  return identities.filter((i) => i.hasKey && isSecurityKey(i) === (auth === "fido2"));
}

const DEFAULT_KEY_FILE: Record<"key" | "fido2", string> = {
  key: "~/.ssh/id_ed25519",
  fido2: "~/.ssh/id_ed25519_sk",
};

/**
 * The form for a new host: a private key, the first vault key when there is
 * one, else the usual key file.
 */
export function emptyForm(identities: readonly IdentityView[] = []): HostForm {
  return withAuth(
    {
      quick: "",
      name: "",
      host: "",
      port: "22",
      user: "",
      auth: "key",
      identity: "",
      keyFile: "",
      jump: "",
      keepalive: "",
      timeout: "",
      options: "",
    },
    "key",
    identities,
  );
}

/** Switches the method, choosing an identity it can use when none fits. */
export function withAuth(
  form: HostForm,
  auth: AuthMethod,
  identities: readonly IdentityView[],
): HostForm {
  // A password keeps a chosen identity that holds one, else asks when connecting.
  if (auth === "password") {
    const keeps = identitiesFor(auth, identities).some((i) => i.id === form.identity);
    return { ...form, auth, identity: keeps ? form.identity : "" };
  }
  if (auth !== "key" && auth !== "fido2") return { ...form, auth };
  const usable = identitiesFor(auth, identities);
  // A key file the person typed stays; the other method's usual file does not.
  const file = form.keyFile.trim();
  const typed = file !== "" && !Object.values(DEFAULT_KEY_FILE).includes(file);
  const keeps =
    (form.identity === KEY_FILE && (typed || file === DEFAULT_KEY_FILE[auth])) ||
    usable.some((i) => i.id === form.identity);
  if (keeps) return { ...form, auth };
  const first = usable[0];
  return first
    ? { ...form, auth, identity: first.id }
    : { ...form, auth, identity: KEY_FILE, keyFile: DEFAULT_KEY_FILE[auth] };
}

/** Picks `identity` from the list; a key file starts as the method's usual one. */
export function withChoice(form: HostForm, identity: string): HostForm {
  const blank = form.keyFile.trim() === "";
  const auth = form.auth === "fido2" ? "fido2" : "key";
  return identity === KEY_FILE && blank
    ? { ...form, identity, keyFile: DEFAULT_KEY_FILE[auth] }
    : { ...form, identity };
}

/**
 * Signs in with vault identity `id` next time, by the method its key needs,
 * or by its password when it holds no key.
 */
export function withIdentity(form: HostForm, identity: IdentityView): HostForm {
  const auth =
    !identity.hasKey && identity.hasPassword
      ? "password"
      : isSecurityKey(identity)
        ? "fido2"
        : "key";
  return { ...form, auth, identity: identity.id };
}

/**
 * The vault identity the form signs in with, when it names a user: that
 * user replaces the host's (ADR 0007), so the form must say the same.
 */
export function identityUser(
  form: HostForm,
  identities: readonly IdentityView[],
): { name: string; user: string } | undefined {
  if (form.auth === "agent") return undefined;
  const chosen = identities.find((i) => i.id === form.identity);
  return chosen?.user ? { name: chosen.name, user: chosen.user } : undefined;
}

/** The vault identity a host signs in with, and the user it names, if known. */
export interface SignsAs {
  name: string;
  /** Absent when the identity names no user, or the vault is locked. */
  user: string | undefined;
  /** From a group or the Connections settings, not chosen in the form. */
  inherited: boolean;
  /** The vault is locked, so the identity's user is not known yet. */
  locked: boolean;
  /** Whether it holds a key; absent while that is not known. */
  key: boolean | undefined;
}

/**
 * The vault identity `draft` signs in with: the one it sets, else one the
 * host inherits from a group or the Connections settings, as `login` read
 * it for that draft. Its user replaces the host's (ADR 0007). A `login`
 * read for an earlier draft that set an identity says nothing of one that
 * inherits. O(n).
 */
export function signsAs(
  draft: HostInput,
  identities: readonly IdentityView[],
  login?: HostLoginView,
): SignsAs | undefined {
  const seen = login?.identity ?? undefined;
  const own = draft.settings?.identity;
  if (own) {
    const known = identities.find((i) => i.id === own);
    if (known) {
      const { name, user, hasKey } = known;
      return { name, user: user ?? undefined, inherited: false, locked: false, key: hasKey };
    }
    // Not listed: the vault is locked, which lists nothing, or the id is gone.
    const read = seen && !seen.inherited && seen.id === own ? seen : undefined;
    return {
      name: read?.name ?? own,
      user: read?.user ?? undefined,
      inherited: false,
      locked: read ? read.locked : identities.length === 0,
      key: undefined,
    };
  }
  if (!seen?.inherited) return undefined;
  const known = identities.find((i) => i.id === seen.id);
  return {
    name: known?.name ?? seen.name ?? seen.id,
    user: (known ? known.user : seen.user) ?? undefined,
    inherited: true,
    locked: !known && seen.locked,
    key: known?.hasKey,
  };
}

/**
 * The identity the host inherits whose vault key is tried before the agent
 * or key file the form chooses, or may be, while the vault is locked
 * (ADR 0007). The form says so, and goes on: the agent or the key file is
 * tried next.
 */
export function keyFirst(
  form: HostForm,
  draft: HostInput,
  identities: readonly IdentityView[],
  login?: HostLoginView,
): SignsAs | undefined {
  if (!agentOrKeyFile(form)) return undefined;
  const signs = signsAs(draft, identities, login);
  return signs?.inherited && signs.key !== false ? signs : undefined;
}

/**
 * Whether the form signs in with the SSH agent or a key file on this
 * computer, which a vault key the host inherits goes before.
 */
export function agentOrKeyFile(form: HostForm): boolean {
  return (
    form.auth === "agent" ||
    ((form.auth === "key" || form.auth === "fido2") && form.identity === KEY_FILE)
  );
}

/** Fills an empty User name with the user of the chosen identity. */
export function withIdentityUser(form: HostForm, identities: readonly IdentityView[]): HostForm {
  const signs = identityUser(form, identities);
  return signs && form.user.trim() === "" ? { ...form, user: signs.user } : form;
}

/**
 * The address the Host name or IP field holds, with the brackets an IPv6
 * address may be typed in taken off: the host is saved without them. A
 * name in brackets keeps them, and fails the check.
 */
export function hostOf(text: string): string {
  const host = text.trim();
  const bracketed = /^\[([^\]]*:[^\]]*)\]$/.exec(host);
  return bracketed ? (bracketed[1] ?? "") : host;
}

/** The characters Rust's `char::is_whitespace` takes, which `str::trim` cuts. */
const RUST_SPACE =
  "\\t\\n\\v\\f\\r \\u0085\\u00a0\\u1680\\u2000-\\u200a\\u2028\\u2029\\u202f\\u205f\\u3000";
const RUST_TRIM = new RegExp(`^[${RUST_SPACE}]+|[${RUST_SPACE}]+$`, "gu");
/** Runs of Rust white space, as `str::split_whitespace` splits on them. */
export const RUST_WORDS = new RegExp(`[${RUST_SPACE}]+`, "u");

/**
 * `text` as Rust's `str::trim` leaves it. JavaScript's `trim` also cuts
 * U+FEFF and keeps U+0085, so a check on what the backend reads uses this. O(n).
 */
export function rustTrim(text: string): string {
  return text.replace(RUST_TRIM, "");
}

/**
 * Why the address the form sends for `text` (see {@link hostOf}) is not
 * one `HostName::parse` takes once the backend trims it, or undefined. O(n).
 */
export function hostProblem(text: string): string | undefined {
  const host = rustTrim(hostOf(text));
  if (host === "") return "Enter a host name or IP address";
  if (host.includes("@")) return "Enter the user in User name, and only the host here";
  if (/^[^:]+:\d*$/.test(host) || /^\[[^\]]*\]:\d*$/.test(host)) {
    return "Enter the port in Port, and only the host here";
  }
  return isHostName(host) ? undefined : "Use a host name, an IPv4 address or an IPv6 address";
}

/** Longest name `Label::parse` takes, in characters. */
const MAX_LABEL = 128;

/**
 * Why `Label::parse` refuses the name `text`, or undefined: it trims, then
 * takes 1 to 128 characters with no control character. `empty` is the
 * message for nothing but white space. O(n).
 */
export function labelProblem(text: string, empty: string): string | undefined {
  const label = rustTrim(text);
  if (label === "") return empty;
  if (Array.from(label).length > MAX_LABEL || /\p{Cc}/u.test(label)) {
    return `Use at most ${MAX_LABEL} characters, with no control characters`;
  }
  return undefined;
}

export const USER_RULE =
  "Use letters, digits, dot, dash, underscore or @, not starting with a dash";

/** Most jump hosts one connect takes (`SshTarget::MAX_JUMPS`). */
export const MAX_JUMPS = 8;
/** Most entries the backend reads in one list setting (`MAX_LIST`). */
export const MAX_LIST = 32;

/**
 * Why `Hop::parse` refuses one jump host as the form sends it, or
 * undefined: `[ssh://][user@]host[:port]`, an IPv6 address in brackets when
 * a port follows. Nothing is trimmed. O(n).
 */
export function hopProblem(text: string): string | undefined {
  const bare = text.startsWith("ssh://") ? text.slice("ssh://".length) : text;
  const at = bare.lastIndexOf("@");
  if (at >= 0 && !isUserName(bare.slice(0, at))) {
    return `${text}: the user name must be 1 to 64 letters, digits, dot, dash, underscore or @, not starting with a dash`;
  }
  const rest = bare.slice(at + 1);
  let host = rest;
  let port: string | undefined;
  if (rest.startsWith("[")) {
    const close = rest.indexOf("]");
    if (close < 0) return `${text}: missing ]`;
    host = rest.slice(1, close);
    const after = rest.slice(close + 1);
    if (after !== "" && !after.startsWith(":")) return `${text}: expected :port after ]`;
    port = after === "" ? undefined : after.slice(1);
  } else if (rest.split(":").length === 2) {
    [host = "", port] = rest.split(":");
  }
  // As Rust's `u16::from_str`: digits after an optional +, then above 0.
  if (
    port !== undefined &&
    !(/^\+?\d+$/u.test(port) && Number(port) >= 1 && Number(port) <= 65_535)
  ) {
    return `${text}: the port must be 1 to 65535`;
  }
  return isHostName(host)
    ? undefined
    : `${text}: use a host name, an IPv4 address or an IPv6 address`;
}

/**
 * Why the backend refuses the jump hosts `hops`, as sent, or undefined: at
 * most 32 in the list and 8 on a host, each one {@link hopProblem} takes,
 * and none beside a `ProxyCommand` route. O(n) in the text.
 */
export function jumpsProblem(hops: readonly string[], proxyCommand: boolean): string | undefined {
  const tooMany = `At most ${MAX_JUMPS} jump hosts`;
  if (hops.length > MAX_LIST) return tooMany;
  for (const hop of hops) {
    const problem = hopProblem(hop);
    if (problem) return problem;
  }
  if (hops.length > MAX_JUMPS) return tooMany;
  if (proxyCommand && hops.length > 0) {
    return "This host connects through a ProxyCommand from ~/.ssh/config, which takes no jump hosts";
  }
  return undefined;
}

/**
 * As the backend's `HostName::parse` takes a new name: an IPv6 literal, or
 * labels of letters, digits, `-` and `_` joined by dots. O(n).
 */
export function isHostName(host: string): boolean {
  if (host === "" || host.length > 253) return false;
  if (host.includes(":")) return isIpv6(host);
  if (!/^[\w.-]+$/.test(host)) return false;
  return host
    .replace(/\.+$/, "")
    .split(".")
    .every((label) => label !== "" && label.length <= 63 && !/^-|-$/.test(label));
}

const HEX_GROUP = /^[\dA-Fa-f]{1,4}$/;
const OCTET = /^(0|[1-9]\d{0,2})$/;

/** An IPv4 address as the standard library reads one: four octets, no leading zero. */
function isIpv4(text: string): boolean {
  const octets = text.split(".");
  return octets.length === 4 && octets.every((o) => OCTET.test(o) && Number(o) <= 255);
}

/** An IP address as Rust's `IpAddr::from_str` reads one, with no brackets or zone. O(n). */
export function isIpAddress(text: string): boolean {
  return text.includes(":") ? isIpv6(text) : isIpv4(text);
}

/**
 * An IPv6 literal as the standard library reads one: eight groups, or
 * fewer around a single `::`, the last two maybe an IPv4 address. No zone
 * (`%eth0`): `%` starts a `ProxyCommand` token. O(n).
 */
function isIpv6(text: string): boolean {
  let groups = text;
  const v4 = /^(.*:)([^:]*\.[^:]*)$/.exec(text);
  if (v4) {
    if (!isIpv4(v4[2] ?? "")) return false;
    groups = `${v4[1] ?? ""}0:0`;
  }
  const halves = groups.split("::");
  if (halves.length > 2) return false;
  const all = halves.flatMap((half) => (half === "" ? [] : half.split(":")));
  if (!all.every((group) => HEX_GROUP.test(group))) return false;
  return halves.length === 2 ? all.length <= 7 : all.length === 8;
}

/**
 * Fills the form from Quick connect: `user@host[:port]`, a bare address, or
 * an IPv6 address in brackets. A part the text leaves out keeps what the
 * form had. The name follows the host until the person types their own.
 * Text that is not a destination yet only updates Quick connect. O(n).
 */
export function applyQuick(form: HostForm, quick: string): HostForm {
  const next = { ...form, quick };
  // 0 is never a port the text names, so it marks a port left out.
  const parsed = parseDestination(quick, 0);
  if (!parsed.ok) return next;
  const { user, host, port } = parsed.value;
  const followsHost = form.name === "" || form.name === shortName(form.host);
  return {
    ...next,
    host,
    user: user === "" ? form.user : user,
    port: port === 0 ? form.port : String(port),
    name: followsHost ? shortName(host) : form.name,
  };
}

/** `build-01.internal` → `build-01`; an IP address stays whole. */
function shortName(host: string): string {
  if (host === "" || host.includes(":") || /^[\d.]+$/.test(host)) return host;
  return host.split(".")[0] ?? host;
}

const PROXY_URL = /^(socks5|http):\/\/(.+)$/i;

/** A proxy URL's parts, or why it is not one. */
function parseProxy(
  text: string,
): { kind: "socks5" | "httpConnect"; host: string; port: number } | string | undefined {
  const match = PROXY_URL.exec(text.trim());
  if (!match) return undefined;
  const parsed = parseDestination(match[2] ?? "", 0);
  if (!parsed.ok || parsed.value.user !== "" || parsed.value.port === 0) {
    return "Write a proxy as socks5://host:port or http://host:port";
  }
  return {
    kind: match[1]?.toLowerCase() === "socks5" ? "socks5" : "httpConnect",
    host: parsed.value.host,
    port: parsed.value.port,
  };
}

function seconds(text: string, min: number, max: number): boolean {
  const value = text.trim();
  return value === "" || (/^\d{1,4}$/.test(value) && Number(value) >= min && Number(value) <= max);
}

/** Each field's message, or none when the field is right. O(n). */
export function validate(
  form: HostForm,
  identities: readonly IdentityView[] = [],
  context: {
    /** The saved host the form checks: a field it inherits may stay empty. */
    saved?: SavedForm | undefined;
    /** Who the form signs in as, from the backend. */
    login?: HostLoginView | undefined;
  } = {},
): FieldErrors {
  const errors: FieldErrors = {};
  if (form.quick.trim()) {
    const quick = parseDestination(form.quick, 0);
    if (!quick.ok) errors.quick = quick.error;
  }
  const draft = toInput(form, context.saved);
  const name = labelProblem(draft.label, "Enter a name for this host");
  if (name) errors.name = name;
  const host = hostProblem(form.host);
  if (host) errors.host = host;
  const inherits = context.saved?.host.settings;
  const port = form.port.trim();
  if (port === "" && inherits && inherits.port == null) {
    // Empty, as saved: the host keeps the port it inherits.
  } else if (!/^\d{1,5}$/.test(port) || Number(port) < 1 || Number(port) > 65_535) {
    errors.port = "Port must be 1 to 65535";
  }
  const user = form.user.trim();
  if (user === "") {
    if (!inherits || inherits.user != null) errors.user = "Enter the user name to log in as";
  } else if (!isUserName(user)) {
    errors.user = USER_RULE;
  } else {
    const signs = signsAs(draft, identities, context.login);
    if (signs?.user !== undefined && signs.user !== user) {
      errors.user = signs.inherited
        ? `${signs.name}, which this host inherits, signs in as ${signs.user}: enter ${signs.user}`
        : `${signs.name} signs in as ${signs.user}: enter ${signs.user}, or choose another identity`;
    }
  }
  // A saved host's authentication left as it showed is not written, so it
  // needs no choice: it signs in as before.
  if (authWritten(form, context.saved)) {
    if (form.auth === "key" || form.auth === "fido2") {
      if (form.identity === "") errors.identity = "Choose an identity";
      else if (form.identity === KEY_FILE && form.keyFile.trim() === "") {
        errors.keyFile = "Enter the path of a key file";
      }
    }
  }
  const jump = form.jump.trim();
  if (jump !== "") {
    const proxy = parseProxy(jump);
    if (typeof proxy === "string") errors.jump = proxy;
    else if (proxy === undefined) {
      const hops = parseJumps(jump);
      // The hops as `routeSettings` sends them, which the backend reads again.
      const problem = hops.ok
        ? jumpsProblem(
            hops.value.map((hop) => formatEndpoint(hop)),
            false,
          )
        : hops.error;
      if (problem) errors.jump = problem;
    }
  }
  if (!seconds(form.keepalive, 0, 300)) {
    errors.keepalive = "Keepalive must be 0 to 300 seconds";
  }
  if (!seconds(form.timeout, 5, 120)) errors.timeout = "Timeout must be 5 to 120 seconds";
  const options = parseOptions(form.options);
  if (!options.ok) errors.options = options.error;
  return errors;
}

/** Where an option that Other options does not take is set instead. */
const ELSEWHERE: Record<string, string> = {
  hostname: "Set the host in Host name or IP",
  user: "Set the user in User name",
  port: "Set the port in Port",
  proxyjump: "Set jump hosts in Jump host / proxy",
  serveraliveinterval: "Set it in Keepalive",
  connecttimeout: "Set it in Connect timeout",
  identityfile: "Choose the key in Authentication",
  identitiesonly: "Authentication sets it from the key you choose",
  preferredauthentications: "Choose the method in Authentication",
  pubkeyauthentication: "Choose the method in Authentication",
  passwordauthentication: "Choose the method in Authentication",
  stricthostkeychecking: "Host keys are always checked, in Verify identity",
  userknownhostsfile: "Host keys are always checked, in Verify identity",
  globalknownhostsfile: "Host keys are always checked, in Verify identity",
  proxycommand: "Tauminus never runs a command from a host's options",
  localcommand: "Tauminus never runs a command from a host's options",
  permitlocalcommand: "Tauminus never runs a command from a host's options",
  remotecommand: "Tauminus never runs a command from a host's options",
  knownhostscommand: "Tauminus never runs a command from a host's options",
};

/** The backend's limits on a host's environment (`EnvVar::parse`). */
const ENV_NAME = /^[A-Za-z_][A-Za-z0-9_]{0,63}$/;
const MAX_ENV = 32;
const MAX_ENV_VALUE = 1024;
// oxlint-disable-next-line no-control-regex -- the control characters ssh refuses
const CONTROL = /[\u0000-\u0008\u000a-\u001f\u007f-\u009f]/;
/**
 * Every control character, tab included, as Rust's `char::is_control`
 * reads them: what `IdentityAgent::parse` refuses. Only SetEnv takes a tab.
 */
// oxlint-disable-next-line no-control-regex -- the control characters the backend refuses
const ANY_CONTROL = /[\u0000-\u001f\u007f-\u009f]/;

/**
 * `SetEnv`'s words, as ssh splits them: on spaces, but not inside double
 * quotes, where `\"` and `\\` stand for `"` and `\`. Undefined when a quote
 * is left open. O(n).
 */
function words(text: string): string[] | undefined {
  const out: string[] = [];
  let word: string | undefined;
  let quoted = false;
  for (let at = 0; at < text.length; at += 1) {
    const c = text[at] ?? "";
    if (quoted && c === "\\" && (text[at + 1] === '"' || text[at + 1] === "\\")) {
      word = (word ?? "") + text[at + 1];
      at += 1;
    } else if (c === '"') {
      quoted = !quoted;
      word ??= "";
    } else if (!quoted && /\s/.test(c)) {
      if (word !== undefined) out.push(word);
      word = undefined;
    } else {
      word = (word ?? "") + c;
    }
  }
  if (quoted) return undefined;
  if (word !== undefined) out.push(word);
  return out;
}

/**
 * Why `IdentityAgent::parse` refuses `text`, which it trims first, or
 * undefined. O(n).
 */
export function agentProblem(text: string): string | undefined {
  const value = rustTrim(text);
  if (value === "" || new TextEncoder().encode(value).length > 4096 || ANY_CONTROL.test(value)) {
    return "IdentityAgent takes none, SSH_AUTH_SOCK, $NAME or an absolute path";
  }
  if (value.startsWith("$")) {
    return /^\$(\{[A-Za-z_][A-Za-z0-9_]*\}|[A-Za-z_][A-Za-z0-9_]*)$/.test(value)
      ? undefined
      : `${value} is not a variable name`;
  }
  if (/^none$/i.test(value) || value === "SSH_AUTH_SOCK") return undefined;
  // Absolute on any OS, as the backend reads it: `/…`, `~` or `~/…`, a
  // Windows pipe or UNC path (`\\…`), or a drive (`C:\…`).
  const absolute = /^(\/|~$|~\/|\\\\)/.test(value) || /^[A-Za-z]:[\\/]/.test(value);
  return absolute ? undefined : `${value} is not an absolute path`;
}

/**
 * Other options, as `ssh -o` writes them: `Name value` or `Name=value`, one
 * per line, names in any case; blank lines and `#` comments are skipped.
 * Only what the SSH backend honours is taken: `ForwardAgent yes|no`,
 * `SetEnv NAME=value …` and `IdentityAgent`. Any other option is refused
 * with where to set it, or why Tauminus does not use it (ADR 0005). O(n).
 */
export function parseOptions(
  text: string,
): { ok: true; settings: SettingsSpec } | { ok: false; error: string } {
  const settings: SettingsSpec = {};
  for (const [at, raw] of text.split("\n").entries()) {
    const line = raw.trim();
    if (line === "" || line.startsWith("#")) continue;
    const match = /^([A-Za-z]+)\s*(?:=\s*|\s+)(.*)$/.exec(line);
    const fail = (why: string) => ({ ok: false as const, error: `Line ${at + 1}: ${why}` });
    if (!match) return fail("Write an option as Name value, or Name=value");
    const name = match[1] ?? "";
    const value = (match[2] ?? "").trim();
    const key = name.toLowerCase();
    if (key === "forwardagent") {
      if (!/^(yes|no)$/i.test(value)) return fail("ForwardAgent takes yes or no");
      settings.forwardAgent = value.toLowerCase() === "yes";
    } else if (key === "setenv") {
      const pairs = words(value);
      if (pairs === undefined) return fail("A quote in SetEnv is not closed");
      const env = [...(settings.env ?? [])];
      for (const pair of pairs) {
        const split = pair.indexOf("=");
        const envName = split < 0 ? pair : pair.slice(0, split);
        const envValue = pair.slice(split + 1);
        if (split < 0 || !ENV_NAME.test(envName)) return fail("SetEnv takes NAME=value pairs");
        if (envValue.length > MAX_ENV_VALUE || CONTROL.test(envValue)) {
          return fail(`The value of ${envName} is too long, or holds a control character`);
        }
        // As OpenSSH does: the first value of a name is the one sent.
        if (!env.some((e) => e.name === envName)) env.push({ name: envName, value: envValue });
      }
      if (env.length > MAX_ENV) return fail(`SetEnv takes at most ${MAX_ENV} variables`);
      settings.env = env;
    } else if (key === "identityagent") {
      const problem = agentProblem(value);
      if (problem) return fail(problem);
      settings.identityAgent = value;
    } else {
      return fail(ELSEWHERE[key] ?? `Tauminus does not use ${name}`);
    }
  }
  return { ok: true, settings };
}

/** A `SetEnv` value as {@link words} reads it back. */
const envWord = (value: string) =>
  /[\s"\\]/.test(value) ? `"${value.replaceAll(/["\\]/g, (c) => `\\${c}`)}"` : value;

/** Other options from a saved host's settings, as {@link parseOptions} reads them. */
function optionsText(s: SettingsSpec): string {
  const lines: string[] = [];
  if (s.forwardAgent != null) lines.push(`ForwardAgent ${s.forwardAgent ? "yes" : "no"}`);
  if (s.env?.length) {
    lines.push(`SetEnv ${s.env.map((e) => `${e.name}=${envWord(e.value)}`).join(" ")}`);
  }
  if (s.identityAgent) lines.push(`IdentityAgent ${s.identityAgent}`);
  return lines.join("\n");
}

/** The fields Add host shows, from a saved host, as a later step reopens it. */
export function formFrom(host: HostView, identities: readonly IdentityView[]): HostForm {
  const s = host.settings;
  const base: HostForm = {
    ...emptyForm(identities),
    // None chosen, as saved: the host signs in as its groups or the
    // Connections settings say, not with the first vault key.
    identity: "",
    keyFile: "",
    name: host.label,
    host: host.address,
    // Empty when inherited, so a check that changes nothing keeps it so.
    port: s.port == null ? "" : String(s.port),
    user: s.user ?? "",
    jump: jumpText(s),
    options: optionsText(s),
  };
  // An identity whose password alone signs in, as Add host saves one.
  if (s.identity && s.methods?.includes("password") && !s.methods.includes("publicKey")) {
    return { ...base, auth: "password", identity: s.identity };
  }
  if (s.identity) return withIdentityId(base, s.identity, identities);
  if (s.identityFiles?.length) {
    const file = s.identityFiles[0] ?? "";
    return {
      ...base,
      auth: file.endsWith("_sk") ? "fido2" : "key",
      identity: KEY_FILE,
      keyFile: file,
    };
  }
  if (s.methods?.length === 1 && s.methods[0] === "agent") return { ...base, auth: "agent" };
  if (s.methods?.includes("password")) return { ...base, auth: "password" };
  return base;
}

function withIdentityId(form: HostForm, id: string, identities: readonly IdentityView[]): HostForm {
  const known = identities.find((i) => i.id === id);
  // A locked vault lists nothing: the id is kept as saved.
  return known ? withIdentity(form, known) : { ...form, auth: "key", identity: id };
}

/** `host:port`, with an IPv6 address in brackets. */
const hostPort = (host: string, port: number) =>
  `${host.includes(":") ? `[${host}]` : host}:${port}`;

function jumpText(s: SettingsSpec): string {
  const route = s.route;
  if (route?.kind === "socks5") return `socks5://${hostPort(route.host, route.port)}`;
  if (route?.kind === "httpConnect") return `http://${hostPort(route.host, route.port)}`;
  return (s.jumps ?? []).join(", ");
}

/** The `ProxyCommand` an imported host keeps, which Add host never edits. */
export function importedCommand(host: HostView | undefined): string | undefined {
  const route = host?.settings.route;
  return route?.kind === "proxyCommand" ? route.command : undefined;
}

/**
 * A saved host Add host checks, with the form it showed when it opened.
 * A save writes what changed from that form. Built again later, the form
 * would read a vault identity by the vault as it is then: one that locked
 * meanwhile turns a password identity into a key, and an untouched save
 * would rewrite how the host signs in.
 */
export interface SavedForm {
  readonly host: HostView;
  readonly shown: HostForm;
}

/** The saved host and the form Add host shows for it, read once as it opens. */
export function savedForm(host: HostView, identities: readonly IdentityView[]): SavedForm {
  return { host, shown: formFrom(host, identities) };
}

/**
 * Whether a save or a try writes the form's authentication: always for a
 * new host; for a saved one, once Method, Identity or Key file changed
 * from what it showed when it opened.
 */
export function authWritten(form: HostForm, saved: SavedForm | undefined): boolean {
  if (!saved) return true;
  const was = saved.shown;
  return form.auth !== was.auth || form.identity !== was.identity || form.keyFile !== was.keyFile;
}

/**
 * What a save or a try sends. Settings Add host does not show keep the
 * saved host's values; a `ProxyCommand` stays as imported (ADR 0005).
 */
export function toInput(form: HostForm, opened?: SavedForm): HostInput {
  const saved = opened?.host;
  const settings: SettingsSpec = { ...saved?.settings };
  // A saved host keeps what the form left as it showed it: an empty field
  // still inherits, and the key files, methods or options the form cannot
  // show stay as saved. Only a field the user changed is written.
  const was = opened?.shown;
  const changed = (...fields: (keyof HostForm)[]) => !was || fields.some((f) => form[f] !== was[f]);
  if (changed("user")) settings.user = form.user.trim() || null;
  if (changed("port")) settings.port = form.port.trim() === "" ? null : Number(form.port.trim());
  if (authWritten(form, opened)) Object.assign(settings, authSettings(form));
  if (importedCommand(saved) === undefined && changed("jump")) {
    Object.assign(settings, routeSettings(form, saved));
  }
  if (changed("options")) {
    // What Other options leaves out is unset, so the group's value applies.
    const options = parseOptions(form.options);
    Object.assign(
      settings,
      { forwardAgent: null, env: null, identityAgent: null },
      options.ok ? options.settings : {},
    );
  }
  return {
    id: saved?.id ?? null,
    label: form.name.trim(),
    address: hostOf(form.host),
    group: saved?.group ?? null,
    tags: saved?.tags ?? [],
    settings,
    // Absent would be SSH: a saved Mosh host stays one.
    ...(saved && { protocol: saved.protocol }),
  };
}

function authSettings(form: HostForm): SettingsSpec {
  const none = { identity: null, identityFiles: null, identitiesOnly: null };
  if (form.auth === "agent") return { ...none, methods: ["agent"] };
  // A vault identity's password, or one asked when connecting.
  if (form.auth === "password") {
    const identity = form.identity === "" || form.identity === KEY_FILE ? null : form.identity;
    return { ...none, identity, methods: ["password", "keyboardInteractive"] };
  }
  // Only the chosen key: no agent key or default key file in its place.
  // A vault key needs `publicKey` to be offered at all; under
  // IdentitiesOnly with no file listed, it is the only key tried.
  // Keyboard-interactive stays for a second factor after the key.
  return {
    identity: form.identity === KEY_FILE ? null : form.identity,
    identityFiles: form.identity === KEY_FILE ? [form.keyFile.trim()] : [],
    identitiesOnly: true,
    methods: ["publicKey", "keyboardInteractive"],
  };
}

function routeSettings(form: HostForm, saved?: HostView): SettingsSpec {
  const jump = form.jump.trim();
  const proxy = parseProxy(jump);
  if (proxy !== undefined && typeof proxy !== "string") {
    return { route: { kind: proxy.kind, host: proxy.host, port: proxy.port }, jumps: [] };
  }
  if (jump === "") {
    // Cleared on a host that had some: none. Never set: the group's.
    const had = Boolean(saved?.settings.jumps?.length) || saved?.settings.route != null;
    return had ? { route: { kind: "direct" }, jumps: [] } : { route: null, jumps: null };
  }
  const hops = parseJumps(jump);
  return {
    route: { kind: "direct" },
    jumps: hops.ok ? hops.value.map((hop) => formatEndpoint(hop)) : [],
  };
}

/** The limits typed in Advanced, or none when both keep the setting. */
export function limitsOf(
  form: HostForm,
): { timeout: number | null; keepalive: number | null } | null {
  const timeout = form.timeout.trim();
  const keepalive = form.keepalive.trim();
  if (timeout === "" && keepalive === "") return null;
  return {
    timeout: timeout === "" ? null : Number(timeout),
    keepalive: keepalive === "" ? null : Number(keepalive),
  };
}

/** The Connections settings Advanced's limits override for the host. */
export const LIMIT_SETTINGS = {
  timeout: "connections.timeout",
  keepalive: "connections.keepalive",
} as const;

/** Why a try did not sign in, as the Connection step shows it. */
export interface Failure {
  kind: "offline" | "auth" | "other";
  title: string;
  message: string;
}

/**
 * How a failed try reads, or `undefined` when the user cancelled it. A
 * timeout or an unreachable address is offline; a refused credential is
 * authentication; anything else is shown as the host said it.
 */
export function failureOf(error: unknown): Failure | undefined {
  const message = error instanceof Error ? error.message : String(error);
  const code = error instanceof SessionCommandError ? error.code : undefined;
  switch (code) {
    case "cancelled":
      return undefined;
    case "connect_failed":
    case "timed_out":
      return { kind: "offline", title: "Host unreachable", message };
    case "auth_failed":
      return { kind: "auth", title: "Authentication failed", message };
    case "vault_locked":
      return {
        kind: "other",
        title: "The vault is locked",
        message: "Unlock the vault to sign in with this identity, then connect again.",
      };
    default:
      return { kind: "other", title: "Could not connect", message };
  }
}

/**
 * The vault identity whose credential a try of `draft` offered: the one the
 * draft sets, else the one it inherits as `login` read it (ADR 0007). Its key
 * is offered when the methods the try used let a key sign in, and its
 * password when they let a password in: the draft's own methods, else those
 * it inherits from its group or the Connections settings, as `login` read
 * them. Unread, the default methods offer both. An identity the vault does
 * not list (locked) counts as offered.
 */
export function triedIdentity(
  draft: HostInput,
  login: HostLoginView | undefined,
  identities: readonly IdentityView[],
): string | undefined {
  const seen = login?.identity;
  const id = draft.settings?.identity ?? (seen?.inherited ? seen.id : undefined);
  if (id === undefined) return undefined;
  const methods = draft.settings?.methods ?? login?.methods;
  const identity = identities.find((i) => i.id === id);
  const takes = (...names: string[]) => !methods || methods.some((m) => names.includes(m));
  const key = (identity?.hasKey ?? true) && takes("publicKey", "agent");
  const password = (identity?.hasPassword ?? true) && takes("password", "keyboardInteractive");
  return key || password ? id : undefined;
}

/**
 * The vault identity whose password a Password form with none of its own
 * sends first: the one the host inherits from its group or the Connections
 * settings, as `login` read it (ADR 0007). Locked, the vault cannot say what
 * it holds, so it may. None: the password is asked when connecting.
 */
export function inheritedPassword(
  form: HostForm,
  login: HostLoginView | undefined,
  identities: readonly IdentityView[],
): { name: string; locked: boolean } | undefined {
  if (form.auth !== "password" || form.identity !== "") return undefined;
  const seen = login?.identity;
  if (!seen?.inherited) return undefined;
  const known = identities.find((i) => i.id === seen.id);
  if (known) return known.hasPassword ? { name: known.name, locked: false } : undefined;
  return seen.locked ? { name: seen.name ?? seen.id, locked: true } : undefined;
}

/**
 * The vault identities to offer after a refused credential: all but the one
 * `tried`, with a key or a password to sign in with.
 */
export function otherIdentities(
  tried: string | undefined,
  identities: readonly IdentityView[],
): IdentityView[] {
  return identities.filter((i) => (i.hasKey || i.hasPassword) && i.id !== tried);
}

/** Toast copy. Host names keep their exact case, so they never start a sentence. */
export const savedMessage = (name: string) => `Saved ${name}. Connect to run preflight.`;

/** How Add host adds hosts: one it connects to, or hosts it imports. */
export type AddHostMode = "create" | "sshConfig" | "fileOrCloud";

/** Each mode as its tab names it, in order. */
export const ADD_HOST_MODES: readonly (readonly [AddHostMode, string])[] = [
  ["create", "Create connection"],
  ["sshConfig", "Import from SSH config"],
  ["fileOrCloud", "File or cloud"],
];

/** `3 hosts`, `1 host`. */
export const hostCount = (n: number) => `${n} ${n === 1 ? "host" : "hosts"}`;

/** An alias as the list shows it: `dev-box → vinh@10.24.0.8:22`. */
export function configTarget(host: SshConfigHost): string {
  return `${host.alias} → ${host.user === null ? "" : `${host.user}@`}${host.address}:${host.port}`;
}

/** The IdentityFile line of an alias, or undefined when OpenSSH's defaults apply. */
export function configIdentity(host: SshConfigHost): string | undefined {
  if (host.identityFile === null) return undefined;
  const more = host.moreIdentityFiles;
  return `IdentityFile ${host.identityFile}${more > 0 ? ` and ${more} more` : ""}`;
}

/** Why an alias cannot be chosen, or undefined when it can. */
export function configBlocked(host: SshConfigHost): string | undefined {
  const { state } = host;
  if (state.kind === "new") return undefined;
  if (state.kind === "problem") return state.reason;
  return state.label === host.alias ? "Already added" : `Already added as ${state.label}`;
}

/** What the toast says after an import that skipped nothing. */
export const importedMessage = (added: number) =>
  `Imported ${hostCount(added)}. Connect to run preflight.`;

/**
 * What an import that skipped some of the chosen hosts says: how many it
 * saved of how many, never as a full success. O(1).
 */
export function partialImport(result: ImportResult, chosen: number): string {
  const saved =
    result.added === 0 ? "Imported no hosts" : `Imported ${result.added} of ${hostCount(chosen)}`;
  const next = result.added === 0 ? "" : " Connect to run preflight.";
  return `${saved}; ${result.skippedCount} skipped.${next}`;
}
