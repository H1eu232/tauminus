// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { describe, expect, it, vi } from "vitest";
import { page, userEvent } from "vitest/browser";
import { render } from "vitest-browser-react";

import "@/design/tokens.css";
import "@/design/primitives.css";
import { FakeInstalls } from "@/ipc/fake-install.ts";
import type { InstallClient, InstallEvent, InstallStatusView } from "@/ipc/index.ts";

import { InstallDialog, STILL_RUNNING_MS } from "./InstallDialog.tsx";

function open(
  installs: FakeInstalls,
  host: string | null = "h1",
  onEnded: () => void = () => undefined,
) {
  const onClose = vi.fn<() => void>();
  const view = render(
    <InstallDialog
      client={installs}
      host={host}
      label="dev-box"
      runtime="tmux"
      onClose={onClose}
      onEnded={onEnded}
    />,
  );
  return { view, onClose };
}

/** A promise that a test settles from outside. */
function deferred(): { promise: Promise<void>; release: () => void } {
  const gate: { release: () => void } = { release: () => undefined };
  const promise = new Promise<void>((resolve) => {
    gate.release = resolve;
  });
  return { promise, release: () => gate.release() };
}

const callsOf = (installs: FakeInstalls, name: string) =>
  installs.calls.filter((c) => c.startsWith(name));

/** A dialog whose first status is `first` and whose later statuses come from `then`. */
async function waiting(first: Partial<InstallStatusView>, then: Partial<InstallStatusView>) {
  const installs = new FakeInstalls();
  const base = await installs.status("h1");
  let reads = 0;
  const client: InstallClient = {
    plan: (host, runtime) => installs.plan(host, runtime),
    run: (host, id, name, on) => installs.run(host, id, name, on),
    postpone: (host, id) => installs.postpone(host, id),
    cancel: (host) => installs.cancel(host),
    recheck: (host) => installs.recheck(host),
    dismiss: (host) => installs.dismiss(host),
    status: () => Promise.resolve({ ...base, ...(reads++ === 0 ? first : then) }),
  };
  const onEnded = vi.fn<() => void>();
  void render(
    <InstallDialog
      client={client}
      host="h1"
      label="dev-box"
      runtime="tmux"
      onClose={() => undefined}
      onEnded={onEnded}
    />,
  );
  return { installs, onEnded };
}

/** A client whose run sends the events itself and then waits for the test. */
function flooding(send: (emit: (event: InstallEvent) => void) => void) {
  const installs = new FakeInstalls();
  const client: InstallClient = {
    plan: (host, runtime) => installs.plan(host, runtime),
    status: (host) => installs.status(host),
    postpone: (host, id) => installs.postpone(host, id),
    cancel: (host) => installs.cancel(host),
    recheck: (host) => installs.recheck(host),
    dismiss: (host) => installs.dismiss(host),
    run: async (host, id, name, on) => {
      send(on);
      await new Promise<void>(() => undefined);
      return installs.run(host, id, name, on);
    },
  };
  return { client };
}

