// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { describe, expect, it } from "vitest";
import { userEvent } from "vitest/browser";
import { render } from "vitest-browser-react";

import "@/design/tokens.css";
import "@/design/primitives.css";
import { ACTIONS, type Action, TERMINAL_SHORTCUTS } from "@/features/keymap/keymap.ts";
import { type SettingsClient, settingFromSpec } from "@/ipc/index.ts";
import { fakeSettings } from "@/ipc/fake-settings.ts";

import { SettingsDialog } from "./SettingsDialog.tsx";
import type { ShortcutsSetup } from "./ShortcutsPage.tsx";

const LABELS: Partial<Record<Action, string>> = {
  "tab.new": "New local terminal",
  "tab.close": "Close tab",
  "tab.next": "Next tab",
  "vault.open": "Open the vault",
  "vault.lock": "Lock the vault",
  "terminal.clear": "Clear scrollback",
};

const SETUP: ShortcutsSetup = {
  platform: "other",
  labelOf: (action) => LABELS[action] ?? action,
};

const HOSTS = [{ id: "h1", name: "dev-box" }];

async function open(client: SettingsClient = fakeSettings(), host?: string) {
  const screen = await render(
    <SettingsDialog
      client={client}
      hosts={HOSTS}
      group="shortcuts"
      host={host}
      shortcuts={SETUP}
      onClose={() => undefined}
    />,
  );
  return screen;
}

/** The key button of a row. */
const keyOf = (screen: Awaited<ReturnType<typeof open>>, label: string) =>
  screen.getByRole("button", {
    name: new RegExp(`^(Edit shortcut|Recording a shortcut) for ${label}\\b`),
  });

/** The saved text of `input.keymap`, parsed. */
async function saved(client: SettingsClient): Promise<unknown> {
  const view = (await client.list()).find((v) => v.id === "input.keymap");
  if (!view || view.source === "default") return undefined;
  const value = settingFromSpec(view.value);
  return typeof value === "string" ? JSON.parse(value) : value;
}

async function record(screen: Awaited<ReturnType<typeof open>>, label: string, keys: string) {
  await keyOf(screen, label).click();
  await expect.element(keyOf(screen, label)).toHaveAccessibleName(/^Recording/);
  await userEvent.keyboard(keys);
}

/**
 * A client where another writer saves the keymap after the editor's read
 * and before its write, `times` times. Any write of the keymap counts, so
 * a writer that does not compare loses the other save.
 */
function racing(competing: (n: number) => string, times = 1) {
  const real = fakeSettings();
  let raced = 0;
  const before = async (id: string) => {
    if (id === "input.keymap" && raced < times) {
      raced += 1;
      await real.set("input.keymap", competing(raced));
    }
  };
  const client: SettingsClient = {
    ...real,
    set: async (id, value) => {
      await before(id);
      return real.set(id, value);
    },
    reset: async (id) => {
      await before(id);
      return real.reset(id);
    },
    setIf: async (id, expected, value) => {
      await before(id);
      return real.setIf(id, expected, value);
    },
  };
  return { client, real };
}

