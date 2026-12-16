//! The connection state machine: ACTIVE / CANDIDATE / DISCONNECTED. dssh
//! reconnects when ssh exits (its keepalive gave up, `<return>~.`, the link
//! dropped) or on SIGUSR1; it never guesses that a quiet connection is dead.
//! Everything runs on one task fed by one channel.

use crate::args::Args;
use crate::pty::{self, PtyChild, PtyEvent};
use crate::remote::{self, rand_hex};
use crate::term;
use std::time::{Duration, Instant};
use tokio::signal::unix::{signal, SignalKind};
use tokio::sync::mpsc;

const MAX_ATTEMPTS_WHILE_ALIVE: u32 = 6;
/// Exit code of `sh FILE` when FILE is missing.
const EXIT_NOT_FOUND: i32 = 127;
/// Helper: a new invocation's random ID is already in use on the server.
const EXIT_ID_TAKEN: i32 = 4;
/// Helper `free-ports`: done, connect for real now.
const EXIT_PORTS_FREED: i32 = 5;
/// Connection IDs: 3 random bytes, 6 hex digits. Collisions are detected (above).
const ID_BYTES: usize = 3;

enum Ev {
    Stdin(Vec<u8>),
    StdinClosed,
    Pty(u64, PtyEvent),
    Winch,
    Cont,
    Tstp,
    Usr1,
    Quit(i32),
    Tick,
}

#[derive(PartialEq, Eq, Debug)]
enum Phase {
    /// Waiting for DSSH-READY (and serving DSSH-UPLOAD in bootstrap mode).
    Preparing,
    /// Sent "go"; discarding output until DSSH-ATTACH.
    Attaching,
    /// Proxying the multiplexer.
    Attached,
}

struct Conn {
    id: u64,
    pty: PtyChild,
    phase: Phase,
    buf: Vec<u8>,
    nonce: String,
    /// Shown to the user and fed from stdin while preparing (password/2FA prompts).
    foreground: bool,
    /// Bytes of `buf` already shown (foreground only).
    shown: usize,
}

#[derive(Debug, Clone, Copy)]
enum Reason {
    Startup,
    Dead,
    Manual,
}

struct Suspicion {
    reason: Reason,
    attempts: u32,
    next_attempt: Option<Instant>,
}

pub struct App {
    args: Args,
    ssh: String,
    conn_id: String,
    /// Multiplexer session: `dssh-NAME` for -s NAME, or this invocation's own `dssh-<ID>`.
    session: String,
    /// `-s` without a name: the first connection lists the sessions to choose from.
    pick_pending: bool,
    /// The sessions on offer while the user is choosing, and what they typed.
    picking: Option<Vec<String>>,
    pick_input: String,
    id_retries: u32,
    helper_path: String,
    tx: mpsc::UnboundedSender<Ev>,
    pty_tx: mpsc::UnboundedSender<(u64, PtyEvent)>,
    next_id: u64,

    active: Option<Conn>,
    candidate: Option<Conn>,
    attached_once: bool,
    /// The helper is known to be installed (checked on the first join only).
    helper_ok: bool,


    suspicion: Option<Suspicion>,
    disconnected_since: Option<Instant>,
    batch_auth_failed: bool,
    last_error: String,
    input_queue: Vec<u8>,
    /// Attached, but the multiplexer hasn't drawn yet: keep queueing input. Until it
    /// has set the tty to raw, keys would hit a cooked tty (a Ctrl-C there would
    /// interrupt the helper). Multiplexers go raw before their first output.
    hold_input: bool,
    /// The link died with -R forwards: the server may still hold their ports for the
    /// dead connection, so the next connection first asks the helper to close it.
    free_ports: bool,
    ws: libc::winsize,
    last_status: Option<Instant>,
}

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || hay.len() < needle.len() {
        return None;
    }
    hay.windows(needle.len()).position(|w| w == needle)
}

/// Line-ending-tolerant marker search: returns (start, end-after-newline).
fn find_marker(buf: &[u8], marker: &str) -> Option<(usize, usize)> {
    let start = find(buf, marker.as_bytes())?;
    let after = start + marker.len();
    let nl = buf[after..].iter().position(|&c| c == b'\n')?;
    Some((start, after + nl + 1))
}

fn is_auth_failure(buf: &[u8]) -> bool {
    let s = String::from_utf8_lossy(buf);
    s.contains("Permission denied") || s.contains("Host key verification failed") || s.contains("Too many authentication failures")
}

