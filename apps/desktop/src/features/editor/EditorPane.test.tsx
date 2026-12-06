// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import "@/app/styles.css";
import { syntaxTree } from "@codemirror/language";
import { afterEach, expect, it, vi } from "vitest";
import { render } from "vitest-browser-react";
import { page, userEvent } from "vitest/browser";

import type { InspectorClient } from "@/ipc/inspector.ts";
import { SessionCommandError } from "@/ipc/sessions.ts";

import type { Navigator } from "./editor-store.ts";
import {
  Mounted,
  SOURCE,
  disposeShells,
  fixture,
  mod,
  textbox,
  toEnd,
  viewOf,
} from "./test-support.tsx";

afterEach(disposeShells);

it("opens a file over the work area with its language and facts in the status bar", async () => {
  const f = await fixture();
  const view = await render(<Mounted f={f} />);
  f.store.open(f.request("src/app.ts"));
  const editor = page.getByRole("region", { name: "Editor: src/app.ts" });
  await expect.element(textbox("src/app.ts")).toBeVisible();
  await expect.element(textbox("src/app.ts")).toHaveFocus();
  const crumbs = editor.getByRole("navigation", { name: "File location" });
  await expect.element(crumbs).toHaveTextContent("This computerWorksrcapp.ts");
  const status = editor.getByLabelText("Editor status");
  await expect.element(status).toHaveTextContent("TypeScriptLn 1, Col 1Spaces: 2UTF-8LF");
  await expect.element(editor.getByText("Saved", { exact: true })).toBeVisible();
  // The grammar arrived: a keyword is coloured apart from plain text.
  await expect
    .poll(() => {
      const keyword = [...view.container.querySelectorAll(".cm-line span")].find(
        (span) => span.textContent === "function",
      );
      const content = view.container.querySelector(".cm-content");
      return Boolean(
        keyword && content && getComputedStyle(keyword).color !== getComputedStyle(content).color,
      );
    })
    .toBe(true);
  const cm = await viewOf("src/app.ts");
  cm.dispatch({ selection: { anchor: SOURCE.indexOf("c();") + 2 } });
  await expect.element(status).toMatchTextContent("Ln 3, Col 7");
});

it("never holds the text in a store snapshot or in React state", async () => {
  const f = await fixture();
  const view = await render(<Mounted f={f} />);
  f.store.open(f.request("src/app.ts"));
  await toEnd("src/app.ts");
  await userEvent.keyboard("zebraMarker42");
  await expect.element(page.getByText("Unsaved", { exact: true })).toBeVisible();
  const typed = "zebraMarker42";
  // The probe can see the text where it is: in the editor's DOM.
  expect(view.container.querySelector(".cm-content")?.textContent).toContain(typed);
  const snapshot = JSON.stringify(f.store.getSnapshot(), (_key, value: unknown) =>
    value instanceof Map || value instanceof Set ? [...value] : value,
  );
  expect(snapshot).toContain("src/app.ts");
  expect(snapshot).not.toContain(typed);
  expect(snapshot).not.toContain("if (b)");
  const held = reactValues(view.container);
  expect(held.length).toBeGreaterThan(20);
  expect(held.filter((s) => s.includes(typed) || s.includes("if (b)"))).toEqual([]);
});

it("Enter keeps the indent and adds a level after an opener, by the file's language", async () => {
  const f = await fixture();
  await render(<Mounted f={f} />);
  f.store.open(f.request("src/app.ts"));
  const ts = await viewOf("src/app.ts");
  await expect.poll(() => syntaxTree(ts.state).length).toBeGreaterThan(0);
  ts.focus();
  ts.dispatch({ selection: { anchor: SOURCE.indexOf("if (b) {") + "if (b) {".length } });
  await userEvent.keyboard("{Enter}x");
  expect(ts.state.doc.line(3).text).toBe("    x");
  await userEvent.keyboard("{Enter}y");
  expect(ts.state.doc.line(4).text).toBe("    y");

  void f.store.close("p");
  await expect.element(page.getByRole("dialog")).toBeVisible();
  await page.getByRole("button", { name: "Discard" }).click();
  // Python opens a level after a colon: only its grammar knows that.
  f.store.open(f.request("src/main.py"));
  const py = await toEnd("src/main.py");
  await expect.poll(() => syntaxTree(py.state).length).toBeGreaterThan(0);
  await userEvent.keyboard("{Enter}z");
  await expect.poll(() => py.state.doc.toString()).toBe("def f():\n    z");

  void f.store.close("p");
  await page.getByRole("button", { name: "Discard" }).click();
  // Plain text has no grammar: a bracket at the end of the line opens a level.
  f.store.open(f.request("notes.txt"));
  const plain = await toEnd("notes.txt");
  await userEvent.keyboard("{Enter}item{Enter}");
  expect(plain.state.doc.toString()).toBe("list (\n  item\n  ");
});

it("Escape then Tab moves focus out; Tab alone indents", async () => {
  const f = await fixture();
  await render(<Mounted f={f} />);
  f.store.open(f.request("notes.txt"));
  const view = await toEnd("notes.txt");
  await userEvent.keyboard("{Tab}");
  expect(view.state.doc.toString()).toBe("list (  ");
  await expect.element(textbox("notes.txt")).toHaveFocus();
  await userEvent.keyboard("{Escape}{Tab}");
  await expect.element(page.getByRole("button", { name: "After the editor" })).toHaveFocus();
  expect(view.state.doc.toString()).toBe("list (  ");
});

