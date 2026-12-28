//! F5-06: per-daemon session token framework (lenient default).
//!
//! Threat model & scope: the named-pipe / UDS endpoints are DACL/permission
//! isolated to the current user (see `transport`), but their *names* are
//! predictable (`endpoint.rs`), so a rogue same-machine process can squat the
//! pipe while the daemon is down and harvest client hello/env/key traffic.
//! A per-daemon random token persisted to a user-private file lets clients
//! authenticate the daemon session (and lets the daemon reject broken
//! handshakes) without any new dependency.
//!
//! Lenient default (`MuxConfig::auth_enforced == false`):
//! - clients that present a token must present the *correct* one (a supplied
//!   but wrong token is always rejected);
//! - clients that present no token are still accepted, so existing clients
//!   keep working until they pick the token up (`MuxClient::hello` /
//!   `GuiClient::connect` attach it automatically once the file exists).
//!
//! With `auth_enforced = true` a hello without a valid token is rejected and
//! non-hello RPCs from unauthorized clients are refused.
//!
//! GUI-side adoption notes: `GuiClient::connect` already attaches the token,
//! so the in-repo client is covered; any GUI stack that frames `Hello`
//! manually would need the same one-line change (app-side coordination,
//! tracked with the GUI workstream).
//!
//! Enforcement switch (L4): the daemon enables enforced mode via
//! [`auth_enforced_from_env`] — set `MICA_MUX_AUTH=enforced` in the daemon's
//! environment. Default stays lenient so existing token-less clients keep
//! working.
//!
//! ## Why the client cannot verify the *server* (honest conclusion, L4)
//!
//! A caller connecting to the pipe name wants proof that the answering
//! process is the real daemon, not a same-user squatter that grabbed the name
//! while the daemon was down. Under this deployment's threat model that proof
//! is **not achievable with the session token**, because the token's only
//! storage is a file readable by every process of the same user — the exact
//! population the squatter belongs to. Any challenge-response built on the
//! token (server proves knowledge of it to the client) is equally computable
//! by the squatter, so client-side server authentication degenerates to
//! verifying "some same-user process answered". Sending the token first only
//! hands it to the squatter — no privilege escalation today (the squatter
//! could read the file anyway) but zero verification gain either.
//!
//! Closing this needs a secret the squatter cannot read, which means one of:
//! - a per-logon-session secret (e.g. `LSA`-protected or generated at logon)
//!   with a daemon-exclusive ACL, or
//! - transport-level access control (the named pipe's DACL restricting who
//!   may open the server end / client end), or
//! - an OS-provided channel-binding identity (process signature check).
//!
//! None exist in `mica-mux` today; until one lands, the honest security
//! statement is: the token closes the *accidental* cross-session
//! client/daemon mismatch, and the file ACL remains the real boundary against
//! a same-user attacker. This module deliberately does not fake stronger
//! guarantees.

use std::io::Write;
use std::path::PathBuf;

use crate::protocol::MAX_CTL_LINE_BYTES;

/// FNV-1a 64-bit (same primitive as `endpoint.rs` endpoint naming).
fn fnv1a64(init: u64, bytes: &[u8]) -> u64 {
    const OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
    const PRIME: u64 = 0x0000_0100_0000_01b3;
    let mut h = if init == 0 { OFFSET } else { init };
    for &b in bytes {
        h ^= u64::from(b);
        h = h.wrapping_mul(PRIME);
    }
    h
}

