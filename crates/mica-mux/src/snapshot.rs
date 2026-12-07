//! Layout & session snapshot persistence (`%APPDATA%\mica\sessions\default.json`, #194).
//!
//! Stores tabs, split trees (`mica_core::layout::TabLayout`), zoom state, and pane metadata
//! so detaching and re-attaching (or restoring after restart) preserves exact workspace layout.

use std::collections::HashSet;
use std::io;
use std::path::{Path, PathBuf};

use mica_core::layout::TabLayout;
use serde::{Deserialize, Serialize};

use crate::protocol::now_ms;

pub const SNAPSHOT_VERSION: u32 = 1;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PaneSnapshot {
    pub pane_id: u64,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub shell: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TabSnapshot {
    pub title: String,
    #[serde(default)]
    pub color: Option<[u8; 3]>,
    pub active_pane_id: u64,
    pub layout: TabLayout,
    #[serde(default)]
    pub panes: Vec<PaneSnapshot>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionSnapshot {
    pub version: u32,
    pub saved_at_ms: u64,
    pub active_tab: usize,
    pub tabs: Vec<TabSnapshot>,
}

impl Default for SessionSnapshot {
    fn default() -> Self {
        Self {
            version: SNAPSHOT_VERSION,
            saved_at_ms: now_ms(),
            active_tab: 0,
            tabs: Vec::new(),
        }
    }
}

impl SessionSnapshot {
    /// Reconcile a saved layout snapshot against the currently alive `mica-mux` pane IDs:
    /// - Removes dead panes from each tab's `TabLayout` (preserving split ratios & zoom invariants).
    /// - Drops tabs whose panes have all exited/closed.
    /// - Appends any live panes not yet placed in the snapshot (e.g., headless Conflux panes
    ///   attached via `pane.focus(attach_gui=true)`) as standalone tabs so zero panes are lost.
    pub fn reconcile_live_panes(&self, live_panes: &[(u64, String, Option<String>)]) -> Self {
        let live_set: HashSet<u64> = live_panes.iter().map(|(id, _, _)| *id).collect();
        let mut placed: HashSet<u64> = HashSet::new();
        let mut tabs = Vec::new();

        for tab in &self.tabs {
            let mut layout = tab.layout.clone();
            let mut tab_panes = Vec::new();
            for pid in layout.panes() {
                if !live_set.contains(&pid) {
                    layout.remove(pid);
                }
            }
            let remaining = layout.panes();
            if remaining.is_empty() || !remaining.iter().any(|id| live_set.contains(id)) {
                continue;
            }
            // If only 1 pane remained in layout and it was dead, layout.remove returned false;
            // double check every remaining ID is live.
            if !remaining.iter().all(|id| live_set.contains(id)) {
                continue;
            }
            for &pid in &remaining {
                placed.insert(pid);
                if let Some((_, title, cwd)) = live_panes.iter().find(|(id, _, _)| *id == pid) {
                    let prev_shell = tab
                        .panes
                        .iter()
                        .find(|p| p.pane_id == pid)
                        .and_then(|p| p.shell.clone());
                    tab_panes.push(PaneSnapshot {
                        pane_id: pid,
                        cwd: cwd.clone(),
                        title: title.clone(),
                        shell: prev_shell,
                    });
                }
            }
            let active_pane_id = if remaining.contains(&tab.active_pane_id) {
                tab.active_pane_id
            } else {
                remaining[0]
            };
            tabs.push(TabSnapshot {
                title: tab.title.clone(),
                color: tab.color,
                active_pane_id,
                layout,
                panes: tab_panes,
            });
        }

        // Append any live panes not referenced by the saved snapshot.
        for (pid, title, cwd) in live_panes {
            if !placed.contains(pid) {
                tabs.push(TabSnapshot {
                    title: if title.is_empty() {
                        format!("pane-{pid}")
                    } else {
                        title.clone()
                    },
                    color: None,
                    active_pane_id: *pid,
                    layout: TabLayout::leaf(*pid),
                    panes: vec![PaneSnapshot {
                        pane_id: *pid,
                        cwd: cwd.clone(),
                        title: title.clone(),
                        shell: None,
                    }],
                });
            }
        }

        let active_tab = if tabs.is_empty() {
            0
        } else {
            self.active_tab.min(tabs.len() - 1)
        };

        Self {
            version: SNAPSHOT_VERSION,
            saved_at_ms: now_ms(),
            active_tab,
            tabs,
        }
    }
}

/// Default per-user session snapshot file (`%APPDATA%\mica\sessions\default.json` on Windows,
/// `$XDG_STATE_HOME/mica/sessions/default.json` on Unix).
pub fn default_snapshot_path() -> PathBuf {
    #[cfg(windows)]
    {
        if let Ok(appdata) = std::env::var("APPDATA")
            && !appdata.trim().is_empty()
        {
            return PathBuf::from(appdata)
                .join("mica")
                .join("sessions")
                .join("default.json");
        }
        if let Ok(local) = std::env::var("LOCALAPPDATA")
            && !local.trim().is_empty()
        {
            return PathBuf::from(local)
                .join("mica")
                .join("sessions")
                .join("default.json");
        }
    }
    #[cfg(not(windows))]
    {
        if let Ok(xdg) = std::env::var("XDG_STATE_HOME")
            && !xdg.trim().is_empty()
        {
            return PathBuf::from(xdg)
                .join("mica")
                .join("sessions")
                .join("default.json");
        }
        if let Ok(home) = std::env::var("HOME")
            && !home.trim().is_empty()
        {
            return PathBuf::from(home)
                .join(".local")
                .join("state")
                .join("mica")
                .join("sessions")
                .join("default.json");
        }
    }
    std::env::temp_dir()
        .join("mica")
        .join("sessions")
        .join("default.json")
}

/// Atomically persist a `SessionSnapshot` (temp file + replace).
pub fn save_atomic(path: &Path, snapshot: &SessionSnapshot) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let data = serde_json::to_vec_pretty(snapshot)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    let tmp = path.with_extension(format!("json.tmp.{}", std::process::id()));
    std::fs::write(&tmp, &data)?;
    if std::fs::rename(&tmp, path).is_err() {
        // Windows rename fails if destination already exists; fallback replace.
        let _ = std::fs::remove_file(path);
        std::fs::rename(&tmp, path)?;
    }
    Ok(())
}

/// Load a persisted `SessionSnapshot` if present; returns `Ok(None)` when missing.
pub fn load(path: &Path) -> io::Result<Option<SessionSnapshot>> {
    match std::fs::read(path) {
        Ok(bytes) => {
            let snap: SessionSnapshot = serde_json::from_slice(&bytes)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
            Ok(Some(snap))
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mica_core::layout::SplitDir;

    #[test]
    fn save_load_and_reconcile_live_panes_preserves_splits_and_appends_new_panes() {
        let mut layout = TabLayout::leaf(1);
        layout.split(1, SplitDir::Horizontal, 2);
        assert!(layout.toggle_zoom(2));

        let snap = SessionSnapshot {
            version: SNAPSHOT_VERSION,
            saved_at_ms: 1234,
            active_tab: 0,
            tabs: vec![
                TabSnapshot {
                    title: "Work".into(),
                    color: Some([10, 20, 30]),
                    active_pane_id: 2,
                    layout,
                    panes: vec![
                        PaneSnapshot {
                            pane_id: 1,
                            cwd: Some("C:\\repo".into()),
                            title: "pwsh".into(),
                            shell: None,
                        },
                        PaneSnapshot {
                            pane_id: 2,
                            cwd: Some("C:\\repo".into()),
                            title: "agent".into(),
                            shell: None,
                        },
                    ],
                },
                TabSnapshot {
                    title: "Dead".into(),
                    color: None,
                    active_pane_id: 99,
                    layout: TabLayout::leaf(99),
                    panes: vec![],
                },
            ],
        };

        let dir = std::env::temp_dir().join(format!("mica-snap-test-{}", std::process::id()));
        let path = dir.join("default.json");
        save_atomic(&path, &snap).expect("save_atomic");
        let loaded = load(&path).expect("load").expect("present");
        assert_eq!(loaded, snap);

        // Reconcile: pane 1 & 2 alive, pane 99 dead, pane 5 newly spawned headless.
        let reconciled = loaded.reconcile_live_panes(&[
            (1, "pwsh".into(), Some("C:\\repo".into())),
            (2, "agent".into(), Some("C:\\repo".into())),
            (5, "conflux-worker".into(), None),
        ]);
        assert_eq!(reconciled.tabs.len(), 2);
        assert_eq!(reconciled.tabs[0].layout.panes(), vec![1, 2]);
        assert_eq!(reconciled.tabs[0].layout.zoomed, Some(2));
        assert_eq!(reconciled.tabs[0].color, Some([10, 20, 30]));
        assert_eq!(reconciled.tabs[1].layout.panes(), vec![5]);
        assert_eq!(reconciled.tabs[1].title, "conflux-worker");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