it("closing with unsaved text asks Keep editing, Discard, or Save and close", async () => {
  const f = await fixture();
  await render(<Mounted f={f} />);
  const focusPane = vi.spyOn(f.shell, "focusActivePane");
  f.store.open(f.request("src/app.ts"));
  await toEnd("src/app.ts");
  await userEvent.keyboard("// kept");
  const close = page.getByRole("button", { name: "Close", exact: true });

  await close.click();
  const dialog = page.getByRole("dialog", { name: "Unsaved changes in app.ts" });
  await expect.element(dialog).toBeVisible();
  await expect.element(dialog).toMatchTextContent("This computer: src/app.ts");
  await expect.element(dialog.getByRole("button", { name: "Keep editing" })).toHaveFocus();
  await dialog.getByRole("button", { name: "Keep editing" }).click();
  await expect.element(dialog).not.toBeInTheDocument();
  await expect.element(textbox("src/app.ts")).toHaveFocus();
  expect((await viewOf("src/app.ts")).state.doc.toString()).toBe(`${SOURCE}// kept`);

  // A failed save keeps the editor open, with the text.
  vi.mocked(f.client.write).mockRejectedValueOnce(
    new SessionCommandError({ code: "unavailable", message: "The preview scope changed." }),
  );
  await close.click();
  await dialog.getByRole("button", { name: "Save and close" }).click();
  await expect
    .element(page.getByRole("alert"))
    .toMatchTextContent("The preview scope changed. Your edits are kept.");
  await expect.element(page.getByText("Not saved", { exact: true })).toBeVisible();
  expect((await viewOf("src/app.ts")).state.doc.toString()).toBe(`${SOURCE}// kept`);
  expect(await f.text("src/app.ts")).toBe(SOURCE);

  await close.click();
  await dialog.getByRole("button", { name: "Save and close" }).click();
  await expect
    .element(page.getByRole("region", { name: "Editor: src/app.ts" }))
    .not.toBeInTheDocument();
  expect(await f.text("src/app.ts")).toBe(`${SOURCE}// kept`);
  expect(focusPane).toHaveBeenCalledTimes(1);

  f.store.open(f.request("src/app.ts"));
  await toEnd("src/app.ts");
  await userEvent.keyboard(" dropped");
  await close.click();
  await dialog.getByRole("button", { name: "Discard" }).click();
  await expect
    .element(page.getByRole("region", { name: "Editor: src/app.ts" }))
    .not.toBeInTheDocument();
  expect(await f.text("src/app.ts")).toBe(`${SOURCE}// kept`);
  expect(f.client.write).toHaveBeenCalledTimes(2);
  expect(focusPane).toHaveBeenCalledTimes(2);

  // Nothing unsaved: Back closes at once.
  f.store.open(f.request("notes.txt"));
  await expect.element(textbox("notes.txt")).toBeVisible();
  await page.getByRole("button", { name: "Back to terminal" }).click();
  await expect
    .element(page.getByRole("region", { name: "Editor: notes.txt" }))
    .not.toBeInTheDocument();
  expect(focusPane).toHaveBeenCalledTimes(3);
});

it("Save and close keeps the editor, and the text, when more is typed while it writes", async () => {
  const f = await fixture();
  await render(<Mounted f={f} />);
  const focusPane = vi.spyOn(f.shell, "focusActivePane");
  let finish!: () => void;
  vi.mocked(f.client.write).mockImplementationOnce(
    (project, _scope, path, text, options) =>
      new Promise((resolve) => {
        finish = () => resolve(f.files.save(project, path, text, options.expected));
      }),
  );
  f.store.open(f.request("src/app.ts"));
  await toEnd("src/app.ts");
  await userEvent.keyboard("// one");
  await page.getByRole("button", { name: "Close", exact: true }).click();
  await page.getByRole("button", { name: "Save and close" }).click();
  await expect.element(page.getByText("Saving", { exact: true })).toBeVisible();
  // The write is slow; the user goes on typing.
  await toEnd("src/app.ts");
  await userEvent.keyboard(" two");
  finish();
  await expect.element(page.getByText("Unsaved", { exact: true })).toBeVisible();
  expect(await f.text("src/app.ts")).toBe(`${SOURCE}// one`);
  expect((await viewOf("src/app.ts")).state.doc.toString()).toBe(`${SOURCE}// one two`);
  await expect.element(textbox("src/app.ts")).toHaveFocus();
  expect(focusPane).not.toHaveBeenCalled();

  // The same while opening another file: the other file waits for the next open.
  let again!: () => void;
  vi.mocked(f.client.write).mockImplementationOnce(
    (project, _scope, path, text, options) =>
      new Promise((resolve) => {
        again = () => resolve(f.files.save(project, path, text, options.expected));
      }),
  );
  f.store.open(f.request("notes.txt"));
  await page.getByRole("button", { name: "Save and close" }).click();
  await toEnd("src/app.ts");
  await userEvent.keyboard(" three");
  again();
  await expect.element(page.getByText("Unsaved", { exact: true })).toBeVisible();
  expect(f.store.getSnapshot().docs.get("p")?.path).toBe("src/app.ts");
  expect(await f.text("src/app.ts")).toBe(`${SOURCE}// one two`);
  expect((await viewOf("src/app.ts")).state.doc.toString()).toBe(`${SOURCE}// one two three`);
});

it("an Undo during a slow save: Close and another open wait for the write, then ask", async () => {
  const f = await fixture();
  await render(<Mounted f={f} />);
  const focusPane = vi.spyOn(f.shell, "focusActivePane");
  const releases: (() => void)[] = [];
  vi.mocked(f.client.write).mockImplementation(
    (project, _scope, path, text, options) =>
      new Promise((resolve) => {
        releases.push(() => resolve(f.files.save(project, path, text, options.expected)));
      }),
  );
  f.store.open(f.request("notes.txt"));
  await toEnd("notes.txt");
  await userEvent.keyboard(")");
  await userEvent.keyboard(`{${mod()}>}s{/${mod()}}`);
  await expect.element(page.getByText("Saving", { exact: true })).toBeVisible();
  // The user takes the edit back while it writes: the text is the saved one again.
  await userEvent.keyboard(`{${mod()}>}z{/${mod()}}`);
  expect((await viewOf("notes.txt")).state.doc.toString()).toBe("list (");

  // Close waits for the write; the editor stays meanwhile.
  await page.getByRole("button", { name: "Close", exact: true }).click();
  await expect.element(textbox("notes.txt")).toBeVisible();
  // The write lands the edit the user undid, so the text now differs from the file: it asks.
  releases.shift()?.();
  const dialog = page.getByRole("dialog", { name: "Unsaved changes in notes.txt" });
  await expect.element(dialog).toBeVisible();
  expect(await f.text("notes.txt")).toBe("list ()");
  await dialog.getByRole("button", { name: "Save and close" }).click();
  await expect.poll(() => releases.length).toBe(1);
  releases.shift()?.();
  await expect.element(textbox("notes.txt")).not.toBeInTheDocument();
  expect(await f.text("notes.txt")).toBe("list (");
  expect(focusPane).toHaveBeenCalled();

  // The same with another file asked to open: it waits, then the question names it.
  f.store.open(f.request("src/app.ts"));
  await toEnd("src/app.ts");
  await userEvent.keyboard("// gone");
  await userEvent.keyboard(`{${mod()}>}s{/${mod()}}`);
  await expect.element(page.getByText("Saving", { exact: true })).toBeVisible();
  await userEvent.keyboard(`{${mod()}>}z{/${mod()}}`);
  f.store.open(f.request("notes.txt"));
  expect(f.store.getSnapshot().docs.get("p")?.path).toBe("src/app.ts");
  releases.shift()?.();
  await expect
    .element(page.getByRole("dialog", { name: "Unsaved changes in app.ts" }))
    .toMatchTextContent("Opening notes.txt without saving drops your edits.");
  expect(await f.text("src/app.ts")).toBe(`${SOURCE}// gone`);
  expect((await viewOf("src/app.ts")).state.doc.toString()).toBe(SOURCE);
});

