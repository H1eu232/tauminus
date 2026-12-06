# ADR 0005: Saved hosts, their file, and importing ssh_config

- Status: accepted, amended 2026-12-03 (host order in `hosts.json` v15)
- Date: 2026-10-21

## Context

Users expect a host list with groups, tags and shared settings.
Most of them already have an `~/.ssh/config`. The list must survive
crashes, a second window, and a damaged file, and nothing in it may let a
compromised view run commands.

## Decisions

### One JSON file, not a database

Hosts and groups live in one `hosts.json` in the app's config directory. A
list tops out at 10 000 hosts; a typical one of that size is 2.5 MB and
saves in 44 ms, at the rate a person edits. SQLite would add a native
dependency and migrations for data that is read whole and written whole.
The file is versioned, rejects unknown fields, and a version newer than the
build is refused rather than misread.

### Atomic writes and refusing to overwrite

A save writes a temporary file with an unguessable name, created exclusively
(so a planted symlink is not followed), flushes it, renames it over the old
file, and flushes the directory. A file that does not parse is reported and
never overwritten. Before writing, the store checks that the file still
holds the version the caller read or wrote last; a change from another
window makes the save fail and the list reload, instead of the last writer
winning. The host list's caller keeps that version with its list, so a load
it could not take in moves neither.

Every writer of `hosts.json` takes an exclusive lock on `hosts.json.lock`
beside it and holds it from the version check through the temporary file,
its flush, the rename and the directory's flush. Without the lock, two
windows or two processes can both pass the check and both rename, each
believing its save landed. The rule holds for every file the store checks
before it writes (snippets, projects, highlight sets, settings, the sync
review list and the vault), each with its own `<file>.lock`. The lock is on
a separate file because a rename replaces the data file, and a lock on the
old file would not exclude a writer that opens the new one. The lock file
stays: removing it would let two writers lock two different files.

The lock is `File::try_lock`: `flock(LOCK_EX)` on Linux and macOS,
`LockFileEx` on Windows, held per open handle, so two stores in one
process exclude each other as two processes do. A save retries for up to
2 s, then fails with a time-out and writes nothing; a file system that
refuses locks fails the save at once. A save of 10 000 hosts takes 44 ms,
so the wait is only reached when a writer hangs. On NFS, Linux maps
`flock` to the server's byte-range locks, which exclude writers on other
clients while the lock service runs; a share that keeps locks local to
each client excludes only writers on the same machine.

### Nearest setting wins; the route is one setting

Settings inherit from the host up through its groups, nearest first, as a
specific `Host` block comes before `Host *`. Jump hosts and the route are
resolved together, from the nearest level that sets either: a host with its
own ProxyCommand must not pick up a group's jump hosts. Deleting a group
copies what its direct children inherited from it into them.

### `ssh -G` is the reference for imports

Each alias is resolved by running `ssh -G`, which applies the system config,
`Match` blocks, and every keyword, exactly as the user's `ssh` would. An
alias it rejects is reported with OpenSSH's message, never guessed. Without
an `ssh` binary, a built-in resolver ports `argv_split`, first-value-wins,
`IdentityFile` accumulation, conditional `Include` and the ProxyJump versus
ProxyCommand rule from `readconf.c`, and agrees with `ssh -G` on 33 configs
in the test corpus. It treats `Match` blocks other than `Match all` as not
matching.

`ssh -G` evaluates `Match exec` lines, as every `ssh` call does; the import
button says so. Each run gets its own process group and is killed with it
after 5 s; the whole import stops after 30 s.

### ProxyCommand stays out of the view's reach

A ProxyCommand is run by a shell. Only the importer, reading a file the
user wrote, may create one. `host_test` refuses one, saving a host may keep
an existing ProxyCommand unchanged but not add or alter it, and saved hosts
connect by id through `host_connect`, which reads the target from the store.

## Consequences

- A host list made on another machine with a newer Tauminus does not load
  until this one is updated.
- Editing a ProxyCommand means editing `~/.ssh/config` and importing again,
  until a native confirmation dialog exists.
- Two windows editing at once see one save refused and retried; neither
  loses the other's change.

## Amendment (2026-12-03): Host order in `hosts.json` v16

Saved host ordering adds an optional top-level `hostOrder` array of host ids
to `hosts.json` and advances the file format version from 15 (guard policy
revisions) to 16 (the planned `tmux` field drop in
[ADR 0044](0044-runtimes-and-herdr.md) therefore steps from 16 rather than 15).

- Files of version 15 or older load with an empty `hostOrder` and display in
  locale order; manually adding a new host when another saved host exists or
  reordering hosts records `hostOrder` so the order survives restarts.
- Because `hosts.json` rejects unknown fields, local saves write version 16
  so older builds refuse the upgraded file rather than misreading it.
- On the sync wire ([ADR 0030](0030-sync.md)), `hosts_version` stays at 12
  (or 14 with a forwarding-rule project) while no `order:hosts` record is
  live, and rises to 16 once a device writes host order (including after
  saving a second manually added host, which lands right after This computer).
