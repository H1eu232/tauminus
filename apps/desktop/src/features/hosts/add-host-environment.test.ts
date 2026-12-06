// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { describe, expect, it } from "vitest";

import type { InventoryView, ProjectView } from "@/ipc/index.ts";

import {
  type Fact,
  type Probe,
  type EnvironmentState,
  addedMessage,
  agentsSummary,
  canBeReady,
  firstRuntime,
  firstShell,
  hostProject,
  homeProjectName,
  installedNow,
  readPreflight,
  runtimeOptions,
  runtimeSummary,
  shellToSave,
} from "./add-host-environment.ts";

const fact = (name: string, version: string | null, extra: Partial<Fact> = {}): Fact => ({
  name,
  path: `/usr/bin/${name}`,
  version,
  signedIn: "unknown",
  login: false,
  args: [],
  observedMs: 1,
  ...extra,
});

const probe = (
  group: string,
  status: string,
  data: Fact[] = [],
  reason: string | null = null,
): Probe => ({ group, status, reason, checkedMs: 1, observedMs: 1, data });

const CAP = { enabled: false, needsUpdate: false, reason: null };

function inventory(probes: Probe[], defaultShell: string | null = null): InventoryView {
  return { probes, defaultShell, tmuxControl: CAP, herdrBackgroundSessions: CAP };
}

const BASH = fact("bash", "bash 5.2", { path: "/bin/bash", login: true });
const ZSH = fact("zsh", "zsh 5.9", { path: "/usr/bin/zsh" });
const TMUX = fact("tmux", "tmux 3.4");

const CLEAN = inventory([
  probe("os", "found", [fact("Linux", "6.12", { path: "x86_64" })]),
  probe("shells", "found", [BASH, ZSH]),
  probe("access", "found", [fact("dev", null)]),
  probe("claude", "notFound", [], "not installed"),
  probe("codex", "found", [fact("codex", "codex 1.0", { signedIn: "signedIn" })]),
  probe("opencode", "unsupported", [], "needs a newer glibc"),
  probe("runtimes", "found", [TMUX]),
]);

const NO_RUNTIME = inventory([probe("shells", "found", [BASH]), probe("runtimes", "notFound", [])]);

describe("readPreflight", () => {
  it("lists shells with the login shell, agents found, runtimes and unsupported checks", () => {
    const facts = readPreflight(CLEAN);
    expect(facts.os).toBe("Linux 6.12 (x86_64)");
    expect(facts.shells.map((s) => s.path)).toEqual(["/bin/bash", "/usr/bin/zsh"]);
    expect(facts.login?.path).toBe("/bin/bash");
    expect(facts.agents).toEqual([{ name: "Codex", version: "1.0", signedIn: "signedIn" }]);
    expect(facts.runtimes.map((r) => r.name)).toEqual(["tmux"]);
    expect(facts.unsupported).toEqual([{ check: "OpenCode", reason: "needs a newer glibc" }]);
    expect(facts.failed).toEqual([]);
  });

  it("names every failed check with its reason, and keeps no shell from a failed check", () => {
    const facts = readPreflight(
      inventory([
        probe("shells", "failed", [BASH], "timed out"),
        probe("runtimes", "failed", [], null),
      ]),
    );
    expect(facts.failed).toEqual([
      { check: "Shells", reason: "timed out" },
      { check: "tmux and Herdr", reason: "the check failed" },
    ]);
    expect(facts.shells).toEqual([]);
  });

  it("counts no shell found as a failed check: no terminal could start", () => {
    expect(readPreflight(inventory([probe("shells", "found", [])])).failed).toEqual([
      { check: "Shells", reason: "no shell found" },
    ]);
    expect(readPreflight(inventory([probe("os", "found", [])])).failed).toEqual([
      { check: "Shells", reason: "no shell found" },
    ]);
  });

  it("says when tmux and Herdr were not checked, never that nothing is installed", () => {
    const skipped = readPreflight(
      inventory([probe("shells", "found", [BASH]), probe("runtimes", "unsupported", [], "no ps")]),
    );
    expect(skipped.runtimesUnchecked).toBe("no ps");
    expect(readPreflight(NO_RUNTIME).runtimesUnchecked).toBeUndefined();
    const reuse = runtimeOptions(skipped, true).find((o) => o.value === "reuse");
    expect(reuse?.detail).toBe("Not checked");
    expect(reuse?.unavailable).toBe("tmux and Herdr were not checked: no ps");
  });

  it("counts a check that never ran as failed, so an empty inventory is never clean", () => {
    expect(readPreflight(inventory([])).failed).toEqual([
      { check: "Preflight", reason: "no check ran" },
    ]);
  });
});