it.each(["clean", "edited", "failed"] as const)(
  "honors a file selection after Close during a %s deferred save",
  async (outcome) => {
    const f = await fixture();
    await render(<Mounted f={f} />);
    f.store.open(f.request("notes.txt"));
    const view = await toEnd("notes.txt");
    await userEvent.keyboard("A");
    let finish!: () => void;
    vi.mocked(f.client.write).mockImplementationOnce(
      (project, _scope, path, text, options) =>
        new Promise((resolve, reject) => {
          finish = () =>
            outcome === "failed"
              ? reject(new Error("Write failed"))
              : resolve(f.files.save(project, path, text, options.expected));
        }),
    );
    const saving = f.store.save("p");
    const closing = f.store.close("p");
    f.store.open(f.request("src/app.ts"));
    if (outcome === "edited") await userEvent.keyboard("B");
    finish();
    expect(await saving).toBe(outcome !== "failed");
    expect(await closing).toBe(false);
    const dialog = page.getByRole("dialog", { name: "Unsaved changes in notes.txt" });
    await expect.element(outcome === "clean" ? textbox("src/app.ts") : dialog).toBeVisible();
    if (outcome === "clean") return;
    await expect
      .element(dialog)
      .toMatchTextContent("Opening app.ts without saving drops your edits.");
    await dialog.getByRole("button", { name: "Keep editing" }).click();
    expect(view.state.doc.toString()).toBe(outcome === "edited" ? "list (AB" : "list (A");
    expect(await f.text("notes.txt")).toBe(outcome === "edited" ? "list (A" : "list (");
  },
);

it("a later selection supersedes Save and close, including selection of the current file", async () => {
  const f = await fixture();
  await render(<Mounted f={f} />);
  f.store.open(f.request("notes.txt"));
  await toEnd("notes.txt");
  await userEvent.keyboard("A");
  f.store.open(f.request("src/app.ts"));
  let finish!: () => void;
  vi.mocked(f.client.write).mockImplementationOnce(
    (project, _scope, path, text, options) =>
      new Promise((resolve) => {
        finish = () => resolve(f.files.save(project, path, text, options.expected));
      }),
  );
  const answer = f.store.answer("save");
  f.store.open(f.request("src/main.py"));
  f.store.open(f.request("notes.txt"));
  finish();
  expect(await answer).toBe("kept");
  await expect.element(textbox("notes.txt")).toBeVisible();
  expect(await f.text("notes.txt")).toBe("list (A");
});

it("a read-only source keeps its permissions when highlighting cannot load", async () => {
  const f = await fixture(async () => ({
    ...(await import("./codemirror.ts")),
    languageEffect: () => Promise.reject(new Error("Grammar unavailable")),
  }));
  const path = "locked.ts";
  await f.files.write("p", path, "const fixed = true;");
  const read = f.client.read;
  const request = f.request(path);
  f.store.open({
    ...request,
    files: {
      ...request.files,
      read: async (...args) => {
        const file = await read(...args);
        return { ...file, entry: { ...file.entry, mode: 0o444 } };
      },
    },
  });
  await render(<Mounted f={f} />);
  const editor = page.getByRole("region", { name: "Editor: locked.ts" });
  await expect
    .element(
      editor.getByText("TypeScript highlighting could not load. The file is shown as plain text.", {
        exact: true,
      }),
    )
    .toBeVisible();
  await expect.element(editor.getByText("Read-only", { exact: true })).toBeVisible();
  await expect
    .element(
      editor.getByText("Read-only: the file's permissions allow no writes.", { exact: true }),
    )
    .toBeVisible();
  await expect.element(textbox(path)).toHaveAttribute("aria-readonly", "true");
  expect(await f.store.save("p")).toBe(false);
  expect(f.client.write).not.toHaveBeenCalled();
});

it("a language that fails to load after editing leaves the text shown, editable and savable", async () => {
  let fail!: (error: Error) => void;
  const f = await fixture(async () => ({
    ...(await import("./codemirror.ts")),
    languageEffect: () =>
      new Promise((_resolve, reject) => {
        fail = reject;
      }),
  }));
  const view = await render(<Mounted f={f} />);
  f.store.open(f.request("src/app.ts"));
  await toEnd("src/app.ts");
  await userEvent.keyboard("// typed");
  fail(new Error("Failed to fetch dynamically imported module"));
  const editor = page.getByRole("region", { name: "Editor: src/app.ts" });
  await expect
    .element(editor.getByRole("note"))
    .toMatchTextContent("TypeScript highlighting could not load.");
  await expect.element(editor.getByLabelText("Editor status")).toMatchTextContent(/^Plain text/u);
  expect((await viewOf("src/app.ts")).state.doc.toString()).toBe(`${SOURCE}// typed`);
  // Away and back, it is still there, and it saves.
  await view.rerender(<Mounted f={f} projectId="q" />);
  await expect.element(editor).not.toBeInTheDocument();
  await view.rerender(<Mounted f={f} projectId="p" />);
  const back = await toEnd("src/app.ts");
  expect(back.state.doc.toString()).toBe(`${SOURCE}// typed`);
  await userEvent.keyboard(`{${mod()}>}s{/${mod()}}`);
  await expect.poll(() => f.text("src/app.ts")).toBe(`${SOURCE}// typed`);
  await expect.element(editor.getByText(/^Saved \d\d:\d\d$/u)).toBeVisible();
});

