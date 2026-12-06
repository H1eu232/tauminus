// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import "@/app/styles.css";

import { afterEach, describe, expect, it, vi } from "vitest";
import { page, userEvent } from "vitest/browser";
import { render } from "vitest-browser-react";

import { AppShell } from "@/app/shell.ts";
import { FAKE_FINGERPRINT, FAKE_PASSWORD, fakeSessionsOver } from "@/ipc/fake.ts";
import { FAKE_NEW_FINGERPRINT } from "@/ipc/fake-host-test.ts";
import { DEFAULT_LOGIN_METHODS, fakeHosts } from "@/ipc/fake-hosts.ts";
import { fakeLayout } from "@/ipc/fake-layout.ts";
import { fakeProjects } from "@/ipc/fake-projects.ts";
import { fakeSettings } from "@/ipc/fake-settings.ts";
import { fakeVault } from "@/ipc/fake-vault.ts";
import {
  type AnswerSpec,
  type HostInput,
  type HostView,
  type HostsClient,
  type IdentityView,
  type PromptKind,
  SessionCommandError,
  type SettingsClient,
} from "@/ipc/index.ts";

import { AddHostDialog } from "./AddHostDialog.tsx";

const shells: AppShell[] = [];
afterEach(() => {
  for (const made of shells.splice(0)) made.dispose();
});

const WORK: IdentityView = {
  id: "work",
  name: "Work key",
  user: null,
  hasPassword: false,
  hasKey: true,
  publicKey: "ssh-ed25519 AAAA",
  sync: false,
  references: {},
};

interface Setup {
  app: AppShell;
  settings: SettingsClient;
  /** Each host_test call's host, in order. */
  tried: HostInput[];
  toasts: string[];
  closed: string[];
}

async function setup(
  options: {
    saved?: HostInput;
    wrap?: (client: HostsClient) => HostsClient;
  } = {},
): Promise<Setup> {
  const hosts = fakeHosts();
  if (options.saved) await hosts.saveHost(options.saved);
  const tried: HostInput[] = [];
  const counted: HostsClient = {
    ...hosts,
    test: (host, limits, replace, ask) => {
      tried.push(host);
      return hosts.test(host, limits, replace, ask);
    },
  };
  const settings = fakeSettings();
  const projects = fakeProjects({ home: "/home/me", folders: [{ host: null, path: "/home/me" }] });
  const app = new AppShell({
    sessions: fakeSessionsOver(projects),
    projects,
    hosts: options.wrap ? options.wrap(counted) : counted,
    layout: fakeLayout(),
    vault: fakeVault(),
    settings,
    userAgent: "test",
    storage: localStorage,
    root: document.documentElement,
    clipboard: undefined,
  });
  shells.push(app);
  await app.hosts.load();
  const toasts: string[] = [];
  app.onToast((message) => toasts.push(message));
  return { app, settings, tried, toasts, closed: [] };
}

function open(
  made: Setup,
  options: {
    identities?: readonly IdentityView[];
    host?: HostView;
    verifyNow?: boolean;
    onVerified?: () => void;
  } = {},
) {
  return render(
    <AddHostDialog
      shell={made.app}
      identities={options.identities ?? []}
      {...(options.host && { host: options.host })}
      {...(options.verifyNow && { verifyNow: true })}
      {...(options.onVerified && { onVerified: options.onVerified })}
      onClose={() => made.closed.push("closed")}
    />,
  );
}

const field = (name: string) => page.getByRole("textbox", { name, exact: true });
const button = (name: string) => page.getByRole("button", { name, exact: true });
const connectButton = () => button("Connect & check environment");
const savedHosts = (made: Setup) => made.app.hosts.getSnapshot().view.hosts;

/** Fills the form through Quick connect. */
async function quick(text: string) {
  await field("Quick connect").fill(text);
}

/** A value for every field of Connection, Authentication and Advanced, none a default. */
const EVERY = {
  Port: "2200",
  "User name": "vinh",
  Name: "lab",
  "Key file": "~/.ssh/lab_key",
  "Jump host / proxy": "bastion",
  "Keepalive (s)": "30",
  "Connect timeout (s)": "20",
  "Other options": "ForwardAgent yes",
} as const;

/** Typed in Quick connect first: the fields typed after it change the form, not it. */
const QUICK = "ops@lab.internal:2222";

async function fillEvery(host: string) {
  await quick(QUICK);
  await field("Host name or IP").fill(host);
  await button("Advanced").click();
  for (const [name, value] of Object.entries(EVERY)) {
    // oxlint-disable-next-line no-await-in-loop -- one field after another, as a person types
    await field(name).fill(value);
  }
}

async function expectEvery(host: string) {
  await expect.element(field("Quick connect")).toHaveValue(QUICK);
  await expect.element(field("Host name or IP")).toHaveValue(host);
  for (const [name, value] of Object.entries(EVERY)) {
    // oxlint-disable-next-line no-await-in-loop -- each failure names its field
    await expect.element(field(name)).toHaveValue(value);
  }
  await expect
    .element(page.getByRole("button", { name: "Identity" }))
    .toHaveTextContent("Key file on this computer");
}

