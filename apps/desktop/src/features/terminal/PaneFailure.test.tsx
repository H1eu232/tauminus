// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { describe, expect, it, vi } from "vitest";
import { render } from "vitest-browser-react";

import type { ErrorCode } from "@/ipc/index.ts";

import { PaneFailure } from "./PaneFailure.tsx";

describe("PaneFailure", () => {
  it("names the host key class and offers no way around it", async () => {
    const view = await render(
      <PaneFailure
        target="db"
        code="host_key_changed"
        message="known_hosts:3"
        onRetry={vi.fn<() => void>()}
      />,
    );
    const alert = view.getByRole("alert");
    await expect.element(alert).toHaveAttribute("data-class", "hostKey");
    await expect
      .element(alert.getByText("The host key does not match the one on record."))
      .toBeVisible();
    await expect.element(alert.getByRole("button", { name: "Try again" })).not.toBeInTheDocument();
  });

  it("names the network class and allows a retry", async () => {
    const onRetry = vi.fn<() => void>();
    const view = await render(
      <PaneFailure
        target="nobody.test"
        code="connect_failed"
        message="could not resolve nobody.test"
        onRetry={onRetry}
      />,
    );
    const alert = view.getByRole("alert");
    await expect.element(alert).toHaveAttribute("data-class", "networkOrDns");
    await expect
      .element(
        alert.getByText("The host name did not resolve or the network did not reach the host."),
      )
      .toBeVisible();
    await alert.getByRole("button", { name: "Try again" }).click();
    expect(onRetry).toHaveBeenCalledOnce();
  });

  it("offers a retry when TCP dialing times out before SSH sign-in", async () => {
    const onRetry = vi.fn<() => void>();
    const view = await render(
      <PaneFailure
        target="target.example"
        code="connect_failed"
        errorClass="timeout"
        message="target.example:22 did not answer within 5 s"
        onRetry={onRetry}
      />,
    );
    const alert = view.getByRole("alert");
    await expect.element(alert).toHaveAttribute("data-class", "timeout");
    await expect
      .element(alert.getByRole("heading", { name: "Timed out connecting to target.example" }))
      .toBeVisible();
    await expect
      .element(
        alert.getByText("Check your network connection and the host address, then try again."),
      )
      .toBeVisible();
    await expect
      .element(alert.getByText("target.example:22 did not answer within 5 s"))
      .toBeVisible();
    await alert.getByRole("button", { name: "Try again" }).click();
    expect(onRetry).toHaveBeenCalledOnce();
  });

  it("names a refused jump host and points at the host's jump hosts", async () => {
    const view = await render(
      <PaneFailure
        target="db"
        code="connect_failed"
        errorClass="proxyOrJump"
        message="bastion refused the forward"
        onRetry={vi.fn<() => void>()}
      />,
    );
    const alert = view.getByRole("alert");
    await expect.element(alert).toHaveAttribute("data-class", "proxyOrJump");
    await expect
      .element(alert.getByRole("heading", { name: "Could not reach db through its jump host" }))
      .toBeVisible();
    await expect
      .element(alert.getByText("Check the jump hosts in this host's settings.", { exact: false }))
      .toBeVisible();
  });
});

async function show(code: ErrorCode) {
  const onRetry = vi.fn<() => void>();
  const onNewSession = vi.fn<() => void>();
  const onRescan = vi.fn<() => void>();
  const view = await render(
    <PaneFailure
      target="web"
      code={code}
      message="the host said no"
      onRetry={onRetry}
      onNewSession={onNewSession}
      onRescan={onRescan}
    />,
  );
  return { view, onRetry, onNewSession, onRescan };
}

describe("an old runtime core", () => {
  it("names the runtime update and offers it beside a retry", async () => {
    const onFixRuntime = vi.fn<() => void>();
    const view = await render(
      <PaneFailure
        target="web"
        code="unsupported"
        errorClass="runtimeNeedsUpdate"
        message="tmux 3.1 is too old to start sessions: 3.2 or later is needed"
        onRetry={vi.fn<() => void>()}
        onFixRuntime={onFixRuntime}
      />,
    );
    const alert = view.getByRole("alert");
    await expect.element(alert).toHaveAttribute("data-class", "runtimeNeedsUpdate");
    await expect
      .element(alert.getByRole("heading", { name: "The runtime on web needs an update" }))
      .toBeVisible();
    await alert.getByRole("button", { name: "Update the runtime" }).click();
    expect(onFixRuntime).toHaveBeenCalledOnce();
    await expect.element(alert.getByRole("button", { name: "Try again" })).toBeVisible();
  });
});