it("opening another file over unsaved text asks first", async () => {
  const f = await fixture();
  await render(<Mounted f={f} />);
  f.store.open(f.request("src/app.ts"));
  await toEnd("src/app.ts");
  await userEvent.keyboard("// edit");
  f.store.open(f.request("notes.txt"));
  const dialog = page.getByRole("dialog", { name: "Unsaved changes in app.ts" });
  await expect
    .element(dialog)
    .toMatchTextContent("Opening notes.txt without saving drops your edits.");
  await dialog.getByRole("button", { name: "Keep editing" }).click();
  expect((await viewOf("src/app.ts")).state.doc.toString()).toBe(`${SOURCE}// edit`);
  f.store.open(f.request("notes.txt"));
  await dialog.getByRole("button", { name: "Discard" }).click();
  await expect.element(textbox("notes.txt")).toBeVisible();
  expect(f.client.write).not.toHaveBeenCalled();
});

it("switching project keeps the unsaved text and its undo history", async () => {
  const f = await fixture();
  const view = await render(<Mounted f={f} />);
  f.store.open(f.request("src/app.ts"));
  await toEnd("src/app.ts");
  await userEvent.keyboard("one");
  await view.rerender(<Mounted f={f} projectId="q" />);
  await expect
    .element(page.getByRole("region", { name: "Editor: src/app.ts" }))
    .not.toBeInTheDocument();
  f.store.open(f.request("other.txt", "q"));
  await expect.element(textbox("other.txt")).toBeVisible();
  await view.rerender(<Mounted f={f} projectId="p" />);
  const back = await viewOf("src/app.ts");
  expect(back.state.doc.toString()).toBe(`${SOURCE}one`);
  await expect.element(page.getByText("Unsaved", { exact: true })).toBeVisible();
  back.focus();
  await userEvent.keyboard(`{${mod()}>}z{/${mod()}}`);
  expect(back.state.doc.toString()).toBe(SOURCE);
  await expect.element(page.getByText("Saved", { exact: true })).toBeVisible();
  expect(f.store.getSnapshot().docs.get("q")?.path).toBe("other.txt");
});

it("a read-only file shows the Read-only pill and its reason, and takes no edit", async () => {
  const f = await fixture();
  await render(<Mounted f={f} />);
  f.store.open(f.request("big.log"));
  const editor = page.getByRole("region", { name: "Editor: big.log" });
  await expect.element(editor.getByText("Read-only", { exact: true })).toBeVisible();
  await expect
    .element(editor.getByRole("note"))
    .toMatchTextContent("Read-only: over 10 MiB. The file is shown in 1 MiB ranges.");
  await expect.element(textbox("big.log")).toHaveAttribute("aria-readonly", "true");
  expect((await viewOf("big.log")).state.doc.length).toBe(1024 * 1024);
  expect(editor.getByRole("button", { name: /^Save/u }).query()).toBeNull();
  // Shown in ranges, it has no whole text to save as another file either.
  f.store.openSaveAs("p");
  expect(f.store.getSnapshot().docs.get("p")?.saveAsDraft).toBeUndefined();
  expect(await f.store.saveAs("p", "copy.log")).toBe(
    "A file shown in ranges has no whole text to save.",
  );
  expect(f.client.write).not.toHaveBeenCalled();

  f.store.open(f.request("locked.txt"));
  const locked = page.getByRole("region", { name: "Editor: locked.txt" });
  await expect
    .element(locked.getByRole("note"))
    .toMatchTextContent("Read-only: the file's permissions allow no writes.");
  const view = await toEnd("locked.txt");
  await userEvent.keyboard("x");
  await userEvent.keyboard(`{${mod()}>}s{/${mod()}}`);
  expect(view.state.doc.toString()).toBe("fixed\n");
  expect(f.client.write).not.toHaveBeenCalled();
});

it("renders table cells as safe inline Markdown", async () => {
  const f = await fixture();
  await f.files.write(
    "p",
    "table.md",
    "| Name | Detail |\n| --- | --- |\n| **A** | B ![remote](https://example.invalid/img) |",
  );
  await render(<Mounted f={f} />);
  f.store.open(f.request("table.md"));
  const table = page.getByRole("table");
  await expect.element(table.getByRole("columnheader", { name: "Name" })).toBeVisible();
  await expect.element(table.getByRole("cell", { name: "A" })).toBeVisible();
  expect(table.element().querySelector("strong")?.textContent).toBe("A");
  expect(table.element().querySelector("img")).toBeNull();
});
it("renders a raster image from a local blob and releases the URL on close", async () => {
  const f = await fixture();
  const request = f.request("photo.png");
  const reference = await f.client.read("p", "notes.txt", request.scope);
  const bytes = Uint8Array.from(
    atob(
      "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+/S64AAAAASUVORK5CYII=",
    ),
    (c) => c.charCodeAt(0),
  );
  vi.mocked(f.client.read).mockResolvedValueOnce({
    kind: "image",
    entry: reference.entry,
    mime: "image/png",
    bytes,
    byteLength: bytes.length,
  });
  const revoke = vi.spyOn(URL, "revokeObjectURL");
  await render(<Mounted f={f} />);
  f.store.open(request);
  const image = page.getByRole("img", { name: "photo.png" });
  await expect.poll(() => image.element().getAttribute("src")).toMatch(/^blob:/u);
  const url = image.element().getAttribute("src");
  await expect
    .poll(() => {
      const element = image.element();
      return element instanceof HTMLImageElement ? element.naturalWidth : 0;
    })
    .toBe(1);
  await f.store.close("p");
  await expect.poll(() => revoke.mock.calls.map(([value]) => value)).toContain(url);
});

