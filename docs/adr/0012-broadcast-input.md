# ADR 0012: Broadcast input and snippets on many hosts

- Status: accepted, amended to keep authentication input local, amended 2026-12-01 (no grid tab, one send gate)
- Date: 2026-10-23

## Context

v0.3 adds running one snippet on many hosts, and broadcast input: keys
typed in one pane reach the other selected panes, with Ctrl+C reaching
them at once. A user broadcasts to a handful of panes; a tab holds at
most 16 and the window 64.

Each pane may be a prod host with its own guard, and the guard may be
holding input while it checks a line.

## Decisions

### What is broadcast

The shell keeps the set of broadcasting panes. What the user types in a
member goes to every other member through that pane's
`TerminalController.type`, so each pane's prod guard checks and asks for
itself. Replies the terminal makes for itself (cursor, device, mode,
and window reports, focus in and out, mouse reports, OSC and DCS
answers) stay in their pane: they describe that pane's screen, and a
host that could make its terminal reply into other panes could type
into them. Keys go only to members in the same tab, to panes whose
session runs, and, on a saved host, after its startup snippets: keys
sent while a pane connects would wait and arrive before those. A closed
pane leaves the set.

Keys a pointer makes stay in their pane too: wheel scrolling in a
full-screen program and Alt+click send arrow keys worked out from that
pane's screen. A paste is unwrapped and bracketed again in each member
as that member's shell asked, so a shell without bracketed paste never
sees the markers as keys. Ctrl+F3 and Shift+F3 encode the same as a
cursor report and stay in their pane; telling them apart would mean
tracking each pane's queries.

