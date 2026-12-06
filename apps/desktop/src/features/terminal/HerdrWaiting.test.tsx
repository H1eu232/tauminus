// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import "@/app/styles.css";

import { describe, expect, it, vi } from "vitest";
import { render } from "vitest-browser-react";

import { HerdrWaiting } from "./HerdrWaiting.tsx";

describe("HerdrWaiting", () => {
  it("says what Rescan runs before the person chooses it", async () => {
    const onRescan = vi.fn<() => void>();
    const screen = await render(<HerdrWaiting host="lab" onRescan={onRescan} />);
    await expect
      .element(
        screen.getByRole("heading", {
          name: "Waiting for you. Rescan or start the Herdr core on lab.",
        }),
      )
      .toBeVisible();
    await expect
      .element(screen.getByText(/The Herdr command starts the Herdr core when it is\s+stopped/u))
      .toBeVisible();
    // Without a backend that starts the core, only Rescan is offered.
    expect(screen.getByRole("button", { name: "Start core" }).elements()).toHaveLength(0);
    await screen.getByRole("button", { name: "Rescan" }).click();
    expect(onRescan).toHaveBeenCalledOnce();
  });

  it("says why the core did not start, and lets the person try again", async () => {
    let fail = true;
    const onStartCore = vi.fn<() => Promise<void>>(async () => {
      if (fail) throw new Error("Herdr said: permission denied");
    });
    const screen = await render(
      <HerdrWaiting host="lab" onRescan={() => {}} onStartCore={onStartCore} />,
    );
    await screen.getByRole("button", { name: "Start core" }).click();
    await expect
      .element(screen.getByText("Could not start the Herdr core: Herdr said: permission denied"))
      .toBeVisible();
    fail = false;
    await screen.getByRole("button", { name: "Start core" }).click();
    await expect
      .element(screen.getByText("The Herdr core runs on lab. Rescan to attach."))
      .toBeVisible();
    expect(onStartCore).toHaveBeenCalledTimes(2);
  });
});
