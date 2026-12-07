// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { describe, expect, it } from "vitest";

import { DEFAULT_LOGIN_METHODS as methods } from "@/ipc/fake-hosts.ts";
import { type HostView, type IdentityView, SessionCommandError } from "@/ipc/index.ts";

import {
  type HostForm,
  KEY_FILE,
  applyQuick,
  authMethod,
  emptyForm,
  agentProblem,
  failureOf,
  formFrom,
  hopProblem,
  hostProblem,
  jumpsProblem,
  labelProblem,
  rustTrim,
  keyFirst,
  hostOf,
  identityUser,
  importedCommand,
  limitsOf,
  otherIdentities,
  parseOptions,
  signsAs,
  toInput,
  triedIdentity,
  inheritedPassword,
  savedForm,
  validate,
  withAuth,
  withChoice,
  withIdentity,
  withIdentityUser,
} from "./add-host.ts";

function identity(id: string, publicKey: string | null = "ssh-ed25519 AAAA"): IdentityView {
  return {
    id,
    name: `${id} key`,
    user: null,
    hasPassword: false,
    hasKey: publicKey !== null,
    publicKey,
    sync: false,
    references: {},
  };
}

const WORK = identity("work");
const SPARE = identity("spare");
const YUBI = identity("yubi", "sk-ssh-ed25519@openssh.com AAAA");
const PASSWORD_ONLY: IdentityView = {
  ...identity("pw", null),
  name: "Ops password",
  hasPassword: true,
};
const VAULT = [WORK, SPARE, YUBI, PASSWORD_ONLY];

function saved(settings: HostView["settings"] = {}): HostView {
  return {
    id: "h1",
    label: "build",
    address: "build.internal",
    notes: "",
    favourite: false,
    group: "ci",
    tags: ["linux"],
    settings,
    target: null,
    problem: null,
    guarded: false,
    forwardsAgent: false,
    forwards: [],
    startup: [],
    protocol: "ssh",
  };
}

/** A form that passes every check, to change one field at a time. */
const filled = (identities: readonly IdentityView[] = []) => ({
  ...emptyForm(identities),
  name: "build",
  host: "build.internal",
  user: "vinh",
});

const error = (code: SessionCommandError["code"], message = "said the host") =>
  new SessionCommandError({ code, message });

/** What Host name or IP says of each host, by host. */
const hostErrors = (hosts: readonly string[]) =>
  Object.fromEntries(hosts.map((host) => [host, validate({ ...filled(), host }).host]));

/** A login read for a host that inherits identity `id`, as the backend reads it. */
const inherits = (id: string) => ({
  user: "vinh",
  port: 22,
  methods,
  identity: { id, inherited: true, name: null, user: null, locked: false },
});

describe("Quick connect", () => {
  it("fills user, host, port and name from user@host:port", () => {
    const form = applyQuick(emptyForm(), "vinh@build-01.internal:2222");
    expect(form).toMatchObject({
      quick: "vinh@build-01.internal:2222",
      user: "vinh",
      host: "build-01.internal",
      port: "2222",
      name: "build-01",
    });
  });

  it("fills only the host from a host alone, and keeps the port and user the form had", () => {
    const start = { ...emptyForm(), user: "root", port: "2200" };
    expect(applyQuick(start, "db.example.com")).toMatchObject({
      host: "db.example.com",
      user: "root",
      port: "2200",
      name: "db",
    });
  });

  it("takes an IPv6 address in brackets, with its port, and names the host by the whole address", () => {
    expect(applyQuick(emptyForm(), "[::1]:22")).toMatchObject({
      host: "::1",
      port: "22",
      name: "::1",
    });
    expect(applyQuick(emptyForm(), "ops@[2001:db8::7]")).toMatchObject({
      user: "ops",
      host: "2001:db8::7",
      port: "22",
    });
  });

  it("keeps every parsed value editable, and a name the person typed", () => {
    const quick = applyQuick(emptyForm(), "vinh@build-01.internal");
    const edited = { ...quick, host: "build-02.internal", user: "ci", name: "Build box" };
    expect(validate(edited)).toEqual({});
    // Typing in Quick connect again does not take back the typed name.
    expect(applyQuick(edited, "vinh@build-03.internal").name).toBe("Build box");
  });

  it("leaves the form as it is while the text is not a destination yet", () => {
    const start = applyQuick(emptyForm(), "vinh@build-01.internal");
    const typing = applyQuick(start, "vinh@build-01.internal:");
    expect(typing).toEqual({ ...start, quick: "vinh@build-01.internal:" });
  });
});

