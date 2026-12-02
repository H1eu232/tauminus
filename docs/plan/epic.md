# Tauminus delivery plan: the workspace rebuild

This plan follows `docs/spec.md` and the ADRs at commit `0ac58f0` and the UI reference at commit `9760bbc`. It was written after a full review of the documents, the existing code and the UI reference.

Conventions:

- A requirement ID such as `4.6-R3` is this plan's label for a line of `docs/spec.md`; [requirements.md](requirements.md) lists every one. `25.4` is a rule of spec section 25.
- "UI reference" is the repository `nghiadaulau/remote-workbench` at commit `9760bbc`, live at https://remote-workbench.pages.dev. Paths such as `src/tau/parts.tsx:269-321` are in that repository. Tauminus copies its look and behaviour and none of its code.
- Issue ids such as `M3-06` are plan ids. [issues.md](issues.md) maps each one to its GitHub issue.

---

## 1. EPIC

### 1.1 Title

EPIC: rebuild Tauminus as a terminal and coding-agent workspace across hosts

### 1.2 Goal

1. A user opens Tauminus and works in a terminal on This computer at once, then adds SSH hosts when needed.
2. Work is organised as Host, Project, Tab, Pane on desktop and at phone width, with one data set behind every surface.
3. Coding agents run on any host Tauminus reaches, and their status comes from evidence only.
4. Files, Git changes, transfers, tunnels, previews, keys, settings and updates live in the same workspace and never stop a session.
5. Code the new design does not need is deleted, and the EPIC closes with security and performance gates.

### 1.3 In scope

Spec sections 0 to 18 and 20 to 25 and 27 as far as the UI reference shows them on desktop and at phone width:

- Launch, Start, restore (3). Hosts, Add host, preflight, connection handling (4). Projects (5). tmux and Herdr discovery (6). Tabs, panes, launcher, sidebar, rail, Inspector, palette, layout (7). Terminal (8).
- Coding agents, the Agents list, status from evidence (2, 9). Lifecycle, tray, Quit (10).
- File tree and the CodeMirror 6 editor (11). Git changes and diff tabs (12). SFTP and the queue (13). Tunnels, services, preview tab (14.1, 14.2, isolation rules of 14.3).
- Snippets, history suggestions, broadcast entry points (15). Session logs and history surfaces (16). Notifications (17). Keys, vault and sync surfaces (18). SSH config import (20). Host tools (21). Settings and updates (22).
- The phone layout as a responsive layout of the same webview (23). Interaction and accessibility rules (24). Rules of section 25. Agent modes and the guard on agent tool calls (27).

### 1.4 Out of scope

Each item below is deferred to a later epic (section 5) or stated as satisfied without it (section 6, Coverage).

- Worktrees, fan-out, the `tauminus` command, forge integrations, agent-run replay (26, 29 forge part, 16-R5, 12-R7).
- The host daemon, the relay, pairing, push, native phone apps, several devices in one session, agent sleep, settings stored on the host (10-R3 to 10-R6, 10-R10, 22.2-R2, 23-R7 to 23-R10, 31).
- Chat view, Design Mode, emulator view, PDF preview (28, 14.3-R3, 14.3-R4).
- Hub, team vaults, live sharing, admin log, automations, export, vault backup, private key export (19, 29, 20-R4, 18.2-R7, 18.1-R2 private part).
- Cloud machines and the hosted offering (30, 31).

### 1.5 Definition of done

The EPIC closes when every line below holds on Linux, macOS and Windows in CI.

