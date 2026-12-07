# ADR 0044: Runtimes, session keys and the Herdr adapter

- Status: accepted, amended 2026-12-02 (items 1, 2 and 7 settled by the `M5-01` spike, [ADR 0037](0037-agent-status-from-events.md); agent keys), amended 2026-12-03 (the `hosts.json` migration targets version 16), amended 2026-12-04 (the form of the tmux scan, `M4-03`), amended 2026-12-04 (attach, create, rename and end as built, `M4-04`)
- Date: 2026-12-01

## Context

[Spec 1](../spec.md#1-object-model) names three runtimes (plain, tmux, Herdr Core)
and gives a persistent session an identity: host, runtime instance, and the id
the runtime gives the session (1-R13, 1-R14). [Spec 6](../spec.md#6-session-discovery-tmux-and-herdr)
lists and attaches sessions, [spec 7.1](../spec.md#71-tabs-and-panes) makes closing a
tab ask **Detach** or **End process** (7.1-R4), and [spec 10](../spec.md#10-session-and-app-lifecycle)
requires a reconnect to verify the stored instance and session id before it
attaches. [Spec 2.3](../spec.md#23-status-sources-and-trust) asks that the OSC 7501
`kind` be checked against herdr-core before anything relies on it (2.3-R2).

What the code does today:

- A host or group carries two settings, `tmux` (a session name) and `tmux_tabs`
  (`hosts.json` version 15, `crates/tauminus-store/src/format.rs`).
  `TmuxSession::command` in `crates/tauminus-domain/src/ssh.rs` runs
  `exec "$SHELL" -lc 'exec tmux [-u] new-session -A -s NAME'` on every connect,
  and `control_command` runs the same with `-C`. `new-session -A` creates the
  session when it is missing.
- `TmuxSessions::open` (`crates/tauminus-app/src/tmux.rs`) joins one named session
  as a control client on an exec channel with no PTY. It returns
  `TmuxError::Split` when any window has more than one pane, and the caller
  then joins the plain way. It detaches when no tab shows a pane.
- [ADR 0024](0024-tmux-tabs.md) closes a tab by hiding its window, and the client
  detaches with the last tab. No dialog asks whether the session should end.
- [ADR 0017](0017-reconnect.md) and [ADR 0036](0036-agent-workspace.md) already say
  a reconnect attaches and never creates, and that a session is identified by
  host, runtime instance and runtime id. Neither says how an instance is
  read from tmux or Herdr.

Decision D36 of the plan replaces the first three points. D49 asks this ADR to
record the Herdr licence and protocol check. [ADR 0043](0043-host-installs.md)
disables **Install Herdr Core** on every OS family until this ADR names a
source.

## Decisions

### What ADR 0024 keeps and what this ADR replaces

Replaced in [ADR 0024](0024-tmux-tabs.md): joining a session on every connect
(the `tmux_tabs` setting and `new-session -A`), the close behaviour of a tab,
and the refusal of a session with a split window. ADR 0024's status says so.

Kept: the control-mode parser in `tauminus_domain::tmux_control` and its bounds
(1 MiB per line, 20 000 lines and 8 MiB per reply, 1000 bytes per command line),
each shown pane as a `SessionManager` session, keys as `send-keys -H`, the pause
of a pane whose queue passes 1 MiB until it falls below 256 KiB, no `%N:off`,
65 536 unanswered commands ending the client, a 15 s deadline on the app's own
questions, and the 2000-line history capture.

[ADR 0017](0017-reconnect.md) gets an amendment: its section "tmux keeps the
work" described the named-session shortcut, which this ADR removes.

### RuntimeInstance and SessionKey

`SessionKey { host, instance, runtime_id }` identifies a persistent session.
Equality is equality of all three. The name of a session, the ids of its windows
and panes, and the agent CLI's conversation id are not part of it.

| Runtime | `instance` | `runtime_id` | Witness kept beside the key |
|---|---|---|---|
| Plain | none, a plain terminal has no key | none | none |
| tmux | `tmux:<pid>:<start_time>` from `#{pid} #{start_time}`, the server's own pid and start time (seconds) | `#{session_id}`, for example `$3` | `#{session_created}` |
| Herdr | `herdr:<core id>`, the permanent random id of the core (`core.id` in `hello` and `server.status`); a core that keeps its terminals across a restart keeps its instance | the terminal address, for example `t7` | `created_ms` of the terminal |

The witness is stored in the session record in `state.db`
([ADR 0042](0042-device-state.md)) and compared on verification. It is a second
fact the server has to get right, so a key that matches by accident needs the
witness to match as well.

Why these values:

- A tmux session id (`$N`) is unique inside one server and counts up (a test on
  tmux 3.4: after `$1` was killed the next session was `$4`). A restarted server
  counts from `$0` again, so the id alone matches a different session. The
  server pid and start time separate the two servers. A pid alone is reused by
  the OS, and a start time alone is shared by two servers started in the same
  second. The pair plus `session_created` make a false match need the same pid,
  the same start second, the same id and the same creation second.
- The Herdr core id survives an update or restart of the core, because
  terminals survive them (herdr-core `docs/security.md`: "Updates restart the
  core while holders keep the terminals running"). The schema says the id is
  "reset only when state is wiped", which also removes every terminal.
  A pid would break the key on each core update, so Herdr uses no pid.
- A Herdr address (`t7`) is "this terminal forever on this core" (schema of
  herdr-core 0.1.22), and `created_ms` guards the wiped-state case.

Scope: Tauminus scans the default tmux socket of the account and the `default`
Herdr session (`HC_SESSION` unset). A tmux server started with `-L` or `-S`
and a Herdr session named otherwise are not listed, and the Rescan result says
so once per host. Each tmux and Herdr call clears `TMUX`, `TMUX_PANE`,
`HC_SESSION`, `HC_SOCKET` and `HC_TERMINAL_ID` in its environment, because a set
`TMUX` or `HC_SOCKET` redirects the command to another server, which matters
when the app was started from inside a tmux pane (This computer). The Herdr
calls of an attach then set `HC_SOCKET` to the default socket the app
resolved and verified itself ("As built" below).

`RuntimeInstance` is opaque outside `tauminus-runtime`. The UI compares two
instances for equality and prints them only in Session info.

### The tmux commands

All run through `HostExec` ([ADR 0043](0043-host-installs.md)) as argv, with no
shell string built from any value the host sent. The domain quotes the argv for
the host's OS family. tmux is found through the login shell's `PATH`, as
[ADR 0017](0017-reconnect.md) does. Attach by id means a session name never goes
on a command line. Names Tauminus writes (create, rename) are limited to
`[A-Za-z0-9_.-]{1,64}` and may not start with `-`. The set excludes `#` (a tmux
format that can run a command) and `:` (tmux rewrites it to `_`, as it does `.`).

Examples were run on tmux 3.4 with an isolated socket.

| Purpose | argv after `tmux` | Reads |
|---|---|---|
| Inventory, one invocation | `list-sessions -F 'S #{pid} #{start_time} #{session_id} #{session_created} #{session_windows} #{session_attached} #{session_name}' ; list-sessions -F 'D #{session_id} #{session_path}' ; list-windows -a -F 'W #{session_id} #{window_id} #{window_index} #{window_panes} #{window_name}' ; list-panes -a -F 'P #{session_id} #{window_id} #{pane_id} #{pane_pid} #{pane_dead} #{pane_current_path}'` | one line per session, session start directory, window and pane |
| Version | `-V`, or `display-message -p 'V #{version}'` first in the inventory when a server runs | `tmux 3.4`, parsed by `TmuxVersion::parse` |
| Verify | `display-message -p -t '$3' '#{pid} #{start_time} #{session_id} #{session_created}'` | one line, compared with the key and the witness |
| Create | `new-session -d -P -F '#{pid} #{start_time} #{session_id} #{session_created}' -s NAME -c DIR -e TAUMINUS_SESSION=TOKEN` | the new key and witness |
| Attach, path A | `-u -C attach-session -t '$3'` on an exec channel with no PTY | control stream |
| Attach, path B | `-u attach-session -t '$3'` in a PTY | tmux's own screen |
| Rename | `rename-session -t '$3' NAME` | none |
| End | `if-shell -F -t '$3' '#{&&:#{==:#{pid},PID},#{==:#{session_created},CREATED}}' "kill-session -t '$3'" "display-message -p MISMATCH"`, with the stored pid and creation time | `MISMATCH` or nothing |
| Detach, path A | `detach-client` over the control channel, then close it | none |
| Detach, path B | close the PTY channel | none |

Parsing rules, from the runs above:

- Free text goes last on a line (`session_name`, `window_name`,
  `pane_current_path`, `session_path`). tmux rewrites `:` and `.` in a session
  name to `_` and prints a tab or newline as the two characters `\t` and `\n`,
  so a name never splits a line. Paths may hold spaces, which is why each path
  ends its line.
- A line that does not start with `S`, `D`, `W`, `P` or `V` and does not parse is
  skipped and counted. A scan that skipped lines says so.
- `-u` is passed only when the host's character set is UTF-8, as today.
- `-d` is never passed to `attach-session`. Another client keeps its view.
- `new-session` runs without `-A`, so an existing name fails with
  "duplicate session" instead of joining. It is the only command above that
  starts a server when none runs, and only an explicit open sends it.
- `TAUMINUS_SESSION` carries a 128-bit random token (32 hex digits) that the app
  stores in the session record. The `$N` id does not exist before the
  session does, and the hook of [ADR 0037](0037-agent-status-from-events.md)
  needs the variable at first start. `-e` needs tmux 3.2. Amended 2026-12-02:
  every pane of the session inherits it, so the journal is keyed by a second
  token per agent launch, `TAUMINUS_AGENT` (ADR 0037).
- No server. `list-sessions` then exits with 1 and prints `no server running` or
  `error connecting to <socket> (No such file or directory)`. Both read as
  runtime Not running. Any other failure reads as Check failed with its text.
  A failed scan never reads as "no sessions".

Amended 2026-12-04 (`M4-03`, the form of the scan as built):

- The login-shell wrapper of `HostExec` drops stderr, and "no server running"
  is printed there. The scan is therefore one fixed script, sent as one plain
  word like the preflight scripts, and not a bare argv. It runs `tmux -u -S
  <TMUX_TMPDIR or /tmp>/tmux-<uid>/default` once, clears `TMUX`, `TMUX_PANE`,
  `HC_SESSION`, `HC_SOCKET` and `HC_TERMINAL_ID`, and holds no host-derived
  text. `-S` on the default socket never creates a socket directory for a
  listing.
- The listings are joined by the separator lines `=W=` and `=P=`: sessions
  (`S`) and session paths (`D`), windows (`W`), panes (`P`) and pane start
  paths (`Q`, `#{pane_start_path}`, empty on a tmux that has no such format).
  A window shows the start directory of its first pane, else the session's,
  and the current directory of its first pane.
  tmux lists a window linked into several sessions, or at several indices of
  one, once per membership, and its panes the same way. A window is therefore a
  membership keyed by (session, window index), and the `P` line carries the
  window index and the pane index. A pane is listed under every membership of
  its window, with its start directory on each.
- The script ends with `#end <exit status> <kind>`, printed after tmux ended.
  The kind is `ok`, `absent`, `noserver` (exit 1 and the exact documented text
  for the default socket on one line) or `error`. The reader requires the
  trailer to be the last line and to agree with the process's exit status. Exit
  1 with `error` and every other status is a failed scan; a failed scan never
  reads as an empty list.
- Output over 8 MiB or 20 000 lines is a failed scan before any line is read,
  whatever the exit status. The 8 MiB bound is enforced while the output is
  read, so more is never held.
- A name is shown without control, bidi and zero-width characters and cut to
  128 characters. A line with no valid shape, and a record that contradicts
  another (one session id twice, a second server instance, a membership or
  pane listed twice, a window or pane that disagrees with itself, more windows
  or panes than tmux counted), is skipped and counted, and the first record
  stays. The scan fails only past 1 000 skipped lines or on broken section
  markers.
- The stored row is `sessions:<host>` in the inventory cache of `state.db`
  ([ADR 0042](0042-device-state.md)), up to 256 KiB. The writer decodes its own
  output before it stores it. A scan binds to the login of its lease: a result
  for a login the host no longer has is dropped.
- The commands are `inventory_scan` and `inventory_sessions_get`
  (`inventory_get` already reads the preflight inventory).

Limits:

- Control mode (path A) needs tmux 3.2 (`TmuxVersion::MIN`: `pause-after` and
  `%extended-output`). Path B uses tmux's ordinary client and does not call for
  3.2, but the formats above were run only on 3.4. A host with tmux below 3.2
  attaches through path B, and Create is refused there (it needs `-e`) with the
  reason. A plain terminal remains.
- The scan is bounded at 20 000 lines and 8 MiB, which raises the 1 MiB default of
  `HostExec` for this call. A scan over either bound fails whole and keeps the
  previous inventory with its time.
- Cost: parsing is O(L) in output lines (L at most 20 000). Matching a stored
  key is an O(1) lookup in a map keyed by `SessionKey`. Verifying every tab of a
  host after a reconnect is one scan plus O(T) lookups for T tabs. It is not
  one round trip per tab.

### Two tmux attach paths

The choice is made at attach time from the inventory, per session:

- **Path A, control mode**: tmux 3.2 or later, the host character set UTF-8, and
  every window with one pane. Output arrives as `%output` records, which the
  existing parser turns into raw bytes for each pane. A test on tmux 3.4 sent
  `ESC ] 7501 ; state=blocked : kind=permission : app=x ST` from a pane and the
  control stream carried it in `%output` unchanged. OSC status reports and
  screen rules ([ADR 0037](0037-agent-status-from-events.md)) read the agent's
  own output here.
- **Path B, plain attach in a PTY**: any window with more than one pane, a
  character set other than UTF-8, or tmux below 3.2. tmux draws its own panes
  and status line into one terminal, and the tab keeps tmux's layout. Status
  comes from hooks and the process only, because the bytes are tmux's redraw
  of the screen: no OSC report passes (item 7, settled) and no screen rule
  runs on them. Explain status says so.

The path is chosen again at every attach, so a session that gained a split
since the last attach opens through path B and nothing in the stored tab
needs to change.

Tab layout of path A (plan 3.5): one window shows as one pane, two to four
windows show as panes of the tab, and more than four show one window with a
window bar. Path B shows tmux's own windows.

### Reconnect attaches by verified key and never creates

After the host link reports Connected ([ADR 0017](0017-reconnect.md), amendment
"a backend link per host"), the link fetches the inventory. For each
persistent tab, in layout order:

1. Look the key up in the inventory. The instance must equal the stored one,
   the id must exist in that instance, and the witness must equal the stored
   one.
2. On a match, attach with `attach-session -t '$N'` by the path chosen above.
   Path A also sends `display-message -p '#{pid} #{start_time} #{session_id}
   #{session_created}'` as its first control command and compares the reply with
   the key. A reply that differs detaches the client and leaves the tab in the
   mismatch state below. This closes the gap between the scan and the attach on
   the same connection.
3. On path B the scan and the attach are two commands, so a server that
   restarted in between could answer for a recycled `$N`. The app therefore
   runs `Verify` again on a second channel right after the attach and closes the
   PTY on a mismatch. The window is the time between two exec calls.
4. On a mismatch, or when the id is gone, keep the tab, show the cause and offer
   **New session** (an explicit Create, in the same project and folder).
5. When the scan cannot run (link lost again, deadline, output over a bound), keep
   the tab Cached with the cause and a **Retry** action.

No step runs `new-session -A`, and a reconnect and a restore run no create
command. Herdr tabs skip these steps and wait for the user (see "Start safety"). A test with a `HostExec` fake fails when either issues `new-session`
(M4-04 acceptance). Attaching a key whose tab is already open selects that tab
and opens no second client.

### Closing a tab asks Detach or End

Closing a tab with a tmux or Herdr session asks **Cancel**, **End process** or
**Detach**, and **Detach** has focus. A plain SSH or local tab keeps its
two-button dialog and says closing ends the process. The text under the
buttons says the session keeps running on the host.

- **Detach**: path A sends `detach-client` and closes the channel. Path B and
  Herdr close the PTY channel. Nothing is sent to a host whose link is lost,
  and the session keeps running (spec 10 table). The tab closes either way. The
  session record stays while an Agents row refers to it
  ([ADR 0042](0042-device-state.md)).
- **End process**: needs a live link, so it is disabled with the reason on any
  other link state. The app runs a fresh scan of that session, shows how many
  windows it holds and how many other clients are attached. It then runs the
  bound End command below (Herdr: `hc kill tN`, see its limit). A host with the
  `prod` tag asks for the host name first, as for any large-impact command
  (spec 25 rule 4, [ADR 0006](0006-prod-guard.md)). The record is removed after a
  scan confirms the session is gone.

### End is bound to the verified server

A separate verify and `kill-session -t '$N'` leaves a gap. If the tmux server
restarts in it and the new server holds a session with the same `$N`, the kill
ends a stranger's session. The End command therefore carries the verified
instance and witness into the same tmux invocation, and the server that
executes the kill evaluates them:

```
tmux if-shell -F -t '$1' '#{&&:#{==:#{pid},3757355},#{==:#{session_created},1796126768}}' "kill-session -t '$1'" "display-message -p MISMATCH"
```

The argv after `tmux` is `if-shell`, `-F`, `-t`, `$1`, the format, the then
command and the else command, as separate elements. The pid and the creation
time are the stored digits, checked to be digits before the argv is built. The
format runs inside the server that holds the session, so it cannot be answered
by another server. A server restart between the scan and this call leaves a
different `#{pid}`, and nothing is killed.

Tested on tmux 3.4 with an isolated socket and three sessions (`$0`, `$1`,
`$2`, one pid, one creation second):

| Case | Result | Sessions left |
|---|---|---|
| Wrong pid | prints `MISMATCH`, exit 0 | `$0 $2 $1`, none killed |
| Wrong creation time | prints `MISMATCH`, exit 0 | none killed |
| Id that does not exist (`$9`) | prints `MISMATCH`, exit 0 | none killed |
| Pid and creation time match | no output, exit 0 | `$1` gone |
| Same command again | prints `MISMATCH`, exit 0 | unchanged |
| No server running | `no server running on <socket>`, exit 1 | none |
| The old key against a new server whose `$2` exists (new pid 3758450, old 3757355) | prints `MISMATCH`, exit 0 | all three kept |
| Match on the last session | no output, exit 0, the server exits | none, `no server running` after |

The app reads the result as follows and accepts nothing else:

- Output `MISMATCH` and exit 0: nothing was killed. The tab shows "This session
  changed on <host> since it was checked. Nothing was ended." with **Rescan**.
- No output and exit 0: the kill ran. The record stays until a scan confirms the
  key is gone.
- Exit 1 with `no server running`: the session is gone, nothing was killed by
  this call.
- Any other output, any other exit code, or a link that dropped: ambiguous. The
  call is not repeated. The tab shows "End requested at HH:MM, not confirmed"
  (next section).

The creation time is a second-resolution witness and sessions made together share
it, as the test shows. It does not tell sessions of one server apart. The server
pid does that job against a restart, and the id does it inside one server, where
ids are never reused.

**Herdr has no equivalent.** `hc kill tN` takes no condition on the core id or the
creation time. The address is "this terminal forever on this core", so a stranger
can answer to `tN` only after the core's state was wiped and a new core numbered a
terminal the same way inside the gap. The adapter runs the check
(`hc get tN --json`, core id and `created_ms`) and the kill back to back, and
reports the residual in the End dialog's log. A conditional kill needs an
upstream flag or the protocol client of the Herdr open items. Until then the
risk stays, small and stated.

### Interrupted End

The bound command is one invocation, and tmux either runs it or does not. If the link
drops after the app sent it, the outcome is unknown and the tab says "End
requested at HH:MM, not confirmed". The session record keeps an `end_requested`
time. After the next Connected scan:

- The key is absent: the session ended, the tab shows "Session ended on host".
- The key is present and the witness matches: the session is still running, and
  the tab offers **End process** again. Nothing re-sends the command by itself
  (spec 25 rule 7). A repeat uses the same bound command, so a changed server
  prints `MISMATCH` and kills nothing.
- The instance changed: the session is gone with the old server (below).

Herdr's `hc kill` hangs up, terminates, then kills, and returns the observed
result. It follows the same three outcomes, and an interrupted call reads the
terminal's `state` (`live` or `finished`) from the next scan.

### The Herdr adapter

#### What was checked (2026-12-01)

| Fact | Source and what it says |
|---|---|
| Licence of herdr-core | Apache-2.0. `LICENSE` of [herdrdev/herdr-core](https://github.com/herdrdev/herdr-core) at commit `9b1208b` is the Apache License text ("Version 2.0, January 2004") with the standard appendix and no copyright holder line. `Cargo.toml` has `license = "Apache-2.0"`. The GitHub API reports `apache-2.0`. [herdr.dev/core](https://herdr.dev/core/) says "herdr-core is open source under Apache 2.0." |
| Licence of the other two Herdr programs | `herdrdev/herdr` (the terminal UI, 0.9.5, commit `e8d7d97`) and `herdrdev/herdr-app` (the desktop app, 0.1.18, commit `256acfa`) report Apache-2.0 through the GitHub API. [ADR 0036](0036-agent-workspace.md) says "Herdr (Apache 2.0)" and holds for all three. |
| Version checked | herdr-core 0.1.22 (`Cargo.toml`, `CHANGELOG.md` dated 2026-11-22; the schema's `info.version` is 0.1.22). The checked commit is dated 2026-11-30. |
| Can it be linked | The crate sets `publish = false` (`Cargo.toml`), so it is not on crates.io, and its API is a JSON-RPC protocol "Protocol generation 1" (`schema/hc.openrpc.json`). |
| Protocol | OSC 7501, Program Status Protocol, revision 0.4, dated 2026-10-10, author Mitchell Hashimoto ([control-codes.page/proposals/osc-7501](https://control-codes.page/proposals/osc-7501/)). Keys: `state` (required), `id`, `kind`, `progress`, `app`, `title`, `msg`. States: `idle`, `working`, `blocked`, `done`, `error`, `clear`. `kind` applies "With `blocked` only" and takes `permission`, `question` or `auth`. A query is `OSC 7501 ; ? ST`. |
| Does herdr-core carry the kind | Yes. `crates/herdr-core/src/status.rs` defines `Status { state, kind: Option<String>, progress, app, title, msg }`, with the comment "permission, question or auth (blocked only, when the program said)". `crates/ghostty-vt/src/lib.rs` line 339 maps the parsed kind to `permission`, `question` or `auth`. `Status::encode` writes `kind=` back. `terminal.list` and `terminal.get` return it as `status.kind`. |
| Does herdr-core answer the query | Yes for the prefix: `crates/herdr-core/tests/windows.rs` asserts the reply starts `ESC ] 7501 ; ? : states=`. Whether the reply also lists `kinds=` was not verified. |
| CLI used | From `docs/commands.md` of herdr-core: `hc ls --json`, `hc get <t>`, `hc attach <t>` (Ctrl+\ detaches), `hc attach --observe`, `hc kill <t>`, `hc --version`, `hc events`, `hc server status`. |
| Install | The documented install is `curl -fsSL https://releases.herdr.dev/core/install.sh \| sh` (macOS and Linux, into `~/.local/bin`) and a PowerShell script (Windows). `docs/security.md` says the installer checks the archive's SHA-256 against a manifest on the same host, and "a checksum is not an independently signed release manifest." No package-manager source is documented. Homebrew's formula `herdr` builds the terminal UI, a different program. A conda-forge `herdr-core-feedstock` exists. |
| Herdr terminal UI | Not an OSC 7501 source today. Discussion #5106 (2026-10-09) says herdr 0.9.3 does not answer the query. PR #5172, "feat: add OSC7501 agent reporting", is a draft opened 2026-10-11. The string `7501` is absent from `herdrdev/herdr` at `e8d7d97`. |

Everything above was read from the repositories and pages named, on 2026-12-01.
Nothing was installed and no `hc` command was run.

#### The 2.3-R2 answer

herdr-core carries the OSC 7501 kind: it stores and reports `permission`,
`question` and `auth` on a `blocked` status. [Spec 2.3](../spec.md#23-status-sources-and-trust)
and 2.3-R2 are updated with this. The answer covers the runtime only. What each
agent CLI sends is a different question (see Unverified below), and Needs input
shows no kind when no source gives one.

#### Decisions

- **Explicit Herdr actions use the command installed on the host.** The crate
  is unpublished, and the host's binary is the version that holds the
  terminals. These actions run `hc` through `HostExec` and parse its JSON.
  The background snapshot uses the generation 1 protocol on the live socket.
  Neither path links herdr-core.
- **Which binary.** The adapter resolves `herdr-core` first (the installer always
  installs that name) and uses `hc` only when `hc --version` prints `hc
  <semver>`, which the CLI's own clap name gives. The installer leaves an
  existing `hc` of another program alone, and the adapter never runs an `hc`
  that does not identify itself.
- **A Herdr session is one live core terminal.** The core's API has terminals,
  labels and a status. Spaces and tabs belong to the Herdr desktop app. The
  adapter lists `terminal.list` (`hc ls --json`): address, `name`, `cwd`,
  `labels`, `status`, `turn`, `state`, `created_ms`. A session key is
  `herdr:<core id>` plus the address.
- **Projects from Herdr.** A terminal started by the Herdr app carries the label
  `herdr.space=<id>` (documented in herdr-app's `src/SKILL.md`, line 133, and
  `docs/commands.md`). The adapter groups live terminals by that label and
  places each group by the folder its terminals share (spec 6.2). A group with no
  shared folder, and terminals with no label, go to Unassigned with the reason.
  A space's display name is not in core's API, so the project is named after
  its folder until M4-05 reads the name from the app.
- **Attach.** The pinned host client runs `hc connect` in a raw PTY. The app
  requests a framed, input-capable `terminal.attach` for the verified terminal. Closing the
  PTY detaches, and the program keeps running ("Closing your viewer does not end
  the program", herdr-core README). The adapter never passes `hc kill` except
  from **End process**.
- **Status.** The OSC 7501 evidence comes from the core's `status` field
  (`state`, `kind`, `app`, `msg`) and its `turn` counter, read with `hc get` and
  followed with `hc events --json --terminal tN` on a long-lived exec. It does
  not depend on the attach path, since the core already parsed the bytes. The
  evidence has the OSC 7501 rank of [ADR 0037](0037-agent-status-from-events.md).
- **Supported range.** Protocol generation 1 (`hello.generation`) and version
  0.1.22 or later. An older or newer generation reads Needs update with the
  version. The range changes by amending this ADR after a new check.
- **Start safety.** On Unix, `hc ls`, `hc get`, `hc events`, `hc attach`,
  `hc connect` and `hc server status` start a stopped core. Evidence at herdr-core
  `9b1208b` (`crates/herdr-core/src`): `call()` and `follow_events()` in
  `cli.rs` use `client::connect_or_start`; `attach.rs:196` uses it; `hc connect`
  goes through `platform::connect_for_app` (`platform/mod.rs:247`), which calls
  it on Linux and goes through `macos_session::connect` on macOS;
  `cli.rs:573` skips the start for `server status` only when
  `platform::status_may_start_core()` is false, and `platform/unix.rs:73` returns
  true. A start resumes kept terminals as fresh shells.
  - **No non-starting liveness operation exists in `hc` on Unix.** The commands
    that use `client::connect_existing` (no start) are `hc server stop`,
    `hc server restart` and `hc update`, and each of them changes the core. On
    Windows `server status` does not start a core (`platform/windows.rs:266`),
    but Windows hosts are unverified and the adapter does not use it.
  - **A socket path check is not a liveness check.** A stale socket file after a
    core crash passes `test -S`, and the next `hc` call then fails to connect and
    starts a core. The adapter runs no `test -S` probe for this purpose.
  - **The background snapshot reads the default core through its socket.** An
    absolute `socket` in Herdr's config takes precedence. Otherwise the socket
    is `herdr-core/default.sock` under `XDG_RUNTIME_DIR` or the account's
    `/run/user/<uid>` directory. The fallback is
    `herdr-core/default/default.sock` under the XDG state home. The reader
    confirms absence through a missing entry at the resolved path. A stale
    socket, unreadable configuration or failed response leaves the snapshot
    unavailable. Along the socket and config paths, the reader requires
    directories owned by the login user or root. A writable shared directory
    must have its sticky bit set. The socket belongs to the login user.
  - The SSH adapter opens the socket with `direct-streamlocal` on the existing
    authorized connection. The reader sends newline-delimited `hello` and
    `terminal.list` requests. It verifies the generation, version and core ID
    and keeps session identities for the scanned host. Entries relayed by Herdr
    from other machines belong to those machines. The scan has a 15-second
    deadline and caps the list reply at 8 MiB and 20,000 rows.
  - On 2026-12-03 an isolated Linux fixture using the official herdr-core
    v0.1.22 release returned the core ID from `hello` and a live terminal's
    address and creation time from `terminal.list`. The same read worked over
    OpenSSH StreamLocal forwarding. Both missing and stale socket paths
    returned EOF to the forwarded client. See the [protocol schema](https://github.com/herdrdev/herdr-core/blob/v0.1.22/schema/hc.openrpc.json)
    and [socket selection](https://github.com/herdrdev/herdr-core/blob/v0.1.22/crates/herdr-core/src/paths.rs).
  - **Restore waits for the user's attach decision.** A Herdr tab restores as
    "Waiting for you" with **Rescan** and **Start core** on launch, reconnect
    and wake. Preflight can identify the binary with `herdr-core --version`.
    The socket snapshot supplies inventory while the tab waits.
  - **Rescan** and **Start core** are user actions. The Rescan dialog says the
    Herdr command starts the core when it is stopped, before it runs
    `hc ls --json`. **Start core** runs `hc server start`. The tabs waiting for
    Herdr verify their keys from that one answer (core id, address, `state`,
    `created_ms`), with no further `hc` call per tab.
  - **Attach after Rescan.** The user's click on a verified tab runs
    `hc connect` in a raw PTY. The call can start a core if the core exited after
    the Rescan, and no hc option prevents that. The adapter reports the step
    that failed and never reports success it did not see:
    1. Rescan answered (core id, `state: live`, `created_ms`).
    2. The framed hello and attach reply confirm the core, terminal address and creation time. A missing or replaced terminal fails this step.
    3. A check on a second channel, `hc server status --json`, compares the core
       id and the `uptime_ms` with the time since the Rescan. An uptime shorter
       than that time means a core started after the Rescan. The PTY closes and
       the tab says "The Herdr core on <host> restarted at HH:MM while attaching.
       Nothing is attached." A changed core id says the core was reset.
    The start that the call itself caused cannot be undone, and the message says
    one may have happened. The only way to remove it is an upstream read-only
    attach or the protocol client above.
  - **As built (issue #140).** The waiting pane carries the dialog's text, and
    its **Rescan** button is the confirmation. An attach from the host tree asks
    in a dialog first. Each tab runs its own Rescan: one Rescan reads
    `hc server status --json` and `hc get tN --json` in a single SSH command and
    verifies only that tab's key. It reads `get` because `hc ls` short rows
    carry no `created_ms`. The core id is judged before the terminal, so a
    reset core that lacks the address is named as reset. Addresses follow
    herdr-core's allocator (`t`, a digit 1-9, then digits and consonants but
    `l`: `t1b` is the 20th), checked by one validator for discovery and
    attach. Step 2 takes the viewer channel from the verified attach reply. The
    core sends the initial screen on that channel before any live output. The
    adapter splits its stream at the first `ESC[?9001h` or `ESC[?9001l`,
    which the core appends after formatting the screen. The session pump
    flushes the preceding bytes and delivers a screen mark at their exact
    offset. Recovery enables input after xterm parses through that offset.
    A separate observer's viewport cannot establish this ordering. The PTY
    gets none of the host's saved environment variables. Before the Rescan
    the app reads where herdr-core would listen for the login, as discovery
    does: `paths.rs` (the config's `socket`, read as TOML, else
    `default.sock` in the runtime or state folder). It reads over SFTP, or,
    on a host whose SFTP subsystem is off, with the same checks over exec:
    the first line of POSIX `ls -ldn` for each path (which never follows a
    symlink operand) and the config's bytes between two listings of it. The
    SSH adapter waits for the server's answer to the `sftp` subsystem
    request before it treats the channel as SFTP, so a server without the
    subsystem refuses at once and the fallback runs in time. The socket's parents
    must be ones only the account or root can change, and the socket itself
    the account's own, never a symlink, or nothing yet. Every step is pinned
    to it with `HC_SOCKET`, which comes before the config, so a shell's
    exports or a config that changes meanwhile cannot move any of them, and
    nothing else can be put behind the path. After the Rescan the socket is
    verified again: none there means the Rescan's core stopped (Restarted).
    The PTY then runs a gate before the client: it refuses at once, starting
    no core, unless a socket that is not a symlink is at the pinned path,
    runs `hc server status --json` there, prints the answer framed on a
    fresh line, then waits for one line. The app sends `attach` only when
    that answer names the Rescan's core id and process, with an uptime that
    grew with the time between. Another core id there is a reset
    (`session_changed`, as at step 3) and runs no client. Step 3, on the same socket,
    finds a restart by the core's process id, and by an uptime that grew less
    than the time surely passed between the Rescan's answer and step 3's
    question. An answer slow to arrive is not taken for a restart. A client
    exit already queued when that answer arrives fails the attach. The tab
    takes its session name and space from the `get` record the check
    verified, and its origin mark follows the pane's spec as it changes. The
    restart message gives no HH:MM, like the tmux messages. The parser follows
    the schema and `cli.rs` (open question 3): its fixtures are not recorded
    output.
  - Tests, with a Herdr fake behind `HostExec` that counts core starts and keeps
    a stale socket file:
    - **Stale socket.** A restore with the socket file present and no core
      leaves inventory unavailable and the tab "Waiting for you". The fake
      reports zero starts. Rescan shows the dialog first, runs `hc ls --json`
      once after the click, and the fake reports one start attributed to it.
    - **Core exits between Rescan and attach.** The fake exits the core after the
      Rescan. The user attaches. The test asserts the tab is not attached, the
      message names step 2 or step 3 according to the fake's answer, the fake
      reports exactly one start and none from restore, a reconnect or a wake.
    - **Restore leaves a stopped core stopped.** Launch, a reconnect and a wake
      can try the socket inventory while the tab waits for user action.
- **Install and update stay disabled on every OS family.** ADR 0043 allows only
  the package manager of the OS family and refuses `curl | sh` and manual or
  unowned binaries. The only documented herdr-core source is the project's
  installer script. No family has a package-manager source, so the dependency
  shows Unsupported with the manual instructions: the two official commands
  printed as text, the SHA-256-only trust note quoted above, and `hc update` for
  an existing install. The user runs them in a terminal tab. The inventory reads
  `installed_by` from `hc server status` when a scan runs, to say which manager
  owns the binary. Amending ADR 0043 to allow `hc update` or the installer is the
  owner's call, and this ADR does not change it.

#### Unverified, and what each item blocks

1. **Whether the agent CLIs of ADR 0037 send `kind`.** One third-party comment
   on PR #5172 reports `blocked` with `kind=permission` from one of them. It was
   not reproduced. Blocks: which agents show a kind in
   Needs input. Decided by the spike `M5-01`; until then no kind is shown for an
   agent. Settled 2026-12-02: both measured CLIs send `kind=permission`.
2. **Whether herdr-core's query reply lists `kinds=`.** Blocks nothing here.
   A CLI that gates the kind on that list needs it in the `M5-01` spike.
   Settled 2026-12-02 from source, not run: the CLI checks only that the reply
   starts with `?`.
3. **The JSON that `hc ls --json`, `hc get --json` and `hc events --json`
   print.** Taken from the OpenRPC schema and `cli.rs` ("JSON when piped or
   `--json`"), not run. The same holds for the `hc <semver>` text of
   `hc --version`, inferred from the CLI's clap name. Blocks the parser fixtures
   and the binary check of M4-05, which record real output from a core first.
4. **An attach that cannot start a stopped Herdr core.** The v0.1.22 socket
   experiment verified read-only discovery. Attach still uses the explicit
   action above and has its own start-safety limits.
   Settled by a recorded run in `M4-05` or an upstream flag.
5. **A space's name and folder, and the output of `herdr-app ls`.** Not in the
   core's API. `herdr-app ls` inspects an open window. Blocks naming a Herdr
   project after its space, and the origin tooltip's space name (M4-05).
6. **Versions before 0.1.22, and Windows hosts.** Not read or run. Blocks support
   claims outside the range above.
7. **Whether tmux forwards OSC 7501 in a redraw** (path B). Blocks the claim
   "hooks only" on path B from assumption to fact. `M5-01`. Settled
   2026-12-02 for tmux 3.4: nothing passes on a plain attach. Path B takes no
   evidence from the terminal, so its sources are hooks and the process
   (ADR 0037, amended).
8. **tmux below 3.4.** The inventory formats were run on 3.4 only. Blocks the
   claim that path B and the inventory work on 3.0 and 3.1, which are outside
   the supported range for control mode already.

### Per-host settings `tmux` and `tmux_tabs` are removed

`Settings.tmux`, `Settings.tmux_tabs`, the `Tmux` and `TmuxSession` types in
`domain/ssh.rs`, `apps/desktop/src-tauri/src/tmux.rs` and the two fields in the
host editor are deleted. Nothing joins a session on connect. A host's default
runtime is a host-scope setting of spec 22.2 and decides what **New terminal**
creates. Create always makes a detached session and attaches it, so
`new-session -A` is gone.

Migration of `hosts.json`:

- The format version goes from 15 to 16 (built as 17, see "Attach, create,
  rename and end as built"). Versions 14 (a forwarding rule's project) and 15
  (policy revisions and their high water) shipped before this migration, so it
  takes the next number. A file of version 15 or older loads.
  The loader reads both fields and drops them, and the next save writes version
  16, keeping what versions 14 and 15 added. An older build refuses version 16,
  as it does any newer file
  ([ADR 0005](0005-saved-hosts.md)). A device on an older build stops syncing
  and says why ([ADR 0030](0030-sync.md)).
- The loader writes a notice row to `state.db`: for each host and group that
  held a value, the id, the old session name or `off`, and the old `tmux_tabs`
  value. The row stays until the user dismisses the notice, so a restart does not
  lose it. It is device-only and never syncs.
- The notice appears once per device and says: "Tauminus no longer joins a tmux
  session when it connects. These hosts had one: <host, session name>. The
  session is still on the host. Open it with the command palette: Attach tmux
  session." For a group it lists the group and the count of hosts that
  inherited the value. A banner under the tabs shows it, whether or not the
  sidebar is open, and only its dismissal marks the row dismissed: a window
  closed before that shows it again at the next start.
- A value of `off` needs no action and is listed only as dropped.
- No default runtime is set on the user's behalf. That setting is stored on the
  host and changes only while the host is connected (22.2-R2), and nothing is
  reconfigured by itself (spec 25 rule 7). The notice offers **Use tmux for new
  terminals on this host**, which asks first.
- Until then, a host that auto-joined opens a plain terminal. The old session
  is a Discovered session in the tree after the first scan.

### Attach, create, rename and end as built

Amended 2026-12-04 (`M4-04`). The code differs from the sketch above in these
points, and this text wins where they disagree.

- **Format version.** The sidebar host order took version 16 first, so the
  `hosts.json` migration writes version 17. A file of version 16 or older loads
  and keeps what versions 14 to 16 added. An older build refuses version 17.
  The sync wire stays at 12, 14 or 16 as before: dropping two optional fields
  changes no record a reader of those versions reads.
- **The notice row.** The store reports what a file held in `tmux` and
  `tmuxTabs`, once per state of the file (a hash of its bytes). The device row
  is `_migration.tmux-join` in the device settings of `state.db`, with the
  state `pending` or `dismissed`. A row that exists is never replaced, so a
  dismissed notice stays dismissed when the same old file is read again. Hosts
  whose setting was `off`, and a bare `tmuxTabs`, leave a row and no words.
- **One probe, one invocation.** Verify is a single tmux invocation joined by
  `;`: `display-message -p -t '$N' 'P #{pid} #{start_time} #{session_id}
  #{session_created}'`, `display-message -p 'V #{version}'` and `list-windows
  -t '$N' -F 'W #{window_id} #{window_panes}'`. It runs on the lease that
  attaches. The reply is read in one exact shape (every line ends with a line
  feed, ids and numbers have no sign or leading zero, at most 1 000 windows).
  Any other shape is a failed check, never "gone". "Gone" is the one documented
  line `can't find session: $N`, and a server that prints no server only the
  documented text for the default socket. The probe also gives the version and
  the panes of each window, which choose the path.
- **Path B is verified in the server's queue.** The second-channel `Verify` of
  step 3 is replaced. Both paths run `if-shell -F -t '$N:' GUARD
  "attach-session -t '$N'" "display-message -p MISMATCH"`, where the guard
  holds the server pid and start time and the session id and creation second.
  On a PTY a failed guard prints `MISMATCH` and exits 0, and a client that
  attached starts with an escape sequence, so the first eight bytes tell the two
  apart. A server that restarted between the probe and the attach attaches
  nothing on either path. A tmux that prints `MISMATCH` for a missing id (tested
  on 3.4) reads as the same failed guard.
- **Path is chosen again, and checked once more.** If the probe saw one pane in
  each window and control mode then lists a split, the control client detaches
  and the session attaches on a PTY with a new guarded command.
- **Create** uses `tmux -L default` (it may start a server and make the socket
  folder) after `tmux -V` read 3.2 or later. Every other command uses `-S` on
  the default socket path, which never makes the folder. The new session's
  identity comes from `new-session -P -F 'P #{pid} #{start_time} #{session_id}
  #{session_created}'`, read as one line.
- **Create escapes the folder.** tmux expands `-c` as a format, and `#(...)`
  in it runs a command as the user (tested on 3.4: a directory named
  `dir#(touch x)` made `x`). A directory name on a shared host is the host's
  to choose, so each `#` in the folder is doubled, which tmux reads as one
  `#`. A folder with `;` is refused, because a `;` that closes an argument
  ends the tmux command. The session name, the token and the guard hold no
  character a format reads.
- **Rename** is guarded like End: `if-shell -F -t '$N:' GUARD "rename-session -t
  '$N' 'NAME'" "display-message -p MISMATCH"`, with the name limited to the set
  above.
- **One client per key.** The use case claims the key before it connects. A
  second attach of an open key, and a second attach that overlaps the first,
  is refused with `already_exists` before any command reaches the host. A key
  whose client ended is free again.
- **Error codes** the view branches on: `session_changed` (another instance, a
  session of another creation second, or a failed guard), `session_gone` (the
  same server, the session ended, or no server runs), `check_failed` (the host
  could not be asked or its answer is not one of the documented shapes) and
  `unconfirmed` (a rename or an end whose reply is not documented).
- **Saved tabs** keep a pane as `session` with the host, the instance, the id
  and the witness, and nothing else: no name, no windows. The witness is below
  2^53, the integers a JavaScript number holds exactly.

### Cases and what the UI says

The tab keeps its place in every case below. Rules 2 and 10 of spec 25 hold: a state
shows only with data that confirms it, and "not known" is never shown as
"stopped", "done" or "succeeded".

| Case | What happens | What the tab or dialog says |
|---|---|---|
| Server restarted between disconnect and reconnect (new pid or start time) | Scan shows another instance. The key does not match, even where `$3` or the name `build` exists. Nothing attaches. | "The tmux server on <host> restarted at HH:MM. This session is gone." Actions: **New session**, **Close tab**. A session of the same name on the new server appears in the tree as a different session. |
| Pid reuse (the old pid belongs to another process or server) | A pid with another start time is another instance. Same pid and start second with another `session_created` fails the witness. | Same text as above. |
| A key that matches a different instance of the same name | Matching is by key only. A name is never matched. | Same text as above. Session info shows both instances. |
| Id gone, instance same | The session ended while the app was away. | "Session ended on host" and **New session**. |
| Scan cannot run | No attach, tab Cached. | "Cannot check the sessions on <host>: <cause>" with **Retry**. |
| tmux not running (`no server running`) | Runtime axis Not running. The sessions are gone. | "tmux is not running on <host>. The session no longer exists." |
| Two devices attach the same key | Both are ordinary tmux clients. No `-d`. tmux's `window-size` decides the size, and the app never changes that option. Input from both reaches the pane. | Tab info: "Attached on another client" from `session_attached`. Spec 10 gives one device control and the others watch. Watch and Take control belong to the later daemon and relay work (10-R3 to 10-R6, plan section 5, "Daemon, relay and phone apps"). Until then both clients type, as recorded in spec 10. |
| A window gains a second pane while path A is attached | The control client stays, shows that window's active pane, and keeps the other panes alive in tmux. | Notice on the tab: "Window <n> now has several panes. Showing the active one." Action **Open full tmux view**, which detaches and attaches again through path B. Nothing switches by itself. |
| A window loses its split | Nothing changes. | none |
| Windows are added or closed | `%window-add` and `%window-close` update the tab in order. Crossing four windows switches between panes of the tab and the window bar, and the selected window stays selected. | none |
| The last window of the session closes | The session ends in tmux. The client sees `%exit` or the PTY closes. | "Session ended on host" once a scan confirms. Before the scan: "Connection to the session closed." |
| Link lost while attached | The tab is Lost, input locks, the session keeps running. | "Connection lost at HH:MM. The session is probably still running; checking after reconnect." It never says stopped. |
| End interrupted | See "Interrupted End". | "End requested at HH:MM, not confirmed." |
| Another device ends the session | This device's channel closes. A scan decides. | "Session ended on host", never "lost" once the scan confirms. |
| sshd refuses another channel (OpenSSH `MaxSessions` defaults to 10 channels per connection) | The attach fails. The tab stays Cached and nothing attaches partly. | "The host refused another channel. Close a tab on <host> or raise MaxSessions." with **Retry**. |
| tmux older than 3.2 | Path B only. Create is refused. | "tmux <version> opens in full tmux view. Starting new sessions needs 3.2." |
| Host character set is not UTF-8 | Path B, with no `-u`. | none |
| Herdr core id changed (state wiped) | Key mismatch, as for a tmux restart. | "The Herdr core on <host> was reset. This session is gone." |
| Herdr terminal finished (`state: finished`) | The key matches, the terminal is not live. No attach. | "Finished, exit <code>, <reason>." with **New session** |
| Herdr tab on launch, reconnect or wake | No `hc` command runs. | "Waiting for you. Rescan or start the Herdr core on <host>." with **Rescan** and **Start core** |
| Herdr core exits between Rescan and attach | See "Start safety", attach after Rescan. | "Attach failed at step <n>: <cause>", or "The Herdr core on <host> restarted at HH:MM while attaching. Nothing is attached." |
| End finds another session or server (tmux) | The bound command kills nothing. | "This session changed on <host> since it was checked. Nothing was ended." |

### Bounds

| What | Bound |
|---|---|
| Inventory output | 20 000 lines and 8 MiB per scan, whole scan fails above either |
| Inventory deadline | 15 s, the `HostExec` default |
| Verify and End deadline | 15 s, the End command is one invocation |
| Control client unanswered commands | 65 536 |
| Pane queue | pause at 1 MiB, resume below 256 KiB |
| Control line, reply | 1 MiB per line, 20 000 lines and 8 MiB per reply |
| Command line to tmux | 1000 bytes |
| Session name written by Tauminus | 1 to 64 of `[A-Za-z0-9_.-]`, no leading `-` |
| `TAUMINUS_SESSION` token | 128 bits, 32 hex digits |
| Tabs per `state.db` | as [ADR 0042](0042-device-state.md) (2 000 in all) |

## Alternatives rejected

- **A tmux pid alone as the instance.** The OS reuses pids.
- **The session name as the key.** A restarted server or another user's session
  can carry the same name, and a rename would read as a new session.
- **Keep `new-session -A` on reconnect.** It creates a session when the old one
  is gone and so hides that the work is lost, and it can run a startup command
  twice.
- **Control mode only.** A session with a split window would need a layout engine
  inside Tauminus that matches tmux's own and follows each of its commands.
  Path B shows tmux's layout with no such engine.
- **Plain attach only.** Path B hides each pane's own bytes behind tmux's redraw,
  which removes screen rules and OSC reports for the common case of one pane per
  window.
- **Link herdr-core as a library.** The crate is unpublished, and the version
  that matters is the one on the host.
- **Run `hc ls`, or `hc get` after a `test -S` check, on restore.** On Unix both
  start a stopped core, and a stale socket passes the check. That breaks spec 25
  rule 7 and 4.6-R9.
- **Verify, then `kill-session -t '$N'` as two calls.** A server restart in the
  gap can hand the id to another session.
- **Convert `tmux = NAME` into a default runtime during migration.** The setting
  lives on the host and changes only while connected.
- **Install Herdr Core with the project's installer script.** ADR 0043 refuses
  `curl | sh`, and the manifest has only a SHA-256 check from the same host.

## Consequences

- A user who relied on a host joining a session on every connect sees one notice
  and then a plain terminal. The session is one click away in the tree.
- A reconnect never creates. A lost tmux server leaves the tab in place with the
  cause, and the user decides whether to create a replacement.
- A session with a split window attaches with tmux's own layout and gives up
  OSC and screen-rule status. Hook status still works.
- Two instances of a name can sit in one host's tree after a server restart. They
  are separate sessions, as 1-R14 requires.
- Herdr appears with sessions, status and attach, but with no install button on
  any OS family and no read-only probe of a running core. A Herdr host the user
  prepared by hand works. One without Herdr shows the manual instructions.
- A Herdr project takes its name from its folder until the app's space names are
  readable.
- `hosts.json` moves to version 16. A device that stays on an older build stops
  syncing until it updates.
- `tauminus-runtime` owns the tmux and Herdr command builders, the parsers and
  the attach and end commands. The domain gains `RuntimeInstance`, `SessionKey`,
  the witness and the path choice as pure functions with tests on recorded
  output (M4-02, M4-03, M4-04, M4-05).
- The tests listed in M4-04, M4-08 and M4-09 hold the behaviour above: attach of
  an open key selects its tab, reconnect issues `attach-session` and never
  `new-session`, a changed instance keeps the old tab with an error, a split
  session uses path B, and an older `hosts.json` loads, drops both fields and
  reports once.
