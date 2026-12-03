# Design system

The desktop UI draws every color, surface, and control from the tokens in
`apps/desktop/src/design/tokens.css` and the classes in
`apps/desktop/src/app/styles.css`. New UI uses them instead of raw colors or
`current/NN` opacities, so both themes and the phone layout keep working
without extra code.

## Tokens

`tokens.css` is the only file that writes a color value. UI colors are oklch
under `--tm-*` names. Terminal colors are hex, since xterm.js reads them for
its WebGL glyph atlas. Light is the default, `.dark` and `.light` force a
theme, and with neither class the system preference decides.

| Token | Use |
|---|---|
| `--tm-bg`, `--tm-rail`, `--tm-pane`, `--tm-elev` | Surfaces: window, side rail, panes, dialogs and popovers |
| `--tm-select`, `--tm-hover`, `--tm-pressed` | Selected, hovered and pressed rows and controls |
| `--tm-off`, `--tm-stage`, `--tm-scroll`, `--tm-scroll-hover` | Switch off state, canvas behind the terminal, scrollbar thumb |
| `--tm-line`, `--tm-line-strong` | Hairlines; strong for control borders |
| `--tm-text`, `--tm-text2`, `--tm-muted`, `--tm-dim` | Text levels; all keep 4.5:1 on every surface |
| `--tm-accent`, `--tm-accent-soft`, `--tm-on-accent` | Selection and links, tint, text on accent |
| `--tm-primary`, `--tm-primary-hover`, `--tm-on-primary` | Primary buttons |
| `--tm-green`, `--tm-amber`, `--tm-red`, `--tm-sky` | State |
| `--tm-prod-fill`, `--tm-prod-soft` | Production hosts only |
| `--tm-red-soft`, `--tm-danger-line`, `--tm-warn-bg`, `--tm-warn-line`, `--tm-close-hover` | Error and warning banners, the close button hover |
| `--tm-status-attention`, `--tm-status-progress`, `--tm-status-completed`, `--tm-status-idle` | Agents list headings (9.2): the attention color, the accent, aqua, grey |
| `--tm-diff-*`, `--tm-git-*`, `--tm-syn-*`, `--tm-fi-*` | Diffs, git status, syntax, file types |
| `--tm-tooltip-bg`, `--tm-tooltip-fg`, `--tm-scrim`, `--tm-elev-1` to `--tm-elev-3`, `--tm-shadow-lg` | Tooltips, modal backdrop, elevation |
| `--tm-radius*`, `--tm-space-*`, `--tm-font-*`, `--tm-fs-*`, `--tm-ctl-h*`, `--tm-dur*` | Scales shared by both themes |
| `--tm-focus-ring` | Keyboard focus outline, neutral (`--tm-muted`) |
| `--terminal-*` | xterm.js theme: background, foreground, cursor, selection, 16 ANSI colors |

The names `--background`, `--surface-1` to `--surface-3`, `--foreground`,
`--muted`, `--faint`, `--accent`, `--ok`, `--warn`, `--danger`, `--prod` and the
rest of the old set remain in `styles.css` as aliases of the tokens above. They
go away as the old screens are replaced.

`data-ui-size` (`small`, `large`), `data-density` (`compact`, `comfortable`) and
`data-motion="reduced"` on the root element rewrite the font sizes, the
control heights and the transition durations. Dialogs, drawers, fields and
buttons take their durations from `--tm-dur` and `--tm-dur-fast`, so the
attribute reaches all of them. Without them the defaults in
`tokens.css` apply.

Focus is neutral: keyboard focus draws a 1 px outline in `--tm-muted`, and a
focused field darkens its border. Neither uses the accent color.

Fonts are Geist (UI) and JetBrains Mono (code and terminal), bundled through
fontsource, so the app never fetches a font.

Colors and their roles reach Tailwind as `bg-primary`, `bg-hover`,
`bg-stage`, `border-danger-line`, `text-status-attention`, `shadow-elev-2` and
the like, with `bg-tooltip`, `bg-scroll` and `bg-select` for the surface roles. The syntax, file-type, git, diff
and terminal colors are the one group read as plain CSS variables (the editor,
the tree and xterm.js consume them from code), so they have no utility class.
Tailwind's default transition duration and easing are `--tm-dur-fast`
and `--tm-ease`, so `transition-*` utilities follow `data-motion` too. A
component uses a color through `var(--tm-*)`; a named color, a hex or a color
function in a declaration, a custom property or a gradient fails the guard.

Four tests guard this file. `src/app/theme-contrast.test.ts` checks the WCAG
contrast of every text token, status color, syntax color and ANSI color, and
that the two copies of each theme match. `src/design/design-rules.test.ts`
fails when another stylesheet writes a color or when a stylesheet or
`index.html` names a font host, including a named color, a `color()` function
or a hex outside `tokens.css`, and when the Tauri CSP loosens `font-src` or
`style-src`. `e2e/design-tokens.spec.ts` reads computed styles for motion,
density and size. A palette change that fails them does not ship.

## Component classes

| Class | What it is |
|---|---|
| `btn`, plus `btn-primary`, `btn-danger`, `btn-ghost`, `btn-sm`, `btn-xs` | Buttons |
| `icon-btn` | Square button around one 16 px `<Icon>` from `src/app/icons.tsx` |
| `field` | Text input, select, textarea |
| `panel` | Raised container: border, radius, shadow, opening animation |
| `modal` | Add to a `panel` opened with `showModal()`: stays inside the window and scrolls |
| `modal-footer` | Button row that sticks to the bottom of a scrolling `modal` |
| `overlay` | Backdrop for a dialog that is not modal |
| `disclosure` | A `<details>` section inside a form |
| `chip`, `chip-prod` | Small label; the prod one is red |
| `kbd` | Keyboard shortcut |
| `text-error` | Error message text |

