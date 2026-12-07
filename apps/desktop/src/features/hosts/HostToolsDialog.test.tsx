// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import "@/app/styles.css";

import { afterEach, describe, expect, it } from "vitest";
import { type Locator, page, userEvent } from "vitest/browser";
import { render } from "vitest-browser-react";

import { AppShell } from "@/app/shell.ts";
import { fakeSessionsOver } from "@/ipc/fake.ts";
import { fakeHosts } from "@/ipc/fake-hosts.ts";
import { fakeLayout } from "@/ipc/fake-layout.ts";
import { fakeProjects } from "@/ipc/fake-projects.ts";
import { fakeSnippets } from "@/ipc/fake-snippets.ts";
import { fakeTriggers } from "@/ipc/fake-triggers.ts";
import { fakeVault } from "@/ipc/fake-vault.ts";
import type {
  ForwardSpec,
  HostsClient,
  SessionEvents,
  SnippetView,
  TriggerSetView,
} from "@/ipc/index.ts";

import { GROUP_CHANGING } from "./HostEditForm.tsx";
import { inheritedConnection } from "./host-edit.ts";
import { HostToolsDialog } from "./HostToolsDialog.tsx";

const shells: AppShell[] = [];
afterEach(() => {
  for (const made of shells.splice(0)) made.dispose();
});

