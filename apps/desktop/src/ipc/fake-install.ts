// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

// An in-memory install flow for tests and the `e2e` build. It keeps the backend's rules: one
// claim per plan, the typed name checked here against the name the host gives, one install per
// host, and a result that is success only when the script says the check found tmux.

import type {
  InstallClient,
  InstallEvent,
  InstallPlanView,
  InstallRuntime,
  InstallStatusView,
  PlanReply,
  RefusalView,
  RunReply,
} from "./runtime-install.ts";

/** What the backend shows for Herdr Core: the project's installer, as text, and its trust note. */
const HERDR_MANUAL = [
  "macOS and Linux, installs into ~/.local/bin:",
  "curl -fsSL https://releases.herdr.dev/core/install.sh | sh",
  "",
  "Windows: run the PowerShell installer that https://herdr.dev/core/ links.",
  "",
  'The installer checks the archive\'s SHA-256 against a manifest on the same host, and "a checksum is not an independently signed release manifest." Read the script before you run it.',
  "",
  "Already installed: hc update",
].join("\n");

/** What a scripted run does after its steps. */
export type FakeEnd =
  | { kind: "succeeded"; version: string }
  | { kind: "failed"; message: string; exit: number | null }
  | { kind: "interrupted"; message: string }
  /** The stop could not be confirmed: the run returns with the slot held. */
  | { kind: "held"; note: string };

export interface FakeInstallScript {
  /** Refuse the plan with this cause. */
  refusal?: RefusalView;
  /** The host name to type, when the guard is on. */
  confirmName?: string | null;
  commands?: readonly string[];
  sessions?: readonly string[];
  sessionsAtRisk?: boolean;
  /** Log lines sent while the run goes on. */
  log?: readonly string[];
  end?: FakeEnd;
  /** The run waits for this before it ends. */
  hold?: Promise<void>;
  /** What a look at a held slot finds: the installer is gone, or what the view says is why not. */
  held?: { gone: boolean; note: string };
}

const refusedRun = (id: string, message: string): RunReply => ({
  kind: "refused",
  refusal: { id, message, manual: null },
});

const IDLE: InstallStatusView = {
  phase: "idle",
  plan: null,
  step: null,
  outcome: null,
  ready: false,
  log: "",
  logCut: false,
  note: null,
  sinceMs: null,
  unknownSinceMs: null,
  interrupted: [],
};

export class FakeInstalls implements InstallClient {
  readonly #verified: ((host: string | null, version: string) => void) | undefined;
  constructor(verified?: (host: string | null, version: string) => void) {
    this.#verified = verified;
  }
  script: FakeInstallScript = {};
  /** Every call, in order, as `name host`. */
  readonly calls: string[] = [];
  /** Every typed name the run was given. */
  readonly typed: (string | null)[] = [];
  #slots = new Map<string | null, InstallStatusView>();
  #counter = 0;
  #cancelled = new Set<string | null>();
  #release = new Map<string | null, () => void>();

