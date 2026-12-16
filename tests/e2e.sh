#!/bin/sh
# End-to-end tests for dssh without a real ssh server: tests/fake-ssh runs the
# "remote" side locally (relaying through its own pty, like sshd), and dssh runs
# inside a throwaway tmux server ("outer") so we can type into it and read the screen.
# Needs: tmux, python3, util-linux script. Usage: tests/e2e.sh [path/to/dssh]
ROOT=$(cd "$(dirname "$0")/.." && pwd)
. "$ROOT/tests/lib.sh"
I() { tmux "$@"; }
echo "workdir: $W"

# 1. First join uploads the helper in-band and attaches.
start a -A host -s main
check "first join attaches" "wait_for 'I ls 2>/dev/null | grep -q \"^dssh-main: .*(attached)\"' 5"
A_PID=$(pgrep -n -x dssh)
check "helper uploaded to cache" "ls $C/helper-*.sh >/dev/null 2>&1"
check "cached helper identical to embedded" "cmp -s $C/helper-*.sh $ROOT/src/helper.sh"
type_line a 'echo SOCK=$SSH_AUTH_SOCK'
check "pane sees the stable agent link" "wait_for 'screen_of a | grep -q \"SOCK=$C/agent-tmux-dssh-main\"' 3"
check "agent link points at a live socket" "[ -S $C/agent-tmux-dssh-main ]"

# 1b. The multiplexer client runs in the user's login + interactive shell, exactly
# like "ssh host": profile and rc files loaded, locale from them (fake sshd gives
# LANG=C), and the real forwarded agent even if an rc file sets SSH_AUTH_SOCK.
cat >"$HOME/.zprofile" <<'RC'
export LANG=en_US.UTF-8 DSSH_T_PROFILE=zsh
RC
cat >"$HOME/.zshrc" <<'RC'
export DSSH_T_RC=zsh SSH_AUTH_SOCK=/nonexistent/gpg-agent.ssh
RC
cat >"$HOME/.bash_profile" <<'RC'
export LANG=en_US.UTF-8 DSSH_T_PROFILE=bash
[ -f ~/.bashrc ] && . ~/.bashrc
RC
cat >"$HOME/.bashrc" <<'RC'
export DSSH_T_RC=bash SSH_AUTH_SOCK=/nonexistent/gpg-agent.ssh
RC
for sh in zsh bash; do
  shp=$(command -v $sh) || { echo "skip $sh (not installed)"; continue; }
  start_env "l$sh" "FAKE_SSH_SHELL=$shp" -A host -s "l$sh"
  if ! wait_for "I ls 2>/dev/null | grep -q \"^dssh-l$sh: .*(attached)\"" 10; then
    bad "$sh: attaches"
    echo "--- screen of l$sh:"; screen_of "l$sh"; echo "---"
    continue
  fi
  wait_for "[ -f $C/agent-tmux-dssh-l$sh.owner ]" 3
  id=$(cat "$C/agent-tmux-dssh-l$sh.owner")
  envf=/proc/$(cat "$C/$id.pid")/environ
  check "$sh: client env has profile vars" "tr '\\0' '\\n' <$envf | grep -qx DSSH_T_PROFILE=$sh"
  check "$sh: client env has rc vars" "tr '\\0' '\\n' <$envf | grep -qx DSSH_T_RC=$sh"
  check "$sh: client locale from profile" "tr '\\0' '\\n' <$envf | grep -qx LANG=en_US.UTF-8"
  type_line "l$sh" "clear; printf '[10:31] \\360\\237\\214\\220 host ~ \\342\\235\\257\\n'"
  check "$sh: UTF-8 prompt renders" "wait_for 'screen_of l$sh | grep -q \"^.10:31. 🌐 host ~ ❯\"' 3"
  check "$sh: agent link uses the forwarded socket" "[ -S $C/agent-tmux-dssh-l$sh ]"
  O send-keys -t "l$sh" C-b d
done

# 2. A hung link is left alone (no guessing from unanswered input); dssh
# reconnects once ssh gives up on it (its keepalive; here the relay is killed).
first_sock=$(readlink "$C/agent-tmux-dssh-main")
: >"$DSSH_LOG"
kill -STOP -"$(relay_pid dssh-main)"
type_line a 'echo typed-into-hang'
sleep 3
check "hung link: no reconnect on unanswered input" "! grep -q 'suspect\\|switching' $DSSH_LOG"
kill -9 -"$(relay_pid dssh-main)"
check "reconnects when ssh gives up" "wait_for 'grep -q \"switching to conn [0-9]* (Some(Dead))\" $DSSH_LOG' 5"
check "attached again" "wait_for 'grep -q \"^.* attached\$\" $DSSH_LOG' 3"
type_line a 'clear; echo alive-after-hang'
check "session usable after switch" "wait_for 'screen_of a | grep -q \"^alive-after-hang\"' 3"
check "agent link repointed" "[ \"\$(readlink $C/agent-tmux-dssh-main)\" != \"$first_sock\" ] && [ -S $C/agent-tmux-dssh-main ]"
check "only rejoin skipped bootstrap" "[ \$(grep -c 'bootstrap=false' $DSSH_LOG) -ge 1 ]"

