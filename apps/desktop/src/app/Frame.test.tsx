// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { useRef, useState } from "react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { userEvent } from "vitest/browser";
import { render } from "vitest-browser-react";

import { resetTheme, setTheme } from "@/design/test-support.tsx";

import { type SidebarLayout } from "@/features/sidebar/sidebar-layout.ts";

import { Frame, type FrameProps } from "./Frame.tsx";
import { INSPECTOR_WIDTH, MAIN_MIN, SIDEBAR_WIDTH } from "./frame.ts";

afterEach(resetTheme);

function frame(over: Partial<FrameProps> = {}): FrameProps {
  return {
    sidebar: <nav aria-label="Hosts">hosts</nav>,
    rail: <nav aria-label="Hosts (collapsed)">rail</nav>,
    children: <div>work</div>,
    status: { kind: "local" },
    sidebarLayout: { form: "tree", width: 256 },
    onSidebarLayoutChange: () => {},
    menu: [],
    onSearch: () => {},
    navSheet: false,
    onNavSheetChange: () => {},
    ...over,
  };
}

const currentMode = () =>
  document.querySelector("[data-frame-mode]")?.getAttribute("data-frame-mode");

/** A frame that keeps its sheet and sidebar state, as the shell does. */
function Harness(props: Partial<FrameProps>) {
  const [sheet, setSheet] = useState(false);
  const [layout, setLayout] = useState<SidebarLayout>(
    props.sidebarLayout ?? { form: "tree", width: 256 },
  );
  return (
    <Frame
      {...frame(props)}
      navSheet={sheet}
      onNavSheetChange={setSheet}
      sidebarLayout={layout}
      onSidebarLayoutChange={(next) => {
        props.onSidebarLayoutChange?.(next);
        setLayout(next);
      }}
    />
  );
}

const tree = () => document.querySelector('nav[aria-label="Hosts"]');
const rail = () => document.querySelector('nav[aria-label="Hosts (collapsed)"]');
/** The docked tree's width: the width of the slot that holds it. */
const treeWidth = () => tree()?.parentElement?.parentElement?.getBoundingClientRect().width;
const edge = () => document.querySelector<HTMLElement>("hr.tm-sidebar-edge");

/** Sends a pointer event to the sidebar's edge at `x` px from the body's left. */
function pointer(type: string, x: number, pointerId = 1) {
  const el = edge();
  if (!el) throw new Error("no sidebar edge");
  const left = el.parentElement?.getBoundingClientRect().left ?? 0;
  el.dispatchEvent(
    new PointerEvent(type, {
      bubbles: true,
      cancelable: true,
      pointerId,
      pointerType: "mouse",
      button: 0,
      buttons: type === "pointerup" ? 0 : 1,
      clientX: left + x,
      clientY: 100,
    }),
  );
}

/** Renders the frame in a box `width` px wide; the body measures that box. */
async function at(width: number, props: Partial<FrameProps> = {}) {
  setTheme("light");
  const view = await render(
    <div style={{ width, height: 600 }}>
      <Harness {...props} />
    </div>,
  );
  return { view, mode: currentMode };
}