it.each(["utf-8", "utf-16le", "utf-16be", "windows-1252"] as const)(
  "scrolls a 50 MiB %s file and selects a match crossing the last page",
  async (encoding) => {
    const f = await fixture();
    const request = f.request("large.log");
    const meta = await f.client.read("p", "notes.txt", request.scope);
    const size = 50 * 1024 * 1024,
      pageSize = 1024 * 1024;
    const entry = { ...meta.entry, size };
    const needle = "caf\u00e9!";
    const wide = encoding.startsWith("utf-16");
    const legacy = encoding === "windows-1252";
    const little = encoding === "utf-16le";
    const encoded = wide
      ? Uint8Array.from(
          needle
            .split("")
            .flatMap((c) =>
              little
                ? [c.charCodeAt(0) & 255, c.charCodeAt(0) >> 8]
                : [c.charCodeAt(0) >> 8, c.charCodeAt(0) & 255],
            ),
        )
      : legacy
        ? Uint8Array.from(needle, (char) => char.charCodeAt(0))
        : new TextEncoder().encode(needle);
    const hit = size - pageSize - 2;
    const crossing = wide
      ? little
        ? [0x3d, 0xd8, 0x42, 0xde]
        : [0xd8, 0x3d, 0xde, 0x42]
      : legacy
        ? [97]
        : [0xf0, 0x9f, 0x99, 0x82];
    const cut = pageSize - (wide ? 2 : 1);
    let modified = entry.modified;
    const openedBom = wide ? (little ? "utf16Le" : "utf16Be") : "none";
    let currentBom: "utf16Le" | "utf16Be" | "none" | "utf8" = openedBom;
    vi.mocked(f.client.read).mockResolvedValueOnce({
      kind: "readOnlyRange",
      encoding: wide ? encoding : "utf-8",
      encodingProvisional: !wide,
      bom: openedBom,
      entry,
      rangeSize: pageSize,
    });
    const readRange = vi.fn<InspectorClient["readRange"]>(async (_p, _path, offset, length) => {
      const bytes = new Uint8Array(Math.min(size - offset, length));
      bytes.fill(97);
      for (let i = 79; i < bytes.length; i += 80) bytes[i] = 10;
      if (wide) {
        const words = new DataView(bytes.buffer);
        for (let i = 0; i + 1 < bytes.length; i += 2)
          words.setUint16(i, i % 160 === 158 ? 10 : 97, little);
        if (offset === 0) words.setUint16(0, 0xfeff, little);
      }
      crossing.forEach((b, i) => {
        if (cut + i >= offset && cut + i < offset + bytes.length) bytes[cut + i - offset] = b;
      });
      if (legacy && offset === pageSize && length === pageSize) bytes.set([0xc3, 0xa9], 32);
      encoded.forEach((b, index) => {
        if (hit + index >= offset && hit + index < offset + bytes.length)
          bytes[hit + index - offset] = b;
      });
      return {
        entry: { ...entry, modified },
        bom: currentBom,
        offset,
        length: bytes.length,
        eof: offset + bytes.length >= size,
        bytes,
      };
    });
    const searchRange = vi.fn<NonNullable<InspectorClient["searchRange"]>>(
      async (_p, _path, offset, q, _scope, mode) => {
        const match = q === needle && offset <= hit && offset + pageSize > hit ? [hit] : [];
        // A full UTF-8 hit list before the first invalid byte must not end the scan.
        const provisionalHits =
          legacy && offset === 0 ? Array.from({ length: 1000 }, (_, i) => i) : [];
        return {
          matches: legacy && mode === "auto" ? provisionalHits : match,
          windows1252Matches: mode === "auto" && legacy ? match : [],
          invalidUtf8:
            legacy && mode === "auto" && offset <= hit + 3 && offset + pageSize > hit + 3,
        };
      },
    );
    await render(<Mounted f={f} />);
    f.store.open({ ...request, files: { ...f.client, readRange, searchRange } });
    const view = await viewOf("large.log");
    expect(Math.max(...readRange.mock.calls.map((call) => call[2] + call[3]))).toBeLessThanOrEqual(
      pageSize + 4,
    );
    expect(view.state.doc.toString().endsWith(legacy ? "a" : "\u{1f642}")).toBe(true);
    view.scrollDOM.scrollTop = view.scrollDOM.scrollHeight;
    view.scrollDOM.dispatchEvent(new Event("scroll"));
    await expect.poll(() => readRange.mock.calls.map((call) => call[2])).toContain(pageSize);
    await expect
      .poll(() => f.store.getSnapshot().docs.get("p")?.body)
      .toMatchObject({ rangeOffset: pageSize, displayedFrom: legacy ? pageSize : cut + 4 });
    expect(view.state.doc.toString()).not.toMatch(/[\uFFFD\u{1f642}]/u);
    await page.getByRole("button", { name: "Previous range" }).click();
    await expect
      .poll(() => view.state.doc.toString().endsWith(legacy ? "a" : "\u{1f642}"))
      .toBe(true);
    await page.getByRole("button", { name: "Next range" }).click();
    await expect
      .poll(() => f.store.getSnapshot().docs.get("p")?.body)
      .toMatchObject({ rangeOffset: pageSize });
    expect(view.state.doc.toString()).toContain(legacy ? "\u00e9" : "a");
    const readsBeforeSearch = readRange.mock.calls.length;
    await page.getByLabelText("Search entire file").fill(needle);
    await page.getByRole("button", { name: "Find", exact: true }).click();
    await expect.element(page.getByText("1 matches", { exact: true })).toBeVisible();
    expect(view.state.doc.toString()).toContain(legacy ? "\u00c3\u00a9" : "a");
    expect(readRange.mock.calls.slice(readsBeforeSearch).map((call) => [call[2], call[3]])).toEqual(
      legacy ? [[pageSize, pageSize]] : [],
    );
    await page.getByLabelText("Search matches").selectOptions(String(hit));
    await expect
      .poll(() => view.state.sliceDoc(view.state.selection.main.from, view.state.selection.main.to))
      .toBe(needle);
    modified = (modified ?? 0) + 1;
    await page.getByRole("button", { name: "Previous range" }).click();
    await expect.element(page.getByRole("alert")).toMatchTextContent("The file changed.");
    expect(view.state.sliceDoc(view.state.selection.main.from, view.state.selection.main.to)).toBe(
      needle,
    );
    modified = entry.modified;
    currentBom = "utf8";
    await page.getByRole("button", { name: "Previous range" }).click();
    await expect.element(page.getByRole("alert")).toMatchTextContent("The file changed.");
    expect(view.state.sliceDoc(view.state.selection.main.from, view.state.selection.main.to)).toBe(
      needle,
    );
    expect(searchRange.mock.calls).toHaveLength(50);
    expect(
      searchRange.mock.calls.every(
        (call) =>
          call[6].size === size && call[6].modified === entry.modified && call[6].bom === openedBom,
      ),
    ).toBe(true);
    searchRange
      .mockResolvedValueOnce({ matches: [10], windows1252Matches: [], invalidUtf8: false })
      .mockRejectedValueOnce(new Error("The file changed. Reopen it to continue searching."));
    await page.getByRole("button", { name: "Find", exact: true }).click();
    await expect
      .element(page.getByText("The file changed. Reopen it to continue searching."))
      .toBeVisible();
    expect(page.getByRole("combobox", { name: "Search matches" }).query()).toBeNull();
    expect(readRange.mock.calls.every((call) => call[3] <= pageSize)).toBe(true);
  },
);
it.each([1711111111, null])(
  "finds and selects text after BOM-less rewrites in both directions with mtime %s",
  async (modified) => {
    const f = await fixture();
    const request = f.request("rewrite.log");
    const meta = await f.client.read("p", "notes.txt", request.scope);
    const pageSize = 1024 * 1024;
    const entry = { ...meta.entry, size: 11 * pageSize, modified };
    vi.mocked(f.client.read).mockResolvedValueOnce({
      kind: "readOnlyRange",
      entry,
      rangeSize: pageSize,
      encoding: "utf-8",
      encodingProvisional: true,
      bom: "none",
    });
    const query = "caf\u00e9";
    const utf8 = new TextEncoder().encode(query);
    const legacy = Uint8Array.of(0x63, 0x61, 0x66, 0xe9);
    const bytes = new Uint8Array(entry.size).fill(0x20);
    for (let i = 79; i < bytes.length; i += 80) bytes[i] = 10;
    const readRange: InspectorClient["readRange"] = async (_id, _path, offset, length) => ({
      entry,
      offset,
      length,
      bytes: bytes.slice(offset, offset + length),
      eof: offset + length === bytes.length,
      bom: "none",
    });
    const searchRange: NonNullable<InspectorClient["searchRange"]> = async (
      _id,
      _path,
      offset,
      _query,
      _scope,
      mode,
    ) => {
      const chunk = bytes.subarray(offset, offset + pageSize);
      const start = chunk.indexOf(0x63);
      const hits = (needle: Uint8Array) =>
        start >= 0 && needle.every((b, i) => b === chunk[start + i]) ? [offset + start] : [];
      return {
        matches: hits(mode === "windows-1252" ? legacy : utf8),
        windows1252Matches: mode === "auto" ? hits(legacy) : [],
        invalidUtf8: mode === "auto" && chunk.includes(0xe9),
      };
    };
    await render(<Mounted f={f} />);
    f.store.open({ ...request, files: { ...f.client, readRange, searchRange } });
    const view = await viewOf("rewrite.log");
    await page.getByLabelText("Search entire file").fill(query);
    let hit = 10 * pageSize + 40;
    const rewriteAndFind = async (needle: Uint8Array) => {
      bytes.fill(0x20, hit, hit + utf8.length);
      hit += 8;
      bytes.set(needle, hit);
      await page.getByRole("button", { name: "Find", exact: true }).click();
      await expect.element(page.getByText("1 matches", { exact: true })).toBeVisible();
      await page.getByLabelText("Search matches").selectOptions(String(hit));
      await expect
        .poll(() => f.store.getSnapshot().docs.get("p")?.body)
        .toMatchObject({
          rangeOffset: hit,
          encoding: needle === legacy ? "windows-1252" : "utf-8",
        });
      expect(
        view.state.sliceDoc(view.state.selection.main.from, view.state.selection.main.to),
      ).toBe(query);
    };
    await rewriteAndFind(utf8);
    await rewriteAndFind(legacy);
    await rewriteAndFind(utf8);
    // The result remains in the list while the host rewrites the matched bytes.
    bytes.fill(0x78, hit, hit + utf8.length);
    await page.getByLabelText("Search matches").selectOptions(String(hit));
    await expect.element(page.getByRole("alert")).toMatchTextContent(/again/iu);
    expect(view.state.sliceDoc(view.state.selection.main.from, view.state.selection.main.to)).toBe(
      query,
    );
  },
);

