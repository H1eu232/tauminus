// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { userEvent } from "vitest/browser";
import { render } from "vitest-browser-react";

import {
  type AgentStartView,
  type GridSize,
  type ConnectionView,
  type FreshnessView,
  type HerdrScreen,
  type HostLinkClient,
  type LinkView,
  type HostRuntimeView,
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

import { loadKeymap } from "@/features/keymap/editing.ts";
import { ENTER_GUARD_MS } from "@/design/focus.ts";

import { ACK_THRESHOLD_BYTES } from "./ack-batcher.ts";
import { TerminalController, mostUrgent } from "./controller.ts";
import { OutputScheduler } from "./output-scheduler.ts";
import type { RecordedCommand } from "./recorder.ts";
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

/** A promise the test settles by hand. */
function deferred() {
  let resolve!: () => void;
  const promise = new Promise<void>((done) => {
    resolve = done;
  });
  return { promise, resolve };
}

const bytes = (length: number) => new Uint8Array(length).fill(0x61);
const sshTo = (host: string): SessionSpec => ({
  kind: "host",
  hostId: host,
  label: host,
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

/**
 * A pane to `host`, connected: over SSH, or over Telnet, the one kind a lost
 * connection leaves failed until the user retries (a saved SSH host's pane
 * keeps its screen cached instead).
 */
async function running(host: string, over: "ssh" | "telnet" = "ssh") {
  const spec: SessionSpec =
    over === "ssh" ? sshTo(host) : { kind: "telnet", hostId: host, label: host };
  const { sessions, controller } = setup({ spec });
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
  it("keeps the manually typed line when an automatic Enter is refused", async () => {
    const { controller } = await running("web");
    controller.type("manual");
    const finish = vi.fn<(sent: boolean) => void>();
    controller.withAutomaticInput({ write: async () => false, finish }, () =>
      controller.type("\r"),
    );
    await expect.poll(() => finish.mock.calls).toEqual([[false]]);
    expect(controller.canSendFromTrigger).toBe(false);
  });

  it("settles unused automatic admissions and drops automatic input behind a cancelled paste", async () => {
    const { controller, sessions } = await running("web");
    const write = vi.fn<(session: TerminalSession, data: string) => Promise<boolean>>(
      async () => true,
    );
    const unused = vi.fn<(sent: boolean) => void>();
    controller.withAutomaticInput({ write, finish: unused }, () => {});
    expect(unused.mock.calls).toEqual([[false]]);

    const paste = vi.fn<(sent: boolean) => void>();
    const following = vi.fn<(sent: boolean) => void>();
    controller.withAutomaticInput({ write, finish: paste }, () =>
      controller.type("one\rtwo\r", { paste: true }),
    );
    expect(controller.getPasteRequest()).toBeDefined();
    controller.withAutomaticInput({ write, finish: following }, () => controller.type("three"));
    controller.answerPaste(false);
    expect(paste.mock.calls).toEqual([[false]]);
    expect(following.mock.calls).toEqual([[false]]);
    expect(write).not.toHaveBeenCalled();
    expect(sessions.session.write).not.toHaveBeenCalled();
  });

  it("holds its first open until the pane it replaces has closed its session", async () => {
    const { sessions, controller } = setup({
      spec: {
        kind: "runtime",
        hostId: "web",
        label: "web",
        key: { instance: "tmux:1:2", runtimeId: "$0" },
        witness: 1,
      },
    });
    const late = deferred();
    controller.holdOpenUntil(late.promise);
    await mount(controller);
    // The old session's permit is not back yet: nothing is opened.
    await new Promise((resolve) => setTimeout(resolve, 50));
    expect(sessions.opened).toHaveLength(0);
    late.resolve();
    await vi.waitFor(() => expect(sessions.opened).toHaveLength(1));
  });

  it.each([
    ["the client ended: the app attaches the key, nothing opens again", true, 1],
    ["the client is alive: the pane opens again as it was", false, 2],
  ])("Try again on a window's pane, where %s", async (_name, ended, opens) => {
    const retryByKey = vi.fn<() => boolean>(() => ended);
    const { sessions, controller } = setup({
      spec: {
        kind: "runtime",
        hostId: "web",
        label: "web",
        key: { instance: "tmux:1:2", runtimeId: "$0" },
        witness: 1,
        control: 7,
        window: 0,
        pane: 1,
      },
      retryByKey,
    });
    await mount(controller);
    sessions.rejectOpen(offline());
    await vi.waitFor(() => expect(controller.status.kind).toBe("failed"));
    controller.retry();
    await new Promise((resolve) => setTimeout(resolve, 30));
    expect(retryByKey).toHaveBeenCalledOnce();
    expect(sessions.opened).toHaveLength(opens);
  });

  it.each([
    ["a switch chain A to B to C", 2],
    ["a switch chain A to B to C to D", 3],
    ["a switch chain of eight", 7],
  ])("keeps the oldest outstanding close in a replacement chain: %s", async (_name, switches) => {
    // A backend with room for exactly one session whose close takes a moment:
    // an open that comes before the oldest permit is back is refused.
    let live = 0;
    const refused: string[] = [];
    const backend: SessionClient = {
      async open(spec) {
        if (live >= 1) {
          refused.push(spec.kind);
          throw new SessionCommandError({ code: "limit_reached", message: "full" });
        }
        live += 1;
        return {
          ...new FakeSessions().session,
          async close() {
            await new Promise((resolve) => setTimeout(resolve, 80));
            live -= 1;
          },
        };
      },
    };
    const make = () => {
      const controller = new TerminalController(backend, { spec: sshTo("a") });
      controllers.push(controller);
      return controller;
    };
    let current = make();
    await mount(current);
    await vi.waitFor(() => expect(current.status.kind).toBe("running"));
    // Each switch replaces the pane before the previous one has opened.
    for (let n = 0; n < switches; n += 1) {
      const old = current;
      old.dispose();
      current = make();
      current.holdOpenUntil(old.closed);
      // oxlint-disable-next-line no-await-in-loop -- one pane at a time, as a person clicks
      await mount(current);
    }
    await vi.waitFor(() => expect(current.status.kind).toBe("running"), { timeout: 5000 });
    expect(refused).toEqual([]);
    expect(live).toBe(1);
  });

  it("keeps a host suggestion out of the terminal and accepts only its next word", async () => {
    let unlocked = true;
    let changed: (() => void) | undefined;
    const { sessions, controller } = setup({
      suggestions: {
        current: () => (unlocked ? "host" : undefined),
        read: async () => ({ history: ["git status --short"], snippets: [] }),
        subscribe: (fn) => {
          changed = fn;
          return () => {};
        },
      },
    });
    await mount(controller);
    sessions.resolveOpen();
    await vi.waitFor(() => expect(controller.status.kind).toBe("running"));
    sessions.events.onOutput(new TextEncoder().encode("\x1b]133;A\x07$ \x1b]133;B\x07git"));
    await vi.waitFor(() =>
      expect(document.querySelector(".terminal-history-suggestion")?.textContent).toBe(
        " status --short",
      ),
    );
    const buffer = controller.terminal.buffer.active;
    expect(buffer.getLine(buffer.cursorY)?.translateToString(true)).toBe("$ git");
    expect(controller.screenSnapshot()).not.toContain("status --short");
    controller.focus();
    await userEvent.keyboard("{Control>}{ArrowRight}{/Control}");
    await vi.waitFor(() =>
      expect(sessions.session.write.mock.calls.map(([text]) => text)).toContain(" status"),
    );
    sessions.events.onOutput(new TextEncoder().encode(" status"));
    await vi.waitFor(() =>
      expect(document.querySelector(".terminal-history-suggestion")?.textContent).toBe(" --short"),
    );
    unlocked = false;
    changed?.();
    await vi.waitFor(() =>
      expect(document.querySelector(".terminal-history-suggestion")).toBeNull(),
    );
    expect(sessions.session.write.mock.calls.map(([text]) => text)).not.toContain("\r");
  });
  it("keeps a held accept valid through cursor-only output and drops it when the line changes", async () => {
    const { sessions, controller } = setup({
      suggestions: {
        current: () => "a",
        read: async () => ({ history: ["git status --short"], snippets: [] }),
        subscribe: () => () => {},
      },
    });
    await mount(controller);
    sessions.resolveOpen();
    await vi.waitFor(() => expect(controller.status.kind).toBe("running"));
    sessions.events.onOutput(new TextEncoder().encode("\x1b]133;A\x07$ \x1b]133;B\x07git"));
    await vi.waitFor(() =>
      expect(document.querySelector(".terminal-history-suggestion")?.textContent).toBe(
        " status --short",
      ),
    );
    const held = deferred();
    let valid: (() => boolean) | undefined;
    controller.setInputListener(undefined, (_data, check) => {
      valid = check;
      return held.promise.then(() => false);
    });
    controller.focus();
    await userEvent.keyboard("{ArrowRight}");
    await vi.waitFor(() => expect(valid).toBeDefined());
    // Hides the cursor; the paste mode after it marks the chunk as parsed.
    sessions.events.onOutput(new TextEncoder().encode("\x1b[?25l\x1b[?2004h"));
    await vi.waitFor(() => expect(controller.terminal.modes.bracketedPasteMode).toBe(true));
    expect(valid?.()).toBe(true);
    sessions.events.onOutput(new TextEncoder().encode("x"));
    await vi.waitFor(() => expect(valid?.()).toBe(false));
    held.resolve();
  });
  it.each([
    ["{ArrowRight}", " status --short"],
    ["{End}", " status --short"],
    ["{Tab}", "\t"],
    ["{ArrowUp}", "\x1b[A"],
    ["{ArrowDown}", "\x1b[B"],
    ["{Control>}r{/Control}", "\x12"],
  ])("handles %s at a ghost without taking the shell's other keys", async (keys, expected) => {
    const { sessions, controller } = setup({
      suggestions: {
        current: () => "a",
        read: async () => ({ history: ["git status --short"], snippets: [] }),
        subscribe: () => () => {},
      },
    });
    await mount(controller);
    sessions.resolveOpen();
    await vi.waitFor(() => expect(controller.status.kind).toBe("running"));
    sessions.events.onOutput(new TextEncoder().encode("\x1b]133;A\x07$ \x1b]133;B\x07git"));
    await vi.waitFor(() =>
      expect(document.querySelector(".terminal-history-suggestion")?.textContent).toBe(
        " status --short",
      ),
    );
    controller.focus();
    await userEvent.keyboard(keys);
    await vi.waitFor(() =>
      expect(sessions.session.write.mock.calls.map(([text]) => text)).toEqual([expected]),
    );
  });
  it("drops the ghost when the cursor moves before a literal space or the alternate screen opens", async () => {
    const { sessions, controller } = setup({
      suggestions: {
        current: () => "a",
        read: async () => ({ history: ["git status"], snippets: [] }),
        subscribe: () => () => {},
      },
    });
    await mount(controller);
    sessions.resolveOpen();
    await vi.waitFor(() => expect(controller.status.kind).toBe("running"));
    const echo = (text: string) => sessions.events.onOutput(new TextEncoder().encode(text));
    const suffix = () =>
      controller.terminal.element?.querySelector(".terminal-history-suggestion")?.textContent;
    echo("\x1b]133;A\x07$ \x1b]133;B\x07git ");
    await vi.waitFor(() => expect(suffix()).toBe("status"));
    echo("\x1b[D");
    await vi.waitFor(() => expect(suffix()).toBeUndefined());
    echo("\x1b[C");
    await vi.waitFor(() => expect(suffix()).toBe("status"));
    echo("\x1b[?1049h");
    await vi.waitFor(() => expect(suffix()).toBeUndefined());
  });

  it.each([
    ["other", "ctrl+arrowright", "{Control>}{ArrowRight}{/Control}", "\x1b[1;5C"],
    ["mac", "alt+arrowright", "{Alt>}{ArrowRight}{/Alt}", "\x1b[1;3C"],
  ] as const)(
    "keeps the %s word chord in the terminal with a saved app override",
    async (platform, chord, keys, shellKey) => {
      const { keymap, problems } = loadKeymap(
        JSON.stringify({ [platform]: { "vault.open": [chord] } }),
        platform,
      );
      expect(problems).toContainEqual({
        action: "vault.open",
        binding: chord,
        reason: "passed to the terminal",
      });
      const { sessions, controller } = setup({
        mac: platform === "mac",
        suggestions: {
          current: () => "db",
          read: async () => ({ history: ["git status --short"], snippets: [] }),
          subscribe: () => () => {},
        },
      });
      controller.setKeyHandler((event) => keymap.match(event) !== undefined);
      await mount(controller);
      sessions.resolveOpen();
      await vi.waitFor(() => expect(controller.status.kind).toBe("running"));
      controller.focus();
      await userEvent.keyboard(keys);
      await vi.waitFor(() => expect(sessions.session.write.mock.calls.flat()).toEqual([shellKey]));
      sessions.events.onOutput(new TextEncoder().encode("\x1b]133;A\x07$ \x1b]133;B\x07git"));
      await vi.waitFor(() =>
        expect(document.querySelector(".terminal-history-suggestion")?.textContent).toBe(
          " status --short",
        ),
      );
      await userEvent.keyboard(keys);
      await vi.waitFor(() =>
        expect(sessions.session.write.mock.calls.flat()).toEqual([shellKey, " status"]),
      );
    },
  );

  it.each(["prefix", "prompt"])(
    "rejects an already visible suffix after its %s changes",
    async (change) => {
      const read = vi
        .fn<() => Promise<{ history: string[]; snippets: string[] }>>()
        .mockResolvedValueOnce({ history: ["git status"], snippets: [] })
        .mockResolvedValue({ history: [], snippets: [] });
      const { sessions, controller } = setup({
        suggestions: { current: () => "host", read, subscribe: () => () => {} },
      });
      await mount(controller);
      sessions.resolveOpen();
      await vi.waitFor(() => expect(controller.status.kind).toBe("running"));
      const prompt = "\x1b]133;A\x07$ \x1b]133;B\x07git";
      const write = (text: string) =>
        new Promise<void>((resolve) => controller.terminal.write(text, resolve));
      await write(prompt);
      await vi.waitFor(() =>
        expect(document.querySelector(".terminal-history-suggestion")?.textContent).toBe(" status"),
      );
      await write(change === "prefix" ? "x" : "\r\n" + prompt);
      controller.focus();
      await userEvent.keyboard("{End}");
      await vi.waitFor(() => expect(sessions.session.write.mock.calls.flat()).toContain("\x1b[F"));
      expect(sessions.session.write.mock.calls.flat()).not.toContain(" status");
    },
  );

  it("repositions an eligible visible suffix after the terminal grid changes", async () => {
    const { sessions, controller } = setup({
      suggestions: {
        current: () => "db",
        read: async () => ({ history: ["git status"], snippets: [] }),
        subscribe: () => () => {},
      },
    });
    await mount(controller);
    sessions.resolveOpen();
    await vi.waitFor(() => expect(controller.status.kind).toBe("running"));
    const registered = vi.spyOn(controller.terminal, "registerDecoration");
    sessions.events.onOutput(new TextEncoder().encode("\x1b]133;A\x07$ \x1b]133;B\x07git"));
    const ghost = () =>
      controller.terminal.element?.querySelector(".terminal-history-suggestion")?.textContent;
    await vi.waitFor(() => expect(ghost()).toBe(" status"));
    const previous = registered.mock.results.at(-1)!.value!;
    controller.terminal.resize(controller.terminal.cols + 1, controller.terminal.rows);
    expect(previous.isDisposed).toBe(true);
    await vi.waitFor(() => expect(registered.mock.results.at(-1)?.value?.isDisposed).toBe(false));
    await vi.waitFor(() => expect(ghost()).toBe(" status"));
  });

  it("ignores delayed history after a new prompt even when the same prefix is echoed", async () => {
    let finish!: (data: { history: string[]; snippets: string[] }) => void;
    const read = vi
      .fn<() => Promise<{ history: string[]; snippets: string[] }>>()
      .mockImplementationOnce(
        () =>
          new Promise((resolve) => {
            finish = resolve;
          }),
      )
      .mockResolvedValue({ history: [], snippets: [] });
    const { sessions, controller } = setup({
      suggestions: { current: () => "a", read, subscribe: () => () => {} },
    });
    await mount(controller);
    sessions.resolveOpen();
    await vi.waitFor(() => expect(controller.status.kind).toBe("running"));
    const echo = (s: string) => sessions.events.onOutput(new TextEncoder().encode(s));
    const prompt = "\x1b]133;A\x07$ \x1b]133;B\x07git";
    echo(prompt);
    await vi.waitFor(() => expect(read).toHaveBeenCalledOnce());
    echo("\r\n" + prompt);
    await vi.waitFor(() => expect(read).toHaveBeenCalledTimes(2));
    finish({ history: ["git secret"], snippets: [] });
    await new Promise((resolve) => setTimeout(resolve, 5));
    expect(document.querySelector(".terminal-history-suggestion")).toBeNull();
    controller.focus();
    await userEvent.keyboard("{End}");
    expect(sessions.session.write.mock.calls.map(([text]) => text)).not.toContain(" secret");
  });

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

  it("emits command completion from a hidden pane only on a shell end marker", async () => {
    const ended = vi.fn<() => void>();
    const { sessions, controller } = setup({ onCommandEnded: ended });
    await mount(controller);
    sessions.resolveOpen();
    await vi.waitFor(() => expect(controller.status.kind).toBe("running"));
    controller.setWatched(false);
    sessions.events.onOutput(
      new TextEncoder().encode("\u001b]133;C\u0007plain output\u001b]133;D;0\u0007"),
    );
    await vi.waitFor(() => expect(ended).toHaveBeenCalledOnce());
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
    });
    afterEach(() => vi.useRealTimers());

    it("waits for an explicit retry through focus, network recovery and time passing", async () => {
      const { sessions, controller } = await running("a1", "telnet");
      sessions.events.onExit(null, true);
      expect(controller.status).toMatchObject({ kind: "failed", afterLoss: true });
      globalThis.dispatchEvent(new Event("focus"));
      globalThis.dispatchEvent(new Event("online"));
      await vi.advanceTimersByTimeAsync(120_000);
      expect(sessions.opened).toHaveLength(1);

      controller.retry();
      controller.retry();
      expect(sessions.opened).toHaveLength(2);
      sessions.rejectOpen(offline());
      await vi.waitFor(() =>
        expect(controller.status).toMatchObject({ kind: "failed", afterLoss: true }),
      );
      expect(await wholeScreen(controller)).toContain("[connection lost]");
    });

    it("tells a plain agent's loss apart and starts a new agent only when asked", async () => {
      const request: AgentStartView = {
        hostId: "web",
        cli: "codex",
        args: ["--model", "fast"],
        projectId: null,
        folder: "/srv/app",
        executable: null,
      };
      const take = vi.fn<() => AgentStartView | undefined>(() => request);
      const { sessions, controller } = setup({
        spec: {
          kind: "plain-agent",
          label: "Codex",
          hostId: "web",
          hostLabel: "web",
          takeRequest: take,
        },
      });
      const view = await mount(controller);
      sessions.resolveOpen();
      await vi.waitFor(() => expect(controller.status.kind).toBe("running"));
      sessions.events.onOutput(new TextEncoder().encode("agent output\r\n"));
      sessions.events.onExit(null, true);

      expect(controller.status).toMatchObject({
        kind: "failed",
        afterLoss: true,
        agentLost: true,
        message: expect.stringContaining("The agent may still be running there"),
      });
      const screen = await wholeScreen(controller);
      expect(screen).toContain("agent output");
      expect(screen).toContain("[connection lost]");
      globalThis.dispatchEvent(new Event("focus"));
      globalThis.dispatchEvent(new Event("online"));
      await vi.advanceTimersByTimeAsync(120_000);
      expect(sessions.opened).toHaveLength(1);
      expect(take).toHaveBeenCalledTimes(1);

      await view.getByRole("button", { name: "Start new agent" }).click();
      expect(sessions.opened).toHaveLength(2);
      const again = sessions.opened[1]?.spec;
      expect(again).toMatchObject({ kind: "plain-agent", hostId: "web", hostLabel: "web" });
      if (again?.kind !== "plain-agent") throw new Error("not a plain agent");
      expect(again.takeRequest?.()).toEqual(request);
      expect(again.takeRequest?.()).toBeUndefined();
      expect(take).toHaveBeenCalledTimes(1);
    });

    it("keeps Start new agent after a rejected attempt and opens once per click", async () => {
      const request: AgentStartView = {
        hostId: "web",
        cli: "codex",
        args: [],
        projectId: null,
        folder: "/srv/app",
        executable: null,
      };
      const { sessions, controller } = setup({
        spec: {
          kind: "plain-agent",
          label: "Codex",
          hostId: "web",
          hostLabel: "web",
          takeRequest: () => request,
        },
      });
      const view = await mount(controller);
      sessions.resolveOpen();
      await vi.waitFor(() => expect(controller.status.kind).toBe("running"));
      sessions.events.onExit(null, true);
      const start = view.getByRole("button", { name: "Start new agent" });

      // The host is reconnecting: the backend refuses the new agent.
      await start.click();
      expect(sessions.opened).toHaveLength(2);
      sessions.rejectOpen(offline());
      await vi.waitFor(() =>
        expect(controller.status).toMatchObject({
          kind: "failed",
          afterLoss: true,
          agentLost: true,
        }),
      );
      // Nothing starts an agent on its own, and Retry replays nothing.
      controller.retry();
      globalThis.dispatchEvent(new Event("focus"));
      globalThis.dispatchEvent(new Event("online"));
      await vi.advanceTimersByTimeAsync(120_000);
      expect(sessions.opened).toHaveLength(2);

      // Reconnected, the person asks again and gets a new request.
      await start.click();
      expect(sessions.opened).toHaveLength(3);
      const third = sessions.opened[2]?.spec;
      if (third?.kind !== "plain-agent") throw new Error("not a plain agent");
      expect(third.takeRequest?.()).toEqual(request);
      expect(third.takeRequest?.()).toBeUndefined();
      sessions.resolveOpen();
      await vi.waitFor(() => expect(controller.status.kind).toBe("running"));
      expect(sessions.opened).toHaveLength(3);
    });

    it("retries a create that made its session by attaching its key, never by creating again", async () => {
      const key = { instance: "tmux:4242:1700000000", runtimeId: "$3" };
      const { sessions, controller } = setup({
        spec: { kind: "runtime-new", hostId: "web", label: "web", name: "work" },
      });
      await mount(controller);
      expect(sessions.opened[0]?.spec.kind).toBe("runtime-new");
      // The host made the session, then the link dropped.
      sessions.events.runtime?.created({ key, witness: 1_700_000_005 });
      sessions.rejectOpen(offline());
      await vi.waitFor(() => expect(controller.status.kind).toBe("failed"));
      controller.retry();
      expect(sessions.opened).toHaveLength(2);
      expect(sessions.opened[1]?.spec).toMatchObject({
        kind: "runtime",
        hostId: "web",
        key,
        witness: 1_700_000_005,
      });
    });

    it("retries a create that made nothing as a create", async () => {
      const { sessions, controller } = setup({
        spec: { kind: "runtime-new", hostId: "web", label: "web" },
      });
      await mount(controller);
      sessions.rejectOpen(offline());
      await vi.waitFor(() => expect(controller.status.kind).toBe("failed"));
      controller.retry();
      expect(sessions.opened[1]?.spec.kind).toBe("runtime-new");
    });

    it("keeps the screen and drops keys typed before an explicit retry is running", async () => {
      const { sessions, controller } = await running("a5", "telnet");
      sessions.events.onExit(null, true);
      expect(controller.terminal.options.disableStdin).toBe(true);
      controller.type("ls\r");
      controller.retry();
      controller.type("pwd\r");
      sessions.resolveOpen();
      await vi.waitFor(() => expect(controller.status.kind).toBe("running"));
      expect(controller.terminal.options.disableStdin).toBe(false);
      await vi.advanceTimersByTimeAsync(10);
      expect(sessions.session.write).not.toHaveBeenCalled();
      const screen = await wholeScreen(controller);
      expect(screen).toMatch(/\[connection lost\][\s\S]*\[connected again\]/u);
    });

    it("stays failed when the loss beats the retry's reply", async () => {
      const { sessions, controller } = await running("a3", "telnet");
      sessions.events.onExit(null, true);
      controller.retry();
      sessions.events.onExit(null, true);
      sessions.resolveOpen();
      await vi.advanceTimersByTimeAsync(120_000);
      expect(controller.status).toMatchObject({ kind: "failed", afterLoss: true });
      expect(sessions.opened).toHaveLength(2);
    });

    it("withdraws a question and closes a session that opens after tab close", async () => {
      const { sessions, controller } = await running("b4", "telnet");
      sessions.events.onExit(null, true);
      controller.retry();
      const answer = sessions.events.onPrompt?.({ kind: "password", endpoint: "ops@b4" });
      const signal = sessions.events.signal;
      expect(controller.getPrompt()).toBeDefined();
      controller.dispose();
      expect(signal?.aborted).toBe(true);
      await expect(answer).resolves.toEqual({ kind: "cancel" });
      sessions.resolveOpen();
      await vi.waitFor(() => expect(sessions.session.close).toHaveBeenCalledOnce());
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
    });

    it("keeps the lost host link on a mosh exit", async () => {
      const { sessions, controller } = setup({
        spec: { kind: "mosh", hostId: "web", label: "web" },
      });
      await mount(controller);
      sessions.resolveOpen();
      await vi.waitFor(() => expect(controller.status.kind).toBe("running"));
      sessions.events.onExit(null, true);
      expect(controller.status).toEqual({ kind: "exited", code: null, lost: true });
      expect(sessions.opened).toHaveLength(1);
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
      kind: "host",
      hostId: "h1",
      label: "db",
      target: { destination: { user: "a", host: "db", port: 2222 }, route: { kind: "direct" } },
    };
    const controller = new TerminalController(sessions, { spec });
    controllers.push(controller);
    expect(controller.defaultTitle).toBe("db");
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
        kind: "host",
        hostId: "h1",
        label: "db",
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
        kind: "host",
        hostId: "h1",
        label: "db",
        target: { destination: { user: "a", host: "db", port: 22 }, route: { kind: "direct" } },
      },
    });
    controllers.push(controller);
    const screen = await mount(controller);
    sessions.rejectOpen(
      new SessionCommandError({ code: "host_key_changed", message: "recorded at kh:3" }),
    );
    await expect
      .element(screen.getByRole("heading", { name: "Warning: the host key for db has changed" }))
      .toBeVisible();
    await expect.element(screen.getByText("recorded at kh:3")).toBeVisible();
    expect(screen.getByRole("button", { name: "Try again" }).query()).toBeNull();
  });

  it("names a refused jump host from the class the backend gives", async () => {
    const sessions = new FakeSessions();
    const controller = new TerminalController(sessions, {
      spec: {
        kind: "host",
        hostId: "h1",
        label: "db",
        target: { destination: { user: "a", host: "db", port: 22 }, route: { kind: "direct" } },
      },
    });
    controllers.push(controller);
    const screen = await mount(controller);
    sessions.rejectOpen(
      new SessionCommandError({
        code: "connect_failed",
        message: "jump host bastion refused the forward",
        class: "proxyOrJump",
      }),
    );
    await expect
      .element(screen.getByRole("heading", { name: "Could not reach db through its jump host" }))
      .toBeVisible();
    await expect.element(screen.getByRole("alert")).toHaveAttribute("data-class", "proxyOrJump");
    await expect.element(screen.getByRole("button", { name: "Try again" })).toBeVisible();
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

/** Types `line` and presses Enter, which the guard holds for its question. */
async function submit(controller: TerminalController, line: string) {
  controller.focus();
  await userEvent.keyboard(line);
  await expect.poll(() => screenText(controller).endsWith(line)).toBe(true);
  await userEvent.keyboard("{Enter}");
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

  /** A guarded pane on `HOST`; `prod` gives the host the prod tag. */
  function guarded({
    prod = false,
    record,
  }: { prod?: boolean; record?: (entry: RecordedCommand) => void } = {}) {
    const checked: string[] = [];
    let listener: (() => void) | undefined;
    const source = {
      on: true,
      prod: () => prod,
      name: () => "db-prod",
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
          class: line ? (prod ? "highImpact" : "ask") : "clean",
        } as const;
      },
      toggle: (on: boolean) => {
        source.on = on;
        listener?.();
      },
    };
    const { sessions, controller } = setup({
      spec: HOST,
      guard: source,
      ...(record ? { record } : {}),
    });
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

    // The Enter that opened it confirms nothing; a later Enter lands on Cancel.
    await userEvent.keyboard("{Enter}");
    await expect.element(dialog).toBeVisible();
    await new Promise((resolve) => setTimeout(resolve, ENTER_GUARD_MS + 60));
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
    await view.getByRole("button", { name: "Cancel" }).click();
    await expect.element(view.getByTestId("guard-dialog")).not.toBeInTheDocument();
    controller.focus();
    // Ctrl+U clears the line the guard kept: the shell still waits.
    await userEvent.keyboard("{Control>}u{/Control}");
    await vi.waitFor(() => expect(controller.canInsertCommand).toBe(true));
  });

  it("draws nothing in the terminal area to mark a guarded host", async () => {
    const { controller } = guarded({ prod: true });
    const view = await mount(controller);
    expect(view.getByTestId("prod-status").query()).toBeNull();
    expect(view.container.textContent).not.toContain("PROD");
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

  /** A guarded pane, connected, with a view. */
  async function connected(options: Parameters<typeof guarded>[0] = {}) {
    const pane = guarded(options);
    const view = await mount(pane.controller);
    pane.sessions.resolveOpen();
    await vi.waitFor(() => expect(pane.controller.status.kind).toBe("running"));
    const writes = () => pane.sessions.session.write.mock.calls.map(([data]) => data);
    return { ...pane, view, writes };
  }

  it("runs on a prod host only once the field holds the host name exactly", async () => {
    const { controller, view, writes } = await connected({ prod: true });
    await submit(controller, "rm -rf /srv");

    await expect
      .element(view.getByRole("dialog", { name: "Confirm production command" }))
      .toBeVisible();
    await expect.element(view.getByText("Production", { exact: true })).toBeVisible();
    await expect.element(view.getByRole("heading", { name: "Run on production?" })).toBeVisible();
    await expect.element(view.getByTestId("guard-text")).toHaveTextContent("rm -rf /srv");
    const field = view.getByRole("textbox", { name: "Type the host name to confirm" });
    const run = view.getByRole("button", { name: "Run on db-prod" });
    await expect.element(field).toHaveFocus();
    await expect.element(run).toHaveAttribute("aria-disabled", "true");

    const near = [
      "db-pro",
      "DB-PROD",
      "Db-prod",
      " db-prod",
      "db-prod ",
      "db\u2010prod", // a hyphen that is not U+002D
      "db-pr\u043Ed", // a Cyrillic o
      "db-prod\u200B", // a zero-width space
    ];
    // One after another: each name is typed into the same field.
    await near.reduce(async (before, wrong) => {
      await before;
      await field.fill(wrong);
      await expect.element(run).toHaveAttribute("aria-disabled", "true");
      await run.click({ force: true });
      await userEvent.keyboard("{Enter}");
    }, Promise.resolve());
    expect(writes()).not.toContain("\r");
    await expect.element(view.getByTestId("guard-dialog")).toBeVisible();

    await field.fill("db-prod");
    await expect.element(run).not.toHaveAttribute("aria-disabled", "true");
    await run.click();
    await expect.poll(writes).toContain("\r");
    await expect.element(view.getByTestId("guard-dialog")).not.toBeInTheDocument();
  });

  it("sends nothing on Cancel and leaves the command on the line", async () => {
    const { controller, view, writes } = await connected({ prod: true });
    await submit(controller, "rm -rf /srv");
    await view.getByRole("textbox", { name: "Type the host name to confirm" }).fill("db-prod");
    await view.getByRole("button", { name: "Cancel" }).click();
    await expect.element(view.getByTestId("guard-dialog")).not.toBeInTheDocument();
    expect(writes()).not.toContain("\r");
    expect(screenText(controller)).toBe("rm -rf /srv");
  });

  it("asks before Escape throws away a typed host name", async () => {
    const { controller, view, writes } = await connected({ prod: true });
    await submit(controller, "rm -rf /srv");
    const field = view.getByRole("textbox", { name: "Type the host name to confirm" });
    await field.fill("db");

    await userEvent.keyboard("{Escape}");
    await expect
      .element(view.getByRole("heading", { name: "Discard unsaved input?" }))
      .toBeVisible();
    await view.getByRole("button", { name: "Keep editing" }).click();
    await expect.element(field).toHaveValue("db");

    await userEvent.keyboard("{Escape}");
    await view.getByRole("button", { name: "Discard" }).click();
    await expect.element(view.getByTestId("guard-dialog")).not.toBeInTheDocument();
    expect(writes()).not.toContain("\r");
    expect(screenText(controller)).toBe("rm -rf /srv");

    // An empty field has nothing to lose: Escape closes at once.
    controller.focus();
    await userEvent.keyboard("{Enter}");
    await expect.element(field).toHaveFocus();
    await userEvent.keyboard("{Escape}");
    await expect.element(view.getByTestId("guard-dialog")).not.toBeInTheDocument();
    expect(writes()).not.toContain("\r");
  });

  it("shows every line of a long multi-line paste on a prod host", async () => {
    const { controller, view, writes } = await connected({ prod: true });
    const lines = Array.from({ length: 400 }, (_, i) => `echo line-${String(i).padStart(3, "0")}`);
    lines.push("rm -rf /srv/last");
    controller.terminal.paste(`${lines.join("\n")}\n`);

    await expect
      .element(view.getByRole("dialog", { name: "Confirm production command" }))
      .toBeVisible();
    const shown = view.getByTestId("guard-text").element().textContent ?? "";
    expect(shown.length).toBeGreaterThan(4000);
    for (const line of lines) expect(shown).toContain(line);
    expect(shown).not.toContain("more characters");
    await expect.element(view.getByRole("button", { name: "Paste into db-prod" })).toBeVisible();
    expect(writes()).toEqual([]);
  });

  it("confirms a multi-line paste without findings on a prod host, every line shown", async () => {
    const { controller, view, writes } = await connected({ prod: true });
    const lines = Array.from({ length: 400 }, (_, i) => `echo line-${String(i).padStart(3, "0")}`);
    controller.terminal.paste(`${lines.join("\n")}\n`);

    await expect
      .poll(() => view.getByRole("heading").query()?.textContent)
      .toBe("Paste 400 lines into db-prod?");
    await expect.element(view.getByRole("button", { name: "Cancel" })).toHaveFocus();
    const shown = view.getByTestId("guard-text").element().textContent ?? "";
    for (const line of lines) expect(shown).toContain(line);
    await view.getByRole("button", { name: "Cancel" }).click();
    expect(writes()).toEqual([]);
  });

  it("shows the command as text with its control characters made visible", async () => {
    const { controller, view } = await connected();
    controller.type("rm -rf /tmp/\u001b[2Kx\u202Ey <b>z</b>\u0007\r");
    const text = view.getByTestId("guard-text");
    await expect.element(text).toBeVisible();
    expect(text.element().textContent).toBe("rm -rf /tmp/^[[2Kx<U+202E>y <b>z</b>^G\n");
    expect(text.element().querySelector("b")).toBeNull();
  });

  it("writes a refused command to no history, and a confirmed one once", async () => {
    const recorded: RecordedCommand[] = [];
    const { controller, view, writes } = await connected({
      record: (entry) => recorded.push(entry),
    });
    controller.terminal.write("$ ");
    await submit(controller, "rm -rf /srv");
    await new Promise((resolve) => setTimeout(resolve, ENTER_GUARD_MS + 60));
    await view.getByRole("button", { name: "Cancel" }).click();
    await expect.element(view.getByTestId("guard-dialog")).not.toBeInTheDocument();
    controller.focus();
    await userEvent.keyboard("{Enter}");
    await view.getByRole("button", { name: "Run" }).click();
    await expect.poll(writes).toContain("\r");
    await expect.poll(() => screenText(controller)).toBe("$ rm -rf /srv");
    controller.dispose();
    expect(recorded.map((entry) => entry.command)).toEqual(["rm -rf /srv"]);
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

/** A host link status as the backend streams it. */
function linkStatus(
  connection: ConnectionView,
  runtime: HostRuntimeView = { kind: "unchecked" },
  freshness: FreshnessView = { kind: "cached", atMs: Date.now() },
): LinkView {
  return {
    kind: "status",
    connection,
    runtime,
    freshness,
    runtimes: [],
    survivesLogout: "unknown",
    survivesReboot: "unknown",
  };
}

describe("saved panes with a host link", () => {
  const SSH: SessionSpec = {
    kind: "host",
    hostId: "db",
    label: "Database",
    target: { destination: { user: "ops", host: "db", port: 22 }, route: { kind: "direct" } },
  };
  const TMUX: SessionSpec = {
    kind: "runtime",
    hostId: "db",
    label: "Database",
    key: { instance: "tmux:1:2", runtimeId: "$0" },
    witness: 3,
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
      publish?.(
        linkStatus({
          kind: "reconnecting",
          attempt: 1,
          retryAtMs: Date.now() + 1000,
          reason: "The SSH link stopped answering",
          class: "timeout",
        }),
      );
      await expect.element(view.getByTestId("cached-terminal")).toBeVisible();
      await expect
        .element(view.getByText("Input is locked until the host reconnects", { exact: false }))
        .toBeVisible();
      controller.type("while lost\r");
      controller.stopReconnecting();
      expect(cancel).toHaveBeenCalledWith("db");
      controller.reconnectNow();
      expect(reconnect).toHaveBeenCalledWith("db", expect.any(Function));
      // Connected, but the host's state is unreadable: the connection stays
      // and the runtime axis says why.
      publish?.(
        linkStatus(
          { kind: "connected" },
          { kind: "checkFailed", reason: "Remote sessions could not be verified." },
        ),
      );
      await expect
        .element(
          view.getByText("Check failed: Remote sessions could not be verified.", { exact: false }),
        )
        .toBeVisible();
      publish?.(linkStatus({ kind: "connected" }));
      globalThis.dispatchEvent(new Event("online"));
      expect(sessions.opened).toHaveLength(1);
      expect(sessions.session.write.mock.calls).toEqual([["before\r"]]);
      expect(controller.status.kind).toBe("cached");
      controller.dispose();
      expect(unsubscribe).toHaveBeenCalledOnce();
    },
  );
});

/** A host link client whose status the test publishes. */
function linked() {
  let publish: ((value: LinkView) => void) | undefined;
  const hostLinks: HostLinkClient = {
    subscribe(_id, status) {
      publish = status;
      return () => {};
    },
    reconnect: async () => {},
    cancel: async () => {},
    async disable() {},
  };
  return { hostLinks, publish: (view: LinkView) => publish?.(view) };
}

/** What the session was sent, joined. */
/** One frame of a counter a session draws over its whole screen. */
function counterFrame(n: number): string {
  return `\u001b[H\u001b[2Jcount ${n}\r\n$ `;
}

function sent(sessions: FakeSessions): string {
  return sessions.session.write.mock.calls.map(([data]) => data).join("");
}

function bytesOf(value: string): Uint8Array {
  return new TextEncoder().encode(value);
}
/** The backend's mark that the session's first screen is complete. */
const DRAWN = new Uint8Array(0);
/** The rows on screen, as text. */
function viewportText(controller: TerminalController): string {
  const buffer = controller.terminal.buffer.active;
  return Array.from(
    { length: controller.terminal.rows },
    (_, row) => buffer.getLine(buffer.baseY + row)?.translateToString(true) ?? "",
  ).join("\n");
}

/** The rows above the screen, as text. */
function scrollbackText(controller: TerminalController): string {
  const buffer = controller.terminal.buffer.active;
  return Array.from(
    { length: buffer.baseY },
    (_, row) => buffer.getLine(row)?.translateToString(true) ?? "",
  ).join("\n");
}

/**
 * A full redraw of `lines` as tmux 3.4 writes it on attach (captured from
 * `tmux attach` on a 40x10 PTY): home, each row ended with EL and the next
 * reached with CR LF, the status line on the last row when there is one,
 * and the cursor put back at the end of the last line.
 */
function redraw(controller: TerminalController, lines: readonly string[], status?: string): string {
  const rows = controller.terminal.rows;
  const body = Array.from(
    { length: status === undefined ? rows : rows - 1 },
    (_, row) => `${lines[row] ?? ""}\u001b[K`,
  );
  if (status !== undefined) body.push(`\u001b[30m\u001b[42m${status}\u001b(B\u001b[m`);
  const cursor = `\u001b[${lines.length};${(lines.at(-1)?.length ?? 0) + 1}H`;
  return `\u001b[H${body.join("\r\n")}${cursor}`;
}

/**
 * Waits until the terminal's size held for a while: the bar under a cached
 * pane changes with its step, and the rows with it, which a redraw built
 * for the old size would not fit.
 */
async function settledSize(controller: TerminalController): Promise<void> {
  const size = () => `${controller.terminal.cols}x${controller.terminal.rows}`;
  await vi.waitFor(
    async () => {
      const before = size();
      await new Promise((resolve) => setTimeout(resolve, 100));
      expect(size()).toBe(before);
    },
    { timeout: 5000 },
  );
}

/** A few turns of the event loop and a frame, for output to be parsed. */
function parsed(): Promise<unknown> {
  return new Promise((resolve) => setTimeout(resolve, 100));
}

describe("a cached runtime pane on a host link", () => {
  const VERIFIED: SessionSpec = {
    kind: "runtime",
    hostId: "db",
    label: "Database",
    key: { instance: "tmux:1:2", runtimeId: "$0" },
    witness: 3,
  };
  const FRESH = linkStatus(
    { kind: "connected" },
    { kind: "running", version: null },
    { kind: "live", atMs: 1 },
  );

  async function cachedPane(
    screen?: string,
    timing: { markWaitMs?: number; checkRetryMs?: number } = {},
  ) {
    const links = linked();
    const { sessions, controller } = setup({
      spec: VERIFIED,
      hostLinks: links.hostLinks,
      ...timing,
    });
    const view = await mount(controller);
    sessions.resolveOpen();
    await vi.waitFor(() => expect(controller.status.kind).toBe("running"));
    if (screen !== undefined) {
      sessions.events.onOutput(bytesOf(screen));
      await parsed();
    }
    sessions.events.onExit(null, true);
    await expect.element(view.getByTestId("cached-terminal")).toBeVisible();
    await view.getByTestId("terminal-host").click();
    return { links, sessions, controller, view };
  }

  it("keeps the Cached bar and the lock through a greeting, and opens on the first screen's mark", async () => {
    const { links, sessions, controller, view } = await cachedPane();
    await userEvent.keyboard("a");

    // The link is back, its host state not read yet: the same verified
    // session attaches again by its key; the bar and the lock stay.
    links.publish(linkStatus({ kind: "connected" }, { kind: "unchecked" }, { kind: "neverRead" }));
    expect(sessions.opened).toHaveLength(2);
    expect(sessions.opened[1]?.spec).toEqual(VERIFIED);
    sessions.resolveOpen();
    // A greeting, then quiet: no screen is marked, so nothing opens, even
    // once the host's state is fresh.
    sessions.events.onOutput(bytesOf("Welcome to db\r\n"));
    links.publish(FRESH);
    await parsed();
    await userEvent.keyboard("b");
    expect(controller.status.kind).toBe("cached");
    await expect.element(view.getByTestId("cached-terminal")).toBeVisible();

    // The redraw and its mark: keys open once xterm applied it.
    sessions.events.onOutput(bytesOf("\u001b[H\u001b[2J$ "));
    sessions.events.onOutput(DRAWN);
    await vi.waitFor(() => expect(controller.status.kind).toBe("running"));
    expect(controller.terminal.options.disableStdin).toBe(false);
    await expect.element(view.getByTestId("cached-terminal")).not.toBeInTheDocument();
    await userEvent.keyboard("c");
    await expect.poll(() => sent(sessions)).toBe("c");
  });

  it("opens on the mark however busy the output after it, with the host's inventory not read", async () => {
    const { links, sessions, controller } = await cachedPane();
    // Connected, and the host's state not read: the pane's own session is
    // what its screen waits for.
    links.publish(linkStatus({ kind: "connected" }, { kind: "unchecked" }, { kind: "neverRead" }));
    sessions.resolveOpen();
    sessions.events.onOutput(bytesOf("\u001b[H\u001b[2J$ top"));
    await parsed();
    expect(controller.status.kind).toBe("cached");
    sessions.events.onOutput(DRAWN);
    // A program that prints all the time, as top does.
    const busy = setInterval(() => sessions.events.onOutput(bytesOf("\u001b[Hload 0.42")), 10);
    try {
      await vi.waitFor(() => expect(controller.status.kind).toBe("running"));
      expect(controller.terminal.options.disableStdin).toBe(false);
      await userEvent.keyboard("{Control>}c{/Control}");
      await expect.poll(() => sent(sessions)).toBe("\u0003");
    } finally {
      clearInterval(busy);
    }
  });

  /**
   * The attach answers, its client marking a first screen or not, and tmux
   * taking screen checks for it or not.
   */
  const attachedAs = (
    sessions: FakeSessions,
    at: number,
    firstScreenMark: boolean,
    checkScreen?: () => Promise<void>,
  ) =>
    sessions.opened[at]?.events.runtime?.attached({
      key: VERIFIED.key,
      witness: VERIFIED.witness,
      path: "pty",
      firstScreenMark,
      ...(checkScreen ? { checkScreen } : {}),
    });

  /** A pane cached over "cached top", attached again by a client that marks no first screen. */
  const markerless = async () => {
    const pane = await cachedPane("cached top\r\n");
    pane.links.publish(FRESH);
    attachedAs(pane.sessions, 1, false);
    pane.sessions.resolveOpen();
    await vi.waitFor(() => expect(pane.controller.canShowLiveSession).toBe(true));
    return pane;
  };

  /** A running pane whose output lane runs its turns only when the test lets it. */
  const heldLane = async () => {
    const tasks: (() => void)[] = [];
    const output = new OutputScheduler({
      slice: 1024,
      direct: 1,
      turnMs: 1000,
      stallMs: 60_000,
      post: (task) => tasks.push(task),
      hidden: () => false,
    });
    const drain = async () => {
      for (let turn = 0; turn < 6; turn += 1) {
        while (tasks.length > 0) tasks.shift()?.();
        // oxlint-disable-next-line no-await-in-loop -- each turn waits for xterm
        await parsed();
      }
    };
    const links = linked();
    const { sessions, controller } = setup({ spec: VERIFIED, hostLinks: links.hostLinks, output });
    const view = await mount(controller);
    sessions.resolveOpen();
    await vi.waitFor(() => expect(controller.status.kind).toBe("running"));
    return { drain, links, sessions, controller, view };
  };

  /**
   * The old stream's last output, `old`, still waits in the lane when it is
   * lost. The pane attaches again with a marked client, and the person
   * shows the live screen: the cached screen is to go aside.
   */
  const showLiveOver = async (old: string) => {
    const pane = await heldLane();
    const { links, sessions, controller, view } = pane;
    sessions.events.onOutput(bytesOf(old));
    sessions.events.onExit(null, true);
    await expect.element(view.getByTestId("cached-terminal")).toBeVisible();
    await view.getByTestId("terminal-host").click();
    links.publish(FRESH);
    attachedAs(sessions, 1, true);
    sessions.resolveOpen();
    await vi.waitFor(() => expect(controller.canShowLive).toBe(true));
    controller.showLive();
    await vi.waitFor(() => expect(sessions.opened).toHaveLength(3));
    attachedAs(sessions, 2, true);
    sessions.resolveOpen();
    await parsed();
    // The new attach's acknowledgement only switches a mode.
    sessions.events.onOutput(bytesOf("\u001b[?25l"));
    await parsed();
    return pane;
  };

  it("keeps the cached screen over an attach that marks no first screen, until the person shows the live session", async () => {
    const { sessions, controller, view } = await markerless();
    // Its acknowledgement, a clear, and the redraw after it, each in a batch
    // of its own: none of it is shown, and nothing opens.
    const batches = [
      "\u001b[?1049h\u001b[?25l",
      "\u001b[H\u001b[2J",
      redraw(controller, ["$ vim", "press a key"], "[0] 0:vim*"),
    ];
    for (const batch of batches) {
      sessions.events.onOutput(bytesOf(batch));
      // oxlint-disable-next-line no-await-in-loop -- each batch is checked on its own
      await parsed();
      expect(viewportText(controller)).toContain("cached top");
      expect(viewportText(controller)).not.toContain("press a key");
      expect(controller.status.kind).toBe("cached");
      // oxlint-disable-next-line no-await-in-loop -- each batch is checked on its own
      await userEvent.keyboard("a");
      expect(sent(sessions)).toBe("");
    }
    await expect.element(view.getByText(/never says when its screen is complete/u)).toBeVisible();
    expect(controller.canShowLive).toBe(false);
    await view.getByRole("button", { name: "Show live session" }).click();
    // The cached screen is gone, its scrollback too: the pane shows what the
    // attach wrote from its start, read only.
    await vi.waitFor(() => expect(viewportText(controller)).toContain("press a key"));
    expect(viewportText(controller)).not.toContain("cached top");
    expect(scrollbackText(controller)).not.toContain("cached top");
    expect(controller.status.kind).toBe("cached");
    await expect.element(view.getByText(/cannot verify a fresh screen/u)).toBeVisible();
    await expect.element(view.getByRole("button", { name: "Take input" })).not.toBeInTheDocument();
    await userEvent.keyboard("b");
    expect(sent(sessions)).toBe("");
  });

  it("keeps a markerless live screen read only, blank, drawn or updating", async () => {
    const { sessions, controller, view } = await markerless();
    // The client acknowledged and nothing else came: no output is held.
    await view.getByRole("button", { name: "Show live session" }).click();
    await vi.waitFor(() => expect(controller.liveSessionReadOnly).toBe(true));
    // The reset is applied and the screen is blank: read only, with nothing
    // that opens input.
    expect(viewportText(controller)).not.toContain("cached top");
    expect(controller.getLiveSession()).toBe("unmarked");
    await expect.element(view.getByText(/cannot verify a fresh screen/u)).toBeVisible();
    await expect.element(view.getByRole("button", { name: "Take input" })).not.toBeInTheDocument();
    const locked = async (key: string) => {
      await view.getByTestId("terminal-host").click();
      await userEvent.keyboard(key);
      await parsed();
      expect(sent(sessions)).toBe("");
      expect(controller.status.kind).toBe("cached");
      expect(controller.terminal.options.disableStdin).toBe(true);
    };
    await locked("{Control>}c{/Control}");
    // Herdr's acknowledgement (focus reporting on), a focus report and an
    // erase: still locked.
    sessions.events.onOutput(
      bytesOf("\u001b[?1049h\u001b[?1004h\u001b[I\u001b[O\u001b[H\u001b[2J"),
    );
    await parsed();
    await locked("{Control>}c{/Control}");
    // A full redraw, then quiet: nothing verifies it complete, so still
    // locked.
    sessions.events.onOutput(bytesOf(redraw(controller, ["top", "load 0"], "herdr")));
    await vi.waitFor(() => expect(viewportText(controller)).toContain("load 0"));
    await new Promise((resolve) => setTimeout(resolve, 300));
    await locked("a");
    // A monitor that keeps updating: still locked through the updates.
    let tick = 0;
    const updates = setInterval(() => {
      tick += 1;
      sessions.events.onOutput(bytesOf(`\u001b[2;1Hload ${tick}\u001b[K`));
    }, 20);
    try {
      await vi.waitFor(() => expect(tick).toBeGreaterThan(5));
      await locked("{Control>}c{/Control}");
      await expect
        .element(view.getByRole("button", { name: "Take input" }))
        .not.toBeInTheDocument();
    } finally {
      clearInterval(updates);
    }
  });

  it("keeps a markerless redraw held after the line feed into its last row locked, before and after its last bytes", async () => {
    const { sessions, controller, view } = await markerless();
    await view.getByRole("button", { name: "Show live session" }).click();
    await vi.waitFor(() => expect(controller.liveSessionReadOnly).toBe(true));
    await settledSize(controller);
    const full = redraw(controller, ["$ vim", "press a key"], "[0] 0:vim*");
    // A split PTY without Sync: the redraw stops right after the line feed
    // into its last row, the status line still to come.
    const held = full.lastIndexOf("\r\n") + 2;
    sessions.events.onOutput(bytesOf(full.slice(0, held)));
    await vi.waitFor(() => expect(viewportText(controller)).toContain("press a key"));
    expect(controller.terminal.buffer.active.cursorY).toBe(controller.terminal.rows - 1);
    // The person tries to take input during the pause: there is nothing to
    // take it with, and Ctrl+C and keys reach nothing.
    await new Promise((resolve) => setTimeout(resolve, 500));
    await expect.element(view.getByRole("button", { name: "Take input" })).not.toBeInTheDocument();
    await view.getByTestId("terminal-host").click();
    await userEvent.keyboard("{Control>}c{/Control}a");
    await parsed();
    expect(sent(sessions)).toBe("");
    expect(controller.status.kind).toBe("cached");
    expect(controller.terminal.options.disableStdin).toBe(true);
    // The status line comes: the screen is complete, and nothing says so,
    // so the pane stays read only.
    sessions.events.onOutput(bytesOf(full.slice(held)));
    await vi.waitFor(() => expect(viewportText(controller)).toContain("[0] 0:vim*"));
    await new Promise((resolve) => setTimeout(resolve, 300));
    await userEvent.keyboard("{Control>}c{/Control}b");
    await parsed();
    expect(sent(sessions)).toBe("");
    expect(controller.status.kind).toBe("cached");
    expect(controller.terminal.options.disableStdin).toBe(true);
  });

  it("opens a Herdr live screen to the same session once it matches a screen read after the reset, never over a partial redraw", async () => {
    const pane = await cachedPane("cached top\r\n", { checkRetryMs: 50 });
    const { links, sessions, controller, view } = pane;
    // What the core paints for a new observer when the pane reads; until
    // the reset, nothing may be read.
    let core: string | undefined;
    const readScreen = vi.fn<() => Promise<HerdrScreen>>(async () => {
      if (core === undefined) {
        throw new SessionCommandError({ code: "check_failed", message: "not whole" });
      }
      return {
        cols: controller.terminal.cols,
        rows: controller.terminal.rows,
        paint: bytesOf(`\u0018\u001b[H\u001b[2J${core}\u001b]2;vim\u001b\\\u001b[?9001l`),
      };
    });
    links.publish(FRESH);
    sessions.opened[1]?.events.runtime?.attached({
      key: VERIFIED.key,
      witness: VERIFIED.witness,
      path: "pty",
      firstScreenMark: false,
      readScreen,
    });
    sessions.resolveOpen();
    await vi.waitFor(() => expect(controller.canShowLiveSession).toBe(true));
    expect(controller.getLiveSession()).toBe("comparable");
    await expect.element(view.getByText(/matches the screen Herdr paints/u)).toBeVisible();
    await new Promise((resolve) => setTimeout(resolve, 200));
    expect(readScreen).not.toHaveBeenCalled();
    await view.getByRole("button", { name: "Show live session" }).click();
    await vi.waitFor(() => expect(controller.liveSessionReadOnly).toBe(true));
    expect(controller.getLiveSession()).toBe("comparing");
    await expect.element(view.getByText(/compares it with the screen Herdr/u)).toBeVisible();
    await settledSize(controller);
    // The core's screen is whole; the pane got its redraw up to the line
    // feed into the last row, the status line still to come.
    const full = redraw(controller, ["$ vim", "press a key"], "[0] 0:vim*");
    const held = full.lastIndexOf("\r\n") + 2;
    core = full;
    sessions.events.onOutput(bytesOf(`\u001b[?1004h${full.slice(0, held)}`));
    await vi.waitFor(() => expect(viewportText(controller)).toContain("press a key"));
    const asked = readScreen.mock.calls.length;
    await vi.waitFor(() => expect(readScreen.mock.calls.length).toBeGreaterThan(asked + 1));
    // Every read differs from the partial redraw: Ctrl+C and keys reach
    // nothing.
    await view.getByTestId("terminal-host").click();
    await userEvent.keyboard("{Control>}c{/Control}a");
    await parsed();
    expect(sent(sessions)).toBe("");
    expect(controller.status.kind).toBe("cached");
    expect(controller.terminal.options.disableStdin).toBe(true);
    // The rest of the redraw comes: the next read matches, and input opens
    // to the same session, with no attach in between.
    const session = sessions.session;
    sessions.events.onOutput(bytesOf(full.slice(held)));
    await vi.waitFor(() => expect(controller.status.kind).toBe("running"), { timeout: 5000 });
    expect(sessions.opened).toHaveLength(2);
    expect(sessions.session).toBe(session);
    expect(viewportText(controller)).toContain("[0] 0:vim*");
    await view.getByTestId("terminal-host").click();
    await userEvent.keyboard("{Control>}c{/Control}b");
    await expect.poll(() => sent(sessions)).toBe("\u0003b");
    // Reads stop once the screen is fresh.
    const reads = readScreen.mock.calls.length;
    await new Promise((resolve) => setTimeout(resolve, 400));
    expect(readScreen).toHaveBeenCalledTimes(reads);
  });

  /**
   * A Herdr pane shown live, read only, whose session draws a counter every
   * 100 ms. `paintOf` gives the frame the core paints for a read, from the
   * frame the pane got last. Gives the controller and the frames sent.
   */
  const countingPane = async (paintOf: (latest: number) => number) => {
    const pane = await cachedPane("cached top\r\n", { checkRetryMs: 50 });
    const { links, sessions, controller, view } = pane;
    let latest: number | undefined;
    const readScreen = vi.fn<() => Promise<HerdrScreen>>(async () => {
      const painted = latest === undefined ? -1 : paintOf(latest);
      if (painted < 0) {
        throw new SessionCommandError({ code: "check_failed", message: "not whole" });
      }
      return {
        cols: controller.terminal.cols,
        rows: controller.terminal.rows,
        paint: bytesOf(`\u0018${counterFrame(painted)}\u001b[?9001l`),
      };
    });
    links.publish(FRESH);
    sessions.opened[1]?.events.runtime?.attached({
      key: VERIFIED.key,
      witness: VERIFIED.witness,
      path: "pty",
      firstScreenMark: false,
      readScreen,
    });
    sessions.resolveOpen();
    await vi.waitFor(() => expect(controller.canShowLiveSession).toBe(true));
    await view.getByRole("button", { name: "Show live session" }).click();
    await vi.waitFor(() => expect(controller.liveSessionReadOnly).toBe(true));
    await settledSize(controller);
    let next = 0;
    const counter = setInterval(() => {
      sessions.events.onOutput(bytesOf(counterFrame(next)));
      latest = next;
      next += 1;
    }, 100);
    return { controller, sessions, view, readScreen, stop: () => clearInterval(counter) };
  };

  it("opens the same Herdr session when its observer paint arrives more than 128 parsed writes late", async () => {
    const { links, sessions, controller, view } = await cachedPane("old screen\r\n", {
      checkRetryMs: 50,
    });
    let deliver!: (screen: HerdrScreen) => void;
    const pending = new Promise<HerdrScreen>((resolve) => {
      deliver = resolve;
    });
    const readScreen = vi.fn<() => Promise<HerdrScreen>>(() => pending);
    links.publish(FRESH);
    sessions.opened[1]?.events.runtime?.attached({
      key: VERIFIED.key,
      witness: VERIFIED.witness,
      path: "pty",
      firstScreenMark: false,
      readScreen,
    });
    sessions.resolveOpen();
    await vi.waitFor(() => expect(controller.canShowLiveSession).toBe(true));
    await view.getByRole("button", { name: "Show live session" }).click();
    await vi.waitFor(() => expect(readScreen).toHaveBeenCalledOnce());
    await settledSize(controller);
    const session = sessions.session;
    const screen = {
      cols: controller.terminal.cols,
      rows: controller.terminal.rows,
      paint: bytesOf(`\u0018${counterFrame(0)}\u001b[?9001l`),
    };
    for (let frame = 0; frame <= 140; frame += 1) {
      sessions.events.onOutput(bytesOf(counterFrame(frame)));
      // oxlint-disable-next-line no-await-in-loop -- each distinct screen must have been parsed.
      await vi.waitFor(
        () => expect(viewportText(controller).split("\n")[0]).toBe(`count ${frame}`),
        { interval: 1 },
      );
    }
    expect(controller.terminal.options.disableStdin).toBe(true);
    deliver(screen);
    await vi.waitFor(() => expect(controller.status.kind).toBe("running"));
    expect(sessions.opened).toHaveLength(2);
    expect(sessions.session).toBe(session);
    await view.getByTestId("terminal-host").click();
    await userEvent.keyboard("{Control>}c{/Control}b");
    await expect.poll(() => sent(sessions)).toBe("\u0003b");
  }, 15000);

  it("opens a Herdr live screen that changes every 100 ms when a read paints a frame it already showed", async () => {
    // Each read paints the frame two before the last one the pane got: the
    // live screen never equals it at the moment it is compared.
    const { controller, sessions, view, readScreen, stop } = await countingPane(
      (latest) => latest - 2,
    );
    try {
      await vi.waitFor(() => expect(controller.status.kind).toBe("running"), { timeout: 8000 });
    } finally {
      stop();
    }
    expect(readScreen).toHaveBeenCalled();
    expect(sessions.opened).toHaveLength(2);
    await view.getByTestId("terminal-host").click();
    await userEvent.keyboard("{Control>}c{/Control}b");
    await expect.poll(() => sent(sessions)).toBe("\u0003b");
  });

  it("opens a Herdr live screen that changes every 100 ms when it reaches a frame a read painted before", async () => {
    // Each read paints the frame after the last one the pane got.
    const { controller, sessions, readScreen, stop } = await countingPane((latest) => latest + 1);
    try {
      await vi.waitFor(() => expect(controller.status.kind).toBe("running"), { timeout: 8000 });
    } finally {
      stop();
    }
    expect(readScreen).toHaveBeenCalled();
    expect(sent(sessions)).toBe("");
    expect(controller.terminal.options.disableStdin).toBe(false);
  });

  it("discards the cached screen only after the old stream's queued output", async () => {
    const { drain, links, sessions, controller, view } = await heldLane();
    sessions.events.onOutput(bytesOf("old text\r\n"));
    sessions.events.onExit(null, true);
    await expect.element(view.getByTestId("cached-terminal")).toBeVisible();
    links.publish(FRESH);
    attachedAs(sessions, 1, false);
    sessions.resolveOpen();
    sessions.events.onOutput(bytesOf("$ "));
    await vi.waitFor(() => expect(controller.canShowLiveSession).toBe(true));
    controller.showLiveSession();
    await parsed();
    // The reset waits for the old output still in the lane.
    expect(controller.liveSessionReadOnly).toBe(false);
    await drain();
    await vi.waitFor(() => expect(controller.liveSessionReadOnly).toBe(true));
    await drain();
    expect(viewportText(controller)).not.toContain("old text");
    expect(scrollbackText(controller)).not.toContain("old text");
    expect(viewportText(controller)).toContain("$");
    // Still read only: the person takes input.
    expect(controller.status.kind).toBe("cached");
    expect(controller.terminal.options.disableStdin).toBe(true);
  });

  it("sets the cached screen aside only after the old stream's queued output, and says so only then", async () => {
    const { drain, sessions, controller, view } = await showLiveOver("old text\r\n");
    // The reset waits for the old output: the old screen still shows, and
    // the bar keeps its cached time.
    expect(viewportText(controller)).toContain("connection lost");
    expect(controller.liveReadOnly).toBe(false);
    await expect.element(view.getByText(/^Cached at /u)).toBeVisible();
    await expect
      .element(view.getByText(/the screen above is the session/u))
      .not.toBeInTheDocument();
    await drain();
    // The old output went with the cached screen, after it was parsed.
    expect(scrollbackText(controller)).toContain("old text");
    expect(viewportText(controller)).not.toContain("old text");
    expect(controller.status.kind).toBe("cached");
    // Only now does the bar say the screen is the session's own.
    expect(controller.liveReadOnly).toBe(true);
    await expect.element(view.getByText(/the screen above is the session/u)).toBeVisible();
    await view.getByTestId("terminal-host").click();
    await userEvent.keyboard("a");
    expect(sent(sessions)).toBe("");
  });

  it.each([
    ["on the normal screen", "old text\r\n\u001b[1;5r"],
    ["on the alternate screen", "\u001b[?1049h\u001b[Hold text\r\n\u001b[1;5r"],
  ])(
    "sets the cached screen aside after old output that set scroll margins %s",
    async (_where, old) => {
      const { drain, sessions, controller, view } = await showLiveOver(old);
      await drain();
      expect(controller.terminal.buffer.active.type).toBe("normal");
      expect(viewportText(controller)).not.toContain("old text");
      expect(viewportText(controller)).not.toContain("connection lost");
      expect(controller.status.kind).toBe("cached");
      await view.getByTestId("terminal-host").click();
      await userEvent.keyboard("a");
      expect(sent(sessions)).toBe("");
    },
  );

  it("keeps the lock through a scrollback clear and a bare screen clear, until the redraw's mark", async () => {
    const { links, sessions, controller } = await cachedPane("cached top\r\n");
    links.publish(FRESH);
    sessions.opened[1]?.events.runtime?.attached({
      key: VERIFIED.key,
      witness: VERIFIED.witness,
      path: "pty",
      firstScreenMark: true,
    });
    sessions.resolveOpen();
    await vi.waitFor(() => expect(controller.canShowLive).toBe(true));
    // A login message with a scrollback clear, then a batch that only
    // clears the screen: neither is the redraw's end.
    sessions.events.onOutput(bytesOf("Last login: today\r\n\u001b[3J"));
    await parsed();
    expect(controller.status.kind).toBe("cached");
    sessions.events.onOutput(bytesOf("\u001b[?1049h\u001b[H\u001b[2J"));
    await parsed();
    expect(controller.status.kind).toBe("cached");
    await userEvent.keyboard("a");
    expect(sent(sessions)).toBe("");
    // The redraw comes later, and its mark opens input.
    sessions.events.onOutput(bytesOf("$ "));
    sessions.events.onOutput(DRAWN);
    await vi.waitFor(() => expect(controller.status.kind).toBe("running"));
    await userEvent.keyboard("b");
    await expect.poll(() => sent(sessions)).toBe("b");
  });

  it("attaches again with the cached screen aside, and opens on the new attach's mark", async () => {
    const { links, sessions, controller, view } = await cachedPane("cached top\r\n");
    links.publish(FRESH);
    sessions.opened[1]?.events.runtime?.attached({
      key: VERIFIED.key,
      witness: VERIFIED.witness,
      path: "pty",
      firstScreenMark: true,
    });
    sessions.resolveOpen();
    // tmux set not to write synchronized output: the redraw comes without
    // its end, and nothing opens by itself. What came so far is drawn
    // over the cached screen, which still shows.
    sessions.events.onOutput(bytesOf("partial "));
    await parsed();
    expect(controller.status.kind).toBe("cached");
    await userEvent.keyboard("a");
    expect(sent(sessions)).toBe("");
    await expect
      .element(view.getByText(/If that does not come, show the live screen/u))
      .toBeVisible();
    await view.getByRole("button", { name: "Show live screen" }).click();
    await vi.waitFor(() => expect(sessions.opened).toHaveLength(3));
    expect(sessions.session.close).toHaveBeenCalled();
    expect(sessions.opened[2]?.spec).toEqual(VERIFIED);
    sessions.opened[2]?.events.runtime?.attached({
      key: VERIFIED.key,
      witness: VERIFIED.witness,
      path: "pty",
      firstScreenMark: true,
    });
    sessions.resolveOpen();
    await parsed();
    // The cached screen is in the scrollback; the acknowledgement alone
    // opens nothing.
    expect(scrollbackText(controller)).toContain("cached top");
    expect(viewportText(controller)).not.toContain("cached top");
    expect(controller.status.kind).toBe("cached");
    expect(controller.liveReadOnly).toBe(true);
    await expect
      .element(view.getByText(/read only until the session says it is complete/u))
      .toBeVisible();
    await userEvent.keyboard("a");
    expect(sent(sessions)).toBe("");
    sessions.events.onOutput(bytesOf("live$ "));
    sessions.events.onOutput(DRAWN);
    await vi.waitFor(() => expect(controller.status.kind).toBe("running"));
    expect(viewportText(controller)).toContain("live$");
    await userEvent.keyboard("b");
    await expect.poll(() => sent(sessions)).toBe("b");
  });

  /**
   * A pane cached over "cached top", attached again by a marked client whose
   * mark never comes (terminal-overrides took `Sync` away), shown live with
   * Show live screen, its mark awaited for `markWaitMs`.
   */
  const markedLive = async (markWaitMs: number) => {
    const pane = await cachedPane("cached top\r\n", { markWaitMs });
    const { links, sessions, view } = pane;
    links.publish(FRESH);
    attachedAs(sessions, 1, true);
    sessions.resolveOpen();
    await view.getByRole("button", { name: "Show live screen" }).click();
    await vi.waitFor(() => expect(sessions.opened).toHaveLength(3));
    attachedAs(sessions, 2, true);
    sessions.resolveOpen();
    await parsed();
    return pane;
  };

  it("keeps a split tmux redraw without its mark locked, held or complete, and opens on the mark", async () => {
    const { sessions, controller, view } = await markedLive(1500);
    await settledSize(controller);
    // A window split in two panes, on tmux whose terminal-overrides took
    // `Sync` away: the redraw comes without its mark, held after the line
    // feed into its last row, the status line still to come.
    const full = `\u001b[?1049h${redraw(controller, ["left$  \u2502 right$", "       \u2502"], "[0] 0:sh*")}`;
    const held = full.lastIndexOf("\r\n") + 2;
    sessions.events.onOutput(bytesOf(full.slice(0, held)));
    await vi.waitFor(() => expect(viewportText(controller)).toContain("right$"));
    expect(controller.getLiveSession()).toBe("marking");
    await expect
      .element(view.getByText(/read only until the session says it is complete/u))
      .toBeVisible();
    // Past the bound the mark may never come: the bar says so, and there
    // is still nothing to take input with. Ctrl+C and keys reach nothing.
    await vi.waitFor(() => expect(controller.getLiveSession()).toBe("unmarked"), {
      timeout: 5000,
    });
    await expect.element(view.getByText(/cannot verify a fresh screen/u)).toBeVisible();
    await expect.element(view.getByRole("button", { name: "Take input" })).not.toBeInTheDocument();
    await view.getByTestId("terminal-host").click();
    await userEvent.keyboard("{Control>}c{/Control}a");
    await parsed();
    expect(sent(sessions)).toBe("");
    expect(controller.status.kind).toBe("cached");
    expect(controller.terminal.options.disableStdin).toBe(true);
    // The last bytes come, still without the mark: still locked.
    sessions.events.onOutput(bytesOf(full.slice(held)));
    await vi.waitFor(() => expect(viewportText(controller)).toContain("[0] 0:sh*"));
    await new Promise((resolve) => setTimeout(resolve, 300));
    await userEvent.keyboard("{Control>}c{/Control}b");
    await parsed();
    expect(sent(sessions)).toBe("");
    expect(controller.status.kind).toBe("cached");
    // The mark comes after all: it verifies the screen, and input opens.
    sessions.events.onOutput(DRAWN);
    await vi.waitFor(() => expect(controller.status.kind).toBe("running"));
    expect(controller.terminal.options.disableStdin).toBe(false);
    expect(sessions.opened).toHaveLength(3);
    await userEvent.keyboard("q");
    await expect.poll(() => sent(sessions)).toBe("q");
  });

  it("asks tmux to check a split redraw whose mark is overdue, keeps a partial one locked, and opens the same pane on the check's mark", async () => {
    const pane = await cachedPane("cached top\r\n", { markWaitMs: 300, checkRetryMs: 60_000 });
    const { links, sessions, controller, view } = pane;
    const check = vi.fn<() => Promise<void>>(async () => {});
    links.publish(FRESH);
    attachedAs(sessions, 1, true, check);
    sessions.resolveOpen();
    await vi.waitFor(() => expect(controller.canShowLive).toBe(true));
    // tmux's terminal-overrides took `Sync` away: no mark comes, and past
    // the bound tmux is asked to draw the screen again and mark it.
    expect(check).not.toHaveBeenCalled();
    await vi.waitFor(() => expect(check).toHaveBeenCalledOnce(), { timeout: 3000 });
    expect(controller.getLiveSession()).toBe("checking");
    await expect.element(view.getByText(/once it confirms the redraw is complete/u)).toBeVisible();
    await settledSize(controller);
    // A window split in two panes: the redraw comes held after the line
    // feed into its last row, the status line still to come.
    const full = `\u001b[?1049h${redraw(controller, ["left$  \u2502 right$", "       \u2502"], "[0] 0:sh*")}`;
    const held = full.lastIndexOf("\r\n") + 2;
    sessions.events.onOutput(bytesOf(full.slice(0, held)));
    await vi.waitFor(() => expect(viewportText(controller)).toContain("right$"));
    // The check's token has not come: Ctrl+C and keys reach nothing.
    await view.getByTestId("terminal-host").click();
    await userEvent.keyboard("{Control>}c{/Control}a");
    await parsed();
    expect(sent(sessions)).toBe("");
    expect(controller.status.kind).toBe("cached");
    expect(controller.terminal.options.disableStdin).toBe(true);
    // The redraw tmux was asked for, every row and the status line, still
    // without its mark: still locked.
    sessions.events.onOutput(bytesOf(full.slice(held)));
    sessions.events.onOutput(bytesOf(full));
    await vi.waitFor(() => expect(viewportText(controller)).toContain("[0] 0:sh*"));
    await new Promise((resolve) => setTimeout(resolve, 300));
    await userEvent.keyboard("{Control>}c{/Control}b");
    await parsed();
    expect(sent(sessions)).toBe("");
    expect(controller.status.kind).toBe("cached");
    // The host found the token after the redraw and marks it: the same pane
    // opens, on the same session, and a key reaches it.
    sessions.events.onOutput(DRAWN);
    await vi.waitFor(() => expect(controller.status.kind).toBe("running"));
    expect(controller.terminal.options.disableStdin).toBe(false);
    expect(sessions.opened).toHaveLength(2);
    expect(viewportText(controller)).not.toContain("cached top");
    await userEvent.keyboard("q");
    await expect.poll(() => sent(sessions)).toBe("q");
    expect(check).toHaveBeenCalledOnce();
  });

  it("asks a client that marks no first screen for a check at once, and a token-like string the pane printed opens nothing", async () => {
    const pane = await cachedPane("cached top\r\n", { checkRetryMs: 60_000 });
    const { links, sessions, controller, view } = pane;
    // What the pane printed before the check was asked for, the check's
    // token among it: the host only strips the token it made for a request,
    // after that request, so these bytes stay output.
    const before =
      "\u001b]777;tauminus-start;0f1e2d3c4b5a69788796a5b4\u0007 3c4b5a69788796a5b4c3d2e1";
    const check = vi.fn<() => Promise<void>>(async () => {});
    links.publish(FRESH);
    sessions.events.onOutput(bytesOf(before));
    // tmux before 3.2: nothing marks its first screen, and tmux is asked
    // for a check as soon as the attach answers.
    attachedAs(sessions, 1, false, check);
    sessions.resolveOpen();
    await vi.waitFor(() => expect(check).toHaveBeenCalledOnce());
    expect(controller.canShowLiveSession).toBe(false);
    expect(controller.getLiveSession()).toBe("checking");
    await expect.element(view.getByText(/once it confirms the redraw is complete/u)).toBeVisible();
    // The pane's output came before the request, and stays on the screen.
    await vi.waitFor(() => expect(viewportText(controller)).toContain("3c4b5a69788796a5b4c3d2e1"));
    sessions.events.onOutput(
      bytesOf(redraw(controller, ["$ vim", "3c4b5a69788796a5b4c3d2e1"], "[0]")),
    );
    await vi.waitFor(() => expect(viewportText(controller)).toContain("$ vim"));
    await new Promise((resolve) => setTimeout(resolve, 300));
    await view.getByTestId("terminal-host").click();
    await userEvent.keyboard("{Control>}c{/Control}a");
    await parsed();
    expect(sent(sessions)).toBe("");
    expect(controller.status.kind).toBe("cached");
    expect(controller.terminal.options.disableStdin).toBe(true);
    // Only the host's mark after the redraw opens input.
    sessions.events.onOutput(DRAWN);
    await vi.waitFor(() => expect(controller.status.kind).toBe("running"));
    expect(sessions.opened).toHaveLength(2);
    await userEvent.keyboard("q");
    await expect.poll(() => sent(sessions)).toBe("q");
  });

  it("asks again when a check's mark does not come, and stops once the screen is fresh", async () => {
    const pane = await cachedPane("cached top\r\n", { checkRetryMs: 50 });
    const { links, sessions, controller } = pane;
    let calls = 0;
    const check = vi.fn<() => Promise<void>>(async () => {
      calls += 1;
      // The first request finds no live link; the next ones are taken, and
      // their marks are lost.
      if (calls === 1) throw new Error("The host is not connected.");
    });
    links.publish(FRESH);
    attachedAs(sessions, 1, false, check);
    sessions.resolveOpen();
    await vi.waitFor(() => expect(check.mock.calls.length).toBeGreaterThanOrEqual(3));
    expect(controller.status.kind).toBe("cached");
    sessions.events.onOutput(bytesOf("$ "));
    sessions.events.onOutput(DRAWN);
    await vi.waitFor(() => expect(controller.status.kind).toBe("running"));
    const asked = check.mock.calls.length;
    await new Promise((resolve) => setTimeout(resolve, 600));
    expect(check).toHaveBeenCalledTimes(asked);
  });

  it("asks for a check of the live screen only after the cached screen is aside", async () => {
    const pane = await cachedPane("cached top\r\n", { markWaitMs: 200, checkRetryMs: 60_000 });
    const { links, sessions, controller, view } = pane;
    const screens: string[] = [];
    const check = vi.fn<() => Promise<void>>(async () => {
      screens.push(viewportText(controller));
    });
    links.publish(FRESH);
    attachedAs(sessions, 1, true);
    sessions.resolveOpen();
    await view.getByRole("button", { name: "Show live screen" }).click();
    await vi.waitFor(() => expect(sessions.opened).toHaveLength(3));
    attachedAs(sessions, 2, true, check);
    sessions.resolveOpen();
    await vi.waitFor(() => expect(check).toHaveBeenCalledOnce(), { timeout: 3000 });
    expect(screens[0]).not.toContain("cached top");
    expect(scrollbackText(controller)).toContain("cached top");
    expect(controller.getLiveSession()).toBe("checking");
    sessions.events.onOutput(bytesOf("live$ "));
    await parsed();
    await userEvent.keyboard("a");
    expect(sent(sessions)).toBe("");
    sessions.events.onOutput(DRAWN);
    await vi.waitFor(() => expect(controller.status.kind).toBe("running"));
    expect(sessions.opened).toHaveLength(3);
    await userEvent.keyboard("b");
    await expect.poll(() => sent(sessions)).toBe("b");
  });

  it("keeps the live screen read only after Show live screen while its mark is awaited", async () => {
    const { links, sessions, controller, view } = await cachedPane("cached top\r\n");
    links.publish(FRESH);
    sessions.opened[1]?.events.runtime?.attached({
      key: VERIFIED.key,
      witness: VERIFIED.witness,
      path: "pty",
      firstScreenMark: true,
    });
    sessions.resolveOpen();
    await view.getByRole("button", { name: "Show live screen" }).click();
    await vi.waitFor(() => expect(sessions.opened).toHaveLength(3));
    sessions.opened[2]?.events.runtime?.attached({
      key: VERIFIED.key,
      witness: VERIFIED.witness,
      path: "pty",
      firstScreenMark: true,
    });
    sessions.resolveOpen();
    await parsed();
    sessions.events.onOutput(bytesOf("\u001b[?1049h\u001b[Hlive$ "));
    await parsed();
    expect(viewportText(controller)).toContain("live$");
    expect(viewportText(controller)).not.toContain("cached top");
    expect(controller.status.kind).toBe("cached");
    await expect.element(view.getByRole("button", { name: "Take input" })).not.toBeInTheDocument();
    await view.getByTestId("terminal-host").click();
    await userEvent.keyboard("a");
    expect(sent(sessions)).toBe("");
  });

  it("takes keys only after the attach resolves, when the screen came first", async () => {
    const { links, sessions, controller } = await cachedPane();
    links.publish(FRESH);
    expect(sessions.opened).toHaveLength(2);
    // The redraw and its mark arrive before the attach returns.
    sessions.events.onOutput(bytesOf("\u001b[H\u001b[2J$ "));
    sessions.events.onOutput(DRAWN);
    await parsed();
    await userEvent.keyboard("x");
    expect(controller.status.kind).toBe("cached");

    sessions.resolveOpen();
    await vi.waitFor(() => expect(controller.status.kind).toBe("running"));
    expect(controller.terminal.options.disableStdin).toBe(false);
    await userEvent.keyboard("y");
    await expect.poll(() => sent(sessions)).toBe("y");
  });

  it("keeps a pane that took a cached one's place locked until its first screen's mark", async () => {
    const links = linked();
    const { sessions, controller } = setup({ spec: VERIFIED, hostLinks: links.hostLinks });
    controller.lockUntilFreshScreen();
    expect(controller.awaitingFreshScreen).toBe(true);
    const view = await mount(controller);
    sessions.resolveOpen();
    await vi.waitFor(() => expect(controller.status.kind).toBe("running"));
    await view.getByTestId("terminal-host").click();
    links.publish(FRESH);
    sessions.events.onOutput(bytesOf("$ "));
    await parsed();
    await userEvent.keyboard("k");
    expect(controller.terminal.options.disableStdin).toBe(true);

    sessions.events.onOutput(DRAWN);
    await vi.waitFor(() => expect(controller.terminal.options.disableStdin).toBe(false));
    expect(controller.awaitingFreshScreen).toBe(false);
    await userEvent.keyboard("m");
    await expect.poll(() => sent(sessions)).toBe("m");
  });

  it("never reopens a plain shell in place", async () => {
    const links = linked();
    const spec: SessionSpec = {
      kind: "host",
      hostId: "db",
      label: "Database",
      target: { destination: { user: "ops", host: "db", port: 22 }, route: { kind: "direct" } },
    };
    const { sessions, controller } = setup({ spec, hostLinks: links.hostLinks });
    await mount(controller);
    sessions.resolveOpen();
    await vi.waitFor(() => expect(controller.status.kind).toBe("running"));
    sessions.events.onExit(null, true);
    links.publish(FRESH);
    expect(sessions.opened).toHaveLength(1);
    expect(controller.status.kind).toBe("cached");
  });
});

describe("a Herdr session whose link comes back", () => {
  const HERDR: SessionSpec = {
    kind: "runtime",
    hostId: "db",
    label: "Database",
    key: { instance: "herdr:core", runtimeId: "t1" },
    witness: 1_700_000_000_123,
  };

  it("waits for the person's Rescan, since a Herdr command can start a stopped core", async () => {
    let publish: ((value: LinkView) => void) | undefined;
    const hostLinks: HostLinkClient = {
      subscribe(_id, status) {
        publish = status;
        return () => {};
      },
      reconnect: async () => {},
      cancel: async () => {},
      async disable() {},
    };
    const startHerdr = vi.fn<(ask: unknown) => Promise<void>>(async () => {});
    const { sessions, controller } = setup({ spec: HERDR, hostLinks, startHerdr });
    await mount(controller);
    sessions.resolveOpen();
    await vi.waitFor(() => expect(controller.status.kind).toBe("running"));
    vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout", "Date"] });
    try {
      sessions.events.onExit(null, true);
      await vi.advanceTimersByTimeAsync(120_000);
    } finally {
      vi.useRealTimers();
    }
    publish?.(
      linkStatus(
        {
          kind: "reconnecting",
          attempt: 1,
          retryAtMs: Date.now() + 1000,
          reason: "The SSH link stopped answering",
          class: "timeout",
        },
        { kind: "unchecked" },
        { kind: "neverRead" },
      ),
    );
    await vi.waitFor(() => expect(controller.status.kind).toBe("cached"));
    publish?.(linkStatus({ kind: "connected" }, { kind: "unchecked" }, { kind: "live", atMs: 1 }));
    await vi.waitFor(() =>
      expect(controller.status).toMatchObject({
        kind: "failed",
        waiting: true,
        afterLoss: true,
        message: "Waiting for you. Rescan or start the Herdr core on Database.",
      }),
    );
    // Nothing was opened again.
    expect(sessions.opened).toHaveLength(1);
    await controller.startHerdr?.();
    expect(startHerdr).toHaveBeenCalledOnce();
    expect(sessions.opened).toHaveLength(1);
    controller.rescanHerdr();
    await vi.waitFor(() => expect(sessions.opened).toHaveLength(2));
    expect(sessions.opened[1]?.spec).toMatchObject({ key: { runtimeId: "t1" }, waiting: false });
    // Herdr's acknowledgement comes before the attach answers: it is held.
    sessions.events.onOutput(bytesOf("\u001b[?1004h"));
    await parsed();
    expect(controller.terminal.options.disableStdin).toBe(true);
    // A Herdr client marks no first screen: the cached screen stays, and
    // input stays locked through the acknowledgement.
    sessions.opened[1]?.events.runtime?.attached({
      key: { instance: "herdr:core", runtimeId: "t1" },
      witness: HERDR.witness,
      path: "pty",
      firstScreenMark: false,
    });
    sessions.resolveOpen();
    await vi.waitFor(() => expect(controller.status.kind).toBe("cached"));
    await parsed();
    expect(controller.terminal.options.disableStdin).toBe(true);
    expect(controller.canShowLiveSession).toBe(true);
    // Its client draws, and nothing says the screen is complete: it is
    // held, and the cached screen stays.
    sessions.events.onOutput(bytesOf(`\u001b[?1049h${redraw(controller, ["herdr> "], "herdr")}`));
    await parsed();
    expect(viewportText(controller)).not.toContain("herdr>");
    expect(controller.status.kind).toBe("cached");
    expect(controller.terminal.options.disableStdin).toBe(true);
    // The person shows the live session: the pane shows what it drew, read
    // only, since nothing verifies that the screen is complete.
    controller.showLiveSession();
    await vi.waitFor(() => expect(viewportText(controller)).toContain("herdr>"));
    expect(controller.getLiveSession()).toBe("unmarked");
    expect(controller.status.kind).toBe("cached");
    expect(controller.terminal.options.disableStdin).toBe(true);
    controller.dispose();
  });

  it("takes its session and space from the record its attach verified", async () => {
    const specChanged = vi.fn<() => void>();
    const { sessions, controller } = setup({ spec: HERDR, specChanged });
    await mount(controller);
    expect(controller.spec).not.toHaveProperty("session");
    const attached = (herdr: { session: string; space?: string }) =>
      sessions.opened[0]?.events.runtime?.attached({
        key: { instance: "herdr:core", runtimeId: "t1" },
        witness: HERDR.witness,
        path: "pty",
        herdr,
        firstScreenMark: false,
      });
    attached({ session: "train", space: "s1" });
    expect(controller.spec).toMatchObject({ session: "train", space: "s1" });
    expect(specChanged).toHaveBeenCalledOnce();
    // The same names change nothing; a terminal out of its space loses it.
    attached({ session: "train", space: "s1" });
    expect(specChanged).toHaveBeenCalledOnce();
    attached({ session: "train" });
    expect(controller.spec).toMatchObject({ session: "train" });
    expect(controller.spec).not.toHaveProperty("space");
    controller.dispose();
  });
});

describe("TerminalController showing a tmux pane", () => {
  it("drops what xterm.js answers, but not a key that looks like an answer", async () => {
    const { sessions, controller } = setup({
      spec: {
        kind: "runtime",
        hostId: "db",
        label: "db",
        key: { instance: "tmux:1:2", runtimeId: "$0" },
        witness: 3,
        control: 1,
        window: 1,
        pane: 1,
      },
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
