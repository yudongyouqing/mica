//! Adaptive dual-tier SSH domain transport (#198 P1-3A).
//!
//! Tier 1 (`ssh_mux`): a single `ssh` round-trip probes the remote and — when
//! a `mica-mux` binary exists there — `exec`s `mica-mux proxy --stdio`, so the
//! very same SSH child becomes the binary [`TunnelFrame`] transport (zero
//! second handshake, zero private-key handling by Mica).
//! Tier 2 (`ssh_raw`): the remote answers `__MICA_NO_MUX__ <hostname>` and
//! panes fall back to a plain `ssh -tt` PTY with honest (all-false) capabilities.
//!
//! Two invariants keep the probe correct against arbitrary remote login noise
//! (MOTDs, profile output, BEL, non-UTF-8 banners):
//!
//! * **Single-argument remote commands.** ssh concatenates every argument
//!   after the destination into ONE remote command string, which the remote
//!   login shell re-tokenizes. The probe script therefore travels as a single
//!   `sh -lc '<quoted script>'` argument (never as separate `sh`/`-c`/script
//!   argv words), and the tier-2 remote command as a single
//!   `sh -c '<quoted command>'` argument.
//! * **Magic-line gated frame mode.** The probe script prints
//!   [`MUX_MAGIC_LINE`] immediately before `exec`ing the remote proxy; the
//!   client only switches to [`TunnelFrame`] parsing after seeing that line.
//!   Everything before it is banner noise: consumed line-by-line (raw bytes,
//!   lossily decoded for matching) and never mistaken for frame tags — a BEL
//!   (0x07) or other 0x01-0x08 byte inside a MOTD can no longer be read as a
//!   frame header.
//!
//! [`SshTransport`] is injectable so cross-platform tests can simulate
//! bridges, `__MICA_NO_MUX__` answers, and permanent network drops without a
//! real SSH server.

use std::io::{self, BufRead, BufReader, Read, Write};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use portable_pty::CommandBuilder;

use crate::tunnel::{TunnelFrame, write_tunnel_frame};

/// Marker the remote probe script prints when no `mica-mux` exists there.
pub const NO_MUX_MARKER: &str = "__MICA_NO_MUX__";

/// Line the probe script prints immediately before `exec`ing the remote
/// stdio proxy. The client gates frame parsing on this line so login-banner
/// noise can never be mistaken for [`TunnelFrame`] bytes.
pub const MUX_MAGIC_LINE: &str = "__MICA_MUX_V1__";

/// Default dead-connection detection for tier-2 raw panes (F6-07): on a
/// silently dropped network (sleep/wake, NAT expiry) the `ssh -tt` process
/// would otherwise hang forever and freeze the pane. Values match the tier-1
/// probe defaults; user `ssh_options` may override each of them (OpenSSH
/// keeps the first obtained value, and these are appended after user options).
pub const RAW_KEEPALIVE_OPTIONS: [&str; 3] = [
    "ServerAliveInterval=15",
    "ServerAliveCountMax=4",
    "ConnectTimeout=10",
];

/// Tunnel keep-alive / reconnect tuning (overridable per `MuxConfig` for tests).
#[derive(Clone, Debug)]
pub struct SshConfig {
    /// Backoff sleeps between reconnect attempts; length = total attempt budget.
    pub reconnect_delays_ms: Vec<u64>,
    pub ping_interval_ms: u64,
    /// A tunnel whose `Pong` is silent for this long is declared dead.
    pub ping_timeout_ms: u64,
    /// RPC-side wait for probe + `Hello`/`Ping`/`Pong` + remote snapshot.
    pub connect_timeout_ms: u64,
    /// RPC-side wait for tunnelled control-plane responses (`pane.spawn`).
    pub ctl_timeout_ms: u64,
}

impl Default for SshConfig {
    fn default() -> Self {
        Self {
            reconnect_delays_ms: vec![1000, 2000, 4000, 8000, 15000, 15000, 15000],
            ping_interval_ms: 5000,
            ping_timeout_ms: 15_000,
            connect_timeout_ms: 15_000,
            ctl_timeout_ms: 10_000,
        }
    }
}

/// Boxed transport halves handed to the tunnel session threads.
pub type SshTunnelRead = Box<dyn Read + Send>;
pub type SshTunnelWrite = Box<dyn Write + Send>;