describe("Add host validation", () => {
  it("names each empty field it needs", () => {
    expect(validate({ ...emptyForm(), port: "" })).toEqual({
      name: "Enter a name for this host",
      host: "Enter a host name or IP address",
      port: "Port must be 1 to 65535",
      user: "Enter the user name to log in as",
    });
  });

  it("refuses a host, port or user name the connection cannot use", () => {
    const form = { ...emptyForm(), name: "x", host: "bad host", port: "70000", user: "-oProxy" };
    expect(validate(form)).toEqual({
      host: "Use a host name, an IPv4 address or an IPv6 address",
      port: "Port must be 1 to 65535",
      user: "Use letters, digits, dot, dash, underscore or @, not starting with a dash",
    });
  });

  it("accepts host names, IPv4 and IPv6 addresses, and a user name with @", () => {
    for (const host of ["db.example.com", "10.0.0.5", "2001:db8::1", "[::1]"]) {
      expect(validate({ ...emptyForm(), name: "x", host, user: "ops" })).toEqual({});
    }
    expect(validate({ ...emptyForm(), name: "x", host: "db", user: "me@corp.example" })).toEqual(
      {},
    );
  });

  it("takes the host alone: no user, no port, and an IPv6 address sent without brackets", () => {
    const at = (host: string) => validate({ ...filled(), host }).host;
    expect(at("ops@db")).toBe("Enter the user in User name, and only the host here");
    expect(at("db:2222")).toBe("Enter the port in Port, and only the host here");
    expect(at("[::1]:2222")).toBe("Enter the port in Port, and only the host here");
    expect(at("[db]")).toBe("Use a host name, an IPv4 address or an IPv6 address");
    expect(at(" [2001:db8::1] ")).toBeUndefined();
    expect(hostOf(" [2001:db8::1] ")).toBe("2001:db8::1");
    expect(hostOf("db.internal")).toBe("db.internal");
    expect(toInput({ ...filled(), host: "[::1]" }).address).toBe("::1");
  });

  it("refuses a User name other than the one the chosen vault identity signs in as", () => {
    const alice = { ...WORK, user: "alice" };
    const form = { ...filled([alice]), user: "bob" };
    expect(identityUser(form, [alice])).toEqual({ name: "work key", user: "alice" });
    expect(validate(form, [alice])).toEqual({
      user: "work key signs in as alice: enter alice, or choose another identity",
    });
    expect(validate({ ...form, user: "alice" }, [alice])).toEqual({});
    // Only a vault identity names a user: the agent, a password or a key file never do.
    expect(validate({ ...form, auth: "agent" }, [alice])).toEqual({});
    expect(validate({ ...form, identity: KEY_FILE, keyFile: "~/.ssh/id" }, [alice])).toEqual({});
    expect(validate({ ...form, identity: "work" }, [WORK])).toEqual({});
  });

  it("fills an empty User name with the chosen identity's, and keeps a typed one", () => {
    const alice = { ...WORK, user: "alice" };
    expect(withIdentityUser(emptyForm([alice]), [alice]).user).toBe("alice");
    expect(withIdentityUser({ ...emptyForm([alice]), user: "bob" }, [alice]).user).toBe("bob");
    expect(withIdentityUser(emptyForm([WORK]), [WORK]).user).toBe("");
  });

  it("takes an address as the backend does: an IPv6 literal it reads, or labels", () => {
    const valid = [
      "::",
      "::1",
      "1:2:3:4:5:6:7:8",
      "1::8",
      "::ffff:192.0.2.1",
      "fe80::1:2",
      "db_1.local",
      "db.local.",
    ];
    expect(hostErrors(valid)).toEqual(Object.fromEntries(valid.map((host) => [host, undefined])));
    const invalid = [
      "1:2:3",
      "1:2:3:4:5:6:7:8:9",
      "1::2::3",
      "fe80::1%eth0",
      "::ffff:1.2.3.256",
      "::ffff:01.2.3.4",
      "12345::",
      "-db.local",
      "db-.local",
      "a..b",
      "x".repeat(254),
    ];
    expect(hostErrors(invalid)).toEqual(
      Object.fromEntries(
        invalid.map((host) => [host, "Use a host name, an IPv4 address or an IPv6 address"]),
      ),
    );
  });

  it("refuses a User name other than the identity the host inherits, as the backend read it", () => {
    const inherited = { id: "work", inherited: true, name: "Deploy", user: "alice", locked: false };
    const login = (seen: typeof inherited) => ({ user: "bob", port: 22, methods, identity: seen });
    const agent = { ...filled(), auth: "agent" as const, user: "bob" };
    expect(validate(agent, [], { login: login(inherited) })).toEqual({
      user: "Deploy, which this host inherits, signs in as alice: enter alice",
    });
    expect(validate({ ...agent, user: "alice" }, [], { login: login(inherited) })).toEqual({});
    // A login read while the form chose that identity itself says nothing now.
    expect(validate(agent, [], { login: login({ ...inherited, inherited: false }) })).toEqual({});
  });

  it("names an identity the locked vault holds, whose user is not known yet", () => {
    const locked = { id: "work", inherited: true, name: null, user: null, locked: true };
    const agent = { ...filled(), auth: "agent" as const, user: "bob" };
    const login = { user: "bob", port: 22, methods, identity: locked };
    expect(signsAs(toInput(agent), [], login)).toEqual({
      name: "work",
      user: undefined,
      inherited: true,
      locked: true,
      key: undefined,
    });
    // Whether it holds a key is not known either: the agent is not refused.
    expect(validate(agent, [], { login })).toEqual({});
    expect(keyFirst(agent, toInput(agent), [], login)?.name).toBe("work");
    // Chosen in the form, and not listed: the locked vault lists nothing.
    expect(signsAs(toInput({ ...filled(), auth: "key", identity: "work" }), [])).toEqual({
      name: "work",
      user: undefined,
      inherited: false,
      locked: true,
      key: undefined,
    });
  });

  it("names the identity a saved host signs in with as it is, not the first vault key", () => {
    // The first vault key names alice; the host sets no identity, as bob.
    const alice = { ...WORK, user: "alice" };
    const host = saved({ user: "bob" });
    const form = formFrom(host, [alice]);
    expect(form).toMatchObject({ auth: "key", identity: "", keyFile: "" });
    expect(signsAs(toInput(form, savedForm(host, [alice])), [alice])).toBeUndefined();
    expect(validate(form, [alice], { saved: savedForm(host, [alice]) })).toEqual({});
    // The identity it does inherit, read for this draft, is the one checked.
    const inherited = {
      id: "deploy",
      inherited: true,
      name: "Deploy",
      user: "carol",
      locked: false,
    };
    const login = { user: "bob", port: 22, methods, identity: inherited };
    expect(validate(form, [alice], { saved: savedForm(host, [alice]), login })).toEqual({
      user: "Deploy, which this host inherits, signs in as carol: enter carol",
    });
    // Choosing a key, once changed, is asked for again.
    expect(
      validate({ ...form, auth: "fido2" }, [alice], { saved: savedForm(host, [alice]) }),
    ).toEqual({
      identity: "Choose an identity",
    });
  });

  it("names an inherited vault key the agent or a key file goes after, and lets them go", () => {
    const deploy = { ...identity("deploy"), name: "Deploy" };
    const vault = [WORK, deploy, PASSWORD_ONLY];
    const agent = { ...filled(vault), auth: "agent" as const };
    const keyFile = { ...filled(vault), identity: KEY_FILE, keyFile: "~/.ssh/id_ed25519" };
    // The key is tried first, and the form says so: the choice is not refused.
    expect(validate(agent, vault, { login: inherits("deploy") })).toEqual({});
    expect(validate(keyFile, vault, { login: inherits("deploy") })).toEqual({});
    expect(keyFirst(agent, toInput(agent), vault, inherits("deploy"))?.name).toBe("Deploy");
    expect(keyFirst(keyFile, toInput(keyFile), vault, inherits("deploy"))?.name).toBe("Deploy");
    // A password, the identity itself, or one that holds no key, goes first by itself.
    const password = { ...filled(vault), auth: "password" as const };
    expect(keyFirst(password, toInput(password), vault, inherits("deploy"))).toBeUndefined();
    const own = { ...filled(vault), identity: "deploy" };
    expect(keyFirst(own, toInput(own), vault, inherits("deploy"))).toBeUndefined();
    expect(keyFirst(agent, toInput(agent), vault, inherits("pw"))).toBeUndefined();
    // A saved host left as it showed changes nothing, so nothing is refused.
    const host = saved({ methods: ["agent"] });
    expect(
      validate(formFrom(host, vault), vault, {
        saved: savedForm(host, vault),
        login: inherits("deploy"),
      }),
    ).toEqual({});
    expect(
      keyFirst(
        formFrom(host, vault),
        toInput(formFrom(host, vault), savedForm(host, vault)),
        vault,
        inherits("deploy"),
      )?.name,
    ).toBe("Deploy");
  });

  it("asks for an identity, or a key file's path, only when a key signs in", () => {
    expect(validate({ ...filled(), identity: "" })).toEqual({ identity: "Choose an identity" });
    expect(validate({ ...filled(), identity: KEY_FILE, keyFile: " " })).toEqual({
      keyFile: "Enter the path of a key file",
    });
    expect(validate({ ...filled(), auth: "agent", identity: "" })).toEqual({});
    expect(validate({ ...filled(), auth: "password", identity: "" })).toEqual({});
  });

  it("takes jump hosts or a proxy URL with a port, and nothing else", () => {
    for (const jump of ["bastion", "ops@bastion:2222, edge", "socks5://127.0.0.1:1080"]) {
      expect(validate({ ...filled(), jump })).toEqual({});
    }
    expect(validate({ ...filled(), jump: "http://proxy.corp:3128" })).toEqual({});
    expect(validate({ ...filled(), jump: "socks5://127.0.0.1" })).toEqual({
      jump: "Write a proxy as socks5://host:port or http://host:port",
    });
    expect(validate({ ...filled(), jump: "socks5://me@proxy:1080" }).jump).toBeDefined();
    expect(validate({ ...filled(), jump: "bad host" }).jump).toBeDefined();
  });

  it("checks jump hosts as the backend reads the hops it is sent", () => {
    // A bare IPv6 shape `ssh -J` reads but the backend's parser does not,
    // named as the hop is sent.
    expect(validate({ ...filled(), jump: "1:2:3" }).jump).toBe(
      "[1:2:3]: use a host name, an IPv4 address or an IPv6 address",
    );
    const nine = Array.from({ length: 9 }, (_, n) => `hop${n}`).join(",");
    expect(validate({ ...filled(), jump: nine }).jump).toBe("At most 8 jump hosts");
    expect(validate({ ...filled(), jump: nine.replace(/,hop8$/u, "") })).toEqual({});
  });

  it("checks the name as the backend's Label does", () => {
    expect(validate({ ...filled(), name: "x".repeat(128) })).toEqual({});
    expect(validate({ ...filled(), name: "x".repeat(129) }).name).toBe(
      "Use at most 128 characters, with no control characters",
    );
    expect(validate({ ...filled(), name: " \u3000 " }).name).toBe("Enter a name for this host");
  });

  it("holds keepalive to 0–300 s and the timeout to 5–120 s, the ranges the app accepts", () => {
    expect(validate({ ...filled(), keepalive: "0", timeout: "5" })).toEqual({});
    expect(validate({ ...filled(), keepalive: "300", timeout: "120" })).toEqual({});
    expect(validate({ ...filled(), keepalive: "301", timeout: "4" })).toEqual({
      keepalive: "Keepalive must be 0 to 300 seconds",
      timeout: "Timeout must be 5 to 120 seconds",
    });
    expect(validate({ ...filled(), keepalive: "-1", timeout: "1.5" })).toEqual({
      keepalive: "Keepalive must be 0 to 300 seconds",
      timeout: "Timeout must be 5 to 120 seconds",
    });
  });
});

