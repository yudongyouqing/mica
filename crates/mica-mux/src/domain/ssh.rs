//! Adaptive dual-tier SSH domain transport (#198 P1-3A).
//!
//! Tier 1 (`ssh_mux`): a single `ssh` round-trip probes the remote and — when
//! a `mica-mux` binary exists there — `exec`s `mica-mux proxy --stdio`, so the
//! very same SSH child becomes the binary [`TunnelFrame`] transport (zero
//! second handshake, zero private-key handling by Mica).
//! Tier 2 (`ssh_raw`): the remote answers `__MICA_NO_MUX__ <hostname>` and
//! panes fall back to a plain `ssh -tt` PTY with honest (all-false) capabilities.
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
}

impl SshTransport for SystemSshTransport {
    fn probe_connect(&self, alias: &str) -> io::Result<SshProbeOutcome> {
        let script = build_probe_script();
        let mut cmd = self.base_ssh_command();
        cmd.arg(alias)
            .arg("--")
            .args(["sh", "-lc", &script])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let mut child = cmd.spawn().map_err(|e| {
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
        loop {
            let first = match read_one_byte(&mut peek) {
                Ok(b) => b,
                Err(e) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(e);
                }
            };
            if first == b'_' {
                // `first` already consumed the leading `_`, so restore it before parsing.
                let mut line = String::from("_");
                if let Err(e) = peek.read_line(&mut line) {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(e);
                }
                if let Some(hostname) = parse_no_mux_line(&line) {
                    // The remote exits on its own; reap to avoid a zombie.
                    let mut stdin = stdin;
                    let _ = stdin.flush();
                    drop(stdin);
                    let _ = child.wait();
                    return Ok(SshProbeOutcome::NoMux { hostname });
                }
                // Unrelated login-banner noise starting with `_`: keep scanning.
                continue;
            }
            if (0x01..=0x08).contains(&first) {
                // A real TunnelFrame tag: hand over the byte plus the child (for reaping).
                return Ok(SshProbeOutcome::Mux {
                    reader: Box::new(SshChildReader::new(peek, first, child)),
                    writer: Box::new(stdin),
                });
            }
            // Any other leading byte is shell noise: skip the line and retry.
            let mut skip = String::new();
            if let Err(e) = peek.read_line(&mut skip) {
                let _ = child.kill();
                let _ = child.wait();
                return Err(e);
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
        cmd.arg(alias);
        if let Some(remote) = build_raw_remote_command(cwd, argv) {
            cmd.arg("sh");
            cmd.arg("-c");
            cmd.arg(remote);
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

fn read_one_byte<R: Read>(r: &mut R) -> io::Result<u8> {
    let mut buf = [0u8; 1];
    match r.read(&mut buf)? {
        0 => Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "ssh probe closed stdout without answering",
        )),
        _ => Ok(buf[0]),
    }
}

/// `__MICA_NO_MUX__ <hostname>` → hostname (empty hostname allowed).
pub(crate) fn parse_no_mux_line(line: &str) -> Option<String> {
    let line = line.trim();
    let rest = line.strip_prefix(NO_MUX_MARKER)?;
    Some(rest.trim().trim_matches('"').to_string())
}

/// Reader over the probe child's stdout that replays the already-peeked first
/// byte and reaps the child once the stream ends.
struct SshChildReader {
    pending: Option<u8>,
    inner: BufReader<std::process::ChildStdout>,
    child: Option<Child>,
}

impl SshChildReader {
    fn new(inner: BufReader<std::process::ChildStdout>, first: u8, child: Child) -> Self {
        Self {
            pending: Some(first),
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
        if let Some(byte) = self.pending.take() {
            buf[0] = byte;
            return Ok(1);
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

/// Remote-side probe script: find `mica-mux` and `exec` its stdio proxy, or
/// answer `__MICA_NO_MUX__ <hostname>` and exit 0.
pub(crate) fn build_probe_script() -> String {
    // `MICA_REMOTE_MUX_BIN` is a LOCAL override for where the remote keeps the
    // binary (e.g. a synced dev build); embed it safely single-quoted.
    let override_bin = std::env::var("MICA_REMOTE_MUX_BIN")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty());
    match override_bin {
        Some(bin) => format!(
            "BIN={b}\nif [ -x \"$BIN\" ]; then exec \"$BIN\" proxy --stdio; fi\n\
             echo \"{m} $(hostname -f 2>/dev/null || hostname)\"\n",
            b = sh_single_quote(&bin),
            m = NO_MUX_MARKER,
        ),
        None => format!(
            "BIN=$(command -v mica-mux 2>/dev/null)\n\
             [ -z \"$BIN\" ] && [ -x \"$HOME/.local/bin/mica-mux\" ] && BIN=\"$HOME/.local/bin/mica-mux\"\n\
             if [ -n \"$BIN\" ]; then exec \"$BIN\" proxy --stdio; fi\n\
             echo \"{m} $(hostname -f 2>/dev/null || hostname)\"\n",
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

    #[test]
    fn probe_script_finds_mux_then_falls_back_to_marker() {
        let script = build_probe_script();
        assert!(script.contains("command -v mica-mux"), "{script}");
        assert!(script.contains("$HOME/.local/bin/mica-mux"));
        assert!(script.contains("exec \"$BIN\" proxy --stdio"));
        assert!(script.contains("__MICA_NO_MUX__ $(hostname -f 2>/dev/null || hostname)"));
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
    fn sh_single_quote_escapes_embedded_quotes() {
        assert_eq!(sh_single_quote("plain"), "'plain'");
        assert_eq!(sh_single_quote("it's"), "'it'\\''s'");
        assert_eq!(sh_single_quote(""), "''");
        assert_eq!(sh_single_quote("$HOME"), "'$HOME'");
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
        let argv: Vec<String> = cmd
            .get_argv()
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(argv[0], "ssh");
        assert_eq!(argv[1], "-tt");
        assert_eq!(argv[2], "gpu-01");
        assert_eq!(argv[3], "sh");
        assert_eq!(argv[4], "-c");
        assert_eq!(argv[5], "cd '/data' && exec 'htop'");

        let plain = t.build_raw_command("bastion", None, None);
        let argv: Vec<String> = plain
            .get_argv()
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(argv, vec!["ssh", "-tt", "bastion"]);
    }
}