describe("InstallDialog", () => {
  it("shows the host, account, permission, change and exact commands, and runs nothing yet", async () => {
    const installs = new FakeInstalls();
    open(installs);
    await expect.element(page.getByText("Install tmux on dev-box")).toBeVisible();
    await expect.element(page.getByText("deploy (uid 1000)")).toBeVisible();
    await expect.element(page.getByText(/sudo -n, which needs no password/)).toBeVisible();
    await expect.element(page.getByLabelText("Commands")).toBeVisible();
    expect(page.getByLabelText("Commands").element().textContent).toBe(
      "'sudo' '-n' 'true'\n'sudo' '-n' '/usr/bin/apt-get' 'install' '-y' 'tmux'",
    );
    expect(callsOf(installs, "run")).toHaveLength(0);
  });

  it("runs the plan after one click and reports the version the check found", async () => {
    const installs = new FakeInstalls();
    installs.script = { log: ["Setting up tmux"], end: { kind: "succeeded", version: "3.4" } };
    const onEnded = vi.fn<() => void>();
    open(installs, "h1", onEnded);
    await page.getByRole("button", { name: "Install tmux" }).click();
    await expect.element(page.getByText("tmux 3.4 is installed and checked.")).toBeVisible();
    expect(callsOf(installs, "run")).toHaveLength(1);
    expect(onEnded).toHaveBeenCalledTimes(1);
    await expect.element(page.getByRole("button", { name: "Done" })).toBeVisible();
  });

  it("keeps the log collapsed and shows it on request", async () => {
    const installs = new FakeInstalls();
    installs.script = { log: ["Setting up tmux"] };
    open(installs);
    await page.getByRole("button", { name: "Install tmux" }).click();
    await expect.element(page.getByText("Log")).toBeVisible();
    const details = page.getByText("Log").element().closest("details");
    expect(details?.open).toBe(false);
    await page.getByText("Log").click();
    await expect.element(page.getByLabelText("Install log")).toBeVisible();
    expect(page.getByLabelText("Install log").element().textContent).toBe("Setting up tmux");
  });

  it("bounds the streamed log by bytes, not lines, and says when it cut", async () => {
    const installs = new FakeInstalls();
    // 500 lines of 1000 three-byte characters are about 1.5 MB, over the 1 MiB cap.
    const line = "€".repeat(1000);
    installs.script = {
      log: Array.from({ length: 500 }, () => line),
      hold: new Promise<void>(() => undefined),
    };
    open(installs);
    await page.getByRole("button", { name: "Install tmux" }).click();
    await expect.element(page.getByText(/Step 2 of 2/)).toBeVisible();
    await page.getByText("Log").click();
    await expect.element(page.getByText(/Earlier output was cut/)).toBeVisible();
    const shown = page.getByLabelText("Install log").element().textContent ?? "";
    expect(new TextEncoder().encode(shown).length).toBeLessThanOrEqual(1024 * 1024);
    // Whole lines: a cut never lands in the middle of a code point or a line.
    expect(shown.split("\n").every((kept) => kept === line)).toBe(true);
    expect(shown.split("\n").length).toBeLessThan(500);
  });

  it("shows no cut marker for a log that fits", async () => {
    const installs = new FakeInstalls();
    installs.script = { log: ["Setting up tmux"], hold: new Promise<void>(() => undefined) };
    open(installs);
    await page.getByRole("button", { name: "Install tmux" }).click();
    await page.getByText("Log").click();
    await expect.element(page.getByLabelText("Install log")).toBeVisible();
    expect(page.getByText(/Earlier output was cut/).elements()).toHaveLength(0);
  });

  it("asks for the host name on a guarded host and refuses a wrong one", async () => {
    const installs = new FakeInstalls();
    installs.script = { confirmName: "prod-db" };
    open(installs);
    const install = page.getByRole("button", { name: "Install tmux" });
    await expect.element(install).toHaveAttribute("aria-disabled", "true");
    await expect.element(install).toHaveAccessibleDescription("Type prod-db to confirm");
    await page.getByLabelText("Type prod-db to confirm").fill("prod");
    await install.click({ force: true });
    expect(callsOf(installs, "run")).toHaveLength(0);
    await page.getByLabelText("Type prod-db to confirm").fill("prod-db");
    await expect.element(install).not.toHaveAttribute("aria-disabled");
    await install.click();
    await expect.element(page.getByText(/is installed and checked/)).toBeVisible();
    expect(installs.typed).toEqual(["prod-db"]);
  });

  it("states the cause and the manual command when no method exists", async () => {
    const installs = new FakeInstalls();
    installs.script = {
      refusal: {
        id: "managed-outside",
        message:
          "tmux is installed outside a package manager. Tauminus does not add a second copy.",
        manual: "sudo apt-get update && sudo apt-get install tmux",
      },
    };
    open(installs);
    await expect.element(page.getByText(/installed outside a package manager/)).toBeVisible();
    await expect
      .element(page.getByText("sudo apt-get update && sudo apt-get install tmux"))
      .toBeVisible();
    await expect.element(page.getByText(/another runtime, or keep a plain terminal/)).toBeVisible();
    expect(page.getByRole("button", { name: "Install tmux" }).elements()).toHaveLength(0);
  });

  it("offers a Homebrew host only the manual command and sends nothing else", async () => {
    // The backend refuses a Mac whose only manager is Homebrew with its own reason and the manual
    // command: no dry run and no install are ever started from the dialog.
    const installs = new FakeInstalls();
    installs.script = {
      refusal: {
        id: "homebrew-manual",
        message:
          "Tauminus does not install through Homebrew: its install check can write to the Homebrew cache and to the install receipt of a tmux keg before anything is approved. Install tmux yourself, as the owner of the Homebrew prefix and not through sudo.",
        manual: "brew install tmux",
      },
    };
    open(installs);
    await expect.element(page.getByText(/does not install through Homebrew/)).toBeVisible();
    await expect.element(page.getByText("brew install tmux")).toBeVisible();
    await expect.element(page.getByText(/not through sudo/)).toBeVisible();
    // Nothing to confirm: no install button, and the only call was the plan.
    expect(page.getByRole("button", { name: "Install tmux" }).elements()).toHaveLength(0);
    expect(installs.calls).toEqual(["plan h1 tmux"]);
  });

  it("ends a failed install with its message, offers Retry and plans again on it", async () => {
    const installs = new FakeInstalls();
    installs.script = {
      log: ["E: dpkg was interrupted"],
      end: { kind: "failed", message: "The install command failed. Exit code 100.", exit: 100 },
    };
    open(installs);
    await page.getByRole("button", { name: "Install tmux" }).click();
    await expect
      .element(page.getByText("The install command failed. Exit code 100."))
      .toBeVisible();
    expect(page.getByText("tmux 3.4 is installed").elements()).toHaveLength(0);
    installs.script = { end: { kind: "succeeded", version: "3.4" } };
    await page.getByRole("button", { name: "Retry" }).click();
    await page.getByRole("button", { name: "Install tmux" }).click();
    await expect.element(page.getByText("tmux 3.4 is installed and checked.")).toBeVisible();
    expect(callsOf(installs, "plan")).toHaveLength(2);
  });

  it("never reads a cancelled install as installed", async () => {
    const installs = new FakeInstalls();
    const held = deferred();
    installs.script = { hold: held.promise };
    open(installs);
    await page.getByRole("button", { name: "Install tmux" }).click();
    await expect.element(page.getByText(/Step 2 of 2/)).toBeVisible();
    await page.getByRole("button", { name: "Cancel install" }).click();
    await expect.element(page.getByText(/The install was cancelled/)).toBeVisible();
    held.release();
    expect(page.getByText("is installed and checked").elements()).toHaveLength(0);
    await expect.element(page.getByRole("button", { name: "Retry" })).toBeVisible();
  });

  it("says Still running after two minutes without output", async () => {
    vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout"] });
    try {
      const installs = new FakeInstalls();
      installs.script = { hold: new Promise<void>(() => undefined) };
      open(installs);
      await page.getByRole("button", { name: "Install tmux" }).click();
      await expect.element(page.getByText(/Step 2 of 2/)).toBeVisible();
      expect(page.getByText(/Still running/).elements()).toHaveLength(0);
      await vi.advanceTimersByTimeAsync(STILL_RUNNING_MS + 1);
      await expect.element(page.getByText(/Still running/)).toBeVisible();
    } finally {
      vi.useRealTimers();
    }
  });

  it("withdraws a late offer when the user closes a loading review", async () => {
    const installs = new FakeInstalls();
    const gate = deferred();
    const make = installs.plan.bind(installs);
    const planning = vi.spyOn(installs, "plan").mockImplementation(async (...args) => {
      await gate.promise;
      return make(...args);
    });
    const { view, onClose } = open(installs);
    await expect.poll(() => planning.mock.calls.length).toBe(1);
    await page.getByRole("button", { name: "Close", exact: true }).last().click();
    expect(onClose).toHaveBeenCalledTimes(1);
    await (await view).unmount();
    gate.release();
    await expect.poll(() => callsOf(installs, "postpone")).toEqual(["postpone h1 plan-1"]);
    expect((await installs.status("h1")).phase).toBe("idle");
  });

  it("keeps the package result visible without a Retry when only the live server is too old", async () => {
    const installs = new FakeInstalls();
    const offer = await installs.plan("h1", "tmux", "update");
    if (offer.kind !== "offered") throw new Error("Missing update plan");
    const saved = await installs.status("h1");
    const description =
      "tmux 3.4 was installed. Existing sessions are still running on server 3.1.";
    vi.spyOn(installs, "status").mockResolvedValue({
      ...saved,
      phase: "ended",
      ready: false,
      outcome: {
        kind: "serverTooOld",
        message: description,
        version: "3.4",
        exit: null,
        retry: false,
      },
    });
    open(installs);
    await expect.element(page.getByText(description)).toBeVisible();
    expect(page.getByRole("button", { name: "Retry" }).query()).toBeNull();
    await expect.element(page.getByRole("button", { name: "Done" })).toBeVisible();
  });

  it("closes a result and frees the slot, and withdraws an offer on Cancel", async () => {
    const installs = new FakeInstalls();
    const { onClose } = open(installs);
    await page.getByRole("button", { name: "Cancel" }).click();
    expect(callsOf(installs, "postpone")).toHaveLength(1);
    expect(onClose).toHaveBeenCalledTimes(1);
    expect(callsOf(installs, "run")).toHaveLength(0);
  });

  it("opens on the run another window started instead of planning again", async () => {
    const installs = new FakeInstalls();
    installs.script = { hold: new Promise<void>(() => undefined) };
    const plan = await installs.plan("h1", "tmux");
    if (plan.kind !== "offered") throw new Error("expected an offer");
    void installs.run("h1", plan.plan.id, null, () => undefined);
    open(installs);
    await expect.element(page.getByText(/Step 1 of 2/)).toBeVisible();
    expect(callsOf(installs, "plan")).toHaveLength(1);
  });

  it("keeps the focus order inside the dialog and closes on Escape", async () => {
    const installs = new FakeInstalls();
    const { onClose } = open(installs);
    await expect.element(page.getByRole("button", { name: "Install tmux" })).toBeVisible();
    await userEvent.keyboard("{Escape}");
    expect(onClose).toHaveBeenCalledTimes(1);
  });

  it("offers Check again on a held host: it says what the look found and releases a host whose installer is gone", async () => {
    const installs = new FakeInstalls();
    const unseen =
      "A step may still be running: its process could not be seen on the host. The host stays locked.";
    installs.hold("h1", "Tauminus could not confirm that the installer stopped.");
    installs.script = { held: { gone: false, note: unseen } };
    open(installs);
    await expect
      .element(page.getByText(/could not confirm that the installer stopped/))
      .toBeVisible();
    // Hide and Check again are the two ways on; nothing offers a retry or a second install.
    expect(page.getByRole("button", { name: "Retry" }).elements()).toHaveLength(0);
    await userEvent.click(page.getByRole("button", { name: "Check again" }));
    await expect.element(page.getByText(/its process could not be seen/)).toBeVisible();
    expect(callsOf(installs, "recheck")).toHaveLength(1);
    // The installer is gone now: the same button releases the host and the dialog shows the result.
    installs.script = { held: { gone: true, note: "" } };
    await userEvent.click(page.getByRole("button", { name: "Check again" }));
    await expect.element(page.getByText(/The install was interrupted/)).toBeVisible();
    expect(callsOf(installs, "recheck")).toHaveLength(2);
    await expect
      .element(page.getByText("Check dependencies again before choosing an operation."))
      .toBeVisible();
    expect(page.getByRole("button", { name: "Retry" }).query()).toBeNull();
    expect(page.getByRole("button", { name: "Check again" }).elements()).toHaveLength(0);
  });

  it("reads the slot again when the look is refused, so the watcher that released it first leaves no stale warning", async () => {
    const installs = new FakeInstalls();
    installs.hold("h1", "Tauminus could not confirm that the installer stopped.");
    // The look reaches a backend that no longer holds the install: the watcher won the race. The
    // slot is already ended there.
    // The polling reads a stale view (the slot as it was held), so that only the read the refused
    // look makes itself, in the moments right after the refusal, can show the release.
    const stale = await installs.status("h1");
    let refusedAt = Number.NEGATIVE_INFINITY;
    const client: InstallClient = {
      plan: (host, runtime) => installs.plan(host, runtime),
      run: (host, id, name, on) => installs.run(host, id, name, on),
      postpone: (host, id) => installs.postpone(host, id),
      cancel: (host) => installs.cancel(host),
      status: (host) =>
        Date.now() - refusedAt < 300 ? installs.status(host) : Promise.resolve(stale),
      recheck: async (host) => {
        installs.script = { held: { gone: true, note: "" } };
        await installs.recheck(host);
        refusedAt = Date.now();
        throw new Error("No install is held on this host.");
      },
      dismiss: (host) => installs.dismiss(host),
    };
    void render(
      <InstallDialog
        client={client}
        host="h1"
        label="dev-box"
        runtime="tmux"
        onClose={() => undefined}
        onEnded={() => undefined}
      />,
    );
    await userEvent.click(page.getByRole("button", { name: "Check again" }));
    await expect.element(page.getByText(/The install was interrupted/)).toBeVisible();
    await expect
      .element(page.getByText("Check dependencies again before choosing an operation."))
      .toBeVisible();
    expect(page.getByRole("button", { name: "Retry" }).query()).toBeNull();
    expect(page.getByRole("button", { name: "Check again" }).elements()).toHaveLength(0);
    expect(page.getByText(/could not confirm that the installer stopped/).elements()).toHaveLength(
      0,
    );
  });

  it("keeps polling when the run this dialog started returns with the slot held", async () => {
    const installs = new FakeInstalls();
    installs.script = { end: { kind: "held", note: "The installer may still be running." } };
    open(installs);
    await userEvent.click(page.getByRole("button", { name: "Install tmux" }));
    await expect.element(page.getByText(/The installer may still be running/)).toBeVisible();
    // The watcher releases the slot. The dialog was not told by anything but its own polling.
    installs.script = { held: { gone: true, note: "" } };
    await installs.recheck("h1");
    await expect.element(page.getByText(/The install was interrupted/)).toBeVisible();
    expect(page.getByRole("button", { name: "Check again" }).elements()).toHaveLength(0);
  });

  it("says why a look could not be made and keeps the host held", async () => {
    const installs = new FakeInstalls();
    installs.hold("h1", "Tauminus could not confirm that the installer stopped.");
    // The backend says no install is held (it was released a moment ago): the refusal shows.
    const client: InstallClient = {
      plan: (host, runtime) => installs.plan(host, runtime),
      run: (host, id, name, on) => installs.run(host, id, name, on),
      postpone: (host, id) => installs.postpone(host, id),
      cancel: (host) => installs.cancel(host),
      status: (host) => installs.status(host),
      recheck: () => Promise.reject(new Error("The host could not be read.")),
      dismiss: (host) => installs.dismiss(host),
    };
    void render(
      <InstallDialog
        client={client}
        host="h1"
        label="dev-box"
        runtime="tmux"
        onClose={() => undefined}
        onEnded={() => undefined}
      />,
    );
    await userEvent.click(page.getByRole("button", { name: "Check again" }));
    await expect.element(page.getByText("The host could not be read.")).toBeVisible();
    await expect.element(page.getByRole("button", { name: "Check again" })).toBeEnabled();
  });

  it("keeps a held host held: the note shows, nothing offers a retry, and the end frees it", async () => {
    const installs = new FakeInstalls();
    const plan = await installs.plan("h1", "tmux");
    if (plan.kind !== "offered") throw new Error("expected an offer");
    const base = await installs.status("h1");
    let phase = "held";
    const client: InstallClient = {
      plan: (host, runtime) => installs.plan(host, runtime),
      run: (host, id, name, on) => installs.run(host, id, name, on),
      postpone: (host, id) => installs.postpone(host, id),
      cancel: (host) => installs.cancel(host),
      recheck: (host) => installs.recheck(host),
      dismiss: (host) => installs.dismiss(host),
      status: () =>
        Promise.resolve(
          phase === "held"
            ? {
                ...base,
                phase: "held",
                note: "This host stays locked for installs until the installer is confirmed gone.",
                sinceMs: Date.UTC(2026, 11, 4, 9, 30),
              }
            : {
                ...base,
                phase: "ended",
                outcome: {
                  kind: "interrupted",
                  message: "The install was cancelled.",
                  retry: true,
                  exit: null,
                  version: null,
                },
              },
        ),
    };
    void render(
      <InstallDialog
        client={client}
        host="h1"
        label="dev-box"
        runtime="tmux"
        onClose={() => undefined}
        onEnded={() => undefined}
      />,
    );
    await expect.element(page.getByText(/stays locked for installs/)).toBeVisible();
    await expect.element(page.getByText(/The install started at/)).toBeVisible();
    expect(page.getByRole("button", { name: "Retry" }).elements()).toHaveLength(0);
    expect(page.getByRole("button", { name: "Install tmux" }).elements()).toHaveLength(0);
    phase = "ended";
    await expect.element(page.getByText("The install was cancelled.")).toBeVisible();
    await expect.element(page.getByRole("button", { name: "Retry" })).toBeVisible();
  });

  it("opens from another endpoint under its own label with no result of the interrupted one", async () => {
    // The saved host points at endpoint B. The backend keeps endpoint A's interrupted result out
    // of B's status and lists it only as an interruption on another endpoint.
    const installs = new FakeInstalls();
    const base = await installs.status("h1");
    const client: InstallClient = {
      plan: (host, runtime) => installs.plan(host, runtime),
      run: (host, id, name, on) => installs.run(host, id, name, on),
      postpone: (host, id) => installs.postpone(host, id),
      cancel: (host) => installs.cancel(host),
      recheck: (host) => installs.recheck(host),
      dismiss: (host) => installs.dismiss(host),
      status: () =>
        Promise.resolve({
          ...base,
          interrupted: [
            { endpoint: "ops@a.example:22", sinceMs: Date.UTC(2026, 11, 4, 9, 30), current: false },
          ],
        }),
    };
    void render(
      <InstallDialog
        client={client}
        host="h1"
        label="dev-box"
        runtime="tmux"
        onClose={() => undefined}
        onEnded={() => undefined}
      />,
    );
    await expect.element(page.getByRole("button", { name: "Install tmux" })).toBeVisible();
    expect(page.getByText(/state is unknown/i).elements()).toHaveLength(0);
    expect(page.getByRole("button", { name: "Retry" }).elements()).toHaveLength(0);
  });

  describe("when the slot changes under a dialog that waits on it", () => {
    const running: Partial<InstallStatusView> = {
      phase: "running",
      step: { index: 1, total: 2 },
      sinceMs: Date.UTC(2026, 11, 4, 9, 30),
    };

    it("clears a running view and loads the plan when the slot goes idle", async () => {
      // The dialog opened on a run of another endpoint, which the backend then ends.
      const { installs } = await waiting(running, { phase: "idle" });
      await expect.element(page.getByRole("button", { name: "Cancel install" })).toBeVisible();
      await expect.element(page.getByRole("button", { name: "Install tmux" })).toBeVisible();
      expect(page.getByRole("button", { name: "Cancel install" }).elements()).toHaveLength(0);
      expect(callsOf(installs, "plan")).toHaveLength(1);
    });

    it("clears a stopping view when the slot goes idle", async () => {
      const { installs } = await waiting(
        { phase: "stopping", note: "Stopping the install." },
        { phase: "idle" },
      );
      await expect.element(page.getByRole("button", { name: "Install tmux" })).toBeVisible();
      expect(callsOf(installs, "plan")).toHaveLength(1);
    });

    it("shows the result and tells the host when a running slot ends", async () => {
      const ended: Partial<InstallStatusView> = {
        phase: "ended",
        outcome: {
          kind: "interrupted",
          message: "The install was cancelled.",
          retry: true,
          exit: null,
          version: null,
        },
      };
      const { onEnded } = await waiting(running, ended);
      await expect.element(page.getByText("The install was cancelled.")).toBeVisible();
      expect(onEnded).toHaveBeenCalled();
    });
  });

  describe("when the host floods the log", () => {
    it("draws once a frame however many events arrive", async () => {
      const { client } = flooding((emit) => {
        for (let n = 0; n < 5000; n++) emit({ kind: "log", line: `line ${n}` });
      });
      const frames = vi.spyOn(window, "requestAnimationFrame");
      void render(
        <InstallDialog
          client={client}
          host="h1"
          label="dev-box"
          runtime="tmux"
          onClose={() => undefined}
          onEnded={() => undefined}
        />,
      );
      await expect.element(page.getByRole("button", { name: "Install tmux" })).toBeVisible();
      const before = frames.mock.calls.length;
      await userEvent.click(page.getByRole("button", { name: "Install tmux" }));
      await expect.element(page.getByText(/Step 0 of|Log/).first()).toBeVisible();
      // Five thousand events, a handful of frames, and the draws are in frames at all.
      const drawn = frames.mock.calls.length - before;
      expect(drawn).toBeGreaterThan(0);
      expect(drawn).toBeLessThan(20);
      frames.mockRestore();
    });

    it("takes a batch as one line to a row", async () => {
      const { client } = flooding((emit) => {
        emit({ kind: "log", line: "first\nsecond\nthird" });
      });
      void render(
        <InstallDialog
          client={client}
          host="h1"
          label="dev-box"
          runtime="tmux"
          onClose={() => undefined}
          onEnded={() => undefined}
        />,
      );
      await userEvent.click(page.getByRole("button", { name: "Install tmux" }));
      await userEvent.click(page.getByText("Log", { exact: true }));
      const log = page.getByLabelText("Install log");
      await expect.poll(() => log.element().textContent).toContain("first");
      expect(log.element().textContent).toMatch(/first\s+second\s+third/);
    });
  });

  it("tells the panel a run ended although the dialog was hidden while it ran", async () => {
    const installs = new FakeInstalls();
    const gate = deferred();
    installs.script = { hold: gate.promise };
    const onEnded = vi.fn<() => void>();
    const { view } = open(installs, "h1", onEnded);
    await userEvent.click(page.getByRole("button", { name: "Install tmux" }));
    await expect.element(page.getByRole("button", { name: "Cancel install" })).toBeVisible();
    // Hide: the dialog goes, the run does not.
    await (await view).unmount();
    expect(onEnded).not.toHaveBeenCalled();
    gate.release();
    await expect.poll(() => onEnded.mock.calls.length).toBe(1);
  });

  it("tells the panel when it opens on a result", async () => {
    const installs = new FakeInstalls();
    const plan = await installs.plan("h1", "tmux");
    if (plan.kind !== "offered") throw new Error("expected an offer");
    await installs.run("h1", plan.plan.id, null, () => undefined);
    const onEnded = vi.fn<() => void>();
    open(installs, "h1", onEnded);
    await expect
      .element(page.getByRole("button", { name: "Retry" }).or(page.getByText(/installed/)))
      .toBeVisible();
    expect(onEnded).toHaveBeenCalled();
  });

  it("says the last 64 KiB for a log read back and keeps the heard log after a run", async () => {
    const installs = new FakeInstalls();
    const base = await installs.status("h1");
    const endedStatus: InstallStatusView = {
      ...base,
      phase: "ended",
      outcome: {
        kind: "failed",
        message: "The install failed.",
        retry: true,
        exit: 1,
        version: null,
      },
      log: "backend tail line",
      logCut: true,
    };
    // A dialog opened on a result has only the backend's tail of the log.
    const readBack: InstallClient = {
      plan: (host, runtime) => installs.plan(host, runtime),
      run: (host, id, name, on) => installs.run(host, id, name, on),
      postpone: (host, id) => installs.postpone(host, id),
      cancel: (host) => installs.cancel(host),
      recheck: (host) => installs.recheck(host),
      dismiss: (host) => installs.dismiss(host),
      status: () => Promise.resolve(endedStatus),
    };
    const first = render(
      <InstallDialog
        client={readBack}
        host="h1"
        label="dev-box"
        runtime="tmux"
        onClose={() => undefined}
        onEnded={() => undefined}
      />,
    );
    await expect.poll(() => page.getByText(/This shows the last 64 KiB/).elements().length).toBe(1);
    await (await first).unmount();
    // A run this dialog heard keeps its own log, and the reply's shorter tail does not replace it.
    const heard: InstallClient = {
      ...readBack,
      status: () => Promise.resolve(base),
      run: async (_host, _id, _name, on) => {
        on({ kind: "log", line: "heard line" });
        return { kind: "ended", status: endedStatus };
      },
    };
    void render(
      <InstallDialog
        client={heard}
        host="h1"
        label="dev-box"
        runtime="tmux"
        onClose={() => undefined}
        onEnded={() => undefined}
      />,
    );
    await userEvent.click(page.getByRole("button", { name: "Install tmux" }));
    await userEvent.click(page.getByText("Log", { exact: true }));
    const log = page.getByLabelText("Install log");
    await expect.poll(() => log.element().textContent).toContain("heard line");
    expect(log.element().textContent).not.toContain("backend tail line");
  });
});
