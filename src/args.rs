//! Command-line parsing (clap). dssh accepts ssh's own options (passed through,
//! in order, to every ssh it runs) plus its own: -s/--session, -b/--backend,
//! --list, --completions.
//! Note: -s and -b are taken by dssh, so ssh's -s (subsystem) and -b (bind address)
//! are unavailable (use -o BindAddress=... for the latter).

use clap::{Arg, ArgAction, ArgMatches, Command, ValueHint, value_parser};
use clap_complete::Shell;
use std::fmt;

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Backend {
    Tmux,
    Screen,
    Zellij,
}

impl Backend {
    pub fn name(self) -> &'static str {
        match self {
            Backend::Tmux => "tmux",
            Backend::Screen => "screen",
            Backend::Zellij => "zellij",
        }
    }

    fn parse(s: &str) -> Option<Backend> {
        match s {
            "tmux" => Some(Backend::Tmux),
            "screen" => Some(Backend::Screen),
            "zellij" => Some(Backend::Zellij),
            _ => None,
        }
    }
}

#[derive(Debug)]
pub struct Args {
    pub ssh_opts: Vec<String>,
    pub host: String,
    /// Named session to share (`dssh-NAME`); None: a new session per invocation (`dssh-<ID>`).
    pub session: Option<String>,
    pub backend: Backend,
    /// Given with -b/--backend (otherwise the config file may choose).
    pub backend_set: bool,
    /// `-s` without a name: choose from the server's sessions.
    pub pick: bool,
    /// `--list`: print the server's dssh sessions instead of connecting.
    pub list: bool,
}

impl Args {
    /// Whether any of the ssh options `letters` (e.g. "LRD") was given.
    pub fn has_ssh_opt(&self, letters: &str) -> bool {
        let mut it = self.ssh_opts.iter();
        while let Some(o) = it.next() {
            let Some(c) = o.strip_prefix('-').and_then(|r| r.chars().next()) else { continue };
            if letters.contains(c) {
                return true;
            }
            if SSH_WITH_ARG.iter().any(|&(l, ..)| l == c) {
                it.next(); // its value
            }
        }
        false
    }
}

pub enum Parsed {
    Run(Args),
    Completions(Shell),
}

#[derive(Debug)]
pub enum ArgError {
    /// clap's own error (also --help and --version): print with `.exit()`.
    Clap(clap::Error),
    Other(String),
}

impl fmt::Display for ArgError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ArgError::Clap(e) => write!(f, "{e}"),
            ArgError::Other(s) => f.write_str(s),
        }
    }
}

/// ssh options that take a value: (letter, value name, hint, help).
const SSH_WITH_ARG: &[(char, &str, ValueHint, &str)] = &[
    ('B', "bind_interface", ValueHint::Other, "bind to this interface"),
    ('c', "cipher_spec", ValueHint::Other, "ciphers"),
    ('D', "port", ValueHint::Other, "dynamic (SOCKS) port forwarding"),
    ('E', "log_file", ValueHint::FilePath, "append debug logs to this file"),
    ('e', "escape_char", ValueHint::Other, "escape character"),
    ('F', "configfile", ValueHint::FilePath, "ssh config file"),
    ('I', "pkcs11", ValueHint::FilePath, "PKCS#11 library"),
    ('i', "identity_file", ValueHint::FilePath, "identity (private key) file"),
    ('J', "destination", ValueHint::Hostname, "jump host(s)"),
    ('L', "forward", ValueHint::Other, "local port forwarding, e.g. -L 8080:localhost:80"),
    ('l', "login_name", ValueHint::Username, "user to log in as"),
    ('m', "mac_spec", ValueHint::Other, "MAC algorithms"),
    ('o', "option", ValueHint::Other, "ssh_config option, e.g. -o User=me"),
    ('P', "tag", ValueHint::Other, "tag for Match tagged"),
    ('p', "port", ValueHint::Other, "port"),
    ('Q', "query_option", ValueHint::Other, "query supported algorithms"),
    ('R', "forward", ValueHint::Other, "remote port forwarding, e.g. -R 8080:localhost:80"),
    ('S', "ctl_path", ValueHint::FilePath, "control socket path"),
    ('w', "local_tun", ValueHint::Other, "tunnel device forwarding"),
];

/// ssh flags passed through.
const SSH_FLAGS: &[(char, &str)] = &[
    ('4', "IPv4 only"),
    ('6', "IPv6 only"),
    ('A', "forward the authentication agent"),
    ('a', "don't forward the agent"),
    ('C', "compress"),
    ('G', "print the configuration and exit"),
    ('g', "allow remote hosts to connect to forwarded ports"),
    ('K', "GSSAPI authentication and credential forwarding"),
    ('k', "no GSSAPI credential forwarding"),
    ('n', "stdin from /dev/null"),
    ('q', "quiet"),
    ('v', "verbose (repeat for more)"),
    ('X', "X11 forwarding"),
    ('x', "no X11 forwarding"),
    ('Y', "trusted X11 forwarding"),
    ('y', "log to syslog"),
];