it("learns Windows-1252 from a later range and keeps it when paging back", async () => {
  const f = await fixture();
  const request = f.request("later.log");
  const meta = await f.client.read("p", "notes.txt", request.scope);
  const pageSize = 1024 * 1024;
  const entry = { ...meta.entry, size: 50 * pageSize };
  vi.mocked(f.client.read).mockResolvedValueOnce({
    kind: "readOnlyRange",
    encoding: "utf-8",
    encodingProvisional: true,
    bom: "none",
    entry,
    rangeSize: pageSize,
  });
  const readRange = vi.fn<InspectorClient["readRange"]>(async (_id, _path, offset, length) => {
    const bytes = new Uint8Array(length).fill(10);
    if (offset === 0) bytes.set([0xc3, 0xa9]);
    if (offset === pageSize && length === pageSize) bytes.set([0xe9, 10], 10);
    return { entry, offset, length, bytes, eof: offset + length >= entry.size, bom: "none" };
  });
  await render(<Mounted f={f} />);
  f.store.open({ ...request, files: { ...f.client, readRange } });
  const view = await viewOf("later.log");
  expect(view.state.doc.sliceString(0, 1)).toBe("\u00e9");
  expect(readRange.mock.calls.map((call) => [call[2], call[3]])).toEqual([[0, pageSize]]);
  await page.getByRole("button", { name: "Next range" }).click();
  await expect.poll(() => view.state.doc.sliceString(10, 11)).toBe("\u00e9");
  expect(readRange.mock.calls.every((call) => call[2] + call[3] <= 2 * pageSize + 4)).toBe(true);
  await page.getByRole("button", { name: "Previous range" }).click();
  await expect.poll(() => view.state.doc.sliceString(0, 2)).toBe("\u00c3\u00a9");
});

