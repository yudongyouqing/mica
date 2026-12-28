//! Domain registry for the v2 control plane (#198 Part 1).
//!
//! `local` is always present; WSL distros are discovered on Windows and SSH
//! hosts from `~/.ssh/config` at daemon startup (both bounded, non-fatal) and
//! can be injected explicitly via `MuxConfig::extra_domains` so
//! cross-platform tests stay deterministic. Since L7 (F6-03), the server
//! registers `local` + SSH hosts synchronously and lands WSL discovery on a
//! **background thread** — the ~6s worst-case `wsl.exe` round-trips no longer
//! delay the accept threads; domains appear in the registry (and emit
//! `domain_state_changed`) as the discovery completes. `domain.reconnect` on
//! a WSL domain re-runs its probe on demand.

pub mod ssh;
pub mod ssh_config;
pub mod wsl;

use crate::protocol::{
    MicaDomainCapabilities, MicaDomainInfo, MicaDomainKind, MicaDomainState, MicaPathStyle,
};

/// Registered set of execution domains addressable by `pane.spawn(domain_id=...)`.
#[derive(Debug, Clone)]
pub struct DomainRegistry {
    domains: Vec<MicaDomainInfo>,
}

impl DomainRegistry {
    /// Registry seeded with `local` plus (optionally) live WSL distro discovery.
    /// SSH discovery stays off here so existing deterministic callers are unaffected.
    pub fn new_with_discovery(discover_wsl: bool) -> Self {
        Self::new_with_options(discover_wsl, false)
    }

    /// Registry seeded with `local` plus optional WSL / `~/.ssh/config`
    /// discovery. Synchronous by design for tests/embedders: the daemon's
    /// `server::start` passes `discover_wsl = false` here and instead lands
    /// the (potentially multi-second) WSL discovery on a background thread
    /// after the listeners are up (L7/F6-03).
    pub fn new_with_options(discover_wsl: bool, discover_ssh: bool) -> Self {
        let mut reg = Self {
            domains: Vec::new(),
        };
        reg.register(MicaDomainInfo::local());
        if discover_wsl {
            // Distros and their remote-mux probes are fanned out concurrently
            // (F6-03): total discovery cost is bounded by two `wsl.exe`
            // timeouts instead of one per distro serially.
            for (distro, has_remote_mux) in wsl::discover_wsl_distros_probed() {
                reg.register(wsl_distro_domain_info(&distro, has_remote_mux));
            }
        }
        if discover_ssh {
            for entry in ssh_config::discover_ssh_hosts() {
                reg.register(ssh_host_domain_info(&entry));
            }
        }
        reg
    }

    /// Insert or replace (matched by `domain_id`) a domain entry.
    pub fn register(&mut self, info: MicaDomainInfo) {
        if let Some(existing) = self
            .domains
            .iter_mut()
            .find(|d| d.domain_id == info.domain_id)
        {
            *existing = info;
        } else {
            self.domains.push(info);
        }
    }

    pub fn list(&self) -> Vec<MicaDomainInfo> {
        self.domains.clone()
    }

    pub fn get(&self, id: &str) -> Option<&MicaDomainInfo> {
        self.domains.iter().find(|d| d.domain_id == id)
    }

    /// Flip a domain's state and return the updated snapshot.
    pub fn set_state(&mut self, id: &str, state: MicaDomainState) -> Option<MicaDomainInfo> {
        let domain = self.domains.iter_mut().find(|d| d.domain_id == id)?;
        domain.state = state;
        Some(domain.clone())
    }

    /// `"wsl:<distro>"` → `<distro>`; anything else is not a WSL domain.
    pub fn wsl_distro_of(domain_id: &str) -> Option<&str> {
        domain_id.strip_prefix("wsl:")
    }

    /// `"ssh:<alias>"` → `<alias>`; anything else is not an SSH domain.
    pub fn ssh_alias_of(domain_id: &str) -> Option<&str> {
        domain_id.strip_prefix("ssh:")
    }
}

/// Build the domain descriptor for one `~/.ssh/config` host alias (#198 P1-3A).
///
/// Registered as the honest pre-probe baseline: `SshRaw` + `Disconnected` +
/// all-false capabilities, upgraded to `SshMux` once the adaptive probe lands.
/// `hostname` is populated immediately (explicit `HostName` or the alias) so
/// Conflux #418 can match Tailscale nodes via `domain.list()` before connect.
fn ssh_host_domain_info(entry: &ssh_config::SshHostEntry) -> MicaDomainInfo {
    MicaDomainInfo {
        domain_id: format!("ssh:{}", entry.alias),
        kind: MicaDomainKind::SshRaw,
        state: MicaDomainState::Disconnected,
        os: "linux".into(),
        path_style: MicaPathStyle::Posix,
        hostname: Some(
            entry
                .hostname
                .clone()
                .unwrap_or_else(|| entry.alias.clone()),
        ),
        rtt_ms: None,
        capabilities: MicaDomainCapabilities {
            env_injection: false,
            lossless_reconnect: false,
            kitty_graphics: false,
            process_inspect: false,
        },
    }
}