describe("runtimeOptions", () => {
  it("keeps plain SSH available until a live server can be verified", () => {
    const reason =
      "Could not verify the running tmux server. Retry preflight or continue without persistence.";
    const facts = readPreflight({
      ...CLEAN,
      probes: CLEAN.probes.map((p) => (p.group === "runtimes" ? { ...p, reason } : p)),
      tmuxControl: { enabled: false, needsUpdate: false, reason },
    });
    const options = runtimeOptions(facts, true);
    expect(firstRuntime(facts)).toBeUndefined();
    expect(options.find((o) => o.value === "reuse")?.unavailable).toBe(reason);
    expect(options.find((o) => o.value === "none")?.unavailable).toBeUndefined();
    expect(installedNow(facts, "tmux")).toBeUndefined();
    expect(runtimeSummary(facts, "none", undefined)).toBe("Plain SSH, no persistence");
  });

  it("offers the four choices, each saying what survives a lost connection", () => {
    const options = runtimeOptions(readPreflight(NO_RUNTIME), true);
    expect(options.map((o) => o.label)).toEqual([
      "Reuse installed",
      "Install tmux",
      "Install Herdr Core",
      "Continue without persistence",
    ]);
    for (const option of options) expect(option.survives).not.toBe("");
    expect(options.find((o) => o.value === "none")?.survives).toBe(
      "Sessions end when the connection drops.",
    );
  });

  it("disables Reuse with nothing installed, and an Install of what is installed", () => {
    const none = runtimeOptions(readPreflight(NO_RUNTIME), true);
    expect(none.find((o) => o.value === "reuse")?.unavailable).toBe("No tmux or Herdr Core found");
    expect(none.find((o) => o.value === "tmux")?.unavailable).toBeUndefined();
    const found = runtimeOptions(readPreflight(CLEAN), true);
    expect(found.find((o) => o.value === "reuse")?.unavailable).toBeUndefined();
    expect(found.find((o) => o.value === "tmux")?.unavailable).toBe("tmux 3.4 is installed");
    expect(found.find((o) => o.value === "herdr-core")?.unavailable).toBeUndefined();
  });

  it("keeps the installs visible but unavailable, with the reason, when this build cannot install", () => {
    const options = runtimeOptions(readPreflight(NO_RUNTIME), false);
    expect(options.find((o) => o.value === "tmux")?.unavailable).toBe(
      "Installs are not available in this build",
    );
  });
});

describe("first choices", () => {
  it("picks Reuse when a runtime is installed, and no runtime otherwise", () => {
    expect(firstRuntime(readPreflight(CLEAN))).toBe("reuse");
    expect(firstRuntime(readPreflight(NO_RUNTIME))).toBeUndefined();
  });

  it("starts from the host's chosen default shell, else its login shell", () => {
    expect(firstShell(readPreflight(CLEAN), null)).toBe("/bin/bash");
    expect(firstShell(readPreflight(CLEAN), "/usr/bin/zsh")).toBe("/usr/bin/zsh");
    // A default the check no longer finds is not offered.
    expect(firstShell(readPreflight(CLEAN), "/bin/fish")).toBe("/bin/bash");
  });

  it("saves the shell only when it differs from what new terminals start now", () => {
    expect(shellToSave(CLEAN, "/bin/bash")).toBeUndefined();
    expect(shellToSave(CLEAN, "/usr/bin/zsh")).toBe("/usr/bin/zsh");
    expect(shellToSave(inventory(CLEAN.probes, "/usr/bin/zsh"), "/usr/bin/zsh")).toBeUndefined();
  });
});