/** `count` jump hosts, `h0` up. */
const hops = (count: number) => Array.from({ length: count }, (_, n) => `h${n}`);

describe("the backend's field rules", () => {
  it("trims what Rust's str::trim trims, and only that", () => {
    expect(rustTrim(" \t\u0085\u00a0\u3000a b\u2029\n")).toBe("a b");
    // JavaScript's trim cuts U+FEFF; Rust keeps it.
    expect(rustTrim("\ufeffa\ufeff")).toBe("\ufeffa\ufeff");
  });

  it("takes a name as Label::parse does: 1 to 128 characters once trimmed, no control", () => {
    expect(labelProblem(" web ", "empty")).toBeUndefined();
    expect(labelProblem(`${"é".repeat(128)}\u0085`, "empty")).toBeUndefined();
    expect(labelProblem(" \u0085 ", "empty")).toBe("empty");
    expect(labelProblem("é".repeat(129), "empty")).toMatch(/^Use at most 128/u);
    expect(labelProblem("a\u0007b", "empty")).toMatch(/^Use at most 128/u);
    // U+FEFF is not white space to Rust, so it is a name.
    expect(labelProblem("\ufeff", "empty")).toBeUndefined();
  });

  it("reads the address the backend trims", () => {
    expect(hostProblem("db.lan\u0085")).toBeUndefined();
    expect(hostProblem("[::1]")).toBeUndefined();
    expect(hostProblem("\u0085")).toBe("Enter a host name or IP address");
    // The form sends `hostOf(text)`, whose JavaScript trim also cuts U+FEFF.
    expect(hostProblem("\ufeffdb.lan")).toBeUndefined();
    expect(hostProblem("db\ufeff.lan")).toBe("Use a host name, an IPv4 address or an IPv6 address");
  });

  it("takes a hop as Hop::parse does", () => {
    const valid = [
      "bastion",
      "ssh://ops@bastion:2222",
      "me@corp@bastion",
      "db_1.lan",
      "[2001:db8::1]:22",
      "[bastion]:22",
      "[::1]",
      "2001:db8::1",
      "bastion:+22",
      "bastion:00022",
      "bastion.",
    ];
    expect(valid.filter((hop) => hopProblem(hop) !== undefined)).toEqual([]);
    const invalid = [
      "-x@bastion",
      "@bastion",
      "bastion:",
      "bastion:0",
      "bastion:65536",
      "bastion:-22",
      "bastion:2a",
      "[::1",
      "[::1]22",
      "1:2:3",
      "ssh://bastion/",
      "SSH://bastion",
      " bastion",
      "bad host",
    ];
    expect(invalid.filter((hop) => hopProblem(hop) === undefined)).toEqual([]);
    expect(hopProblem("bastion:0")).toBe("bastion:0: the port must be 1 to 65535");
    expect(hopProblem("[::1")).toBe("[::1: missing ]");
  });

  it("refuses a hop of an earlier IPv6 shape on save, as Hop::parse does", () => {
    // `Hop::parse_stored` loads these from a saved list; `settings` reads what
    // a save sends with `Hop::parse`, which refuses them, so they are named.
    for (const hop of ["1:2:3", "[1:2:3]:22", "ops@[1:2:3:4:5:6:7]:2222", "::ffff:192.0.2.01"]) {
      expect(hopProblem(hop)).toMatch(/: use a host name, an IPv4 address or an IPv6 address$/u);
    }
    // Hop's Display form of each valid shape reads back unchanged.
    for (const hop of ["ops@[2001:db8::1]:2222", "2001:db8::1", "[::1]", "bastion:22"]) {
      expect(hopProblem(hop)).toBeUndefined();
    }
  });

  it("takes at most 8 hops, and none beside a ProxyCommand", () => {
    expect(jumpsProblem(hops(8), false)).toBeUndefined();
    expect(jumpsProblem(hops(9), false)).toBe("At most 8 jump hosts");
    expect(jumpsProblem(hops(33), false)).toBe("At most 8 jump hosts");
    // Each hop is read before the count of 8, as the backend does.
    expect(jumpsProblem([...hops(9), "h:0"], false)).toBe("h:0: the port must be 1 to 65535");
    expect(jumpsProblem([], true)).toBeUndefined();
    expect(jumpsProblem(["h"], true)).toMatch(/ProxyCommand/u);
  });

  it("reads IdentityAgent after the backend trims it", () => {
    expect(agentProblem(" ~/agent.sock\u0085")).toBeUndefined();
    expect(agentProblem("\u0085")).toBeDefined();
    expect(agentProblem("${SSH_SOCK}")).toBeUndefined();
    expect(agentProblem("${SSH_SOCK")).toBe("${SSH_SOCK is not a variable name");
    expect(agentProblem("agent.sock")).toBe("agent.sock is not an absolute path");
  });
});