describe("Add host, Connection", () => {
  it("fills host, port, user and name from Quick connect, each still editable", async () => {
    const made = await setup();
    await open(made);
    await quick("vinh@[2001:db8::7]:2222");
    await expect.element(field("Host name or IP")).toHaveValue("2001:db8::7");
    await expect.element(field("Port")).toHaveValue("2222");
    await expect.element(field("User name")).toHaveValue("vinh");
    await expect.element(field("Name")).toHaveValue("2001:db8::7");
    await field("Name").fill("lab");
    await quick("vinh@[2001:db8::8]:2222");
    await expect.element(field("Host name or IP")).toHaveValue("2001:db8::8");
    await expect.element(field("Name")).toHaveValue("lab");
  });

  it("blocks an invalid Quick connect replacement before a previously valid host can be tried", async () => {
    const made = await setup();
    await open(made);
    await quick("alice@first.test");
    await quick("alice@other.test:");
    await userEvent.keyboard("{Enter}");
    await expect.element(field("Quick connect")).toHaveAttribute("aria-invalid", "true");
    expect(made.tried).toEqual([]);
    await expect.element(field("Host name or IP")).toHaveValue("first.test");
    await quick("alice@other.test:2022");
    await expect.element(field("Host name or IP")).toHaveValue("other.test");
  });

  it("shows a field's error after it is left or the form is sent, not while typing", async () => {
    const made = await setup();
    await open(made);
    await expect.element(field("Host name or IP")).not.toHaveAttribute("aria-invalid");
    await field("Port").fill("70000");
    await expect.element(page.getByText("Port must be 1 to 65535")).not.toBeInTheDocument();
    await field("User name").click();
    await expect.element(page.getByText("Port must be 1 to 65535")).toBeVisible();
    await expect.element(field("Host name or IP")).not.toHaveAttribute("aria-invalid");
    await connectButton().click();
    await expect.element(page.getByText("Enter a host name or IP address")).toBeVisible();
    await expect.element(field("Host name or IP")).toHaveAttribute("aria-invalid", "true");
    await expect.element(page.getByText("Enter the user name to log in as")).toBeVisible();
    expect(made.tried).toEqual([]);
  });

  it("stays on Connection with every entry kept when the host does not answer", async () => {
    const made = await setup();
    await open(made);
    await quick("vinh@offline.test");
    await connectButton().click();
    await expect.element(page.getByText("Host unreachable")).toBeVisible();
    await expect.element(page.getByText(/did not answer within 15 s/)).toBeVisible();
    await expect.element(page.getByText(/Your entries are kept/)).toBeVisible();
    await expect.element(field("Host name or IP")).toHaveValue("offline.test");
    await expect.element(field("User name")).toHaveValue("vinh");
    const steps = page.getByRole("list", { name: "Add host steps" });
    await expect
      .element(steps.getByRole("listitem").filter({ hasText: "Connection" }))
      .toHaveAttribute("aria-current", "step");
    await expect.element(button("Connect again")).toBeVisible();
    expect(savedHosts(made)).toEqual([]);
  });

  it.each([
    {
      when: "the host does not answer",
      host: "offline.test",
      after: async () => {
        await expect.element(page.getByText(/did not answer within 20 s/)).toBeVisible();
      },
    },
    {
      when: "the host refuses the key",
      host: "auth.test",
      after: async () => {
        await button("Trust and continue").click();
        await expect.element(page.getByText("Authentication failed")).toBeVisible();
      },
    },
    {
      when: "the user goes Back from Verify identity",
      host: "prompt.test",
      after: async () => {
        await button("Back").click();
      },
    },
  ])("keeps every entry, Advanced included, when $when", async ({ host, after }) => {
    const made = await setup();
    await open(made);
    await fillEvery(host);
    await connectButton().click();
    await after();
    await expectEvery(host);
    expect(savedHosts(made)).toEqual([]);
  });

  it("checks the host alone, on leaving it and on sending the form", async () => {
    const made = await setup();
    await open(made);
    await field("Host name or IP").fill("ops@db");
    await field("Port").click();
    await expect
      .element(page.getByText("Enter the user in User name, and only the host here"))
      .toBeVisible();
    await field("Host name or IP").fill("db:2222");
    await button("Save host").click();
    await expect
      .element(page.getByText("Enter the port in Port, and only the host here"))
      .toBeVisible();
    // An IPv6 address typed in brackets is saved without them.
    await field("Host name or IP").fill("[::1]");
    await field("User name").fill("vinh");
    await field("Name").fill("loop");
    await button("Save host").click();
    await expect.poll(() => savedHosts(made).map((h) => h.address)).toEqual(["::1"]);
  });

  it("opens Advanced when a field inside it is wrong, so the error shows", async () => {
    const made = await setup();
    await open(made);
    await quick("vinh@build.internal");
    await button("Advanced").click();
    await field("Connect timeout (s)").fill("500");
    await button("Advanced").click();
    await expect.element(field("Connect timeout (s)")).not.toBeInTheDocument();
    await connectButton().click();
    await expect.element(button("Advanced")).toHaveAttribute("aria-expanded", "true");
    await expect.element(page.getByText("Timeout must be 5 to 120 seconds")).toBeVisible();
    await expect.element(field("Connect timeout (s)")).toHaveAttribute("aria-invalid", "true");
    expect(made.tried).toEqual([]);
  });

  it("signs in as the vault identity's user, and refuses another in User name", async () => {
    const alice = { ...WORK, user: "alice" };
    const made = await setup();
    await open(made, { identities: [alice] });
    // The first vault key is chosen, and fills the empty User name.
    await expect.element(field("User name")).toHaveValue("alice");
    await expect.element(page.getByText("Work key signs in as alice")).toBeVisible();
    await quick("bob@prompt.test");
    await connectButton().click();
    await expect
      .element(
        page.getByText("Work key signs in as alice: enter alice, or choose another identity"),
      )
      .toBeVisible();
    expect(made.tried).toEqual([]);
    await field("User name").fill("alice");
    await connectButton().click();
    await expect.poll(() => made.tried.map((h) => h.settings?.user)).toEqual(["alice"]);
  });

  it("saves the Other options ssh honours, and refuses a command at its line", async () => {
    const made = await setup();
    await open(made);
    await quick("vinh@build.internal");
    await button("Advanced").click();
    await field("Other options").fill("ForwardAgent yes\nProxyCommand nc %h %p");
    await button("Save host").click();
    await expect
      .element(page.getByText("Line 2: Tauminus never runs a command from a host's options"))
      .toBeVisible();
    expect(savedHosts(made)).toEqual([]);
    await field("Other options").fill("ForwardAgent yes\nSetEnv LANG=C.UTF-8");
    await button("Save host").click();
    await expect.poll(() => savedHosts(made).length).toBe(1);
    expect(savedHosts(made)[0]?.settings).toMatchObject({
      forwardAgent: true,
      env: [{ name: "LANG", value: "C.UTF-8" }],
    });
  });

  it("keeps the form read-only while a try runs, so the host saved is the one tried", async () => {
    const opened: (() => void)[] = [];
    const gate = new Promise<void>((resolve) => opened.push(resolve));
    const sent: HostInput[] = [];
    const made = await setup({
      wrap: (client) => ({
        ...client,
        test: async (host) => {
          sent.push(host);
          await gate;
          return { kind: "connected" };
        },
      }),
    });
    await open(made);
    await quick("vinh@slow.test");
    await connectButton().click();
    await expect.poll(() => sent.length).toBe(1);
    for (const name of ["Quick connect", "Host name or IP", "Port", "User name", "Name"]) {
      // oxlint-disable-next-line no-await-in-loop -- each failure names its field
      await expect.element(field(name)).toHaveAttribute("readonly");
    }
    await expect
      .element(page.getByRole("button", { name: "Method" }))
      .toHaveAttribute("aria-disabled", "true");
    // Typing in a field changes nothing while the try runs.
    await field("Name").click();
    await userEvent.keyboard("renamed");
    await expect.element(field("Name")).toHaveValue("slow");
    for (const resolve of opened) resolve();
    await expect.poll(() => made.closed).toEqual(["closed"]);
    const [host] = savedHosts(made);
    expect(host).toMatchObject({ label: sent[0]?.label, address: sent[0]?.address });
    expect(host?.settings).toMatchObject(sent[0]?.settings ?? {});
  });

  it("keeps the form read-only while the save runs", async () => {
    const opened: (() => void)[] = [];
    const gate = new Promise<void>((resolve) => opened.push(resolve));
    const made = await setup({
      wrap: (client) => ({
        ...client,
        saveHost: async (host) => {
          await gate;
          return client.saveHost(host);
        },
      }),
    });
    await open(made);
    await quick("vinh@build.internal");
    await button("Save host").click();
    await expect.element(page.getByText("Saving build…")).toBeVisible();
    await expect.element(field("Name")).toHaveAttribute("readonly");
    await expect.element(field("User name")).toHaveAttribute("readonly");
    for (const resolve of opened) resolve();
    await expect.poll(() => made.closed).toEqual(["closed"]);
    expect(savedHosts(made).map((h) => h.label)).toEqual(["build"]);
  });

  it("refuses a User name other than the user of an identity the host inherits", async () => {
    const made = await setup({
      wrap: (client) => ({
        ...client,
        // The Connections settings give every host the identity Deploy.
        login: async (host) => ({
          user: host.settings?.user ?? "me",
          port: 22,
          methods: DEFAULT_LOGIN_METHODS,
          identity: { id: "deploy", inherited: true, name: "Deploy", user: "alice", locked: false },
        }),
      }),
    });
    await open(made);
    await quick("bob@prompt.test");
    await page.getByRole("button", { name: "Method" }).click();
    await page.getByRole("option", { name: "SSH agent" }).click();
    await expect
      .element(
        page.getByText("Deploy, which this host inherits, signs in as alice", { exact: true }),
      )
      .toBeVisible();
    await connectButton().click();
    await expect
      .element(
        page.getByText("Deploy, which this host inherits, signs in as alice: enter alice", {
          exact: true,
        }),
      )
      .toBeVisible();
    expect(made.tried).toEqual([]);
    await field("User name").fill("alice");
    await connectButton().click();
    await expect.poll(() => made.tried.map((h) => h.settings?.user)).toEqual(["alice"]);
  });

  it("reads who signs in again on submit, before a slow read in the background lands", async () => {
    const made = await setup({
      wrap: (client) => ({
        ...client,
        login: async (host) => {
          await new Promise((resolve) => setTimeout(resolve, 300));
          return {
            user: host.settings?.user ?? "me",
            port: 22,
            methods: DEFAULT_LOGIN_METHODS,
            identity: {
              id: "deploy",
              inherited: true,
              name: "Deploy",
              user: "alice",
              locked: false,
            },
          };
        },
      }),
    });
    await open(made);
    // A key file sets no identity: the inherited one applies. Sent at once.
    await quick("bob@prompt.test");
    await connectButton().click();
    await expect
      .element(
        page.getByText("Deploy, which this host inherits, signs in as alice: enter alice", {
          exact: true,
        }),
      )
      .toBeVisible();
    // Once the check on submit has read who signs in, nothing was tried.
    await expect.element(page.getByText("Checking who signs in…")).not.toBeInTheDocument();
    expect(made.tried).toEqual([]);
  });

  it("says when the identity is in the locked vault, whose user is not known yet", async () => {
    const made = await setup({
      saved: {
        label: "db",
        address: "db.test",
        tags: [],
        settings: { user: "bob", identity: "work" },
      },
      wrap: (client) => ({
        ...client,
        login: async () => ({
          user: "bob",
          port: 22,
          methods: DEFAULT_LOGIN_METHODS,
          identity: { id: "work", inherited: false, name: null, user: null, locked: true },
        }),
      }),
    });
    const [host] = savedHosts(made);
    if (!host) throw new Error("no host");
    await open(made, { host });
    await expect
      .element(
        page.getByText("work is in the locked vault: a user it names signs in instead", {
          exact: true,
        }),
      )
      .toBeVisible();
  });

  it("checks and saves a saved host left as shown exactly as it was, its inherited port too", async () => {
    const made = await setup({
      saved: {
        label: "edge",
        address: "edge.test",
        tags: [],
        settings: {
          identityFiles: ["~/.ssh/a", "~/.ssh/b"],
          identitiesOnly: true,
          methods: ["publicKey"],
        },
      },
      wrap: (client) => ({
        ...client,
        // Its group gives it port 2200, as the backend resolves it.
        login: async () => ({
          user: "me",
          port: 2200,
          methods: DEFAULT_LOGIN_METHODS,
          identity: null,
        }),
        test: async (host, limits, replace, ask) => {
          await client.test(host, limits, replace, ask).catch(() => undefined);
          return { kind: "connected" };
        },
      }),
    });
    const [host] = savedHosts(made);
    if (!host) throw new Error("no host");
    await open(made, { host });
    // The port it inherits stays empty, and says what it inherits.
    await expect.element(field("Port")).toHaveValue("");
    await expect.element(field("Port")).toHaveAttribute("placeholder", "2200");
    await connectButton().click();
    await expect.poll(() => made.closed).toEqual(["closed"]);
    // Both key files, the methods and the inherited port, in the try and the save.
    expect(made.tried.map((h) => h.settings)).toEqual([host.settings]);
    expect(savedHosts(made)[0]?.settings).toEqual(host.settings);
  });

  it("saves an untouched host as it was when the vault locks while it is checked", async () => {
    const ops: IdentityView = {
      ...WORK,
      id: "ops",
      name: "Ops password",
      hasKey: false,
      publicKey: null,
      hasPassword: true,
    };
    // A password-only vault identity, a key file of its own and methods it inherits.
    const settings = { user: "vinh", identity: "ops", identityFiles: ["~/.ssh/edge_key"] };
    const made = await setup({
      saved: { label: "edge", address: "edge.test", tags: [], settings },
      wrap: (client) => ({
        ...client,
        login: async () => ({
          user: "vinh",
          port: 22,
          methods: DEFAULT_LOGIN_METHODS,
          identity: { id: "ops", inherited: false, name: null, user: null, locked: true },
        }),
      }),
    });
    const [host] = savedHosts(made);
    if (!host) throw new Error("no host");
    const view = await open(made, { host, identities: [ops] });
    await expect
      .element(page.getByRole("button", { name: "Method" }))
      .toHaveTextContent("Password");
    // The vault locks: it lists nothing, and Ops password would read as a key.
    await view.rerender(
      <AddHostDialog
        shell={made.app}
        identities={[]}
        host={host}
        onClose={() => made.closed.push("closed")}
      />,
    );
    await expect
      .element(page.getByRole("button", { name: "Method" }))
      .toHaveTextContent("Password");
    await button("Save host").click();
    await expect.poll(() => made.closed).toEqual(["closed"]);
    expect(savedHosts(made)[0]?.settings).toEqual(host.settings);
  });

  it("checks a saved host that chooses no identity as it inherits, not as the first vault key", async () => {
    // The first vault key names alice; the host, as bob, chooses none.
    const alice = { ...WORK, user: "alice" };
    const made = await setup({
      saved: { label: "edge", address: "edge.test", tags: [], settings: { user: "bob" } },
      wrap: (client) => ({
        ...client,
        login: async () => ({
          user: "bob",
          port: 22,
          methods: DEFAULT_LOGIN_METHODS,
          identity: null,
        }),
        test: async (host, limits, replace, ask) => {
          await client.test(host, limits, replace, ask).catch(() => undefined);
          return { kind: "connected" };
        },
      }),
    });
    const [host] = savedHosts(made);
    if (!host) throw new Error("no host");
    await open(made, { host, identities: [alice] });
    await expect
      .element(page.getByRole("button", { name: "Identity" }))
      .toHaveTextContent("As its group or Connections set it");
    await expect.element(page.getByText(/signs in as alice/)).not.toBeInTheDocument();
    await connectButton().click();
    await expect.poll(() => made.closed).toEqual(["closed"]);
    expect(made.tried.map((h) => h.settings)).toEqual([host.settings]);
    expect(savedHosts(made)[0]?.settings).toEqual(host.settings);
  });

  it("an Agent retry tries the agent, after the inherited vault key it names first", async () => {
    const deploy: IdentityView = { ...WORK, id: "deploy", name: "Deploy" };
    const made = await setup({
      wrap: (client) => ({
        ...client,
        // Deploy comes from the Connections settings, unless the host sets one.
        login: async (host) => ({
          user: host.settings?.user ?? "me",
          port: 22,
          methods: DEFAULT_LOGIN_METHODS,
          identity: {
            id: host.settings?.identity ?? "deploy",
            inherited: !host.settings?.identity,
            name: null,
            user: null,
            locked: false,
          },
        }),
      }),
    });
    await open(made, { identities: [WORK, deploy] });
    await quick("vinh@auth.test");
    // A password, which an inherited key does not go before, and which
    // auth.test refuses.
    await page.getByRole("button", { name: "Method" }).click();
    await page.getByRole("option", { name: "Password" }).click();
    await connectButton().click();
    await button("Trust and continue").click();
    await expect.element(page.getByText("Authentication failed")).toBeVisible();
    expect(made.tried).toHaveLength(1);
    await button("SSH agent").click();
    // The order it signs in by is said, and nothing stops the try.
    await expect
      .element(
        page.getByText(
          "Deploy's vault key, which this host inherits, is tried first, then the SSH agent",
          { exact: true },
        ),
      )
      .toBeVisible();
    await connectButton().click();
    await button("Trust and continue").click();
    // auth.test lets the agent in: the try reaches it, and the host is saved.
    await expect.poll(() => savedHosts(made).map((h) => h.label)).toEqual(["auth"]);
    expect(made.tried).toHaveLength(2);
    expect(made.tried[1]?.settings?.methods).toEqual(["agent"]);
    expect(made.tried[1]?.settings?.identity ?? null).toBeNull();
  });

  it("never offers again the inherited vault key a saved host was refused with", async () => {
    const deploy: IdentityView = { ...WORK, id: "deploy", name: "Deploy" };
    const spare: IdentityView = { ...WORK, id: "spare", name: "Spare" };
    const made = await setup({
      saved: { label: "edge", address: "edge.test", tags: [], settings: { user: "vinh" } },
      wrap: (client) => ({
        ...client,
        // Deploy comes from the Connections settings, and the host refuses it.
        login: async () => ({
          user: "vinh",
          port: 22,
          methods: DEFAULT_LOGIN_METHODS,
          identity: { id: "deploy", inherited: true, name: null, user: null, locked: false },
        }),
        test: async () => {
          throw new SessionCommandError({
            code: "auth_failed",
            message: "Permission denied (publickey)",
          });
        },
      }),
    });
    const [host] = savedHosts(made);
    if (!host) throw new Error("no host");
    await open(made, { host, identities: [deploy, spare] });
    await connectButton().click();
    await expect.element(page.getByText("Authentication failed")).toBeVisible();
    await expect.element(button("Spare")).toBeVisible();
    await expect.element(button("SSH agent")).toBeVisible();
    await expect.element(button("Deploy")).not.toBeInTheDocument();
  });

  it("offers the inherited vault key after a refused password its group's methods allowed alone", async () => {
    const deploy: IdentityView = { ...WORK, id: "deploy", name: "Deploy" };
    const spare: IdentityView = { ...WORK, id: "spare", name: "Spare" };
    const tries: HostInput[] = [];
    const made = await setup({
      saved: { label: "edge", address: "edge.test", tags: [], settings: { user: "vinh" } },
      wrap: (client) => ({
        ...client,
        // Its group gives it Deploy and lets a password alone sign in, so
        // the try offers no key and the host refuses the password.
        login: async () => ({
          user: "vinh",
          port: 22,
          methods: ["password"],
          identity: { id: "deploy", inherited: true, name: null, user: null, locked: false },
        }),
        test: async (host) => {
          tries.push(host);
          throw new SessionCommandError({
            code: "auth_failed",
            message: "Permission denied (password)",
          });
        },
      }),
    });
    const [host] = savedHosts(made);
    if (!host) throw new Error("no host");
    await open(made, { host, identities: [deploy, spare] });
    await connectButton().click();
    await expect.element(page.getByText("Authentication failed")).toBeVisible();
    await expect.element(button("Spare")).toBeVisible();
    // Choosing it fills the form; connecting again offers its key, never offered before.
    await button("Deploy").click();
    await connectButton().click();
    await expect.poll(() => tries.length).toBe(2);
    expect(tries[1]?.settings).toMatchObject({ identity: "deploy" });
    expect(tries[1]?.settings?.methods).toContain("publicKey");
  });

  it("offers a vault identity's password after a refused key, and prepares that retry without connecting", async () => {
    const ops: IdentityView = {
      ...WORK,
      id: "ops",
      name: "Ops password",
      hasKey: false,
      publicKey: null,
      hasPassword: true,
    };
    const tries: HostInput[] = [];
    const made = await setup({
      wrap: (client) => ({
        ...client,
        // A host that refuses both, so each try shows what is offered next.
        test: async (host) => {
          tries.push(host);
          throw new SessionCommandError({
            code: "auth_failed",
            message: "Permission denied (publickey,password)",
          });
        },
      }),
    });
    await open(made, { identities: [WORK, ops] });
    await quick("vinh@edge.test");
    // Work key is chosen first and refused.
    await connectButton().click();
    await expect.element(page.getByText("Authentication failed")).toBeVisible();
    expect(tries[0]?.settings).toMatchObject({ identity: "work" });
    await expect.element(button("Work key")).not.toBeInTheDocument();
    // Its password may get in where the key did not, so it is offered.
    await button("Ops password").click();
    await expect
      .element(page.getByRole("button", { name: "Method" }))
      .toHaveTextContent("Password");
    await expect
      .element(page.getByRole("button", { name: "Identity" }))
      .toHaveTextContent("Ops password");
    await expect.element(page.getByText(/Ops password's password, from the vault/)).toBeVisible();
    await expect.element(page.getByText("Authentication failed")).not.toBeInTheDocument();
    // Nothing connects until the user does.
    expect(tries).toHaveLength(1);
    await connectButton().click();
    await expect.poll(() => tries.length).toBe(2);
    expect(tries[1]?.settings).toMatchObject({
      identity: "ops",
      identityFiles: null,
      methods: ["password", "keyboardInteractive"],
    });
    // Refused too, its password is not offered again; the key is, as another identity.
    await expect.element(page.getByText("Authentication failed")).toBeVisible();
    await expect.element(button("Ops password")).not.toBeInTheDocument();
    await expect.element(button("Work key")).toBeVisible();
  });

  it("names the Connections default whose vault password a Password try sends first", async () => {
    const deploy: IdentityView = {
      ...WORK,
      id: "deploy",
      name: "Deploy",
      hasKey: false,
      publicKey: null,
      hasPassword: true,
    };
    let inherited = true;
    const made = await setup({
      wrap: (client) => ({
        ...client,
        // The Connections settings give every host Deploy, whose password the server takes.
        login: async () => ({
          user: "vinh",
          port: 22,
          methods: DEFAULT_LOGIN_METHODS,
          identity: inherited
            ? { id: "deploy", inherited: true, name: "Deploy", user: null, locked: false }
            : null,
        }),
      }),
    });
    await open(made, { identities: [deploy] });
    await quick("vinh@edge.test");
    await page.getByRole("button", { name: "Method" }).click();
    await page.getByRole("option", { name: "Password", exact: true }).click();
    // No identity chosen is not a prompt: the inherited one's password goes first.
    await expect
      .element(page.getByRole("button", { name: "Identity" }))
      .toHaveTextContent("Deploy (inherited)");
    await expect
      .element(page.getByText(/^Deploy's password, from the vault: this host inherits Deploy/))
      .toBeVisible();
    await expect.element(page.getByText(/^Asked when you connect/)).not.toBeInTheDocument();
    // With nothing inherited, it is asked.
    inherited = false;
    await field("User name").fill("ops");
    await expect
      .element(page.getByRole("button", { name: "Identity" }))
      .toHaveTextContent("None: ask when connecting");
    await expect.element(page.getByText(/^Asked when you connect/)).toBeVisible();
  });

  it("says an empty identity may inherit until the backend read the form, and a try sends what it said", async () => {
    const deploy: IdentityView = {
      ...WORK,
      id: "deploy",
      name: "Deploy",
      hasKey: false,
      publicKey: null,
      hasPassword: true,
    };
    // Each read of who signs in waits for the test while the gate is shut.
    let gate = Promise.resolve();
    let release: (() => void) | undefined;
    const shut = () => {
      gate = new Promise<void>((resolve) => {
        release = resolve;
      });
    };
    let inherited = false;
    const answered: HostInput[] = [];
    const made = await setup({
      wrap: (client) => ({
        ...client,
        // The Connections settings give Deploy, once `inherited`, unless the host sets one.
        login: async (host) => {
          await gate;
          answered.push(host);
          const id = host.settings?.identity ?? (inherited ? "deploy" : undefined);
          return {
            user: "vinh",
            port: 22,
            methods: DEFAULT_LOGIN_METHODS,
            identity: id
              ? {
                  id,
                  inherited: !host.settings?.identity,
                  name: "Deploy",
                  user: null,
                  locked: false,
                }
              : null,
          };
        },
      }),
    });
    await open(made, { identities: [deploy] });
    await quick("vinh@offline.test");
    await page.getByRole("button", { name: "Method" }).click();
    await page.getByRole("option", { name: "Password", exact: true }).click();
    const choice = page.getByRole("button", { name: "Identity" });
    await expect.element(choice).toHaveTextContent("None: ask when connecting");

    // Deploy is inherited from now, and the form changes: until its read
    // lands, the empty choice is not said to ask.
    shut();
    inherited = true;
    await field("User name").fill("ops");
    await expect.element(choice).toHaveTextContent("Inherited identity, else ask when connecting");
    await expect
      .element(page.getByText(/^An identity this host inherits from its group/))
      .toBeVisible();
    await expect.element(page.getByText(/^Asked when you connect/)).not.toBeInTheDocument();

    // Connect before the read lands: the try inherits, as the choice said.
    await connectButton().click();
    release?.();
    await expect.poll(() => made.tried.length).toBe(1);
    expect(made.tried[0]?.settings?.identity ?? null).toBeNull();
    await expect.element(choice).toHaveTextContent("Deploy (inherited)");

    // With another identity chosen, what the empty one inherits is not read.
    await choice.click();
    await page.getByRole("option", { name: "Deploy", exact: true }).click();
    // Read for Deploy, which says nothing of what the empty choice inherits.
    await expect.poll(() => answered.at(-1)?.settings?.identity).toBe("deploy");
    await new Promise((resolve) => setTimeout(resolve, 50));
    await choice.click();
    await expect
      .element(page.getByRole("option", { name: "Inherited identity, else ask when connecting" }))
      .toBeVisible();
    await expect
      .element(page.getByRole("option", { name: "None: ask when connecting" }))
      .not.toBeInTheDocument();
  });

  it("sends the connect timeout Advanced sets with the try", async () => {
    const made = await setup();
    await open(made);
    await quick("vinh@offline.test");
    await button("Advanced").click();
    await field("Connect timeout (s)").fill("40");
    await connectButton().click();
    await expect.element(page.getByText(/did not answer within 40 s/)).toBeVisible();
  });

  it("says an inherited vault key may go before the agent until the retry's form is read", async () => {
    const deploy: IdentityView = { ...WORK, id: "deploy", name: "Deploy" };
    const ops: IdentityView = { ...WORK, id: "ops", name: "Ops", hasPassword: true, hasKey: false };
    let holding = false;
    const waiting: (() => void)[] = [];
    const made = await setup({
      wrap: (client) => ({
        ...client,
        // Deploy comes from the Connections settings, unless the host sets one.
        login: async (host) => {
          if (holding) await new Promise<void>((resolve) => waiting.push(resolve));
          return {
            user: host.settings?.user ?? "me",
            port: 22,
            methods: DEFAULT_LOGIN_METHODS,
            identity: {
              id: host.settings?.identity ?? "deploy",
              inherited: !host.settings?.identity,
              name: null,
              user: null,
              locked: false,
            },
          };
        },
      }),
    });
    await open(made, { identities: [WORK, deploy, ops] });
    await quick("vinh@auth.test");
    // Ops's password, chosen outright, which auth.test refuses.
    await page.getByRole("button", { name: "Method" }).click();
    await page.getByRole("option", { name: "Password" }).click();
    await page.getByRole("button", { name: "Identity" }).click();
    await page.getByRole("option", { name: "Ops" }).click();
    await connectButton().click();
    await button("Trust and continue").click();
    await expect.element(page.getByText("Authentication failed")).toBeVisible();
    // The agent form is not read yet: what it inherits is not known.
    holding = true;
    await button("SSH agent").click();
    await expect
      .element(
        page.getByText(
          "A vault key this host inherits from its group or the Connections settings, if it has one, is tried first, then the SSH agent",
          { exact: true },
        ),
      )
      .toBeVisible();
    await expect
      .element(page.getByText(/Uses keys loaded in the SSH agent/))
      .not.toBeInTheDocument();
    holding = false;
    for (const go of waiting.splice(0)) go();
    await expect
      .element(
        page.getByText(
          "Deploy's vault key, which this host inherits, is tried first, then the SSH agent",
          { exact: true },
        ),
      )
      .toBeVisible();
  });

  it("offers another identity or the agent after a refused key, and never switches by itself", async () => {
    const made = await setup();
    await open(made, { identities: [WORK] });
    await quick("vinh@auth.test");
    // Sign in with a key file, which auth.test refuses.
    await page.getByRole("button", { name: "Identity" }).click();
    await page.getByRole("option", { name: "Key file on this computer" }).click();
    await connectButton().click();
    await button("Trust and continue").click();
    await expect.element(page.getByText("Authentication failed")).toBeVisible();
    await expect.element(page.getByText("Try another identity:")).toBeVisible();
    await expect.element(field("Key file")).toHaveValue("~/.ssh/id_ed25519");
    expect(made.tried).toHaveLength(1);
    await button("SSH agent").click();
    // Picking one changes the form and waits for the user to connect again.
    await expect.element(page.getByText(/Uses keys loaded in the SSH agent/)).toBeVisible();
    await expect.element(page.getByText("Authentication failed")).not.toBeInTheDocument();
    expect(made.tried).toHaveLength(1);
    await connectButton().click();
    await button("Trust and continue").click();
    await expect.poll(() => savedHosts(made).map((h) => h.label)).toEqual(["auth"]);
    expect(savedHosts(made)[0]?.settings.methods).toEqual(["agent"]);
  });

  it("saves without connecting, with the limits Advanced set as the host's own", async () => {
    const made = await setup();
    await open(made);
    await quick("vinh@build.internal");
    await button("Advanced").click();
    await field("Keepalive (s)").fill("0");
    await field("Connect timeout (s)").fill("45");
    await button("Save host").click();
    await expect.poll(() => made.closed).toEqual(["closed"]);
    expect(made.tried).toEqual([]);
    const [host] = savedHosts(made);
    expect(host).toMatchObject({ label: "build", address: "build.internal" });
    expect(host?.settings).toMatchObject({ user: "vinh", port: 22 });
    const overrides = await made.settings.overrides();
    expect(overrides).toEqual([
      {
        host: host?.id,
        values: expect.arrayContaining([
          { id: "connections.timeout", value: 45 },
          { id: "connections.keepalive", value: 0 },
        ]),
      },
    ]);
    expect(made.toasts).toEqual(["Saved build. Connect to run preflight."]);
  });

  it("shows an imported ProxyCommand read-only, with no way to add one", async () => {
    const made = await setup({
      saved: {
        label: "edge",
        address: "edge.internal",
        tags: [],
        settings: { route: { kind: "proxyCommand", command: "cloudflared access ssh %h" } },
      },
    });
    const [host] = savedHosts(made);
    if (!host) throw new Error("no host");
    await open(made, { host });
    await expect.element(field("Proxy command")).toHaveValue("cloudflared access ssh %h");
    await expect.element(field("Proxy command")).toHaveAttribute("readonly");
    await expect.element(field("Jump host / proxy")).not.toBeInTheDocument();
  });
});

describe("Add host, Verify identity", () => {
  it("shows a first key to compare, then signs in and saves the host", async () => {
    const made = await setup();
    await open(made);
    await quick("vinh@prompt.test");
    await connectButton().click();
    const steps = page.getByRole("list", { name: "Add host steps" });
    await expect
      .element(steps.getByRole("listitem").filter({ hasText: "Verify identity" }))
      .toHaveAttribute("aria-current", "step");
    await expect.element(page.getByText(/First connection to/)).toBeVisible();
    await expect
      .element(page.getByTestId("host-key-fingerprint"))
      .toHaveTextContent(FAKE_FINGERPRINT);
    await expect.element(button("Trust and continue")).toHaveFocus();
    await button("Trust and continue").click();
    // The password the host asks for comes in the prompt, never in the host.
    await userEvent.keyboard(`${FAKE_PASSWORD}{Enter}`);
    await expect.poll(() => made.closed).toEqual(["closed"]);
    expect(savedHosts(made).map((h) => h.label)).toEqual(["prompt"]);
    expect(JSON.stringify(savedHosts(made))).not.toContain(FAKE_PASSWORD);
    expect(made.toasts).toEqual(["Saved prompt. Connect to run preflight."]);
  });

  it("goes back to Connection, with nothing saved, when the user does not trust the key", async () => {
    const made = await setup();
    await open(made);
    await quick("vinh@prompt.test");
    await connectButton().click();
    await button("Back").click();
    await expect.element(field("Host name or IP")).toHaveValue("prompt.test");
    await expect.element(page.getByRole("alert")).not.toBeInTheDocument();
    expect(savedHosts(made)).toEqual([]);
    expect(made.closed).toEqual([]);
  });

  it("shows the saved and presented keys of a changed key, with Cancel first", async () => {
    const made = await setup();
    await open(made);
    await quick("vinh@changed.test");
    await connectButton().click();
    await expect.element(page.getByText("Host key changed for changed.test")).toBeVisible();
    await expect
      .element(page.getByTestId("saved-host-key"))
      .toHaveTextContent(`ssh-ed25519 ${FAKE_FINGERPRINT}`);
    await expect
      .element(page.getByTestId("presented-host-key"))
      .toHaveTextContent(`ssh-ed25519 ${FAKE_NEW_FINGERPRINT}`);
    await expect.element(button("Cancel")).toHaveFocus();
    // Enter on the focused Cancel closes; nothing is replaced or saved.
    await userEvent.keyboard("{Enter}");
    await expect.poll(() => made.closed).toEqual(["closed"]);
    expect(made.tried).toHaveLength(1);
    expect(savedHosts(made)).toEqual([]);
  });

  it("replaces the changed key only on the danger button, for that key, then saves", async () => {
    const made = await setup();
    await open(made);
    await quick("vinh@changed.test");
    await connectButton().click();
    await button("Replace saved key and continue").click();
    await expect.poll(() => made.closed).toEqual(["closed"]);
    expect(made.tried).toHaveLength(2);
    expect(savedHosts(made).map((h) => h.label)).toEqual(["changed"]);
  });

  it("verifies a saved host's changed key as it opens from the review, and replaces it only when asked", async () => {
    const made = await setup({
      saved: { label: "changed", address: "changed.test", tags: [], settings: { user: "vinh" } },
    });
    const [host] = savedHosts(made);
    if (!host) throw new Error("no host");
    const onVerified = vi.fn<() => void>();
    await open(made, { host, verifyNow: true, onVerified });
    // No Connect click: the review asked to verify, so the try runs at once
    // and shows both keys to compare.
    await expect.element(page.getByText("Host key changed for changed.test")).toBeVisible();
    await expect
      .element(page.getByTestId("saved-host-key"))
      .toHaveTextContent(`ssh-ed25519 ${FAKE_FINGERPRINT}`);
    await expect
      .element(page.getByTestId("presented-host-key"))
      .toHaveTextContent(`ssh-ed25519 ${FAKE_NEW_FINGERPRINT}`);
    expect(made.tried).toHaveLength(1);
    await expect.element(button("Cancel")).toHaveFocus();
    expect(onVerified).not.toHaveBeenCalled();
    await button("Replace saved key and continue").click();
    await expect.poll(() => made.closed).toEqual(["closed"]);
    expect(made.tried).toHaveLength(2);
    // Accepted and connected: the caller reconnects the host's link.
    expect(onVerified).toHaveBeenCalledOnce();
  });

  it("says nothing was verified when the changed key is not accepted", async () => {
    const made = await setup({
      saved: { label: "changed", address: "changed.test", tags: [], settings: { user: "vinh" } },
    });
    const [host] = savedHosts(made);
    if (!host) throw new Error("no host");
    const onVerified = vi.fn<() => void>();
    await open(made, { host, verifyNow: true, onVerified });
    await expect.element(page.getByText("Host key changed for changed.test")).toBeVisible();
    await button("Cancel").click();
    await expect.poll(() => made.closed).toEqual(["closed"]);
    expect(made.tried).toHaveLength(1);
    expect(onVerified).not.toHaveBeenCalled();
  });

  it("never replaces a key saved outside Tauminus, and says how to remove it", async () => {
    const made = await setup();
    await open(made);
    await quick("vinh@changed-ssh.test");
    await connectButton().click();
    const replace = button("Replace saved key and continue");
    await expect.element(replace).toHaveAttribute("aria-disabled", "true");
    await expect.element(replace).toHaveAccessibleDescription(/never edits/);
    // The file and line that hold the key, and a command for that file alone.
    await expect.element(page.getByText(/remove line 3 there/)).toBeVisible();
    await expect
      .element(page.getByTestId("remove-key-command"))
      .toHaveTextContent("ssh-keygen -R changed-ssh.test -f ~/.ssh/known_hosts");
    await replace.click({ force: true });
    expect(made.tried).toHaveLength(1);
    await button("Back").click();
    await expect.element(field("Host name or IP")).toHaveValue("changed-ssh.test");
  });

  it("leaves a key line other hosts share to the user, with no command that would drop them", async () => {
    const made = await setup();
    await open(made);
    await quick("vinh@changed-shared.test");
    await connectButton().click();
    const replace = button("Replace saved key and continue");
    await expect.element(replace).toHaveAttribute("aria-disabled", "true");
    await expect.element(replace).toHaveAccessibleDescription(/pins other hosts too/);
    await expect
      .element(page.getByText(/pins changed-shared.test on a line that names other hosts too/))
      .toBeVisible();
    await expect
      .element(page.getByText(/from line 3, and take out only changed-shared.test/))
      .toBeVisible();
    await expect.element(page.getByTestId("remove-key-command")).not.toBeInTheDocument();
  });

  const SECRET: AnswerSpec = { kind: "secret", value: "typed" };
  const QUESTIONS: { prompt: PromptKind; title: string; label: string; answer: AnswerSpec }[] = [
    {
      prompt: { kind: "password", endpoint: "vinh@slow.test" },
      title: "Password for vinh@slow.test",
      label: "Password",
      answer: SECRET,
    },
    {
      prompt: { kind: "passphrase", keyPath: "~/.ssh/id_ed25519" },
      title: "Passphrase for key",
      label: "Passphrase",
      answer: SECRET,
    },
    {
      prompt: { kind: "securityKeyPin", keyPath: "~/.ssh/id_ed25519_sk" },
      title: "PIN for the security key",
      label: "PIN",
      answer: SECRET,
    },
    {
      prompt: {
        kind: "keyboardInteractive",
        endpoint: "vinh@slow.test",
        name: "Two-factor",
        instructions: "",
        fields: [{ text: "Code:", echo: true }],
      },
      title: "Two-factor",
      label: "Code:",
      answer: { kind: "responses", values: ["typed"] },
    },
  ];

  it.each(QUESTIONS)(
    "asks a $prompt.kind question in the prompt dialog and gives the try its answer",
    async ({ prompt, title, label, answer }) => {
      const answers: AnswerSpec[] = [];
      const made = await setup({
        wrap: (client) => ({
          ...client,
          test: async (_host, _limits, _replace, ask) => {
            answers.push(await ask(prompt));
            return { kind: "connected" };
          },
        }),
      });
      await open(made);
      await quick("vinh@slow.test");
      await connectButton().click();
      const asked = page.getByRole("dialog", { name: title });
      await asked.getByLabelText(label, { exact: true }).fill("typed");
      await userEvent.keyboard("{Enter}");
      await expect.poll(() => made.closed).toEqual(["closed"]);
      expect(answers).toEqual([answer]);
      expect(savedHosts(made).map((h) => h.label)).toEqual(["slow"]);
    },
  );

  it("shows a security key touch until the key answers, then goes on", async () => {
    const touched = new AbortController();
    const made = await setup({
      wrap: (client) => ({
        ...client,
        test: async (_host, _limits, _replace, ask) => {
          await ask({ kind: "securityKeyTouch", keyPath: "~/.ssh/id_ed25519_sk" }, touched.signal);
          return { kind: "connected" };
        },
      }),
    });
    await open(made);
    await quick("vinh@slow.test");
    await connectButton().click();
    await expect.element(page.getByText("Touch your security key")).toBeVisible();
    touched.abort();
    await expect.poll(() => made.closed).toEqual(["closed"]);
    expect(savedHosts(made).map((h) => h.label)).toEqual(["slow"]);
  });

  it("answers an open question with cancel when the dialog closes", async () => {
    const answers: AnswerSpec[] = [];
    const made = await setup({
      wrap: (client) => ({
        ...client,
        test: async (_host, _limits, _replace, ask) => {
          answers.push(await ask({ kind: "password", endpoint: "vinh@slow.test" }));
          return { kind: "connected" };
        },
      }),
    });
    const screen = await open(made);
    await quick("vinh@slow.test");
    await connectButton().click();
    await expect.element(page.getByText("Password for vinh@slow.test")).toBeVisible();
    await screen.unmount();
    await expect.poll(() => answers).toEqual([{ kind: "cancel" }]);
    expect(savedHosts(made)).toEqual([]);
  });
});

/**
 * A login read that, once held, waits until released: the check on submit
 * still reading who signs in.
 */
function heldLogin() {
  let holding = false;
  const waiting: (() => void)[] = [];
  let done = 0;
  return {
    hold: () => {
      holding = true;
    },
    release: () => {
      holding = false;
      for (const go of waiting.splice(0)) go();
    },
    done: () => done,
    wrap: (client: HostsClient): HostsClient => ({
      ...client,
      login: async (host) => {
        if (holding) await new Promise<void>((resolve) => waiting.push(resolve));
        try {
          return await client.login(host);
        } finally {
          done += 1;
        }
      },
    }),
  };
}

/** Lets what follows a released read run: a try it starts is recorded at once. */
const settle = () => new Promise((resolve) => setTimeout(resolve, 200));

describe("Add host, closed while it reads who signs in", () => {
  it("starts no try once the dialog is discarded", async () => {
    const held = heldLogin();
    const made = await setup({ wrap: held.wrap });
    await open(made);
    await quick("vinh@prompt.test");
    held.hold();
    await connectButton().click();
    await expect.element(page.getByText("Checking who signs in…")).toBeInTheDocument();
    await userEvent.keyboard("{Escape}");
    await button("Discard").click();
    await expect.poll(() => made.closed).toEqual(["closed"]);
    const before = held.done();
    held.release();
    await expect.poll(() => held.done()).toBeGreaterThan(before);
    await settle();
    expect(made.tried).toEqual([]);
    expect(savedHosts(made)).toEqual([]);
  });

  it("saves nothing once the dialog is discarded during Save host", async () => {
    const held = heldLogin();
    const made = await setup({ wrap: held.wrap });
    await open(made);
    await quick("vinh@prompt.test");
    held.hold();
    await button("Save host").click();
    await expect.element(page.getByText("Checking who signs in…")).toBeInTheDocument();
    await userEvent.keyboard("{Escape}");
    await button("Discard").click();
    await expect.poll(() => made.closed).toEqual(["closed"]);
    const before = held.done();
    held.release();
    await expect.poll(() => held.done()).toBeGreaterThan(before);
    await settle();
    expect(savedHosts(made)).toEqual([]);
    expect(made.toasts).toEqual([]);
  });

  it("tries no replacement key once Cancel is pressed on a changed key", async () => {
    const held = heldLogin();
    const made = await setup({ wrap: held.wrap });
    await open(made);
    await quick("vinh@changed.test");
    await connectButton().click();
    await expect.element(button("Replace saved key and continue")).toBeVisible();
    held.hold();
    await button("Replace saved key and continue").click();
    await button("Cancel").click();
    await expect.poll(() => made.closed).toEqual(["closed"]);
    const before = held.done();
    held.release();
    await expect.poll(() => held.done()).toBeGreaterThan(before);
    await settle();
    // Only the first try, which found the changed key.
    expect(made.tried).toHaveLength(1);
    expect(savedHosts(made)).toEqual([]);
  });

  it("closes by no means while a replacement it sent runs, as that try may write the key", async () => {
    const opened: (() => void)[] = [];
    const made = await setup({
      wrap: (client) => ({
        ...client,
        test: async (host, limits, replace, ask) => {
          if (replace) await new Promise<void>((resolve) => opened.push(resolve));
          return client.test(host, limits, replace, ask);
        },
      }),
    });
    await open(made);
    await quick("vinh@changed.test");
    await connectButton().click();
    await button("Replace saved key and continue").click();
    // The replacement is sent: it may write the key from now on.
    await expect.poll(() => opened.length).toBe(1);
    const cancel = button("Cancel");
    await expect.element(cancel).toHaveAttribute("aria-disabled", "true");
    await expect.element(cancel).toHaveAccessibleDescription("Replacing the saved key");
    // A click on it, which Playwright would wait out, does nothing.
    cancel.element().dispatchEvent(new MouseEvent("click", { bubbles: true }));
    await userEvent.keyboard("{Escape}");
    await page.getByRole("dialog").getByRole("button", { name: "Close", exact: true }).click();
    await settle();
    expect(made.closed).toEqual([]);
    await expect
      .element(button("Replace saved key and continue"))
      .toHaveAttribute("aria-busy", "true");
    for (const go of opened) go();
    // The replacement ends and saves the host it tried; the dialog closes then.
    await expect.poll(() => savedHosts(made).map((h) => h.label)).toEqual(["changed"]);
    expect(made.closed).toEqual(["closed"]);
  });

  it("closes by no means once a replacement is sent, though a Discard question was opened before", async () => {
    const held = heldLogin();
    const opened: (() => void)[] = [];
    const made = await setup({
      wrap: (client) =>
        held.wrap({
          ...client,
          test: async (host, limits, replace, ask) => {
            if (replace) await new Promise<void>((resolve) => opened.push(resolve));
            return client.test(host, limits, replace, ask);
          },
        }),
    });
    await open(made);
    await quick("vinh@changed.test");
    await connectButton().click();
    await expect.element(button("Replace saved key and continue")).toBeVisible();
    held.hold();
    await button("Replace saved key and continue").click();
    await expect
      .element(button("Replace saved key and continue"))
      .toHaveAttribute("aria-busy", "true");
    // Before the replacement is sent, the dialog may still be discarded.
    await userEvent.keyboard("{Escape}");
    await expect.element(button("Discard")).toBeVisible();
    held.release();
    await expect.poll(() => opened.length).toBe(1);
    await button("Discard").click();
    await settle();
    expect(made.closed).toEqual([]);
    for (const go of opened) go();
    await expect.poll(() => savedHosts(made).map((h) => h.label)).toEqual(["changed"]);
    expect(made.closed).toEqual(["closed"]);
  });

  it("keeps a changed key on screen until its replacement ends, so none goes on behind Connection", async () => {
    const held = heldLogin();
    const made = await setup({ wrap: held.wrap });
    await open(made);
    await quick("vinh@changed.test");
    await connectButton().click();
    await expect.element(button("Replace saved key and continue")).toBeVisible();
    held.hold();
    await button("Replace saved key and continue").click();
    await expect.element(button("Back")).toHaveAttribute("aria-disabled", "true");
    // A click on it, which Playwright would wait out, does nothing.
    button("Back")
      .element()
      .dispatchEvent(new MouseEvent("click", { bubbles: true }));
    // Still the changed key, its replacement under way, not Connection.
    await expect
      .element(button("Replace saved key and continue"))
      .toHaveAttribute("aria-busy", "true");
    await expect.element(connectButton()).not.toBeInTheDocument();
    held.release();
    // The replacement the user chose ends, then saves the host it tried.
    await expect.poll(() => savedHosts(made).map((h) => h.label)).toEqual(["changed"]);
    expect(made.tried).toHaveLength(2);
    expect(made.tried[1]?.address).toBe("changed.test");
  });
});
