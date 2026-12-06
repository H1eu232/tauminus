// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! What the plan reads of a host before it offers a command, and how it chooses the method.
//!
//! The read is one fixed script with no host-supplied text. It changes nothing: it asks for the
//! account, the OS, the package managers on the host, whether `sudo -n` runs, and every tmux it
//! can find with the manager that owns it. Its output is a closed set of tab-separated records;
//! a line that is not one of them fails the whole read, which refuses the plan.

use std::collections::BTreeMap;
use tauminus_domain::host_install::{InstallRuntime, MANUAL_HOMEBREW, PackageManager, Refusal};

/// Output of the read, in bytes. A longer answer is a failed read.
pub(super) const FACTS_CAP: usize = 64 * 1024;
/// The most an idle check may answer: the two frame lines with a 32-character token, the answer
/// word and a login banner. The frame alone is about a hundred bytes; the rest is the banner's
/// allowance. A cap below the frame truncates the reply and leaves a held slot held for ever.
pub(super) const IDLE_REPLY_CAP: usize = 4096;
/// Records one read may hold.
const MAX_LINES: usize = 64;

/// Places a tmux may be: where packages put it, and where the login shell may find one that
/// `PATH` of an exec channel does not list. A file there counts whether or not this account can
/// run or read it.
const TMUX_PLACES: &str = r#"/usr/bin/tmux /bin/tmux /usr/local/bin/tmux /opt/homebrew/bin/tmux /home/linuxbrew/.linuxbrew/bin/tmux /snap/bin/tmux /opt/local/bin/tmux /nix/var/nix/profiles/default/bin/tmux "${HOME:-/nonexistent}/.local/bin/tmux" "${HOME:-/nonexistent}/bin/tmux" "${HOME:-/nonexistent}/.nix-profile/bin/tmux" "${HOME:-/nonexistent}/.asdf/shims/tmux" "${HOME:-/nonexistent}/miniconda3/bin/tmux" "${HOME:-/nonexistent}/anaconda3/bin/tmux""#;

/// The first statements of every script that vouches for what runs as root, or that runs it: a
/// fixed `PATH`, nothing a shell reads at start, no alias, and every program the script uses found
/// at a fixed absolute location, as a real file (no link), never through the inherited `PATH`.
/// `tl NAME args` runs one of them. Nothing in the script is a bare command name.
///
/// The candidates are the system directories only: `/usr/bin`, `/bin`, `/usr/sbin`, `/sbin`. Never
/// `/usr/local`, `/opt`, a home directory or `PATH`: a directory several accounts may write is not
/// one the read starts from.
///
/// The trust anchor is those directories and `/`: root's, closed to a group and to anyone, which an
/// account cannot make otherwise. If that is false the host is already compromised, and nothing a
/// script on it says is worth more than what the compromise lets it say. The anchor is not taken on
/// the word of one tool. The programs that check the others are themselves checked, by two
/// different utilities that do not rest on each other's answer: `find` is read through `ls` (its
/// owner, its mode, and that of every directory above it) and `ls` through `find`; every other
/// program is then checked by `find`. A program that exists as a separate file in more than one
/// system directory is accepted only when the copies are the same file (`-ef`, as on a merged
/// `/usr`) or each passes the check. A host where a check fails, or that lacks a program the read
/// cannot do without (a host whose tools are multicall applets, which are not real files here), is
/// refused as untrusted with the manual way. The inherited `PATH` is kept in `OLDPATH` for one use:
/// finding the name of a tmux the account would run, which can only make the read more careful.
#[cfg(test)]
pub(super) const BOOT_DIRS: &str = "BD='/usr/bin /bin /usr/sbin /sbin'";

const BOOTSTRAP_SH: &str = r#"# The account's own `PATH`, as data for finding a manual tmux (never to run or look up anything): the
# facts read gets it as `TAUMINUS_OLDPATH`, a step's guard has it as `PATH`. It is unset at once, so
# no child ever sees it.
OLDPATH=${TAUMINUS_OLDPATH:-$PATH}
unset TAUMINUS_OLDPATH
PATH=/usr/bin:/bin:/usr/sbin:/sbin; export PATH
unset ENV BASH_ENV CDPATH IFS
unalias -a 2>/dev/null
hash -r 2>/dev/null
# `T` is a root prefix and `U` the owner a file must have. They are fixed here and replaced only by
# a test that runs the script in a sandbox.
T=''
U=0
# The fixed directories the programs are looked for in. A test that runs the script in a sandbox
# replaces this line with the directory of its tools.
BD='/usr/bin /bin /usr/sbin /sbin'
# A newline, for taking exactly one off the end of a captured path.
NL='
'
# `bt NAME [CANDIDATE...]` sets `P_NAME` to the first real file (no link) among the candidates in the
# fixed directories, else to nothing.
bt() {
  _n=$1; shift
  [ $# -gt 0 ] || set -- "$_n"
  for _c in "$@"; do
    for _d in $BD; do
      _f=$T$_d/$_c
      if [ -f "$_f" ] && [ ! -L "$_f" ] && [ -x "$_f" ]; then eval "P_$_n=\$_f"; return 0; fi
    done
  done
  eval "P_$_n="
  return 1
}
tl() {
  _t=$1; shift
  eval "_p=\$P_$_t"
  [ -n "$_p" ] || return 127
  "$_p" "$@"
}
# `resolve PATH` sets `RES` to the canonical path of PATH, with no link left in it: `readlink -f`, and
# `realpath` when there is no `readlink -f`. It is the one resolver of the facts read and of every
# guard (the privileged `PATH`, the tools, the manager), so a host with only `realpath` answers the
# same at the plan and at each write. It fails when neither answers. Only one newline, the one the
# tool adds, is taken off the end.
resolve() {
  _rv=$(tl readlink -f -- "$1" 2>/dev/null && printf x) ||
    _rv=$(tl realpath -- "$1" 2>/dev/null && printf x) || return 1
  _rv=${_rv%x}
  case "$_rv" in *"$NL") _rv=${_rv%"$NL"};; esac
  RES=$_rv
}
# `closed` and `lsclosed` succeed when `$1` is `$U`'s and closed to a group and to anyone: the first
# asks `find`, the second `ls`. `chain` and `lschain` ask the same of every directory above it.
closed() {
  [ -n "$(tl find "$1" -maxdepth 0 -user "$U" ! -perm -020 ! -perm -002 2>/dev/null)" ]
}
lsclosed() {
  _o=$(tl ls -ldn "$1" 2>/dev/null) || return 1
  set -- $_o
  [ "${3:-}" = "$U" ] || return 1
  case ${1:-} in ?????w*|????????w*) return 1;; esac
}
chain() {
  closed "$1" || return 1
  d=${1%/*}
  while :; do
    closed "${d:-/}" || return 1
    if [ "$d" = "$T" ] || [ -z "$d" ]; then return 0; fi
    d=${d%/*}
  done
}
lschain() {
  lsclosed "$1" || return 1
  d=${1%/*}
  while :; do
    lsclosed "${d:-/}" || return 1
    if [ "$d" = "$T" ] || [ -z "$d" ]; then return 0; fi
    d=${d%/*}
  done
}
bootstrap_ok() {
  bt find; bt ls; bt id; bt uname; bt readlink; bt realpath
  bt awk awk mawk gawk original-awk nawk; bt cut; bt head; bt md5sum
  bt dpkg; bt dpkgq dpkg-query; bt rpm; bt pacman
  [ -n "$P_find" ] && [ -n "$P_ls" ] && [ -n "$P_id" ] && [ -n "$P_uname" ] || return 1
  [ -n "$P_readlink" ] || [ -n "$P_realpath" ] || return 1
  lschain "$P_find" || return 1
  chain "$P_ls" || return 1
  # A copy of `find` or `ls` in another system directory is the same file or passes the check too.
  for _x in find ls; do
    eval "_p=\$P_$_x"
    for _d in $BD; do
      _o=$T$_d/$_x
      [ -f "$_o" ] && [ ! -L "$_o" ] || continue
      [ "$_o" -ef "$_p" ] || { if [ "$_x" = find ]; then lschain "$_o"; else chain "$_o"; fi; } || return 1
    done
  done
  for _x in id uname readlink realpath awk cut head md5sum dpkg dpkgq rpm pacman; do
    eval "_p=\$P_$_x"
    [ -z "$_p" ] || chain "$_p" || return 1
  done
  pathdirs_ok
}
# Every directory of the `PATH` the privileged commands get is checked, and the `PATH` they get is the
# result: `PRIV_PATH`, the canonical directories (`readlink -f` of each of `BD`, deduplicated) and
# nothing else, never the spelling of `BD`. Each must be root's and closed to a group and to anyone,
# and so must every directory above it up to `/`. A manager and its maintainer scripts look programs
# up through that `PATH` (an unqualified `ldconfig`), so one writable directory in it is a program
# run as root. A name that is there but that this account cannot follow (a link whose target it
# cannot traverse, a `readlink -f` that fails or answers nothing) cannot be checked, and fails: it is
# never skipped. Only a name that is not there at all is left out. A link on the way (`/bin` to a
# directory reached through another link) must itself sit in a closed directory, so no alias can be
# pointed elsewhere between the check and a root hook that resolves a helper. The check is part of
# `bootstrap_ok`, so the facts read and the guard of every writing step make it.
pathalias_ok() {
  [ -n "$P_readlink" ] || return 0
  _p=$1
  _h=0
  while [ -L "$_p" ]; do
    _h=$((_h + 1))
    [ "$_h" -le 8 ] || return 1
    case "${_p%/*}" in "$T"|"") ;; *) chain "${_p%/*}" || return 1;; esac
    _t=$(tl readlink -- "$_p" 2>/dev/null && printf x) || return 1
    _t=${_t%x}
    case "$_t" in *"$NL") _t=${_t%"$NL"};; esac
    case "$_t" in ""|*[[:cntrl:]]*) return 1;; esac
    case "$_t" in "$T"/*) _p=$_t;; /*) _p=$T$_t;; *) _p=${_p%/*}/$_t;; esac
  done
}
pathdirs_ok() {
  PRIV_PATH=''
  for _x in $BD; do
    if [ ! -e "$T$_x" ]; then
      [ ! -L "$T$_x" ] || return 1
      continue
    fi
    pathalias_ok "$T$_x" || return 1
    resolve "$T$_x" || return 1
    _r=$RES
    case "$_r" in *[[:cntrl:]:]*) return 1;; esac
    case "$_r" in "$T"/*) _r=${_r#"$T"};; *) return 1;; esac
    [ -d "$T$_r" ] && chain "$T$_r" || return 1
    case ":$PRIV_PATH:" in *":$_r:"*) ;; *) PRIV_PATH=${PRIV_PATH:+$PRIV_PATH:}$_r;; esac
  done
  [ -n "$PRIV_PATH" ]
}
"#;

/// The shell function `classify PATH`: `owned` only on affirmative evidence that the file is
/// what a package shipped, else `manual`. Shared by the facts read and the guard of a writing
/// step, so the two cannot disagree about a copy.
const CLASSIFY_SH: &str = r#"# A copy is `owned` only on AFFIRMATIVE evidence that the file is what the package shipped: the
# manager's own record of the file's checksum, found for this exact path, and a compare that
# passes. Everything else is `manual`: no output, a tool that is missing or fails, a package
# with no checksum metadata, a path the record does not mention, a file that differs. The
# database naming the package proves where the file came from, never that it is unchanged. A
# manager with no way to produce positive evidence here (apk, MacPorts) never proves it.
#
# The commands that read the file run with the account's own rights and never through sudo: a
# helper found through PATH must not run as root, and a file this account cannot read gives no
# evidence, so it reads as `manual`, which refuses the step. A copy only root can read is refused.
classify() {
  p=$1
  if [ -n "$P_dpkg" ] && tl dpkg -S "$p" >/dev/null 2>&1; then
    # The path is listed in the package's md5sums and md5sum confirms the file against it.
    pkg=$(tl dpkg -S "$p" 2>/dev/null | tl head -n 1 | tl cut -d: -f1)
    ms=''
    [ -n "$pkg" ] && ms=$(tl dpkgq --control-path "$pkg" md5sums 2>/dev/null | tl head -n 1)
    sum=''
    [ -n "$ms" ] && [ -r "$ms" ] && sum=$(tl awk -v r="${p#/}" '$2 == r { print $1; exit }' "$ms" 2>/dev/null)
    if [ -n "$sum" ] && printf '%s  %s\n' "$sum" "$p" | tl md5sum -c - >/dev/null 2>&1; then echo owned; else echo manual; fi
    return
  fi
  if [ -n "$P_rpm" ] && tl rpm -qf "$p" >/dev/null 2>&1; then
    # The header holds a digest for this path, and the verbose verification shows the path with
    # every check passed (nine dots). A missing or unreadable file shows other text.
    digest=$(tl rpm -qf --qf '[%{FILENAMES}\t%{FILEDIGESTS}\n]' "$p" 2>/dev/null | tl awk -F '\t' -v p="$p" '$1 == p && $2 != "" { print $2; exit }')
    if [ -n "$digest" ] && tl rpm -Vvf "$p" 2>/dev/null | tl awk -v p="$p" '$NF == p && substr($0, 1, 9) ~ /^[.]+$/ { ok = 1 } END { exit !ok }'; then echo owned; else echo manual; fi
    return
  fi
  if [ -n "$P_pacman" ] && tl pacman -Qo "$p" >/dev/null 2>&1; then
    # The check ends with the package's summary line and no altered file, and nothing says
    # the package has no mtree to compare against.
    pkg=$(tl pacman -Qoq "$p" 2>/dev/null | tl head -n 1)
    out=''
    [ -n "$pkg" ] && out=$(tl pacman -Qkk "$pkg" 2>&1)
    if [ -n "$out" ] && printf '%s\n' "$out" | tl awk -v w="$pkg: " 'index($0, w) == 1 && $0 ~ /, 0 altered files$/ { ok = 1 } /mtree/ { bad = 1 } END { exit !(ok && !bad) }'; then echo owned; else echo manual; fi
    return
  fi
  echo manual
}
"#;

/// The shell loop over every tmux the host has, one record or check each file.
///
/// A file can have more than one spelling: on a merged-/usr host `/bin` is a link to `usr/bin`, so
/// `/bin/tmux` and `/usr/bin/tmux` are one packaged file, and a package database records only the
/// spelling it was installed under. The spellings of one file (`-ef`: the same device and inode)
/// are one entry, named by the first spelling found, and it is `owned` when ANY of its spellings
/// is recorded and verified (`verdict`). Two different files are two entries, and a manual one
/// beside a packaged one still refuses.
///
/// The loop reads from a here-document, so `each` runs in the shell itself: an `exit` in it ends
/// the script.
fn tmux_loop(each: &str, skipped: &str) -> String {
    format!(
        r#"# The distinct paths that exist, kept in numbered variables `cand_1` .. `cand_N`. Every
# comparison below is an exact test of two whole values, so a path that contains another as text
# (a space, a glob character, a quote, a newline) is never taken for it.
n=0
NL='
'
# `consider PATH` adds a candidate that exists. Whether it exists comes first, quoted: a `PATH` entry
# with a space or a control character where there is no tmux is not a copy and is ignored. A copy
# that does exist at a path with a control character, a tab or a space could forge a record: it is
# never printed, and since it could be a manual copy the read says it skipped one and the plan is
# refused.
consider() {{
  q=$1
  case "$q" in /*) ;; *) return;; esac
  # Whether the path exists needs no permission on the file: a copy this account cannot run or
  # read (mode 0700 owned by root) is still a copy that a package step would overwrite.
  [ -e "$q" ] || [ -L "$q" ] || return
  [ -d "$q" ] && return
  case "$q" in *[[:cntrl:][:space:]]*) {skipped}; return;; esac
  i=1
  dupe=''
  while [ "$i" -le "$n" ]; do
    eval "o=\$cand_$i"
    [ "$o" = "$q" ] && dupe=1
    i=$((i + 1))
  done
  [ -z "$dupe" ] || return
  n=$((n + 1))
  eval "cand_$n=\$q"
}}
# Every directory of the account's own `PATH`, split on the colons by hand (no word splitting, so a
# space, a glob character or a newline in a name stays in it), names a candidate `<dir>/tmux`. The
# path is data here: nothing in it is looked up or run. An empty entry is not a place.
rest=$OLDPATH
while :; do
  pd=${{rest%%:*}}
  case "$rest" in *:*) rest=${{rest#*:}}; more=1;; *) rest=''; more='';; esac
  [ -z "$pd" ] || consider "$pd/tmux"
  [ -n "$more" ] || break
done
for q2 in {TMUX_PLACES}; do
  consider "$q2"
done
# Sets `idx` to the number of the first candidate that is the file `$1` names: the same string,
# or the same device and inode.
first_spelling() {{
  idx=0
  i=1
  while [ "$i" -le "$n" ]; do
    eval "o=\$cand_$i"
    if [ "$o" = "$1" ] || [ "$o" -ef "$1" ]; then idx=$i; return; fi
    i=$((i + 1))
  done
}}
# Sets `v` to `owned` when any spelling of the file `$1` names is recorded by a package manager and
# verified, else `manual`.
verdict() {{
  v=$(classify "$1")
  [ "$v" = owned ] && return
  i=1
  while [ "$i" -le "$n" ]; do
    eval "o=\$cand_$i"
    if [ "$o" != "$1" ] && [ "$o" -ef "$1" ] && [ "$(classify "$o")" = owned ]; then v=owned; return; fi
    i=$((i + 1))
  done
  v=manual
}}
k=1
while [ "$k" -le "$n" ]; do
  eval "p=\$cand_$k"
  k=$((k + 1))
  first_spelling "$p"
  [ "$idx" = "$((k - 1))" ] || continue
  verdict "$p"
  {each}
done
"#
    )
}

/// The exit status of a writing step that found a tmux no package manager owns.
pub(super) const MANAGED_OUTSIDE_EXIT: i32 = 97;

/// The exit status of a writing step whose guard found the host's system directories or the
/// programs of the approved command different from what the plan approved.
pub(super) const PATH_CHANGED_EXIT: i32 = 98;

/// The guard's check that the host is what the approved command was built from. The words of the
/// step are `[sudo -n] <env> -i PATH=<approved> [VAR=value ...] <program> <args>`. The guard
/// validates exactly what those words will use, and stops before the write otherwise:
///
/// - the `PATH` it derives now (`PRIV_PATH`, the canonical verified directories) must be IDENTICAL
///   to the approved one, same directories in the same order, and each approved directory must
///   resolve with `readlink -f` to itself. A retarget of `/sbin` during an earlier step of the plan
///   changes it, and the old target (which the approved `PATH` names and a root hook would search)
///   is never judged by looking at the new one;
/// - `sudo`, `env` and the manager are each a regular file at the canonical path the words name,
///   root's and closed with every directory above it.
const GUARD_SH: &str = r#"approved_ok() {
  _progs=''
  # The privilege prefix is what the plan approved (`TAUMINUS_ELEVATE`, the canonical path of
  # `sudo`, or `none`), never read from a name: the words start with that path and `-n`, or with
  # `env`. Any other prefix is not approved.
  case "${TAUMINUS_ELEVATE:-}" in
    none) ;;
    /*) [ "${1:-}" = "$TAUMINUS_ELEVATE" ] && [ "${2:-}" = -n ] || return 1; _progs=$1; shift 2;;
    *) return 1;;
  esac
  [ -n "${1:-}" ] || return 1
  _progs="$_progs $1"
  shift
  [ "${1:-}" = -i ] || return 1
  shift
  case "${1:-}" in PATH=*) _ap=${1#PATH=};; *) return 1;; esac
  shift
  while :; do case "${1:-}" in [A-Za-z_]*=*) shift;; *) break;; esac; done
  [ -n "${1:-}" ] || return 1
  _progs="$_progs $1"
  [ "$PRIV_PATH" = "$_ap" ] || return 1
  _rest=$_ap
  while :; do
    _dir=${_rest%%:*}
    case "$_rest" in *:*) _rest=${_rest#*:}; _more=1;; *) _rest=''; _more='';; esac
    resolve "$T$_dir" || return 1
    [ "$RES" = "$T$_dir" ] || return 1
    [ -n "$_more" ] || break
  done
  set -f
  for _p in $_progs; do
    case "$_p" in "$T"/*) _rel=${_p#"$T"};; *) return 1;; esac
    resolve "$T$_rel" || return 1
    [ "$RES" = "$T$_rel" ] && [ -f "$T$_rel" ] && chain "$T$_rel" || return 1
  done
  set +f
}
"#;

/// The script of a writing step. It looks at every tmux the host has, with the same check as the
/// facts read, and runs the step only if none is a manual copy: the check and the act are one
/// remote action, so a binary that appeared since the plan was built (during an index refresh)
/// is seen at the last moment. Fixed text: the words of the step come as `"$@"`.
pub(super) fn guarded_step_script() -> String {
    let refused = format!("echo tauminus-managed-outside; exit {MANAGED_OUTSIDE_EXIT}");
    let each = format!(
        r#"[ "$v" = owned ] || {{ {refused}; }}
if [ -n "$updating" ]; then
  [ "$p" -ef "$T/usr/bin/tmux" ] || {{ {refused}; }}
  saw_target=yes
fi"#
    );
    // The candidate argument is present only in an update. Repeat its ownership check in the
    // writing step, after any index refresh: a different package can own a pristine binary too.
    let update_guard = format!(
        r#"case "$updating" in
dpkg) [ "$saw_target" = yes ] && [ "$(tl dpkgq -S /usr/bin/tmux 2>/dev/null)" = 'tmux: /usr/bin/tmux' ] || {{ {refused}; }};;
rpm) [ "$saw_target" = yes ] && [ "$(tl rpm -qf --qf '%{{NAME}}' "$T/usr/bin/tmux" 2>/dev/null)" = tmux ] || {{ {refused}; }};;
esac
"#
    );
    format!(
        "{head}\n{BOOTSTRAP_SH}if ! bootstrap_ok; then {refused}; fi\n{GUARD_SH}if ! approved_ok \"$@\"; then echo tauminus-path-changed; exit {PATH_CHANGED_EXIT}; fi\n{CLASSIFY_SH}\n{operation}\n{}{update_guard}{tail}",
        tmux_loop(&each, &refused),
        head = super::commands::STEP_HEAD,
        operation = r#"updating=''; saw_target=''
for word in "$@"; do
  case "$word" in --only-upgrade) updating=dpkg;; tmux=[0-9]*|tmux-[0-9]*) updating=${updating:-rpm};; esac
done"#,
        tail = super::commands::STEP_TAIL,
    )
}

/// The request of the facts read: `/usr/bin/env -i PATH=<fixed> TAUMINUS_OLDPATH=<the account's PATH>
/// /bin/sh -c <script> tauminus <token>`. The account's `PATH` is data for the manual-tmux discovery
/// only: the script names candidates from it and never looks up or runs anything through it.
/// The environment is emptied and `PATH` fixed before the interpreter starts, so no `ENV`,
/// `BASH_ENV`, `CDPATH` or `PATH` of the account reaches the script, and no word of the command is a
/// bare name. A host without `/usr/bin/env` or `/bin/sh` fails the read closed (exit 126 or 127),
/// which the plan reports as no supported method, with the manual way.
pub(super) fn probe_request(token: &str) -> crate::ports::ExecRequest {
    let mut request = crate::ports::ExecRequest::new(vec![
        ENV_LAUNCHER.to_owned(),
        "-i".to_owned(),
        format!("PATH={CHECK_PATH}"),
        crate::ports::FORWARD_PATH_WORD.to_owned(),
        SH_LAUNCHER.to_owned(),
        "-c".to_owned(),
        script(),
        "tauminus".to_owned(),
        token.to_owned(),
    ]);
    request.max_output = FACTS_CAP;
    request.live_only = true;
    request.trusted_launch = true;
    request.forward_path = true;
    request
}

/// Reads only the apt policy cache. Reading the binary package version matters for a
/// distro security rebuild whose upstream "tmux -V" stays the same. No index refresh.
const PACKAGE_SH: &str = r#"
# The login's PATH is only data. Resolve the executable into a known layout without starting it.
for agent in claude codex opencode gemini; do
  rest=$OLDPATH
  while :; do
    dir=${rest%%:*}
    case "$rest" in *:*) rest=${rest#*:}; more=yes;; *) more='';; esac
    case "$dir" in /*)
      p=$dir/$agent
      if [ -f "$p" ] && [ -x "$p" ]; then
        case "$p" in *[[:space:][:cntrl:]]*) break;; esac
        if resolve "$p"; then
          case "$RES" in
            /nix/store/*/bin/"$agent") rec "$agent" "$p" 'Nix store';;
            /opt/homebrew/Cellar/"$agent"/*/bin/"$agent"|/usr/local/Cellar/"$agent"/*/bin/"$agent") rec "$agent" "$p" 'Homebrew Cellar';;
            */node_modules/@openai/codex/bin/codex.js|*/node_modules/@anthropic-ai/claude-code/cli.js|*/node_modules/@google/gemini-cli/dist/index.js|*/node_modules/opencode-ai/bin/opencode) rec "$agent" "$p" 'Node package';;
          esac
        fi
        break
      fi;;
    esac
    [ -n "$more" ] || break
  done
done
if [ -n "${first_apt:-}" ] && canon /usr/bin/apt-cache && [ -n "$P_dpkgq" ] && [ -n "$P_dpkg" ]; then
  policy=$("$T$c" -o Dir::Cache::pkgcache= -o Dir::Cache::srcpkgcache= policy tmux 2>/dev/null) || policy=''
  # With empty repositories apt can select the installed version from dpkg status alone.
  # Require a Packages index in the selected version's own policy-table stanza.
  candidate=$(printf '%s\n' "$policy" | tl awk '
    $1 == "Candidate:" && NF == 2 { candidate=$2; candidates++; next }
    $1 == "Version" && $2 == "table:" { table=1; next }
    table && $1 == "***" { ver=$2; next }
    table && $2 ~ /^-?[0-9]+$/ { ver=$1; next }
    table && $1 ~ /^[0-9]+$/ && $1+0 > 0 && NF >= 3 && $NF == "Packages" &&
      ("v:" ver) == ("v:" candidate) { backed=1 }
    END { if (candidates == 1 && backed) print candidate }
  ')
  case "$candidate" in ''|*[!A-Za-z0-9.+:~_-]*) candidate='';; *) rec candidate "$candidate" '';; esac
  owner=$(tl dpkgq -S /usr/bin/tmux 2>/dev/null) || owner=''
  package=$(tl dpkgq -W '-f=${db:Status-Status} ${Version}' tmux 2>/dev/null) || package=''
  case "$owner" in 'tmux: /usr/bin/tmux') case "$package" in
    'installed '*) installed=${package#installed }
      case "$installed" in ''|*[!A-Za-z0-9.+:~_-]*) ;; *)
        relation=unknown
        if [ -n "$candidate" ]; then
          if tl dpkg --compare-versions "$candidate" gt "$installed"; then relation=newer
          elif tl dpkg --compare-versions "$candidate" eq "$installed"; then relation=equal; fi
        fi
        rec package "$installed" "$relation";;
      esac;;
  esac;; esac
elif [ -n "${P_rpm:-}" ] && [ -n "${first_dnf:-}${first_yum:-}${first_zypper:-}" ]; then
  # An rpm of the right name must own the file. The copy check above also verifies its digest.
  # Keep epoch:version-release through review, execution and the installed-package check.
  # DNF is asked for the epoch explicitly. Zypper omits the prefix for epoch zero.
  full_evr() {
    case "$1" in *:*) e=${1%%:*}; vr=${1#*:};; *) return 1;; esac
    case "$e" in ''|*[!0-9]*) return 1;; esac
    case "$vr" in ''|*[!A-Za-z0-9.+~_-]*|-*|*-|*-*-*) return 1;; ?*-?*) return 0;; *) return 1;; esac
  }
  read_rpm_candidate() {
    installed=$(tl rpm -qf --qf '%{NAME} %{VERSION}-%{RELEASE} %{ARCH} %{EPOCHNUM}' "$T/usr/bin/tmux" 2>/dev/null) || return 0
    set -f
    set -- $installed
    [ "$#" = 4 ] && [ "$1" = tmux ] || return 0
    ver="$4:$2" arch=$3 candidate='' relation=unknown
    full_evr "$ver" || return 0
    case "$arch" in ''|*[!A-Za-z0-9_]*) return 0;; esac
    if [ -n "${first_dnf:-}${first_yum:-}" ]; then
      rpm_manager="$T${first_dnf:-${first_yum:-}}"
      rpm_query() { "$rpm_manager" -q --cacheonly --noplugins repoquery "$@" --arch "$arch" --qf '%{epoch}:%{version}-%{release}' tmux 2>/dev/null; }
      candidate=$(rpm_query --available --latest-limit=1) || candidate=''
      if full_evr "$candidate"; then
        newer=$(rpm_query --upgrades --latest-limit=1) || newer='?'
        if [ "$newer" = "$candidate" ] && [ "$candidate" != "$ver" ]; then relation=newer
        elif [ -z "$newer" ] && [ "$candidate" = "$ver" ]; then relation=equal; fi
      fi
    elif [ -n "${first_zypper:-}" ]; then
      # Zypper omits a zero epoch in both the update listing and the repository search.
      # Compare its normalized installed edition to rpm and pin the normalized candidate.
      zypper_editions() {
        tl awk -F ' *[|] *' -v mode="$1" -v v="$ver" -v a="$arch" '
          function evr(s) { return index(s, ":") ? s : "0:" s }
          mode == "updates" && $3 == "tmux" && $6 == a {
            if (NF == 6 && $2 != "" && evr($4) == v) print evr($5); else print "unknown";
          }
          mode == "current" && NF == 6 && $2 == "tmux" && $3 == "package" &&
            $5 == a && $6 != "" && $6 !~ /^[(]?System|^@System/ && evr($4) == v { print v; exit }
        '
      }
      updates=$("$T$first_zypper" --non-interactive --no-refresh --terse list-updates --type package 2>/dev/null) || updates=''
      candidate=$(printf '%s\n' "$updates" | zypper_editions updates)
      if full_evr "$candidate" && [ "${candidate%%:*}" -ge "$4" ] && [ "$candidate" != "$ver" ]; then relation=newer
      elif [ -z "$candidate" ] && [ -n "$updates" ]; then
        available=$("$T$first_zypper" --non-interactive --no-refresh --terse search --details --match-exact --type package tmux 2>/dev/null) || available=''
        same=$(printf '%s\n' "$available" | zypper_editions current)
        if [ "$same" = "$ver" ]; then candidate=$ver; relation=equal; fi
      fi
    fi
    if [ "$relation" != unknown ]; then rec candidate "$candidate" ''; fi
    rec package "$ver" "$relation"
  }
  read_rpm_candidate
fi
"#;