describe("the Keyboard shortcuts group", () => {
  it("lists every app action once and the terminal's keys as rows that cannot change", async () => {
    const screen = await open();
    await expect.element(screen.getByRole("heading", { name: "Keyboard shortcuts" })).toBeVisible();
    const edits = screen.getByRole("button", { name: /^Edit shortcut for / }).elements();
    expect(edits).toHaveLength(ACTIONS.length);
    const terminal = Object.values(TERMINAL_SHORTCUTS).map((name) => {
      const row = screen.getByText(name, { exact: true }).element().closest("li");
      return {
        name,
        tag: row?.textContent?.includes("Terminal"),
        button: row?.querySelector("button") ?? null,
      };
    });
    expect(terminal).toEqual(
      Object.values(TERMINAL_SHORTCUTS).map((name) => ({ name, tag: true, button: null })),
    );
  });

  it("shows an unassigned action as Unassigned", async () => {
    const screen = await open();
    await expect.element(keyOf(screen, "Lock the vault")).toHaveAccessibleName(/now Unassigned$/);
    await expect.element(keyOf(screen, "Lock the vault")).toHaveTextContent("Unassigned");
  });

  it("records a chord and saves it for this platform", async () => {
    const client = fakeSettings();
    const screen = await open(client);
    await record(screen, "Open the vault", "{Control>}{Alt>}v{/Alt}{/Control}");
    await expect.element(keyOf(screen, "Open the vault")).toHaveTextContent("Ctrl+Alt+V");
    await expect.poll(() => saved(client)).toEqual({ other: { "vault.open": ["ctrl+alt+v"] } });
    await expect.element(screen.getByText("Ctrl+Alt+V now runs Open the vault.")).toBeVisible();
    // The nav counts the changed action.
    await expect.element(screen.getByLabelText("1 changed")).toBeVisible();
  });

  it("names the other command on a clash and leaves both alone on Cancel", async () => {
    const client = fakeSettings();
    const screen = await open(client);
    await record(screen, "Open the vault", "{Control>}{Shift>}t{/Shift}{/Control}");
    const alert = screen.getByRole("alert");
    await expect
      .element(alert)
      .toHaveTextContent("Ctrl+Shift+T is already used by New local terminal.");
    await expect.element(screen.getByRole("button", { name: "Cancel" })).toHaveFocus();
    await screen.getByRole("button", { name: "Cancel" }).click();
    await expect.element(screen.getByRole("alert")).not.toBeInTheDocument();
    await expect.element(keyOf(screen, "Open the vault")).toHaveFocus();
    expect(await saved(client)).toBeUndefined();
    await expect.element(keyOf(screen, "New local terminal")).toHaveTextContent("Ctrl+Shift+T");
  });

  it("moves the chord on Use here and unassigns the other command", async () => {
    const client = fakeSettings();
    const screen = await open(client);
    await record(screen, "Open the vault", "{Control>}{Shift>}t{/Shift}{/Control}");
    await screen.getByRole("button", { name: "Use here, unassign other" }).click();
    await expect
      .poll(() => saved(client))
      .toEqual({ other: { "vault.open": ["ctrl+shift+t"], "tab.new": [] } });
    await expect.element(keyOf(screen, "New local terminal")).toHaveTextContent("Unassigned");
    await expect.element(keyOf(screen, "Open the vault")).toHaveTextContent("Ctrl+Shift+T");
    await expect
      .element(
        screen.getByText("Ctrl+Shift+T now runs Open the vault. New local terminal is unassigned."),
      )
      .toBeVisible();
  });

  it("says which key no longer runs the action, and what the other command keeps", async () => {
    const client = fakeSettings();
    const screen = await open(client);
    await record(screen, "New local terminal", "{Control>}{Alt>}n{/Alt}{/Control}");
    await expect
      .element(
        screen.getByText("Ctrl+Alt+N now runs New local terminal. Ctrl+Shift+T no longer does."),
      )
      .toBeVisible();
    await record(screen, "Open the vault", "{Control>}{Tab}{/Control}");
    await screen.getByRole("button", { name: "Use here, unassign other" }).click();
    await expect
      .element(screen.getByText("Ctrl+Tab now runs Open the vault. Next tab keeps Ctrl+PgDn."))
      .toBeVisible();
    await expect
      .poll(() => saved(client))
      .toEqual({
        other: {
          "tab.new": ["ctrl+alt+n"],
          "vault.open": ["ctrl+tab"],
          "tab.next": ["ctrl+pagedown"],
        },
      });
  });

  it("closes the clash prompt on Escape and leaves Settings open", async () => {
    const client = fakeSettings();
    let closed = 0;
    const screen = await render(
      <SettingsDialog
        client={client}
        hosts={HOSTS}
        group="shortcuts"
        shortcuts={SETUP}
        onClose={() => {
          closed += 1;
        }}
      />,
    );
    await record(screen, "Open the vault", "{Control>}{Shift>}t{/Shift}{/Control}");
    await expect.element(screen.getByRole("button", { name: "Cancel" })).toHaveFocus();
    await userEvent.keyboard("{Escape}");
    await expect.element(screen.getByRole("alert")).not.toBeInTheDocument();
    await expect.element(keyOf(screen, "Open the vault")).toHaveFocus();
    expect(closed).toBe(0);
    expect(await saved(client)).toBeUndefined();
    // Escape on the other button cancels too.
    await record(screen, "Open the vault", "{Control>}{Shift>}t{/Shift}{/Control}");
    screen.getByRole("button", { name: "Use here, unassign other" }).element().focus();
    await userEvent.keyboard("{Escape}");
    await expect.element(screen.getByRole("alert")).not.toBeInTheDocument();
    expect(closed).toBe(0);
    expect(await saved(client)).toBeUndefined();
  });

  it("refuses Use here when the key went to a command the prompt did not name", async () => {
    const client = fakeSettings();
    const screen = await open(client);
    await record(screen, "Open the vault", "{Control>}{Shift>}t{/Shift}{/Control}");
    await expect
      .element(screen.getByRole("alert"))
      .toHaveTextContent("Ctrl+Shift+T is already used by New local terminal.");
    const meanwhile = JSON.stringify({ other: { "tab.new": [], "tab.close": ["ctrl+shift+t"] } });
    await client.set("input.keymap", meanwhile);
    await screen.getByRole("button", { name: "Use here, unassign other" }).click();
    await expect
      .element(screen.getByText("Not saved. Ctrl+Shift+T is now used by Close tab."))
      .toBeVisible();
    expect(await saved(client)).toEqual(JSON.parse(meanwhile));
  });

  it("refuses a clash with the same owner on a key the prompt did not show", async () => {
    const client = fakeSettings();
    // Ctrl+Tab went from Next tab to Open the vault; Next tab keeps Ctrl+PgDn.
    await client.set(
      "input.keymap",
      JSON.stringify({ other: { "tab.next": ["ctrl+pagedown"], "vault.open": ["ctrl+tab"] } }),
    );
    const screen = await open(client);
    await screen.getByRole("button", { name: /^Reset Next tab to / }).click();
    const alert = screen.getByRole("alert");
    await expect.element(alert).toHaveTextContent("Ctrl+Tab is already used by Open the vault.");
    await expect.element(alert).not.toHaveTextContent("Ctrl+PgDn");
    // Another save moves Open the vault to Ctrl+PgDn before the reset commits.
    const meanwhile = JSON.stringify({
      other: { "tab.next": [], "vault.open": ["ctrl+pagedown"] },
    });
    await client.set("input.keymap", meanwhile);
    await screen.getByRole("button", { name: "Use here, unassign other" }).click();
    await expect
      .element(screen.getByText("Not saved. Ctrl+PgDn is now used by Open the vault."))
      .toBeVisible();
    expect(await saved(client)).toEqual(JSON.parse(meanwhile));
  });

  it("does not undo a change saved meanwhile when it saves its own", async () => {
    const client = fakeSettings();
    const screen = await open(client);
    // Another window saved a binding after this one read the list.
    await client.set("input.keymap", JSON.stringify({ other: { "tab.close": ["ctrl+alt+w"] } }));
    await record(screen, "Open the vault", "{Control>}{Alt>}v{/Alt}{/Control}");
    await expect
      .poll(() => saved(client))
      .toEqual({
        other: { "tab.close": ["ctrl+alt+w"], "vault.open": ["ctrl+alt+v"] },
      });
  });

  it("refuses a clash it did not show when the store changed meanwhile", async () => {
    const client = fakeSettings();
    const screen = await open(client);
    await client.set("input.keymap", JSON.stringify({ other: { "tab.close": ["ctrl+alt+v"] } }));
    await record(screen, "Open the vault", "{Control>}{Alt>}v{/Alt}{/Control}");
    await expect
      .element(screen.getByText("Not saved. Ctrl+Alt+V is now used by Close tab."))
      .toBeVisible();
    expect(await saved(client)).toEqual({ other: { "tab.close": ["ctrl+alt+v"] } });
  });

  it("plans again when another save lands between its read and its write", async () => {
    const { client, real } = racing(() =>
      JSON.stringify({ other: { "tab.close": ["ctrl+alt+w"] } }),
    );
    const screen = await open(client);
    await record(screen, "Open the vault", "{Control>}{Alt>}v{/Alt}{/Control}");
    await expect
      .poll(() => saved(real))
      .toEqual({ other: { "tab.close": ["ctrl+alt+w"], "vault.open": ["ctrl+alt+v"] } });
    await expect.element(screen.getByText("Ctrl+Alt+V now runs Open the vault.")).toBeVisible();
  });

  it("refuses when the save that landed first took the same key", async () => {
    const competing = JSON.stringify({ other: { "tab.close": ["ctrl+alt+v"] } });
    const { client, real } = racing(() => competing);
    const screen = await open(client);
    await record(screen, "Open the vault", "{Control>}{Alt>}v{/Alt}{/Control}");
    await expect
      .element(screen.getByText("Not saved. Ctrl+Alt+V is now used by Close tab."))
      .toBeVisible();
    expect(await saved(real)).toEqual(JSON.parse(competing));
  });

  it("reports the conflict when other saves keep landing first", async () => {
    const { client, real } = racing(
      (n) => JSON.stringify({ other: { "tab.close": [`ctrl+alt+${n}`] } }),
      3,
    );
    const screen = await open(client);
    await record(screen, "Open the vault", "{F6}");
    await expect
      .element(
        screen.getByText("Not saved. The shortcuts kept changing while this was saved. Try again."),
      )
      .toBeVisible();
    expect(await saved(real)).toEqual({ other: { "tab.close": ["ctrl+alt+3"] } });
  });

  it("refuses the terminal's own keys and says why", async () => {
    const client = fakeSettings();
    const screen = await open(client);
    await record(screen, "Open the vault", "{Control>}r{/Control}");
    await expect
      .element(
        screen.getByText("Ctrl+R stays with the terminal (Reverse search).", { exact: true }),
      )
      .toBeVisible();
    // Still recording: the next key can be a valid one.
    await expect.element(keyOf(screen, "Open the vault")).toHaveAccessibleName(/^Recording/);
    await userEvent.keyboard("{Escape}");
    expect(await saved(client)).toBeUndefined();
  });

  it("warns before taking a key the shell uses for editing, and after", async () => {
    const client = fakeSettings();
    const screen = await open(client);
    await record(screen, "Open the vault", "{Control>}k{/Control}");
    await expect
      .element(screen.getByRole("alert"))
      .toHaveTextContent(
        "Ctrl+K is a key the shell uses for editing. The terminal will no longer receive it.",
      );
    expect(await saved(client)).toBeUndefined();
    await screen.getByRole("button", { name: "Use for Open the vault" }).click();
    await expect.poll(() => saved(client)).toEqual({ other: { "vault.open": ["ctrl+k"] } });
    await expect.element(screen.getByText("The terminal no longer receives Ctrl+K.")).toBeVisible();
  });

  it("warns before taking Ctrl+Left, a word move in the shell", async () => {
    const client = fakeSettings();
    const screen = await open(client);
    await record(screen, "Open the vault", "{Control>}{ArrowLeft}{/Control}");
    await expect
      .element(screen.getByRole("alert"))
      .toHaveTextContent(
        "Ctrl+← is a key the shell uses for editing. The terminal will no longer receive it.",
      );
    expect(await saved(client)).toBeUndefined();
    await screen.getByRole("button", { name: "Use for Open the vault" }).click();
    await expect.poll(() => saved(client)).toEqual({ other: { "vault.open": ["ctrl+arrowleft"] } });
    await expect.element(screen.getByText("The terminal no longer receives Ctrl+←.")).toBeVisible();
  });

  it("takes only chords with Ctrl, Alt or Super, or a function key on its own", async () => {
    const client = fakeSettings();
    const screen = await open(client);
    await record(screen, "Open the vault", "a");
    const hint = "Use Ctrl or Alt with a key, or a function key on its own.";
    await expect.element(screen.getByText(hint, { exact: true })).toBeVisible();
    await userEvent.keyboard("{Shift>}A{/Shift}");
    await expect.element(screen.getByText(hint, { exact: true })).toBeVisible();
    expect(await saved(client)).toBeUndefined();
    await userEvent.keyboard("{F6}");
    await expect.poll(() => saved(client)).toEqual({ other: { "vault.open": ["f6"] } });
  });

  it("cancels recording on Escape without closing Settings", async () => {
    const client = fakeSettings();
    let closed = 0;
    const screen = await render(
      <SettingsDialog
        client={client}
        hosts={HOSTS}
        group="shortcuts"
        shortcuts={SETUP}
        onClose={() => {
          closed += 1;
        }}
      />,
    );
    await record(screen, "Open the vault", "{Escape}");
    await expect.element(keyOf(screen, "Open the vault")).toHaveAccessibleName(/^Edit shortcut/);
    expect(closed).toBe(0);
    expect(await saved(client)).toBeUndefined();
    await expect.element(screen.getByText("Recording cancelled.")).toBeInTheDocument();
  });

  it("focuses the key button when a click leaves focus elsewhere", async () => {
    const client = fakeSettings();
    let closed = 0;
    const screen = await render(
      <SettingsDialog
        client={client}
        hosts={HOSTS}
        group="shortcuts"
        shortcuts={SETUP}
        onClose={() => {
          closed += 1;
        }}
      />,
    );
    const key = keyOf(screen, "Open the vault");
    // macOS WebKit does not focus a button on a pointer click: focus stays
    // on the control that had it, here the search field.
    key.element().addEventListener("mousedown", (e) => e.preventDefault());
    screen.getByRole("searchbox", { name: "Search shortcuts" }).element().focus();
    await key.click();
    await expect.element(key).toHaveAccessibleName(/^Recording/);
    await expect.element(key).toHaveFocus();
    await userEvent.keyboard("{Escape}");
    await expect.element(key).toHaveAccessibleName(/^Edit shortcut/);
    await expect.element(screen.getByText("Recording cancelled.")).toBeInTheDocument();
    expect(closed).toBe(0);
    // A chord goes to the recorder too.
    screen.getByRole("searchbox", { name: "Search shortcuts" }).element().focus();
    await key.click();
    await expect.element(key).toHaveFocus();
    await userEvent.keyboard("{F6}");
    await expect.poll(() => saved(client)).toEqual({ other: { "vault.open": ["f6"] } });
  });

  it("matches the physical key when an input method hides the letter", async () => {
    const client = fakeSettings();
    const screen = await open(client);
    await keyOf(screen, "Open the vault").click();
    const button = keyOf(screen, "Open the vault").element();
    // Vietnamese Telex reports the key as Process; the code still names it.
    button.dispatchEvent(
      new KeyboardEvent("keydown", {
        key: "Process",
        code: "KeyD",
        ctrlKey: true,
        altKey: true,
        bubbles: true,
        cancelable: true,
      }),
    );
    await expect.poll(() => saved(client)).toEqual({ other: { "vault.open": ["ctrl+alt+d"] } });
  });

  it("resets one row to its default", async () => {
    const client = fakeSettings();
    await client.set(
      "input.keymap",
      JSON.stringify({ other: { "tab.new": ["ctrl+alt+n"], "vault.open": ["f6"] } }),
    );
    const screen = await open(client);
    await expect
      .element(screen.getByRole("button", { name: "Reset Close tab shortcut" }))
      .toHaveAttribute("aria-disabled", "true");
    await screen.getByRole("button", { name: "Reset New local terminal to Ctrl+Shift+T" }).click();
    await expect.poll(() => saved(client)).toEqual({ other: { "vault.open": ["f6"] } });
    await expect.element(keyOf(screen, "New local terminal")).toHaveTextContent("Ctrl+Shift+T");
  });

  it("asks before a reset takes a default back from another command", async () => {
    const client = fakeSettings();
    await client.set(
      "input.keymap",
      JSON.stringify({ other: { "tab.new": [], "vault.open": ["ctrl+shift+t"] } }),
    );
    const screen = await open(client);
    await screen.getByRole("button", { name: "Reset New local terminal to Ctrl+Shift+T" }).click();
    await expect
      .element(screen.getByRole("alert"))
      .toHaveTextContent("Ctrl+Shift+T is already used by Open the vault.");
    await screen.getByRole("button", { name: "Use here, unassign other" }).click();
    // Both are back to their defaults (Open the vault has none), so nothing is left to save.
    await expect.poll(() => saved(client)).toBeUndefined();
    await expect.element(keyOf(screen, "Open the vault")).toHaveTextContent("Unassigned");
    await expect.element(keyOf(screen, "New local terminal")).toHaveTextContent("Ctrl+Shift+T");
  });

  it("resets the group to the defaults and keeps the other platform's keys", async () => {
    const client = fakeSettings();
    await client.set(
      "input.keymap",
      JSON.stringify({ other: { "tab.new": ["ctrl+alt+n"] }, mac: { "tab.new": ["meta+n"] } }),
    );
    const screen = await open(client);
    await screen.getByRole("button", { name: "Reset group" }).click();
    // Escape on the confirm keeps the group and Settings as they were.
    await expect.element(screen.getByRole("button", { name: "Cancel" })).toHaveFocus();
    await userEvent.keyboard("{Escape}");
    await expect
      .element(screen.getByRole("button", { name: "Reset", exact: true }))
      .not.toBeInTheDocument();
    await expect.element(screen.getByRole("button", { name: "Reset group" })).toBeVisible();
    await screen.getByRole("button", { name: "Reset group" }).click();
    await screen.getByRole("button", { name: "Reset", exact: true }).click();
    await expect.poll(() => saved(client)).toEqual({ mac: { "tab.new": ["meta+n"] } });
    await expect.element(keyOf(screen, "New local terminal")).toHaveTextContent("Ctrl+Shift+T");
    await expect
      .element(screen.getByRole("button", { name: "Reset group" }))
      .toHaveAttribute("aria-disabled", "true");
  });

  it("clears the setting when the group reset leaves nothing saved", async () => {
    const client = fakeSettings();
    await client.set("input.keymap", JSON.stringify({ "tab.new": ["ctrl+alt+n"] }));
    const screen = await open(client);
    await screen.getByRole("button", { name: "Reset group" }).click();
    await screen.getByRole("button", { name: "Reset", exact: true }).click();
    await expect.poll(() => saved(client)).toBeUndefined();
  });

  it("moves an old flat entry, normalized, into this platform's section on the next save", async () => {
    const client = fakeSettings();
    await client.set("input.keymap", JSON.stringify({ "tab.new": ["Ctrl+Alt+N"] }));
    const screen = await open(client);
    await expect.element(keyOf(screen, "New local terminal")).toHaveTextContent("Ctrl+Alt+N");
    await record(screen, "Open the vault", "{F6}");
    await expect
      .poll(() => saved(client))
      .toEqual({ other: { "tab.new": ["ctrl+alt+n"], "vault.open": ["f6"] } });
  });

  it("lists saved entries it cannot use", async () => {
    const client = fakeSettings();
    await client.set(
      "input.keymap",
      JSON.stringify({ other: { "tab.new": ["ctrl+alt+bogus"], "no.such": ["f6"] } }),
    );
    const screen = await open(client);
    await expect.element(screen.getByText(/^2 saved entries could not be used\./)).toBeVisible();
    // A saved list with no usable chord leaves the action without one, as the shell reads it.
    await expect.element(keyOf(screen, "New local terminal")).toHaveTextContent("Unassigned");
    await screen.getByRole("button", { name: "Reset group" }).click();
    await screen.getByRole("button", { name: "Reset", exact: true }).click();
    await expect.poll(() => saved(client)).toBeUndefined();
    await expect.element(screen.getByText(/could not be used/)).not.toBeInTheDocument();
  });

  it("resets a row whose saved entry could not be used", async () => {
    const client = fakeSettings();
    // The usable chord is the default, so only the bad entry makes the row worth a reset.
    await client.set(
      "input.keymap",
      JSON.stringify({ other: { "tab.new": ["ctrl+shift+t", "ctrl+alt+bogus"] } }),
    );
    const screen = await open(client);
    await expect.element(keyOf(screen, "New local terminal")).toHaveTextContent("Ctrl+Shift+T");
    await expect
      .element(screen.getByText("One saved entry could not be used. Reset group clears it."))
      .toBeVisible();
    await screen.getByRole("button", { name: "Reset New local terminal to Ctrl+Shift+T" }).click();
    await expect.poll(() => saved(client)).toBeUndefined();
    await expect.element(keyOf(screen, "New local terminal")).toHaveTextContent("Ctrl+Shift+T");
    await expect.element(screen.getByText(/could not be used/)).not.toBeInTheDocument();
  });

  it("says when the store did not take a change", async () => {
    const real = fakeSettings();
    const client: SettingsClient = {
      ...real,
      set: () => Promise.reject(new Error("disk full")),
      setIf: () => Promise.reject(new Error("disk full")),
    };
    const screen = await open(client);
    await record(screen, "Open the vault", "{F6}");
    await expect.element(screen.getByText("Not saved. disk full")).toBeVisible();
    await expect.element(keyOf(screen, "Open the vault")).toHaveTextContent("Unassigned");
  });

  it("filters by name, key and where the key goes", async () => {
    const screen = await open();
    const search = screen.getByRole("searchbox", { name: "Search shortcuts" });
    await search.fill("vault");
    expect(screen.getByRole("button", { name: /^Edit shortcut for / }).elements()).toHaveLength(2);
    await search.fill("ctrl+shift+t");
    await expect.element(keyOf(screen, "New local terminal")).toBeVisible();
    await search.fill("terminal");
    await expect.element(screen.getByText("Reverse search", { exact: true })).toBeVisible();
    await search.fill("zzz");
    await expect.element(screen.getByText("No shortcut matches “zzz”.")).toBeVisible();
  });

  it("points Host scope to App scope, since shortcuts are app-wide", async () => {
    const screen = await open(fakeSettings(), "h1");
    await expect
      .element(
        screen.getByText("Keyboard shortcuts are app-wide. Switch to App scope to change them."),
      )
      .toBeVisible();
    await screen.getByRole("button", { name: "Switch to App" }).click();
    await expect.element(keyOf(screen, "Open the vault")).toBeVisible();
  });
});
