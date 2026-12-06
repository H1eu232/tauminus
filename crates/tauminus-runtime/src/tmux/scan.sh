# SPDX-FileCopyrightText: 2026 Tauminus contributors
# SPDX-License-Identifier: GPL-3.0-or-later
#
# The tmux inventory scan (ADR 0044). Fixed text: nothing from the host is put in it.
unset TMUX TMUX_PANE HC_SESSION HC_SOCKET HC_TERMINAL_ID
if ! command -v tmux >/dev/null 2>&1; then
  printf '#end\t0\tabsent\n'
  exit 0
fi
printf '#version\t'
tmux -V 2>/dev/null | head -c 64 | tr -d '\000-\037\177'
printf '\n'
uid=$(id -u) || { printf '#end\t125\terror\n'; exit 125; }
sock="${TMUX_TMPDIR:-/tmp}/tmux-$uid/default"
nl=$(printf '\n_'); nl=${nl%_}
# The session loop yields one digit per session, including on tmux 3.2a and 3.3a.
# list-commands expands server formats even without a pane on tmux 3.0/3.1.
# Select one command in the format; 3.0 cannot filter by command argument.
list_sessions() {
  tmux -u -S "$sock" \
  if-shell -F '#{==:#{S:1},}' \
    "list-commands -F '#{?#{==:#{command_list_name},list-sessions},E 0 #{pid},}'" \
    "list-sessions -F 'S #{pid} #{start_time} #{session_id} #{session_created} #{session_windows} #{session_attached} #{session_name}' ; \
    list-sessions -F 'D #{session_id} #{session_path}' ; \
    display-message -p '=W=' ; \
    list-windows -a -F 'W #{session_id} #{window_id} #{window_index} #{window_panes} #{window_name}' ; \
    display-message -p '=P=' ; \
    list-panes -a -F 'P #{session_id} #{window_id} #{window_index} #{pane_index} #{pane_id} #{pane_pid} #{pane_dead} #{pane_current_path}' ; \
    list-panes -a -F 'Q #{pane_id} #{pane_start_path}'"
}

stream_listing() {
  # Keep tmux diagnostics separate from inventory bytes and from the exit status.
  exec 5>&1
  out=$( { list_sessions 2>&1 >&5 3>&- 4>&- 5>&-
    printf '\nrc=%s\n' "$?"; } | head -c 600 )
  rc=${out##*rc=}
  case $rc in ''|*[!0-9]*) rc=255;; esac
  err=$(printf '%s' "${out%rc=*}")
  kind=error
  if [ "$rc" -eq 0 ]; then
    kind=ok
  else
    case $err in
      *"$nl"*) ;;
      "no server running on /"*/default|"error connecting to /"*"/default (No such file or directory)") kind=noserver;;
    esac
  fi
  printf '#end\t%s\t%s' "$rc" "$kind"
  printf '%s\n' "$rc" >&4
  # tmux text cannot contain NUL. Supply padding until the bounded reader
  # closes, even if an older server keeps the client's stdout descriptor.
  exec cat /dev/zero
}

# Forward at most one byte over the parser limit. Swap NUL and newline so
# ordinary head can stop at the first padding byte without waiting for EOF.
# No inventory bytes are written to the host filesystem.
exec 3>&1
rc=$( { stream_listing | head -c 8388609 | LC_ALL=C tr '\000\n' '\n\000' |
  head -n 1 | LC_ALL=C tr '\000' '\n' >&3; } 4>&1 )
exit "${rc:-125}"