it("keeps the detected encoding when a search is cancelled during navigation", async () => {
  const f = await fixture();
  const request = f.request("cancel.log");
  const meta = await f.client.read("p", "notes.txt", request.scope);
  const pageSize = 1024 * 1024;
  const entry = { ...meta.entry, size: 50 * pageSize };
  vi.mocked(f.client.read).mockResolvedValueOnce({
    kind: "readOnlyRange",
    entry,
    rangeSize: pageSize,
    encoding: "utf-8",
    encodingProvisional: true,
    bom: "none",
  });
  let resumePage!: () => void;
  const pageReady = new Promise<void>((resolve) => {
    resumePage = resolve;
  });
  const readRange = vi.fn<InspectorClient["readRange"]>(async (_id, _path, offset, length) => {
    if (offset === pageSize) await pageReady;
    const bytes = new Uint8Array(length).fill(0x61);
    for (let i = 79; i < length; i += 80) bytes[i] = 10;
    bytes.set([0xc3, 0xa9]);
    return { entry, offset, length, bytes, eof: false, bom: "none" };
  });
  let resumeSearch!: () => void;
  const searchReady = new Promise<void>((resolve) => {
    resumeSearch = resolve;
  });
  const searchRange = vi.fn<NonNullable<InspectorClient["searchRange"]>>(
    async (_id, _path, offset, query) => {
      if (query === "aa") {
        const matches = offset === 0 ? [7] : [];
        return { matches, windows1252Matches: matches, invalidUtf8: offset === 0 };
      }
      if (offset > 0) await searchReady;
      return { matches: [], windows1252Matches: [7], invalidUtf8: offset === 0 };
    },
  );
  await render(<Mounted f={f} />);
  f.store.open({ ...request, files: { ...request.files, readRange, searchRange } });
  const view = await viewOf("cancel.log");
  expect(view.state.doc.sliceString(0, 1)).toBe("\u00e9");
  await page.getByRole("button", { name: "Next range" }).click();
  await page.getByLabelText("Search entire file").fill("term");
  await page.getByRole("button", { name: "Find", exact: true }).click();
  await expect
    .poll(() => searchRange.mock.calls.map((call) => call[5]))
    .toEqual(["auto", "windows-1252"]);
  expect(view.state.doc.sliceString(0, 2)).toBe("\u00c3\u00a9");
  await page.getByRole("button", { name: "Cancel search" }).click();
  expect(
    page.getByRole("button", { name: "Find", exact: true }).element().hasAttribute("disabled"),
  ).toBe(false);
  await page.getByLabelText("Search entire file").fill("aa");
  await page.getByRole("button", { name: "Find", exact: true }).click();
  await expect
    .element(page.getByRole("option", { name: "Byte 8", exact: true }))
    .toBeInTheDocument();
  resumeSearch();
  resumePage();
  await expect
    .poll(() => f.store.getSnapshot().docs.get("p")?.body)
    .toMatchObject({
      rangeOffset: pageSize,
      encoding: "windows-1252",
      encodingProvisional: false,
    });
  expect(view.state.doc.sliceString(0, 2)).toBe("\u00c3\u00a9");
  await expect.element(page.getByText("1 matches", { exact: true })).toBeVisible();
  expect(page.getByRole("option", { name: "Byte 8", exact: true }).element()).toBeTruthy();
});

it("offers both file actions for a 200 MiB file and neither for a private key", async () => {
  const f = await fixture();
  const base = f.request("archive.bin");
  const reference = await f.client.read("p", "notes.txt", base.scope);
  const entry = { ...reference.entry, size: 200 * 1024 * 1024, modified: 1700000000 };
  const download = vi.fn<() => Promise<void>>(async () => {});
  const openInTerminal = vi.fn<() => void>();
  await render(<Mounted f={f} />);
  vi.mocked(f.client.read).mockResolvedValueOnce({
    kind: "metadataOnly",
    entry,
    reason: "tooLarge",
  });
  f.store.open({ ...base, download, openInTerminal });
  await page.getByRole("button", { name: "Download", exact: true }).click();
  await page.getByRole("button", { name: "Open in terminal" }).click();
  expect(download).toHaveBeenCalledOnce();
  expect(openInTerminal).toHaveBeenCalledOnce();
  expect(page.getByText("209,715,200 bytes").query()).not.toBeNull();
  vi.mocked(f.client.read).mockResolvedValueOnce({
    kind: "metadataOnly",
    entry,
    reason: "privateKey",
  });
  f.store.open({ ...base, path: "id_ed25519", download, openInTerminal });
  await expect.element(page.getByText("Private key contents are never shown.")).toBeVisible();
  expect(page.getByRole("button", { name: "Download", exact: true }).query()).toBeNull();
  expect(page.getByRole("button", { name: "Open in terminal" }).query()).toBeNull();
});
it("keeps the metadata view open while pager setup is pending and after cancel", async () => {
  const f = await fixture();
  const request = f.request("archive.bin");
  const reference = await f.client.read("p", "notes.txt", request.scope);
  let rejectSetup!: (error: Error) => void;
  const openInTerminal = vi.fn<() => Promise<void>>(
    () =>
      new Promise<void>((_, reject) => {
        rejectSetup = reject;
      }),
  );
  vi.mocked(f.client.read).mockResolvedValueOnce({
    kind: "metadataOnly",
    entry: reference.entry,
    reason: "binary",
  });
  f.store.open({ ...request, openInTerminal });
  await render(<Mounted f={f} />);
  const action = page.getByRole("button", { name: "Open in terminal" });
  await action.click();
  await expect.element(action).toBeDisabled();
  rejectSetup(new SessionCommandError({ code: "cancelled", message: "Cancelled fixture" }));
  await expect.element(action).toBeEnabled();
  expect(page.getByText("Cancelled fixture").query()).toBeNull();
  await action.click();
  rejectSetup(new Error("Could not verify the helper"));
  await expect.element(page.getByRole("alert")).toHaveTextContent("Could not verify the helper");
  expect(openInTerminal).toHaveBeenCalledTimes(2);
});
it("a file with no text to show says why", async () => {
  const f = await fixture();
  await render(<Mounted f={f} />);
  f.store.open(f.request("image.bin"));
  const editor = page.getByRole("region", { name: "Editor: image.bin" });
  await expect
    .element(editor)
    .toMatchTextContent("Binary file. Open it in a terminal on This computer.");
  expect(editor.getByLabelText("Editor status").query()).toBeNull();
  f.store.open(f.request("missing.txt"));
  await expect
    .element(page.getByRole("region", { name: "Editor: missing.txt" }))
    .toMatchTextContent("not found: missing.txt");
});