describe("installedNow", () => {
  it("confirms an install only when the re-check found the runtime", () => {
    expect(installedNow(readPreflight(CLEAN), "tmux")?.version).toBe("tmux 3.4");
    expect(installedNow(readPreflight(NO_RUNTIME), "tmux")).toBeUndefined();
    expect(installedNow(readPreflight(CLEAN), "herdr-core")).toBeUndefined();
    const herdr = inventory([probe("runtimes", "found", [fact("herdr-core", "herdr-core 0.9.2")])]);
    expect(installedNow(readPreflight(herdr), "herdr-core")?.name).toBe("herdr-core");
  });
});

describe("canBeReady", () => {
  const ready: EnvironmentState = {
    accepted: true,
    facts: readPreflight(CLEAN),
    runtime: "reuse",
    shell: "/bin/bash",
  };

  it("holds with an accepted key, a clean preflight, a choice and no failure", () => {
    expect(canBeReady(ready)).toBe(true);
    expect(canBeReady({ ...ready, runtime: "none" })).toBe(true);
  });

  it("never holds after a failed check, a failure, or without a key, a shell or a runtime", () => {
    expect(canBeReady({ ...ready, accepted: false })).toBe(false);
    expect(canBeReady({ ...ready, failure: "Install failed" })).toBe(false);
    expect(canBeReady({ ...ready, facts: readPreflight(inventory([])) })).toBe(false);
    const { facts: _f, ...noFacts } = ready;
    expect(canBeReady(noFacts)).toBe(false);
    const { shell: _s, ...noShell } = ready;
    expect(canBeReady(noShell)).toBe(false);
    const { runtime: _r, ...noRuntime } = ready;
    expect(canBeReady(noRuntime)).toBe(false);
  });

  it("holds after an install only once the re-check found it", () => {
    const facts = readPreflight(NO_RUNTIME);
    expect(canBeReady({ ...ready, facts, runtime: "tmux" })).toBe(false);
    expect(canBeReady({ ...ready, facts, runtime: "reuse" })).toBe(false);
    expect(canBeReady({ ...ready, runtime: "tmux", installed: TMUX })).toBe(true);
    // tmux installed now does not stand for Herdr Core.
    expect(canBeReady({ ...ready, facts, runtime: "herdr-core", installed: TMUX })).toBe(false);
  });
});

describe("Ready summary", () => {
  it("says plain SSH without persistence, the runtimes reused, or the install re-checked", () => {
    const facts = readPreflight(CLEAN);
    expect(runtimeSummary(facts, "none", undefined)).toBe("Plain SSH, no persistence");
    expect(runtimeSummary(facts, "reuse", undefined)).toBe("tmux 3.4");
    expect(runtimeSummary(facts, "tmux", TMUX)).toBe(
      "tmux 3.4, installed now and its version re-checked",
    );
  });

  it("lists the agents found, or says none", () => {
    expect(agentsSummary(readPreflight(NO_RUNTIME))).toBe("None found");
    // A check that did not run found nothing, and says so.
    const skipped = inventory([
      probe("shells", "found", [BASH]),
      probe("claude", "unsupported", [], "needs a newer glibc"),
    ]);
    expect(agentsSummary(readPreflight(skipped))).toBe("None found; not checked: Claude Code");
    expect(agentsSummary(readPreflight(CLEAN))).toBe(
      "Codex 1.0 (signed in); not checked: OpenCode",
    );
  });

  it("names the first project and the toast after the host, in its own case", () => {
    expect(homeProjectName("lab")).toBe("Home on lab");
    expect(addedMessage("lab", "/usr/bin/zsh")).toBe("Added lab. New terminals start zsh.");
  });
});

const project = (id: string, host: string | null, order: number): ProjectView => ({
  id,
  host,
  hostKnown: true,
  path: `/srv/${id}`,
  name: id,
  origin: { kind: "manual" },
  order,
  home: false,
});

describe("hostProject", () => {
  it("finds the host's first project, and none for a host without one", () => {
    const projects = [project("p1", null, 0), project("p3", "h1", 1), project("p2", "h1", 0)];
    expect(hostProject(projects, "h1")?.id).toBe("p2");
    expect(hostProject(projects, "h2")).toBeUndefined();
  });
});
