# ADR 0041: The light editor is CodeMirror 6

- Status: accepted
- Date: 2026-11-30

## Context

[Spec 11](../spec.md#11-files-and-the-light-editor) asks for a light editor
over local and remote files: syntax highlighting, line numbers, find and
replace, undo and redo, save and save as, encodings, line endings, read-only
files and unsaved changes. The Haven mockup also shows per-language colours,
auto-indent on Enter, auto save and a status bar. The owner's bar is an editor
that never stutters the way a JVM IDE can.

The workload: source files of a few hundred lines most of the time, logs and
generated files up to tens of thousands of lines, read over SFTP from hosts
with 20 to 200 ms round trips. The editor runs in the Tauri webview (ADR
0001), next to xterm.js panes that must keep 60 fps while it is open.

The mockup draws a highlighted `<pre>` under a transparent `<textarea>`. That
re-renders every line on each key, has no real undo stack per document, and
cannot do find and replace or bracket matching without rebuilding an editor.
It is fine for a mockup and wrong for the app.

Options weighed:

| | CodeMirror 6 | Monaco | Overlay textarea (mockup) |
|---|---|---|---|
| Core size, min + gzip | 104 KB (state, view, commands, language, search) | 2 to 4 MB, plus web workers | about 5 KB |
| Large files | renders only the viewport; incremental Lezer parse | renders the viewport; parse in workers | renders every line |
| Languages | lazy packages, 1 to 74 KB each | bundled | hand-written regex rules |
| Fits the app | plain DOM, CSS variables theme it | owns its own theme and fonts | yes |
| License | MIT | MIT | ours |

Measured 2026-11-30 with esbuild `--minify` and `gzip -9` on
`@codemirror/view` 6.44.2, `state` 6.7.6, `commands` 6.11.2, `language`
6.13.1, `search` 6.7.3. Language packages measured with the core external:
JSON 1.3 KB, YAML 5.5 KB, Python 22 KB, Rust 29 KB, JavaScript and
TypeScript 36 KB, Markdown 74 KB (it pulls HTML and CSS). `@codemirror/merge`
is 11 KB.

## Decision

### CodeMirror 6, loaded on first open

The editor is CodeMirror 6 in `apps/desktop/src/features/editor`. Its chunk
loads the first time a file opens, so a session that never opens a file pays
nothing. Language packages load per file type the first time that type opens:
TypeScript and JavaScript, Python, Rust, Go, shell, JSON, YAML, TOML,
Markdown, CSS, HTML, SQL, and a plain mode for the rest. A file type without a
package opens as plain text with line numbers.

The theme maps Lezer highlight tags to the app's CSS tokens (`--syn-*`), so
light and dark follow the app theme with no second palette. Keywords, types,
functions, strings, numbers, comments, constants, properties and decorators
each have a token; a language uses the ones its grammar has, which is why
Python, TypeScript and YAML look different.

### What the editor does

- Enter keeps the line's indent and adds a level after an opener, from the
  language's indent rules. Tab and Shift+Tab indent and outdent; Tab in a
  field with no selection inserts the indent unit. Esc then Tab moves focus
  out, so the editor is not a keyboard trap.
- Find and replace (`@codemirror/search`), bracket matching, folding, multiple
  cursors, undo and redo per document, kept across view changes while the
  document is open.
- A status bar shows the language, line and column, the indent unit, the
  encoding and the line endings. Encodings other than UTF-8 are decoded and
  encoded by the backend (`encoding_rs`); the editor only sees UTF-16 text.
- The diff view uses `@codemirror/merge` for unified and side by side.

### Saving

- Auto save writes 900 ms after the last change, on by default, with a setting
  to turn it off.
- On a guarded or production host, or after a save failed, the editor shows
  **Manual save**. A read-only file can only be saved to a new writable path.
  The backend checks the current host policy and write permission before
  starting an automatic save and again before replacing the destination. If
  it cannot verify eligibility, it keeps the changes unsaved.
- The state is one of Saved (with the time), Saving, Unsaved, or Not saved
  with the error. Saved shows only once the host confirms the write (spec 11).
- A failed save keeps the edited text and offers Retry and Save as. An
  external change since opening or since the last confirmed save stops the
  save and offers Reload, Compare or Overwrite. Compare the current file
  against the last confirmed contents when the backend lacks a reliable
  revision. SFTP `stat` can detect some changes, but equal size and mtime
  can describe different contents. On plain SFTP the content check happens
  just before replacement, so a concurrent write after that check can still
  be missed.
- Stage the new contents before replacing the destination. If the transport
  cannot replace an existing file without removing it first, keep the original
  and the unsaved edit and offer **Save as** to a new path.

### Size limits

- Files up to 10 MB open for editing.
- Files over 10 MB and up to 100 MB open read-only, streamed, with search.
- Larger files, and files detected as binary, show their metadata with
  **Download** and **Open in terminal** (`less` on the host).

### Text never touches React state

The document lives in CodeMirror's `EditorState`, outside React. React holds
the file's identity, dirty flag and save state, not its text, so a key in a
large file never renders a component tree. This is the same rule that keeps
terminal bytes out of React state.

## Consequences

- One editor for files and diffs. The mockup's regex highlighter is not
  carried over.
- 104 KB gzip on first open, plus 1 to 74 KB per language. The JavaScript
  package is the one most sessions load.
- No language server: no go-to-definition, no rename, no type errors. That
  belongs to the agent or the user's IDE, and keeps the editor light.
- Exit criteria, added to the roadmap: opening a 50 000 line file takes under
  200 ms after its bytes arrive, a key in it renders in under 16 ms, and an
  xterm.js pane next to the open editor keeps 60 fps while text is typed in the
  editor (benchmark).
- Hosts with high latency see the save state stay on Saving until the host
  confirms. Auto save does not queue a second write while one is in flight; it
  writes the latest text once the first returns.

## Amendment: file access rules (M7)

2026-12-01, for milestone M7. M7 builds the file tree, the editor's save path and Git status on one use
case, `ProjectFiles`, with two implementations behind one port: the local file
system for This computer and SFTP for a saved host ([ADR
0010](0010-connections-and-forwarding.md), amended in the same change). The text
above stays as decided. This section fixes what it left open: the inputs of
the conflict check, the failure of every step of a save, and the limits. The
plan's table for the file tree, Git status and Editor save
([epic](../plan/epic.md#38-other-mechanisms), section 3.8) is the source of
the numbers. The requirements served are `11-R4` (no Delete), `11-R16`
(conflict check) and `12-R2` (Git refresh), listed in
[requirements](../plan/requirements.md).

### Units and where the checks run

- A number that plan section 3.8 does not set is a decision of this ADR: the
  1 MiB range, the 8 held ranges, the 1 000 search matches, the 8 KiB binary
  window, the 223 byte name budget and the cleanup record below.
- 10 MB is 10 485 760 bytes and 100 MB is 104 857 600 bytes. The spec does
  not say which megabyte; the binary one matches the KiB and MiB used by every
  other limit in these ADRs.
- The backend decides everything below: size class, binary, encoding, policy,
  conflict, replace. The webview sends a path, a text and a version number, and
  gets back a state. It never decides that a save may proceed (plan rule X8).
- Local operations are anchored to the opened project directory. Unix walks
  directory descriptors without following unchecked links. Windows pins
  directories and verifies opened handles against the canonical project root.
  Paths that leave the root through `..` or a link are refused.
- SFTP v3 checks `realpath` per operation and verifies opened regular files
  with `fstat`. The protocol provides neither a directory-relative open nor
  a handle-relative `realpath`, so it cannot bind the path check to the open or
  mutation. This accepts swaps made by the same account on the SSH host,
  which already has access as that user.

### File tree

- A folder is listed one call per opened folder and cached per project until
  **Refresh**. A folder is never listed again because a sibling opened.
- The backend sorts folders first, then files, each by name without case, and
  returns at most 100 000 entries and 32 MiB of names, the bounds of ADR 0010.
  Past either bound the call fails with the existing too-many error and the
  folder shows it, with Retry. The sort is O(n log n) for n up to 100 000.
- The view shows the first 5 000 rows of a folder and the count of the rest.
  Rows are virtualised above 500, so the DOM holds the visible rows only. A name
  filter searches the 5 000 shown rows; it does not list the rest.
- `EntryKind` gains a no-access value next to file, folder, link and other. A
  link is shown as a link and opens as its target (`stat` follows links). A
  folder that returns a permission error shows the host's message and Retry and
  does not expand.
- A host that is not connected shows that listing needs a connection and offers
  Reconnect. The tree keeps the last listing on screen, marked as not current,
  and does not clear it.
- The tree has no Delete. `ProjectFiles` has no remove operation, so no menu,
  key or drag can reach one. Create, rename, move and copy exist. A rename or
  move never replaces a file unless the user answers Replace to the conflict
  question. A file never replaces a folder, and a folder never merges into
  one. Replace does not use the editor's save path, which encodes a text
  snapshot and stops at 10 MB. It acts on the source file. A move renames it
  onto the target. A copy stages the source bytes and renames the staged file.
  - Move on one host renames the source onto the target without reading it:
    `posix-rename@openssh.com` on SFTP, `rename` on the local file system. No
    staged copy exists and no size limit applies. The file put in place is the
    source.
  - Copy streams the source in 256 KiB chunks into a staged file
    `.<name>.tauminus-save-<random>` in the target's folder, created with
    `EXCL` and mode 0600, then renames it onto the target the same way. The
    file put in place is the staged file. Binary files and files over 10 MB
    copy this way. The target's mode is kept, and a new file takes the
    source's, both without setuid, setgid or sticky bits. A local move across
    file systems returns `CrossDevice` before publication because the move
    requires atomic source removal and destination replacement.
  - The operation fails with `CannotReplace` and leaves the source and the
    target untouched when, on SFTP, the server does not offer
    `posix-rename@openssh.com`, or when the file being put in place has an
    owner or group that differs from the target's. For a move that file is the
    source, so its ids are compared. For a copy it is the staged file. The
    local file system has no extension to lack, so only the id check and the
    hard link rule below apply to it. A failed copy removes its staged file, as
    the save path does.
  - The tree shows the reason and offers **Keep both**, which writes
    `name (1).ext`. The editor's save offers **Save as** for the same error,
    because a save has no second file to keep.
- The Files view of v0.3 to v0.5 still has `RemoveFile` and `RemoveDir` in
  `sftp_change`. That view is outside the project tree and its replacement is
  planned in M8 (`M8-03`). This ADR does not touch it.

### Reading a file

- `stat` runs first. Only a regular file is opened, after links are resolved.
  A pipe, socket or device is shown as information and never opened, because a
  read of a pipe waits for a writer.
- Up to 10 MB: one read of the whole file, then a check that the bytes read
  equal the size from `stat`. A file that grew past 10 MB between the two is
  treated as the larger class.
- Over 10 MB and up to 100 MB: opens read-only, read by ranges of 1 MiB on
  demand. The view holds at most 8 ranges. Search is a scan of ranges by the
  backend that returns at most 1 000 matches (these three numbers are decisions
  of this ADR), can be cancelled, and moves the
  whole file over the link once per scan: O(size) bytes.
- Over 100 MB: information only, with **Download** (into the transfer queue)
  and **Open in terminal**.
- Binary: a NUL byte in the first 8 KiB, or anywhere in a file read whole, makes
  a file binary. A file that starts with a UTF-16 byte order mark is not
  binary. UTF-16 without a mark is shown as binary.
- A file whose name or first line marks a private key shows metadata only.
  Its contents never leave the backend.
- A read of a file the user cannot read fails with the host's message. It is
  not shown as empty.

Project file reads use the same application IPC boundary as terminal output.
`Channel<OutputChunk>` sends file bytes as `InvokeResponseBody::Raw` and
the frontend receives them as `ArrayBuffer` chunks. The `fs_write` command
accepts file bytes as `InvokeBody::Raw`. Tauri 2 handles the internal webview
framing, including direct delivery for chunks smaller than 1 KiB.

### Encodings and line endings

- Detection order: byte order mark (UTF-8, UTF-16 LE, UTF-16 BE), then strict
  UTF-8, then Windows-1252. Windows-1252 as `encoding_rs` implements it maps
  all 256 byte values to a character and back (checked on 0.8.42), so the
  fallback reads and writes any bytes without loss.
- Decoding is strict. A multi-byte legacy encoding the user picks that meets an
  invalid sequence is refused for that file instead of inserting U+FFFD.
- `decode_file` in `tauminus-charset` is lossy and stays out of the editor.
  Its `Transcoder::encode` replaces what a charset cannot hold with `_`, which
  is right for typed input and wrong for a file.
- Encoding uses `encoding_rs` without replacement, with two exceptions found
  in its behaviour (0.8.42): its encoder writes HTML numeric references for an
  unmappable character, and its encoder for UTF-16 produces UTF-8. The save
  path therefore calls the encoder in its no-replacement form, treats any
  unmappable character as an error naming the first one, and writes UTF-16
  with `str::encode_utf16`.
- A file that opened with a byte order mark is saved with it.
- Line endings: the editor holds LF. The detected ending (LF, CRLF or CR, by
  majority; a tie is LF) is restored on save, and a final newline is neither
  added nor removed. A file with more than one ending shows Mixed in the status
  bar and is saved with the majority ending, which rewrites the other lines.
  The first save of a mixed file says so before it writes.
- Choosing another encoding in the status bar converts the text on the next
  save. Reopening with another encoding asks first when there are unsaved
  edits.

### Saving: the sequence and where it can stop

A save runs on a snapshot of the text and its version number. One write per
file (host and resolved path) is in flight. Auto save and manual save that
arrive during a write coalesce into one more write of the latest text.

| Step | Action | If it fails or the host answers wrong |
|---|---|---|
| 1 | Encode the snapshot. Refuse over 10 MB. | Not saved with the reason. Nothing on the host. |
| 2 | Eligibility, first check: policy read from the backend for this host. `lstat` of the target: if it is missing, go to Recreate below and skip the rest of this step. Otherwise write permission by opening the target for write without truncation, then closing it. | Not saved. An auto save also stops. If the policy cannot be read or times out, the answer is deny. |
| 3 | Conflict check against the baseline (next section). It records the identity it observed: size, modification time, mode and hash. | Conflict, edits kept, Reload, Compare or Overwrite. A target that vanished since step 2 goes to Recreate. |
| 4 | Create `.<name>.tauminus-save-<random>` in the target's folder with `EXCL`, mode 0600. Write in chunks. Ask the server to flush (`fsync@openssh.com`) when it offers it. Keep the stage handle open for publication or cleanup. | Remove the staged file, report Not saved. If the connection is gone the removal cannot run: see disconnect below. |
| 5 | Eligibility, second check: same policy version as step 2. Then the content recheck: `stat` of the target, a read of it and its SHA-256, then `stat` again. Size, modification time and hash must equal the baseline in force (see Conflicts: the last confirmed one, or the one the user approved with Overwrite). Mode is not compared. | Remove the staged file. Conflict if the target differs or changed during the read, Recreate if it is gone. Not saved on a policy change. |
| 6 | Recheck that the existing destination is an editable regular file. Verify its kind and applicable ownership, hard-link and access restrictions, then replace using `renameat` on POSIX, `FileRenameInformationEx` with `FILE_RENAME_POSIX_SEMANTICS` on Windows, or `posix-rename@openssh.com` on SFTP. An auto save asks the eligibility gate for its last word right before the rename is sent, after every awaited check of the stage (the close reply included) and with nothing awaited between: the policy revision of steps 2 and 5 must still be the host's current one, read without waiting. | Remove the staged file if the editability check fails or the policy changed, and report the reason. The replacement can also fail with `CannotReplace` (below), `NotFound` if the destination is already gone when first checked, or the host's error. |
| 7 | `stat` the target, record the new baseline (size, time and mode from that `stat`, hash from the bytes written), show Saved with the time. | The write is done. A failed `stat` keeps the old baseline, so the next save reports a conflict instead of overwriting blindly. |

Step 5 is the last baseline comparison before the rename. With the staged
file complete, step 6 rechecks editability and verifies destination metadata
before committing it.
Saved shows only after step 6 returns success. A reply lost in step 6 is
covered under disconnect.

The staged file sits in the target's folder, so the rename stays on one file
system and is atomic on POSIX. The name carries a leading dot and 16 hex
digits, 32 bytes with the marker. The target's name is cut to 223 bytes, on a
UTF-8 character boundary, before they are added, so the whole staged name fits
255 bytes and 255 UTF-16 units on Windows. A shorter name is not cut. Recreate
and the tree's copy use the same rule. ADR 0010
refuses server names ending in `.tauminus-part`. A name with
`.tauminus-save-` is an ordinary hidden file in the tree.

`CannotReplace` is a distinct error with a reason. It is returned when:

- on SFTP, the server does not offer `posix-rename@openssh.com` (SFTP 3
  rename refuses an existing target, and the removal-then-rename fallback that `rename_over`
  uses for uploads is not used here, because it leaves a window with no file);
- the file being put in place has an owner or group that differs from the
  target's, since a rename would change who owns the path. In a save that file
  is the staged file. In the tree's move it is the source (see the tree
  section);
- on This computer, the target has more than one hard link, since a rename
  would detach the others;
- on macOS (local or SFTP), a parent ACL can be inherited by the stage or the
  stage has an extended ACL. Local replacement also requires preserving the target's ACL;
- on Linux SFTP, publication adds group or other permissions in a directory
  with a default ACL, or the stage already inherited an ACL;
- on SFTP, the host or the open stage's privacy cannot be verified before
  sending file contents. All stages require an empty regular file with mode
  0600 on the open handle. macOS stages and Linux stages with group or other
  permissions at publication also require a remote Python 3 ACL probe, using a random nonce on the open
  stage to match the file inspected by the probe. The nonce is removed before
  sending file contents. SFTP reads require neither Python nor SSH exec;
- the pre-commit check detects a change in the destination's kind or access
  restrictions, or Windows cannot perform the extended rename with the
  verified destination handle open.

The original and the unsaved edits both survive, the staged file is removed,
and **Save as** is offered. Remote hard links, ACLs and extended attributes
cannot be read over SFTP 3, so a replace drops them. That limit is stated in
the file's info row.

Project file operations over SFTP v3 to Windows SSH hosts are refused
(`Unsupported`). Tauminus detects Win32 OpenSSH by its SSH identification or
a Windows drive path from SFTP. Win32 OpenSSH returns a lexical `REALPATH`
(`_wfullpath`) and reports directory junctions (`IO_REPARSE_TAG_MOUNT_POINT`) as ordinary
directories in `LSTAT`. The client therefore cannot verify that a junction
stays inside the project. Win32 OpenSSH also ignores the requested `0600`
stage permissions. The staged file inherits its parent folder's Windows DACL,
and SFTP v3 cannot read or set that DACL to keep the stage private or preserve
the destination's access restrictions on replacement.

Save as writes a staged file and then renames it without replacing. Save as,
Recreate, and Move without replacing use a single `SSH_FXP_RENAME` on SFTP 3,
which defines no `RENAME_NOREPLACE` extension. OpenSSH uses link and unlink
for regular files on file systems that support hard links, so creating the
destination is atomic there. For other entries or file systems without hard
links, OpenSSH checks for the destination and then renames. Another writer can
create a destination between those server-side steps. [SFTP 3 specification](https://www.ietf.org/archive/id/draft-ietf-secsh-filexfer-02.txt), [OpenSSH rename implementation](https://github.com/openssh/openssh-portable/blob/master/sftp-server.c)

Locally the rename is a hard link followed by removal
of the staged name, with the fallback downloads use on file systems without
hard links. An existing name fails with a message and the dialog stays open. A
read-only target can only be saved this way (11-R13).

A save that fails stops auto save for that file until a manual save succeeds
(11-R13). Retry runs the whole table again, including both checks, except
that after a lost rename reply the pending-hash check described under
Disconnect runs before step 3.

### Recreate: the target is missing

A target that was deleted or moved since the open or the last save is not a
conflict with an edit, and Overwrite does not apply to it. The backend
detects it at step 2, at step 3 and at step 5, and stops there with the state
Not saved and a banner: "The file is gone from <host>. Recreate it, or Save as
a new path." The buttons are **Recreate** and **Save as**. Reload is absent,
since there is nothing to load. Auto save stops and never recreates a file by
itself. **Recreate** is a
separate action that runs the table again with these differences:

- Step 2 needs no write probe. The write check is the creation of the staged
  file in step 4, which also proves the folder is writable.
- Step 3 and the content recheck do not apply. Step 5 checks the policy and
  that `lstat` of the path still finds nothing.
- Staged file: the same `.<name>.tauminus-save-<random>`, created with `EXCL`
  and mode 0600, written and flushed as in step 4.
- Mode of the new file: the mode in the baseline (taken from the `stat` at the
  open or at step 7 of the last save), without setuid, setgid or sticky bits,
  set on the handle. A baseline with no mode gets 0644 minus the local umask on This computer, and 0600 on a
  host, which is the narrowest. The owner is the login user. The old owner,
  group, ACLs and attributes are not restored.
- Publish: the same non-replacing rename Save as uses. If publication reports
  `Exists`, the staged file is removed and the save goes back to step 3, which
  finds the recreated target and shows the conflict dialog with Reload,
  Compare and Overwrite. SFTP publication has the server-side race described
  under Save as.
- The parent folder is missing: the save fails at step 4 with the host's
  message. The state is Not saved, the banner offers **Save as**, and no
  folder is created. The editor never creates folders.
- A success sets a new baseline from the `stat` and the bytes written, as in
  step 7.

### Conflicts

Baseline: the `stat` size, modification time and mode, and the SHA-256 of the
bytes, as of the last confirmed save, or of the open if there is no save yet.
After a save the size, time and mode come from the `stat` in step 7 and the
hash from the bytes written. The check compares size, time and hash. The mode
is kept for Recreate and for the new file's mode, and a changed mode alone is
no conflict. SHA-256 is already a dependency of `tauminus-app`.

The check at step 3:

1. The target is gone: not a conflict. Recreate (above).
2. Size or modification time differs from the baseline: conflict. No hash is
   read.
3. Both equal: read the file (at most 10 MB) and compare its hash. A different
   hash is a conflict. This catches an edit that kept the size and ran inside
   the same second. SFTP version 3 reports whole seconds, so this case is
   reachable on a host.

When a conflict is raised, the backend reads the file once to record the
observed size, time and hash, whatever raised it. That is what the dialog's
Compare shows and what Overwrite approves.

Cost: one `stat`, plus a read of the whole file when size and time match, and
the recheck read of step 5. That is O(size) per save with two reads, size at
most 10 MB, and the one-write-in-flight rule keeps these reads from stacking. A user on a slow link who edits a large
file can turn auto save off.

The options:

- **Reload** replaces the document with the file as one undoable transaction,
  so Ctrl+Z brings the edits back. It sets a new baseline.
- **Compare** opens `@codemirror/merge` with the file on the left and the
  buffer on the right. It changes nothing on the host.
- **Overwrite** approves the identity the dialog recorded (size, time and
  hash). It skips step 3 once and runs the rest, and step 5 rechecks against
  that approved identity. The old baseline no longer applies. If the file changed
  again after the dialog, step 5 raises a new conflict and the user chooses
  again. Success sets a new baseline.

A conflict can go undetected between the final baseline comparison in step 5
and the rename in step 6. The final editability check can refuse newly
ineligible content. A concurrent edit that leaves the file eligible can still
be replaced. SFTP version 3 has no conditional rename, no compare-and-swap
and no portable lock, so the checks and the rename cannot be made one step
over SFTP.

If the rename lands over a newer edit, the user sees Saved. The other
writer's change is gone from the file, and no copy of the replaced file is
kept, because keeping one by renaming it away first would leave a moment with
no file. This residual risk is accepted.

The same check-to-rename window applies to a change in permissions or DACL,
a type swap, or removal. Unix and SFTP compare the current destination kind
and regular-file mode with the values used for staging. Windows reads the
current DACL at publication, applies it to the staged file, and verifies the
destination's identity and DACL again while holding the original handle.
Changes observed in those pre-commit checks return `CannotReplace` or
`NotFound`. In particular, a change during staging that disagrees with the
saved kind or mode is refused before publication. On Linux, Tauminus removes
any inherited access ACL from the private stage. For replacements it copies
the verified destination's access ACL and rechecks the destination ACL,
identity, and mode before renaming.

POSIX `renameat`, Windows `FileRenameInformationEx` with
`FILE_RENAME_POSIX_SEMANTICS`, and SFTP v3 `posix-rename@openssh.com` commit
against a destination name. They cannot make the rename conditional on the
checked destination handle or permissions. On Windows, denying delete sharing
on the held handle would also block the replacement. A concurrent change inside
the final syscall or SFTP round-trip window by any actor with permission to
modify the destination or its containing directory (including another account
in a shared writable directory on a local or remote host) remains an accepted
residual risk.

After checking the destination, SFTP applies its ordinary permission bits to
the open stage with `FSETSTAT` and verifies them. Publication requires an
acknowledged `CLOSE` before rename, since the server can report deferred write
errors on close. Cleanup restores private permissions through the handle while
it is open, or through the verified stage pathname after close. SFTP v3
provides no inode or stable file ID and no handle-bound rename or remove. `SftpStage` compares the staged file's size, mode, uid, gid and mtime
before sending `posix-rename@openssh.com`, a no-replace rename, or `remove`.
A substitution with identical metadata by an actor with write access to the
containing directory remains an accepted protocol limitation alongside the
SFTP v3 path-binding limitation described above.

### Disconnect and restart

- Before step 4: nothing exists on the host. Not saved, text kept.
- During step 4: a partial staged file may remain, since the removal needs the
  connection. The target is untouched. The backend keeps the staged path in
  memory and, before step 4 creates it, in the device state database ([ADR
  0042](0042-device-state.md)) as a cleanup record: host, target path, staged path, time. The record
  is deleted once the staged file is renamed or removed. The next save of that
  target removes the staged paths recorded for it, after `lstat` shows a
  regular file with that name, and never the path of a save in flight. This
  survives a restart. At most 8 records exist per target. Past that, the Not
  saved message names the leftover and no record is kept.
- No sweep runs when a folder opens, and none matches names by pattern. Opening
  a folder is viewing, which changes nothing on the host (plan rule S2), and a
  pattern could remove a file another tool named alike. A leftover that has no
  record is a hidden file named `.<name>.tauminus-save-<16 hex>`, shown by the
  tree's hidden-files toggle and removed from a terminal like any file.
- Step 6 sent, no reply: the target may or may not hold the new bytes. The
  state is Not saved with "the host did not confirm". The backend keeps the
  hash of that snapshot. On Retry, that check comes before step 3: the
  backend reads the target, and if its hash equals the pending one the save is
  recorded as done, with a new baseline, and step 3 never runs. A conflict is
  therefore never raised against our own successful rename. Otherwise the
  table runs from step 1.
- During a Recreate, a lost reply at the publish step leaves the path
  possibly created. Retry runs Recreate or the conflict flow by what it
  finds, with the hash rule of the previous item.
- After the reply: Saved. An immediate disconnect changes nothing.
- A broken connection is never repaired by replaying the write. Auto save
  stops, and Retry is the user's act. Transfers resume by themselves because a
  partial copy and a record exist (ADR 0010). A save has neither, and a command
  that may have changed the host is never sent again by itself (plan rule S5).
- The text lives in the webview and the backend's memory. A crash or a forced
  quit loses what was typed since the last confirmed save. Closing the editor
  or the app asks first when text is unsaved. Auto save keeps that window to
  900 ms where it is allowed, and to the user's own pace where it is not.
- A host policy that turns to guarded between steps 2 and 5 aborts at step 5.
  One that turns after step 5 read the policy, while the target is read again
  or the stage checks the destination, aborts at the last word of step 6, right
  before the rename, and the staged file is removed. A pending auto save then
  stays unsaved (M7 exit criterion 2). A policy that changes once the rename
  is sent changes nothing already written.

### Prod guard

The command guard (ADR 0006) reads what is typed in a pane. A save is not a
typed line and does not go through it. The same host policy decides instead,
read by the backend:

- Guarded and production hosts: auto save is off and the button reads Manual
  save. A manual save runs the whole table. Spec 11 requires manual save here and
  says nothing about a prompt. This ADR decides that none is added, and adding
  one needs a spec change. The status bar names the host.
- Policy unavailable, timed out or failing to parse: deny, as for every guard
  check.
- The tree's create, rename, move and copy are user actions that name the host,
  source and target before they run.
- An agent that writes a file goes through the host check of ADR 0038, not
  through this path.

### Git status

- The command is `git status --porcelain=v2 -z --branch` through `HostExec`
  (a local process for This computer, an exec channel for a host), with
  `GIT_OPTIONAL_LOCKS=0`, so a read does not take the index lock or rewrite
  `.git/index`. The domain parses the output. Paths follow `--`.
- Refresh runs on exactly these events: opening Changes, a confirmed editor
  save, a command ending in a project pane (OSC 133), the end of an agent
  turn, and **Refresh** by hand.
- Debounce is 500 ms, trailing, per project. Events inside the window merge
  into one run that starts 500 ms after the last of them. One status process
  runs per project at a time, and an event during a run schedules one more run
  after it, so a burst costs at most two runs. **Refresh** by hand skips the
  wait and still waits for a running one.
- No watcher runs on the host. No timer polls. A change made by a tool outside
  these events shows at the next event or at **Refresh**.
- Limits: 20 000 entries, 8 MiB of output, 15 s per call (epic). Past the
  entry or byte cap, the list shows the first entries and says the rest are
  cut. A timeout shows Not refreshed with the last result kept, marked as not
  current. A diff above 2 MiB for one file shows as too large with its
  counts. Viewing a diff runs no write command.
- An event for a host that is not connected is dropped and the letters in the
  tree are marked as not current. No connection is opened for it.
- Parsing and the refresh timer live in the domain and app layers. No Git
  library is added; the CLI is the one the user already runs.

### Reveal in the OS file manager

Reveal works on This computer only. The backend refuses the command for a
project on any other host, whatever the view shows. On a remote host the menu
item stays visible and disabled, with the reason "Reveal works on This
computer only" (plan decision D26). On This computer the backend checks the
path is inside the project root and exists, then starts the OS file manager
with an argument vector and no shell. Where the OS can select a file it does;
otherwise it opens the containing folder. A link is revealed at the link's own
location.

### Consequences of this amendment

- `RemoteEntry` gains owner and group (numeric ids from the SFTP attributes,
  names where the server's listing gives them; ids from the file system
  locally) and `EntryKind` gains no-access. The owner check of `CannotReplace`
  compares these ids, for the staged file of a save or copy and for the source
  of a move.
- `ProjectFiles` needs a replace operation that returns `CannotReplace`
  instead of falling back, a range read, `lstat`, and a write-open without
  truncation. `SftpPort` has `stat` and a rename that never replaces today;
  the rest is M7-02 (#174).
- Two implementations pass one contract test suite. Fakes cover the host
  and the policy for the unit and e2e tests.
- Edits are lost on a crash. A draft file would remove that and would put a
  second copy of file contents on disk. This ADR does not add one.
- A save on a slow host costs a read of the whole file when size and time
  match. Auto save on such a file is the user's choice to leave on.
- The staged file may leak on a disconnect. The cost is one hidden file of at
  most 10 MB per failed save, and the Not saved message names it.
