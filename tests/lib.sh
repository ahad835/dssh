# Shared harness for the end-to-end tests (sourced): a throwaway workdir and
# HOME, tests/fake-ssh as ssh, and an "outer" tmux server that runs dssh so the
# tests can type into it and read its screen.
set -u
ROOT=$(cd "$(dirname "$0")/.." && pwd)
DSSH=${1:-$ROOT/target/debug/dssh}
W=$(mktemp -d "${TMPDIR:-/tmp}/dssh-e2e.XXXXXX")
mkdir -p "$W/home" "$W/tmux" "$W/agents" "$W/screen" "$W/run"
chmod 700 "$W/screen" "$W/run"
# Every multiplexer's sockets in the workdir: the user's own sessions stay untouched.
export HOME="$W/home" TMUX_TMPDIR="$W/tmux" SCREENDIR="$W/screen" XDG_RUNTIME_DIR="$W/run" SHELL=/bin/sh
export DSSH_SSH="$ROOT/tests/fake-ssh" DSSH_LOG="$W/dssh.log" FAKE_SSH_LOG="$W/ssh.log"
export FAKE_AGENT_DIR="$W/agents" FAKE_SSH_FAIL_FILE="$W/fail" FAKE_SSH_DENY_BATCH_FILE="$W/deny"
unset TMUX TMUX_PANE
C=$HOME/.cache/dssh
O() { tmux -L outer -f /dev/null "$@"; }
screen_of() { O capture-pane -p -t "$1"; }
fails=0
ok() { echo "ok   $1"; }
bad() { echo "FAIL $1"; fails=$((fails + 1)); }
check() { if eval "$2"; then ok "$1"; else bad "$1"; fi; }
# Wait up to $2 seconds for a shell condition.
wait_for() {
  i=0
  while [ "$i" -lt $(($2 * 10)) ]; do
    eval "$1" && return 0
    sleep 0.1
    i=$((i + 1))
  done
  return 1
}
cleanup() {
  O kill-server 2>/dev/null
  tmux kill-server 2>/dev/null
  if command -v screen >/dev/null 2>&1; then
    screen -ls 2>/dev/null | awk '$1 ~ /^[0-9]+\./ {print $1}' |
      while read -r s; do screen -S "$s" -X quit; done
  fi
  command -v zellij >/dev/null 2>&1 && zellij kill-all-sessions -y >/dev/null 2>&1
  pkill -f "$W/agents" 2>/dev/null
  rm -rf "$W"
}
trap cleanup EXIT
start() { # NAME ARGS...
  n=$1
  shift
  O new-session -d -x 100 -y 30 -s "$n" "$DSSH $*; echo EXITED \$?; sleep 600"
}
start_env() { # NAME VAR=VALUE ARGS...
  n=$1 e=$2
  shift 2
  O new-session -d -x 100 -y 30 -s "$n" "env $e $DSSH $*; echo EXITED \$?; sleep 600"
}
# The relay process (fake ssh, or the script(1) it execs) for a session name.
# Its process group, so "kill -SIG -$(relay_pid ...)" hits the whole connection
# and leaves no orphans behind.
relay_pid() { relay_pid_of "tmux $1 "; }
relay_pid_of() { # STRING in the command line
  ps -eo pgid=,args= | grep -E "^ *[0-9]+ (/bin/sh [^ ]*fake-ssh|script -qefc) " |
    grep -F -- "$1" | awk '{print $1}' | head -1
}
type_line() { O send-keys -t "$1" "$2" Enter; }
logs() { cat "$DSSH_LOG"; }

