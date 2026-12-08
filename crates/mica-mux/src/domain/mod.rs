//! Domain registry for the v2 control plane (#198 Part 1).
//!
//! `local` is always present; WSL distros are discovered on Windows at
//! startup (bounded, non-fatal) and can be injected explicitly via
//! `MuxConfig::extra_domains` so cross-platform tests stay deterministic.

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
    pub fn new_with_discovery(discover_wsl: bool) -> Self {
        let mut reg = Self {
            domains: Vec::new(),
        };
        reg.register(MicaDomainInfo::local());
        if discover_wsl {
            for distro in wsl::discover_wsl_distros() {
                reg.register(wsl_distro_domain_info(&distro));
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
}

/// Build the domain descriptor for one discovered WSL distro.
fn wsl_distro_domain_info(distro: &str) -> MicaDomainInfo {
    let has_remote_mux = wsl::probe_wsl_remote_mux(distro);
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
}
