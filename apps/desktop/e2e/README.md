<!--
SPDX-FileCopyrightText: 2026 Tauminus contributors
SPDX-License-Identifier: GPL-3.0-or-later
-->

# End-to-end tests

Playwright drives the real UI in Chromium against the in-memory fakes of
`src/ipc/fake*.ts`, served by `vite --mode e2e`. The Rust backend is never
involved. Retries are off.

```sh
pnpm e2e --workers=3                       # everything
pnpm e2e e2e/layout.spec.ts                # one file
TAUMINUS_E2E_PORT=1451 pnpm e2e            # another dev server port, for a second checkout
TAUMINUS_SCREENS=/tmp/shots pnpm e2e e2e/screens.spec.ts   # screenshots, see below
```

Use `--workers=3`; the default of one worker per core overloads the dev server.

## Page objects

`e2e/pages` holds every selector for the window, so a change to the frame
edits one file.

| Function         | Class          | Covers                                                                                                                    |
| ---------------- | -------------- | ------------------------------------------------------------------------------------------------------------------------- |
| `frame(page)`    | `FramePage`    | header buttons, sidebar dock and sheet, Inspector toggle and sheet, status bar, tabs, panes, terminal screens, frame mode |
| `palette(page)`  | `PalettePage`  | open, run a command by title, run from the header button                                                                  |
| `dialogs(page)`  | `DialogsPage`  | dialogs by name, the host key prompt, the host editor                                                                     |
| `settings(page)` | `SettingsPage` | the Settings dialog, its four ways to open, picking an option in a select                                                 |

A spec imports them and keeps its own helpers thin:

```ts
import { dialogs, frame, palette } from "./pages/index.ts";

await palette(page).run("Split pane right", { focused: true });
await expect(frame(page).panes).toHaveCount(2);
await dialogs(page).trustOnce.click();
```

A selector that more than one spec needs belongs in a page object. A new
screen of the app adds a getter to the matching class, or a class and an
entry in `pages/index.ts`.

## Scenarios

`e2e/fixtures` holds named starting states. They use the UI reference's mock
host and project names (`src/tau/data.ts` lines 44-75), so a screenshot sits
beside the live prototype. A scenario sets `window.tauminusSeed` from an init
script before the app loads; the fakes read it (`src/ipc/fake-seed.ts`) and
exist only in the `e2e` build.

| Scenario         | State                                                                                                                                    |
| ---------------- | ---------------------------------------------------------------------------------------------------------------------------------------- |
| `first-launch`   | Nothing saved. This computer only, with the first-run prompt in the sidebar.                                                             |
| `local-only`     | No saved hosts, This computer's Windows home folder as the Home project.                                                                 |
| `ten-hosts`      | This computer and the reference's nine saved hosts in four groups (Development, Production, Edge, Home lab), plus its 16 other projects. |
| `tree-collapsed` | The ten hosts with every host closed.                                                                                                    |
| `many-panes`     | Four panes in one tab.                                                                                                                   |

```ts
import { bootScenario } from "./fixtures/index.ts";

test("lists the hosts", async ({ page }) => {
  await bootScenario(page, "ten-hosts");
  // ...
});
```

`scenarios.spec.ts` boots every scenario, checks its state and fails if any
request leaves the dev server's origin.

### Add a scenario

1. Add its data to `fixtures/data.ts` if it needs hosts, groups or projects. A host takes the
   fields of `HostInput` with an explicit `id`; a project names its host by that id, or `null`
   for This computer.
2. Add an entry to `SCENARIOS` in `fixtures/scenarios.ts`: a `label`, an optional `seed`, an
   optional `setup(page)` that drives the app with the page objects to a state a seed cannot
   express, and a `check(page)` that asserts the state is there.
3. Add the row to the table above. `scenarios.spec.ts` picks the entry up by itself.

To seed a fake that has no seed yet, add a field to `Seed` in `src/ipc/fake-seed.ts` and read it
in that fake's constructor.

## Screenshots

`screens.spec.ts` is skipped unless `TAUMINUS_SCREENS=<dir>` is set. For each entry of `SCREENS`
it writes four PNG files, `<screen>-<desktop|phone>-<dark|light>.png`, at 1440 x 900 and
390 x 844. The images are for review and are not compared pixel by pixel. To add a screen, add an
entry with a scenario to start from and an `open` function that leaves the app showing it.

## The production bundle holds no fake

CI builds the app and runs `! grep -rl 'command not found' dist/assets`. The fakes load through
dynamic imports guarded by `import.meta.env.MODE === "e2e"`, so a production build drops them. Run
the same command after `pnpm exec vite build` when a change touches `src/ipc`.