describe("Frame", () => {
  it("reports wide at sidebar + inspector + 520 px, medium at sidebar + 520 px, narrow below", async () => {
    const wide = SIDEBAR_WIDTH + INSPECTOR_WIDTH + MAIN_MIN;
    const medium = SIDEBAR_WIDTH + MAIN_MIN;
    for (const [width, expected] of [
      [wide, "wide"],
      [wide - 1, "medium"],
      [medium, "medium"],
      [medium - 1, "narrow"],
    ] as const) {
      // oxlint-disable-next-line no-await-in-loop -- each width renders on its own
      const { view, mode } = await at(width);
      // oxlint-disable-next-line no-await-in-loop -- see above
      await vi.waitFor(() => expect(mode()).toBe(expected));
      // oxlint-disable-next-line no-await-in-loop -- see above
      await view.unmount();
    }
  });

  it("has a header with the toggles and search, a body with the three slots, and a status bar", async () => {
    const { view } = await at(1400, {
      inspector: <aside aria-label="Inspector">files</aside>,
    });
    await expect.element(view.getByRole("banner")).toBeVisible();
    await expect.element(view.getByRole("button", { name: "Collapse sidebar" })).toBeVisible();
    await expect.element(view.getByRole("button", { name: "tauminus" })).toBeVisible();
    await expect.element(view.getByRole("button", { name: "Search commands" })).toBeVisible();
    await expect.element(view.getByRole("button", { name: "Hide Inspector" })).toBeVisible();
    await expect
      .element(view.getByRole("navigation", { name: "Hosts", exact: true }))
      .toBeVisible();
    await expect.element(view.getByText("work")).toBeVisible();
    await expect.element(view.getByRole("complementary", { name: "Inspector" })).toBeVisible();
    await expect
      .element(view.getByRole("contentinfo", { name: "Status bar" }))
      .toHaveTextContent("Local shell");
  });

  it("names the selected host in the status bar", async () => {
    const { view } = await at(1200, {
      status: { kind: "remote", name: "db-prod" },
    });
    await expect
      .element(view.getByRole("contentinfo", { name: "Status bar" }))
      .toHaveTextContent("db-prod");
  });

  it("switches between the tree and the rail from the header, never hiding the sidebar", async () => {
    const changes: SidebarLayout[] = [];
    const { view } = await at(1200, { onSidebarLayoutChange: (next) => changes.push(next) });
    expect(tree()).not.toBeNull();
    expect(rail()).toBeNull();
    await userEvent.click(view.getByRole("button", { name: "Collapse sidebar" }));
    expect(changes).toEqual([{ form: "rail", width: 256 }]);
    expect(tree()).toBeNull();
    expect(rail()).not.toBeNull();
    expect(rail()?.parentElement?.getBoundingClientRect().width).toBe(60);
    const toggle = view.getByRole("button", { name: "Expand sidebar" });
    await expect.element(toggle).toHaveAttribute("aria-pressed", "false");
    await userEvent.click(toggle);
    expect(changes.at(-1)).toEqual({ form: "tree", width: 256 });
    expect(tree()).not.toBeNull();
    expect(rail()).toBeNull();
  });

  it("docks the rail in a narrow window and opens the tree as a sheet over the work area", async () => {
    const { view, mode } = await at(500);
    await vi.waitFor(() => expect(mode()).toBe("narrow"));
    expect(rail()).not.toBeNull();
    expect(tree()).toBeNull();
    // A narrow window has no edge to drag: the rail is all that docks.
    expect(edge()).toBeNull();
    await userEvent.click(view.getByRole("button", { name: "Show hosts" }));
    await expect.element(view.getByRole("dialog", { name: "Sidebar" })).toBeVisible();
    await expect
      .element(view.getByRole("navigation", { name: "Hosts", exact: true }))
      .toBeVisible();
    expect(rail()).not.toBeNull();
    await userEvent.keyboard("{Escape}");
    expect(document.querySelector('[role="dialog"]')).toBeNull();
    expect(rail()).not.toBeNull();
  });

  it("keeps the tree docked over the rail form while it is held", async () => {
    const { view } = await at(1200, {
      sidebarLayout: { form: "rail", width: 256 },
      treeHeld: true,
    });
    await expect
      .element(view.getByRole("navigation", { name: "Hosts", exact: true }))
      .toBeVisible();
    expect(rail()).toBeNull();
  });

  it("resizes the tree by dragging its edge and saves once, on release", async () => {
    const changes: SidebarLayout[] = [];
    await at(1200, { onSidebarLayoutChange: (next) => changes.push(next) });
    expect(edge()?.getAttribute("aria-valuenow")).toBe("256");
    pointer("pointerdown", 256);
    pointer("pointermove", 300);
    await vi.waitFor(() => expect(treeWidth()).toBe(300));
    expect(changes).toEqual([]);
    pointer("pointerup", 300);
    expect(changes).toEqual([{ form: "tree", width: 300 }]);
    await vi.waitFor(() => expect(edge()?.getAttribute("aria-valuenow")).toBe("300"));
  });

  it("switches to the rail below 120 px and back to the tree above 200 px, with nothing between", async () => {
    const changes: SidebarLayout[] = [];
    await at(1200, { onSidebarLayoutChange: (next) => changes.push(next) });
    pointer("pointerdown", 256);
    pointer("pointermove", 130);
    // 130 px is under the tree's narrowest, so the tree stops at 184.
    await vi.waitFor(() => expect(treeWidth()).toBe(184));
    pointer("pointermove", 119);
    await vi.waitFor(() => expect(rail()).not.toBeNull());
    expect(tree()).toBeNull();
    // Between the thresholds the rail stays.
    pointer("pointermove", 150);
    pointer("pointermove", 200);
    expect(rail()).not.toBeNull();
    pointer("pointermove", 201);
    await vi.waitFor(() => expect(tree()).not.toBeNull());
    expect(treeWidth()).toBe(201);
    // Back below 200, the tree holds until 120.
    pointer("pointermove", 150);
    await vi.waitFor(() => expect(treeWidth()).toBe(184));
    expect(rail()).toBeNull();
    pointer("pointermove", 90);
    await vi.waitFor(() => expect(rail()).not.toBeNull());
    pointer("pointerup", 90);
    // The rail keeps the width the drag started from for the way back,
    // not the narrowest tree the drag passed through.
    expect(changes).toEqual([{ form: "rail", width: 256 }]);
  });

  it("drops a drag the narrow window interrupts, and the toggle still works after", async () => {
    const changes: SidebarLayout[] = [];
    const { mode } = await at(1200, { onSidebarLayoutChange: (next) => changes.push(next) });
    const box = document.querySelector<HTMLElement>("[data-frame-mode]")?.parentElement;
    if (!box) throw new Error("no frame box");
    pointer("pointerdown", 256);
    pointer("pointermove", 90);
    await vi.waitFor(() => expect(rail()).not.toBeNull());
    // The edge goes away with no release.
    box.style.width = "500px";
    await vi.waitFor(() => expect(mode()).toBe("narrow"));
    expect(edge()).toBeNull();
    box.style.width = "1200px";
    await vi.waitFor(() => expect(mode()).toBe("wide"));
    // The saved tree shows again; the dropped drag saved nothing.
    await vi.waitFor(() => expect(tree()).not.toBeNull());
    expect(treeWidth()).toBe(256);
    expect(changes).toEqual([]);
    await userEvent.click(
      document.querySelector<HTMLElement>('header [aria-label="Collapse sidebar"]')!,
    );
    expect(changes).toEqual([{ form: "rail", width: 256 }]);
    await vi.waitFor(() => expect(rail()).not.toBeNull());
  });

  it("drops a drag whose pointer capture is lost", async () => {
    const changes: SidebarLayout[] = [];
    await at(1200, { onSidebarLayoutChange: (next) => changes.push(next) });
    pointer("pointerdown", 256);
    pointer("pointermove", 320);
    await vi.waitFor(() => expect(treeWidth()).toBe(320));
    pointer("lostpointercapture", 320);
    await vi.waitFor(() => expect(treeWidth()).toBe(256));
    pointer("pointermove", 360);
    pointer("pointerup", 360);
    expect(treeWidth()).toBe(256);
    expect(changes).toEqual([]);
  });

  it("keeps a drag on its own pointer while a second pointer presses, moves and lets go", async () => {
    const changes: SidebarLayout[] = [];
    await at(1200, { onSidebarLayoutChange: (next) => changes.push(next) });
    pointer("pointerdown", 256, 1);
    pointer("pointermove", 300, 1);
    await vi.waitFor(() => expect(treeWidth()).toBe(300));
    // A second pointer neither takes the drag over nor ends it.
    pointer("pointerdown", 350, 2);
    pointer("pointermove", 380, 2);
    pointer("pointerup", 380, 2);
    pointer("pointercancel", 380, 2);
    pointer("lostpointercapture", 380, 2);
    expect(changes).toEqual([]);
    pointer("pointermove", 320, 1);
    await vi.waitFor(() => expect(treeWidth()).toBe(320));
    pointer("pointerup", 320, 1);
    expect(changes).toEqual([{ form: "tree", width: 320 }]);
  });

  it("puts a drag back on Escape and saves nothing", async () => {
    const changes: SidebarLayout[] = [];
    await at(1200, { onSidebarLayoutChange: (next) => changes.push(next) });
    pointer("pointerdown", 256);
    pointer("pointermove", 90);
    await vi.waitFor(() => expect(rail()).not.toBeNull());
    await userEvent.keyboard("{Escape}");
    await vi.waitFor(() => expect(tree()).not.toBeNull());
    expect(treeWidth()).toBe(256);
    pointer("pointerup", 90);
    expect(changes).toEqual([]);
  });

  it("moves the edge by key: arrows by 16 px, Left at the narrowest to the rail, Right back", async () => {
    const changes: SidebarLayout[] = [];
    await at(1200, {
      sidebarLayout: { form: "tree", width: 200 },
      onSidebarLayoutChange: (next) => changes.push(next),
    });
    const sep = edge();
    expect(sep?.getAttribute("aria-label")).toBe("Resize sidebar");
    expect(sep?.getAttribute("aria-orientation")).toBe("vertical");
    sep?.focus();
    await userEvent.keyboard("{ArrowRight}");
    await userEvent.keyboard("{ArrowLeft}");
    await userEvent.keyboard("{ArrowLeft}");
    await userEvent.keyboard("{ArrowLeft}");
    expect(changes).toEqual([
      { form: "tree", width: 216 },
      { form: "tree", width: 200 },
      { form: "tree", width: 184 },
      { form: "rail", width: 184 },
    ]);
    expect(rail()).not.toBeNull();
    expect(edge()?.getAttribute("aria-valuetext")).toBe("Icon rail");
    edge()?.focus();
    await userEvent.keyboard("{ArrowRight}");
    await userEvent.keyboard("{End}");
    expect(changes.slice(4)).toEqual([
      { form: "tree", width: 184 },
      { form: "tree", width: 420 },
    ]);
    await userEvent.keyboard("{Home}");
    expect(changes.at(-1)).toEqual({ form: "tree", width: 184 });
  });

  it("moves the edge by key from the width it shows, when the window clamps the saved one", async () => {
    const changes: SidebarLayout[] = [];
    // 800 px shows a saved 400 px tree at 280.
    await at(800, {
      sidebarLayout: { form: "tree", width: 400 },
      onSidebarLayoutChange: (next) => changes.push(next),
    });
    await vi.waitFor(() => expect(treeWidth()).toBe(280));
    edge()?.focus();
    await userEvent.keyboard("{ArrowLeft}");
    expect(changes).toEqual([{ form: "tree", width: 264 }]);
    await vi.waitFor(() => expect(treeWidth()).toBe(264));
  });

  it("advertises as its maximum the width End reaches, the tree's widest in a roomy window", async () => {
    const changes: SidebarLayout[] = [];
    // 1280 px leaves 760 px after the work area, more than the tree's 420.
    await at(1280, { onSidebarLayoutChange: (next) => changes.push(next) });
    expect(edge()?.getAttribute("aria-valuemax")).toBe("420");
    edge()?.focus();
    await userEvent.keyboard("{End}");
    expect(changes).toEqual([{ form: "tree", width: 420 }]);
    await vi.waitFor(() => expect(edge()?.getAttribute("aria-valuenow")).toBe("420"));
    expect(edge()?.getAttribute("aria-valuemax")).toBe(edge()?.getAttribute("aria-valuenow"));
  });

  it("clamps a saved width that does not fit to the tree's bounds and the window", async () => {
    const wide = await at(1400, { sidebarLayout: { form: "tree", width: 9000 } });
    await vi.waitFor(() => expect(treeWidth()).toBe(420));
    await wide.view.unmount();
    // 800 px leaves the work area its 520 px with a tree of 280.
    const medium = await at(800, { sidebarLayout: { form: "tree", width: 400 } });
    await vi.waitFor(() => expect(medium.mode()).toBe("medium"));
    await vi.waitFor(() => expect(treeWidth()).toBe(280));
    expect(edge()?.getAttribute("aria-valuemax")).toBe("280");
  });

  it("keeps the Inspector toggle off, with its reason, until an Inspector exists", async () => {
    const { view } = await at(1400, {
      inspectorReason: "The Inspector arrives with M7-03",
    });
    const toggle = view.getByRole("button", { name: "Show Inspector" });
    await expect.element(toggle).toHaveAttribute("aria-disabled", "true");
    await expect.element(toggle).toHaveAttribute("data-reason", "The Inspector arrives with M7-03");
  });

  it("shows the Inspector as a sheet in a medium window", async () => {
    const { view, mode } = await at(SIDEBAR_WIDTH + MAIN_MIN + 10, {
      inspector: <aside aria-label="Inspector files">files</aside>,
    });
    await vi.waitFor(() => expect(mode()).toBe("medium"));
    await userEvent.click(view.getByRole("button", { name: "Show Inspector" }));
    await expect.element(view.getByRole("dialog", { name: "Inspector" })).toBeVisible();
  });

  it("runs the search callback", async () => {
    const onSearch = vi.fn<() => void>();
    const { view } = await at(1200, { onSearch });
    await userEvent.click(view.getByRole("button", { name: "Search commands" }));
    expect(onSearch).toHaveBeenCalledOnce();
  });
});