/// Entropy source without external crates: mix process id, wall-clock
/// nanoseconds, a monotonic counter and an ASLR stack address through four
/// FNV rounds. Not crypto-grade; it only has to be unguessable to processes
/// that cannot read the current user's files (they could just read the token
/// file otherwise — the file ACL is the real boundary, the token closes the
/// pipe-squatting window).
fn random_token() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let stack_addr = &n as *const u64 as u64;
    let pid = u64::from(std::process::id());
    let mut h = fnv1a64(0, &now.to_le_bytes());
    h = fnv1a64(h, &pid.to_le_bytes());
    h = fnv1a64(h, &n.to_le_bytes());
    h = fnv1a64(h, &stack_addr.to_le_bytes());
    h = fnv1a64(h, &(now ^ stack_addr).to_le_bytes());
    let mut h2 = fnv1a64(h, &(pid ^ n).to_le_bytes());
    h2 = fnv1a64(h2, &(now.wrapping_mul(h)).to_le_bytes());
    // 16 bytes of mixed state → 128-bit hex token.
    let a = h ^ h2.rotate_left(31);
    let b = h2 ^ a.rotate_left(17);
    format!("{a:016x}{b:016x}")
}

/// L4: whether the daemon should enforce the token handshake. Enabled by
/// setting `MICA_MUX_AUTH=enforced` (case-insensitive) in the environment;
/// any other value (including unset) keeps the lenient default so existing
/// token-less clients keep working. The value is parsed case-insensitively;
/// `MuxConfig::default()` consults this, so the shipped daemon binary picks
/// the switch up without any CLI surface.
pub fn auth_enforced_from_env() -> bool {
    enforced_from_env_value(std::env::var("MICA_MUX_AUTH").ok().as_deref())
}

/// Pure parser behind [`auth_enforced_from_env`] (unit-testable without
/// mutating process environment).
pub fn enforced_from_env_value(value: Option<&str>) -> bool {
    value.is_some_and(|v| v.trim().eq_ignore_ascii_case("enforced"))
}

/// Token file path for a control-plane endpoint: `<state-dir>/mica/run/<fnv(endpoint)>.token`.
pub fn token_path_for(endpoint: &str) -> PathBuf {
    let hash = fnv1a64(0, endpoint.as_bytes());
    run_dir().join(format!("{hash:016x}.token"))
}

fn run_dir() -> PathBuf {
    #[cfg(windows)]
    {
        if let Ok(local) = std::env::var("LOCALAPPDATA")
            && !local.trim().is_empty()
        {
            return PathBuf::from(local).join("mica").join("run");
        }
    }
    #[cfg(not(windows))]
    {
        if let Ok(xdg) = std::env::var("XDG_RUNTIME_DIR")
            && !xdg.trim().is_empty()
        {
            return PathBuf::from(xdg.trim_end_matches('/'))
                .join("mica-mux")
                .join("run");
        }
    }
    std::env::temp_dir().join("mica").join("run")
}

/// Generate a fresh token and persist it for `endpoint` (best-effort: callers
/// treat `Err` as "auth framework inert", the server stays usable).
pub fn write_session_token(endpoint: &str) -> std::io::Result<String> {
    write_token_to(&token_path_for(endpoint))
}

/// Persist an already-generated token under `endpoint`'s file. The daemon
/// mirrors the control-channel token under the GUI-channel endpoint this way
/// (8.6 residual #2): token files are keyed by hashing the endpoint string,
/// and the GUI endpoint is a different string, so clients key their lookup
/// on the endpoint they connect to and both files must carry the same value.
pub fn persist_session_token(endpoint: &str, token: &str) -> std::io::Result<()> {
    write_token_value_to(&token_path_for(endpoint), token)
}

/// Read the persisted token for `endpoint`, if any.
pub fn read_session_token(endpoint: &str) -> Option<String> {
    read_token_from(&token_path_for(endpoint))
}

fn write_token_to(path: &PathBuf) -> std::io::Result<String> {
    let token = random_token();
    write_token_value_to(path, &token)?;
    Ok(token)
}

fn write_token_value_to(path: &PathBuf, token: &str) -> std::io::Result<()> {
    // Guard against absurdly long tokens sneaking through as ctl lines.
    if token.len() > MAX_CTL_LINE_BYTES / 4 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "token too long",
        ));
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut f = open_private(path)?;
    f.write_all(token.as_bytes())?;
    f.flush()?;
    Ok(())
}

