// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import "@/app/styles.css";

import { StrictMode } from "react";
import { afterEach, describe, expect, it } from "vitest";
import { page, userEvent } from "vitest/browser";
import { render } from "vitest-browser-react";

import { AppShell } from "@/app/shell.ts";
import { fakeSessionsOver } from "@/ipc/fake.ts";
import { fakeHosts } from "@/ipc/fake-hosts.ts";
import { fakeLayout } from "@/ipc/fake-layout.ts";
import { fakeProjects } from "@/ipc/fake-projects.ts";
import { fakeSettings } from "@/ipc/fake-settings.ts";
import { fakeVault } from "@/ipc/fake-vault.ts";
import type { HostInput, HostView, HostsClient, SessionSpec } from "@/ipc/index.ts";

import { AddHostDialog } from "./AddHostDialog.tsx";
import type { AddHostMode } from "./add-host.ts";

const shells: AppShell[] = [];
afterEach(() => {
  for (const made of shells.splice(0)) made.dispose();
});

interface Setup {
  app: AppShell;
  /** Each host_test call's host: a try connects. */
  tried: HostInput[];
  /** Each session opened. */
  opened: SessionSpec[];
  toasts: string[];
  closed: string[];
}

/** An app over fake hosts, which records every try and every session it opens. */
async function setup(
  options: { saved?: readonly HostInput[]; wrap?: (client: HostsClient) => HostsClient } = {},
): Promise<Setup> {
  const hosts = fakeHosts();
  for (const host of options.saved ?? []) {
    // oxlint-disable-next-line no-await-in-loop -- saved in order
    await hosts.saveHost(host);
  }
  const tried: HostInput[] = [];
  const counted: HostsClient = {
    ...hosts,
    test: (host, limits, replace, ask) => {
      tried.push(host);
      return hosts.test(host, limits, replace, ask);
    },
  };
  const projects = fakeProjects({ home: "/home/me", folders: [{ host: null, path: "/home/me" }] });
  const sessions = fakeSessionsOver(projects);
  const opened: SessionSpec[] = [];
  const openSession = sessions.open.bind(sessions);
  sessions.open = (spec, size, events) => {
    opened.push(spec);
    return openSession(spec, size, events);
  };
  const app = new AppShell({
    sessions,
    projects,
    hosts: options.wrap ? options.wrap(counted) : counted,
    layout: fakeLayout(),
    vault: fakeVault(),
    settings: fakeSettings(),
    userAgent: "test",
    storage: localStorage,
    root: document.documentElement,
    clipboard: undefined,
  });
  shells.push(app);
  await app.hosts.load();
  const toasts: string[] = [];
  app.onToast((message) => toasts.push(message));
  return { app, tried, opened, toasts, closed: [] };
}

function open(made: Setup, options: { mode?: AddHostMode; host?: HostView } = {}) {
  return render(
    <AddHostDialog
      shell={made.app}
      identities={[]}
      {...(options.mode && { mode: options.mode })}
      {...(options.host && { host: options.host })}
      onClose={() => made.closed.push("closed")}
    />,
  );
}

const tab = (name: string) => page.getByRole("tab", { name, exact: true });
const tabs = () => page.getByRole("tablist", { name: "Add host mode" });
const row = (target: string) =>
  page.getByRole("listitem").filter({ hasText: target }).getByRole("checkbox");
const importButton = () => page.getByRole("button", { name: /^Import selected/ });
const readButton = () => page.getByRole("button", { name: "Read ~/.ssh/config" });
/** Reads ~/.ssh/config, as its button asks, and waits for the list. */
async function readConfig(): Promise<void> {
  await readButton().click();
  await expect.element(page.getByRole("list", { name: "Hosts in ~/.ssh/config" })).toBeVisible();
}
/** A client whose `sshConfigPreview` calls are counted in `reads`. */
const countingReads = (reads: number[]) => (client: HostsClient) => ({
  ...client,
  sshConfigPreview: () => {
    reads.push(1);
    return client.sshConfigPreview();
  },
});
const savedHosts = (made: Setup) => made.app.hosts.getSnapshot().view.hosts;

