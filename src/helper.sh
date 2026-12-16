# dssh server helper (POSIX sh). Cached at ~/.cache/dssh/helper-<hash>.sh and run as:
#   sh helper.sh prepare ID BACKEND SESSION NONCE FRESH   (stdin/stdout: the ssh pty)
#   sh helper.sh release ID BACKEND SESSION
#   sh helper.sh free-ports ID   (close ID's previous ssh connection; exits 5)
#   sh helper.sh list BACKEND NONCE   (the multiplexer's own session list, between markers)
#   sh helper.sh pick BACKEND NONCE   (list, then "pick NONCE ID SESSION" -> prepare)
# Exit codes: 3 = helper error, 4 = ID already in use (FRESH=2), 5 = free-ports
# done. Never 255 (reserved by ssh for connection errors).
# FRESH: 0 = reconnect, 1 = first connect after choosing a session (pick),
# 2 = first connect of a new invocation, whose random ID must not be in use.
# Keep this file free of "\r" and of lines longer than ~1000 bytes: it is uploaded
# line by line over a tty in canonical mode.

set -u
umask 077
DIR=$HOME/.cache/dssh
LOCK=
mkdir -p "$DIR" 2>/dev/null || { echo "dssh-helper: cannot create $DIR" >&2; exit 3; }

die() { echo "dssh-helper: $*" >&2; exit 3; }
valid_id() { case $1 in '' | *[!0-9a-f]*) return 1 ;; esac; }
valid_name() { case $1 in '' | *[!A-Za-z0-9_-]*) return 1 ;; esac; }

# The pid in FILE, into $pid (fails if there is none).
read_pid() {
  pid=$(cat "$1" 2>/dev/null) || return 1
  case $pid in '' | *[!0-9]*) return 1 ;; esac
}

# Wait up to TICKS tenths of a second for PID to exit.
wait_gone() { # PID TICKS
  i=0
  while [ "$i" -lt "$2" ] && kill -0 "$1" 2>/dev/null; do
    sleep 0.1
    i=$((i + 1))
  done
}

unlock() {
  [ -n "$LOCK" ] && rmdir "$LOCK" 2>/dev/null
  LOCK=
}
trap unlock EXIT
trap 'exit 1' HUP INT TERM

# Short critical sections only; never held while waiting for the client.
lock() {
  LOCK=$DIR/$ID.lock
  n=0
  while ! mkdir "$LOCK" 2>/dev/null; do
    n=$((n + 1))
    if [ "$n" -ge 50 ]; then
      rmdir "$LOCK" 2>/dev/null # stale (holder died): break it
      n=0
    fi
    sleep 0.1
  done
}

# Is PID a multiplexer client (guards against PID reuse)?
is_mux() {
  c=$(ps -p "$1" -o comm= 2>/dev/null) || return 1
  case $c in *tmux* | *screen* | *SCREEN* | *zellij*) return 0 ;; esac
  return 1
}

kick_ghost() {
  if read_pid "$DIR/$ID.pid" && [ "$pid" != "$$" ] && is_mux "$pid"; then
    kill -HUP "$pid" 2>/dev/null
    wait_gone "$pid" 10
    kill -KILL "$pid" 2>/dev/null
  fi
  rm -f "$DIR/$ID.pid"
}

# ---- agent forwarding -------------------------------------------------------
# Every shell in the session sees SSH_AUTH_SOCK=$ALINK, a symlink we repoint to
# a live forwarded socket. A new invocation (FRESH=1/2) takes the link; a reconnect
# of the owning invocation repoints it; others take it only if it is dead.

agent_init() {
  # The forwarded socket, as sshd set it (saved before the login shell's rc files
  # could change SSH_AUTH_SOCK).
  REAL_SOCK=${DSSH_FWD_SOCK-${SSH_AUTH_SOCK:-}}
  unset DSSH_FWD_SOCK
  ALINK=$DIR/agent-$B-$S
  ARECS=$DIR/agentrec-$B-$S
  SSH_AUTH_SOCK=$ALINK
  export SSH_AUTH_SOCK
}

agent_point() { # SOCK OWNER_ID
  ln -s "$1" "$ALINK.$$" 2>/dev/null &&
    mv -f "$ALINK.$$" "$ALINK" &&
    echo "$2" >"$ALINK.owner"
  rm -f "$ALINK.$$"
}

