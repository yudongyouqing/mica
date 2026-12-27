//! Pure-`wgpu` Command Palette overlay (`Ctrl+Shift+P`, #192) inside `mica-app`.

use std::cell::RefCell;
use std::collections::HashSet;
use std::time::Duration;

use mica_core::palette_cmd::{
    PaletteCategory, PaletteEntry, PaletteState, PaletteTarget, builtin_action_entries,
};
use mica_render::frame::{CellInstance, PaletteOverlayView, PaletteRowView, build_command_palette};
use windows::Win32::Foundation::HWND;

use super::*;

const MAX_VISIBLE_ROWS: usize = 10;

thread_local! {
    static PALETTE_STATE: RefCell<PaletteState> = RefCell::new(PaletteState::default());
}

pub(super) fn is_open() -> bool {
    PALETTE_STATE.with(|s| s.borrow().open)
}

pub(super) fn close() {
    PALETTE_STATE.with(|s| s.borrow_mut().close());
}

// ── F10-06:面板打开与 mux IPC 解耦 ─────────────────────────────
// 旧实现在 UI 线程同步执行 pane.list/domain.list(各 250ms 超时)+
// MuxClient::connect(自带 2s 期限 PIPE_BUSY 重试),daemon 挂起时每次
// Ctrl+Shift+P 冻结 ≥500ms。现在:打开即用"本地条目 + 上次远端缓存",
// mux IPC 全部移到后台线程,完成后经 REMOTE_PENDING + WM_APP_RENDER
// 在下一帧开头合入(与 pty 转发同款唤醒,无新增消息号)。
//
// TLS 纪律:后台线程不可触 UI 线程 thread_local(TABS/KEYMAP 各线程独立),
// 本地 pane 去重集合在 spawn 前于 UI 线程快照传入。
static REMOTE_CACHE: std::sync::Mutex<Vec<PaletteEntry>> = std::sync::Mutex::new(Vec::new());
/// (抓取代号, 条目):代号在每次开面板时递增,迟到的旧结果被丢弃。
static REMOTE_PENDING: std::sync::Mutex<Option<(u64, Vec<PaletteEntry>)>> =
    std::sync::Mutex::new(None);
