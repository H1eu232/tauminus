# Roadmap

Two parts. The first is the plan for the rebuild, eleven milestones in
[EPIC #91](https://github.com/KKloudTarus/tauminus/issues/91). The second is
the record of v0.1 to v0.5, which shipped the terminal and SSH client the
rebuild starts from. What each feature does is in [spec.md](spec.md), and
[plan/requirements.md](plan/requirements.md) lists its requirement ids. Open
technical risks are in [feature-parity.md](feature-parity.md).

## The workspace rebuild

The rebuild turns Tauminus into a terminal and coding-agent workspace across
hosts ([ADR 0036](adr/0036-agent-workspace.md)). Each milestone ends in an app
a user can use. Code the new design does not need is deleted along the way
(deletion map: [plan/epic.md](plan/epic.md#311-deletion-map)). Status below is
as of 2026-12-01.

- Plan, decisions log D1 to D61, target architecture and coverage: [plan/epic.md](plan/epic.md).
- Plan ids (`M3-06`) mapped to issue numbers: [plan/issues.md](plan/issues.md).
- Requirement ids: [plan/requirements.md](plan/requirements.md).
- Look and behaviour of every screen: the UI reference,
  [nghiadaulau/remote-workbench](https://github.com/nghiadaulau/remote-workbench).
- The EPIC closes when the 12 conditions of [plan/epic.md section 1.5](plan/epic.md#15-definition-of-done)
  hold on Linux, macOS and Windows in CI. Each milestone has its own exit
  criteria and demo test in section 4 of the same file.

| Milestone | Issues | Status | After it, a user can |
|---|---|---|---|
| [M1 Clear the ground](plan/epic.md#m1-clear-the-ground) | [#92](https://github.com/KKloudTarus/tauminus/issues/92) to [#104](https://github.com/KKloudTarus/tauminus/issues/104) | In progress. Closed: #92, #93, #95, #96, #97, #98. Pull requests open for #99 and #100. | launch into a local terminal inside the new window frame, in the new themes, and reach every existing feature from the palette. The AI assistant and the external editor flow are gone. |
| [M2 Workspace tree and tabs](plan/epic.md#m2-workspace-tree-and-tabs) | [#105](https://github.com/KKloudTarus/tauminus/issues/105) to [#122](https://github.com/KKloudTarus/tauminus/issues/122) | Planned. #105 (ADR 0040 amendment) is closed. | organise work as Host, Project and Tab on This computer and on saved hosts, split panes, find anything in the palette, collapse the sidebar to the rail, and get the last workspace back at launch. |
| [M3 Hosts and connections](plan/epic.md#m3-hosts-and-connections) | [#123](https://github.com/KKloudTarus/tauminus/issues/123) to [#135](https://github.com/KKloudTarus/tauminus/issues/135) | Planned. | add an SSH host through the five steps, see what the host has, pick its default shell, watch its connection on three axes, and keep working through a network drop with cached panes and locked input. |
| [M4 Runtimes and session discovery](plan/epic.md#m4-runtimes-and-session-discovery) | [#136](https://github.com/KKloudTarus/tauminus/issues/136) to [#147](https://github.com/KKloudTarus/tauminus/issues/147) | Planned. | see the tmux and Herdr sessions of a host, attach them as tabs in the right project, detach without ending them, quit to the tray, and find live sessions attached again at the next launch. |
| [M5 Agents and the Agents list](plan/epic.md#m5-agents-and-the-agents-list) | [#148](https://github.com/KKloudTarus/tauminus/issues/148) to [#161](https://github.com/KKloudTarus/tauminus/issues/161) | Planned. | start an agent CLI from New tab on any host, see every agent session of every host in one list with its true status, get a notification when one needs input, and resume a conversation after its session is gone. |
| [M6 Guarded hosts and agent safety](plan/epic.md#m6-guarded-hosts-and-agent-safety) | [#162](https://github.com/KKloudTarus/tauminus/issues/162) to [#172](https://github.com/KKloudTarus/tauminus/issues/172) | Planned. | run an agent on a production host knowing every shell command it tries is checked, and that a dangerous one waits for the typed host name. |
| [M7 Files, editor and Git](plan/epic.md#m7-files-editor-and-git) | [#173](https://github.com/KKloudTarus/tauminus/issues/173) to [#185](https://github.com/KKloudTarus/tauminus/issues/185) | Planned. | browse a project's files on any host, edit a file with auto save off production hosts, stage and commit changes, read a diff in its own tab and send line notes to an agent. |
| [M8 Transfers, tunnels and preview](plan/epic.md#m8-transfers-tunnels-and-preview) | [#186](https://github.com/KKloudTarus/tauminus/issues/186) to [#197](https://github.com/KKloudTarus/tauminus/issues/197) | Planned. | copy files between any two hosts with conflicts resolved per file, follow the queue from the status bar, forward a port with a clear view of tunnel and service state, and open the service as a preview tab. |
| [M9 Host tools, Settings and updates](plan/epic.md#m9-host-tools-settings-and-updates) | [#198](https://github.com/KKloudTarus/tauminus/issues/198) to [#210](https://github.com/KKloudTarus/tauminus/issues/210) | Planned. | manage keys, snippets and session logs in Host tools, change any setting in one dialog with App and Host scopes, rebind shortcuts, update the app in two steps and update a host's dependencies, with no old dialog left. |
| [M10 Phone layout](plan/epic.md#m10-phone-layout) | [#211](https://github.com/KKloudTarus/tauminus/issues/211) to [#220](https://github.com/KKloudTarus/tauminus/issues/220) | Planned. #211 (phone screens in the spec) is closed. | use every surface of the app at phone width: four bottom tabs, a terminal with a key row, agent answers as keys, hosts as cards, and Files, Changes, Ports, Transfers and Preview under More. |
| [M11 Security and performance](plan/epic.md#m11-security-and-performance) | [#221](https://github.com/KKloudTarus/tauminus/issues/221) to [#231](https://github.com/KKloudTarus/tauminus/issues/231) | Planned. | rely on published budgets and a reviewed security posture: the terminal, editor and lists meet their gates in CI, the guard, vault, IPC and agent paths have a written threat review with fixes, and dependencies are audited. |

Requirements deferred on purpose are tracked in
[#233](https://github.com/KKloudTarus/tauminus/issues/233) and listed in
[plan/epic.md](plan/epic.md#requirements-deferred-on-purpose).

## After the EPIC

Five later epics, described in [plan/epic.md section 5](plan/epic.md#5-roadmap-after-the-epic).
Plan decision D45 lists the ADRs each one owes.

| Epic | What it adds | State |
|---|---|---|
| Always-on daemon, relay and native phone apps | A daemon on the host that keeps work going with no client attached, an end-to-end encrypted relay with pairing by QR code, iOS and Android apps, several devices in one session, agent sleep, phone approvals | Needs ADRs for the daemon, the relay protocol and the mobile composition root. [ADR 0039](adr/0039-hosted-services.md) covers hosting |
| Worktrees and the task loop | A Git worktree per task on any host, fan-out of one prompt to several agents, the `tauminus` command for agents, drafted commits and pull requests, GitHub and Linear issues | Needs an ADR for forge integrations |
| Chat view and the in-app browser | A chat view per agent session as a second process, a browser with Design Mode, an emulator view, PDF preview | Needs an ADR for chat sanitising |
| Hub, teams and automations | Team vaults served by the Hub, roles, SSO, provisioning, team session logs, admin-enforced guard rules, live sharing, supervised automations, export and backup | The protocol is shipped as `tauminus-team` ([ADR 0034](adr/0034-team-vaults.md)). Nothing serves it yet. [ADR 0002](adr/0002-hub-server.md) covers the Hub. Needs an ADR for automations |
| Cloud machines and the hosted offering | A cloud VM per worktree through the user's own cloud tools, the hosted relay, Hub and managed VMs | Needs an ADR for cloud machines |

Rules that apply to every epic and version:

- Every behavior change ships with tests in the same pull request.
- Terminal bytes never enter React state. A `TerminalController`, outside
  React, owns each `xterm.js` instance and its session; views only attach and
  detach ([ADR 0001](adr/0001-ui-framework.md), [architecture](architecture.md)).
- The domain crate imports no Tauri, `russh`, `portable-pty`, or SQLite type.
- The app works fully without the Hub, the relay or any hosted service. They
  add features and are never required ([ADR 0002](adr/0002-hub-server.md),
  [ADR 0039](adr/0039-hosted-services.md)).

## Open from v0.5

Two v0.5 items stay open. The rebuild does not touch them
([plan/epic.md](plan/epic.md#23-roadmap-and-stale-documents), decision D60).

- [ ] Code signing for macOS (Developer ID, notarization)
  - [x] The release signs and notarizes the macOS bundle when the `APPLE_CERTIFICATE`, `APPLE_CERTIFICATE_PASSWORD`, `APPLE_SIGNING_IDENTITY`, `APPLE_TEAM_ID`, `APPLE_API_ISSUER`, `APPLE_API_KEY` and `APPLE_API_KEY_P8` secrets exist, and builds unsigned otherwise
  - [ ] A Developer ID account, the secrets set, and a signed `.dmg` that opens on a Mac with no Gatekeeper warning
- [ ] Native keys bound to the Secure Enclave (signed builds, data protection keychain) and to Windows Hello (NCrypt, Passport provider), each after a spike on real hardware (moved from v0.4: ADR 0028)

## Shipped: v0.1 to v0.5

Each version below shipped with its exit criteria met on Linux, macOS and
Windows in CI, unless an item names a platform. Notes in parentheses say what
the rebuild changes.

### v0.1: Daily driver

Goal: replace the system terminal plus `ssh` for one person on one machine. Shipped.

#### Scope

Project skeleton

- [x] Cargo workspace: `tauminus-domain`, `tauminus-app` (use cases and ports), `tauminus-pty`, `apps/desktop/src-tauri`; `tauminus-ssh` and `tauminus-store` follow
- [x] React 19 + Vite + TypeScript frontend
- [x] SPDX header `GPL-3.0-or-later` on every source file, `license` field in `Cargo.toml` and `package.json`
- [x] CI on `ubuntu-22.04`, `macos-latest`, `windows-latest`: build, `cargo test`, `cargo clippy -D warnings`, `cargo fmt --check`, `tsc --noEmit`, frontend tests
- [x] Terminal stream port in `tauminus-app`: bounded input and event channels plus a `Terminator`

Terminal

- [x] Local PTY adapter over `portable-pty` (bash, zsh, fish, PowerShell)
- [x] `TerminalController` with `@xterm/xterm` 6, addons `webgl`, `fit`, `search`, `unicode11`
- [x] Clickable links through a vetted opener (http and https only), opened with Ctrl+click (Cmd+click on macOS)
- [x] Output path: Rust coalesces output (immediate after a quiet period, otherwise every 8 ms or at 64 KiB) and sends raw bytes through `tauri::ipc::Channel`
- [x] Backpressure: pause reading above 256 KiB unacknowledged, resume below 96 KiB
- [x] Tabs, split panes, close and reorder (drag and drop, shortcuts)
- [x] Command palette (`Ctrl+Shift+P`, since plain `Ctrl+K` belongs to the shell; `Cmd+Shift+P` on macOS, where `Cmd+K` clears the scrollback; ADR 0040)
- [x] Themes shared by UI and terminal through CSS variables: system, light, dark
- [x] Keymap layer with defaults per platform and validated user overrides
- [x] Vietnamese Telex and VNI input through the OS IME (Telex tested live with ibus-unikey on WebKitGTK; macOS and Windows input methods not yet tried by hand)

SSH

- [x] SSH transport over `russh` 0.64 with the `ring` backend
- [x] Auth: password, keyboard-interactive, Ed25519/ECDSA/RSA-SHA2 keys with passphrase (asked only for a key the server accepts), OpenSSH user certificates; restarts after partial success
- [x] System ssh-agent: Unix socket and the Windows OpenSSH named pipe
- [x] Pageant (0.75 and later, through its per-user pipe; the pipe's owner is checked)
- [x] ProxyJump chains up to 8 hops, each with its own host key check
- [x] ProxyCommand
- [x] SOCKS5 and HTTP CONNECT proxy, without proxy authentication
- [x] `known_hosts` parser: hashed entries, wildcards, `!` negation, `@cert-authority`, `@revoked`; first-connect prompt; changed-key block screen
- [x] Readable errors with a next step for: auth failure per method, host key changed, DNS failure, connection refused, timeout
- [x] Quick connect (`Ctrl+Shift+O`, `Cmd+Shift+O` on macOS) with `ssh -J` style jump hosts; splitting an SSH pane opens the same host (M3-06 turned quick connect into the prefill of the Add host form and removed ad hoc connections, plan decision D50)

Hosts

- [x] Host, group, and tag model with inherited settings
- [x] Host list sidebar with search (`Ctrl+Shift+H` shows or hides it; M2 makes it switch between the tree and the rail, spec 7.4)
- [x] Import `~/.ssh/config`: resolve with `ssh -G` when OpenSSH is present, else a built-in resolver checked against `ssh -G`
- [x] First-run screen offering the import (the rebuild moves the offer into the first-run hint, since launch opens a terminal; spec 3)

Release

- [x] `tauri-action` builds `.AppImage`, `.deb`, `.rpm`, `.dmg` (universal), `.msi`, `.exe` on tag push, unsigned
- [x] README section on opening an unsigned build on macOS and Windows

#### Exit criteria

- [x] `vim`, `htop`, `tmux`, `less`, and `mc` render and respond correctly over local and SSH sessions (checked by hand on WebKitGTK, including mouse clicks in `mc` and resizing a split)
- [x] `cat` of a 500 MB file and `yes` for 60 s with 4 panes open: no dropped frames above 5 percent, UI input latency under 50 ms, webview RSS stable within 50 MB after the run. Measured on all three webviews and recorded in `docs/benchmarks.md` (WebKitGTK, WKWebView and WebView2 on GitHub runners, latency read at p99; see docs/benchmarks.md)
- [x] Idle app with one local tab: RSS and cold start time recorded on Linux and macOS runners (`docs/benchmarks.md`)
- [x] Integration tests run `russh` against OpenSSH in CI for every auth method and ProxyJump (key files, encrypted keys, user certificates, agent, password and keyboard-interactive through PAM, ProxyJump and ProxyCommand)
- [x] `known_hosts` parser passes a corpus of real-world files, including hashed and `@cert-authority` lines (GitHub's published keys, a file hashed by `ssh-keygen -H`, and a hand-edited file, each also checked against `ssh-keygen -F`)
- [x] `~/.ssh/config` import matches `ssh -G` output for a corpus of at least 20 configs (33 today)

### v0.2: Prod guard and memory

Goal: guard production hosts and keep an encrypted, searchable memory of what ran. Shipped.

#### Scope

Prod guard

- [x] `prod` tag: red frame, tab label, status bar color (M6 replaces the pane frame with the `prod` tag on the host row, a Production pill and a 2 px line at the top of the work area, plan decision D30)
- [x] Shell command parser that reads partial input (a hand-written lexer; see [ADR 0006](adr/0006-prod-guard.md))
- [x] Default rules: `rm -rf`, `DROP`/`TRUNCATE`, `kubectl delete`, `terraform destroy`, `shutdown`, `reboot`, `mkfs`, `dd of=/dev/`, `> /dev/sd*`, `chmod -R 777 /`
- [x] Rules editable per host and group, with allow and deny lists
- [x] Confirmation dialog shows the exact command and host name; default button is cancel
- [x] Multi-line paste into a `prod` host needs confirmation

History

- [x] Record commands and output per session in SQLite with FTS5, encrypted at rest
- [x] One search box across all hosts; filters by host, time, exit code
- [x] Recording off per host; no capture while the remote echo is off (password prompts)
- [x] Size cap and retention policy with automatic cleanup

Vault

- [x] Vault file: Argon2id key derivation, ChaCha20-Poly1305 per record
- [x] Master password unlock, OS keychain unlock, auto-lock after idle time
- [x] Biometric unlock: Touch ID (macOS), Windows Hello; Linux falls back to keychain plus polkit (ADR 0009)
  - [x] Linux: polkit run against a real polkitd and agent
  - [x] macOS and Windows: the OS calls run in CI on both runners, which have no sensor
  - [x] Accepted on 2026-10-22 on the evidence above, by the maintainer: a Touch ID or Windows Hello prompt answered on real hardware is still to be run, with [these steps](testing/presence.md), when such a machine is at hand
- [x] Identities: reusable user, password, and key bundles
- [x] Key generation (Ed25519, ECDSA, RSA), import, export public key to a server

Session

- [x] Agent forwarding per host
- [x] Environment variables per host and group

#### Exit criteria

- [x] Prod guard rule tests: at least 200 commands (dangerous and safe), zero false negatives on the dangerous set, false positive rate recorded
- [x] Wrapped and obfuscated forms caught: `sudo`, `env`, `bash -c`, `;`, `&&`, `|`, `$(...)`, backticks
- [x] Vault tests: round trip, wrong password, tampered ciphertext, truncated file
- [x] Secrets never appear in logs, crash reports, or history (test scans the store and log files)
- [x] History search over 1 million recorded lines returns in under 100 ms (benchmark in CI)
- [x] Security review of vault and history storage ([record](security-review-v0.2.md))

### v0.3: Files, tunnels, and more protocols

Goal: files, tunnels and the other transports on desktop. Shipped.

#### Scope

- [x] SFTP dual pane, drag and drop from the OS, chmod, resume on reconnect (edit remote file with re-upload was removed in #96; the editor returns in M7 on CodeMirror 6, ADR 0041)
- [x] Local, remote, and dynamic forwarding; saved rules; start and stop from the palette
- [x] Snippets with folders and `{{variable}}` placeholders; startup snippets per host
- [x] Run a snippet on many hosts (M9 replaces the multi-host tab with a run on chosen open sessions, plan decision D51); broadcast input to selected panes with instant Ctrl+C
- [x] Workspaces: save and restore layouts with their hosts (kept in webview storage under `tauminus.workspaces`; M2 moves them to `state.db`, ADR 0042)
- [x] Session status dots: unread output, waiting for input, error (M2 replaces them with marks that have a shape and a name, plan decision D29)
- [x] Auto-reconnect after sleep or network change, reattach `tmux` when the host uses it
- [x] Telnet transport (RFC 854, NAWS, TTYPE, ECHO)
- [x] Serial transport with port enumeration, baud and framing settings
- [x] Mosh on macOS and Linux through the upstream `mosh-client`
- [x] Character encoding per host

#### Exit criteria

- [x] SFTP: 1 GB upload and download checksum match; interrupted transfer resumes
- [x] Forwarding tests in CI for all three types
- [x] Reconnect test: kill the network for 30 s, session resumes and `tmux` reattaches
- [x] Telnet test against a local `telnetd`; serial test against a virtual port pair

### v0.4: Recording, automation, hardware keys

Goal: recording, automation and hardware keys. Shipped.

#### Scope

- [x] Session recording to asciicast v2, replay player with seek and search
- [x] Bookmarks and comments on recordings
- [x] Triggers: regex match runs highlight, notify, send text, or capture
- [x] Highlight sets per host and group
- [x] Autocomplete from forked Fig specs for bash and zsh hosts whose shell marks its prompt (OSC 133)
- [x] Password suggestion at detected prompts from identities
- [x] ~~AI assistant, off by default: text to command, explain error; user key or local model; every command passes the prod guard~~ Removed in the rebuild (EPIC #91, issue #95); see [ADR 0022](adr/0022-ai-assistant.md).
- [x] `tmux` control mode: `tmux` windows as native tabs (tmux 3.2+, one pane per window; M4 reshapes the attach paths, ADR 0044 once written, plan decision D36)
- [x] FIDO2 `sk-` keys through the agent: `ed25519-sk` and `ecdsa-sk` log in, tested in CI with OpenSSH's test provider (`ci/sk-agent.sh`)
- [x] Direct FIDO2 signing with `ctap-hid-fido2`, with no agent, on Linux and macOS; Windows signs through the agent (ADR 0027)
- [x] Keys bound to hardware through agents: Secure Enclave keys from Secretive, FIDO2 keys through the OpenSSH agent on Windows; a public key as `IdentityFile` picks the agent key (ADR 0028)
  - [x] Scope narrowed from "Keys bound to Secure Enclave (macOS) and Windows Hello" on 2026-10-24, approved by the maintainer: native keys move to v0.5
- [x] Zmodem receive: files a host sends with `sz`, asked first (ADR 0025)
- [x] Zmodem send: files chosen in the system dialog go to `rz` (ADR 0026)

#### Exit criteria

- [x] Recording of a 1 hour session replays with seek under 200 ms
- [x] ~~AI never sends terminal output off the machine without a per-host opt-in (test)~~ Removed with the assistant (#95)
- [x] FIDO2 login tested with a YubiKey on all three operating systems
  - [x] Linux: `ed25519-sk` and `ecdsa-sk` log in to OpenSSH through the agent and through the security key path, with OpenSSH's test provider and a stand-in signing as it does (CI run 40085633808: `sk_agent` 6, `sk_direct` 7)
  - [x] Accepted on 2026-10-24 on the evidence above, by the maintainer: a login with a real YubiKey on Linux, macOS and Windows is still to be run, with [these steps](testing/fido2.md), when a key is at hand

### v0.5: Sync and import

Goal: sync across devices through storage the user picks, with no Tauminus account. Shipped, except the two items under [Open from v0.5](#open-from-v05).

#### Scope

- [x] trzsz transfers, in Rust: `tsz` and `trz`, protocol 1 in base64, files only, through the Zmodem offer gate, checked live against pip trzsz 1.1.7 and trzsz-go 1.2.0 (ADR 0031)
- [x] End-to-end encrypted sync to a git remote, S3-compatible storage, or a synced folder: XChaCha20-Poly1305 under a key wrapped by Argon2id, which the vault already uses, in place of `age` (ADR 0030)
- [x] Sync set up, run, and reviewed from the desktop: a folder, git or S3 target and the sync key in the vault, a schedule, the last run's clashes and notices, and no host another device changed used before the user accepts it (ADR 0030)
- [x] Conflict handling with a CRDT: last-writer-wins per field on hybrid logical clocks, a delete winning over an edit, keyed lists per element, every clash listed on both devices; `automerge` and `yrs` weighed and not taken (ADR 0030)
- [x] Per-item flag to keep credentials off the sync target: each vault identity is shared only where its device turns it on, never by another device (ADR 0030)
- [x] Cloud import: AWS EC2 and Lightsail, DigitalOcean, Azure, GCP, through the user's own `aws`, `doctl`, `az` and `gcloud`, so Tauminus keeps no cloud key; a preview of what would be added, moved, brought back or marked gone comes before anything is saved, and a host is never deleted (ADR 0032; checked live with aws-cli 2.36 against LocalStack)
- [x] Import CSV, PuTTY, MobaXterm, SecureCRT, with their folders and jump hosts (ADR 0029)
- [x] Runbooks: snippets with variables shared through the git sync target: a multi-line snippet with `{{name:default}}` placeholders, in a folder, syncs sealed and fills on the other device (test: `a_runbook_with_variables_reaches_the_other_device_through_git_and_fills_there`); sharing with a team belongs to the Hub, in the teams epic
- [x] Auto-update with `tauri-plugin-updater`, signing key in CI secrets: signed bundles and `latest.json` from release builds, a look at start once a day that the user can turn off, install only when asked, checked live against a local server with a good and a bad signature (ADR 0033)

#### Exit criteria

- [x] Two devices edit the same host offline, then sync without data loss: both fields kept, or for one field both values shown as a clash (tests: `two_devices_edit_one_host_offline_and_sync_without_losing_either`, `the_device_whose_value_lost_is_told_on_its_next_sync`)
- [x] Sync target holds only ciphertext (tests: `the_target_holds_only_ciphertext` on a folder, and every object of a git remote through `git cat-file --batch-all-objects`)
- [x] Update signature check rejects a tampered package (test: `a_bundle_installs_only_as_it_was_signed_for_its_version`, through the plugin's check and download with the settings in `tauri.conf.json`: a changed byte, a bundle signed for another version, a signature naming no version, and another key are each refused)

## Later

- [ ] Web build: SSH in WASM, relay forwards only encrypted bytes
- [ ] Kerberos/GSSAPI, PKCS#11 smart cards, short-lived certificates from Vault or step-ca
- [ ] Kubernetes exec and Docker exec as connection types
- [x] Credentials from 1Password, Bitwarden, HashiCorp Vault
  - [x] An identity's password, key or passphrase named in the manager and read through its own CLI (`op`, `bw`, `vault`) only once the server's key is accepted and a method spends it; no manager token kept; a new reference only after the user's yes in a system dialog (ADR 0035; checked live against Vault 1.20.4, KV 1 and 2)
  - [x] Setting references from the identity editor, per slot, with the same system dialog (checked live: a key and its passphrase from a dev Vault signed in to a scratch sshd)
- [ ] X11 forwarding
- [ ] RDP and VNC
- [ ] Windows code signing; Homebrew, winget, Flathub, AUR
- [ ] FIPS crypto mode
- [ ] Autocomplete for fish, PowerShell and shells without OSC 133 (spec 15; v0.4 covers bash and zsh that mark their prompt)
- [ ] tmux windows with several panes kept as panes in one tab (spec 6.4; ADR 0024 opens one pane per window)

## Open risks

Tracked in [feature-parity.md](feature-parity.md#risks).