/// Result of one adaptive probe round-trip.
pub enum SshProbeOutcome {
    /// The remote runs `mica-mux proxy --stdio`; its stdio is the live tunnel.
    Mux {
        reader: SshTunnelRead,
        writer: SshTunnelWrite,
    },
    /// The remote answered but has no `mica-mux`; carries the remote hostname.
    NoMux { hostname: String },
}

/// Injectable SSH transport (production: system `ssh`; tests: fakes).
pub trait SshTransport: Send + Sync {
    /// Probe `<alias>` and, on tier-1 success, yield the established tunnel.
    fn probe_connect(&self, alias: &str) -> io::Result<SshProbeOutcome>;

    /// Build the tier-2 `ssh -tt` PTY command for a raw pane.
    fn build_raw_command(
        &self,
        alias: &str,
        cwd: Option<&str>,
        argv: Option<&[String]>,
    ) -> CommandBuilder;
}

/// Production transport: spawn the system `ssh` binary (never touches keys itself).
#[derive(Clone, Debug, Default)]
pub struct SystemSshTransport {
    /// Extra `-o` options appended to both probe and raw invocations.
    pub ssh_options: Vec<String>,
}

impl SystemSshTransport {
    fn base_ssh_command(&self) -> Command {
        let mut cmd = Command::new("ssh");
        cmd.arg("-T")
            .args(["-o", "BatchMode=yes"])
            .args(["-o", "ConnectTimeout=5"])
            .args(["-o", "ServerAliveInterval=15"])
            .args(["-o", "ServerAliveCountMax=3"]);
        for opt in &self.ssh_options {
            cmd.args(["-o", opt]);
        }
        #[cfg(windows)]
        {
            // Hidden console: no flashing window when the daemon probes SSH hosts.
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            let _ =
                std::os::windows::process::CommandExt::creation_flags(&mut cmd, CREATE_NO_WINDOW);
        }
        cmd
    }

    /// Assemble the tier-1 probe invocation for `alias` running `script`.
    fn probe_command(&self, alias: &str, script: &str) -> Command {
        let mut cmd = self.base_ssh_command();
        for arg in probe_remote_argv(alias, script) {
            cmd.arg(arg);
        }
        cmd
    }
}

/// Post-destination argv of the probe round-trip: exactly ONE argument after
/// `--` — the whole remote command carrying its own POSIX quoting. ssh joins
/// all post-`--` argv into a single remote command string for the remote
/// login shell, so `["sh", "-lc", script]` would re-tokenize into
/// `sh -lc <first-word-only>` and the probe would lose everything after the
/// script's first line (F6-01).
fn probe_remote_argv(alias: &str, script: &str) -> Vec<String> {
    vec![
        alias.to_string(),
        "--".to_string(),
        format!("sh -lc {}", sh_single_quote(script)),
    ]
}

impl SshTransport for SystemSshTransport {
    fn probe_connect(&self, alias: &str) -> io::Result<SshProbeOutcome> {
        let script = build_probe_script();
        let mut child = self
            .probe_command(alias, &script)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| {
                io::Error::new(e.kind(), format!("failed to spawn ssh for `{alias}`: {e}"))
            })?;
        let mut stdin = child.stdin.take().expect("ssh stdin piped");
        let stdout = child.stdout.take().expect("ssh stdout piped");

        // Kick the handshake immediately; a mux-bearing remote answers with its
        // own Hello while a bare host ignores stdin and prints the marker line.
        if let Err(e) = write_tunnel_frame(&mut stdin, &tunnel_hello_frame()) {
            let _ = child.kill();
            let _ = child.wait();
            return Err(io::Error::new(
                e.kind(),
                format!("ssh probe write failed for `{alias}`: {e}"),
            ));
        }

