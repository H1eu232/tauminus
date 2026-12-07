// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { describe, expect, it } from "vitest";

import type { ForwardSpec, GroupView, HostView } from "@/ipc/index.ts";

import { newRow, ruleRow } from "@/features/forwards/rules.ts";

import {
  type HostDraft,
  changedFields,
  envEntry,
  envList,
  guardFields,
  hostFields,
  hostFieldsFor,
  identityAgentProblem,
  inheritedConnection,
  inheritedGroupGuardText,
  inheritedGuard,
  inheritedGuardText,
  inheritedHighlightSets,
  keyFilesProblem,
  mergedEnvProblem,
  ownsPath,
  patternsProblem,
  problemsOf,
  merged,
  mergedEntries,
  savedForwards,
  sessionFields,
  sessionSettingsFor,
  tagsProblem,
  userProblem,
  withEdits,
  withGuard,
  withHiddenSaved,
  withSession,
} from "./host-edit.ts";

/** `withSession` over nothing, with only an environment drafted. */
const withEnv = (env: string) =>
  withSession({}, { forwardAgent: "inherit", history: "inherit", encoding: "inherit", env });

describe("withEdits", () => {
  it("keeps what the form does not show", () => {
    const base = {
      route: { kind: "proxyCommand", command: "nc %h %p" } as const,
      methods: ["agent", "password"] as ("agent" | "password")[],
      identitiesOnly: true,
    };
    const edited = withEdits(base, { user: "deploy", port: "2222", jumps: "" });
    expect(edited).toMatchObject({ ...base, user: "deploy", port: 2222, jumps: null });
  });

  it("keeps a file list set empty, Add host's vault key alone, through an edit", () => {
    const fields = { user: "", port: "", jumps: "" };
    const chosen = { identity: "ops", identitiesOnly: true, identityFiles: [] };
    expect(withEdits(chosen, { ...fields, identityFiles: " " })).toMatchObject(chosen);
    // A list with files that the user empties inherits, as before.
    expect(
      withEdits({ identityFiles: ["~/.ssh/a"] }, { ...fields, identityFiles: "" }).identityFiles,
    ).toBeNull();
    expect(withEdits({}, { ...fields, identityFiles: "" }).identityFiles).toBeNull();
    expect(withEdits(chosen, { ...fields, identityFiles: "~/.ssh/b" }).identityFiles).toEqual([
      "~/.ssh/b",
    ]);
  });

  it("maps blank fields to inherit and the direct box to no jump hosts", () => {
    expect(withEdits({ user: "old" }, { user: " ", port: "", jumps: "a, b" })).toMatchObject({
      user: null,
      port: null,
      jumps: ["a", "b"],
    });
    expect(withEdits({}, { user: "", port: "", jumps: "a", direct: true }).jumps).toEqual([]);
    // A blank agent inherits; one not shown keeps what was set.
    const base = { identityAgent: "none" };
    const fields = { user: "", port: "", jumps: "" };
    expect(withEdits(base, { ...fields, identityAgent: " " }).identityAgent).toBeNull();
    expect(withEdits(base, { ...fields, identityAgent: " ~/a.sock " }).identityAgent).toBe(
      "~/a.sock",
    );
    expect(withEdits(base, fields).identityAgent).toBe("none");
  });
});

describe("withGuard", () => {
  it("round-trips the guard settings and drops an empty one", () => {
    const guard = { enabled: false, allow: ["ls *"], deny: ["reboot", "rm -rf /x, y"] };
    expect(withGuard({ user: "u" }, guardFields(guard))).toEqual({ user: "u", guard });
    expect(withGuard({ guard }, guardFields(null))).toEqual({ guard: null });
    expect(withGuard({}, { enabled: "on", allow: "  \n a \n\n", deny: "" }).guard).toEqual({
      enabled: true,
      allow: ["a"],
      deny: [],
    });
  });
});