/// ssh options refused: they don't make sense with a reconnecting proxy.
const REJECTED_WITH_ARG: &str = "WO";
const REJECTED_FLAGS: &str = "NfM";

const AFTER_HELP: &str = "\
Other ssh options are passed to ssh as is (-A, -J, -p, -i, -o, -F, -l, ...).
Port forwards (-L/-R/-D) come back with every reconnect; connections through them
don't survive one. -W, -N, -f, -O and -M are not supported.
The default backend can be set in ~/.config/dssh/config.toml (top level or [host.NAME]).
A dead connection is noticed by ssh's keepalive (6-8s). To end one sooner, type
<return>~. (return, ~, .): ssh exits and dssh reconnects. SIGUSR1 also forces one.";

fn ssh_id(c: char) -> String {
    format!("ssh-{c}")
}

pub fn command() -> Command {
    let mut cmd = Command::new("dssh")
        .version(env!("CARGO_PKG_VERSION"))
        .about("Persistent SSH sessions backed by tmux, screen or zellij, reconnecting\ninstantly after network changes, drops and sleep.")
        .after_help(AFTER_HELP)
        .arg(
            Arg::new("session")
                .short('s')
                .long("session")
                .value_name("NAME")
                .num_args(0..=1)
                .default_missing_value("")
                .help("join (or create) session dssh-NAME [A-Za-z0-9_-]; without NAME,\nchoose from the server's dssh sessions\n(default: a new session per invocation, dssh-<ID>)"),
        )
        .arg(
            Arg::new("backend")
                .short('b')
                .long("backend")
                .value_name("NAME")
                .value_parser(["tmux", "screen", "zellij"])
                .help("multiplexer on the server (default: tmux, or the config file's)"),
        )
        .arg(
            Arg::new("list")
                .long("list")
                .action(ArgAction::SetTrue)
                .conflicts_with("session")
                .help("list the server's dssh sessions and how to rejoin them"),
        )
        .arg(
            Arg::new("completions")
                .long("completions")
                .value_name("SHELL")
                .value_parser(value_parser!(Shell))
                .exclusive(true)
                .help("print a completion script, e.g. in ~/.zshrc: source <(dssh --completions zsh)"),
        )
        .arg(
            Arg::new("host")
                .value_name("host")
                .value_hint(ValueHint::Hostname)
                .help("[user@]hostname, as for ssh"),
        );
    for &(c, name, hint, help) in SSH_WITH_ARG {
        cmd = cmd.arg(
            Arg::new(ssh_id(c))
                .short(c)
                .value_name(name)
                .value_hint(hint)
                .action(ArgAction::Append)
                .allow_hyphen_values(true)
                .help(help)
                .help_heading("ssh options"),
        );
    }
    for &(c, help) in SSH_FLAGS {
        cmd = cmd.arg(Arg::new(ssh_id(c)).short(c).action(ArgAction::Count).help(help).help_heading("ssh options"));
    }
    for c in REJECTED_WITH_ARG.chars() {
        cmd = cmd.arg(Arg::new(ssh_id(c)).short(c).action(ArgAction::Append).hide(true));
    }
    for c in REJECTED_FLAGS.chars() {
        cmd = cmd.arg(Arg::new(ssh_id(c)).short(c).action(ArgAction::Count).hide(true));
    }
    // dssh always uses -tt; ssh's -t/-T are accepted and ignored.
    for c in ['t', 'T'] {
        cmd = cmd.arg(Arg::new(ssh_id(c)).short(c).action(ArgAction::Count).hide(true));
    }
    cmd
}

pub fn valid_name(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}


/// The pass-through ssh options, in command-line order.
fn ssh_opts(m: &ArgMatches) -> Vec<String> {
    let mut opts: Vec<(usize, String, Option<String>)> = Vec::new();
    for &(c, ..) in SSH_WITH_ARG {
        let id = ssh_id(c);
        if let (Some(idx), Some(vals)) = (m.indices_of(&id), m.get_many::<String>(&id)) {
            for (i, v) in idx.zip(vals) {
                opts.push((i, format!("-{c}"), Some(v.clone())));
            }
        }
    }
    // Flags keep their count (-vv), not each position; their order doesn't matter to ssh.
    for &(c, _) in SSH_FLAGS {
        let id = ssh_id(c);
        if given(m, &id)
            && let Some(i) = m.index_of(&id)
        {
            for _ in 0..m.get_count(&id) {
                opts.push((i, format!("-{c}"), None));
            }
        }
    }
    opts.sort_by_key(|o| o.0);
    opts.into_iter().flat_map(|(_, f, v)| std::iter::once(f).chain(v)).collect()
}

fn given(m: &ArgMatches, id: &str) -> bool {
    m.value_source(id) == Some(clap::parser::ValueSource::CommandLine)
}