agent_take() {
  if [ -z "$REAL_SOCK" ] || [ ! -S "$REAL_SOCK" ]; then
    rm -f "$ARECS.$ID"
    return 0
  fi
  echo "$REAL_SOCK" >"$ARECS.$ID"
  owner=$(cat "$ALINK.owner" 2>/dev/null)
  if [ "$FRESH" != 0 ] || [ "$owner" = "$ID" ] || [ ! -S "$ALINK" ]; then
    agent_point "$REAL_SOCK" "$ID"
  fi
}

# Owner is leaving: hand the link to another live connection, if any.
agent_handoff() {
  rm -f "$ARECS.$ID"
  owner=$(cat "$ALINK.owner" 2>/dev/null)
  [ "$owner" = "$ID" ] || return 0
  for r in "$ARECS".*; do
    [ -f "$r" ] || continue
    oid=${r##*.}
    sock=$(cat "$r" 2>/dev/null)
    read_pid "$DIR/$oid.pid" || continue
    if [ -S "$sock" ] && kill -0 "$pid" 2>/dev/null; then
      agent_point "$sock" "$oid"
      return 0
    fi
  done
}

# ---- backends ---------------------------------------------------------------

# SESSION is either a shared, named session (dssh -s NAME: dssh-NAME) or the
# invocation's own dssh-<ID>; either way all clients attach to the session itself.
tmux_exists() { tmux has-session -t "=$S" 2>/dev/null; }
tmux_ensure() {
  tmux_exists || tmux new-session -d -s "$S" || die "cannot create tmux session $S"
}
tmux_attach() { exec tmux attach-session -t "=$S"; }

screen_exists() { screen -ls 2>/dev/null | grep -q "[0-9]\.${S}[[:space:]]"; }
screen_ensure() {
  screen_exists || screen -dmS "$S" || die "cannot create screen session $S"
}
screen_attach() { exec screen -x "$S"; }

zellij_exists() { zellij list-sessions -s 2>/dev/null | grep -qx "$S"; }
zellij_ensure() { :; }
zellij_attach() { exec zellij attach -c "$S"; }

# ---- GC ---------------------------------------------------------------------

gc() {
  for f in "$DIR"/*.pid; do
    [ -f "$f" ] || continue
    if ! read_pid "$f" || ! kill -0 "$pid" 2>/dev/null; then rm -f "$f"; fi
  done
  for f in "$DIR"/agentrec-*; do
    [ -f "$f" ] || continue
    [ -f "$DIR/${f##*.}.pid" ] || rm -f "$f"
  done
  # Old helper versions (ours is touched on every prepare).
  touch "$0" 2>/dev/null
  find "$DIR" -name 'helper-*.sh' -mtime +30 -exec rm -f {} + 2>/dev/null
}

# Every argument is checked before it reaches a file name or "sh -c".
check_args() {
  [ -z "${ID+x}" ] || valid_id "$ID" || die "bad connection id"
  [ -z "${NONCE+x}" ] || valid_id "$NONCE" || die "bad nonce"
  [ -z "${S+x}" ] || valid_name "$S" || die "bad session name"
  case ${B-tmux} in tmux | screen | zellij) ;; *) die "bad backend $B" ;; esac
  case ${FRESH-0} in 0 | 1 | 2) ;; *) die "bad flag" ;; esac
}

# ---- commands ---------------------------------------------------------------

prepare() {
  command -v "$B" >/dev/null 2>&1 || die "$B is not installed on this server"
  agent_init
  lock
  if [ "$FRESH" = 2 ]; then
    # A new invocation's random ID: refuse it if another invocation has it (live
    # pidfile) or its session exists; the client then picks another. The pidfile
    # reserves it (this process becomes the multiplexer client).
    read_pid "$DIR/$ID.pid" && kill -0 "$pid" 2>/dev/null && exit 4
    [ "$S" = "dssh-$ID" ] && "${B}_exists" && exit 4
    echo "$$" >"$DIR/$ID.pid"
  fi
  "${B}_ensure"
  unlock
  gc

  stty -echo 2>/dev/null
  echo "DSSH-READY $NONCE"
  # Lines typed ahead by the user (e.g. after a password prompt) are skipped:
  # only "go NONCE" / "abort NONCE" from the client count. EOF means abort.
  while :; do
    IFS= read -r answer || exit 0
    case $answer in
    "go $NONCE"*) break ;;
    "abort $NONCE"*) exit 0 ;;
    esac
  done

  lock
  kick_ghost
  agent_take
  echo "$$" >"$DIR/$ID.pid"
  unlock
  # Back to a normal tty before the attach: zellij gives new panes the tty modes it
  # starts with. (The client holds back keys until the multiplexer has drawn, i.e.
  # set the tty to raw itself.)
  stty echo 2>/dev/null
  echo "DSSH-ATTACH $NONCE"
  "${B}_attach"
}

release() {
  agent_init
  lock
  agent_handoff
  rm -f "$DIR/$ID.pid"
  unlock
}

# The multiplexer's session list as it prints it, between markers (rc files may
# print to stdout). The client parses it and keeps the dssh-* sessions.
list_sessions() {
  echo "DSSH-LIST $NONCE $(date +%s)"
  case $B in
  tmux) tmux list-sessions -F '#{session_windows} #{session_attached} #{session_activity} #{session_name}' ;;
  screen) screen -ls ;;
  zellij) zellij list-sessions -s ;;
  esac 2>/dev/null
  echo "DSSH-LIST-END $NONCE"
}

# dssh -s without a name: list the sessions, let the client choose one,
# then continue as prepare (in the same login shell, over the same connection).
pick() {
  command -v "$B" >/dev/null 2>&1 || die "$B is not installed on this server"
  stty -echo 2>/dev/null
  list_sessions
  echo "DSSH-PICK $NONCE"
  set -f
  while :; do
    IFS= read -r answer || exit 0
    case $answer in
    "pick $NONCE "*)
      # shellcheck disable=SC2086
      set -- $answer
      set +f
      [ $# -eq 4 ] || die "bad pick"
      ID=$3 S=$4 FRESH=1
      check_args
      prepare
      ;;
    "abort $NONCE"*) exit 0 ;;
    esac
  done
}

# The client lost its link and has -R forwards. sshd keeps the dead connection,
# and the ports it listens on, until it notices (sshd's ClientAliveInterval,
# often never), so a new connection's -R would fail: close the old one first. It
# is the parent of ID's multiplexer client.
free_ports() {
  if ! read_pid "$DIR/$ID.pid" || ! is_mux "$pid"; then exit 5; fi
  ppid=$(ps -p "$pid" -o ppid= 2>/dev/null | tr -d ' ')
  case $ppid in '' | *[!0-9]* | 1) exit 5 ;; esac
  case $(ps -p "$ppid" -o comm= 2>/dev/null) in
  *sshd*)
    kill -TERM "$ppid" 2>/dev/null
    wait_gone "$ppid" 20
    ;;
  esac
  exit 5
}

cmd=${1:-}
[ $# -gt 0 ] && shift
case $cmd in
prepare | login-prepare) want="ID B S NONCE FRESH" ;;
release) want="ID B S" ;;
free-ports) want=ID ;;
list | login-list | pick | login-pick) want="B NONCE" ;;
*) die "unknown command: $cmd" ;;
esac
args=$*
for v in $want; do
  [ $# -gt 0 ] || die "usage: $cmd $want"
  eval "$v=\$1"
  shift
done
[ $# -eq 0 ] || die "usage: $cmd $want"
check_args

case $cmd in
# sshd runs a command through a plain "$SHELL -c", unlike an interactive login.
# Re-run inside the user's shell as a login + interactive shell, so profile and rc
# files load exactly as with "ssh host", and the multiplexer runs in that
# environment (and is found on its PATH).
prepare | list | pick)
  DSSH_FWD_SOCK=${SSH_AUTH_SOCK:-}
  export DSSH_FWD_SOCK
  [ "$cmd" = list ] && exec </dev/null 2>/dev/null
  exec "${SHELL:-/bin/sh}" -l -i -c "exec sh '$0' login-$cmd $args"
  ;;
login-prepare) prepare ;;
login-list) list_sessions ;;
login-pick) pick ;;
release) release ;;
free-ports) free_ports ;;
esac