Utilities override these classes, because Tailwind's utilities layer comes
after the components layer.

## Primitives

`apps/desktop/src/design` holds the components new screens use, styled by
`design/primitives.css` (classes `tm-*`, in the `components` layer). Import
them from `@/design/index.ts`; icons come from `@/design/icons.tsx`, the only
file that imports the icon package (`@phosphor-icons/react`, regular weight,
16 px), enforced by oxlint and `primitives-rules.test.ts`.

| Primitive | Behaviour |
|---|---|
| `Dialog` | Sizes `sm` 440, `md` 540, `lg` 900, `palette` 600. Focus goes to `data-autofocus` (or a child that took it with `autoFocus`), then the first field, then the primary button. Tab wraps and closing returns focus to the opener, or to the main landmark when the opener is gone. With `dirty`, Escape and Close ask Keep editing or Discard inside the same dialog, and so does a press on the scrim, which exists only above 640 px of width and 560 px of height (below that the dialog is full screen). Further presses outside leave the question open. With `destructive`, focus lands on Cancel and Enter is ignored for 300 ms after the dialog opens. A `description` is linked with `aria-describedby`. Under 640 px of width or 560 px of height it is full screen. Only the innermost layer takes Tab and Escape, also when focus fell to the page body, and an input method that is composing keeps its keys. While a layer is open, global shortcuts do not run (`layerOpen()` in `design/focus.ts`). |
| `Sheet` | Edge panel over a scrim with the same focus rules. Not a dialog: a `Dialog` goes full screen on a small window. |
| `Select` | App-drawn listbox. Up and Down wrap, Home and End jump, Enter and Space pick, Escape closes without a change, letters type ahead, disabled options are skipped. |
| `Menu`, `useMenu` | Right-click opens at the pointer; Shift+F10, the Menu key and a button open under the row. Arrows wrap. An unavailable item stays, shows its reason next to its hint, and the same button toggles the menu. A menu with no available item takes focus itself so Escape still closes it. A heading starts a named group up to the next heading or separator, and a `head` above the items describes the menu. With `focusDisabled` the arrows, Home and End stop on unavailable items too, starting on the first item, so each reason is read (24-R4). |
| `TooltipLayer` | One per window, driven by `data-tip`, `data-reason`, `data-kbd` and the `aria-label` of an icon button. 350 ms on hover, at once on keyboard focus. Appends the reason of an unavailable control. The pointer can move onto the tooltip (150 ms grace) and Escape dismisses it and goes no further, so the first Escape in a dialog hides the tip and the second closes the dialog. |
| `Button`, `IconButton` | `busy` shows the busy mark beside the unchanged text. `disabled` with a `reason` keeps the control (also `Select`, `Switch`, `Checkbox`, `Radio`) focusable with `aria-disabled`; the reason is the tooltip text and the control's `aria-describedby`, and stays out of its accessible name. `IconButton` requires `label`. |
| `Field`, `TextInput`, `Textarea`, `Switch`, `Checkbox`, `Radio`, `RadioGroup`, `Pill`, `ToastProvider` | Label, hint and error wired by id; `role="switch"`; native checkbox and radio; status always in text; `role="status"` and `role="alert"` toasts. |

On a coarse pointer the primitives use `--tm-touch-target` (40 px) for buttons, icon buttons, fields, selects, menu and option rows and choice rows, give the switch a 40 px hit area, and set field text to `--tm-touch-field-text` (16 px).

Menu and Select placement is O(1): they read the anchor and popup sizes once and
clamp the box 8 px inside the window (`design/position.ts`).

The old classes below stay until the screens that use them move over.

## Layout rules

- The phone layout applies when the window is under 760 px wide, or under
  500 px high on a coarse pointer (a phone in landscape). The stylesheet still
  switches at 640 px today; the phone layout issue (plan id `M10-02`) moves it
  to this rule.
- Dialogs go full screen under 640 px of container width or 560 px of height,
  with the Close button at the top. The `Dialog` primitive does this in
  `primitives.css`. Until the screens move to it, the old `modal` and
  `overlay > panel` classes keep their bottom-sheet layout under 640 px, and the
  host list is a drawer over the terminal. Write dialogs once; the stylesheet
  adapts them. `Sheet` is the separate primitive for a real edge panel.
- On a coarse pointer, buttons, icon buttons, and fields grow to 40 px.
- Hover-only actions also show on `pointer-coarse`, since touch has no hover.
- No `backdrop-filter` and no `filter`. On Linux the webview often composites
  in software, and every such effect costs a repaint over the terminal.
- A busy state may show a spinner: a mark of 16 px or less that rotates with
  `transform` only, on a control outside the terminal surface, and only while
  the work runs. It never sits over or inside a terminal pane. Under reduced
  motion it stops and the control shows a static mark and its text. No other
  animation repeats. A spinner beside a terminal under load must keep dropped
  frames under 5% (`docs/benchmarks.md`).
- Terminal ligatures are off by default, so commands appear as the bytes that
  run. A setting that turns them on is part of the Terminal settings (#133).

## Screenshots

`e2e/screens.spec.ts` captures the main screens at 1440 x 900 and 390 x 844,
light and dark:

```sh
cd apps/desktop
TAUMINUS_SCREENS=/tmp/shots pnpm exec playwright test screens.spec.ts
```
