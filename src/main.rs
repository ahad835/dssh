mod app;
mod args;
mod config;
mod list;
mod pty;
mod remote;
mod term;

use std::io::Write;

/// Debug log, enabled by DSSH_LOG=/path/to/file.
pub fn log(msg: &str) {
    use std::sync::OnceLock;
    static PATH: OnceLock<Option<String>> = OnceLock::new();
    let Some(path) = PATH.get_or_init(|| std::env::var("DSSH_LOG").ok()) else { return };
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
        let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
        let _ = writeln!(f, "{}.{:03} [{}] {msg}", t.as_secs(), t.subsec_millis(), std::process::id());
    }
}

fn main() {
    let parsed = match args::parse(std::env::args().skip(1)) {
        Ok(p) => p,
        Err(args::ArgError::Clap(e)) => e.exit(),
        Err(e) => {
            eprintln!("dssh: {e}");
            std::process::exit(2);
        }
    };
    let args = match parsed {
        args::Parsed::Completions(shell) => {
            clap_complete::generate(shell, &mut args::command(), "dssh", &mut std::io::stdout());
            return;
        }
        args::Parsed::Run(a) => a,
    };
    let mut args = args;
    match config::load() {
        Ok(cfg) => {
            if !args.backend_set
                && let Some(b) = cfg.backend(&args.host) {
                    args.backend = b;
                }
        }
        Err(e) => {
            eprintln!("dssh: {e}");
            std::process::exit(2);
        }
    }
    if args.list {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("tokio runtime");
        std::process::exit(rt.block_on(list::run(&args)));
    }
    if !term::is_tty(0) || !term::is_tty(1) {
        eprintln!("dssh: stdin and stdout must be a terminal");
        std::process::exit(2);
    }
    term::install_panic_hook();
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("tokio runtime");
    let code = rt.block_on(app::run(args));
    term::restore();
    std::process::exit(code);
}