fn last_line(buf: &[u8]) -> String {
    let s = String::from_utf8_lossy(buf);
    s.lines().map(str::trim).rfind(|l| !l.is_empty()).unwrap_or("").to_string()
}

impl App {
    fn new(args: Args, tx: mpsc::UnboundedSender<Ev>, pty_tx: mpsc::UnboundedSender<(u64, PtyEvent)>) -> Self {
        let conn_id = rand_hex(ID_BYTES);
        let session = format!("dssh-{}", args.session.as_deref().unwrap_or(&conn_id));
        App {
            session,
            pick_pending: args.pick,
            picking: None,
            pick_input: String::new(),
            id_retries: 0,
            ssh: std::env::var("DSSH_SSH").unwrap_or_else(|_| "ssh".into()),
            helper_path: remote::helper_path(),
            args,
            conn_id,
            tx,
            pty_tx,
            next_id: 1,
            active: None,
            candidate: None,
            attached_once: false,
            helper_ok: false,
            suspicion: None,
            disconnected_since: None,
            batch_auth_failed: false,
            last_error: String::new(),
            input_queue: Vec::new(),
            hold_input: false,
            free_ports: false,
            ws: term::winsize(),
            last_status: None,
        }
    }

    // ---- ssh command lines --------------------------------------------------

    fn prepare_args(&self, nonce: &str) -> String {
        if self.free_ports {
            return format!("free-ports {}", self.conn_id);
        }
        if self.pick_pending {
            return format!("pick {} {nonce}", self.args.backend.name());
        }
        // New invocation: the server checks the ID is unused.
        let fresh = if self.attached_once { 0 } else { 2 };
        format!(
            "prepare {} {} {} {} {}",
            self.conn_id,
            self.args.backend.name(),
            self.session,
            nonce,
            fresh
        )
    }

    fn remote_command(&self, nonce: &str, bootstrap: bool) -> String {
        remote::command(&self.prepare_args(nonce), nonce, bootstrap)
    }

    fn ssh_argv(&self, background: bool, remote: String) -> Vec<String> {
        let mut v: Vec<String> = vec!["-tt".into()];
        let mut o = |s: &str| {
            v.push("-o".into());
            v.push(s.into());
        };
        // Never multiplex over a ControlMaster: a candidate must be a fresh connection.
        o("ControlMaster=no");
        o("ControlPath=none");
        if background {
            o("BatchMode=yes"); // first value wins in ssh: this beats the user's options
        }
        if self.free_ports {
            o("ClearAllForwardings=yes"); // the ports are what this connection frees
        }
        v.extend(self.args.ssh_opts.iter().cloned());
        let mut o = |s: &str| {
            v.push("-o".into());
            v.push(s.into());
        };
        // After the user's options, so theirs win.
        o("ServerAliveInterval=2");
        o("ServerAliveCountMax=3");
        if background {
            o("ConnectTimeout=5");
        }
        v.push(self.args.host.clone());
        v.push(remote);
        v
    }

    fn spawn_conn(&mut self, foreground: bool) -> Result<Conn, String> {
        let nonce = rand_hex(8);
        let bootstrap = !self.helper_ok;
        let argv = self.ssh_argv(!foreground, self.remote_command(&nonce, bootstrap));
        let id = self.next_id;
        self.next_id += 1;
        crate::log(&format!("spawn conn {id} fg={foreground} bootstrap={bootstrap}"));
        let pty = pty::spawn(&self.ssh, &argv, &self.ws, id, self.pty_tx.clone())
            .map_err(|e| format!("cannot run {}: {e}", self.ssh))?;
        Ok(Conn { id, pty, phase: Phase::Preparing, buf: Vec::new(), nonce, foreground, shown: 0 })
    }

    // ---- suspicion / candidates --------------------------------------------

    fn suspect(&mut self, reason: Reason) {
        crate::log(&format!("suspect {reason:?}"));
        if self.candidate.is_some() {
            return;
        }
        match &mut self.suspicion {
            Some(s) => {
                // Already retrying; a new trigger means "try again now".
                s.next_attempt = Some(Instant::now());
                s.reason = reason;
            }
            None => {
                self.suspicion = Some(Suspicion {
                    reason,
                    attempts: 0,
                    next_attempt: Some(Instant::now()),
                })
            }
        }
        self.maybe_attempt();
    }