describe("withSession", () => {
  it("round-trips agent forwarding and the environment", () => {
    const settings = {
      forwardAgent: true,
      history: false,
      encoding: "Shift_JIS" as const,
      env: [
        { name: "LANG", value: "C.UTF-8" },
        { name: "MOTD", value: "a=b c" },
      ],
    };
    expect(withSession({ user: "u" }, sessionFields(settings))).toEqual({ user: "u", ...settings });
    expect(withSession(settings, sessionFields({}))).toEqual({
      forwardAgent: null,
      history: null,
      encoding: null,
      env: null,
    });
  });

  it("keeps spaces at the end of a value and takes CRLF lines", () => {
    const result = withSession(
      {},
      {
        forwardAgent: "inherit",
        history: "inherit",
        encoding: "inherit",
        env: "X=a \r\nY=b=c\r\n",
      },
    );
    expect(result).toMatchObject({
      env: [
        { name: "X", value: "a " },
        { name: "Y", value: "b=c" },
      ],
    });
  });

  it("reports a line that is not NAME=value", () => {
    expect(
      withSession(
        {},
        {
          forwardAgent: "inherit",
          history: "inherit",
          encoding: "inherit",
          env: "LANG",
        },
      ),
    ).toBe('"LANG" is not NAME=value');
    expect(
      withSession(
        {},
        {
          forwardAgent: "inherit",
          history: "inherit",
          encoding: "inherit",
          env: "=x",
        },
      ),
    ).toBe('"=x" has no name before =');
  });

  it("refuses what the backend's EnvVar and env_list refuse, at the line", () => {
    expect(withEnv("A-B=x")).toMatch(/^"A-B" must be 1 to 64 letters/u);
    expect(withEnv("TERM=xterm\nTERM=vt100")).toBe('"TERM" is listed twice');
  });
});

/** `count` distinct `NAME=value` lines. */
const vars = (count: number) => Array.from({ length: count }, (_, n) => `V${n}=x`);

describe("envList", () => {
  it("takes up to 32 lines with distinct names, in their order", () => {
    expect(envList(vars(32))).toHaveLength(32);
    expect(envList(["B=2", "A=1"])).toEqual([
      { name: "B", value: "2" },
      { name: "A", value: "1" },
    ]);
    expect(envList([])).toEqual([]);
  });

  it("counts every line, as the backend counts the list before it removes repeats", () => {
    expect(envList(vars(33))).toBe("At most 32 environment variables");
    // 33 lines naming 32 variables: still too many, and the count comes first.
    expect(envList([...vars(32), "V0=y"])).toBe("At most 32 environment variables");
    expect(envList([...vars(32), "BAD"])).toBe("At most 32 environment variables");
  });

  it("refuses a name listed twice, after the first line it cannot read", () => {
    expect(envList(["TERM=xterm", "LANG=C", "TERM=vt100"])).toBe('"TERM" is listed twice');
    expect(envList([" TERM =a", "TERM=b"])).toBe('"TERM" is listed twice');
    // Names differ by case, as the backend compares them.
    expect(envList(["term=a", "TERM=b"])).toHaveLength(2);
    expect(envList(["TERM=a", "TERM=a", "LA"])).toBe('"LA" is not NAME=value');
  });
});

describe("envEntry", () => {
  // The cases of `environment_variables_are_validated` in tauminus-domain.
  it("takes a line as EnvVar::parse takes its name and value", () => {
    expect(envEntry("LC_ALL=C.UTF-8")).toEqual({ name: "LC_ALL", value: "C.UTF-8" });
    expect(envEntry("_X1=a\tb")).toEqual({ name: "_X1", value: "a\tb" });
    expect(envEntry(" LANG =C")).toEqual({ name: "LANG", value: "C" });
    const names = ["", " ", "1X", "A-B", "A B", "A".repeat(65)];
    expect(names.filter((name) => typeof envEntry(`${name}=v`) !== "string")).toEqual([]);
    expect(envEntry(`${"A".repeat(64)}=v`)).toBeTypeOf("object");
    const values = ["a\u001b[31m", "a\u007f", "v".repeat(1025)];
    expect(values.filter((value) => typeof envEntry(`X=${value}`) !== "string")).toEqual([]);
    expect(envEntry(`X=${"v".repeat(1024)}`)).toBeTypeOf("object");
    expect(envEntry("LANG")).toBe('"LANG" is not NAME=value');
  });
});

