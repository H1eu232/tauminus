// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

// Add host, steps 3 to 5: Preflight, Choose environment and Ready (#129).

import "@/app/styles.css";

import { afterEach, describe, expect, it, vi } from "vitest";
import { page, userEvent } from "vitest/browser";
import { render } from "vitest-browser-react";

import { AppShell } from "@/app/shell.ts";
import { FAKE_PASSWORD, fakeSessionsOver } from "@/ipc/fake.ts";
import { FakeInstalls } from "@/ipc/fake-install.ts";
import { fakeHosts } from "@/ipc/fake-hosts.ts";
import { fakeLayout } from "@/ipc/fake-layout.ts";
import { fakeProjects } from "@/ipc/fake-projects.ts";
import { fakeSettings } from "@/ipc/fake-settings.ts";
import { fakeVault } from "@/ipc/fake-vault.ts";
import {
  type HostsClient,
  type InventoryView,
  type PreflightClient,
  SessionCommandError,
} from "@/ipc/index.ts";

import type { Fact, Probe } from "./add-host-environment.ts";
import { AddHostDialog } from "./AddHostDialog.tsx";

const shells: AppShell[] = [];
afterEach(() => {
  for (const made of shells.splice(0)) made.dispose();
});

/** The id the fake gives the first host saved. */
const HOST_ID = "id1";
const HOME = "/home/vinh";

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

const probe = (group: string, status: string, data: Fact[] = [], reason: string | null = null) =>
  ({ group, status, reason, checkedMs: 1, observedMs: 1, data }) satisfies Probe;

const CAP = { enabled: false, needsUpdate: false, reason: null };
const view = (probes: Probe[], defaultShell: string | null = null): InventoryView => ({
  probes,
  defaultShell,
  tmuxControl: CAP,
  herdrBackgroundSessions: CAP,
});

const BASH = fact("bash", "bash 5.2", { path: "/bin/bash", login: true });
const ZSH = fact("zsh", "zsh 5.9", { path: "/usr/bin/zsh" });
const TMUX = fact("tmux", "tmux 3.4");
const CODEX = fact("codex", "codex 1.0", { signedIn: "signedIn" });

const host = (runtimes: Fact[]) =>
  view([
    probe("os", "found", [fact("Linux", "6.12", { path: "x86_64" })]),
    probe("shells", "found", [BASH, ZSH]),
    probe("codex", "found", [CODEX]),
    probe("runtimes", runtimes.length > 0 ? "found" : "notFound", runtimes),
  ]);
const WITH_TMUX = host([TMUX]);
const OLD_TMUX = {
  ...host([fact("tmux", "3.1c")]),
  tmuxControl: {
    enabled: false,
    needsUpdate: true,
    reason: "tmux control mode requires tmux 3.2 or later",
  },
};
const BARE = host([]);
const FAILED = view([
  probe("shells", "found", [BASH]),
  probe("access", "failed", [], "sudo -n timed out"),
  probe("runtimes", "notFound"),
]);