    /// SIGUSR1. Normally the active connection stays up until a new one is ready, but
    /// with port forwards the new one couldn't take the ports while the active holds
    /// them: then drop the active first, as <return>~. would.
    fn force_reconnect(&mut self) {
        match &mut self.active {
            Some(a) if self.args.has_ssh_opt("LRD") => {
                crate::log("forced reconnect with forwards: closing the active connection");
                a.pty.kill();
            }
            _ => self.suspect(Reason::Manual),
        }
    }

    fn maybe_attempt(&mut self) {
        if self.candidate.is_some() {
            return;
        }
        let Some(s) = &self.suspicion else { return };
        match s.next_attempt {
            Some(t) if t <= Instant::now() => {}
            _ => return,
        }
        let foreground = if self.batch_auth_failed {
            if self.active.is_some() {
                // Can't prompt while the active connection owns the screen; wait for it to die.
                crate::log("batch auth failed; not racing while active is alive");
                self.suspicion = None;
                return;
            }
            self.batch_auth_failed = false;
            self.clear_status();
            term::write_out(b"\r\n");
            true
        } else {
            false
        };
        match self.spawn_conn(foreground) {
            Ok(c) => {
                self.suspicion.as_mut().unwrap().next_attempt = None;
                self.candidate = Some(c);
            }
            Err(e) => {
                self.last_error = e;
                self.schedule_retry();
            }
        }
    }

    fn schedule_retry(&mut self) {
        let alive = self.active.is_some();
        let Some(s) = &mut self.suspicion else { return };
        s.attempts += 1;
        if alive && s.attempts >= MAX_ATTEMPTS_WHILE_ALIVE {
            crate::log("giving up on candidate; active still alive");
            self.suspicion = None;
            return;
        }
        let backoff = match s.attempts {
            0 | 1 => 250,
            2 => 500,
            3 => 1000,
            _ => 2000,
        };
        s.next_attempt = Some(Instant::now() + Duration::from_millis(backoff));
    }

    fn on_ready(&mut self) {
        let mut cand = self.candidate.take().unwrap();
        let reason = self.suspicion.as_ref().map(|s| s.reason);
        self.suspicion = None;
        crate::log(&format!("switching to conn {} ({reason:?})", cand.id));
        cand.pty.write(format!("go {}\n", cand.nonce).as_bytes());
        cand.phase = Phase::Attaching;
        cand.buf.clear();
        if let Some(mut old) = self.active.take() {
            old.pty.kill();
        }
        self.active = Some(cand);
    }

    // ---- events ----------------------------------------------------------------

    async fn on_pty(&mut self, id: u64, ev: PtyEvent) {
        match ev {
            PtyEvent::Output(data) => self.on_output(id, data),
            PtyEvent::Exit(code) => self.on_exit(id, code).await,
        }
    }

