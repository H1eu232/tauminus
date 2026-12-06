// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { type ReactNode, type RefObject, StrictMode, useState } from "react";
import { afterEach, describe, expect, it } from "vitest";
import { page, userEvent } from "vitest/browser";
import { render } from "vitest-browser-react";

import { Button } from "./Button.tsx";
import { Dialog, type DialogSize } from "./Dialog.tsx";
import { TextInput } from "./Field.tsx";
import { ENTER_GUARD_MS } from "./focus.ts";
import { across, html, must, resetTheme, setTheme, THEMES, token } from "./test-support.tsx";

afterEach(resetTheme);

function Harness({
  dirty = false,
  size,
  body,
  footer,
}: {
  dirty?: boolean;
  size?: DialogSize;
  body?: ReactNode;
  footer?: ReactNode;
}) {
  const [open, setOpen] = useState(false);
  return (
    <>
      <button type="button" onClick={() => setOpen(true)}>
        Open it
      </button>
      {open ? (
        <Dialog
          title="New host"
          {...(size ? { size } : {})}
          dirty={dirty}
          onClose={() => setOpen(false)}
          footer={
            footer ?? (
              <>
                <Button>Cancel</Button>
                <Button variant="primary">Save</Button>
              </>
            )
          }
        >
          {body ?? <TextInput aria-label="Name" defaultValue="" />}
        </Dialog>
      ) : null}
    </>
  );
}

const active = () => document.activeElement;

function Vanishing() {
  const [shown, setShown] = useState(true);
  const [open, setOpen] = useState(true);
  return open ? (
    <Dialog title="Vanish" onClose={() => setOpen(false)}>
      {shown ? <Button onClick={() => setShown(false)}>Remove me</Button> : <p>Gone</p>}
    </Dialog>
  ) : null;
}

function VanishingWithFooter() {
  const [shown, setShown] = useState(true);
  return (
    <Dialog title="Vanish" onClose={() => undefined} footer={<Button>Save</Button>}>
      {shown ? <Button onClick={() => setShown(false)}>Remove me</Button> : <p>Gone</p>}
    </Dialog>
  );
}

function Auto() {
  const [open, setOpen] = useState(false);
  return (
    <>
      <button type="button" onClick={() => setOpen(true)}>
        Open it
      </button>
      {open ? (
        <Dialog title="Auto" onClose={() => setOpen(false)}>
          <input aria-label="Second" />
          {/* oxlint-disable-next-line jsx-a11y/no-autofocus -- the test needs a child that takes focus itself */}
          <input aria-label="Marked" autoFocus />
        </Dialog>
      ) : null}
    </>
  );
}

function Gone() {
  const [open, setOpen] = useState(false);
  return (
    <main>
      {open ? null : (
        <button type="button" onClick={() => setOpen(true)}>
          Open it
        </button>
      )}
      {open ? (
        <Dialog title="Gone" onClose={() => setOpen(false)}>
          <p>Hello</p>
        </Dialog>
      ) : null}
    </main>
  );
}

function Danger({ log }: { log: string[] }) {
  const [open, setOpen] = useState(true);
  return open ? (
    <Dialog
      title="Delete host"
      destructive
      onClose={() => setOpen(false)}
      footer={
        <>
          <Button onClick={() => setOpen(false)}>Cancel</Button>
          <Button variant="danger" onClick={() => log.push("deleted")}>
            Delete
          </Button>
        </>
      }
    >
      <p>This cannot be undone.</p>
    </Dialog>
  ) : null;
}

describe("Dialog focus", () => {
  it("focuses data-autofocus before the first field", async () => {
    const screen = await render(
      <Harness
        body={
          <>
            <TextInput aria-label="Name" />
            <input aria-label="Marked" data-autofocus />
          </>
        }
      />,
    );
    await screen.getByRole("button", { name: "Open it" }).click();
    await expect.element(screen.getByRole("dialog", { name: "New host" })).toBeVisible();
    expect(active()?.getAttribute("aria-label")).toBe("Marked");
  });

  it("focuses the first field when nothing is marked", async () => {
    const screen = await render(<Harness body={<TextInput aria-label="Name" />} />);
    await screen.getByRole("button", { name: "Open it" }).click();
    expect(active()?.getAttribute("aria-label")).toBe("Name");
  });

  it("focuses the primary button when the body has no field", async () => {
    const screen = await render(<Harness body={<p>Delete this host?</p>} />);
    await screen.getByRole("button", { name: "Open it" }).click();
    expect(active()?.textContent).toBe("Save");
  });

  it("wraps Tab and Shift+Tab inside the dialog and returns focus to the opener", async () => {
    const screen = await render(<Harness />);
    const opener = screen.getByRole("button", { name: "Open it" });
    await opener.click();
    // Order: Close, Name, Cancel, Save. Focus starts on Name.
    const names = () =>
      active()?.getAttribute("aria-label") ?? (active()?.textContent ?? "").trim();
    expect(names()).toBe("Name");
    await userEvent.keyboard("{Tab}");
    expect(names()).toBe("Cancel");
    await userEvent.keyboard("{Tab}");
    expect(names()).toBe("Save");
    await userEvent.keyboard("{Tab}");
    expect(names()).toBe("Close");
    await userEvent.keyboard("{Shift>}{Tab}{/Shift}");
    expect(names()).toBe("Save");
    await userEvent.keyboard("{Escape}");
    await expect.element(screen.getByRole("dialog")).not.toBeInTheDocument();
    expect(active()).toBe(opener.element());
  });

  it("does not let focus leave to the page behind", async () => {
    const screen = await render(<Harness />);
    await screen.getByRole("button", { name: "Open it" }).click();
    html(screen.getByRole("button", { name: "Open it" }).element()).focus();
    expect(screen.getByRole("dialog").element().contains(active())).toBe(true);
  });
});