describe("Add host authentication", () => {
  it("starts on the first vault key, else the usual key file", () => {
    expect(emptyForm(VAULT)).toMatchObject({ auth: "key", identity: "work" });
    expect(emptyForm()).toMatchObject({
      auth: "key",
      identity: KEY_FILE,
      keyFile: "~/.ssh/id_ed25519",
    });
  });

  it("offers a security key only to FIDO2, and a plain key only to a private key", () => {
    expect(withAuth(emptyForm(VAULT), "fido2", VAULT)).toMatchObject({
      auth: "fido2",
      identity: "yubi",
    });
    expect(withAuth(emptyForm(), "fido2", [])).toMatchObject({
      identity: KEY_FILE,
      keyFile: "~/.ssh/id_ed25519_sk",
    });
    expect(withAuth(withAuth(emptyForm(), "fido2", []), "key", [])).toMatchObject({
      keyFile: "~/.ssh/id_ed25519",
    });
    // A choice the new method can use stays, and so does a key file typed in.
    const spare = { ...emptyForm(VAULT), identity: "spare" };
    expect(withAuth(spare, "key", VAULT).identity).toBe("spare");
    const typed = { ...emptyForm(), keyFile: "~/.ssh/yubikey" };
    expect(withAuth(typed, "fido2", []).keyFile).toBe("~/.ssh/yubikey");
    expect(withIdentity(emptyForm(VAULT), YUBI)).toMatchObject({ auth: "fido2", identity: "yubi" });
    expect(withIdentity(emptyForm(VAULT), SPARE)).toMatchObject({ auth: "key", identity: "spare" });
  });

  it("starts a key file chosen from the list as the method's usual one, and keeps a typed one", () => {
    expect(withChoice(emptyForm(VAULT), KEY_FILE)).toMatchObject({
      identity: KEY_FILE,
      keyFile: "~/.ssh/id_ed25519",
    });
    const fido = { ...emptyForm(VAULT), auth: "fido2" as const, identity: "yubi" };
    expect(withChoice(fido, KEY_FILE).keyFile).toBe("~/.ssh/id_ed25519_sk");
    const typed = { ...emptyForm(VAULT), keyFile: "~/.ssh/ci" };
    expect(withChoice(typed, KEY_FILE).keyFile).toBe("~/.ssh/ci");
    expect(withChoice(emptyForm(), "work")).toMatchObject({ identity: "work" });
  });

  it("reads a method only from the names it offers", () => {
    expect(authMethod("agent")).toBe("agent");
    expect(authMethod("kerberos")).toBeUndefined();
  });

  it("signs in with the chosen vault key alone, never the agent or a default key file", () => {
    const { settings } = toInput(filled(VAULT));
    // `publicKey` offers the vault key; IdentitiesOnly with no file listed
    // keeps it the only key tried.
    expect(settings).toMatchObject({
      identity: "work",
      identityFiles: [],
      identitiesOnly: true,
      methods: ["publicKey", "keyboardInteractive"],
    });
    expect(settings?.methods).not.toContain("agent");
  });

  it("signs in with a key file alone, and only that file", () => {
    const form = { ...filled(), keyFile: " ~/.ssh/ci_ed25519 " };
    expect(toInput(form).settings).toMatchObject({
      identity: null,
      identityFiles: ["~/.ssh/ci_ed25519"],
      identitiesOnly: true,
      methods: ["publicKey", "keyboardInteractive"],
    });
  });

  it("sends the agent or a password with no identity, and keeps no password", () => {
    const agent = toInput({ ...filled(VAULT), auth: "agent" }).settings;
    expect(agent).toMatchObject({ methods: ["agent"], identity: null, identityFiles: null });
    const password = toInput(withAuth(filled(VAULT), "password", VAULT)).settings;
    expect(password).toMatchObject({
      methods: ["password", "keyboardInteractive"],
      identity: null,
    });
    expect(JSON.stringify(password)).not.toMatch(/secret/i);
  });

  it("keeps a vault identity's password through Password, and reads it back from the host", () => {
    // Its password alone signs in: choosing it makes the method Password.
    const form = withIdentity(filled(VAULT), PASSWORD_ONLY);
    expect(form).toMatchObject({ auth: "password", identity: "pw" });
    const settings = toInput(form).settings;
    expect(settings).toMatchObject({
      identity: "pw",
      identityFiles: null,
      identitiesOnly: null,
      methods: ["password", "keyboardInteractive"],
    });
    // Saved so, the host opens with Password and the identity again.
    expect(formFrom(saved(settings), VAULT)).toMatchObject({ auth: "password", identity: "pw" });
    // Switching to Password keeps an identity that holds one, and drops a key.
    expect(withAuth(form, "password", VAULT).identity).toBe("pw");
    expect(withAuth(filled(VAULT), "password", VAULT).identity).toBe("");
    // Its user, when it names one, fills the form as a key's does.
    const ops = { ...PASSWORD_ONLY, user: "ops" };
    expect(withIdentityUser(withIdentity({ ...filled(), user: "" }, ops), [ops]).user).toBe("ops");
  });

  it("writes nothing for an untouched saved host, whatever the vault shows by then", () => {
    // A password-only vault identity, a key file of its own and methods it inherits.
    const host = saved({ user: "vinh", identity: "pw", identityFiles: ["~/.ssh/old"] });
    const opened = savedForm(host, VAULT);
    expect(opened.shown).toMatchObject({ auth: "password", identity: "pw" });
    // The vault locks: built again, the form would read a key.
    expect(formFrom(host, [])).toMatchObject({ auth: "key", identity: "pw" });
    expect(toInput(opened.shown, opened).settings).toEqual(host.settings);
    expect(validate(opened.shown, [], { saved: opened })).toEqual({});
    // Opened while locked and saved once unlocked: the same.
    const locked = savedForm(host, []);
    expect(toInput(locked.shown, locked).settings).toEqual(host.settings);
    expect(validate(locked.shown, VAULT, { saved: locked })).toEqual({});
  });

  it("names the inherited identity whose password a Password form with none of its own sends", () => {
    const deploy = { ...PASSWORD_ONLY, id: "deploy", name: "Deploy" };
    const form = withAuth(filled(VAULT), "password", VAULT);
    expect(form.identity).toBe("");
    expect(inheritedPassword(form, inherits("deploy"), [deploy])).toEqual({
      name: "Deploy",
      locked: false,
    });
    // An inherited key alone, or no identity inherited: the password is asked.
    expect(inheritedPassword(form, inherits("work"), VAULT)).toBeUndefined();
    expect(inheritedPassword(form, undefined, VAULT)).toBeUndefined();
    // The host's own identity is no inheritance.
    const own = {
      ...inherits("deploy"),
      identity: { ...inherits("deploy").identity, inherited: false },
    };
    expect(inheritedPassword(form, own, [deploy])).toBeUndefined();
    // Locked, the vault cannot say: it may hold one.
    const locked = {
      ...inherits("deploy"),
      identity: { ...inherits("deploy").identity, locked: true },
    };
    expect(inheritedPassword(form, locked, [])).toEqual({ name: "deploy", locked: true });
    // An identity chosen, or a method that is no password: none.
    expect(
      inheritedPassword({ ...form, identity: "pw" }, inherits("deploy"), [deploy]),
    ).toBeUndefined();
    expect(
      inheritedPassword({ ...form, auth: "agent" }, inherits("deploy"), [deploy]),
    ).toBeUndefined();
  });

  it("offers every other vault key after a refused one, and the tried one never", () => {
    const others = (form: HostForm) =>
      otherIdentities(triedIdentity(toInput(form), undefined, VAULT), VAULT).map((i) => i.id);
    const tried = filled(VAULT);
    // A password-only identity is offered too: its password may get in.
    expect(others(tried)).toEqual(["spare", "yubi", "pw"]);
    expect(others({ ...tried, auth: "agent" })).toEqual(["work", "spare", "yubi", "pw"]);
    // A refused password of its own is not offered again.
    expect(others(withIdentity(tried, PASSWORD_ONLY))).toEqual(["work", "spare", "yubi"]);
    // Asked when connecting, no identity was offered.
    expect(others(withAuth(tried, "password", VAULT))).toEqual(["work", "spare", "yubi", "pw"]);
  });

  it("never offers again the inherited vault key a saved host was refused with", () => {
    const deploy = { ...identity("deploy"), name: "Deploy" };
    const vault = [deploy, SPARE];
    const host = saved({ user: "vinh" });
    const form = formFrom(host, vault);
    const login = inherits("deploy");
    const tried = triedIdentity(toInput(form, savedForm(host, vault)), login, vault);
    expect(tried).toBe("deploy");
    expect(otherIdentities(tried, vault).map((i) => i.id)).toEqual(["spare"]);
    // The host's own identity is the one tried, inherited or not.
    const own = saved({ user: "vinh", identity: "spare" });
    expect(triedIdentity(toInput(formFrom(own, vault), savedForm(own, vault)), login, vault)).toBe(
      "spare",
    );
    // With a password alone no key was offered, so the inherited one stays.
    const password = toInput(withAuth(form, "password", vault), savedForm(host, vault));
    expect(triedIdentity(password, login, vault)).toBeUndefined();
  });

  it("offers the inherited vault key when the methods the host inherits offered no key", () => {
    const deploy = { ...identity("deploy"), name: "Deploy" };
    const vault = [deploy, SPARE];
    const host = saved({ user: "vinh" });
    const draft = toInput(formFrom(host, vault), savedForm(host, vault));
    // The draft leaves its methods to its group, which lets a password alone sign in.
    expect(draft.settings?.methods ?? undefined).toBeUndefined();
    const password = { ...inherits("deploy"), methods: ["password" as const] };
    const tried = triedIdentity(draft, password, vault);
    expect(tried).toBeUndefined();
    expect(otherIdentities(tried, vault).map((i) => i.id)).toEqual(["deploy", "spare"]);
    // Methods the group sets that take keys offered it, as the defaults do.
    const keys = { ...inherits("deploy"), methods: ["password" as const, "agent" as const] };
    expect(triedIdentity(draft, keys, vault)).toBe("deploy");
    // The draft's own methods are the ones tried, whatever the group sets.
    const own = toInput({ ...formFrom(host, vault), auth: "agent" }, savedForm(host, vault));
    expect(triedIdentity(own, password, vault)).toBe("deploy");
    // An inherited identity with a password was offered by a password try.
    const ops = { ...PASSWORD_ONLY, id: "deploy", hasKey: true };
    expect(triedIdentity(draft, password, [ops, SPARE])).toBe("deploy");
  });
});