    fn on_output(&mut self, id: u64, data: Vec<u8>) {
        if self.active.as_ref().is_some_and(|a| a.id == id) {
            let a = self.active.as_mut().unwrap();
            match a.phase {
                Phase::Attached => {
                    term::write_out(&data);
                    if self.hold_input && !data.is_empty() {
                        self.flush_input();
                    }
                }
                Phase::Attaching => {
                    a.buf.extend_from_slice(&data);
                    let marker = format!("DSSH-ATTACH {}", a.nonce);
                    if let Some((_, end)) = find_marker(&a.buf, &marker) {
                        let rest = a.buf.split_off(end);
                        a.buf.clear();
                        a.phase = Phase::Attached;
                        if self.attached_once {
                            term::write_out(term::RESET_MODES.as_bytes());
                        }
                        self.attached_once = true;
                        self.helper_ok = true;
                        self.disconnected_since = None;
                        self.last_status = None;
                        term::write_out(&rest);
                        self.hold_input = true;
                        if !rest.is_empty() {
                            self.flush_input();
                        }
                        crate::log("attached");
                    }
                }
                Phase::Preparing => unreachable!("active is never preparing"),
            }
            return;
        }
        if self.candidate.as_ref().is_some_and(|c| c.id == id) {
            let c = self.candidate.as_mut().unwrap();
            c.buf.extend_from_slice(&data);
            // In-band helper upload (bootstrap only, when the cache is missing).
            let upload = format!("DSSH-UPLOAD {}", c.nonce);
            if let Some((start, end)) = find_marker(&c.buf, &upload) {
                crate::log("uploading helper");
                c.pty.write(remote::upload_payload().as_bytes());
                c.buf.drain(start..end);
                c.shown = c.shown.min(start);
            }
            let ready = format!("DSSH-READY {}", c.nonce);
            let found = find_marker(&c.buf, &ready);
            let list_at = find(&c.buf, format!("DSSH-LIST {}", c.nonce).as_bytes());
            if c.foreground {
                // Show everything except our markers (and a possible marker prefix at the end).
                let limit = match found.map(|f| f.0).or(list_at) {
                    Some(start) => start,
                    None => {
                        let keep = "DSSH-UPLOAD ".len() + c.nonce.len() + 2;
                        let mut l = c.buf.len().saturating_sub(keep);
                        // Don't hold back text that can't be the start of a marker.
                        if let Some(p) = find(&c.buf[l..], b"DSSH-") {
                            l += p;
                        } else {
                            l = c.buf.len();
                        }
                        l
                    }
                };
                if limit > c.shown {
                    term::write_out(&c.buf[c.shown..limit]);
                    c.shown = limit;
                }
            } else if c.buf.len() > 1 << 20 {
                let cut = c.buf.len() - (1 << 16);
                c.buf.drain(..cut);
            }
            if found.is_some() {
                self.on_ready();
                return;
            }
            if let Some(start) = list_at
                && let Some((_, end)) = find_marker(&c.buf, &format!("DSSH-PICK {}", c.nonce))
            {
                let list = String::from_utf8_lossy(&c.buf[start..end]).into_owned();
                c.buf.drain(..end);
                c.shown = 0;
                self.show_picker(&list);
            }
        }
    }

    // ---- -s without a name ----------------------------------------------------

    fn show_picker(&mut self, list: &str) {
        let nonce = self.candidate.as_ref().unwrap().nonce.clone();
        let Some((now, sessions)) = crate::list::parse(list, &nonce, self.args.backend) else {
            self.candidate.as_ref().unwrap().pty.write(format!("abort {nonce}\n").as_bytes());
            return;
        };
        if sessions.is_empty() {
            let _ = self.tx.send(Ev::Quit(-2));
            self.last_error = format!("no dssh sessions on {}", self.args.host);
            return;
        }
        let mut rows = vec![["", "SESSION", "ATTACHED", "WINDOWS", "ACTIVE"].map(String::from).to_vec()];
        for (i, s) in sessions.iter().enumerate() {
            let mut r = vec![format!("{})", i + 1)];
            r.extend(crate::list::cells(now, s));
            rows.push(r);
        }
        let mut out = String::new();
        for l in crate::list::align(&rows) {
            out.push_str(l.trim_end());
            out.push_str("\r\n");
        }
        term::write_out(out.as_bytes());
        self.picking = Some(sessions.into_iter().map(|s| s.name).collect());
        self.pick_prompt();
    }

    fn pick_prompt(&self) {
        let n = self.picking.as_ref().map_or(0, Vec::len);
        let range = if n == 1 { "1".to_string() } else { format!("1-{n}") };
        term::write_out(format!("Resume which session? [{range}] {}", self.pick_input).as_bytes());
    }

    fn on_pick_input(&mut self, data: &[u8]) {
        for &b in data {
            match b {
                b'0'..=b'9' => {
                    self.pick_input.push(b as char);
                    term::write_out(&[b]);
                }
                0x7f | 0x08 => {
                    if self.pick_input.pop().is_some() {
                        term::write_out(b"\x08 \x08");
                    }
                }
                b'\r' | b'\n' => {
                    term::write_out(b"\r\n");
                    let names = self.picking.as_ref().unwrap();
                    let choice = self.pick_input.parse::<usize>().ok().filter(|&i| i >= 1 && i <= names.len());
                    self.pick_input.clear();
                    let Some(i) = choice else {
                        self.pick_prompt();
                        continue;
                    };
                    let name = names[i - 1].clone();
                    self.picking = None;
                    self.pick_pending = false;
                    crate::log(&format!("picked {name}"));
                    self.session = name;
                    let c = self.candidate.as_ref().unwrap();
                    c.pty.write(format!("pick {} {} {}\n", c.nonce, self.conn_id, self.session).as_bytes());
                    return;
                }
                0x03 | 0x04 | b'q' => {
                    term::write_out(b"\r\n");
                    let _ = self.tx.send(Ev::Quit(-2));
                    return;
                }
                _ => {}
            }
        }
    }