describe("sessionSettingsFor", () => {
  it("shows each Session setting for the protocols whose connect reads it", () => {
    expect(sessionSettingsFor("ssh")).toEqual({
      forwardAgent: true,
      env: true,
      encoding: true,
      history: true,
    });
    expect(sessionSettingsFor("telnet")).toEqual({
      forwardAgent: false,
      env: false,
      encoding: true,
      history: true,
    });
    expect(sessionSettingsFor("mosh")).toEqual({
      forwardAgent: false,
      env: false,
      encoding: false,
      history: true,
    });
    // A group's hosts may use any protocol.
    expect(sessionSettingsFor(undefined)).toEqual(sessionSettingsFor("ssh"));
  });
});

const web: ForwardSpec = {
  id: "f1",
  label: "web",
  kind: "local",
  bind: "loopback",
  port: 8080,
  toHost: "dev-box",
  toPort: 3000,
  autoStart: false,
};

describe("hostFieldsFor", () => {
  it("hides sign-in, forwards and startup for Telnet only", () => {
    expect(hostFieldsFor("telnet")).toMatchObject({
      signIn: false,
      forwards: false,
      startup: false,
    });
    for (const protocol of ["ssh", "mosh"] as const) {
      expect(hostFieldsFor(protocol)).toEqual({
        signIn: true,
        forwards: true,
        startup: true,
        session: sessionSettingsFor(protocol),
      });
    }
  });
});

describe("withHiddenSaved", () => {
  const saved: HostDraft = {
    user: "alice",
    jumps: "bastion",
    direct: false,
    identityFiles: "~/.ssh/id_work",
    identityAgent: "",
    identity: "",
    session: {
      forwardAgent: "on",
      history: "inherit",
      encoding: "UTF-8",
      env: "TERM=vt100\nLANG=C",
    },
    startup: ["tmux", "env"],
  };

  /** The environment a Mosh host saves from a draft with `env`. */
  const hide = (env: string) =>
    withHiddenSaved({ ...saved, session: { ...saved.session, env } }, saved, hostFieldsFor("mosh"))
      .session.env;

  it("keeps every field a protocol shows as drafted", () => {
    const draft: HostDraft = { ...saved, user: "bob", session: { ...saved.session, env: "BAD" } };
    expect(withHiddenSaved(draft, saved, hostFieldsFor("ssh"))).toEqual(draft);
  });

  it("puts hidden fields back as saved, keeping only what the draft cleared", () => {
    const draft: HostDraft = {
      ...saved,
      user: "bob",
      jumps: " ",
      identityAgent: "~/agent.sock",
      identity: "vault-key",
      session: { forwardAgent: "off", history: "on", encoding: "Big5", env: "TERM=xterm\nFOO" },
      startup: ["env", "new"],
    };
    expect(withHiddenSaved(draft, saved, hostFieldsFor("telnet"))).toEqual({
      ...saved,
      // Clearing is kept, so a host can leave its jump hosts behind for Telnet.
      jumps: " ",
      session: { forwardAgent: "on", history: "on", encoding: "Big5", env: "TERM=vt100\nLANG=C" },
      startup: ["env"],
    });
    expect(withHiddenSaved(draft, saved, hostFieldsFor("mosh")).session).toEqual({
      forwardAgent: "on",
      history: "on",
      encoding: "UTF-8",
      // The unfinished FOO line may stand where LANG was, so every saved line stays.
      env: "TERM=vt100\nLANG=C",
    });
  });

  it("drops a hidden environment line only when every drafted line is finished", () => {
    // LANG=C replaced by an unfinished LA, an empty name, a name the backend
    // refuses, or a list it refuses: every saved value wins.
    const drafts = [
      "TERM=vt100\nLA",
      "=C\nTERM=xterm",
      "TERM=vt100\n =C",
      "1A=x",
      "A-B=x",
      // A repeated name, which the backend refuses for the whole list.
      "TERM=vt100\nTERM=xterm",
      // 33 lines, more than the backend takes.
      Array.from({ length: 33 }, (_, n) => (n === 0 ? "LANG=C" : `V${n}=x`)).join("\n"),
    ];
    expect(drafts.map(hide)).toEqual(drafts.map(() => "TERM=vt100\nLANG=C"));
    // Every line finished: LANG was deleted, and TERM keeps its saved value.
    expect(hide("TERM=xterm\n\nFOO=1")).toBe("TERM=vt100");
    expect(hide("")).toBe("");
  });
});