describe("Add host modes", () => {
  it("offers Create connection and the imports on Connection, and keeps each mode's entries", async () => {
    const reads: number[] = [];
    const made = await setup({ wrap: countingReads(reads) });
    await open(made);
    await expect.element(tab("Create connection")).toHaveAttribute("aria-selected", "true");
    await page.getByRole("textbox", { name: "Quick connect" }).fill("vinh@build.internal");
    await tab("Create connection").click();
    // The arrows move along the tabs, as in any tab list.
    await userEvent.keyboard("{ArrowRight}");
    await expect.element(tab("Import from SSH config")).toHaveAttribute("aria-selected", "true");
    await expect.element(tab("Import from SSH config")).toHaveFocus();
    // Passing through runs nothing: ssh -G waits for the Read button, below
    // the warning that it runs Match exec lines.
    await expect.element(readButton()).toHaveAccessibleDescription(/Match exec lines/);
    await expect
      .element(page.getByRole("list", { name: "Hosts in ~/.ssh/config" }))
      .not.toBeInTheDocument();
    await userEvent.keyboard("{End}");
    await expect.element(tab("File or cloud")).toHaveAttribute("aria-selected", "true");
    await expect.element(page.getByRole("button", { name: "List" })).toBeVisible();
    await userEvent.keyboard("{Home}");
    await expect
      .element(page.getByRole("textbox", { name: "Quick connect" }))
      .toHaveValue("vinh@build.internal");
    await expect.element(page.getByRole("tabpanel")).toBeVisible();
    expect(reads).toEqual([]);
  });

  it("hides the switch when a try failed", async () => {
    const made = await setup();
    await open(made);
    await page.getByRole("textbox", { name: "Quick connect" }).fill("vinh@offline.test");
    await page.getByRole("button", { name: "Connect & check environment" }).click();
    await expect.element(page.getByText("Host unreachable")).toBeVisible();
    await expect.element(tabs()).not.toBeInTheDocument();
  });

  it("hides the switch once Connection is left for Verify identity", async () => {
    const next = await setup();
    await open(next);
    await page.getByRole("textbox", { name: "Quick connect" }).fill("vinh@prompt.test");
    await page.getByRole("button", { name: "Connect & check environment" }).click();
    await expect.element(page.getByText("Trust and continue")).toBeVisible();
    await expect.element(tabs()).not.toBeInTheDocument();
  });

  it("offers no import when it checks a saved host", async () => {
    const made = await setup({
      saved: [{ label: "db", address: "db.test", tags: [], settings: { user: "me" } }],
    });
    const [host] = savedHosts(made);
    if (!host) throw new Error("no host");
    await open(made, { host, mode: "sshConfig" });
    await expect
      .element(page.getByRole("textbox", { name: "Host name or IP" }))
      .toHaveValue("db.test");
    await expect.element(tabs()).not.toBeInTheDocument();
  });
});

