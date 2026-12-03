// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { userEvent } from "vitest/browser";
import { render } from "vitest-browser-react";

import {
  type GridSize,
  type HostLinkClient,
  type LinkView,
  type SessionClient,
  SessionCommandError,
  type SessionEvents,
  type SessionSpec,
  type TerminalSession,
} from "@/ipc/index.ts";
import type { ZmodemClient, ZmodemView } from "@/ipc/zmodem.ts";

// The app's styles, so views get the layout they have in the app; without
// them a pane takes its size from the terminal inside it.
import "@/app/styles.css";

import { ACK_THRESHOLD_BYTES } from "./ack-batcher.ts";
import { TerminalController, mostUrgent } from "./controller.ts";
import { OutputScheduler } from "./output-scheduler.ts";
import { ZmodemHub, SETTLE } from "./zmodem.ts";
import { TerminalView } from "./TerminalView.tsx";

/** A session client the test drives by hand. */
class FakeSessions implements SessionClient {
  opened: { spec: SessionSpec; size: GridSize; events: SessionEvents }[] = [];
  session = {
    id: 1,
    write: vi.fn<TerminalSession["write"]>(async () => {}),
    writeBytes: vi.fn<TerminalSession["writeBytes"]>(async () => {}),
    resize: vi.fn<TerminalSession["resize"]>(async () => {}),
    acknowledge: vi.fn<TerminalSession["acknowledge"]>(async () => {}),
    probe: vi.fn<TerminalSession["probe"]>(async () => {}),
    close: vi.fn<TerminalSession["close"]>(async () => {}),
  } satisfies TerminalSession;
  #resolve: ((session: TerminalSession) => void) | undefined;
  #reject: ((error: unknown) => void) | undefined;

  open(spec: SessionSpec, size: GridSize, events: SessionEvents): Promise<TerminalSession> {
    this.opened.push({ spec, size, events });
    return new Promise((resolve, reject) => {
      this.#resolve = resolve;
      this.#reject = reject;
    });
  }

  resolveOpen() {
    this.#resolve?.(this.session);
  }

  rejectOpen(error: unknown) {
    this.#reject?.(error);
  }

  get events(): SessionEvents {
    const latest = this.opened.at(-1);
    if (!latest) throw new Error("no session opened");
    return latest.events;
  }
}

const bytes = (length: number) => new Uint8Array(length).fill(0x61);
const sshTo = (host: string): SessionSpec => ({
  kind: "ssh",
  target: { destination: { user: "ops", host, port: 22 }, route: { kind: "direct" } },
});
const offline = () =>
  new SessionCommandError({ code: "connect_failed", message: "no route to host" });
const controllers: TerminalController[] = [];

function setup(options: ConstructorParameters<typeof TerminalController>[1] = {}) {
  const sessions = new FakeSessions();
  const controller = new TerminalController(sessions, options);
  controllers.push(controller);
  return { sessions, controller };
}

async function mount(controller: TerminalController) {
  return render(<TerminalView controller={controller} className="h-[300px] w-[600px]" />);
}

/** An SSH pane to `host`, connected. */
async function running(host: string) {
  const { sessions, controller } = setup({ spec: sshTo(host) });
  await mount(controller);
  sessions.resolveOpen();
  await vi.waitFor(() => expect(controller.status.kind).toBe("running"));
  return { sessions, controller };
}

/** A custom property as the document root resolves it. */
const css = (name: string) =>
  getComputedStyle(document.documentElement).getPropertyValue(name).trim();

afterEach(() => {
  for (const controller of controllers.splice(0)) {
    controller.dispose();
  }
});

