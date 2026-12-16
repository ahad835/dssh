#!/bin/sh
# The core flow against each multiplexer dssh supports: join, agent link,
# reconnect after a dropped link, --list, detach with the rejoin hint, rejoin
# with -s ID, and the -s picker. Backends that aren't installed are skipped.
# Usage: tests/backends.sh [path/to/dssh]   (BACKENDS="tmux screen zellij";
# REQUIRE=1 fails instead of skipping a backend that isn't installed, for CI)
ROOT=$(cd "$(dirname "$0")/.." && pwd)
. "$ROOT/tests/lib.sh"
echo "workdir: $W"

mkdir -p "$HOME/.config/zellij"
cat >"$HOME/.config/zellij/config.kdl" <<'KDL'
show_startup_tips false
show_release_notes false
KDL

# The backend's dssh sessions.
sessions() {
  case $B in
  tmux) tmux ls -F '#S' 2>/dev/null ;;
  screen) screen -ls 2>/dev/null | awk '$1 ~ /^[0-9]+\./ { sub(/^[0-9]+\./, "", $1); print $1 }' ;;
  zellij) zellij list-sessions -s -n 2>/dev/null ;;
  esac | grep '^dssh-'
}
detach() {
  case $B in
  tmux) O send-keys -t "$1" C-b d ;;
  screen) O send-keys -t "$1" C-a d ;;
  zellij) O send-keys -t "$1" C-o && sleep 0.3 && O send-keys -t "$1" d ;;
  esac
}
attached_count() {
  n=$(grep -c ' attached$' "$DSSH_LOG" 2>/dev/null)
  echo "${n:-0}"
}
# Type a command until its output shows up (the multiplexer may still be drawing).
# On failure, show the client's screen once per client (what the multiplexer shows).
see() { # CLIENT COMMAND EXPECTED
  wait_for "screen_of $1 | grep -q -- '$3'" 1 && return 0
  type_line "$1" "$2"
  wait_for "screen_of $1 | grep -q -- '$3'" 5 && return 0
  if [ ! -f "$W/dumped-$1" ]; then
    touch "$W/dumped-$1"
    echo "--- screen of $1 (expected '$3'):" >&2
    screen_of "$1" >&2
    echo "---" >&2
  fi
  return 1
}

run() {
  B=$1
  if ! command -v "$B" >/dev/null 2>&1; then
    if [ -n "${REQUIRE:-}" ]; then bad "$B: not installed"; else echo "skip $B (not installed)"; fi
    return
  fi
  if [ -n "$(sessions)" ]; then
    bad "$B: sessions already exist, the test isn't isolated from yours"
    return
  fi
  echo "== $B"
  export DSSH_LOG="$W/$B.log"
  # The outer tmux hands clients the environment it started with: update it.
  O set-environment -g DSSH_LOG "$DSSH_LOG" 2>/dev/null
  bopt="-b $B " # in rejoin commands, unless it's the default
  [ "$B" = tmux ] && bopt=

  start "$B-a" -A -b "$B" host
  check "$B: first join attaches" "wait_for '[ \"\$(attached_count)\" -ge 1 ]' 10"
  sleep 1
  type_line "$B-a" 'M=kept'
  check "$B: shell works" "see $B-a 'echo \"one-\$M\"' one-kept"
  # Panes get a normal tty (zellij copies the modes it starts with): raw would leave
  # Enter as \r, which a shell without line editing (dash) never takes as a line.
  check "$B: pane tty is not raw" "see $B-a 'stty -a | grep -qwE -- \"-icrnl|-echo\" || echo cooked-tty-ok' cooked-tty-ok"
  sid=$(sessions | head -1)
  check "$B: own session dssh-<ID>" "echo '$sid' | grep -qE '^dssh-[0-9a-f]{6}\$'"
  check "$B: pane uses the agent link" "see $B-a 'echo \"S=\$SSH_AUTH_SOCK\"' 'S=$C/agent-$B-$sid'"
  check "$B: agent link is live" "[ -S $C/agent-$B-$sid ]"

  kill -9 -"$(relay_pid_of "$B $sid ")"
  check "$B: reconnects after a dropped link" "wait_for '[ \"\$(attached_count)\" -ge 2 ]' 10"
  check "$B: same shell after reconnect" "see $B-a 'echo \"two-\$M\"' two-kept"

  "$DSSH" -b "$B" --list host >"$W/$B.list" 2>&1
  check "$B: --list shows it with its rejoin command" "grep -q '^${sid#dssh-} .*dssh -s ${sid#dssh-} ${bopt}host\$' $W/$B.list"

  detach "$B-a"
  check "$B: detach exits 0" "wait_for 'screen_of $B-a | grep -q \"EXITED 0\"' 5"
  check "$B: detach prints how to rejoin" "screen_of $B-a | grep -q '^To rejoin run: dssh -s ${sid#dssh-} ${bopt}-A host\$'"
  check "$B: session kept after detach" "sessions | grep -qx $sid"

  start "$B-b" -b "$B" -s "${sid#dssh-}" host
  check "$B: -s ID rejoins" "wait_for '[ \"\$(attached_count)\" -ge 3 ]' 10"
  check "$B: same shell after rejoin" "see $B-b 'echo \"three-\$M\"' three-kept"
  detach "$B-b"
  wait_for "screen_of $B-b | grep -q 'EXITED 0'" 5

  start "$B-c" -b "$B" -s host
  check "$B: picker lists the session" "wait_for 'screen_of $B-c | grep -q \"1)  ${sid#dssh-} \"' 10"
  O send-keys -t "$B-c" 1 Enter
  check "$B: picker attaches" "wait_for '[ \"\$(attached_count)\" -ge 4 ]' 10"
  check "$B: same shell after picking" "see $B-c 'echo \"four-\$M\"' four-kept"
  detach "$B-c"
  wait_for "screen_of $B-c | grep -q 'EXITED 0'" 5
  check "$B: one session in all" "[ \$(sessions | wc -l) -eq 1 ]"
}

for b in ${BACKENDS:-tmux screen zellij}; do
  run "$b"
done

echo
if [ "$fails" -eq 0 ]; then echo "all passed"; else echo "$fails failed"; tail -n 40 "$W"/*.log 2>/dev/null; fi
[ "$fails" -eq 0 ]