/// Build the domain descriptor for one discovered WSL distro. The remote-mux
/// probe result is supplied by the caller (probes run concurrently; F6-03).
/// `pub(crate)` so the server can rebuild the descriptor on demand —
/// background discovery (L7) and `domain.reconnect` re-probes share it.
pub(crate) fn wsl_distro_domain_info(distro: &str, has_remote_mux: bool) -> MicaDomainInfo {
    MicaDomainInfo {
        domain_id: format!("wsl:{distro}"),
        kind: MicaDomainKind::Wsl,
        state: MicaDomainState::Connected,
        os: "linux".into(),
        path_style: MicaPathStyle::Posix,
        hostname: Some(distro.to_string()),
        rtt_ms: Some(0),
        capabilities: MicaDomainCapabilities {
            env_injection: true,
            lossless_reconnect: has_remote_mux,
            kitty_graphics: true,
            process_inspect: has_remote_mux,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn synthetic_wsl(id: &str, state: MicaDomainState) -> MicaDomainInfo {
        MicaDomainInfo {
            domain_id: id.to_string(),
            kind: MicaDomainKind::Wsl,
            state,
            os: "linux".into(),
            path_style: MicaPathStyle::Posix,
            hostname: Some(id.trim_start_matches("wsl:").to_string()),
            rtt_ms: Some(0),
            capabilities: MicaDomainCapabilities {
                env_injection: true,
                lossless_reconnect: false,
                kitty_graphics: true,
                process_inspect: false,
            },
        }
    }

    #[test]
    fn registry_without_discovery_has_only_local() {
        let reg = DomainRegistry::new_with_discovery(false);
        let list = reg.list();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].domain_id, "local");
        assert_eq!(list[0].kind, MicaDomainKind::Local);
        assert!(reg.get("local").is_some());
        assert!(reg.get("wsl:Ubuntu").is_none());
    }

    #[test]
    fn register_replaces_by_domain_id_and_preserves_order() {
        let mut reg = DomainRegistry::new_with_discovery(false);
        reg.register(synthetic_wsl(
            "wsl:Ubuntu-24.04",
            MicaDomainState::Connected,
        ));
        reg.register(synthetic_wsl("wsl:debian", MicaDomainState::Connected));
        let list = reg.list();
        assert_eq!(
            list.iter()
                .map(|d| d.domain_id.as_str())
                .collect::<Vec<_>>(),
            vec!["local", "wsl:Ubuntu-24.04", "wsl:debian"]
        );

        // Re-registering the same id updates in place instead of appending.
        reg.register(synthetic_wsl("wsl:debian", MicaDomainState::Disconnected));
        let list = reg.list();
        assert_eq!(list.len(), 3);
        assert_eq!(
            reg.get("wsl:debian").map(|d| d.state),
            Some(MicaDomainState::Disconnected)
        );
    }

    #[test]
    fn set_state_returns_updated_snapshot_or_none() {
        let mut reg = DomainRegistry::new_with_discovery(false);
        reg.register(synthetic_wsl(
            "wsl:Ubuntu-24.04",
            MicaDomainState::Disconnected,
        ));
        let updated = reg
            .set_state("wsl:Ubuntu-24.04", MicaDomainState::Connected)
            .expect("set_state on known domain");
        assert_eq!(updated.state, MicaDomainState::Connected);
        assert_eq!(
            reg.get("wsl:Ubuntu-24.04").map(|d| d.state),
            Some(MicaDomainState::Connected)
        );
        assert!(
            reg.set_state("wsl:nope", MicaDomainState::Connected)
                .is_none()
        );
    }

    #[test]
    fn wsl_distro_of_extracts_distro_name() {
        assert_eq!(
            DomainRegistry::wsl_distro_of("wsl:Ubuntu-24.04"),
            Some("Ubuntu-24.04")
        );
        assert_eq!(DomainRegistry::wsl_distro_of("local"), None);
        assert_eq!(DomainRegistry::wsl_distro_of("wsl:"), Some(""));
        assert_eq!(DomainRegistry::wsl_distro_of("ssh:host"), None);
    }

    #[test]
    fn ssh_alias_of_extracts_alias() {
        assert_eq!(DomainRegistry::ssh_alias_of("ssh:gpu-01"), Some("gpu-01"));
        assert_eq!(DomainRegistry::ssh_alias_of("local"), None);
        assert_eq!(DomainRegistry::ssh_alias_of("wsl:Ubuntu"), None);
    }

    /// The pre-probe baseline descriptor (#198 P1-3A): hostname is populated
    /// immediately even while `Disconnected` so external matchers work pre-connect.
    #[test]
    fn ssh_host_domain_info_is_disconnected_sshraw_with_hostname() {
        let entry = ssh_config::SshHostEntry {
            alias: "gpu-01".into(),
            hostname: Some("gpu.internal.lan".into()),
            user: None,
            port: None,
        };
        let info = ssh_host_domain_info(&entry);
        assert_eq!(info.domain_id, "ssh:gpu-01");
        assert_eq!(info.kind, MicaDomainKind::SshRaw);
        assert_eq!(info.state, MicaDomainState::Disconnected);
        assert_eq!(info.hostname.as_deref(), Some("gpu.internal.lan"));
        assert_eq!(info.rtt_ms, None);
        assert!(!info.capabilities.env_injection);
        assert!(!info.capabilities.lossless_reconnect);

        // No explicit HostName: falls back to the alias itself.
        let bare = ssh_config::SshHostEntry {
            alias: "bastion".into(),
            hostname: None,
            user: None,
            port: None,
        };
        assert_eq!(
            ssh_host_domain_info(&bare).hostname.as_deref(),
            Some("bastion")
        );
    }
}