const ask = async (how: "escape" | "scrim" | "close") => {
  const screen = await render(<Harness dirty />);
  await screen.getByRole("button", { name: "Open it" }).click();
  await userEvent.type(screen.getByLabelText("Name"), "web-1");
  if (how === "escape") await userEvent.keyboard("{Escape}");
  else if (how === "scrim") {
    const scrim = document.body.querySelector<HTMLElement>(".tm-scrim");
    if (!scrim) throw new Error("no scrim");
    // The test frame is narrower than 640 px, where the dialog covers the scrim: press it directly.
    scrim.dispatchEvent(new PointerEvent("pointerdown", { bubbles: true }));
  } else await screen.getByRole("button", { name: "Close" }).click();
  return screen;
};

describe("dirty Dialog", () => {
  for (const how of ["escape", "scrim", "close"] as const) {
    it(`asks Keep editing or Discard on ${how}, in the same dialog`, async () => {
      const screen = await ask(how);
      await expect.element(screen.getByRole("button", { name: "Keep editing" })).toBeVisible();
      await expect.element(screen.getByRole("button", { name: "Discard" })).toBeVisible();
      expect(document.body.querySelectorAll('[role="dialog"]')).toHaveLength(1);
      expect(active()?.textContent).toBe("Keep editing");
    });
  }

  it("keeps the typed text on Keep editing and closes on Discard", async () => {
    const screen = await ask("escape");
    await screen.getByRole("button", { name: "Keep editing" }).click();
    await expect.element(screen.getByLabelText("Name")).toHaveValue("web-1");
    expect(active()?.getAttribute("aria-label")).toBe("Name");
    await userEvent.keyboard("{Escape}");
    await userEvent.keyboard("{Escape}");
    await expect.element(screen.getByLabelText("Name")).toHaveValue("web-1");
    await userEvent.keyboard("{Escape}");
    await screen.getByRole("button", { name: "Discard" }).click();
    await expect.element(screen.getByRole("dialog")).not.toBeInTheDocument();
  });

  it("keeps an open question when another exit comes, and takes that exit on Discard", async () => {
    const left: string[] = [];
    const leave: RefObject<((then: () => void) => void) | null> = { current: null };
    const screen = await render(
      <Dialog title="New host" dirty leaveRef={leave} onClose={() => left.push("closed")}>
        <TextInput aria-label="Name" defaultValue="" />
      </Dialog>,
    );
    await screen.getByLabelText("Name").click();
    await userEvent.keyboard("{Escape}");
    await expect.element(screen.getByRole("button", { name: "Discard" })).toBeVisible();
    // As an import that saved while the question was open leaves.
    leave.current?.(() => left.push("left"));
    await expect.element(screen.getByRole("button", { name: "Discard" })).toBeVisible();
    expect(left).toEqual([]);
    await screen.getByRole("button", { name: "Discard" }).click();
    expect(left).toEqual(["left"]);
  });

  it("closes at once when nothing changed", async () => {
    const screen = await render(<Harness />);
    await screen.getByRole("button", { name: "Open it" }).click();
    await userEvent.keyboard("{Escape}");
    await expect.element(screen.getByRole("dialog")).not.toBeInTheDocument();
  });
});

describe("Dialog sizes", () => {
  const sizes: [DialogSize, number][] = [
    ["sm", 440],
    ["md", 540],
    ["lg", 900],
    ["palette", 600],
  ];
  for (const [size, width] of sizes) {
    it(`${size} sets its width to ${width} px`, async () => {
      await page.viewport(1280, 900);
      const screen = await render(<Harness size={size} />);
      await screen.getByRole("button", { name: "Open it" }).click();
      const dialog = screen.getByRole("dialog").element();
      expect(getComputedStyle(dialog).getPropertyValue("--tm-dlg-w")).toBe(`${width}px`);
    });
  }
});