describe("savedForwards", () => {
  it("keeps the saved rules the draft lists, as saved, and drops new ones", () => {
    const api: ForwardSpec = { ...web, id: "f2", label: "api" };
    const rows = [{ ...ruleRow(web), label: "" }, newRow("local")];
    expect(savedForwards(rows, [web, api])).toEqual([web]);
  });
});

/** `n` entries made by `entry`, joined by `separator`. */
const numbered = (n: number, entry: (i: number) => string, separator: string) =>
  Array.from({ length: n }, (_, i) => entry(i)).join(separator);
const tags = (n: number) => numbered(n, (i) => `t${i}`, ",");
const files = (n: number) => numbered(n, (i) => `~/.ssh/k${i}`, ", ");
const many = (n: number) => numbered(n, (i) => `stop ${i}`, "\n");
const invalid = (line: string) =>
  `${line}: a pattern is 1 to 256 characters with no control characters and at most 16 *`;

describe("field checks, as the backend parses what the form sends", () => {
  it("reads tags as Tag::parse does", () => {
    expect(tagsProblem("")).toBeUndefined();
    // ASCII lower case, and Rust's trim cuts U+0085, which JavaScript's keeps.
    expect(tagsProblem("Prod, web_1.eu-west, \u0085db\u0085")).toBeUndefined();
    expect(tagsProblem("x".repeat(32))).toBeUndefined();
    expect(tagsProblem("x".repeat(33))).toMatch(/^x{33}: a tag is 1 to 32/u);
    // Only ASCII letters are lowered; `É` stays and is refused.
    expect(tagsProblem("prod, É")).toBe(
      "É: a tag is 1 to 32 letters, digits, dot, dash or underscore",
    );
    expect(tagsProblem("web server")).toMatch(/^web server: /u);
    expect(tagsProblem(tags(32))).toBeUndefined();
    // The count comes first, before any tag is read, as in parse_host.
    expect(tagsProblem(`${tags(32)},bad tag`)).toBe("At most 32 tags");
  });

  it("reads the user as UserName::parse reads the trimmed value", () => {
    expect(userProblem("")).toBeUndefined();
    expect(userProblem("  deploy  ")).toBeUndefined();
    expect(userProblem("svc@corp.example")).toBeUndefined();
    expect(userProblem("-root")).toMatch(/^Use letters/u);
    expect(userProblem("a b")).toMatch(/^Use letters/u);
    // JavaScript's trim keeps U+0085, so the backend gets it and refuses it.
    expect(userProblem("root\u0085")).toMatch(/^Use letters/u);
    expect(userProblem("x".repeat(65))).toMatch(/^Use letters/u);
  });

  it("counts key files and their bytes as settings does", () => {
    expect(keyFilesProblem("")).toBeUndefined();
    expect(keyFilesProblem(`/${"k".repeat(4095)}`)).toBeUndefined();
    expect(keyFilesProblem(`/${"k".repeat(4096)}`)).toBe("A key file path is at most 4096 bytes");
    // 2049 characters of two bytes each: 4098 bytes.
    expect(keyFilesProblem("é".repeat(2049))).toBe("A key file path is at most 4096 bytes");
    expect(keyFilesProblem(files(32))).toBeUndefined();
    expect(keyFilesProblem(files(33))).toBe("At most 32 key files");
  });

  it("drops an agent socket the backend's trim leaves blank, and checks the rest", () => {
    expect(identityAgentProblem("")).toBeUndefined();
    // Sent as nothing: JavaScript's trim cuts U+FEFF.
    expect(identityAgentProblem("\ufeff")).toBeUndefined();
    // Sent, then dropped by `settings`: Rust's trim cuts U+0085.
    expect(identityAgentProblem(" \u0085 ")).toBeUndefined();
    expect(identityAgentProblem(" none ")).toBeUndefined();
    expect(identityAgentProblem("~/agent.sock")).toBeUndefined();
    expect(identityAgentProblem("agent.sock")).toBe("agent.sock is not an absolute path");
    expect(identityAgentProblem("$1X")).toBe("$1X is not a variable name");
  });

  it("reads guard patterns as Pattern::parse and GuardSettings::new do", () => {
    expect(patternsProblem("", false)).toBeUndefined();
    expect(patternsProblem("systemctl stop *\n\n  rm -rf *  ", false)).toBeUndefined();
    expect(patternsProblem("*".repeat(16), false)).toBeUndefined();
    expect(patternsProblem("*".repeat(17), false)).toBe(invalid("*".repeat(17)));
    expect(patternsProblem("x".repeat(256), false)).toBeUndefined();
    expect(patternsProblem("x".repeat(257), false)).toBe(invalid("x".repeat(257)));
    expect(patternsProblem("rm\u0007 *", false)).toBe(invalid("rm\u0007 *"));
    // Sent, then trimmed to nothing by the backend.
    expect(patternsProblem("\u0085", false)).toBe(invalid("\u0085"));
    expect(patternsProblem(many(100), true)).toBeUndefined();
    expect(patternsProblem(many(101), false)).toBe("At most 100 patterns");
    // Deny takes a leading wildcard; allow wants a command name first.
    expect(patternsProblem("* --force", false)).toBeUndefined();
    expect(patternsProblem("* --force", true)).toBe(
      "* --force: an allow pattern starts with a command name, such as rm -rf /tmp/*",
    );
    expect(patternsProblem("rm? -rf", true)).toMatch(/^rm\? -rf: an allow pattern/u);
    expect(patternsProblem("rm -rf /tmp/*", true)).toBeUndefined();
    // The first word after Rust's trim, split on Rust's white space.
    expect(patternsProblem("\u0085rm\u00a0*", true)).toBeUndefined();
  });

  it("names each refused field once, and skips the fields left out", () => {
    const guard = { enabled: "inherit", deny: "", allow: "" } as const;
    expect(
      problemsOf({ label: "web", emptyLabel: "Name it", port: "", guard, proxyCommand: false }),
    ).toEqual({});
    expect(
      problemsOf({
        label: " ",
        emptyLabel: "Name it",
        address: "db.lan:22",
        tags: "a b",
        port: "0",
        user: "-u",
        jumps: "bastion",
        identityFiles: "",
        identityAgent: "relative",
        guard: { enabled: "on", deny: "*".repeat(17), allow: "*" },
        proxyCommand: true,
      }),
    ).toEqual({
      label: "Name it",
      address: "Enter the port in Port, and only the host here",
      tags: "a b: a tag is 1 to 32 letters, digits, dot, dash or underscore",
      port: "Port must be 1 to 65535",
      user: "Use letters, digits, dot, dash, underscore or @, not starting with a dash",
      jumps:
        "This host connects through a ProxyCommand from ~/.ssh/config, which takes no jump hosts",
      identityAgent: "relative is not an absolute path",
      deny: `${"*".repeat(17)}: a pattern is 1 to 256 characters with no control characters and at most 16 *`,
      allow: "*: an allow pattern starts with a command name, such as rm -rf /tmp/*",
    });
  });
});