    async fn on_exit(&mut self, id: u64, code: i32) {
        crate::log(&format!("conn {id} exited with {code}"));
        if self.candidate.as_ref().is_some_and(|c| c.id == id) {
            let c = self.candidate.take().unwrap();
            self.on_candidate_failed(c, code).await;
            return;
        }
        if self.active.as_ref().is_some_and(|a| a.id == id) {
            let a = self.active.take().unwrap();
            if a.phase == Phase::Attaching && code != 255 {
                if code == EXIT_NOT_FOUND && !self.helper_ok {
                    self.fatal(code, &a.buf).await;
                }
                if code == EXIT_NOT_FOUND {
                    // Helper cache vanished between READY and attach: bootstrap again.
                    self.helper_ok = false;
                    self.enter_disconnected();
                    self.suspect(Reason::Dead);
                    return;
                }
                self.fatal(code, &a.buf).await;
            }
            if code == 255 || a.phase == Phase::Attaching {
                // Connection lost (or killed).
                self.free_ports = self.args.has_ssh_opt("R");
                self.enter_disconnected();
                self.suspect(Reason::Dead);
                return;
            }
            // Intentional detach or the session ended.
            self.shutdown(code, true, None).await;
        }
        // Otherwise: a retired or aborted connection. Ignore.
    }

    async fn on_candidate_failed(&mut self, c: Conn, code: i32) {
        let initial = !self.attached_once && c.foreground;
        if initial && code == EXIT_ID_TAKEN && !self.pick_pending {
            self.id_retries += 1;
            if self.id_retries <= 5 {
                self.conn_id = rand_hex(ID_BYTES);
                if self.args.session.is_none() {
                    self.session = format!("dssh-{}", self.conn_id);
                }
                crate::log(&format!("id taken; retrying as {}", self.conn_id));
                match self.spawn_conn(true) {
                    Ok(c) => self.candidate = Some(c),
                    Err(e) => self.shutdown(255, false, Some(e)).await,
                }
                return;
            }
        }
        if initial {
            // First connection: behave like ssh. Its output was already shown.
            let rest = if c.shown < c.buf.len() { c.buf[c.shown..].to_vec() } else { Vec::new() };
            term::write_out(&rest);
            self.shutdown(code, false, None).await;
        }
        if code == EXIT_PORTS_FREED && self.free_ports {
            crate::log("old connection closed; reconnecting");
            self.free_ports = false;
            if let Some(s) = &mut self.suspicion {
                s.next_attempt = Some(Instant::now());
            }
            self.maybe_attempt();
            return;
        }
        if code == EXIT_NOT_FOUND && self.helper_ok {
            crate::log("helper cache missing; will bootstrap");
            self.helper_ok = false;
            if let Some(s) = &mut self.suspicion {
                s.next_attempt = Some(Instant::now());
            }
            self.maybe_attempt();
            return;
        }
        if code != 255 {
            // The helper itself failed (multiplexer missing, bad session...).
            if self.active.is_none() {
                self.fatal(code, &c.buf).await;
            }
            crate::log(&format!("candidate helper error: {}", last_line(&c.buf)));
            self.suspicion = None;
            return;
        }
        self.last_error = last_line(&c.buf);
        if is_auth_failure(&c.buf) {
            if c.foreground {
                self.shutdown(255, false, Some("authentication failed".into())).await;
            }
            self.batch_auth_failed = true;
            if let Some(s) = &mut self.suspicion {
                s.next_attempt = Some(Instant::now());
            }
            self.maybe_attempt();
            return;
        }
        self.schedule_retry();
        self.maybe_attempt();
    }

    /// The multiplexer has drawn: send what was typed during the reconnect.
    fn flush_input(&mut self) {
        self.hold_input = false;
        let q = std::mem::take(&mut self.input_queue);
        if let Some(a) = &self.active
            && !q.is_empty()
        {
            a.pty.write(&q);
        }
    }