thread_local! {
    static REMOTE_GEN: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

pub(super) fn toggle(hwnd: HWND) {
    if is_open() {
        close();
        draw_frame();
        return;
    }
    // Close search/rename overlays so keyboard ownership is unambiguous.
    if SEARCH_OPEN.with(std::cell::Cell::take) {
        search_close();
    }
    // F10-06:先开面板(零 IPC,即刻绘制);远端条目后台补齐
    PALETTE_STATE.with(|s| {
        s.borrow_mut()
            .open_with(open_entries_with(remote_cache_snapshot()))
    });
    spawn_remote_refresh();
    let _ = hwnd;
    draw_frame();
}

fn remote_cache_snapshot() -> Vec<PaletteEntry> {
    match REMOTE_CACHE.lock() {
        Ok(v) => v.clone(),
        Err(_) => Vec::new(), // 中毒(Mutex):退化为空缓存,下一帧后台补
    }
}

/// 面板条目总装配:内置动作 → 本地标签 → 远端(mux/Domain,见
/// [`compose_entries`])→ Profile → Theme。`remote` 传空 = 纯本地。
fn open_entries_with(remote: Vec<PaletteEntry>) -> Vec<PaletteEntry> {
    let mut entries = KEYMAP.with(|k| builtin_action_entries(&k.borrow()));
    entries.extend(local_tab_entries());
    // 3) Shell Profiles.
    for prof in mica_core::profile::cached_profiles() {
        entries.push(PaletteEntry {
            category: PaletteCategory::Profile,
            title: format!("New Tab: {}", prof.name),
            keywords: format!("profile shell {}", prof.name),
            shortcut: None,
            target: PaletteTarget::OpenProfile(prof.name),
        });
    }
    // 4) Embedded Themes (apply live).
    for theme in mica_core::config::theme::list_themes() {
        entries.push(PaletteEntry {
            category: PaletteCategory::Theme,
            title: format!("Theme: {}", theme.name),
            keywords: format!("theme color palette {}", theme.name),
            shortcut: None,
            target: PaletteTarget::ApplyTheme(theme.name),
        });
    }
    compose_entries(entries, remote)
}

/// 本窗本地标签/pane 条目(零 IPC)。F10-07:锁定标题优先——palette
/// 会话条目与 strip 展示同源。
fn local_tab_entries() -> Vec<PaletteEntry> {
    let mut entries = Vec::new();
    TABS.with(|tabs| {
        for (ti, tab) in tabs.borrow().iter().enumerate() {
            let tab_title = pinned_title_of_tab(tab).unwrap_or_else(|| tab.title.clone());
            for pane in &tab.panes {
                let title = if tab.panes.len() > 1 {
                    format!(
                        "Tab {}: {} · #{} {}",
                        ti + 1,
                        tab_title,
                        pane.id,
                        pretty_title(&pane.terminal.observed_title)
                    )
                } else {
                    format!("Tab {}: {}", ti + 1, tab_title)
                };
                entries.push(PaletteEntry {
                    category: PaletteCategory::Session,
                    title,
                    keywords: format!("tab session pane {}", pane.id),
                    shortcut: (ti < 9).then(|| format!("Ctrl+Shift+{}", ti + 1)),
                    target: PaletteTarget::SwitchTab {
                        tab_index: ti,
                        pane_id: Some(pane.id),
                    },
                });
            }
        }
    });
    entries
}

/// Live `mica-mux` background/Conflux panes + registered Domains(fast
/// read-only probe, never spawns daemon)。只在后台线程跑:两次
/// `client.call` 各 250ms 超时 + connect 的 2s 重试都曾是 UI 线程同步
/// 开销。不触任何 UI 线程 TLS;本地 pane 去重集合由调用方快照传入。
fn collect_remote_entries(seen: &HashSet<u64>) -> Vec<PaletteEntry> {
    let mut entries = Vec::new();
    let ctl_ep = mica_mux::endpoint::ctl_endpoint();
    let mut domains: Vec<mica_mux::protocol::MicaDomainInfo> = Vec::new();
    if mica_mux::transport::probe_running(&ctl_ep)
        && let Ok(mut client) = mica_mux::client::MuxClient::connect(&ctl_ep)
        && client.hello("mica-palette", false).is_ok()
    {
        if let Ok(resp) = client.call(
            "pane.list",
            serde_json::json!({}),
            Duration::from_millis(250),
        ) && resp.ok
            && let Ok(panes) = serde_json::from_value::<Vec<mica_mux::protocol::MicaPaneInfo>>(
                resp.result.unwrap_or_default(),
            )
        {
            for p in panes {
                if seen.contains(&p.pane_id) {
                    continue;
                }
                let owner_tag = if p.owner == mica_mux::protocol::MicaPaneOwner::Conflux {
                    "[Conflux] "
                } else {
                    "[Mux] "
                };
                let title = format!("{owner_tag}#{} {}", p.pane_id, p.title);
                entries.push(PaletteEntry {
                    category: PaletteCategory::Session,
                    title,
                    keywords: format!("mux session conflux pane {} {}", p.pane_id, p.domain_id),
                    shortcut: Some("Focus".into()),
                    target: PaletteTarget::FocusMuxPane(p.pane_id),
                });
            }
        }
        if let Ok(resp) = client.call(
            "domain.list",
            serde_json::json!({}),
            Duration::from_millis(250),
        ) && resp.ok
            && let Ok(list) = serde_json::from_value::<Vec<mica_mux::protocol::MicaDomainInfo>>(
                resp.result.unwrap_or_default(),
            )
        {
            domains = list;
        }
    } else {
        // Daemon not running yet: read local ~/.ssh/config fast (no subprocess spawn).
        for host in mica_mux::domain::ssh_config::discover_ssh_hosts() {
            let domain_id = format!("ssh:{}", host.alias);
            domains.push(mica_mux::protocol::MicaDomainInfo {
                domain_id,
                kind: mica_mux::protocol::MicaDomainKind::SshRaw,
                state: mica_mux::protocol::MicaDomainState::Disconnected,
                os: "linux".into(),
                path_style: mica_mux::protocol::MicaPathStyle::Posix,
                hostname: host.hostname.or(Some(host.alias)),
                rtt_ms: None,
                capabilities: mica_mux::protocol::MicaDomainCapabilities {
                    env_injection: false,
                    lossless_reconnect: false,
                    kitty_graphics: false,
                    process_inspect: false,
                },
            });
        }
    }

    // 2b) Discovered WSL & SSH Domains (#198): quick connect + reconnect entries.
    for d in domains {
        if d.domain_id == "local" {
            continue;
        }
        let kind_hint = match d.kind {
            mica_mux::protocol::MicaDomainKind::Wsl => "wsl",
            mica_mux::protocol::MicaDomainKind::SshMux => "ssh mux",
            mica_mux::protocol::MicaDomainKind::SshRaw => "raw ssh",
            mica_mux::protocol::MicaDomainKind::Local => "local",
        };
        let state_hint = match d.state {
            mica_mux::protocol::MicaDomainState::Connected => "connected",
            mica_mux::protocol::MicaDomainState::Reconnecting => "reconnecting",
            mica_mux::protocol::MicaDomainState::Disconnected => "disconnected",
        };
        let rtt_suffix = d.rtt_ms.map(|ms| format!(" · {ms}ms")).unwrap_or_default();
        let host_label = d.hostname.as_deref().unwrap_or("");
        let title = if !host_label.is_empty() && !d.domain_id.ends_with(host_label) {
            format!(
                "Connect: {} ({host_label} · {state_hint}{rtt_suffix})",
                d.domain_id
            )
        } else {
            format!("Connect: {} ({state_hint}{rtt_suffix})", d.domain_id)
        };
        entries.push(PaletteEntry {
            category: PaletteCategory::Domain,
            title,
            keywords: format!(
                "domain remote connect {kind_hint} {} {host_label}",
                d.domain_id
            ),
            shortcut: Some("Open".into()),
            target: PaletteTarget::OpenDomain(d.domain_id.clone()),
        });
        entries.push(PaletteEntry {
            category: PaletteCategory::Domain,
            title: format!("Reconnect: {}", d.domain_id),
            keywords: format!("domain reconnect {kind_hint} {} {host_label}", d.domain_id),
            shortcut: Some("Retry".into()),
            target: PaletteTarget::ReconnectDomain(d.domain_id),
        });
    }

    entries
}

/// 把后台抓取的远端条目插到内置动作与本地标签之后、Profile/Theme 之前
/// (与旧同步 collect_entries 的顺序一致;远端非空才重排)。
fn compose_entries(local: Vec<PaletteEntry>, remote: Vec<PaletteEntry>) -> Vec<PaletteEntry> {
    if remote.is_empty() {
        return local;
    }
    let at = local
        .iter()
        .rposition(|e| {
            matches!(
                e.category,
                PaletteCategory::Session | PaletteCategory::Action
            )
        })
        .map_or(local.len(), |i| i + 1);
    let mut entries = local;
    let mut remote = remote;
    let tail = entries.split_off(at);
    entries.append(&mut remote);
    entries.extend(tail);
    entries
}

/// 面板每次打开后台补抓一次 mux/Domain 条目(代号递增,迟到的旧结果
/// 由 [`apply_pending_remote`] 丢弃);完成后 WM_APP_RENDER 唤醒 UI 线程。
fn spawn_remote_refresh() {
    let epoch = REMOTE_GEN.get().wrapping_add(1);
    REMOTE_GEN.set(epoch);
    // 本地 pane 快照:后台线程不可触 UI 线程 TLS(TABS),去重集合带入
    let seen: HashSet<u64> = TABS.with(|tabs| {
        tabs.borrow()
            .iter()
            .flat_map(|tab| tab.panes.iter().map(|p| p.id))
            .collect()
    });
    let _ = std::thread::Builder::new()
        .name("palette-remote-entries".into())
        .spawn(move || {
            let entries = collect_remote_entries(&seen);
            if let Ok(mut pending) = REMOTE_PENDING.lock() {
                *pending = Some((epoch, entries));
            }
            // SAFETY: 目标本线程窗口(tabs.rs 关闭路径同款取用 + PostMessageW)
            if let Some(raw) = SHARED_HWND
                .with(|s| s.borrow().clone())
                .and_then(|slot| *slot.lock().unwrap_or_else(|e| e.into_inner()))
            {
                unsafe {
                    let _ = PostMessageW(
                        Some(HWND(raw as *mut std::ffi::c_void)),
                        WM_APP_RENDER,
                        WPARAM(0),
                        LPARAM(0),
                    );
                }
            }
        });
}

/// 重设面板条目但保留已输入的查询:`open_with` 会清空查询/选中,逐字
/// 重推触发同款 refilter(选中复位首项——抓取窗口内用户已方向键选中
/// 的场景罕见,可接受的取舍)。
fn apply_entries_preserving_query(st: &mut PaletteState, entries: Vec<PaletteEntry>) {
    let query = st.query.clone();
    st.open_with(entries);
    for ch in query.chars() {
        st.push_char(ch);
    }
}

/// F10-06:后台抓取结果在本帧开头合入(draw_frame → build_overlay 消费
/// REMOTE_PENDING);代号不匹配(迟到)或面板已关的过期结果直接丢弃。
fn apply_pending_remote() {
    let fresh = REMOTE_PENDING.lock().ok().and_then(|mut p| p.take());
    let Some((epoch, remote)) = fresh else {
        return;
    };
    if epoch != REMOTE_GEN.get() || !is_open() {
        return;
    }
    // 缓存同时刷新:下次打开即刻可见(仍是后台线程写入,UI 线程只读克隆)
    if let Ok(mut cache) = REMOTE_CACHE.lock() {
        *cache = remote.clone();
    }
    PALETTE_STATE.with(|s| {
        apply_entries_preserving_query(&mut s.borrow_mut(), open_entries_with(remote));
    });
}

/// Handle `WM_KEYDOWN` while the Command Palette is open. Returns `true` when consumed.
pub(super) fn handle_key(vk: u32, hwnd: HWND) -> bool {
    if !is_open() {
        return false;
    }
    // Allow Ctrl+Shift+P (or configured CommandPalette keybind) to toggle closed.
    let mods = current_mods();
    if let Some(trigger_key) = vk_to_trigger(vk)
        && KEYMAP.with(|k| k.borrow().lookup(mods, trigger_key))
            == Some(mica_core::keymap::Action::CommandPalette)
    {
        close();
        if (0x30..=0x5A).contains(&vk) {
            KEYMAP_ATE_CHAR.set(true);
        }
        draw_frame();
        return true;
    }

    match vk {
        0x1B => {
            // VK_ESCAPE
            close();
            draw_frame();
            true
        }
        0x26 => {
            // VK_UP
            PALETTE_STATE.with(|s| s.borrow_mut().move_selection(-1, MAX_VISIBLE_ROWS));
            draw_frame();
            true
        }
        0x28 => {
            // VK_DOWN
            PALETTE_STATE.with(|s| s.borrow_mut().move_selection(1, MAX_VISIBLE_ROWS));
            draw_frame();
            true
        }
        0x09 => {
            // VK_TAB
            let delta = if mods.shift { -1 } else { 1 };
            PALETTE_STATE.with(|s| s.borrow_mut().move_selection(delta, MAX_VISIBLE_ROWS));
            draw_frame();
            true
        }
        0x08 => {
            // VK_BACK
            PALETTE_STATE.with(|s| s.borrow_mut().pop_char());
            draw_frame();
            true
        }
        0x0D => {
            // VK_RETURN
            let target =
                PALETTE_STATE.with(|s| s.borrow().selected_entry().map(|e| e.target.clone()));
            close();
            if let Some(target) = target {
                execute_target(target, hwnd);
            }
            draw_frame();
            true
        }
        _ => {
            if mods.ctrl && !mods.alt && !mods.shift && vk == 'P' as u32 {
                PALETTE_STATE.with(|s| s.borrow_mut().move_selection(-1, MAX_VISIBLE_ROWS));
                KEYMAP_ATE_CHAR.set(true);
                draw_frame();
                return true;
            }
            if mods.ctrl && !mods.alt && !mods.shift && vk == 'N' as u32 {
                PALETTE_STATE.with(|s| s.borrow_mut().move_selection(1, MAX_VISIBLE_ROWS));
                KEYMAP_ATE_CHAR.set(true);
                draw_frame();
                return true;
            }
            // Swallow all non-character keys while palette is open so terminal never receives them.
            false
        }
    }
}

/// Handle `WM_CHAR` while the Command Palette is open. Always consumes input when open.
pub(super) fn handle_char(ch: char) -> bool {
    if !is_open() {
        return false;
    }
    if !ch.is_control() {
        PALETTE_STATE.with(|s| s.borrow_mut().push_char(ch));
        draw_frame();
    }
    true
}

fn execute_target(target: PaletteTarget, hwnd: HWND) {
    match target {
        PaletteTarget::Action(action) => {
            execute_action(action, hwnd);
        }
        PaletteTarget::SwitchTab { tab_index, pane_id } => {
            switch_tab(tab_index);
            if let Some(pid) = pane_id {
                TABS.with(|tabs| {
                    if let Some(tab) = tabs.borrow_mut().get_mut(tab_index)
                        && let Some(pos) = tab.panes.iter().position(|p| p.id == pid)
                    {
                        tab.focused = pos;
                        for p in &mut tab.panes {
                            p.terminal.force_full = true;
                        }
                    }
                });
            }
        }
        PaletteTarget::FocusMuxPane(pane_id) => {
            let _ = std::thread::Builder::new()
                .name("palette-focus-mux-pane".into())
                .spawn(move || {
                    let ctl_ep = mica_mux::endpoint::ctl_endpoint();
                    if let Ok(mut client) = mica_mux::client::MuxClient::connect(&ctl_ep) {
                        let _ = client.hello("mica-palette", false);
                        let _ = client.call(
                            "pane.focus",
                            serde_json::json!({ "pane_id": pane_id, "attach_gui": true }),
                            Duration::from_secs(3),
                        );
                    }
                });
        }
        PaletteTarget::OpenDomain(domain_id) => {
            // Run SSH/WSL probe + spawn off the Win32 UI thread so probing never stalls frames.
            let _ = std::thread::Builder::new()
                .name("palette-open-domain".into())
                .spawn(move || {
                    let Some(mut client) = connect_or_start_mux_for_palette() else {
                        return;
                    };
                    if let Ok(resp) = client.call(
                        "pane.spawn",
                        serde_json::json!({ "domain_id": domain_id, "mode": "tab" }),
                        Duration::from_secs(20),
                    ) && resp.ok
                        && let Some(pane_id) = resp
                            .result
                            .as_ref()
                            .and_then(|v| v.get("pane_id"))
                            .and_then(|v| v.as_u64())
                    {
                        let _ = client.call(
                            "pane.focus",
                            serde_json::json!({ "pane_id": pane_id, "attach_gui": true }),
                            Duration::from_secs(5),
                        );
                    }
                });
        }
        PaletteTarget::ReconnectDomain(domain_id) => {
            let _ = std::thread::Builder::new()
                .name("palette-reconnect-domain".into())
                .spawn(move || {
                    let Some(mut client) = connect_or_start_mux_for_palette() else {
                        return;
                    };
                    let _ = client.call(
                        "domain.reconnect",
                        serde_json::json!({ "domain_id": domain_id }),
                        Duration::from_secs(20),
                    );
                });
        }
        PaletteTarget::OpenProfile(name) => {
            let cwd = active_reported_cwd();
            unsafe {
                let _ = start_tab_with_profile(hwnd, Some(&name), cwd.as_deref());
            }
        }
        PaletteTarget::ApplyTheme(name) => {
            if let Ok(settings) = mica_core::config::settings::resolve(&format!("theme = {name}\n"))
            {
                let pal = settings.palette;
                CURRENT_PALETTE.with(|p| *p.borrow_mut() = pal);
                TABS.with(|tabs| {
                    for tab in tabs.borrow_mut().iter_mut() {
                        for pane in &mut tab.panes {
                            pane.terminal.palette = pal;
                            pane.terminal.term.set_palette(&pal);
                            pane.terminal.force_full = true;
                        }
                    }
                });
                GPU.with(|g| {
                    if let Some(gpu) = g.borrow_mut().as_mut() {
                        gpu.renderer.set_clear_color(&pal);
                    }
                });
                apply_theme_chrome(hwnd, &pal);
            }
        }
    }
}

fn connect_or_start_mux_for_palette() -> Option<mica_mux::client::MuxClient> {
    let ctl_ep = mica_mux::endpoint::ctl_endpoint();
    if !mica_mux::transport::probe_running(&ctl_ep)
        && let Ok(exe) = std::env::current_exe()
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let _ = std::process::Command::new(exe)
            .args(["mux", "start", "--daemon"])
            .creation_flags(CREATE_NO_WINDOW)
            .spawn();
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while std::time::Instant::now() < deadline {
            if mica_mux::transport::probe_running(&ctl_ep) {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }
    let mut client = mica_mux::client::MuxClient::connect(&ctl_ep).ok()?;
    client.hello("mica-palette", false).ok()?;
    Some(client)
}

pub(super) fn build_overlay(
    viewport_w: f32,
    viewport_h: f32,
    strip_h: f32,
    dpi_scale: f32,
    palette: &Palette,
    router: &mut DwriteRouter,
    metrics: &FontMetrics,
) -> Vec<CellInstance> {
    if !is_open() {
        return Vec::new();
    }
    // F10-06:后台抓取结果在本帧开头合入(再走 open_with + 查询还原,
    // 无需新消息号;frame 随后照常读取最新条目)
    apply_pending_remote();
    PALETTE_STATE.with(|s| {
        let st = s.borrow();
        let vis = st.visible_rows(MAX_VISIBLE_ROWS);
        let rows: Vec<PaletteRowView<'_>> = vis
            .iter()
            .map(|(entry, selected)| PaletteRowView {
                category: entry.category.tag(),
                title: entry.title.as_str(),
                shortcut: entry.shortcut.as_deref(),
                selected: *selected,
            })
            .collect();
        let view = PaletteOverlayView {
            query: st.query.as_str(),
            total_matches: st.total_matches(),
            rows: &rows,
        };
        build_command_palette(
            viewport_w, viewport_h, strip_h, dpi_scale, palette, router, metrics, &view,
        )
    })
}

#[cfg(test)]
mod palette_async_tests {
    use super::*;

    fn entry(category: PaletteCategory, title: &str) -> PaletteEntry {
        PaletteEntry {
            category,
            title: title.to_string(),
            keywords: String::new(),
            shortcut: None,
            target: PaletteTarget::OpenDomain("local".into()),
        }
    }

    /// F10-06 回归:后台化不改变面板排序——远端条目(_mux/Domain)插入
    /// 位次与旧同步 collect_entries 一致:内置动作 → 本地标签 → 远端 →
    /// Profile → Theme;无本地标签时紧跟内置动作段。
    #[test]
    fn compose_entries_keeps_legacy_ordering() {
        let local = vec![
            entry(PaletteCategory::Action, "New Tab"),
            entry(PaletteCategory::Session, "Tab 1"),
            entry(PaletteCategory::Profile, "New Tab: pwsh"),
            entry(PaletteCategory::Theme, "Theme: dark"),
        ];
        let got = compose_entries(
            local,
            vec![
                entry(PaletteCategory::Session, "[Mux]#7 build"),
                entry(PaletteCategory::Domain, "Connect: ssh:host"),
            ],
        );
        let titles: Vec<&str> = got.iter().map(|e| e.title.as_str()).collect();
        assert_eq!(
            titles,
            vec![
                "New Tab",
                "Tab 1",
                "[Mux]#7 build",
                "Connect: ssh:host",
                "New Tab: pwsh",
                "Theme: dark",
            ]
        );
        let got = compose_entries(
            vec![entry(PaletteCategory::Action, "New Tab")],
            vec![entry(PaletteCategory::Domain, "Connect: ssh:host")],
        );
        assert_eq!(got[1].title, "Connect: ssh:host");
        assert_eq!(
            compose_entries(vec![entry(PaletteCategory::Action, "A")], vec![]).len(),
            1
        );
    }

    /// F10-06 回归:抓取完成合入不丢用户已键入的查询(打开 → 后台抓取
    /// 期间继续输入是常态路径),且新条目参与查询过滤。
    #[test]
    fn remote_merge_preserves_active_query() {
        let mut st = PaletteState::default();
        st.open_with(vec![entry(PaletteCategory::Action, "Toggle Pane Zoom")]);
        st.push_char('z');
        assert_eq!(st.query, "z");
        assert!(st.total_matches() >= 1);

        apply_entries_preserving_query(
            &mut st,
            vec![
                entry(PaletteCategory::Action, "Toggle Pane Zoom"),
                entry(PaletteCategory::Session, "[Mux]#7 build"),
            ],
        );
        assert_eq!(st.query, "z", "合入后查询必须保留");
        assert!(st.total_matches() >= 1, "查询过滤在合入后仍生效");

        // 远端条目按查询可被检索(合入即参与匹配)
        let mut st2 = PaletteState::default();
        apply_entries_preserving_query(
            &mut st2,
            vec![
                entry(PaletteCategory::Action, "Toggle Pane Zoom"),
                entry(PaletteCategory::Session, "[Mux]#7 build"),
            ],
        );
        st2.push_char('b');
        let vis: Vec<String> = st2
            .visible_rows(10)
            .into_iter()
            .map(|(e, _)| e.title.clone())
            .collect();
        assert!(
            vis.iter().any(|t| t.contains("[Mux]#7 build")),
            "远端条目必须参与查询: {vis:?}"
        );
    }
}