/** Preflight that answers each run with the next view (the last one repeats). */
class ScriptedPreflight implements PreflightClient {
  readonly runs: (string | null)[] = [];
  readonly savedShells: string[] = [];
  /** Refuses this many default-shell saves before taking one. */
  failShellSaves = 0;
  #answers: (InventoryView | Error)[];
  #last: InventoryView = view([]);
  constructor(...answers: (InventoryView | Error)[]) {
    this.#answers = answers;
  }
  get(): Promise<InventoryView> {
    return Promise.resolve(this.#last);
  }
  run(hostId: string | null): Promise<InventoryView> {
    this.runs.push(hostId);
    const next = this.#answers.length > 1 ? this.#answers.shift() : this.#answers[0];
    if (next === undefined || next instanceof Error) {
      return Promise.reject(next ?? new Error("no answer"));
    }
    this.#last = next;
    return Promise.resolve(next);
  }
  setDefaultShell(_hostId: string | null, path: string): Promise<InventoryView> {
    if (this.failShellSaves > 0) {
      this.failShellSaves -= 1;
      return Promise.reject(
        new SessionCommandError({ code: "store_failed", message: "disk full" }),
      );
    }
    this.savedShells.push(path);
    this.#last = { ...this.#last, defaultShell: path };
    return Promise.resolve(this.#last);
  }
}

interface Setup {
  app: AppShell;
  toasts: string[];
  closed: string[];
}

async function setup(
  preflight: PreflightClient,
  options: {
    installs?: FakeInstalls;
    projectOnHost?: boolean;
    trustFirst?: boolean;
    defaultRuntime?: "plain" | "tmux";
  } = {},
): Promise<Setup> {
  const hosts = fakeHosts();
  // Every address signs in at once, unless the test walks the first-key flow.
  const client: HostsClient = options.trustFirst
    ? hosts
    : { ...hosts, test: () => Promise.resolve({ kind: "connected" }) };
  let ids: readonly string[] = [];
  const projects = fakeProjects({
    home: "/home/me",
    hosts: () => ids,
    homes: { [HOST_ID]: HOME },
    folders: [
      { host: null, path: "/home/me" },
      { host: HOST_ID, path: HOME },
      { host: HOST_ID, path: "/srv/app" },
    ],
  });
  const app = new AppShell({
    sessions: fakeSessionsOver(projects),
    defaultRuntime: () => options.defaultRuntime ?? "plain",
    projects,
    hosts: client,
    layout: fakeLayout(),
    vault: fakeVault(),
    settings: fakeSettings(),
    preflight,
    ...(options.installs && { installs: options.installs }),
    userAgent: "test",
    storage: localStorage,
    root: document.documentElement,
    clipboard: undefined,
  });
  shells.push(app);
  app.hosts.subscribe(() => {
    ids = app.hosts.getSnapshot().view.hosts.map((h) => h.id);
  });
  await app.hosts.load();
  await app.projects.load();
  if (options.projectOnHost) {
    await app.hosts.saveHost({ label: "lab", address: "lab.test", settings: {} });
    ids = [HOST_ID];
    await app.projects.add({ host: HOST_ID, path: "/srv/app", name: "app" });
  }
  const toasts: string[] = [];
  app.onToast((message) => toasts.push(message));
  return { app, toasts, closed: [] };
}

function open(made: Setup, saved?: boolean) {
  const existing = saved ? made.app.hosts.getSnapshot().view.hosts[0] : undefined;
  return render(
    <AddHostDialog
      shell={made.app}
      identities={[]}
      {...(existing && { host: existing })}
      onClose={() => made.closed.push("closed")}
    />,
  );
}

const button = (name: string) => page.getByRole("button", { name, exact: true });
const steps = () => page.getByRole("list", { name: "Add host steps" });
const current = (label: string) => steps().getByRole("listitem").filter({ hasText: label }).first();

/** Connects a new host named lab. */
async function connect(address = "vinh@lab.test") {
  await page.getByRole("textbox", { name: "Quick connect", exact: true }).fill(address);
  await button("Connect & check environment").click();
}

/** Opens the install dialog of tmux from Choose environment. */
async function startInstall(
  installs: FakeInstalls,
  preflight: ScriptedPreflight = new ScriptedPreflight(BARE),
) {
  const made = await setup(preflight, { installs });
  await open(made);
  await connect();
  await page.getByRole("radio", { name: /Install tmux/ }).click();
  await button("Install tmux").click();
  return page.getByRole("dialog", { name: /Install tmux on lab/ });
}

/** Closes the install dialog and checks the steps stayed on Choose environment. */
async function staysBeforeReady(dialog: ReturnType<typeof page.getByRole>) {
  await dialog
    .getByRole("button", { name: /^(Close|Done)$/ })
    .last()
    .click();
  await expect.element(current("Choose environment")).toHaveAttribute("aria-current", "step");
  expect(page.getByText("lab is ready.").elements()).toHaveLength(0);
}

describe("Add host steps 3 to 5", () => {
  it("runs preflight once the try signed in, then reaches Ready and opens a Home project", async () => {
    const preflight = new ScriptedPreflight(WITH_TMUX);
    const made = await setup(preflight);
    await open(made);
    await connect();
    await expect.element(current("Choose environment")).toHaveAttribute("aria-current", "step");
    expect(preflight.runs).toEqual([HOST_ID]);
    const results = page.getByRole("list", { name: "Preflight results" });
    await expect.element(results.getByText("Shells: bash, zsh (login: bash)")).toBeVisible();
    await expect.element(results.getByText("Runtimes: tmux 3.4")).toBeVisible();
    await expect.element(page.getByRole("radio", { name: /Reuse installed/ })).toBeChecked();
    await button("Continue").click();

    await expect.element(current("Ready")).toHaveAttribute("aria-current", "step");
    await expect.element(page.getByText("lab is ready.")).toBeVisible();
    await expect.element(page.getByText("vinh@lab.test:22")).toBeVisible();
    await expect.element(page.getByText("Codex 1.0 (signed in)")).toBeVisible();
    // The tmux server has its own default, so it also needs the chosen login shell.
    expect(preflight.savedShells).toEqual(["/bin/bash"]);

    await button("Open lab").click();
    await expect.poll(() => made.closed).toEqual(["closed"]);
    const projects = made.app.projects.getSnapshot().projects.filter((p) => p.host === HOST_ID);
    expect(projects.map((p) => [p.name, p.path, p.origin.kind])).toEqual([
      ["Home on lab", HOME, "manual"],
    ]);
    const tabs = made.app.workspace.getSnapshot().tabs;
    expect(tabs.some((t) => t.host === HOST_ID && t.project === projects[0]?.id)).toBe(true);
    expect(made.app.workspace.focusedSpec()).toMatchObject({
      kind: "runtime-new",
      hostId: HOST_ID,
      folder: HOME,
    });
    expect(made.toasts).toContain("Added lab. New terminals start bash.");
  });

  it("reaches Ready only after the user trusts the host's first key", async () => {
    const preflight = new ScriptedPreflight(WITH_TMUX);
    const made = await setup(preflight, { trustFirst: true });
    await open(made);
    await connect("vinh@prompt.test");
    await expect.element(button("Trust and continue")).toBeVisible();
    expect(preflight.runs).toEqual([]);
    await button("Trust and continue").click();
    await userEvent.keyboard(`${FAKE_PASSWORD}{Enter}`);
    await expect.element(current("Choose environment")).toHaveAttribute("aria-current", "step");
    expect(preflight.runs).toEqual([HOST_ID]);
  });

  it("stops at Preflight with its failed checks and Retry, then goes on once they pass", async () => {
    const preflight = new ScriptedPreflight(FAILED, WITH_TMUX);
    const made = await setup(preflight);
    await open(made);
    await connect();
    await expect.element(current("Preflight")).toHaveAttribute("aria-current", "step");
    await expect.element(page.getByRole("alert")).toHaveTextContent("1 preflight check failed");
    await expect
      .element(
        page
          .getByRole("list", { name: "Preflight results" })
          .getByText("Account: check failed, sudo -n timed out"),
      )
      .toBeVisible();
    expect(page.getByText("lab is ready.").elements()).toHaveLength(0);
    await button("Retry preflight").click();
    await expect.element(current("Choose environment")).toHaveAttribute("aria-current", "step");
    expect(preflight.runs).toEqual([HOST_ID, HOST_ID]);
  });

  it("stays on Preflight when it cannot run, and Back keeps every entry on Connection", async () => {
    const preflight = new ScriptedPreflight(
      new SessionCommandError({ code: "unavailable", message: "lab.test is not connected" }),
    );
    const made = await setup(preflight);
    await open(made);
    await connect();
    await expect
      .element(page.getByRole("alert"))
      .toHaveTextContent("Preflight could not run: lab.test is not connected");
    await button("Back").click();
    await expect
      .element(page.getByRole("textbox", { name: "Host name or IP", exact: true }))
      .toHaveValue("lab.test");
    await expect
      .element(page.getByRole("textbox", { name: "User name", exact: true }))
      .toHaveValue("vinh");
    // A second try writes to the host saved by the first, never a copy.
    await button("Connect & check environment").click();
    await expect.poll(() => preflight.runs).toEqual([HOST_ID, HOST_ID]);
    expect(made.app.hosts.getSnapshot().view.hosts.map((h) => h.id)).toEqual([HOST_ID]);
  });

  it("disables the Install of a runtime already installed, with the reason", async () => {
    const made = await setup(new ScriptedPreflight(WITH_TMUX), { installs: new FakeInstalls() });
    await open(made);
    await connect();
    const tmux = page.getByRole("radio", { name: /Install tmux/ });
    await expect.element(tmux).toHaveAttribute("aria-disabled", "true");
    await expect.element(page.getByText("tmux 3.4 is installed")).toBeInTheDocument();
    await expect
      .element(page.getByRole("radio", { name: /Install Herdr Core/ }))
      .not.toHaveAttribute("aria-disabled");
  });

  it("opens plain SSH when selected even with tmux as the host default", async () => {
    const made = await setup(new ScriptedPreflight(WITH_TMUX), { defaultRuntime: "tmux" });
    await open(made);
    await connect();
    const survives = page.getByTestId("runtime-survives");
    await expect
      .element(survives)
      .toHaveTextContent(
        "Sessions keep running on the host when the connection drops, and reattach once it is back.",
      );
    await page.getByRole("radio", { name: /Continue without persistence/ }).click();
    await expect.element(survives).toHaveTextContent("Sessions end when the connection drops.");
    await button("Continue").click();
    await expect.element(page.getByText("Plain SSH, no persistence")).toBeVisible();
    await button("Open lab").click();
    await expect.poll(() => made.closed).toEqual(["closed"]);
    expect(made.app.workspace.focusedSpec()).toMatchObject({
      kind: "host",
      hostId: HOST_ID,
      project: made.app.workspace.activeTab?.project,
    });
  });

  it("installs only from its button, re-checks, and says the version was re-checked", async () => {
    const installs = new FakeInstalls();
    const preflight = new ScriptedPreflight(BARE, WITH_TMUX);
    const made = await setup(preflight, { installs });
    await open(made);
    await connect();
    await expect.element(current("Choose environment")).toHaveAttribute("aria-current", "step");
    await page.getByRole("radio", { name: /Install tmux/ }).click();
    expect(installs.calls).toEqual([]);
    await button("Install tmux").click();
    // The install dialog shows the plan; nothing runs before its own Install.
    await expect.element(page.getByLabelText("Commands")).toBeVisible();
    expect(installs.calls.filter((c) => c.startsWith("run"))).toEqual([]);
    await page
      .getByRole("dialog", { name: /Install tmux on lab/ })
      .getByRole("button", {
        name: "Install tmux",
      })
      .click();
    await expect.poll(() => preflight.runs).toEqual([HOST_ID, HOST_ID]);
    await button("Done").click();
    await expect.element(current("Ready")).toHaveAttribute("aria-current", "step");
    await expect
      .element(page.getByText("tmux 3.4, installed now and its version re-checked"))
      .toBeVisible();
    await button("Open lab").click();
    await expect.poll(() => made.closed).toEqual(["closed"]);
    expect(made.app.workspace.focusedSpec()).toMatchObject({
      kind: "runtime-new",
      hostId: HOST_ID,
    });
  });

  it.each(["before", "after"] as const)(
    "keeps plain SSH when a hidden install ends %s Continue",
    async (when) => {
      const installs = new FakeInstalls();
      let release!: () => void;
      installs.script.hold = new Promise<void>((resolve) => {
        release = resolve;
      });
      const preflight = new ScriptedPreflight(BARE, WITH_TMUX);
      const made = await setup(preflight, { installs });
      await open(made);
      await connect();
      await page.getByRole("radio", { name: /Install tmux/ }).click();
      await button("Install tmux").click();
      const dialog = page.getByRole("dialog", { name: /Install tmux on lab/ });
      await dialog.getByRole("button", { name: "Install tmux" }).click();
      await dialog.getByRole("button", { name: "Hide" }).click();
      await page.getByRole("radio", { name: /Continue without persistence/ }).click();
      if (when === "after") await button("Continue").click();
      release();
      await expect.poll(async () => (await installs.status(HOST_ID)).phase).toBe("ended");
      expect(preflight.runs).toEqual([HOST_ID]);
      if (when === "before") await button("Continue").click();
      await expect.element(page.getByText("Plain SSH, no persistence")).toBeVisible();
      await button("Open lab").click();
      await expect.poll(() => made.closed).toEqual(["closed"]);
      expect(made.app.workspace.focusedSpec()).toMatchObject({ kind: "host", hostId: HOST_ID });
    },
  );

  it("offers an update for incompatible tmux and reuses it only after a compatible recheck", async () => {
    const installs = new FakeInstalls();
    const made = await setup(new ScriptedPreflight(OLD_TMUX, WITH_TMUX), { installs });
    await open(made);
    await connect();
    await expect
      .element(page.getByRole("radio", { name: /Reuse installed/ }))
      .toHaveAttribute("aria-disabled", "true");
    await expect.element(page.getByText(OLD_TMUX.tmuxControl.reason).first()).toBeInTheDocument();
    await page.getByRole("radio", { name: /Continue without persistence/ }).click();
    await button("Continue").click();
    await expect.element(page.getByText("Plain SSH, no persistence")).toBeVisible();
    await button("Back").click();
    await page.getByRole("radio", { name: /Update tmux/ }).click();
    await button("Update tmux").click();
    await page
      .getByRole("dialog", { name: /Update tmux on lab/ })
      .getByRole("button", { name: "Update now" })
      .click();
    await button("Done").click();
    expect(installs.calls).toContain("updatePlan id1 tmux");
    await button("Open lab").click();
    await expect.poll(() => made.closed).toEqual(["closed"]);
    expect(made.app.workspace.focusedSpec()).toMatchObject({
      kind: "runtime-new",
      hostId: HOST_ID,
    });
  });

  it.each(["retry", "plain"] as const)(
    "recovers from an unreadable server after successful install via %s",
    async (path) => {
      const reason =
        "Could not verify the running tmux server. Retry preflight or continue without persistence.";
      const unverified = {
        ...WITH_TMUX,
        probes: WITH_TMUX.probes.map((p) => (p.group === "runtimes" ? { ...p, reason } : p)),
        tmuxControl: { enabled: false, needsUpdate: false, reason },
      };
      const installs = new FakeInstalls();
      const verified = host([fact("tmux", "3.5a")]);
      const preflight = new ScriptedPreflight(BARE, unverified, verified);
      const dialog = await startInstall(installs, preflight);
      await dialog.getByRole("button", { name: "Install tmux" }).click();
      await button("Done").click();
      await expect.element(page.getByRole("alert")).toHaveTextContent(reason);
      await expect
        .element(page.getByRole("radio", { name: /Install tmux/ }))
        .toHaveAttribute("aria-disabled", "true");
      expect(button("Retry install").elements()).toHaveLength(0);
      if (path === "retry") {
        await button("Retry preflight").click();
      } else {
        await page.getByRole("radio", { name: /Continue without persistence/ }).click();
      }
      const selected = path === "retry" ? /Reuse installed/ : /Continue without persistence/;
      await expect.element(page.getByRole("radio", { name: selected })).toBeChecked();
      await button("Continue").click();
      await expect
        .element(
          page.getByText(
            path === "retry"
              ? "tmux 3.5a, installed now and its version re-checked"
              : "Plain SSH, no persistence",
            {
              exact: true,
            },
          ),
        )
        .toBeVisible();
      expect(installs.calls.filter((c) => c.startsWith("run "))).toHaveLength(1);
    },
  );

  it("never reaches Ready after a failed install", async () => {
    const installs = new FakeInstalls();
    installs.script = { end: { kind: "failed", message: "apt-get exited with 100", exit: 100 } };
    // A check now would find tmux (a partial install): only a successful one counts.
    const preflight = new ScriptedPreflight(BARE, WITH_TMUX);
    const dialog = await startInstall(installs, preflight);
    await dialog.getByRole("button", { name: "Install tmux" }).click();
    await expect
      .element(page.getByText("The install of tmux did not finish: apt-get exited with 100"))
      .toBeVisible();
    expect(preflight.runs).toEqual([HOST_ID]);
    await staysBeforeReady(dialog);
  });

  it("never reaches Ready when the account may not install", async () => {
    const installs = new FakeInstalls();
    const message = "deploy may not run sudo without a password";
    installs.script = { refusal: { id: "no-sudo", message, manual: null } };
    const preflight = new ScriptedPreflight(BARE);
    const dialog = await startInstall(installs, preflight);
    await expect.element(dialog.getByText(message)).toBeVisible();
    expect(installs.calls.filter((c) => c.startsWith("run"))).toEqual([]);
    expect(preflight.runs).toEqual([HOST_ID]);
    await staysBeforeReady(dialog);
  });

  it("shows and announces each of the five steps", async () => {
    const made = await setup(new ScriptedPreflight(WITH_TMUX));
    await open(made);
    await connect();
    await expect.element(steps().getByRole("listitem")).toHaveLength(5);
    const status = page.getByRole("status").filter({ hasText: /^Step \d of 5/ });
    await expect.element(status).toHaveTextContent("Step 4 of 5: Choose environment");
    await button("Continue").click();
    await expect.element(status).toHaveTextContent("Step 5 of 5: Ready");
  });

  it("saves the default shell chosen, and only that one", async () => {
    const preflight = new ScriptedPreflight(WITH_TMUX);
    const made = await setup(preflight);
    await open(made);
    await connect();
    await page.getByRole("button", { name: "Default shell" }).click();
    await page.getByRole("option", { name: /zsh/ }).click();
    await button("Continue").click();
    await expect.element(current("Ready")).toHaveAttribute("aria-current", "step");
    expect(preflight.savedShells).toEqual(["/usr/bin/zsh"]);
  });

  it("opens a terminal in the host's own project, adding none, when it has one", async () => {
    const made = await setup(new ScriptedPreflight(WITH_TMUX), { projectOnHost: true });
    await open(made, true);
    await button("Connect & check environment").click();
    await button("Continue").click();
    await button("Open lab").click();
    await expect.poll(() => made.closed).toEqual(["closed"]);
    const projects = made.app.projects.getSnapshot().projects.filter((p) => p.host === HOST_ID);
    expect(projects.map((p) => p.name)).toEqual(["app"]);
    const tabs = made.app.workspace.getSnapshot().tabs;
    expect(tabs.some((t) => t.host === HOST_ID && t.project === projects[0]?.id)).toBe(true);
  });

  it("says the host is saved when the dialog closes before Ready", async () => {
    const made = await setup(new ScriptedPreflight(WITH_TMUX));
    await open(made);
    await connect();
    await expect.element(current("Choose environment")).toHaveAttribute("aria-current", "step");
    await userEvent.keyboard("{Escape}");
    await expect.poll(() => made.closed).toEqual(["closed"]);
    expect(made.toasts).toEqual(["Saved lab. Check its environment from its settings to finish."]);
  });

  it("asks to install again once a new preflight no longer finds what was installed", async () => {
    const installs = new FakeInstalls();
    const preflight = new ScriptedPreflight(BARE, WITH_TMUX, BARE);
    const made = await setup(preflight, { installs });
    await open(made);
    await connect();
    await page.getByRole("radio", { name: /Install tmux/ }).click();
    await button("Install tmux").click();
    await page
      .getByRole("dialog", { name: /Install tmux on lab/ })
      .getByRole("button", { name: "Install tmux" })
      .click();
    await button("Done").click();
    await expect.element(current("Ready")).toHaveAttribute("aria-current", "step");
    await button("Back").click();
    await button("Back").click();
    await button("Retry preflight").click();
    await expect.element(current("Choose environment")).toHaveAttribute("aria-current", "step");
    await page.getByRole("radio", { name: /Install tmux/ }).click();
    // Nothing is installed now: the old install no longer stands for it.
    await expect.element(button("Install tmux")).toBeVisible();
    expect(button("Continue").elements()).toHaveLength(0);
  });

  it("keeps the selected shell and runtime while saving, and opens the confirmed choice", async () => {
    const preflight = new ScriptedPreflight(WITH_TMUX);
    let release!: () => void;
    const pending = new Promise<void>((resolve) => {
      release = resolve;
    });
    const write = preflight.setDefaultShell.bind(preflight);
    vi.spyOn(preflight, "setDefaultShell").mockImplementation(async (id, path) => {
      await pending;
      return write(id, path);
    });
    const made = await setup(preflight);
    await open(made);
    await connect();
    const shell = page.getByRole("button", { name: "Default shell" });
    await shell.click();
    await page.getByRole("option", { name: /zsh/ }).click();
    await button("Continue").click();
    await expect.element(shell).toHaveAttribute("aria-disabled", "true");
    await expect
      .element(page.getByRole("radio", { name: /Continue without persistence/ }))
      .toHaveAttribute("aria-disabled", "true");
    release();
    await expect.element(page.getByText("/usr/bin/zsh", { exact: true })).toBeVisible();
    await button("Open lab").click();
    await expect.poll(() => made.closed).toEqual(["closed"]);
    expect(made.toasts).toContain("Added lab. New terminals start zsh.");
    expect(made.app.workspace.focusedSpec()).toMatchObject({
      kind: "runtime-new",
      hostId: HOST_ID,
    });
  });

  it("reaches Ready once a default shell that failed to save is saved on retry", async () => {
    const preflight = new ScriptedPreflight(WITH_TMUX);
    preflight.failShellSaves = 1;
    const made = await setup(preflight);
    await open(made);
    await connect();
    await page.getByRole("button", { name: "Default shell" }).click();
    await page.getByRole("option", { name: /zsh/ }).click();
    await button("Continue").click();
    await expect
      .element(page.getByRole("alert"))
      .toHaveTextContent("The default shell was not saved: disk full");
    await button("Continue").click();
    await expect.element(page.getByText("lab is ready.")).toBeVisible();
    await expect.element(button("Open lab")).not.toHaveAttribute("aria-disabled");
    expect(preflight.savedShells).toEqual(["/usr/bin/zsh"]);
  });

  it("goes back to the preflight results and on again without probing the host", async () => {
    const preflight = new ScriptedPreflight(WITH_TMUX);
    const made = await setup(preflight);
    await open(made);
    await connect();
    await expect.element(current("Choose environment")).toHaveAttribute("aria-current", "step");
    await button("Back").click();
    await expect.element(current("Preflight")).toHaveAttribute("aria-current", "step");
    await expect.element(button("Continue")).toHaveFocus();
    await button("Continue").click();
    await expect.element(current("Choose environment")).toHaveAttribute("aria-current", "step");
    expect(preflight.runs).toEqual([HOST_ID]);
  });

  it("focuses the main action of each step as it shows", async () => {
    const made = await setup(new ScriptedPreflight(WITH_TMUX));
    await open(made);
    await connect();
    await expect.element(button("Continue")).toHaveFocus();
    await button("Continue").click();
    await expect.element(button("Open lab")).toHaveFocus();
  });

  it("says the host is saved, not unfinished, when the dialog closes on Ready", async () => {
    const made = await setup(new ScriptedPreflight(WITH_TMUX));
    await open(made);
    await connect();
    await button("Continue").click();
    await expect.element(current("Ready")).toHaveAttribute("aria-current", "step");
    await userEvent.keyboard("{Escape}");
    await expect.poll(() => made.closed).toEqual(["closed"]);
    expect(made.toasts).toEqual(["Saved lab. Its environment is checked."]);
  });

  it("reuses a runtime a retry finds installed, instead of offering its install again", async () => {
    const installs = new FakeInstalls();
    // The install succeeds, but its re-check cannot reach the host; a retry then finds tmux.
    const preflight = new ScriptedPreflight(BARE, new Error("connection lost"), WITH_TMUX);
    const dialog = await startInstall(installs, preflight);
    await dialog.getByRole("button", { name: "Install tmux" }).click();
    await expect.element(page.getByText("Preflight could not run: connection lost")).toBeVisible();
    await dialog.getByRole("button", { name: "Done" }).last().click();
    await button("Retry preflight").click();
    await expect.element(current("Choose environment")).toHaveAttribute("aria-current", "step");
    await expect.element(page.getByRole("radio", { name: /Reuse installed/ })).toBeChecked();
    await expect.element(button("Continue")).toBeVisible();
    expect(button("Install tmux").elements()).toHaveLength(0);
    await button("Continue").click();
    await expect
      .element(
        page.getByText("tmux 3.4, installed now and its version re-checked", { exact: true }),
      )
      .toBeVisible();
    await button("Back").click();
    await button("Back").click();
    await button("Back").click();
    await button("Connect & check environment").click();
    await button("Continue").click();
    await expect.element(page.getByText("tmux 3.4", { exact: true })).toBeVisible();
  });
});
