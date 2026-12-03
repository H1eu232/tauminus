# ADR 0037: Agent status from evidence

- Status: accepted, amended 2026-11-30 (two layers, OSC 7501, screen rules), amended 2026-12-01 (herdr-core carries the OSC 7501 kind; a runtime that keeps its sessions keeps its instance), amended 2026-12-02 (spike `M5-01` results: one journal per host with generations, agent keys, Codex hook trust, OSC 7501 per agent and through tmux, Cancelling as a view state)
- Date: 2026-11-30

## Context

The Agents list, the tab marks and the Needs input count only help if they are
true. A terminal shows bytes; it does not say whether an agent is working,
waiting for an answer or done. Guessing from silence or from a spinner in the
output gives wrong states: an agent thinking for two minutes looks idle, and a
closed tab looks finished.

Agent CLIs and runtimes expose real signals, with different coverage:

| Source | What it carries |
|---|---|
| Claude Code hooks: `SessionStart`, `UserPromptSubmit`, `PreToolUse`, `Notification`, `Stop`, `SessionEnd` | JSON on the hook command's stdin |
| Codex `notify` program (`agent-turn-complete`), `codex exec --json`, approval requests from its app server | JSON |
| OSC 7501, the open status protocol herdr-core reads: `idle`, `working`, `done`, `blocked`, `error` | An escape sequence the agent writes |
| OSC 9 and OSC 777 notifications, BEL | An escape sequence the agent writes |
| The visible end of the screen, matched by rules per agent | Text the CLI rendered |
| Process exit | An exit status |

The team's functional spec (Tauminus Spec, section 2) splits what an agent is
doing now from how its last turn ended, and ranks the sources. This amendment
adopts both.

## Decision

### Two layers

A session always carries two independent values, plus metadata:

- **Activity now:** Starting, Working, Needs input, Idle, Cancelling, Unknown.
  Amended 2026-12-02: Cancelling is a view state of the device that sent the
  cancel, and the state machine never holds it. Needs input has a kind (permission, question or sign-in) when the source
  gives one.
- **Result of the last turn:** none, Completed, Failed, Cancelled,
  Interrupted, Unconfirmed.
  - No result means not known, never success.
  - Completed needs evidence of success; a turn that ended without it is
    Unconfirmed.
  - Interrupted means the agent stopped or died without anyone asking.
  - Cancelled follows only a confirmation; when none comes, the view returns
    to the evidenced activity with the reason (amended 2026-12-02 below).
- **Unseen:** Completed and Failed stay marked unseen until the user opens the
  session, counted per device.
- **Changed at**, **confirmed at**, and **source** track the last change and
  the latest accepted report of the current status. Repeated reports update
  confirmation time, which the Agents list shows.

A pure state machine in `tauminus-domain`, `apply(state, evidence) -> state`,
changes either layer only when evidence arrives. No timer and no silence moves
it. Closing a tab is not Completed, a lost connection is not Cancelled or
Interrupted, and a live process is not Working. Sending input to an Idle
session still needs the user, since Idle only says the agent waits for a task.

Connection state and freshness are separate fields of the host (live, or
cached with the time last known). A lost connection marks the session's state
stale; it does not change it.

### Sources and their rank

1. The agent CLI's own hooks or official integration.
2. OSC 7501 reports.
3. Screen rules: a versioned rule set per agent, matched against the end of
   the terminal buffer in the backend (never the part the user scrolled to),
   updatable and overridable per host.
4. Process only: the session shows Unknown.

A live hook source wins over screen rules; when the process exits, the hook
loses its precedence. A report older than one already applied from the same
source is ignored. Screen rules may set the activity but never a Completed
result: a turn they see end is Unconfirmed. OSC 9, OSC 777 and BEL count as
weak evidence for Needs input only.

