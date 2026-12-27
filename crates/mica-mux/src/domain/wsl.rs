//! WSL domain helpers (#198 Part 1): distro discovery, host path mapping, and
//! `wsl.exe` command construction for tunneled-PTY panes.
//!
//! Everything here is best-effort and non-fatal: a missing / slow / broken
//! `wsl.exe` must degrade to "no WSL domains", never panic or block callers.

use std::collections::BTreeMap;

use portable_pty::CommandBuilder;

/// Upper bound for any single `wsl.exe` invocation (discovery or probe).
const WSL_INVOCATION_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3);

/// `CREATE_NO_WINDOW`: keep helper `wsl.exe` launches invisible on Windows.
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Parse `wsl.exe -l -q` output into distro names.
///
/// Windows emits UTF-16LE (usually with a `0xFF 0xFE` BOM, occasionally
/// without); plain UTF-8 is accepted as fallback so tests and future WSL
/// builds work unchanged. Lines are trimmed of NUL/`\r`/`\n`/whitespace,
/// empties dropped, and duplicates removed preserving first-seen order.
pub fn parse_wsl_list_output(raw: &[u8]) -> Vec<String> {
    let text = decode_wsl_output(raw);
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for line in text.split(['\n', '\r']) {
        let line = line.trim_matches('\0').trim();
        if line.is_empty() {
            continue;
        }
        // Newer WSL builds print a header / "no distributions" banner even
        // next to `-q`; those lines are never distro names.
        if line.starts_with("Windows Subsystem for Linux") {
            continue;
        }
        if seen.insert(line.to_string()) {
            out.push(line.to_string());
        }
    }
    out
}

/// Decode `wsl.exe` stdout: UTF-16LE when a BOM is present or the byte
/// pattern is UTF-16-ish (even length, majority ASCII code units), else
/// lossy UTF-8.
fn decode_wsl_output(raw: &[u8]) -> String {
    if let Some(rest) = raw.strip_prefix(&[0xFF, 0xFE][..]) {
        return decode_utf16le(rest);
    }
    if raw.len() >= 2 && raw.len().is_multiple_of(2) {
        let units: Vec<u16> = raw
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u16::from_le_bytes(*c))
            .collect();
        let ascii_units = units.iter().filter(|&&u| u < 0x100).count();
        // Distro names are ASCII-dominated: in UTF-16LE the high byte of most
        // code units is zero, which pure UTF-8 text almost never shows.
        if ascii_units * 2 > units.len() {
            return String::from_utf16_lossy(&units);
        }
    }
    String::from_utf8_lossy(raw).into_owned()
}

fn decode_utf16le(bytes: &[u8]) -> String {
    let units: Vec<u16> = bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|c| u16::from_le_bytes(*c))
        .collect();
    String::from_utf16_lossy(&units)
}

/// Discover installed WSL distros via `wsl.exe -l -q`.
///
/// Returns an empty list on any failure (no WSL, CI runners, non-Windows).
/// Docker Desktop's infrastructure distros are hidden: they are not
/// interactive environments and probing them would boot the Docker VM.
#[cfg(windows)]
pub fn discover_wsl_distros() -> Vec<String> {
    let raw = match run_wsl_bounded(&["-l", "-q"]) {
        Some((status, stdout)) if status.success() => stdout,
        _ => return Vec::new(),
    };
    parse_wsl_list_output(&raw)
        .into_iter()
        .filter(|d| !d.starts_with("docker-desktop"))
        .collect()
}

#[cfg(not(windows))]
pub fn discover_wsl_distros() -> Vec<String> {
    Vec::new()
}

/// Discover distros and probe each one for a remote `mica-mux`, running the
/// per-distro probes concurrently on scope threads.
///
/// Wall-clock cost stays bounded: one `wsl -l -q` round-trip plus one probe
/// round-trip (≤ 2 × [`WSL_INVOCATION_TIMEOUT`] worst case), independent of
/// distro count. Probing serially used to stall daemon startup for up to
/// 3(N+1)s before the accept threads even ran (F6-03). Empty on any failure
/// or on non-Windows hosts (where [`discover_wsl_distros`] is empty anyway).
pub fn discover_wsl_distros_probed() -> Vec<(String, bool)> {
    probe_distros_parallel(discover_wsl_distros(), probe_wsl_remote_mux)
}

