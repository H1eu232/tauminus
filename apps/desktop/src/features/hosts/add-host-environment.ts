// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

// Add host, steps 3 to 5 (spec 4.4, 4.5): what Preflight found, the choices
// of Choose environment, and when Ready may show. Pure functions over the
// shared inventory the backend's preflight stores; nothing here reaches a host.

import type { InventoryView, ProjectView } from "@/ipc/index.ts";

export type Probe = InventoryView["probes"][number];
export type Fact = Probe["data"][number];

/** The session runtime chosen on Choose environment (4.5-R4). */
export type RuntimeChoice = "reuse" | "tmux" | "herdr-core" | "none";
type InstallChoice = Extract<RuntimeChoice, "tmux" | "herdr-core">;

/** One check's name with why it failed or does not apply. */
export interface CheckNote {
  check: string;
  reason: string;
}

export interface AgentFound {
  name: string;
  version: string | null;
  signedIn: string;
}

/** What one preflight found, read for the Add host steps. */
export interface PreflightFacts {
  /** `Linux 6.12 (x86_64)`, when the check read it. */
  os: string | undefined;
  /** Shells a successful check found; none from a failed one. */
  shells: readonly Fact[];
  login: Fact | undefined;
  agents: readonly AgentFound[];
  runtimes: readonly Fact[];
  /** Backend compatibility verdict for the installed client and running tmux server. */
  tmuxUpdateReason: string | undefined;
  tmuxCheckReason: string | undefined;
  /** Why tmux and Herdr were not checked; `undefined` when the check ran. */
  runtimesUnchecked: string | undefined;
  unsupported: readonly CheckNote[];
  failed: readonly CheckNote[];
}

/** The checks' names, as Settings shows them. */
const CHECK_NAME: Record<string, string> = {
  os: "System",
  shells: "Shells",
  access: "Account",
  claude: "Claude Code",
  codex: "Codex",
  opencode: "OpenCode",
  gemini: "Gemini CLI",
  runtimes: "tmux and Herdr",
};

const AGENT_GROUPS = ["claude", "codex", "opencode", "gemini"] as const;

const checkName = (group: string) => CHECK_NAME[group] ?? group;
const AGENT_NAMES = new Set<string>(AGENT_GROUPS.map(checkName));

/** `1.0` from `codex 1.0`: the CLI's own name is shown once, as its check names it. */
function versionOnly(fact: Fact): string | null {
  if (!fact.version) return null;
  const rest = fact.version.startsWith(`${fact.name} `)
    ? fact.version.slice(fact.name.length + 1).trim()
    : fact.version;
  return rest || null;
}

/** Reads one stored inventory. A check that never ran counts as failed. O(probes x facts). */
export function readPreflight(inventory: InventoryView): PreflightFacts {
  const byGroup = new Map(inventory.probes.map((p) => [p.group, p]));
  const found = (group: string) => {
    const probe = byGroup.get(group);
    return probe?.status === "found" ? probe.data : [];
  };
  const system = found("os")[0];
  const shells = found("shells");
  const failed: CheckNote[] = inventory.probes
    .filter((p) => p.status === "failed")
    .map((p) => ({ check: checkName(p.group), reason: p.reason ?? "the check failed" }));
  if (inventory.probes.length === 0) failed.push({ check: "Preflight", reason: "no check ran" });
  // No terminal could start: the check is not clean, whatever its status.
  else if (shells.length === 0 && byGroup.get("shells")?.status !== "failed") {
    failed.push({ check: "Shells", reason: "no shell found" });
  }
  const runtimes = byGroup.get("runtimes");
  const runtimesChecked = runtimes?.status === "found" || runtimes?.status === "notFound";
  return {
    os: system
      ? `${system.name}${system.version ? ` ${system.version}` : ""}${system.path ? ` (${system.path})` : ""}`
      : undefined,
    shells,
    login: shells.find((s) => s.login),
    agents: AGENT_GROUPS.flatMap((group) =>
      found(group).map((d) => ({
        name: checkName(group),
        version: versionOnly(d),
        signedIn: d.signedIn,
      })),
    ),
    runtimes: found("runtimes"),
    tmuxCheckReason: runtimes?.status === "found" ? (runtimes.reason ?? undefined) : undefined,
    tmuxUpdateReason: inventory.tmuxControl.needsUpdate
      ? (inventory.tmuxControl.reason ?? "The installed tmux needs an update")
      : undefined,
    runtimesUnchecked: runtimesChecked
      ? undefined
      : (runtimes?.reason ?? (runtimes ? "the check did not finish" : "no check ran")),
    unsupported: inventory.probes
      .filter((p) => p.status === "unsupported")
      .map((p) => ({ check: checkName(p.group), reason: p.reason ?? "no check available" })),
    failed,
  };
}