/// The read-only script. The only variable text is the shell's own: `$HOME`, `$1`, the
/// outputs of `id`, `uname` and `command -v`, each printed as a field of one record.
pub(super) fn script() -> String {
    format!(
        r#"set -u
export LC_ALL=C
{bootstrap}# The read is framed by two lines carrying the token of this run (the first word after the script):
# whatever the shell printed before or after, a login banner for one, is outside them.
printf 'tauminus-begin %s\n' "${{1:-}}"
rec() {{ printf '%s\t%s\t%s\n' "$1" "$2" "$3"; }}
# A host whose bootstrap programs fail their check (or that lacks one the read needs) is read as
# that and nothing else: the plan refuses it as untrusted.
if ! bootstrap_ok; then
  # The manual-only managers are named first, by file, before anything else: the refusal then
  # shows their manual command. Nothing here runs or trusts them.
  for p in /sbin/apk /usr/sbin/apk; do
    if [ -e "$T$p" ]; then rec manager apk "$p"; break; fi
  done
  for p in /usr/sbin/pkg /sbin/pkg; do
    if [ -e "$T$p" ]; then rec manager pkg "$p"; break; fi
  done
  # A host whose tools are the applets of one multicall binary is a host the read does not serve.
  for m in busybox toybox coreutils; do
    for td in $BD; do
      if [ -f "$T$td/$m" ] && [ ! -L "$T$td/$m" ]; then rec multicall "$m" ''; break 2; fi
    done
  done
  rec bootstrap bad ''
  rec uid 65534 ''
  rec user unknown ''
  rec os Other ''
  rec sudo none ''
  printf 'tauminus-end %s\n' "${{1:-}}"
  exit 0
fi
# `canon` and `tool` below name what runs as root by its canonical path: the path with no link left
# in it, from `readlink -f` (or `realpath`). The plan shows and runs that path, so the file that was
# checked is the file that runs, and no link on the way can be swapped for another after the check.
# The file must be root's and closed to a group and to anyone, and so must every directory above it
# up to the root (a sticky directory counts only when root owns it, which `closed` requires of
# all). A host that cannot say what a path resolves to is a host whose path cannot be checked.
#
# `canon NAME` sets `c` to the canonical path of NAME (under the root prefix `T`, which is empty
# but for a test) and succeeds when that is a regular file with a checked chain.
#
# The path is captured with a sentinel inside the substitution (a substitution drops every trailing
# newline, and a name that ends in one could then be read as its clean sibling), and only the one
# newline the resolver itself adds is removed. A path with any control character (a newline, a tab,
# an escape, a delete) is refused before it is checked or run.
canon() {{
  resolve "$T$1" || return 1
  r=$RES
  case "$r" in *[[:cntrl:]]*) return 1;; esac
  case "$r" in "$T"/*) c=${{r#"$T"}};; *) return 1;; esac
  [ -f "$T$c" ] && [ ! -L "$T$c" ] && chain "$T$c"
}}
{classify}
rec uid "$(tl id -u)" ''
rec user "$(tl id -un)" ''
rec os "$(tl uname -s)" ''
# The package manager, sudo and env come from fixed locations only, never from PATH: a directory
# the account can write, early in PATH, must not supply a program that runs as root. Each is
# named by its canonical path (see `canon`); one that fails the check is reported as untrusted
# and refused. A merged-/usr host names one executable by two of these locations, /sbin/apk and
# /usr/sbin/apk for one: both have the same canonical path and are one manager. Two different
# files are two candidates, which the plan refuses as ambiguous.
for spec in apt-get:/usr/bin/apt-get apt-get:/bin/apt-get dnf:/usr/bin/dnf dnf:/bin/dnf \
  yum:/usr/bin/yum yum:/bin/yum zypper:/usr/bin/zypper zypper:/bin/zypper \
  apk:/sbin/apk apk:/usr/sbin/apk pacman:/usr/bin/pacman pacman:/bin/pacman \
  pkg:/usr/sbin/pkg pkg:/sbin/pkg port:/opt/local/bin/port; do
  m=${{spec%%:*}}
  p=${{spec#*:}}
  [ -e "$T$p" ] || continue
  if canon "$p"; then
    key=${{m%-get}}
    eval "first=\${{first_$key:-}}"
    [ "$first" = "$c" ] && continue
    eval "first_$key=\$c"
    rec manager "$m" "$c"
  else
    rec untrusted "$m" "$p"
  fi
done
# Homebrew is recorded once, whichever prefixes hold it (Apple Silicon and Intel both can): it only
# says that the way is manual.
for p in /opt/homebrew/bin/brew /usr/local/bin/brew /home/linuxbrew/.linuxbrew/bin/brew; do
  if [ -f "$T$p" ]; then rec manager brew "$p"; break; fi
done
# `tool NAME [CANDIDATE...]` records the first of the fixed locations that holds NAME with a checked
# chain, and no other: a program that runs as root, or that the stop check runs, is never looked up
# through PATH. A name that resolves to a multicall binary (BusyBox, toybox, uutils coreutils) is
# recorded as such and not as a tool: the host is one the read does not serve.
tool() {{
  for cand in ${{2:-$1}}; do
    for td in $TD; do
      if [ -e "$T$td/$cand" ] && canon "$td/$cand"; then
        case "${{c##*/}}" in busybox|toybox|coreutils) rec multicall "$1" ''; return 1;; esac
        # The shell's canonical path must itself be one of the two places a recovery record allows.
        if [ "$1" = sh ]; then case "$c" in /bin/bash|/usr/bin/bash) ;; *) continue;; esac; fi
        eval "X_$1=\$c"
        rec tool "$1" "$c"
        return 0
      fi
    done
  done
  return 1
}}
# The step shell and the recovery shell are bash, found in `/bin` or `/usr/bin` only: its job table is
# what binds a stop to the child (`kill %1` skips a reaped job). A host with no such bash has no
# recovery and is refused.
TD='/bin /usr/bin'
tool sh bash || :
TD='/bin /usr/bin /usr/sbin /sbin'
for n in env ps awk id mkfifo rm true; do tool "$n" || :; done
# The `PATH` the privileged commands get: the canonical directories `bootstrap_ok` verified.
rec pathdirs "$PRIV_PATH" ''
S=/usr/bin/sudo
# The check runs the form the steps run: `sudo -n <env> -i PATH=<fixed> <true>`, every program by the
# absolute path found above, so the answer is about the commands the plan will send.
if [ "$(tl id -u)" = 0 ]; then rec sudo none ''
elif [ -e "$T$S" ] && canon "$S"; then
  sc=$c
  rec tool sudo "$sc"
  if [ -n "${{X_env:-}}" ] && [ -n "${{X_true:-}}" ] && "$T$sc" -n "$T$X_env" -i PATH=$PRIV_PATH "$T$X_true" >/dev/null 2>&1; then rec sudo yes ''; else rec sudo no ''; fi
else rec sudo none ''; fi
# The read starts under `env -i`, so `HOME` is not set: the account's home, where a manual tmux may be,
# comes from the passwd file when the environment has none.
if [ -z "${{HOME:-}}" ]; then
  HOME=$(tl awk -F: -v u="$(tl id -un)" '$1 == u {{ print $6; exit }}' "$T/etc/passwd" 2>/dev/null) || HOME=''
fi
{tmux_loop}{package}
printf 'tauminus-end %s\n' "${{1:-}}"
"#,
        package = PACKAGE_SH,
        bootstrap = BOOTSTRAP_SH,
        classify = CLASSIFY_SH,
        tmux_loop = tmux_loop(r#"rec tmux "$p" "$v""#, "rec bad '' ''"),
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Os {
    Linux,
    FreeBsd,
    Darwin,
    Other,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Sudo {
    /// Already root, or no sudo on the host.
    None,
    Passwordless,
    NeedsPassword,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct TmuxCopy {
    pub(super) path: String,
    /// The package database owns the file and the manager's checksum compare passes. A file the
    /// database names but that no longer matches the package counts as not owned.
    pub(super) owned: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "one record of independent facts about the host, each read as a flag"
)]
pub(super) struct HostFacts {
    pub(super) agent_sources: BTreeMap<String, (String, String)>,
    pub(super) candidate: Option<String>,
    pub(super) installed: Option<String>,
    pub(super) newer: Option<bool>,
    pub(super) uid: u32,
    pub(super) user: String,
    pub(super) os: Os,
    /// Each manager found, with its absolute path.
    pub(super) managers: Vec<(PackageManager, String)>,
    /// `brew` was found. Tauminus does not install through it: a Mac with Homebrew and no tmux
    /// gets the manual way (ADR 0043, amended).
    pub(super) homebrew: bool,
    /// Managers found at their fixed location that someone other than root can change.
    pub(super) untrusted: Vec<PackageManager>,
    /// Managers found as two different executables.
    pub(super) ambiguous: Vec<PackageManager>,
    /// A candidate tmux path held a control character or a space and was skipped, so a copy may
    /// be hidden: the install is refused as for a copy no manager owns.
    pub(super) bad_path: bool,
    /// The programs the read itself used to check the others (`find`, `ls`, `readlink`, ...) were
    /// found at their fixed locations and passed the check, or the read could not do without one
    /// it lacks. When this is `false` the read says nothing else: the host is refused as untrusted.
    pub(super) bootstrap_ok: bool,
    /// The canonical path of `sudo`, checked, when it was found.
    pub(super) sudo_path: Option<String>,
    /// The canonical path of `env`, checked, when it was found.
    pub(super) env_path: Option<String>,
    /// The canonical path of `true`, checked, when it was found: the program of the sudo check.
    pub(super) true_path: Option<String>,
    /// The `PATH` the privileged commands get: the canonical directories the read verified, joined
    /// by `:`. Never the spelling of `/bin` and the rest.
    pub(super) priv_path: Option<String>,
    /// Some program the read needs is an applet of a multicall binary (`BusyBox`, toybox, uutils
    /// coreutils), or the host's basic tools are not separate files. Tauminus does not install on
    /// such a host: the plan names the manual way (ADR 0043, amended).
    pub(super) multicall: bool,
    /// `sh`, `ps`, `awk`, `id`, `mkfifo` and `rm` as the stop check and the step shells run them: each
    /// found at a fixed location with a checked chain, never through `PATH`.
    pub(super) helpers: BTreeMap<String, Tool>,
    pub(super) sudo: Sudo,
    pub(super) tmux: Vec<TmuxCopy>,
}

/// The programs besides `sudo` and `env` that the stop check and the step shells run.
pub(super) const HELPERS: [&str; 6] = ["sh", "ps", "awk", "id", "mkfifo", "rm"];

/// A program run by absolute path: a separate executable file found at a fixed location, with a
/// checked chain. A multicall binary is never one (the host is not served).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Tool {
    pub(super) path: String,
}

impl Tool {
    pub(super) fn plain(path: String) -> Self {
        Self { path }
    }

    /// The words that start the program: its path.
    pub(super) fn words(&self) -> Vec<String> {
        vec![self.path.clone()]
    }

    /// The words that start the shell run from this program: its path, and the flags that make bash
    /// (the only shell the plan accepts) read no start-up file and run in the POSIX mode.
    pub(super) fn shell_words(&self) -> Vec<String> {
        let mut words = self.words();
        words.extend(["--noprofile", "--norc", "--posix"].map(str::to_owned));
        words
    }

    fn encode(&self) -> String {
        self.path.clone()
    }

    fn decode(text: &str) -> Option<Self> {
        Some(Self {
            path: program_path(text)?,
        })
    }
}

/// What the stop check of an interrupted install runs by, kept in the run's record so that a restart
/// has it: `sudo` when the plan went through it, and the programs the check needs. Each is a
/// trusted absolute path found at plan time. The check names no program any other way.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Recovery {
    pub(super) sudo: Option<Tool>,
    /// `env`: the check runs under `env -i`, so nothing of the environment reaches its shell.
    pub(super) env: Tool,
    pub(super) sh: Tool,
    pub(super) ps: Tool,
    pub(super) awk: Tool,
    pub(super) id: Tool,
    pub(super) mkfifo: Tool,
    pub(super) rm: Tool,
    /// The `PATH` of the check: the canonical directories the plan's read verified.
    pub(super) path: String,
}

impl Recovery {
    /// The tools of a host read, or `None` when a program the check needs was not found with a
    /// checked chain. A plan on such a host is refused: its recovery could not run.
    pub(super) fn from_facts(facts: &HostFacts, privilege: Privilege) -> Option<Self> {
        let get = |name: &str| facts.helpers.get(name).cloned();
        Some(Self {
            sudo: match privilege {
                Privilege::Sudo => Some(Tool::plain(facts.sudo_path.clone()?)),
                Privilege::Root => None,
            },
            env: Tool::plain(facts.env_path.clone()?),
            sh: get("sh")?,
            ps: get("ps")?,
            awk: get("awk")?,
            id: get("id")?,
            mkfifo: get("mkfifo")?,
            rm: get("rm")?,
            path: facts.priv_path.clone()?,
        })
    }

    /// `name=path` entries joined by `|`.
    pub(super) fn encode(&self) -> String {
        let mut parts = Vec::new();
        if let Some(sudo) = &self.sudo {
            parts.push(format!("sudo={}", sudo.encode()));
        }
        for (name, tool) in [
            ("env", &self.env),
            ("sh", &self.sh),
            ("ps", &self.ps),
            ("awk", &self.awk),
            ("id", &self.id),
            ("mkfifo", &self.mkfifo),
            ("rm", &self.rm),
        ] {
            parts.push(format!("{name}={}", tool.encode()));
        }
        parts.push(format!("path={}", self.path));
        parts.join("|")
    }

    /// Reads [`Self::encode`] back. `None` for anything else, which a held slot reads as a check
    /// that cannot run.
    pub(super) fn decode(text: &str) -> Option<Self> {
        let mut found: BTreeMap<&str, Tool> = BTreeMap::new();
        let mut path = None;
        for part in text.split('|') {
            let (name, tool) = part.split_once('=')?;
            if name == "path" {
                if path.is_some() {
                    return None;
                }
                path = Some(privileged_path(tool)?);
                continue;
            }
            if !(name == "sudo" || name == "env" || HELPERS.contains(&name))
                || found.contains_key(name)
            {
                return None;
            }
            let decoded = Tool::decode(tool)?;
            // The shell of a recovery is bash, found in `/bin` or `/usr/bin`; a record of any other
            // shell is one the check cannot run.
            if name == "sh" && !matches!(decoded.path.as_str(), "/bin/bash" | "/usr/bin/bash") {
                return None;
            }
            found.insert(name, decoded);
        }
        Some(Self {
            sudo: found.remove("sudo"),
            env: found.remove("env")?,
            sh: found.remove("sh")?,
            ps: found.remove("ps")?,
            awk: found.remove("awk")?,
            id: found.remove("id")?,
            mkfifo: found.remove("mkfifo")?,
            rm: found.remove("rm")?,
            path: path?,
        })
    }

    /// The usual places of the helpers, for the tests of the layers above this one.
    #[cfg(test)]
    pub(super) fn usual_helpers() -> BTreeMap<String, Tool> {
        [
            ("sh", "/usr/bin/bash"),
            ("ps", "/usr/bin/ps"),
            ("awk", "/usr/bin/mawk"),
            ("id", "/usr/bin/id"),
            ("mkfifo", "/usr/bin/mkfifo"),
            ("rm", "/usr/bin/rm"),
        ]
        .into_iter()
        .map(|(name, path)| (name.to_owned(), Tool::plain(path.to_owned())))
        .collect()
    }

    #[cfg(test)]
    pub(super) fn usual(sudo: bool) -> Self {
        let helpers = Self::usual_helpers();
        Self {
            sudo: sudo.then(|| Tool::plain("/usr/bin/sudo".to_owned())),
            env: Tool::plain("/usr/bin/env".to_owned()),
            sh: helpers["sh"].clone(),
            ps: helpers["ps"].clone(),
            awk: helpers["awk"].clone(),
            id: helpers["id"].clone(),
            mkfifo: helpers["mkfifo"].clone(),
            rm: helpers["rm"].clone(),
            path: CHECK_PATH.to_owned(),
        }
    }

    /// The variables of the step shell: its helpers (`mkfifo` and `rm`, by path) and the approved
    /// privilege prefix.
    pub(super) fn step_env(&self) -> Vec<(String, String)> {
        vec![
            ("TAUMINUS_MKFIFO".to_owned(), self.mkfifo.words().join(" ")),
            ("TAUMINUS_RM".to_owned(), self.rm.words().join(" ")),
            // The privilege prefix the plan approved: the canonical path of `sudo`, or `none`. The
            // guard of a writing step takes it from here, not from the name of a program.
            (
                "TAUMINUS_ELEVATE".to_owned(),
                self.sudo
                    .as_ref()
                    .map_or_else(|| "none".to_owned(), |sudo| sudo.path.clone()),
            ),
        ]
    }
}

/// A short label: letters, digits, dot, underscore and hyphen, 64 characters at most.
fn label(text: &str) -> Option<String> {
    let ok = !text.is_empty()
        && text.chars().count() <= 64
        && text
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'));
    ok.then(|| text.to_owned())
}

use super::log::hides_text;
use crate::host_access::{ENV_LAUNCHER, SH_LAUNCHER};

/// The path of a package manager, which becomes a word of a command shown and run as it is:
/// absolute, ASCII letters, digits and `/ . _ + -` only, 512 characters at most. Nothing that
/// can hide text, break a word or be read by a shell passes.
fn program_path(text: &str) -> Option<String> {
    let ok = text.starts_with('/')
        && text.len() <= 512
        && text
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'.' | b'_' | b'+' | b'-'));
    ok.then(|| text.to_owned())
}

/// The privileged `PATH`: one to four absolute directories of safe characters joined by `:`, no
/// empty entry, no link spelling to resolve, 512 characters at most.
fn privileged_path(text: &str) -> Option<String> {
    let dirs: Vec<&str> = text.split(':').collect();
    let ok = (1..=4).contains(&dirs.len())
        && dirs
            .iter()
            .all(|d| d.len() > 1 && program_path(d).is_some())
        && text.len() <= 512;
    ok.then(|| text.to_owned())
}

/// Where a package manager may be: the fixed locations of its distribution, and nowhere else.
fn fixed_location(manager: PackageManager, path: &str) -> Option<()> {
    let allowed: &[&str] = match manager {
        PackageManager::Apt => &["/usr/bin/apt-get", "/bin/apt-get"],
        PackageManager::Dnf => &["/usr/bin/dnf", "/bin/dnf"],
        PackageManager::Yum => &["/usr/bin/yum", "/bin/yum"],
        PackageManager::Zypper => &["/usr/bin/zypper", "/bin/zypper"],
        PackageManager::Apk => &["/sbin/apk", "/usr/sbin/apk"],
        PackageManager::Pacman => &["/usr/bin/pacman", "/bin/pacman"],
        PackageManager::Pkg => &["/usr/sbin/pkg", "/sbin/pkg"],
        PackageManager::Port => &["/opt/local/bin/port"],
    };
    allowed.contains(&path).then_some(())
}

/// The path of a tmux found on the host. It is never run or shown as a command: no control,
/// bidirectional or zero-width character, no space, 512 characters at most.
fn found_path(text: &str) -> Option<String> {
    let ok = text.starts_with('/')
        && text.chars().count() <= 512
        && !text
            .chars()
            .any(|c| c.is_control() || c.is_whitespace() || hides_text(c));
    ok.then(|| text.to_owned())
}

#[derive(Default)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "the draft of one record of independent facts"
)]
struct Draft {
    agent_sources: BTreeMap<String, (String, String)>,
    candidate: Option<String>,
    installed: Option<String>,
    newer: Option<bool>,
    uid: Option<u32>,
    user: Option<String>,
    os: Option<Os>,
    managers: Vec<(PackageManager, String)>,
    homebrew: bool,
    untrusted: Vec<PackageManager>,
    ambiguous: Vec<PackageManager>,
    bad_path: bool,
    bootstrap_bad: bool,
    sudo_path: Option<String>,
    env_path: Option<String>,
    true_path: Option<String>,
    priv_path: Option<String>,
    multicall: bool,
    helpers: BTreeMap<String, Tool>,
    sudo: Option<Sudo>,
    tmux: Vec<TmuxCopy>,
}

impl Draft {
    fn dependency_record(&mut self, kind: &str, a: &str, b: &str) -> Option<()> {
        let version = |s: &str| {
            (s.len() <= 128
                && s.starts_with(|c: char| c.is_ascii_digit())
                && s.bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b".+:~-_".contains(&c)))
            .then(|| s.to_owned())
        };
        match kind {
            "codex" | "claude" | "opencode" | "gemini" => {
                if !matches!(b, "Node package" | "Nix store" | "Homebrew Cellar") {
                    return None;
                }
                if self
                    .agent_sources
                    .insert(kind.to_owned(), (found_path(a)?, b.to_owned()))
                    .is_some()
                {
                    return None;
                }
            }
            "candidate" if self.candidate.is_none() && b.is_empty() => {
                self.candidate = Some(version(a)?);
            }
            "package" if self.installed.is_none() => {
                self.installed = Some(version(a)?);
                self.newer = match b {
                    "newer" => Some(true),
                    "equal" => Some(false),
                    "unknown" => None,
                    _ => return None,
                };
            }
            _ => return None,
        }
        Some(())
    }

    fn take(&mut self, kind: &str, a: &str, b: &str) -> Option<()> {
        match kind {
            "codex" | "claude" | "opencode" | "gemini" | "candidate" | "package" => {
                return self.dependency_record(kind, a, b);
            }
            "uid" if self.uid.is_none() && b.is_empty() => self.uid = Some(a.parse().ok()?),
            "user" if self.user.is_none() && b.is_empty() => self.user = Some(label(a)?),
            "os" if self.os.is_none() && b.is_empty() => {
                self.os = Some(match a {
                    "Linux" => Os::Linux,
                    "FreeBSD" => Os::FreeBsd,
                    "Darwin" => Os::Darwin,
                    _ => {
                        label(a)?;
                        Os::Other
                    }
                });
            }
            "bad" if a.is_empty() && b.is_empty() => self.bad_path = true,
            "bootstrap" if a == "bad" && b.is_empty() => self.bootstrap_bad = true,
            "untrusted" => {
                let manager = PackageManager::from_program(a)?;
                fixed_location(manager, b)?;
                self.untrusted.push(manager);
            }
            "tool" if a == "sudo" || a == "env" || a == "true" => {
                let path = program_path(b)?;
                let slot = match a {
                    "sudo" => &mut self.sudo_path,
                    "env" => &mut self.env_path,
                    _ => &mut self.true_path,
                };
                if slot.as_ref().is_some_and(|known| *known != path) {
                    return None;
                }
                *slot = Some(path);
            }
            "tool" if HELPERS.contains(&a) => {
                let path = program_path(b)?;
                match self.helpers.get(a) {
                    Some(known) if known.path == path => {}
                    Some(_) => return None,
                    None => {
                        self.helpers.insert(a.to_owned(), Tool::plain(path));
                    }
                }
            }
            "pathdirs" if self.priv_path.is_none() && b.is_empty() => {
                self.priv_path = Some(privileged_path(a)?);
            }
            "multicall" if label(a).is_some() && b.is_empty() => self.multicall = true,
            "manager" => {
                let path = program_path(b)?;
                if a == "brew" {
                    // Several prefixes are one fact: Homebrew is there.
                    self.homebrew = true;
                } else {
                    let manager = PackageManager::from_program(a)?;
                    match self.managers.iter().find(|(m, _)| *m == manager) {
                        // The same record twice says nothing new.
                        Some((_, known)) if *known == path => {}
                        // Two different executables for one manager: which one owns the system
                        // is not known, and the plan says so.
                        Some(_) => {
                            if !self.ambiguous.contains(&manager) {
                                self.ambiguous.push(manager);
                            }
                        }
                        None => self.managers.push((manager, path)),
                    }
                }
            }
            "sudo" if self.sudo.is_none() && b.is_empty() => {
                self.sudo = Some(match a {
                    "none" => Sudo::None,
                    "yes" => Sudo::Passwordless,
                    "no" => Sudo::NeedsPassword,
                    _ => return None,
                });
            }
            "tmux" => {
                let path = found_path(a)?;
                let owned = match b {
                    "owned" => true,
                    "manual" => false,
                    _ => return None,
                };
                match self.tmux.iter().find(|t| t.path == path) {
                    // The same fact twice says nothing new. Two facts that disagree about a
                    // path are not a read to trust.
                    Some(known) if known.owned == owned => {}
                    Some(_) => return None,
                    None => self.tmux.push(TmuxCopy { path, owned }),
                }
            }
            _ => return None,
        }
        Some(())
    }
}

/// The lines of `text` between the begin line and the end line that carry `token`: what the
/// shell printed before the first or after the second is not part of the read. `None` when the
/// frame is not there, or is there twice.
pub(super) fn framed<'a>(text: &'a str, token: &str) -> Option<impl Iterator<Item = &'a str>> {
    let begin = format!("tauminus-begin {token}");
    let end = format!("tauminus-end {token}");
    let mut lines = text.lines();
    lines.find(|l| *l == begin)?;
    let mut inside = Vec::new();
    let mut closed = false;
    for line in lines.by_ref() {
        if line == end {
            closed = true;
            break;
        }
        inside.push(line);
    }
    (closed && !inside.contains(&begin.as_str())).then(|| inside.into_iter())
}

/// Reads the output of [`script`]. Any line outside the records above, a repeated fact, or a
/// missing account fails the read (`None`).
pub(super) fn parse(bytes: &[u8], token: &str) -> Option<HostFacts> {
    if bytes.len() > FACTS_CAP {
        return None;
    }
    let text = std::str::from_utf8(bytes).ok()?;
    let mut draft = Draft::default();
    for (i, line) in framed(text, token)?.enumerate() {
        if i >= MAX_LINES {
            return None;
        }
        let fields: Vec<_> = line.split('\t').collect();
        let [kind, a, b] = fields[..] else {
            return None;
        };
        draft.take(kind, a, b)?;
    }
    Some(HostFacts {
        agent_sources: draft.agent_sources,
        candidate: draft.candidate,
        installed: draft.installed,
        newer: draft.newer,
        uid: draft.uid?,
        user: draft.user?,
        os: draft.os?,
        managers: draft.managers,
        homebrew: draft.homebrew,
        untrusted: draft.untrusted,
        ambiguous: draft.ambiguous,
        bad_path: draft.bad_path,
        bootstrap_ok: !draft.bootstrap_bad,
        sudo_path: draft.sudo_path,
        env_path: draft.env_path,
        true_path: draft.true_path,
        priv_path: draft.priv_path,
        multicall: draft.multicall,
        helpers: draft.helpers,
        sudo: draft.sudo?,
        tmux: draft.tmux,
    })
}

/// How the commands get root.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Privilege {
    Root,
    Sudo,
}

/// The method for `runtime` on a host with `facts`, or why there is none. Pure. The order is
/// the order of the refusal table of ADR 0043: nothing is offered next to a tmux that is
/// already there, and no second manager is guessed.
///
/// A packaged tmux on the host that the inventory does not list (`known` false) does not refuse
/// the plan: it may be a half-installed package that an earlier run left, and the same install
/// command completes it. A tmux the inventory lists, or any copy no manager owns, refuses it.
pub(super) fn decide(
    facts: &HostFacts,
    runtime: InstallRuntime,
    known: bool,
) -> Result<(PackageManager, String, Privilege), Refusal> {
    if runtime == InstallRuntime::HerdrCore {
        return Err(Refusal::HerdrUnsupported);
    }
    // Alpine and any multicall layout (BusyBox, toybox, uutils coreutils) are manual only.
    if facts.multicall {
        return Err(Refusal::AlpineManual);
    }
    // What checked the host could not itself be checked: nothing else it said is believed.
    if !facts.bootstrap_ok {
        return Err(Refusal::UntrustedProgram);
    }
    if facts.bad_path || facts.tmux.iter().any(|t| !t.owned) {
        return Err(Refusal::ManagedOutside);
    }
    if !facts.tmux.is_empty() && known {
        return Err(Refusal::AlreadyInstalled);
    }
    let (manager, path) = match pick_manager(facts) {
        Err(Refusal::NoMethod) if !facts.untrusted.is_empty() => {
            return Err(Refusal::UntrustedProgram);
        }
        picked => picked?,
    };
    if facts.ambiguous.contains(&manager) {
        return Err(Refusal::AmbiguousManager);
    }
    // apk is the manager of Alpine, which is manual only.
    if manager == PackageManager::Apk {
        return Err(Refusal::AlpineManual);
    }
    // pkg is the manager of FreeBSD, which is manual only.
    if manager == PackageManager::Pkg {
        return Err(Refusal::FreebsdManual);
    }
    let privilege = if facts.uid == 0 {
        Privilege::Root
    } else {
        match facts.sudo {
            // A sudo that answers but whose path could not be checked is not run as root.
            Sudo::Passwordless if facts.sudo_path.is_some() => Privilege::Sudo,
            Sudo::Passwordless | Sudo::NeedsPassword | Sudo::None => {
                return Err(Refusal::NeedsRoot);
            }
        }
    };
    // Every command runs as `env -i PATH=<fixed> <program>`, and the sudo check ends in `true`:
    // each by a path the read checked. A host without one is refused as untrusted.
    if facts.env_path.is_none()
        || (privilege == Privilege::Sudo && facts.true_path.is_none())
        || facts.priv_path.is_none()
    {
        return Err(Refusal::UntrustedProgram);
    }
    Ok((manager, path, privilege))
}

pub(super) fn pick_manager(facts: &HostFacts) -> Result<(PackageManager, String), Refusal> {
    let find = |manager: PackageManager| {
        facts
            .managers
            .iter()
            .find(|(m, _)| *m == manager)
            .map(|(m, p)| (*m, p.clone()))
    };
    match facts.os {
        Os::Linux => {
            // yum is dnf's older name: with dnf present it is the same family.
            let mut found: Vec<(PackageManager, String)> = Vec::new();
            for manager in [
                PackageManager::Apt,
                PackageManager::Dnf,
                PackageManager::Yum,
                PackageManager::Zypper,
                PackageManager::Apk,
                PackageManager::Pacman,
            ] {
                let skip = manager == PackageManager::Yum
                    && found.iter().any(|(m, _)| *m == PackageManager::Dnf);
                if let Some(hit) = find(manager).filter(|_| !skip) {
                    found.push(hit);
                }
            }
            match found.len() {
                0 => Err(Refusal::NoMethod),
                1 => Ok(found.remove(0)),
                _ => Err(Refusal::AmbiguousManager),
            }
        }
        Os::FreeBsd => find(PackageManager::Pkg).ok_or(Refusal::NoMethod),
        Os::Darwin => match (find(PackageManager::Port), facts.homebrew) {
            (Some(_), true) => Err(Refusal::AmbiguousManager),
            (Some(port), false) => Ok(port),
            // Homebrew is the only manager: Tauminus offers its manual way and runs nothing.
            (None, true) => Err(Refusal::HomebrewManual),
            (None, false) => Err(Refusal::NoMethod),
        },
        Os::Other => Err(Refusal::NoMethod),
    }
}

/// The instructions of the manager that would own this system, when one is clear.
pub(super) fn manual_for(facts: &HostFacts) -> Option<&'static str> {
    pick_manager(facts)
        .ok()
        .map(|(manager, _)| manager.manual())
        // A host whose read stopped at its bootstrap still names the manual-only manager it saw.
        .or_else(|| {
            (!facts.bootstrap_ok)
                .then(|| facts.managers.first().map(|(m, _)| m.manual()))
                .flatten()
        })
        // A Mac whose only manager is Homebrew names how to install with it, by hand.
        .or_else(|| {
            (facts.os == Os::Darwin
                && facts.homebrew
                && !facts
                    .managers
                    .iter()
                    .any(|(m, _)| *m == PackageManager::Port))
            .then_some(MANUAL_HOMEBREW)
        })
}

/// The names and the canonical path of the program a plan runs, joined by `|`, for the record of the
/// run: what the stop check matches a process against, after a restart that lost the pid. The
/// names are the manager's own, its allowlisted name, the basename of its canonical path (dnf is
/// dnf5 on Fedora, yum is dnf) and what it spawns; the path is the file itself.
pub(super) fn derived_programs(manager: PackageManager, canonical: &str) -> String {
    let helpers: &[&str] = match manager {
        PackageManager::Apt => &["apt", "apt-get", "dpkg"],
        PackageManager::Dnf | PackageManager::Yum => &["dnf", "dnf5", "yum", "microdnf", "rpm"],
        PackageManager::Zypper => &["zypper", "rpm"],
        PackageManager::Apk => &["apk"],
        PackageManager::Pacman => &["pacman"],
        PackageManager::Pkg => &["pkg"],
        PackageManager::Port => &["port"],
    };
    let mut names: Vec<String> = helpers.iter().map(|n| (*n).to_owned()).collect();
    names.push(manager.program().to_owned());
    if let Some(base) = canonical.rsplit('/').next().filter(|b| !b.is_empty()) {
        names.push(base.to_owned());
    }
    names.sort();
    names.dedup();
    names.push(canonical.to_owned());
    names.join("|")
}

