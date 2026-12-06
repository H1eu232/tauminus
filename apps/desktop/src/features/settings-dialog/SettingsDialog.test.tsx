// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { afterEach, describe, expect, it, vi } from "vitest";
import { userEvent } from "vitest/browser";
import { render } from "vitest-browser-react";

import "@/design/tokens.css";
import "@/design/primitives.css";
import { settingFromSpec } from "@/ipc/index.ts";
import { fakeSettings } from "@/ipc/fake-settings.ts";

import { SettingsController, SettingsMount } from "./controller.tsx";
import { SettingsDialog } from "./SettingsDialog.tsx";

const HOSTS = [
  { id: "h1", name: "dev-box" },
  { id: "h2", name: "db-1" },
];

afterEach(() => {
  const root = document.documentElement;
  root.classList.remove("light", "dark");
  for (const a of ["data-ui-size", "data-density", "data-motion"]) root.removeAttribute(a);
  root.style.removeProperty("--tm-font-ui");
  root.style.removeProperty("--font-sans");
});

function openApp() {
  return render(<SettingsDialog client={fakeSettings()} hosts={HOSTS} onClose={() => undefined} />);
}

function openHostable(client = fakeSettings()) {
  return render(<SettingsDialog client={client} hosts={HOSTS} onClose={() => undefined} />);
}

async function value(client: ReturnType<typeof fakeSettings>, id: string, host?: string) {
  const view = (await client.list(host)).find((v) => v.id === id);
  return view ? settingFromSpec(view.value) : undefined;
}

/** The button of a row, found by the row's label and the start of the button's text. */
function rowButton(label: string, text: string): HTMLElement {
  const row = [...document.querySelectorAll(".tm-set-row")].find(
    (r) => r.querySelector(".tm-set-label")?.textContent === label,
  );
  const button = [...(row?.querySelectorAll("button") ?? [])].find((b) =>
    b.textContent?.startsWith(text),
  );
  if (!button) throw new Error(`no ${text} button on ${label}`);
  return button;
}

function dialogs(): number {
  return document.querySelectorAll('[role="dialog"]').length;
}

describe("SettingsDialog structure", () => {
  it("saves literal agent arguments for just the selected host after a valid edit", async () => {
    const client = fakeSettings();
    const screen = await render(
      <SettingsDialog
        client={client}
        hosts={HOSTS}
        host="h1"
        group="agents"
        onClose={() => undefined}
      />,
    );
    const label = "Codex launch arguments";
    const field = screen.getByRole("textbox", { name: label });
    await expect.element(field).toBeDisabled();
    await userEvent.click(rowButton(label, "Override"));
    await expect.element(field).toBeEnabled();
    await field.fill("[1]");
    await expect.element(field).toHaveAttribute("aria-invalid", "true");
    expect(await value(client, "agents.codexArgs", "h1")).toBe("");
    const args = '["--model","my model",""]';
    await field.fill(args);
    await screen.getByRole("button", { name: "Apply", exact: true }).click();
    await expect.poll(() => value(client, "agents.codexArgs", "h1")).toBe(args);
    expect(await value(client, "agents.codexArgs", "h2")).toBe("");
    expect(await value(client, "agents.codexArgs")).toBe("");
  });

  it("lists the twelve groups in the fixed order and names the milestone of an empty one", async () => {
    const screen = await render(
      <SettingsDialog client={fakeSettings()} hosts={HOSTS} onClose={() => undefined} />,
    );
    const names = [...document.querySelectorAll('nav[aria-label="Settings groups"] button')].map(
      (b) => b.textContent,
    );
    expect(names).toEqual([
      "Appearance",
      "Workspace & navigation",
      "Terminal",
      "Connections & hosts",
      "Agents & sessions",
      "Files & transfers",
      "Notifications",
      "Keyboard shortcuts",
      "Security, vault & sync",
      "History & recordings",
      "Updates & dependencies",
      "About & diagnostics",
    ]);
    await expect
      .element(screen.getByRole("button", { name: "Appearance" }))
      .toHaveAttribute("aria-current", "page");
    await screen.getByRole("button", { name: "Notifications" }).click();
    await expect
      .element(
        screen.getByText(
          "Notifications settings arrive with milestone M5 Agents and the Agents list.",
        ),
      )
      .toBeVisible();
    await expect.element(screen.getByText("Language")).not.toBeInTheDocument();
  });

  it("shows where each value comes from, whether it syncs, and when it applies", async () => {
    const screen = await render(
      <SettingsDialog client={fakeSettings()} hosts={HOSTS} onClose={() => undefined} />,
    );
    const theme = screen.getByText("Theme").element().closest(".tm-set-row");
    expect(theme?.textContent).toContain("Default");
    expect(theme?.textContent).toContain("Synced");
    expect(theme?.textContent).toContain("Applies now");
    const font = screen.getByText("Interface font").element().closest(".tm-set-row");
    expect(font?.textContent).toContain("This device only");
    await screen.getByRole("button", { name: "Workspace & navigation" }).click();
    const launch = screen.getByText("On launch").element().closest(".tm-set-row");
    expect(launch?.textContent).toContain("Applies after restarting Tauminus");
  });

  it("opens on the group and host it was asked for", async () => {
    const screen = await render(
      <SettingsDialog
        client={fakeSettings()}
        hosts={HOSTS}
        group="terminal"
        host="h1"
        onClose={() => undefined}
      />,
    );
    await expect.element(screen.getByRole("heading", { name: "Terminal" })).toBeVisible();
    await expect
      .element(screen.getByText("Host scope for dev-box.", { exact: false }))
      .toBeVisible();
  });
});

