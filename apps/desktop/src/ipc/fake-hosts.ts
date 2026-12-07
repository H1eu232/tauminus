// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

// Saved hosts in memory for end-to-end tests. Only the `e2e` build loads it.
// It applies group settings for user and port only; the Rust side owns the
// full rules and its tests cover them.

import type {
  GuardClass,
  GuardFinding,
  GuardVerdict,
  GroupInput,
  GroupView,
  HostInput,
  HostLoginView,
  HostMoveTarget,
  HostView,
  HostsClient,
  HostsView,
  SettingsSpec,
  SshConfigPreview,
  SshConfigState,
} from "./hosts.ts";
import { fakeHostTest } from "./fake-host-test.ts";
import { readSeed } from "./fake-seed.ts";
import { SessionCommandError } from "./sessions.ts";

/** The methods a host tries when neither it nor a group sets any. */
export const DEFAULT_LOGIN_METHODS: HostLoginView["methods"] = [
  "agent",
  "publicKey",
  "keyboardInteractive",
  "password",
];
import { applyOrder, fallbackCompareHosts, reorder } from "@/features/hosts/reorder.ts";

const ME = "me";

/**
 * The aliases of the fake `~/.ssh/config`: three named after the fake SSH
 * hosts in `fake.ts`, and one OpenSSH refused.
 */
const CONFIG: readonly {
  label: string;
  address: string;
  user: string | null;
  port: number;
  identityFiles: readonly string[];
  problem?: string;
}[] = [
  {
    label: "prompt",
    address: "prompt.test",
    user: "alice",
    port: 22,
    identityFiles: ["~/.ssh/id_ed25519"],
  },
  {
    label: "kbd",
    address: "kbd.test",
    user: "bob",
    port: 22,
    identityFiles: ["~/.ssh/kbd_ed25519", "~/.ssh/id_ed25519"],
  },
  { label: "changed", address: "changed.test", user: null, port: 22, identityFiles: [] },
  {
    label: "legacy",
    address: "legacy.test",
    user: "root",
    port: 22,
    identityFiles: [],
    problem: "Bad configuration option: compresion",
  },
];

/** The keys OpenSSH tries when a config names none, as `ssh -G` lists them. */
const DEFAULT_KEYS = ["~/.ssh/id_rsa", "~/.ssh/id_ecdsa", "~/.ssh/id_ed25519"];

/** The address of each fake host, for the fake sessions. */
const addresses = new Map<string, string>();

/** What another client's file holds, for the fake: one host per kind. */
const FROM_FILE = [{ label: "moba-web", address: "web.moba.internal" }] as const;
const IMPORT_GROUPS = {
  csv: "CSV import",
  putty: "PuTTY",
  puttyExport: "PuTTY",
  mobaXterm: "MobaXterm",
  secureCrt: "SecureCRT",
} as const;

/** A fake saved host's address, or `undefined`. */
export function fakeHostAddress(id: string): string | undefined {
  return addresses.get(id);
}

const ORDER_KEY = "tauminus.e2e.hostOrder";

/** Both levels' patterns, sorted and each once, as `GuardSettings::inherit` keeps them. */
function mergedPatterns(mine: readonly string[], theirs: readonly string[]): string[] {
  return [...new Set([...mine, ...theirs])].toSorted();
}

/**
 * A child's settings with what it got from `parent` written in, as the
 * domain's `inherit` does when a group is deleted: a field the child leaves
 * unset takes the parent's, variables and patterns add up, the child's value
 * winning, and jump hosts and route come as one choice.
 */
function inheritSettings(child: SettingsSpec, parent: SettingsSpec): SettingsSpec {
  const out: SettingsSpec = { ...child };
  const fill = (key: keyof SettingsSpec) => {
    if (out[key] == null && parent[key] != null) Object.assign(out, { [key]: parent[key] });
  };
  for (const key of [
    "user",
    "port",
    "methods",
    "identityFiles",
    "identitiesOnly",
    "identityAgent",
    "forwardAgent",
    "identity",
    "history",
    "encoding",
  ] as const)
    fill(key);
  const names = new Set((child.env ?? []).map((v) => v.name));
  const env = [...(child.env ?? []), ...(parent.env ?? []).filter((v) => !names.has(v.name))];
  if (env.length > 0) out.env = env;
  if (child.jumps == null && child.route == null) {
    if (parent.jumps != null) out.jumps = parent.jumps;
    if (parent.route != null) out.route = parent.route;
  }
  if (parent.guard) {
    out.guard = {
      enabled: child.guard?.enabled ?? parent.guard.enabled ?? null,
      allow: mergedPatterns(child.guard?.allow ?? [], parent.guard.allow ?? []),
      deny: mergedPatterns(child.guard?.deny ?? [], parent.guard.deny ?? []),
    };
  }
  const triggers = [
    ...(child.triggers ?? []),
    ...(parent.triggers ?? []).filter((t) => !(child.triggers ?? []).includes(t)),
  ];
  if (triggers.length > 0) out.triggers = triggers;
  return out;
}