describe("Import from SSH config", () => {
  it("reads the list once, when asked, in Strict Mode, which mounts it twice", async () => {
    const reads: number[] = [];
    const made = await setup({ wrap: countingReads(reads) });
    await render(
      <StrictMode>
        <AddHostDialog shell={made.app} identities={[]} mode="sshConfig" onClose={() => {}} />
      </StrictMode>,
    );
    await expect.element(readButton()).toBeVisible();
    expect(reads).toEqual([]);
    await readConfig();
    await expect.element(row("prompt → alice@prompt.test:22")).toBeVisible();
    expect(reads).toEqual([1]);
  });

  it("lists each alias with user@host:port and IdentityFile, and an added one disabled", async () => {
    const made = await setup({
      saved: [
        // At kbd's address, under another name and as another user.
        { label: "keyboard", address: "KBD.test", tags: [], settings: { user: "carol" } },
        { label: "changed", address: "elsewhere.test", tags: [], settings: {} },
      ],
    });
    await open(made, { mode: "sshConfig" });
    await readConfig();
    await expect.element(page.getByText("4 hosts in ~/.ssh/config on This computer")).toBeVisible();
    await expect.element(row("prompt → alice@prompt.test:22")).not.toBeDisabled();
    await expect
      .element(page.getByText("IdentityFile ~/.ssh/id_ed25519", { exact: true }))
      .toBeVisible();
    await expect
      .element(page.getByText("IdentityFile ~/.ssh/kbd_ed25519 and 1 more"))
      .toBeVisible();
    const kbd = row("kbd → bob@kbd.test:22");
    await expect.element(kbd).toHaveAttribute("aria-disabled", "true");
    await expect.element(kbd).toHaveAccessibleDescription("Already added as keyboard");
    await expect.element(page.getByText("Already added as keyboard")).toBeVisible();
    // Its user and keys are the defaults, shown as ssh -G resolved them.
    const changed = row("changed → me@changed.test:22");
    await expect
      .element(
        page
          .getByRole("listitem")
          .filter({ hasText: "changed → me@changed.test:22" })
          .getByText("IdentityFile ~/.ssh/id_rsa and 2 more", { exact: true }),
      )
      .toBeVisible();
    await expect.element(changed).toHaveAttribute("aria-disabled", "true");
    await expect.element(changed).toHaveAccessibleDescription("Already added");
    const legacy = row("legacy → root@legacy.test:22");
    await expect.element(legacy).toHaveAttribute("aria-disabled", "true");
    await expect
      .element(legacy)
      .toHaveAccessibleDescription("Bad configuration option: compresion");
    await expect
      .element(page.getByText("Bad configuration option: compresion", { exact: true }))
      .toBeVisible();
    // A disabled row cannot be chosen, so Import selected stays off.
    await kbd.click({ force: true });
    await expect.element(kbd).not.toBeChecked();
    await expect.element(importButton()).toHaveAttribute("aria-disabled", "true");
    await expect
      .element(importButton())
      .toHaveAccessibleDescription("Select at least one host that is not added yet");
  });

  it("imports 3 hosts without connecting, and says to connect to run preflight", async () => {
    const made = await setup();
    await open(made, { mode: "sshConfig" });
    await readConfig();
    for (const target of [
      "prompt → alice@prompt.test:22",
      "kbd → bob@kbd.test:22",
      "changed → me@changed.test:22",
    ]) {
      // oxlint-disable-next-line no-await-in-loop -- one row after another
      await row(target).click();
    }
    await expect.element(importButton()).toHaveTextContent("Import selected (3)");
    await importButton().click();
    await expect.poll(() => made.closed).toEqual(["closed"]);
    expect(made.toasts).toEqual(["Imported 3 hosts. Connect to run preflight."]);
    const hosts = savedHosts(made);
    expect(hosts.map((h) => h.label).toSorted()).toEqual(["changed", "kbd", "prompt"]);
    const group = made.app.hosts.getSnapshot().view.groups.find((g) => g.name === "SSH config");
    expect(hosts.every((h) => h.group === group?.id)).toBe(true);
    expect(hosts.find((h) => h.label === "kbd")?.settings.identityFiles).toEqual([
      "~/.ssh/kbd_ed25519",
      "~/.ssh/id_ed25519",
    ]);
    // Saved, not connected: no try and no session.
    expect(made.tried).toEqual([]);
    expect(made.opened).toEqual([]);
  });

  it("reports a partial import with each skip and why, and never as a full success", async () => {
    const release: { go?: () => void } = {};
    const made = await setup({ wrap: gated(release) });
    await open(made, { mode: "sshConfig" });
    await readConfig();
    await row("prompt → alice@prompt.test:22").click();
    await row("kbd → bob@kbd.test:22").click();
    // Another window saves a host named prompt after the list was read.
    await made.app.hosts.saveHost({
      label: "prompt",
      address: "elsewhere.test",
      tags: [],
      settings: {},
    });
    await importButton().click();
    await expect.poll(() => release.go).toBeDefined();
    const dialog = page.getByRole("dialog", { name: "Add host" });
    await userEvent.keyboard("{Escape}");
    await dialog.getByRole("button", { name: "Close", exact: true }).click({ force: true });
    dialog
      .element()
      .parentElement!.dispatchEvent(new PointerEvent("pointerdown", { bubbles: true }));
    expect(made.closed).toEqual([]);
    release.go?.();
    const report = page.getByRole("alert");
    await expect
      .element(
        report.getByText("Imported 1 of 2 hosts; 1 skipped. Connect to run preflight.", {
          exact: true,
        }),
      )
      .toBeVisible();
    await expect
      .element(report.getByRole("list", { name: "Skipped hosts" }))
      .toHaveTextContent("prompt: already saved");
    expect(made.toasts).toEqual([]);
    expect(made.closed).toEqual([]);
    // The list, read again, marks both as added; nothing is left chosen.
    await expect.element(row("kbd → bob@kbd.test:22")).toHaveAttribute("aria-disabled", "true");
    await expect.element(importButton()).toHaveAttribute("aria-disabled", "true");
    expect(made.tried).toEqual([]);
    expect(made.opened).toEqual([]);
  });

  it("says why ~/.ssh/config could not be read, and reads it again on request", async () => {
    let fails = true;
    const made = await setup({
      wrap: (client) => ({
        ...client,
        sshConfigPreview: async () => {
          if (fails) throw new Error("ssh -G: /home/me/.ssh/config line 3: Bad Match");
          return client.sshConfigPreview();
        },
      }),
    });
    await open(made, { mode: "sshConfig" });
    await readButton().click();
    await expect.element(page.getByText("Could not read ~/.ssh/config")).toBeVisible();
    await expect.element(page.getByText(/line 3: Bad Match/)).toBeVisible();
    fails = false;
    await page.getByRole("button", { name: "Read again" }).click();
    await expect.element(row("prompt → alice@prompt.test:22")).toBeVisible();
  });
});

/** A client whose SSH config import waits until `release` is called. */
const gated = (release: { go?: () => void }) => (client: HostsClient) => ({
  ...client,
  importSshConfig: async (token: number, chosen: readonly number[]) => {
    await new Promise<void>((resolve) => {
      release.go = resolve;
    });
    return client.importSshConfig(token, chosen);
  },
});

/** `n` skips, `h1: reason 1` on. */
const skips = (n: number) =>
  Array.from({ length: n }, (_, at) => ({ alias: `h${at + 1}`, reason: `reason ${at + 1}` }));