/** `V<from>` to `V<to - 1>`, each from the group `ops`. */
const variables = (from: number, to: number) =>
  Array.from({ length: to - from }, (_, i) => ({ name: `V${from + i}`, value: "x", group: "ops" }));

describe("mergedEnvProblem", () => {
  it("counts each name once across the host and its groups, as Inventory::session does", () => {
    const inherited = variables(0, 20);
    expect(mergedEnvProblem(variables(0, 32), inherited)).toBeUndefined();
    expect(mergedEnvProblem(variables(20, 32), inherited)).toBeUndefined();
    expect(mergedEnvProblem(variables(20, 33), inherited)).toBe(
      "At most 32 environment variables with those its groups set: this host would get 33",
    );
    expect(mergedEnvProblem([], [])).toBeUndefined();
  });
});

const group = (id: string, parent: string | null, settings: GroupView["settings"]): GroupView => ({
  id,
  name: id,
  parent,
  settings,
});

describe("inheritedConnection's jump hosts, as Inventory::resolve_route picks the path", () => {
  it("takes jump hosts and route together from the nearest group that sets either", () => {
    const groups = [
      group("all", null, { jumps: ["bastion"] }),
      group("eu", "all", { route: { kind: "proxyCommand", command: "nc %h %p" } }),
    ];
    expect(inheritedConnection(groups, "eu", []).jumps).toBe(
      "Inherited from eu: ProxyCommand nc %h %p",
    );
    expect(inheritedConnection(groups, "all", []).jumps).toBe("Inherited from all: bastion");
    // "Connect directly" on a nearer group stops the outer jump hosts.
    const direct = [group("all", null, { jumps: ["bastion"] }), group("lan", "all", { jumps: [] })];
    expect(inheritedConnection(direct, "lan", []).jumps).toBe("Inherited from lan: None");
  });

  it("names both when one group sets jump hosts and a route", () => {
    const groups = [
      group("ops", null, { jumps: ["bastion"], route: { kind: "socks5", host: "p", port: 1080 } }),
    ];
    expect(inheritedConnection(groups, "ops", []).jumps).toBe(
      "Inherited from ops: bastion, then SOCKS5 proxy p:1080",
    );
  });
});