describe("one instance", () => {
  it("opens from every entry point into a single dialog", async () => {
    const controller = new SettingsController();
    await render(<SettingsMount controller={controller} client={fakeSettings()} hosts={HOSTS} />);
    expect(dialogs()).toBe(0);
    controller.open();
    controller.open({ group: "workspace" });
    controller.open({ host: "h1" });
    await expect.poll(dialogs).toBe(1);
    controller.close();
    await expect.poll(dialogs).toBe(0);
    controller.open();
    controller.open();
    await expect.poll(dialogs).toBe(1);
  });

  it("moves an open dialog to the group it is asked for", async () => {
    const controller = new SettingsController();
    const screen = await render(
      <SettingsMount controller={controller} client={fakeSettings()} hosts={HOSTS} />,
    );
    controller.open();
    await expect.element(screen.getByRole("heading", { name: "Appearance" })).toBeVisible();
    controller.open({ group: "workspace" });
    await expect
      .element(screen.getByRole("heading", { name: "Workspace & navigation" }))
      .toBeVisible();
    expect(dialogs()).toBe(1);
  });
});

describe("search", () => {
  it("matches the label, the description, a keyword and the group name", async () => {
    const screen = await openApp();
    const search = screen.getByRole("searchbox", { name: "Search all settings" });
    await search.fill("Density");
    await expect
      .element(screen.getByText("Row and control height", { exact: false }))
      .toBeVisible();
    await search.fill("scales interface text");
    await expect.element(screen.getByText("Interface text size")).toBeVisible();
    await search.fill("typeface");
    await expect.element(screen.getByText("Interface font")).toBeVisible();
    await search.fill("workspace");
    await expect.element(screen.getByText("Minimize button")).toBeVisible();
    await expect.element(screen.getByText("Theme")).not.toBeInTheDocument();
    await expect.element(screen.getByText(/\d+ settings match/)).toBeInTheDocument();
  });

  it("suggests terms when nothing matches", async () => {
    const screen = await openApp();
    await screen.getByRole("searchbox", { name: "Search all settings" }).fill("zzzz");
    await expect
      .element(
        screen.getByText("No setting matches “zzzz”. Try “font”, “theme”, “density”, “launch”."),
      )
      .toBeVisible();
  });

  it("goes to a group from its heading in the results and clears the search", async () => {
    const screen = await openApp();
    const search = screen.getByRole("searchbox", { name: "Search all settings" });
    await search.fill("rail");
    await screen.getByRole("button", { name: "Workspace & navigation" }).nth(1).click();
    await expect.element(search).toHaveValue("");
    await expect
      .element(screen.getByRole("heading", { name: "Workspace & navigation" }))
      .toBeVisible();
  });
});