describe("Add host saving", () => {
  it("sends the form as a new host, with no route of its own", () => {
    expect(toInput({ ...filled(), port: "2222" })).toMatchObject({
      id: null,
      label: "build",
      address: "build.internal",
      group: null,
      tags: [],
      settings: { user: "vinh", port: 2222, route: null, jumps: null },
    });
  });

  it("sends jump hosts as hops and a proxy URL as a route", () => {
    expect(toInput({ ...filled(), jump: "ops@bastion:2222, edge" }).settings).toMatchObject({
      route: { kind: "direct" },
      jumps: ["ops@bastion:2222", "edge"],
    });
    expect(toInput({ ...filled(), jump: "socks5://127.0.0.1:1080" }).settings).toMatchObject({
      route: { kind: "socks5", host: "127.0.0.1", port: 1080 },
      jumps: [],
    });
    expect(toInput({ ...filled(), jump: "http://[::1]:3128" }).settings).toMatchObject({
      route: { kind: "httpConnect", host: "::1", port: 3128 },
    });
  });

  it("clears the jumps of a saved host that had some, and keeps what the form does not show", () => {
    const host = saved({ jumps: ["bastion"], forwardAgent: true });
    const input = toInput({ ...formFrom(host, []), jump: "" }, savedForm(host, []));
    expect(input).toMatchObject({ id: "h1", group: "ci", tags: ["linux"] });
    expect(input.settings).toMatchObject({
      route: { kind: "direct" },
      jumps: [],
      forwardAgent: true,
    });
  });

  it("keeps an imported ProxyCommand as it is, whatever Advanced holds", () => {
    const route = {
      kind: "proxyCommand",
      command: "cloudflared access ssh --hostname %h",
    } as const;
    const host = saved({ route });
    expect(importedCommand(host)).toBe(route.command);
    expect(importedCommand(saved())).toBeUndefined();
    const input = toInput(
      { ...formFrom(host, []), jump: "socks5://evil:1080" },
      savedForm(host, []),
    );
    expect(input.settings?.route).toEqual(route);
  });

  it("reads a saved host back into the form", () => {
    const host = saved({
      user: "ops",
      port: 2200,
      identityFiles: ["~/.ssh/id_ed25519_sk"],
      route: { kind: "socks5", host: "::1", port: 1080 },
    });
    expect(formFrom(host, [])).toMatchObject({
      name: "build",
      host: "build.internal",
      port: "2200",
      user: "ops",
      auth: "fido2",
      identity: KEY_FILE,
      keyFile: "~/.ssh/id_ed25519_sk",
      jump: "socks5://[::1]:1080",
    });
    expect(formFrom(saved({ identity: "yubi" }), VAULT)).toMatchObject({
      auth: "fido2",
      identity: "yubi",
    });
    // A locked vault lists nothing: the saved id stays.
    expect(formFrom(saved({ identity: "work" }), [])).toMatchObject({
      auth: "key",
      identity: "work",
    });
    expect(formFrom(saved({ methods: ["agent"] }), VAULT).auth).toBe("agent");
    expect(formFrom(saved({ methods: ["password"] }), VAULT).auth).toBe("password");
  });

  it("sends the limits only when Advanced sets one", () => {
    expect(limitsOf(filled())).toBeNull();
    expect(limitsOf({ ...filled(), timeout: " 30 " })).toEqual({ timeout: 30, keepalive: null });
    expect(limitsOf({ ...filled(), keepalive: "0" })).toEqual({ timeout: null, keepalive: 0 });
  });
});

