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

/// v2: multi-window schema (`windows`); v1 files decode with `windows` empty and
/// the legacy top-level `active_tab` + `tabs` still readable (seamless upgrade).
pub const SNAPSHOT_VERSION: u32 = 2;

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

/// One GUI window's slice of a multi-window session (Phase C): the panes of its
/// tabs and which tab was active when it last saved.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WindowSnapshot {
    pub window_id: u64,
    pub active_tab: usize,
    pub tabs: Vec<TabSnapshot>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionSnapshot {
    pub version: u32,
    pub saved_at_ms: u64,
    pub active_tab: usize,
    pub tabs: Vec<TabSnapshot>,
    /// v2 multi-window layout; empty for v1 snapshots (legacy top-level fields
    /// remain authoritative then).
    #[serde(default)]
    pub windows: Vec<WindowSnapshot>,
}

impl Default for SessionSnapshot {
    fn default() -> Self {
        Self {
            version: SNAPSHOT_VERSION,
            saved_at_ms: now_ms(),
            active_tab: 0,
            tabs: Vec::new(),
            windows: Vec::new(),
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
        let mut reconciled = self.reconcile_windows(live_panes);
        // Legacy single-window reconcile keeps the flat v1 shape (top-level tabs
        // only) for its existing callers.
        reconciled.windows = Vec::new();
        reconciled
    }

    /// Multi-window reconcile (v2): each window's tab splits are preserved
    /// independently, dead panes/tabs are dropped per window, and orphan live
    /// panes are appended to the primary (first) window as standalone tabs.
    /// A v1 snapshot (`windows` empty) migrates its top-level tabs into a single
    /// implicit window first, so the upgrade is seamless.
    pub fn reconcile_windows(&self, live_panes: &[(u64, String, Option<String>)]) -> Self {
        let live_set: HashSet<u64> = live_panes.iter().map(|(id, _, _)| *id).collect();
        let mut placed: HashSet<u64> = HashSet::new();
        let mut windows: Vec<WindowSnapshot> = self
            .windows
            .iter()
            .map(|w| reconcile_window_tabs(w, live_panes, &live_set, &mut placed))
            .collect();
        if windows.is_empty() {
            // v1 → v2: the legacy top-level tabs are the single implicit window.
            let implicit = WindowSnapshot {
                window_id: 0,
                active_tab: self.active_tab,
                tabs: self.tabs.clone(),
            };
            windows.push(reconcile_window_tabs(
                &implicit,
                live_panes,
                &live_set,
                &mut placed,
            ));
        }

        // Orphan live panes land in the primary window as standalone tabs.
        let mut orphan_tabs = Vec::new();
        for (pid, title, cwd) in live_panes {
            if !placed.contains(pid) {
                orphan_tabs.push(orphan_tab(*pid, title, cwd));
            }
        }
        if !orphan_tabs.is_empty() {
            if let Some(primary) = windows.first_mut() {
                primary.tabs.extend(orphan_tabs);
            } else {
                windows.push(WindowSnapshot {
                    window_id: 0,
                    active_tab: 0,
                    tabs: orphan_tabs,
                });
            }
        }
        windows.retain(|w| !w.tabs.is_empty());
        for w in &mut windows {
            w.active_tab = w.active_tab.min(w.tabs.len() - 1);
        }

        // Legacy mirror: v1 readers (old apps) hydrate the flattened tab list.
        let tabs: Vec<TabSnapshot> = windows.iter().flat_map(|w| w.tabs.clone()).collect();
        let active_tab = windows.first().map_or(0, |w| w.active_tab);
        Self {
            version: SNAPSHOT_VERSION,
            saved_at_ms: now_ms(),
            active_tab,
            tabs,
            windows,
        }
    }
}

/// Per-window reconcile core shared by the v1/v2 entry points: prunes dead
/// panes from split trees, drops fully-dead tabs, and records live placements.
fn reconcile_window_tabs(
    window: &WindowSnapshot,
    live_panes: &[(u64, String, Option<String>)],
    live_set: &HashSet<u64>,
    placed: &mut HashSet<u64>,
) -> WindowSnapshot {
    let mut tabs = Vec::new();
    for tab in &window.tabs {
        let mut layout = tab.layout.clone();
        let mut tab_panes = Vec::new();
        for pid in layout.panes() {
            if !live_set.contains(&pid) {
                layout.remove(pid);
            }
        }
        let remaining = layout.panes();
        // If only 1 pane remained in layout and it was dead, layout.remove returned false;
        // verify non-empty and every remaining ID is live.
        if remaining.is_empty() || !remaining.iter().all(|id| live_set.contains(id)) {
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
    WindowSnapshot {
        window_id: window.window_id,
        active_tab: window.active_tab,
        tabs,
    }
}

/// Standalone tab for a live pane no saved window referenced.
fn orphan_tab(pid: u64, title: &str, cwd: &Option<String>) -> TabSnapshot {
    TabSnapshot {
        title: if title.is_empty() {
            format!("pane-{pid}")
        } else {
            title.to_owned()
        },
        color: None,
        active_pane_id: pid,
        layout: TabLayout::leaf(pid),
        panes: vec![PaneSnapshot {
            pane_id: pid,
            cwd: cwd.clone(),
            title: title.to_owned(),
            shell: None,
        }],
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
            windows: Vec::new(),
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

    /// Phase C v1 → v2 兼容:无 `windows` 字段的 v1 JSON 正常解码(空表 +
    /// 顶层 tabs 权威),带 `windows` 的 v2 JSON 往返无损。
    #[test]
    fn v1_files_decode_and_v2_roundtrips() {
        let v1_json = r#"{
            "version": 1,
            "saved_at_ms": 42,
            "active_tab": 1,
            "tabs": [
                {"title": "A", "active_pane_id": 1, "layout": {"tree": {"Leaf": 1}}, "panes": [{"pane_id": 1, "title": "sh"}]},
                {"title": "B", "active_pane_id": 2, "layout": {"tree": {"Leaf": 2}}, "panes": [{"pane_id": 2, "title": "sh"}]}
            ]
        }"#;
        let v1: SessionSnapshot = serde_json::from_str(v1_json).expect("v1 decode");
        assert!(v1.windows.is_empty());
        assert_eq!(v1.tabs.len(), 2);
        assert_eq!(v1.active_tab, 1);

        // The same file re-saved as v2 keeps the legacy fields readable.
        let v2 = v1.reconcile_windows(&[(1, "sh".into(), None), (2, "sh".into(), None)]);
        assert_eq!(v2.version, SNAPSHOT_VERSION);
        assert_eq!(
            v2.windows.len(),
            1,
            "v1 tabs migrate into one implicit window"
        );
        assert_eq!(v2.windows[0].tabs.len(), 2);
        assert_eq!(v2.windows[0].active_tab, 1);
        assert_eq!(v2.tabs.len(), 2, "legacy mirror stays readable");

        let dir = std::env::temp_dir().join(format!("mica-snap-v2-{}", std::process::id()));
        let path = dir.join("default.json");
        save_atomic(&path, &v2).expect("save v2");
        let loaded = load(&path).expect("load v2").expect("present");
        assert_eq!(loaded, v2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Phase C 多窗 reconcile:两个窗口各自保住分屏;死 pane 按窗剔除;
    /// 孤儿 live pane 落到主窗(第一个)尾部。
    #[test]
    fn multiwindow_reconcile_preserves_per_window_splits_and_appends_orphans() {
        let mut split_w1 = TabLayout::leaf(1);
        split_w1.split(1, SplitDir::Horizontal, 2);
        let mut split_w2 = TabLayout::leaf(10);
        split_w2.split(10, SplitDir::Vertical, 11);

        let snap = SessionSnapshot {
            version: SNAPSHOT_VERSION,
            saved_at_ms: 7,
            active_tab: 0,
            tabs: Vec::new(),
            windows: vec![
                WindowSnapshot {
                    window_id: 501,
                    active_tab: 0,
                    tabs: vec![
                        TabSnapshot {
                            title: "W1 split".into(),
                            color: None,
                            active_pane_id: 2,
                            layout: split_w1,
                            panes: vec![],
                        },
                        TabSnapshot {
                            title: "W1 dead".into(),
                            color: None,
                            active_pane_id: 9,
                            layout: TabLayout::leaf(9),
                            panes: vec![],
                        },
                    ],
                },
                WindowSnapshot {
                    window_id: 502,
                    active_tab: 0,
                    tabs: vec![TabSnapshot {
                        title: "W2 split".into(),
                        color: None,
                        active_pane_id: 10,
                        layout: split_w2,
                        panes: vec![],
                    }],
                },
            ],
        };

        // Panes 1, 2 (w1), 10 (w2, 11 dead), 77 orphan.
        let reconciled = snap.reconcile_windows(&[
            (1, "pwsh".into(), None),
            (2, "agent".into(), None),
            (10, "wsl".into(), None),
            (77, "orphan".into(), None),
        ]);
        assert_eq!(reconciled.windows.len(), 2);
        let w1 = &reconciled.windows[0];
        assert_eq!(w1.window_id, 501);
        assert_eq!(w1.tabs.len(), 2, "dead tab dropped, orphan appended");
        assert_eq!(w1.tabs[0].layout.panes(), vec![1, 2], "w1 split preserved");
        assert_eq!(w1.tabs[1].layout.panes(), vec![77]);
        assert_eq!(w1.tabs[1].title, "orphan");
        let w2 = &reconciled.windows[1];
        assert_eq!(w2.window_id, 502);
        assert_eq!(w2.tabs.len(), 1);
        assert_eq!(
            w2.tabs[0].layout.panes(),
            vec![10],
            "dead split half pruned"
        );
        // Legacy mirror = flattened all windows.
        assert_eq!(reconciled.tabs.len(), 3);
    }
}