describe("when a change takes effect", () => {
  it("applies an instant setting at once and writes it to the store", async () => {
    const client = fakeSettings();
    const screen = await render(
      <SettingsDialog client={client} hosts={HOSTS} onClose={() => undefined} />,
    );
    await screen.getByRole("button", { name: "Theme" }).click();
    await screen.getByRole("option", { name: "Dark" }).click();
    await expect.poll(() => value(client, "appearance.theme")).toBe("dark");
    expect(document.documentElement.classList.contains("dark")).toBe(true);
    expect(document.body.textContent).not.toContain("not applied");
  });

  it("offers two startup choices only, Restore last workspace first", async () => {
    const screen = await render(
      <SettingsDialog client={fakeSettings()} hosts={HOSTS} onClose={() => undefined} />,
    );
    await screen.getByRole("button", { name: "Workspace & navigation" }).click();
    await screen.getByRole("button", { name: "On launch" }).click();
    const options = screen.getByRole("option");
    await expect.element(options.first()).toBeVisible();
    expect(options.elements().map((o) => o.textContent?.trim())).toEqual([
      "Restore last workspace",
      "New local terminal",
    ]);
  });

  it("holds an Apply setting, shows Not applied yet and the count, then writes it on Apply", async () => {
    const client = fakeSettings();
    const screen = await render(
      <SettingsDialog client={client} hosts={HOSTS} onClose={() => undefined} />,
    );
    await screen.getByRole("button", { name: "Workspace & navigation" }).click();
    await screen.getByRole("button", { name: "On launch" }).click();
    await screen.getByRole("option", { name: "New local terminal" }).click();
    await expect.element(screen.getByText("Not applied yet")).toBeVisible();
    await expect
      .element(screen.getByText("1 change not applied. Applies after restarting Tauminus"))
      .toBeVisible();
    expect(await value(client, "workspace.onLaunch")).toBe("restore");
    await screen.getByRole("button", { name: "Apply" }).click();
    await expect.poll(() => value(client, "workspace.onLaunch")).toBe("terminal");
    await expect
      .element(screen.getByText("Applied 1 setting. Takes effect after you restart Tauminus."))
      .toBeVisible();
    await expect.element(screen.getByText("Not applied yet")).not.toBeInTheDocument();
  });

  it("Discard drops pending changes", async () => {
    const client = fakeSettings();
    const screen = await render(
      <SettingsDialog client={client} hosts={HOSTS} onClose={() => undefined} />,
    );
    await screen.getByRole("button", { name: "Workspace & navigation" }).click();
    await screen.getByRole("button", { name: "On launch" }).click();
    await screen.getByRole("option", { name: "New local terminal" }).click();
    await screen.getByRole("button", { name: "Discard" }).click();
    await expect.element(screen.getByText("Not applied yet")).not.toBeInTheDocument();
    expect(await value(client, "workspace.onLaunch")).toBe("restore");
  });

  it("asks to keep or drop pending changes when it is closed", async () => {
    let closed = 0;
    const screen = await render(
      <SettingsDialog client={fakeSettings()} hosts={HOSTS} onClose={() => (closed += 1)} />,
    );
    // Nothing pending: Close leaves at once.
    await screen.getByRole("button", { name: "Workspace & navigation" }).click();
    await screen.getByRole("button", { name: "On launch" }).click();
    await screen.getByRole("option", { name: "New local terminal" }).click();
    await screen.getByRole("button", { name: "Close" }).click();
    await expect.element(screen.getByText("Discard unsaved input?")).toBeVisible();
    expect(closed).toBe(0);
    await screen.getByRole("button", { name: "Keep editing" }).click();
    await expect.element(screen.getByText("Not applied yet")).toBeVisible();
    await screen.getByRole("button", { name: "Close" }).click();
    await screen.getByRole("button", { name: "Discard", exact: true }).last().click();
    expect(closed).toBe(1);
  });

  it("rolls an instant change back and says why when the store refuses it", async () => {
    const client = fakeSettings();
    const failing = {
      ...client,
      set: () => Promise.reject(new Error("the file is read only")),
    };
    const screen = await render(
      <SettingsDialog client={failing} hosts={HOSTS} onClose={() => undefined} />,
    );
    await screen.getByRole("button", { name: "Theme" }).click();
    await screen.getByRole("option", { name: "Dark" }).click();
    await expect.element(screen.getByText("Not saved. the file is read only")).toBeVisible();
    expect(document.documentElement.classList.contains("dark")).toBe(false);
  });

  it("shows an unavailable choice with its reason and does not pick it", async () => {
    const client = fakeSettings();
    await client.set("workspace.closeButton", "quit");
    const screen = await render(
      <SettingsDialog
        client={client}
        hosts={HOSTS}
        group="workspace"
        trayAvailable={false}
        onClose={() => undefined}
      />,
    );
    await screen.getByRole("button", { name: "Close button" }).click();
    const tray = screen.getByRole("option", { name: /Close to tray/ });
    await expect.element(tray).toHaveAttribute("aria-disabled", "true");
    expect(tray.element().textContent).toContain("No system tray is available on this desktop");
    const el = tray.element();
    if (!(el instanceof HTMLElement)) throw new Error("expected an HTMLElement");
    el.click();
    expect(await value(client, "workspace.closeButton")).toBe("quit");
  });
});

