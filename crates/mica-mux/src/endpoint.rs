//! Deterministic per-user endpoint resolution for `mica-mux` control & GUI channels.
//!
//! - Override: `MICA_MUX_SOCKET` (used for hermetic testing or custom deployments).
//! - Windows: `\\.\pipe\mica-mux-ctl-<sid_hash>` (current-user SID FNV-1a 64-bit hex).
//! - Unix: `$XDG_RUNTIME_DIR/mica-mux/ctl.sock` (fallback `/tmp/mica-mux-<uid>/ctl.sock`).

use crate::protocol::{EndpointInfo, PROTOCOL_VERSION};

const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;

fn fnv1a64_hex(bytes: &[u8]) -> String {
    let mut h = FNV_OFFSET;
    for &b in bytes {
        h ^= u64::from(b);
        h = h.wrapping_mul(FNV_PRIME);
    }
    format!("{h:016x}")
}

/// Resolve the control-plane endpoint path/pipe name.
pub fn ctl_endpoint() -> String {
    if let Ok(over) = std::env::var("MICA_MUX_SOCKET")
        && !over.trim().is_empty()
    {
        return over;
    }
    default_ctl_endpoint()
}

/// Derive the internal binary GUI rendering channel endpoint from a control-plane endpoint.
pub fn gui_endpoint_for(ctl: &str) -> String {
    if let Some(prefix) = ctl.strip_suffix(".sock") {
        format!("{prefix}.gui.sock")
    } else if ctl.contains("mica-mux-ctl-") {
        ctl.replacen("mica-mux-ctl-", "mica-mux-gui-", 1)
    } else {
        format!("{ctl}-gui")
    }
}

/// Resolve the internal binary GUI rendering channel endpoint.
pub fn gui_endpoint() -> String {
    gui_endpoint_for(&ctl_endpoint())
}

/// Non-invasive read-only endpoint discovery (`mica mux endpoint --json`).
/// Never spawns `mica-mux`.
pub fn inspect_endpoint() -> EndpointInfo {
    let ep = ctl_endpoint();
    let running = crate::transport::probe_running(&ep);
    EndpointInfo {
        ctl_endpoint: ep,
        running,
        protocol_version: PROTOCOL_VERSION,
    }
}

#[cfg(windows)]
fn default_ctl_endpoint() -> String {
    let identity = current_user_sid_string()
        .unwrap_or_else(|| std::env::var("USERNAME").unwrap_or_else(|_| "default".into()));
    let hash = fnv1a64_hex(identity.as_bytes());
    format!(r"\\.\pipe\mica-mux-ctl-{hash}")
}

#[cfg(windows)]
fn current_user_sid_string() -> Option<String> {
    use windows::Win32::Foundation::{CloseHandle, HANDLE, HLOCAL, LocalFree};
    use windows::Win32::Security::Authorization::ConvertSidToStringSidW;
    use windows::Win32::Security::{GetTokenInformation, TOKEN_QUERY, TOKEN_USER, TokenUser};
    use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
    use windows::core::PWSTR;

    unsafe {
        let mut token = HANDLE::default();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).is_err() {
            return None;
        }
        let mut len = 0u32;
        let _ = GetTokenInformation(token, TokenUser, None, 0, &mut len);
        if len == 0 || len as usize > 1024 {
            let _ = CloseHandle(token);
            return None;
        }
        let mut buf = vec![0usize; (len as usize).div_ceil(std::mem::size_of::<usize>())];
        let ok = GetTokenInformation(
            token,
            TokenUser,
            Some(buf.as_mut_ptr().cast()),
            len,
            &mut len,
        )
        .is_ok();
        let _ = CloseHandle(token);
        if !ok {
            return None;
        }
        let user = buf.as_ptr() as *const TOKEN_USER;
        let mut sid_w = PWSTR::null();
        if ConvertSidToStringSidW((*user).User.Sid, &mut sid_w).is_err() || sid_w.is_null() {
            return None;
        }
        let s = sid_w.to_string().ok();
        let _ = LocalFree(Some(HLOCAL(sid_w.0.cast())));
        s
    }
}

#[cfg(not(windows))]
fn default_ctl_endpoint() -> String {
    if let Ok(xdg) = std::env::var("XDG_RUNTIME_DIR")
        && !xdg.trim().is_empty()
    {
        return format!("{}/mica-mux/ctl.sock", xdg.trim_end_matches('/'));
    }
    let user = std::env::var("USER")
        .or_else(|_| std::env::var("LOGNAME"))
        .unwrap_or_else(|_| "default".into());
    let hash = fnv1a64_hex(user.as_bytes());
    format!("/tmp/mica-mux-{hash}/ctl.sock")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_endpoint_is_deterministic_and_gui_is_distinct() {
        let ep = default_ctl_endpoint();
        assert_eq!(ep, default_ctl_endpoint());
        #[cfg(windows)]
        assert!(ep.starts_with(r"\\.\pipe\mica-mux-ctl-"));
        #[cfg(not(windows))]
        assert!(ep.ends_with("ctl.sock"));
        assert_ne!(ctl_endpoint(), gui_endpoint());
    }
}
