//! The server helper and the commands that run it.

pub const HELPER: &str = include_str!("helper.sh");

/// Random lowercase hex of `n` bytes.
pub fn rand_hex(n: usize) -> String {
    use std::io::Read;
    let mut b = vec![0u8; n];
    if std::fs::File::open("/dev/urandom").and_then(|mut f| f.read_exact(&mut b)).is_err() {
        let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
        let seed = t.as_nanos() as u64 ^ (std::process::id() as u64) << 32;
        for (i, x) in b.iter_mut().enumerate() {
            *x = (seed.rotate_left(i as u32 * 8) & 0xff) as u8;
        }
    }
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// FNV-1a: content address for the cached helper (not a security boundary; the
/// cache lives in the user's own home directory).
fn helper_hash() -> String {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in HELPER.bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    format!("{h:016x}")
}

/// Where the helper is cached on the server.
pub fn helper_path() -> String {
    format!("~/.cache/dssh/helper-{}.sh", helper_hash())
}

/// POSIX `cksum` of `data` (CRC-32, polynomial 0x04C11DB7, length appended), as the
/// server's `cksum < file` prints it: "CRC LENGTH".
fn posix_cksum(data: &[u8]) -> String {
    fn step(crc: u32, b: u8) -> u32 {
        let mut c = crc ^ (u32::from(b) << 24);
        for _ in 0..8 {
            c = if c & 0x8000_0000 != 0 { (c << 1) ^ 0x04C1_1DB7 } else { c << 1 };
        }
        c
    }
    let mut crc = data.iter().fold(0, |c, &b| step(c, b));
    let mut n = data.len();
    while n > 0 {
        crc = step(crc, n as u8);
        n >>= 8;
    }
    format!("{} {}", !crc, data.len())
}

/// The helper as it is written on the server (each line, newline-terminated).
fn helper_file() -> String {
    HELPER.lines().flat_map(|l| [l, "\n"]).collect()
}

/// Remote command running `helper.sh ARGS`. Without `bootstrap` it runs the cached
/// helper directly, exiting 127 if it's gone (not `sh FILE`'s own code for a missing
/// file: bash says 127, dash 2). With `bootstrap`, a missing helper, or one whose
/// `cksum` is wrong, is first received on stdin: the command prints `DSSH-UPLOAD
/// <nonce>` and reads lines up to `DSSH-EOF` (see [`upload_payload`]), and checks the
/// `cksum` of what it got before caching it. Every login shell (sh, bash, zsh,
/// fish, csh) must parse these: no `!` before a word, no `$(...)`, single quotes only.
pub fn command(args: &str, nonce: &str, bootstrap: bool) -> String {
    let path = helper_path();
    if !bootstrap {
        return format!("exec sh -c '[ -f \"$0\" ] || exit 127; exec sh \"$0\" \"$@\"' {path} {args}");
    }
    let file = path.trim_start_matches("~/");
    let sum = posix_cksum(helper_file().as_bytes());
    format!(
        "exec sh -c 'D=$HOME/.cache/dssh; P=$HOME/{file}; C=\"{sum}\"; \
if [ -f \"$P\" ] && cksum < \"$P\" | grep -qxF \"$C\"; then :; else \
mkdir -p \"$D\" && chmod 700 \"$D\" || exit 3; stty -echo 2>/dev/null; \
echo DSSH-UPLOAD {nonce}; T=\"$P.$$\"; : > \"$T\" || exit 3; \
while IFS= read -r l && [ \"$l\" != DSSH-EOF ]; do printf \"%s\\n\" \"$l\" >> \"$T\"; done; \
cksum < \"$T\" | grep -qxF \"$C\" || {{ rm -f \"$T\"; echo \"dssh: the helper upload to $P arrived damaged\" >&2; exit 3; }}; \
mv -f \"$T\" \"$P\" || exit 3; fi; exec sh \"$P\" \"$@\"' dssh {args}"
    )
}

/// What to send after `DSSH-UPLOAD`.
pub fn upload_payload() -> String {
    helper_file() + "DSSH-EOF\n"
}

/// Base ssh options for every connection: never ride a ControlMaster, which may be
/// dead. ssh uses the first value it sees for an option, so these can't be overridden.
/// For the side connections (--list, release): no multiplexing, and none of the
/// user's port forwards, which the session's connection holds.
pub fn base_ssh_opts() -> Vec<String> {
    ["-o", "ControlMaster=no", "-o", "ControlPath=none", "-o", "ClearAllForwardings=yes"]
        .iter()
        .map(|s| s.to_string())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn system_cksum(data: &[u8]) -> String {
        use std::io::Write;
        let mut c = std::process::Command::new("cksum")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        c.stdin.take().unwrap().write_all(data).unwrap();
        String::from_utf8(c.wait_with_output().unwrap().stdout).unwrap().trim().to_string()
    }

    /// Run the bootstrap command under sh with a throwaway HOME, `input` on stdin.
    fn bootstrap(input: &str) -> (i32, String, bool) {
        use std::io::Write;
        let home = std::env::temp_dir().join(format!("dssh-test-{}", rand_hex(6)));
        std::fs::create_dir_all(&home).unwrap();
        let mut c = std::process::Command::new("sh")
            .arg("-c")
            .arg(command("unknown-command", "00", true))
            .env("HOME", &home)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        c.stdin.take().unwrap().write_all(input.as_bytes()).unwrap();
        let out = c.wait_with_output().unwrap();
        let cached = home.join(helper_path().trim_start_matches("~/")).exists();
        std::fs::remove_dir_all(&home).unwrap();
        (out.status.code().unwrap_or(-1), String::from_utf8_lossy(&out.stderr).into_owned(), cached)
    }

    #[test]
    fn upload_is_checked() {
        // Damaged in transit: refused, nothing cached.
        let damaged = upload_payload().replacen("set -u", "set -x", 1);
        let (code, err, cached) = bootstrap(&damaged);
        assert_eq!(code, 3);
        assert!(err.contains("arrived damaged"), "{err}");
        assert!(!cached);
        // Intact: cached (then the helper rejects the bogus command).
        let (_, err, cached) = bootstrap(&upload_payload());
        assert!(cached, "{err}");
    }

    #[test]
    fn cksum_matches_the_system() {
        assert_eq!(posix_cksum(b""), "4294967295 0");
        for data in [&b"a"[..], b"hello world\n", &[0u8; 300], helper_file().as_bytes()] {
            assert_eq!(posix_cksum(data), system_cksum(data));
        }
    }
}