describe("scope", () => {
  it("lists only host-scopable settings in Host scope and offers Switch to App for an app-wide group", async () => {
    const screen = await openHostable();
    await screen.getByRole("button", { name: "Settings scope" }).click();
    await screen.getByRole("option", { name: "Host: dev-box" }).click();
    await expect
      .element(
        screen.getByText("Appearance settings are app-wide. Switch to App scope to change them."),
      )
      .toBeVisible();
    await expect.element(screen.getByText("Interface font")).not.toBeInTheDocument();
    await screen.getByRole("button", { name: "Terminal" }).click();
    await expect.element(screen.getByText("Scrollback lines")).toBeVisible();
    await screen.getByRole("button", { name: "Appearance" }).click();
    await screen.getByRole("button", { name: "Switch to App" }).click();
    await expect.element(screen.getByText("Interface font")).toBeVisible();
  });

  it("overrides for a host without touching the App value, and Use app value brings it back", async () => {
    const client = fakeSettings();
    const screen = await openHostable(client);
    await client.set("terminal.scrollback", 20000);
    await screen.getByRole("button", { name: "Settings scope" }).click();
    await screen.getByRole("option", { name: "Host: dev-box" }).click();
    await screen.getByRole("button", { name: "Terminal" }).click();
    const row = () => screen.getByText("Scrollback lines").element().closest(".tm-set-row");
    expect(row()?.textContent).toContain("Inherited from App");
    rowButton("Scrollback lines", "Override for dev-box").click();
    await expect.element(screen.getByText("Overridden for dev-box")).toBeVisible();
    expect(await value(client, "terminal.scrollback", "h1")).toBe(20000);
    const input = row()?.querySelector("input");
    expect(input).not.toBeNull();
    await screen.getByRole("textbox", { name: "Scrollback lines" }).fill("30000");
    await expect.element(screen.getByText("Not applied yet")).toBeVisible();
    await screen.getByRole("button", { name: "Apply" }).click();
    await expect.poll(() => value(client, "terminal.scrollback", "h1")).toBe(30000);
    expect(await value(client, "terminal.scrollback")).toBe(20000);
    rowButton("Scrollback lines", "Use app value").click();
    await expect.poll(() => value(client, "terminal.scrollback", "h1")).toBe(20000);
    await expect.poll(() => row()?.textContent).toContain("Inherited from App");
  });

  it("disables an inherited control with its reason, and checks a number's range", async () => {
    const screen = await openHostable();
    await screen.getByRole("button", { name: "Settings scope" }).click();
    await screen.getByRole("option", { name: "Host: dev-box" }).click();
    await screen.getByRole("button", { name: "Terminal" }).click();
    await expect.element(screen.getByRole("textbox", { name: "Scrollback lines" })).toBeDisabled();
    rowButton("Scrollback lines", "Override for dev-box").click();
    await screen.getByRole("textbox", { name: "Scrollback lines" }).fill("5");
    await expect
      .element(screen.getByText("Enter a whole number from 1000 to 100000."))
      .toBeVisible();
    await expect.element(screen.getByText("Not applied yet")).not.toBeInTheDocument();
  });

  it("search in Host scope hides app-wide matches and says so", async () => {
    const screen = await openHostable();
    await screen.getByRole("button", { name: "Settings scope" }).click();
    await screen.getByRole("option", { name: "Host: dev-box" }).click();
    await screen.getByRole("searchbox", { name: "Search all settings" }).fill("font");
    await expect
      .element(screen.getByText("6 matches are app-wide and hidden in Host scope."))
      .toBeVisible();
  });
});