it("Ctrl+S saves only while the editor has focus", async () => {
  const f = await fixture();
  await render(<Mounted f={f} />);
  f.store.open(f.request("notes.txt"));
  const view = await toEnd("notes.txt");
  await userEvent.keyboard(")");
  // Its name carries the shortcut: "Save Ctrl+S".
  const save = page.getByRole("button", { name: /^Save(?! and)/u });
  await expect.element(save).not.toHaveAttribute("aria-disabled");

  page.getByRole("button", { name: "Back to terminal" }).element().focus();
  await userEvent.keyboard(`{${mod()}>}s{/${mod()}}`);
  expect(f.client.write).not.toHaveBeenCalled();

  view.focus();
  await userEvent.keyboard(`{${mod()}>}s{/${mod()}}`);
  await expect.element(page.getByText(/^Saved \d\d:\d\d$/u)).toBeVisible();
  expect(f.client.write).toHaveBeenCalledTimes(1);
  expect(vi.mocked(f.client.write).mock.calls[0]?.slice(1)).toEqual([
    { host: null, root: "/p", context: "test" },
    "notes.txt",
    "list ()",
    {
      encoding: "UTF-8",
      bom: false,
      lineEnding: "lf",
      auto: false,
      // What the open read: the save is checked against it.
      expected: { kind: "baseline", size: 6, modified: null, sha256: expect.any(String) },
    },
  ]);
  expect(await f.text("notes.txt")).toBe("list ()");
  await expect.element(save).toHaveAttribute("aria-disabled", "true");
});

it("reveals in the tree and shows a diff through the project's Inspector", async () => {
  const f = await fixture();
  await render(<Mounted f={f} />);
  f.store.open(f.request("src/app.ts"));
  await expect.element(textbox("src/app.ts")).toBeVisible();
  const reveal = page.getByRole("button", { name: "Reveal in tree" });
  await expect.element(reveal).toHaveAttribute("aria-disabled", "true");
  expect(page.getByRole("button", { name: "View diff" }).query()).toBeNull();

  const navigator = {
    reveal: vi.fn<Navigator["reveal"]>(),
    diff: vi.fn<Navigator["diff"]>(),
    changed: new Set(["src/app.ts"]),
  };
  f.store.setNavigator("p", navigator);
  await expect.element(reveal).not.toHaveAttribute("aria-disabled");
  await reveal.click();
  expect(navigator.reveal).toHaveBeenCalledWith("src/app.ts");
  await page.getByRole("button", { name: "View diff" }).click();
  expect(navigator.diff).toHaveBeenCalledWith("src/app.ts");
  await expect.element(textbox("src/app.ts")).toBeVisible();
});

it("while a file covers the work area, focus meant for the terminal goes to the file", async () => {
  const f = await fixture();
  await render(<Mounted f={f} />);
  f.store.open(f.request("notes.txt"));
  await expect.element(textbox("notes.txt")).toHaveFocus();
  page.getByRole("button", { name: "After the editor" }).element().focus();
  f.shell.focusActivePane();
  await expect.element(textbox("notes.txt")).toHaveFocus();
});

/**
 * Every string React holds for the tree in `container`: hook states and
 * props, followed into objects, arrays, maps and sets. DOM nodes and
 * functions are not followed. O(values held).
 */
function reactValues(container: HTMLElement): string[] {
  // From any rendered element up to the root, then down through the whole tree.
  const element = container.querySelector("section");
  const key = element && Object.keys(element).find((k) => k.startsWith("__reactFiber$"));
  let top: unknown = key ? Reflect.get(element, key) : undefined;
  for (let up: unknown = top; typeof up === "object" && up !== null; up = Reflect.get(up, "return"))
    top = up;
  const strings: string[] = [];
  const seen = new Set<unknown>();
  const visit = (value: unknown, depth: number) => {
    if (typeof value === "string") {
      strings.push(value);
      return;
    }
    if (typeof value !== "object" || value === null || seen.has(value) || depth > 8) return;
    if (value instanceof Node) return;
    seen.add(value);
    const items =
      value instanceof Map
        ? [...value.entries()].flat()
        : value instanceof Set || Array.isArray(value)
          ? [...value]
          : Object.values(value);
    for (const item of items) visit(item, depth + 1);
  };
  const fibers: unknown[] = [top];
  for (let fiber = fibers.pop(); fiber; fiber = fibers.pop()) {
    if (typeof fiber !== "object" || fiber === null) continue;
    visit(Reflect.get(fiber, "memoizedProps"), 0);
    for (
      let hook: unknown = Reflect.get(fiber, "memoizedState");
      typeof hook === "object" && hook !== null;
      hook = Reflect.get(hook, "next")
    ) {
      visit(Reflect.get(hook, "memoizedState"), 0);
      if (!("next" in hook)) break;
    }
    for (const next of [Reflect.get(fiber, "child"), Reflect.get(fiber, "sibling")])
      if (next) fibers.push(next);
  }
  return strings;
}
