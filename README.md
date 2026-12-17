# dssh - Durable SSH sessions with working agent forwarding

dssh enables ssh sessions that survive network changes, dropped connections,
and a laptop sleep.

dssh runs your normal `ssh`, so `~/.ssh/config`, ProxyJump, keys, the agent
and known_hosts work as usual. The server only needs `sh` and tmux (or screen,
or zellij). It works with any ssh server (nothing to install), so there's no
additional daemon, no open ports, and no root required.

To use it, replace `ssh` with `dssh` when connecting:

```sh
dssh [user@]host
```

Or more commonly:

```sh
# Named session
dssh -s proj1 [user@]host

# Additional ssh flags such as -A for agent forwarding
dssh -s proj1 -A [user@]host
```

## What it's for

- You always want tmux on the remote, so want a better integration.
- You close the laptop and want to carry on where you were.
- You run a thin client against a beefy remote machine.
- You leave AI agents running remotely and check in on them.
- Agent forwarding keeps working after reconnects, even when you unplug and replug a YubiKey.

## How it works

When ssh exits because the connection died, dssh opens a new one and
reattaches to the same session. It uses shh's keepalive to detect connection
failures. Default is 6 to 8 seconds (2s interval, 3 misses; set your own with
`-o ServerAliveInterval=N -o ServerAliveCountMax=N`).

If you can tell it's dead sooner, you can trigger a reconnect by prressing
the return (enter) key, then `~`, then `.` (`<return>~.`). This will make dssh
reconnect immediately. `kill -USR1` on dssh also forces a reconnect.

While there is no connection, a status line shows on the bottom row and
dssh keeps retrying. Ctrl-C quits. Whenever dssh exits (you detach, it
gives up, or the login fails, e.g. a security key that isn't there after
wake), the session stays on the server and dssh prints how to get back:

```text
dssh: authentication failed
To rejoin run: dssh -s 0e28e1 -A host
```

Both ends are plain ssh: dssh runs your `ssh` client, and on the server it
is your normal sshd and login shell. Each connection is `ssh -tt host
<command>`. The work on the server is done by a small POSIX sh script,
kept in `~/.cache/dssh/helper-<hash>.sh`. On first connect the command is
a short snippet that checks for the script and, if it's missing or its
checksum is wrong, reads it over the same connection and checks it again.
Reconnects just run `sh ~/.cache/dssh/helper-<hash>.sh`.
The script re-runs itself in your login shell (`$SHELL -l -i`, so your
profile and rc files load as with plain ssh), makes sure the session
exists, waits for dssh's go-ahead, and then `exec`s `tmux attach`.

The terminal state lives on the server, in tmux. dssh only carries bytes
between your terminal and tmux, and after a reconnect tmux redraws the whole
screen, so there is nothing on your side to keep or replay.

dssh is fully stateless and it differentiates its own sessions from the
rest of the tmux sessions by prefixing all of its session names with `dssh-`.

## Sessions

```text
dssh host            new session per invocation, named dssh-<id>
dssh -s work host    join dssh-work, creating it if needed
dssh -s 0e28e1 host  rejoin an earlier invocation's session
dssh -s host         choose one of the host's dssh sessions
```

dssh never kills sessions. Detach (`C-b d`) and the session stays on the
server, as with plain tmux. To see what's there before connecting:

```text
$ dssh --list host
SESSION  ATTACHED  WINDOWS  ACTIVE  REJOIN
77c1a0   yes       1        now     dssh -s 77c1a0 host
work     no        2        5m ago  dssh -s work host
0e28e1   no        3        2h ago  dssh -s 0e28e1 host
```

To join one back, run its REJOIN command, or let dssh ask:

```text
$ dssh -s host
    SESSION  ATTACHED  WINDOWS  ACTIVE
1)  77c1a0   yes       1        now
2)  work     no        2        5m ago
3)  0e28e1   no        3        2h ago
Resume which session? [1-3] 3
```

`ATTACHED yes` can be a dead laptop that the server hasn't noticed yet.

## Persistent ssh-agent forwarding

With `-A`, shells in the session use `~/.cache/dssh/agent-<backend>-<session>`,
a symlink that dssh points at the live forwarded agent after each reconnect.
`ssh-add -l` keeps working in old shells.

If several machines are attached to one session, the most recent one's
agent is used.

## Port forwarding