# 3. Dead link with the network down, then back.
: >"$DSSH_LOG"
touch "$W/fail"
kill -9 -"$(relay_pid dssh-main)"
check "status line shown while down" "wait_for 'screen_of a | grep -q \"reconnecting to host\"' 3"
rm -f "$W/fail"
check "reconnects when network returns" "wait_for 'grep -q \"switching to .*(Some(Dead))\" $DSSH_LOG' 6"
type_line a 'clear; echo alive-after-outage'
check "session usable after outage" "wait_for 'screen_of a | grep -q \"^alive-after-outage\"' 3"

# 4. SIGUSR1 forces a reconnect, even while the link is visibly alive.
type_line a 'while :; do echo tick; sleep 0.1; done'
sleep 0.5
kill -USR1 "$A_PID"
check "SIGUSR1 reconnects" "wait_for 'grep -q \"switching to conn [0-9]* (Some(Manual))\" $DSSH_LOG' 4"
O send-keys -t a C-c

# 4b. Port forwards go to ssh on every connection. A lost link with -R first
# closes the dead connection on the server (free-ports, without the forwards),
# then reconnects. SIGUSR1 with forwards drops the active connection first.
: >"$DSSH_LOG"
: >"$FAKE_SSH_LOG"
start f -L 18080:localhost:1 -R 18081:localhost:1 host -s fwd
check "forwards: passed to ssh" "wait_for 'grep -q \" -L 18080:localhost:1 -R 18081:localhost:1 .* host .*prepare\" $FAKE_SSH_LOG && grep -q \"^.* attached\$\" $DSSH_LOG' 5"
F_PID=$(pgrep -n -x dssh)
: >"$DSSH_LOG"
kill -9 -"$(relay_pid dssh-fwd)"
check "forwards: lost link frees the old connection's ports, then reconnects" "wait_for 'grep -q \"old connection closed\" $DSSH_LOG && grep -q \"^.* attached\$\" $DSSH_LOG' 6"
check "forwards: free-ports runs without the forwards" "grep -q 'ClearAllForwardings=yes .* free-ports [0-9a-f]*\$' $FAKE_SSH_LOG"
: >"$DSSH_LOG"
kill -USR1 "$F_PID"
check "forwards: SIGUSR1 closes the active connection, then reconnects" "wait_for 'grep -q \"closing the active connection\" $DSSH_LOG && grep -q \"^.* attached\$\" $DSSH_LOG' 6"
O kill-session -t f

# 5. -s main is tmux session dssh-main. A second invocation with the same -s name joins the same session as a second
# client, and owns the agent; A's reconnect doesn't steal it.
start b -A host -s main
check "same -s name: two clients on one session" "wait_for '[ \$(I list-clients -t =dssh-main | wc -l) -eq 2 ]' 5"
check "same -s name: no extra session" "[ \$(I ls | grep -c '^dssh-main:') -eq 1 ]"
b_id=$(cat "$C/agent-tmux-dssh-main.owner")
kill -USR1 "$A_PID"
sleep 1.5
check "first invocation's reconnect keeps B as owner" "[ \"\$(cat $C/agent-tmux-dssh-main.owner)\" = $b_id ]"
O send-keys -t b C-b d
check "detach exits 0" "wait_for 'screen_of b | grep -q \"EXITED 0\"' 4"
check "named session kept after B detaches" "[ \$(I list-clients -t =dssh-main | wc -l) -eq 1 ]"
check "agent link handed back to A" "[ \"\$(cat $C/agent-tmux-dssh-main.owner)\" != $b_id ] && [ -S $C/agent-tmux-dssh-main ]"