const settingsOf = (text: string) => {
  const parsed = parseOptions(text);
  if (!parsed.ok) throw new Error(parsed.error);
  return parsed.settings;
};
const errorOf = (text: string) => {
  const parsed = parseOptions(text);
  return parsed.ok ? undefined : parsed.error;
};

describe("Checking a saved host", () => {
  const HOSTS = [
    saved(),
    saved({
      identityFiles: ["~/.ssh/a", "~/.ssh/b"],
      identitiesOnly: true,
      methods: ["publicKey"],
    }),
    saved({ identity: "work" }),
    saved({ identity: "yubi", methods: null }),
    saved({ user: "ops", port: 2200, methods: ["agent", "password"] }),
    saved({
      jumps: ["ops@bastion:2222"],
      forwardAgent: true,
      env: [{ name: "GREETING", value: "hello there" }],
      identityAgent: "\\\\.\\pipe\\openssh-ssh-agent",
    }),
    saved({ route: { kind: "socks5", host: "::1", port: 1080 } }),
  ];

  it("saves a host the check left as it showed it exactly as it was", () => {
    for (const host of HOSTS) {
      const form = formFrom(host, VAULT);
      expect({
        host: host.settings,
        errors: validate(form, VAULT, { saved: savedForm(host, VAULT) }),
      }).toEqual({
        host: host.settings,
        errors: {},
      });
      expect(toInput(form, savedForm(host, VAULT)).settings).toEqual(host.settings);
    }
  });

  it("keeps an inherited port and user empty, and writes only the field that changed", () => {
    const host = saved({ identityFiles: ["~/.ssh/a", "~/.ssh/b"], identitiesOnly: true });
    const form = formFrom(host, VAULT);
    expect(form).toMatchObject({ port: "", user: "" });
    expect(toInput({ ...form, port: "2222" }, savedForm(host, VAULT)).settings).toEqual({
      ...host.settings,
      port: 2222,
    });
    expect(toInput({ ...form, keyFile: "~/.ssh/c" }, savedForm(host, VAULT)).settings).toEqual({
      ...host.settings,
      identity: null,
      identityFiles: ["~/.ssh/c"],
      identitiesOnly: true,
      methods: ["publicKey", "keyboardInteractive"],
    });
    // A host that sets them, and a new one, must say them.
    const own = saved({ user: "ops", port: 2200 });
    expect(
      validate({ ...formFrom(own, []), user: "", port: "" }, [], { saved: savedForm(own, []) }),
    ).toEqual({
      user: "Enter the user name to log in as",
      port: "Port must be 1 to 65535",
    });
    expect(validate({ ...filled(), port: "" }).port).toBe("Port must be 1 to 65535");
  });
});