/// What the check of a held installer read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(super) enum Idle {
    /// Nothing of the run is on the host and the view was good enough to say so.
    Gone,
    /// A process of the step (its token) or of a package manager (its name or file) is there.
    Running,
    /// The view could not show whether it is there: no listing, no process of the installer's
    /// privilege in view, a probe that could not elevate. The slot stays held.
    #[default]
    Unseen,
    /// The dry check ran: the tools resolve, the elevation works and the frame came back.
    Ready,
}

/// How many bytes of a command line the check looks at for the token of a step: the step's shell
/// has the token within the first few dozen (its loader is short), and a `ps` may cut a line
/// anywhere after 2 KiB.
pub(super) const TOKEN_REACH: usize = 256;

/// The loader of the stop check: the only script text on its command line besides the encoded
/// script. The `PATH` is the one `env -i` gave (the plan's verified directories). It drops what a
/// shell reads at start or uses to find a file, and runs the script, which names no program except
/// through the absolute paths it is given.
pub(super) const PROBE_LOADER: &str =
    r#"unset ENV BASH_ENV CDPATH IFS; s=$1; shift; eval "$(printf %b "$s")""#;

/// The `PATH` the check's environment holds: the one thing `env -i` leaves.
pub(super) const CHECK_PATH: &str = "/usr/bin:/bin:/usr/sbin:/sbin";

/// The read-only check that a stopped install is gone. Nothing is signalled.
///
/// It runs as `[sudo -n] <sh> -c PROBE_LOADER tauminus-probe <script> ...`, every program by its
/// absolute path from the plan's [`Recovery`]. The words the script gets, after the loader has
/// taken the script off, are: the absolute path of `ps`, of `awk` and of `id`, the token of this check, the names and canonical
/// path of the manager the run was planned with (joined by `|`), the two halves of the token of the
/// step that may be running, and the mode (`dry` makes a no-op check that proves the check can
/// run). The step token goes in two halves and is joined inside, so that the whole of it is in no
/// command line of this check. Nothing in the script is a bare command name.
///
/// The check reads one listing of every process with its pid, parent pid and command line. It
/// believes the listing only when it finds its own pid in the pid column, which a `ps` never cuts,
/// and it leaves out its own process and the ones above it by pid. The step's shell, which stays
/// above the installer for as long as it runs, carries `tauminus-step-<token>` as its `$0`, right
/// after a loader a few dozen bytes long; that text is looked for in the first [`TOKEN_REACH`]
/// bytes of each command line, so a `ps` that cuts a line at 2 KiB still shows it. A process with
/// the token means the step is running (busy).
///
/// A second listing of owners, pids and names must show a process of the privilege the installer
/// ran with (`root`: a root-owned one, so a view that hides root's processes cannot read the
/// installer's absence): without it the answer is unknown, with a token or without. A package
/// manager found by name or by file is busy, and only ever busy. No token and no manager, in a view
/// that reaches the installer's privilege, is idle. Any shape or matcher failure is unknown.
pub(super) fn idle_script(root: bool) -> String {
    let mut names: Vec<&str> = PackageManager::ALL.iter().map(|m| m.program()).collect();
    // What a manager runs or becomes: apt and dpkg for apt-get, rpm, dnf5 and microdnf for dnf and
    // yum (dnf is a link to dnf5 on Fedora, yum a link to dnf).
    names.extend(["apt", "dpkg", "rpm", "dnf5", "microdnf"]);
    let proof = if root {
        r#"$1 == "root" && NF >= 3"#
    } else {
        // The account's own name, as `ps` prints it: cut at eight characters with a `+`.
        r#"{ u = $1; sub(/[+]$/, "", u) } u != "" && NF >= 3 && index(me, u) == 1 && u != "root""#
    };
    format!(
        r#"export LC_ALL=C
# The first three words are the absolute paths of `ps`, `awk` and `id`. Nothing below runs a
# program by any other name.
ps_p=${{1:-}}; awk_p=${{2:-}}; id_p=${{3:-}}
for t in "$ps_p" "$awk_p" "$id_p"; do
  case $t in /*) ;; *) exit 0;; esac
  case $t in *[!A-Za-z0-9._+/-]*) exit 0;; esac
done
tm_ps() {{ "$ps_p" "$@"; }}
tm_awk() {{ "$awk_p" "$@"; }}
tm_id() {{ "$id_p" "$@"; }}
# The fourth is the token of this check.
tok=${{4:-}}
# The fifth is the names and the canonical path of the program this run was planned with, joined
# by `|`: what a restarted process knows of the installer, from its record. It adds to the fixed
# names below and can only hold the slot.
progs=${{5:-}}
# The sixth and seventh are the two halves of the token of the step that may be running.
step=${{6:-}}${{7:-}}
mode=${{8:-}}
case $step in *[!0-9a-f]*) step='';; esac
[ "${{#step}}" = 32 ] || step=''
case $progs in *[!A-Za-z0-9._+/|-]*) progs='';; esac
extra=''
paths=''
set -f
oldifs=$IFS
IFS='|'
for e in $progs; do
  case $e in /*) paths="$paths $e";; ?*) extra="$extra|$e";; esac
done
IFS=$oldifs
set +f
printf 'tauminus-begin %s\n' "$tok"
say() {{ printf '%s\ntauminus-end %s\n' "$1" "$tok"; exit 0; }}
# Every process with its pid, parent pid and command line, read once and wide (`-ww`: a BSD `ps`
# cuts a line at the width of the terminal otherwise). A BusyBox `ps` has only the plain form and
# cuts a line at 2 KiB, which the token's place near the start of the line allows for.
rows=$(tm_ps -A -ww -o pid= -o ppid= -o args= 2>/dev/null) || rows=''
if [ -z "$rows" ]; then rows=$(tm_ps -A -o pid= -o ppid= -o args= 2>/dev/null) || rows=''; fi
if [ -z "$rows" ]; then rows=$(tm_ps -o pid,ppid,args 2>/dev/null | tm_awk 'NR > 1') || rows=''; fi
# The listing is believed only if it holds this check's own pid, in a column no `ps` cuts.
own=''
if printf '%s
' "$rows" | tm_awk -v me="$$" '$1 == me {{ f = 1 }} END {{ exit !f }}'; then own=1; fi
if [ -n "$step" ]; then
  [ -n "$own" ] || say unknown
  # The needle comes in on the standard input, never as an argument that a listing would show.
  # This check and the processes above it are left out by pid, not by what their lines say.
  if printf 'tauminus-step-%s\n%s
' "$step" "$rows" | tm_awk -v me="$$" -v reach={reach} 'NR == 1 {{ needle = $0; next }} {{
      pid = $1; par[pid] = $2; row[++n] = $0; at[n] = pid }}
    END {{
      skip[me] = 1; p = me; guard = 0
      while ((p in par) && par[p] + 0 > 0 && guard++ < 4096) {{ p = par[p]; skip[p] = 1 }}
      for (i = 1; i <= n; i++) {{
        if (at[i] in skip) continue
        a = row[i]; sub(/^ *[0-9]+ +[0-9]+ */, "", a)
        if (index(substr(a, 1, reach), needle)) found = 1
      }}
      exit !found }}'; then say busy; fi
fi
me=$(tm_id -un 2>/dev/null) || me=''
# One listing of every process with its owner, pid and command name, read once. It is the proof
# that the view reaches the installer's privilege and the text the manager names are matched
# against. The columns are separate headerless `-o` options: a BSD ps reads the comma form as one
# column with a custom header. A ps that lacks `-A` or the headerless form (BusyBox) is read
# through its plain form.
ok=1
list=$(tm_ps -A -o user= -o pid= -o comm= 2>/dev/null) || list=''
if [ -z "$list" ]; then list=$(tm_ps -o user,pid,comm 2>/dev/null | tm_awk 'NR > 1') || list=''; fi
[ -n "$list" ] || ok=''
[ -n "$me" ] || ok=''
# Every line must be an owner, a numeric pid and a name; anything else is not a listing we read.
if [ -n "$ok" ] && ! printf '%s
' "$list" | tm_awk 'NF < 3 || $2 !~ /^[0-9]+$/ {{ bad = 1 }} END {{ exit bad }}'; then ok=''; fi
if [ -n "$ok" ] && ! printf '%s
' "$list" | tm_awk -v me="$me" '{proof} {{ ok = 1 }} END {{ exit !ok }}'; then ok=''; fi
# A view that does not reach the installer's privilege cannot say it is gone.
if [ -z "$ok" ]; then say unknown; fi
# The dry mode proves that the check can run, from the tools to the frame, and decides nothing.
if [ "$mode" = dry ]; then
  [ -n "$own" ] || say unknown
  say ready
fi
names=$(printf '%s
' "$list" | tm_awk '{{ $1 = ""; $2 = ""; sub(/^ +/, ""); n = split($0, a, "/"); print a[n] }}') || {{ say unknown; }}
# The program's own file, named by its canonical path, is evidence beside its name: a process that
# runs that very file (the same inode, as the kernel says for /proc/<pid>/exe where it can be read),
# or has that path as a word of its command line (a script run by an interpreter), holds the slot,
# whatever it is called.
args=$(printf '%s
' "$rows" | tm_awk '{{ sub(/^ *[0-9]+ +[0-9]+ */, ""); print }}')
for p in $paths; do
  for e in /proc/[0-9]*/exe; do
    if [ -e "$e" ] && [ "$e" -ef "$p" ]; then say busy; fi
  done
  if printf '%s
' "$args" | tm_awk -v p="$p" '{{ for (i = 1; i <= NF; i++) if ($i == p) found = 1 }} END {{ exit !found }}'; then say busy; fi
done
# The names are compared as strings, whole, never as a pattern: a recorded name with a `+` or a `.`
# in it is that name and nothing else, and matches no other process.
known='{names}'"$extra"
printf '%s
' "$names" | tm_awk -v list="$known" 'BEGIN {{ n = split(list, a, "|"); for (i = 1; i <= n; i++) if (a[i] != "") known[a[i]] = 1 }} ($0 in known) {{ found = 1 }} END {{ exit !found }}'
case $? in 0) say busy;; 1) say idle;; *) say unknown;; esac
"#,
        proof = proof,
        names = names.join("|"),
        reach = TOKEN_REACH,
    )
}

/// The request of the check of a held installer, or the dry check of a plan (`dry`).
///
/// The command is `[sudo -n] <sh> -c PROBE_LOADER tauminus-probe <script> <tools> <words>`: every
/// program by an absolute path the plan found with a checked chain, and none through `PATH`. The script is passed as
/// the text `printf %b` reads back, so no word has a control character. An installer that ran
/// through `sudo` is looked for through `sudo -n`, because only root's own view lists root's
/// processes where the host hides them from the account (hidepid). A `sudo` that asks for a
/// password gives no reply at all, which reads as unknown.
pub(super) fn idle_request(
    root: bool,
    check: &str,
    programs: &str,
    step: &str,
    recovery: &Recovery,
    dry: bool,
) -> crate::ports::ExecRequest {
    let (first, second) = step.split_at(step.len() / 2);
    // `[sudo -n] <env> -i PATH=... <sh> ...`: the environment is dropped before any shell starts,
    // so a `BASH_ENV` or `ENV` a `sudo` policy kept is never read by the shell that runs as root.
    let mut argv = Vec::new();
    if let Some(sudo) = &recovery.sudo {
        argv.extend(sudo.words());
        argv.push("-n".to_owned());
    }
    argv.extend(recovery.env.words());
    argv.extend(["-i".to_owned(), format!("PATH={}", recovery.path)]);
    argv.extend(recovery.sh.shell_words());
    argv.extend([
        "-c".to_owned(),
        PROBE_LOADER.to_owned(),
        "tauminus-probe".to_owned(),
        crate::preflight::payload(&idle_script(root)),
        recovery.ps.path.clone(),
        recovery.awk.path.clone(),
        recovery.id.path.clone(),
        check.to_owned(),
        programs.to_owned(),
        first.to_owned(),
        second.to_owned(),
        if dry { "dry" } else { "" }.to_owned(),
    ]);
    let mut request = crate::ports::ExecRequest::new(argv);
    request.max_output = IDLE_REPLY_CAP;
    request.live_only = true;
    request.trusted_launch = true;
    request
}

/// What the check said, `None` when the reply is not one of the three words in its frame.
pub(super) fn read_idle(bytes: &[u8], token: &str) -> Option<Idle> {
    let text = std::str::from_utf8(bytes).ok()?;
    let mut inside = framed(text, token)?;
    let answer = inside.next()?;
    if inside.next().is_some() {
        return None;
    }
    match answer {
        "idle" => Some(Idle::Gone),
        "busy" => Some(Idle::Running),
        "unknown" => Some(Idle::Unseen),
        "ready" => Some(Idle::Ready),
        _ => None,
    }
}

/// `Some(true)` when no package manager runs, `Some(false)` when one does, `None` when the
/// answer is not one of the three words or the view could not tell.
#[cfg(test)]
pub(super) fn parse_idle(bytes: &[u8], token: &str) -> Option<bool> {
    match read_idle(bytes, token)? {
        Idle::Gone => Some(true),
        Idle::Running => Some(false),
        Idle::Unseen | Idle::Ready => None,
    }
}

#[cfg(test)]
mod tests {
    /// The answer of the idle script, framed like [`parse`] frames hand-written records.
    fn parse_idle(bytes: &[u8]) -> Option<bool> {
        let text = String::from_utf8_lossy(bytes);
        if text.starts_with("tauminus-begin ") {
            super::parse_idle(bytes, "")
        } else {
            super::parse_idle(
                format!(
                    "tauminus-begin \n{}\ntauminus-end \n",
                    text.trim_end_matches('\n')
                )
                .as_bytes(),
                "",
            )
        }
    }

    /// The read of a script that ran with no token, or of hand-written records, which are framed
    /// here so each test can say only what it is about.
    fn parse(bytes: &[u8]) -> Option<HostFacts> {
        let text = String::from_utf8_lossy(bytes);
        if text.starts_with("tauminus-begin ") {
            super::parse(bytes, "")
        } else {
            super::parse(
                format!("tauminus-begin \n{text}tauminus-end \n").as_bytes(),
                "",
            )
        }
    }

    use super::*;
    use crate::ports::ExecRequest;
    use std::fmt::Write as _;

    type Chosen = Result<(PackageManager, Privilege), Refusal>;

    fn facts(os: Os, uid: u32, sudo: Sudo, managers: &[(PackageManager, &str)]) -> HostFacts {
        HostFacts {
            agent_sources: BTreeMap::new(),
            candidate: None,
            installed: None,
            newer: None,
            uid,
            user: "deploy".into(),
            os,
            managers: managers
                .iter()
                .map(|(m, p)| (*m, (*p).to_owned()))
                .collect(),
            homebrew: false,
            untrusted: Vec::new(),
            ambiguous: Vec::new(),
            bad_path: false,
            bootstrap_ok: true,
            sudo_path: Some("/usr/bin/sudo".into()),
            env_path: Some("/usr/bin/env".into()),
            true_path: Some("/usr/bin/true".into()),
            priv_path: Some(CHECK_PATH.into()),
            multicall: false,
            helpers: Recovery::usual_helpers(),
            sudo,
            tmux: Vec::new(),
        }
    }

    #[test]
    fn the_idle_check_names_only_managers_and_signals_nothing() {
        let text = idle_script(true);
        assert!(!text.contains("kill") && !text.contains("sudo"));
        assert!(text.contains("apt-get|dnf|yum"));
        assert_eq!(parse_idle(b"idle\n"), Some(true));
        assert_eq!(parse_idle(b"busy\n"), Some(false));
        for odd in ["unknown\n", "", "idle busy", "\u{1b}idle"] {
            assert_eq!(parse_idle(odd.as_bytes()), None, "{odd:?}");
        }
    }

    #[test]
    fn the_script_holds_no_host_text_and_changes_nothing() {
        let text = script();
        for banned in [
            "install", "update", "upgrade", " add ", "rm -f", "> /", ">>", "tee",
        ] {
            assert!(!text.contains(banned), "{banned}");
        }
        // The one command that asks the host to act is the sudo check, in the form the steps run,
        // `sudo -n <env> -i PATH=<fixed> <true>`, which runs nothing.
        assert_eq!(text.matches("\"$T$X_true\"").count(), 1);
        assert!(text.contains("\"$T$sc\" -n \"$T$X_env\" -i PATH=$PRIV_PATH \"$T$X_true\""));
        assert!(!text.contains(" true >"), "a bare `true`");
    }

    #[test]
    fn a_well_formed_read_parses() {
        let text = "uid\t1000\t\nuser\tdeploy\t\nos\tLinux\t\nmanager\tapt-get\t/usr/bin/apt-get\n\
            manager\tbrew\t/home/linuxbrew/.linuxbrew/bin/brew\nsudo\tyes\t\ntmux\t/usr/local/bin/tmux\tmanual\n";
        let parsed = parse(text.as_bytes()).unwrap();
        assert_eq!(parsed.uid, 1000);
        assert_eq!(parsed.os, Os::Linux);
        assert_eq!(
            parsed.managers,
            [(PackageManager::Apt, "/usr/bin/apt-get".to_owned())]
        );
        assert!(parsed.homebrew);
        assert_eq!(parsed.sudo, Sudo::Passwordless);
        assert_eq!(
            parsed.tmux,
            [TmuxCopy {
                path: "/usr/local/bin/tmux".into(),
                owned: false
            }]
        );
    }

    #[test]
    fn hostile_or_malformed_reads_fail_closed() {
        let ten_kib = "a".repeat(10 * 1024);
        let base = "uid\t1\t\nuser\tme\t\nos\tLinux\t\nsudo\tno\t\n";
        let cases = [
            String::new(),
            format!("{base}extra\tx\ty\n"),
            format!("{base}uid\t2\t\n"),
            format!("{base}manager\tapt-get\trelative/path\n"),
            format!("{base}manager\tapt-get\t/a b/apt-get\n"),
            format!("{base}manager\tapt-get\t/usr/bin/apt\u{202e}-get\n"),
            format!("{base}manager\tapt-get\t/usr/bin/apt-g\u{e9}t\n"),
            format!("{base}manager\tapt-get\t/usr/bin/$(id)\n"),
            format!("{base}manager\tapt-get\t/usr/bin/a'b\n"),
            format!("{base}tmux\t/usr/bin/tm\u{200b}ux\towned\n"),
            format!("{base}manager\tevil\t/usr/bin/evil\n"),
            format!("{base}tmux\t/usr/bin/tmux\tmaybe\n"),
            format!("{base}tmux\t/usr/bin/tm\u{1b}ux\towned\n"),
            format!("{base}tmux\t/usr/bin/{ten_kib}\towned\n"),
            format!("{base}tmux\t/usr/bin/tmux\towned\ntmux\t/usr/bin/tmux\tmanual\n"),
            "uid\tnot-a-number\t\nuser\tme\t\nos\tLinux\t\nsudo\tno\t\n".to_owned(),
            "user\tme\t\nos\tLinux\t\nsudo\tno\t\n".to_owned(),
            "uid\t1\t\nuser\tme;rm -rf\t\nos\tLinux\t\nsudo\tno\t\n".to_owned(),
        ];
        for case in cases {
            assert!(parse(case.as_bytes()).is_none(), "{}", case.escape_debug());
        }
        let many = (0..70).fold(String::new(), |mut text, i| {
            let _ = writeln!(text, "tmux\t/p/{i}\towned");
            text
        });
        assert!(parse(format!("{base}{many}").as_bytes()).is_none());
        assert!(parse(&vec![b'x'; FACTS_CAP + 1]).is_none());
        assert!(parse(b"\xff\xfe").is_none());
    }

    #[test]
    fn the_method_follows_the_os_and_the_privilege() {
        use PackageManager::{Apk, Apt, Dnf, Pacman, Pkg, Port, Yum, Zypper};
        let apt = [(Apt, "/usr/bin/apt-get")];
        let table: Vec<(HostFacts, Chosen)> = vec![
            (
                facts(Os::Linux, 0, Sudo::None, &apt),
                Ok((Apt, Privilege::Root)),
            ),
            (
                facts(Os::Linux, 1000, Sudo::Passwordless, &apt),
                Ok((Apt, Privilege::Sudo)),
            ),
            (
                facts(Os::Linux, 1000, Sudo::NeedsPassword, &apt),
                Err(Refusal::NeedsRoot),
            ),
            (
                facts(Os::Linux, 1000, Sudo::None, &apt),
                Err(Refusal::NeedsRoot),
            ),
            (
                facts(
                    Os::Linux,
                    0,
                    Sudo::None,
                    &[(Dnf, "/usr/bin/dnf"), (Yum, "/usr/bin/yum")],
                ),
                Ok((Dnf, Privilege::Root)),
            ),
            (
                facts(Os::Linux, 0, Sudo::None, &[(Yum, "/usr/bin/yum")]),
                Ok((Yum, Privilege::Root)),
            ),
            (
                facts(Os::Linux, 0, Sudo::None, &[(Zypper, "/usr/bin/zypper")]),
                Ok((Zypper, Privilege::Root)),
            ),
            (
                facts(Os::Linux, 0, Sudo::None, &[(Apk, "/sbin/apk")]),
                Err(Refusal::AlpineManual),
            ),
            (
                facts(Os::Linux, 0, Sudo::None, &[(Pacman, "/usr/bin/pacman")]),
                Ok((Pacman, Privilege::Root)),
            ),
            (
                facts(Os::Linux, 0, Sudo::None, &[(Apt, "/a"), (Apk, "/b")]),
                Err(Refusal::AmbiguousManager),
            ),
            (facts(Os::Linux, 0, Sudo::None, &[]), Err(Refusal::NoMethod)),
            (
                facts(Os::FreeBsd, 0, Sudo::None, &[(Pkg, "/usr/sbin/pkg")]),
                Err(Refusal::FreebsdManual),
            ),
            (
                facts(Os::FreeBsd, 0, Sudo::None, &[]),
                Err(Refusal::NoMethod),
            ),
            (
                facts(Os::Darwin, 0, Sudo::None, &[(Port, "/opt/local/bin/port")]),
                Ok((Port, Privilege::Root)),
            ),
            (
                facts(Os::Darwin, 0, Sudo::None, &[]),
                Err(Refusal::NoMethod),
            ),
            (
                facts(Os::Other, 0, Sudo::None, &apt),
                Err(Refusal::NoMethod),
            ),
        ];
        for (host, expected) in table {
            let got = decide(&host, InstallRuntime::Tmux, false).map(|(m, _, p)| (m, p));
            assert_eq!(got, expected, "{host:?}");
        }
    }

    #[test]
    fn a_mac_with_only_homebrew_gets_the_manual_way_and_never_a_method() {
        let mut host = facts(Os::Darwin, 501, Sudo::NeedsPassword, &[]);
        host.homebrew = true;
        // Whoever the account is, nothing is installed through Homebrew by Tauminus.
        for uid in [501, 0] {
            host.uid = uid;
            assert_eq!(
                decide(&host, InstallRuntime::Tmux, false).unwrap_err(),
                Refusal::HomebrewManual,
                "uid {uid}"
            );
        }
        assert_eq!(manual_for(&host), Some("brew install tmux"));
        // MacPorts beside it is the same ambiguity as before, and MacPorts alone is a method.
        host.managers
            .push((PackageManager::Port, "/opt/local/bin/port".into()));
        assert_eq!(
            decide(&host, InstallRuntime::Tmux, false).unwrap_err(),
            Refusal::AmbiguousManager
        );
        host.homebrew = false;
        host.uid = 0;
        assert!(decide(&host, InstallRuntime::Tmux, false).is_ok());
    }

    #[test]
    fn a_tmux_on_the_host_is_never_installed_beside() {
        let mut host = facts(
            Os::Linux,
            0,
            Sudo::None,
            &[(PackageManager::Apt, "/usr/bin/apt-get")],
        );
        host.tmux.push(TmuxCopy {
            path: "/home/u/.local/bin/tmux".into(),
            owned: false,
        });
        assert_eq!(
            decide(&host, InstallRuntime::Tmux, false).unwrap_err(),
            Refusal::ManagedOutside
        );
        host.tmux[0].owned = true;
        assert_eq!(
            decide(&host, InstallRuntime::Tmux, true).unwrap_err(),
            Refusal::AlreadyInstalled
        );
        // A packaged tmux the inventory does not list is a half-installed package to complete.
        assert!(decide(&host, InstallRuntime::Tmux, false).is_ok());
        // One manual copy among packaged ones still counts as manual.
        host.tmux.push(TmuxCopy {
            path: "/usr/local/bin/tmux".into(),
            owned: false,
        });
        assert_eq!(
            decide(&host, InstallRuntime::Tmux, false).unwrap_err(),
            Refusal::ManagedOutside
        );
    }

    #[test]
    fn herdr_core_has_no_method_on_any_host() {
        let host = facts(
            Os::Linux,
            0,
            Sudo::None,
            &[(PackageManager::Apt, "/usr/bin/apt-get")],
        );
        assert_eq!(
            decide(&host, InstallRuntime::HerdrCore, false).unwrap_err(),
            Refusal::HerdrUnsupported
        );
    }

    /// Runs the real scripts against stub programs, with only the stubs and a few plain tools
    /// on `PATH`. Nothing here reads or changes the machine's own package database.
    #[cfg(unix)]
    struct Sandbox {
        dir: std::path::PathBuf,
        /// The script keeps its own fixed directories (`/usr/bin /bin /usr/sbin /sbin`, under the
        /// sandbox root) instead of the one directory of copies the other tests use.
        fixed: bool,
    }

    #[cfg(unix)]
    impl Sandbox {
        fn new(name: &str) -> Self {
            static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
            let unique = NEXT.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let dir = std::env::temp_dir().join(format!(
                "tauminus-facts-{}-{unique}-{name}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(dir.join("bt/bin")).unwrap();
            std::fs::create_dir_all(dir.join("path")).unwrap();
            std::fs::create_dir_all(dir.join("home")).unwrap();
            for tool in [
                "id",
                "uname",
                "grep",
                "awk",
                "cut",
                "sed",
                "head",
                "md5sum",
                "sha256sum",
                "find",
                "readlink",
                "ls",
                "mkfifo",
                "rm",
                "env",
            ] {
                let found = ["/usr/bin", "/bin"]
                    .iter()
                    .map(|d| std::path::Path::new(d).join(tool))
                    .find(|p| p.exists())
                    .unwrap_or_else(|| panic!("{tool} is missing on this machine"));
                // A copy, not a link: the read takes a tool only as a real file in a fixed place.
                std::fs::copy(found, dir.join("bt/bin").join(tool)).unwrap();
            }
            Self { dir, fixed: false }
        }

        /// A sandbox whose tools are in the fixed system directories of the script, as on a host:
        /// `usr/bin` holds the copies, closed to a group and to anyone, and nothing is in `bt`.
        fn fixed(name: &str) -> Self {
            let mut box_ = Self::new(name);
            let usr = box_.dir.join("usr/bin");
            std::fs::create_dir_all(&usr).unwrap();
            for entry in std::fs::read_dir(box_.dir.join("bt/bin")).unwrap() {
                let entry = entry.unwrap();
                std::fs::rename(entry.path(), usr.join(entry.file_name())).unwrap();
            }
            box_.fixed = true;
            box_
        }

        /// The `PATH` the sandbox gives a script: a directory a test may plant programs in, first,
        /// then the one that holds the tools and stubs.
        fn path_var(&self) -> std::ffi::OsString {
            std::env::join_paths([self.dir.join("path"), self.dir.join("bt/bin")]).unwrap()
        }

        /// A program in the first directory of `PATH`, where the read never looks for one.
        fn plant(&self, name: &str, body: &str) -> String {
            use std::os::unix::fs::PermissionsExt;
            let path = self.dir.join("path").join(name);
            std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            path.to_str().unwrap().to_owned()
        }

        fn stub(&self, name: &str, body: &str) -> String {
            use std::os::unix::fs::PermissionsExt;
            let path = self
                .dir
                .join(if self.fixed { "usr/bin" } else { "bt/bin" })
                .join(name);
            std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            path.to_str().unwrap().to_owned()
        }

        fn run(&self, script: &str) -> String {
            self.run_with(script, &[])
        }

        #[expect(
            clippy::disallowed_methods,
            reason = "a test runs a fixed script once, with no async runtime to block"
        )]
        fn run_with(&self, script: &str, args: &[&str]) -> String {
            use std::os::unix::fs::MetadataExt;
            // The read looks for the manager and sudo under a root prefix, and trusts files owned
            // by the account that made them: the sandbox is not root's.
            let owner = std::fs::metadata(&self.dir).unwrap().uid();
            let mut script = script
                .replacen("T=''", &format!("T='{}'", self.dir.display()), 1)
                .replacen("U=0", &format!("U={owner}"), 1);
            if !self.fixed {
                script = script.replacen(BOOT_DIRS, "BD='/bt/bin'", 1);
            }
            let out = std::process::Command::new("/bin/sh")
                .arg("-c")
                .arg(script)
                .args(args)
                .env_clear()
                .env("PATH", self.path_var())
                .env("HOME", self.dir.join("home"))
                .output()
                .unwrap();
            // The pid a step announces is the run's business, not what the tests compare.
            String::from_utf8(out.stdout)
                .unwrap()
                .split_inclusive('\n')
                .filter(|line| !line.starts_with("tauminus-marker "))
                .collect()
        }

        /// The answer of an idle check: what is between its frame lines.
        fn idle(&self, script: &str) -> String {
            self.idle_of(script, &[])
        }

        /// The check of `script` as the loader would run it: after `$0`, the absolute path of the
        /// sandbox's `ps`, `awk` and `id`, then the words of the check, which
        /// `args` gives as `$0`, the token, the programs and the two halves of the step token.
        fn idle_of(&self, script: &str, args: &[&str]) -> String {
            let tool = |name: &str| {
                self.dir
                    .join("bt/bin")
                    .join(name)
                    .to_str()
                    .unwrap()
                    .to_owned()
            };
            let zero = args.first().copied().unwrap_or("tauminus");
            let rest: Vec<&str> = args.iter().skip(1).copied().collect();
            let mut full: Vec<String> = vec![zero.to_owned(), tool("ps"), tool("awk"), tool("id")];
            full.extend(rest.iter().map(|w| (*w).to_owned()));
            let refs: Vec<&str> = full.iter().map(String::as_str).collect();
            self.idle_raw(script, &refs)
        }

        fn idle_raw(&self, script: &str, args: &[&str]) -> String {
            let out = self.run_with(script, args);
            let lines: Vec<&str> = out.lines().collect();
            let end = lines
                .iter()
                .position(|l| l.starts_with("tauminus-end "))
                .unwrap_or(0);
            lines
                .get(1..end)
                .map(|inside| inside.join("\n"))
                .unwrap_or_default()
        }
    }

    #[cfg(unix)]
    impl Drop for Sandbox {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    /// What a manager's records and checks say about the tmux path.
    #[cfg(unix)]
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Evidence {
        /// A recorded checksum for the path, and the file matches it.
        Positive,
        /// A recorded checksum for the path, and the file differs: it was replaced.
        Replaced,
        /// The package carries no checksum record at all, though the file is its own.
        NoRecord,
        /// The record exists but does not mention this path.
        PathNotListed,
        /// The tools print nothing and fail.
        ToolsFail,
    }

    #[cfg(unix)]
    const EVIDENCE: [Evidence; 5] = [
        Evidence::Positive,
        Evidence::Replaced,
        Evidence::NoRecord,
        Evidence::PathNotListed,
        Evidence::ToolsFail,
    ];

    /// The digest `tool` prints for `file`, through the sandbox's own tools.
    #[cfg(unix)]
    fn digest_of(box_: &Sandbox, tool: &str, file: &str) -> String {
        box_.run(&format!("{tool} {file} | cut -d ' ' -f1"))
            .trim()
            .to_owned()
    }