        let mut peek = BufReader::new(stdout);
        match scan_pre_protocol_lines(&mut peek) {
            Ok(ProbeScan::Mux) => Ok(SshProbeOutcome::Mux {
                reader: Box::new(SshChildReader::new(peek, child)),
                writer: Box::new(stdin),
            }),
            Ok(ProbeScan::NoMux(hostname)) => {
                // The remote exits on its own; reap to avoid a zombie.
                let mut stdin = stdin;
                let _ = stdin.flush();
                drop(stdin);
                let _ = child.wait();
                Ok(SshProbeOutcome::NoMux { hostname })
            }
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                Err(e)
            }
        }
    }

    fn build_raw_command(
        &self,
        alias: &str,
        cwd: Option<&str>,
        argv: Option<&[String]>,
    ) -> CommandBuilder {
        let mut cmd = CommandBuilder::new("ssh");
        cmd.arg("-tt");
        for opt in &self.ssh_options {
            cmd.arg("-o");
            cmd.arg(opt);
        }
        // Default keep-alive AFTER user options: OpenSSH keeps the first
        // obtained value, so explicit user `-o` passthrough wins over these
        // defaults while a bare `ssh -tt` still gets dead-connection
        // detection (F6-07).
        for opt in RAW_KEEPALIVE_OPTIONS {
            cmd.arg("-o");
            cmd.arg(opt);
        }
        cmd.arg(alias);
        // The remote command must travel as ONE argv element carrying its own
        // quoting (F6-02): ssh joins the post-alias argv into a single remote
        // string which the remote login shell re-tokenizes, so separate
        // `sh`/`-c`/`script` words would make `sh -c` consume only the first
        // word of the script.
        if let Some(remote) = build_raw_remote_command(cwd, argv) {
            cmd.arg(format!("sh -c {}", sh_single_quote(&remote)));
        }
        cmd
    }
}

fn tunnel_hello_frame() -> TunnelFrame {
    TunnelFrame::Hello {
        protocol_version: crate::protocol::PROTOCOL_VERSION,
        hostname: crate::protocol::local_hostname(),
        os: crate::protocol::host_os().to_string(),
    }
}

/// Upper bound for one pre-protocol banner/noise line (login MOTDs are
/// small; a longer run without a newline is protocol garbage, not a banner).
const MAX_BANNER_LINE_BYTES: usize = 64 * 1024;

/// Read one raw `\n`-terminated line of pre-protocol probe output. Bytes are
/// returned verbatim — the caller lossily decodes only for marker matching —
/// so non-UTF-8 locale banners fail softly as noise instead of hard-failing
/// the probe with `InvalidData` (F6-08).
fn read_banner_line<R: BufRead>(r: &mut R) -> io::Result<Vec<u8>> {
    let mut buf = Vec::new();
    let n = r
        .take(MAX_BANNER_LINE_BYTES as u64 + 1)
        .read_until(b'\n', &mut buf)?;
    if n == 0 {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "ssh probe closed stdout without answering",
        ));
    }
    if buf.len() > MAX_BANNER_LINE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "pre-protocol banner line exceeds MAX_BANNER_LINE_BYTES",
        ));
    }
    Ok(buf)
}

/// Classification of one pre-protocol line.
enum BannerLine {
    /// [`MUX_MAGIC_LINE`]: frame mode starts on the next byte.
    MuxMagic,
    /// [`NO_MUX_MARKER`]: tier-2 fallback with the remote hostname.
    NoMux(String),
    /// Anything else (login banners, MOTDs, BEL, non-UTF-8 noise).
    Noise,
}

fn classify_banner_line(raw: &[u8]) -> BannerLine {
    // Banner bytes need not be UTF-8; decode lossily purely for matching.
    let line = String::from_utf8_lossy(raw);
    let trimmed = line.trim();
    if trimmed.starts_with(MUX_MAGIC_LINE) {
        return BannerLine::MuxMagic;
    }
    match parse_no_mux_line(trimmed) {
        Some(hostname) => BannerLine::NoMux(hostname),
        None => BannerLine::Noise,
    }
}

/// The scan decision for one probe stdout stream.
#[derive(Debug)]
enum ProbeScan {
    /// Remote streams tunnel frames from this point on.
    Mux,
    /// Remote answered `__MICA_NO_MUX__ <hostname>`.
    NoMux(String),
}

/// Consume pre-protocol output line-by-line until the magic line (frame mode)
/// or the no-mux marker appears. Login-banner noise of arbitrary shape —
/// including 0x01-0x08 bytes that overlap the [`TunnelFrame`] tag space and
/// non-UTF-8 encodings — is skipped instead of derailing the probe (F6-08).
fn scan_pre_protocol_lines<R: BufRead>(r: &mut R) -> io::Result<ProbeScan> {
    loop {
        let line = read_banner_line(r)?;
        match classify_banner_line(&line) {
            BannerLine::MuxMagic => return Ok(ProbeScan::Mux),
            BannerLine::NoMux(hostname) => return Ok(ProbeScan::NoMux(hostname)),
            BannerLine::Noise => continue,
        }
    }
}

