// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import "@/app/styles.css";

import { act } from "react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { render } from "vitest-browser-react";

import { PANE_SIZE_MS, PaneSize, type ResizeSource } from "./PaneSize.tsx";

/** A terminal whose resizes the test fires. */
function source() {
  const listeners = new Set<(size: { cols: number; rows: number }) => void>();
  const terminal: ResizeSource = {
    onResize(listener) {
      listeners.add(listener);
      return { dispose: () => listeners.delete(listener) };
    },
  };
  const resize = (cols: number, rows: number) =>
    act(() => {
      for (const listener of listeners) listener({ cols, rows });
    });
  return { terminal, resize, listeners };
}

const badge = () => document.querySelector<HTMLElement>("[data-pane-size]");

afterEach(() => {
  vi.useRealTimers();
});

describe("PaneSize", () => {
  it("shows nothing until the terminal resizes", async () => {
    const { terminal } = source();
    await render(<PaneSize terminal={terminal} />);
    expect(badge()?.dataset["shown"]).toBe("false");
    expect(badge()?.textContent).toBe("");
  });

  it("shows columns by rows for 900 ms after a resize", async () => {
    vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout"] });
    const { terminal, resize } = source();
    await render(<PaneSize terminal={terminal} />);
    resize(132, 40);
    expect(badge()?.dataset["shown"]).toBe("true");
    expect(badge()?.textContent).toBe("132×40");
    expect(PANE_SIZE_MS).toBe(900);
    act(() => {
      vi.advanceTimersByTime(899);
    });
    expect(badge()?.dataset["shown"]).toBe("true");
    act(() => {
      vi.advanceTimersByTime(1);
    });
    expect(badge()?.dataset["shown"]).toBe("false");
    expect(badge()?.textContent).toBe("");
  });

  it("restarts the 900 ms on each resize and shows the latest size", async () => {
    vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout"] });
    const { terminal, resize } = source();
    await render(<PaneSize terminal={terminal} />);
    resize(80, 24);
    act(() => {
      vi.advanceTimersByTime(600);
    });
    resize(81, 24);
    act(() => {
      vi.advanceTimersByTime(600);
    });
    resize(82, 25);
    act(() => {
      vi.advanceTimersByTime(899);
    });
    expect(badge()?.textContent).toBe("82×25");
    act(() => {
      vi.advanceTimersByTime(1);
    });
    expect(badge()?.dataset["shown"]).toBe("false");
  });

  it("drops its listener and its timer when it unmounts", async () => {
    vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout"] });
    const { terminal, resize, listeners } = source();
    const view = await render(<PaneSize terminal={terminal} />);
    resize(80, 24);
    expect(vi.getTimerCount()).toBe(1);
    await view.unmount();
    expect(listeners.size).toBe(0);
    expect(vi.getTimerCount()).toBe(0);
  });

  it("stays out of the accessibility tree and never takes the pointer", async () => {
    const { terminal, resize } = source();
    await render(<PaneSize terminal={terminal} />);
    resize(80, 24);
    const element = badge()!;
    expect(element.getAttribute("aria-hidden")).toBe("true");
    expect(element.getAttribute("role")).toBeNull();
    expect(getComputedStyle(element).pointerEvents).toBe("none");
  });
});