# 5b. Without -s, every invocation gets its own session (own windows); reconnects
# return to it; detaching keeps it (and prints how to rejoin); -s ID gets back to it.
tsess() { I ls -F '#S' 2>/dev/null | grep -E '^dssh-[0-9a-f]{6}$'; }
start d1 host
wait_for '[ $(tsess | wc -l) -eq 1 ]' 5
d1_s=$(tsess)
start d2 host
check "default: each invocation gets its own session" "wait_for '[ \$(tsess | wc -l) -eq 2 ]' 5"
d2_s=$(tsess | grep -v "$d1_s")
O send-keys -t d1 C-b c
check "default: sessions have separate windows" "wait_for '[ \$(I list-windows -t =$d1_s | wc -l) -eq 2 ] && [ \$(I list-windows -t =$d2_s | wc -l) -eq 1 ]' 3"
: >"$DSSH_LOG"
kill -9 -"$(relay_pid "$d1_s")"
check "default: reconnect returns to the same session" "wait_for 'grep -q \"^.* attached\$\" $DSSH_LOG && [ \$(tsess | wc -l) -eq 2 ] && I list-clients -t =$d1_s | grep -q .' 6"
O send-keys -t d1 C-b d
check "default: detach exits 0" "wait_for 'screen_of d1 | grep -q \"EXITED 0\"' 4"
check "default: detach prints how to rejoin" "screen_of d1 | grep -q '^To rejoin run: dssh -s ${d1_s#dssh-} host\$'"
check "default: detached session is kept" "I has-session -t =$d1_s && [ \$(I list-windows -t =$d1_s | wc -l) -eq 2 ]"
start d3 -s "${d1_s#dssh-}" host
check "default: -s ID rejoins it" "wait_for 'I list-clients -t =$d1_s | grep -q .' 5 && [ \$(tsess | wc -l) -eq 2 ]"
for d in d2 d3; do O send-keys -t $d C-b d; done

# 5a. IDs are 6 hex digits; a new invocation's ID that is already in use (its
# session exists, or a live process holds it) is refused, and the client retries.
check "ids are 6 hex digits" "echo ${d1_s#dssh-} | grep -qE '^[0-9a-f]{6}$'"
hp=$(ls "$C"/helper-*.sh | head -1)
taken() { sh "$hp" login-prepare "$1" tmux "$2" 0a0a0a 2 </dev/null >/dev/null 2>&1; [ $? -eq 4 ]; }
check "taken: existing session refused" "taken ${d1_s#dssh-} $d1_s"
sleep 600 & sleeper=$!
echo $sleeper >"$C/abcdef.pid"
check "taken: live pidfile refused" "taken abcdef dssh-main"
kill $sleeper; rm -f "$C/abcdef.pid"

# 5c. --list shows only the sessions dssh created (dssh-<ID> and dssh-NAME, listed
# without the prefix), with
# the command to rejoin each; other tmux sessions are not listed. Works with no cached helper (uploaded over stdin) and with a chatty profile.
I new-session -d -s not-dssh
rm -f "$C"/helper-*.sh
echo 'echo "welcome to the server"' >>"$HOME/.profile"
"$DSSH" --list host >"$W/list.out" 2>"$W/list.err"
list_rc=$?
check "list: exits 0" "[ $list_rc -eq 0 ]"
check "list: header" "head -1 $W/list.out | grep -q '^SESSION  *ATTACHED  *WINDOWS  *ACTIVE  *REJOIN'"
check "list: invocation session with -s command" "grep -q '^${d1_s#dssh-} .* dssh -s ${d1_s#dssh-} host\$' $W/list.out"
check "list: named session with -s command" "grep -q '^main .* dssh -s main host\$' $W/list.out"
check "list: other tmux sessions hidden" "! grep -q not-dssh $W/list.out"
check "list: profile output filtered" "! grep -q welcome $W/list.out"
check "list: helper uploaded on first use" "ls $C/helper-*.sh >/dev/null 2>&1"
hp=$(ls "$C"/helper-*.sh)
head -c 500 "$hp" >"$hp.cut" && mv "$hp.cut" "$hp" # a damaged copy (cut short)
"$DSSH" -A -p 22 --list host >"$W/list2.out" 2>&1
check "damaged cached helper replaced on first connect" "cmp -s $hp $ROOT/src/helper.sh"
check "list: rejoin keeps ssh options" "grep -q 'dssh -s ${d1_s#dssh-} -A -p 22 host\$' $W/list2.out"
sed -i '/welcome to the server/d' "$HOME/.profile"