1. All 140 issues are closed. Each milestone's demo test (`M1-13`, `M2-17`, `M3-13`, `M4-12`, `M5-14`, `M6-11`, `M7-13`, `M8-12`, `M9-13`, `M10-10`, `M11-11`) passes.
2. Coverage: every in-scope requirement ID in section 6 maps to at least one closed issue. The deferred list (#233) is unchanged or re-approved by the owner.
3. Deletion: every path in the deletion map (section 3.11) is gone or reshaped as stated. `M11-10` proves it with a scripted search that returns 0 hits for the removed symbols.
4. Terminal budgets (`docs/benchmarks.md`): dropped frames under 5% in the flood scenarios, input latency under 50 ms at p99, webview RSS stable within 50 MB after a run.
5. Editor budgets (ADR 0041): a 50 000 line file opens under 200 ms after its bytes arrive, a key renders under 16 ms, a terminal pane beside it keeps 60 fps.
6. Standing budgets hold: history search over 1 million lines under 100 ms, the guard's slowest 64 KiB line under 0.1 s, host search under 60 ms at 10 000 hosts.
7. Guard: the 322 dangerous corpus lines, sent through each supported agent's hook on a guarded host, run 0 times without a confirmation. The safe corpus stays at or under 3% false positives.
8. Status honesty tests pass: a silent agent never changes status by time alone, a turn seen only by screen rules ends Unconfirmed, an older report from the same source changes nothing.
9. Reconnect test passes: the network is cut for 30 s, the agent keeps running in tmux, the session reattaches with the same key, journal events arrive in order.
10. Screens: `e2e/screens.spec.ts` captures the listed screens at 1440 x 900 and 390 x 844, light and dark, and `theme-contrast.test.ts` passes on the new tokens (text tokens at 4.5:1).
11. Webview storage holds no key under `tauminus.*`. The generated bindings hold no `ai_*`, `sftp_edit`, `edit_done`, `edits_status` or `ssh_open` command.
12. `docs/security-review-v0.6.md` is merged with no open finding rated high. `cargo deny`, REUSE, typos and the workflow checks pass. Every new dependency has its purpose, licence and maintenance status in its pull request.

### 1.6 Cross-cutting acceptance rules

Every issue inherits these rule sets, listed in full in [requirements.md](requirements.md). A pull request that breaks one is not done.

Honesty of status

- H1 A state is shown only with data that confirms it. Otherwise the UI says Unknown or "last known at". No result means not known.
- H2 Saved configuration, client connection, remote process and running task are four states. Host status keeps connection, runtime and freshness apart.
- H3 No timer and no silence changes agent status. Closing a tab is not Completed. A lost connection is not Cancelled or Interrupted. A live process is not Working.
- H4 A lost connection marks data stale or Cached with its time and never hides a session or shows it finished.
- H5 A failed action is never reported as done. A remote save, a transfer, an import, a scan and a dependency check each report success only on confirmation.
- H6 A missing capability shows as unavailable with its reason. An unavailable command gives its reason and does not run.
- H7 The same status words and icons everywhere. The Needs input count is one number. Unseen is per device.
- H8 Explain status names source, rule, evidence and rule-set version.

Never losing sessions or work

- S1 Changing context never closes a session, stops an agent, cancels a transfer or stops a tunnel.
- S2 Viewing a file or a diff runs no command and changes nothing on the host.
- S3 Session identity is host, runtime instance, runtime id. Attach never reruns a task. Sessions are never merged.
- S4 After reconnect, verify runtime instance and session id before attaching. On mismatch keep the old tab and offer a new session.
- S5 A command that may have changed the host is never sent again by itself. A refused agent call is not replayed.
- S6 Every "lost" case keeps layout, tabs and metadata. A tab whose folder is gone stays in place with an error.
- S7 Reconnecting never changes the selected host, tab or pane. Input is locked in a pane that shows old data.
- S8 Losing the network or a permission keeps unsaved data and reports the cause.
- S9 Close, Quit and app restart list what they affect.
- S10 A webview remount does not close a session. Long-lived objects live outside React.

Nothing happens on a host by itself

- N1 Nothing is installed, upgraded or reconfigured on a host, and no session is ended, by itself.
- N2 A background connection never answers a prompt.
- N3 The only preflight change is an agent hook entry after the user's yes, listed in host settings for removal.
- N4 Import and export never connect or run commands. A port-scan suggestion never creates a tunnel. Deleting a host or removing a project deletes nothing on the machine.
- N5 Finding a runtime or a session never creates a project. An ambiguous session is never assigned.

Targets and scope

- T1 Every action that runs a command, starts an agent, touches a file or forwards a port has a visible target host and project.
- T2 Overwrite, delete, ending a process, changing rights and multi-target commands state their scope.
- T3 Multi-line paste and input sent to another session show the target.
- T4 Matching and placement stay within one host. Endpoints are per device.

Prod guard

- G1 A guarded host checks every Enter. A multi-line paste asks. The dialog shows the exact command and host. Cancel has focus.
- G2 A high-impact command on a production host shows the command and its project and asks for the typed host name, for people and agents alike.
- G3 Every path that types into a pane goes through `TerminalController.type`.
- G4 The guard never logs a line it checks. A refused command is never recorded in history.
- G5 On a guarded host agents run supervised only. Every shell command of a tool call is checked. The helper fails closed. A policy change invalidates a held approval.
- G6 Triggered runs are supervised and never target a guarded host. This EPIC ships no triggered run.
- G7 Auto save is off on guarded and production hosts.
- G8 A cloud tag never sets `prod`. A host waiting for sync review keeps the guard on without allow patterns.
- G9 Admin-enforced guard rules apply to agents too. This EPIC ships no admin tier.

Agents and input

- A1 No agent gains rights by itself. Tauminus starts an agent only from New tab.
- A2 No automatic input goes into a session in Needs input without a confirmation for that session. Status is re-checked at the point of sending. Unknown or cached targets are skipped and reported.
- A3 Full access is granted only in a native dialog that names the host. The mode is per device and never synced.
- A4 Agent sessions get no agent forwarding, no password fill and no vault secret in the environment.
- A5 Every tool call, approval and denial is a sealed event, written while the vault is locked.
- A6 Applies to the chat view epic.
- A7 Broadcast input at an authentication prompt stays local. Destinations at such a prompt are skipped and reported.

Secrets and trust boundaries

- X1 Secrets never reach the webview, logs, crash reports, output or history.
- X2 Tokens are vault records the webview never reads back.
- X3 Never synced: agent modes, agent tokens, automation settings, cloud settings, the identity share flag.
- X4 A changed or revoked host key blocks. A trusted key is never replaced automatically. Identity is never switched by itself.
- X5 No session may read or write the system clipboard by default.
- X6 The app works fully with no service.
- X7 Host-written content is hostile input: names are sanitised, nothing a host sends can run as a shell line, no transfer starts before the user agrees.
- X8 The backend makes security decisions: guard policy, presence check, password fill, file dialogs, updater, full access.
- X9 A tunnel never binds every interface when only this device needs access. Non-loopback binds are marked.
- X10 Diagnostics are copied with addresses, user names and secrets removed. Logs are never sent by themselves.

Interaction and accessibility

- I1 Every main feature works by keyboard, resizing included. Esc then Tab leaves the editor.
- I2 Dialogs trap focus and return it on close. Escape closes when safe. Unsaved content asks first.
- I3 Icon controls have screen-reader names. Status is never told by colour alone.
- I4 An unavailable action stays visible with its reason.
- I5 Reduced motion is respected. No `backdrop-filter`, no `filter`. The only repeating animation is a busy spinner: 16 px or less, `transform` only, outside the terminal surface, stopped under reduced motion.
- I6 Every empty state leads to an action.
- I7 App content stays apart from terminal output. Nothing is injected into the terminal area. No pane title bar. Suggestions are decorations.
- I8 App shortcuts leave shell keys alone. Labels match the binding in effect. Settings names clashes.
- I9 Nothing works only on hover. Coarse pointers get 40 px targets. Landscape works. The on-screen keyboard never covers an input.
- I10 Validation shows at the wrong field. Host tools never opens a second stacked dialog. There is one Settings dialog.
- I11 Text tokens keep 4.5:1 contrast. UI uses design tokens, never raw colours.

Engineering

- E1 Terminal bytes and editor text never enter React state.
- E2 Dependency direction and the adapter edge list hold. The domain stays pure.
- E3 Only `src/ipc` imports `@tauri-apps/*`. Bindings are regenerated after IPC changes.
- E4 Every behaviour change ships with tests. Every new source file carries the SPDX header. New dependencies state purpose, licence and maintenance status.
- E5 Everything read from a file, a host or a remote is bounded and validated.
- E6 The budgets of `docs/benchmarks.md` are regression gates.

### 1.7 Standing engineering rules

1. Tests ship in the same pull request as the behaviour change. Rust unit tests sit beside modules, integration tests in each crate's `tests/`, Vitest for frontend logic and components, Playwright for user flows.
2. Clean Architecture direction: domain <- app <- adapters <- desktop shell. `tauminus-domain` imports no tokio, serde, Tauri, `russh`, `portable-pty` or SQLite type. `cargo xtask deps` enforces layers and, from `M1-06`, adapter edges.
3. IPC wire types live in `apps/desktop/src-tauri/src/ipc.rs`. After any IPC change run `cargo xtask bindings`. `command_names.rs`, `capabilities/main.json` and `bindings.ts` stay in step.
4. Only `apps/desktop/src/ipc` imports `@tauri-apps/*`. Every new IPC area gets a fake under `src/ipc/fake-*.ts` for the e2e build.
5. Terminal bytes and editor text never enter React state, context or a store.
6. Every new source file carries the SPDX `GPL-3.0-or-later` header.
7. Conventional Commits 1.0.0 for every commit and pull request title. One logical, buildable change per commit.
8. Every UI pull request links the UI reference lines and the click path from its issue and attaches screenshots at 1440 x 900 and 390 x 844.
9. Every algorithm or data structure choice states its complexity and its limit in the pull request.
10. Issue and pull request text names no other product. Tools Tauminus integrates with (tmux, Herdr, Claude Code, Codex, OpenCode, Gemini CLI, GitHub) are named where the spec names them.

---

## 2. Decisions log

Each row gives the conflict or gap, the resolution, and the issue that carries it. "Review n" numbers a finding of the documentation review that preceded this plan, and "UI" marks a finding in the UI reference; each row states the finding in full. Docs and ADR issues come first in the milestone that needs them.

### 2.1 Spec against itself and against the UI reference

| # | Conflict or gap | Resolution | Carried by |
|---|---|---|---|
| D1 | Spec 7.4 puts host rows and project rows at the same indent and calls a project a card. The owner settled a flat host list with This computer first, no group headings, an indented tree and drag reorder (`docs/ui-rules.md:28-31`). | The owner's decision wins. Spec 7.4 is amended: projects and tabs indent under faint guides, hosts reorder by drag and Alt+Up or Alt+Down, This computer stays first. Groups stay in the data model as the carrier of inherited settings and are edited in Host tools. | `M1-01`, `M2-05`, `M2-06`, `M3-09` |
| D2 | Review 1: where Host settings sits in the launcher. | The row sits in the launcher's "Preview & settings" group and opens Settings on the Terminal group in Host scope (`src/tau/tree-menu.tsx:76`). | `M1-01`, `M2-11`, `M3-11` |
| D3 | Review 2: worktree entry in New tab. | Out of this EPIC. The launcher has three groups and no worktree row. | section 5 |
| D4 | Review 4: Serial as a host protocol. | ADR 0016 stays. A serial port opens from the palette into a tab of the Home project on This computer. Spec 4.2-R6 is amended. | `M1-01`, `M9-12` |
| D5 | Review 5: no rule says how a host becomes Disabled. | Disabled is a user action. The host menu has Disable host and Enable host. A disabled host makes no connection and no retry. Its tabs stay as cached. | `M1-01`, `M3-10` |
| D6 | UI: Windows defaults bind save to Ctrl+S, split to Ctrl+\ and settings to Ctrl+, against ADR 0040. | Save is Ctrl+S only while the editor has focus, so the shell never loses it. Split right is Ctrl+Shift+D and split down Ctrl+Shift+E, as `keymap.ts` has today. Ctrl+\ is never bound. Settings stays Ctrl+, since no terminal encoding carries that key, and ADR 0040 records it. | `M2-01`, `M9-08` |
| D7 | UI: two shortcut tables (8 ids and 14 ids); `closeTab` and five terminal rows have no handler. | One registry in `features/keymap/keymap.ts`. A test fails when a listed action has no handler. Interrupt, clear and reverse search show as "passed to the terminal" and cannot be rebound. | `M2-01`, `M9-08` |
| D8 | UI: six phone screens have no caller (Panes, Transfers, Keychain, Sharing, Needs you, Host settings). | Panes join the tab sheet. Transfers and Preview become rows of More. Keychain is reached through Host tools. Needs you is the first group of the Agents tab. Host settings opens Settings in Host scope. Sharing is deferred with the relay. | `M10-01`, `M10-04`, `M10-08` |
| D9 | UI: 30 settings have no reader in the prototype. | A setting ships only with a reader. The settings registry test fails for a definition without a registered reader. Each group lands with the milestone that owns its readers. | `M1-10`, `M2-16`, `M3-11`, `M5-07`, `M5-12`, `M9-06` |
| D10 | UI: `files.concurrent` defaults to 3, the mock queue runs 2, ADR 0010 says four at once. | One setting, range 1 to 8, default 3, read by the queue. ADR 0010 is amended. One transfer per SFTP session stays. | `M8-01`, `M8-02` |
| D11 | UI: a startup option "Host tools" exists; spec 3-R3 has two options. | Two options: Restore last workspace and New local terminal. | `M2-15` |
| D12 | UI: split toggles a 4-pane grid; spec 7.1-R2 asks for horizontal and vertical splits; the code has a tested split tree of up to 16 panes. | The split tree stays. The reference supplies the look: one rounded container, 1 px hairlines, dimmed panes without focus. | `M2-10` |
| D13 | UI: project avatars load from a forge over the network; the webview makes no network request (CSP). | Kept, moved to the backend. The backend fetches the owner's avatar for GitHub remotes, caches it on disk and hands it to the webview as a local asset. The setting Show repository avatars turns it off; off or failed shows the forge mark or a folder icon. The webview still makes no network request. | `M2-05`, `M2-18` |
| D14 | UI: busy buttons and the Saving pill spin; `docs/design.md` banned repeating animation because a software-composited webview repaints over the terminal. | Busy states keep a spinner. `docs/design.md` now allows one kind: 16 px or less, `transform` only, outside the terminal surface, only while busy, static under reduced motion. `M11-03` measures it beside a terminal under load. | `M1-07`, `M1-08`, `M11-03` |
| D15 | UI: accent focus rules, two switch designs, two syntax palettes and hard-coded phone colours remain in `tau.css`. | Port only the rules in force (`src/tau/tau.css:1688-1695`, `1907-1915`, `2029-2030`). Every colour is a token. | `M1-07`, `M10-02` |
| D16 | UI: fonts load from a remote stylesheet. | Geist and JetBrains Mono are bundled as files. | `M1-07` |
| D17 | UI: the reference has no Unassigned group and no Assign session dialog; spec 6.3 requires both. | Built from spec 6.3 with the tree row and dialog primitives. | `M4-06`, `M4-07` |
| D18 | UI: Agents rows have no menu on desktop; tab rows in the tree have no `…` button; read and unread are gesture only on the phone. | Every row type has the same menu on right-click, Shift+F10, the Menu key and a visible `…` button. | `M2-07`, `M5-08`, `M10-06`, `M10-07` |
| D19 | UI: "Review and connect" on a changed host key reconnects without a fingerprint review. | It opens the Verify identity step with the saved and the offered key. | `M3-10` |
| D20 | UI: typed confirmation matches one regex. | The domain lexer and `Policy` decide. See D31. | `M6-03` |
| D21 | UI: a file opened on the phone shows under the title Changes. | The editor screen is titled with the file name and goes back to Files. | `M10-08` |
| D22 | UI: phone layout applies under 760 px wide, or under 500 px high on a coarse pointer. `docs/design.md` says 640 px. | The reference rule is adopted. Dialogs still go full screen under 640 px container width or 560 px height. | `M10-01`, `M10-02` |
| D23 | Review 33, UI: Share session dialog needs a relay. | Deferred. The tab menu row and the phone row show disabled with the reason "Sharing needs a relay, which this build does not have". | `M2-09`, `M10-08` |
| D24 | UI: Start row reads "Resume session". | The label is Restore session (3-R10). | `M2-15` |
| D25 | UI: the language setting has no translations behind it. | Deferred. English only. No setting ships. | section 6 |
| D26 | UI: "Reveal in File Explorer" is always disabled. | It works on This computer through the backend. On a remote host it stays visible with its reason. | `M7-03` |
| D27 | UI: the mock host record has no port, jump host, keepalive or auth fields, and a second host list exists for Host tools. | One host list from `hosts.json`. The Hosts page edits the real fields. | `M3-09` |
| D28 | Review 22, UI: Agents group colours. Spec names attention, accent, aqua, grey; the desktop mock colours only amber and red; the phone uses separate tones. | Four status tokens (`--status-attention`, `--status-progress`, `--status-completed`, `--status-idle`) colour the headings on both layouts. Rows also carry an icon and a name. | `M1-07`, `M5-08` |
| D29 | Review 12: status dots by colour (ADR 0013). | Replaced. A tab off screen shows a mark with its own shape and name: new output, error, asks for input. Project rows show none. | `M2-09`, `M5-10` |
| D30 | Review 46: red prod frame against "no frame around the focused pane". | The production cue is the `prod` tag on the host row, the Production pill in dialogs and a 2 px line at the top of the work area (`src/tau/tau.css:306`). No pane frame. | `M6-03` |

### 2.2 Spec against ADRs and missing designs

| # | Conflict or gap | Resolution | Carried by |
|---|---|---|---|
| D31 | Review 19: no document defines "large impact" for the typed host name. | A command has high impact when the host carries the `prod` tag and the verdict holds at least one finding, an unread part or an opaque part. The user types the host name. On a guarded host without the tag the confirm dialog with Cancel focused stays. ADR 0006 is amended. | `M6-01`, `M6-02`, `M6-03` |
| D32 | Review 38: no design says how the guard helper reaches the desktop backend before a daemon exists. | ADR 0045. The desktop opens one exec channel per guarded host and runs the helper in broker mode. The broker listens on a unix socket in the user's runtime directory, mode 0600, and speaks to the desktop over the channel's stdio. Hook calls connect to the socket. The broker dies with the channel, so a call made while the desktop is away finds no socket and is denied. Details in 3.6. | `M6-01`, `M6-04`, `M6-05` |
| D33 | Review 39: helper packaging and update path. | ADR 0045. A static binary per target ships inside the app bundle. It is uploaded over SFTP to a versioned path after the user's yes. No download runs on the host. An older helper is replaced only on the user's action. | `M6-01`, `M6-05` |
| D34 | Review 18: the pane guard asks on a failed check, the agent guard denies. | Both rules stay and are tested apart. | `M6-02` |
| D35 | Review 30: the agent mode on an unguarded host before the chat view epic is unstated. | Both modes ship here. Supervised is the default on every host. Full access needs the native dialog. | `M6-08` |
| D36 | Review 8, 9, 10: tmux tab close, window structure, attach-only reconnect against ADR 0024. | ADR 0044 supersedes the conflicting parts of ADR 0024. Closing asks Detach or End. Reconnect attaches by verified key and never runs `new-session -A`. Two attach paths exist, see 3.5. The per-host settings `tmux` and `tmux_tabs` are deleted. | `M4-01`, `M4-04`, `M4-08`, `M4-09` |
| D37 | Review 11: no ADR says where workspaces and layout live; ADR 0013 opens a local shell for a deleted host. | ADR 0042. Workspaces, tabs, layout and session records live in `state.db` on the device. Projects live in `projects.json`. A tab whose host or folder is gone stays in place with an error. | `M1-02`, `M1-09`, `M2-02`, `M4-09`, `M4-11` |
| D38 | Review 16: ADR 0030 has no amendment for projects and settings. | ADR 0030 is amended: projects and shared settings sync as two new document kinds. Device layout, seen marks, agent modes and session records never sync. | `M9-01`, `M9-07` |
| D39 | Review 20, 24: the external editor flow and the AI assistant have no spec section. | Both are removed, each with an ADR note. | `M1-02`, `M1-04`, `M1-05` |
| D40 | Review 6: ADR 0011 reruns startup snippets on reconnect. | ADR 0011 is marked stale on that line. A test proves a startup snippet does not run after an automatic reconnect. | `M1-02`, `M5-13` |
| D41 | Review 23: trigger send and suggestion accept are not listed as senders into Needs input. | One send gate covers snippets, startup snippets, broadcast, trigger send, completion accept and suggestion accept. Password fill is refused for agent panes. | `M5-06`, `M5-13`, `M9-01` |
| D42 | Review 21: ligatures in Settings against `docs/design.md`. | The setting ships, default off. `docs/design.md` is corrected. | `M1-07`, `M3-11` |
| D43 | Review 25: ProxyCommand in the Add host form. | ADR 0005 stays. Advanced shows an imported ProxyCommand read-only. | `M3-06` |
| D44 | Review 13, 14, 15, 17: autocomplete paths, one offered identity, cloud region choice, one-level snippet folders. | The ADR limits stay in this EPIC. Each is stated in its issue. | `M9-03`, `M9-01` |
| D45 | Review 39: ADRs owed. | Written in this EPIC: 0042 state store and settings scopes, 0043 installs on hosts, 0044 runtimes and the Herdr adapter, 0045 guard helper, 0046 preview view. Owed by later epics: daemon, relay and pairing, mobile composition root, forge integrations, automations, cloud machines, chat sanitising. | `M1-02`, `M3-01`, `M4-01`, `M6-01`, `M8-01` |
| D46 | ADR 0017 says the pane reconnects, not the backend. Host status on three axes and cached Agents rows need a host-level owner. | ADR 0017 gets a third amendment. A backend use case owns one link per host with the heartbeat and the retry ladder. Panes reattach when the link reports Connected and a fresh state. An automatic reconnect uses only credentials that need no prompt. | `M3-01`, `M3-02`, `M3-03` |
| D47 | ADR 0037 keeps one journal file per session. Ten exec channels per SSH connection is the common server limit. | One journal per host. Each line carries the session key and a sequence number. One exec channel per host tails it. ADR 0037 is amended after the spike. | `M5-01`, `M5-04` |
| D48 | An alternative was weighed: a silent hook yields to a lower source after a timeout. | Rejected. It breaks H3. A hook keeps precedence until evidence ends it. A newer report from a lower source shows in Explain status as a disagreement. | `M5-02`, `M5-11` |
| D49 | Spec 2.3-R2: whether herdr-core carries the OSC 7501 kind is unchecked. Herdr's licence and protocol are unchecked (ADR 0036). | The spike and ADR 0044 record both. Without a kind, Needs input shows no kind. | `M4-01`, `M5-01` |
| D50 | Ad hoc SSH connections (`ssh_open`, quick connect dialog) have no host record. Every tab belongs to a host and a project. | Removed. Quick connect fills the Add host form. | `M3-06` |
| D51 | Snippet "On hosts" opens one tab with panes on up to 16 hosts. A tab belongs to one host and project. | Removed. A snippet runs on chosen open sessions and reports per target. ADR 0012 is amended. | `M9-01`, `M9-03` |
| D52 | The session cap is 64 live streams. Agents across hosts can exceed it. | The cap stays at 64 attached streams (52 MiB worst case). Detached sessions are records and are not capped. Reaching the cap gives the reason. `M11-03` measures before any change. | `M5-06`, `M11-03` |

### 2.3 Roadmap and stale documents

| # | Conflict or gap | Resolution | Carried by |
|---|---|---|---|
| D53 | Review 26: the shipped sidebar hides; `docs/design.md` and `docs/architecture.md` describe it. | Replaced by the tree and the rail. Both documents are rewritten. | `M1-03`, `M1-07`, `M2-13` |
| D54 | Review 27: section 18 has no version. | Surfaces ship here (`M9-02`, `M9-07`). Private key export, backup and restore, lock by policy move to the teams epic. | section 6 |
| D55 | Review 28: import field mapping and history by project. | SSH config import shows a preview with already-added marks. History gains project and session. Other import previews stay as they are. | `M3-08`, `M9-04` |
| D56 | Review 29: twelve v0.6 items without a scope checkbox. | Each has an issue: delete host `M3-10`; Add host steps `M3-06`, `M3-07`; runtime install `M3-05`; Unassigned and Assign session `M4-06`, `M4-07`; Session info `M4-08`, `M5-11`; clipboard `M3-12`; tray and Quit `M4-10`; activity and mute `M5-10`, `M5-12`; Settings search and apply timing `M2-16`; diagnostics `M9-06`; named workspaces `M4-11`; Reset layout `M2-14`; capability matrix `M5-03`; upload for an agent `M7-12`. Agent token copy is deferred (27-R9). | listed |
| D57 | Review 31, 32: tunnels and the queue have no scope item. | In this EPIC. | `M8-02` to `M8-09` |
| D58 | Review 34, 35, 36: stale version references in ADR 0002, 0007, 0013, 0020, 0032, 0034. | One sweep corrects them. | `M1-02` |
| D59 | Review 41 to 45: `docs/architecture.md` and `docs/feature-parity.md` are stale. | Rewritten. The comparison tables of `docs/feature-parity.md` (lines 15 to 167) are deleted. | `M1-03`, `M11-10` |
| D60 | Review 40: macOS code signing and native hardware-bound keys stay open from v0.5. | Not in this EPIC. They stay on the roadmap. | `M1-03` |
| D61 | Review 3, 7, 37: Agents and the tree are consistent; the "use" role and the worker transport belong to later epics. | No change here. | section 5 |

---

## 3. Architecture plan

### 3.1 Target crates

Kept as they are: `tauminus-charset`, `tauminus-cli`, `tauminus-cloud`, `tauminus-fido`, `tauminus-import`, `tauminus-mosh`, `tauminus-presence`, `tauminus-pty`, `tauminus-secrets`, `tauminus-serial`, `tauminus-sync`, `tauminus-team`, `tauminus-telnet`.

Changed:

| Crate | Change |
|---|---|
| `tauminus-domain` | New modules `project`, `runtime`, `placement`, `agent_status`, `osc_status`, `host_status`, `reconnect`, `git_status`, `tunnel`, `device_layout`, `notify_gate`, `transfer_plan`, `preflight`. `guard` gains `PolicyRevision` and verdict classes. `ai.rs` is deleted. `tmux_control.rs` stays. |
| `tauminus-app` | New use cases `Projects`, `Workspaces`, `SettingsBook`, `HostLinks`, `Preflight`, `Inventory`, `RuntimeSessions`, `AgentSessions`, `GuardBroker`, `ProjectFiles`, `GitChanges`, `Notifier`. New ports `HostExec`, `StateStore`, `ProjectStore`, `SettingsStore`, `AgentEventSource`, `ScreenModel`, `PreviewHost`. `ai.rs` is deleted. `tmux.rs` is reshaped to attach by key. `files.rs` gains queue states. `forwards.rs` gains probe and port conflict. |
| `tauminus-store` | New `state.rs` (SQLite, `state.db`), `projects.rs` (`projects.json`), `settings.rs` (`settings.json`). `ai.rs` is deleted. `hosts.json` takes a version step that drops `ai_output`, `tmux` and `tmux_tabs` and adds notes and keepalive. |
| `tauminus-ssh` | `SshConnection` gains `exec` with bounded output and a long-lived stdio exec for the journal tail and the guard broker. Forwards gain a preview mode with a Host header check. |
| `tauminus-agents` (new adapter) | Launch plans per agent CLI, capability matrix, hook parsers, journal reader, screen rule sets, headless screen model. Depends on `tauminus-app` and `tauminus-domain`. |
| `tauminus-runtime` (new adapter) | tmux and Herdr inventory commands, parsers of their listings, attach and end commands. Runs through `HostExec`. |
| `tauminus-guard` (new binary crate) | The host helper. Depends on `tauminus-domain` only. Built static for `x86_64` and `aarch64` Linux (musl) and for macOS. |
| `tauminus-ai` | Deleted. |
| `apps/desktop/src-tauri` | New command modules `projects`, `workspace`, `settings`, `links`, `preflight`, `runtime`, `agents`, `guard`, `fs`, `git`, `tunnels`, `preview`, `deps`, `lifecycle`, `diagnostics`. `ai.rs`, `edit.rs` are deleted. `tmux.rs` is replaced by `runtime.rs`. |

ADR 0003's adapter edge list gains: `tauminus-agents` -> `tauminus-cli`; `tauminus-runtime` -> `tauminus-cli`. `deny.toml` gains a ban for the screen model crate outside `tauminus-agents`.

### 3.2 New domain types

All pure, no serde, each with unit tests.

- `Project { id, host: HostRef, path: HostPath, name, origin: ProjectOrigin, order }`. `HostRef` is `Local` or `Saved(HostId)`. `ProjectOrigin` is `Manual`, `Herdr { space }`, `AssignSession`. This computer is `HostRef::Local` and owns the Home project, which cannot be removed and takes no session by default.
- `HostPath` holds a path with its host OS family. `normalise` and `within` compare on directory boundaries: Windows ignores case and treats `/` and `\` alike, POSIX is case sensitive, `~` resolves to the host's home. Cost O(length).
- `RuntimeKind` is `Plain`, `Tmux`, `Herdr`. `RuntimeInstance` is an opaque id per start of a runtime on a host (tmux: server pid and start time). `SessionKey { host, instance, runtime_id }` is the identity of a persistent session. `AgentRef` is the agent CLI's own conversation id and is stored apart.
- `DiscoveredSession { key, name, windows: [{ index, name, start_dir, current_dir }] }` and `Placement` (`Project { id, confirmed }` or `Unassigned { reason }`). `place` scans the host's projects per window and keeps the deepest matching root: O(windows x projects x depth), with at most a few hundred projects per host.
- `AgentSession { key, agent, name, project, activity, result, input_kind, unseen, changed_at, confirmed_at, source, stale }`. `Activity` is Starting, Working, NeedsInput, Idle, Unknown; Cancelling is a view state (ADR 0037). `TurnResult` is Completed, Failed, Cancelled, Interrupted, Unconfirmed, or none.
- `HostStatus { connection, runtime, freshness }`. `Connection` is Connecting, Connected, Reconnecting { attempt, next_try }, NeedsAttention { reason }, Unreachable { since, why }, Disabled. `RuntimeAxis` is Running { version }, NotRunning, NeedsUpdate, CheckFailed. `Freshness` is Live or Cached { at }. `ConnectErrorClass` has the eight classes of 4.3.
- `Tunnel { id, host, kind, bind, listen, destination, project, auto_start }` with three separate facts: `RuleState` (Saved, Active, Error, PortInUse { owner }), `ServiceState` (Answering, NotResponding, NotChecked).
- `DeviceLayout { device, class: Desktop | Phone, sidebar_px, inspector_px, region_pct, open_nodes, pane_ratios }`. Stored per device and class, never synced.
- `PolicyRevision(u64)` and `Verdict` with classes Clean, Ask { findings }, HighImpact { findings }, Unread.

### 3.3 Stores

| File | Holds | Synced | Why this shape |
|---|---|---|---|
| `hosts.json` (exists) | Hosts, groups, forwards, host order | yes | Unchanged pattern: versioned, atomic write, conflict check. |
| `projects.json` (new) | Projects and project order | yes, from `M9-07` | Small and rarely written. Same pattern, so sync and review reuse the engine. |
| `settings.json` (new) | App values that sync, host overrides | yes, from `M9-07` | Same pattern. |
| `state.db` (new, SQLite, WAL) | Workspaces, tabs, pane trees, device layouts, device-only settings, session records, last agent status, seen marks, confirmed mappings, inventory cache, recents | never | Written on every layout or status change. A row update is O(log n). Rewriting a JSON file per change is O(file). Holds no secret, so no cipher. |
| `vault.json`, `history.db`, `recordings/` (exist) | Unchanged | as today | |

Moved out of webview storage: `tauminus.workspaces` (deleted, `M2-02`), `tauminus.theme`, `tauminus.keymap`, `tauminus.sidebar`, `tauminus.updates.*`, vault idle minutes (`M1-10`). After `M1-10` the webview stores nothing under `tauminus.*`.

`state.db` rules: one writer (the backend), schema version in `user_version`, a newer version is refused, an unreadable file is renamed to `state.db.broken-<time>` before a fresh one is made, and the user is told.

### 3.4 Host links, heartbeat and the reconnect ladder

`HostLinks` in `tauminus-app` owns one link per saved host and derives `HostStatus`. The pure machine `reconnect::Ladder` lives in the domain and takes the clock as input.

- Heartbeat: after 5 s of silence the link sends a keepalive request. No answer within 10 s marks the link lost. A connect whose first data does not arrive within 60 s fails.
- Passing faults (network, DNS, timeout, proxy, jump host): retry delay starts at 0.5 s and doubles to a cap of 120 s, with 25% jitter.
- Flap rule: the delay resets only after the link stayed up 60 s. A link that drops sooner continues the ladder from its current step.
- Wake from sleep and a network change probe the live link first. The link is replaced only when the probe fails. A manual Reconnect skips the wait.
- Authentication failure waits 2, 5, then 10 minutes. Host key, unsupported platform and missing permission stop retries and set Needs attention.
- An automatic reconnect uses only credentials that need no prompt (N2). When a prompt is needed the link sets Needs attention with "Sign-in needs you".
- At most 6 connects are in flight per host.
- After each connect the link fetches the host's full state (inventory, session list, journal offset) before it follows changes. Panes reattach after that.

Cost: O(1) per event per host. Memory: one small record per host. Limit: status is as fresh as the heartbeat, so a dead link shows within 15 s.

### 3.5 Runtimes and tmux attach paths

- Inventory: `tmux list-sessions`, `list-windows` and `list-panes` with fixed format strings, run through `HostExec`. Output is bounded at 8 MiB and 20 000 lines.
- Create: `tmux new-session -d` with a generated name, the project folder as start directory and `TAUMINUS_SESSION` in the environment.
- Attach path A, control mode: used when every window of the session has one pane. The existing parser (`tmux_control.rs`) gives raw pane bytes, so OSC status reports and screen rules read the agent's own output. Needs tmux 3.2 or newer.
- Attach path B, plain attach in a PTY: used when a window has several panes or control mode is unavailable. tmux draws its own panes. Status then comes from hooks and the process only (no OSC report and no screen rule), and Explain status says so.
- Reconnect always uses `attach-session` by verified `SessionKey`. `new-session -A` runs only on an explicit open.
- Tabs: one tab per session. One window shows as one pane. Two to four windows show as panes of the tab. More than four show one window with a window bar.
- Herdr: an adapter that lists spaces and sessions through the Herdr command on the host and attaches through its client command in a PTY. ADR 0044 records the licence and protocol check first.

### 3.6 Guard on agent tool calls

- Evaluation order in `Policy`: deny patterns, then built-in rules, then allow patterns. A command that matches deny and allow asks. Each simple command of a line is checked. Cost O(n) over the lexed line within the ADR 0006 budget of 8 x 64 KiB.
- The desktop backend owns the policy and its `PolicyRevision`. A save of host or group guard settings increments it.
- Broker: on a guarded host with an agent session, the desktop opens one exec channel and runs `tauminus-guard broker`. It sends the policy snapshot and revision over stdin and a heartbeat every 5 s. The broker listens on `$XDG_RUNTIME_DIR/tauminus/guard.sock` (or `~/.local/state/tauminus/guard.sock`), mode 0600, owner checked.
- Check: the agent's pre-tool hook runs `tauminus-guard check` with the command, the working directory and `TAUMINUS_SESSION`. The check connects to the socket with a 2 s deadline. The broker evaluates against its snapshot. Clean and revision current: allow. A finding: the broker forwards the request to the desktop and waits for the user's signed answer bound to the request id and the revision. A policy change, a missed heartbeat (15 s), a closed channel or a deadline denies.
- No socket, a crash, a stale revision or any parse error denies with a reason the agent prints. A denied call is never replayed.
- Limits: guarded agents need the desktop connected. Windows hosts have no helper in this EPIC, so agents are unavailable on guarded Windows hosts and the launcher says so. At most 16 held calls per host; the 17th is denied.

### 3.7 Agent status

- `agent_status::apply(state, evidence) -> state` is pure. Evidence carries a source (hook 3, OSC 7501 2, screen rule 1, process 0), a per-source sequence number and a host time.
- A report with a sequence number not above the last applied from the same source is dropped. A live higher source wins. When the process exits the hook loses precedence. Screen rules may set activity and may end a turn as Unconfirmed only. OSC 9, OSC 777 and BEL are weak evidence for Needs input only. Cost O(1) per report.
- Hooks: each launch passes the hook through the CLI's per-run override where one exists. The hook exits at once when `TAUMINUS_SESSION` or `TAUMINUS_AGENT` is unset, so other tools on the host are untouched. It appends one JSON line of at most 4 KiB to `~/.local/state/tauminus/agents/events.jsonl`, mode 0600, with the order, locks and line fields of ADR 0037. A write under 4 KiB with `O_APPEND` is atomic on a local file system.
- Reader: one exec channel per host tails the journal from a stored (generation, offset). The journal is rotated at 8 MiB, on connect or while tailing, and the reader follows the rules of ADR 0037 after a rotation or a gap.
- Screen model: a headless terminal grid per agent pane in the backend, fed from the pump tap. Memory is rows x columns cells with no scrollback, about 160 KiB for 50 x 200. Rule sets are versioned data files with per-host overrides.
- Unseen: `state.db` keeps the last seen result sequence per session on this device.
- Cancel: the UI shows Cancelling while its own request is open. Evidence of the cancel sets Cancelled. After 10 s without evidence the request ends and the last evidenced status returns with the reason. No agent state is inferred from the wait.
- Automatic sends: one gate checks the target's current status at the moment of sending. Needs input, Unknown and cached targets are skipped and reported. The user can confirm one session.

### 3.8 Other mechanisms

| Mechanism | Design | Cost and limit |
|---|---|---|
| PTY backpressure | Unchanged window: pause above 256 KiB unacknowledged, resume below 96 KiB, acks in 64 KiB batches. The screen model reads the same tap and holds no queue. | At most 384 KiB in flight per session, 832 KiB worst case per session. |
| `HostExec` | One port to run an argv on a host with bounded output: a local process for This computer, an SSH exec channel for a saved host. Quoting per OS family in the domain. | Output capped per call (default 1 MiB), deadline per call (default 15 s). |
| Preflight | Fixed probe scripts per OS family through `HostExec`. Results go to the inventory table read by the launcher, Settings and Host tools. | One round trip per probe group, 8 groups. A failed probe is recorded as failed. |
| Palette ranking | Score ladder: label prefix 100, word prefix 60, keyword 50, label substring 40, keyword prefix 30, target substring 20, keyword substring 10, disabled minus 15. | O(commands x query length). No index below 2 000 commands. |
| Agents list order | Group by first match, then unseen first, then oldest start, then id. Recomputed on a status change only. | O(n log n), n in the hundreds. |
| File tree | One listing per opened folder, cached per project until Refresh. Rows are virtualised above 500. A folder shows its first 5 000 entries and the count of the rest. | Listing cap 100 000 entries and 32 MiB of names (ADR 0010). |
| Git status | `git status --porcelain=v2 -z --branch` through `HostExec`, parsed in the domain. Refreshed on opening Changes, after an editor save, after a command ends in a project pane (OSC 133), after an agent turn ends, and by hand. Debounced 500 ms. No watcher runs on the host. | O(output). Cap 20 000 entries and 8 MiB. Diff output above 2 MiB per file shows as "too large". |
| Editor save | The backend checks host policy and write permission before an auto save and again before replacing. It compares size, mtime and a content hash with the last confirmed version, writes a staged file, then renames. | Edit up to 10 MB, read-only up to 100 MB. One write in flight per file. |
| Transfer queue | FIFO with a concurrency setting of 1 to 8. One SFTP session per running transfer on the host's shared connection. Host-to-host copies stream through the desktop. | O(1) scheduling. Throughput bound by the slower link. |
| Tunnel probe | The service is checked by opening one channel to the destination on Start, on a preview load error and by hand. The state reads Not checked until then. | No polling. |
| Port conflict | On `EADDRINUSE` the backend looks up the owner with the OS tool and tries the next 50 ports for a free one. | Owner unknown is shown as unknown. |
| Preview isolation | A child webview made by the backend with no capability and its own data directory. It loads only the loopback address of a Tauminus forward. The forward checks the Host header of every HTTP/1.1 request head. | Head capped at 16 KiB. Other protocols on a preview forward are refused. |
| Notifications | A pure gate with an injected clock: hold a "done" 1.5 s, at most one per session and project every 5 s, drop when the session is on screen, was seen, or was cancelled by the user. The backend raises the OS notification. | O(1) per event. |

### 3.9 IPC surface changes

Removed commands: `ai_settings_get`, `ai_settings_set`, `ai_key_set`, `ai_key_clear`, `ai_ask`, `ai_preview`, `ai_explain` (`M1-04`); `sftp_edit`, `edit_done`, `edits_status` (`M1-05`); `ssh_open` (`M3-06`); `tmux_open`, `tmux_pane_attach`, `tmux_new_window`, `tmux_detach` (`M4-04`); `session_probe` (`M3-02`).

Added command families: `project_*`, `workspace_*`, `layout_*`, `settings_*`, `link_*` (status stream, reconnect, disable), `host_test`, `host_duplicate`, `preflight_*`, `inventory_*`, `runtime_*`, `agent_*`, `guard_*` (approval reply, mode), `fs_*`, `git_*`, `transfer_pause`, `transfer_resume`, `transfer_resolve`, `tunnel_*`, `port_scan`, `preview_*`, `deps_*`, `update_restart`, `lifecycle_*`, `diagnostics_copy`, `known_hosts_*`.

Streams use `Channel` subscriptions: host status, agent sessions, transfers, tunnels, guard requests. Each new command gets its generated `allow-*` permission and the main capability grants only commands the view calls.

### 3.10 Frontend structure

```
apps/desktop/src/
  app/            main.tsx, App.tsx (frame only), commands.ts (command registry), overlays.tsx, device.ts
  design/         tokens.css, components.css, Dialog, Select, Menu, Tooltip, Button, Field, Switch, Pill, Sheet, Toast, icons.tsx, brand.ts
  features/
    sidebar/      tree, rail, flyouts, reorder, row menus
    projects/     project dialog, folder browser, store
    workspace/    layout tree (kept), tabs, panes, launcher, window switcher, workspace store
    terminal/     controller and helpers (kept), cached pane, guard dialogs, suggestions
    hosts/        host store (kept), status, Add host, delete flow
    hosttools/    dialog frame, Hosts, SFTP, Keys and vaults, Tunnels, Terminal tools
    agents/       sessions store, list, status marks, Session info, notifications bridge
    inspector/    container, file tree, Changes, Ports
    editor/       CodeMirror view, save state, previews
    git/          diff tab, line notes
    transfer/     queue
    preview/      preview tab
    settings/     dialog, registry, groups, shortcuts editor, updates
    start/        Start screen, restore banner
    mobile/       phone shell, headers, key row, sheets, gestures
    keymap/ snippets/ recording/ triggers/ complete/ sync/ vault/ forwards/ files/ (stores and logic kept)
  ipc/            bindings.ts, typed clients, fakes
```

Rules: stores are classes read through `useSyncExternalStore`, as today. No state library and no router are added. `AppShell` is split: commands move to `app/commands.ts`, each feature owns its controller. `design/` is the only place that defines a colour, a size token or a primitive. `design/icons.tsx` is the only importer of the icon package.

### 3.11 Deletion map

Line counts come from `wc -l` on `0ac58f0`.

| Path | Lines | Issue |
|---|---|---|
| `crates/tauminus-ai/` | 424 | `M1-04` |
| `crates/tauminus-app/src/ai.rs`, `ai/tests.rs` | 501 + 727 | `M1-04` |
| `crates/tauminus-domain/src/ai.rs`, `ai/tests.rs` | 438 + 270 | `M1-04` |
| `crates/tauminus-store/src/ai.rs` | 95 | `M1-04` |
| `apps/desktop/src-tauri/src/ai.rs` | 222 | `M1-04` |
| `apps/desktop/src/features/ai/AiDialog.tsx`, `ipc/ai.ts`, `ipc/fake-ai.ts`, `e2e/ai.spec.ts` | 474 + 58 + 106 + 116 | `M1-04` |
| `Settings.ai_output`, `vault::AiKey`, `AiSettingsStore`, `AiTransport`, actions `ai.*`, `ai.json` | part | `M1-04` |
| `apps/desktop/src-tauri/src/edit.rs` and its clients | 836 | `M1-05` |
| `apps/desktop/src/app/App.tsx` | 467 | `M1-11` |
| `apps/desktop/src/app/styles.css` tokens and classes | 649 | `M1-07`, `M1-08` |
| `apps/desktop/src/app/icons.tsx` | 120 | `M1-08` |
| `apps/desktop/src/app/shell.ts` | 1,745 | `M1-11` (split), `M9-12` (rest) |
| `apps/desktop/src/app/shell.test.tsx` | 327 | `M1-11` |
| `e2e/layout.spec.ts`, `e2e/screens.spec.ts` | 289 + 151 | `M1-12` (rewritten) |
| `features/workspace/saved.ts`, `saved.test.ts`, `WorkspacesDialog.tsx`, `e2e/workspaces.spec.ts` | 258 + 122 + 118 + 38 | `M2-02` |
| `features/hosts/Sidebar.tsx`, `e2e/hosts.spec.ts` | 469 + 290 | `M2-05` |
| `features/workspace/TabBar.tsx`, `e2e/activity.spec.ts`, `e2e/workspace.spec.ts` | 200 + 40 + 271 | `M2-09` |
| `app/CommandPalette.tsx` | 180 | `M2-12` |
| Theme cycle button and `theme.cycle` | part | `M2-16` |
| Reconnect constants and loop in `features/terminal/controller.ts` (lines 148 to 163 and callers), `session_probe` | about 250 | `M3-02` |
| `features/terminal/ConnectFailure.tsx` | 110 | `M3-03` |
| `features/ssh/ConnectDialog.tsx`, `ssh_open`, action `ssh.connect` | 120 + part | `M3-06` |
| `features/hosts/HostEditor.tsx`, `HostEditor.test.tsx` | 1,103 + 239 | `M3-06`, `M3-09` |
| `Settings.tmux`, `Settings.tmux_tabs`, `domain/ssh.rs` `Tmux`, `TmuxSession`, `src-tauri/src/tmux.rs`, `e2e/tmux.spec.ts` | 205 + 66 + part | `M4-04` |
| `crates/tauminus-app/src/tmux.rs` per-host join logic | 885 (reshaped) | `M4-04` |
| `features/terminal/GuardDialog.tsx`, red pane frame styles | 93 + part | `M6-03` |
| `features/files/FilesView.tsx`, `FilesView.test.tsx`, `e2e/files.spec.ts` | 543 + 120 + 97 | `M8-03` |
| `features/forwards/ForwardsDialog.tsx` | 151 | `M8-08` |
| `features/vault/VaultDialog.tsx` | 889 | `M9-02` |
| `features/snippets/SnippetsDialog.tsx`, `SnippetHosts` grid run | 274 + part | `M9-03` |
| `features/history/HistoryDialog.tsx`, `features/recording/RecordingsDialog.tsx` | 436 + 161 | `M9-04` |
| `features/sync/SyncDialog.tsx`, `SyncDialog.test.tsx` | 541 + 147 | `M9-07` |
| `features/triggers/TriggersDialog.tsx`, `CapturesDialog.tsx` | 497 + 112 | `M9-11` |
| `features/serial/SerialDialog.tsx` (rebuilt on `Dialog`) | 229 | `M9-12` |
| Legacy dialog bridge in `app/` | new, temporary | `M9-12` |
| `docs/feature-parity.md` lines 15 to 167, stale parts of `docs/architecture.md`, `README.md`, `docs/design.md` | part | `M1-03`, `M1-07` |

Kept, despite their age, because the spec names them: Telnet, Serial, Mosh, Zmodem, trzsz, triggers, password fill, broadcast, client imports, cloud inventory, `tauminus-team`, completion specs, recording, sync, password manager references.

---

## 4. Milestones

Each milestone ends in an app a user can use. Until a legacy dialog is replaced, it stays reachable from the palette through the legacy bridge (`M1-11`), which `M9-12` deletes.

### M1 Clear the ground

- Outcome: after this milestone a user can launch into a local terminal inside the new window frame, in the new themes, and reach every existing feature from the palette. The AI assistant and the external editor flow are gone.
- Entry: `main` at `0ac58f0` is green in CI.
- Exit criteria:
  1. `cargo test --workspace`, `pnpm test`, `pnpm e2e` and `cargo xtask ci` pass.
  2. The bindings hold no `ai_*`, `sftp_edit`, `edit_done` or `edits_status` command, and `crates/tauminus-ai` does not exist.
  3. `cargo xtask deps` fails on an adapter edge outside the ADR 0003 list (test).
  4. `state.db`, `projects.json` and `settings.json` are created at first launch and survive a restart. The webview stores no `tauminus.theme`, `tauminus.keymap`, `tauminus.sidebar` key.
  5. `theme-contrast.test.ts` passes on the new tokens. Screens exist at 1440 x 900 and 390 x 844 in both themes.
  6. Spec 7.4 is amended, ADR 0042 is merged, ADR 0013 and 0022 carry their notes.
- Demo script (`M1-13`): launch, see a local shell in the new frame, run `echo ok`, switch theme to Light in the palette, open the legacy Hosts dialog from the palette, restart, see the theme kept.

### M2 Workspace tree and tabs

- Outcome: after this milestone a user can organise work as Host, Project and Tab on This computer and on saved hosts, split panes, find anything in the palette, collapse the sidebar to the rail, and get the last workspace back at launch.
- Entry: M1 exit criteria hold.
- Exit criteria:
  1. A project added on This computer shows in the tree, holds its own tabs, and keeps its selected tab after switching projects (test).
  2. Hosts and projects reorder by drag and by Alt+Up and Alt+Down. This computer stays first (test).
  3. Collapsing any tree node closes no session (test).
  4. Restart restores projects, tabs, pane trees and sizes. With the setting New local terminal, restart opens one local shell (test).
  5. The palette lists groups in fixed order, ranks by the score ladder and keeps a disabled row open with its reason (test).
  6. Every action in the shortcut registry has a handler and a label that matches its binding (test).
  7. `tauminus.workspaces` no longer exists in webview storage.
- Demo script (`M2-17`): add project `~/demo` on This computer, open two shell tabs, split one, maximise and restore a pane, collapse to the rail and open the host flyout, reorder two projects with Alt+Down, restart, see the same tree, tabs and split ratio.

### M3 Hosts and connections

- Outcome: after this milestone a user can add an SSH host through the five steps, see what the host has, pick its default shell, watch its connection on three axes, and keep working through a network drop with cached panes and locked input.
- Entry: M2 exit criteria hold. A scratch `sshd` fixture runs in CI.
- Exit criteria:
  1. Add host reaches Ready only after verification and preflight. Offline and wrong credentials stay on Connection with the form kept (test).
  2. A changed host key blocks and shows both keys (test).
  3. Preflight reports the same shells and versions as `which` and `--version` run by hand on the Linux, macOS and Windows fixtures.
  4. The reconnect ladder follows 3.4 under a fake clock: growth to 120 s, no reset before 60 s up, slow ladder after an authentication failure (test).
  5. With the network cut, tabs stay, the pane shows Cached with its time, input is locked, and the selected tab is the same after reconnect (test).
  6. Delete host lists sessions, tabs, tunnels and transfers and deletes nothing on the machine (test).
  7. No install runs without a click (test).
- Demo script (`M3-13`): add host `dev-box` with quick connect, accept its key, read preflight, choose zsh, open a terminal, cut the network for 30 s, see Reconnecting with attempt and next try, see the pane unlock after reconnect, open Host tools and read the three axes.

### M4 Runtimes and session discovery

- Outcome: after this milestone a user can see the tmux and Herdr sessions of a host, attach them as tabs in the right project, detach without ending them, quit to the tray, and find live sessions attached again at the next launch.
- Entry: M3 exit criteria hold. A tmux fixture and a fake Herdr command run in CI.
- Exit criteria:
  1. Placement passes the path corpus: Windows case and separators, `~`, `/srv/api-v2` against `/srv/api`, confirmed mappings kept after a `cd` (test).
  2. A reinstalled tmux is reported and none of its sessions merges with an old one (test).
  3. Reconnect attaches by verified key and never creates a session (test).
  4. Attaching a session that is already open selects its tab (test).
  5. Closing a tmux tab asks Detach or End. Detach leaves the process running (test).
  6. Quit lists what stops on This computer and what keeps running on hosts. Close goes to the tray by default (test).
  7. A failed scan shows its cause and Retry and is never shown as "no runtime" (test).
- Demo script (`M4-12`): on `dev-box` start `tmux new -s build` by hand in `~/demo`, press Rescan sessions, attach `build` from the tree, detach, quit to the tray, quit for good, launch, see `build` attached again in project `demo`.

### M5 Agents and the Agents list

- Outcome: after this milestone a user can start Claude Code or Codex from New tab on any host, see every agent session of every host in one list with its true status, get a notification when one needs input, and resume a conversation after its session is gone.
- Entry: M4 exit criteria hold. A fake agent CLI that emits hook, OSC 7501 and screen evidence runs in CI. The spike `M5-01` is closed.
- Exit criteria:
  1. A fake agent on a 2-hop ProxyJump host goes Working, Needs input, Completed, each change from an event (test).
  2. A silent agent keeps its last status. A turn seen only by screen rules ends Unconfirmed. An older report from the same source changes nothing (test).
  3. The Needs input count is the same number in the Agents region, the rail badge, the status bar and the palette (test).
  4. A broadcast to 3 sessions, one waiting for a permission answer, sends nothing to that one and reports it skipped (test).
  5. Network cut for 30 s: the agent keeps running in tmux, the session reattaches with the same key, journal events arrive in order (test).
  6. An agent session has no agent forwarding, no password fill offer and no vault secret in its environment (test).
  7. A "done" notification waits 1.5 s and is dropped when the session is on screen (test with a fake clock).
- Demo script (`M5-14`): open New tab on `dev-box`, start the fake agent in tmux, watch Working, answer its permission question in the terminal, watch Completed with the unseen mark, open it from the Agents list, read Explain status, close the tab with Detach, see the row stay.

### M6 Guarded hosts and agent safety

- Outcome: after this milestone a user can run an agent on a production host knowing every shell command it tries is checked, and that a dangerous one waits for the typed host name.
- Entry: M5 exit criteria hold. ADR 0045 is merged.
- Exit criteria:
  1. The 322 dangerous corpus lines, sent through each supported agent's hook on a guarded host, run 0 times without a confirmation (test).
  2. With the broker channel closed, every agent shell call on a guarded host is denied with a reason and none replays on reconnect (test).
  3. A policy change while a call is held invalidates the approval (test).
  4. For each supported agent CLI, an edit to its own settings file does not turn approvals off when Tauminus starts it (test).
  5. Full access is refused on a guarded host and needs the native dialog elsewhere (test).
  6. A typed high-impact command on a `prod` host runs only after the host name is typed (test).
  7. Each tool call, approval and denial is a sealed event written with the vault locked (test).
- Demo script (`M6-11`): tag `dev-box` as `prod`, start the fake agent, let it request `rm -rf /srv/app`, see the held call with the agent's name, type a wrong name (button stays disabled), type `dev-box`, see it run, disconnect the desktop link, see the next call denied.

### M7 Files, editor and Git

- Outcome: after this milestone a user can browse a project's files on any host, edit a file with auto save off production hosts, stage and commit changes, read a diff in its own tab and send line notes to an agent.
- Entry: M5 exit criteria hold (line notes need agent sessions). M6 is needed for the guarded-host save rule.
- Exit criteria:
  1. The file tree lists folders first, moves by keyboard as in 11-R7, and offers no Delete (test).
  2. A pending auto save stays unsaved when the host becomes guarded. A same-size external edit with an unchanged mtime stops a save (test).
  3. Where the transport cannot replace safely, the original and the edits survive and Save as is offered (test).
  4. Opening the same file's diff twice focuses one tab. Closing it returns to the tab the user was on (test).
  5. A commit needs staged files and a message. Viewing a diff runs no write command (test).
  6. A line note reaches the fake agent with its path and line in one send (test).
  7. Files over 10 MB open read-only, over 100 MB show information only (test).
- Demo script (`M7-13`): open project `demo` on `dev-box`, open `README.md` from Files, type a line, see Saving then Saved, open Changes, stage the file, open its diff tab, add a line note, send it to the agent tab, commit with a message.

### M8 Transfers, tunnels and preview

- Outcome: after this milestone a user can copy files between any two hosts with conflicts resolved per file, follow the queue from the status bar, forward a port with a clear view of tunnel and service state, and open the service as a preview tab.
- Entry: M3 exit criteria hold. M7 is needed for the Inspector container. ADR 0046 is merged.
- Exit criteria:
  1. A 1 GiB upload and download match by checksum, and an interrupted transfer resumes (existing test kept).
  2. A conflict without a choice stays pending and copies nothing. Keep both renames past taken names (test).
  3. Adding a job never opens the queue. A lost connection never marks a job complete (test).
  4. A busy port names its owner when known and offers the next free port (test).
  5. "Tunnel running, service not responding" shows as two facts (test).
  6. In the preview view `window.__TAURI__` is undefined and `invoke` of every command and plugin call fails, and no capability matches the pair (window `main`, webview `preview-N`) by webview label or by window label (tests, ADR 0046).
  7. A preview forward refuses a request whose Host header names another address (test).
  8. Closing a preview tab stops no tunnel and no process (test).
- Demo script (`M8-12`): open Host tools, SFTP, copy two files from This computer to `dev-box` where one exists, choose Keep both, watch the queue from the status bar, start a Local tunnel to `dev-box:3000`, see Service not responding, start the fixture server, open the preview tab, close it, see the tunnel still Active.

### M9 Host tools, Settings and updates

- Outcome: after this milestone a user can manage keys, snippets and session logs in Host tools, change any setting in one dialog with App and Host scopes, rebind shortcuts, update the app in two steps and update a host's dependencies, with no old dialog left.
- Entry: M8 exit criteria hold.
- Exit criteria:
  1. No component of the legacy bridge remains, and the deletion map rows up to `M9-12` are gone (scripted search).
  2. A Host override never changes the App value. Removing it brings the App value back (test).
  3. Every setting definition has a registered reader (test).
  4. A shortcut clash names the other command. A rebinding changes label and match together (test).
  5. An app update stops at Ready to restart and lists what the restart affects (test).
  6. A failed dependency check keeps the last known data and never reads Not installed (test).
  7. A history suggestion never shows on fish, zsh or PowerShell, stays out of the buffer and recordings, and sends no Enter (test).
  8. Two devices change one project offline and sync without loss (test).
- Demo script (`M9-13`): unlock the vault in Keys and vaults, generate a key, run a snippet with a variable on an open terminal, export a session log, override scrollback for `dev-box`, rebind Split right and see the label change, check for updates against the fixture feed, reach Ready to restart, choose Later.

### M10 Phone layout

- Outcome: after this milestone a user can use every surface of the app at phone width: four bottom tabs, a terminal with a key row, agent answers as keys, hosts as cards, and Files, Changes, Ports, Transfers and Preview under More.
- Entry: M9 exit criteria hold.
- Exit criteria:
  1. At 390 x 844 the bottom bar shows Terminal, Agents, Hosts, More, and the Agents badge equals the Needs input count (test).
  2. Every action reachable by swipe or long press also has a visible control (test).
  3. Desktop panel sizes never apply to the phone layout, and seen marks are per device class (test).
  4. Ctrl cycles off, once, locked. A key with Ctrl held sends the control byte to the session (test).
  5. An agent question replaces the key row with its answers, and one tap answers (test).
  6. In landscape at 844 x 390 no input or primary button sits under the on-screen keyboard area (test).
  7. No control needs hover. Touch targets are at least 44 px on the phone layout (test).
- Demo script (`M10-10`): at 390 x 844 open Hosts, open `dev-box`, tap project `demo`, type `ls` with the key row, open the tab sheet and switch tab, open Agents, tap the waiting session, answer with a smart key, open More, Files, edit a file, go back.

### M11 Security and performance

- Outcome: after this milestone a user can rely on published budgets and a reviewed security posture: the terminal, editor and lists meet their gates in CI, the guard, vault, IPC and agent paths have a written threat review with fixes, and dependencies are audited.
- Entry: M1 to M10 exit criteria hold.
- Exit criteria:
  1. `docs/benchmarks.md` gates run in CI on the new shell: dropped frames under 5%, input latency under 50 ms at p99, RSS within 50 MB.
  2. Editor gates of ADR 0041 pass in CI.
  3. Tree search stays under 60 ms at 10 000 hosts. The Agents list with 500 sessions regroups under 16 ms (benchmark).
  4. `docs/security-review-v0.6.md` covers the guard helper and broker, the vault, every IPC command family and the agent paths, with each finding fixed or accepted by the owner. No high finding is open.
  5. The capability file grants only commands the view calls, and every command validates and bounds its input (test).
  6. Fuzz targets for the new parsers run 10 minutes each in CI without a crash.
  7. `cargo deny`, REUSE, typos and the workflow checks pass. Every dependency added in this EPIC has its purpose, licence and maintenance note.
  8. The dead-code search of `M11-10` returns 0 hits. The EPIC demo `M11-11` passes on three platforms.
- Demo script (`M11-11`): run the M2 to M10 demos in one session against the fixtures, then the flood benchmark with 4 panes while an agent session and a transfer run, and read the budget report.

---

## 5. Roadmap after the EPIC

Always-on daemon, relay and native phone apps. A Tauminus daemon on the host keeps work going with no client attached. It listens on a unix socket reached through SSH and installs only after the user's yes. A relay, self-hosted or hosted, lets a phone reach hosts behind NAT with end-to-end encryption, pairing by QR code and per-device revocation. iOS and Android apps reuse the phone layout of this EPIC through a mobile composition root. This epic also brings one user on several devices in one session with Take control, agent sleep, settings stored on the host, phone approvals signed by the device key, and push messages that carry only a wake-up. It owes ADRs for the daemon, the relay protocol and the mobile composition root.

Worktrees and the task loop with forge integrations. A Git worktree per task on any host, with the agent and host chosen per worktree and setup commands per project. One prompt fans out to several agents with a compare view. The `tauminus` command lets an agent create worktrees and workers under a grant checked against its parent session. The review loop grows: drafted commit messages and pull requests, issues from GitHub and Linear, failing checks and review comments sent back to the agent, merge and push as reviewed actions, and replay of an agent run with its tool calls on the timeline. Agent tokens in the vault arrive here with the forge tokens.

Chat view and the in-app browser with Design Mode. Each agent session can show a chat view as a second process that resumes the same conversation from structured output, never from the screen. Content is sanitised, links ask, remote images do not load. The preview tab of this EPIC grows into a browser with Design Mode, which sends a picked element's selector, HTML and styles to an agent after showing the payload. A mobile emulator view and PDF preview belong here.

Hub, teams and automations. The Hub serves team vaults on the finished team protocol, with roles, revocation, SSO, provisioning, team session logs, an admin log and admin-enforced guard rules that apply to agents. Live terminal sharing with one controller at a time arrives with it. Automations start supervised agent runs from outside events and schedules, never on a guarded host and never in full access. Export of hosts, groups, snippets and workspaces, vault backup and restore, and private key export ship as the data portability item.

Cloud machines and the hosted offering. A cloud VM per worktree through the user's own cloud command-line tools, with a quota, an expiry, a tag, cleanup of leftovers and a host key pinned from console output. The hosted offering provides the relay with push, the Hub, webhook intake and managed VMs for users who prefer not to run them. Both speak the same protocol as the self-hosted parts, and each hosted part ships with a test that proves it stores only ciphertext.

---

## 6. Coverage

The table below lists the plan's issues. It maps each spec section to the issues whose `spec` field names one of its requirements. A check script confirms that every in-scope requirement ID appears in at least one issue.

| Spec section | Issues |
|---|---|
| 0 Overview | `M1-03`, `M1-11`, `M2-04`, `M10-01`, `M11-11` |
| 1 Object model | `M1-09`, `M2-02`, `M2-03`, `M2-04`, `M4-01`, `M4-02`, `M4-04`, `M4-05`, `M4-11`, `M4-12`, `M5-06`, `M7-10`, `M7-12`, `M8-11`, `M9-02`, `M10-05`, `M11-03` |
| 2.1 Activity now | `M5-02`, `M5-09`, `M6-10` |
| 2.2 Result of the last turn | `M5-02`, `M5-08` |
| 2.3 Status sources | `M4-01`, `M5-01`, `M5-02`, `M5-04`, `M5-05`, `M5-06`, `M5-09`, `M5-10`, `M5-11`, `M5-14` |
| 2.4 Host status | `M1-01`, `M3-03`, `M3-10` |
| 2.5 Other status sets | `M3-03`, `M3-04`, `M7-08`, `M8-02`, `M8-07`, `M9-07`, `M9-10` |
| 3 Launch and Start | `M1-01`, `M1-11`, `M1-13`, `M2-04`, `M2-15`, `M4-09`, `M4-11` |
| 4.1 Managing hosts | `M2-04`, `M2-07`, `M3-06`, `M3-09`, `M3-10` |
| 4.2 Protocols and authentication | `M1-01`, `M3-02`, `M3-06`, `M3-09`, `M3-10`, `M9-12` |
| 4.3 Connection error classes | `M3-02`, `M3-03` |
| 4.4 Add host | `M3-05`, `M3-06`, `M3-07`, `M3-08` |
| 4.5 Preflight | `M3-01`, `M3-04`, `M3-05`, `M3-07`, `M3-11`, `M5-03`, `M5-04`, `M6-05` |
| 4.6 Connecting and watching | `M3-01`, `M3-02`, `M3-03`, `M3-04`, `M3-13`, `M4-03`, `M5-04`, `M10-04` |
| 5 Projects | `M2-02`, `M2-03`, `M2-05`, `M2-07`, `M2-08`, `M2-10`, `M2-17`, `M4-03`, `M4-05`, `M4-07`, `M4-09`, `M7-03` |
| 6.1 Inventory | `M4-02`, `M4-03`, `M4-12` |
| 6.2 Matching | `M2-04`, `M4-02`, `M4-07` |
| 6.3 Unassigned sessions | `M4-06`, `M4-07` |
| 6.4 Session actions | `M4-01`, `M4-04`, `M4-05`, `M4-06`, `M4-08`, `M5-11` |
| 7.1 Tabs and panes | `M2-04`, `M2-09`, `M2-10`, `M4-01`, `M4-08`, `M6-03` |
| 7.2 Launcher | `M1-01`, `M2-11`, `M3-11`, `M5-07`, `M7-10`, `M8-11`, `M10-04` |
| 7.3 Local terminal shortcut | `M2-01`, `M2-04`, `M9-08` |
| 7.4 Sidebar and Inspector | `M1-01`, `M2-05`, `M2-06`, `M2-07`, `M2-12`, `M2-13`, `M2-17`, `M5-08`, `M7-03`, `M8-09` |
| 7.5 Saving the layout | `M1-02`, `M1-09`, `M2-02`, `M2-14`, `M2-17`, `M4-09`, `M4-11`, `M10-02` |
| 7.6 Command palette | `M2-01`, `M2-12`, `M11-05` |
| 8 Terminal | `M2-09`, `M2-10`, `M2-16`, `M3-11`, `M3-12`, `M5-10`, `M5-13`, `M6-03`, `M11-02`, `M11-06` |
| 9.1 Running agents | `M3-04`, `M5-01`, `M5-03`, `M5-04`, `M5-05`, `M5-06`, `M5-07`, `M5-09`, `M5-13`, `M6-07`, `M6-10`, `M7-11`, `M7-12`, `M10-05`, `M11-03` |
| 9.2 Agents list | `M1-07`, `M4-04`, `M5-06`, `M5-08`, `M5-14`, `M10-06`, `M11-03`, `M11-05` |
| 10 Lifecycle | `M1-11`, `M2-15`, `M4-03`, `M4-04`, `M4-08`, `M4-09`, `M4-10`, `M4-12`, `M5-09`, `M5-14` |
| 11 Files and editor | `M1-05`, `M7-01`, `M7-02`, `M7-03`, `M7-04`, `M7-05`, `M7-06`, `M7-07`, `M7-13`, `M11-04`, `M11-05` |
| 12 Git changes and diff | `M7-01`, `M7-08`, `M7-09`, `M7-10`, `M7-11`, `M7-12`, `M7-13` |
| 13.1 Transfers | `M8-02`, `M8-03`, `M8-04`, `M8-05`, `M8-06`, `M10-08`, `M10-09` |
| 13.2 Transfer queue | `M8-01`, `M8-02`, `M8-04`, `M8-05`, `M8-06`, `M8-12`, `M9-06` |
| 14.1 Tunnels | `M8-01`, `M8-07`, `M8-08`, `M8-09`, `M8-12` |
| 14.2 Services and preview | `M8-07`, `M8-09`, `M8-10`, `M8-11`, `M8-12` |
| 14.3 Preview isolation | `M7-07`, `M8-01`, `M8-10`, `M11-01`, `M11-06` |
| 15 Snippets, autocomplete, broadcast | `M5-13`, `M9-01`, `M9-03`, `M9-05`, `M11-08` |
| 16 History, logs, recording | `M6-09`, `M9-04`, `M9-06`, `M11-08` |
| 17 Activity and notifications | `M5-10`, `M5-12`, `M8-05`, `M9-11` |
| 18.1 Keys and identities | `M3-06`, `M3-09`, `M3-10`, `M9-02` |
| 18.2 Vault, sync | `M1-02`, `M1-10`, `M6-08`, `M9-01`, `M9-02`, `M9-07`, `M11-08` |
| 20 Import | `M3-08` |
| 21 Host tools | `M3-09`, `M8-03`, `M8-05`, `M8-08`, `M9-03`, `M9-04`, `M9-12`, `M9-13`, `M10-08`, `M10-09` |
| 22.1 Settings structure | `M1-07`, `M2-16`, `M3-11`, `M4-10`, `M5-07`, `M5-12`, `M8-02`, `M9-06`, `M9-08`, `M9-11`, `M9-12` |
| 22.2 Settings scope | `M1-02`, `M1-10`, `M1-13`, `M2-01`, `M2-12`, `M2-16`, `M3-11`, `M9-06`, `M9-08`, `M9-13` |
| 22.3 Updates | `M3-01`, `M3-05`, `M9-09`, `M9-10`, `M9-13` |
| 23 Desktop and mobile | `M1-12`, `M10-01`, `M10-02`, `M10-03`, `M10-04`, `M10-05`, `M10-06`, `M10-07`, `M10-08`, `M10-09`, `M10-10` |
| 24 Interaction and accessibility | `M1-07`, `M1-08`, `M1-11`, `M1-12`, `M2-05`, `M2-06`, `M2-07`, `M2-08`, `M2-09`, `M2-11`, `M2-13`, `M2-14`, `M4-06`, `M4-07`, `M5-10`, `M5-11`, `M7-03`, `M7-05`, `M7-09`, `M9-05`, `M9-08`, `M9-12`, `M10-03`, `M10-07`, `M10-09`, `M11-02`, `M11-10` |
| 25 Rules everywhere | `M1-04`, `M1-06`, `M1-09`, `M3-01`, `M3-03`, `M3-05`, `M3-10`, `M3-12`, `M4-08`, `M4-10`, `M5-02`, `M5-07`, `M6-01`, `M6-02`, `M6-03`, `M6-05`, `M6-09`, `M6-10`, `M6-11`, `M7-02`, `M7-04`, `M7-06`, `M7-08`, `M7-13`, `M8-04`, `M11-01`, `M11-06`, `M11-07`, `M11-09`, `M11-10`, `M11-11` |
| 27 Agent modes and safety | `M5-03`, `M5-06`, `M5-09`, `M5-13`, `M6-01`, `M6-02`, `M6-04`, `M6-05`, `M6-06`, `M6-07`, `M6-08`, `M6-09`, `M6-10`, `M6-11`, `M11-01`, `M11-07`, `M11-08` |
| 31 Services (31-R1 only) | `M11-11` |

Check result: 435 requirement IDs in requirements.md, 0 in-scope IDs without an issue, 65 IDs deferred in full and listed below.

### Requirements deferred on purpose

Issue [#233](https://github.com/KKloudTarus/tauminus/issues/233) tracks each of these one by one, with its spec text.

| Requirement | Reason | Where it goes |
|---|---|---|
| 1-R8, 26-R1 to 26-R9 | Worktrees and orchestration are a separate product step. | Worktrees and the task loop |
| 10-R3 to 10-R6 | Several devices in one session need the relay and a runtime with client roles. One desktop is the only client in this EPIC. | Daemon, relay and phone apps |
| 10-R10 | Agent sleep is scheduled with the daemon work. Off by default, so its absence changes nothing. | Daemon, relay and phone apps |
| 12-R7 | Merge, push and conflict resolution need the review flow. Conflicted files show in Changes with an alert (`M7-09`, `M7-10`). | Worktrees and the task loop |
| 14.3-R3, 14.3-R4 | Design Mode and the emulator view. | Chat view and browser |
| 14.3-R5 (PDF part) | Images and Markdown ship in `M7-07`. PDF needs a renderer decision. | Chat view and browser |
| 15-R4 (paths part) | ADR 0023 runs nothing on a host to complete a word. Commands, arguments, history and snippets ship. | Roadmap, Later |
| 16-R4 (import and notes part) | Search, bookmarks and export ship (`M9-04`). | Hub, teams and automations |
| 16-R5 | The sealed events exist after `M6-09`. The timeline view is part of agent-run replay. | Worktrees and the task loop |
| 16-R6 | No team log exists before the Hub. | Hub, teams and automations |
| 18.1-R2 (private key part), 18.2-R7, 18.2-R1 (lock by policy) | Not in the UI reference and without a roadmap version. | Hub, teams and automations |
| 19-R1 to 19-R12 | All need the Hub or the relay. Share session shows disabled with its reason. | Hub, teams and automations |
| 20-R2 (field mapping for file imports), 20-R4 | SSH config import has a preview (`M3-08`). Other imports keep their report. Export is unscheduled before the Hub. | Hub, teams and automations |
| 22.1-R3 (language) | No translation exists. A setting without a reader does not ship. | Daemon, relay and phone apps |
| 22.2-R2 | Needs a process on the host. Default runtime and rule overrides are host-scope settings on the device here. | Daemon, relay and phone apps |
| 23-R7 (voice, device file picker), 23-R8, 23-R9, 23-R10 | Need the native apps. | Daemon, relay and phone apps |
| 27-R9 | Tauminus stores and copies no agent token in this EPIC, so the rule holds by absence. | Worktrees and the task loop |
| 28, 29, 30, 31-R2 to 31-R11 | Later epics. | section 5 |

### Requirements satisfied without a later epic

| Requirement | How this EPIC satisfies it |
|---|---|
| 0-R2, 23-R1 to 23-R6, 23-R11 | The phone layout is a responsive layout of the desktop webview. It is tested at 390 x 844 and is the layout the native apps will load. |
| 25.8, A1 | Tauminus starts an agent only from New tab. No orchestration exists. |
| 27-R4 (phone part) | The held-call dialog works at phone width. Approval from a paired phone needs the relay. |
| 27-R11 | `@skill` is typed into the agent's own CLI in the terminal pane. |
| 31-R1 | No feature of this EPIC calls a service. `M11-11` runs with the network limited to the fixtures. |
| 4.1-R3 | Groups, tags and inheritance stay in the model and are edited in Host tools. The sidebar shows a flat list by the owner's decision. Frequent hosts on the rail are the hosts that have projects. |