describe("An import under way", () => {
  it("keeps the dialog on its mode until the import ends", async () => {
    const release: { go?: () => void } = {};
    const made = await setup({ wrap: gated(release) });
    await open(made, { mode: "sshConfig" });
    await readConfig();
    await row("kbd → bob@kbd.test:22").click();
    await importButton().click();
    await expect.poll(() => release.go).toBeDefined();
    // Neither a click nor the arrows leave it while it saves.
    await expect.element(tab("Create connection")).toHaveAttribute("aria-disabled", "true");
    await tab("Create connection").click({ force: true });
    await tab("Import from SSH config").click({ force: true });
    await userEvent.keyboard("{Home}");
    await expect.element(tab("Import from SSH config")).toHaveAttribute("aria-selected", "true");
    await expect
      .element(page.getByRole("textbox", { name: "Quick connect" }))
      .not.toBeInTheDocument();
    release.go?.();
    await expect.poll(() => made.closed).toEqual(["closed"]);
    expect(made.toasts).toEqual(["Imported 1 host. Connect to run preflight."]);
  });

  it.each([false, true])(
    "warns when a visible import may be lost after a crash (finalizing=%s)",
    async (finalizing) => {
      const warning =
        "The updated host list is visible, but the changes may be lost after a crash.";
      let refreshStarted = false;
      let holdRefresh = false;
      let release!: () => void;
      const refresh = new Promise<void>((resolve) => {
        release = resolve;
      });
      const made = await setup({
        wrap: (client) => ({
          ...client,
          async list() {
            if (holdRefresh) {
              refreshStarted = true;
              await refresh;
            }
            return client.list();
          },
          async importSshConfig(token, chosen, onFinalizing) {
            if (finalizing) onFinalizing?.();
            const done = await client.importSshConfig(token, chosen);
            holdRefresh = true;
            return { ...done, durabilityWarning: warning };
          },
        }),
      });
      await open(made, { mode: "sshConfig" });
      await readConfig();
      await row("kbd → bob@kbd.test:22").click();
      await importButton().click();
      const report = page.getByRole("alert");
      await expect.element(report.getByText(warning, { exact: true })).toBeVisible();
      await expect
        .element(report.getByText("1 of 1 host added; 0 skipped.", { exact: true }))
        .toBeVisible();
      expect(made.app.hosts.getSnapshot().notice).toContain(warning);
      expect(made.toasts).toEqual([]);
      expect(made.closed).toEqual([]);
      // The reply carries the list at its revision: no refresh is needed.
      expect(refreshStarted).toBe(false);
      await expect.element(page.getByRole("button", { name: "Cancel" })).toBeEnabled();
      await userEvent.keyboard("{Escape}");
      expect(made.closed).toEqual(["closed"]);
      release();
      await expect
        .poll(() => made.app.hosts.getSnapshot().view.hosts.some((h) => h.label === "kbd"))
        .toBe(true);
    },
  );

  it("keeps Read disabled during the next foreground save after recovering a preview", async () => {
    let release!: () => void;
    let writes = 0;
    const made = await setup({
      wrap: (client) => ({
        ...client,
        async importSshConfig(token, chosen, onFinalizing) {
          if (++writes === 1) onFinalizing?.();
          await new Promise<void>((resolve) => {
            release = resolve;
          });
          return client.importSshConfig(token, chosen);
        },
      }),
    });
    const first = await open(made, { mode: "sshConfig" });
    await readConfig();
    await row("kbd → bob@kbd.test:22").click();
    await importButton().click();
    await userEvent.keyboard("{Escape}");
    await first.unmount();
    release();
    await expect.poll(() => made.toasts).toEqual(["Imported 1 host. Connect to run preflight."]);
    await open(made, { mode: "sshConfig" });
    await row("prompt → alice@prompt.test:22").click();
    await importButton().click();
    const read = page.getByRole("button", { name: "Read ~/.ssh/config" });
    await expect.element(read).toHaveAttribute("aria-disabled", "true");
    await read.click({ force: true });
    release();
    await expect.poll(() => made.closed).toEqual(["closed", "closed"]);
    expect(writes).toBe(2);
  });

  it("reports a delayed complete three-host import once after Add host closes", async () => {
    let release!: () => void;
    const made = await setup({
      wrap: (client) => ({
        ...client,
        async importSshConfig(token, chosen, onFinalizing) {
          onFinalizing?.();
          await new Promise<void>((resolve) => {
            release = resolve;
          });
          return client.importSshConfig(token, chosen);
        },
      }),
    });
    const first = await open(made, { mode: "sshConfig" });
    await readConfig();
    await row("prompt → alice@prompt.test:22").click();
    await row("kbd → bob@kbd.test:22").click();
    await row("changed → me@changed.test:22").click();
    await importButton().click();
    await userEvent.keyboard("{Escape}");
    await first.unmount();
    release();
    await expect.poll(() => made.toasts).toEqual(["Imported 3 hosts. Connect to run preflight."]);
    await open(made, { mode: "sshConfig" });
    expect(made.toasts).toHaveLength(1);
  });

  it.each(["partial", "failed"])(
    "can close a finalizing import and recover its %s result",
    async (outcome) => {
      let release!: () => void;
      const waiting = new Promise<void>((resolve) => {
        release = resolve;
      });
      let writes = 0;
      const made = await setup({
        wrap: (client) => ({
          ...client,
          importSshConfig: async (token, chosen, onFinalizing) => {
            writes += 1;
            onFinalizing?.();
            await waiting;
            if (outcome === "failed") throw new Error("rename failed");
            return client.importSshConfig(token, chosen);
          },
        }),
      });
      const first = await open(made, { mode: "sshConfig" });
      await readConfig();
      await row("kbd → bob@kbd.test:22").click();
      await row("prompt → alice@prompt.test:22").click();
      await made.app.hosts.saveHost({
        label: "prompt",
        address: "elsewhere.test",
        tags: [],
        settings: {},
      });
      await importButton().click();
      await expect
        .element(page.getByRole("status").filter({ hasText: "still finalizing" }))
        .toBeVisible();
      await userEvent.keyboard("{Escape}");
      expect(made.closed).toEqual(["closed"]);
      await first.unmount();
      await open(made, { mode: "sshConfig" });
      await expect.element(importButton()).toHaveAttribute("aria-disabled", "true");
      await expect(made.app.hosts.importSshConfig(1, [0])).rejects.toThrow("still finalizing");
      release();
      const expected = outcome === "failed" ? "rename failed" : "prompt: already saved";
      await expect
        .poll(() =>
          page
            .getByRole("alert")
            .all()
            .map((item) => item.element().textContent)
            .join(" "),
        )
        .toContain(expected);
      expect(made.app.hosts.getSnapshot().notice).toContain(
        outcome === "failed" ? "rename failed" : "already saved",
      );
      expect(writes).toBe(1);
      expect(made.closed).toEqual(["closed"]);
    },
  );

  it.each(["success", "failure"])(
    "can dismiss and recover a file import started during SSH finalization (%s)",
    async (outcome) => {
      let finishSsh!: () => void;
      const ssh = new Promise<void>((resolve) => {
        finishSsh = resolve;
      });
      let finishFile!: () => void;
      const file = new Promise<void>((resolve) => {
        finishFile = resolve;
      });
      let writes = 0;
      const made = await setup({
        wrap: (client) => ({
          ...client,
          async importSshConfig(token, chosen, finalizing) {
            finalizing?.();
            await ssh;
            return client.importSshConfig(token, chosen);
          },
          async importFrom(kind) {
            writes += 1;
            await file;
            if (outcome === "failure") throw new Error("file write failed");
            return client.importFrom(kind);
          },
        }),
      });
      const first = await open(made, { mode: "sshConfig" });
      await readConfig();
      await row("kbd → bob@kbd.test:22").click();
      await importButton().click();
      await expect
        .element(page.getByRole("status").filter({ hasText: "still finalizing" }))
        .toBeVisible();
      await tab("File or cloud").click();
      const source = page.getByRole("button", { name: /MobaXterm/ });
      await source.click();
      await expect.poll(() => writes).toBe(1);
      await expect.element(page.getByText(/You can close this dialog/)).toBeVisible();
      await page.getByRole("button", { name: "Done", exact: true }).click();
      expect(made.closed).toEqual(["closed"]);
      await first.unmount();
      const reopened = await open(made, { mode: "fileOrCloud" });
      await expect.element(source).toHaveAttribute("aria-disabled", "true");
      finishSsh();
      await expect.poll(() => made.app.hosts.getSnapshot().sshImport?.kind).toBe("complete");
      await userEvent.keyboard("{Escape}");
      expect(made.closed).toEqual(["closed", "closed"]);
      await reopened.unmount();
      finishFile();
      await expect
        .poll(() => made.app.hosts.getSnapshot().backgroundImport?.kind)
        .toBe(outcome === "failure" ? "failed" : "report");
      await open(made, { mode: "fileOrCloud" });
      const pattern = outcome === "failure" ? /file write failed/ : /Imported.*MobaXterm/;
      await expect.element(page.getByText(pattern)).toBeVisible();
      expect(made.app.hosts.getSnapshot().notice).toMatch(pattern);
      expect(made.app.hosts.getSnapshot().sshImport?.kind).toBe("complete");
      expect(writes).toBe(1);
    },
  );

  it("keeps the dialog on File or cloud while a cloud import saves", async () => {
    const release: { go?: () => void } = {};
    const made = await setup({
      wrap: (client) => ({
        ...client,
        cloudImport: async (token) => {
          await new Promise<void>((resolve) => {
            release.go = resolve;
          });
          return client.cloudImport(token);
        },
      }),
    });
    await open(made, { mode: "fileOrCloud" });
    await page.getByRole("button", { name: "List" }).click();
    await page.getByRole("button", { name: "Import", exact: true }).click();
    await expect.poll(() => release.go).toBeDefined();
    await expect.element(tab("Create connection")).toHaveAttribute("aria-disabled", "true");
    await tab("Import from SSH config").click({ force: true });
    await expect.element(tab("File or cloud")).toHaveAttribute("aria-selected", "true");
    release.go?.();
    await expect.poll(() => made.closed).toEqual(["closed"]);
  });

  it("asks before an import that saved drops a draft in Create connection", async () => {
    const made = await setup();
    await open(made);
    await page.getByRole("textbox", { name: "Quick connect" }).fill("vinh@build.internal");
    await tab("Import from SSH config").click();
    await readConfig();
    await row("kbd → bob@kbd.test:22").click();
    await importButton().click();
    await expect.element(page.getByText("Discard unsaved input?")).toBeVisible();
    expect(made.toasts).toEqual(["Imported 1 host. Connect to run preflight."]);
    expect(made.closed).toEqual([]);
    // Keep editing goes back to the list as it is now, and the draft stays.
    await page.getByRole("button", { name: "Keep editing" }).click();
    await expect.element(row("kbd → bob@kbd.test:22")).toHaveAttribute("aria-disabled", "true");
    await tab("Create connection").click();
    await expect
      .element(page.getByRole("textbox", { name: "Quick connect" }))
      .toHaveValue("vinh@build.internal");
    expect(made.closed).toEqual([]);
  });

  it("asks before a cloud import drops a draft, and closes on Discard", async () => {
    const made = await setup();
    await open(made);
    await page.getByRole("textbox", { name: "Quick connect" }).fill("vinh@build.internal");
    await tab("File or cloud").click();
    await page.getByRole("button", { name: "List" }).click();
    await expect.element(page.getByText("web-1 203.0.113.7 (nyc3)")).toBeVisible();
    await page.getByRole("button", { name: "Import", exact: true }).click();
    await expect.element(page.getByText("Discard unsaved input?")).toBeVisible();
    expect(made.closed).toEqual([]);
    await page.getByRole("button", { name: "Discard" }).click();
    expect(made.closed).toEqual(["closed"]);
    expect(
      savedHosts(made)
        .map((h) => h.label)
        .toSorted(),
    ).toEqual(["db-1", "web-1"]);
  });

  it("asks before Cancel in SSH config drops a draft", async () => {
    const made = await setup();
    await open(made);
    await page.getByRole("textbox", { name: "Quick connect" }).fill("vinh@build.internal");
    await tab("Import from SSH config").click();
    await page.getByRole("button", { name: "Cancel", exact: true }).click();
    await expect.element(page.getByText("Discard unsaved input?")).toBeVisible();
    expect(made.closed).toEqual([]);
    await page.getByRole("button", { name: "Keep editing" }).click();
    await tab("Create connection").click();
    await expect
      .element(page.getByRole("textbox", { name: "Quick connect" }))
      .toHaveValue("vinh@build.internal");
    await tab("Import from SSH config").click();
    await page.getByRole("button", { name: "Cancel", exact: true }).click();
    await page.getByRole("button", { name: "Discard" }).click();
    expect(made.closed).toEqual(["closed"]);
  });

  it("asks before Done in File or cloud drops a draft, a port alone counting", async () => {
    const made = await setup();
    await open(made);
    await page.getByRole("textbox", { name: "Port" }).fill("2222");
    await tab("File or cloud").click();
    await page.getByRole("button", { name: "Done", exact: true }).click();
    await expect.element(page.getByText("Discard unsaved input?")).toBeVisible();
    expect(made.closed).toEqual([]);
    await page.getByRole("button", { name: "Discard" }).click();
    expect(made.closed).toEqual(["closed"]);
  });

  it("closes on Cancel in SSH config at once with nothing typed", async () => {
    const made = await setup();
    await open(made, { mode: "sshConfig" });
    await page.getByRole("button", { name: "Cancel", exact: true }).click();
    expect(made.closed).toEqual(["closed"]);
  });

  it("closes on Done in File or cloud at once with nothing typed", async () => {
    const made = await setup();
    await open(made, { mode: "fileOrCloud" });
    await page.getByRole("button", { name: "Done", exact: true }).click();
    expect(made.closed).toEqual(["closed"]);
  });

  it("leaves Escape's question to be answered when an import under way saves", async () => {
    const release: { go?: () => void } = {};
    const made = await setup({ wrap: gated(release) });
    await open(made);
    await page.getByRole("textbox", { name: "Quick connect" }).fill("vinh@build.internal");
    await tab("Import from SSH config").click();
    await readConfig();
    await row("kbd → bob@kbd.test:22").click();
    await importButton().click();
    await expect.poll(() => release.go).toBeDefined();
    await userEvent.keyboard("{Escape}");
    await expect.element(page.getByText("Discard unsaved input?")).toBeVisible();
    await expect
      .element(page.getByRole("button", { name: "Discard" }))
      .toHaveAttribute("aria-disabled", "true");
    release.go?.();
    await expect.poll(() => made.toasts).toEqual(["Imported 1 host. Connect to run preflight."]);
    // Saved, and still asking: the import's end does not answer for the user.
    expect(savedHosts(made).map((h) => h.label)).toEqual(["kbd"]);
    await expect.element(page.getByText("Discard unsaved input?")).toBeVisible();
    expect(made.closed).toEqual([]);
    await page.getByRole("button", { name: "Keep editing" }).click();
    await expect.element(row("kbd → bob@kbd.test:22")).toHaveAttribute("aria-disabled", "true");
    expect(made.closed).toEqual([]);
    await userEvent.keyboard("{Escape}");
    await page.getByRole("button", { name: "Discard" }).click();
    expect(made.closed).toEqual(["closed"]);
  });

  it("lets every skip be read, the ones past ten behind a disclosure", async () => {
    let told = 12;
    const made = await setup({
      wrap: (client) => ({
        ...client,
        importSshConfig: async (token, chosen) => {
          const done = await client.importSshConfig(token, chosen);
          return {
            ...done,
            result: { ...done.result, skipped: skips(told), skippedCount: told },
          };
        },
      }),
    });
    await open(made, { mode: "sshConfig" });
    await readConfig();
    await row("kbd → bob@kbd.test:22").click();
    await importButton().click();
    const report = page.getByRole("alert");
    const listed = report.getByRole("list", { name: "Skipped hosts" }).getByRole("listitem");
    await expect.poll(() => listed.elements()).toHaveLength(10);
    const more = report.getByText("2 more skipped", { exact: true });
    await more.click();
    await expect.element(report.getByText("h11: reason 11")).toBeVisible();
    await expect.element(report.getByText("h12: reason 12")).toBeVisible();
    // Past the 50 another client's import lists, an SSH config import
    // still lists every skip.
    told = 1234;
    await row("prompt → alice@prompt.test:22").click();
    await importButton().click();
    // The disclosure stays open as the user left it.
    await expect.element(report.getByText("1,224 more skipped", { exact: true })).toBeVisible();
    await expect.element(report.getByText("h1234: reason 1234")).toBeVisible();
    await expect.element(report.getByText(/not listed/)).not.toBeInTheDocument();
  });
});