export function fakeHosts(storage?: Storage): HostsClient & { ids(): readonly string[] } {
  let groups: GroupView[] = [];
  let hosts: Omit<HostView, "target" | "problem" | "guarded" | "forwardsAgent">[] = [];
  let order: string[] = readStoredOrder(storage);
  let next = 1;
  const id = () => `id${next++}`;
  let cloudToken = 0;
  let configToken = 0;

  const persistOrder = () => {
    if (!storage) return;
    try {
      if (order.length === 0) storage.removeItem(ORDER_KEY);
      else storage.setItem(ORDER_KEY, JSON.stringify(order));
    } catch {
      // Ignore storage quota errors in tests.
    }
  };

  const nearest = <K extends "user" | "port" | "identity" | "methods">(
    start: string | null,
    own: HostView["settings"][K],
    key: K,
  ) => {
    if (own != null) return own;
    let group = groups.find((g) => g.id === start);
    while (group) {
      const value = group.settings[key];
      if (value != null) return value;
      const parent = group.parent;
      group = groups.find((g) => g.id === parent);
    }
    return undefined;
  };

  /** The nearest level that turns the guard on or off; else the `prod` tag. */
  const guarded = (host: (typeof hosts)[number]) => {
    let enabled = host.settings.guard?.enabled;
    let group = groups.find((g) => g.id === host.group);
    while (enabled == null && group) {
      enabled = group.settings.guard?.enabled;
      const parent = group.parent;
      group = groups.find((g) => g.id === parent);
    }
    return enabled ?? host.tags.includes("prod");
  };

  const forwardsAgent = (host: (typeof hosts)[number]) => {
    let forward = host.settings.forwardAgent;
    let group = groups.find((g) => g.id === host.group);
    while (forward == null && group) {
      forward = group.settings.forwardAgent;
      const parent = group.parent;
      group = groups.find((g) => g.id === parent);
    }
    return forward ?? false;
  };

  const fallbackHosts = () => hosts.toSorted(fallbackCompareHosts);

  // Each list that differs from the one last shown gets the next revision,
  // as the backend's does when it holds a new list.
  let revision = 0;
  let shown = "";
  const view = (): HostsView => {
    const listed = list();
    const content = JSON.stringify(listed);
    if (content !== shown) {
      shown = content;
      revision += 1;
    }
    return { ...listed, revision };
  };
  const list = (): Omit<HostsView, "revision"> => ({
    groups: structuredClone(groups),
    hosts: fallbackHosts().map((h) =>
      Object.assign(structuredClone(h), {
        target: {
          destination: {
            user: nearest(h.group, h.settings.user, "user") ?? ME,
            host: h.address,
            port: nearest(h.group, h.settings.port, "port") ?? 22,
          },
          jumps: [],
          route: { kind: "direct" as const },
          methods: null,
          identityFiles: [],
          identitiesOnly: false,
        },
        problem: null,
        guarded: guarded(h),
        forwardsAgent: forwardsAgent(h),
      }),
    ),
    order: [...order],
  });

  /**
   * What importing `entry` would do, as the backend says: a saved host with
   * its name, or at its address whatever its user or port, already has it.
   */
  const configState = (entry: (typeof CONFIG)[number]): SshConfigState => {
    if (entry.problem !== undefined) return { kind: "problem", reason: entry.problem };
    const same =
      hosts.find((h) => h.label === entry.label) ??
      hosts.find((h) => h.address.toLowerCase() === entry.address.toLowerCase());
    return same ? { kind: "added", label: same.label } : { kind: "new" };
  };
  const configPreview = (token: number): SshConfigPreview => ({
    token,
    total: CONFIG.length,
    // As ssh -G resolves them: the local user and OpenSSH's default keys
    // when the config names none.
    hosts: CONFIG.map((entry) => {
      // An alias ssh -G refused resolved nothing.
      const read = entry.problem === undefined;
      const keys = entry.identityFiles.length > 0 || !read ? entry.identityFiles : DEFAULT_KEYS;
      return {
        alias: entry.label,
        user: read ? (entry.user ?? ME) : entry.user,
        address: entry.address,
        port: entry.port,
        identityFile: keys[0] ?? null,
        moreIdentityFiles: Math.max(keys.length - 1, 0),
        state: configState(entry),
      };
    }),
  });
  const saveHost = (input: HostInput, prependNew: boolean) => {
    const existing = input.id ? hosts.find((h) => h.id === input.id) : undefined;
    const host = {
      id: input.id ?? id(),
      label: input.label.trim(),
      address: input.address.trim(),
      notes: input.notes ?? existing?.notes ?? "",
      favourite: input.favourite ?? existing?.favourite ?? false,
      group: input.group ?? null,
      tags: [...new Set((input.tags ?? []).map((t) => t.toLowerCase()))].toSorted(),
      settings: input.settings ?? {},
      // Absent keeps the saved rules, as the backend does.
      forwards: (input.forwards ?? existing?.forwards ?? []).map((rule) =>
        Object.assign({}, rule, { id: rule.id ?? id() }),
      ),
      startup: input.startup ?? existing?.startup ?? [],
      protocol: input.protocol ?? "ssh",
    };
    if (!host.label || !host.address) throw new Error("label and address are required");
    hosts = [...hosts.filter((h) => h.id !== host.id), host];
    if (prependNew && !existing && (hosts.length > 1 || order.length > 0)) {
      order = [host.id, ...order.filter((item) => item !== host.id)];
      persistOrder();
    }
    addresses.set(host.id, host.address);
  };

  const seed = readSeed();
  for (const group of seed?.groups ?? []) {
    groups.push({
      id: group.id,
      name: group.name,
      parent: group.parent ?? null,
      settings: group.settings ?? {},
    });
  }
  for (const host of seed?.hosts ?? []) saveHost(host, false);
  // Drop any stored ids that do not exist in the loaded list.
  const known = new Set(hosts.map((h) => h.id));
  order = order.filter((item) => known.has(item));

  return {
    ids: () => hosts.map((host) => host.id),
    list: async () => view(),
    saveHost: async (input) => {
      saveHost(input, true);
      return view();
    },
    editForward: async (hostId, edit) => {
      const host = hosts.find((item) => item.id === hostId);
      if (!host) throw new Error("Saved host unavailable");
      const rules = [...host.forwards];
      const ruleId = edit.kind === "save" ? edit.rule.id : edit.id;
      if (edit.kind === "save" && !ruleId) {
        rules.push({ ...edit.rule, id: crypto.randomUUID() });
      } else {
        const index = rules.findIndex((rule) => rule.id === ruleId);
        const original = rules[index];
        if (!original) throw new Error("This tunnel was deleted");
        if (edit.kind === "delete") rules.splice(index, 1);
        else rules[index] = edit.kind === "port" ? { ...original, port: edit.port } : edit.rule;
      }
      saveHost({ ...host, forwards: rules }, true);
      return view();
    },
    test: fakeHostTest,
    // As the backend resolves it; the fake vault is not read, so the
    // identity's name and user are left to the identities the view has.
    login: async (input) => {
      const own = input.settings?.identity ?? null;
      const group = input.group ?? null;
      const identity = own ?? nearest(group, null, "identity") ?? null;
      const methods =
        nearest(group, input.settings?.methods ?? null, "methods") ?? DEFAULT_LOGIN_METHODS;
      if (identity === null) {
        return {
          user: nearest(group, input.settings?.user ?? null, "user") ?? ME,
          port: nearest(group, input.settings?.port ?? null, "port") ?? 22,
          methods,
          identity: null,
        };
      }
      return {
        user: nearest(group, input.settings?.user ?? null, "user") ?? ME,
        port: nearest(group, input.settings?.port ?? null, "port") ?? 22,
        methods,
        identity: {
          id: identity,
          inherited: own === null,
          name: null,
          user: null,
          locked: false,
        },
      };
    },
    duplicateHost: async (sourceId) => {
      const host = hosts.find((h) => h.id === sourceId);
      if (!host) throw new Error("the saved host was deleted");
      const labels = new Set(hosts.map((h) => h.label));
      let label: string;
      let number = 2;
      do {
        const suffix = ` (${number++})`;
        label = `${Array.from(host.label)
          .slice(0, 128 - suffix.length)
          .join("")}${suffix}`;
      } while (labels.has(label));
      saveHost(
        {
          ...host,
          id: id(),
          label,
          forwards: structuredClone(host.forwards).map((rule) =>
            Object.assign(rule, { autoStart: false }),
          ),
        },
        false,
      );
      return view();
    },
    setFavourite: async (hostId, favourite) => {
      const host = hosts.find((item) => item.id === hostId);
      if (!host) throw new Error("the saved host was deleted");
      host.favourite = favourite;
      return view();
    },
    deleteHost: async (hostId) => {
      hosts = hosts.filter((h) => h.id !== hostId);
      order = order.filter((item) => item !== hostId);
      persistOrder();
      return view();
    },
    moveHost: async (hostId: string, target: HostMoveTarget, fallback?: readonly string[]) => {
      const base =
        fallback && fallback.length > 0
          ? applyOrder(fallbackHosts(), [...order, ...fallback])
          : applyOrder(fallbackHosts(), order);
      const from = base.findIndex((h) => h.id === hostId);
      if (from < 0) return { moved: false, view: view() };
      let nextList = base;
      if (target.kind === "afterLocal") {
        if (from !== 0) {
          const item = base[from];
          if (item) nextList = [item, ...base.slice(0, from), ...base.slice(from + 1)];
        }
      } else if (target.kind === "stepUp") {
        if (from > 0) {
          const neighbor = base[from - 1];
          if (neighbor) nextList = reorder(base, hostId, neighbor.id, false);
        }
      } else if (target.kind === "stepDown") {
        if (from + 1 < base.length) {
          const neighbor = base[from + 1];
          if (neighbor) nextList = reorder(base, hostId, neighbor.id, true);
        }
      } else {
        nextList = reorder(base, hostId, target.id, target.kind === "after");
      }
      const moved = nextList !== base;
      if (moved) {
        order = nextList.map((h) => h.id);
        persistOrder();
      }
      return { moved, view: view() };
    },
    saveGroup: async (input: GroupInput) => {
      const group = {
        id: input.id ?? id(),
        name: input.name.trim(),
        parent: input.parent ?? null,
        settings: input.settings ?? {},
      };
      groups = [...groups.filter((g) => g.id !== group.id), group];
      return view();
    },
    deleteGroup: async (groupId) => {
      const removed = groups.find((g) => g.id === groupId);
      const parent = removed?.parent ?? null;
      const settings = removed?.settings ?? {};
      groups = groups.filter((g) => g.id !== groupId);
      // As `Inventory::remove_group`: its children move up and keep what they inherited.
      for (const group of groups)
        if (group.parent === groupId) {
          group.parent = parent;
          group.settings = inheritSettings(group.settings, settings);
        }
      for (const host of hosts)
        if (host.group === groupId) {
          host.group = parent;
          host.settings = inheritSettings(host.settings, settings);
        }
      return view();
    },
    configAliases: async () => CONFIG.length,
    checkCommand: async (hostId, lines) => {
      const host = hosts.find((h) => h.id === hostId);
      if (!host) throw new Error(`no host ${hostId}`);
      if (!guarded(host)) return { findings: [], incomplete: false, class: "clean" };
      const verdicts = lines.map(fakeVerdict);
      const findings = verdicts.flatMap((v) => v.findings);
      const unique = findings.filter(
        (f, at) => findings.findIndex((g) => g.rule === f.rule && g.command === f.command) === at,
      );
      // As the domain classes a verdict: any finding on a prod host is high impact.
      const level: GuardClass =
        unique.length === 0 ? "clean" : host.tags.includes("prod") ? "highImpact" : "ask";
      return { findings: unique, incomplete: verdicts[0]?.incomplete ?? false, class: level };
    },
    importFrom: async (kind) => {
      const name = IMPORT_GROUPS[kind];
      let group = groups.find((g) => g.name === name);
      if (!group) {
        group = { id: id(), name, parent: null, settings: {} };
        groups = [...groups, group];
      }
      let added = 0;
      const skipped = [{ alias: "desk", reason: "a RDP session, not SSH" }];
      for (const entry of FROM_FILE) {
        if (hosts.some((h) => h.label === entry.label)) {
          skipped.push({ alias: entry.label, reason: "already saved" });
          continue;
        }
        saveHost({ ...entry, group: group.id, settings: {}, forwards: [] }, false);
        added += 1;
      }
      return {
        added,
        skipped,
        skippedCount: skipped.length,
        view: view(),
        durabilityWarning: null,
      };
    },
    cloudPreview: async (ask) => {
      if (ask.scope === "broken") {
        throw new SessionCommandError({
          code: "connect_failed",
          message: "doctl failed (exit status: 1): Unable to authenticate you",
        });
      }
      const listed = [
        { label: "web-1", address: "203.0.113.7", region: "nyc3" },
        { label: "db-1", address: "203.0.113.8", region: "nyc3" },
      ].filter((p) => !hosts.some((h) => h.label === p.label));
      cloudToken += 1;
      return {
        token: cloudToken,
        program: "/usr/local/bin/doctl",
        account: "b6fc48a1",
        add: listed,
        moved: [],
        back: [],
        gone: [],
        skipped: [{ name: "meta", reason: "169.254.169.254 is not an address to connect to" }],
        counts: { add: listed.length, moved: 0, back: 0, gone: 0, skipped: 1 },
      };
    },
    cloudImport: async (token) => {
      if (token !== cloudToken)
        throw new SessionCommandError({ code: "not_found", message: "that list is gone" });
      let group = groups.find((g) => g.name === "DigitalOcean");
      if (!group) {
        group = { id: id(), name: "DigitalOcean", parent: null, settings: {} };
        groups = [...groups, group];
      }
      let added = 0;
      for (const [label, address] of [
        ["web-1", "203.0.113.7"],
        ["db-1", "203.0.113.8"],
      ] as const) {
        if (hosts.some((h) => h.label === label)) continue;
        saveHost(
          { label, address, group: group.id, settings: { user: "root" }, forwards: [] },
          false,
        );
        added += 1;
      }
      cloudToken += 1;
      const skipped = [
        { alias: "meta", reason: "169.254.169.254 is not an address to connect to" },
      ];
      return {
        moved: 0,
        back: 0,
        gone: 0,
        result: { added, skipped, skippedCount: 1, view: view(), durabilityWarning: null },
      };
    },
    sshConfigPreview: async () => {
      configToken += 1;
      return configPreview(configToken);
    },
    importSshConfig: async (token, chosen) => {
      if (token !== configToken) {
        throw new SessionCommandError({
          code: "not_found",
          message: "that list is gone: read ~/.ssh/config again",
        });
      }
      let group = groups.find((g) => g.name === "SSH config");
      if (!group) {
        group = { id: id(), name: "SSH config", parent: null, settings: {} };
        groups = [...groups, group];
      }
      let added = 0;
      const skipped = [];
      for (const at of [...new Set(chosen)].toSorted((a, b) => a - b)) {
        const entry = CONFIG[at];
        if (!entry) {
          throw new SessionCommandError({
            code: "invalid_argument",
            message: `no alias ${at} in the list shown`,
          });
        }
        const state = configState(entry);
        if (state.kind !== "new") {
          const reason =
            state.kind === "problem"
              ? state.reason
              : state.label === entry.label
                ? "already saved"
                : `already added as ${state.label}`;
          skipped.push({ alias: entry.label, reason });
          continue;
        }
        saveHost(
          {
            label: entry.label,
            address: entry.address,
            group: group.id,
            settings: {
              user: entry.user,
              ...(entry.port !== 22 && { port: entry.port }),
              ...(entry.identityFiles.length > 0 && { identityFiles: [...entry.identityFiles] }),
            },
            forwards: [],
          },
          false,
        );
        added += 1;
      }
      return {
        result: {
          added,
          skipped,
          skippedCount: skipped.length,
          view: view(),
          durabilityWarning: null,
        },
        preview: configPreview(token),
        durabilityWarning: null,
      };
    },
  };
}