/// Probe every distro concurrently (one scope thread each), preserving input
/// order in the result. A panicked probe drops its entry — probing is
/// best-effort by contract.
fn probe_distros_parallel(
    distros: Vec<String>,
    probe: impl Fn(&str) -> bool + Send + Sync,
) -> Vec<(String, bool)> {
    // Share the probe across scope threads through a reference (`&P` is
    // `Send` because `P: Sync`); each spawned closure then captures a copy.
    let probe = &probe;
    std::thread::scope(|scope| {
        let handles: Vec<_> = distros
            .into_iter()
            .map(|distro| {
                scope.spawn(move || {
                    let has_remote_mux = probe(&distro);
                    (distro, has_remote_mux)
                })
            })
            .collect();
        handles
            .into_iter()
            .filter_map(|handle| handle.join().ok())
            .collect()
    })
}

/// Run `wsl.exe <args>` with a hidden window and a bounded wait.
/// Returns `(exit_status, stdout)` on completion within the timeout.
#[cfg(windows)]
fn run_wsl_bounded(args: &[&str]) -> Option<(std::process::ExitStatus, Vec<u8>)> {
    use std::io::Read;
    use std::process::{Command, Stdio};
    use std::time::Instant;

    let mut cmd = Command::new("wsl.exe");
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    // Hidden console: no flashing window when the daemon probes WSL.
    let _ = std::os::windows::process::CommandExt::creation_flags(&mut cmd, CREATE_NO_WINDOW);
    let mut child = cmd.spawn().ok()?;
    // Drain stdout concurrently so >4 KiB output cannot deadlock the OS pipe buffer.
    let stdout_handle = child.stdout.take().map(|mut out| {
        std::thread::spawn(move || {
            let mut raw = Vec::new();
            let _ = out.read_to_end(&mut raw);
            raw
        })
    });
    let deadline = Instant::now() + WSL_INVOCATION_TIMEOUT;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let raw = stdout_handle
                    .and_then(|h| h.join().ok())
                    .unwrap_or_default();
                return Some((status, raw));
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    if let Some(h) = stdout_handle {
                        let _ = h.join();
                    }
                    return None;
                }
                std::thread::sleep(std::time::Duration::from_millis(25));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                if let Some(h) = stdout_handle {
                    let _ = h.join();
                }
                return None;
            }
        }
    }
}

/// Map an absolute POSIX cwd reported by OSC 7 inside `<distro>` to the
/// Windows-accessible `\\wsl.localhost\<distro>\...` UNC path.
/// Relative or empty paths map to `None`.
pub fn wsl_posix_to_host_mapped_cwd(distro: &str, posix_cwd: &str) -> Option<String> {
    if !posix_cwd.starts_with('/') {
        return None;
    }
    let rest = &posix_cwd[1..];
    Some(format!(
        r"\\wsl.localhost\{}\{}",
        distro,
        rest.replace('/', "\\")
    ))
}

/// Check whether a compatible Linux `mica-mux` exists inside `<distro>`.
///
/// Honors the `MICA_REMOTE_MUX_BIN` env override (path inside the distro);
/// otherwise probes `command -v mica-mux || [ -x "$HOME/.local/bin/mica-mux" ]`.
/// Non-fatal: `false` on any error, timeout, or non-Windows host.
pub fn probe_wsl_remote_mux(distro: &str) -> bool {
    #[cfg(windows)]
    {
        if let Ok(bin) = std::env::var("MICA_REMOTE_MUX_BIN")
            && !bin.trim().is_empty()
        {
            return matches!(
                run_wsl_bounded(&["-d", distro, "--", "test", "-x", bin.trim()]),
                Some((status, _)) if status.success()
            );
        }
        let script = r#"command -v mica-mux >/dev/null 2>&1 || [ -x "$HOME/.local/bin/mica-mux" ]"#;
        matches!(
            run_wsl_bounded(&["-d", distro, "--", "sh", "-lc", script]),
            Some((status, _)) if status.success()
        )
    }
    #[cfg(not(windows))]
    {
        let _ = distro;
        false
    }
}