/** `tmux 3.4` from a fact whose version may already carry its name. */
export function described(fact: Fact): string {
  if (!fact.version) return fact.name;
  return fact.version.startsWith(fact.name) ? fact.version : `${fact.name} ${fact.version}`;
}

const isHerdr = (fact: Fact) => fact.name.startsWith("herdr");
const isTmux = (fact: Fact) => fact.name === "tmux";

/** A compatible tmux takes precedence over the separately available Herdr runtime. */
function reusableRuntime(facts: PreflightFacts): Fact | undefined {
  return installedNow(facts, "tmux") ?? installedNow(facts, "herdr-core");
}

export interface RuntimeOption {
  value: RuntimeChoice;
  label: string;
  /** What it is or does, in a few words. */
  detail: string;
  /** What survives a lost connection with this choice (4.5-R4). */
  survives: string;
  /** Why it cannot be chosen; `undefined` when it can. */
  unavailable: string | undefined;
}

const HERDR_TERMINAL =
  "Open starts a plain SSH terminal. It ends when the connection drops. Herdr is available separately.";

export function terminalRuntime(
  facts: PreflightFacts,
  choice: RuntimeChoice,
  installed?: Fact,
): "plain" | "tmux" {
  if (choice === "none" || (installed && isHerdr(installed))) return "plain";
  return installedNow(facts, "tmux") ? "tmux" : "plain";
}

const KEEPS_SESSIONS =
  "Sessions keep running on the host when the connection drops, and reattach once it is back.";

/** The four choices of Session runtime, in the spec's order. */
export function runtimeOptions(facts: PreflightFacts, canInstall: boolean): RuntimeOption[] {
  const tmux = facts.runtimes.find(isTmux);
  const herdr = facts.runtimes.find(isHerdr);
  const reusable = reusableRuntime(facts);
  const blockedTmux = facts.tmuxUpdateReason ?? facts.tmuxCheckReason;
  const noInstall = canInstall ? undefined : "Installs are not available in this build";
  return [
    {
      value: "reuse",
      label: "Reuse installed",
      detail: reusable
        ? described(reusable)
        : blockedTmux
          ? blockedTmux
          : facts.runtimesUnchecked
            ? "Not checked"
            : "Nothing installed",
      survives: reusable && isHerdr(reusable) ? HERDR_TERMINAL : KEEPS_SESSIONS,
      unavailable: reusable
        ? undefined
        : (blockedTmux ??
          (facts.runtimesUnchecked
            ? `tmux and Herdr were not checked: ${facts.runtimesUnchecked}`
            : "No tmux or Herdr Core found")),
    },
    {
      value: "tmux",
      label: facts.tmuxUpdateReason ? "Update tmux" : "Install tmux",
      detail:
        facts.tmuxUpdateReason ??
        "Installs tmux with the host's package manager, after you review the commands.",
      survives: KEEPS_SESSIONS,
      unavailable: tmux && !facts.tmuxUpdateReason ? `${described(tmux)} is installed` : noInstall,
    },
    {
      value: "herdr-core",
      label: "Install Herdr Core",
      detail: "Agent-aware sessions. Tauminus shows how to install it when it cannot.",
      survives: HERDR_TERMINAL,
      unavailable: herdr ? `${described(herdr)} is installed` : noInstall,
    },
    {
      value: "none",
      label: "Continue without persistence",
      detail: "Plain SSH.",
      survives: "Sessions end when the connection drops.",
      unavailable: undefined,
    },
  ];
}

/** Reuse when something is installed; otherwise the user chooses. */
export const firstRuntime = (facts: PreflightFacts): RuntimeChoice | undefined =>
  reusableRuntime(facts) ? "reuse" : undefined;

/** The host's chosen default when the check still finds it, else its login shell. */
export function firstShell(facts: PreflightFacts, chosen: string | null): string | undefined {
  if (chosen !== null && facts.shells.some((s) => s.path === chosen)) return chosen;
  return facts.login?.path ?? facts.shells[0]?.path;
}

