// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { useState } from "react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { userEvent } from "vitest/browser";
import { render } from "vitest-browser-react";

import { Dialog } from "./Dialog.tsx";
import { Sheet } from "./Sheet.tsx";
import { resetTheme, setTheme } from "./test-support.tsx";

afterEach(resetTheme);

function Search({ onClose }: { onClose: () => void }) {
  const [query, setQuery] = useState("");
  return (
    <Sheet label="Hosts" onClose={onClose}>
      <input
        type="search"
        aria-label="Search"
        data-autofocus
        value={query}
        onChange={(e) => setQuery(e.target.value)}
        onKeyDown={(e) => {
          // Escape clears a query; with none it is left to the layer.
          if (e.key === "Escape" && query) {
            e.preventDefault();
            setQuery("");
          }
        }}
      />
    </Sheet>
  );
}

describe("a layer's Escape", () => {
  it("is used first by a control inside it, then closes the layer", async () => {
    setTheme("light");
    const onClose = vi.fn<() => void>();
    const view = await render(<Search onClose={onClose} />);
    const input = view.getByRole("searchbox", { name: "Search" });
    await userEvent.type(input, "zz");
    await userEvent.keyboard("{Escape}");
    await expect.element(input).toHaveValue("");
    expect(onClose).not.toHaveBeenCalled();
    await userEvent.keyboard("{Escape}");
    expect(onClose).toHaveBeenCalledOnce();
  });

  it("closes the layer at once when no control inside uses it", async () => {
    setTheme("light");
    const onClose = vi.fn<() => void>();
    await render(
      <Sheet label="Plain" onClose={onClose}>
        <button type="button">Item</button>
      </Sheet>,
    );
    await userEvent.keyboard("{Escape}");
    expect(onClose).toHaveBeenCalledOnce();
  });
});

/** A sheet opened from Opener, and a dialog over it; `sheet` false closes only the sheet. */
function Stack({ open, sheet }: { open: boolean; sheet: boolean }) {
  return (
    <>
      <button type="button">Opener</button>
      {open && sheet && (
        <Sheet label="Sidebar" onClose={() => undefined}>
          <button type="button">In the sheet</button>
        </Sheet>
      )}
      {open && (
        <Dialog title="On top" onClose={() => undefined}>
          <input aria-label="First" />
          <input aria-label="Second" />
        </Dialog>
      )}
    </>
  );
}

describe("a layer that closes", () => {
  it("under another layer leaves focus where the top layer has it", async () => {
    setTheme("light");
    const view = await render(<Stack open={false} sheet />);
    await userEvent.click(view.getByRole("button", { name: "Opener" }));
    await view.rerender(<Stack open sheet />);
    const second = view.getByRole("textbox", { name: "Second" });
    await userEvent.click(second);
    await expect.element(second).toHaveFocus();
    // The sheet would give focus back to Opener, and the dialog pull it to First.
    await view.rerender(<Stack open sheet={false} />);
    await expect.element(view.getByRole("dialog", { name: "On top" })).toBeVisible();
    expect(document.activeElement).toBe(second.element());
  });
});