Screen rules need the rendered tail of the terminal. The raw output ring
from ADR 0022 can still contain text erased by a redraw, so the backend keeps
a headless screen model per agent pane, fed from the same bytes, and the rules
read its last rows. Terminal bytes still never enter React state. Without a
current screen or stronger evidence, show Unknown. Sending input is governed
separately by [ADR 0038](0038-agents-on-guarded-hosts.md#no-input-without-the-users-say).

**Explain status** in Session info shows the source in use, the rule that
matched and the evidence.

### Hooks without editing the user's files

Tauminus does not write into `~/.claude/settings.json` or any other user
config on the host without asking. Where the CLI accepts a per-run override,
each launch passes one: Claude Code takes a settings file or inline JSON with
`--settings`, and Codex takes `-c key=value` overrides. Amended 2026-12-02:
Codex runs `-c hooks` only with a flag that needs the user's yes, and `notify`
is dropped as evidence. An agent whose hooks can only live in its user config
gets an entry there after the user's yes in preflight, and the entry is listed in the
host's settings so it can be removed. The hook command appends one JSON line
per event to a journal on the host, mode 0600. Amended 2026-12-02: one journal
per host, set out below, replaces the file per session.

The desktop reads the journal over an SSH exec channel from its stored
position, so events written while the laptop slept arrive in order. Amended
2026-12-02: the position names the journal generation, and the amendment below
sets what the reader does after a rotation or a gap. No daemon is needed.

### Session identity

A session is identified by host, runtime instance (an id for each install or
start of tmux or herdr-core on that host; a core that keeps its terminals
across a restart keeps its instance, [ADR 0044](0044-runtimes-and-herdr.md))
and the id the runtime gives the session. A reinstalled runtime, or another runtime answering at the same
place, is reported to the user and never merged with the old sessions. The
agent CLI's own conversation reference (for `claude --resume`, `codex resume`)
is stored apart and used only to resume a conversation, never as the session's
identity.

### Where the code lives

- `tauminus-domain`: the two-layer state machine, the rank rules, and pure
  extractors for OSC 7501, OSC 9 and OSC 777, next to `password_prompt.rs`.
- `tauminus-app`: the `AgentEventSource` port, a bounded channel of evidence
  (ADR 0003), and the `AgentSessions` use case.
- `tauminus-agents` (new adapter): per-agent launch argv, the settings file,
  the parsers for hook JSON, and the screen rule sets. Amended 2026-12-02:
  `notify` is dropped as evidence.

## Consequences

- Each agent has a capability matrix. An agent with no source above process
  shows Unknown for its whole run, and the UI says why.
- The journal is user data on the host. Amended 2026-12-02: the host's
  sessions share it, the host's settings list it, and a session's lines leave
  it when rotation drops the older file.
- Screen rules break when a CLI changes its output. Their version is shown in
  Explain status, and a stale rule degrades to Unknown, not to a wrong state.
- The kinds of Needs input (permission, question, sign-in) are only as good as
  the source: OSC 7501 documents `blocked`. herdr-core 0.1.22 carries the kind
  (checked 2026-12-01, spec 2.3-R2, [ADR 0044](0044-runtimes-and-herdr.md)). Which
  agent CLIs send it is checked per agent in the `M5-01` spike. Amended
  2026-12-02: both measured CLIs send `kind=permission`.
- Tests feed recorded evidence streams through the state machine: a silent
  agent stays at its last state or Unknown, a dropped connection is stale and
  not finished, a turn seen only by screen rules ends Unconfirmed, and an older
  report from the same source changes nothing.

## Amendment: spike results, one journal per host, and the cancel wait

Date: 2026-12-02. Spike `M5-01` (issue #148) and plan decisions D47, D48 and
D49 of [the workspace rebuild](../plan/epic.md). The spike code and the raw
CSV stayed on the test machine; nothing of it is in the repository.

### What each CLI offers

Measured with Claude Code 2.1.332 and Codex 0.169.0. Text marked "read from
the bundle" was read in the CLI's own code and not run.

| | Claude Code | Codex |
|---|---|---|
| Hooks per run | Yes. `--settings` with a file or inline JSON. The hooks add to the user's own hooks. | Only with `--dangerously-bypass-hook-trust`. Without it, `-c hooks.<Event>=[...]` is skipped with no message. The flag also runs untrusted hooks from the user and project layers, so it needs the user's yes in preflight. `-c notify=[...]` runs without it. |
| Hook events seen | `SessionStart`, `UserPromptSubmit`, `PreToolUse`, `PostToolUse`, `PermissionRequest`, `Notification` (`permission_prompt`), `Stop`, `SubagentStop`, `SessionEnd` | `SessionStart`, `UserPromptSubmit`, `PreToolUse`, `PermissionRequest`, `PostToolUse`, `Stop`, `Interrupt`, `SessionEnd`. No `Notification`. |
| OSC 7501 | Sent only after the terminal answers `OSC 7501 ; ? ST`. The check is a reply that starts with `?` (read from the bundle). Keys `state`, `app=claude-code`, `id`, `kind`, `progress`, `title` and `msg` (both base64). States seen: `idle`, `working`, `blocked`, `done`, `clear`. | Sent without a query. Keys `state`, `app=codex`, `kind`. States seen: `idle`, `working`, `blocked`, `clear`. Reports `idle` at launch. |
| `kind` | `permission` seen. `question` and `auth` were not seen (read from the bundle). | `permission` seen. |
| OSC 7501 through tmux 3.4, plain attach | None. The query reaches tmux, tmux does not answer, and the CLI sends no report. | None. The pane wrote 6 to 8 reports per session; the attached client received 0, in 5 of 5 sessions. |
| Pre-tool hook | `PreToolUse`. Exit 2 blocked `touch`, also under `bypassPermissions`. | `PreToolUse`. Exit 2 blocked `touch`; the TUI printed "PreToolUse Blocked". |
| Resume | `claude --resume <id>`, printed on exit | `codex resume <id>`, printed on exit; `codex exec resume <id>` |
| Turn end on cancel | No hook after Esc on a permission prompt. Esc while working was not measured. | `Interrupt` on every Esc |

A raw OSC 7501 written in a tmux pane did not reach the attached client with
`allow-passthrough` off or on. The `ESC P tmux;` wrapped form passed with
`allow-passthrough` on only. Control mode carried it in `%output`. This turns
item 7 of [ADR 0044](0044-runtimes-and-herdr.md#unverified-and-what-each-item-blocks)
into a fact for tmux 3.4: no OSC report reaches the app on path B, so path B
takes status from hooks and the process only.

Codex `notify` is dropped as evidence. Its `agent-turn-complete` came
mid-turn, before tool calls and while an approval waited, and twice in one turn
in some sessions. Adding it to the hooks raised wrong checkpoints for Codex
from 1 to 2 of 97.

### Delay and Unknown share

Setup: one machine, two `sshd` processes on 127.0.0.1 (OpenSSH 9.6p1), the
desktop side reaching the target through the jump host with `ProxyJump`. One
exec channel ran `tail -c +<offset> -F` (GNU coreutils 9.4) on the journal.
Each CLI ran 20 sessions in a scratch folder with the cheapest model: 15 in a
plain PTY that answered the OSC 7501 query, 5 inside tmux 3.4. Each set held
plain answers, a tool call, an accepted permission and a denied one.

The chain RTT over the exec channel was p50 0.373 ms and p95 0.458 ms
(N 200, min 0.272, max 0.649). These numbers are loopback. The reader
streams over an open channel, so an event makes one trip from the host to
the desktop. The delay of that trip over a WAN was not measured.

Delay runs from the hook's first timestamp to the line read from the exec
channel on the desktop side. It leaves out the CLI's time to start the hook,
the interpreter start of the hook, and the app's own path to the screen.
Nearest-rank percentiles, journal on tmpfs where `tail` uses inotify:

| CLI | N events | p50 | p95 | Max |
|---|---|---|---|---|
| Claude Code | 120 | 9.148 ms | 12.650 ms | 41.405 ms |
| Codex | 158 | 8.979 ms | 13.458 ms | 42.048 ms |
| Both | 278 | 9.069 ms | 13.182 ms | 42.048 ms |

The hook itself took p50 8.465 ms and p95 12.552 ms from start to write. It
was a Python script that held the sequence lock only. From write to read the
delay was p50 0.549 ms and p95 0.771 ms.

The CLI adds its own time before the hook starts. From Enter to the start of
the first `UserPromptSubmit` hook (N 20 per CLI), Claude Code took p50
96.5 ms and p95 174.4 ms, and Codex took p50 640.7 ms, p95 771.8 ms and up to
991.5 ms. Enter is taken as the checkpoint 1 s after it, so these values are
low by the few milliseconds the driver needed to read the screen. The app's
path from the reader to the screen is outside this spike. Event to UI is
therefore the sum of the CLI's time, the hook, the chain and the app; the
spike measured the first three.

GNU `tail` polls instead of using inotify on a file system it treats as
remote, which on this machine was overlayfs. The same events then took
p50 504.459 ms and p95 961.093 ms with the default 1 s poll, and p50 64.244 ms
and p95 106.391 ms with `-s 0.1`. The reader passes `-s 0.1`.

Status was derived from hooks only and compared with the screen at fixed
checkpoints: ready, 1 s after submit, turn end, after each answer, and exit.

| CLI | Checkpoints | Unknown | Wrong | Sessions with Unknown |
|---|---|---|---|---|
| Claude Code | 88 | 0 | 4 | 0 of 20 |
| Codex | 97 | 20 | 1 | 20 of 20 |

- Codex runs `SessionStart` when the first prompt is sent. Every Codex session
  is Unknown from launch to the first prompt by hooks. Its OSC 7501 `idle`
  covers that span outside tmux.
- The Codex wrong case: `UserPromptSubmit` arrived 0.086 ms after the
  checkpoint 1 s after Enter.
- The 4 Claude Code wrong cases are the 4 denied permissions. No hook fires on
  Esc, so the hooks still say Needs input. OSC 7501 reported `blocked` and then
  `idle` in the 3 sessions outside tmux.

### One journal per host

- Path: `~/.local/state/tauminus/agents/events.jsonl`, mode 0600. One file per
  host keeps the reader at one exec channel per host (D47); a file per session
  needs a channel per session, and 10 sessions per connection is the common
  server limit. The XDG state folder survives a reboot and sits on a local
  file system in the common case.
- Keys: each agent launch gets its own key in `TAUMINUS_AGENT`, a 128-bit
  random token (32 hex digits) set in the environment of the agent's command
  only. `TAUMINUS_SESSION` ([ADR 0044](0044-runtimes-and-herdr.md)) is set on
  the runtime session, so every pane of a tmux session inherits it. It still
  names the runtime session and the guard check of ADR 0038 still uses it.
  Journal lines and sequence files are keyed by `TAUMINUS_AGENT`. The hook
  exits without writing when either variable is unset or malformed. Claude
  Code `-p` and `codex exec` ran the hook with `TAUMINUS_SESSION` unset, and no
  journal file was created.
- Line: one JSON object with the agent key, the sequence number, the host time
  in milliseconds, the hook event name, the Needs input kind when the event
  gives one, and the tool name. Nothing else is written: no prompt text, tool
  input, message or file content, because they can hold secrets and have no
  bound. These fields keep a line far below 4 KiB, so the 4 KiB cap is a
  check. A line over it is not written, and the reader sees a gap.
- Hook contract: the status hook always exits 0 and writes nothing to stdout
  or stderr, so it never blocks or decides a tool call. The guard hook of
  ADR 0038 is a separate command. Each lock wait is bounded at 1 s. What a
  timeout leaves behind is set out in the order of a write below. Locks use the `flock(2)` system call,
  which Linux and macOS both have, and never the `flock(1)` tool. The hook's
  language is chosen in `M5-04`.
- Order of a write: take an exclusive lock on `agents/seq/<agent>`, increment
  the number, take a shared lock on `agents/journal.lock`, open `events.jsonl`
  with `O_WRONLY|O_APPEND` and no `O_CREAT`, write the line once, close, and
  release both locks. A missing `events.jsonl` is created only as set out in
  the rotation rules below, so a journal file never lacks its header.
- A lost write is always a skipped number:
  - If the journal lock times out, the number is spent, and the reader sees a
    gap at the next line of that agent.
  - If the sequence lock times out, the hook has no number yet. It creates
    `agents/seq/<agent>.lost` with `O_CREAT`, which needs no lock, and exits.
    The next hook of that agent that holds the sequence lock and finds the
    marker adds 2 instead of 1 and removes the marker, so the reader sees a
    gap at that line.
  - A lost event is therefore found at the next event of the same agent, and
    not before. Until then the status shows the last evidence. A lost `Stop`
    keeps Working on screen until the next hook event or the end of the
    process, and nothing in the journal can tell the reader sooner. This is a
    known limit of hook evidence.
- A line of at most 4 KiB written once with
  `O_APPEND` did not tear: 16 writers of 2000 lines of 4096 bytes left 0 torn
  lines on overlayfs and on tmpfs.
- Order on read: the reader drops a line whose number is not above the last
  applied for that agent key. A number that skips is lost evidence. The
  session is marked stale with the gap named in Explain status, and its next
  event clears the mark. Stale changes no activity and no result.
- Generation: the first line of each journal file is a header with a
  generation number and its creation time. The first journal of a host starts
  at 1. The device stores its position per host as (generation, byte offset).
- Rotation: when the file is over 8 MiB, on connect or while tailing, the
  reader takes `journal.lock` exclusive (bounded at 1 s, retried at the next
  check), writes `events.jsonl.new` with `O_TRUNC`, mode 0600, holding the
  header of the next generation, `fsync`s it, renames `events.jsonl` to
  `events.jsonl.1` (replacing an older one), renames the new file to
  `events.jsonl`, and releases the lock. No line is copied. A hook opens the
  file only after it holds the shared lock, so each line lands in the file
  that is current while it writes.
- A missing `events.jsonl` means a first write on the host or a rotation cut
  between its two renames. The hook that finds it missing, and the reader on
  connect, repair it the same way: release the shared lock, take
  `journal.lock` exclusive (bounded at 1 s), and look again. If the file is
  still missing and `events.jsonl.new` holds a header, the cut rotation is
  finished by renaming it to `events.jsonl`. Otherwise a new file is made by
  the rotation steps, with generation one above the header of
  `events.jsonl.1`, or 1 when there is none. The hook then takes the shared
  lock again and writes. A `.new` file left by a rotation cut before its first
  rename sits beside a current `events.jsonl` and is overwritten by the next
  rotation. A repair that times out loses the line as above.
- Reading after a rotation: a stored generation equal to the current header
  continues at its offset. One below reads `events.jsonl.1` from the offset to
  its end, then the current file from its start. Any other value, a missing
  position, or a header generation below the stored one (the journal was
  recreated, so per-agent numbers restart) reads `events.jsonl.1` and the
  current file from their start and marks the host's sessions stale until
  their next event. These two files are the full state on the host; nothing
  else holds it. Several devices keep their own positions, and a device loses
  lines only when two rotations pass while it is away.
- Sequence files: a live agent's number never restarts, so nothing deletes
  `agents/seq/<agent>` by age. The hook deletes it, and any `.lost` marker,
  after it writes the `SessionEnd` line. For an agent that ended without
  `SessionEnd`, the device that launched it deletes them once it has evidence
  that the agent's process ended (the pane is dead or the session is gone,
  ADR 0044). A key is random per launch and never reused, so a file left
  behind is a few bytes on disk and never feeds a number to a new agent.
- The spike checked a rename with `tail -F`: it followed the new file over the
  chain. Rotation under concurrent hooks, the read after a rotation and two
  devices on one host are tests of `M5-04`.

### Codex hooks and the trust flag

`--dangerously-bypass-hook-trust` also runs the hooks of the user and project
layers that Codex would otherwise hold for review, and those hooks run outside
the guard.

- On a guarded host (ADR 0038) Tauminus never passes the flag. Codex there
  gets status from OSC 7501, screen rules and the process outside tmux and on
  path A of ADR 0044, and from the process only on path B, where the terminal
  gives no evidence. On path B its activity is therefore Unknown while it
  runs, and Explain status says why. Its guard stays the approval policy of
  ADR 0038. Amended 2026-12-02 by
  [ADR 0045](0045-guard-helper.md#disagreements-with-other-documents): the
  approval policy alone never runs `Policy`, so Codex is unavailable on a
  guarded host until a route reaches the guard check (`M6-07`).
- On another host the flag is passed only after the user's yes for that host
  and project folder. The question lists the hook files of the user and
  project layers with a digest of each. A changed digest or a new file asks
  again before the next launch.
- Without a yes, the sources are those of a guarded host.

### Precedence without a timer

No timer changes status. A hook keeps precedence until evidence ends it: a
hook event, the end of the process, or the end of the session. A newer report
from a lower source does not change the status. Explain status shows it as a
disagreement, with both sources, their reports and their times (D48). A
denied permission in Claude Code is the measured case: the hook says Needs
input, OSC 7501 says `idle`, and the session shows Needs input with the
disagreement until the next hook event. When no lower source reports, as for
Claude Code inside tmux, Explain status shows the last hook event, its time and
the known limit of this CLI version: no hook fires on Esc at a permission
prompt. A denial changes no status, so it sends no notification; the one sent
when Needs input began stays the only one.

### The cancel wait

Cancelling is not a value of the state machine. The device that sent a cancel
shows Cancelling on the tab and in the Agents list, under In progress as spec
9.2-R2 groups it, while its request is open. Other devices show the evidenced
activity. Evidence of the cancel sets Cancelled. Codex fires `Interrupt` on
every Esc, also one typed straight into the terminal. Each is a user asking to
stop, so it sets the result Cancelled whether or not a Tauminus request is
open. Interrupted stays for an agent that stopped or died without anyone
asking. After 10 s without evidence the request ends, the view returns to the
last evidenced status, and it shows the reason. The 10 s bound ends the
user's request in the view. It never sets or clears a status, so the rule that
no timer changes status holds. Claude Code sends no hook after Esc on a
permission prompt, so that cancel ends this way unless a later event arrives.

### The kind of Needs input

herdr-core carries the OSC 7501 kind ([ADR 0044](0044-runtimes-and-herdr.md)).
Both CLIs send `blocked` with `kind=permission`. All 16 sessions outside tmux
that showed a permission prompt sent it, and so did the pane capture of the 2
Codex permission sessions inside tmux. Claude Code checks only that
a query reply starts with `?`, and the herdr-core 0.1.22 reply starts with
`?:states=`, so `kinds=` in that reply is not needed (items 1 and 2 of ADR
0044). This was read from the source; it was not run with a built core.
A `PermissionRequest` hook also sets the permission kind. The kinds question
and sign-in were not seen, so they show only when a source sends them.

### Still open

- Claude Code inside tmux control mode reports only if its query is answered.
  Whether the desktop can answer a pane's query through control mode was not
  tested. Until it is, Claude Code in tmux has hooks, screen rules and the
  process on path A, and hooks and the process on path B (ADR 0044).
- The delay of a hook on a host where the journal sits on NFS or another
  remote file system was not measured beyond the poll bound above.
- Claude Code: whether a hook fires on Esc while working, and whether the idle
  `Notification` fires after a denied permission, which would end that Needs
  input with evidence.
- Whether a `PreToolUse` hook of the user or project layer that returns allow
  can pass over the guard's deny or the supervised approval. The ADR 0038
  tests check it per CLI before an agent runs on a guarded host.
- Whether Codex hooks follow the exit code and stdout rules of Claude Code
  hooks.