`-L`, `-R` and `-D` work as in ssh, and are set up again on every reconnect.
Connections through a forward don't survive a reconnect: whatever uses one
sees it close and has to connect again.

After a lost link the server may still hold the `-R` ports for the dead
connection, since sshd only notices one if `ClientAliveInterval` is set. So
before reconnecting with `-R`, dssh closes that connection on the server,
which costs one extra ssh connection.

SIGUSR1 normally keeps the old connection until the new one is ready. With
forwards it closes the old one first, as `<return>~.` does, since the new
one couldn't take ports the old one still holds.

## Install

Download a binary for Linux or macOS from the
[releases page](https://github.com/tasn/dssh/releases), or build from source:

```sh
cargo build --release
cp target/release/dssh ~/.local/bin/
```

Linux and macOS.

## Shell completion

```sh
source <(dssh --completions zsh)     # ~/.zshrc, after compinit
source <(dssh --completions bash)    # ~/.bashrc
dssh --completions fish | source     # fish
```

## Options

```text
-s, --session [NAME]   join or create dssh-NAME [A-Za-z0-9_-]; no NAME: choose
-b, --backend NAME     tmux (default), screen, zellij; see Config
    --list             list dssh sessions on the host
    --completions SH   print completion script (bash, zsh, fish, ...)
```

Everything else goes to ssh. Because dssh takes `-s` and `-b`, ssh's own
`-s` and `-b` are not available (use `-o BindAddress=...` for `-b`).
`-W -N -f -O -M` are rejected.

## Config

`~/.config/dssh/config.toml` (or `$XDG_CONFIG_HOME/dssh/config.toml`):

```toml
backend = "zellij"

[host."myserver.com"]
backend = "tmux"
```

`backend` is the default for `-b`. A `[host.NAME]` section matches the
host as you type it, or the part after `user@`. Quote names that contain
dots, as above: TOML would read `[host.myserver.com]` as nested tables.
`-b` beats the host section, which beats the top level. Unknown keys are
an error.

## Limitations

- Keystrokes typed into a link that then dies may be lost. They are not
  replayed, since dssh can't know whether the server got them.
- The server side runs your login shell, so your rc files are read on every
  reconnect. A slow rc means slower reconnects.

## Future plans

Because the terminal state lives on the server, the connection only has to
get you the current screen. Unlike ssh, it doesn't have to deliver every
byte, in order. That leaves a lot of room to improve the transport without
changing anything else.

This means that we can essentially get all of mosh's benefits without the
downsides, and also learn from hindsight and fix issues that mosh suffers
from such as lack of TCP fallback, agent forwarding, port forwarding, etc.

High-level plan (essentially mosh):

- On the first connect, dssh copies a small server binary over ssh, and
  caches and checksums it the way it does the helper script today. No
  daemon, no root.
  - We will also support running old versions of these binaries if compatible
    and only upgrade on good connections.
- ssh still does the login, and is used to agree on a session key. After
  that, traffic goes over UDP, encrypted with that key.
- Only the latest screen state is sent. A lost packet is replaced by the
  next update instead of holding everything behind it (no head-of-line
  blocking), and switching networks is no longer a reconnect.


## Debugging

```sh
DSSH_LOG=/tmp/dssh.log dssh host
```

## Tests

```sh
cargo test
tests/e2e.sh             # needs tmux, python3, script(1); no ssh server
tests/backends.sh        # the same core flow on tmux, screen and zellij
```

## Alternatives

mosh needs mosh-server on the server and UDP ports 60000-61000 open. It
roams without reconnecting and echoes your typing locally, so it feels
better on a bad link. There's no agent forwarding, and you can't pick a
session up from another machine. dssh needs sh and tmux on the server. `-A`
works, and the session is plain tmux, so you can attach to it from anywhere.
There's no local echo, and a dead link takes 6-8 seconds to notice. Neither
gives you your terminal's own scrollback: you scroll in tmux instead.

Eternal Terminal needs etserver running on the server, on its own port
(2022 by default). dssh goes over your normal ssh and ssh config: no
daemon, no extra port.

autossh restarts ssh when it exits, mostly to keep tunnels up.
`autossh -t host tmux attach` puts you back in tmux, but shells in the
session keep a dead `SSH_AUTH_SOCK`, you track session names yourself, and
tmux starts from a non-login shell.

## License

MIT
