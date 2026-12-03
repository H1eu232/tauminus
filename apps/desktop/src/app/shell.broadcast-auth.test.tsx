// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later
// Broadcast at authentication prompts, against the fake shell's real screens:
// no getter is mocked, so each test proves one rule of ADR 0012 on its own.
import { afterEach, describe, expect, it, vi } from "vitest";
import { render } from "vitest-browser-react";
import { HOME_TERMINAL } from "@/features/workspace/workspace.ts";
import { paneIds } from "@/features/workspace/layout.ts";
import { PaneTree } from "@/features/workspace/PaneTree.tsx";
import { fakeSessions } from "@/ipc/fake.ts";
import { fakeHosts } from "@/ipc/fake-hosts.ts";
import { fakeSnippets } from "@/ipc/fake-snippets.ts";
import { fakeVault } from "@/ipc/fake-vault.ts";
import { AppShell } from "./shell.ts";

const shells: AppShell[] = [];
afterEach(() => {
  for (const app of shells.splice(0)) app.dispose();
  vi.useRealTimers();
});

async function twoPanes() {
  const app = new AppShell({
    sessions: fakeSessions,
    hosts: fakeHosts(),
    vault: fakeVault(),
    snippets: fakeSnippets(() => []),
    userAgent: "test",
    storage: localStorage,
    root: document.documentElement,
    clipboard: undefined,
  });
  shells.push(app);
  app.workspace.newTab(HOME_TERMINAL);
  app.commands.run("pane.splitRight");
  const [left, right] = paneIds(app.workspace.activeTab!.root);
  await render(
    <div style={{ width: 1200, height: 800 }}>
      <PaneTree
        workspace={app.workspace}
        tab={app.workspace.activeTab!}
        broadcast={app.broadcast}
      />
    </div>,
  );
  const one = app.workspace.terminal(left!)!;
  const two = app.workspace.terminal(right!)!;
  for (const pane of [one, two]) {
    // oxlint-disable-next-line no-await-in-loop -- each pane starts on its own
    await vi.waitFor(() =>
      expect(pane.terminal.buffer.active.getLine(0)?.translateToString()).toContain("$"),
    );
  }
  return { app, one, two };
}
/** Starts the broadcast, and proves the command ran: a negative assertion must not pass because it was unavailable. */
function broadcastTab(app: AppShell) {
  expect(app.commands.run("broadcast.tab")).toEqual({ status: "ran" });
}
const write = (
  pane: { terminal: { write: (s: string, done: () => void) => void } },
  text: string,
) =>
  new Promise<void>((resolve) => {
    pane.terminal.write(text, resolve);
  });

describe("broadcast at authentication prompts", () => {
  it("keeps a password typed at the source's real sudo prompt in that pane", async () => {
    const { app, one, two } = await twoPanes();
    one.terminal.input("sudo\r");
    await vi.waitFor(() => expect(one.atSecretPrompt).toBe(true));
    broadcastTab(app);
    const typed = vi.spyOn(two, "typeShared");
    for (const key of "hunter2\r") one.terminal.input(key);
    expect(typed).not.toHaveBeenCalled();
  });

  it("keeps the rest of a secret local once a * echo hides the prompt", async () => {
    const { app, one, two } = await twoPanes();
    await write(one, "\r\n[sudo] password for me: ");
    broadcastTab(app);
    vi.spyOn(one, "type").mockImplementation(() => {});
    const typed = vi.spyOn(two, "typeShared");
    one.terminal.input("h");
    await write(one, "*");
    await write(one, " no longer reads as a prompt");
    one.terminal.input("u");
    expect(typed).not.toHaveBeenCalled();
  });

  it("ends a pane's latch when its prompt goes away without Enter", async () => {
    const { app, one, two } = await twoPanes();
    await write(one, "\r\n[sudo] password for me: ");
    broadcastTab(app);
    one.terminal.input("p");
    await write(one, "\r\nsudo: timed out reading password\r\n$ ");
    expect(one.atSecretPrompt).toBe(false);
    const toOne = vi.spyOn(one, "typeShared");
    two.terminal.input("l");
    expect(toOne).toHaveBeenCalledWith("l");
    const toTwo = vi.spyOn(two, "typeShared");
    one.terminal.input("s");
    expect(toTwo).toHaveBeenCalledWith("s");
  });

  it("does not take a shell prompt in a folder named secrets for a password prompt", async () => {
    const { app, one, two } = await twoPanes();
    await write(two, "\r\n~/k8s/secrets> ");
    broadcastTab(app);
    const toTwo = vi.spyOn(two, "typeShared");
    one.terminal.input("l");
    expect(toTwo).toHaveBeenCalledWith("l");
  });

  it("keeps Ctrl+C at the source's prompt local, and skips a destination at one", async () => {
    const { app, one, two } = await twoPanes();
    one.terminal.input("sudo\r");
    await vi.waitFor(() => expect(one.atSecretPrompt).toBe(true));
    broadcastTab(app);
    const toTwo = vi.spyOn(two, "interrupt");
    one.terminal.input("\u0003");
    expect(toTwo).not.toHaveBeenCalled();
    await vi.waitFor(() => expect(one.atSecretPrompt).toBe(false));
    const toOne = vi.spyOn(one, "interrupt");
    await write(one, "\r\n[sudo] password for me: ");
    two.terminal.input("\u0003");
    expect(toOne).not.toHaveBeenCalled();
  });

  it("holds keys after a password line, so a retry typed ahead stays local", async () => {
    const { app, one, two } = await twoPanes();
    await write(one, "\r\n[sudo] password for me: ");
    broadcastTab(app);
    vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout"] });
    // xterm drains writes on timers, which are fake now: step them 1 ms at a
    // time, well inside the 500 ms hold.
    const step = async (text: string) => {
      const pending = { done: false };
      one.terminal.write(text, () => {
        pending.done = true;
      });
      // oxlint-disable-next-line no-await-in-loop -- one fake millisecond per step
      for (let i = 0; i < 100 && !pending.done; i++) await vi.advanceTimersByTimeAsync(1);
    };
    // Only the screen speaks for the host here, as sudo would: keep the
    // fake shell from running the password as a command.
    vi.spyOn(one, "type").mockImplementation(() => {});
    const typed = vi.spyOn(two, "typeShared");
    one.terminal.input("wrong\r");
    await step("\r\nSorry, try again.\r\n");
    one.terminal.input("right");
    await step("[sudo] password for me: ");
    await vi.advanceTimersByTimeAsync(600);
    one.terminal.input("\r");
    expect(typed).not.toHaveBeenCalled();
  });

  it("reports each kind of skip at most every 2 s, each on its own clock", async () => {
    const { app, one, two } = await twoPanes();
    two.terminal.input("sudo\r");
    await vi.waitFor(() => expect(two.atSecretPrompt).toBe(true));
    broadcastTab(app);
    const notes = vi.spyOn(app.hosts, "notify");
    let now = 10_000;
    const clock = vi.spyOn(Date, "now").mockImplementation(() => now);
    one.terminal.input("a");
    one.terminal.input("b");
    now += 1999;
    one.terminal.input("c");
    now += 1;
    one.terminal.input("d");
    clock.mockRestore();
    expect(notes.mock.calls.map(([message]) => message)).toEqual([
      expect.stringContaining("waiting for authentication"),
      expect.stringContaining("waiting for authentication"),
    ]);
  });
});