    /// Installs the stubs of `manager` that claim `tmux`, answering as `evidence` says. A
    /// manager the code has no positive check for (apk, port) answers as a database that names
    /// the package and a verification that passes, which still never proves the file.
    #[cfg(unix)]
    fn install_manager(box_: &Sandbox, manager: &str, tmux: &str, evidence: Evidence) {
        let other = "/some/other/file";
        let wrong = "0".repeat(32);
        match manager {
            "dpkg" => {
                box_.stub(
                    "dpkg",
                    "case \"$1\" in -S) echo \"tmux: $2\";; esac; exit 0",
                );
                let good = digest_of(box_, "md5sum", tmux);
                let listed = match evidence {
                    Evidence::Positive => format!("{good}  {}", tmux.trim_start_matches('/')),
                    Evidence::Replaced => format!("{wrong}  {}", tmux.trim_start_matches('/')),
                    _ => format!("{good}  {}", other.trim_start_matches('/')),
                };
                let file = box_.dir.join("md5sums");
                std::fs::write(&file, format!("{listed}\n")).unwrap();
                let control = match evidence {
                    Evidence::NoRecord => String::new(),
                    Evidence::ToolsFail => "exit 1".to_owned(),
                    _ => format!("echo {}", file.display()),
                };
                box_.stub(
                    "dpkg-query",
                    &format!("case \"$1\" in --control-path) {control};; esac; exit 0"),
                );
            }
            "rpm" => {
                let (header, verify) = match evidence {
                    Evidence::Positive => {
                        (format!("{tmux}\\t3f2a"), format!(".........    {tmux}"))
                    }
                    Evidence::Replaced => {
                        (format!("{tmux}\\t3f2a"), format!("S.5....T.    {tmux}"))
                    }
                    // Nothing recorded for the path, though the verification shows it clean.
                    Evidence::NoRecord => (format!("{tmux}\\t"), format!(".........    {tmux}")),
                    Evidence::PathNotListed => {
                        (format!("{other}\\t3f2a"), format!(".........    {other}"))
                    }
                    Evidence::ToolsFail => (String::new(), String::new()),
                };
                let fail = if evidence == Evidence::ToolsFail {
                    "exit 1"
                } else {
                    "true"
                };
                box_.stub(
                    "rpm",
                    &format!(
                        "case \"$1\" in -qf) if [ \"$2\" = --qf ]; then {fail}; printf '{header}\\n'; fi;; -Vvf) {fail}; printf '{verify}\\n';; esac; exit 0"
                    ),
                );
            }
            "pacman" => {
                let (out, code) = match evidence {
                    Evidence::Positive => ("tmux: 100 total files, 0 altered files".to_owned(), 0),
                    Evidence::Replaced => ("tmux: 100 total files, 1 altered files".to_owned(), 1),
                    Evidence::NoRecord => (
                        "warning: tmux: no mtree file\\ntmux: 100 total files, 0 altered files"
                            .to_owned(),
                        0,
                    ),
                    Evidence::PathNotListed => (String::new(), 0),
                    Evidence::ToolsFail => (String::new(), 1),
                };
                box_.stub(
                    "pacman",
                    &format!(
                        "case \"$1\" in -Qo) echo \"$2 is owned by tmux 3.3\";; -Qoq) echo tmux;; -Qkk) printf '{out}\\n'; exit {code};; esac; exit 0"
                    ),
                );
            }
            "apk" => {
                box_.stub(
                    "apk",
                    "case \"$1\" in info) echo \"$3 is owned by tmux-3.3a-r0\";; esac; exit 0",
                );
            }
            "port" => {
                box_.stub(
                    "port",
                    "case \"$1\" in provides) echo \"$2 is provided by: tmux\";; esac; exit 0",
                );
            }
            other => panic!("{other}"),
        }
    }

    #[cfg(unix)]
    fn tmux_record(manager: &str, evidence: Evidence) -> (Option<HostFacts>, String) {
        let box_ = Sandbox::new(&format!("{manager}-{evidence:?}"));
        let tmux = box_.stub("tmux", "exit 0");
        install_manager(&box_, manager, &tmux, evidence);
        let output = box_.run(&sandboxed(&script()));
        let record = output
            .lines()
            .find(|l| l.starts_with("tmux\t") && l.contains(&tmux))
            .unwrap_or_else(|| panic!("no tmux record in {output:?}"))
            .rsplit('\t')
            .next()
            .unwrap()
            .to_owned();
        (parse(output.as_bytes()), record)
    }

    /// The managers with a positive check. The others (apk, port) have none here.
    #[cfg(unix)]
    const CHECKED: [&str; 3] = ["dpkg", "rpm", "pacman"];