describe("a host without tmux", () => {
  it("names the missing tmux, not the platform, and offers to install it", async () => {
    const onFixRuntime = vi.fn<() => void>();
    const view = await render(
      <PaneFailure
        target="web"
        code="runtime_missing"
        message="tmux is not installed, or not on the login shell's PATH"
        onRetry={vi.fn<() => void>()}
        onFixRuntime={onFixRuntime}
      />,
    );
    const alert = view.getByRole("alert");
    await expect
      .element(alert.getByRole("heading", { name: "tmux is not installed on web" }))
      .toBeVisible();
    expect(alert.element().textContent).toContain("Install tmux 3.2 or later on the host");
    expect(alert.element().textContent).not.toContain("platform");
    expect(alert.element().getAttribute("data-class")).toBeNull();
    await alert.getByRole("button", { name: "Install tmux" }).click();
    expect(onFixRuntime).toHaveBeenCalledOnce();
    await expect.element(alert.getByRole("button", { name: "Try again" })).toBeVisible();
  });
});

describe("a tmux that did not start or attach the session", () => {
  it.each([
    [true, "tmux on web did not attach this session", "Try again attaches it, and creates nothing"],
    [
      false,
      "tmux on web did not start this session",
      "Nothing was created; Try again starts it again",
    ],
  ])("says what is on the host, attaching one: %s", async (sessionOnHost, name, advice) => {
    const onRetry = vi.fn<() => void>();
    const view = await render(
      <PaneFailure
        target="web"
        code="runtime_failed"
        message="tmux exited with status 1"
        onRetry={onRetry}
        onFixRuntime={vi.fn<() => void>()}
        sessionOnHost={sessionOnHost}
      />,
    );
    const alert = view.getByRole("alert");
    await expect.element(alert.getByRole("heading", { name })).toBeVisible();
    const text = alert.element().textContent ?? "";
    expect(text).toContain(advice);
    expect(text).toContain("tmux is installed there");
    // Not a missing tmux: nothing to install.
    expect(text).not.toContain("not installed");
    expect(alert.getByRole("button", { name: "Install tmux" }).query()).toBeNull();
    await alert.getByRole("button", { name: "Try again" }).click();
    expect(onRetry).toHaveBeenCalledOnce();
  });
});

describe("what a failed Herdr attach says", () => {
  it.each(["session_gone", "session_changed", "check_failed"] as const)(
    "says the check may have started the core, for %s",
    async (code) => {
      const view = await render(
        <PaneFailure
          target="web"
          code={code}
          message="the host said no"
          onRetry={() => undefined}
          onNewSession={() => undefined}
          herdr
        />,
      );
      await expect
        .element(view.getByText(/The Herdr command starts a stopped Herdr core/u))
        .toBeVisible();
      expect(view.getByText(/Nothing was attached or created/u).query()).toBeNull();
    },
  );

  it("names the session New session starts as a tmux one", async () => {
    const onNewSession = vi.fn<() => void>();
    const view = await render(
      <PaneFailure
        target="web"
        code="session_changed"
        message="gone"
        onRetry={() => undefined}
        onNewSession={onNewSession}
        herdr
      />,
    );
    await view.getByRole("button", { name: "New tmux session" }).click();
    expect(onNewSession).toHaveBeenCalledOnce();
    expect(view.getByRole("button", { name: "New session" }).query()).toBeNull();
  });
});

describe("what a failed session attach offers", () => {
  it.each(["session_gone", "session_changed"] as const)(
    "offers New session, and no retry, for %s",
    async (code) => {
      const { view, onNewSession } = await show(code);
      await expect.element(view.getByRole("button", { name: "New session" })).toBeVisible();
      expect(view.getByRole("button", { name: "Try again" }).query()).toBeNull();
      await view.getByRole("button", { name: "New session" }).click();
      expect(onNewSession).toHaveBeenCalledOnce();
    },
  );

  it.each(["not_found", "connect_failed"] as const)(
    "offers only Try again for the ambiguous %s",
    async (code) => {
      const { view, onRetry } = await show(code);
      await expect.element(view.getByRole("button", { name: "Try again" })).toBeVisible();
      expect(view.getByRole("button", { name: "New session" }).query()).toBeNull();
      await view.getByRole("button", { name: "Try again" }).click();
      expect(onRetry).toHaveBeenCalledOnce();
    },
  );

  it("shows an unconfirmed request with a rescan action, and no retry or new session", async () => {
    const { view, onRescan, onRetry } = await show("unconfirmed");
    await expect.element(view.getByRole("button", { name: "Rescan sessions" })).toBeVisible();
    expect(view.getByRole("button", { name: "Try again" }).query()).toBeNull();
    expect(view.getByRole("button", { name: "New session" }).query()).toBeNull();
    await view.getByRole("button", { name: "Rescan sessions" }).click();
    expect(onRescan).toHaveBeenCalledOnce();
    expect(onRetry).not.toHaveBeenCalled();
  });
});