    fn on_stdin(&mut self, data: Vec<u8>) {
        if self.picking.is_some() {
            self.on_pick_input(&data);
            return;
        }
        if let Some(c) = &self.candidate
            && c.foreground && c.phase == Phase::Preparing {
                c.pty.write(&data);
                return;
            }
        match &self.active {
            Some(a) if a.phase == Phase::Attached && !self.hold_input => {
                a.pty.write(&data);
            }
            Some(_) => self.input_queue.extend_from_slice(&data),
            None => {
                if data.contains(&0x03) && self.attached_once {
                    if self.last_error.is_empty() {
                        self.last_error = format!("cannot reconnect to {}", self.args.host);
                    }
                    let _ = self.tx.send(Ev::Quit(-1));
                }
            }
        }
    }

    fn on_tick(&mut self) {
        let now = Instant::now();
        self.maybe_attempt();
        if self.disconnected_since.is_some()
            && !self.candidate.as_ref().is_some_and(|c| c.foreground)
            && self.last_status.is_none_or(|t| now.duration_since(t) >= Duration::from_secs(1))
        {
            self.draw_status();
        }
    }

    // ---- disconnected UI ----------------------------------------------------

    fn enter_disconnected(&mut self) {
        if self.disconnected_since.is_none() {
            self.disconnected_since = Some(Instant::now());
            self.input_queue.clear();
            term::write_out(term::RESET_MODES.as_bytes());
            self.draw_status();
        }
    }

    fn draw_status(&mut self) {
        let Some(since) = self.disconnected_since else { return };
        self.last_status = Some(Instant::now());
        let secs = since.elapsed().as_secs();
        let mut msg = format!(" [dssh] reconnecting to {}… {secs}s", self.args.host);
        if !self.last_error.is_empty() {
            msg.push_str(&format!(" ({})", self.last_error));
        }
        msg.push_str("  Ctrl-C to quit ");
        let cols = self.ws.ws_col.max(1) as usize;
        let mut line: String = msg.chars().take(cols).collect();
        let pad = cols.saturating_sub(line.chars().count());
        line.extend(std::iter::repeat_n(' ', pad));
        let out = format!("\x1b7\x1b[{};1H\x1b[0;7m{line}\x1b[0m\x1b8", self.ws.ws_row);
        term::write_out(out.as_bytes());
    }

    fn clear_status(&mut self) {
        if self.disconnected_since.is_some() {
            let out = format!("\x1b7\x1b[{};1H\x1b[0m\x1b[2K\x1b8", self.ws.ws_row);
            term::write_out(out.as_bytes());
        }
    }

    // ---- exit ------------------------------------------------------------------

    async fn fatal(&mut self, code: i32, buf: &[u8]) -> ! {
        let text = String::from_utf8_lossy(buf).replace("\r\n", "\n");
        let text = text.trim();
        self.shutdown(code, false, Some(if text.is_empty() { format!("remote helper failed ({code})") } else { text.to_string() }))
            .await
    }

    async fn shutdown(&mut self, code: i32, release: bool, msg: Option<String>) -> ! {
        crate::log(&format!("shutdown code={code} release={release}"));
        if let Some(mut c) = self.candidate.take() {
            c.pty.kill();
        }
        if let Some(mut a) = self.active.take() {
            a.pty.kill();
        }
        if !release {
            term::write_out(term::RESET_MODES.as_bytes());
            if self.attached_once {
                term::write_out(term::LEAVE_ALT.as_bytes());
            }
        }
        term::restore();
        if let Some(m) = msg {
            eprintln!("\r\ndssh: {m}");
        }
        if self.attached_once {
            // Detached, or lost it for good (auth failed, gave up...). After the
            // session's last shell exits there's nothing to rejoin, but the hint is harmless.
            eprintln!("To rejoin run: {}", crate::list::join_command(&self.args, &self.session));
        }
        if release && self.attached_once {
            self.release().await;
        }
        std::process::exit(code);
    }

    /// Best effort: hand off the agent link and drop our pidfile. The session is kept.
    async fn release(&self) {
        let remote = format!(
            "sh {} release {} {} {}",
            self.helper_path,
            self.conn_id,
            self.args.backend.name(),
            self.session
        );
        let mut argv: Vec<String> = vec!["-T".into()];
        argv.extend(remote::base_ssh_opts());
        argv.extend(["-o".into(), "BatchMode=yes".into()]);
        argv.extend(self.args.ssh_opts.iter().filter(|o| *o != "-A").cloned());
        argv.extend(["-o".into(), "ConnectTimeout=2".into(), self.args.host.clone(), remote]);
        let child = tokio::process::Command::new(&self.ssh)
            .args(&argv)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true)
            .spawn();
        if let Ok(mut child) = child {
            let _ = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
        }
    }
}