describe("ownsPath", () => {
  it("is true for the host's own jump hosts, Connect directly, or any route of its own", () => {
    expect(ownsPath({ jumps: "", direct: false, route: undefined })).toBe(false);
    expect(ownsPath({ jumps: " , ", direct: false, route: null })).toBe(false);
    expect(ownsPath({ jumps: "bastion", direct: false, route: null })).toBe(true);
    expect(ownsPath({ jumps: "", direct: true, route: null })).toBe(true);
    const proxy = { kind: "proxyCommand", command: "nc %h %p" } as const;
    expect(ownsPath({ jumps: "", direct: false, route: proxy })).toBe(true);
    expect(ownsPath({ jumps: "", direct: false, route: { kind: "direct" } })).toBe(true);
  });
});

describe("inheritedGuard, as Inventory::guarded and guard_policy read it", () => {
  const groups = [
    group("all", null, { guard: { enabled: true, allow: ["ls *"], deny: ["reboot"] } }),
    group("ops", "all", { guard: { enabled: false, allow: [], deny: ["rm *"] } }),
  ];

  it("takes on or off from the nearest group, and every group's patterns", () => {
    expect(inheritedGuard(groups, "ops")).toEqual({
      enabled: { on: false, group: "ops" },
      allow: [{ pattern: "ls *", group: "all" }],
      deny: [
        { pattern: "rm *", group: "ops" },
        { pattern: "reboot", group: "all" },
      ],
    });
    expect(inheritedGuard(groups, "")).toEqual({ enabled: undefined, allow: [], deny: [] });
  });

  it("says a group's off beats the prod tag, and the tag decides when no group does", () => {
    expect(inheritedGuardText(inheritedGuard(groups, "ops"), "prod")).toBe(
      "Inherit: Off (from ops)",
    );
    expect(inheritedGuardText(inheritedGuard(groups, "all"), "")).toBe("Inherit: On (from all)");
    const none = inheritedGuard([], "");
    // `Tag::parse` stores tags in lower case.
    expect(inheritedGuardText(none, "web, Prod")).toBe("Inherit: On (tagged prod)");
    expect(inheritedGuardText(none, "production")).toBe("Inherit: Off (not tagged prod)");
    expect(inheritedGroupGuardText(none)).toBe("Inherit: On for hosts tagged prod");
    expect(inheritedGroupGuardText(inheritedGuard(groups, "ops"))).toBe("Inherit: Off (from ops)");
  });

  it("stops at a loop in the group parents", () => {
    const loop = [group("a", "b", { guard: { deny: ["x"] } }), group("b", "a", {})];
    expect(inheritedGuard(loop, "a").deny).toEqual([{ pattern: "x", group: "a" }]);
  });
});