    #[cfg(unix)]
    #[test]
    fn only_affirmative_checksum_evidence_for_the_path_makes_a_package_copy_owned() {
        for manager in CHECKED {
            for evidence in EVIDENCE {
                let (_, record) = tmux_record(manager, evidence);
                let want = if evidence == Evidence::Positive {
                    "owned"
                } else {
                    "manual"
                };
                assert_eq!(record, want, "{manager} {evidence:?}");
            }
        }
        // A manager with no way to produce positive evidence never owns a copy.
        for manager in ["apk", "port"] {
            let (_, record) = tmux_record(manager, Evidence::Positive);
            assert_eq!(record, "manual", "{manager}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_package_path_without_affirmative_evidence_is_never_offered_a_repair() {
        for manager in CHECKED.into_iter().chain(["apk", "port"]) {
            for evidence in EVIDENCE {
                let (facts, _) = tmux_record(manager, evidence);
                let mut facts = facts
                    .unwrap_or_else(|| panic!("{manager} {evidence:?}: the read did not parse"));
                // The managers that are stubs by name were found by the read; the others (dpkg and
                // rpm) need the front-end manager of their family.
                if facts.managers.is_empty() {
                    facts
                        .managers
                        .push((PackageManager::Apt, "/usr/bin/apt-get".into()));
                }
                facts.sudo = Sudo::Passwordless;
                facts.sudo_path = Some("/usr/bin/sudo".into());
                facts.env_path = Some("/usr/bin/env".into());
                facts.true_path = Some("/usr/bin/true".into());
                // The inventory does not list a tmux (`known` false): the stale case, where a
                // repair is offered only for a copy the manager owns and the file still matches.
                let decided = decide(&facts, InstallRuntime::Tmux, false);
                if evidence == Evidence::Positive && CHECKED.contains(&manager) {
                    assert!(
                        decided.is_ok(),
                        "{manager}: a clean file offers the repair: {decided:?}"
                    );
                } else {
                    assert_eq!(
                        decided.unwrap_err(),
                        Refusal::ManagedOutside,
                        "{manager} {evidence:?}"
                    );
                }
            }
        }
    }

    /// A `ps` stub. `procps` answers the headerless forms (separate `-o user= -o pid= -o comm=`
    /// and the comma form) with `listing`, one `user pid name` row per line, and the older
    /// pid-only and name-only forms with a view that still shows process 1. `freebsd` answers
    /// the separate form the same way and reads the comma form as ONE column with a custom
    /// header, as a BSD `ps` does. `busybox` refuses the headerless forms and answers the plain
    /// one (a header, then `listing`). `fails` exits 1 with no output.
    #[cfg(unix)]
    fn ps_stub(box_: &Sandbox, kind: &str, listing: &str) {
        let rows = listing.replace('\n', "\\n");
        let first_column = listing
            .lines()
            .filter_map(|l| l.split_whitespace().next())
            .collect::<Vec<_>>()
            .join("\\n");
        let separate = "*user=\\ -o\\ pid=\\ -o\\ comm=*";
        let body = match kind {
            "procps" => format!(
                "case \"$*\" in {separate}|*user=,pid=,comm=*) printf '{rows}\\n';; *pid=*) printf '    1\\n  500\\n';; *comm=*) printf 'sh\\nps\\n';; *) exit 1;; esac"
            ),
            "freebsd" => format!(
                "case \"$*\" in {separate}) printf '{rows}\\n';; *user=,pid=,comm=*) printf ',pid=,comm=\\n{first_column}\\n';; *) exit 1;; esac"
            ),
            "busybox" => format!(
                "case \"$*\" in *user,pid,comm*) printf 'USER  PID COMMAND\\n{rows}\\n';; *) exit 1;; esac"
            ),
            "fails" => "exit 1".to_owned(),
            other => panic!("{other}"),
        };
        box_.stub("ps", &body);
    }

    /// The name of the account the sandbox runs as.
    #[cfg(unix)]
    fn account(box_: &Sandbox) -> String {
        box_.run("id -un").trim().to_owned()
    }

    #[cfg(unix)]
    #[test]
    fn a_stop_check_reads_idle_or_busy_only_from_a_listing_that_reaches_the_installer() {
        for kind in ["procps", "freebsd", "busybox"] {
            // A root installer: root's processes are in view.
            let seen = "root 1 init\nroot 20 sh\nweb 500 sh";
            let busy = "root 1 init\nroot 20 /sbin/apk\nweb 500 sh";
            for (listing, want) in [(seen, "idle"), (busy, "busy")] {
                let b = Sandbox::new(&format!("ps-{kind}-root-{want}"));
                ps_stub(&b, kind, listing);
                assert_eq!(
                    b.idle(&idle_script(true)).trim(),
                    want,
                    "{kind} root {want}"
                );
            }
            // An installer that ran as the account: the account's own processes are in view.
            for (name, want) in [("sh", "idle"), ("make", "idle"), ("apk", "busy")] {
                let b = Sandbox::new(&format!("ps-{kind}-own-{name}"));
                let me = account(&b);
                ps_stub(
                    &b,
                    kind,
                    &format!("root 1 init\n{me} 500 {name}\n{me} 501 ps"),
                );
                assert_eq!(
                    b.idle(&idle_script(false)).trim(),
                    want,
                    "{kind} own {name}"
                );
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_freebsd_listing_reads_idle_and_busy_for_pkg() {
        // The BSD `ps` reads the comma form as one column, so only separate `-o` options work.
        for (listing, want) in [
            ("root 1 init\nroot 20 sh\nweb 500 sh", "idle"),
            ("root 1 init\nroot 20 pkg\nweb 500 sh", "busy"),
        ] {
            let b = Sandbox::new(&format!("ps-freebsd-pkg-{want}"));
            ps_stub(&b, "freebsd", listing);
            assert_eq!(b.idle(&idle_script(true)).trim(), want, "{listing}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_stop_check_that_cannot_see_the_installers_privilege_reads_unknown() {
        for kind in ["procps", "freebsd", "busybox"] {
            // The account owns process 1 (a container with a user-owned init) and hidepid hides
            // every root process: the listing shows process 1 and could not show a root apk.
            let b = Sandbox::new(&format!("ps-{kind}-userinit"));
            let me = account(&b);
            ps_stub(&b, kind, &format!("{me} 1 init\n{me} 500 sh\n{me} 501 ps"));
            let answer = b.idle(&idle_script(true));
            assert_eq!(
                answer.trim(),
                "unknown",
                "{kind} user-owned init: {answer:?}"
            );
            assert_eq!(parse_idle(answer.as_bytes()), None);
            // Root only in view, for an installer that ran as the account.
            let b = Sandbox::new(&format!("ps-{kind}-rootonly"));
            ps_stub(&b, kind, "root 1 init\nroot 20 sh");
            assert_eq!(
                b.idle(&idle_script(false)).trim(),
                "unknown",
                "{kind} root only"
            );
            // Shapes that are not a listing: a nameless row, a pid that is not a number, no rows.
            for (name, rows) in [
                ("nameless", "root 1\nroot 20 sh"),
                ("pid", "root one init"),
                ("empty", ""),
            ] {
                let b = Sandbox::new(&format!("ps-{kind}-{name}"));
                ps_stub(&b, kind, rows);
                assert_eq!(
                    b.idle(&idle_script(true)).trim(),
                    "unknown",
                    "{kind} {name}"
                );
            }
        }
        // A ps that errors, and no ps at all.
        let fails = Sandbox::new("ps-fails");
        ps_stub(&fails, "fails", "");
        assert_eq!(fails.idle(&idle_script(true)).trim(), "unknown");
        let none = Sandbox::new("ps-none");
        assert_eq!(none.idle(&idle_script(true)).trim(), "unknown");
    }

    /// The script without the two absolute places packages put tmux in (`/usr/bin`, `/bin`): a
    /// sandbox test must not see the tmux of the machine it runs on. The place list is checked
    /// on its own, so the production text still names them.
    #[cfg(unix)]
    fn sandboxed(script: &str) -> String {
        assert!(script.contains("/usr/bin/tmux /bin/tmux "));
        script.replacen("/usr/bin/tmux /bin/tmux ", "", 1)
    }

    /// Runs the guarded step script with `words` as the step, in a subshell, and answers what it
    /// printed and its exit status.
    #[cfg(unix)]
    fn guarded_run(box_: &Sandbox, words: &str) -> (String, i32) {
        guarded_run_with(box_, words, None, None)
    }

    /// The `PATH` the sandbox's plan would approve: what the bootstrap derives from its host now.
    #[cfg(unix)]
    fn approved_path(box_: &Sandbox) -> String {
        box_.run(&format!(
            "{BOOTSTRAP_SH}\nbootstrap_ok >/dev/null 2>&1; printf '%s' \"$PRIV_PATH\""
        ))
    }

    /// As [`guarded_run`], with the account's `PATH` the guard discovers copies through
    /// (`oldpath`) and the `PATH` the approved words carry (`approved`, else the host's now). The
    /// words are the approved command's: `<env> -i PATH=<approved> <words>`.
    #[cfg(unix)]
    fn guarded_run_with(
        box_: &Sandbox,
        words: &str,
        oldpath: Option<&str>,
        approved: Option<&str>,
    ) -> (String, i32) {
        guarded_run_full(box_, words, oldpath, approved, None)
    }

    /// As [`guarded_run_with`], with the privilege prefix: `sudo` is the name of a stub of the
    /// sandbox that the plan approved as its `sudo` (whatever it is called), and the words begin
    /// with its path and `-n`. `None` is a plan with no prefix (an account that is root).
    #[cfg(unix)]
    fn guarded_run_full(
        box_: &Sandbox,
        words: &str,
        oldpath: Option<&str>,
        approved: Option<&str>,
        sudo: Option<&str>,
    ) -> (String, i32) {
        guarded_run_declared(box_, words, oldpath, approved, sudo, None)
    }

    /// As [`guarded_run_full`], with `declared` as the approved prefix the guard is told
    /// (`TAUMINUS_ELEVATE`) when it differs from what the words carry.
    #[cfg(unix)]
    fn guarded_run_declared(
        box_: &Sandbox,
        words: &str,
        oldpath: Option<&str>,
        approved: Option<&str>,
        sudo: Option<&str>,
        declared: Option<&str>,
    ) -> (String, i32) {
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let script = sandboxed(&guarded_step_script());
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        // The step shell takes its fifo tools from the environment and its token from `$0`.
        let tools = if box_.fixed {
            box_.dir.join("usr/bin")
        } else {
            box_.dir.join("bt/bin")
        };
        // A word that names a stub of the sandbox is its absolute path, as the words of a plan are.
        let words: String = words
            .split(' ')
            .map(|w| {
                let stub = tools.join(w);
                if stub.exists() {
                    stub.display().to_string()
                } else {
                    w.to_owned()
                }
            })
            .collect::<Vec<_>>()
            .join(" ");
        let approved = approved.map_or_else(|| approved_path(box_), str::to_owned);
        let old = oldpath.map_or(String::new(), |p| {
            format!("TAUMINUS_OLDPATH='{p}'; export TAUMINUS_OLDPATH; ")
        });
        let (elevate, prefix) = sudo.map_or_else(
            || ("none".to_owned(), String::new()),
            |name| {
                let path = tools.join(name).display().to_string();
                (path.clone(), format!("{path} -n "))
            },
        );
        let elevate = declared.map_or(elevate, str::to_owned);
        let text = format!(
            "{old}TAUMINUS_MKFIFO={m}; TAUMINUS_RM={r}; TAUMINUS_ELEVATE={elevate}; export TAUMINUS_MKFIFO TAUMINUS_RM TAUMINUS_ELEVATE; ( set -- {prefix}{env} -i PATH={approved} {words}; {script} ); echo rc=$?",
            m = tools.join("mkfifo").display(),
            r = tools.join("rm").display(),
            env = tools.join("env").display()
        );
        let token = format!("tauminus-step-sbx{}-{n}", std::process::id());
        let out = box_.run_with(&text, &[token.as_str()]);
        let (text, rc) = out.rsplit_once("rc=").unwrap();
        (text.to_owned(), rc.trim().parse().unwrap())
    }

    #[cfg(unix)]
    #[test]
    fn a_writing_step_runs_only_when_no_tmux_on_the_host_is_a_manual_copy() {
        // No tmux at all: the step runs.
        let none = Sandbox::new("guard-none");
        none.stub("ran", "echo ran");
        assert_eq!(guarded_run(&none, "ran"), ("ran\n".to_owned(), 0));
        // A tmux the package manager owns and whose file matches: the step runs.
        for manager in CHECKED {
            let owned = Sandbox::new(&format!("guard-owned-{manager}"));
            owned.stub("ran", "echo ran");
            let tmux = owned.stub("tmux", "exit 0");
            install_manager(&owned, manager, &tmux, Evidence::Positive);
            assert_eq!(
                guarded_run(&owned, "ran"),
                ("ran\n".to_owned(), 0),
                "{manager}"
            );
        }
        // A tmux that appeared outside any manager, or that replaced the packaged file, or whose
        // evidence is missing: the step does not run and the exit says why.
        for manager in CHECKED {
            for evidence in EVIDENCE {
                if evidence == Evidence::Positive {
                    continue;
                }
                let box_ = Sandbox::new(&format!("guard-{manager}-{evidence:?}"));
                box_.stub("ran", "echo ran");
                let tmux = box_.stub("tmux", "exit 0");
                install_manager(&box_, manager, &tmux, evidence);
                let (text, rc) = guarded_run(&box_, "ran");
                assert_eq!(rc, MANAGED_OUTSIDE_EXIT, "{manager} {evidence:?}");
                assert!(!text.contains("ran\n") && text.contains("tauminus-managed-outside"));
            }
        }
        let manual = Sandbox::new("guard-manual");
        manual.stub("ran", "echo ran");
        std::fs::create_dir_all(manual.dir.join("home/.local/bin")).unwrap();
        let path = manual.dir.join("home/.local/bin/tmux");
        std::fs::write(&path, "#!/bin/sh\nexit 0\n").unwrap();
        std::os::unix::fs::PermissionsExt::set_mode(
            &mut std::fs::metadata(&path).unwrap().permissions(),
            0o755,
        );
        std::fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o755))
            .unwrap();
        let (text, rc) = guarded_run(&manual, "ran");
        assert_eq!(rc, MANAGED_OUTSIDE_EXIT);
        assert!(!text.contains("ran\n"));
    }

    /// A file at `$HOME/.local/bin/tmux` with `mode`, which this account may or may not be able to
    /// run or read.
    #[cfg(unix)]
    fn tmux_with_mode(box_: &Sandbox, mode: u32) -> std::path::PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let dir = box_.dir.join("home/.local/bin");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("tmux");
        std::fs::write(&path, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
        path
    }

    #[cfg(unix)]
    #[test]
    fn a_tmux_this_account_cannot_run_or_read_still_stops_a_writing_step() {
        // Root-only files (0700, 0600, 0000) that a login account cannot execute: they exist, so
        // the step does not run and nothing is overwritten.
        for mode in [0o700, 0o600, 0o000] {
            let b = Sandbox::new(&format!("guard-mode-{mode:o}"));
            b.stub("ran", "echo ran");
            let path = tmux_with_mode(&b, mode);
            let (text, rc) = guarded_run(&b, "ran");
            assert_eq!(rc, MANAGED_OUTSIDE_EXIT, "mode {mode:o}: {text:?}");
            assert!(!text.contains("ran\n"), "mode {mode:o}");
            // A symlink that points nowhere is a path a package would replace as well.
            std::fs::remove_file(&path).unwrap();
            std::os::unix::fs::symlink(b.dir.join("missing"), &path).unwrap();
            let dangling = guarded_run(&b, "ran");
            assert_eq!(
                dangling.1, MANAGED_OUTSIDE_EXIT,
                "dangling link {dangling:?}"
            );
        }
        // The facts read lists it as a manual copy too, so no plan is offered.
        let b = Sandbox::new("facts-mode-0700");
        tmux_with_mode(&b, 0o700);
        let output = b.run(&sandboxed(&script()));
        let facts = parse(output.as_bytes()).unwrap_or_else(|| panic!("{output:?}"));
        assert_eq!(facts.tmux.len(), 1);
        assert!(!facts.tmux[0].owned);
    }

    /// A packaged tmux under two spellings, the way merged-/usr Debian has `/bin/tmux` and
    /// `/usr/bin/tmux` (here `$HOME/bin` and `$HOME/.local/bin`, two of the places the scripts
    /// look in). `real` is the directory that holds the file, and `link` the other spelling of it:
    /// a link to `real`. `recorded` is the one spelling the package database knows.
    #[cfg(unix)]
    fn aliased_tmux(name: &str, real: &str, link: &str, recorded: &str) -> Sandbox {
        let b = Sandbox::new(name);
        b.stub("ran", "echo ran");
        let home = b.dir.join("home");
        std::fs::create_dir_all(home.join(real)).unwrap();
        std::fs::create_dir_all(home.join(link).parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(home.join(real), home.join(link)).unwrap();
        let file = home.join(real).join("tmux");
        std::fs::write(&file, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&file, std::os::unix::fs::PermissionsExt::from_mode(0o755))
            .unwrap();
        // The database lists only `recorded`: it answers `dpkg -S` for that spelling alone.
        let recorded_path = home.join(recorded).join("tmux");
        let good = digest_of(&b, "md5sum", file.to_str().unwrap());
        let md5s = b.dir.join("md5sums");
        std::fs::write(
            &md5s,
            format!(
                "{good}  {}\n",
                recorded_path.to_str().unwrap().trim_start_matches('/')
            ),
        )
        .unwrap();
        b.stub(
            "dpkg",
            &format!(
                "case \"$1\" in -S) [ \"$2\" = {p} ] && {{ echo \"tmux: $2\"; exit 0; }}; exit 1;; esac; exit 0",
                p = recorded_path.display()
            ),
        );
        b.stub(
            "dpkg-query",
            &format!(
                "case \"$1\" in --control-path) echo {};; esac; exit 0",
                md5s.display()
            ),
        );
        b
    }

    #[cfg(unix)]
    #[test]
    fn a_packaged_tmux_with_two_directory_spellings_is_one_owned_file() {
        // Merged /usr: `bin` is a link to `.local/bin`, or the other way round, and the database
        // knows one spelling. Whichever the scripts meet first, the one file is owned.
        for (real, link, recorded, name) in [
            (".local/bin", "bin", ".local/bin", "recorded-real"),
            (".local/bin", "bin", "bin", "recorded-link"),
            ("bin", ".local/bin", "bin", "recorded-real-2"),
            ("bin", ".local/bin", ".local/bin", "recorded-link-2"),
        ] {
            let b = aliased_tmux(&format!("alias-{name}"), real, link, recorded);
            let (text, rc) = guarded_run(&b, "ran");
            assert_eq!(
                (text.as_str(), rc),
                ("ran\n", 0),
                "{name}: a retry after a partial install"
            );
            // The read lists the one file once, as owned, so a repair is offered.
            let output = b.run(&sandboxed(&script()));
            let facts = parse(output.as_bytes()).unwrap_or_else(|| panic!("{output:?}"));
            assert_eq!(facts.tmux.len(), 1, "{name}: {output:?}");
            assert!(facts.tmux[0].owned, "{name}");
        }
    }

    /// Runs the facts script with `$HOME/.local/bin` on `PATH`, so `command -v tmux` finds the
    /// same path that the fixed list names too.
    #[cfg(unix)]
    fn facts_with_home_bin_on_path(b: &Sandbox) -> (String, Option<HostFacts>) {
        let script = format!("PATH=\"$PATH:$HOME/.local/bin\"; {}", sandboxed(&script()));
        let output = b.run(&script);
        let parsed = parse(output.as_bytes());
        (output, parsed)
    }

    #[cfg(unix)]
    #[test]
    fn a_packaged_path_the_shell_and_the_fixed_list_both_name_is_one_fact() {
        // Merged layout: the file has two spellings and the shell finds one of them.
        let b = aliased_tmux("dup-merged", ".local/bin", "bin", ".local/bin");
        let (output, facts) = facts_with_home_bin_on_path(&b);
        let facts = facts.unwrap_or_else(|| panic!("merged: {output:?}"));
        assert_eq!(facts.tmux.len(), 1, "{output:?}");
        assert!(facts.tmux[0].owned);
        assert_eq!(
            output.lines().filter(|l| l.starts_with("tmux\t")).count(),
            1,
            "{output:?}"
        );
        // Split layout: one file at one path, found by the shell and named by the list.
        let b = Sandbox::new("dup-split");
        let home = b.dir.join("home");
        std::fs::create_dir_all(home.join(".local/bin")).unwrap();
        let file = home.join(".local/bin/tmux");
        std::fs::write(&file, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&file, std::os::unix::fs::PermissionsExt::from_mode(0o755))
            .unwrap();
        let good = digest_of(&b, "md5sum", file.to_str().unwrap());
        let md5s = b.dir.join("md5sums");
        std::fs::write(
            &md5s,
            format!(
                "{good}  {}\n",
                file.to_str().unwrap().trim_start_matches('/')
            ),
        )
        .unwrap();
        b.stub(
            "dpkg",
            &format!(
                "case \"$1\" in -S) [ \"$2\" = {p} ] && {{ echo \"tmux: $2\"; exit 0; }}; exit 1;; esac; exit 0",
                p = file.display()
            ),
        );
        b.stub(
            "dpkg-query",
            &format!(
                "case \"$1\" in --control-path) echo {};; esac; exit 0",
                md5s.display()
            ),
        );
        let (output, facts) = facts_with_home_bin_on_path(&b);
        let facts = facts.unwrap_or_else(|| panic!("split: {output:?}"));
        assert_eq!(facts.tmux.len(), 1, "{output:?}");
        assert!(facts.tmux[0].owned);
        assert_eq!(
            output.lines().filter(|l| l.starts_with("tmux\t")).count(),
            1,
            "{output:?}"
        );
    }

    #[test]
    fn an_identical_duplicate_fact_collapses_and_a_conflicting_one_fails_the_read() {
        let base = "uid\t1000\t\nuser\tdeploy\t\nos\tLinux\t\nsudo\tyes\t\n";
        let same = format!("{base}tmux\t/usr/bin/tmux\towned\ntmux\t/usr/bin/tmux\towned\n");
        let parsed = parse(same.as_bytes()).expect("an identical duplicate is tolerated");
        assert_eq!(parsed.tmux.len(), 1);
        assert!(parsed.tmux[0].owned);
        // The same path with two verdicts is not a read to trust, either order.
        for pair in [("owned", "manual"), ("manual", "owned")] {
            let text = format!(
                "{base}tmux\t/usr/bin/tmux\t{}\ntmux\t/usr/bin/tmux\t{}\n",
                pair.0, pair.1
            );
            assert!(parse(text.as_bytes()).is_none(), "{pair:?}");
        }
        // Two different paths stay two facts.
        let two = format!("{base}tmux\t/usr/bin/tmux\towned\ntmux\t/bin/tmux\towned\n");
        assert_eq!(parse(two.as_bytes()).unwrap().tmux.len(), 2);
    }

    /// A packaged tmux at `$HOME/.local/bin/tmux`, found first through a `PATH` directory whose
    /// name holds the text of another place as a whole word (a link to it), and a different,
    /// manual tmux at that other place. `other` names the manual copy's file, which the place
    /// `/usr/local/bin/tmux` of the scripts is moved to. Returns the sandbox, the `PATH` directory
    /// and the manual copy's path.
    #[cfg(unix)]
    fn packaged_alias_beside_a_manual_copy(name: &str, other: &str) -> (Sandbox, String, String) {
        let b = Sandbox::new(name);
        b.stub("ran", "echo ran");
        let manual = format!("{}/{other}", b.dir.display());
        std::fs::create_dir_all(std::path::Path::new(&manual).parent().unwrap()).unwrap();
        std::fs::write(&manual, "#!/bin/sh\n# manual\n").unwrap();
        std::fs::set_permissions(&manual, std::os::unix::fs::PermissionsExt::from_mode(0o755))
            .unwrap();
        // The packaged file, recorded by the package manager under its own spelling.
        let home = b.dir.join("home/.local/bin");
        std::fs::create_dir_all(&home).unwrap();
        let packaged = home.join("tmux");
        std::fs::write(&packaged, "#!/bin/sh\n# packaged\n").unwrap();
        std::fs::set_permissions(
            &packaged,
            std::os::unix::fs::PermissionsExt::from_mode(0o755),
        )
        .unwrap();
        let good = digest_of(&b, "md5sum", packaged.to_str().unwrap());
        let md5s = b.dir.join("md5sums");
        std::fs::write(
            &md5s,
            format!(
                "{good}  {}\n",
                packaged.to_str().unwrap().trim_start_matches('/')
            ),
        )
        .unwrap();
        b.stub(
            "dpkg",
            &format!(
                "case \"$1\" in -S) [ \"$2\" = {p} ] && {{ echo \"tmux: $2\"; exit 0; }}; exit 1;; esac; exit 0",
                p = packaged.display()
            ),
        );
        b.stub(
            "dpkg-query",
            &format!(
                "case \"$1\" in --control-path) echo {};; esac; exit 0",
                md5s.display()
            ),
        );
        // A link to it from a directory called `p <manual path> q`: its path holds ` <manual
        // path> ` between two spaces, and the shell finds it first.
        let dir = format!("{}/p {manual} q", b.dir.display());
        std::fs::create_dir_all(&dir).unwrap();
        std::os::unix::fs::symlink(&packaged, format!("{dir}/tmux")).unwrap();
        (b, dir, manual)
    }

    #[cfg(unix)]
    #[test]
    fn a_path_that_holds_another_as_text_never_hides_a_distinct_manual_copy() {
        for (name, other) in [("plain", "m/tmux"), ("glob", "m/t*x"), ("quote", "m/it's")] {
            let (b, dir, manual) =
                packaged_alias_beside_a_manual_copy(&format!("substring-{name}"), other);
            // The guard, with one fixed place moved to the manual copy and the link's directory
            // on `PATH`.
            let quoted = format!("'{}'", manual.replace('\'', "'\\''"));
            let guard =
                sandboxed(&guarded_step_script()).replacen("/usr/local/bin/tmux", &quoted, 1);
            let words = format!(
                "{}/bt/bin/env -i PATH={} {}/bt/bin/ran",
                b.dir.display(),
                approved_path(&b),
                b.dir.display()
            );
            let out = b.run(&format!(
                "PATH=\"$PATH:{dir}\"; TAUMINUS_ELEVATE=none; export TAUMINUS_ELEVATE; ( set -- {words}; {guard} ); echo rc=$?"
            ));
            let (text, rc) = out.rsplit_once("rc=").unwrap();
            assert_eq!(
                rc.trim(),
                MANAGED_OUTSIDE_EXIT.to_string(),
                "{name}: {text:?}"
            );
            assert!(!text.contains("ran\n"), "{name}");
            // Without the manual copy the link's path still has spaces in it: a path that could
            // forge a record is never printed or compared, and the host is refused as for a copy
            // no manager owns, for the packaged file and the manual one alike.
            std::fs::remove_file(&manual).unwrap();
            let words = format!(
                "{}/bt/bin/env -i PATH={} {}/bt/bin/ran",
                b.dir.display(),
                approved_path(&b),
                b.dir.display()
            );
            let out = b.run(&format!(
                "PATH=\"$PATH:{dir}\"; TAUMINUS_ELEVATE=none; export TAUMINUS_ELEVATE; ( set -- {words}; {guard} ); echo rc=$?"
            ));
            let (text, rc) = out.rsplit_once("rc=").unwrap();
            assert_eq!(
                (text, rc.trim()),
                ("tauminus-managed-outside\n", "97"),
                "{name}: a path with spaces is refused"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_manual_copy_is_still_refused_on_a_merged_or_a_split_usr_host() {
        // Merged: the same file under two spellings, and no package knows either.
        let b = aliased_tmux("alias-manual", ".local/bin", "bin", ".local/bin");
        b.stub("dpkg", "exit 1");
        let (text, rc) = guarded_run(&b, "ran");
        assert_eq!(rc, MANAGED_OUTSIDE_EXIT, "{text:?}");
        assert!(!text.contains("ran\n"));
        // Split: two different files in two real directories. The package owns the first, and a
        // manual copy sits in the second: it is refused.
        let b = Sandbox::new("split-manual");
        b.stub("ran", "echo ran");
        let home = b.dir.join("home");
        for dir in [".local/bin", "bin"] {
            std::fs::create_dir_all(home.join(dir)).unwrap();
            let file = home.join(dir).join("tmux");
            std::fs::write(&file, format!("#!/bin/sh\n# {dir}\n")).unwrap();
            std::fs::set_permissions(&file, std::os::unix::fs::PermissionsExt::from_mode(0o755))
                .unwrap();
        }
        let recorded = home.join(".local/bin/tmux");
        let good = digest_of(&b, "md5sum", recorded.to_str().unwrap());
        let md5s = b.dir.join("md5sums");
        std::fs::write(
            &md5s,
            format!(
                "{good}  {}\n",
                recorded.to_str().unwrap().trim_start_matches('/')
            ),
        )
        .unwrap();
        b.stub(
            "dpkg",
            &format!(
                "case \"$1\" in -S) [ \"$2\" = {p} ] && {{ echo \"tmux: $2\"; exit 0; }}; exit 1;; esac; exit 0",
                p = recorded.display()
            ),
        );
        b.stub(
            "dpkg-query",
            &format!(
                "case \"$1\" in --control-path) echo {};; esac; exit 0",
                md5s.display()
            ),
        );
        let (text, rc) = guarded_run(&b, "ran");
        assert_eq!(rc, MANAGED_OUTSIDE_EXIT, "{text:?}");
        let output = b.run(&sandboxed(&script()));
        let facts = parse(output.as_bytes()).unwrap_or_else(|| panic!("{output:?}"));
        assert_eq!(facts.tmux.len(), 2);
        assert_eq!(facts.tmux.iter().filter(|t| t.owned).count(), 1);
        // And the packaged file alone, on the same split host, runs the step.
        std::fs::remove_file(home.join("bin/tmux")).unwrap();
        assert_eq!(guarded_run(&b, "ran"), ("ran\n".to_owned(), 0));
    }

    #[cfg(unix)]
    #[test]
    fn a_privileged_step_runs_no_command_of_its_own_as_root() {
        // `md5sum` stands for a file only root can read: it refuses unless `sudo` ran it.
        let real = ["/usr/bin/md5sum", "/bin/md5sum"]
            .into_iter()
            .find(|p| std::path::Path::new(p).exists())
            .unwrap();
        let build = |name: &str, root_only: bool| {
            let b = Sandbox::new(name);
            b.stub("ran", "echo ran");
            let tmux = b.stub("tmux", "exit 0");
            install_manager(&b, "dpkg", &tmux, Evidence::Positive);
            if root_only {
                std::fs::remove_file(b.dir.join("bt/bin/md5sum")).unwrap();
                b.stub(
                    "md5sum",
                    &format!("[ \"${{AS_ROOT:-}}\" = 1 ] || {{ echo denied >&2; exit 1; }}; exec {real} \"$@\""),
                );
            }
            let log = b.dir.join("sudo.log");
            b.stub(
                "sudo",
                &format!(
                    "echo \"$*\" >> {}; shift; AS_ROOT=1 exec \"$@\"",
                    log.display()
                ),
            );
            (b, log)
        };
        // A copy the account can read and that checks out: the step runs, and the only command
        // that went through sudo is the planned one.
        let (b, log) = build("guard-readable", false);
        let (text, rc) = guarded_run(&b, "sudo -n ran");
        assert_eq!((text.as_str(), rc), ("ran\n", 0), "readable");
        assert_eq!(
            std::fs::read_to_string(&log).unwrap(),
            format!("-n {}/bt/bin/ran\n", b.dir.display())
        );
        // A copy only root can read gives no evidence without privilege and is refused: no
        // helper ran as root to look at it, and nothing went through sudo at all.
        let (b, log) = build("guard-root-only", true);
        let (text, rc) = guarded_run(&b, "sudo -n ran");
        assert_eq!(rc, MANAGED_OUTSIDE_EXIT, "{text:?}");
        assert_eq!(std::fs::read_to_string(&log).unwrap_or_default(), "");
    }

    #[cfg(unix)]
    #[test]
    fn a_matcher_that_fails_reads_unknown_never_idle() {
        // A matcher that errors (exit 2) must not read as "no manager found".
        let b = Sandbox::new("matcher-fails");
        ps_stub(&b, "procps", "root 1 init\nroot 20 sh");
        std::fs::remove_file(b.dir.join("bt/bin").join("awk")).unwrap();
        b.stub("awk", "exit 2");
        assert_eq!(b.idle(&idle_script(true)).trim(), "unknown");
    }

    /// A shell with no HOME at all (a service account, a bare `env -i`) still reads the host: the
    /// script does not abort on an unset variable.
    #[cfg(unix)]
    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "a test runs a fixed script once, with no async runtime to block"
    )]
    fn a_host_with_no_home_is_still_read() {
        let box_ = Sandbox::new("no-home");
        box_.stub("tmux", "exit 0");
        let out = std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg(sandboxed(&script()))
            .env_clear()
            .env("PATH", box_.path_var())
            .output()
            .unwrap();
        let text = String::from_utf8(out.stdout).unwrap();
        let facts = parse(text.as_bytes()).unwrap_or_else(|| panic!("unreadable: {text:?}"));
        // The loop over the tmux places ran to its end: the stub on PATH was found.
        assert_eq!(facts.tmux.len(), 1, "{text:?}");
    }

    /// Puts an executable at `path` under the sandbox's root, in a directory of mode `dir_mode`.
    #[cfg(unix)]
    fn place(box_: &Sandbox, path: &str, mode: u32, dir_mode: u32) {
        use std::os::unix::fs::PermissionsExt;
        let file = box_.dir.join(path.trim_start_matches('/'));
        let dir = file.parent().unwrap();
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(&file, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(mode)).unwrap();
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(dir_mode)).unwrap();
    }

    #[cfg(unix)]
    fn read_of(box_: &Sandbox) -> HostFacts {
        let output = box_.run(&sandboxed(&script()));
        parse(output.as_bytes()).unwrap_or_else(|| panic!("unreadable: {output:?}"))
    }

    #[cfg(unix)]
    #[test]
    fn apt_policy_is_read_in_the_validated_environment_with_no_writing_command() {
        let box_ = Sandbox::fixed("apt-policy");
        box_.stub("apt-get", "echo unexpected-write >&2; exit 99");
        box_.stub("apt-cache", r#"[ "$*" = "-o Dir::Cache::pkgcache= -o Dir::Cache::srcpkgcache= policy tmux" ] || exit 95
printf 'tmux:\n  Installed: 3.4-1\n  Candidate: 3.4-2\n  Version table:\n     3.4-2 500\n        500 http://deb.debian.org/debian bookworm/main amd64 Packages\n *** 3.4-1 100\n        100 /var/lib/dpkg/status\n'"#);
        box_.stub("dpkg-query", r#"case "$1" in -S) [ "$2" = /usr/bin/tmux ] && echo 'tmux: /usr/bin/tmux';; -W) echo 'installed 3.4-1';; *) exit 1;; esac"#);
        box_.stub("dpkg", r#"[ "$*" = "--compare-versions 3.4-2 gt 3.4-1" ]"#);
        let facts = read_of(&box_);
        assert!(facts.bootstrap_ok);
        assert_eq!(facts.candidate.as_deref(), Some("3.4-2"));
        assert_eq!(facts.installed.as_deref(), Some("3.4-1"));
        assert_eq!(facts.newer, Some(true));
        box_.stub(
            "dpkg-query",
            r#"case "$1" in -S) echo 'other: /usr/bin/tmux';; -W) echo 'installed 3.4-1';; esac"#,
        );
        assert!(
            read_of(&box_).installed.is_none(),
            "a different owning package has no upgrade method"
        );
    }

    #[cfg(unix)]
    #[test]
    fn apt_policy_requires_repository_evidence_for_the_exact_candidate() {
        use crate::host_install::dependencies::{DependencyStatus, dependencies, record_package};
        use tauminus_domain::preflight::{
            CheckStatus, Discovery, HostInventory, ProbeResult, SignIn,
        };
        let box_ = Sandbox::fixed("apt-local-status");
        box_.stub("apt-get", "exit 99");
        box_.stub("dpkg-query", r#"case "$1" in -S) echo 'tmux: /usr/bin/tmux';; -W) echo 'installed 3.4-2';; *) exit 1;; esac"#);
        box_.stub("dpkg", r#"[ "$*" = "--compare-versions 3.4-2 eq 3.4-2" ]"#);
        let binary = Discovery {
            name: "tmux".into(),
            version: Some("3.4".into()),
            path: "/usr/bin/tmux".into(),
            signed_in: SignIn::Unknown,
            login: false,
            args: Vec::new(),
            observed_ms: Some(8),
        };
        let mut inventory = HostInventory {
            probes: vec![ProbeResult {
                group: "runtimes".into(),
                status: CheckStatus::Found,
                checked_ms: 8,
                observed_ms: Some(8),
                reason: None,
                data: vec![binary],
            }],
            ..HostInventory::default()
        };
        for (sources, expected) in [
            (
                "        500 http://deb.debian.org/debian bookworm/main amd64 Packages\n        100 /var/lib/dpkg/status",
                Some("3.4-2"),
            ),
            ("        100 /var/lib/dpkg/status", None),
            (
                "        100 /var/lib/dpkg/status\n     3.4-1 500\n        500 http://deb.debian.org/debian bookworm/main amd64 Packages",
                None,
            ),
        ] {
            box_.stub("apt-cache", &format!("printf '%s\\n' 'tmux:\n  Installed: 3.4-2\n  Candidate: 3.4-2\n  Version table:\n *** 3.4-2 100\n{sources}'"));
            let mut facts = read_of(&box_);
            assert_eq!(facts.installed.as_deref(), Some("3.4-2"));
            assert_eq!(facts.candidate.as_deref(), expected);
            assert_eq!(facts.newer, expected.map(|_| false));
            facts.tmux = vec![TmuxCopy {
                path: "/usr/bin/tmux".into(),
                owned: true,
            }];
            record_package(&mut inventory, &Ok(facts), 8);
            let row = &dependencies(&inventory)[0];
            assert_eq!(
                row.status,
                if expected.is_some() {
                    DependencyStatus::UpToDate
                } else {
                    DependencyStatus::CheckFailed
                }
            );
            assert_eq!(row.available_version.as_deref(), Some("3.4-2"));
            assert_eq!(row.version.as_deref(), Some("3.4"));
            assert_eq!(row.action, None);
        }
    }

    #[cfg(unix)]
    fn rpm_record(box_: &Sandbox, epoch: u32) {
        box_.stub(
            "rpm",
            &format!(
                r#"[ "$1" = -qf ] && [ "$2" = --qf ] &&
[ "$3" = '%{{NAME}} %{{VERSION}}-%{{RELEASE}} %{{ARCH}} %{{EPOCHNUM}}' ] || exit 1
echo 'tmux 3.4-1 x86_64 {epoch}'"#
            ),
        );
    }

    #[cfg(unix)]
    #[test]
    fn dnf_and_yum_pin_and_verify_an_epoch_only_update() {
        use super::super::commands::{Tools, update_steps};
        for manager in [PackageManager::Dnf, PackageManager::Yum] {
            let box_ = Sandbox::fixed(manager.program());
            let program = format!("/usr/bin/{}", manager.program());
            for (epoch, available, upgrades, newer) in [
                (0, "1:3.4-1", "1:3.4-1", Some(true)),
                (1, "1:3.4-1", "", Some(false)),
                (0, "3.4-1", "3.4-1", None),
                (0, "1:3.4-1", "2:3.4-1", None),
            ] {
                rpm_record(&box_, epoch);
                box_.stub(manager.program(), &format!(r#"
[ "$1 $2 $3 $4" = '-q --cacheonly --noplugins repoquery' ] || exit 3
[ "$6 $7 $8 $9" = '--latest-limit=1 --arch x86_64 --qf' ] || exit 4
query=$5; shift 9
[ "$1" = '%{{epoch}}:%{{version}}-%{{release}}' ] && [ "$2" = tmux ] || exit 5
case "$query" in --available) echo '{available}';; --upgrades) echo '{upgrades}';; *) exit 6;; esac"#));
                let facts = read_of(&box_);
                assert_eq!(facts.installed, Some(format!("{epoch}:3.4-1")));
                assert_eq!(facts.newer, newer, "{manager:?} {available} {upgrades}");
                assert_eq!(facts.candidate.as_deref(), newer.map(|_| available));
                if let Some(candidate) = facts.candidate {
                    let steps =
                        update_steps(manager, &program, &Tools::usual(manager, false), &candidate);
                    assert_eq!(steps.last().unwrap().words.last().unwrap(), "tmux-1:3.4-1");
                }
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn zypper_normalizes_omitted_epochs_and_pins_the_verified_edition() {
        use super::super::commands::{Tools, update_steps};
        let box_ = Sandbox::fixed("zypper-epochs");
        for (epoch, installed_column, available, update, expected) in [
            (0, "3.4-1", "3.5-2", true, Some(("0:3.5-2", true))),
            (0, "0:3.4-1", "0:3.5-2", true, Some(("0:3.5-2", true))),
            (0, "3.4-1", "3.4-1", false, Some(("0:3.4-1", false))),
            (0, "3.4-1", "0:3.4-1", false, Some(("0:3.4-1", false))),
            (0, "3.4-1", "1:3.4-1", true, Some(("1:3.4-1", true))),
            (1, "1:3.4-1", "2:3.4-1", true, Some(("2:3.4-1", true))),
            (1, "1:3.4-1", "1:3.4-1", false, Some(("1:3.4-1", false))),
            (1, "3.4-1", "2:3.4-1", true, None),
            (1, "1:3.4-1", "3.5-2", true, None),
            (1, "1:3.4-1", "3.4-1", false, None),
            (0, "3.4-1", "1:3.4-1", false, None),
            (0, "3.4-1", "bad:3.5-2", true, None),
            (0, "3.4-1", "3.5", true, None),
            (0, "3.4-1", "3.5--2", true, None),
            (0, "3.4-1", ":3.4-1", false, None),
        ] {
            rpm_record(&box_, epoch);
            let listing = if update {
                format!("v | repo-oss | tmux | {installed_column} | {available} | x86_64")
            } else {
                String::new()
            };
            box_.stub("zypper", &format!(r#"case "$*" in
'--non-interactive --no-refresh --terse list-updates --type package') printf '%s\n' 'S | Repository | Name | Current Version | Available Version | Arch' '{listing}';;
'--non-interactive --no-refresh --terse search --details --match-exact --type package tmux') printf '%s\n' 'S | Name | Type | Version | Arch | Repository' 'i+ | tmux | package | {available} | x86_64 | repo-oss';;
*) exit 1;; esac"#));
            let facts = read_of(&box_);
            assert_eq!(facts.installed, Some(format!("{epoch}:3.4-1")));
            let context = format!("{epoch} {installed_column} {available} {update}");
            assert_eq!(facts.newer, expected.map(|(_, newer)| newer), "{context}");
            assert_eq!(
                facts.candidate.as_deref(),
                expected.map(|(evr, _)| evr),
                "{context}"
            );
            if let Some(candidate) = facts.candidate {
                let manager = PackageManager::Zypper;
                let steps = update_steps(
                    manager,
                    "/usr/bin/zypper",
                    &Tools::usual(manager, false),
                    &candidate,
                );
                assert_eq!(
                    steps.last().unwrap().words.last().unwrap(),
                    &format!("tmux={candidate}")
                );
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn each_manager_is_found_at_its_fixed_location_and_nowhere_else() {
        let fixed = [
            (PackageManager::Apt, "/usr/bin/apt-get"),
            (PackageManager::Dnf, "/usr/bin/dnf"),
            (PackageManager::Yum, "/usr/bin/yum"),
            (PackageManager::Zypper, "/usr/bin/zypper"),
            (PackageManager::Apk, "/sbin/apk"),
            (PackageManager::Apk, "/usr/sbin/apk"),
            (PackageManager::Pacman, "/usr/bin/pacman"),
            (PackageManager::Pkg, "/usr/sbin/pkg"),
            (PackageManager::Port, "/opt/local/bin/port"),
        ];
        for (manager, path) in fixed {
            let box_ = Sandbox::new("fixed-manager");
            place(&box_, path, 0o755, 0o755);
            assert_eq!(read_of(&box_).managers, vec![(manager, path.to_owned())]);
        }
    }

    /// A directory the account can write comes first in the inherited `PATH`, holding a program of
    /// the name of every tool the read, the guard or a check could use, each logging if it runs and
    /// printing forged output. None runs, in the read or in the guard, and what they would have said
    /// (a forged canonical path, forged ownership) is never read.
    #[cfg(unix)]
    #[test]
    fn a_hostile_inherited_path_supplies_no_program_to_the_read_or_the_guard() {
        let b = Sandbox::new("hostile-path");
        let log = b.dir.join("ran");
        for name in [
            "readlink",
            "realpath",
            "find",
            "ls",
            "stat",
            "id",
            "awk",
            "mawk",
            "gawk",
            "dirname",
            "sh",
            "dash",
            "bash",
            "uname",
            "head",
            "cut",
            "md5sum",
            "sha256sum",
            "sed",
            "grep",
            "tr",
            "cat",
            "env",
            "dpkg",
            "rpm",
            "pacman",
            "tmux",
        ] {
            b.plant(
                name,
                &format!("echo \"$0 $*\" >> {}; echo /tmp/forged", log.display()),
            );
        }
        place(&b, "/usr/bin/apt-get", 0o755, 0o755);
        let facts = read_of(&b);
        assert!(facts.bootstrap_ok);
        assert_eq!(
            facts.managers,
            vec![(PackageManager::Apt, "/usr/bin/apt-get".to_owned())]
        );
        b.stub("ran", "echo ran");
        let (text, rc) = guarded_run(&b, "ran");
        // The only tmux the guard found by its name is the planted one, a manual copy for it.
        assert_eq!(rc, MANAGED_OUTSIDE_EXIT, "{text}");
        let ran = std::fs::read_to_string(&log).unwrap_or_default();
        // `command -v tmux` over the inherited PATH names the planted tmux (a path to refuse), and
        // that is all: it is never executed, and no other planted program is.
        assert_eq!(ran, "", "a program of the inherited PATH was run");
    }

    /// The programs that check the others are themselves checked, by each other and then by
    /// `find`: one that someone but root can change, or a directory above one, refuses the read.
    #[cfg(unix)]
    #[test]
    fn a_bootstrap_tool_or_its_directory_that_someone_but_root_can_change_refuses_the_host() {
        use std::os::unix::fs::PermissionsExt;
        for tool in ["find", "ls", "readlink", "id", "uname", "awk"] {
            let b = Sandbox::new("bootstrap-tool");
            place(&b, "/usr/bin/apt-get", 0o755, 0o755);
            std::fs::set_permissions(
                b.dir.join("bt/bin").join(tool),
                std::fs::Permissions::from_mode(0o777),
            )
            .unwrap();
            let facts = read_of(&b);
            assert!(!facts.bootstrap_ok, "{tool}");
            assert_eq!(
                decide(&facts, InstallRuntime::Tmux, false).unwrap_err(),
                Refusal::UntrustedProgram,
                "{tool}"
            );
        }
        let b = Sandbox::new("bootstrap-dir");
        place(&b, "/usr/bin/apt-get", 0o755, 0o755);
        std::fs::set_permissions(b.dir.join("bt/bin"), std::fs::Permissions::from_mode(0o775))
            .unwrap();
        assert!(!read_of(&b).bootstrap_ok);
        // The control: untouched, the same host is read.
        let b = Sandbox::new("bootstrap-ok");
        place(&b, "/usr/bin/apt-get", 0o755, 0o755);
        assert!(read_of(&b).bootstrap_ok);
        // The guard refuses a step on such a host too, as for a copy no package owns.
        let b = Sandbox::new("bootstrap-guard");
        std::fs::set_permissions(
            b.dir.join("bt/bin/find"),
            std::fs::Permissions::from_mode(0o777),
        )
        .unwrap();
        b.stub("ran", "echo ran");
        let (_, rc) = guarded_run(&b, "ran");
        assert_eq!(rc, MANAGED_OUTSIDE_EXIT);
    }

    #[cfg(unix)]
    #[test]
    fn a_manager_planted_early_on_path_is_ignored() {
        // The account can write /usr/local/bin and a directory early in PATH: a program named
        // apt-get there is not a package manager the host has, and is never run as root.
        let box_ = Sandbox::new("planted");
        box_.plant("apt-get", "exit 0");
        place(&box_, "/usr/local/bin/apt-get", 0o755, 0o775);
        let facts = read_of(&box_);
        assert_eq!(facts.managers, Vec::new());
        assert_eq!(facts.untrusted, Vec::new());
        // With nothing else to use, the host has no method, and the manual way is shown.
        let chosen = decide(&facts, InstallRuntime::Tmux, false);
        assert_eq!(chosen.unwrap_err(), Refusal::NoMethod);
    }

    #[cfg(unix)]
    #[test]
    fn a_manager_that_someone_but_root_can_change_is_refused() {
        // A group-writable file, a world-writable file and a file in a writable directory.
        for (mode, dir_mode) in [
            (0o775, 0o755),
            (0o757, 0o755),
            (0o755, 0o775),
            (0o755, 0o757),
        ] {
            let box_ = Sandbox::new("writable");
            place(&box_, "/usr/bin/apt-get", mode, dir_mode);
            let facts = read_of(&box_);
            assert_eq!(facts.managers, Vec::new(), "{mode:o} {dir_mode:o}");
            assert_eq!(facts.untrusted, vec![PackageManager::Apt]);
            assert_eq!(
                decide(&facts, InstallRuntime::Tmux, false).unwrap_err(),
                Refusal::UntrustedProgram
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_path_directory_named_like_records_forges_none() {
        // The directory's own name carries a tab and a line break: printed raw, its tmux path
        // would read as an owned copy and a manager record.
        let box_ = Sandbox::new("forged");
        let dir = box_.dir.join("q\towned\nmanager\tzypper\t/h/z\ntmux\t/x");
        std::fs::create_dir_all(&dir).unwrap();
        let tmux = dir.join("tmux");
        std::fs::write(&tmux, "#!/bin/sh\nexit 0\n").unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&tmux, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let out = box_.run(&format!(
            "PATH=\"$PATH:{}\"; {}",
            dir.display(),
            sandboxed(&script())
        ));
        // Nothing of the directory's name reaches the output but the fixed `bad` line.
        assert!(!out.contains("zypper"), "{out:?}");
        assert!(out.contains("bad\t\t\n"), "{out:?}");
        let facts = parse(out.as_bytes()).unwrap_or_else(|| panic!("{out:?}"));
        assert_eq!(facts.managers, Vec::new());
        assert_eq!(facts.tmux, Vec::new());
        assert!(facts.bad_path);
        assert_eq!(
            decide(&facts, InstallRuntime::Tmux, false).unwrap_err(),
            Refusal::ManagedOutside
        );
    }

    #[test]
    fn only_what_is_between_the_frame_lines_of_this_run_is_read() {
        let records = "uid\t1000\t\nuser\tdeploy\t\nos\tLinux\t\nsudo\tno\t\n";
        let read = |text: &str, token: &str| super::parse(text.as_bytes(), token);
        // A login banner before and after is outside the frame.
        let noisy = format!(
            "Welcome to host\nLast login: now\ntauminus-begin t1\n{records}tauminus-end t1\nlogout\n"
        );
        assert_eq!(read(&noisy, "t1").unwrap().user, "deploy");
        // Another run's token, a missing end, a missing begin or a second begin read nothing.
        assert!(read(&noisy, "t2").is_none());
        assert!(read(&format!("tauminus-begin t1\n{records}"), "t1").is_none());
        assert!(read(&format!("{records}tauminus-end t1\n"), "t1").is_none());
        assert!(
            read(
                &format!("tauminus-begin t1\ntauminus-begin t1\n{records}tauminus-end t1\n"),
                "t1"
            )
            .is_none()
        );
        // A record outside the frame is not a record.
        let forged = format!("uid\t0\t\ntauminus-begin t1\n{records}tauminus-end t1\n");
        assert_eq!(read(&forged, "t1").unwrap().uid, 1000);
    }

    /// The words of an idle check for the step with this token: the check's own token, the
    /// programs and the two halves of the step token.
    #[cfg(unix)]
    fn token_words<'a>(step: &'a str, programs: &'a str) -> Vec<&'a str> {
        let (first, second) = step.split_at(step.len() / 2);
        vec!["tauminus", "tok", programs, first, second]
    }

    const STEP: &str = "0123456789abcdef0123456789abcdef";

    /// What a `ps` stub starts with: the pid of the check that runs it. The stub walks up through
    /// the parents that run the same shell as itself (the shells the check's `$(...)` and function
    /// call put in between) and stops at the last one: the check. Its parent is the test.
    const ME_DEF: &str = r#"A="$*"; ME=$PPID; n=0; while [ "$n" -lt 8 ]; do { read -r s < /proc/$ME/stat; } 2>/dev/null; s=${s##*) }; set -- $s; up=${2:-}; [ -n "$up" ] && [ /proc/$up/exe -ef /proc/$$/exe ] || break; ME=$up; n=$((n+1)); done; "#;

    /// A `ps` for the token check. The headerless `pid ppid args` listing is `procs` (one row per
    /// element, each `pid ppid args`) and, when `own` is set, the row of the process that runs the
    /// stub's parent: the check itself. The owner listing is `owners`. `cut` cuts every command line
    /// at that many bytes, as a `BusyBox` `ps` does at 2048.
    #[cfg(unix)]
    fn ps_procs(box_: &Sandbox, owners: &str, procs: &[&str], own: bool, cut: Option<usize>) {
        let mut rows = String::new();
        for line in procs {
            let _ = writeln!(rows, "printf '%s\\n' '{line}'");
        }
        if own {
            rows.push_str("printf '%s\n' \"$ME 1 sh -c LOADER tauminus tok\"\n");
        }
        let cut = cut.map_or_else(String::new, |n| format!(" | cut -c1-{n}"));
        let owners = owners.replace('\n', "\\n");
        box_.stub(
            "ps",
            &format!(
                "{ME_DEF}case \"$A\" in *args=*) {{ {rows} }}{cut};; *user=*) printf '{owners}\\n';; *) exit 1;; esac"
            ),
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_process_that_carries_the_step_token_holds_the_slot_whatever_the_view_shows() {
        let b = Sandbox::new("token-alive");
        // The step's shell is listed, and no package manager: busy, though no root process is in
        // the owner listing, as under hidepid.
        let line = format!("10 1 sh -c LOADER tauminus-step-{STEP} /usr/bin/apt-get install tmux");
        ps_procs(
            &b,
            &format!("{} 500 sh\n", account(&b)),
            &["1 0 /sbin/init", &line],
            true,
            None,
        );
        assert_eq!(
            b.idle_of(&idle_script(true), &token_words(STEP, "")),
            "busy"
        );
    }

    #[cfg(unix)]
    #[test]
    fn no_token_in_a_listing_with_root_in_view_is_gone_and_without_root_in_view_is_unknown() {
        // Nothing carries the token and the view shows a root-owned process: gone.
        let b = Sandbox::new("token-gone");
        ps_procs(
            &b,
            &format!("root 1 init\n{} 500 sh\n", account(&b)),
            &["1 0 /sbin/init"],
            true,
            None,
        );
        assert_eq!(
            b.idle_of(&idle_script(true), &token_words(STEP, "")),
            "idle"
        );
        // The same, and the view hides root's processes (hidepid): the account's wrapper is gone
        // and a root installer could be running unseen, so the answer is unknown.
        let b = Sandbox::new("token-gone-hidepid");
        ps_procs(
            &b,
            &format!("{} 500 sh\n", account(&b)),
            &["500 1 sshd: deploy"],
            true,
            None,
        );
        assert_eq!(
            b.idle_of(&idle_script(true), &token_words(STEP, "")),
            "unknown"
        );
        // An installer that ran as the account needs the account's own processes in view, which
        // hidepid leaves it.
        assert_eq!(
            b.idle_of(&idle_script(false), &token_words(STEP, "")),
            "idle"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_listing_without_the_checks_own_pid_is_unknown() {
        // The own pid is missing from the pid column: the listing is not whole.
        let b = Sandbox::new("token-not-listed");
        ps_procs(
            &b,
            "root 1 init\n",
            &["1 0 /sbin/init", "77 1 other"],
            false,
            None,
        );
        assert_eq!(
            b.idle_of(&idle_script(true), &token_words(STEP, "")),
            "unknown"
        );
        // No listing of the command lines at all.
        let b = Sandbox::new("token-no-args");
        b.stub(
            "ps",
            "case \"$*\" in *args=*) exit 1;; *) printf 'root 1 init\\n';; esac",
        );
        assert_eq!(
            b.idle_of(&idle_script(true), &token_words(STEP, "")),
            "unknown"
        );
    }

    /// A `BusyBox` `ps` cuts every command line at 2048 bytes. The step's shell has its token within
    /// the first few dozen, so a live step stays held and a stopped one is released, whatever the
    /// login shells above it carry (a 64 KiB script travels in the environment of the step and in
    /// the long line of the process that started it, which the cut ends before the token).
    #[cfg(unix)]
    #[test]
    fn a_ps_that_cuts_lines_at_2048_bytes_still_finds_a_live_step_and_releases_a_stopped_one() {
        let long_login = format!(
            "5 1 sh -c exec \"$@\" sh env TAUMINUS_SCRIPT={} sh -c LOADER tauminus-step-{STEP} words",
            "x".repeat(64 * 1024)
        );
        let wrapper =
            format!("10 5 sh -c LOADER tauminus-step-{STEP} /usr/bin/apt-get install tmux");
        let owners = |b: &Sandbox| format!("root 1 init\n{} 500 sh\n", account(b));
        // The step runs: its wrapper is short and shows the token whole.
        let b = Sandbox::new("cut-live");
        ps_procs(
            &b,
            &owners(&b),
            &["1 0 /sbin/init", &long_login, &wrapper],
            true,
            Some(2048),
        );
        assert_eq!(
            b.idle_of(&idle_script(true), &token_words(STEP, "")),
            "busy"
        );
        // It has exited: only the long line is left, cut before its token. Gone.
        let b = Sandbox::new("cut-stopped");
        ps_procs(
            &b,
            &owners(&b),
            &["1 0 /sbin/init", &long_login],
            true,
            Some(2048),
        );
        assert_eq!(
            b.idle_of(&idle_script(true), &token_words(STEP, "")),
            "idle"
        );
        // A token that sits past the reach of the check is not the step: the check looks where the
        // shell puts it.
        let late = format!("10 1 {} tauminus-step-{STEP}", "y".repeat(TOKEN_REACH));
        let b = Sandbox::new("cut-late");
        ps_procs(&b, &owners(&b), &["1 0 /sbin/init", &late], true, None);
        assert_eq!(
            b.idle_of(&idle_script(true), &token_words(STEP, "")),
            "idle"
        );
    }

    #[cfg(unix)]
    #[test]
    fn the_check_and_the_processes_above_it_are_left_out_by_pid() {
        // A process above the check carries the whole token (an adapter that passed it whole):
        // it is left out by pid, not by what its line says. The same line on a process that is not
        // above the check holds the slot.
        let line = format!("20 1 sh -c LOADER tauminus-step-{STEP} words");
        let b = Sandbox::new("above");
        // The stub's parent is the check, pid P; the row of the process above it is `20` with the
        // check as its child: the parent chain is declared with the check's row naming 20.
        b.stub(
            "ps",
            &format!(
                "{ME_DEF}case \"$A\" in *args=*) printf '%s\\n' '1 0 /sbin/init' '{line}'; printf '%s\\n' \"$ME 20 sh -c LOADER tauminus tok\";; *user=*) printf 'root 1 init\\n';; *) exit 1;; esac"
            ),
        );
        assert_eq!(
            b.idle_of(&idle_script(true), &token_words(STEP, "")),
            "idle"
        );
        // The check's own row, with the whole token on it, is left out by pid too.
        let b = Sandbox::new("own");
        b.stub(
            "ps",
            &format!(
                "{ME_DEF}case \"$A\" in *args=*) printf '%s\\n' '1 0 /sbin/init'; printf '%s\\n' \"$ME 1 sh -c LOADER tauminus-step-{STEP}\";; *user=*) printf 'root 1 init\\n';; *) exit 1;; esac"
            ),
        );
        assert_eq!(
            b.idle_of(&idle_script(true), &token_words(STEP, "")),
            "idle"
        );
        let b = Sandbox::new("beside");
        ps_procs(&b, "root 1 init\n", &["1 0 /sbin/init", &line], true, None);
        assert_eq!(
            b.idle_of(&idle_script(true), &token_words(STEP, "")),
            "busy"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_package_manager_still_holds_the_slot_beside_a_step_token_that_is_not_listed() {
        // The step's shell is gone but dpkg runs: the manager's name holds the slot, and its file
        // does too. A name only ever adds to what holds.
        let b = Sandbox::new("token-manager");
        ps_procs(
            &b,
            &format!("root 1 init\nroot 90 dpkg\n{} 500 sh\n", account(&b)),
            &["1 0 /sbin/init", "90 1 /usr/bin/dpkg --configure -a"],
            true,
            None,
        );
        assert_eq!(
            b.idle_of(&idle_script(true), &token_words(STEP, "")),
            "busy"
        );
        let b = Sandbox::new("token-manager-path");
        ps_procs(
            &b,
            &format!("root 1 init\nroot 90 renamed\n{} 500 sh\n", account(&b)),
            &["1 0 /sbin/init", "90 1 /opt/dnf-real install"],
            true,
            None,
        );
        assert_eq!(
            b.idle_of(&idle_script(true), &token_words(STEP, "/opt/dnf-real")),
            "busy"
        );
    }

    #[cfg(unix)]
    #[test]
    fn half_of_the_token_or_a_token_that_is_not_32_hex_digits_is_not_the_step() {
        let b = Sandbox::new("token-half");
        // A process with only the first half: not the step.
        ps_procs(
            &b,
            &format!("root 1 init\n{} 500 sh\n", account(&b)),
            &["1 0 /sbin/init", "30 1 0123456789abcdef"],
            true,
            None,
        );
        assert_eq!(
            b.idle_of(&idle_script(true), &token_words(STEP, "")),
            "idle"
        );
        // A step word that is too short, or not hex, is ignored: the check reads as with no token.
        for odd in [
            "0123",
            "0123456789ABCDEF0123456789ABCDEF",
            "0123456789abcdef0123456789abcdeg",
        ] {
            let b = Sandbox::new("token-odd");
            ps_procs(
                &b,
                &format!("{} 500 sh\n", account(&b)),
                &["500 1 sshd"],
                true,
                None,
            );
            assert_eq!(
                b.idle_of(&idle_script(true), &token_words(odd, "")),
                "unknown",
                "{odd}"
            );
        }
        // The token is looked for as text: a name with a `.` between the halves matches nothing
        // but itself.
        let b = Sandbox::new("token-text");
        ps_procs(
            &b,
            &format!("root 1 init\n{} 500 sh\n", account(&b)),
            &[
                "1 0 /sbin/init",
                "31 1 tauminus-step-0123456789abcdef.0123456789abcdef",
            ],
            true,
            None,
        );
        assert_eq!(
            b.idle_of(&idle_script(true), &token_words(STEP, "")),
            "idle"
        );
    }

    /// The helper programs of this machine by their canonical absolute paths, or `None` when one
    /// is missing: what a plan would record for the check.
    #[cfg(target_os = "linux")]
    fn real_recovery(sudo: Option<String>) -> Option<Recovery> {
        let find = |name: &str| -> Option<Tool> {
            ["/usr/bin", "/bin", "/usr/sbin", "/sbin"]
                .iter()
                .map(|d| std::path::Path::new(d).join(name))
                .find(|p| p.exists())
                .and_then(|p| std::fs::canonicalize(p).ok())
                .map(|p| Tool::plain(p.to_str().unwrap().to_owned()))
        };
        Some(Recovery {
            sudo: sudo.map(Tool::plain),
            sh: find("bash")
                .filter(|t| matches!(t.path.as_str(), "/bin/bash" | "/usr/bin/bash"))?,
            ps: find("ps")?,
            awk: find("awk")?,
            id: find("id")?,
            env: find("env")?,
            mkfifo: find("mkfifo")?,
            rm: find("rm")?,
            path: CHECK_PATH.to_owned(),
        })
    }

    /// Runs the check as the adapters would: the argv of [`idle_request`], with `path` as the
    /// inherited `PATH` and nothing else of the environment but what `extra` adds.
    #[cfg(target_os = "linux")]
    #[expect(
        clippy::disallowed_methods,
        reason = "a test runs a fixed script on this machine, with no async runtime to block"
    )]
    fn real_check(
        recovery: &Recovery,
        step: &str,
        dry: bool,
        path: &str,
        extra: &[(&str, &str)],
    ) -> String {
        let request = idle_request(false, "tok-real", "", step, recovery, dry);
        let mut command = std::process::Command::new(&request.argv[0]);
        command
            .args(&request.argv[1..])
            .env_clear()
            .env("PATH", path);
        for (name, value) in extra {
            command.env(name, value);
        }
        let out = command.output().unwrap();
        let text = String::from_utf8(out.stdout).unwrap();
        text.lines().nth(1).unwrap_or_default().to_owned()
    }

    /// The real check, the real `ps` and the real step shell on this machine: the check finds a
    /// step by its token while it runs, finds nothing when it has exited, and never finds itself.
    /// The step is started as the adapters start it: a short loader, the token as `$0` and the
    /// script in the environment.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_real_check_finds_a_real_step_by_its_token_and_never_itself() {
        use super::super::commands::{LOADER, SCRIPT_VAR, STEP_SCRIPT};
        use std::io::{BufRead, BufReader};
        use std::process::{Command, Stdio};
        let Some(recovery) = real_recovery(None) else {
            return;
        };
        let path = "/usr/bin:/bin";
        // Tokens made here, so that no other text on the machine can hold them.
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let low = u64::try_from(nanos & u128::from(u64::MAX)).unwrap();
        let token = format!("{:016x}{:016x}", low, u64::from(std::process::id()) * 7919);
        let absent = format!(
            "{:016x}{:016x}",
            !low,
            u64::from(std::process::id()) * 104_729
        );
        let token = token.as_str();
        let mut shell = Command::new("/bin/sh")
            .arg("-c")
            .arg(LOADER)
            .arg(format!("tauminus-step-{token}"))
            .args(["sleep", "30"])
            .env(SCRIPT_VAR, crate::preflight::payload(STEP_SCRIPT))
            .env("TAUMINUS_MKFIFO", &recovery.mkfifo.path)
            .env("TAUMINUS_RM", &recovery.rm.path)
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut reader = BufReader::new(shell.stdout.take().unwrap());
        let mut marker = String::new();
        reader.read_line(&mut marker).unwrap();
        assert!(marker.starts_with("tauminus-marker "), "{marker}");
        // Running: the shell above `sleep` carries the token.
        assert_eq!(real_check(&recovery, token, false, path, &[]), "busy");
        // A token nothing carries: gone, not busy and not the check finding itself.
        assert_eq!(real_check(&recovery, &absent, false, path, &[]), "idle");
        Command::new("kill")
            .args(["-TERM", &shell.id().to_string()])
            .status()
            .unwrap();
        shell.wait().unwrap();
        // The dry check runs the same command and answers `ready`.
        assert_eq!(real_check(&recovery, "", true, path, &[]), "ready");
        assert_eq!(real_check(&recovery, token, false, path, &[]), "idle");
    }

    /// A directory the account can write comes first in the inherited `PATH`, holding a program
    /// of the name of every one the check or a step shell could run. None of them is ever run,
    /// for the plain check, for the one through `sudo` and for the dry one, whatever `ENV`,
    /// `BASH_ENV` and `CDPATH` say.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_writable_directory_first_in_path_is_never_run_by_the_check() {
        use std::os::unix::fs::PermissionsExt;
        let Some(plain) = real_recovery(None) else {
            return;
        };
        let dir = std::env::temp_dir().join(format!("tauminus-hostile-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let log = dir.join("ran");
        let evil = format!("#!/bin/sh\necho \"$0 $*\" >> {}\nexit 1\n", log.display());
        for name in [
            "sh", "ps", "awk", "id", "mkfifo", "rm", "env", "uname", "find", "cut", "sed", "grep",
            "tr", "cat", "readlink", "printf", "mawk", "dash", "sudo", "true", "bash",
        ] {
            let program = dir.join(name);
            std::fs::write(&program, &evil).unwrap();
            std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let hostile = format!("{}:/usr/bin:/bin", dir.display());
        let startup = dir.join("startup.sh");
        std::fs::write(&startup, &evil).unwrap();
        let extra = [
            ("ENV", startup.to_str().unwrap()),
            ("BASH_ENV", startup.to_str().unwrap()),
            ("CDPATH", dir.to_str().unwrap()),
        ];
        // `sudo` here is a stub the test names by its absolute path, as a plan names the real one:
        // it drops `-n` and runs the rest, as a `sudo` with `secure_path` unset and PATH kept would.
        let sudo = dir.join("trusted-sudo");
        std::fs::write(&sudo, "#!/bin/sh\nshift\nexec \"$@\"\n").unwrap();
        std::fs::set_permissions(&sudo, std::fs::Permissions::from_mode(0o755)).unwrap();
        let elevated = real_recovery(Some(sudo.to_str().unwrap().to_owned())).unwrap();
        for (recovery, label) in [(&plain, "plain"), (&elevated, "elevated")] {
            for dry in [false, true] {
                let step = if dry { "" } else { STEP };
                let answer = real_check(recovery, step, dry, &hostile, &extra);
                assert!(
                    matches!(answer.as_str(), "ready" | "idle" | "busy" | "unknown"),
                    "{label} dry={dry}: {answer:?}"
                );
            }
        }
        let ran = std::fs::read_to_string(&log).unwrap_or_default();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(ran, "", "a program of the writable directory was run");
    }

    /// The shell of the recovery and of the steps is bash, found in `/bin` or `/usr/bin`, and no
    /// other: a host with dash, or with some other `sh`, or with bash only in `/usr/local/bin` or
    /// `/usr/sbin`, has no recovery and is refused.
    #[cfg(unix)]
    #[test]
    fn the_step_shell_is_bash_from_a_system_directory_and_nothing_else() {
        for (places, want) in [
            (vec!["/bin/bash"], Some("/bin/bash")),
            (vec!["/usr/bin/bash"], Some("/usr/bin/bash")),
            (vec!["/bin/dash", "/bin/bash"], Some("/bin/bash")),
            (vec!["/bin/dash"], None),
            (
                vec!["/bin/sh", "/bin/ash", "/bin/ksh", "/bin/mksh", "/bin/zsh"],
                None,
            ),
            (vec!["/usr/local/bin/bash"], None),
            (vec!["/usr/sbin/bash"], None),
            (vec!["/opt/bin/bash"], None),
        ] {
            let box_ = Sandbox::new("shells");
            place(&box_, "/usr/bin/apt-get", 0o755, 0o755);
            for place_ in &places {
                place(&box_, place_, 0o755, 0o755);
            }
            let facts = read_of(&box_);
            assert_eq!(
                facts.helpers.get("sh").map(|t| t.path.as_str()),
                want,
                "{places:?}"
            );
            // Without a bash the recovery cannot be built, so the plan is refused.
            assert_eq!(
                Recovery::from_facts(&facts, Privilege::Root).is_some(),
                want.is_some() && facts.helpers.len() == 6,
                "{places:?}"
            );
        }
    }

    /// A recovery record names bash, in `/bin` or `/usr/bin`, or it does not decode.
    #[test]
    fn a_recovery_record_with_any_other_shell_does_not_decode() {
        let good = Recovery::usual(false).encode();
        assert!(Recovery::decode(&good).is_some());
        for shell in [
            "/usr/bin/dash",
            "/bin/sh",
            "/usr/local/bin/bash",
            "/usr/bin/zsh",
        ] {
            let bad = good.replace("sh=/usr/bin/bash", &format!("sh={shell}"));
            assert_eq!(Recovery::decode(&bad), None, "{shell}");
        }
    }

    /// The shell starts as the check's does: bash with no start-up file, in the POSIX mode.
    #[test]
    fn the_shell_starts_with_no_startup_file_in_the_posix_mode() {
        assert_eq!(
            Tool::plain("/usr/bin/bash".into()).shell_words(),
            ["/usr/bin/bash", "--noprofile", "--norc", "--posix"]
        );
    }

    /// The dry check runs under bash as the recovery's shell, with the hostile environment dropped.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_dry_check_runs_under_bash_too() {
        let Some(mut recovery) = real_recovery(None) else {
            return;
        };
        let Some(bash) = ["/usr/bin/bash", "/bin/bash"]
            .into_iter()
            .find(|p| std::path::Path::new(p).exists())
        else {
            return;
        };
        recovery.sh = Tool::plain(bash.to_owned());
        assert_eq!(
            real_check(&recovery, "", true, "/usr/bin:/bin", &[]),
            "ready"
        );
    }

    /// The words in command position of `script` that name a program by a bare name: not a
    /// builtin, a keyword, a function the script defines, an assignment, an absolute path or a
    /// variable. Single quotes and comments are skipped; a command substitution inside double quotes
    /// is read as the commands it holds. Coarse by design: it reads the shapes these scripts use.
    fn bare_commands(script: &str, functions: &[&str]) -> Vec<String> {
        let chars: Vec<char> = script.chars().collect();
        let mut found = Vec::new();
        scan_commands(&chars, 0, false, functions, &mut found);
        found
    }

    /// Reads commands from `i` to the end, or (`in_subst`) to the `)` that closes a substitution.
    /// Answers where it stopped.
    #[expect(
        clippy::too_many_lines,
        reason = "one match over the shapes of shell text"
    )]
    fn scan_commands(
        chars: &[char],
        mut i: usize,
        in_subst: bool,
        functions: &[&str],
        found: &mut Vec<String>,
    ) -> usize {
        const ALLOWED: [&str; 41] = [
            "export", "unset", "set", "eval", "shift", "printf", "read", "exit", "if", "then",
            "else", "elif", "fi", "for", "do", "done", "while", "until", "case", "esac", "in",
            "return", "break", "continue", "test", "[", "!", ":", "kill", "trap", "echo", "exec",
            "jobs", "wait", "command", "hash", "unalias", "type", "cd", "alias", "local",
        ];
        let keywords_before_command = ["then", "do", "else", "elif", "if", "while", "until", "!"];
        let mut command = true;
        while i < chars.len() {
            let c = chars[i];
            match c {
                '\\' if chars.get(i + 1) == Some(&'\n') => i += 2,
                '\'' => {
                    i += 1;
                    while i < chars.len() && chars[i] != '\'' {
                        i += 1;
                    }
                    i += 1;
                    command = false;
                }
                '"' => {
                    i += 1;
                    while i < chars.len() && chars[i] != '"' {
                        if chars[i] == '\\' {
                            i += 1;
                        } else if chars[i] == '$'
                            && chars.get(i + 1) == Some(&'(')
                            && chars.get(i + 2) == Some(&'(')
                        {
                            while i + 1 < chars.len() && !(chars[i] == ')' && chars[i + 1] == ')') {
                                i += 1;
                            }
                            i += 2;
                            continue;
                        } else if chars[i] == '$' && chars.get(i + 1) == Some(&'(') {
                            i = scan_commands(chars, i + 2, true, functions, found);
                            continue;
                        }
                        i += 1;
                    }
                    i += 1;
                    command = false;
                }
                '#' if command || (i > 0 && chars[i - 1].is_whitespace()) => {
                    while i < chars.len() && chars[i] != '\n' {
                        i += 1;
                    }
                }
                ')' if in_subst => return i + 1,
                '\n' | ';' | '|' | '&' | '(' | '{' => {
                    command = true;
                    i += 1;
                }
                '$' if chars.get(i + 1) == Some(&'(') && chars.get(i + 2) == Some(&'(') => {
                    // Arithmetic: `$(( ... ))`.
                    while i + 1 < chars.len() && !(chars[i] == ')' && chars[i + 1] == ')') {
                        i += 1;
                    }
                    i += 2;
                    command = false;
                }
                '$' if chars.get(i + 1) == Some(&'(') => {
                    i = scan_commands(chars, i + 2, true, functions, found);
                    command = false;
                }
                c if c.is_whitespace() => i += 1,
                _ => {
                    let start = i;
                    while i < chars.len()
                        && !chars[i].is_whitespace()
                        && !matches!(chars[i], ';' | '|' | '&' | ')' | '"' | '\'' | '`')
                        // `$((` is arithmetic, kept in the word.
                        && (chars[i] != '('
                            || chars[i - 1] == '('
                            || (chars[i - 1] == '$' && chars.get(i + 1) == Some(&'(')))
                    {
                        i += 1;
                    }
                    let word: String = chars[start..i].iter().collect();
                    if command {
                        let assignment = word.split_once('=').is_some_and(|(n, _)| {
                            !n.is_empty()
                                && n.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
                        });
                        // A case pattern ends at `|` or `)` with no space before it.
                        let pattern = matches!(chars.get(i), Some('|' | ')'));
                        let fine = assignment
                            || pattern
                            || ALLOWED.contains(&word.as_str())
                            || functions.contains(&word.as_str())
                            || word.starts_with(['/', '$', '}', ')', '-', '2', '>', '<'])
                            || word.ends_with(')')
                            || word.chars().all(|c| !c.is_ascii_alphabetic());
                        if !fine {
                            found.push(word.clone());
                        }
                    }
                    command = keywords_before_command.contains(&word.as_str());
                }
            }
            if i < chars.len() && chars[i] == ')' && !in_subst {
                // A case arm: what follows is a command or an operator.
                command = true;
                i += 1;
            }
        }
        i
    }

    /// A `sudo` policy that keeps `BASH_ENV`, and a shell that reads it at start as Bash does as
    /// `sh`: the file is never read, because `env -i` empties the environment before the shell
    /// starts, for the check through `sudo`, for the plain one and for the dry one.
    #[cfg(target_os = "linux")]
    #[expect(
        clippy::disallowed_methods,
        reason = "a test runs fixed scripts on this machine, with no async runtime to block"
    )]
    #[test]
    fn a_preserved_bash_env_is_never_read_by_the_shell_the_check_starts() {
        use std::os::unix::fs::PermissionsExt;
        let Some(real) = real_recovery(None) else {
            return;
        };
        let dir = std::env::temp_dir().join(format!("tauminus-bashenv-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let log = dir.join("sourced");
        let startup = dir.join("startup.sh");
        std::fs::write(&startup, format!("echo \"$0\" >> {}\n", log.display())).unwrap();
        // A shell that behaves as Bash does when it is the `sh` of a non-interactive run.
        let shell = dir.join("sh");
        std::fs::write(
            &shell,
            format!(
                "#!/bin/sh\n[ -z \"$BASH_ENV\" ] || . \"$BASH_ENV\"\nexec {} \"$@\"\n",
                real.sh.path
            ),
        )
        .unwrap();
        // A `sudo` that keeps the environment.
        let sudo = dir.join("sudo");
        std::fs::write(&sudo, "#!/bin/sh\nshift\nexec \"$@\"\n").unwrap();
        for program in [&shell, &sudo] {
            std::fs::set_permissions(program, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let mut plain = real.clone();
        plain.sh = Tool::plain(shell.to_str().unwrap().to_owned());
        let mut elevated = plain.clone();
        elevated.sudo = Some(Tool::plain(sudo.to_str().unwrap().to_owned()));
        let extra = [("BASH_ENV", startup.to_str().unwrap())];
        for (recovery, label) in [(&plain, "plain"), (&elevated, "elevated")] {
            for dry in [true, false] {
                let answer = real_check(recovery, "", dry, "/usr/bin:/bin", &extra);
                assert!(
                    matches!(answer.as_str(), "ready" | "idle" | "busy" | "unknown"),
                    "{label} dry={dry}: {answer:?}"
                );
            }
        }
        let sourced_with = std::fs::read_to_string(&log).unwrap_or_default();
        assert_eq!(sourced_with, "", "the file was read by a privileged shell");
        // The control: without `env -i` the same shell does read the file.
        let mut argv = idle_request(false, "tok", "", "", &elevated, true).argv;
        let at = argv.iter().position(|w| w == "-i").unwrap();
        argv.drain(at - 1..=at + 1);
        let _ = std::process::Command::new(&argv[0])
            .args(&argv[1..])
            .env("BASH_ENV", &startup)
            .output();
        let sourced_without = std::fs::read_to_string(&log).unwrap_or_default();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(
            !sourced_without.is_empty(),
            "the control did not source the file"
        );
    }

    #[test]
    fn no_script_of_the_read_the_guard_the_check_the_loader_or_the_step_names_a_bare_program() {
        // Every function the scripts define, and the names the scanner may meet that are not
        // programs. A shell builtin is allowed by the scanner; nothing else is.
        let functions = [
            "say",
            "rec",
            "canon",
            "chain",
            "closed",
            "lschain",
            "lsclosed",
            "bt",
            "tl",
            "bootstrap_ok",
            "classify",
            "first_spelling",
            "verdict",
            "tool",
            "tm_ps",
            "tm_awk",
            "tm_id",
            "tm_stop",
            "pathdirs_ok",
            "approved_ok",
            "resolve",
            "pathalias_ok",
            "consider",
        ];
        let guard = guarded_step_script();
        for (name, text) in [
            ("the facts read", script()),
            ("the guard of a writing step", guard.clone()),
            ("the stop check", idle_script(true)),
            ("the stop check (account)", idle_script(false)),
            ("the check's loader", PROBE_LOADER.to_owned()),
            ("the step loader", super::super::commands::LOADER.to_owned()),
            (
                "the step shell",
                super::super::commands::STEP_SCRIPT.to_owned(),
            ),
        ] {
            let bare = bare_commands(&text, &functions);
            assert!(bare.is_empty(), "{name}: {bare:?}");
        }
        // The scanner finds a bare name where there is one, in a command substitution too.
        let planted = format!(
            "{}\nawk 'x' /dev/null\nps -A\nx=\"$(readlink -f y)\"\n",
            idle_script(true)
        );
        let seen = bare_commands(&planted, &functions);
        for name in ["awk", "ps", "readlink"] {
            assert!(seen.contains(&name.to_owned()), "{name}: {seen:?}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn an_expired_sudo_is_sudos_own_failure_and_never_reads_as_a_manual_copy() {
        // A copy the package owns, and a sudo that no longer runs without a password. The guard
        // does not use sudo to look at the file, so it lets the step through, and the step's own
        // sudo fails with its own status: not the guard's refusal for a manual copy.
        let b = Sandbox::new("expired-sudo");
        let tmux = b.stub("tmux", "exit 0");
        install_manager(&b, "dpkg", &tmux, Evidence::Positive);
        b.stub("sudo", "echo 'sudo: a password is required' >&2; exit 1");
        let (text, rc) = guarded_run(&b, "sudo -n ran");
        assert_ne!(rc, MANAGED_OUTSIDE_EXIT, "{text:?}");
        assert!(!text.contains("tauminus-managed-outside"), "{text:?}");
        assert!(text.contains("a password is required"), "{text:?}");
    }

    /// Every framed reply fits the limit its request carries, with room for a login banner: the
    /// facts read, the idle check, and (streamed to a sink, with no limit on stdout) the steps.
    #[test]
    fn every_framed_reply_fits_its_limit_with_room_for_a_banner() {
        const BANNER: usize = 2048;
        let token = "t".repeat(32);
        let frame = format!("tauminus-begin {token}\nunknown\ntauminus-end {token}\n");
        assert!(
            frame.len() + BANNER <= IDLE_REPLY_CAP,
            "{} bytes",
            frame.len()
        );
        // The worst facts read: every line the parser allows, each with the longest path.
        let longest = MAX_LINES * (512 + 32);
        assert!(longest + 2 * (32 + 20) + BANNER <= FACTS_CAP);
    }

    /// Makes `from` (a directory under the sandbox's root) a link to `to`, as a merged-/usr host
    /// does for /bin and /sbin.
    #[cfg(unix)]
    fn merge(box_: &Sandbox, from: &str, to: &str) {
        std::os::unix::fs::symlink(to, box_.dir.join(from)).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_merged_usr_layout_is_one_manager_for_every_manager_and_plans() {
        // (manager, where the file really is, the directory link that names it a second time,
        // the path the read names it by)
        let layouts = [
            (
                PackageManager::Apt,
                "/usr/bin/apt-get",
                "bin",
                "usr/bin",
                "/usr/bin/apt-get",
            ),
            (
                PackageManager::Dnf,
                "/usr/bin/dnf",
                "bin",
                "usr/bin",
                "/usr/bin/dnf",
            ),
            (
                PackageManager::Yum,
                "/usr/bin/yum",
                "bin",
                "usr/bin",
                "/usr/bin/yum",
            ),
            (
                PackageManager::Zypper,
                "/usr/bin/zypper",
                "bin",
                "usr/bin",
                "/usr/bin/zypper",
            ),
            (
                PackageManager::Apk,
                "/usr/sbin/apk",
                "sbin",
                "usr/sbin",
                "/usr/sbin/apk",
            ),
            (
                PackageManager::Pacman,
                "/usr/bin/pacman",
                "bin",
                "usr/bin",
                "/usr/bin/pacman",
            ),
            (
                PackageManager::Pkg,
                "/usr/sbin/pkg",
                "sbin",
                "usr/sbin",
                "/usr/sbin/pkg",
            ),
        ];
        for (manager, real, link, target, named) in layouts {
            let box_ = Sandbox::new("merged");
            place(&box_, real, 0o755, 0o755);
            merge(&box_, link, target);
            let facts = read_of(&box_);
            assert_eq!(
                facts.managers,
                vec![(manager, named.to_owned())],
                "{manager:?}"
            );
            assert_eq!(facts.ambiguous, Vec::new());
            // And it plans: the method is the manager at the path the read named.
            let mut facts = facts;
            facts.sudo = Sudo::Passwordless;
            facts.sudo_path = Some("/usr/bin/sudo".into());
            facts.env_path = Some("/usr/bin/env".into());
            facts.true_path = Some("/usr/bin/true".into());
            facts.os = if manager == PackageManager::Pkg {
                Os::FreeBsd
            } else {
                Os::Linux
            };
            let chosen = decide(&facts, InstallRuntime::Tmux, false);
            if manager == PackageManager::Apk {
                // Found once, as one manager, and then refused: Alpine is manual only.
                assert_eq!(chosen.unwrap_err(), Refusal::AlpineManual);
                continue;
            }
            if manager == PackageManager::Pkg {
                assert_eq!(chosen.unwrap_err(), Refusal::FreebsdManual);
                continue;
            }
            assert_eq!(
                chosen.map(|(m, p, _)| (m, p)),
                Ok((manager, named.to_owned()))
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn two_different_executables_for_one_manager_are_ambiguous() {
        let box_ = Sandbox::new("two-apks");
        place(&box_, "/sbin/apk", 0o755, 0o755);
        place(&box_, "/usr/sbin/apk", 0o755, 0o755);
        let mut facts = read_of(&box_);
        assert_eq!(facts.ambiguous, vec![PackageManager::Apk]);
        facts.sudo = Sudo::Passwordless;
        assert_eq!(
            decide(&facts, InstallRuntime::Tmux, false).unwrap_err(),
            Refusal::AmbiguousManager
        );
    }

    #[test]
    fn an_identical_manager_record_twice_is_one_and_a_different_one_is_ambiguous() {
        let head = "uid\t1000\t\nuser\tdeploy\t\nos\tLinux\t\n";
        let same = format!("{head}manager\tapk\t/sbin/apk\nmanager\tapk\t/sbin/apk\nsudo\tno\t\n");
        let facts = parse(same.as_bytes()).unwrap();
        assert_eq!(
            facts.managers,
            vec![(PackageManager::Apk, "/sbin/apk".to_owned())]
        );
        assert_eq!(facts.ambiguous, Vec::new());
        let other =
            format!("{head}manager\tapk\t/sbin/apk\nmanager\tapk\t/usr/sbin/apk\nsudo\tno\t\n");
        assert_eq!(
            parse(other.as_bytes()).unwrap().ambiguous,
            vec![PackageManager::Apk]
        );
    }

    #[cfg(unix)]
    #[test]
    fn the_trust_check_follows_a_link_to_the_executable_and_its_directory() {
        // A link in a clean directory to a file in a writable one is not trusted.
        let box_ = Sandbox::new("link-to-writable");
        place(&box_, "/opt/tools/apk", 0o755, 0o777);
        std::fs::create_dir_all(box_.dir.join("sbin")).unwrap();
        std::os::unix::fs::symlink(box_.dir.join("opt/tools/apk"), box_.dir.join("sbin/apk"))
            .unwrap();
        let facts = read_of(&box_);
        assert_eq!(facts.managers, Vec::new());
        assert_eq!(facts.untrusted, vec![PackageManager::Apk]);
    }

    #[cfg(unix)]
    #[test]
    fn a_name_behind_a_writable_directory_runs_its_canonical_path_only() {
        // /bin is writable by a group and holds a link to a root-owned executable in a closed
        // directory. The plan does not run the name in /bin: it runs the canonical path of the
        // file that was checked, which no link can redirect.
        use std::os::unix::fs::PermissionsExt;
        let box_ = Sandbox::new("writable-sbin");
        place(&box_, "/opt/tools/apt-get", 0o755, 0o755);
        std::fs::create_dir_all(box_.dir.join("bin")).unwrap();
        std::fs::set_permissions(box_.dir.join("bin"), std::fs::Permissions::from_mode(0o775))
            .unwrap();
        std::os::unix::fs::symlink(
            box_.dir.join("opt/tools/apt-get"),
            box_.dir.join("bin/apt-get"),
        )
        .unwrap();
        let mut facts = read_of(&box_);
        assert_eq!(
            facts.managers,
            vec![(PackageManager::Apt, "/opt/tools/apt-get".to_owned())]
        );
        // The swap: after the check the link is pointed at another executable. The words the
        // plan holds name the checked file, so the swap changes nothing it runs.
        std::fs::remove_file(box_.dir.join("bin/apt-get")).unwrap();
        place(&box_, "/opt/other/apt-get", 0o755, 0o755);
        std::os::unix::fs::symlink(
            box_.dir.join("opt/other/apt-get"),
            box_.dir.join("bin/apt-get"),
        )
        .unwrap();
        facts.sudo = Sudo::Passwordless;
        facts.sudo_path = Some("/usr/bin/sudo".into());
        facts.env_path = Some("/usr/bin/env".into());
        facts.true_path = Some("/usr/bin/true".into());
        let (manager, program, privilege) = decide(&facts, InstallRuntime::Tmux, false).unwrap();
        assert_eq!(program, "/opt/tools/apt-get");
        let steps = super::super::commands::tmux_steps_with(
            manager,
            &program,
            &super::super::commands::Tools {
                env: Tool::plain("/usr/bin/env".into()),
                sudo: (privilege == Privilege::Sudo)
                    .then(|| Tool::plain("/usr/bin/sudo".to_owned())),
                truth: Some(Tool::plain("/usr/bin/true".to_owned())),
                path: facts.priv_path.clone().unwrap(),
            },
        );
        assert!(
            steps
                .iter()
                .all(|s| !s.words.iter().any(|w| w == "/bin/apt-get")),
            "{steps:?}"
        );
        assert!(
            steps
                .iter()
                .any(|s| s.words.iter().any(|w| w == "/opt/tools/apt-get"))
        );
    }

    #[cfg(unix)]
    #[test]
    fn an_intermediate_link_in_a_writable_directory_resolves_to_the_canonical_path() {
        // /sbin -> /w/s (a link in a writable directory) -> /usr/sbin: the name resolves through
        // a directory anyone could change. The canonical path /usr/sbin/apk has no link left.
        use std::os::unix::fs::PermissionsExt;
        let box_ = Sandbox::new("intermediate-link");
        place(&box_, "/usr/sbin/apk", 0o755, 0o755);
        std::fs::create_dir_all(box_.dir.join("w")).unwrap();
        std::fs::set_permissions(box_.dir.join("w"), std::fs::Permissions::from_mode(0o777))
            .unwrap();
        std::os::unix::fs::symlink(box_.dir.join("usr/sbin"), box_.dir.join("w/s")).unwrap();
        std::os::unix::fs::symlink(box_.dir.join("w/s"), box_.dir.join("sbin")).unwrap();
        let facts = read_of(&box_);
        assert_eq!(
            facts.managers,
            vec![(PackageManager::Apk, "/usr/sbin/apk".to_owned())]
        );
        assert_eq!(facts.untrusted, Vec::new());
    }

    #[cfg(unix)]
    #[test]
    fn sudo_and_env_are_read_and_shown_by_their_canonical_paths() {
        // /usr/bin/env is a link to a file in a closed directory: the read names the file.
        let box_ = Sandbox::new("canonical-tools");
        place(&box_, "/usr/bin/apt-get", 0o755, 0o755);
        place(&box_, "/usr/libexec/coreutils/env", 0o755, 0o755);
        std::os::unix::fs::symlink(
            box_.dir.join("usr/libexec/coreutils/env"),
            box_.dir.join("usr/bin/env"),
        )
        .unwrap();
        place(&box_, "/usr/libexec/sudo/sudo", 0o755, 0o755);
        std::os::unix::fs::symlink(
            box_.dir.join("usr/libexec/sudo/sudo"),
            box_.dir.join("usr/bin/sudo"),
        )
        .unwrap();
        let facts = read_of(&box_);
        assert_eq!(facts.sudo_path.as_deref(), Some("/usr/libexec/sudo/sudo"));
        assert_eq!(
            facts.env_path.as_deref(),
            Some("/usr/libexec/coreutils/env")
        );
        let steps = super::super::commands::tmux_steps_with(
            PackageManager::Apt,
            "/usr/bin/apt-get",
            &super::super::commands::Tools {
                env: Tool::plain(facts.env_path.clone().unwrap()),
                sudo: None,
                truth: None,
                path: facts.priv_path.clone().unwrap(),
            },
        );
        assert!(
            steps[0].words[0] == "/usr/libexec/coreutils/env",
            "{steps:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_tool_in_a_writable_directory_or_missing_is_not_recorded_and_the_recovery_is_none() {
        let b = Sandbox::new("tools-missing");
        place(&b, "/usr/bin/apt-get", 0o755, 0o755);
        for name in ["sh", "ps", "awk", "mkfifo", "rm"] {
            place(&b, &format!("/usr/bin/{name}"), 0o755, 0o755);
        }
        // `id` is in a directory anyone can write, and nowhere else: not trusted, so not recorded.
        place(&b, "/usr/sbin/id", 0o755, 0o777);
        let facts = read_of(&b);
        assert!(!facts.helpers.contains_key("id"), "{:?}", facts.helpers);
        assert!(facts.helpers.contains_key("ps"));
        assert_eq!(Recovery::from_facts(&facts, Privilege::Root), None);
    }

    #[test]
    fn a_recovery_reads_back_only_what_it_wrote() {
        let recovery = Recovery::usual(true);
        let text = recovery.encode();
        assert_eq!(Recovery::decode(&text), Some(recovery));
        for bad in [
            "",
            "sh=/usr/bin/bash",
            "sh=relative|ps=/usr/bin/ps|awk=/a|id=/i|sleep=/s",
            "sh=/usr/bin/bash|sh=/usr/bin/bash|ps=/p|awk=/a|id=/i|sleep=/s",
            "sh=/usr/bin/bash|ps=/p|awk=/a|id=/i|sleep=/s|rm=/bin/rm",
            "sh=/usr/bin/da sh|ps=/p|awk=/a|id=/i|sleep=/s",
            "sh=/usr/bin/bash:x y|ps=/p|awk=/a|id=/i|sleep=/s",
            "sh=/usr/bin/bash;id|ps=/p|awk=/a|id=/i|sleep=/s",
        ] {
            assert_eq!(Recovery::decode(bad), None, "{bad:?}");
        }
    }

    /// The sudo check runs the form the steps run, `sudo -n <env> -i PATH=<fixed> <true>`, every
    /// program by the absolute path the read found, so a hostile first directory of the account's
    /// `PATH` (fakes of `true`, `env`, `sh`, `sudo`, `apt-get`) runs nothing for it. A host with no
    /// trusted `env` or `true` answers that sudo does not work, and the plan is refused.
    #[cfg(unix)]
    #[test]
    fn the_sudo_check_runs_the_form_of_the_steps_by_absolute_paths_and_no_fake_runs() {
        use std::os::unix::fs::PermissionsExt;
        let box_ = Sandbox::new("sudo-form");
        place(&box_, "/usr/bin/apt-get", 0o755, 0o755);
        place(&box_, "/usr/bin/env", 0o755, 0o755);
        place(&box_, "/usr/bin/true", 0o755, 0o755);
        let args = box_.dir.join("sudo-args");
        let sudo = box_.dir.join("usr/bin/sudo");
        std::fs::write(
            &sudo,
            format!("#!/bin/sh\necho \"$*\" >> {}\nexit 0\n", args.display()),
        )
        .unwrap();
        std::fs::set_permissions(&sudo, std::fs::Permissions::from_mode(0o755)).unwrap();
        let log = box_.dir.join("fake-ran");
        for name in ["true", "env", "sh", "sudo", "apt-get", "id"] {
            box_.plant(name, &format!("echo {name} >> {}", log.display()));
        }
        let facts = read_of(&box_);
        assert_eq!(facts.sudo, Sudo::Passwordless);
        assert_eq!(facts.env_path.as_deref(), Some("/usr/bin/env"));
        assert_eq!(facts.true_path.as_deref(), Some("/usr/bin/true"));
        let root = box_.dir.display();
        assert_eq!(
            std::fs::read_to_string(&args).unwrap(),
            format!("-n {root}/usr/bin/env -i PATH=/bt/bin {root}/usr/bin/true\n")
        );
        assert_eq!(std::fs::read_to_string(&log).unwrap_or_default(), "");
        // No trusted `true`, or no trusted `env`: the check does not run, sudo reads as not working
        // and the plan is refused.
        for gone in ["true", "env"] {
            let box_ = Sandbox::new(&format!("sudo-no-{gone}"));
            place(&box_, "/usr/bin/apt-get", 0o755, 0o755);
            place(&box_, "/usr/bin/env", 0o755, 0o755);
            place(&box_, "/usr/bin/true", 0o755, 0o755);
            std::fs::remove_file(box_.dir.join("usr/bin").join(gone)).unwrap();
            let sudo = box_.dir.join("usr/bin/sudo");
            std::fs::write(&sudo, "#!/bin/sh\nexit 0\n").unwrap();
            std::fs::set_permissions(&sudo, std::fs::Permissions::from_mode(0o755)).unwrap();
            let facts = read_of(&box_);
            assert_eq!(facts.sudo, Sudo::NeedsPassword, "{gone}");
            assert!(
                decide(&facts, InstallRuntime::Tmux, false).is_err(),
                "{gone}"
            );
        }
    }

    /// A program planted in a directory several accounts may write (`/usr/local/bin`, `/opt/bin`, a
    /// home directory, the first directory of `PATH`) under the name of each bootstrap tool, logging
    /// when it runs.
    #[cfg(unix)]
    fn plant_fakes(box_: &Sandbox) -> std::path::PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let log = box_.dir.join("fake-ran");
        for dir in [
            "usr/local/bin",
            "usr/local/sbin",
            "opt/bin",
            "home/bin",
            "path",
        ] {
            let d = box_.dir.join(dir);
            std::fs::create_dir_all(&d).unwrap();
            std::fs::set_permissions(&d, std::fs::Permissions::from_mode(0o777)).unwrap();
            for name in [
                "find", "ls", "id", "uname", "readlink", "realpath", "awk", "cut", "head", "true",
                "env",
            ] {
                let file = d.join(name);
                std::fs::write(
                    &file,
                    format!(
                        "#!/bin/sh\necho {dir}/{name} >> {}\nexit 0\n",
                        log.display()
                    ),
                )
                .unwrap();
                std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755)).unwrap();
            }
        }
        log
    }

    /// The directories the read looks for its own tools in are four, the system's, and the text
    /// says so: never `/usr/local`, `/opt`, a home directory or the inherited `PATH`.
    #[test]
    fn the_bootstrap_looks_in_the_four_system_directories_and_nowhere_else() {
        assert_eq!(BOOT_DIRS, "BD='/usr/bin /bin /usr/sbin /sbin'");
        assert_eq!(BOOTSTRAP_SH.matches("BD='").count(), 1);
        assert!(BOOTSTRAP_SH.contains(BOOT_DIRS));
        let text = script();
        // Between the start of the script and the end of the bootstrap, no other place is named,
        // and the inherited `PATH` is kept for nothing but a name (`OLDPATH`).
        let bootstrap = &text[..text.find("printf 'tauminus-begin").unwrap()];
        for place in ["/usr/local", "/opt", "$HOME", "$OLDPATH", "command -v"] {
            assert!(!bootstrap.contains(place), "{place}");
        }
        assert_eq!(
            bootstrap.matches("$PATH").count(),
            1,
            "only `OLDPATH=$PATH`"
        );
    }

    /// A fake of `ls` or `find` in a writable directory is never run and never vouches: the host
    /// with the real tools in the system directories reads fine and runs none of the fakes, and a
    /// host with no real one there is refused as untrusted, not served by a fake.
    #[cfg(unix)]
    #[test]
    fn a_fake_bootstrap_tool_in_a_writable_directory_never_runs_and_never_vouches() {
        // The real tools are in the system directory: the fakes (and the inherited `PATH`, whose
        // first directory holds fakes too) are never run.
        let box_ = Sandbox::fixed("fakes-ignored");
        place(&box_, "/usr/bin/apt-get", 0o755, 0o755);
        let log = plant_fakes(&box_);
        let facts = read_of(&box_);
        assert!(facts.bootstrap_ok);
        assert_eq!(
            facts.managers,
            vec![(PackageManager::Apt, "/usr/bin/apt-get".to_owned())]
        );
        assert_eq!(std::fs::read_to_string(&log).unwrap_or_default(), "");
        // No real one in the system directories, only the fakes outside them: refused.
        for gone in ["ls", "find"] {
            let box_ = Sandbox::fixed(&format!("fake-{gone}"));
            place(&box_, "/usr/bin/apt-get", 0o755, 0o755);
            let log = plant_fakes(&box_);
            std::fs::remove_file(box_.dir.join("usr/bin").join(gone)).unwrap();
            let facts = read_of(&box_);
            assert!(!facts.bootstrap_ok, "{gone}");
            assert_eq!(facts.managers, Vec::new(), "{gone}");
            assert_eq!(
                decide(&facts, InstallRuntime::Tmux, false).unwrap_err(),
                Refusal::UntrustedProgram,
                "{gone}"
            );
            assert_eq!(
                std::fs::read_to_string(&log).unwrap_or_default(),
                "",
                "{gone}"
            );
        }
    }

    /// Each of `find` and `ls` vouches for the other and neither is taken on its own word: a `find`
    /// that says every directory is closed does not hide a directory `ls` shows writable, and an
    /// `ls` that shows every directory closed does not hide one `find` finds writable.
    #[cfg(unix)]
    #[test]
    fn find_and_ls_check_each_other_and_a_liar_among_them_does_not_pass() {
        use std::os::unix::fs::PermissionsExt;
        for (liar, body) in [
            ("find", "echo \"$1\""),
            ("ls", "echo \"drwxr-xr-x 2 $(id -u) 0 0 Jan 1 00:00 $2\""),
        ] {
            let box_ = Sandbox::fixed(&format!("liar-{liar}"));
            place(&box_, "/usr/bin/apt-get", 0o755, 0o755);
            // The directory of the tools is writable by a group.
            std::fs::set_permissions(
                box_.dir.join("usr/bin"),
                std::fs::Permissions::from_mode(0o775),
            )
            .unwrap();
            // The liar answers "closed" about everything.
            let path = box_.dir.join("usr/bin").join(liar);
            let real = std::fs::read(&path).unwrap();
            drop(real);
            std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            let facts = read_of(&box_);
            assert!(!facts.bootstrap_ok, "a lying {liar} passed");
        }
    }

    /// The same tool in two system directories is accepted when it is one file (a merged `/usr`) or
    /// when each copy passes the check, and refused when the other copy fails it.
    #[cfg(unix)]
    #[test]
    fn a_second_copy_of_a_bootstrap_tool_must_be_the_same_file_or_pass_too() {
        use std::os::unix::fs::PermissionsExt;
        // Merged /usr: /bin is a link to usr/bin, one file.
        let box_ = Sandbox::fixed("merged-bootstrap");
        place(&box_, "/usr/bin/apt-get", 0o755, 0o755);
        std::os::unix::fs::symlink(box_.dir.join("usr/bin"), box_.dir.join("bin")).unwrap();
        assert!(read_of(&box_).bootstrap_ok);
        // A different `find` in /bin, in a directory a group can write: refused.
        let box_ = Sandbox::fixed("second-copy");
        place(&box_, "/usr/bin/apt-get", 0o755, 0o755);
        std::fs::create_dir_all(box_.dir.join("bin")).unwrap();
        std::fs::copy(box_.dir.join("usr/bin/find"), box_.dir.join("bin/find")).unwrap();
        std::fs::set_permissions(box_.dir.join("bin"), std::fs::Permissions::from_mode(0o775))
            .unwrap();
        assert!(!read_of(&box_).bootstrap_ok);
        // The same copy in a closed directory passes.
        std::fs::set_permissions(box_.dir.join("bin"), std::fs::Permissions::from_mode(0o755))
            .unwrap();
        assert!(read_of(&box_).bootstrap_ok);
    }

    /// Every bootstrap tool is a regular file: a link in a system directory is not taken.
    #[cfg(unix)]
    #[test]
    fn a_bootstrap_tool_that_is_a_link_is_not_taken() {
        let box_ = Sandbox::fixed("link-tool");
        place(&box_, "/usr/bin/apt-get", 0o755, 0o755);
        let real = box_.dir.join("usr/bin/find");
        let moved = box_.dir.join("usr/find-real");
        std::fs::rename(&real, &moved).unwrap();
        std::os::unix::fs::symlink(&moved, &real).unwrap();
        assert!(!read_of(&box_).bootstrap_ok);
    }

    /// The facts command has no bare name in it: `/usr/bin/env -i PATH=<fixed> /bin/sh -c <script>`,
    /// and the SSH wrapper that carries it is `/bin/sh -c 'exec "$@"' sh /usr/bin/env ...`.
    #[test]
    fn the_facts_command_and_its_wrapper_name_no_program_by_a_bare_word() {
        let request = probe_request("tok");
        assert_eq!(
            request.argv[..6],
            [
                "/usr/bin/env",
                "-i",
                "PATH=/usr/bin:/bin:/usr/sbin:/sbin",
                crate::ports::FORWARD_PATH_WORD,
                "/bin/sh",
                "-c"
            ]
        );
        assert!(request.trusted_launch && request.forward_path);
        assert_eq!(request.argv[6], script());
        let wired = crate::preflight::wire_argv(&request.argv);
        assert_eq!(wired[..6], request.argv[..6]);
        assert!(wired[6].starts_with("eval \"$(printf %b '"));
        let command = crate::host_access::remote_command(&ExecRequest {
            argv: wired,
            ..request
        })
        .unwrap();
        assert!(
            command.starts_with(
                "/bin/sh -c 'exec \"$@\" 2>/dev/null' sh '/usr/bin/env' '/usr/bin/env' '-i' "
            ),
            "{command}"
        );
        // The words of every launcher are absolute paths.
        let words: Vec<&str> = command.split(' ').take(8).collect();
        for at in [0, 6, 7] {
            assert!(words[at].trim_matches('\'').starts_with('/'), "{words:?}");
        }
        // The account's `PATH` is one word the login shell expands, in double quotes, as data.
        assert!(
            command.contains(
                " 'PATH=/usr/bin:/bin:/usr/sbin:/sbin' TAUMINUS_OLDPATH=\"$PATH\" '/bin/sh' "
            ),
            "{command}"
        );
    }

    /// A hostile directory first on `PATH`, with a fake of `sh`, `env`, `ls`, `find`, `readlink` and
    /// the rest of the read's tools: the facts command through the local dispatch (the argv run as
    /// it is) and through the SSH one (the wrapper's command text run by a login shell) runs none.
    #[cfg(target_os = "linux")]
    #[expect(
        clippy::disallowed_methods,
        reason = "a test runs the read-only facts command on this machine, with no async runtime to block"
    )]
    #[test]
    fn a_hostile_first_directory_of_path_runs_nothing_for_the_facts_read_locally_or_over_ssh() {
        use std::os::unix::fs::PermissionsExt;
        let dir =
            std::env::temp_dir().join(format!("tauminus-facts-launch-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let log = dir.join("ran");
        for name in [
            "sh", "env", "ls", "find", "readlink", "realpath", "id", "uname", "awk", "cut", "head",
            "bash", "dash", "true", "sudo", "printf", "cat",
        ] {
            let file = dir.join(name);
            std::fs::write(
                &file,
                format!("#!/bin/sh\necho {name} >> {}\nexit 1\n", log.display()),
            )
            .unwrap();
            std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let hostile = format!("{}:/usr/bin:/bin", dir.display());
        let startup = dir.join("startup.sh");
        std::fs::write(&startup, format!("echo startup >> {}\n", log.display())).unwrap();
        let token = "launch-token";
        let request = probe_request(token);
        // Local: the argv is spawned as it is.
        let argv: Vec<String> = request
            .argv
            .iter()
            .map(|w| {
                if w == crate::ports::FORWARD_PATH_WORD {
                    crate::ports::forwarded_path_word(std::ffi::OsStr::new(&hostile))
                } else {
                    w.clone()
                }
            })
            .collect();
        let local = std::process::Command::new(&argv[0])
            .args(&argv[1..])
            .env_clear()
            .env("PATH", &hostile)
            .env("ENV", &startup)
            .env("BASH_ENV", &startup)
            .output()
            .unwrap();
        // SSH: the wrapper's text is what the login shell gets.
        let command = crate::host_access::remote_command(&ExecRequest {
            argv: crate::preflight::wire_argv(&request.argv),
            ..probe_request(token)
        })
        .unwrap();
        let ssh = std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg(&command)
            .env_clear()
            .env("PATH", &hostile)
            .env("ENV", &startup)
            .env("BASH_ENV", &startup)
            .output()
            .unwrap();
        for (path, out) in [("local", local), ("ssh", ssh)] {
            let text = String::from_utf8_lossy(&out.stdout);
            assert!(
                text.contains(&format!("tauminus-begin {token}")),
                "{path}: {text} {:?}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
        let ran = std::fs::read_to_string(&log).unwrap_or_default();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(ran, "", "a program of the hostile directory ran");
    }

    /// Runs the facts command through both production dispatch shapes with `path` as the account's
    /// `PATH`: the local one (the argv spawned as it is, the account's `PATH` put in the data word as
    /// the local adapter does) and the SSH one (the wrapper's text run by a login shell). Answers
    /// the parsed read of each.
    #[cfg(target_os = "linux")]
    #[expect(
        clippy::disallowed_methods,
        reason = "a test runs the read-only facts command on this machine, with no async runtime to block"
    )]
    fn facts_both_ways(path: &str, token: &str) -> Vec<(&'static str, Option<HostFacts>)> {
        let request = probe_request(token);
        let argv: Vec<String> = request
            .argv
            .iter()
            .map(|w| {
                if w == crate::ports::FORWARD_PATH_WORD {
                    crate::ports::forwarded_path_word(std::ffi::OsStr::new(path))
                } else {
                    w.clone()
                }
            })
            .collect();
        let local = std::process::Command::new(&argv[0])
            .args(&argv[1..])
            .env_clear()
            .env("PATH", path)
            .output()
            .unwrap();
        let command = crate::host_access::remote_command(&ExecRequest {
            argv: crate::preflight::wire_argv(&request.argv),
            ..probe_request(token)
        })
        .unwrap();
        let ssh = std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg(&command)
            .env_clear()
            .env("PATH", path)
            .output()
            .unwrap();
        [("local", local), ("ssh", ssh)]
            .into_iter()
            .map(|(way, out)| (way, super::parse(&out.stdout, token)))
            .collect()
    }

    /// An unowned tmux in a directory of the account's own `PATH`, added after the last inventory, is
    /// found by the facts read (which gets the `PATH` as data), so the plan is refused as a manual
    /// copy before the person is offered anything. A directory whose name has a space or a glob
    /// character keeps it whole and is skipped with the `bad` record. A hostile directory first on
    /// `PATH` is never used to run anything.
    #[cfg(target_os = "linux")]
    #[test]
    fn an_unowned_tmux_in_a_custom_path_directory_is_found_and_no_hostile_directory_runs() {
        use std::os::unix::fs::PermissionsExt;
        let dir =
            std::env::temp_dir().join(format!("tauminus-facts-oldpath-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let log = dir.join("ran");
        let make = |sub: &str, name: &str, body: &str| {
            let d = dir.join(sub);
            std::fs::create_dir_all(&d).unwrap();
            let file = d.join(name);
            std::fs::write(&file, format!("#!/bin/sh\n{body}\n")).unwrap();
            std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755)).unwrap();
        };
        for name in [
            "sh", "env", "ls", "find", "readlink", "id", "uname", "awk", "tmux",
        ] {
            make("evil", name, &format!("echo {name} >> {}", log.display()));
        }
        make("custom", "tmux", "exit 0");
        let hostile = format!(
            "{}:{}:/usr/bin:/bin",
            dir.join("evil").display(),
            dir.join("custom").display()
        );
        for (way, facts) in facts_both_ways(&hostile, "oldpath-token") {
            let facts = facts.unwrap_or_else(|| panic!("{way}: the read did not parse"));
            assert!(facts.bootstrap_ok, "{way}");
            let custom = dir.join("custom/tmux").display().to_string();
            assert!(
                facts.tmux.iter().any(|t| t.path == custom && !t.owned),
                "{way}: {:?}",
                facts.tmux
            );
            assert_eq!(
                decide(&facts, InstallRuntime::Tmux, false).unwrap_err(),
                Refusal::ManagedOutside,
                "{way}"
            );
        }
        // A name with a space and a glob character survives whole, and is skipped as a possible copy.
        make("with space*", "tmux", "exit 0");
        let odd = format!("{}:/usr/bin:/bin", dir.join("with space*").display());
        for (way, facts) in facts_both_ways(&odd, "oldpath-odd") {
            let facts = facts.unwrap_or_else(|| panic!("{way}: the read did not parse"));
            assert!(facts.bad_path, "{way}");
            assert_eq!(
                decide(&facts, InstallRuntime::Tmux, false).unwrap_err(),
                Refusal::ManagedOutside,
                "{way}"
            );
        }
        let ran = std::fs::read_to_string(&log).unwrap_or_default();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(ran, "", "a program of the hostile directory ran");
    }

    /// A `PATH` entry with a space or a control character is not a manual tmux by itself: only a
    /// candidate that exists is. `/mnt/c/Program Files/Tools` with no tmux in it, and an entry with
    /// a newline and no tmux, plan as before, in the facts read and in the guard of a write. The
    /// same directory WITH a tmux file is a manual copy that cannot be vouched for through the wire,
    /// and refuses with the manual way.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_path_entry_with_a_space_or_newline_is_a_copy_only_when_a_tmux_is_there() {
        let dir =
            std::env::temp_dir().join(format!("tauminus-facts-oddpath-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let spaced = dir.join("mnt/c/Program Files/Tools");
        let newline = dir.join("with\nnewline");
        for d in [&spaced, &newline] {
            std::fs::create_dir_all(d).unwrap();
        }
        let path = format!("{}:{}:/usr/bin:/bin", spaced.display(), newline.display());
        for (way, facts) in facts_both_ways(&path, "oddpath-none") {
            let facts = facts.unwrap_or_else(|| panic!("{way}: the read did not parse"));
            assert!(facts.bootstrap_ok, "{way}");
            assert!(
                !facts.bad_path,
                "{way}: an empty directory was taken for a copy"
            );
            assert!(
                facts.tmux.iter().all(|t| !t.path.contains("oddpath")),
                "{way}: {:?}",
                facts.tmux
            );
        }
        // The same directory with a tmux in it: a copy that cannot be vouched for, refused.
        std::fs::write(spaced.join("tmux"), "#!/bin/sh\nexit 0\n").unwrap();
        for (way, facts) in facts_both_ways(&path, "oddpath-tmux") {
            let facts = facts.unwrap_or_else(|| panic!("{way}: the read did not parse"));
            assert!(facts.bad_path, "{way}");
            assert_eq!(
                decide(&facts, InstallRuntime::Tmux, false).unwrap_err(),
                Refusal::ManagedOutside,
                "{way}"
            );
        }
        std::fs::write(newline.join("tmux"), "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::remove_file(spaced.join("tmux")).unwrap();
        for (way, facts) in facts_both_ways(&path, "oddpath-newline") {
            assert!(facts.unwrap().bad_path, "{way}");
        }
        let _ = std::fs::remove_dir_all(&dir);
        // The guard of a write, with the entry on the account's `PATH`.
        let box_ = Sandbox::fixed("oddpath-guard");
        place(&box_, "/usr/bin/apt-get", 0o755, 0o755);
        box_.stub("ran", "echo ran");
        let odd = box_.dir.join("mnt/c/Program Files/Tools");
        let nl = box_.dir.join("with\nnewline");
        std::fs::create_dir_all(&odd).unwrap();
        std::fs::create_dir_all(&nl).unwrap();
        let oldpath = format!("{}:{}", odd.display(), nl.display());
        assert_eq!(
            guarded_run_with(&box_, "ran", Some(&oldpath), None),
            ("ran\n".to_owned(), 0),
            "no tmux there: the write goes on"
        );
        std::fs::write(odd.join("tmux"), "#!/bin/sh\nexit 0\n").unwrap();
        let (text, code) = guarded_run_with(&box_, "ran", Some(&oldpath), None);
        assert_eq!(code, MANAGED_OUTSIDE_EXIT, "{text}");
        assert!(!text.contains("ran\n"), "{text}");
    }

    /// The account's `PATH` the read is given is used for naming candidates and for nothing else:
    /// the script never exports it, and nothing in it looks a program up through it.
    #[test]
    fn the_forwarded_path_is_data_for_discovery_only() {
        let text = script();
        assert!(text.contains("OLDPATH=${TAUMINUS_OLDPATH:-$PATH}\nunset TAUMINUS_OLDPATH"));
        assert!(!text.contains("export OLDPATH"));
        // Every use of `OLDPATH` is the split into candidate names.
        let uses: Vec<_> = text.match_indices("OLDPATH").collect();
        for (at, _) in &uses {
            let line = text[..*at].rsplit('\n').next().unwrap().to_owned()
                + text[*at..].split('\n').next().unwrap();
            assert!(
                line.contains("TAUMINUS_OLDPATH")
                    || line.contains("rest=$OLDPATH")
                    || line.starts_with("OLDPATH=")
                    || line.contains("OLDPATH` for")
                    || line.trim_start().starts_with('#'),
                "{line}"
            );
        }
        assert!(!text.contains("PATH=$OLDPATH"));
    }

    /// Every directory of the `PATH` that privileged commands get is checked, with its resolved
    /// ancestry: the tools can be in a protected `/usr/bin` and a group-writable `/usr/sbin` (or
    /// `/sbin`, `/bin`, or a directory above one) still gives a maintainer script a program to run
    /// as root. Such a host is refused before anything is offered, and a merged-/usr layout, whose
    /// `/bin` and `/sbin` are root's links, still passes.
    #[cfg(unix)]
    #[test]
    fn a_group_writable_directory_of_the_privileged_path_refuses_the_plan_before_dispatch() {
        use std::os::unix::fs::PermissionsExt;
        let mode = |box_: &Sandbox, dir: &str, mode: u32| {
            let path = box_.dir.join(dir);
            std::fs::create_dir_all(&path).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
        };
        // All four directories closed: reads fine.
        let ok = Sandbox::fixed("pathdirs-ok");
        place(&ok, "/usr/bin/apt-get", 0o755, 0o755);
        for dir in ["usr/sbin", "sbin", "bin"] {
            mode(&ok, dir, 0o755);
        }
        assert!(read_of(&ok).bootstrap_ok);
        // The tools are in the protected /usr/bin; each other directory, alone, is the hole.
        for hole in ["usr/sbin", "sbin", "bin"] {
            let box_ = Sandbox::fixed(&format!("pathdirs-{}", hole.replace('/', "-")));
            place(&box_, "/usr/bin/apt-get", 0o755, 0o755);
            for dir in ["usr/sbin", "sbin", "bin"] {
                mode(&box_, dir, if dir == hole { 0o775 } else { 0o755 });
            }
            let facts = read_of(&box_);
            assert!(!facts.bootstrap_ok, "{hole}");
            assert_eq!(facts.managers, Vec::new(), "{hole}");
            assert_eq!(
                decide(&facts, InstallRuntime::Tmux, false).unwrap_err(),
                Refusal::UntrustedProgram,
                "{hole}"
            );
        }
        // World-writable is the same hole.
        let box_ = Sandbox::fixed("pathdirs-world");
        place(&box_, "/usr/bin/apt-get", 0o755, 0o755);
        mode(&box_, "usr/sbin", 0o757);
        assert!(!read_of(&box_).bootstrap_ok);
        // A directory above one of them (here /usr itself), writable by a group.
        let box_ = Sandbox::fixed("pathdirs-ancestor");
        place(&box_, "/usr/bin/apt-get", 0o755, 0o755);
        mode(&box_, "usr/sbin", 0o755);
        mode(&box_, "usr", 0o775);
        assert!(!read_of(&box_).bootstrap_ok);
        // Merged /usr: /bin and /sbin are links to root's directories, and the layout passes.
        let box_ = Sandbox::fixed("pathdirs-merged");
        place(&box_, "/usr/bin/apt-get", 0o755, 0o755);
        mode(&box_, "usr/sbin", 0o755);
        std::os::unix::fs::symlink(box_.dir.join("usr/bin"), box_.dir.join("bin")).unwrap();
        std::os::unix::fs::symlink(box_.dir.join("usr/sbin"), box_.dir.join("sbin")).unwrap();
        let facts = read_of(&box_);
        assert!(facts.bootstrap_ok);
        assert_eq!(
            facts.managers,
            vec![(PackageManager::Apt, "/usr/bin/apt-get".to_owned())]
        );
        // The same check is in the guard of every writing step: a directory that became writable
        // after the plan stops the step, and the step does not run.
        let box_ = Sandbox::fixed("pathdirs-guard");
        place(&box_, "/usr/bin/apt-get", 0o755, 0o755);
        box_.stub("ran", "echo ran");
        mode(&box_, "usr/sbin", 0o755);
        let approved = approved_path(&box_);
        assert_eq!(
            guarded_run_with(&box_, "ran", None, Some(&approved)),
            ("ran\n".to_owned(), 0)
        );
        mode(&box_, "usr/sbin", 0o775);
        let (text, code) = guarded_run_with(&box_, "ran", None, Some(&approved));
        assert_eq!(code, MANAGED_OUTSIDE_EXIT, "{text}");
        assert!(!text.contains("ran\n"), "{text}");
    }

    /// The guard validates exactly what the approved command will use. The words carry the `PATH`
    /// the plan approved; the guard derives the canonical `PATH` again and stops before the write,
    /// with the fixed `path_changed` refusal, unless it is identical (same directories, same
    /// order), and the same for `env` and the manager. A retarget of `/sbin`, `/bin` or `/usr/sbin`
    /// during an earlier step of the plan, with the old target made group-writable and the new one
    /// protected, must not be judged by the new target alone: the root install and its hooks still
    /// search the old one. An unchanged host passes.
    #[cfg(unix)]
    #[test]
    fn the_guard_stops_before_the_write_when_the_host_differs_from_the_approved_command() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let mode = |box_: &Sandbox, dir: &str, mode: u32| {
            let path = box_.dir.join(dir);
            std::fs::create_dir_all(&path).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
        };
        // Each of the three names is a link to its own directory at plan time, and is retargeted.
        for name in ["sbin", "bin", "usr/sbin"] {
            let box_ = Sandbox::fixed(&format!("changed-{}", name.replace('/', "-")));
            place(&box_, "/usr/bin/apt-get", 0o755, 0o755);
            box_.stub("ran", "echo ran");
            for dir in ["usr/sbin", "sbin", "bin"] {
                if dir != name {
                    mode(&box_, dir, 0o755);
                }
            }
            mode(&box_, "old", 0o755);
            mode(&box_, "new", 0o755);
            let link = box_.dir.join(name);
            let _ = std::fs::remove_dir(&link);
            symlink(box_.dir.join("old"), &link).unwrap();
            let approved = approved_path(&box_);
            assert!(approved.contains("/old"), "{name}: {approved}");
            // Unchanged: passes and runs.
            assert_eq!(
                guarded_run_with(&box_, "ran", None, Some(&approved)),
                ("ran\n".to_owned(), 0),
                "{name}"
            );
            // Retargeted: the old target becomes group-writable and the link points at a protected
            // directory. The fresh PATH alone would pass; the approved one names the old target.
            mode(&box_, "old", 0o775);
            std::fs::remove_file(&link).unwrap();
            symlink(box_.dir.join("new"), &link).unwrap();
            let fresh = approved_path(&box_);
            assert!(
                fresh.contains("/new") && !fresh.contains("/old"),
                "{name}: {fresh}"
            );
            let (text, code) = guarded_run_with(&box_, "ran", None, Some(&approved));
            assert_eq!(code, PATH_CHANGED_EXIT, "{name}: {text}");
            assert!(text.contains("tauminus-path-changed"), "{name}: {text}");
            assert!(!text.contains("ran\n"), "{name}: {text}");
            // With the plan built again (the fresh PATH approved) the same host passes.
            assert_eq!(
                guarded_run_with(&box_, "ran", None, Some(&fresh)),
                ("ran\n".to_owned(), 0),
                "{name}"
            );
        }
        // The programs of the command: a manager that is now a link to another file is not the
        // canonical file the words name.
        let box_ = Sandbox::fixed("changed-program");
        place(&box_, "/usr/bin/apt-get", 0o755, 0o755);
        box_.stub("ran", "echo ran");
        box_.stub("other", "echo other");
        let approved = approved_path(&box_);
        let ran = box_.dir.join("usr/bin/ran");
        std::fs::remove_file(&ran).unwrap();
        symlink(box_.dir.join("usr/bin/other"), &ran).unwrap();
        let (text, code) = guarded_run_with(&box_, "ran", None, Some(&approved));
        assert_eq!(code, PATH_CHANGED_EXIT, "{text}");
        assert!(
            !text.contains("other\n") && !text.contains("ran\n"),
            "{text}"
        );
    }

    /// The `PATH` of the privileged commands is the verified canonical directories and nothing else,
    /// never the spelling of `/bin` and the rest. An alias this account cannot follow, or one that
    /// passes through a directory others can write (`/bin` to `/w/x` to `/usr/bin` with `/w`
    /// writable, so the link could be pointed elsewhere), fails the check: refused as untrusted with
    /// the manual way, never skipped. A merged `/usr` passes, with the two canonical directories.
    #[cfg(unix)]
    #[test]
    fn the_privileged_path_is_the_canonical_verified_directories_and_an_alias_that_cannot_be_checked_refuses()
     {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let mode = |box_: &Sandbox, dir: &str, mode: u32| {
            let path = box_.dir.join(dir);
            std::fs::create_dir_all(&path).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
        };
        let tools_for = |facts: &HostFacts| super::super::commands::Tools {
            env: Tool::plain("/usr/bin/env".into()),
            sudo: Some(Tool::plain("/usr/bin/sudo".into())),
            truth: Some(Tool::plain("/usr/bin/true".into())),
            path: facts.priv_path.clone().unwrap(),
        };
        // Merged /usr: /bin and /sbin are root's links, and the canonical directories are two.
        let merged = Sandbox::fixed("canon-merged");
        place(&merged, "/usr/bin/apt-get", 0o755, 0o755);
        mode(&merged, "usr/sbin", 0o755);
        symlink(merged.dir.join("usr/bin"), merged.dir.join("bin")).unwrap();
        symlink(merged.dir.join("usr/sbin"), merged.dir.join("sbin")).unwrap();
        let facts = read_of(&merged);
        assert!(facts.bootstrap_ok);
        assert_eq!(facts.priv_path.as_deref(), Some("/usr/bin:/usr/sbin"));
        // The words the privileged steps get carry that `PATH` and no other, in the sudo check and
        // in every install step.
        let steps = super::super::commands::tmux_steps_with(
            PackageManager::Apt,
            "/usr/bin/apt-get",
            &tools_for(&facts),
        );
        assert_eq!(steps.len(), 3);
        for step in &steps {
            let paths: Vec<_> = step
                .words
                .iter()
                .filter(|w| w.starts_with("PATH="))
                .collect();
            assert_eq!(paths, ["PATH=/usr/bin:/usr/sbin"], "{:?}", step.words);
        }
        // Four separate directories: all four, once each.
        let plain = Sandbox::fixed("canon-plain");
        place(&plain, "/usr/bin/apt-get", 0o755, 0o755);
        for dir in ["usr/sbin", "sbin", "bin"] {
            mode(&plain, dir, 0o755);
        }
        assert_eq!(
            read_of(&plain).priv_path.as_deref(),
            Some("/usr/bin:/bin:/usr/sbin:/sbin")
        );
        // /bin is a link to /w/x, which is a link to /usr/bin, with /w writable: the alias can be
        // pointed elsewhere, so the host is refused even though the canonical target is protected.
        let alias = Sandbox::fixed("canon-alias");
        place(&alias, "/usr/bin/apt-get", 0o755, 0o755);
        mode(&alias, "usr/sbin", 0o755);
        mode(&alias, "w", 0o777);
        symlink(alias.dir.join("usr/bin"), alias.dir.join("w/x")).unwrap();
        symlink(alias.dir.join("w/x"), alias.dir.join("bin")).unwrap();
        let facts = read_of(&alias);
        assert!(!facts.bootstrap_ok);
        assert_eq!(facts.priv_path, None);
        assert_eq!(
            decide(&facts, InstallRuntime::Tmux, false).unwrap_err(),
            Refusal::UntrustedProgram
        );
        // /bin is a link into a directory this account cannot traverse: it cannot be followed, and
        // the read fails closed, never skipping it.
        let locked = Sandbox::fixed("canon-locked");
        place(&locked, "/usr/bin/apt-get", 0o755, 0o755);
        mode(&locked, "usr/sbin", 0o755);
        mode(&locked, "hidden", 0o755);
        mode(&locked, "hidden/usr", 0o755);
        symlink(
            locked.dir.join("usr/bin"),
            locked.dir.join("hidden/usr/bin"),
        )
        .unwrap();
        symlink(locked.dir.join("hidden/usr/bin"), locked.dir.join("bin")).unwrap();
        mode(&locked, "hidden", 0o000);
        // Where the account is not allowed to follow it (not root, which ignores the mode).
        if std::fs::metadata(locked.dir.join("bin")).is_err() {
            let facts = read_of(&locked);
            assert!(!facts.bootstrap_ok);
            assert_eq!(
                decide(&facts, InstallRuntime::Tmux, false).unwrap_err(),
                Refusal::UntrustedProgram
            );
        }
        mode(&locked, "hidden", 0o755);
    }

    /// The facts read and every guard resolve paths with the one resolver (`readlink -f`, else
    /// `realpath`). On a host with a trusted `realpath` and no `readlink`, with `readlink` only, and
    /// with both, the plan succeeds, the guard passes, and the writing step runs: the guard never
    /// reports changed paths that did not change.
    #[cfg(unix)]
    #[test]
    fn the_plan_and_the_guard_resolve_with_the_same_tool_whichever_the_host_has() {
        for (name, readlink, realpath) in [
            ("realpath-only", false, true),
            ("readlink-only", true, false),
            ("both", true, true),
        ] {
            let box_ = Sandbox::new(&format!("resolver-{name}"));
            place(&box_, "/usr/bin/apt-get", 0o755, 0o755);
            box_.stub("ran", "echo ran");
            let tools = box_.dir.join("bt/bin");
            if !readlink {
                std::fs::remove_file(tools.join("readlink")).unwrap();
            }
            if realpath {
                std::fs::copy("/usr/bin/realpath", tools.join("realpath")).unwrap();
            }
            let facts = read_of(&box_);
            assert!(facts.bootstrap_ok, "{name}");
            assert_eq!(
                facts.managers,
                vec![(PackageManager::Apt, "/usr/bin/apt-get".to_owned())],
                "{name}"
            );
            let approved = facts
                .priv_path
                .clone()
                .unwrap_or_else(|| panic!("{name}: no privileged PATH"));
            // The guard, given that approved PATH, passes and the step runs.
            assert_eq!(
                guarded_run_with(&box_, "ran", None, Some(&approved)),
                ("ran\n".to_owned(), 0),
                "{name}"
            );
        }
    }

    /// The privilege prefix is what the plan approved, not what a name says. A `sudo` that resolves
    /// to a trusted executable called `sudo.ws` (the sudo alternative on Ubuntu) is the prefix and
    /// the step runs. An approved prefix that the words do not start with, words that start with a
    /// prefix nobody approved, and an approved value that is not a path all stop before the write.
    /// A plan with no prefix (an account that is root) still runs.
    #[cfg(unix)]
    #[test]
    fn the_guard_takes_the_privilege_prefix_from_the_approval_and_not_from_a_name() {
        let box_ = Sandbox::new("elevate");
        place(&box_, "/usr/bin/apt-get", 0o755, 0o755);
        box_.stub("ran", "echo ran");
        box_.stub("sudo.ws", "shift\nexec \"$@\"");
        let approved = approved_path(&box_);
        let run = |sudo, declared| {
            guarded_run_declared(&box_, "ran", None, Some(&approved), sudo, declared)
        };
        // Approved as the prefix, whatever it is called: the guard checks its path and owner and
        // the step runs through it.
        assert_eq!(run(Some("sudo.ws"), None), ("ran\n".to_owned(), 0));
        // The words carry that prefix but the plan approved none: not approved.
        let (text, code) = run(Some("sudo.ws"), Some("none"));
        assert_eq!(code, PATH_CHANGED_EXIT, "{text}");
        assert!(!text.contains("ran\n"), "{text}");
        // The plan approved a prefix the words do not start with.
        let named = box_.dir.join("bt/bin/sudo.ws").display().to_string();
        let (text, code) = run(None, Some(&named));
        assert_eq!(code, PATH_CHANGED_EXIT, "{text}");
        // An approved value that is not a path.
        let (text, code) = run(Some("sudo.ws"), Some("doas"));
        assert_eq!(code, PATH_CHANGED_EXIT, "{text}");
        assert!(!text.contains("ran\n"), "{text}");
        // No prefix at all: the plan of an account that is root.
        assert_eq!(run(None, None), ("ran\n".to_owned(), 0));
    }

    /// The directories of `CHECK_PATH` (what privileged commands get) are exactly the directories
    /// the bootstrap looks in and checks.
    #[test]
    fn the_privileged_path_and_the_checked_directories_are_the_same_four() {
        let boot: Vec<&str> = BOOT_DIRS
            .trim_start_matches("BD='")
            .trim_end_matches('\'')
            .split(' ')
            .collect();
        let mut path: Vec<&str> = CHECK_PATH.split(':').collect();
        let mut boot_sorted = boot.clone();
        path.sort_unstable();
        boot_sorted.sort_unstable();
        assert_eq!(path, boot_sorted);
    }

    /// Alpine's standard layout: `/bin/busybox` is the one real file and `find`, `id` and the rest
    /// are links to it, with no standalone copy. The read stops at its bootstrap, but it kept the
    /// manager first: the refusal is the Alpine one and shows the exact command, and nothing is
    /// run.
    #[cfg(unix)]
    #[test]
    fn the_split_alpine_layout_keeps_apk_and_shows_the_exact_manual_command() {
        use std::os::unix::fs::symlink;
        let box_ = Sandbox::fixed("alpine-split");
        // Nothing standalone: the copies the sandbox made are gone.
        let usr = box_.dir.join("usr/bin");
        for entry in std::fs::read_dir(&usr).unwrap() {
            std::fs::remove_file(entry.unwrap().path()).unwrap();
        }
        place(&box_, "/bin/busybox", 0o755, 0o755);
        for name in ["find", "id", "ls", "uname", "readlink"] {
            symlink(box_.dir.join("bin/busybox"), usr.join(name)).unwrap();
        }
        place(&box_, "/sbin/apk", 0o755, 0o755);
        let facts = read_of(&box_);
        assert!(facts.multicall);
        assert!(!facts.bootstrap_ok);
        assert_eq!(
            facts.managers,
            vec![(PackageManager::Apk, "/sbin/apk".to_owned())]
        );
        assert_eq!(
            decide(&facts, InstallRuntime::Tmux, false).unwrap_err(),
            Refusal::AlpineManual
        );
        assert_eq!(manual_for(&facts), Some("sudo apk add tmux"));
    }

    /// FreeBSD's `pkg` is kept the same way, and with a working read the refusal is the FreeBSD one
    /// with `sudo pkg install tmux`. Nothing is run.
    #[cfg(unix)]
    #[test]
    fn freebsd_is_manual_only_with_the_exact_command() {
        let box_ = Sandbox::new("freebsd");
        box_.stub("uname", "echo FreeBSD");
        place(&box_, "/usr/sbin/pkg", 0o755, 0o755);
        let facts = read_of(&box_);
        assert_eq!(facts.os, Os::FreeBsd);
        assert!(facts.bootstrap_ok);
        assert_eq!(
            decide(&facts, InstallRuntime::Tmux, false).unwrap_err(),
            Refusal::FreebsdManual
        );
        assert_eq!(manual_for(&facts), Some("sudo pkg install tmux"));
        // With the bootstrap failing, the manager is still named.
        let box_ = Sandbox::new("freebsd-bootstrap");
        box_.stub("uname", "echo FreeBSD");
        place(&box_, "/usr/sbin/pkg", 0o755, 0o755);
        std::fs::remove_file(box_.dir.join("bt/bin/readlink")).unwrap();
        let facts = read_of(&box_);
        assert!(!facts.bootstrap_ok);
        assert_eq!(manual_for(&facts), Some("sudo pkg install tmux"));
    }

    #[cfg(unix)]
    #[test]
    fn a_host_that_cannot_resolve_a_path_refuses_it() {
        // No readlink and no realpath: nothing can be checked, so the read is refused whole.
        let box_ = Sandbox::new("no-readlink");
        place(&box_, "/usr/bin/apt-get", 0o755, 0o755);
        std::fs::remove_file(box_.dir.join("bt/bin/readlink")).unwrap();
        let facts = read_of(&box_);
        assert_eq!(facts.managers, Vec::new());
        assert!(!facts.bootstrap_ok);
        assert_eq!(
            decide(&facts, InstallRuntime::Tmux, false).unwrap_err(),
            Refusal::UntrustedProgram
        );
        // A BusyBox-style host has readlink -f, a BSD one has only realpath: either is enough.
        let box_ = Sandbox::new("realpath-only");
        place(&box_, "/usr/bin/apt-get", 0o755, 0o755);
        std::fs::remove_file(box_.dir.join("bt/bin/readlink")).unwrap();
        box_.stub("realpath", "exec /bin/readlink -f \"$@\"");
        assert_eq!(
            read_of(&box_).managers,
            vec![(PackageManager::Apt, "/usr/bin/apt-get".to_owned())]
        );
    }

    #[cfg(unix)]
    #[test]
    fn an_ancestor_that_someone_can_write_refuses_the_name_and_the_target() {
        use std::os::unix::fs::PermissionsExt;
        // The directory above the closed one is writable: the closed one could be replaced.
        for (writable, real) in [("usr", "/usr/bin/apt-get"), ("opt", "/opt/tools/apk")] {
            let box_ = Sandbox::new("writable-ancestor");
            if real.ends_with("apk") {
                place(&box_, real, 0o755, 0o755);
                std::fs::create_dir_all(box_.dir.join("sbin")).unwrap();
                std::os::unix::fs::symlink(
                    box_.dir.join("opt/tools/apk"),
                    box_.dir.join("sbin/apk"),
                )
                .unwrap();
            } else {
                place(&box_, real, 0o755, 0o755);
            }
            std::fs::set_permissions(
                box_.dir.join(writable),
                std::fs::Permissions::from_mode(0o777),
            )
            .unwrap();
            let facts = read_of(&box_);
            assert_eq!(facts.managers, Vec::new(), "{real}");
            // The manager is refused as untrusted, or the writable directory is above the tools
            // that check it and the whole read is: either way the host is refused.
            assert_eq!(
                decide(&facts, InstallRuntime::Tmux, false).unwrap_err(),
                Refusal::UntrustedProgram,
                "{real}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_closed_merged_usr_link_is_still_trusted() {
        // /sbin is a link that the account owns here (root's, on a real host) in a closed root,
        // to a closed directory: both spellings are the one executable and it passes.
        let box_ = Sandbox::new("merged-closed");
        place(&box_, "/usr/sbin/apk", 0o755, 0o755);
        merge(&box_, "sbin", "usr/sbin");
        let facts = read_of(&box_);
        assert_eq!(
            facts.managers,
            vec![(PackageManager::Apk, "/usr/sbin/apk".to_owned())]
        );
        assert_eq!(facts.untrusted, Vec::new());
    }

    /// A link in /sbin to a file whose NAME has a control character in it, beside a clean sibling.
    /// A substitution that drops trailing newlines would read the first as the sibling and check
    /// and run the wrong file.
    #[cfg(unix)]
    #[test]
    fn a_target_whose_name_holds_a_control_character_is_refused_and_its_sibling_never_used() {
        for odd in [
            "apk-real\n",
            "apk\nreal",
            "apk\treal",
            "apk\u{1b}[31mreal",
            "apk-real\u{7f}",
        ] {
            let box_ = Sandbox::new("odd-target");
            // The clean sibling the stripped name would be taken for, and the odd target.
            place(&box_, "/usr/sbin/apk-real", 0o755, 0o755);
            let target = box_.dir.join("usr/sbin").join(odd);
            std::fs::write(&target, "#!/bin/sh\nexit 0\n").unwrap();
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o755)).unwrap();
            }
            std::fs::create_dir_all(box_.dir.join("sbin")).unwrap();
            std::os::unix::fs::symlink(&target, box_.dir.join("sbin/apk")).unwrap();
            let facts = read_of(&box_);
            assert_eq!(facts.managers, Vec::new(), "{odd:?}");
            assert_eq!(facts.untrusted, vec![PackageManager::Apk], "{odd:?}");
            assert_eq!(
                decide(&facts, InstallRuntime::Tmux, false).unwrap_err(),
                Refusal::UntrustedProgram,
                "{odd:?}"
            );
        }
        // A normal name still plans.
        let box_ = Sandbox::new("plain-target");
        place(&box_, "/usr/sbin/apk-real", 0o755, 0o755);
        std::fs::create_dir_all(box_.dir.join("sbin")).unwrap();
        std::os::unix::fs::symlink(
            box_.dir.join("usr/sbin/apk-real"),
            box_.dir.join("sbin/apk"),
        )
        .unwrap();
        assert_eq!(
            read_of(&box_).managers,
            vec![(PackageManager::Apk, "/usr/sbin/apk-real".to_owned())]
        );
    }

    /// No script captures a path the resolver prints through a bare substitution, which drops the
    /// trailing newlines of the name: each capture of readlink, realpath, dirname or `command -v`
    /// ends with a sentinel inside the substitution.
    #[test]
    fn no_script_captures_a_path_without_a_sentinel() {
        let scripts = [
            script(),
            guarded_step_script(),
            idle_script(true),
            super::super::commands::STEP_SCRIPT.to_owned(),
        ];
        for text in scripts {
            // Comments say what the code does; only code is scanned.
            let text = text
                .lines()
                .filter(|l| !l.trim_start().starts_with('#'))
                .collect::<Vec<_>>()
                .join("\n");
            for tool in [
                "$(readlink",
                "$(realpath",
                "$(dirname",
                "$(command -v",
                "`readlink",
                "`dirname",
            ] {
                let mut rest = text.as_str();
                while let Some(at) = rest.find(tool) {
                    let end = rest[at..].find(')').map_or(rest.len(), |e| at + e);
                    let capture = &rest[at..end];
                    assert!(
                        capture.contains("printf x") || capture.contains("; printf x"),
                        "an unprotected capture: {capture}"
                    );
                    rest = &rest[end..];
                }
            }
        }
    }

    /// The idle check for a run with no pid (found at start), given the names and the canonical
    /// path its record kept.
    #[cfg(unix)]
    fn idle_with_programs(box_: &Sandbox, programs: &str) -> String {
        box_.idle_of(&idle_script(true), &["tauminus", "tok", programs])
    }

    /// A `ps` that lists processes by name and, for the full command line, by what they were run as.
    #[cfg(unix)]
    fn ps_names_and_args(box_: &Sandbox, rows: &str, args: &str) {
        let rows = rows.replace('\n', "\\n");
        // Each command line has a pid and a parent pid in front, as the listing prints them.
        let args = args
            .lines()
            .enumerate()
            .map(|(i, line)| format!("{} 1 {line}", 100 + i))
            .collect::<Vec<_>>()
            .join("\\n");
        box_.stub(
            "ps",
            &format!(
                "case \"$*\" in *args=*) printf '{args}\\n';; *user=*) printf '{rows}\\n';; *) exit 1;; esac"
            ),
        );
    }

    #[test]
    fn the_programs_of_a_run_are_derived_from_the_manager_it_was_planned_with() {
        let has = |programs: &str, name: &str| programs.split('|').any(|p| p == name);
        // dnf is a link to dnf5 on Fedora: the allowlisted name and the canonical one are both there.
        let dnf = derived_programs(PackageManager::Dnf, "/usr/bin/dnf5");
        for name in ["dnf", "dnf5", "yum", "microdnf", "rpm", "/usr/bin/dnf5"] {
            assert!(has(&dnf, name), "{dnf}");
        }
        // yum is a link to dnf.
        let yum = derived_programs(PackageManager::Yum, "/usr/bin/dnf");
        for name in ["yum", "dnf", "/usr/bin/dnf"] {
            assert!(has(&yum, name), "{yum}");
        }
        let apt = derived_programs(PackageManager::Apt, "/usr/bin/apt-get");
        for name in ["apt", "apt-get", "dpkg", "/usr/bin/apt-get"] {
            assert!(has(&apt, name), "{apt}");
        }
        // The canonical file's own name is kept, whatever it is.
        let odd = derived_programs(PackageManager::Dnf, "/usr/libexec/dnf-real");
        assert!(
            has(&odd, "dnf-real") && has(&odd, "/usr/libexec/dnf-real"),
            "{odd}"
        );
        // Only what the record names: the line is plain words and paths for the script.
        assert!(
            odd.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._+/|-".contains(&b))
        );
    }

    #[cfg(unix)]
    #[test]
    fn after_a_restart_a_live_root_installer_keeps_the_slot_by_the_names_of_its_record() {
        let me = |b: &Sandbox| account(b);
        // dnf5 is listed and nothing else: busy, with or without a record.
        let b = Sandbox::new("live-dnf5");
        ps_stub(
            &b,
            "procps",
            &format!("root 1 init\nroot 100 dnf5\n{} 500 sh\n", me(&b)),
        );
        assert_eq!(
            idle_with_programs(&b, "dnf|dnf5|rpm|yum|microdnf|/usr/bin/dnf5"),
            "busy"
        );
        assert_eq!(b.idle(&idle_script(true)), "busy");
        // A binary the fixed names do not know, named by its record, holds the slot; without the
        // record the same listing reads idle.
        let b = Sandbox::new("live-renamed");
        ps_stub(
            &b,
            "procps",
            &format!("root 1 init\nroot 100 dnf-real\n{} 500 sh\n", me(&b)),
        );
        let programs = derived_programs(PackageManager::Dnf, "/usr/libexec/dnf-real");
        assert_eq!(idle_with_programs(&b, &programs), "busy");
        assert_eq!(b.idle(&idle_script(true)), "idle");
        // The file itself is evidence beside its name: a process whose command line starts with the
        // canonical path holds the slot whatever it is called.
        let b = Sandbox::new("live-by-path");
        ps_names_and_args(
            &b,
            &format!("root 1 init\nroot 100 renamed\n{} 500 sh\n", me(&b)),
            "/sbin/init\n/usr/libexec/dnf-real install -y tmux\n",
        );
        assert_eq!(idle_with_programs(&b, &programs), "busy");
        // Idle only when none of the names is listed and no process runs the file.
        let b = Sandbox::new("none-listed");
        ps_names_and_args(
            &b,
            &format!("root 1 init\nroot 100 sshd\n{} 500 sh\n", me(&b)),
            "/sbin/init\n/usr/sbin/sshd -D\n",
        );
        assert_eq!(idle_with_programs(&b, &programs), "idle");
        // A record with anything but names and paths is ignored: the fixed names stand.
        assert_eq!(idle_with_programs(&b, "dnf; id"), "idle");
    }

    fn mac(managers: &str) -> Result<(PackageManager, String, Privilege), Refusal> {
        let text = format!("uid\t501\t\nuser\tme\t\nos\tDarwin\t\n{managers}sudo\tno\t\n");
        let facts = parse(text.as_bytes()).expect("the read parses");
        decide(&facts, InstallRuntime::Tmux, false)
    }

    #[test]
    fn homebrew_on_one_prefix_or_two_gets_the_manual_way_and_never_a_failed_read() {
        let apple = "manager\tbrew\t/opt/homebrew/bin/brew\n";
        let intel = "manager\tbrew\t/usr/local/bin/brew\n";
        let port = "manager\tport\t/opt/local/bin/port\n";
        // One prefix, and both: the manual guidance, the same either way.
        assert_eq!(mac(apple).unwrap_err(), Refusal::HomebrewManual);
        assert_eq!(
            mac(&format!("{apple}{intel}")).unwrap_err(),
            Refusal::HomebrewManual
        );
        // The same record twice reads as one.
        assert_eq!(
            mac(&format!("{apple}{apple}")).unwrap_err(),
            Refusal::HomebrewManual
        );
        // No prefix and no MacPorts: no method.
        assert_eq!(mac("").unwrap_err(), Refusal::NoMethod);
        // MacPorts alone is its method, as before; MacPorts beside Homebrew, on one prefix or on
        // two, is the same ambiguity it always was.
        // (This account has no passwordless sudo, so the method it finds asks for root.)
        assert_eq!(mac(port).unwrap_err(), Refusal::NeedsRoot);
        assert_eq!(
            mac(&format!("{apple}{port}")).unwrap_err(),
            Refusal::AmbiguousManager
        );
        assert_eq!(
            mac(&format!("{apple}{intel}{port}")).unwrap_err(),
            Refusal::AmbiguousManager
        );
    }

    #[cfg(unix)]
    #[test]
    fn the_script_names_homebrew_once_for_two_prefixes() {
        let box_ = Sandbox::new("two-brews");
        place(&box_, "/opt/homebrew/bin/brew", 0o755, 0o755);
        place(&box_, "/usr/local/bin/brew", 0o755, 0o755);
        let out = box_.run(&sandboxed(&script()));
        assert_eq!(out.matches("manager\tbrew\t").count(), 1, "{out:?}");
        assert!(read_of(&box_).homebrew);
    }

    #[cfg(unix)]
    #[test]
    fn a_recorded_name_is_matched_as_a_string_never_as_a_pattern() {
        let me = |b: &Sandbox| account(b);
        for odd in ["a+b", "a.b", "dnf-real+1"] {
            let programs = derived_programs(PackageManager::Dnf, &format!("/usr/libexec/{odd}"));
            // The manager runs under its own name: held.
            let b = Sandbox::new("literal-held");
            ps_stub(
                &b,
                "procps",
                &format!("root 1 init\nroot 100 {odd}\n{} 500 sh\n", me(&b)),
            );
            assert_eq!(idle_with_programs(&b, &programs), "busy", "{odd}");
            // A script run by an interpreter shows the interpreter as its name: the path is a word
            // of its command line, and that holds the slot.
            let b = Sandbox::new("literal-script");
            ps_names_and_args(
                &b,
                &format!("root 1 init\nroot 100 python3\n{} 500 sh\n", me(&b)),
                &format!("/sbin/init\n/usr/bin/python3 /usr/libexec/{odd} install -y tmux\n"),
            );
            assert_eq!(idle_with_programs(&b, &programs), "busy", "{odd}");
        }
        // A name that reads as a pattern matches no other process: `a+b` is not `aab`, `a.b` is not
        // `axb`, and nothing else is in the listing.
        for (odd, other) in [("a+b", "aab"), ("a.b", "axb"), ("a+b", "ab")] {
            let programs = derived_programs(PackageManager::Dnf, &format!("/usr/libexec/{odd}"));
            let b = Sandbox::new("literal-unrelated");
            ps_names_and_args(
                &b,
                &format!("root 1 init\nroot 100 {other}\n{} 500 sh\n", me(&b)),
                &format!("/sbin/init\n/usr/bin/{other} -x\n"),
            );
            assert_eq!(
                idle_with_programs(&b, &programs),
                "idle",
                "{odd} vs {other}"
            );
        }
    }

    #[test]
    fn a_manager_path_with_a_pattern_character_that_the_read_cannot_show_plainly_is_refused() {
        // `[`, `(`, `*`, `?`, a backslash, `^` and `$` are not in the plain words of a program path:
        // the read is refused, so such a name never reaches a recorded list.
        for odd in ["a[b", "a(b", "a*b", "a?b", "a\\b", "a^b", "a$b", "a|b"] {
            let text = format!(
                "uid\t1000\t\nuser\tdeploy\t\nos\tLinux\t\nmanager\tdnf\t/usr/libexec/{odd}\nsudo\tno\t\n"
            );
            assert!(parse(text.as_bytes()).is_none(), "{odd}");
        }
    }

    /// No value that was recorded or came from the host is used as a pattern: no `grep` with a
    /// pattern from a variable, no `=~`, no `sed` over a variable, and no awk `~` against anything
    /// but a literal pattern.
    #[test]
    fn no_script_uses_a_variable_as_a_pattern() {
        let scripts = [
            script(),
            guarded_step_script(),
            idle_script(true),
            idle_script(false),
            super::super::commands::STEP_SCRIPT.to_owned(),
        ];
        for text in scripts {
            for line in text.lines().filter(|l| !l.trim_start().starts_with('#')) {
                assert!(!line.contains("=~"), "a regular expression match: {line}");
                if let Some(at) = line.find("grep ") {
                    let rest = &line[at..];
                    let fixed =
                        rest.contains(" -F") || rest.contains("-x -F") || rest.contains("-qF");
                    let from_variable = rest.contains('$');
                    assert!(
                        !from_variable || fixed,
                        "a grep over a variable that is not fixed: {line}"
                    );
                }
                assert!(
                    !line.split_whitespace().any(|w| w == "sed") || !line.contains('$'),
                    "sed over a variable: {line}"
                );
                // awk `~` or `!~` must be followed by a literal /pattern/.
                let mut rest = line;
                while let Some(at) = rest.find('~') {
                    let after = rest[at + 1..].trim_start();
                    assert!(
                        after.starts_with('/'),
                        "awk matches against a variable: {line}"
                    );
                    rest = &rest[at + 1..];
                }
            }
        }
    }
}