describe("reset", () => {
  it("asks in place, resets the group in App scope and keeps other groups", async () => {
    const client = fakeSettings();
    await client.set("appearance.theme", "dark");
    await client.set("workspace.railLabels", false);
    const screen = await render(
      <SettingsDialog client={client} hosts={HOSTS} onClose={() => undefined} />,
    );
    await expect.element(screen.getByRole("button", { name: "Reset group" })).toBeVisible();
    await screen.getByRole("button", { name: "Reset group" }).click();
    await expect.element(screen.getByText("Reset Appearance to defaults?")).toBeVisible();
    await screen.getByRole("button", { name: "Cancel" }).click();
    expect(await value(client, "appearance.theme")).toBe("dark");
    await screen.getByRole("button", { name: "Reset group" }).click();
    await screen.getByRole("button", { name: "Reset", exact: true }).click();
    await expect.poll(() => value(client, "appearance.theme")).toBe("system");
    expect(await value(client, "workspace.railLabels")).toBe(false);
    await expect
      .element(screen.getByText("Appearance reset to defaults. Host overrides kept."))
      .toBeVisible();
  });

  it("disables Reset with its reason when nothing changed", async () => {
    const screen = await render(
      <SettingsDialog client={fakeSettings()} hosts={HOSTS} onClose={() => undefined} />,
    );
    await expect
      .element(screen.getByRole("button", { name: "Reset group" }))
      .toHaveAttribute("aria-disabled", "true");
  });
});

describe("keyboard and screen reader", () => {
  it("names the dialog, the scope, the search and the groups, and focuses the search", async () => {
    const screen = await render(
      <SettingsDialog client={fakeSettings()} hosts={HOSTS} onClose={() => undefined} />,
    );
    await expect.element(screen.getByRole("dialog", { name: "Settings" })).toBeVisible();
    await expect.element(screen.getByRole("navigation", { name: "Settings groups" })).toBeVisible();
    await expect.element(screen.getByRole("button", { name: "Settings scope" })).toBeVisible();
    await expect
      .element(screen.getByRole("searchbox", { name: "Search all settings" }))
      .toHaveFocus();
  });

  it("reaches a row's control through its label and toggles a switch by keyboard", async () => {
    const client = fakeSettings();
    const screen = await render(
      <SettingsDialog client={client} hosts={HOSTS} group="workspace" onClose={() => undefined} />,
    );
    const rail = screen.getByRole("switch", { name: "Names under rail icons" });
    await expect.element(rail).toHaveAttribute("aria-checked", "true");
    const el = rail.element();
    if (!(el instanceof HTMLElement)) throw new Error("expected an HTMLElement");
    el.focus();
    await userEvent.keyboard(" ");
    await expect.poll(() => value(client, "workspace.railLabels")).toBe(false);
    await expect.element(rail).toHaveAttribute("aria-checked", "false");
  });

  it("closes on Escape when nothing is pending", async () => {
    let closed = 0;
    await render(
      <SettingsDialog client={fakeSettings()} hosts={HOSTS} onClose={() => (closed += 1)} />,
    );
    await userEvent.keyboard("{Escape}");
    expect(closed).toBe(1);
  });
});

it("reads the host agent inventory and rescans only when requested", async () => {
  const inventory = {
    probes: [],
    defaultShell: null,
    tmuxControl: { enabled: false, needsUpdate: false, reason: "none" },
    herdrBackgroundSessions: { enabled: false, needsUpdate: false, reason: "none" },
  };
  const preflight = {
    get: vi.fn(async () => inventory),
    run: vi.fn(async () => inventory),
    setDefaultShell: vi.fn(async () => inventory),
  };
  const screen = await render(
    <SettingsDialog
      client={fakeSettings()}
      hosts={HOSTS}
      group="agents"
      host="h1"
      onClose={() => {}}
      preflight={preflight}
    />,
  );
  await expect
    .element(screen.getByText("Tauminus starts an agent only from New tab."))
    .toBeVisible();
  await expect.element(screen.getByText("Agent CLIs have not been checked yet.")).toBeVisible();
  expect(preflight.get).toHaveBeenCalledWith("h1");
  expect(preflight.run).not.toHaveBeenCalled();
  await screen.getByRole("button", { name: "Rescan" }).click();
  expect(preflight.run).toHaveBeenCalledExactlyOnceWith("h1");
});