pub async fn run(args: Args) -> i32 {
    let (tx, mut rx) = mpsc::unbounded_channel::<Ev>();
    let (pty_tx, mut pty_rx) = mpsc::unbounded_channel::<(u64, PtyEvent)>();

    // stdin reader thread (blocking reads on the tty).
    {
        let tx = tx.clone();
        std::thread::spawn(move || {
            let mut buf = vec![0u8; 4096];
            loop {
                let n = unsafe { libc::read(0, buf.as_mut_ptr().cast(), buf.len()) };
                if n > 0 {
                    if tx.send(Ev::Stdin(buf[..n as usize].to_vec())).is_err() {
                        break;
                    }
                } else if n < 0 && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                    continue;
                } else {
                    let _ = tx.send(Ev::StdinClosed);
                    break;
                }
            }
        });
    }

    // Signals.
    for (kind, ev) in [
        (libc::SIGWINCH, 0),
        (libc::SIGCONT, 1),
        (libc::SIGTSTP, 2),
        (libc::SIGUSR1, 3),
        (libc::SIGHUP, 4),
        (libc::SIGTERM, 5),
        (libc::SIGINT, 6),
        (libc::SIGQUIT, 7),
    ] {
        let tx = tx.clone();
        let mut s = match signal(SignalKind::from_raw(kind)) {
            Ok(s) => s,
            Err(_) => continue,
        };
        tokio::spawn(async move {
            while s.recv().await.is_some() {
                let e = match ev {
                    0 => Ev::Winch,
                    1 => Ev::Cont,
                    2 => Ev::Tstp,
                    3 => Ev::Usr1,
                    _ => Ev::Quit(128 + kind),
                };
                if tx.send(e).is_err() {
                    break;
                }
            }
        });
    }

    // Ticks.
    {
        let tx = tx.clone();
        tokio::spawn(async move {
            let mut iv = tokio::time::interval(Duration::from_millis(100));
            loop {
                iv.tick().await;
                if tx.send(Ev::Tick).is_err() {
                    break;
                }
            }
        });
    }

    let mut app = App::new(args, tx.clone(), pty_tx);

    if let Err(e) = term::enter_raw() {
        eprintln!("dssh: cannot set raw mode: {e}");
        return 1;
    }

    // First connection: foreground and interactive.
    match app.spawn_conn(true) {
        Ok(c) => {
            app.suspicion = Some(Suspicion { reason: Reason::Startup, attempts: 0, next_attempt: None });
            app.candidate = Some(c);
        }
        Err(e) => app.shutdown(255, false, Some(e)).await,
    }

    loop {
        let ev = tokio::select! {
            biased;
            Some((id, pe)) = pty_rx.recv() => Ev::Pty(id, pe),
            Some(ev) = rx.recv() => ev,
        };
        match ev {
            Ev::Pty(id, pe) => app.on_pty(id, pe).await,
            Ev::Stdin(d) => app.on_stdin(d),
            Ev::StdinClosed => app.shutdown(129, true, None).await,
            Ev::Winch => {
                app.ws = term::winsize();
                for c in [&app.active, &app.candidate].into_iter().flatten() {
                    c.pty.resize(&app.ws);
                }
                if app.disconnected_since.is_some() {
                    app.draw_status();
                }
            }
            Ev::Tstp => {
                term::write_out(term::RESET_MODES.as_bytes());
                term::restore();
                unsafe { libc::raise(libc::SIGSTOP) };
            }
            Ev::Cont => {
                let _ = term::enter_raw();
                app.ws = term::winsize();
                for c in [&app.active, &app.candidate].into_iter().flatten() {
                    c.pty.resize(&app.ws);
                }
            }
            Ev::Usr1 if app.attached_once => app.force_reconnect(),
            Ev::Usr1 => {}
            Ev::Quit(-2) => {
                let msg = std::mem::take(&mut app.last_error);
                app.shutdown(1, false, (!msg.is_empty()).then_some(msg)).await
            }
            Ev::Quit(-1) => {
                let msg = std::mem::take(&mut app.last_error);
                app.shutdown(255, false, Some(msg)).await
            }
            Ev::Quit(code) => app.shutdown(code, true, None).await,
            Ev::Tick => app.on_tick(),
        }
    }
}