const snippet = (id: string): SnippetView => ({
  id,
  name: id,
  folder: null,
  body: "true",
  variables: [],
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

/** A promise the test settles with `release`. */
function held() {
  const settle: { resolve?: () => void } = {};
  const promise = new Promise<void>((resolve) => {
    settle.resolve = resolve;
  });
  return { promise, release: () => settle.resolve?.() };
}

/** A highlight set with no rules. */
const highlightSet = (id: string, name: string): TriggerSetView => ({
  id,
  name,
  rules: [],
  rank: null,
});

/** The highlight sets the form lists as the groups'. */
const inheritedSets = (screen: Locator) =>
  screen
    .getByRole("list", { name: "Then from the groups" })
    .getByRole("listitem")
    .elements()
    .map((item) => item.textContent);

/** Where Host tools opens: a host's edit form, or a group's form by name (`null` for a new one). */
type At = { host: string } | { group: string | null };

/**
 * Host tools over `client`, opened at `at`. `snippets` is a loaded library;
 * without one the form neither shows nor saves startup snippets. `sets` are
 * loaded highlight sets; without them the form leaves highlight sets out.
 */
async function open(
  client: HostsClient,
  at: At,
  snippets?: readonly SnippetView[],
  sets?: readonly TriggerSetView[],
  track?: (spec: string, events: SessionEvents) => void,
) {
  const projects = fakeProjects({ home: "/home/me", folders: [{ host: null, path: "/home/me" }] });
  const sessions = fakeSessionsOver(projects);
  const app = new AppShell({
    sessions: {
      ...sessions,
      open: (spec, size, events) => {
        track?.(spec.kind, events);
        return sessions.open(spec, size, events);
      },
    },
    projects,
    hosts: client,
    layout: fakeLayout(),
    vault: fakeVault(),
    ...(snippets && {
      snippets: { ...fakeSnippets(() => []), list: () => Promise.resolve([...snippets]) },
    }),
    ...(sets && {
      triggers: { ...fakeTriggers(() => []), list: () => Promise.resolve([...sets]) },
    }),
    userAgent: "test",
    storage: localStorage,
    root: document.documentElement,
    clipboard: undefined,
  });
  shells.push(app);
  await app.hosts.load();
  if (snippets) await app.snippets?.load();
  if (sets) await app.triggers?.load();
  const { view } = app.hosts.getSnapshot();
  const host =
    "host" in at ? (view.hosts.find((item) => item.label === at.host)?.id ?? null) : null;
  const group =
    "group" in at
      ? at.group === null
        ? null
        : (view.groups.find((item) => item.name === at.group)?.id ?? "missing")
      : undefined;
  const rendered = await render(
    <HostToolsDialog
      shell={app}
      initialHost={host}
      initialEdit={"host" in at}
      initialGroup={group}
      onClose={() => {}}
    />,
  );
  const screen = page.getByRole("dialog", { name: "Host tools" });
  return {
    app,
    rendered,
    screen,
    hosts: () => app.hosts.getSnapshot().view.hosts,
    groups: () => app.hosts.getSnapshot().view.groups,
    /** Whether the form saved, or was left, and Host tools shows its sections again. */
    left: () => screen.getByRole("button", { name: "Add host" }).query() !== null,
  };
}

/**
 * `field` is marked invalid, has focus and is described by an alert that
 * reads `message`, inside the field's label.
 */
async function expectFieldError(field: Locator, message: string) {
  await expect.element(field).toHaveAttribute("aria-invalid", "true");
  await expect.element(field).toHaveFocus();
  const id = field.element().getAttribute("aria-describedby") ?? "";
  const alert = document.getElementById(id);
  expect(alert?.getAttribute("role")).toBe("alert");
  expect(alert?.textContent).toBe(message);
  expect(alert?.closest("label")?.contains(field.element())).toBe(true);
}

/** One field a save refuses: its label, what is typed, and the message. */
interface FieldCase {
  readonly field: RegExp;
  readonly value: string;
  readonly message: string;
  /** The `<details>` section that holds the field, closed again before Save. */
  readonly section?: string;
}

/** 30 variables, `V0` to `V29`, as a group sets them. */
const groupEnv = Array.from({ length: 30 }, (_, i) => ({ name: `V${i}`, value: "x" }));

/** The summary of the `<details>` section an element sits in. */
function sectionOf(element: Element): string | null | undefined {
  return element.closest("details")?.querySelector("summary")?.textContent;
}

/** A host `db` in group `db` whose parent `ops` supplies its user. */
async function nested() {
  const base = fakeHosts();
  await base.saveGroup({ name: "ops", settings: { user: "deploy" } });
  const parent = (await base.list()).groups[0]!.id;
  await base.saveGroup({ name: "db", parent, settings: {} });
  const child = (await base.list()).groups.find((g) => g.name === "db")!.id;
  await base.saveHost({ label: "db", address: "db.lan", group: child });
  return { base, parent, child };
}

describe("Host tools edit form", () => {
  it("turns the prod guard on with a deny pattern", async () => {
    const client = fakeHosts();
    await client.saveHost({ label: "db", address: "db.internal" });
    const { screen, hosts, left } = await open(client, { host: "db" });
    expect(hosts()[0]!.guarded).toBe(false);
    await screen.getByText("Prod guard").click();
    await screen
      .getByRole("combobox", { name: "Check commands before they run" })
      .selectOptions("on");
    await screen.getByLabelText(/Always ask before/).fill("systemctl stop *");
    await screen.getByRole("button", { name: "Save" }).click();
    await expect.poll(left).toBe(true);
    const saved = hosts()[0]!;
    expect(saved.guarded).toBe(true);
    expect(saved.settings.guard).toEqual({ enabled: true, allow: [], deny: ["systemctl stop *"] });
  });

  it("orders startup snippets, and keeps them when the library is not loaded", async () => {
    const client = fakeHosts();
    await client.saveHost({ label: "db", address: "db.internal", startup: ["tmux"] });

    // Without the library the field is not shown, and the save keeps them.
    const blind = await open(client, { host: "db" });
    await expect.element(blind.screen.getByText("Startup snippets")).not.toBeInTheDocument();
    await blind.screen.getByRole("button", { name: "Save" }).click();
    await expect.poll(blind.left).toBe(true);
    expect(blind.hosts()[0]!.startup).toEqual(["tmux"]);
    await blind.rendered.unmount();

    const { screen, hosts, left } = await open(client, { host: "db" }, [
      snippet("tmux"),
      snippet("env"),
    ]);
    await screen.getByRole("combobox", { name: "Add" }).selectOptions("env");
    await screen.getByRole("button", { name: "Run env earlier" }).click();
    await screen.getByRole("button", { name: "Save" }).click();
    await expect.poll(left).toBe(true);
    expect(hosts()[0]!.startup).toEqual(["env", "tmux"]);
  });

  it("keeps a Telnet host's character set and history, with their inherited values", async () => {
    const client = fakeHosts();
    const ops = await client.saveGroup({
      name: "Ops",
      settings: { encoding: "UTF-8", history: false, env: [{ name: "LANG", value: "C" }] },
    });
    const opsId = ops.groups.find((g) => g.name === "Ops")!.id;
    await client.saveHost({
      label: "switch",
      address: "10.0.0.2",
      protocol: "telnet",
      group: opsId,
      settings: { env: [{ name: "TERM", value: "vt100" }] },
      forwards: [web],
    });
    const { screen, hosts, left } = await open(client, { host: "switch" });
    await screen.getByText("Session", { exact: true }).click();
    const history = screen.getByRole("combobox", { name: "Record commands in the history" });
    const encoding = screen.getByRole("combobox", { name: "Character set" });
    await expect.element(encoding).toBeVisible();
    const chosen = (select: typeof history) =>
      select.element().querySelector("option:checked")?.textContent;
    expect(chosen(history)).toBe("Inherited from Ops: Off");
    expect(chosen(encoding)).toBe("Inherited from Ops: UTF-8");
    // Telnet connects without SSH: its agent, environment and forwards are not offered.
    for (const absent of [
      screen.getByRole("combobox", { name: "Forward the SSH agent (ssh -A)" }),
      screen.getByRole("textbox", { name: /^Environment variables/u }),
      screen.getByRole("list", { name: "Inherited environment variables" }),
      screen.getByText(/^Port forwarding/u),
      screen.getByLabelText(/^Jump hosts/u),
    ]) {
      expect(absent.query()).toBeNull();
    }
    await encoding.selectOptions("windows-1252");
    await history.selectOptions("on");
    await screen.getByRole("button", { name: "Save" }).click();
    await expect.poll(left).toBe(true);
    const saved = hosts()[0]!;
    expect(saved.settings).toMatchObject({
      encoding: "windows-1252",
      history: true,
      // What the form hides stays as saved.
      env: [{ name: "TERM", value: "vt100" }],
    });
    expect(saved.forwards.map((rule) => rule.id)).toEqual(["f1"]);
  });

  it("offers a Mosh host only the history, and says why", async () => {
    const client = fakeHosts();
    await client.saveHost({ label: "laptop", address: "laptop.lan", protocol: "mosh" });
    const { screen } = await open(client, { host: "laptop" });
    await screen.getByText("Session", { exact: true }).click();
    await expect
      .element(screen.getByRole("combobox", { name: "Record commands in the history" }))
      .toBeVisible();
    await expect.element(screen.getByText(/A Mosh terminal is always UTF-8/u)).toBeVisible();
    for (const absent of [
      screen.getByRole("combobox", { name: "Character set" }),
      screen.getByRole("combobox", { name: "Forward the SSH agent (ssh -A)" }),
      screen.getByRole("textbox", { name: /^Environment variables/u }),
    ]) {
      expect(absent.query()).toBeNull();
    }
    // Forwards still run over SSH for a Mosh host.
    await expect.element(screen.getByText(/^Port forwarding/u)).toBeVisible();
  });

  it("saves after a switch to Telnet with an empty new forward rule, keeping saved rules", async () => {
    const client = fakeHosts();
    await client.saveHost({
      label: "dev",
      address: "dev.lan",
      settings: { user: "alice" },
      forwards: [web],
    });
    const first = await open(client, { host: "dev" });
    await first.screen.getByRole("button", { name: "Add Local (-L)" }).click();
    await first.screen.getByLabelText("User (blank inherits)").fill("bob");
    await first.screen.getByRole("combobox", { name: "Protocol" }).selectOptions("telnet");
    await first.screen.getByRole("button", { name: "Save" }).click();
    await expect.poll(first.left).toBe(true);
    const saved = first.hosts()[0]!;
    expect(saved.protocol).toBe("telnet");
    expect(saved.forwards).toEqual([web]);
    expect(saved.settings.user).toBe("alice");
    await first.rendered.unmount();

    const { screen } = await open(client, { host: "dev" });
    await screen.getByRole("combobox", { name: "Protocol" }).selectOptions("ssh");
    await expect.element(screen.getByLabelText("Rule name")).toHaveValue("web");
    expect(screen.getByLabelText("Rule name").elements()).toHaveLength(1);
    await expect.element(screen.getByLabelText("User (blank inherits)")).toHaveValue("alice");
  });

  it("saves after a switch to Mosh with an incomplete environment line", async () => {
    const client = fakeHosts();
    await client.saveHost({
      label: "dev",
      address: "dev.lan",
      settings: { env: [{ name: "TERM", value: "vt100" }] },
    });
    const first = await open(client, { host: "dev" });
    await first.screen.getByText("Session", { exact: true }).click();
    await first.screen
      .getByRole("textbox", { name: /^Environment variables/u })
      .fill("TERM=vt100\nBROKEN");
    await first.screen.getByRole("combobox", { name: "Protocol" }).selectOptions("mosh");
    await first.screen.getByRole("button", { name: "Save" }).click();
    await expect.poll(first.left).toBe(true);
    const saved = first.hosts()[0]!;
    expect(saved.protocol).toBe("mosh");
    expect(saved.settings.env).toEqual([{ name: "TERM", value: "vt100" }]);
    await first.rendered.unmount();

    const { screen } = await open(client, { host: "dev" });
    await screen.getByRole("combobox", { name: "Protocol" }).selectOptions("ssh");
    await screen.getByText("Session", { exact: true }).click();
    await expect
      .element(screen.getByRole("textbox", { name: /^Environment variables/u }))
      .toHaveValue("TERM=vt100");
  });

  // Unfinished, an empty name (LANG replaced by one space), names the backend
  // refuses, and a name listed twice, which it refuses for the whole list.
  it.each(["LA", " =C.UTF-8", "1A=x", "A-B=x", "TERM=xterm\nTERM=vt100"])(
    "keeps a saved environment line replaced by %j after a switch to Mosh",
    async (draft) => {
      const client = fakeHosts();
      await client.saveHost({
        label: "dev",
        address: "dev.lan",
        settings: { env: [{ name: "LANG", value: "C.UTF-8" }] },
      });
      const first = await open(client, { host: "dev" });
      await first.screen.getByText("Session", { exact: true }).click();
      const env = first.screen.getByRole("textbox", { name: /^Environment variables/u });
      await expect.element(env).toHaveValue("LANG=C.UTF-8");
      await env.fill(draft);
      await first.screen.getByRole("combobox", { name: "Protocol" }).selectOptions("mosh");
      await first.screen.getByRole("button", { name: "Save" }).click();
      await expect.poll(first.left).toBe(true);
      const saved = first.hosts()[0]!;
      expect(saved.protocol).toBe("mosh");
      expect(saved.settings.env).toEqual([{ name: "LANG", value: "C.UTF-8" }]);
      await first.rendered.unmount();

      const { screen } = await open(client, { host: "dev" });
      await screen.getByRole("combobox", { name: "Protocol" }).selectOptions("ssh");
      await screen.getByText("Session", { exact: true }).click();
      await expect
        .element(screen.getByRole("textbox", { name: /^Environment variables/u }))
        .toHaveValue("LANG=C.UTF-8");
    },
  );

  it("shows a forward rule's error in its section and clears it with the rule", async () => {
    const client = fakeHosts();
    await client.saveHost({ label: "dev", address: "dev.lan" });
    const { screen } = await open(client, { host: "dev" });
    await screen.getByText("Port forwarding", { exact: true }).click();
    await screen.getByRole("button", { name: "Add Local (-L)" }).click();
    await screen.getByRole("button", { name: "Save" }).click();
    const rule = screen.getByRole("alert");
    await expect.element(rule).toHaveTextContent("Give rule 1 a name");
    expect(sectionOf(rule.element())).toBe("Port forwarding (1)");

    // Closed with the same error showing: the next Save opens it again.
    const name = screen.getByLabelText("Rule name");
    await screen.getByText("Port forwarding (1)", { exact: true }).click();
    await expect.element(name).not.toBeVisible();
    await screen.getByRole("button", { name: "Save" }).click();
    await expect.element(name).toBeVisible();
    await expect.element(name).toHaveFocus();
    await expect.element(screen.getByRole("alert")).toHaveTextContent("Give rule 1 a name");
    await screen.getByRole("button", { name: "Remove rule" }).click();
    expect(screen.getByRole("alert").query()).toBeNull();
  });

  it("shows a later rule's error at the field it names", async () => {
    const client = fakeHosts();
    await client.saveHost({ label: "dev", address: "dev.lan" });
    const { screen, left } = await open(client, { host: "dev" });
    await screen.getByText("Port forwarding", { exact: true }).click();
    await screen.getByRole("button", { name: "Add SOCKS (-D)" }).click();
    await screen.getByRole("button", { name: "Add SOCKS (-D)" }).click();
    const names = screen.getByLabelText("Rule name");
    await names.nth(0).fill("proxy");
    await screen.getByRole("button", { name: "Save" }).click();
    const alert = screen.getByRole("alert");
    await expect.element(alert).toHaveTextContent("Give rule 2 a name");
    const second = names.nth(1);
    await expect.element(second).toHaveAttribute("aria-invalid", "true");
    await expect.element(second).toHaveAttribute("aria-describedby", alert.element().id);
    await expect.element(second).toHaveFocus();
    await expect.element(names.nth(0)).not.toHaveAttribute("aria-invalid");
    // The message sits in the second rule's box, right under its name row.
    const rule = second.element().closest("fieldset");
    expect(rule?.contains(alert.element())).toBe(true);
    expect(rule).not.toBe(names.nth(0).element().closest("fieldset"));

    // The listening and destination ports name the field in their own rows.
    await second.fill("tunnel");
    await screen.getByRole("button", { name: "Add Local (-L)" }).click();
    await names.nth(2).fill("db");
    await screen.getByRole("button", { name: "Save" }).click();
    const listen = screen.getByLabelText("Listen port").nth(2);
    await expect.element(listen).toHaveAttribute("aria-invalid", "true");
    await expect.element(listen).toHaveFocus();
    await expect
      .element(screen.getByRole("alert"))
      .toHaveTextContent("db: the listening port must be 0 to 65535");
    await listen.fill("15432");
    await screen.getByRole("button", { name: "Save" }).click();
    const host = screen.getByRole("textbox", { name: "Destination, as the server sees it" });
    const destination = screen.getByRole("textbox", { name: "Destination port" });
    await expect.element(destination).toHaveAttribute("aria-invalid", "true");
    await expect.element(destination).toHaveFocus();
    await expect.element(host).not.toHaveAttribute("aria-invalid");
    await expect
      .element(screen.getByRole("alert"))
      .toHaveTextContent("db: the destination port must be 1 to 65535");
    expect(left()).toBe(false);
  });

  it("shows a listen address the backend refuses at the later rule's field", async () => {
    const client = fakeHosts();
    await client.saveHost({ label: "dev", address: "dev.lan" });
    const { screen, hosts, left } = await open(client, { host: "dev" });
    await screen.getByText("Port forwarding", { exact: true }).click();
    await screen.getByRole("button", { name: "Add SOCKS (-D)" }).click();
    await screen.getByRole("button", { name: "Add SOCKS (-D)" }).click();
    await screen.getByLabelText("Rule name").nth(0).fill("proxy");
    await screen.getByLabelText("Rule name").nth(1).fill("tunnel");
    await screen.getByLabelText("Listen on this machine").nth(1).selectOptions("custom");
    const address = screen.getByLabelText("Listen address").nth(1);
    await address.fill("server.example");
    await screen.getByRole("button", { name: "Save" }).click();
    const alert = screen.getByRole("alert");
    await expect
      .element(alert)
      .toHaveTextContent("tunnel: listen on an IP address, as 192.168.1.5, not a host name");
    await expect.element(address).toHaveAttribute("aria-invalid", "true");
    await expect.element(address).toHaveAttribute("aria-describedby", alert.element().id);
    await expect.element(address).toHaveFocus();
    expect(address.element().closest("fieldset")?.contains(alert.element())).toBe(true);
    await expect
      .element(screen.getByLabelText("Listen address").nth(0))
      .not.toHaveAttribute("aria-invalid");

    // localhost is one of the words the backend takes, so the rules save.
    await address.fill("localhost");
    await screen.getByRole("button", { name: "Save" }).click();
    await expect.poll(left).toBe(true);
    expect(hosts()[0]!.forwards?.map((rule) => rule.bind)).toEqual(["loopback", "localhost"]);
  });

  it("stops adding forward rules at the backend's 64", async () => {
    const client = fakeHosts();
    const forwards = Array.from({ length: 64 }, (_, n) => ({
      ...web,
      id: `f${n}`,
      label: `r${n}`,
    }));
    await client.saveHost({ label: "dev", address: "dev.lan", forwards });
    const { screen } = await open(client, { host: "dev" });
    for (const name of ["Add Local (-L)", "Add Remote (-R)", "Add SOCKS (-D)"]) {
      expect(screen.getByRole("button", { name }).element()).toHaveProperty("disabled", true);
    }
    await expect.element(screen.getByText(/A host keeps at most 64 rules\./u)).toBeInTheDocument();
    await screen.getByRole("button", { name: "Remove rule" }).nth(0).click();
    await expect.element(screen.getByRole("button", { name: "Add Local (-L)" })).toBeEnabled();
  });

  it("opens the Session section at a bad environment line", async () => {
    const client = fakeHosts();
    await client.saveHost({ label: "dev", address: "dev.lan" });
    const { screen, left } = await open(client, { host: "dev" });
    const session = screen.getByText("Session", { exact: true });
    const env = screen.getByRole("textbox", { name: /^Environment variables/u });
    await session.click();
    await env.fill("BROKEN");
    // Closed again before Save: the error opens it and focuses the field.
    await session.click();
    await screen.getByRole("button", { name: "Save" }).click();
    const alert = screen.getByRole("alert");
    await expect.element(alert).toHaveTextContent('"BROKEN" is not NAME=value');
    await expect.element(env).toBeVisible();
    await expect.element(env).toHaveAttribute("aria-invalid", "true");
    await expect.element(env).toHaveFocus();
    expect(sectionOf(alert.element())).toBe("Session");

    // Closed with the same error showing: the next Save opens it again.
    await session.click();
    // Hidden fields leave the accessibility tree, so the role locator finds none.
    await expect.poll(() => env.query()).toBeNull();
    await screen.getByRole("button", { name: "Save" }).click();
    await expect.element(env).toBeVisible();
    await expect.element(env).toHaveFocus();
    expect(left()).toBe(false);
  });

  it("shows a name listed twice at Environment variables and saves nothing", async () => {
    const client = fakeHosts();
    await client.saveHost({
      label: "dev",
      address: "dev.lan",
      settings: { env: [{ name: "LANG", value: "C.UTF-8" }] },
    });
    const { screen, hosts, left } = await open(client, { host: "dev" });
    await screen.getByText("Session", { exact: true }).click();
    const env = screen.getByRole("textbox", { name: /^Environment variables/u });
    await env.fill("TERM=xterm\nTERM=vt100");
    await screen.getByRole("button", { name: "Save" }).click();
    const alert = screen.getByRole("alert");
    await expect.element(alert).toHaveTextContent('"TERM" is listed twice');
    expect(sectionOf(alert.element())).toBe("Session");
    await expect.element(env).toHaveAttribute("aria-invalid", "true");
    await expect.element(env).toHaveFocus();
    expect(left()).toBe(false);
    expect(hosts()[0]!.settings.env).toEqual([{ name: "LANG", value: "C.UTF-8" }]);
  });

  it.each<FieldCase & { readonly route?: boolean }>([
    { field: /^Name/u, value: "  ", message: "Enter a name for this host" },
    {
      field: /^Name/u,
      value: "x".repeat(129),
      message: "Use at most 128 characters, with no control characters",
    },
    { field: /^Address/u, value: "", message: "Enter a host name or IP address" },
    {
      field: /^Address/u,
      value: "admin@db.lan",
      message: "Enter the user in User name, and only the host here",
    },
    {
      field: /^Tags/u,
      value: "prod, web server",
      message: "web server: a tag is 1 to 32 letters, digits, dot, dash or underscore",
    },
    {
      field: /^Tags/u,
      value: Array.from({ length: 33 }, (_, i) => `t${i}`).join(","),
      message: "At most 32 tags",
    },
    {
      field: /^User/u,
      value: "-root",
      message: "Use letters, digits, dot, dash, underscore or @, not starting with a dash",
    },
    { field: /^Port/u, value: "70000", message: "Port must be 1 to 65535" },
    {
      field: /^Jump hosts/u,
      value: Array.from({ length: 9 }, (_, i) => `j${i}.lan`).join(", "),
      message: "At most 8 jump hosts",
    },
    {
      field: /^Jump hosts/u,
      value: "bastion:0",
      message: "bastion:0: the port must be 1 to 65535",
    },
    {
      field: /^Jump hosts/u,
      value: "bastion.lan",
      message:
        "This host connects through a ProxyCommand from ~/.ssh/config, which takes no jump hosts",
      route: true,
    },
    {
      field: /^Key files/u,
      value: `/${"k".repeat(4096)}`,
      message: "A key file path is at most 4096 bytes",
    },
    {
      field: /^Agent socket/u,
      value: "agent/socket",
      message: "agent/socket is not an absolute path",
    },
    {
      field: /^Always ask before/u,
      value: "rm *".repeat(17),
      message: `${"rm *".repeat(17)}: a pattern is 1 to 256 characters with no control characters and at most 16 *`,
      section: "Prod guard",
    },
    {
      field: /^Never ask before/u,
      value: "* --help",
      message: "* --help: an allow pattern starts with a command name, such as rm -rf /tmp/*",
      section: "Prod guard",
    },
  ])('shows "$message" at its field and saves nothing', async (test) => {
    const client = fakeHosts();
    await client.saveHost({
      label: "db",
      address: "db.lan",
      ...(test.route && {
        settings: { route: { kind: "proxyCommand", command: "nc %h %p" } },
      }),
    });
    const { screen, hosts, left } = await open(client, { host: "db" });
    const before = hosts()[0];
    const section = test.section ? screen.getByText(test.section, { exact: true }) : undefined;
    await section?.click();
    const field = screen.getByRole("textbox", { name: test.field });
    await field.fill(test.value);
    await section?.click();
    await screen.getByRole("button", { name: "Save" }).click();
    await expectFieldError(field, test.message);
    expect(sectionOf(field.element())).toBe(test.section);
    expect(left()).toBe(false);
    expect(hosts()[0]).toEqual(before);
  });

  it("shows every refused field, focuses the first, and clears one when it changes", async () => {
    const client = fakeHosts();
    await client.saveHost({ label: "db", address: "db.lan" });
    const { screen, hosts, left } = await open(client, { host: "db" });
    const user = screen.getByRole("textbox", { name: /^User/u });
    const port = screen.getByRole("textbox", { name: /^Port/u });
    await user.fill("-root");
    await port.fill("0");
    await screen.getByRole("button", { name: "Save" }).click();
    await expect.element(user).toHaveFocus();
    await expect.element(port).toHaveAttribute("aria-invalid", "true");
    await expect.element(screen.getByText("Port must be 1 to 65535")).toBeVisible();

    await user.fill("root");
    await expect.element(user).not.toHaveAttribute("aria-invalid");
    await expect.element(port).toHaveAttribute("aria-invalid", "true");
    await port.fill("2222");
    await screen.getByRole("button", { name: "Save" }).click();
    await expect.poll(left).toBe(true);
    expect(hosts()[0]!.settings).toMatchObject({ user: "root", port: 2222 });
  });

  it("saves an IPv6 address typed in brackets without them", async () => {
    const client = fakeHosts();
    await client.saveHost({ label: "db", address: "db.lan" });
    const { screen, hosts, left } = await open(client, { host: "db" });
    await screen.getByRole("textbox", { name: /^Address/u }).fill(" [fd00::1] ");
    await screen.getByRole("button", { name: "Save" }).click();
    await expect.poll(left).toBe(true);
    expect(hosts()[0]!.address).toBe("fd00::1");
  });

  it("checks no field Telnet hides, and saves it as it was", async () => {
    const client = fakeHosts();
    await client.saveHost({ label: "db", address: "db.lan", settings: { user: "root" } });
    const { screen, hosts, left } = await open(client, { host: "db" });
    await screen.getByRole("textbox", { name: /^User/u }).fill("-bad");
    await screen.getByRole("combobox", { name: "Protocol" }).selectOptions("telnet");
    await screen.getByRole("button", { name: "Save" }).click();
    await expect.poll(left).toBe(true);
    expect(hosts()[0]).toMatchObject({ protocol: "telnet", settings: { user: "root" } });
  });

  it("counts a group's environment with the host's at Environment variables", async () => {
    const client = fakeHosts();
    await client.saveGroup({
      name: "ops",
      settings: { env: groupEnv },
    });
    const group = (await client.list()).groups[0]!.id;
    await client.saveHost({ label: "db", address: "db.lan", group });
    const { screen, hosts, left } = await open(client, { host: "db" });
    await screen.getByText("Session", { exact: true }).click();
    const env = screen.getByRole("textbox", { name: /^Environment variables/u });
    // V0 overrides the group's, so 32 names in all: saved.
    await env.fill("V0=y\nA=1\nB=2");
    await screen.getByRole("button", { name: "Save" }).click();
    await expect.poll(left).toBe(true);
    expect(hosts()[0]!.settings.env).toHaveLength(3);
  });

  it("refuses 33 names with the group's at Environment variables, and saves after No group", async () => {
    const client = fakeHosts();
    await client.saveGroup({
      name: "ops",
      settings: { env: groupEnv },
    });
    const group = (await client.list()).groups[0]!.id;
    await client.saveHost({ label: "db", address: "db.lan", group });
    const { screen, hosts, left } = await open(client, { host: "db" });
    await screen.getByText("Session", { exact: true }).click();
    const env = screen.getByRole("textbox", { name: /^Environment variables/u });
    await env.fill("A=1\nB=2\nC=3");
    await screen.getByText("Session", { exact: true }).click();
    await screen.getByRole("button", { name: "Save" }).click();
    await expect.element(env).toBeVisible();
    await expect.element(env).toHaveAttribute("aria-invalid", "true");
    await expect.element(env).toHaveFocus();
    await expect
      .element(screen.getByRole("alert"))
      .toHaveTextContent(
        "At most 32 environment variables with those its groups set: this host would get 33",
      );
    expect(left()).toBe(false);
    expect(hosts()[0]!.settings.env ?? []).toEqual([]);

    await screen.getByRole("combobox", { name: "Group" }).selectOptions("");
    await screen.getByRole("button", { name: "Save" }).click();
    await expect.poll(left).toBe(true);
    expect(hosts()[0]!.settings.env).toHaveLength(3);
  });

  it("saves the jump hosts the backend shows unchanged, and names one of an earlier shape", async () => {
    const client = fakeHosts();
    const jumps = ["ops@[2001:db8::1]:2222", "2001:db8::2", "bastion.lan:22"];
    await client.saveHost({ label: "db", address: "db.lan", settings: { jumps } });
    await client.saveHost({
      label: "old",
      address: "old.lan",
      settings: { jumps: ["[1:2:3]:22"] },
    });
    const current = await open(client, { host: "db" });
    await current.screen.getByRole("button", { name: "Save" }).click();
    await expect.poll(current.left).toBe(true);
    expect(current.hosts().find((host) => host.label === "db")?.settings.jumps).toEqual(jumps);
    await current.rendered.unmount();

    // Loaded, but refused on save by `Hop::parse`: the field says which.
    const { screen, hosts, left } = await open(client, { host: "old" });
    const field = screen.getByRole("textbox", { name: /^Jump hosts/u });
    await screen.getByRole("button", { name: "Save" }).click();
    await expectFieldError(
      field,
      "[1:2:3]:22: use a host name, an IPv4 address or an IPv6 address",
    );
    expect(left()).toBe(false);
    await field.fill("[1:2::3]:22");
    await screen.getByRole("button", { name: "Save" }).click();
    await expect.poll(left).toBe(true);
    expect(hosts().find((host) => host.label === "old")?.settings.jumps).toEqual(["[1:2::3]:22"]);
  });

  it("saves an edit without dropping the route or methods", async () => {
    const client = fakeHosts();
    await client.saveHost({
      label: "legacy",
      address: "legacy.internal",
      settings: { route: { kind: "proxyCommand", command: "nc %h %p" }, methods: ["agent"] },
    });
    const { screen, hosts, left } = await open(client, { host: "legacy" });
    await expect.element(screen.getByText(/Connects through ProxyCommand nc %h %p/)).toBeVisible();
    await screen.getByLabelText("Port", { exact: true }).fill("2200");
    await screen.getByLabelText(/Agent socket/).fill("~/secretive/socket.ssh");
    await screen.getByRole("button", { name: "Save" }).click();
    await expect.poll(left).toBe(true);
    expect(hosts()[0]!.settings).toMatchObject({
      port: 2200,
      identityAgent: "~/secretive/socket.ssh",
      route: { kind: "proxyCommand", command: "nc %h %p" },
      methods: ["agent"],
    });
  });
  it("keeps what a host inherited when its group is deleted from the host form", async () => {
    const client = fakeHosts();
    const guard = { enabled: true, allow: [], deny: ["reboot"] };
    await client.saveGroup({ name: "ops", settings: { port: 2222, user: "ops", guard } });
    const group = (await client.list()).groups[0]!.id;
    await client.saveHost({ label: "db", address: "db.lan", group });
    const { screen, hosts, groups, left } = await open(client, { host: "db" });
    const user = screen.getByRole("textbox", { name: /^User/u });
    await user.fill("me");
    await screen.getByRole("button", { name: "Edit group" }).click();
    await screen.getByRole("button", { name: "Delete" }).click();
    await screen.getByRole("button", { name: "Confirm delete" }).click();
    await expect.poll(groups).toEqual([]);
    // The delete copied port and guard onto the host; the draft takes them,
    // and the user typed before stays.
    await expect.element(screen.getByLabelText("Port", { exact: true })).toHaveValue("2222");
    await expect.element(screen.getByRole("combobox", { name: "Group" })).toHaveValue("");
    await expect.element(user).toHaveValue("me");
    await screen.getByRole("textbox", { name: "Notes" }).fill("moved");
    await screen.getByRole("button", { name: "Save" }).click();
    await expect.poll(left).toBe(true);
    const saved = hosts()[0]!;
    expect(saved.settings).toMatchObject({ port: 2222, user: "me", guard });
    expect(saved.guarded).toBe(true);
    expect(saved.group).toBeNull();
    expect(saved.notes).toBe("moved");
  });

  it.each(["success", "flush failure"])(
    "preserves the parent and its inherited user after a nested group deletion (%s)",
    async (outcome) => {
      const base = fakeHosts();
      await base.saveGroup({ id: "parent", name: "Production", settings: { user: "deploy" } });
      await base.saveGroup({ id: "child", name: "West", parent: "parent" });
      await base.saveHost({ label: "db", address: "db.lan", group: "child" });
      await base.saveHost({ label: "web", address: "web.lan", group: "parent" });
      const deletes: string[] = [];
      const client: HostsClient = {
        ...base,
        async deleteGroup(id) {
          deletes.push(id);
          const updated = await base.deleteGroup(id);
          if (outcome === "flush failure") throw new Error("directory flush failed");
          return updated;
        },
      };
      const { screen, hosts, groups, left } = await open(client, { host: "db" });
      const edit = screen.getByRole("button", { name: "Edit group" });
      const remove = screen.getByRole("button", { name: "Delete", exact: true });
      const confirm = screen.getByRole("button", { name: "Confirm delete" });
      const cancel = screen.getByRole("button", { name: "Cancel" });
      await edit.click();
      await remove.click();
      await confirm.click();
      const failed = outcome === "flush failure";
      // A failed delete whose list read drops the group closes its form too.
      await expect.element(screen.getByRole("heading", { name: "Edit db" })).toBeVisible();
      await expect
        .poll(() => screen.getByText(/directory flush failed/).query() !== null)
        .toBe(failed);
      await expect.element(confirm).not.toBeInTheDocument();
      await expect.element(screen.getByRole("combobox", { name: "Group" })).toHaveValue("parent");
      await expect.element(screen.getByRole("textbox", { name: /^User/u })).toHaveValue("");
      await expect.element(screen.getByText(/deploy/)).toBeVisible();
      await edit.click();
      await expect
        .element(screen.getByRole("heading", { name: "Edit group Production" }))
        .toBeVisible();
      await remove.click();
      await expect.element(confirm).toBeVisible();
      await cancel.click();
      await screen.getByRole("textbox", { name: "Notes" }).fill("rotated logs");
      await screen.getByRole("button", { name: "Save" }).click();
      await expect.poll(left).toBe(true);
      expect(deletes).toEqual(["child"]);
      expect(groups().map((item) => item.id)).toEqual(["parent"]);
      expect(hosts().find((item) => item.label === "db")).toMatchObject({
        group: "parent",
        notes: "rotated logs",
      });
      expect(hosts().find((item) => item.label === "web")?.group).toBe("parent");
    },
  );

  it("keeps the guard a deleted group gave an untagged host beside a pattern typed here", async () => {
    const client = fakeHosts();
    await client.saveGroup({
      name: "ops",
      settings: { guard: { enabled: true, allow: ["ls *"], deny: ["reboot"] } },
    });
    const group = (await client.list()).groups[0]!.id;
    await client.saveHost({ label: "db", address: "db.lan", group });
    const { screen, hosts, groups, left } = await open(client, { host: "db" });
    expect(hosts()[0]!.guarded).toBe(true);
    await screen.getByText("Prod guard").click();
    await screen.getByLabelText(/Always ask before/u).fill("rm *");
    await screen.getByRole("button", { name: "Edit group" }).click();
    await screen.getByRole("button", { name: "Delete" }).click();
    await screen.getByRole("button", { name: "Confirm delete" }).click();
    await expect.poll(groups).toEqual([]);
    await screen.getByRole("button", { name: "Save" }).click();
    await expect.poll(left).toBe(true);
    const saved = hosts()[0]!;
    expect(saved.settings.guard?.enabled).toBe(true);
    expect(saved.settings.guard?.allow).toEqual(["ls *"]);
    expect(saved.settings.guard?.deny?.toSorted()).toEqual(["reboot", "rm *"]);
    expect(saved.guarded).toBe(true);
  });

  it("keeps the variables a deleted group gave when only the history choice changed", async () => {
    const client = fakeHosts();
    await client.saveGroup({ name: "ops", settings: { env: [{ name: "LANG", value: "C" }] } });
    const group = (await client.list()).groups[0]!.id;
    await client.saveHost({ label: "db", address: "db.lan", group });
    const { screen, hosts, groups, left } = await open(client, { host: "db" });
    await screen.getByText("Session").click();
    await screen
      .getByRole("combobox", { name: "Record commands in the history" })
      .selectOptions("off");
    await screen.getByRole("button", { name: "Edit group" }).click();
    await screen.getByRole("button", { name: "Delete" }).click();
    await screen.getByRole("button", { name: "Confirm delete" }).click();
    await expect.poll(groups).toEqual([]);
    await screen.getByRole("button", { name: "Save" }).click();
    await expect.poll(left).toBe(true);
    expect(hosts()[0]!.settings).toMatchObject({
      history: false,
      env: [{ name: "LANG", value: "C" }],
    });
  });

  it("rebases a stale draft after a published group deletion and a failed first save", async () => {
    const base = fakeHosts();
    await base.saveGroup({ name: "ops", settings: { port: 2222 } });
    const group = (await base.list()).groups[0]!.id;
    await base.saveHost({ label: "db", address: "db.lan", group });
    const stale = await base.list();
    let reloaded = false;
    let saves = 0;
    const client: HostsClient = {
      ...base,
      list: () => (reloaded ? base.list() : Promise.resolve(stale)),
      async deleteGroup(id) {
        await base.deleteGroup(id);
        throw new Error("directory flush failed");
      },
      async saveHost(host) {
        saves += 1;
        if (!reloaded) {
          reloaded = true;
          throw new Error("host list changed; retry");
        }
        return base.saveHost(host);
      },
    };
    const { screen, hosts, left } = await open(client, { host: "db" });
    await screen.getByRole("button", { name: "Edit group" }).click();
    await screen.getByRole("button", { name: "Delete" }).click();
    await screen.getByRole("button", { name: "Confirm delete" }).click();
    await expect.element(screen.getByText(/directory flush failed/)).toBeVisible();
    await screen.getByRole("button", { name: "Cancel" }).click();
    await screen.getByRole("combobox", { name: "Group" }).selectOptions("");
    const save = screen.getByRole("button", { name: "Save", exact: true });
    await save.click();
    await expect.element(screen.getByRole("textbox", { name: /^Port/u })).toHaveValue("2222");
    await save.click();
    await expect.poll(left).toBe(true);
    expect(saves).toBe(2);
    expect(hosts()[0]!.settings.port).toBe(2222);
  });

  it.each(["telnet", "mosh"] as const)(
    "tracks the selected %s host across background tabs and last-session loss, and reconnects its failed panes",
    async (protocol) => {
      const base = fakeHosts();
      await base.saveHost({ label: "db", address: "db.lan", protocol });
      // Every open of this protocol's session, as the pane's own open sends it.
      const opened: SessionEvents[] = [];
      const { app, screen, hosts } = await open(
        base,
        { host: "db" },
        undefined,
        undefined,
        (kind, events) => {
          if (kind === protocol) opened.push(events);
        },
      );
      const lose = () => opened[0]!.onExit(null, true);
      await screen.getByRole("button", { name: "Cancel" }).click();
      const field = screen.getByText("Connection", { exact: true }).first();
      const value = () => field.element().nextElementSibling?.textContent;
      expect(app.connectHost(hosts()[0]!).ok).toBe(true);
      const terminal = app.activeController()!;
      const container = document.createElement("div");
      document.body.append(container);
      try {
        terminal.attach(container);
        await expect.poll(() => terminal.getStatus().kind).toBe("running");
        await app.newLocalTerminal();
        expect(app.activeController()).not.toBe(terminal);
        await expect
          .poll(value)
          .toBe(
            protocol === "telnet"
              ? "Connected with 1 session"
              : "Mosh client running with 1 session. Remote health unknown",
          );
        await expect
          .element(
            screen.getByText(
              protocol === "mosh" ? "Not read for Mosh hosts" : "Not read for Telnet hosts",
            ),
          )
          .toBeVisible();
        const reconnect = screen.getByRole("button", { name: "Reconnect" });
        await expect.element(reconnect).toBeDisabled();
        lose();
        await expect.poll(value).toBe("Disconnected: the connection was lost");
        // A lost Telnet pane fails and its retry opens it again. A Mosh pane
        // that lost its link ends; it has no retry, and the host link that
        // reconnects SSH hosts refuses Mosh ones.
        await expect
          .poll(() => terminal.getStatus().kind)
          .toBe(protocol === "mosh" ? "exited" : "failed");
        await expect
          .poll(() => reconnect.element().hasAttribute("disabled"))
          .toBe(protocol === "mosh");
        if (protocol === "mosh") return;
        // A second pane of the host runs on, untouched by the reconnect.
        expect(app.connectHost(hosts()[0]!).ok).toBe(true);
        const live = app.activeController()!;
        const beside = document.createElement("div");
        container.append(beside);
        live.attach(beside);
        await expect.poll(() => live.getStatus().kind).toBe("running");
        await expect.poll(value).toBe("Connected with 1 session");
        expect(opened).toHaveLength(2);
        const shown = () => {
          const buffer = terminal.terminal.buffer.active;
          return Array.from({ length: buffer.length }, (_, row) =>
            buffer.getLine(row)!.translateToString(true),
          ).join("\n");
        };
        await expect.poll(shown).toContain("[connection lost]");
        await expect.element(reconnect).toBeEnabled();
        await reconnect.click();
        // The failed pane opened again over Telnet, the live one did not.
        expect(opened).toHaveLength(3);
        // The same pane reconnected: no pane was added or replaced.
        const panes: unknown[] = [];
        app.workspace.forEachTerminal((pane) => {
          if (pane.spec.kind === "telnet") panes.push(pane);
        });
        expect(panes).toEqual([terminal, live]);
        await expect.poll(() => terminal.getStatus().kind).toBe("running");
        expect(live.getStatus().kind).toBe("running");
        expect(app.activeController()).toBe(live);
        await expect.poll(value).toBe("Connected with 2 sessions");
        await expect.element(reconnect).toBeDisabled();
        // The screen from before the loss is still there, the new banner below it.
        await expect
          .poll(shown)
          .toMatch(/over Telnet[\s\S]*\[connection lost\][\s\S]*over Telnet/u);
      } finally {
        container.remove();
      }
    },
  );

  it("closes the host form when a failed delete's list drops the host, and says why on the Hosts page", async () => {
    const base = fakeHosts();
    await base.saveHost({ label: "db", address: "db.lan" });
    await base.saveHost({ label: "web", address: "web.lan" });
    const client: HostsClient = {
      ...base,
      // The rename lands, the directory flush fails.
      async deleteHost(id) {
        await base.deleteHost(id);
        throw new Error("the host list was saved, but the folder could not be flushed");
      },
    };
    const { screen } = await open(client, { host: "db" });
    await expect.element(screen.getByRole("heading", { name: "Edit db" })).toBeVisible();
    await screen.getByRole("button", { name: "Delete" }).click();
    await screen.getByRole("button", { name: "Confirm delete" }).click();
    await expect.element(screen.getByText(/the folder could not be flushed/u)).toBeVisible();
    expect(screen.getByRole("heading", { name: "Edit db" }).elements()).toHaveLength(0);
    const picker = screen.getByRole("combobox", { name: "Target host" });
    await expect.element(picker).toBeEnabled();
    await picker.selectOptions("web");
    await expect.element(screen.getByRole("heading", { name: "web" })).toBeVisible();
  });

  it("keeps the parent a deleted child group moved the host to, and its user", async () => {
    const { base, parent } = await nested();
    const { screen, hosts, left } = await open(base, { host: "db" });
    await screen.getByRole("button", { name: "Edit group" }).click();
    await screen.getByRole("button", { name: "Delete" }).click();
    await screen.getByRole("button", { name: "Confirm delete" }).click();
    const group = screen.getByRole("combobox", { name: "Group" });
    await expect.element(group).toHaveValue(parent);
    await screen.getByRole("textbox", { name: "Notes" }).fill("rack 4");
    await screen.getByRole("button", { name: "Save", exact: true }).click();
    await expect.poll(left).toBe(true);
    const saved = hosts()[0]!;
    expect(saved.group).toBe(parent);
    expect(saved.notes).toBe("rack 4");
    // The host sets no user of its own: it still signs in as deploy.
    expect(saved.settings.user ?? null).toBeNull();
    expect(inheritedConnection((await base.list()).groups, saved.group!, []).user).toBe(
      "Inherited from ops: deploy",
    );
  });

  it("closes the group form when a failed nested delete's list drops the group, and never deletes the parent", async () => {
    const { base, parent, child } = await nested();
    const deletes: string[] = [];
    const client: HostsClient = {
      ...base,
      // The rename lands, the directory flush fails; the list read after it
      // holds the host in the parent.
      async deleteGroup(id) {
        deletes.push(id);
        await base.deleteGroup(id);
        throw new Error("the host list was saved, but the folder could not be flushed");
      },
    };
    const { screen, groups } = await open(client, { host: "db" });
    await screen.getByRole("button", { name: "Edit group" }).click();
    await expect.element(screen.getByRole("heading", { name: "Edit group db" })).toBeVisible();
    await screen.getByRole("button", { name: "Delete" }).click();
    await screen.getByRole("button", { name: "Confirm delete" }).click();
    // Back on the host, the failure said there, the group on the parent.
    await expect.element(screen.getByRole("heading", { name: "Edit db" })).toBeVisible();
    await expect.element(screen.getByText(/the folder could not be flushed/u)).toBeVisible();
    expect(screen.getByRole("heading", { name: "Edit group ops" }).elements()).toHaveLength(0);
    expect(screen.getByRole("button", { name: "Confirm delete" }).elements()).toHaveLength(0);
    await expect.element(screen.getByRole("combobox", { name: "Group" })).toHaveValue(parent);
    expect(groups().map((g) => g.id)).toEqual([parent]);
    // The parent's form starts again from Delete: one click deletes nothing.
    await screen.getByRole("button", { name: "Edit group" }).click();
    await expect.element(screen.getByRole("heading", { name: "Edit group ops" })).toBeVisible();
    await screen.getByRole("button", { name: "Delete" }).click();
    expect(deletes).toEqual([child]);
    await expect.element(screen.getByRole("button", { name: "Confirm delete" })).toBeVisible();
  });

  it("says a group delete failed after the list read after it closed the group form", async () => {
    const { base, child } = await nested();
    const deletes: string[] = [];
    const client: HostsClient = {
      ...base,
      async deleteGroup(id) {
        deletes.push(id);
        await base.deleteGroup(id);
        throw new Error("the host list was saved, but the folder could not be flushed");
      },
    };
    const { screen, left } = await open(client, { group: "db" });
    await screen.getByRole("button", { name: "Delete" }).click();
    await screen.getByRole("button", { name: "Confirm delete" }).click();
    await expect.poll(left).toBe(true);
    await expect.element(screen.getByText(/the folder could not be flushed/u)).toBeVisible();
    expect(screen.getByRole("button", { name: "Confirm delete" }).elements()).toHaveLength(0);
    expect(deletes).toEqual([child]);
  });

  it("waits for a committed group delete's reply before it saves the host", async () => {
    const base = fakeHosts();
    await base.saveGroup({ name: "ops", settings: { port: 2222 } });
    const group = (await base.list()).groups[0]!.id;
    await base.saveHost({ label: "db", address: "db.lan", group });
    const committed = held();
    const gate = held();
    let hostSaves = 0;
    // The delete commits at once, copying port 2222 onto db; its reply is held.
    const client: HostsClient = {
      ...base,
      deleteGroup: async (id) => {
        const view = await base.deleteGroup(id);
        committed.release();
        await gate.promise;
        return view;
      },
      saveHost: (host) => {
        hostSaves += 1;
        return base.saveHost(host);
      },
    };
    const { screen, hosts, groups, left } = await open(client, { host: "db" });
    await screen.getByRole("button", { name: "Edit group" }).click();
    await screen.getByRole("button", { name: "Delete" }).click();
    await screen.getByRole("button", { name: "Confirm delete" }).click();
    await committed.promise;
    await screen.getByRole("button", { name: "Cancel" }).click();
    await screen.getByRole("combobox", { name: "Group" }).selectOptions("");
    expect((await base.list()).hosts[0]!.settings.port).toBe(2222);
    // The draft stays editable; Save says why it is off, and no path saves.
    const save = screen.getByRole("button", { name: "Save" });
    await expect.element(save).toBeDisabled();
    await expect.element(save).toHaveAccessibleDescription(GROUP_CHANGING);
    const name = screen.getByRole("textbox", { name: "Name" });
    await name.fill("db-1");
    await userEvent.keyboard("{Enter}");
    name.element().closest("form")!.requestSubmit();
    await expect.element(screen.getByRole("textbox", { name: /^Port/u })).toHaveValue("");
    expect(hostSaves).toBe(0);
    gate.release();
    await expect.poll(groups).toEqual([]);
    await expect.element(screen.getByRole("textbox", { name: /^Port/u })).toHaveValue("2222");
    await expect.element(save).toBeEnabled();
    await save.click();
    await expect.poll(left).toBe(true);
    expect(hostSaves).toBe(1);
    expect(hosts()[0]!.settings.port).toBe(2222);
    expect(hosts()[0]!.label).toBe("db-1");
    expect(hosts()[0]!.group).toBeNull();
  });

  it("rebases the draft on the stored host after a conflict that follows a failed group delete", async () => {
    const base = fakeHosts();
    await base.saveGroup({ name: "ops", settings: { port: 2222 } });
    const group = (await base.list()).groups[0]!.id;
    await base.saveHost({ label: "db", address: "db.lan", group });
    const stale = await base.list();
    // The backend window's list: the old one after the failed delete, until a
    // save conflicts on it and it reloads the file.
    let current = true;
    const ports: (number | null | undefined)[] = [];
    const client: HostsClient = {
      ...base,
      list: async () => (current ? base.list() : stale),
      // The rename lands, copying port 2222 onto db, and the flush after it fails.
      deleteGroup: async (id) => {
        await base.deleteGroup(id);
        current = false;
        throw new Error("the host list was saved, but the folder could not be flushed");
      },
      saveHost: async (host) => {
        ports.push(host.settings?.port);
        if (!current) {
          current = true;
          throw new Error("The host list changed; try again");
        }
        return base.saveHost(host);
      },
    };
    const { screen, hosts, left } = await open(client, { host: "db" });
    await screen.getByRole("button", { name: "Edit group" }).click();
    await screen.getByRole("button", { name: "Delete" }).click();
    await screen.getByRole("button", { name: "Confirm delete" }).click();
    await expect.element(screen.getByText(/could not be flushed/u)).toBeVisible();
    await screen.getByRole("button", { name: "Cancel" }).click();
    await screen.getByRole("combobox", { name: "Group" }).selectOptions("");
    const port = screen.getByRole("textbox", { name: /^Port/u });
    // The recovery list was the old one: the draft still shows no port.
    await expect.element(port).toHaveValue("");
    expect((await base.list()).hosts[0]!.settings.port).toBe(2222);
    const save = screen.getByRole("button", { name: "Save" });
    await save.click();
    await expect.element(screen.getByText("The host list changed; try again")).toBeVisible();
    // The list read after the conflict is the stored one, and the draft moved onto it.
    await expect.element(port).toHaveValue("2222");
    await expect.element(save).toBeEnabled();
    await save.click();
    await expect.poll(left).toBe(true);
    expect(ports).toEqual([null, 2222]);
    expect(hosts()[0]!.settings.port).toBe(2222);
    expect(hosts()[0]!.group).toBeNull();
    expect((await base.list()).hosts[0]!.settings.port).toBe(2222);
  });

  it("saves a field typed here over the value a group delete copied", async () => {
    const client = fakeHosts();
    await client.saveGroup({
      name: "ops",
      settings: { port: 2222, guard: { enabled: true, allow: [], deny: [] } },
    });
    const group = (await client.list()).groups[0]!.id;
    await client.saveHost({ label: "db", address: "db.lan", group });
    const { screen, hosts, groups, left } = await open(client, { host: "db" });
    await screen.getByRole("textbox", { name: /^Port/u }).fill("2200");
    await screen.getByText("Prod guard").click();
    await screen
      .getByRole("combobox", { name: "Check commands before they run" })
      .selectOptions("off");
    await screen.getByRole("button", { name: "Edit group" }).click();
    await screen.getByRole("button", { name: "Delete" }).click();
    await screen.getByRole("button", { name: "Confirm delete" }).click();
    await expect.poll(groups).toEqual([]);
    await expect.element(screen.getByRole("textbox", { name: /^Port/u })).toHaveValue("2200");
    await screen.getByRole("button", { name: "Save" }).click();
    await expect.poll(left).toBe(true);
    expect(hosts()[0]!.settings.port).toBe(2200);
    expect(hosts()[0]!.settings.guard?.enabled).toBe(false);
    expect(hosts()[0]!.guarded).toBe(false);
  });

  it("shows the highlight sets a host gets from its groups apart from its own", async () => {
    const sets = [
      highlightSet("s1", "Errors"),
      highlightSet("s2", "Deploys"),
      highlightSet("s3", "Latency"),
    ];
    const client = fakeHosts();
    await client.saveGroup({ name: "all", settings: { triggers: ["s2", "s3"] } });
    const all = (await client.list()).groups[0]!.id;
    await client.saveGroup({ name: "ops", parent: all, settings: { triggers: ["s1", "s3"] } });
    const ops = (await client.list()).groups.find((item) => item.name === "ops")!.id;
    await client.saveHost({ label: "db", address: "db.lan", group: ops });
    await client.saveHost({
      label: "web",
      address: "web.lan",
      group: ops,
      settings: { triggers: ["s1"] },
    });

    const db = await open(client, { host: "db" }, undefined, sets);
    // Nearest group first, each set once, as `Inventory::triggers` lists them.
    await expect
      .poll(() => inheritedSets(db.screen))
      .toEqual(["Errors (from ops)", "Latency (from ops)", "Deploys (from all)"]);
    await db.rendered.unmount();

    // A set the host names itself is its own, and not listed again.
    const own = await open(client, { host: "web" }, undefined, sets);
    await expect
      .element(own.screen.getByRole("list", { name: "Highlight sets" }).getByText("Errors"))
      .toBeVisible();
    await expect
      .poll(() => inheritedSets(own.screen))
      .toEqual(["Latency (from ops)", "Deploys (from all)"]);
  });

  it("shows no group jump host for a host with its own ProxyCommand", async () => {
    const client = fakeHosts();
    await client.saveGroup({ name: "ops", settings: { jumps: ["bastion"] } });
    const group = (await client.list()).groups[0]!.id;
    await client.saveHost({
      label: "legacy",
      address: "legacy.lan",
      group,
      settings: { route: { kind: "proxyCommand", command: "nc %h %p" } },
    });
    await client.saveHost({ label: "db", address: "db.lan", group });
    const legacy = await open(client, { host: "legacy" });
    await expect
      .element(legacy.screen.getByText(/Connects through ProxyCommand nc %h %p/u))
      .toBeVisible();
    expect(legacy.screen.getByText(/Inherited from ops: bastion/u).query()).toBeNull();
    await legacy.rendered.unmount();

    const db = await open(client, { host: "db" });
    await expect.element(db.screen.getByText("Inherited from ops: bastion")).toBeVisible();
  });

  it("shows the guard a prod host inherits, and its groups' patterns apart from its own", async () => {
    const client = fakeHosts();
    await client.saveGroup({
      name: "all",
      settings: { guard: { enabled: true, allow: ["ls *"], deny: ["reboot"] } },
    });
    const all = (await client.list()).groups[0]!.id;
    await client.saveGroup({
      name: "ops",
      parent: all,
      settings: { guard: { enabled: false, allow: [], deny: ["rm *"] } },
    });
    const ops = (await client.list()).groups.find((item) => item.name === "ops")!.id;
    await client.saveHost({
      label: "db",
      address: "db.lan",
      group: ops,
      tags: ["prod"],
      settings: { guard: { enabled: null, allow: [], deny: ["shutdown *"] } },
    });
    const { screen, hosts } = await open(client, { host: "db" });
    expect(hosts()[0]!.guarded).toBe(false);
    await screen.getByText("Prod guard").click();
    const choice = screen.getByRole("combobox", { name: "Check commands before they run" });
    await expect.element(choice).toHaveDisplayValue("Inherit: Off (from ops)");
    await expect.element(screen.getByLabelText(/Always ask before/u)).toHaveValue("shutdown *");
    const items = (name: string) =>
      screen
        .getByRole("list", { name })
        .getByRole("listitem")
        .elements()
        .map((item) => item.textContent);
    await expect
      .element(screen.getByRole("list", { name: "Groups also ask before" }))
      .toBeVisible();
    expect(items("Groups also ask before")).toEqual(["rm * from ops", "reboot from all"]);
    expect(items("Groups also never ask before")).toEqual(["ls * from all"]);
    // Without a group the prod tag decides.
    await screen.getByRole("combobox", { name: "Group" }).selectOptions("");
    await expect.element(choice).toHaveDisplayValue("Inherit: On (tagged prod)");
    expect(screen.getByRole("list", { name: "Groups also ask before" }).query()).toBeNull();
  });

  it.each(["save", "delete"] as const)(
    "leaves a newer host draft open when an earlier group %s resolves",
    async (operation) => {
      const base = fakeHosts();
      await base.saveGroup({ name: "ops", settings: {} });
      await base.saveHost({ label: "db", address: "db.lan" });
      const gate = held();
      const client: HostsClient = {
        ...base,
        saveGroup: async (input) => {
          await gate.promise;
          return base.saveGroup(input);
        },
        deleteGroup: async (id) => {
          await gate.promise;
          return base.deleteGroup(id);
        },
      };
      const { screen, groups } = await open(client, { group: "ops" });
      if (operation === "save") {
        await screen.getByRole("textbox", { name: "Name" }).fill("core");
        await screen.getByRole("button", { name: "Save" }).click();
        await screen.getByRole("button", { name: "Cancel" }).click();
        await screen.getByRole("button", { name: "Discard" }).click();
      } else {
        await screen.getByRole("button", { name: "Delete" }).click();
        await screen.getByRole("button", { name: "Confirm delete" }).click();
        await screen.getByRole("button", { name: "Cancel" }).click();
      }
      await screen.getByRole("combobox", { name: "Target host" }).selectOptions("db");
      await screen.getByRole("button", { name: "Edit host" }).click();
      const notes = screen.getByRole("textbox", { name: "Notes" });
      await notes.fill("newer");
      gate.release();
      await expect
        .poll(() => groups().map((item) => item.name))
        .toEqual(operation === "save" ? ["core"] : []);
      await expect.element(notes).toHaveValue("newer");
      await expect.element(screen.getByRole("heading", { name: "Edit db" })).toBeVisible();
    },
  );
});

describe("Host tools group form", () => {
  it("shows what a group gets from its parent under its own empty fields", async () => {
    const client = fakeHosts();
    await client.saveGroup({
      name: "all",
      settings: { user: "ops", port: 2222, jumps: ["bastion"] },
    });
    const all = (await client.list()).groups[0]!.id;
    await client.saveGroup({ name: "eu", parent: all, settings: { port: 2200 } });
    const { screen } = await open(client, { group: "eu" });
    await expect.element(screen.getByText("Inherited from all: ops")).toBeVisible();
    await expect.element(screen.getByText("Inherited from all: bastion")).toBeVisible();
    // The group's own port hides its parent's.
    expect(screen.getByText("Inherited from all: 2222").query()).toBeNull();
    await screen.getByRole("textbox", { name: /^Port/u }).fill("");
    await expect.element(screen.getByText("Inherited from all: 2222")).toBeVisible();
  });

  it("edits a group that holds no host", async () => {
    const client = fakeHosts();
    await client.saveGroup({ name: "staging", settings: {} });
    const { screen, groups, left } = await open(client, { group: "staging" });
    await expect.element(screen.getByRole("heading", { name: "Edit group staging" })).toBeVisible();
    await expect.element(screen.getByRole("textbox", { name: "Name" })).toHaveValue("staging");
    await screen.getByRole("textbox", { name: "Name" }).fill("stage");
    await screen.getByRole("button", { name: "Save" }).click();
    await expect.poll(left).toBe(true);
    expect(groups().map((group) => group.name)).toEqual(["stage"]);
  });

  it("deletes a group that holds no host and goes back to the sections", async () => {
    const client = fakeHosts();
    await client.saveGroup({ name: "staging", settings: {} });
    const { screen, groups, left } = await open(client, { group: "staging" });
    await screen.getByRole("button", { name: "Delete" }).click();
    await screen.getByRole("button", { name: "Confirm delete" }).click();
    await expect.poll(groups).toEqual([]);
    await expect.poll(left).toBe(true);
  });

  it("makes a new group, and asks before Cancel drops a typed one", async () => {
    const client = fakeHosts();
    const { screen, groups, left } = await open(client, { group: null });
    await expect.element(screen.getByRole("heading", { name: "New group" })).toBeVisible();
    await screen.getByRole("textbox", { name: "Name" }).fill("Ops");
    await screen.getByRole("button", { name: "Cancel" }).click();
    await screen.getByRole("button", { name: "Keep editing" }).click();
    await expect.element(screen.getByRole("textbox", { name: "Name" })).toHaveValue("Ops");
    await screen.getByRole("button", { name: "Save" }).click();
    await expect.poll(left).toBe(true);
    expect(groups().map((group) => group.name)).toEqual(["Ops"]);
  });

  it("opens the sections for a group that is gone", async () => {
    const client = fakeHosts();
    const { left } = await open(client, { group: "nowhere" });
    await expect.poll(left).toBe(true);
  });

  it("opens a group's Session section again on each failed save", async () => {
    const { screen, groups } = await open(fakeHosts(), { group: null });
    await screen.getByRole("textbox", { name: "Name" }).fill("Ops");
    const session = screen.getByText("Session", { exact: true });
    const env = screen.getByRole("textbox", { name: /^Environment variables/u });
    await session.click();
    await env.fill("BROKEN");
    // Collapse, then Save with the same bad line: the section opens every time.
    const collapseAndSave = async () => {
      await session.click();
      // Hidden fields leave the accessibility tree, so the role locator finds none.
      await expect.poll(() => env.query()).toBeNull();
      await screen.getByRole("button", { name: "Save" }).click();
      await expect.element(env).toBeVisible();
      await expect.element(env).toHaveFocus();
      await expect
        .element(screen.getByRole("alert"))
        .toHaveTextContent('"BROKEN" is not NAME=value');
    };
    await collapseAndSave();
    await collapseAndSave();
    expect(groups()).toHaveLength(0);
  });

  it.each<FieldCase>([
    { field: /^Name/u, value: " ", message: "Enter a name for this group" },
    {
      field: /^User/u,
      value: "a b",
      message: "Use letters, digits, dot, dash, underscore or @, not starting with a dash",
    },
    {
      field: /^Jump hosts/u,
      value: Array.from({ length: 9 }, (_, i) => `j${i}.lan`).join(", "),
      message: "At most 8 jump hosts",
    },
    {
      field: /^Never ask before/u,
      value: "rm? -rf",
      message: "rm? -rf: an allow pattern starts with a command name, such as rm -rf /tmp/*",
      section: "Prod guard",
    },
    {
      field: /^Always ask before/u,
      value: Array.from({ length: 101 }, (_, i) => `stop ${i}`).join("\n"),
      message: "At most 100 patterns",
      section: "Prod guard",
    },
  ])('shows a group\'s "$message" at its field and saves nothing', async (test) => {
    const client = fakeHosts();
    await client.saveGroup({ name: "ops", settings: {} });
    const { screen, groups, left } = await open(client, { group: "ops" });
    const before = groups();
    const section = test.section ? screen.getByText(test.section, { exact: true }) : undefined;
    await section?.click();
    const field = screen.getByRole("textbox", { name: test.field });
    await field.fill(test.value);
    await section?.click();
    await screen.getByRole("button", { name: "Save" }).click();
    await expectFieldError(field, test.message);
    expect(left()).toBe(false);
    expect(groups()).toEqual(before);
  });

  it("shows a group's bad port at its field", async () => {
    const { screen, groups } = await open(fakeHosts(), { group: null });
    await screen.getByRole("textbox", { name: "Name" }).fill("Ops");
    const field = screen.getByRole("textbox", { name: /^Port/u });
    await field.fill("22a");
    await screen.getByRole("button", { name: "Save" }).click();
    const alert = screen.getByRole("alert");
    await expect.element(alert).toHaveTextContent("Port must be 1 to 65535");
    await expect.element(field).toHaveAttribute("aria-invalid", "true");
    expect(alert.element().closest("label")?.contains(field.element())).toBe(true);
    expect(groups()).toHaveLength(0);
  });
});