/**
 * The shell to store as the host's default, or `undefined` when new
 * terminals already start it: its chosen default, else its login shell.
 */
export function shellToSave(inventory: InventoryView, shell: string): string | undefined {
  const now = firstShell(readPreflight(inventory), inventory.defaultShell);
  return shell === now ? undefined : shell;
}

/** The runtime a re-check found after its install, or `undefined`: no install is assumed. */
export function installedNow(facts: PreflightFacts, runtime: RuntimeChoice): Fact | undefined {
  if (runtime === "tmux" && !facts.tmuxUpdateReason && !facts.tmuxCheckReason)
    return facts.runtimes.find(isTmux);
  if (runtime === "herdr-core") return facts.runtimes.find(isHerdr);
  return undefined;
}

/** Where steps 3 to 5 stand. */
export interface EnvironmentState {
  /** The host's key was accepted and the try signed in. */
  accepted: boolean;
  facts?: PreflightFacts;
  runtime?: RuntimeChoice;
  shell?: string;
  /** What the re-check after an install found. */
  installed?: Fact;
  failure?: string;
}

/** Ready shows only after a verified key, a clean preflight and no failure (4.4-R8). */
export function canBeReady(state: EnvironmentState): boolean {
  const { facts, runtime } = state;
  if (!state.accepted || !facts || facts.failed.length > 0 || state.failure !== undefined) {
    return false;
  }
  if (state.shell === undefined || runtime === undefined) return false;
  if (runtime === "none") return true;
  if (runtime === "reuse") return reusableRuntime(facts) !== undefined;
  return installs(state.installed, runtime);
}

/** Whether `installed`, what a re-check found after an install, is `runtime`. */
export function installs(installed: Fact | undefined, runtime: InstallChoice): boolean {
  if (!installed) return false;
  return runtime === "tmux" ? isTmux(installed) : isHerdr(installed);
}

export function runtimeSummary(
  facts: PreflightFacts,
  runtime: RuntimeChoice,
  installed: Fact | undefined,
): string {
  if (runtime === "none") return "Plain SSH, no persistence";
  const used = installed ?? reusableRuntime(facts);
  if (!used) return "Plain SSH, no persistence";
  const label = described(used) + (installed ? ", installed now and its version re-checked" : "");
  return terminalRuntime(facts, runtime, installed) === "tmux"
    ? label
    : label + ". " + HERDR_TERMINAL;
}

const SIGNED_IN: Record<string, string> = {
  signedIn: " (signed in)",
  signedOut: " (signed out)",
};

/** The agents found, then those whose check did not run: absent is not the same as unchecked. */
export function agentsSummary(facts: PreflightFacts): string {
  const found =
    facts.agents.length === 0
      ? "None found"
      : facts.agents
          .map((a) => `${a.name}${a.version ? ` ${a.version}` : ""}${SIGNED_IN[a.signedIn] ?? ""}`)
          .join(", ");
  const unchecked = facts.unsupported.filter((u) => AGENT_NAMES.has(u.check)).map((u) => u.check);
  return unchecked.length > 0 ? `${found}; not checked: ${unchecked.join(", ")}` : found;
}

/** The first project of a new host is its home folder. */
export const homeProjectName = (label: string) => `Home on ${label}`;

/** The shell's file name, for copy. */
const shellBase = (path: string) => path.split(/[\\/]/).pop() || path;

/** Host names keep their own case, so they never start a sentence. */
export const addedMessage = (label: string, shell: string) =>
  `Added ${label}. New terminals start ${shellBase(shell)}.`;

/** Said when the dialog closes on steps 3 to 5: the host is saved; before Ready its check can go on. */
export const leftMessage = (label: string, checked: boolean) =>
  checked
    ? `Saved ${label}. Its environment is checked.`
    : `Saved ${label}. Check its environment from its settings to finish.`;

/** The host's first project in the tree's order, or `undefined` when it has none. O(P). */
export function hostProject(
  projects: readonly ProjectView[],
  hostId: string,
): ProjectView | undefined {
  let first: ProjectView | undefined;
  for (const p of projects) {
    if (p.host === hostId && (!first || p.order < first.order)) first = p;
  }
  return first;
}