  #slot(host: string | null): InstallStatusView {
    return this.#slots.get(host) ?? IDLE;
  }

  plan(
    host: string | null,
    runtime: InstallRuntime,
    operation: "install" | "update" = "install",
  ): Promise<PlanReply> {
    this.calls.push(
      `${operation === "update" ? "updatePlan" : "plan"} ${host ?? "local"} ${runtime}`,
    );
    const refusal =
      this.script.refusal ??
      (runtime === "herdr-core"
        ? {
            id: "herdr-unsupported",
            message: "Herdr Core has no package-manager source to install from.",
            manual: HERDR_MANUAL,
          }
        : undefined);
    if (refusal) return Promise.resolve({ kind: "refused", refusal });
    if (this.#slot(host).phase === "running") {
      return Promise.resolve({
        kind: "refused",
        refusal: {
          id: "in-progress",
          message: "An install is already running on this host.",
          manual: null,
        },
      });
    }
    this.#counter += 1;
    const plan: InstallPlanView = {
      operation,
      sessions: [...(this.script.sessions ?? [])],
      sessionsAtRisk: this.script.sessionsAtRisk ?? false,
      id: `plan-${this.#counter}`,
      hostLabel: host ?? "This computer",
      runtime,
      account: "deploy (uid 1000)",
      permission: "Runs through sudo -n, which needs no password for this account.",
      changes:
        operation === "update"
          ? "Updates the existing tmux package with apt-get. The running server stays online."
          : "Refreshes the package index, then installs tmux and the dependencies apt-get resolves for it.",
      commands: [
        ...(this.script.commands ?? [
          "'sudo' '-n' 'true'",
          operation === "update"
            ? "'sudo' '-n' '/usr/bin/apt-get' 'install' '-y' '--only-upgrade' 'tmux=3.4'"
            : "'sudo' '-n' '/usr/bin/apt-get' 'install' '-y' 'tmux'",
        ]),
      ],
      confirmName: this.script.confirmName ?? null,
      expiresMs: 1_700_000_300_000,
    };
    this.#slots.set(host, { ...IDLE, phase: "offered", plan });
    return Promise.resolve({ kind: "offered", plan });
  }

  async run(
    host: string | null,
    planId: string,
    typedName: string | null,
    onEvent: (event: InstallEvent) => void,
  ): Promise<RunReply> {
    this.calls.push(`run ${host ?? "local"} ${planId}`);
    this.typed.push(typedName);
    const slot = this.#slot(host);
    if (slot.phase !== "offered" || slot.plan?.id !== planId) {
      return refusedRun("plan-gone", "This approval was already used or replaced.");
    }
    if (slot.plan.confirmName !== null && typedName?.trim() !== slot.plan.confirmName) {
      return refusedRun("name-mismatch", "The typed name does not match the host.");
    }
    const plan = slot.plan;
    this.#slots.set(host, {
      ...slot,
      phase: "running",
      step: { index: 1, total: plan.commands.length },
    });
    plan.commands.forEach((command, i) => {
      onEvent({ kind: "step", index: i + 1, total: plan.commands.length, command });
    });
    for (const line of this.script.log ?? []) onEvent({ kind: "log", line });
    if (this.script.hold) {
      await Promise.race([
        this.script.hold,
        new Promise<void>((resolve) => this.#release.set(host, resolve)),
      ]);
    }
    const end: FakeEnd = this.#cancelled.delete(host)
      ? {
          kind: "interrupted",
          message: "The install was cancelled. The host's state is unknown until the next check.",
        }
      : (this.script.end ?? { kind: "succeeded", version: "3.4" });
    if (end.kind === "held") {
      this.hold(host, end.note);
      return { kind: "ended", status: this.#slot(host) };
    }
    const ended: InstallStatusView = {
      phase: "ended",
      plan,
      step: this.#slot(host).step,
      outcome:
        end.kind === "succeeded"
          ? {
              kind: "succeeded",
              message: `tmux ${end.version} is installed and checked.`,
              retry: false,
              exit: null,
              version: end.version,
            }
          : {
              kind: end.kind,
              message: end.message,
              retry: true,
              exit: end.kind === "failed" ? end.exit : null,
              version: null,
            },
      ready: end.kind === "succeeded",
      log: [...(this.script.log ?? [])].join("\n"),
      logCut: false,
      note: null,
      sinceMs: null,
      unknownSinceMs: null,
      interrupted: [],
    };
    if (end.kind === "succeeded") {
      this.#verified?.(host, end.version);
      if (plan.operation === "update") {
        const line = `Verified tmux ${end.version}.`;
        onEvent({ kind: "log", line });
        ended.log = [ended.log, line].filter(Boolean).join("\n");
      }
    }
    this.#slots.set(host, ended);
    return { kind: "ended", status: ended };
  }

  status(host: string | null): Promise<InstallStatusView> {
    return Promise.resolve(this.#slot(host));
  }

  postpone(host: string | null, planId: string): Promise<void> {
    this.calls.push(`postpone ${host ?? "local"} ${planId}`);
    const slot = this.#slot(host);
    if (slot.phase === "offered" && slot.plan?.id === planId) this.#slots.delete(host);
    return Promise.resolve();
  }

  cancel(host: string | null): Promise<void> {
    this.calls.push(`cancel ${host ?? "local"}`);
    if (this.#slot(host).phase === "running") {
      this.#cancelled.add(host);
      this.#release.get(host)?.();
    } else if (this.#slot(host).phase === "offered") {
      this.#slots.delete(host);
    }
    return Promise.resolve();
  }

  /** Puts the host's slot in the held state, as a stop that could not be confirmed leaves it. */
  hold(host: string | null, note: string): void {
    this.#slots.set(host, { ...IDLE, phase: "held", note, sinceMs: 1_700_000_000_000 });
  }

  recheck(host: string | null): Promise<InstallStatusView> {
    this.calls.push(`recheck ${host ?? "local"}`);
    const slot = this.#slot(host);
    if (slot.phase !== "held") {
      return Promise.reject(new Error("No install is held on this host."));
    }
    const found = this.script.held ?? { gone: false, note: slot.note ?? "" };
    if (found.gone) {
      const ended: InstallStatusView = {
        ...IDLE,
        phase: "ended",
        outcome: {
          kind: "interrupted",
          message: "The install was interrupted. The host's state is unknown until the next check.",
          retry: true,
          exit: null,
          version: null,
        },
      };
      this.#slots.set(host, ended);
      return Promise.resolve(ended);
    }
    const still = { ...slot, note: found.note };
    this.#slots.set(host, still);
    return Promise.resolve(still);
  }

  dismiss(host: string | null): Promise<void> {
    this.calls.push(`dismiss ${host ?? "local"}`);
    if (this.#slot(host).phase === "ended") this.#slots.delete(host);
    return Promise.resolve();
  }
}

export const fakeInstalls = async (): Promise<InstallClient> => {
  const { fakeHostDependencies } = await import("./fake-host-dependencies.ts");
  return new FakeInstalls((host, version) => fakeHostDependencies.verified(host, version));
};