/// `__MICA_NO_MUX__ <hostname>` → hostname (empty hostname allowed).
pub(crate) fn parse_no_mux_line(line: &str) -> Option<String> {
    let line = line.trim();
    let rest = line.strip_prefix(NO_MUX_MARKER)?;
    Some(rest.trim().trim_matches('"').to_string())
}

/// Reader over the probe child's stdout that reaps the child once the stream
/// ends. The pre-protocol scan stopped on a line boundary at the magic line,
/// so any frame bytes already buffered in `inner` flow through untouched.
struct SshChildReader {
    inner: BufReader<std::process::ChildStdout>,
    child: Option<Child>,
}

impl SshChildReader {
    fn new(inner: BufReader<std::process::ChildStdout>, child: Child) -> Self {
        Self {
            inner,
            child: Some(child),
        }
    }
}

impl Read for SshChildReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let n = self.inner.read(buf);
        if matches!(n, Ok(0) | Err(_)) {
            // Stream over: reap ssh so it never lingers as a zombie.
            if let Some(mut child) = self.child.take() {
                let _ = child.wait();
            }
        }
        n
    }
}

impl Drop for SshChildReader {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// Remote-side probe script: find `mica-mux`, announce [`MUX_MAGIC_LINE`],
/// and `exec` its stdio proxy — or answer `__MICA_NO_MUX__ <hostname>` and
/// exit 0. The magic line lets the client tell protocol frames apart from
/// login-banner noise without relying on frame-tag bytes (F6-08).
pub(crate) fn build_probe_script() -> String {
    // `MICA_REMOTE_MUX_BIN` is a LOCAL override for where the remote keeps the
    // binary (e.g. a synced dev build); embed it safely single-quoted.
    let override_bin = std::env::var("MICA_REMOTE_MUX_BIN")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty());
    build_probe_script_for(override_bin.as_deref())
}

/// Script body for a given `MICA_REMOTE_MUX_BIN` override (`None` = PATH probe).
pub(crate) fn build_probe_script_for(override_bin: Option<&str>) -> String {
    match override_bin {
        Some(bin) => format!(
            "BIN={b}\n\
             if [ -x \"$BIN\" ]; then echo \"{magic}\"; exec \"$BIN\" proxy --stdio; fi\n\
             echo \"{m} $(hostname -f 2>/dev/null || hostname)\"\n",
            b = sh_single_quote(bin),
            magic = MUX_MAGIC_LINE,
            m = NO_MUX_MARKER,
        ),
        None => format!(
            "BIN=$(command -v mica-mux 2>/dev/null)\n\
             [ -z \"$BIN\" ] && [ -x \"$HOME/.local/bin/mica-mux\" ] && BIN=\"$HOME/.local/bin/mica-mux\"\n\
             if [ -n \"$BIN\" ]; then echo \"{magic}\"; exec \"$BIN\" proxy --stdio; fi\n\
             echo \"{m} $(hostname -f 2>/dev/null || hostname)\"\n",
            magic = MUX_MAGIC_LINE,
            m = NO_MUX_MARKER,
        ),
    }
}

/// POSIX single-quote escaping: wrap in `'…'` with `'\''` for embedded quotes.
pub(crate) fn sh_single_quote(s: &str) -> String {
    if s.is_empty() {
        return "''".to_string();
    }
    if !s.contains('\'') {
        return format!("'{s}'");
    }
    let mut out = String::with_capacity(s.len() + 2);
    out.push('\'');
    for ch in s.chars() {
        if ch == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(ch);
        }
    }
    out.push('\'');
    out
}

/// `cd '<cwd>' && exec <argv…>` as one safely quoted POSIX command.
pub(crate) fn build_raw_remote_command(
    cwd: Option<&str>,
    argv: Option<&[String]>,
) -> Option<String> {
    let mut parts: Vec<String> = Vec::new();
    if let Some(cwd) = cwd.filter(|c| !c.trim().is_empty()) {
        parts.push(format!("cd {}", sh_single_quote(cwd)));
    }
    if let Some([prog, rest @ ..]) = argv {
        let mut exec = String::from("exec ");
        exec.push_str(&sh_single_quote(prog));
        for arg in rest {
            exec.push(' ');
            exec.push_str(&sh_single_quote(arg));
        }
        parts.push(exec);
    } else if !parts.is_empty() {
        // cwd-only raw SSH: start the user's login shell after `cd`, otherwise `sh -c "cd ..."` exits immediately.
        parts.push("exec \"${SHELL:-/bin/sh}\" -l".to_string());
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join(" && "))
    }
}