/** A saved host in group `ops` with `settings`, and `extra` over the rest. */
const savedHost = (settings: HostView["settings"], extra: Partial<HostView> = {}): HostView => ({
  id: "h1",
  label: "db",
  address: "db.lan",
  protocol: "ssh",
  group: "ops",
  tags: [],
  notes: "",
  favourite: false,
  target: null,
  problem: null,
  guarded: false,
  forwardsAgent: false,
  forwards: [],
  startup: [],
  settings,
  ...extra,
});

describe("merged", () => {
  it("moves untouched fields onto the saved host and keeps the changed ones", () => {
    const before = hostFields(savedHost({}));
    const after = hostFields(
      savedHost(
        { port: 2222, user: "ops", guard: { enabled: true, allow: [], deny: ["reboot"] } },
        { group: null },
      ),
    );
    const draft = { ...before, user: "me", notes: "typed" };
    const next = merged(before, draft, after);
    expect(next.port).toBe("2222");
    expect(next.guard).toEqual({ enabled: "on", allow: "", deny: "reboot" });
    expect(next.group).toBe("");
    expect(next.user).toBe("me");
    expect(next.notes).toBe("typed");
    expect(changedFields(next, after)).toEqual(["user", "notes"]);
  });

  it("keeps the guard a delete copied when the person only added a pattern", () => {
    const before = hostFields(savedHost({}));
    const after = hostFields(
      savedHost({ guard: { enabled: true, allow: ["ls *"], deny: ["reboot"] } }, { group: null }),
    );
    const draft = { ...before, guard: { ...before.guard, deny: "rm *" } };
    expect(merged(before, draft, after).guard).toEqual({
      enabled: "on",
      allow: "ls *",
      deny: "rm *\nreboot",
    });
    // A choice the person made wins over the copied one.
    const off = { ...draft, guard: { ...draft.guard, enabled: "off" as const } };
    expect(merged(before, off, after).guard.enabled).toBe("off");
  });

  it("keeps the variables a delete copied when the person changed another session field", () => {
    const before = hostFields(savedHost({}));
    const after = hostFields(savedHost({ env: [{ name: "LANG", value: "C" }] }));
    const draft = { ...before, session: { ...before.session, history: "off" as const } };
    expect(merged(before, draft, after).session).toEqual({
      ...before.session,
      history: "off",
      env: "LANG=C",
    });
  });

  it("merges variables by name: the person's edits and removes win, the rest follow the save", () => {
    const before = hostFields(
      savedHost({
        env: [
          { name: "A", value: "1" },
          { name: "B", value: "2" },
          { name: "C", value: "3" },
        ],
      }),
    );
    const after = hostFields(
      savedHost({
        env: [
          { name: "A", value: "1" },
          { name: "B", value: "2" },
          { name: "C", value: "4" },
          { name: "D", value: "5" },
        ],
      }),
    );
    const draft = { ...before, session: { ...before.session, env: "A=9\nC=3\nE=6" } };
    expect(merged(before, draft, after).session.env).toBe("A=9\nC=4\nE=6\nD=5");
  });

  it("merges tags, ignoring case as Tag::parse stores them", () => {
    const before = hostFields(savedHost({}, { tags: ["web"] }));
    const after = hostFields(savedHost({}, { tags: ["web", "prod"] }));
    expect(merged(before, { ...before, tags: "web, eu" }, after).tags).toBe("web, eu, prod");
    expect(merged(before, { ...before, tags: "Web, PROD" }, after).tags).toBe("Web, PROD");
  });

  it("keeps forward rules as they are when the person left them alone", () => {
    const forwards: ForwardSpec[] = [
      { id: "f1", label: "web", kind: "local", bind: "loopback", port: 8080, autoStart: false },
    ];
    const before = hostFields(savedHost({}, { forwards }));
    const after = hostFields(savedHost({ port: 2222 }, { forwards }));
    const next = merged(before, before, after);
    expect(next.rules).toEqual(after.rules);
    expect(changedFields(next, after)).toEqual([]);
  });

  it("keeps a forward rule the person added or edited beside the saved ones", () => {
    const rule: ForwardSpec = {
      id: "f1",
      label: "web",
      kind: "local",
      bind: "loopback",
      port: 8080,
      autoStart: false,
    };
    const before = hostFields(savedHost({}, { forwards: [rule] }));
    const after = hostFields(
      savedHost({}, { forwards: [rule, { ...rule, id: "f2", label: "db", port: 5432 }] }),
    );
    const added = newRow("local");
    const draft = {
      ...before,
      rules: [{ ...before.rules[0]!, label: "web2" }, added],
    };
    expect(merged(before, draft, after).rules.map((row) => row.label)).toEqual([
      "web2",
      added.label,
      "db",
    ]);
  });

  it("treats jump hosts and connect directly as one choice", () => {
    const before = hostFields(savedHost({}));
    const after = hostFields(savedHost({ jumps: ["bastion"] }));
    const direct = merged(before, { ...before, direct: true }, after);
    expect([direct.jumps, direct.direct]).toEqual(["", true]);
    const left = merged(before, before, after);
    expect([left.jumps, left.direct]).toEqual(["bastion", false]);
  });
});

