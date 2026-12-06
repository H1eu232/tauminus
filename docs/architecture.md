# Architecture

How the code is split, how a terminal session flows through it, where state
lives, and where new code goes. Decisions behind this layout are in
[ADR 0003](adr/0003-workspace-layout.md). The target architecture of the
workspace rebuild is in [plan/epic.md section 3](plan/epic.md#3-architecture-plan).
Where this file describes the code, it describes the code on `main`. Planned
parts are marked as planned and name the issue that builds them.

## Layout

The Cargo workspace has 20 members: 18 crates under `crates/`, the desktop
shell `apps/desktop/src-tauri` (package `tauminus-desktop`) and `xtask`.

```
Cargo.toml                 virtual workspace manifest
crates/
  tauminus-domain/         rules and types, no I/O, no runtime
  tauminus-app/            use cases and ports
  tauminus-agents/         adapter: a screen model per agent pane (vte, no scrollback), the screen rule sets, launch plans, the capability matrix and the hook journal reader
  tauminus-charset/        adapter: host character sets to and from UTF-8, and other tools' file encodings
  tauminus-cli/            leaf: runs the user's own CLIs with a fixed argv, a deadline and capped output
  tauminus-cloud/          adapter: hosts from cloud accounts through the providers' CLIs
  tauminus-fido/           leaf: FIDO2 assertions from USB security keys (ctap-hid-fido2)
  tauminus-import/         adapter: hosts from CSV, PuTTY, MobaXterm and SecureCRT files
  tauminus-mosh/           adapter: the upstream mosh-client on a PTY
  tauminus-presence/       adapter: Touch ID, Windows Hello, polkit before the keychain unlocks
  tauminus-pty/            adapter: local shells over portable-pty
  tauminus-secrets/        adapter: secrets from 1Password, Bitwarden and HashiCorp Vault CLIs
  tauminus-serial/         adapter: serial ports over serialport
  tauminus-ssh/            adapter: SSH over russh, known_hosts, auth, proxies, SFTP, forwards, ssh_config import
  tauminus-store/          adapter: hosts, snippets, triggers, vault, history and recordings on disk
  tauminus-sync/           adapter: encrypted sync through a folder, a git remote or S3-compatible storage
  tauminus-team/           leaf: the team vault protocol (ADR 0034), pure
  tauminus-telnet/         adapter: Telnet over TCP
apps/desktop/
  src-tauri/               Tauri shell: composition root, IPC commands, wire types
  src/
    app/                   AppShell, App, CommandPalette, theme, global styles
    design/                tokens.css and its rules test
    features/              one folder per feature, listed in "The view side"
    ipc/                   the only code that imports @tauri-apps; bindings.ts is generated; fake-*.ts for tests
  e2e/                     Playwright specs against the fakes
xtask/                     `cargo xtask ci | rust | web | deps | bindings`
docs/                      spec, ADRs, plan, roadmap, benchmarks
```

`tauminus-team` is used by no other crate yet. The Hub that serves it is in
the teams epic of [roadmap.md](roadmap.md).

## Dependency direction

Layers point inward:

```
tauminus-desktop (composition root)
        │
        ▼
 adapters (tauminus-pty, -ssh, -store, ...)
        │
        ▼
tauminus-app ──► tauminus-domain
```

The compiler enforces the direction, because a crate can only use what its
manifest lists. Three checks keep the manifests honest:

- `cargo xtask deps` allowlists the normal dependencies of the two inner crates
  (`LAYER_RULES` in `xtask/src/main.rs`) and checks every adapter manifest
  against the edge list of [ADR 0003](adr/0003-workspace-layout.md#edges-between-adapters)
  (`ADAPTERS`, `LEAVES` and `COMPOSITION_EDGES`). A crate that is not in the
  adapter table fails the check, and so does a table entry with no crate.
- `deny.toml` bans each driver outside its adapter: `portable-pty` outside
  `tauminus-pty`, `russh` outside `tauminus-ssh`, `encoding_rs` outside
  `tauminus-charset`, `serialport` outside `tauminus-serial`, `keyring-core`
  outside `tauminus-store`, `reqwest` outside `tauminus-sync` and the updater,
  `arboard` outside the desktop shell, and `tauri` and `specta` outside the
  desktop shell and their plugins.
- `cargo xtask ci` runs both, plus format, clippy, tests and the frontend
  checks.

### The domain

`tauminus-domain` depends on eight crates, none of them with I/O:

| Crate | Used for |
|---|---|
| `thiserror` | error types |
| `regex`, `regex-syntax` | highlight rules, matched and checked with one engine ([ADR 0020](adr/0020-highlight-sets.md)) |
| `zmodem2` | the Zmodem protocol as a state machine the caller drives ([ADR 0025](adr/0025-zmodem-receive.md)) |
| `memchr` | the substring search for a Zmodem offer in each output chunk |
| `data-encoding`, `flate2`, `md5` | base64, zlib and the MD5 check of trzsz lines ([ADR 0031](adr/0031-trzsz.md)) |

No tokio, no serde, no driver. Wire types live in the desktop shell, and
`tauminus-store` maps hosts to its file format.

### The app crate

`tauminus-app` depends on `tauminus-domain`, `thiserror`, `tracing`, `zeroize`,
`sha2` (a fingerprint another device cannot match with a different host,
[ADR 0030](adr/0030-sync.md)) and `tokio` for channels, timers and task
spawning. Use cases such as `SessionManager`, `LocalShells`, `SshSessions`,
`HostBook` and the vault live here, with the ports adapters implement
(`ports.rs`).

### Adapters

An adapter depends on `tauminus-app` and `tauminus-domain`, plus only the
crates in the next table. Edges as `cargo metadata` reports them for normal
dependencies:

| Adapter | Other `tauminus` crates it uses |
|---|---|
| `tauminus-agents` | app, domain |
| `tauminus-charset` | domain |
| `tauminus-cli` | none (leaf) |
| `tauminus-cloud` | app, cli, domain |
| `tauminus-fido` | none (leaf) |
| `tauminus-import` | app, charset, domain |
| `tauminus-mosh` | app, domain, pty |
| `tauminus-presence` | app |
| `tauminus-pty` | app, domain |
| `tauminus-secrets` | app, cli, domain |
| `tauminus-serial` | app, charset, domain |
| `tauminus-ssh` | app, charset, domain, fido |
| `tauminus-store` | app, domain |
| `tauminus-sync` | app, domain, store |
| `tauminus-team` | none (leaf) |
| `tauminus-telnet` | app, charset, domain |

Leaves any adapter may use: `tauminus-charset`, `tauminus-cli`,
`tauminus-fido`, `tauminus-team`. Composition edges, each allowed in one
direction only: `ssh` to `pty`, `ssh` to `mosh`, `mosh` to `pty`, `sync` to
`store`. The `ssh` to `pty` and `ssh` to `mosh` edges are allowed and unused
today. Any other edge between adapters needs the ADR 0003 list changed first.

`tauminus-desktop` depends on 16 of the 18 crates. It does not use
`tauminus-charset` directly or `tauminus-team`. Of `tauminus-agents` it reads
only the capability matrix so far. It is the only crate that knows Tauri or specta.

### Planned crates

Not in the workspace yet. Each one lands with the issue named, and the issue
changes the ADR 0003 table and `xtask` first.

| Crate | Role | Milestone |
|---|---|---|
| `tauminus-runtime` | adapter: tmux and Herdr inventory, listing parsers, attach and end commands, run through a `HostExec` port | M4 |
| `tauminus-guard` | binary: the host helper that checks an agent's shell commands and writes and streams the hook journal; depends on `tauminus-domain` only; static builds for Linux and macOS | M6 |

`tauminus-agents` exists with its screen model and rule sets (issue #152), and
launch plans and the capability matrix (issue #150), and the hook journal reader
and the consent gate for user config entries (issue #151). The plan adds `tauminus-agents` to `tauminus-cli`
and `tauminus-runtime` to `tauminus-cli` to the edge list. `tauminus-store` gains `state.rs`,
`projects.rs` and `settings.rs`. `tauminus-app` gains the use cases `Projects`,
`Workspaces`, `SettingsBook` and `HostLinks`, among others. The full list is in
[plan/epic.md section 3.1](plan/epic.md#31-target-crates).

### Removed in the rebuild

- The AI assistant (issue #95, [ADR 0022](adr/0022-ai-assistant.md)): the
  `tauminus-ai` crate, the `ai` modules of the domain, app, store and desktop
  crates, the `ai_*` commands and the assistant dialog.
- The external editor flow for remote files (issue #96): the `sftp_edit`,
  `edit_done` and `edits_status` commands and `src-tauri/src/edit.rs`. A light
  editor on CodeMirror 6 returns in M7 ([ADR 0041](adr/0041-editor.md)).

Later milestones delete more, per the
[deletion map](plan/epic.md#311-deletion-map).

## IPC and generated bindings

The webview reaches the backend only through `apps/desktop/src/ipc`. The
lint rule `no-restricted-imports` in `apps/desktop/oxlint.config.ts` blocks
`@tauri-apps/**` everywhere else. `ipc/index.ts` is the typed entry point, and
each area has a client interface with a real and a fake implementation
(`fake-*.ts`). Vitest and Playwright run against the fakes.

Commands are Rust functions in `apps/desktop/src-tauri/src`, registered with
`tauri-specta`. Wire types live in `src-tauri/src/ipc.rs`. Three files name the
same set of commands and a test keeps them equal:

| File | Role |
|---|---|
| `src-tauri/src/command_names.rs` | the list of command names (106 today); `build.rs` generates an `allow-*` permission for each |
| `src-tauri/capabilities/main.json` | the permissions the main window holds |
| `src/ipc/bindings.ts` | generated TypeScript for every command and channel |

After any change to a command, run `cargo xtask bindings` and commit
`bindings.ts`. `cargo test -p tauminus-desktop` regenerates it, the test
`command_lists_agree` fails when the three differ, and CI fails when the
committed copy differs from the generated one. A new command touches all three
files.

Terminal output uses a `Channel<OutputChunk>` that delivers raw `ArrayBuffer`
bytes ([ADR 0003](adr/0003-workspace-layout.md#typed-ipc-with-tauri-specta)).
The bindings hold no `ai_*`, `sftp_edit`, `edit_done`, `edits_status`,
`session_probe` or ad hoc SSH command. The four `tmux_*` commands still exist
and are removed in M4.

## State storage

On disk today, in the app's config directory, all written by the backend:

| File | Holds |
|---|---|
| `hosts.json` | hosts, groups, forwards |
| `snippets.json`, `triggers.json` | snippets, triggers |
| `vault.json` | identities, encrypted (see Vault) |
| `history.db`, `history.pending` | encrypted history and entries recorded while locked (see History) |
| `recordings/` | session recordings |
| `known_hosts` | host keys Tauminus recorded, hashed, mode 0600 |
| `sync-review.json` | sync review state |
| `transfers/` | what an upload needs to resume |

The webview still keeps seven keys in its own storage: `tauminus.theme`,
`tauminus.keymap`, `tauminus.sidebar`, `tauminus.workspaces`,
`tauminus.vault.idleMinutes`, `tauminus.updates.auto` and
`tauminus.updates.last`.

[ADR 0042](adr/0042-device-state.md) decides the target and replaces the
webview keys. Planned, not in the code yet:

| File | Holds | Syncs | Issue |
|---|---|---|---|
| `projects.json` | projects and their order | yes, from M9 | M2 (`#107`) |
| `settings.json` | shared app values and per-host overrides | yes, from M9 | M1 (`#101`) |
| `state.db` | workspaces, tabs, pane trees, device layout, device-only settings, session records, last agent status, seen marks, confirmed mappings, inventory cache, recents | never | M1 (`#100`) |

`state.db` is SQLite in WAL mode with one writer, the backend. A row update is
O(log n), where rewriting a JSON file per layout change would be O(file size).
It holds no secret and has no cipher. The schema version is in `user_version`.
A newer version is refused in place, and a corrupt file moves to
`state.db.broken-<time>` with a notice. `projects.json` and `settings.json` keep
the `hosts.json` pattern: versioned, atomic write, conflict check before each
write. After M1 (`#101`) and M2 (`#106`) the webview keeps nothing under
`tauminus.*`. Device layout, seen marks, agent modes and session records never
sync.

## A terminal session, end to end

```
 xterm.js ─onData/onBinary─► InputQueue (one call in flight) ─► session_write ─► SessionManager.write
                                                                                   │ bounded mpsc (64)
                                                                                   ▼
                                                                            pty-writer thread ─► PTY ─► shell
 shell ─► PTY ─► pty-reader thread ─bounded mpsc (4 × 64 KiB)─► Pump task
                                                                   │ drains queued reads, then:
                                                                   │   quiet ≥ 8 ms → send now
                                                                   │   else → send at 8 ms or 64 KiB
                                                                   ▼
 xterm.js ◄─write─ OutputScheduler (one pane per turn) ◄─ TerminalController ◄─ Channel<OutputChunk> (raw ArrayBuffer) ◄─ ChannelSink
     │
     └─ write callback ─► AckBatcher (64 KiB) ─► session_acknowledge ─► FlowControl
```

`LocalShells::open` reserves a session slot, launches the shell, and attaches
the resulting `TerminalStream` to the `SessionManager`. The manager knows
nothing about how a stream started, so SSH reuses it unchanged.

### Flush policy

A send that comes at least 8 ms after the previous one goes out at once, so a
keystroke echo pays no batching delay. Otherwise output is held until 8 ms
after the previous send or until 64 KiB accumulate. For a session producing r
bytes per second, the IPC rate is therefore at most 125 + r / 64 KiB messages
per second, because a full batch goes out without waiting and restarts the
interval: about 125 for a busy prompt, about 600 at 30 MB/s. Without
batching it would be one message per PTY read, up to about 200,000 per second
for `yes`.

### Backpressure

The view acknowledges bytes after xterm.js has parsed them. `FlowControl`
tracks `f`, the bytes sent but not yet acknowledged, with watermarks
H = 256 KiB and L = 96 KiB:

1. When `f > H`, the pump stops reading its event channel.
2. The bounded channel fills, and the reader thread blocks on `blocking_send`.
3. The reader stops draining the PTY, the kernel buffer fills, and the shell
   blocks on its write.
4. When `f < L`, the pump resumes.

The view acknowledges in batches of k = 64 KiB, with at most one ack call in
flight; a failed call is retried, never dropped. Once the view has parsed
everything, at most k − 1 bytes remain unacknowledged, and k − 1 < L, so a
paused session always resumes. Tests pin H, L, and k on both sides.

Bounds, with F = 64 KiB the flush size and C = 64 KiB the largest PTY read:

- A batch is at most max(F, C) bytes, and the batcher holds at most F.
- Pausing is checked after each delivered batch, and one push can release two
  batches, so bytes in flight stay at most H + F + C = 384 KiB. A test drives
  this bound with small numbers.
- Memory per session, worst case: event queue 4 × C, the chunk a blocked
  reader holds (C), the reader's buffer (C), the batcher (F), and bytes in
  flight (H + F + C). That is 832 KiB, or 52 MiB for 64 sessions.

### Ending a session

`close` signals the pump, which calls the stream's `Terminator` directly
rather than queuing a message: a writer blocked on a full PTY input buffer
cannot delay it.

1. `terminate` sends SIGHUP to the terminal's foreground process group and to
   the shell's group, as closing a terminal window does.
2. The closing pump keeps draining its stream, so the reader can never block
   forever. Output that arrives while the view is behind is discarded rather
   than delivered.
3. After a 2 s grace period the pump calls `kill` (SIGKILL to the same groups)
   and releases the session slot.

A dedicated waiter thread reports the exit as soon as the shell is reaped,
without waiting for EOF, so a `nohup` job holding the PTY does not keep a
finished session open. Signals are sent only while a lock shows the shell has
not been reaped, and reaping happens only under that lock, so a pid that the
kernel has released and reused is never signalled. Dropping a terminator
terminates as well, so no shell outlives its session. A webview reload closes
every session.

### Agent screens

`tauminus-agents` reads an agent pane's output for screen rules and OSC
reports ([ADR 0037](adr/0037-agent-status-from-events.md)). It plugs into the
pump as a second tap next to the recording tap (`TapKind::Agent`), behind the
`ScreenModel` port, and nothing is wired to the desktop yet.

```
Pump ─tap─► PaneTap (never waits) ─bounded queue (256 KiB, 64 messages)─► worker task
                                                                            │ vte grid, OSC scanner
                                                                            │ rules at most every 100 ms
                                                                            ▼
                                                              mpsc<PaneSignal> to the consumer
```

- The grid is a `char` per cell with the main and alternate screens and no
  scrollback: about 80 KiB at 50 x 200 with both screens allocated.
- OSC 7501 reports go out at once. Of the reports in one chunk, the last
  turn end (`done` or `error`) and the last report after it go out, in
  output order, so a turn end followed by `idle` keeps both. OSC 9, OSC 777
  and BEL in one chunk go out as one weak report.
- Rules read the title and the last 24 rows that hold text. A screen no rule
  matches, or two rules of the same priority with different reports, yields
  nothing. Evidence goes out only when the outcome changes.
- When the queue is full the tap drops output. The worker then sends a gap
  and starts a blank grid that knows nothing of the real cursor, modes or
  screen. The rules stay quiet until the stream has cleared the whole
  screen (ED 2, ED 0 from a known top left, or entering the alternate
  screen), set the cursor absolutely (CUP or HVP), and set origin mode,
  autowrap, insert mode and the scroll region, one by one or with DECSTR.
  RIS does all of it. ED 2 alone does not end the silence, since it leaves
  the real cursor where it was, and text written before the cursor is known
  needs a new clear. A move that depends on state still unknown makes the
  cursor unknown again: a line feed or vertical move before the scroll
  region is known, a tab before the tab stops are known (RIS or TBC 3), or
  printing into the last column before autowrap is known. Text that DEC
  line drawing maps needs a new clear while the active character set is
  unknown (until designated and selected with SI or SO, or reset by
  DECSTR or RIS).
- Both built-in agents clear their whole screen only when they start and
  exit, and neither sends DECSTR or sets every mode, so after a gap
  mid-session their screen rules stay quiet for the rest of the session.
  OSC 7501 reports still arrive. The consumer (issue #153) must ask the
  program to redraw after a gap, with a resize that changes the size and
  changes it back, or SIGWINCH. Whether that redraw brings the screen back
  in sync depends on the agent and is not tested here.
- Built-in rule sets live in `crates/tauminus-agents/rules/*.toml`, one per
  agent, versioned. A host override replaces one agent's set on that host. A
  set that fails to parse is refused with its line number and the previous
  set stays active.

### Concurrency

| Shared state | Protected by |
|---|---|
| Session registry (`HashMap<SessionId, SessionEntry>`) | `std::sync::Mutex`, never held across `.await` or a process launch |
| Session count | `tokio::sync::Semaphore`; the permit lives in each pump task |
| Acknowledged bytes, close signal (`SessionControl`) | `AtomicUsize` and two `Notify`s, read by the pump |
| Batcher and flow control state | Owned by one pump task, no lock |
| PTY reader, writer, and waiter | One OS thread each, communicating by channel |
| Shell reaped or alive (`ProcessGuard`) | `Mutex<bool>`, held while signalling and while reaping |
| PTY master | `Mutex`, shared by the writer (resize) and the terminator (foreground group) |

### Workspace

The webview owns tabs and layout today. `Workspace` (`features/workspace/workspace.ts`)
holds the tabs and, per tab, an immutable split-pane tree (`layout.ts`) with
these invariants: a split has at least two children; its sizes are positive
and sum to 100; no split repeats its parent's direction (such children are
flattened); ids are unique. A seeded property test applies 2000 random
sequences of splits, closes and resizes and checks every invariant after each
step. Spatial focus (`neighbor`) maps the tree to unit rectangles and picks
the pane beyond the current edge with the smallest gap, then the largest
overlap.

Limits: 16 panes per tab (`MAX_PANES_PER_TAB`) and 64 panes in total
(`MAX_PANES`), matching the backend's session limit. A pane whose shell exits
with code 0 closes itself; any other exit stays open so its message can be
read.

The open tabs are kept in `state.db` by the Workspaces use case
(`crates/tauminus-app/src/workspaces.rs`, [ADR 0042](adr/0042-device-state.md)):
the view sends the whole workspace on each change and the backend writes it at
most twice a second. A pane stores how it was launched: a saved host's id, a
serial port, a local shell. It never stores an endpoint, a jump host or a proxy
command, so a connection is always read from `hosts.json` when the tab opens; a
connection typed in by hand comes back as an unavailable pane. The workspaces
saved in webview storage before are imported once as named workspaces.

The rebuild changes the model, and none of it is in the code yet:

- A tab belongs to one host and one project, and the sidebar shows the tree
  Host, Project, Tab with an icon rail (M2, spec 7.4; `Sidebar.tsx` and
  `TabBar.tsx` are replaced).
- Workspaces, tabs, pane trees and the device layout move to `state.db`
  ([ADR 0042](adr/0042-device-state.md), `#100` and `#106`). The split tree and
  its tests stay.
- A tab whose host or folder is gone stays in place with an error. It does not
  open a local shell, which replaces the rule of ADR 0013.
- Status dots by colour give way to marks with their own shape and name
  (plan decision D29).

App shortcuts avoid keys the shell needs, with one table per platform in
[ADR 0040](adr/0040-shortcuts-leave-shell-keys.md): Ctrl+Shift on Linux and
Windows, Cmd on macOS. Plain Ctrl+K stays with the shell (kill to end of
line), so the palette is Ctrl+Shift+P on Linux and Windows and Cmd+Shift+P on
macOS, where Cmd+K clears the scrollback. The bindings are in
`features/keymap/keymap.ts` (`palette.open`). Chords match on
`KeyboardEvent.code`, so an input method such as Telex cannot move them.

### SSH sessions

An SSH session enters the same pump as a local shell: `SshSessions` reserves
a slot, `RusshConnector` returns a `TerminalStream`, and `SessionManager`
attaches it. Batching, flow control, and close escalation are shared.

A connect walks the hops in order. The first goes over the target's route
(direct TCP, `ProxyCommand`, SOCKS5, HTTP CONNECT); each later hop runs over a
`direct-tcpip` channel of the one before, as `ProxyJump` does. Every hop
checks its own host key and authenticates on its own.

Host keys follow OpenSSH, with the rules in
[ADR 0004](adr/0004-ssh-host-keys-and-auth.md):

- Any recorded key that does not match, whatever its type, stops the connect.
  The client offers recorded key types first, so a server that still has its
  recorded key presents it.
- `@revoked` stops the connect, for a plain key, a certificate's key, or its
  authority. A certificate that fails for any other reason falls back to its
  plain key.
- Only a host with nothing on record gets a prompt. Tauminus reads the user's
  and the system's `known_hosts` files and writes only its own, hashed, mode
  0600.

Key files are offered by their public half. The server asks for a signature
only for a key it accepts, so a passphrase is asked only then. Decryption runs
on the blocking pool: bcrypt takes about 200 ms per attempt.

The bridge reads and writes on separate tasks. A write waits while the
server's window is full, and the window reopens only after russh reads what
came before. One task doing both deadlocks after a paste larger than the
window (2 MiB with OpenSSH) into a program that echoes it.

Bounds per SSH session: 1 output chunk waiting in the bridge, 4 in the queue
to the pump, and 32 packets of at most 32 KiB in russh, so at most 1.2 MiB
while the view is paused, on top of the pump's 832 KiB. Prompts are bounded
too: 3 passphrase tries per key, 3 passwords, 10 keyboard-interactive rounds,
4 passes over the method list after partial successes.

### Session options

A host or group may forward the agent (`ssh -A`) and send environment
variables (`SetEnv`); importing `~/.ssh/config` reads both. Forwarding is the
nearest level's choice; variables add up from the root group down, and a
nearer level's value for a name wins. Both apply to the last hop only.
Variables go out without asking for a reply, as OpenSSH sends them, so a
name the server's `AcceptEnv` refuses is dropped, not an error.

The agent request goes out only for a host that forwards it, and the client
refuses any agent channel a server opens otherwise. Each accepted channel is
relayed to the local agent on its own task, with at most 16 open per
connection. The agent signs; no key leaves the machine. Anyone with root on
the server can use those signatures while connected, and the host editor
says so.

### Vault

`vault.json` holds identities (a user, a password, a private key, its
passphrase) encrypted with XChaCha20-Poly1305 under one random data key.
The master password (Argon2id) and, if the user turns it on, a key in the OS
keychain each wrap that data key. A host or group names an identity; the
nearest one wins. `host_connect` asks the vault for its credentials and
fails with `vault_locked` while it is locked. The identity's key and
password are tried on the last hop only, before any prompt. Secrets go into
the backend and never come back to the view. Details in
[ADR 0007](adr/0007-vault.md).

Unlocking with the keychain can ask the OS to confirm the user is present
first: Touch ID on macOS, Windows Hello, polkit on Linux, each behind the
`Presence` port in `tauminus-presence`. The backend runs the check, and the
keychain slot's kind, bound into its additional data, says whether it asks.
It guards the app's own unlock, not the keychain entry. Details in
[ADR 0009](adr/0009-presence-unlock.md).

An identity's key can be pasted (import) or generated in the backend:
Ed25519 by default, ECDSA P-256/384/521, or RSA 3072/4096. A generated key
is stored without a passphrase, since the vault encrypts it. "Install on
host" adds the public key to `~/.ssh/authorized_keys` on a saved host, as
`ssh-copy-id` does: the client signs in with that host's own settings and
prompts, opens an exec channel running `sh -s`, and sends a script on
stdin, so nothing is quoted twice. The key line is checked to hold nothing
a shell reads inside single quotes. The script creates `~/.ssh` (0700) and
the file (0600) when missing and adds the line once.

Costs: unlocking runs Argon2id once (64 MiB, about 0.3 s) off the async
workers. Listing, saving, and connecting decrypt the identity records, O(n)
for n ≤ 1000 identities, and a save rewrites the file.

### History

The view records each command it sees run, with its output, through
`history_record`; the backend drops it when the host records no history.
With the vault open, entries go into `history.db` (SQLite with FTS5,
encrypted by SQLCipher). With it locked, each is sealed to the history's
X25519 public key and appended to `history.pending`; the next unlock
imports them. Searching needs the vault open. Details in
[ADR 0008](adr/0008-history.md).

Costs: a search is an FTS5 match read newest first, so it stops at the
result limit: each of 13 queries has a 95th percentile under 3 ms over a
million lines, and CI fails over 100 ms ([ADR 0008](adr/0008-history.md)). Recording
one command is one insert, or one seal and fsync while locked. Pruning is
O(n) and runs on unlock and every 500 commands.

### Saved hosts

A host sets what it needs and inherits the rest from its group, then from
that group's parents: the nearest value wins. Jump hosts and the route
(ProxyCommand or a proxy) are one choice, so both come from the nearest
level that sets either. `Inventory` keeps four invariants on every write:
unique ids, existing groups, no cycles, depth at most 16. Deleting a group
moves its hosts and subgroups up a level with the settings they inherited,
so no host changes how it connects. Details in
[ADR 0005](adr/0005-saved-hosts.md).

`HostBook` applies each change to a copy, saves it, and only then shows it.
The store writes a temporary file, flushes it, and renames it over the old
one, so a crash leaves the old list or the new one. Before writing it
checks that the file still holds what it last read; if another window
changed it, the save is refused and the list reloaded.

Importing `~/.ssh/config` lists the `Host` aliases (with `Include`, which
OpenSSH applies conditionally) and resolves each one with `ssh -G`, so the
result is what `ssh` itself would use. Without an `ssh` binary a built-in
resolver handles the keywords Tauminus imports; a corpus of 33 configs
checks it against `ssh -G`. Reading is capped at 256 files and 8 MiB; each
`ssh -G` at 5 s, the whole import at 30 s.

A ProxyCommand reaches a shell, so only the store and the importer write
one. `host_test`, which tries a host before it is saved, refuses one from the
view, and saving a host may keep a stored ProxyCommand but not add or change
it; saved hosts connect through `host_connect`, which reads the target from
the store.

### Prod guard

On a guarded host, `CommandGuard` in the view holds back Enter, reads the
line from the screen (from a marker set when the user started typing, and
the whole wrapped line), and sends both to `guard_check`. The backend reads
the host's policy from `HostBook` and runs `Policy::check` in the domain: a
lexer that never fails splits the line into every simple command it may
run, and the rules check each. Findings come back to a dialog over the
pane; Enter goes on only if the user picks Run. Later input waits behind
the check, so keystrokes stay in order. Details in
[ADR 0006](adr/0006-prod-guard.md) and [the guide](prod-guard.md).

Agent tool calls do not pass through `CommandGuard`. [ADR 0038](adr/0038-agents-on-guarded-hosts.md)
gives them a check on the host: the `tauminus-guard` helper (planned, M6) runs
`Policy::check` from the domain on every shell command of a tool call and
fails closed. A guard check that fails or times out denies.

### Complexity

| Operation | Time | Space |
|---|---|---|
| Registry lookup per write, resize, or ack | O(1) expected | O(s) for s sessions |
| Guard check of a line of n characters, w words | O(n·d + w·64) for nesting d ≤ 8, plus O(n·m) per pattern of m characters | O(n) |
| Batching a chunk of c bytes | O(c); full chunks pass through uncopied, others are copied into the buffer and once more into the batch | O(F) per session |
| Flow control update | O(1) | O(1) |
| Input queue, n bytes in m chunks | O(n + m) | O(n) until sent |
| WebGL budget, acquire or release | O(1) | O(12) |
| Output scheduler: push n bytes, send a chunk, grant or release a turn | O(n / 1 KiB) views, no copy; O(1) amortized per chunk; O(1) per turn | O(p) for p panes, plus what flow control lets each hold |
| Split, close, resize, or spatial focus in a tab | O(n), n ≤ 31 nodes | O(n) for the rebuilt path |
| Shortcut lookup per keystroke | O(1) | O(b) for b bindings |
| Load `known_hosts`, n bytes over all files | O(n), off the async workers | O(n) |
| Check a host key, L lines of k patterns | O(L·k·\|p\|·\|h\|) worst case, linear for plain patterns; one HMAC per hashed line; keys decoded only for matching lines | O(1) beyond the loaded file |
| Glob match of pattern p against host h | O(\|p\|·\|h\|), \|h\| ≤ 261 | O(1) |
| Prompt routing (register, reply, cancel) | O(1) expected | O(c) for c connects waiting |
| Resolve a saved host | O(d), d ≤ 16 | O(d) |
| Move a group | O(G·d) to recheck its subtree | O(1) |
| Save the host list | O(H + G): copy, serialize, one read for the conflict check, write; 44 ms at H = 10 000 | O(H + G) |
| Search saved hosts, T words | O(H·T·L), most fields rejected in O(1) by a letter mask; under 60 ms at H = 10 000 with every field at its limit | O(H) cached haystacks |
| Read ssh_config | O(n) in bytes read, at most 256 files and 8 MiB | O(n) |
| Agent screen, feed n bytes | O(n) plus the grid work the bytes ask for | O(rows·cols), no scrollback |
| Agent screen rules, R rules of U unless patterns over L bytes of tail | O(rows·cols) to read the tail, plus O(R·(1+U)·L) | O(L) reused between runs |

### The view side

The frontend is React 19 with no router and no state library. One `AppShell`
class (`app/shell.ts`) holds the workspace, the stores and the palette state,
and stores are classes read through `useSyncExternalStore`. Every action runs
through the command registry in `app/commands.ts`: a command has an id, a
label, keywords, an availability check that returns a reason, and a handler,
and a command with a reason never runs. `Frame.tsx` is the window frame
(header, sidebar, work area, Inspector slot, status bar); `Root.tsx` fills it.
The old dialogs open through `app/legacy-bridge.ts` until M9-12 deletes it.
`design/tokens.css` is the one stylesheet that writes a colour.
`app/styles.css` still holds the old classes until M1 and M2 replace them.

`features/` holds one folder per feature:

| Folder | Holds |
|---|---|
| `terminal` | `TerminalController`, `TerminalView`, input queue, ack batching, output scheduler, WebGL budget, command guard, zmodem and trigger watchers |
| `workspace` | tabs, split-pane layout tree, `PaneTree`, `TabBar`, broadcast, saved workspaces |
| `hosts` | saved hosts sidebar, search, Add host, host and group editors, cloud and file import menus |
| `ssh` | destination parsing, host key and secret prompts |
| `keymap` | shortcut parsing, defaults per platform, user overrides |
| `vault`, `history`, `recording`, `snippets`, `triggers`, `complete` | their dialogs and stores |
| `files`, `forwards`, `sync`, `updates`, `serial` | SFTP view, forwards, sync, update banner, serial dialog |

`TerminalController` lives outside React and owns the `Terminal` and its
session. `TerminalView` attaches it to a DOM node on mount and detaches it on
unmount; moving a pane remounts the view without touching the session. Terminal
bytes never enter React state.

The plan splits `AppShell`: commands move to `app/commands.ts`, each feature
owns its controller, and new folders (`sidebar`, `projects`, `agents`,
`inspector`, `editor`, `git`, `transfer`, `preview`, `settings`, `start`,
`mobile`, `hosttools`) arrive with their milestones
([plan/epic.md section 3.10](plan/epic.md#310-frontend-structure)). Legacy
dialogs stay reachable from the palette until their replacements land.

Every pane parses its output on the one main thread. xterm.js parses for up
to 12 ms before it yields, so three panes flooding at once ran back to back,
dropped 41% of frames and delayed a keystroke echo by up to 91 ms.
`OutputScheduler` gives one pane at a time a turn of about 6 ms. A turn keeps
two 1 KiB chunks with xterm.js and sends the next from each chunk's parse
callback, so chunks within a turn cost no timer hop, and it ends on time,
not on bytes: `yes` parses far slower per byte than long lines. Turns go
round robin and pass on through a `MessageChannel` task, which the browser
never clamps the way it clamps nested timers. A write of at most 4 KiB to a
pane with nothing queued skips the line, so typing in a quiet pane stays
fast, and so does every write while the window is hidden.

A turn never waits on xterm.js for good: after 250 ms without a parsed
chunk it ends, and that pane gets no new turn until its chunk is back.
xterm.js 6 stops parsing for good after a throw inside its parser, and
without this rule one such pane would stop every pane. The REP sequence
(`CSI n b`) was one such throw: xterm.js allocates n cells at once, so
`CSI 2147483647 b` asks for 8 GiB. The terminal drops a REP longer than one
screenful. [benchmarks.md](benchmarks.md) has the numbers before and after.

Browsers cap live WebGL contexts at about 16 and silently drop the oldest.
`WebglBudget` hands out 12 slots and evicts the least recently attached
terminal instead. A terminal that loses its slot or its context moves to the
DOM renderer for good, because loading a second WebGL addon into the same
terminal renders nothing on WebKitGTK.

## Where new code goes

| Kind of code | Place |
|---|---|
| A rule that holds for any transport (size limits, flow control) | `tauminus-domain` |
| A use case (open, write, close a session) | `tauminus-app` |
| A port a use case needs (launcher, store, clock) | `tauminus-app/src/ports.rs` |
| Talking to the OS, network, or a library | a new or existing adapter crate under `crates/`, listed in the ADR 0003 table and in `xtask` first |
| An IPC command or wire type | `apps/desktop/src-tauri/src/` (`commands.rs`, `ipc.rs`, a module per area), then `cargo xtask bindings` |
| A UI feature | `apps/desktop/src/features/<feature>/`, with colours from `design/tokens.css` |
| A backend call from the UI | `apps/desktop/src/ipc/` |

### Adding a transport

SSH, Telnet, serial and Mosh went in this way. The next transport follows
the same steps.

1. An adapter crate turns the transport into a `TerminalStream`: bounded
   input and event channels plus a `Terminator`.
2. A connector port in `tauminus-app::ports` and a use case next to
   `LocalShells` that reserves a slot, connects, and calls
   `SessionManager::attach`. The pump, batching, and flow control are reused
   as they are.
3. A `deny.toml` ban keeps the transport library inside its crate.
4. A command in the desktop shell, then regenerated bindings.