/// Default tunnel keep-alive cadence used by the heartbeat thread.
pub(crate) fn heartbeat_period(cfg: &SshConfig) -> Duration {
    Duration::from_millis(cfg.ping_interval_ms.max(100))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn argv_of(cmd: &CommandBuilder) -> Vec<String> {
        cmd.get_argv()
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect()
    }

    /// Decode what [`sh_single_quote`] produced (independent of the encoder,
    /// so the round trip is a real check).
    fn decode_single_quoted(s: &str) -> Option<String> {
        let mut out = String::new();
        let mut chars = s.chars().peekable();
        chars.next_if_eq(&'\'')?;
        loop {
            match chars.next() {
                None => return None, // unterminated
                Some('\'') => {
                    if chars.peek() == Some(&'\\') {
                        // `'\''` escape for an embedded single quote.
                        chars.next();
                        chars.next_if_eq(&'\'')?;
                        chars.next_if_eq(&'\'')?;
                        out.push('\'');
                    } else {
                        // Closing quote: must be the end of the word.
                        return if chars.next().is_none() {
                            Some(out)
                        } else {
                            None
                        };
                    }
                }
                Some(c) => out.push(c),
            }
        }
    }

    #[test]
    fn probe_script_finds_mux_then_falls_back_to_marker() {
        let script = build_probe_script_for(None);
        assert!(script.contains("command -v mica-mux"), "{script}");
        assert!(script.contains("$HOME/.local/bin/mica-mux"));
        assert!(script.contains("exec \"$BIN\" proxy --stdio"));
        assert!(script.contains("__MICA_NO_MUX__ $(hostname -f 2>/dev/null || hostname)"));
        // Magic line precedes the exec: the client gates frame parsing on it
        // so banner noise can never be read as frame data (F6-08).
        let magic = format!("echo \"{MUX_MAGIC_LINE}\"");
        let magic_pos = script.find(&magic).expect("magic line in script");
        let exec_pos = script.find("exec \"$BIN\"").expect("exec in script");
        assert!(magic_pos < exec_pos);
    }

    #[test]
    fn probe_script_override_branch_also_announces_magic_before_exec() {
        let script = build_probe_script_for(Some("/opt/mica/bin/mica-mux"));
        assert_eq!(
            script,
            "BIN='/opt/mica/bin/mica-mux'\n\
             if [ -x \"$BIN\" ]; then echo \"__MICA_MUX_V1__\"; exec \"$BIN\" proxy --stdio; fi\n\
             echo \"__MICA_NO_MUX__ $(hostname -f 2>/dev/null || hostname)\"\n"
        );
    }

    #[test]
    fn probe_remote_argv_carries_script_as_one_quoted_argument() {
        let script = build_probe_script_for(None);
        assert!(script.contains('\n'), "probe script is multi-line");
        let argv = probe_remote_argv("gpu-01", &script);
        assert_eq!(argv.len(), 3, "exactly one argument after `--`: {argv:?}");
        assert_eq!(argv[0], "gpu-01");
        assert_eq!(argv[1], "--");
        let tail = &argv[2];
        assert!(tail.starts_with("sh -lc '"), "{tail}");
        assert!(tail.ends_with('\''), "{tail}");
        // Unescaping the single-quoted payload must recover the ENTIRE
        // multi-line script — that is exactly what the remote `sh -lc` will
        // receive as its one `-c` operand once ssh joins the argv.
        let quoted = tail.strip_prefix("sh -lc ").expect("sh -lc prefix");
        assert_eq!(
            decode_single_quoted(quoted).as_deref(),
            Some(script.as_str())
        );
    }

    #[test]
    fn parse_no_mux_line_extracts_hostname() {
        assert_eq!(
            parse_no_mux_line("__MICA_NO_MUX__ bastion.prod.internal\r\n").as_deref(),
            Some("bastion.prod.internal")
        );
        assert_eq!(parse_no_mux_line("__MICA_NO_MUX__ \n").as_deref(), Some(""));
        assert_eq!(parse_no_mux_line("some other output\n"), None);
        assert_eq!(parse_no_mux_line(""), None);
    }

    #[test]
    fn classify_banner_line_matches_magic_marker_and_noise() {
        assert!(matches!(
            classify_banner_line(b"__MICA_MUX_V1__\n"),
            BannerLine::MuxMagic
        ));
        assert!(matches!(
            classify_banner_line(b"__MICA_MUX_V1__\r\n"),
            BannerLine::MuxMagic
        ));
        assert!(matches!(
            classify_banner_line(b"__MICA_NO_MUX__ bastion\n"),
            BannerLine::NoMux(_)
        ));
        // BEL / raw control bytes (including the TunnelFrame tag space
        // 0x01-0x08) and invalid UTF-8 are noise, never frame tags.
        assert!(matches!(
            classify_banner_line(b"\x07welcome to the host\r\n"),
            BannerLine::Noise
        ));
        assert!(matches!(
            classify_banner_line(b"\x01\x02\x03 motd\n"),
            BannerLine::Noise
        ));
        assert!(matches!(
            classify_banner_line(&[0xff, 0xfe, b'a', b'\n'][..]),
            BannerLine::Noise
        ));
        assert!(matches!(classify_banner_line(b"\n"), BannerLine::Noise));
        // The marker leading a line parses even with trailing garbage bytes;
        // garbage BEFORE the marker makes the line noise (scanned past).
        assert!(matches!(
            classify_banner_line(&b"__MICA_NO_MUX__ ho\xffst\n"[..]),
            BannerLine::NoMux(_)
        ));
        assert!(matches!(
            classify_banner_line(&b"\xff\xfe __MICA_NO_MUX__ host\n"[..]),
            BannerLine::Noise
        ));
    }

    #[test]
    fn banner_scan_skips_noise_and_enters_frame_mode_at_magic() {
        let mut buf: Vec<u8> = Vec::new();
        buf.extend_from_slice(b"\x07Welcome\x00\xff banner\r\n"); // BEL + NUL + invalid UTF-8
        buf.extend_from_slice("café 数学\x01\x02\r\n".as_bytes());
        buf.extend_from_slice(format!("{MUX_MAGIC_LINE}\n").as_bytes());
        let total = buf.len();
        let mut r = Cursor::new(buf);
        assert!(matches!(
            scan_pre_protocol_lines(&mut r),
            Ok(ProbeScan::Mux)
        ));
        // Frames start exactly at the byte after the magic line's newline.
        assert_eq!(r.position() as usize, total);
    }

    #[test]
    fn banner_scan_finds_no_mux_marker_after_noise() {
        let mut buf = b"\x01\x02\x03 garbage \x07\r\n".to_vec();
        buf.extend_from_slice(b"__MICA_NO_MUX__ bastion.prod.internal\r\n");
        let mut r = Cursor::new(buf);
        assert!(matches!(
            scan_pre_protocol_lines(&mut r),
            Ok(ProbeScan::NoMux(hostname)) if hostname == "bastion.prod.internal"
        ));
    }

    #[test]
    fn banner_scan_tolerates_line_without_trailing_newline_then_eof() {
        // Marker without a trailing newline is still recognized…
        let mut r = Cursor::new(b"noise\x07\r\n__MICA_NO_MUX__ host".to_vec());
        assert!(matches!(
            scan_pre_protocol_lines(&mut r),
            Ok(ProbeScan::NoMux(hostname)) if hostname == "host"
        ));
        // …and EOF without any marker is a bounded error.
        let mut r = Cursor::new(b"banner with no marker".to_vec());
        assert_eq!(
            scan_pre_protocol_lines(&mut r).unwrap_err().kind(),
            io::ErrorKind::UnexpectedEof
        );
    }

    #[test]
    fn banner_scan_rejects_oversized_line() {
        let mut buf = vec![b'x'; MAX_BANNER_LINE_BYTES + 8];
        buf.push(b'\n');
        let mut r = Cursor::new(buf);
        assert_eq!(
            scan_pre_protocol_lines(&mut r).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
    }

    #[test]
    fn sh_single_quote_escapes_embedded_quotes() {
        assert_eq!(sh_single_quote("plain"), "'plain'");
        assert_eq!(sh_single_quote("it's"), "'it'\\''s'");
        assert_eq!(sh_single_quote(""), "''");
        assert_eq!(sh_single_quote("$HOME"), "'$HOME'");
        // The independent decoder round-trips the encoder.
        assert_eq!(
            decode_single_quoted(&sh_single_quote("it's a \"test\"\nmulti\nline")).as_deref(),
            Some("it's a \"test\"\nmulti\nline")
        );
    }

    #[test]
    fn raw_remote_command_combines_cwd_and_argv_safely() {
        assert_eq!(
            build_raw_remote_command(Some("/srv/app"), Some(&["bash".into(), "-i".into()]))
                .as_deref(),
            Some("cd '/srv/app' && exec 'bash' '-i'")
        );
        assert_eq!(
            build_raw_remote_command(None, Some(&["top".into()])).as_deref(),
            Some("exec 'top'")
        );
        assert_eq!(
            build_raw_remote_command(Some("/tmp"), None).as_deref(),
            Some("cd '/tmp' && exec \"${SHELL:-/bin/sh}\" -l")
        );
        assert_eq!(build_raw_remote_command(None, None), None);
        // Hostile argv entries stay inert inside single quotes.
        assert_eq!(
            build_raw_remote_command(None, Some(&["sh -c 'evil'".into()])).as_deref(),
            Some("exec 'sh -c '\\''evil'\\'''")
        );
    }

    #[test]
    fn system_transport_raw_command_shape() {
        let t = SystemSshTransport::default();
        let cmd = t.build_raw_command("gpu-01", Some("/data"), Some(&["htop".into()]));
        let argv = argv_of(&cmd);
        assert_eq!(argv[0], "ssh");
        assert_eq!(argv[1], "-tt");
        // Destination alias, then exactly ONE remote-command element (F6-02).
        let tail_idx = argv.len() - 1;
        assert_eq!(argv[tail_idx - 1], "gpu-01");
        // The remote command is ONE argv element carrying its own quoting:
        // ssh joins post-alias argv into a single remote string, so separate
        // `sh`/`-c`/`script` words would be re-tokenized remotely.
        let tail = &argv[tail_idx];
        assert_eq!(
            tail, "sh -c 'cd '\\''/data'\\'' && exec '\\''htop'\\'''",
            "{tail}"
        );
        assert_eq!(
            decode_single_quoted(tail.strip_prefix("sh -c ").expect("prefix")).as_deref(),
            Some("cd '/data' && exec 'htop'")
        );
        assert!(!argv.iter().any(|a| a == "sh" || a == "-c"), "{argv:?}");
        // Default keep-alive options are present (F6-07).
        for opt in RAW_KEEPALIVE_OPTIONS {
            assert!(argv.contains(&opt.to_string()), "missing {opt}: {argv:?}");
        }

        // No cwd/argv: bare `ssh -tt <alias>` with only the default options.
        let plain = t.build_raw_command("bastion", None, None);
        assert_eq!(
            argv_of(&plain),
            [
                "ssh",
                "-tt",
                "-o",
                "ServerAliveInterval=15",
                "-o",
                "ServerAliveCountMax=4",
                "-o",
                "ConnectTimeout=10",
                "bastion",
            ]
            .iter()
            .map(|s| s.to_string())
            .collect::<Vec<_>>()
        );
    }

    #[test]
    fn raw_command_user_options_precede_defaults_and_can_override() {
        let t = SystemSshTransport {
            ssh_options: vec!["ServerAliveInterval=5".to_string()],
        };
        let argv = argv_of(&t.build_raw_command("gpu-01", None, None));
        // User passthrough comes first…
        assert_eq!(argv[2], "-o");
        assert_eq!(argv[3], "ServerAliveInterval=5");
        // …and precedes the default value, so OpenSSH's first-obtained-value
        // rule keeps the user's value (ssh_options may override the defaults).
        let user_pos = argv
            .iter()
            .position(|a| a == "ServerAliveInterval=5")
            .expect("user option present");
        let default_pos = argv
            .iter()
            .position(|a| a == "ServerAliveInterval=15")
            .expect("default option present");
        assert!(user_pos < default_pos);
        for opt in ["ServerAliveCountMax=4", "ConnectTimeout=10"] {
            assert!(argv.contains(&opt.to_string()), "missing {opt}: {argv:?}");
        }
        assert_eq!(argv.last().map(String::as_str), Some("gpu-01"));
    }
}