/** An entry that is its own key. */
const key = (entry: string) => entry;

describe("mergedEntries", () => {
  it("takes the other side whole when one side left the list alone", () => {
    expect(mergedEntries(["a"], ["a"], ["b", "a"], key)).toEqual(["b", "a"]);
    expect(mergedEntries(["a", "b"], ["b", "a"], ["a", "b"], key)).toEqual(["b", "a"]);
  });

  it("applies the person's adds and removes onto the saved list, their order first", () => {
    // Removed `b`, added `x`; the save dropped `c` and added `d`.
    expect(mergedEntries(["a", "b", "c"], ["x", "a", "c"], ["a", "b", "d"], key)).toEqual([
      "x",
      "a",
      "d",
    ]);
  });
});

describe("inheritedHighlightSets, as Inventory::triggers lists them", () => {
  const groups = [
    group("all", null, { triggers: ["errors", "deploys"] }),
    group("ops", "all", { triggers: ["latency", "errors"] }),
  ];

  it("lists each group's sets from the nearest up, each once, after the level's own", () => {
    expect(inheritedHighlightSets(groups, "ops", [])).toEqual([
      { id: "latency", group: "ops" },
      { id: "errors", group: "ops" },
      { id: "deploys", group: "all" },
    ]);
    // A set the level names itself comes first there, and not again.
    expect(inheritedHighlightSets(groups, "ops", ["errors"])).toEqual([
      { id: "latency", group: "ops" },
      { id: "deploys", group: "all" },
    ]);
    expect(inheritedHighlightSets(groups, "", ["errors"])).toEqual([]);
  });

  it("stops at a loop in the group parents", () => {
    const loop = [group("a", "b", { triggers: ["x"] }), group("b", "a", { triggers: ["y"] })];
    expect(inheritedHighlightSets(loop, "a", [])).toEqual([
      { id: "x", group: "a" },
      { id: "y", group: "b" },
    ]);
  });
});
