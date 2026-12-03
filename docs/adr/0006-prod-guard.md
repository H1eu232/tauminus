# ADR 0006: The prod guard reads the screen and over-approximates the shell

- Status: accepted, amended 2026-12-02 (high impact and the typed host name;
  a failed pane check asks, a failed agent check denies; the production line;
  the `guard-tamper` rule)
- Date: 2026-10-22

## Context

A user typing into a production host can run `rm -rf`, `DROP TABLE`, or
`kubectl delete` by mistake, or recall one from history with the wrong
host in front. The guard has to see the line the
shell is about to run, decide whether it is dangerous, and ask before Enter
reaches the server. It runs on every Enter, so it must answer in
milliseconds, and a miss costs far more than a false alarm.

## Decisions

### Read the line from the screen, not from keystrokes

Rebuilding the line from keystrokes breaks on history recall, tab
completion, `Ctrl+R`, and every editing key the shell binds. The screen
shows what the shell's line editor holds. When the user starts typing, the
terminal marks the cursor position with an xterm.js marker, which follows
scrolling and reflow. On Enter, the line runs from that mark to the end of
the cursor's wrapped line. The whole line, prompt included, is checked as
well, so a lost or shifted mark can only add findings, never hide one.

The screen lags the shell on a slow link. Enter therefore waits up to
0.5 s for the echo of the keys before it, and the printable keys typed since
the prompt are checked too. The rows with text right below the line are
checked as well, for a recalled multi-line command. Each source can only add
findings.

Input that arrives while a check or a question is pending waits behind it,
so keystrokes stay in order. A line the shell will continue (an open quote,
a trailing `|`, a here-document) is kept and checked again together with the
next line. A paste of more than one line always asks. A paste holding other
controls, such as Ctrl+C, asks too, and each piece between them is checked
as its own line, since the line editor acts on them as keys. Every terminal
removes paste markers from inside a bracketed paste, so pasted text cannot
end the paste early.

### A hand-written lexer in the domain crate, not `brush-parser`

A panel compared `brush-parser` 0.4.0 with a hand-written lexer, both with
evidence from their code:

- `brush-parser` brings 63 crates, including `insta` and `tempfile` as normal
  dependencies, into a crate that so far depends on `thiserror` alone.
- Its tokenizer returns an error and no tokens for incomplete input, so
  `rm -rf / ; echo "x` would hide its `rm`. Incomplete input is the normal
  case for a guard that runs on each Enter.
- It still leaves `$'\x72m'` undecoded and `bash -c` unread, so the guard
  needs its own word handling either way.

The lexer follows POSIX token recognition (section 2.3) and bash quoting.
It decodes ANSI-C quoting, expands braces, joins line continuations, reads
here-document bodies, and hands back the text of every substitution to be
read as a script of its own. It never fails: what it cannot resolve, such as
`$X` or `/bin/r?`, it marks on the word. One pass is O(n). Brace expansion
pairs braces with a stack, O(L) per step and at most 256 steps per word.

A review found inputs that cost seconds: nested scripts that each start
more, and brace bombs. Every check now has a budget of 8 × 64 KiB lexed
characters across all nesting, brace expansion included, and of 64 Mi
character comparisons for pattern matching; past either the line is
flagged unread. Patterns without `?` match without backtracking. The
slowest adversarial 64 KiB line takes under 0.1 s in a release build. The check
runs on a blocking thread, and the view asks the user after 3 s.

### Over-approximate what may run

Every word of a simple command is also read as a possible command name, so
wrappers the guard does not know, such as `docker exec web rm -rf /`, still
show their command. Names that are dangerous without arguments (`reboot`,
`mkfs`) count there only after a word that runs what follows, or
`grep reboot syslog` would ask. Each such position reads at most 64
arguments, which keeps a line O(w) in its words.

Scripts inside scripts are read too: `bash -c`, `sh` fed by a
here-document or here-string, `eval`, `su -c`, `ssh host '...'`, `watch`,
`env -S`, and the code of `python -c`, `perl -e`, `node -e`, and `awk`. Text
piped into a shell is flagged, since `echo ... | base64 -d | sh` hides its
script. A command name that only the shell can resolve is flagged rather
than guessed.

### Rules live in the backend; the view only asks

The webview sends the line and the host id; the backend reads the host's
policy from the store as it is at that moment, so a rule saved a moment ago
applies to the next Enter. The line is never logged. A failed check asks the
user, as a finding would.

### Patterns are globs over the command as it runs

Patterns match the command after quotes are removed and wrappers such as
`sudo` and `env` are skipped, so `sudo "rm" -rf x` matches `rm -rf x`.
Patterns from the host and every group above it apply, at most 100 of each
kind per level. Deny patterns match the whole command, so they match more.
Allow patterns match word by word after paths are resolved, and only
literal words match, so `rm -rf /tmp/*` allows neither `rm -rf /tmp/x /`,
`rm -rf /tmp/../etc`, nor `rm -rf /tmp/$X`. They must start with a command
name, so `*` cannot turn every rule off. An allow
pattern silences built-in rules for the command it matches, never a deny
pattern and never the other commands on the line.