/// Build the `wsl.exe -d <distro>` command line for a tunneled-PTY pane.
///
/// Env injection goes through `env K=V ...` so values cross the Win32 →
/// Linux boundary without shell interpolation; `argv` entries are passed as
/// separate arguments (never concatenated into a shell string).
pub fn build_wsl_command(
    distro: &str,
    argv: Option<&[String]>,
    cwd: Option<&str>,
    env: &BTreeMap<String, String>,
    pane_id: u64,
) -> CommandBuilder {
    let mut cmd = CommandBuilder::new("wsl.exe");
    cmd.args(["-d", distro]);
    if let Some(c) = cwd.filter(|c| c.starts_with('/')) {
        cmd.args(["--cd", c]);
    }
    cmd.arg("--");
    cmd.arg("env");
    cmd.arg(format!("MICA_PANE_ID={pane_id}"));
    for (k, v) in env {
        // RPC already rejects caller-supplied MICA_PANE_ID; skip defensively.
        if !k.eq_ignore_ascii_case("MICA_PANE_ID") {
            cmd.arg(format!("{k}={v}"));
        }
    }
    match argv {
        Some([prog, rest @ ..]) => {
            cmd.arg(prog);
            cmd.args(rest);
        }
        _ => {
            cmd.args(["sh", "-lc", r#"exec "${SHELL:-/bin/sh}" -l"#]);
        }
    }
    cmd
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Condvar, Mutex};
    use std::time::{Duration, Instant};

    fn utf16le_bytes(s: &str, bom: bool) -> Vec<u8> {
        let mut out = Vec::new();
        if bom {
            out.extend_from_slice(&[0xFF, 0xFE]);
        }
        for u in s.encode_utf16() {
            out.extend_from_slice(&u.to_le_bytes());
        }
        out
    }

    #[test]
    fn parse_wsl_list_output_handles_utf16le_with_bom() {
        let raw = utf16le_bytes("Ubuntu-24.04\r\ndebian\r\n", true);
        assert_eq!(
            parse_wsl_list_output(&raw),
            vec!["Ubuntu-24.04".to_string(), "debian".to_string()]
        );
    }

    #[test]
    fn parse_wsl_list_output_handles_utf16le_without_bom() {
        // Real-world shape: trailing NUL padding, CRLF, blank tail.
        let raw = utf16le_bytes("Ubuntu\r\n", false);
        assert_eq!(parse_wsl_list_output(&raw), vec!["Ubuntu".to_string()]);
    }

    #[test]
    fn parse_wsl_list_output_handles_plain_utf8() {
        let raw = b"Ubuntu-24.04\ndebian\n\n";
        assert_eq!(
            parse_wsl_list_output(raw),
            vec!["Ubuntu-24.04".to_string(), "debian".to_string()]
        );
    }

    #[test]
    fn parse_wsl_list_output_trims_nuls_whitespace_and_dedupes() {
        let raw = b"Ubuntu \r\n\0Ubuntu\0\r\n\r\n  \ndebian\n";
        assert_eq!(
            parse_wsl_list_output(raw),
            vec!["Ubuntu".to_string(), "debian".to_string()]
        );
    }

    #[test]
    fn parse_wsl_list_output_filters_banner_lines() {
        let raw = utf16le_bytes(
            "Windows Subsystem for Linux has no installed distributions.\r\n",
            true,
        );
        assert!(parse_wsl_list_output(&raw).is_empty());
    }

    #[test]
    fn wsl_posix_to_host_mapped_cwd_maps_absolute_paths() {
        assert_eq!(
            wsl_posix_to_host_mapped_cwd("Ubuntu-24.04", "/home/alice/repo"),
            Some(r"\\wsl.localhost\Ubuntu-24.04\home\alice\repo".to_string())
        );
        // Root maps to the distro share root (trailing backslash).
        assert_eq!(
            wsl_posix_to_host_mapped_cwd("Ubuntu-24.04", "/"),
            Some(r"\\wsl.localhost\Ubuntu-24.04\".to_string())
        );
    }

    #[test]
    fn wsl_posix_to_host_mapped_cwd_rejects_relative_and_empty() {
        assert_eq!(
            wsl_posix_to_host_mapped_cwd("Ubuntu", "relative/path"),
            None
        );
        assert_eq!(wsl_posix_to_host_mapped_cwd("Ubuntu", ""), None);
        assert_eq!(wsl_posix_to_host_mapped_cwd("Ubuntu", "C:/Users"), None);
    }

    fn argv_of(cmd: &CommandBuilder) -> Vec<String> {
        cmd.get_argv()
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect()
    }

    #[test]
    fn build_wsl_command_with_argv_cwd_and_env() {
        let env: BTreeMap<String, String> = BTreeMap::from([
            ("FOO".to_string(), "bar baz".to_string()),
            ("MICA_PANE_ID".to_string(), "999".to_string()),
        ]);
        let argv = vec!["bash".to_string(), "-i".to_string()];
        let cmd = build_wsl_command("Ubuntu-24.04", Some(&argv), Some("/home/alice"), &env, 7);
        assert_eq!(
            argv_of(&cmd),
            vec![
                "wsl.exe",
                "-d",
                "Ubuntu-24.04",
                "--cd",
                "/home/alice",
                "--",
                "env",
                "MICA_PANE_ID=7",
                "FOO=bar baz",
                "bash",
                "-i",
            ]
        );
    }

    #[test]
    fn build_wsl_command_without_argv_runs_login_shell() {
        let cmd = build_wsl_command("Ubuntu", None, None, &BTreeMap::new(), 42);
        assert_eq!(
            argv_of(&cmd),
            vec![
                "wsl.exe",
                "-d",
                "Ubuntu",
                "--",
                "env",
                "MICA_PANE_ID=42",
                "sh",
                "-lc",
                r#"exec "${SHELL:-/bin/sh}" -l"#,
            ]
        );
    }

    #[test]
    fn build_wsl_command_ignores_non_posix_cwd() {
        let cmd = build_wsl_command("Ubuntu", None, Some(r"C:\Users\alice"), &BTreeMap::new(), 1);
        let argv = argv_of(&cmd);
        assert!(!argv.contains(&"--cd".to_string()));
    }

    /// F6-03: per-distro probes must run concurrently, not serially. The
    /// probe function only reports `true` when all three probes are in flight
    /// at once (rendezvous on a shared counter); serialized execution hits
    /// the timeout and fails the assertion.
    #[test]
    fn probe_distros_parallel_runs_concurrently_and_preserves_order() {
        let rendezvous = Arc::new((Mutex::new(0usize), Condvar::new()));
        let probe = move |distro: &str| {
            let _ = distro;
            let (count, cv) = &*rendezvous;
            let mut n = count.lock().expect("rendezvous lock");
            *n += 1;
            let deadline = Instant::now() + Duration::from_secs(5);
            while *n < 3 && Instant::now() < deadline {
                let (next, _) = cv.wait_timeout(n, Duration::from_millis(50)).expect("wait");
                n = next;
            }
            let all_in_flight = *n >= 3;
            drop(n);
            cv.notify_all();
            all_in_flight
        };
        let out = probe_distros_parallel(vec!["a".into(), "b".into(), "c".into()], probe);
        assert_eq!(
            out,
            vec![
                ("a".to_string(), true),
                ("b".to_string(), true),
                ("c".to_string(), true),
            ]
        );
    }
}