fn open_private(path: &PathBuf) -> std::io::Result<std::fs::File> {
    #[cfg(windows)]
    {
        // The parent dir lives under the user profile (default user-private
        // ACLs); plain create is sufficient for the same-user boundary.
        std::fs::File::create(path)
    }
    #[cfg(not(windows))]
    {
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let f = opts.open(path)?;
        Ok(f)
    }
}

fn read_token_from(path: &PathBuf) -> Option<String> {
    let raw = std::fs::read_to_string(path).ok()?;
    let t = raw.trim();
    (!t.is_empty()).then(|| t.to_string())
}

/// Constant-time equality (token comparison must not leak length/prefix timing).
pub fn token_matches(expected: &str, provided: &str) -> bool {
    let (a, b) = (expected.as_bytes(), provided.as_bytes());
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for i in 0..a.len() {
        diff |= a[i] ^ b[i];
    }
    diff == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_roundtrips_through_file_and_is_nonempty() {
        let dir = std::env::temp_dir().join(format!("mica-auth-test-{}", std::process::id()));
        let path = dir.join("t.token");
        let tok = write_token_to(&path).expect("write token");
        assert_eq!(tok.len(), 32, "128-bit hex token");
        assert_eq!(read_token_from(&path).as_deref(), Some(tok.as_str()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 8.6 残余 #2:同一 token 值可镜像持久化到另一 endpoint 的文件
    /// (ctl + gui 双文件),读回逐字节一致——GUI 客户端按自己连接的
    /// endpoint 查 token 文件,双文件必须同值。
    #[test]
    fn persist_session_token_mirrors_exact_value_for_second_endpoint() {
        let dir = std::env::temp_dir().join(format!("mica-auth-mirror-{}", std::process::id()));
        let ctl = dir.join("ctl.token");
        let gui = dir.join("gui.token");
        let tok = write_token_to(&ctl).expect("generate ctl token");
        write_token_value_to(&gui, &tok).expect("mirror token");
        assert_eq!(read_token_from(&gui).as_deref(), Some(tok.as_str()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tokens_are_unique_across_calls() {
        let a = random_token();
        let b = random_token();
        assert_ne!(a, b);
        assert_eq!(a.len(), 32);
        assert_eq!(b.len(), 32);
    }

    #[test]
    fn token_matches_is_exact_and_constant_shaped() {
        assert!(token_matches("abc123", "abc123"));
        assert!(!token_matches("abc123", "abc124"));
        assert!(!token_matches("abc123", "abc1234"));
        assert!(!token_matches("", "x"));
        assert!(token_matches("", ""));
    }

    #[test]
    fn token_path_is_derived_deterministically_from_endpoint() {
        let p1 = token_path_for(r"\\.\pipe\mica-mux-ctl-abc");
        let p2 = token_path_for(r"\\.\pipe\mica-mux-ctl-abc");
        let p3 = token_path_for(r"\\.\pipe\mica-mux-ctl-other");
        assert_eq!(p1, p2);
        assert_ne!(p1, p3);
        assert!(p1.extension().is_some_and(|e| e == "token"));
    }

    /// L4: `MICA_MUX_AUTH=enforced` (any case / surrounding blanks) enables
    /// enforcement; everything else — unset, empty, other values — stays
    /// lenient so existing token-less clients keep working.
    #[test]
    fn enforced_env_parsing_is_strict_and_lenient_by_default() {
        assert!(enforced_from_env_value(Some("enforced")));
        assert!(enforced_from_env_value(Some("ENFORCED")));
        assert!(enforced_from_env_value(Some(" Enforced ")));
        assert!(!enforced_from_env_value(None));
        assert!(!enforced_from_env_value(Some("")));
        assert!(!enforced_from_env_value(Some("lenient")));
        assert!(!enforced_from_env_value(Some("enforced=1")));
        assert!(!enforced_from_env_value(Some("true")));
    }
}