describe("File or cloud", () => {
  it("imports another client's file and keeps its report, skips and all, without connecting", async () => {
    const made = await setup();
    await open(made, { mode: "fileOrCloud" });
    await page.getByRole("button", { name: "MobaXterm (.ini, .mxtsessions)…" }).click();
    await expect
      .element(page.getByRole("alert"))
      .toHaveTextContent(
        "Imported 1 host from MobaXterm; skipped 1: desk (a RDP session, not SSH)",
      );
    expect(savedHosts(made).map((h) => h.label)).toEqual(["moba-web"]);
    expect(made.tried).toEqual([]);
    expect(made.opened).toEqual([]);
  });

  it("says nothing when no file was picked", async () => {
    const made = await setup({ wrap: (client) => ({ ...client, importFrom: async () => null }) });
    await open(made, { mode: "fileOrCloud" });
    await page.getByRole("button", { name: "A CSV file…" }).click();
    await expect.element(page.getByRole("button", { name: "A CSV file…" })).not.toBeDisabled();
    await expect.element(page.getByRole("alert")).not.toBeInTheDocument();
    await expect.element(page.getByRole("status")).not.toBeInTheDocument();
  });

  it("closes while a file read hangs, and reports the import's time-out after", async () => {
    let expire!: () => void;
    const expired = new Promise<void>((resolve) => {
      expire = resolve;
    });
    let reads = 0;
    const made = await setup({
      wrap: (client) => ({
        ...client,
        // A file on a stalled mount: the backend fails the import at its
        // deadline, with nothing saved.
        async importFrom() {
          reads += 1;
          await expired;
          throw new Error("the import took longer than 30 s: nothing was saved");
        },
      }),
    });
    const first = await open(made, { mode: "fileOrCloud" });
    const source = page.getByRole("button", { name: "A CSV file…" });
    await source.click();
    await expect.poll(() => reads).toBe(1);
    await expect.element(page.getByText(/You can close this dialog/)).toBeVisible();
    await expect
      .element(page.getByRole("button", { name: "Done", exact: true }))
      .not.toHaveAttribute("aria-disabled", "true");
    await userEvent.keyboard("{Escape}");
    expect(made.closed).toEqual(["closed"]);
    await first.unmount();
    // Reopened while it runs: no second import starts.
    const reopened = await open(made, { mode: "fileOrCloud" });
    await expect.element(source).toHaveAttribute("aria-disabled", "true");
    await page.getByRole("button", { name: "Done", exact: true }).click();
    expect(made.closed).toEqual(["closed", "closed"]);
    await reopened.unmount();
    expire();
    await expect.poll(() => made.app.hosts.getSnapshot().backgroundImport?.kind).toBe("failed");
    expect(made.app.hosts.getSnapshot().notice).toMatch(/nothing was saved/);
    await open(made, { mode: "fileOrCloud" });
    await expect.element(page.getByText(/nothing was saved/)).toBeVisible();
    await expect.element(source).not.toHaveAttribute("aria-disabled", "true");
    expect(savedHosts(made)).toEqual([]);
    expect(reads).toBe(1);
  });

  it("closes while an accepted cloud import saves, and keeps its report after", async () => {
    let finish!: () => void;
    const finished = new Promise<void>((resolve) => {
      finish = resolve;
    });
    let saves = 0;
    const made = await setup({
      wrap: (client) => ({
        ...client,
        // The host store is held: the save does not answer until released.
        cloudImport: async (token) => {
          saves += 1;
          await finished;
          return client.cloudImport(token);
        },
      }),
    });
    const first = await open(made, { mode: "fileOrCloud" });
    await page.getByRole("button", { name: "List" }).click();
    await page.getByRole("button", { name: "Import", exact: true }).click();
    await expect.poll(() => saves).toBe(1);
    await expect.element(page.getByText(/You can close this dialog/)).toBeVisible();
    await expect
      .element(page.getByRole("button", { name: "Done", exact: true }))
      .not.toHaveAttribute("aria-disabled", "true");
    await userEvent.keyboard("{Escape}");
    expect(made.closed).toEqual(["closed"]);
    await first.unmount();
    // Reopened while it saves: no second import starts, and Done closes.
    const reopened = await open(made, { mode: "fileOrCloud" });
    await expect
      .element(page.getByRole("button", { name: "A CSV file…" }))
      .toHaveAttribute("aria-disabled", "true");
    await page.getByRole("button", { name: "Done", exact: true }).click();
    expect(made.closed).toEqual(["closed", "closed"]);
    await reopened.unmount();
    finish();
    await expect.poll(() => made.app.hosts.getSnapshot().backgroundImport?.kind).toBe("report");
    expect(made.app.hosts.getSnapshot().notice).toMatch(/Imported 2 hosts from AWS EC2/);
    expect(savedHosts(made).map((h) => h.label)).toEqual(expect.arrayContaining(["web-1", "db-1"]));
    await open(made, { mode: "fileOrCloud" });
    await expect.element(page.getByText(/Imported 2 hosts from AWS EC2/)).toBeVisible();
    expect(saves).toBe(1);
  });

  it("shows every list a cloud preview has, saves nothing until accepted, and sets no prod tag", async () => {
    const made = await setup({
      saved: [{ label: "old-web", address: "198.51.100.1", tags: ["cloud-gone"], settings: {} }],
      wrap: (client) => ({
        ...client,
        cloudPreview: async (ask) => {
          const listed = await client.cloudPreview(ask);
          return {
            ...listed,
            moved: [{ label: "api", from: "198.51.100.2", to: "198.51.100.3" }],
            back: ["old-web"],
            gone: ["cache"],
            counts: { ...listed.counts, moved: 1, back: 1, gone: 1 },
          };
        },
      }),
    });
    await open(made, { mode: "fileOrCloud" });
    await page.getByRole("button", { name: "Provider" }).click();
    await page.getByRole("option", { name: "DigitalOcean (doctl)" }).click();
    await expect.element(page.getByText(/^Context \(blank/)).toBeVisible();
    await page.getByRole("button", { name: "List" }).click();
    await expect.element(page.getByText("Ran /usr/local/bin/doctl for b6fc48a1.")).toBeVisible();
    const lists = page.getByRole("region", { name: "What the import would do" });
    await expect.element(lists.getByText("web-1 203.0.113.7 (nyc3)")).toBeVisible();
    await expect.element(lists.getByText("api: 198.51.100.2 → 198.51.100.3")).toBeVisible();
    await expect.element(lists.getByText("old-web", { exact: true })).toBeVisible();
    await expect.element(lists.getByText("cache", { exact: true })).toBeVisible();
    await expect
      .element(lists.getByText(/meta: 169\.254\.169\.254 is not an address/))
      .toBeVisible();
    expect(savedHosts(made).map((h) => h.label)).toEqual(["old-web"]);
    await page.getByRole("button", { name: "Import", exact: true }).click();
    await expect.poll(() => made.closed).toEqual(["closed"]);
    const hosts = savedHosts(made);
    expect(hosts.map((h) => h.label).toSorted()).toEqual(["db-1", "old-web", "web-1"]);
    expect(hosts.some((h) => h.tags.includes("prod"))).toBe(false);
    expect(made.app.hosts.getSnapshot().notice).toContain("Imported 2 hosts from DigitalOcean");
    expect(made.tried).toEqual([]);
    expect(made.opened).toEqual([]);
  });

  it("says what the CLI said when it fails", async () => {
    const made = await setup();
    await open(made, { mode: "fileOrCloud" });
    await page.getByRole("textbox", { name: /^Profile/ }).fill("broken");
    await page.getByRole("button", { name: "List" }).click();
    await expect.element(page.getByText(/Unable to authenticate you/)).toBeVisible();
    await expect
      .element(page.getByRole("button", { name: "Import", exact: true }))
      .not.toBeInTheDocument();
  });

  it("drops a preview once what is asked changes", async () => {
    const made = await setup();
    await open(made, { mode: "fileOrCloud" });
    await page.getByRole("button", { name: "List" }).click();
    await expect.element(page.getByText("web-1 203.0.113.7 (nyc3)")).toBeVisible();
    await page.getByRole("textbox", { name: /^Profile/ }).fill("staging");
    await expect
      .element(page.getByRole("button", { name: "Import", exact: true }))
      .not.toBeInTheDocument();
    await expect.element(page.getByText("web-1 203.0.113.7 (nyc3)")).not.toBeInTheDocument();
  });
});