# 5d. -s without a name lists the sessions over the same connection and
# resumes the chosen one; a lost connection that can't come back prints how to rejoin.
start p -s host
check "pick: menu shown" "wait_for 'screen_of p | grep -q \"Resume which session?\"' 5"
check "pick: other tmux sessions hidden" "! screen_of p | grep -q not-dssh"
pick_n=$(screen_of p | grep " ${d1_s#dssh-} " | sed 's/^ *\([0-9]*\)).*/\1/')
O send-keys -t p "$pick_n" Enter
check "pick: resumes the chosen session" "wait_for 'I list-clients -t =$d1_s | grep -q .' 5 && [ \$(tsess | wc -l) -eq 2 ]"
# The picking client attached over its first connection (conn 1), the one that listed.
p_pid=$(grep " picked $d1_s\$" "$DSSH_LOG" | sed 's/.*\[\([0-9]*\)\].*/\1/' | tail -1)
check "pick: one ssh connection" "[ -n '$p_pid' ] && grep -q '\[$p_pid\] switching to conn 1 (Some(Startup))' $DSSH_LOG && ! grep -q '\[$p_pid\] spawn conn 2' $DSSH_LOG"
touch "$W/deny"
kill -9 -"$(relay_pid_of " pick tmux ")"
check "lost: password prompt shown" "wait_for 'screen_of p | grep -q \"password:\"' 5"
O send-keys -t p Enter
check "lost: prints how to rejoin" "wait_for 'screen_of p | grep -q \"EXITED 255\"' 4 && screen_of p | grep -q '^To rejoin run: dssh -s ${d1_s#dssh-} host\$'"
rm -f "$W/deny"
start p2 -s host
wait_for 'screen_of p2 | grep -q "Resume which session?"' 5
O send-keys -t p2 q
check "pick: q quits" "wait_for 'screen_of p2 | grep -q \"EXITED 1\"' 4"
I kill-session -t =not-dssh

# 6. Cached helper deleted: rejoin falls back to bootstrap.
rm -f "$C"/helper-*.sh
: >"$DSSH_LOG"
kill -9 -"$(relay_pid dssh-main)"
check "missing cache re-bootstraps" "wait_for 'grep -q \"uploading helper\" $DSSH_LOG && grep -q \"^.* attached\$\" $DSSH_LOG' 5"

# 7. Batch auth failure: one foreground attempt shows the prompt.
touch "$W/deny"
kill -9 -"$(relay_pid dssh-main)"
check "password prompt shown" "wait_for 'screen_of a | grep -q \"password:\"' 5"
: >"$DSSH_LOG"
O send-keys -t a 'secret' Enter
type_line a 'typed-ahead before attach' # must not abort the attach (it is discarded)
rm -f "$W/deny"
wait_for 'grep -q "^.* attached$" $DSSH_LOG' 4
type_line a 'clear; echo alive-after-password'
check "attached after password" "wait_for 'screen_of a | grep -q \"^alive-after-password\"' 4"

# 8. Errors at startup behave like ssh.
touch "$W/fail"
start e1 host
check "unreachable at startup exits 255" "wait_for 'screen_of e1 | grep -q \"EXITED 255\"' 4"
rm -f "$W/fail"
missing=
for b in zellij screen; do command -v $b >/dev/null 2>&1 || missing=$b; done
if [ -n "$missing" ]; then
  start e2 -b $missing host
  check "missing backend exits 3 with message" "wait_for 'screen_of e2 | grep -q \"EXITED 3\"' 4 && screen_of e2 | grep -q '$missing is not installed'"
else
  echo "skip missing-backend check (screen and zellij both installed)"
fi

# 8b. Config file: backend from the top level, a [host.X] section, -b beats both.
# The backend each client asked the server for is read from fake-ssh's log
# (whether screen or zellij is installed doesn't matter).
cat >"$W/config.toml" <<'TOML'
backend = "zellij"
[host.tmuxhost]
backend = "tmux"
TOML
asked() { wait_for "grep -q ' prepare [0-9a-f]* $1 dssh-$2 ' $FAKE_SSH_LOG" 4; }
start_env c1 "DSSH_CONFIG=$W/config.toml" host -s cfg1
check "config: top-level backend" "asked zellij cfg1"
start_env c2 "DSSH_CONFIG=$W/config.toml" -b screen host -s cfg2
check "config: -b overrides it" "asked screen cfg2"
start_env c3 "DSSH_CONFIG=$W/config.toml" me@tmuxhost -s cfg3
check "config: [host] section (matched after user@)" "asked tmux cfg3"
for c in c1 c2 c3; do O kill-session -t $c; done
echo 'backnd = "tmux"' >"$W/bad.toml"
DSSH_CONFIG="$W/bad.toml" "$DSSH" host >/dev/null 2>"$W/bad.err"
bad_rc=$?
check "config: unknown key is an error" "[ $bad_rc -eq 2 ] && grep -q 'bad.toml' $W/bad.err"

# 9. Shell exit ends dssh cleanly.
start x host -s solo
wait_for 'I ls 2>/dev/null | grep -q "^dssh-solo: .*(attached)"' 5
type_line x 'exit 0'
check "shell exit ends dssh with 0" "wait_for 'screen_of x | grep -q \"EXITED 0\"' 4"

echo
if [ "$fails" -eq 0 ]; then echo "all passed"; else echo "$fails failed (log: kept below)"; logs | tail -80; fi
[ "$fails" -eq 0 ]
