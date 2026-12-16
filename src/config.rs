//! ~/.config/dssh/config.toml
//!
//!     backend = "zellij"        # default for every host
//!
//!     [host.office333]          # the host as typed, or the part after "user@"
//!     backend = "tmux"
//!
//! Precedence: -b, then the host's section, then the top level, then tmux.

use crate::args::Backend;
use serde::Deserialize;
use std::collections::HashMap;
use std::path::PathBuf;

#[derive(Deserialize, Default, Debug)]
#[serde(deny_unknown_fields)]
pub struct Config {
    backend: Option<Backend>,
    #[serde(default)]
    host: HashMap<String, HostConfig>,
}

#[derive(Deserialize, Default, Debug)]
#[serde(deny_unknown_fields)]
struct HostConfig {
    backend: Option<Backend>,
}

/// $DSSH_CONFIG, else $XDG_CONFIG_HOME/dssh/config.toml, else ~/.config/dssh/config.toml.
pub fn path() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("DSSH_CONFIG") {
        return Some(p.into());
    }
    let base = match std::env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
        Some(x) => PathBuf::from(x),
        None => PathBuf::from(std::env::var_os("HOME")?).join(".config"),
    };
    Some(base.join("dssh/config.toml"))
}

pub fn parse(text: &str) -> Result<Config, String> {
    toml::from_str(text).map_err(|e| e.to_string())
}

/// Load the config file; a missing file is an empty config.
pub fn load() -> Result<Config, String> {
    let Some(p) = path() else { return Ok(Config::default()) };
    match std::fs::read_to_string(&p) {
        Ok(text) => parse(&text).map_err(|e| format!("{}: {e}", p.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Config::default()),
        Err(e) => Err(format!("{}: {e}", p.display())),
    }
}

impl Config {
    /// The backend for `host` (as typed on the command line), if the config sets one.
    pub fn backend(&self, host: &str) -> Option<Backend> {
        let bare = host.rsplit_once('@').map_or(host, |(_, h)| h);
        [host, bare]
            .iter()
            .find_map(|h| self.host.get(*h).and_then(|c| c.backend))
            .or(self.backend)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn precedence() {
        let c = parse(
            r#"
backend = "zellij"
[host.office333]
backend = "tmux"
[host."me@box"]
backend = "screen"
"#,
        )
        .unwrap();
        assert_eq!(c.backend("office333"), Some(Backend::Tmux));
        assert_eq!(c.backend("tom@office333"), Some(Backend::Tmux));
        assert_eq!(c.backend("me@box"), Some(Backend::Screen));
        assert_eq!(c.backend("other"), Some(Backend::Zellij));
        assert_eq!(parse("").unwrap().backend("x"), None);
    }

    #[test]
    fn rejects_typos() {
        assert!(parse(r#"backend = "tmuxx""#).is_err());
        assert!(parse(r#"backnd = "tmux""#).is_err());
        assert!(parse("[host.x]\nshell = \"zsh\"").is_err());
    }
}
