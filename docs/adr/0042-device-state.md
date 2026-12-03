# ADR 0042: Device state lives in a local database; projects and settings sync as documents

- Status: accepted, amended 2026-12-01 (install runs; editor save cleanup
  records) and 2026-12-02 (guard helper records)
- Date: 2026-12-01

## Context

[Spec 7.5](../spec.md#75-saving-the-layout) saves layout per device and
restores workspaces. [Spec 22.2](../spec.md#222-scope-and-when-a-change-applies)
and 18.2 keep shared settings apart from device-only data. [ADR 0036](0036-agent-workspace.md)
makes Projects part of the product and says they cannot live in webview storage.

[ADR 0013](0013-workspaces-and-status-dots.md) put workspaces in the webview's
local storage, beside the theme and the key bindings, because no other reader
needed them. That no longer holds:

- Restoring a workspace attaches sessions that still exist and shows the Agents
  list, so the backend must read the layout, session records and last known
  status before the webview renders.
- A webview can lose its storage (a cleared profile or a reset of its data), and
  the tabs, panes and notes go with it.
- Projects, shared settings and the phone layout need one writer that sync and
  the phone can trust.

## Decisions

### Four documents, one writer

| File | Holds | Syncs |
|---|---|---|
| `hosts.json` (exists) | Hosts, groups, forwards, host order | yes ([ADR 0030](0030-sync.md)) |
| `projects.json` (new) | Projects and their order | yes, as a new document kind |
| `settings.json` (new) | App values that are shared, and per-host overrides | yes, as a new document kind |
| `state.db` (new) | Everything below | never |

`state.db` holds: named workspaces, tabs and pane trees, the device layout
(sidebar and Inspector width, open tree nodes, pane split ratios), settings
that belong to the device, session records, the last known status of each agent
session, seen marks, confirmed session-to-project mappings, the inventory cache
and recents.

The backend is the only writer of all four. The webview never opens a file and,
once the move is done, keeps nothing under `tauminus.*` in its own storage.

### What syncs and what never does

Shared: hosts, groups, projects and their order, and the settings that the
spec marks as shared (App values and Host overrides).

Never shared, whatever the sync target: the device layout, local paths,
forwarding listeners, installed fonts, seen marks (per device, spec 2.2), agent
modes (spec 27), session records, last known status and the inventory cache.
The layout is stored per device and per class, `desktop` or `phone`, so desktop
sizes never reach a phone (spec 7.5). [ADR 0030](0030-sync.md) gets an
amendment when the two new documents join sync.

### Why a database for `state.db`

It is written on every layout, tab and status change. A row update is
O(log n) in the number of rows. Rewriting a JSON file on each change is
O(size of the file), and a drag of a separator would write it again for every
frame. Writes also commit as one transaction, so a crash never leaves half a
layout. A drag writes once, when it ends.

It is plain SQLite in WAL mode, opened by one connection owned by the store
adapter. It holds no secret, so it has no cipher. [ADR 0008](0008-history.md)
keeps history in an encrypted database for a different reason: history text
holds secrets.

`hosts.json`, `projects.json` and `settings.json` are small, read whole and
written whole, so they keep the pattern of [ADR 0005](0005-saved-hosts.md):
versioned, unknown structural fields rejected, atomic writes, and a check
before each write that the file still holds what was last read. Sync and its
review reuse that pattern for both new documents.

`settings.json` stores values by setting id. A setting id this build does not
know is not a structural error: it is kept as read and written back on every
rewrite, so an older device never erases a value that a newer one saved.

### Versions and files that cannot be read

- `state.db` carries its schema version in `user_version`. A migration runs
  forward only, in one transaction. A migration that fails rolls back and leaves
  the file as it was. The cause decides what happens next:
  - A failure that leaves a healthy file (disk full, a locked file, a permission
    error) is a retryable error. `PRAGMA integrity_check` returns `ok` and the
    data is still readable, so the file stays in place, the UI shows the error
    and the next start retries. Nothing is quarantined.
  - Only a confirmed corruption (the file is not a database, or
    `integrity_check` reports a problem) leads to quarantine.
- A `state.db` with a newer version than the build is refused in place. The
  file is not renamed, not opened for writing and not replaced, and the UI shows
  an error that names the version that wrote it. After a downgrade the
  workspace is therefore still there when the newer build returns. No
  workspace state is read or saved until the user installs a build that reads
  that version or chooses to start empty, which quarantines the file as below.
- A `state.db` that is not a database or fails its integrity check is
  quarantined. The files that exist among `state.db`, `state.db-wal` and
  `state.db-shm` are renamed together to `state.db.broken-<time>` and its
  `-wal` and `-shm` names. SQLite normally removes the WAL and the shm file
  after a clean close, so a corrupt standalone database has one file to move.
  The WAL goes with the database whenever it exists, because it can hold
  committed transactions that are not in the main file. Moving only the main
  file would let a fresh database discard that WAL.
- A quarantine is a sequence of renames followed by a notice, so the store keeps
  a record (a `state.db.quarantine` file) through four phases and removes it
  only at the end:
  1. **Renaming.** The record names the target time and the files to move.
  2. **Creating.** All renames are done. The record now also holds the full
     paths of the preserved files, and the store creates the fresh database.
  3. **Notice pending.** The fresh database is ready and committed. The record
     stays, and the next window shows the notice with the preserved paths.
  4. **Done.** The user dismisses the notice. The store removes the record.
  A restart in any phase resumes from the record: phase 1 finishes the
  remaining renames, phase 2 creates the fresh database if it is not there yet
  (and never reuses a half-written one), and phase 3 shows the notice again.
  The store never creates a fresh `state.db` while the record is in phase 1, and
  a start after phase 2 never opens an empty workspace without the notice
  pending. If a rename fails, the store stays closed and reports the error.
  Acceptance includes a restart immediately after the final rename, one after
  the fresh database is created, and one before the notice is dismissed. Nothing
  is deleted.
- The notice says the workspace could not be read, that a fresh one was
  created, and where the preserved files are (the folder and the
  `state.db.broken-<time>` names). It is shown at each window until the user
  dismisses it, and not again after.
- A JSON document that does not parse, or has a newer version, is reported and
  never overwritten ([ADR 0005](0005-saved-hosts.md)).

### Restoring

- A tab whose host or folder is gone stays in place with an error. It does not
  move to the home folder and it does not open a local shell. This replaces the
  rule of ADR 0013 that a deleted host opens a local shell.
- A tab stores the host's id and the project, never an endpoint, a jump host or a
  proxy command. A connection is always read from `hosts.json` when the tab
  opens. A command read back from storage would otherwise run whatever was
  written there.
- Restoring attaches sessions that still exist first and never starts another
  agent (spec 7.5).
- What is read back is checked field by field and bounded: at most 50 named
  workspaces, 2 000 tabs in all, 64 KiB per pane tree, 64 panes in a window and
  16 in a tab. A pane tree also nests at most 16 splits deep, checked before it
  is normalized, so a long chain of splits cannot cost more than the bytes it
  takes. Projects are bounded too: 2 000 in all, 512 per host and a path up to
  4 KiB. A layout is repaired as it loads so every layout keeps the invariants of
  [ADR 0003](0003-workspace-layout.md): a split of one child becomes the child, a
  child split in its parent's direction is folded in, and sizes that do not fit
  are shared equally.

### Tab marks replace status dots

The colour dots of ADR 0013 are replaced. A tab that is off screen shows a mark
with its own shape and name for new output, an error, or a request for input,
so colour is never the only signal (spec 24). Project rows show none. Noting a
mark stays O(1) per output chunk and notifies only when the level rises. Agent
status comes from [ADR 0037](0037-agent-status-from-events.md), not from these
marks.

## Consequences

- The first start of the new build reads the old `tauminus.workspaces` key once
  and imports it into `state.db` in one transaction. The same transaction writes
  an import marker: the id of the import, the time, and a digest of the exact
  payload that was read. The key is deleted only after that transaction commits
  and the rows read back. A workspace that fails
  validation is skipped and reported. If valid legacy data does not fit a bound
  (the old format allows 50 workspaces of 41 one-pane tabs, 2 050 tabs, over the
  cap of 2 000), nothing is imported, the key stays, and the UI reports the
  error and what to remove. Data is never dropped silently.
- The import is safe to repeat. If the app stops after the commit and before the
  key is deleted, the next start finds the marker and compares the key's current
  value with the digest. A value that matches is the payload that was imported,
  so the start deletes the key and adds no rows. A value that differs was written
  later (for example after a downgrade and a save in the old build). It is never
  deleted without being read: the key stays, the start skips the import, and the
  UI reports that the old workspace data changed after the import, with the
  option to import it again as a separate set. Nothing is overwritten. A start
  with the key and no marker imports. A start with the marker and no key does
  nothing.
- The theme, key bindings, sidebar width, update notes and the vault idle
  timeout (`tauminus.vault.idleMinutes`) move the same way, each with its own
  marker, digest and the same rule for a changed value. A user who set the
  idle timeout to one minute keeps one minute, not the default fifteen.
- The webview has nothing to lose: clearing its storage changes nothing.
- A device restores its own layout and nothing else. Two devices of one user can
  never overwrite each other's layout.
- A session record lives as long as a tab or an Agents row refers to it. A lost
  connection or a session that is gone never removes the record by itself (spec
  10). Closing a tab with **Detach** keeps the record while an Agents row still
  refers to it, and the row stays. Closing a tab that no row refers to removes
  its record, and so does deleting the host.
- The backend needs a port for each store in `tauminus-app` and a SQLite adapter
  in `tauminus-store`; the domain gains no SQLite type.

## Amendment: install runs

Amended 2026-12-01 for [ADR 0043](0043-host-installs.md).

`state.db` also holds the table `install_runs`, one row per install or update
the user confirmed on a host: `id`, `host_id`, `runtime`, `account` (the
effective user the commands ran as), `argv` (the ordered list as shown in the
dialog), `argv_digest`, `started_at`, `ended_at` and `outcome` (`succeeded`,
`failed` or `interrupted`). The row is written before the first command. A row
with no `ended_at` at the next start becomes `interrupted`. The table holds no
log text. It never syncs. Deleting the host removes its rows.

## Amendment: editor save cleanup records

2026-12-01, for the M7 editor ([ADR 0041](0041-editor.md), amended in the
same change). The list of what `state.db` holds gains one row type.

- A cleanup record names a staged file that a save may leave on a host:
  host id, target path, staged path and creation time. The editor writes it
  before it creates the staged file (`.<name>.tauminus-save-<random>`) and
  deletes it once the staged file is renamed onto the target or removed.
- The next save of the same target removes the staged paths recorded for it,
  after `lstat` shows a regular file with that name, and never the path of a
  save in flight. The record survives a restart.
- At most 8 records exist per target. Past that no record is written, and the
  Not saved message names the leftover.
- A record holds paths and times and no file contents or secret, so the file
  needs no cipher. It is device state: it never syncs, and deleting a host
  deletes its records without touching the host.

## Amendment: guard helper records

Amended 2026-12-02 for [ADR 0045](0045-guard-helper.md).

- An `install_runs` row of the guard helper has `runtime` `guard-helper`. Its
  run uploads over SFTP and has no shell argv, so `argv` holds the step list
  the dialog shows: `mkdir <folder>`, `put <partial> <size> sha256:<digest>`,
  `rename <partial> <path>` and `<path> version`. `argv_digest` is the
  SHA-256 of that list, as for any other row. The file's digest is in the
  `put` step, so the row names the exact binary.
- A session record of an agent launched on a guarded host holds the agent's
  probe state: `pending` with the launch time, `seen` or `missing`. A restart
  reads it, so a hook seen before the restart is not reported missing. The
  probe is a health signal and never marks an agent guarded.
- Per host, `state.db` keeps the highest spool sequence number recorded for
  each of the 4 most recent spool epochs. A record at or below it is a
  duplicate. Deleting the host removes these marks.