pub fn parse<I: IntoIterator<Item = String>>(argv: I) -> Result<Parsed, ArgError> {
    let argv = std::iter::once("dssh".to_string()).chain(argv);
    let m = command().try_get_matches_from(argv).map_err(ArgError::Clap)?;
    if let Some(shell) = m.get_one::<Shell>("completions") {
        return Ok(Parsed::Completions(*shell));
    }
    for c in REJECTED_WITH_ARG.chars().chain(REJECTED_FLAGS.chars()) {
        if given(&m, &ssh_id(c)) {
            return Err(ArgError::Other(format!("ssh option -{c} is not supported by dssh")));
        }
    }
    let mut host = m.get_one::<String>("host").cloned();
    // -s's NAME is optional, so in "dssh -s host" clap reads the host as the name.
    let (session, pick) = match m.get_one::<String>("session").map(String::as_str) {
        None => (None, false),
        Some("") => (None, true),
        Some(v) if host.is_none() => {
            host = Some(v.to_string());
            (None, true)
        }
        Some(v) => (Some(v.to_string()), false),
    };
    if let Some(s) = &session
        && !valid_name(s)
    {
        return Err(ArgError::Other(format!("invalid session name '{s}' (allowed: A-Z a-z 0-9 _ -)")));
    }
    let host = host.ok_or_else(|| ArgError::Other("missing host".into()))?;
    let backend = m.get_one::<String>("backend").and_then(|b| Backend::parse(b));
    Ok(Parsed::Run(Args {
        ssh_opts: ssh_opts(&m),
        host,
        session,
        backend: backend.unwrap_or(Backend::Tmux),
        backend_set: backend.is_some(),
        pick,
        list: m.get_flag("list"),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parsed(v: &[&str]) -> Result<Parsed, ArgError> {
        parse(v.iter().map(|s| s.to_string()))
    }

    fn run(v: &[&str]) -> Args {
        match parsed(v).unwrap() {
            Parsed::Run(a) => a,
            _ => panic!("expected run"),
        }
    }

    #[test]
    fn command_is_valid() {
        command().debug_assert();
    }

    #[test]
    fn basic() {
        let a = run(&["-A", "-p", "2222", "host", "-s", "work", "--backend=screen"]);
        assert_eq!(a.ssh_opts, vec!["-A", "-p", "2222"]);
        assert_eq!(a.host, "host");
        assert_eq!(a.session.as_deref(), Some("work"));
        assert_eq!(a.backend, Backend::Screen);
        assert!(a.backend_set);
    }

    #[test]
    fn clusters_and_order() {
        let a = run(&["-Ap22", "-oFoo=bar", "-tt", "-o", "X=1", "-vv", "u@h", "--session", "x_1"]);
        assert_eq!(a.ssh_opts, vec!["-A", "-p", "22", "-o", "Foo=bar", "-o", "X=1", "-v", "-v"]);
        assert_eq!(a.host, "u@h");
        assert_eq!(a.session.as_deref(), Some("x_1"));
    }

    #[test]
    fn completions() {
        assert!(matches!(parsed(&["--completions", "zsh"]).unwrap(), Parsed::Completions(Shell::Zsh)));
        assert!(matches!(parsed(&["--completions=bash"]).unwrap(), Parsed::Completions(Shell::Bash)));
        assert!(parsed(&["--completions", "tcsh"]).is_err());
    }

    #[test]
    fn list() {
        let a = run(&["-A", "--list", "h"]);
        assert!(a.list);
        assert_eq!(a.ssh_opts, vec!["-A"]);
        assert!(parsed(&["--list", "-s", "x", "h"]).is_err());
    }

    #[test]
    fn session_and_pick() {
        let a = run(&["-s", "0a1b2c", "h"]);
        assert_eq!(a.session.as_deref(), Some("0a1b2c"));
        assert!(!a.pick);
        let a = run(&["-s", "h"]);
        assert!(a.pick && a.session.is_none());
        assert_eq!(a.host, "h");
        let a = run(&["h", "-s"]);
        assert!(a.pick);
        let a = run(&["--session", "-A", "h"]);
        assert!(a.pick);
        assert_eq!(a.ssh_opts, vec!["-A"]);
        assert!(parsed(&["--resume", "x", "h"]).is_err());
    }

    #[test]
    fn forwards() {
        let a = run(&["-L", "8080:localhost:80", "-o", "-R", "-D1080", "h"]);
        assert_eq!(a.ssh_opts, ["-L", "8080:localhost:80", "-o", "-R", "-D", "1080"]);
        assert!(a.has_ssh_opt("LRD") && a.has_ssh_opt("D"));
        assert!(!a.has_ssh_opt("R")); // "-R" here is -o's value
        assert!(!run(&["-v", "-o", "-L", "h"]).has_ssh_opt("LRD"));
    }

    #[test]
    fn errors() {
        let e = |v: &[&str]| parsed(v).is_err();
        assert!(e(&["-W", "a:2", "h"]));
        assert!(e(&["-N", "h"]));
        assert!(e(&["h", "ls"]));
        assert!(e(&["h", "-s", "bad name"]));
        assert!(e(&["-b", "byobu", "h"]));
        assert!(e(&[]));
    }
}