Input at a detected authentication prompt stays in that pane. Broadcast
also skips a destination at an authentication prompt. Both checks cover
the entire line through Enter, Ctrl+C or Ctrl+D once the user starts
answering a prompt, since an echo of `*` can hide the original prompt.
For half a second after the source submits any line, broadcast or local,
its keys wait for the next prompt before any of them reach a peer: broadcast
can come on, or a maximised tab be restored, before that prompt shows. A line
released from a hold starts its own. Keys always reach their own pane at once.
The app checks each key on arrival, every screen update during the hold, and
again before release.
If any check sees an authentication prompt, the whole batch stays local even
if the prompt disappears before release. The app reports skipped input and
leaves ordinary panes in the broadcast group. See [spec 15](../spec.md#15-snippets-autocomplete-broadcast).

### Ctrl+C is never queued

Ctrl+C goes through `interrupt` immediately in eligible panes. At an
authentication prompt, Ctrl+C stays in the pane where it was typed. On a
guarded pane the guard sends it at once and drops what waited behind a
check, together with that check: the shell clears the line, so input
typed before Ctrl+C must not arrive after it, and a question about a
cleared line must not be asked. A question already on screen stays for
the user to answer.

### A snippet on many hosts

"On hosts" in the Snippets dialog picks saved hosts, up to a tab's 16.
The placeholders are filled once. Each host opens in its own pane of a
new tab, in a grid of about √n columns, and the panes broadcast
together, so the user can follow up in all of them. The splits are balanced, so every pane gets an equal share. The
snippet is typed into each pane once its session is up and its startup
snippets are typed, so they run first; a pane whose session ends before
it ever comes up never runs it, even after a retry, and the user is
told. Hosts that cannot connect or find no room are named in one
notice.

## Consequences

- A guarded pane in a broadcast asks for itself; the user answers each.
  Panes without a guard have already run the line when another pane
  asks.
- A question answered after a Ctrl+C sends nothing: the line it asked
  about is gone.
- Each member writes through its own input queue, so a key costs one
  IPC call per member: 320 calls a second at 16 panes and 20 keys a
  second. A batched write for unguarded members is the next step if
  that shows. The guard scans a paste with one regex pass, so a 1 MiB
  paste into 15 guarded panes costs about 90 ms, not 2 s.
- Broadcast and multi-host runs reuse the input path of a single pane,
  so the prod guard and the history see the same keys either way.

## Amendment: no grid tab, and one send gate for every automatic sender

Amended 2026-12-01. Plan decisions D41 and D51 of
[the workspace rebuild](../plan/epic.md). Spec requirements:
[15-R2, R8, R9 and R10](../spec.md#15-snippets-autocomplete-broadcast),
[9.1](../spec.md#91-running-agents). The authentication rules, the Ctrl+C
rule and the per-member input path above stand. The section "A snippet on
many hosts" no longer holds: this amendment replaces it.

### The "On hosts" grid tab is removed

A snippet no longer opens a tab with one pane per chosen host, and nothing in
the app builds a grid from a host list. A tab belongs to one host and one
project (spec 7.1), which the grid broke. The balanced splits, the `√n`
columns and the pane limit that came with it go too.

### A snippet runs on chosen open sessions

**Run on sessions**, in the Snippets page of Terminal tools, lists the open
sessions of the host the page targets and, when the user adds them, of other
hosts. The user picks up to 16 targets. The limit is the old grid's, and the
broadcast's limit of a tab's panes. The placeholders are filled once, before
any target gets the text.

- Nothing opens. No tab, pane or session is created by a run. When no terminal
  is open on the host, the page offers **Open terminal on `<host>`**, and the
  user runs the snippet afterwards.
- Each target gets the text through its own `TerminalController.type` after
  the gate (below), so the prod guard of each pane checks and asks for itself.
  A prod target asks for the typed host name, once for its run.
- A target whose session is not up, or whose startup snippets are not typed,
  is skipped with that reason. Nothing waits for it and nothing is queued, so a
  target that comes up a minute later never receives a snippet the user has
  forgotten. This replaces the old rule that a pane typed its snippet once
  its session came up.
- The report lists one result per target, kept apart: **sent** (the text was
  typed into the pane), **skipped** with a reason, or **declined** (the user
  refused the guard). The skipped ones are named. The report stays until the
  user closes it. Sent means typed: whether the host ran the line shows in
  that pane.
- A run of 16 targets costs 16 gate checks and 16 `type` calls, O(n) in the
  targets.

### One send gate

The gate is one function. Every sender that types without the user's own key
press in that pane calls it before it types:

1. a snippet run on one or many sessions;
2. a startup snippet;
3. broadcast input and its interrupt;
4. a trigger's send-text action;
5. accepting a completion entry or a history suggestion
   ([ADR 0023](0023-command-completion.md)).

A key the user types in a pane is not a send. Password fill is not either:
it is offered at a matching prompt and needs a click
([ADR 0021](0021-password-fill.md)). It is refused on an agent pane, which
opens without agent forwarding (plan issue `M5-06`).

At the moment of sending, the gate reads the applied status of each target
that is an agent session ([ADR 0037](0037-agent-status-from-events.md)). It
reads the record, not the pane's screen and not a status copied when the list
was built. A target passes unless it is one of:

| Target | Reason given | Confirm and send |
|---|---|---|
| **Needs input** | waiting for an answer | offered, under the conditions below |
| **Unknown** | no status source, or none that answers | never |
| **Stale** | the host's link was lost, so the status is old | never |
| **Unreadable** | the record is missing or the lookup failed | never |

A session that is not an agent session passes. The refusal names the session
in the report with its reason. The lookup is a map read, O(1) per target, so
16 targets at 20 keys a second cost 320 reads a second.

- **Fails closed.** A record the gate cannot read, a lookup that fails, or one
  that times out, refuses the target
  as unreadable. Nothing is sent to it. The same rule as the guard
  ([ADR 0006](0006-prod-guard.md)).
- **Order of checks.** The gate runs first. A passing target then goes through
  the authentication-prompt checks above, and the pane's guard reads the line
  at Enter. Each check can only refuse more.
- **Confirm and send applies to Needs input only.** Unknown, Stale and
  Unreadable are hard denials: the report gives the reason and offers no
  confirmation, because the app has no current evidence of what the agent is
  waiting for (spec 9.1). A Needs input target is offered it only while its
  record is live (not Stale) and carries a source, such as a hook event or a
  matched screen rule, that put it in that state.
- **The confirmation is bound to that state.** A confirmation covers one send
  of one text to one session. It records the session key, the `changed_at`
  stamp, the input kind and the source of the record the user saw. At send
  time the gate reads the record again and sends only if the session still
  exists, is still in Needs input, is not Stale, and `changed_at`, input kind
  and source match. When any of them differs (the agent answered, moved to
  Working, lost its host link, or asked another question), the send to that
  target is refused and reported as "status changed since confirmation", and
  the user may confirm again against the new state. Other targets of the same
  run are unaffected. A confirmation is held in memory only. It is void when
  the app restarts and is never stored.
- **Broadcast keys are never confirmed.** A key stream cannot ask a question
  per key. A target in Needs input is skipped for broadcast keys, and the user
  types in that pane. An interrupt sent through broadcast follows the same
  rule, so a Ctrl+C meant for a shell does not land on an agent that is asking
  for permission. The interrupt is still never queued: the gate answers from
  memory, so it adds no wait.
- **One check per send.** A snippet of 64 KiB is one send. The gate runs once
  before its text is typed, and a status that changes while it types does not
  split it.
- **A startup snippet runs once**, on the first open of the session. It does
  not run again after an automatic reconnect or on attach to an existing
  session (spec 15-R3).

### Consequences

- A broadcast of three sessions with one in Needs input sends to two and names
  the third as skipped. Nothing reaches a permission request by accident
  (spec 15-R10, 9.1).
- A user who wants one snippet in several host sessions opens them first, and
  picks them. The app no longer opens them. A user of the old grid loses that
  shortcut and gains a report per target.
- The gate adds no state of its own. A restart, a crash or a downgrade leaves
  nothing to repair, since confirmations live in memory and no queued input
  exists. A device on an older build has no gate and no run on sessions, and
  the grid it had is gone with it.
- A sender added later calls the gate or is a defect. The tests for each
  sender in the list above fail when a call to `TerminalController.type`
  bypasses it.
- A session in Unknown stays unreachable for automatic input until it has a
  status source. The report says what is tracked on that host.