function Native() {
  const ref = useRef<HTMLDialogElement>(null);
  return (
    <>
      <button type="button" onClick={() => ref.current?.showModal()}>
        Open editor
      </button>
      <dialog ref={ref} aria-label="Editor">
        <input aria-label="Name" />
      </dialog>
    </>
  );
}

describe("Frame sheets", () => {
  it("leaves the sidebar sheet open when Escape closes a native dialog inside it", async () => {
    const { view, mode } = await at(500, { sidebar: <Native /> });
    await vi.waitFor(() => expect(mode()).toBe("narrow"));
    await userEvent.click(view.getByRole("button", { name: "Show hosts" }));
    await userEvent.click(view.getByRole("button", { name: "Open editor" }));
    await expect.element(view.getByRole("dialog", { name: "Editor" })).toBeVisible();
    await userEvent.keyboard("{Escape}");
    await expect.element(view.getByRole("dialog", { name: "Sidebar" })).toBeVisible();
    await userEvent.keyboard("{Escape}");
    expect(document.querySelector('[aria-label="Sidebar"]')).toBeNull();
  });
});

describe("Frame Inspector sheet", () => {
  it("stays closed when the window grows to wide and shrinks again", async () => {
    const inspector = <aside aria-label="Inspector files">files</aside>;
    const box = (width: number) => (
      <div style={{ width, height: 600 }}>
        <Harness inspector={inspector} />
      </div>
    );
    setTheme("light");
    const view = await render(box(900));
    await vi.waitFor(() => expect(currentMode()).toBe("medium"));
    await userEvent.click(view.getByRole("button", { name: "Show Inspector" }));
    await expect.element(view.getByRole("dialog", { name: "Inspector" })).toBeVisible();

    await view.rerender(box(1200));
    await vi.waitFor(() => expect(currentMode()).toBe("wide"));
    expect(document.querySelector('[role="dialog"]')).toBeNull();

    await view.rerender(box(900));
    await vi.waitFor(() => expect(currentMode()).toBe("medium"));
    expect(document.querySelector('[role="dialog"]')).toBeNull();
  });
});