describe("Dialog in both themes", () => {
  for (const theme of THEMES) {
    it(`mounts with the ${theme} class`, async () => {
      setTheme(theme);
      const light = token("--tm-elev");
      const screen = await render(<Harness />);
      await screen.getByRole("button", { name: "Open it" }).click();
      const dialog = screen.getByRole("dialog", { name: "New host" });
      await expect.element(dialog).toHaveAttribute("aria-modal", "true");
      expect(getComputedStyle(dialog.element()).backgroundColor).not.toBe("rgba(0, 0, 0, 0)");
      expect(getComputedStyle(document.documentElement).colorScheme).toBe(theme);
      expect(light).not.toBe("");
      const painted = across(() => getComputedStyle(dialog.element()).backgroundColor);
      expect(painted.light).not.toBe(painted.dark);
    });
  }
});

function Nested() {
  const [outer, setOuter] = useState(true);
  const [inner, setInner] = useState(false);
  return outer ? (
    <Dialog title="Outer" onClose={() => setOuter(false)}>
      <Button onClick={() => setInner(true)}>Open inner</Button>
      {inner ? (
        <Dialog title="Inner" onClose={() => setInner(false)} footer={<Button>Done</Button>}>
          <TextInput aria-label="Inner name" />
        </Dialog>
      ) : null}
    </Dialog>
  ) : null;
}

describe("Dialog layers", () => {
  it("traps Tab in the inner dialog and closes only it on Escape", async () => {
    const screen = await render(<Nested />);
    const open = screen.getByRole("button", { name: "Open inner" });
    await open.click();
    const inner = screen.getByRole("dialog", { name: "Inner" }).element();
    expect(inner.contains(active())).toBe(true);
    // Close, Inner name, Done: five Tabs always stay inside the inner dialog.
    for (let i = 0; i < 5; i += 1) {
      // oxlint-disable-next-line no-await-in-loop -- each key is pressed after the previous one
      await userEvent.keyboard("{Tab}");
      expect(inner.contains(active())).toBe(true);
    }
    await userEvent.keyboard("{Shift>}{Tab}{/Shift}");
    expect(inner.contains(active())).toBe(true);
    await userEvent.keyboard("{Escape}");
    await expect.element(screen.getByRole("dialog", { name: "Inner" })).not.toBeInTheDocument();
    await expect.element(screen.getByRole("dialog", { name: "Outer" })).toBeVisible();
    expect(active()).toBe(open.element());
  });
});

describe("Dialog focus edge cases", () => {
  it("closes on Escape after the focused control was removed", async () => {
    const screen = await render(<Vanishing />);
    await screen.getByRole("button", { name: "Remove me" }).click();
    await expect.element(screen.getByText("Gone")).toBeVisible();
    expect(active()).toBe(document.body);
    await userEvent.keyboard("{Escape}");
    await expect.element(screen.getByRole("dialog")).not.toBeInTheDocument();
  });

  it("wraps Tab back into the dialog when focus fell to the body", async () => {
    const screen = await render(<VanishingWithFooter />);
    await screen.getByRole("button", { name: "Remove me" }).click();
    await expect.element(screen.getByText("Gone")).toBeVisible();
    await userEvent.keyboard("{Tab}");
    expect(screen.getByRole("dialog").element().contains(active())).toBe(true);
  });

  it("keeps a child's autoFocus and still returns focus to the opener", async () => {
    const screen = await render(<Auto />);
    const opener = screen.getByRole("button", { name: "Open it" });
    await opener.click();
    expect(active()?.getAttribute("aria-label")).toBe("Marked");
    await userEvent.keyboard("{Escape}");
    await expect.element(screen.getByRole("dialog")).not.toBeInTheDocument();
    expect(active()).toBe(opener.element());
  });

  it("falls back to the main landmark when the opener is gone", async () => {
    const screen = await render(<Gone />);
    await screen.getByRole("button", { name: "Open it" }).click();
    await userEvent.keyboard("{Escape}");
    await expect.element(screen.getByRole("dialog")).not.toBeInTheDocument();
    expect(active()?.tagName).toBe("MAIN");
  });

  it("ignores Escape while an input method is composing", async () => {
    const screen = await render(<Harness dirty />);
    await screen.getByRole("button", { name: "Open it" }).click();
    const input = screen.getByLabelText("Name").element();
    for (const init of [{ isComposing: true }, { keyCode: 229 }]) {
      input.dispatchEvent(
        new KeyboardEvent("keydown", { key: "Escape", bubbles: true, cancelable: true, ...init }),
      );
    }
    expect(screen.getByRole("dialog").element()).toBeTruthy();
    expect(document.body.querySelector(".tm-dialog-confirm:not([hidden])")).toBeNull();
  });

  it("is named by a non-string title", async () => {
    const screen = await render(
      <Dialog
        title={
          <span>
            Rename <b>host</b>
          </span>
        }
        onClose={() => undefined}
      >
        <p>Body</p>
      </Dialog>,
    );
    await expect.element(screen.getByRole("dialog", { name: "Rename host" })).toBeVisible();
  });
});