describe("Other options", () => {
  it("takes ForwardAgent, SetEnv and IdentityAgent, as ssh -o writes them, in any case", () => {
    expect(
      settingsOf(
        [
          "# from the old config",
          "forwardagent=yes",
          "",
          'SetEnv LANG=C.UTF-8 GREETING="hello there" LANG=ignored',
          "IdentityAgent = ~/.1password/agent.sock",
        ].join("\n"),
      ),
    ).toEqual({
      forwardAgent: true,
      env: [
        { name: "LANG", value: "C.UTF-8" },
        { name: "GREETING", value: "hello there" },
      ],
      identityAgent: "~/.1password/agent.sock",
    });
    expect(settingsOf("")).toEqual({});
    for (const agent of [
      "none",
      "SSH_AUTH_SOCK",
      "$AGENT",
      "${AGENT}",
      "/run/agent.sock",
      "\\\\.\\pipe\\openssh-ssh-agent",
      "C:\\Users\\me\\agent.sock",
      "c:/agent",
    ]) {
      expect(settingsOf(`IdentityAgent ${agent}`)).toEqual({ identityAgent: agent });
    }
  });

  it("refuses what another field sets, any command, and options Tauminus does not use", () => {
    expect(errorOf("User root")).toBe("Line 1: Set the user in User name");
    expect(errorOf("ForwardAgent yes\nProxyJump bastion")).toBe(
      "Line 2: Set jump hosts in Jump host / proxy",
    );
    for (const name of ["ProxyCommand", "LocalCommand", "RemoteCommand", "KnownHostsCommand"]) {
      expect(errorOf(`${name} nc %h %p`)).toBe(
        "Line 1: Tauminus never runs a command from a host's options",
      );
    }
    expect(errorOf("StrictHostKeyChecking no")).toBe(
      "Line 1: Host keys are always checked, in Verify identity",
    );
    expect(errorOf("Compression yes")).toBe("Line 1: Tauminus does not use Compression");
    expect(errorOf("-oForwardAgent=yes")).toBe(
      "Line 1: Write an option as Name value, or Name=value",
    );
  });

  it("refuses values the backend would, at the line that holds them", () => {
    expect(errorOf("ForwardAgent maybe")).toBe("Line 1: ForwardAgent takes yes or no");
    expect(errorOf("SetEnv 1BAD=x")).toBe("Line 1: SetEnv takes NAME=value pairs");
    expect(errorOf("SetEnv NOVALUE")).toBe("Line 1: SetEnv takes NAME=value pairs");
    expect(errorOf('SetEnv A="open')).toBe("Line 1: A quote in SetEnv is not closed");
    expect(errorOf(`SetEnv A=${"x".repeat(1025)}`)).toBe(
      "Line 1: The value of A is too long, or holds a control character",
    );
    const many = Array.from({ length: 33 }, (_, i) => `V${i}=x`).join(" ");
    expect(errorOf(`SetEnv ${many}`)).toBe("Line 1: SetEnv takes at most 32 variables");
    expect(errorOf("IdentityAgent agent.sock")).toBe("Line 1: agent.sock is not an absolute path");
    expect(errorOf("IdentityAgent C:agent")).toBe("Line 1: C:agent is not an absolute path");
    expect(errorOf("IdentityAgent $1x")).toBe("Line 1: $1x is not a variable name");
    // A tab is a control character to IdentityAgent, as the backend reads it,
    // though SetEnv takes one in a value.
    expect(errorOf('IdentityAgent "/tmp/agent\tone.sock"')).toBe(
      "Line 1: IdentityAgent takes none, SSH_AUTH_SOCK, $NAME or an absolute path",
    );
    expect(errorOf('IdentityAgent "/tmp/agent\u0085.sock"')).toBe(
      "Line 1: IdentityAgent takes none, SSH_AUTH_SOCK, $NAME or an absolute path",
    );
    expect(settingsOf('SetEnv COLUMNS="a\tb"')).toEqual({
      env: [{ name: "COLUMNS", value: "a\tb" }],
    });
    expect(validate({ ...filled(), options: "Compression yes" }).options).toBe(
      "Line 1: Tauminus does not use Compression",
    );
  });

  it("sends what it holds, and unsets what it leaves out, so the group's value applies", () => {
    const input = toInput({ ...filled(), options: "ForwardAgent no\nSetEnv TZ=UTC" });
    expect(input.settings).toMatchObject({
      forwardAgent: false,
      env: [{ name: "TZ", value: "UTC" }],
      identityAgent: null,
    });
    const host = saved({ forwardAgent: true, identityAgent: "SSH_AUTH_SOCK" });
    expect(
      toInput({ ...formFrom(host, []), options: "" }, savedForm(host, [])).settings,
    ).toMatchObject({
      forwardAgent: null,
      env: null,
      identityAgent: null,
    });
  });

  it("reads a saved host's options back, quoting a value with spaces, as they were", () => {
    const env = [
      { name: "GREETING", value: 'say "hi" \\ there' },
      { name: "EMPTY", value: "" },
    ];
    const host = saved({ forwardAgent: false, env, identityAgent: "${AGENT}" });
    const form = formFrom(host, []);
    expect(form.options).toBe(
      'ForwardAgent no\nSetEnv GREETING="say \\"hi\\" \\\\ there" EMPTY=\nIdentityAgent ${AGENT}',
    );
    expect(toInput(form, savedForm(host, [])).settings).toMatchObject({
      forwardAgent: false,
      env,
      identityAgent: "${AGENT}",
    });
  });

  it("keeps a saved host's protocol, which an absent one would turn to SSH", () => {
    const mosh = { ...saved(), protocol: "mosh" as const };
    expect(toInput(formFrom(mosh, []), savedForm(mosh, [])).protocol).toBe("mosh");
    expect(toInput(filled()).protocol).toBeUndefined();
  });
});

describe("A failed try", () => {
  it("reads offline, refused or locked, and a cancel as nothing to show", () => {
    expect(failureOf(error("connect_failed"))).toEqual({
      kind: "offline",
      title: "Host unreachable",
      message: "said the host",
    });
    expect(failureOf(error("timed_out"))?.kind).toBe("offline");
    expect(failureOf(error("auth_failed"))).toMatchObject({
      kind: "auth",
      title: "Authentication failed",
    });
    expect(failureOf(error("vault_locked"))).toMatchObject({
      kind: "other",
      title: "The vault is locked",
    });
    expect(failureOf(error("cancelled"))).toBeUndefined();
    expect(failureOf(new Error("boom"))).toEqual({
      kind: "other",
      title: "Could not connect",
      message: "boom",
    });
  });
});