/**
 * A stand-in for the backend's guard, enough to drive the dialog: flags
 * `rm -r…`, `reboot`, and `drop table`; a trailing `\` or an odd number of
 * single quotes makes the line incomplete.
 */
function fakeVerdict(line: string): Omit<GuardVerdict, "class"> {
  const joined = line.replaceAll("\\\n", "");
  const findings: GuardFinding[] = [];
  const rm = /\brm\s+-\w*r\w*(\s+\S+)*/.exec(joined);
  if (rm)
    findings.push({
      rule: "recursive-delete",
      reason: "deletes files recursively",
      command: rm[0],
    });
  if (/\breboot\b/.test(joined)) {
    findings.push({
      rule: "power-off",
      reason: "shuts down or reboots the machine",
      command: "reboot",
    });
  }
  if (/\bdrop\s+table\b/i.test(joined)) {
    findings.push({ rule: "drop-data", reason: "drops a database object", command: joined.trim() });
  }
  const quotes = (joined.match(/'/g) ?? []).length;
  return { findings, incomplete: joined.endsWith("\\") || quotes % 2 === 1 };
}

function readStoredOrder(storage: Storage | undefined): string[] {
  if (!storage) return [];
  try {
    const raw = storage.getItem(ORDER_KEY);
    if (!raw) return [];
    const parsed: unknown = JSON.parse(raw);
    return Array.isArray(parsed) ? parsed.filter((x): x is string => typeof x === "string") : [];
  } catch {
    return [];
  }
}