describe("dirty Dialog confirmation", () => {
  it("stays open on further presses outside and loses the text only on Discard", async () => {
    const screen = await render(<Harness dirty />);
    await screen.getByRole("button", { name: "Open it" }).click();
    await userEvent.type(screen.getByLabelText("Name"), "web-1");
    const scrim = must(document.body.querySelector<HTMLElement>(".tm-scrim"));
    const press = () => scrim.dispatchEvent(new PointerEvent("pointerdown", { bubbles: true }));
    press();
    await expect.element(screen.getByRole("button", { name: "Discard" })).toBeVisible();
    press();
    press();
    await expect.element(screen.getByRole("button", { name: "Discard" })).toBeVisible();
    expect(active()?.textContent).toBe("Keep editing");
    await userEvent.keyboard("{Escape}");
    await expect.element(screen.getByLabelText("Name")).toHaveValue("web-1");
    await userEvent.keyboard("{Escape}");
    await screen.getByRole("button", { name: "Discard" }).click();
    await expect.element(screen.getByRole("dialog")).not.toBeInTheDocument();
  });
});

describe("Dialog description", () => {
  it("is the dialog's accessible description", async () => {
    const screen = await render(
      <Dialog title="Remove host" description="It stays on disk." onClose={() => undefined}>
        <p>Body</p>
      </Dialog>,
    );
    const dialog = screen.getByRole("dialog", { name: "Remove host" }).element();
    expect(
      document.getElementById(dialog.getAttribute("aria-describedby") ?? "")?.textContent,
    ).toBe("It stays on disk.");
  });

  it("has no description reference without one", async () => {
    const screen = await render(
      <Dialog title="Remove host" onClose={() => undefined}>
        <p>Body</p>
      </Dialog>,
    );
    expect(screen.getByRole("dialog").element().hasAttribute("aria-describedby")).toBe(false);
  });
});

describe("bare Dialog description", () => {
  it("has no dangling aria-describedby, since a bare dialog renders no description", async () => {
    const screen = await render(
      <Dialog title="Palette" description="Type to search" bare onClose={() => undefined}>
        <p>Results</p>
      </Dialog>,
    );
    const dialog = screen.getByRole("dialog", { name: "Palette" });
    expect(dialog.element().hasAttribute("aria-describedby")).toBe(false);
    await expect.element(dialog).toHaveAccessibleDescription("");
  });
});

describe("bare Dialog", () => {
  it("is named by its title although it renders no heading", async () => {
    const screen = await render(
      <Dialog title="Command palette" bare onClose={() => undefined}>
        <p>Results</p>
      </Dialog>,
    );
    const dialog = screen.getByRole("dialog", { name: "Command palette" });
    await expect.element(dialog).toBeVisible();
    expect(dialog.element().hasAttribute("aria-labelledby")).toBe(false);
    expect(document.body.querySelector("h2")).toBeNull();
  });

  it("falls back to Dialog without a string title or label", async () => {
    const screen = await render(
      <Dialog bare onClose={() => undefined}>
        <p>Results</p>
      </Dialog>,
    );
    await expect.element(screen.getByRole("dialog", { name: "Dialog" })).toBeVisible();
  });
});

describe("destructive Dialog", () => {
  it("focuses Cancel, ignores Enter for 300 ms, then lets it through", async () => {
    const log: string[] = [];
    const screen = await render(<Danger log={log} />);
    expect(active()?.textContent).toBe("Cancel");
    await userEvent.keyboard("{Enter}");
    expect(screen.getByRole("dialog").element()).toBeTruthy();
    expect(log).toEqual([]);
    await new Promise((resolve) => setTimeout(resolve, ENTER_GUARD_MS + 60));
    await userEvent.keyboard("{Enter}");
    await expect.element(screen.getByRole("dialog")).not.toBeInTheDocument();
    expect(log).toEqual([]);
  });

  it("keeps Cancel focused when StrictMode runs its effects again", async () => {
    await render(
      <StrictMode>
        <Danger log={[]} />
      </StrictMode>,
    );
    expect(active()?.textContent).toBe("Cancel");
  });
});