describe("TerminalController with TerminalView", () => {
  it("opens one session sized to the terminal grid on first attach", async () => {
    const { sessions, controller } = setup();
    expect(sessions.opened).toHaveLength(0);
    await mount(controller);
    expect(sessions.opened).toHaveLength(1);
    const { size } = sessions.opened[0]!;
    expect(size.cols).toBeGreaterThan(10);
    expect(size.rows).toBeGreaterThan(3);
  });

  it("takes its colors, ANSI palette included, from the theme tokens", async () => {
    const { controller } = setup();
    await mount(controller);
    const read = () => controller.terminal.options.theme ?? {};
    document.documentElement.classList.add("dark");
    try {
      controller.refreshTheme();
      expect(read().background).toBe(css("--terminal-background"));
      expect(read().red).toBe(css("--terminal-red"));
      expect(read().brightMagenta).toBe(css("--terminal-bright-magenta"));
      const dark = read().red;
      document.documentElement.classList.replace("dark", "light");
      controller.refreshTheme();
      expect(read().red).toBe(css("--terminal-red"));
      expect(read().red).not.toBe(dark);
    } finally {
      document.documentElement.classList.remove("dark", "light");
    }
  });

  it("keeps the session and screen when the view remounts elsewhere", async () => {
    const { sessions, controller } = setup();
    const first = await mount(controller);
    sessions.resolveOpen();
    await vi.waitFor(() => expect(controller.status.kind).toBe("running"));
    controller.terminal.write("kept-on-screen");
    await first.unmount();

    const second = await mount(controller);
    expect(sessions.opened).toHaveLength(1);
    expect(sessions.session.close).not.toHaveBeenCalled();
    expect(second.container.contains(controller.terminal.element!)).toBe(true);
    const line = controller.terminal.buffer.active.getLine(0)?.translateToString(true);
    expect(line).toBe("kept-on-screen");
  });

  it("tells the session the new size when the view remounts into a smaller host", async () => {
    // Inline sizes: these tests run without the app's CSS.
    const sized = (width: number) => (
      <div style={{ width, height: 300 }}>
        <TerminalView controller={controller} />
      </div>
    );
    const { sessions, controller } = setup();
    const first = await render(sized(600));
    sessions.resolveOpen();
    await vi.waitFor(() => expect(controller.status.kind).toBe("running"));
    const before = sessions.opened[0]!.size;
    await first.unmount();
    // A split halves the pane: the view remounts at half the width.
    await render(sized(300));
    await expect
      .poll(() => sessions.session.resize.mock.calls.at(-1)?.[0].cols ?? before.cols)
      .toBeLessThan(before.cols);
    // The same size again is not sent twice.
    const calls = sessions.session.resize.mock.calls.length;
    controller.attach(controller.terminal.element!.parentElement!);
    expect(sessions.session.resize.mock.calls.length).toBe(calls);
  });

  it("does not start a new session when the view remounts after the session ended", async () => {
    const { sessions, controller } = setup();
    const first = await mount(controller);
    sessions.resolveOpen();
    await vi.waitFor(() => expect(controller.status.kind).toBe("running"));
    sessions.events.onExit(3);
    await first.unmount();
    // Closing a neighbouring pane remounts this one.
    await mount(controller);
    expect(sessions.opened).toHaveLength(1);
    expect(controller.status).toEqual({ kind: "exited", code: 3 });
  });

  it("sends typed input to the session in order", async () => {
    const { sessions, controller } = setup();
    const screen = await mount(controller);
    sessions.resolveOpen();
    await vi.waitFor(() => expect(controller.status.kind).toBe("running"));
    await screen.getByTestId("terminal-host").click();
    await userEvent.keyboard("ls -la");
    await expect
      .poll(() => sessions.session.write.mock.calls.map(([data]) => data).join(""))
      .toBe("ls -la");
  });

  it("sends Ctrl+C at once and tells a listener what the user typed", async () => {
    const { sessions, controller } = setup();
    const view = await mount(controller);
    sessions.resolveOpen();
    await vi.waitFor(() => expect(controller.status.kind).toBe("running"));
    const heard: string[] = [];
    controller.setInputListener((data) => heard.push(data));
    await view.getByTestId("terminal-host").click();
    await userEvent.keyboard("ab{Control>}c{/Control}");
    await expect
      .poll(() => sessions.session.write.mock.calls.map(([data]) => data).join(""))
      .toBe("ab\u0003");
    expect(heard.join("")).toBe("ab\u0003");
  });

  it("brackets a shared paste only when its own shell asked for it", async () => {
    const { sessions, controller } = setup();
    await mount(controller);
    sessions.resolveOpen();
    await vi.waitFor(() => expect(controller.status.kind).toBe("running"));
    const written = () => sessions.session.write.mock.calls.map(([data]) => data).join("");
    controller.typeShared("\u001b[200~a\u001b[201~");
    await expect.poll(written).toBe("a");
    controller.terminal.write("\u001b[?2004h");
    await vi.waitFor(() => expect(controller.terminal.modes.bracketedPasteMode).toBe(true));
    controller.typeShared("\u001b[200~b\u001b[201~");
    await expect.poll(written).toBe("a\u001b[200~b\u001b[201~");
  });

  it("notes what happens while off screen, most urgent first, until shown", async () => {
    const { sessions, controller } = setup();
    await mount(controller);
    sessions.resolveOpen();
    await vi.waitFor(() => expect(controller.status.kind).toBe("running"));
    const write = (text: string) =>
      new Promise<void>((resolve) => {
        controller.terminal.write(text, resolve);
      });
    sessions.events.onOutput(new TextEncoder().encode("shown\r\n"));
    expect(controller.getActivity()).toBe("idle");

    controller.setWatched(false);
    sessions.events.onOutput(new TextEncoder().encode("more\r\n"));
    expect(controller.getActivity()).toBe("unread");
    await write("\u001b]133;A\u0007$ ");
    expect(controller.getActivity()).toBe("waiting");
    sessions.events.onOutput(new TextEncoder().encode("again\r\n"));
    expect(controller.getActivity()).toBe("waiting");
    await write("\u001b]133;D;2\u0007");
    expect(controller.getActivity()).toBe("error");

    controller.setWatched(true);
    expect(controller.getActivity()).toBe("idle");
    controller.setWatched(false);
    await write("\u0007");
    expect(controller.getActivity()).toBe("waiting");
  });

  it.each([
    ["A", "waiting"],
    ["A;cl=m", "waiting"],
    ["B", "unread"],
    ["D", "unread"],
    ["D;0", "unread"],
    ["D;00", "unread"],
    ["D;130", "error"],
    ["D;-1073741819", "error"],
    ["D;1;err=x", "error"],
  ])("reads OSC 133 %s while hidden as %s", async (mark, expected) => {
    const { sessions, controller } = setup();
    await mount(controller);
    sessions.resolveOpen();
    await vi.waitFor(() => expect(controller.status.kind).toBe("running"));
    controller.setWatched(false);
    sessions.events.onOutput(new TextEncoder().encode(`\u001b]133;${mark}\u0007`));
    await vi.waitFor(() => expect(controller.getActivity()).toBe(expected));
  });

  it("marks a session that fails while hidden, not one that failed on screen", async () => {
    const { sessions, controller } = setup();
    await mount(controller);
    sessions.resolveOpen();
    await vi.waitFor(() => expect(controller.status.kind).toBe("running"));
    sessions.events.onExit(3);
    await vi.waitFor(() => expect(controller.status.kind).toBe("exited"));
    controller.setWatched(false);
    expect(controller.getActivity()).toBe("idle");

    const hidden = setup();
    await mount(hidden.controller);
    hidden.controller.setWatched(false);
    hidden.sessions.rejectOpen(new Error("no route"));
    await vi.waitFor(() => expect(hidden.controller.getActivity()).toBe("error"));
  });

  describe("after a lost connection", () => {
    beforeEach(() => {
      vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout", "Date"] });
      // No jitter: each wait is the listed one.
      vi.spyOn(Math, "random").mockReturnValue(0.5);
    });
    afterEach(() => {
      vi.useRealTimers();
      vi.restoreAllMocks();
    });

    it("tries again later while offline, and stops on a refusal", async () => {
      const { sessions, controller } = await running("a1");
      vi.setSystemTime(Date.now() + 120_000);
      sessions.events.onExit(null, true);
      expect(controller.status).toMatchObject({ kind: "reconnecting", attempt: 1 });
      expect(await wholeScreen(controller)).toContain("[connection lost]");
      await vi.advanceTimersByTimeAsync(1000);
      expect(sessions.opened).toHaveLength(2);
      sessions.rejectOpen(offline());
      await vi.waitFor(() =>
        expect(controller.status).toMatchObject({ kind: "reconnecting", attempt: 2 }),
      );
      await vi.advanceTimersByTimeAsync(2000);
      expect(sessions.opened).toHaveLength(3);
      sessions.resolveOpen();
      await vi.waitFor(() => expect(controller.status.kind).toBe("running"));
      expect(await wholeScreen(controller)).toContain("[connected again]");

      // Up a while, lost again: the tries start over. A refusal ends them.
      vi.setSystemTime(Date.now() + 120_000);
      sessions.events.onExit(null, true);
      expect(controller.status).toMatchObject({ kind: "reconnecting", attempt: 1 });
      controller.reconnectNow();
      sessions.rejectOpen(new SessionCommandError({ code: "auth_failed", message: "denied" }));
      await vi.waitFor(() =>
        expect(controller.status).toMatchObject({ kind: "failed", afterLoss: true }),
      );
      // Trying again keeps the screen.
      controller.retry();
      expect(await wholeScreen(controller)).toContain("[connection lost]");
      sessions.resolveOpen();
      await vi.waitFor(() => expect(controller.status.kind).toBe("running"));
      sessions.events.onExit(0, false);
      expect(controller.status).toEqual({ kind: "exited", code: 0 });
    });

    it("counts down in seconds to the next try", async () => {
      const { sessions, controller } = setup({ spec: sshTo("a9") });
      const screen = await mount(controller);
      sessions.resolveOpen();
      await vi.waitFor(() => expect(controller.status.kind).toBe("running"));
      vi.setSystemTime(Date.now() + 120_000);
      sessions.events.onExit(null, true);
      expect(controller.status).toMatchObject({ kind: "reconnecting", attempt: 1 });
      await vi.waitFor(() =>
        expect(screen.getByTestId("reconnecting").element().textContent).toContain(
          "Connecting again in 1 s.",
        ),
      );
    });

    it("keeps counting for a link that drops right after connecting", async () => {
      const { sessions, controller } = await running("a2");
      vi.setSystemTime(Date.now() + 120_000);
      sessions.events.onExit(null, true);
      controller.reconnectNow();
      sessions.resolveOpen();
      await vi.waitFor(() => expect(controller.status.kind).toBe("running"));
      // Lost again within a second: that was the second try, not a first.
      sessions.events.onExit(null, true);
      expect(controller.status).toMatchObject({ kind: "reconnecting", attempt: 2 });
    });

    it("stays reconnecting when the loss beats the open's reply", async () => {
      const { sessions, controller } = await running("a3");
      sessions.events.onExit(null, true);
      controller.reconnectNow();
      sessions.events.onExit(null, true);
      sessions.resolveOpen();
      await vi.advanceTimersByTimeAsync(0);
      expect(controller.status.kind).toBe("reconnecting");
      await vi.advanceTimersByTimeAsync(5000);
      expect(sessions.opened.length).toBeGreaterThan(2);
    });

    it("closes a session that opens after Stop, and types nothing into it", async () => {
      const { sessions, controller } = await running("a4");
      sessions.events.onExit(null, true);
      controller.reconnectNow();
      controller.stopReconnecting();
      expect(controller.status).toEqual({ kind: "exited", code: null });
      sessions.session.close.mockClear();
      sessions.resolveOpen();
      await vi.waitFor(() => expect(sessions.session.close).toHaveBeenCalled());
      controller.type("rm -rf x\r");
      await vi.advanceTimersByTimeAsync(10);
      expect(sessions.session.write).not.toHaveBeenCalledWith("rm -rf x\r");
      expect(controller.status).toEqual({ kind: "exited", code: null });
    });

    it("drops keys typed while the session is gone", async () => {
      const { sessions, controller } = await running("a5");
      sessions.events.onExit(null, true);
      controller.type("ls\r");
      controller.reconnectNow();
      sessions.resolveOpen();
      await vi.waitFor(() => expect(controller.status.kind).toBe("running"));
      await vi.advanceTimersByTimeAsync(10);
      expect(sessions.session.write).not.toHaveBeenCalledWith("ls\r");
    });

    it("lets six panes of a host connect at a time, in turn, and stops them all on a refusal", async () => {
      const panes: Awaited<ReturnType<typeof running>>[] = [];
      for (let i = 0; i < 8; i += 1) {
        // oxlint-disable-next-line no-await-in-loop -- each pane connects before the next
        panes.push(await running("b1"));
      }
      for (const { sessions } of panes) sessions.events.onExit(null, true);
      for (const { controller } of panes) controller.reconnectNow();
      expect(panes.map(({ sessions }) => sessions.opened.length)).toEqual([2, 2, 2, 2, 2, 2, 1, 1]);
      expect(panes[7]?.controller.status).toMatchObject({ kind: "reconnecting", queued: true });
      // One connects: the first in line takes its slot, at once.
      panes[0]?.sessions.resolveOpen();
      await vi.waitFor(() => expect(panes[0]?.controller.status.kind).toBe("running"));
      await vi.advanceTimersByTimeAsync(0);
      expect(panes[6]?.sessions.opened).toHaveLength(2);
      expect(panes[6]?.controller.status).not.toHaveProperty("queued");
      expect(panes[7]?.sessions.opened).toHaveLength(1);
      // One is refused: the pane next in line does not ask again.
      panes[1]?.sessions.rejectOpen(
        new SessionCommandError({ code: "auth_failed", message: "denied" }),
      );
      await vi.waitFor(() => expect(panes[1]?.controller.status.kind).toBe("failed"));
      await vi.advanceTimersByTimeAsync(0);
      expect(panes[7]?.sessions.opened).toHaveLength(1);
      expect(panes[7]?.controller.status).toMatchObject({ kind: "failed", code: "auth_failed" });
    });

    it("keeps a stopped pane's slot until its connect is over", async () => {
      const panes: Awaited<ReturnType<typeof running>>[] = [];
      for (let i = 0; i < 7; i += 1) {
        // oxlint-disable-next-line no-await-in-loop -- each pane connects before the next
        panes.push(await running("b7"));
      }
      for (const { sessions } of panes) sessions.events.onExit(null, true);
      for (const { controller } of panes) controller.reconnectNow();
      const signal = panes[0]?.sessions.events.signal;
      expect(signal?.aborted).toBe(false);
      panes[0]?.controller.stopReconnecting();
      expect(signal?.aborted).toBe(true);
      // The slot is held until the backend settles the open.
      await vi.advanceTimersByTimeAsync(0);
      expect(panes[6]?.sessions.opened).toHaveLength(1);
      panes[0]?.sessions.resolveOpen();
      await vi.advanceTimersByTimeAsync(0);
      expect(panes[6]?.sessions.opened).toHaveLength(2);
    });

    it("lets one pane decline a question without stopping the others", async () => {
      const one = await running("b2");
      const two = await running("b2");
      for (const { sessions } of [one, two]) sessions.events.onExit(null, true);
      one.controller.reconnectNow();
      one.sessions.rejectOpen(new SessionCommandError({ code: "cancelled", message: "declined" }));
      await vi.waitFor(() => expect(one.controller.status.kind).toBe("failed"));
      two.controller.reconnectNow();
      expect(two.sessions.opened).toHaveLength(2);
    });

    it("keeps the screen through retries that fail after a loss", async () => {
      const { sessions, controller } = await running("b3");
      sessions.events.onExit(null, true);
      controller.reconnectNow();
      sessions.rejectOpen(new SessionCommandError({ code: "auth_failed", message: "denied" }));
      await vi.waitFor(() => expect(controller.status.kind).toBe("failed"));
      for (let i = 0; i < 2; i += 1) {
        controller.retry();
        sessions.rejectOpen(offline());
        // oxlint-disable-next-line no-await-in-loop -- one retry after the other
        await vi.waitFor(() =>
          expect(controller.status).toMatchObject({ kind: "failed", afterLoss: true }),
        );
      }
      expect(await wholeScreen(controller)).toContain("[connection lost]");
    });

    it("withdraws a connect question on Stop", async () => {
      const { sessions, controller } = await running("b4");
      sessions.events.onExit(null, true);
      controller.reconnectNow();
      const answer = sessions.events.onPrompt?.({ kind: "password", endpoint: "ops@b4" });
      expect(controller.getPrompt()).toBeDefined();
      controller.stopReconnecting();
      expect(controller.getPrompt()).toBeUndefined();
      await expect(answer).resolves.toEqual({ kind: "cancel" });
    });

    it("tries again when a loss beat the open's reply past the next try", async () => {
      const { sessions, controller } = await running("b5");
      sessions.events.onExit(null, true);
      controller.reconnectNow();
      sessions.events.onExit(null, true);
      // The next try comes due while the first is still opening.
      await vi.advanceTimersByTimeAsync(3000);
      sessions.resolveOpen();
      await vi.advanceTimersByTimeAsync(2000);
      expect(sessions.opened.length).toBeGreaterThan(2);
    });

    it("gives up on a link that keeps dropping, however long each session lasts", async () => {
      const { sessions, controller } = await running("b6");
      for (let i = 0; i < 10; i += 1) {
        vi.setSystemTime(Date.now() + 90_000);
        sessions.events.onExit(null, true);
        expect(controller.status.kind).toBe("reconnecting");
        controller.reconnectNow();
        sessions.resolveOpen();
        // oxlint-disable-next-line no-await-in-loop -- one drop after the other
        await vi.waitFor(() => expect(controller.status.kind).toBe("running"));
      }
      vi.setSystemTime(Date.now() + 90_000);
      sessions.events.onExit(null, true);
      expect(controller.status).toMatchObject({ kind: "failed", afterLoss: true });
    });

    it("tries at once on waking without using up a try, and probes a running link", async () => {
      const { sessions, controller } = await running("c1");
      // A quick look away: no probe.
      globalThis.dispatchEvent(new Event("blur"));
      vi.setSystemTime(Date.now() + 6000);
      globalThis.dispatchEvent(new Event("focus"));
      expect(sessions.session.probe).not.toHaveBeenCalled();
      // Away a while, as across a sleep: the link is checked, once.
      globalThis.dispatchEvent(new Event("blur"));
      vi.setSystemTime(Date.now() + 60_000);
      globalThis.dispatchEvent(new Event("focus"));
      await vi.waitFor(() => expect(sessions.session.probe).toHaveBeenCalledTimes(1));
      globalThis.dispatchEvent(new Event("focus"));
      expect(sessions.session.probe).toHaveBeenCalledTimes(1);
      // A quick look away, then the network: the network still checks.
      vi.setSystemTime(Date.now() + 6000);
      globalThis.dispatchEvent(new Event("blur"));
      globalThis.dispatchEvent(new Event("focus"));
      globalThis.dispatchEvent(new Event("online"));
      expect(sessions.session.probe).toHaveBeenCalledTimes(2);

      sessions.events.onExit(null, true);
      vi.setSystemTime(Date.now() + 6000);
      globalThis.dispatchEvent(new Event("online"));
      expect(sessions.opened).toHaveLength(2);
      sessions.rejectOpen(offline());
      await vi.advanceTimersByTimeAsync(0);
      expect(controller.status).toMatchObject({ kind: "reconnecting", attempt: 1 });
    });

    it("leaves what the lost program set: the alternate screen, mouse reports, paste brackets", async () => {
      const { sessions, controller } = await running("d1");
      controller.terminal.write(
        "kept\r\n\u001b[?1049h\u001b[?1002h\u001b[?2004h\u001b]8;;https://a.test\u0007",
      );
      await wholeScreen(controller);
      expect(controller.terminal.buffer.active.type).toBe("alternate");
      sessions.events.onExit(null, true);
      const screen = await wholeScreen(controller);
      expect(controller.terminal.buffer.active.type).toBe("normal");
      expect(controller.terminal.modes.mouseTrackingMode).toBe("none");
      expect(controller.terminal.modes.bracketedPasteMode).toBe(false);
      expect(screen).toMatch(/kept[\s\S]*\[connection lost\]/u);
      controller.stopReconnecting();
    });

    it("does not reconnect a serial line", async () => {
      const { sessions, controller } = setup({
        spec: {
          kind: "serial",
          port: {
            path: "/dev/ttyUSB0",
            baud: 115_200,
            dataBits: 8,
            parity: "none",
            stopBits: 1,
            flow: "none",
            encoding: null,
          },
        },
      });
      await mount(controller);
      sessions.resolveOpen();
      await vi.waitFor(() => expect(controller.status.kind).toBe("running"));
      sessions.events.onExit(null, true);
      expect(controller.status).toEqual({ kind: "exited", code: null });
    });
  });

  it("This computer has no reconnect: a lost shell of a project ends", async () => {
    const { sessions, controller } = setup({ spec: { kind: "local", project: "api" } });
    await mount(controller);
    sessions.resolveOpen();
    await vi.waitFor(() => expect(controller.status.kind).toBe("running"));
    sessions.events.onExit(null, true);
    expect(controller.status).toEqual({ kind: "exited", code: null });
    controller.reconnectNow();
    expect(sessions.opened).toHaveLength(1);
  });

  it("types a snippet as keys on a host without a guard", async () => {
    const { sessions, controller } = setup();
    await mount(controller);
    sessions.resolveOpen();
    await vi.waitFor(() => expect(controller.status.kind).toBe("running"));
    controller.type("uptime\r");
    await expect
      .poll(() => sessions.session.write.mock.calls.map(([data]) => data).join(""))
      .toBe("uptime\r");
  });

  it("removes escapes from inside a bracketed paste before the shell sees it", async () => {
    const { sessions, controller } = setup();
    await mount(controller);
    sessions.resolveOpen();
    await vi.waitFor(() => expect(controller.status.kind).toBe("running"));
    // The shell turns bracketed paste on, as bash and zsh do.
    controller.terminal.write("\u001b[?2004h");
    await vi.waitFor(() => expect(controller.terminal.modes.bracketedPasteMode).toBe(true));
    controller.terminal.paste("echo a\u001b[201~ rm -rf ~");
    await expect
      .poll(() => sessions.session.write.mock.calls.map(([data]) => data))
      .toContain("\u001b[200~echo a[201~ rm -rf ~\u001b[201~");
  });

  it("acknowledges output once xterm.js has parsed it", async () => {
    const { sessions, controller } = setup();
    await mount(controller);
    sessions.resolveOpen();
    await vi.waitFor(() => expect(controller.status.kind).toBe("running"));

    sessions.events.onOutput(bytes(ACK_THRESHOLD_BYTES));
    await expect
      .poll(() => sessions.session.acknowledge.mock.calls)
      .toEqual([[ACK_THRESHOLD_BYTES]]);
  });

  it("acknowledges output that arrived before the session finished opening", async () => {
    const { sessions, controller } = setup();
    await mount(controller);
    sessions.events.onOutput(bytes(ACK_THRESHOLD_BYTES + 5));
    await new Promise((resolve) => setTimeout(resolve, 50));
    expect(sessions.session.acknowledge).not.toHaveBeenCalled();

    sessions.resolveOpen();
    // Output reaches xterm.js in slices, so the ack covers the first
    // threshold's worth; the 5 bytes left over stay below the threshold.
    await expect
      .poll(() => sessions.session.acknowledge.mock.calls)
      .toEqual([[ACK_THRESHOLD_BYTES]]);
  });

  it("never lets the terminal's own width size its pane", async () => {
    // A pane beside another in a row, as a split lays them out. If wide
    // content could push the pane wider, fit would add columns, the content
    // would widen again, and on macOS that loop ran 30 times a second.
    const { sessions, controller } = setup();
    const screen = await render(
      <div style={{ display: "flex", width: 600, height: 300 }}>
        <TerminalView controller={controller} className="flex-1" />
        <div style={{ flex: 1 }} />
      </div>,
    );
    sessions.resolveOpen();
    await vi.waitFor(() => expect(controller.status.kind).toBe("running"));
    const host = screen.getByTestId("terminal-host").element();
    const before = host.getBoundingClientRect().width;
    controller.terminal.resize(400, 24);
    await new Promise((resolve) => requestAnimationFrame(() => requestAnimationFrame(resolve)));
    expect(host.getBoundingClientRect().width).toBe(before);
    expect(before).toBeLessThanOrEqual(300);
  });

  it("answers a cursor query that arrives before the session finishes opening", async () => {
    // Windows' ConPTY asks for the cursor position at startup and holds the
    // shell until the answer comes; it can come before `open` resolves.
    const { sessions, controller } = setup();
    await mount(controller);
    sessions.events.onOutput(new TextEncoder().encode("\u001b[6n"));
    await new Promise((resolve) => setTimeout(resolve, 50));
    expect(sessions.session.write).not.toHaveBeenCalled();
    sessions.resolveOpen();
    await expect
      .poll(() => sessions.session.write.mock.calls.map(([data]) => data.replace("\u001b", "ESC")))
      .toEqual([expect.stringMatching(/^ESC\[\d+;\d+R$/)]);
  });

  it("drops input typed before a session that fails to open", async () => {
    const { sessions, controller } = setup();
    await mount(controller);
    controller.terminal.input("ls\r");
    sessions.rejectOpen(new SessionCommandError({ code: "launch_failed", message: "no shell" }));
    await vi.waitFor(() => expect(controller.status.kind).toBe("failed"));
    expect(sessions.session.write).not.toHaveBeenCalled();
  });

  it("keeps other panes' output flowing when a pane closes in the middle of its turn", async () => {
    // A watchdog too slow to matter: only closing can hand the turn on.
    const output = new OutputScheduler({ slice: 4096, direct: 4096, turnMs: 6, stallMs: 60_000 });
    const first = setup({ output });
    const second = setup({ output });
    await mount(first.controller);
    await mount(second.controller);
    first.sessions.resolveOpen();
    second.sessions.resolveOpen();
    first.sessions.events.onOutput(bytes(4 * ACK_THRESHOLD_BYTES));
    second.sessions.events.onOutput(bytes(ACK_THRESHOLD_BYTES));
    const writes = vi.spyOn(first.controller.terminal, "write");
    first.controller.dispose();
    await expect
      .poll(() => second.sessions.session.acknowledge.mock.calls)
      .toEqual([[ACK_THRESHOLD_BYTES]]);
    // What the closed pane still had queued never reaches its terminal.
    expect(writes).not.toHaveBeenCalled();
  });

  it("drops a repeat count that would hang the terminal and keeps parsing", async () => {
    const { sessions, controller } = setup();
    await mount(controller);
    sessions.resolveOpen();
    await vi.waitFor(() => expect(controller.status.kind).toBe("running"));
    // Padded past the direct-write size so it takes a scheduled turn.
    const payload = `${"x".repeat(5000)}\r\nA\u001b[2147483647b\r\nafter\u001b[3b`;
    sessions.events.onOutput(new TextEncoder().encode(payload));
    await expect
      .poll(() => {
        const { buffer } = controller.terminal;
        const last = buffer.active.getLine(buffer.active.baseY + buffer.active.cursorY);
        return last?.translateToString(true);
      })
      .toBe("afterrrr");
  });

  it("shows the exit code when the shell ends", async () => {
    const { sessions, controller } = setup();
    const screen = await mount(controller);
    sessions.resolveOpen();
    sessions.events.onExit(3);
    await expect
      .element(screen.getByRole("status"))
      .toHaveTextContent("Process exited with code 3");
  });

  it("shows why the shell failed to start", async () => {
    const { sessions, controller } = setup();
    const screen = await mount(controller);
    sessions.rejectOpen(
      new SessionCommandError({ code: "launch_failed", message: "no such shell" }),
    );
    await expect
      .element(screen.getByRole("status"))
      .toHaveTextContent("Could not start the shell: no such shell");
  });

  it("opens what it was created with", async () => {
    const sessions = new FakeSessions();
    const spec: SessionSpec = {
      kind: "ssh",
      target: { destination: { user: "a", host: "db", port: 2222 }, route: { kind: "direct" } },
    };
    const controller = new TerminalController(sessions, { spec });
    controllers.push(controller);
    expect(controller.defaultTitle).toBe("a@db:2222");
    await mount(controller);
    expect(sessions.opened[0]?.spec).toBe(spec);
  });

  it("shows prompts one at a time and returns each answer", async () => {
    const { sessions, controller } = setup();
    await mount(controller);
    const ask = sessions.events.onPrompt;
    if (!ask) throw new Error("no prompt handler");
    const first = ask({ kind: "password", endpoint: "a@db" });
    const second = ask({ kind: "passphrase", keyPath: "/k" });
    expect(controller.getPrompt()?.kind).toBe("password");
    controller.answer({ kind: "secret", value: "pw" });
    await expect(first).resolves.toEqual({ kind: "secret", value: "pw" });
    expect(controller.getPrompt()?.kind).toBe("passphrase");
    controller.answer({ kind: "cancel" });
    await expect(second).resolves.toEqual({ kind: "cancel" });
    expect(controller.getPrompt()).toBeUndefined();
  });

  it("cancels waiting prompts when disposed or when the connect fails", async () => {
    const { sessions, controller } = setup();
    await mount(controller);
    const pending = sessions.events.onPrompt?.({ kind: "password", endpoint: "a@db" });
    sessions.rejectOpen(new SessionCommandError({ code: "connect_failed", message: "down" }));
    await expect(pending).resolves.toEqual({ kind: "cancel" });
    expect(controller.getPrompt()).toBeUndefined();

    controller.retry();
    const signal = sessions.events.signal;
    const later = sessions.events.onPrompt?.({ kind: "password", endpoint: "a@db" });
    controller.dispose();
    expect(signal?.aborted).toBe(true);
    await expect(later).resolves.toEqual({ kind: "cancel" });
  });

  it("shows the security key's touch notice until the backend withdraws it", async () => {
    const { sessions, controller } = setup();
    const view = await mount(controller);
    const withdrawn = new AbortController();
    const touch = sessions.events.onPrompt?.(
      { kind: "securityKeyTouch", keyPath: "~/.ssh/id_ed25519_sk" },
      withdrawn.signal,
    );
    await expect.element(view.getByTestId("security-key-touch")).toBeVisible();
    // The key answered: the notice goes, and nothing is answered.
    withdrawn.abort();
    await expect(touch).resolves.toEqual({ kind: "cancel" });
    await expect.element(view.getByTestId("security-key-touch")).not.toBeInTheDocument();
    expect(controller.getPrompt()).toBeUndefined();

    // Off screen, the notice marks the tab waiting until it is withdrawn.
    controller.setWatched(false);
    const hidden = new AbortController();
    void sessions.events.onPrompt?.(
      { kind: "securityKeyTouch", keyPath: "~/.ssh/id_ed25519_sk" },
      hidden.signal,
    );
    expect(controller.getActivity()).toBe("waiting");
    hidden.abort();
    expect(controller.getActivity()).toBe("idle");
    controller.setWatched(true);

    // A PIN is typed and sent as a secret.
    const pin = sessions.events.onPrompt?.({
      kind: "securityKeyPin",
      keyPath: "~/.ssh/id_ed25519_sk",
    });
    await view.getByLabelText("PIN").fill("1234");
    await userEvent.keyboard("{Enter}");
    await expect(pin).resolves.toEqual({ kind: "secret", value: "1234" });
  });

  it("retries after a failed start and only then", async () => {
    const { sessions, controller } = setup();
    await mount(controller);
    controller.retry();
    expect(sessions.opened).toHaveLength(1);
    sessions.rejectOpen(new SessionCommandError({ code: "auth_failed", message: "no" }));
    await vi.waitFor(() =>
      expect(controller.status).toEqual({ kind: "failed", message: "no", code: "auth_failed" }),
    );
    controller.retry();
    expect(controller.status.kind).toBe("starting");
    expect(sessions.opened).toHaveLength(2);
    sessions.resolveOpen();
    await vi.waitFor(() => expect(controller.status.kind).toBe("running"));
  });

  it("puts the prompt dialog over the pane and answers from it", async () => {
    const sessions = new FakeSessions();
    const controller = new TerminalController(sessions, {
      spec: {
        kind: "ssh",
        target: { destination: { user: "a", host: "db", port: 22 }, route: { kind: "direct" } },
      },
    });
    controllers.push(controller);
    const screen = await mount(controller);
    const answer = sessions.events.onPrompt?.({
      kind: "unknownHostKey",
      host: "db",
      port: 22,
      algorithm: "ssh-ed25519",
      fingerprint: "SHA256:abc",
      certificateExpected: true,
    });
    await expect.element(screen.getByRole("dialog", { name: "New host: db" })).toBeVisible();
    await expect.element(screen.getByText("SHA256:abc")).toBeVisible();
    await expect.element(screen.getByText(/did not present a certificate/)).toBeVisible();
    await expect.element(screen.getByRole("button", { name: "Cancel" })).toHaveFocus();
    // Shortcuts that refocus the active pane must not pull focus from the prompt.
    controller.focus();
    await expect.element(screen.getByRole("button", { name: "Cancel" })).toHaveFocus();
    // A DOM click: these tests run without the app's CSS, so the overlay is
    // in normal flow and never "stable" for a pointer click. The end-to-end
    // test clicks it for real.
    const trust = screen.getByRole("button", { name: "Trust and remember" }).element();
    if (!(trust instanceof HTMLElement)) throw new Error("not a button");
    trust.click();
    await expect(answer).resolves.toEqual({ kind: "trustHostKey", remember: true });
    await expect.element(screen.getByRole("dialog")).not.toBeInTheDocument();
  });

  it("explains a changed host key and offers no retry", async () => {
    const sessions = new FakeSessions();
    const controller = new TerminalController(sessions, {
      spec: {
        kind: "ssh",
        target: { destination: { user: "a", host: "db", port: 22 }, route: { kind: "direct" } },
      },
    });
    controllers.push(controller);
    const screen = await mount(controller);
    sessions.rejectOpen(
      new SessionCommandError({ code: "host_key_changed", message: "recorded at kh:3" }),
    );
    await expect
      .element(screen.getByRole("heading", { name: "Warning: the host key for a@db has changed" }))
      .toBeVisible();
    await expect.element(screen.getByText("recorded at kh:3")).toBeVisible();
    expect(screen.getByRole("button", { name: "Try again" }).query()).toBeNull();
  });

  it("closes the session on dispose, not on unmount", async () => {
    const { sessions, controller } = setup();
    const screen = await mount(controller);
    sessions.resolveOpen();
    await vi.waitFor(() => expect(controller.status.kind).toBe("running"));
    await screen.unmount();
    expect(sessions.session.close).not.toHaveBeenCalled();
    controller.dispose();
    expect(sessions.session.close).toHaveBeenCalledOnce();
  });

  it("closes a session that finishes opening after dispose", async () => {
    const { sessions, controller } = setup();
    await mount(controller);
    controller.dispose();
    sessions.resolveOpen();
    await expect.poll(() => sessions.session.close.mock.calls.length).toBe(1);
  });

  it("retries an acknowledgement whose call failed instead of losing it", async () => {
    const { sessions, controller } = setup();
    await mount(controller);
    sessions.resolveOpen();
    await vi.waitFor(() => expect(controller.status.kind).toBe("running"));
    sessions.session.acknowledge.mockRejectedValueOnce(new Error("ipc down"));
    const consoleError = vi.spyOn(console, "error").mockImplementation(() => {});

    sessions.events.onOutput(bytes(ACK_THRESHOLD_BYTES));
    await expect
      .poll(() => sessions.session.acknowledge.mock.calls)
      .toEqual([[ACK_THRESHOLD_BYTES], [ACK_THRESHOLD_BYTES]]);
    consoleError.mockRestore();
  });

  it(
    "keeps rendering on the DOM renderer after the WebGL context is lost",
    { timeout: 10_000 },
    async () => {
      const { sessions, controller } = setup();
      const screen = await mount(controller);
      sessions.resolveOpen();
      // The addon loads on demand; headless Chromium provides WebGL2 via SwiftShader.
      await expect.poll(() => controller.rendererKind).toBe("webgl");
      const loseContext = [...screen.container.querySelectorAll("canvas")]
        .map((canvas) => canvas.getContext("webgl2")?.getExtension("WEBGL_lose_context"))
        .find((extension) => extension);
      expect(loseContext).toBeDefined();
      loseContext?.loseContext();
      // The addon waits 3 s for the context to come back before giving it up.
      await expect.poll(() => controller.rendererKind, { timeout: 5000 }).toBe("dom");

      controller.terminal.write("after-context-loss");
      await expect
        .poll(() => screen.container.querySelector(".xterm-rows")?.textContent ?? "")
        .toContain("after-context-loss");
    },
  );
});

/** Every line of the buffer, once what was written is parsed. */
async function wholeScreen(controller: TerminalController): Promise<string> {
  const write = { parsed: false };
  controller.terminal.write("", () => {
    write.parsed = true;
  });
  // xterm.js parses on a timer, which fake timers hold.
  for (let i = 0; i < 100 && !write.parsed; i += 1) {
    // oxlint-disable-next-line no-await-in-loop -- waits for xterm.js, one tick at a time
    await (vi.isFakeTimers()
      ? vi.advanceTimersByTimeAsync(5)
      : new Promise((r) => setTimeout(r, 5)));
  }
  const buffer = controller.terminal.buffer.active;
  const lines: string[] = [];
  for (let y = 0; y < buffer.length; y += 1) {
    lines.push(buffer.getLine(y)?.translateToString(true) ?? "");
  }
  return lines.join("\n");
}

function screenText(controller: TerminalController): string {
  return controller.terminal.buffer.active.getLine(0)?.translateToString(true) ?? "";
}

describe("TerminalController with the prod guard", () => {
  const HOST: SessionSpec = {
    kind: "host",
    hostId: "db",
    label: "db-prod",
    target: {
      destination: { user: "ops", host: "db", port: 22 },
      route: { kind: "direct" },
    },
  };

  function guarded() {
    const checked: string[] = [];
    let listener: (() => void) | undefined;
    const source = {
      on: true,
      active: () => source.on,
      subscribe: (next: () => void) => {
        listener = next;
        return () => {
          listener = undefined;
        };
      },
      check: async (lines: string[]) => {
        checked.push(...lines);
        const line = lines.find((l) => l.includes("rm -rf"));
        return {
          findings: line
            ? [{ rule: "recursive-delete", reason: "deletes files recursively", command: line }]
            : [],
          incomplete: false,
        };
      },
      toggle: (on: boolean) => {
        source.on = on;
        listener?.();
      },
    };
    const { sessions, controller } = setup({ spec: HOST, guard: source });
    // The shell echoes what it is sent, as a remote one does.
    sessions.session.write.mockImplementation(async (data) => {
      controller.terminal.write(data === "\r" ? "\r\n$ " : data);
    });
    return { sessions, controller, source, checked };
  }

  it("asks before Enter runs a dangerous line, and sends it only on Run", async () => {
    const { sessions, controller, checked } = guarded();
    const view = await mount(controller);
    sessions.resolveOpen();
    await vi.waitFor(() => expect(controller.status.kind).toBe("running"));
    controller.focus();
    await userEvent.keyboard("rm -rf /srv");
    await expect.poll(() => screenText(controller)).toBe("rm -rf /srv");
    await userEvent.keyboard("{Enter}");

    const dialog = view.getByTestId("guard-dialog");
    await expect.element(dialog).toBeVisible();
    await expect.element(view.getByTestId("guard-text")).toHaveTextContent("rm -rf /srv");
    await expect.element(view.getByRole("button", { name: "Cancel" })).toHaveFocus();
    expect(checked).toEqual(["rm -rf /srv"]);
    expect(sessions.session.write.mock.calls.map(([data]) => data)).not.toContain("\r");

    // A reflexive Enter lands on Cancel.
    await userEvent.keyboard("{Enter}");
    await expect.element(dialog).not.toBeInTheDocument();
    expect(sessions.session.write.mock.calls.map(([data]) => data)).not.toContain("\r");

    controller.focus();
    await userEvent.keyboard("{Enter}");
    await view.getByRole("button", { name: "Run" }).click();
    await expect
      .poll(() => sessions.session.write.mock.calls.map(([data]) => data))
      .toContain("\r");
  });

  it("keeps the shell at its prompt when it holds a line back", async () => {
    const { sessions, controller } = guarded();
    const view = await mount(controller);
    sessions.resolveOpen();
    await vi.waitFor(() => expect(controller.status.kind).toBe("running"));
    controller.terminal.write("\u001b]133;A\u0007$ \u001b]133;B\u0007");
    controller.focus();
    await userEvent.keyboard("rm -rf /srv");
    await userEvent.keyboard("{Enter}");
    await expect.element(view.getByTestId("guard-dialog")).toBeVisible();
    await userEvent.keyboard("{Enter}");
    await expect.element(view.getByTestId("guard-dialog")).not.toBeInTheDocument();
    controller.focus();
    // Ctrl+U clears the line the guard kept: the shell still waits.
    await userEvent.keyboard("{Control>}u{/Control}");
    await vi.waitFor(() => expect(controller.canInsertCommand).toBe(true));
  });

  it("shows the prod frame while the host is guarded", async () => {
    const { controller, source } = guarded();
    const view = await mount(controller);
    await expect
      .poll(() => view.getByTestId("prod-status").query()?.textContent)
      .toBe("PROD · db-prod · commands are checked before they run");
    source.toggle(false);
    await expect.element(view.getByTestId("prod-status")).not.toBeInTheDocument();
  });

  it("asks before a multi-line paste", async () => {
    const { sessions, controller } = guarded();
    const view = await mount(controller);
    sessions.resolveOpen();
    await vi.waitFor(() => expect(controller.status.kind).toBe("running"));
    controller.terminal.paste("echo a\necho b\n");
    await expect
      .poll(() => view.getByRole("heading").query()?.textContent)
      .toBe("Paste 2 lines into db-prod?");
    await view.getByRole("button", { name: "Paste" }).click();
    await expect
      .poll(() => sessions.session.write.mock.calls.map(([data]) => data))
      .toContain("echo a\recho b\r");
  });

  it("asks before a snippet typed into it runs", async () => {
    const { sessions, controller } = guarded();
    const view = await mount(controller);
    sessions.resolveOpen();
    await vi.waitFor(() => expect(controller.status.kind).toBe("running"));
    controller.type("systemctl restart nginx\r");
    await expect
      .poll(() => view.getByRole("heading").query()?.textContent)
      .toBe("Paste 1 line into db-prod?");
    expect(sessions.session.write.mock.calls.map(([data]) => data)).toEqual([]);
    await view.getByRole("button", { name: "Paste" }).click();
    await expect
      .poll(() => sessions.session.write.mock.calls.map(([data]) => data))
      .toContain("systemctl restart nginx\r");
  });

  it("sends Ctrl+C at once while a check holds input", async () => {
    const { sessions, controller, source } = guarded();
    source.check = () => new Promise(() => {});
    await mount(controller);
    sessions.resolveOpen();
    await vi.waitFor(() => expect(controller.status.kind).toBe("running"));
    // A pasted line waits on its check; what follows waits behind it.
    controller.type("ls\r");
    controller.type("pwd");
    controller.interrupt();
    await expect
      .poll(() => sessions.session.write.mock.calls.map(([data]) => data).join(""))
      .toBe("\u0003");
  });

  it("withdraws its question when the connection is lost", async () => {
    const { sessions, controller } = guarded();
    await mount(controller);
    sessions.resolveOpen();
    await vi.waitFor(() => expect(controller.status.kind).toBe("running"));
    controller.terminal.paste("rm -rf /srv\n");
    await expect.poll(() => controller.getGuardRequest()).toBeDefined();
    sessions.events.onExit(null, true);
    expect(controller.getGuardRequest()).toBeUndefined();
    controller.stopReconnecting();
  });

  it("answers no to a pending question when disposed", async () => {
    const { sessions, controller } = guarded();
    await mount(controller);
    sessions.resolveOpen();
    await vi.waitFor(() => expect(controller.status.kind).toBe("running"));
    controller.terminal.paste("a\nb\n");
    await expect.poll(() => controller.getGuardRequest()).toBeDefined();
    controller.dispose();
    expect(controller.getGuardRequest()).toBeUndefined();
  });
});

/** An SSH pane whose session's saved host has a login password. */
async function withFill(
  offer: { identity: string | null; login: string } | null = {
    identity: "deploy",
    login: "ops@db.example",
  },
  early = "",
) {
  const { sessions, controller } = setup({ spec: sshTo("db.example") });
  const fillOffer = vi.fn<NonNullable<TerminalSession["fillOffer"]>>(async () => offer);
  const fillPassword = vi.fn<NonNullable<TerminalSession["fillPassword"]>>(async () => {});
  Object.assign(sessions.session, { fillOffer, fillPassword });
  await mount(controller);
  const show = (text: string) => sessions.events.onOutput(new TextEncoder().encode(text));
  // Output may come before `open` returns: the banner, the motd.
  if (early) show(early);
  sessions.resolveOpen();
  await vi.waitFor(() => expect(controller.status.kind).toBe("running"));
  return { sessions, controller, fillOffer, fillPassword, show };
}

const OFFER = { kind: "offer", identity: "deploy", login: "ops@db.example" } as const;

describe("TerminalController filling a password from the vault", () => {
  it("offers at a password prompt and types it with all the output it saw", async () => {
    const banner = "Welcome to db.example\r\n";
    const { controller, fillPassword, show } = await withFill(undefined, banner);
    show("$ sudo ls\r\n[sudo] password for ops: ");
    await vi.waitFor(() => expect(controller.getFill()).toEqual(OFFER));
    expect(await controller.fillPassword()).toBe("filled");
    const seen = banner.length + "$ sudo ls\r\n[sudo] password for ops: ".length;
    expect(fillPassword).toHaveBeenCalledWith(seen);
    // Typed once: the same prompt is not offered again.
    expect(controller.getFill()).toBeUndefined();
    expect(await controller.fillPassword()).toBe("none");
  });

  it("offers again at a prompt asked again, even one that looks the same", async () => {
    const { controller, show } = await withFill();
    show("[sudo] password for ops: ");
    await vi.waitFor(() => expect(controller.getFill()).toEqual(OFFER));
    expect(await controller.fillPassword()).toBe("filled");
    show("\r\nSorry, try again.\r\n[sudo] password for ops: ");
    await vi.waitFor(() => expect(controller.getFill()).toEqual(OFFER));
  });

  it("offers nothing for a passphrase, a code, a new password, or a question", async () => {
    const { controller, fillOffer, show } = await withFill();
    for (const prompt of [
      "Enter passphrase for key '/home/ops/.ssh/id_ed25519': ",
      "\r\nOne-time password (OATH) for `ops': ",
      "\r\nNew password: ",
      "\r\nPassword: ",
      "\r\nYour password has expired. Change it now? [y/N]? ",
    ]) {
      show(prompt);
      // oxlint-disable-next-line no-await-in-loop -- one prompt after another
      await new Promise((resolve) => setTimeout(resolve, 120));
    }
    expect(fillOffer).not.toHaveBeenCalled();
    expect(controller.getFill()).toBeUndefined();
  });

  it("takes the offer back once anything is typed on the line, broadcast keys too", async () => {
    const { controller, show } = await withFill();
    show("[sudo] password for ops: ");
    await vi.waitFor(() => expect(controller.getFill()).toEqual(OFFER));
    controller.typeShared("abc");
    await vi.waitFor(() => expect(controller.getFill()).toBeUndefined());
    expect(await controller.fillPassword()).toBe("none");
  });

  it("offers nothing on a session that is not a saved host's", async () => {
    const { controller, show } = await withFill(null);
    show("[sudo] password for ops: ");
    await new Promise((resolve) => setTimeout(resolve, 150));
    expect(controller.getFill()).toBeUndefined();
  });

  it("with scrollback full, offers a repeated prompt and warns of no echo after an answer", async () => {
    const { controller, show, fillPassword, sessions } = await withFill();
    show(`${Array.from({ length: 10_100 }, (_, i) => `line ${i}`).join("\r\n")}\r\n`);
    show("[sudo] password for ops: ");
    await vi.waitFor(() => expect(controller.getFill()).toEqual(OFFER));
    expect(await controller.fillPassword()).toBe("filled");
    expect(fillPassword).toHaveBeenCalledTimes(1);
    // The user's Enter; the command's output lands where the prompt was.
    sessions.events.onOutput(new TextEncoder().encode("\r\nfile1 file2\r\nops@db:~$ "));
    await new Promise((resolve) => setTimeout(resolve, 600));
    expect(controller.getFill()).toBeUndefined();
    show("sudo ls\r\n[sudo] password for ops: ");
    await vi.waitFor(() => expect(controller.getFill()).toEqual(OFFER));
  });

  it("offers again when the backend saw output the pane had not", async () => {
    const { controller, show, fillPassword } = await withFill();
    show("[sudo] password for ops: ");
    await vi.waitFor(() => expect(controller.getFill()).toEqual(OFFER));
    fillPassword.mockRejectedValueOnce(
      new SessionCommandError({ code: "cancelled", message: "the session showed more" }),
    );
    expect(await controller.fillPassword()).toBe("failed");
    await vi.waitFor(() => expect(controller.getFill()).toEqual(OFFER));
    expect(await controller.fillPassword()).toBe("filled");
  });

  it("says when the vault must be unlocked, and why else nothing was typed", async () => {
    const { controller, fillPassword, show } = await withFill({
      identity: null,
      login: "ops@db.example",
    });
    show("[sudo] password for ops: ");
    await vi.waitFor(() => expect(controller.getFill()?.kind).toBe("offer"));
    fillPassword.mockRejectedValueOnce(
      new SessionCommandError({ code: "vault_locked", message: "the vault is locked" }),
    );
    expect(await controller.fillPassword()).toBe("locked");
    fillPassword.mockRejectedValueOnce(
      new SessionCommandError({
        code: "invalid_argument",
        message: "the host was edited since this session opened",
      }),
    );
    expect(await controller.fillPassword()).toBe("failed");
    expect(controller.getFill()).toMatchObject({
      kind: "failed",
      message: "the host was edited since this session opened",
    });
    // The line changes: the message goes.
    show("\r\n$ ");
    await vi.waitFor(() => expect(controller.getFill()).toBeUndefined());
  });

  it("warns when the host shows what was typed, until the line changes", async () => {
    const { controller, show, fillPassword } = await withFill();
    show("[sudo] password for ops: ");
    await vi.waitFor(() => expect(controller.getFill()).toEqual(OFFER));
    // A host that echoes, quickly: what the vault typed comes back at once.
    fillPassword.mockImplementationOnce(async () => show("hunter2"));
    expect(await controller.fillPassword()).toBe("filled");
    await vi.waitFor(() => expect(controller.getFill()?.kind).toBe("echoed"));
    show("\u0015\r\n$ ");
    await vi.waitFor(() => expect(controller.getFill()).toBeUndefined());
  });

  it("does not warn when the prompt shows a star for each key", async () => {
    const { controller, show, fillPassword } = await withFill();
    show("[sudo] password for ops: ");
    await vi.waitFor(() => expect(controller.getFill()).toEqual(OFFER));
    fillPassword.mockImplementationOnce(async () => show("*******"));
    expect(await controller.fillPassword()).toBe("filled");
    await new Promise((resolve) => setTimeout(resolve, 600));
    expect(controller.getFill()).toBeUndefined();
  });
});

const writtenTo = (sessions: FakeSessions) =>
  sessions.session.write.mock.calls.map(([data]) => data).join("");

/** An SSH pane whose shell marks its prompt, waiting at one. */
async function marked() {
  const { sessions, controller } = await running("db.example");
  const show = async (text: string) => {
    sessions.events.onOutput(new TextEncoder().encode(text));
    await new Promise<void>((resolve) => controller.terminal.write("", resolve));
  };
  await show("\u001b]133;A\u0007$ \u001b]133;B\u0007");
  return { sessions, controller, show };
}

describe("TerminalController completing the command being typed", () => {
  it("offers what may follow at a marked prompt, and types the rest without Enter", async () => {
    const { sessions, controller, show } = await marked();
    await show("git checkou");
    expect(await controller.complete()).toBe(true);
    const open = controller.getCompletion();
    expect(open?.current).toBe("checkou");
    const names = open?.items.map((item) => item.name) ?? [];
    expect(names).toContain("checkout");
    controller.acceptCompletion(names.indexOf("checkout"));
    expect(controller.getCompletion()).toBeUndefined();
    await expect.poll(() => writtenTo(sessions)).toBe("t ");
  });

  it("takes only its own keys while open, and lets any other through", async () => {
    const { sessions, controller, show } = await marked();
    controller.focus();
    await show("systemctl re");
    expect(await controller.complete()).toBe(true);
    await userEvent.keyboard("{ArrowDown}");
    expect(controller.getCompletion()?.selected).toBe(1);
    await userEvent.keyboard("{Escape}");
    expect(controller.getCompletion()).toBeUndefined();
    expect(writtenTo(sessions)).toBe("");
    expect(await controller.complete()).toBe(true);
    await userEvent.keyboard("x");
    expect(controller.getCompletion()).toBeUndefined();
    await expect.poll(() => writtenTo(sessions)).toBe("x");
    // Tab takes the selection, and no tab reaches the shell.
    await show("\r\u001b]133;A\u0007$ \u001b]133;B\u0007systemctl resta");
    expect(await controller.complete()).toBe(true);
    await userEvent.keyboard("{Tab}");
    await expect.poll(() => writtenTo(sessions)).toBe("xrt ");
  });

  it("types the rest in linked panes too, as the word's start went there", async () => {
    const { sessions, controller, show } = await marked();
    const heard: string[] = [];
    controller.setInputListener((data) => heard.push(data));
    await show("git checkou");
    expect(await controller.complete()).toBe(true);
    controller.acceptCompletion(0);
    await expect.poll(() => writtenTo(sessions)).toBe("t ");
    expect(heard).toEqual(["t "]);
  });

  it("reads the line again when its echo lands while a spec loads", async () => {
    const { controller, show } = await marked();
    await show("helm ins");
    const opening = controller.complete();
    await show("t");
    expect(await opening).toBe(true);
    expect(controller.getCompletion()?.current).toBe("inst");
  });

  it("lets Enter through to the shell once the list no longer fits the line", async () => {
    const { sessions, controller, show } = await marked();
    controller.focus();
    await show("git checkou");
    expect(await controller.complete()).toBe(true);
    await show("\r\n\u001b]133;A\u0007$ \u001b]133;B\u0007git status");
    await userEvent.keyboard("{Enter}");
    expect(controller.getCompletion()).toBeUndefined();
    await expect.poll(() => writtenTo(sessions)).toBe("\r");
  });

  it("does not start a line at a continuation prompt", async () => {
    const { controller, show } = await marked();
    controller.type("git \\\r");
    await show("git \\\r\n\u001b]133;A;k=s\u0007> \u001b]133;B\u0007ch");
    expect(await controller.complete()).toBe(false);
  });

  it("takes nothing once the host has redrawn the line", async () => {
    const { sessions, controller, show } = await marked();
    await show("git checkou");
    expect(await controller.complete()).toBe(true);
    await show("\r\n\u001b]133;A\u0007$ \u001b]133;B\u0007");
    controller.acceptCompletion(0);
    expect(writtenTo(sessions)).toBe("");
  });

  it("is not at the prompt after Enter, for a shell that sends no C mark", async () => {
    const { controller, show } = await marked();
    expect(controller.canInsertCommand).toBe(true);
    controller.type("mysql\r");
    expect(controller.canInsertCommand).toBe(false);
    await show("mysql\r\nmysql> ");
    expect(await controller.complete()).toBe(false);
    await show("\u001b]133;A\u0007$ \u001b]133;B\u0007");
    expect(controller.canInsertCommand).toBe(true);
  });

  it("takes a B mark only after a prompt's A", async () => {
    const { controller, show } = await marked();
    controller.type("tail -f log\r");
    await show("tail -f log\r\n\u001b]133;C\u0007");
    // A followed log prints a B of its own.
    await show("planted \u001b]133;B\u0007git checkou");
    expect(controller.canInsertCommand).toBe(false);
    expect(await controller.complete()).toBe(false);
  });

  it("offers nothing where it would guess", async () => {
    const { controller, show } = await marked();
    // Text after the cursor.
    await show("git checkou\u001b[2D");
    expect(await controller.complete()).toBe(false);
    // A command running: past the C mark.
    await show("\u001b[2C\r\n\u001b]133;C\u0007");
    expect(await controller.complete()).toBe(false);
    expect(controller.canInsertCommand).toBe(false);
    // A password prompt at a new prompt's place.
    await show("\u001b]133;A\u0007$ \u001b]133;B\u0007");
    await show("\r\n[sudo] password for ops: ");
    expect(await controller.complete()).toBe(false);
    // A shell that marks nothing.
    const plain = await running("db.example");
    plain.sessions.events.onOutput(new TextEncoder().encode("$ git checkou"));
    await new Promise<void>((resolve) => plain.controller.terminal.write("", resolve));
    expect(await plain.controller.complete()).toBe(false);
  });
});

describe("saved panes with a host link", () => {
  const SSH: SessionSpec = {
    kind: "host",
    hostId: "db",
    label: "Database",
    target: { destination: { user: "ops", host: "db", port: 22 }, route: { kind: "direct" } },
  };
  const TMUX: SessionSpec = {
    kind: "tmux",
    hostId: "db",
    label: "Database",
    control: 1,
    window: 1,
    pane: 1,
  };

  it.each([SSH, TMUX])(
    "keeps lost $kind panes cached without reopening or replaying input",
    async (spec) => {
      let publish: ((value: LinkView) => void) | undefined;
      const unsubscribe = vi.fn<() => void>();
      const reconnect = vi.fn<HostLinkClient["reconnect"]>(async () => {});
      const cancel = vi.fn<HostLinkClient["cancel"]>(async () => {});
      const hostLinks: HostLinkClient = {
        subscribe(_id, status) {
          publish = status;
          return unsubscribe;
        },
        reconnect,
        cancel,
        async disable() {},
      };
      const { sessions, controller } = setup({ spec, hostLinks });
      const view = await mount(controller);
      sessions.resolveOpen();
      await vi.waitFor(() => expect(controller.status.kind).toBe("running"));
      controller.type("before\r");
      await vi.waitFor(() => expect(sessions.session.write).toHaveBeenCalledWith("before\r"));
      vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout", "Date"] });
      try {
        sessions.events.onExit(null, true);
        await vi.advanceTimersByTimeAsync(120_000);
      } finally {
        vi.useRealTimers();
      }
      publish?.({ kind: "reconnecting", attempt: 1, retryAtMs: Date.now() + 1000 });
      await expect.element(view.getByTestId("cached-terminal")).toBeVisible();
      controller.type("while lost\r");
      controller.stopReconnecting();
      expect(cancel).toHaveBeenCalledWith("db");
      controller.reconnectNow();
      expect(reconnect).toHaveBeenCalledWith("db", expect.any(Function));
      publish?.({ kind: "stateUnavailable", reason: "Remote sessions could not be verified." });
      await expect.element(view.getByText("SSH is available.", { exact: false })).toBeVisible();
      publish?.({ kind: "connected" });
      globalThis.dispatchEvent(new Event("online"));
      expect(sessions.session.probe).not.toHaveBeenCalled();
      expect(sessions.opened).toHaveLength(1);
      expect(sessions.session.write.mock.calls).toEqual([["before\r"]]);
      expect(controller.status.kind).toBe("cached");
      controller.dispose();
      expect(unsubscribe).toHaveBeenCalledOnce();
    },
  );
});

describe("TerminalController showing a tmux pane", () => {
  it("drops what xterm.js answers, but not a key that looks like an answer", async () => {
    const { sessions, controller } = setup({
      spec: { kind: "tmux", hostId: "db", label: "db", control: 1, window: 1, pane: 1 },
    });
    await mount(controller);
    sessions.resolveOpen();
    await vi.waitFor(() => expect(controller.status.kind).toBe("running"));
    const written = () => sessions.session.write.mock.calls.map(([data]) => data).join("");
    // Device attributes: tmux answers its panes itself.
    controller.terminal.input("\u001b[?1;2c", false);
    // Shift+F3 sends what a cursor report would, and no query was made.
    controller.terminal.input("\u001b[1;2R", false);
    await expect.poll(written).toBe("\u001b[1;2R");
    // A program asks where the cursor is: xterm.js answers, and the
    // answer is tmux's to give.
    sessions.events.onOutput(new TextEncoder().encode("\u001b[6n"));
    await new Promise<void>((resolve) => controller.terminal.write("", resolve));
    controller.terminal.input("x", false);
    await expect.poll(written).toBe("\u001b[1;2Rx");
    // A query cut across two reads still counts.
    sessions.events.onOutput(new TextEncoder().encode("ok\u001b["));
    sessions.events.onOutput(new TextEncoder().encode("6n"));
    await new Promise<void>((resolve) => controller.terminal.write("", resolve));
    controller.terminal.input("y", false);
    await expect.poll(written).toBe("\u001b[1;2Rxy");
  });
});

describe("mostUrgent", () => {
  it("takes the most urgent of a tab's panes", () => {
    expect(mostUrgent([])).toBe("idle");
    expect(mostUrgent(["unread", "idle"])).toBe("unread");
    expect(mostUrgent(["unread", "error", "waiting"])).toBe("error");
    expect(mostUrgent(["waiting", "unread"])).toBe("waiting");
  });
});

function hub() {
  let send: ((event: ZmodemView) => void) | undefined;
  const client = {
    listen: vi.fn<ZmodemClient["listen"]>(async (handler) => {
      send = handler;
    }),
    receive: vi.fn<ZmodemClient["receive"]>(async () => {}),
    choose: vi.fn<ZmodemClient["choose"]>(async () => true),
    cancel: vi.fn<ZmodemClient["cancel"]>(async () => {}),
    reveal: vi.fn<ZmodemClient["reveal"]>(async () => {}),
  };
  const receive = new ZmodemHub(client);
  return { receive, client, send: (event: ZmodemView) => send?.(event) };
}

const banner = (screen: Awaited<ReturnType<typeof mount>>) =>
  screen.getByTestId("receive").query()?.textContent ?? "";

async function receiving() {
  const { receive, client, send } = hub();
  const { sessions, controller } = setup({ spec: sshTo("db"), zmodem: receive });
  const screen = await mount(controller);
  sessions.resolveOpen();
  await vi.waitFor(() => expect(controller.status.kind).toBe("running"));
  return { sessions, controller, screen, client, send };
}

describe("files the host sends", () => {
  it("asks first, and sends the answer for this session only", async () => {
    const { controller, screen, client, send } = await receiving();
    send({ kind: "offered", session: 2, offer: 1, wants: "receive", protocol: "zmodem" });
    expect(controller.getZmodem()).toBeUndefined();
    send({ kind: "offered", session: 1, offer: 1, wants: "receive", protocol: "zmodem" });
    await expect.poll(() => banner(screen)).toContain("wants to send files");
    // A click as it appears was meant for what was there before.
    controller.answerZmodem(true);
    expect(client.receive).not.toHaveBeenCalled();
    await new Promise((resolve) => setTimeout(resolve, SETTLE));
    await screen.getByRole("button", { name: "Receive" }).click();
    expect(client.receive).toHaveBeenCalledWith(1, 1, true);
    // One answer per offer: a second click does nothing.
    await expect.element(screen.getByRole("button", { name: "Receive" })).toBeDisabled();
    controller.answerZmodem(true);
    expect(client.receive).toHaveBeenCalledTimes(1);
  });

  it("shows the accept bar beside the terminal grid, not in it, and sends nothing before an answer", async () => {
    const { sessions, controller, screen, client, send } = await receiving();
    send({ kind: "offered", session: 1, offer: 1, wants: "send", protocol: "trzsz" });
    await expect.poll(() => banner(screen)).toContain("waits for files (trz)");
    const bar = screen.getByTestId("receive").element();
    const grid = screen.getByTestId("terminal-host").element();
    expect(grid.contains(bar)).toBe(false);
    // Both are children of the pane's view.
    expect(bar.parentElement).toBe(grid.parentElement);
    expect(bar.getBoundingClientRect().top).toBeGreaterThanOrEqual(
      grid.getBoundingClientRect().bottom - 1,
    );
    // Nothing went to the backend or the host. An answer before the offer
    // has settled (SETTLE ms) is ignored, so this call is a no-op.
    controller.answerZmodem(true);
    expect(client.choose).not.toHaveBeenCalled();
    expect(client.receive).not.toHaveBeenCalled();
    expect(client.cancel).not.toHaveBeenCalled();
    expect(sessions.session.write).not.toHaveBeenCalled();
  });

  it("keeps keys from the host while files come, and Ctrl+C stops them", async () => {
    const { sessions, controller, screen, client, send } = await receiving();
    send({ kind: "offered", session: 1, offer: 1, wants: "receive", protocol: "zmodem" });
    send({ kind: "started", session: 1, folder: "/d" });
    send({ kind: "file", session: 1, name: "big.bin", size: 4096 });
    send({ kind: "progress", session: 1, bytes: 1024, size: 4096 });
    await expect.poll(() => banner(screen)).toContain("big.bin · 1.0 KB of 4.0 KB");
    controller.focus();
    await userEvent.keyboard("ls");
    controller.terminal.input("\u0003");
    expect(client.cancel).toHaveBeenCalledWith(1);
    send({ kind: "failed", session: 1, reason: "cancelled" });
    await expect.poll(() => banner(screen)).toContain("Transfer stopped: cancelled");
    expect(sessions.session.write).not.toHaveBeenCalled();
    // Keys go in again once it ended.
    await userEvent.keyboard("x");
    await vi.waitFor(() => expect(sessions.session.write).toHaveBeenCalledWith("x"));
  });

  it("names trzsz's tsz and trz in the offer", async () => {
    const { screen, send } = await receiving();
    send({ kind: "offered", session: 1, offer: 1, wants: "receive", protocol: "trzsz" });
    await expect.poll(() => banner(screen)).toContain("wants to send files (tsz)");
    send({ kind: "offered", session: 1, offer: 2, wants: "send", protocol: "trzsz" });
    await expect.poll(() => banner(screen)).toContain("waits for files (trz)");
  });

  it("lets the user choose files for rz, and says what went", async () => {
    const { controller, screen, client, send } = await receiving();
    send({ kind: "offered", session: 1, offer: 1, wants: "send", protocol: "zmodem" });
    await expect.poll(() => banner(screen)).toContain("waits for files (rz)");
    await new Promise((resolve) => setTimeout(resolve, SETTLE));
    await screen.getByRole("button", { name: "Choose files…" }).click();
    expect(client.choose).toHaveBeenCalledWith(1, 1);
    expect(client.receive).not.toHaveBeenCalled();
    send({ kind: "started", session: 1, folder: null });
    send({ kind: "file", session: 1, name: "notes.txt", size: 4096 });
    await expect.poll(() => banner(screen)).toContain("Sending notes.txt");
    send({
      kind: "finished",
      session: 1,
      folder: null,
      files: ["notes.txt"],
      moreFiles: 0,
      skipped: ["old.log"],
      moreSkipped: 0,
    });
    await expect.poll(() => banner(screen)).toContain("Sent notes.txt");
    await expect.poll(() => banner(screen)).toContain("the host skipped: old.log");
    await expect
      .element(screen.getByRole("button", { name: "Show folder" }))
      .not.toBeInTheDocument();
    controller.dismissZmodem();
  });

  it("says why an answer failed, and declines the offer", async () => {
    const { controller, screen, client, send } = await receiving();
    client.receive.mockRejectedValueOnce(new Error("could not open Downloads/Tauminus"));
    send({ kind: "offered", session: 1, offer: 1, wants: "receive", protocol: "zmodem" });
    await new Promise((resolve) => setTimeout(resolve, SETTLE));
    await screen.getByRole("button", { name: "Receive" }).click();
    await expect.poll(() => banner(screen)).toContain("could not open Downloads/Tauminus");
    expect(client.cancel).toHaveBeenCalledWith(1);
    await screen.getByRole("button", { name: "Close" }).click();
    await vi.waitFor(() => expect(controller.getZmodem()).toBeUndefined());
  });

  it("names what came and what was skipped, and a decline shows nothing", async () => {
    const { controller, screen, client, send } = await receiving();
    send({ kind: "offered", session: 1, offer: 1, wants: "receive", protocol: "zmodem" });
    await new Promise((resolve) => setTimeout(resolve, SETTLE));
    await screen.getByRole("button", { name: "Decline" }).click();
    expect(client.receive).toHaveBeenCalledWith(1, 1, false);
    send({ kind: "declined", session: 1 });
    await vi.waitFor(() => expect(controller.getZmodem()).toBeUndefined());
    send({ kind: "offered", session: 1, offer: 1, wants: "receive", protocol: "zmodem" });
    send({ kind: "started", session: 1, folder: "/d" });
    send({
      kind: "finished",
      session: 1,
      folder: "/d",
      files: ["a.txt"],
      moreFiles: 2,
      skipped: ["eviltxt.exe"],
      moreSkipped: 0,
    });
    await expect.poll(() => banner(screen)).toContain("Received a.txt and 2 more");
    await expect.poll(() => banner(screen)).toContain("skipped");
    await screen.getByRole("button", { name: "Show folder" }).click();
    expect(client.reveal).toHaveBeenCalled();
    await screen.getByRole("button", { name: "Close" }).click();
    await vi.waitFor(() => expect(controller.getZmodem()).toBeUndefined());
  });
});