Amended 2026-12-03 (issue #163). A deny pattern also matches the command in
the form allow patterns see: the name reduced to its basename and each word's
path resolved, so `rm -rf /tmp/secret*` matches `rm -rf /tmp/./secret` and
`psql *` matches `/usr/bin/psql -c ...`. The guard knows no option table
for an arbitrary command, so it does not know which options take a value.
The form is also matched once from each word where the operands may start,
with the options before it dropped, up to the first word that follows
neither an option nor `--`, and once with the first `--` left out. So
`systemctl stop *` matches `systemctl --no-block -H web stop nginx`,
`kubectl delete *` matches `kubectl -n prod delete pod x`, and `rm /tmp/x`
matches `rm -- /tmp/x`. Options after the operands start stay: dropping them
would let `rm -rf /tmp/x` match a deny pattern written for `rm /tmp/x`.
Deny patterns whose first word names a command also meet it where another
command runs it (`nsenter -t 1 -m systemctl stop nginx`,
`docker exec web systemctl stop nginx`), over the same words the built-in
rules read there. When a deny pattern's first word is the command's name and
another word holds a variable, glob or substitution (`rm -rf /tmp/$x`), the
command counts as denied, since the shell may turn that word into what the
pattern names. An allow pattern does not apply to a command run by `xargs`,
`parallel`, `rush`, `fd -x`, `entr`, `watchexec` or `find -exec`, or one with
a `{}` word, since those add words the line does not show. Allow patterns
match text and do not resolve symbolic links, so on a line that makes a link
or moves a file (`ln -s`, `cp -s`, `mv`) none applies; a link made by an
earlier line still leads where it points.

## Consequences

- The guard cannot see aliases or functions defined on the server, scripts
  run by file name, or programs that delete data without a telling command
  line.
- On the 215-line safe corpus, one line asks: `echo "DROP TABLE is
  dangerous"`. `rm` with a word that starts with a variable, such as
  `rm -f "$f"`, asks too: rm reads any word starting with `-` as options.
  `rm -f -- "$f"` does not ask.
- A host whose `prod` tag is added while a terminal is open is guarded from
  the next Enter; the frame and status bar follow the host list.

## Amendment: high impact and the typed host name

Amended 2026-12-02 for plan decisions D30, D31 and D34
([plan 2.1](../plan/epic.md#21-spec-against-itself-and-against-the-ui-reference),
[plan 2.2](../plan/epic.md#22-spec-against-adrs-and-missing-designs)) and
[spec 25](../spec.md#25-rules-that-apply-everywhere) rule 4. Rule 4 asks for
the typed host name on "a command with a large impact on a production host"
and no document defined large impact.

### What high impact is

A command has high impact when both hold:

- the host carries the `prod` tag, and
- the verdict holds at least one finding. An unread part (rule
  `unreadable`) and an opaque part (rule `opaque`) are findings for this
  purpose, as `Policy::check` already reports them.

The pane adds findings of its own: `edit-and-run`, `comment-and-run`,
`control-characters` and `unchecked`. They count the same way. A check that
failed or took more than 3 s gives `unchecked`, which is an unread line, so
on a `prod` host it asks for the typed host name.

The definition is the same for a command a person types and for a shell
command an agent's tool call would run ([ADR 0045](0045-guard-helper.md)).

### What each case asks

| Host | Verdict | Question |
|---|---|---|
| `prod` tag, guard on | at least one finding | **Run on production?** with the exact command, the host, the project path and the field "Type `<host>` to confirm". The run button stays disabled until the field equals the host's name exactly: every character, case included, nothing trimmed. |
| `prod` tag, guard on | no finding | nothing; the line runs |
| guarded by the **On** setting, no `prod` tag | at least one finding | the confirm dialog of this ADR, with Cancel focused |
| any guarded host | a paste of more than one line, no finding | the confirm dialog, with Cancel focused |
| `prod` tag, guard set **Off** | no check runs | nothing |

The host's name is the name of the saved host as the host list shows it. A
held agent call follows the same table, with these exceptions
([ADR 0045](0045-guard-helper.md), `M6-10`):

- Its dialog has Deny focused where a pane's has Cancel.
- Its dialog shows the command with control and bidirectional characters
  made visible, as the pane's dialog does.
- A command over 64 KiB is denied with `too-long` before it is checked. A
  pane flags such a line `unreadable` and asks.
- A verdict with `incomplete` set is denied with `incomplete`. A pane keeps
  an incomplete line and checks it again with the next line.
- The row for a paste of more than one line does not apply. An agent's
  command is checked whole, as a script, and with no finding it runs.
- The pane's own findings `edit-and-run`, `comment-and-run`,
  `control-characters` and `unchecked` come from the pane and do not arise
  for an agent. A failed agent check denies (below).

### A failed pane check asks; a failed agent check denies

The two rules stay apart and are tested apart (D34, `M6-02`):

- Pane: "Rules live in the backend; the view only asks" above stands. A check
  that fails or passes 3 s asks the user, as a finding does. A person is at
  the keyboard and sees the dialog before Enter reaches the host.
- Agent: a check that is missing, fails, passes its deadline or cannot verify
  the current policy revision denies the call (27-R5). No person stands
  between the agent and the host at that moment. A denial costs the agent one
  retry; an allowed mistake can cost the host. ADR 0045 lists each failure.

A test that turns a pane failure into a denial, or an agent failure into a
question, fails.

### The production cue

D30 replaces the cue of "Consequences" above. A `prod` host shows the `prod`
tag on its host row, a Production pill in its dialogs and a 2 px line in the
production colour along the top of the work area. No pane gets a frame. The
cue follows the host list from the next render, as the frame did.

### The `guard-tamper` rule

Added 2026-12-02 for case (c) of
[ADR 0045](0045-guard-helper.md#what-the-helper-does-not-deny): an agent's
shell command can remove its own hook or replace the guard helper. The rule
is built in (`M6-02`) and flags a command with a word or a redirect target
that names one of these places:

- `.local/share/tauminus`, where the helper is installed;
- `.local/state/tauminus`, which holds the journal of ADR 0037, the spool and
  the broker's folder when `XDG_RUNTIME_DIR` is unset;
- `XDG_RUNTIME_DIR` followed by `/tauminus`, and `/run/user/<digits>/tauminus`,
  the broker's folder;
- `.claude/settings.json`, `.claude/settings.local.json`, and a word whose
  last part is `.claude`, the settings that can remove the hook.

Matching runs on each word after quotes and escapes are removed and `.` and
`..` are resolved as for allow patterns, with ASCII letters folded to lower
case, since macOS file systems ignore case. The name may appear anywhere in
the word, so `~/`, `$HOME/`, `"$HOME"/`, `/home/<user>/`, `--config=` and a
relative path all match. A word with an unquoted glob is read as the pattern
it is, part by part, with the shell's rule that only a leading `.` in the
pattern matches a leading `.`: `~/.cl*/settings.json`, `~/.[c]laude` and
`~/.local/share/tauminu?` match, while `~/*` does not reach `.claude`.

Amended 2026-12-03 (issue #163). What the command does with the name counts:

- A guard place, or anything inside one, is flagged unless the command only
  reads. The reading commands are a fixed list: `cd`, `pushd`, `popd`, `ls`,
  `tree`, `stat`, `file`, `du`, `df`, `realpath`, `readlink`, `basename`,
  `dirname`, `test`, `[`, `cat`, `tac`, `less`, `more`, `head`, `tail`, `wc`,
  `nl`, `od`, `xxd`, `hexdump`, `strings`, `grep` and its kin, `rg`, `ag`,
  `ack`, `diff`, `cmp`, the checksum tools, `jq`, `echo`, `printf`, `type`,
  `which`, and `find` without `-delete`, `-exec`, `-execdir`, `-ok`,
  `-okdir`, `-fls` or `-fprint*`. The list holds commands that cannot write
  through their arguments. An editor such as `vim` can, so it asks. The name
  read is the command after wrappers such as `sudo`, folded to lower case.
- A folder above a guard place (`~/.local`, `~/.local/share`,
  `~/.local/state`, `$XDG_RUNTIME_DIR`, `/run/user/<digits>`) is flagged for
  a command that changes files: `rm`, `rmdir`, `unlink`, `mv`, `cp`, `ln`,
  `install`, `chmod`, `chown`, `chgrp`, `chattr`, `setfacl`, `tar`,
  `bsdtar`, `unzip`, `7z`, `rsync`, `shred`, `truncate`, `dd`, `cpio`, and
  `find` with an action. A destination option of one of them (`-C`, `-d`,
  `-t`, `-D`, `--directory`, `--target-directory`, attached or not) whose
  value is such a folder or the home folder is flagged too.
- The home folder (`~`, `$HOME`, `/home/<user>`, `/Users/<user>`, `/root`)
  is flagged where using it can replace what it holds: `rm`, `rmdir`,
  `unlink`, `shred` and `find` with an action; `chmod`, `chown`, `chgrp`,
  `chattr` and `setfacl` with `-R`; `mv` when it is the source; and a
  recursive `cp` or an `rsync` whose last word it is
  (`cp -r /tmp/evil/. ~`). Copying one file into it, as `cp notes.txt ~/`
  does, is not flagged.
- An assignment whose value names a guard place, such as
  `F=~/.claude/settings.json; sed -i /hooks/d "$F"`, is flagged, as is a
  redirect that writes to one. A read redirect is not.

No allow pattern silences the rule: its findings are recorded for the whole
command, as a redirect's are, so `rm -rf /home/deploy/*` allowed does not let
`rm -rf /home/deploy/.claude` through. The rule tracks no `cd`, so
`cd ~/.local && rm -rf share/tauminus` is not flagged; ADR 0045 lists this
and the other evasions under case (c).

The rule is part of `Policy::check`, so it asks in a pane too, as any finding
does: the confirm dialog with Cancel focused, or **Run on production?** with
the typed host name on a `prod` host. On the agent path the call is held for
the user.
