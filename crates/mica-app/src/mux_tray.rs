//! Native Windows system tray host (`Shell_NotifyIconW`) and anti-mistake shutdown guard
//! for `mica-mux` (#194 / #210).
//!
//! Strictly isolated inside `mica-app` so `crates/mica-mux` remains 100% GUI-free and
//! cross-platform compilable for Linux/macOS remote hosts (#198).

#![allow(unsafe_op_in_unsafe_fn)]

use std::cell::RefCell;

use mica_core::ipc::{BadgeState, PromptState};
use mica_mux::protocol::{MicaPaneInfo, MicaPaneOwner};
use mica_mux::server::RunningServer;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Shell::{
    NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY, NOTIFYICONDATAW,
    Shell_NotifyIconW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu, DestroyWindow,
    DispatchMessageW, GetCursorPos, GetMessageW, IDI_APPLICATION, IDNO, IDYES, KillTimer,
    LoadIconW, MB_DEFBUTTON3, MB_ICONWARNING, MB_YESNOCANCEL, MF_GRAYED, MF_SEPARATOR, MF_STRING,
    MessageBoxW, PostQuitMessage, RegisterClassW, RegisterWindowMessageW, SetForegroundWindow,
    SetTimer, TPM_BOTTOMALIGN, TPM_RETURNCMD, TPM_RIGHTBUTTON, TrackPopupMenu, TranslateMessage,
    WM_APP, WM_CONTEXTMENU, WM_DESTROY, WM_LBUTTONDBLCLK, WM_RBUTTONUP, WM_TIMER, WNDCLASSW,
    WS_POPUP,
};
use windows::core::{HSTRING, PCWSTR, w};

const WM_TRAY_CALLBACK: u32 = WM_APP + 41;
const TRAY_TIMER_ID: usize = 1;
const TRAY_UID: u32 = 1;
const GRACEFUL_KILL_MS: u64 = 2000;

const CMD_OPEN_WINDOW: usize = 1001;
const CMD_CLOSE_NON_CONFLUX: usize = 1002;
const CMD_KILL_ALL: usize = 1003;
const CMD_PANE_BASE: usize = 2000;
const MAX_MENU_ITEMS_PER_GROUP: usize = 12;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TrayPaneItem {
    pub pane_id: u64,
    pub title: String,
    pub is_conflux: bool,
    pub is_busy: bool,
    pub state_label: &'static str,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TraySummary {
    pub conflux_panes: Vec<TrayPaneItem>,
    pub user_panes: Vec<TrayPaneItem>,
    pub active_busy_count: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum KillDecision {
    Cancel,
    CloseNonConflux,
    KillAll,
}

impl TraySummary {
    pub(crate) fn from_panes(panes: &[MicaPaneInfo]) -> Self {
        let mut conflux_panes = Vec::new();
        let mut user_panes = Vec::new();
        let mut active_busy_count = 0usize;

        for p in panes {
            let badge_state = p
                .badge
                .as_ref()
                .map(|b| b.state)
                .unwrap_or(BadgeState::None);
            let is_busy = matches!(badge_state, BadgeState::Running | BadgeState::Attention)
                || p.prompt_state == PromptState::Running;
            if is_busy {
                active_busy_count += 1;
            }
            let state_label = match badge_state {
                BadgeState::Attention => "待处理",
                BadgeState::Running => "运行中",
                _ if p.prompt_state == PromptState::Running => "运行中",
                _ => "空闲",
            };
            let title = if p.title.trim().is_empty() {
                format!("pane #{}", p.pane_id)
            } else {
                p.title.chars().take(42).collect()
            };
            let item = TrayPaneItem {
                pane_id: p.pane_id,
                title,
                is_conflux: p.owner == MicaPaneOwner::Conflux,
                is_busy,
                state_label,
            };
            if item.is_conflux {
                conflux_panes.push(item);
            } else {
                user_panes.push(item);
            }
        }

        Self {
            conflux_panes,
            user_panes,
            active_busy_count,
        }
    }

    pub(crate) fn total_panes(&self) -> usize {
        self.conflux_panes.len() + self.user_panes.len()
    }

    /// Show tray icon whenever at least 1 background pane is alive.
    pub(crate) fn should_show_icon(&self) -> bool {
        self.total_panes() >= 1
    }

    /// Anti-mistake rule (#210 / spec §6.3): require confirmation whenever any Conflux-owned
    /// pane OR any `running` / `attention` pane would be terminated.
    pub(crate) fn requires_kill_confirmation(&self) -> bool {
        !self.conflux_panes.is_empty() || self.active_busy_count > 0
    }

    /// Tooltip bounded to fit Win32 `NOTIFYICONDATAW.szTip` (128 UTF-16 units including NUL).
    pub(crate) fn tooltip(&self) -> String {
        let total = self.total_panes();
        let cf = self.conflux_panes.len();
        let user = self.user_panes.len();
        let raw = if cf > 0 && user > 0 {
            format!("Mica Mux · {total} 个后台会话 ({cf} Conflux, {user} 普通)")
        } else if cf > 0 {
            format!("Mica Mux · {cf} 个 Conflux 后台会话")
        } else {
            format!("Mica Mux · {user} 个后台终端会话")
        };
        raw.chars().take(120).collect()
    }

    /// Confirmation message listing affected `[Conflux]` and busy sessions and explaining choices.
    pub(crate) fn kill_confirm_prompt(&self) -> String {
        let mut lines = vec![format!(
            "当前仍有 {} 个后台会话（{} 个 [Conflux]，{} 个运行/待处理中）：",
            self.total_panes(),
            self.conflux_panes.len(),
            self.active_busy_count,
        )];
        let affected = self
            .conflux_panes
            .iter()
            .chain(self.user_panes.iter().filter(|p| p.is_busy))
            .take(6);
        for item in affected {
            let tag = if item.is_conflux {
                "[Conflux]"
            } else {
                "[活跃]"
            };
            lines.push(format!(
                "  • {tag} #{} {} ({})",
                item.pane_id, item.title, item.state_label
            ));
        }
        lines.push(String::new());
        lines.push("• 点击「是(Y)」：全部终止（先发 SIGINT 宽限 2s 后退出）".into());
        lines.push("• 点击「否(N)」：仅关闭非 Conflux 普通终端，保留 Conflux 会话".into());
        lines.push("• 点击「取消」：保持所有后台会话继续运行".into());
        lines.join("\n")
    }
}

pub(crate) fn resolve_kill_dialog(msgbox_result: i32) -> KillDecision {
    if msgbox_result == IDYES.0 {
        KillDecision::KillAll
    } else if msgbox_result == IDNO.0 {
        KillDecision::CloseNonConflux
    } else {
        KillDecision::Cancel
    }
}

struct TrayHostState {
    server: RunningServer,
    icon_added: bool,
    last_tooltip: String,
    taskbar_created_msg: u32,
}

thread_local! {
    static TRAY_STATE: RefCell<Option<TrayHostState>> = const { RefCell::new(None) };
}

/// Run the native Win32 tray message loop alongside a live `mica-mux` server until shutdown
/// or 30s zero-pane auto-exit. Set `MICA_MUX_NO_TRAY=1` to run headless without a tray icon.
pub(crate) fn run_with_tray(server: RunningServer) {
    if std::env::var_os("MICA_MUX_NO_TRAY").is_some() {
        server.wait();
        return;
    }

    let taskbar_created_msg = unsafe { RegisterWindowMessageW(w!("TaskbarCreated")) };
    TRAY_STATE.with(|cell| {
        *cell.borrow_mut() = Some(TrayHostState {
            server,
            icon_added: false,
            last_tooltip: String::new(),
            taskbar_created_msg,
        });
    });

    unsafe {
        let hinstance = GetModuleHandleW(None).unwrap_or_default();
        let class_name = w!("MicaMuxTrayHost");
        let wc = WNDCLASSW {
            lpfnWndProc: Some(tray_wndproc),
            hInstance: hinstance.into(),
            lpszClassName: class_name,
            ..Default::default()
        };
        let _ = RegisterClassW(&wc);
        let hwnd = match CreateWindowExW(
            Default::default(),
            class_name,
            w!("Mica Mux Tray"),
            WS_POPUP,
            0,
            0,
            0,
            0,
            None,
            None,
            Some(hinstance.into()),
            None,
        ) {
            Ok(h) => h,
            Err(_) => {
                if let Some(st) = TRAY_STATE.with(|c| c.borrow_mut().take()) {
                    st.server.wait();
                }
                return;
            }
        };

        let _ = SetTimer(Some(hwnd), TRAY_TIMER_ID, 500, None);
        sync_tray_icon(hwnd);

        let mut msg = std::mem::zeroed();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        let _ = KillTimer(Some(hwnd), TRAY_TIMER_ID);
        remove_tray_icon(hwnd);
        let _ = DestroyWindow(hwnd);
    }

    if let Some(mut st) = TRAY_STATE.with(|c| c.borrow_mut().take()) {
        if !st.server.is_stopped() {
            st.server.shutdown_graceful(GRACEFUL_KILL_MS);
        } else {
            st.server.wait();
        }
    }
}

unsafe fn build_nid(hwnd: HWND, tip: &str) -> NOTIFYICONDATAW {
    let hinstance = GetModuleHandleW(None).unwrap_or_default();
    let icon = LoadIconW(
        Some(hinstance.into()),
        PCWSTR::from_raw(std::ptr::without_provenance(1)),
    )
    .or_else(|_| LoadIconW(None, IDI_APPLICATION))
    .unwrap_or_default();
    let mut nid = NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: TRAY_UID,
        uFlags: NIF_MESSAGE | NIF_ICON | NIF_TIP,
        uCallbackMessage: WM_TRAY_CALLBACK,
        hIcon: icon,
        ..Default::default()
    };
    let encoded: Vec<u16> = tip.encode_utf16().take(127).collect();
    for (dst, &src) in nid.szTip.iter_mut().zip(encoded.iter()) {
        *dst = src;
    }
    nid
}

unsafe fn remove_tray_icon(hwnd: HWND) {
    let should_remove = TRAY_STATE.with(|cell| {
        if let Some(st) = cell.borrow_mut().as_mut()
            && st.icon_added
        {
            st.icon_added = false;
            return true;
        }
        false
    });
    if should_remove {
        let nid = NOTIFYICONDATAW {
            cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: hwnd,
            uID: TRAY_UID,
            ..Default::default()
        };
        let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
    }
}

unsafe fn sync_tray_icon(hwnd: HWND) {
    let mut stopped = false;
    let mut desired: Option<(bool, String)> = None;

    TRAY_STATE.with(|cell| {
        let mut guard = cell.borrow_mut();
        let Some(st) = guard.as_mut() else {
            stopped = true;
            return;
        };
        if st.server.is_stopped() {
            stopped = true;
            return;
        }
        let summary = TraySummary::from_panes(&st.server.list_panes());
        if summary.should_show_icon() {
            let tip = summary.tooltip();
            if !st.icon_added || st.last_tooltip != tip {
                let is_add = !st.icon_added;
                st.icon_added = true;
                st.last_tooltip = tip.clone();
                desired = Some((is_add, tip));
            }
        } else if st.icon_added {
            st.icon_added = false;
            st.last_tooltip.clear();
            desired = Some((false, String::new()));
        }
    });

    if stopped {
        remove_tray_icon(hwnd);
        PostQuitMessage(0);
        return;
    }

    if let Some((is_add, tip)) = desired {
        if tip.is_empty() {
            let nid = NOTIFYICONDATAW {
                cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
                hWnd: hwnd,
                uID: TRAY_UID,
                ..Default::default()
            };
            let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
        } else {
            let nid = build_nid(hwnd, &tip);
            let _ = Shell_NotifyIconW(if is_add { NIM_ADD } else { NIM_MODIFY }, &nid);
        }
    }
}

unsafe fn show_context_menu(hwnd: HWND) {
    let panes = TRAY_STATE.with(|cell| {
        cell.borrow()
            .as_ref()
            .map(|st| st.server.list_panes())
            .unwrap_or_default()
    });
    let summary = TraySummary::from_panes(&panes);

    let Ok(hmenu) = CreatePopupMenu() else {
        return;
    };
    let mut pane_cmd_map: Vec<(usize, u64)> = Vec::new();
    let mut next_pane_cmd = CMD_PANE_BASE;

    let header = HSTRING::from(format!("Mica Mux · {} 个活跃会话", summary.total_panes()));
    let _ = AppendMenuW(hmenu, MF_STRING | MF_GRAYED, 0, &header);
    let _ = AppendMenuW(hmenu, MF_SEPARATOR, 0, None);

    if !summary.conflux_panes.is_empty() {
        let lbl = HSTRING::from(format!("[Conflux] ({})", summary.conflux_panes.len()));
        let _ = AppendMenuW(hmenu, MF_STRING | MF_GRAYED, 0, &lbl);
        for item in summary.conflux_panes.iter().take(MAX_MENU_ITEMS_PER_GROUP) {
            let cmd = next_pane_cmd;
            next_pane_cmd += 1;
            pane_cmd_map.push((cmd, item.pane_id));
            let text = HSTRING::from(format!(
                "  ● #{} {} ({})",
                item.pane_id, item.title, item.state_label
            ));
            let _ = AppendMenuW(hmenu, MF_STRING, cmd, &text);
        }
        let _ = AppendMenuW(hmenu, MF_SEPARATOR, 0, None);
    }

    if !summary.user_panes.is_empty() {
        let lbl = HSTRING::from(format!("普通终端 ({})", summary.user_panes.len()));
        let _ = AppendMenuW(hmenu, MF_STRING | MF_GRAYED, 0, &lbl);
        for item in summary.user_panes.iter().take(MAX_MENU_ITEMS_PER_GROUP) {
            let cmd = next_pane_cmd;
            next_pane_cmd += 1;
            pane_cmd_map.push((cmd, item.pane_id));
            let text = HSTRING::from(format!(
                "  ○ #{} {} ({})",
                item.pane_id, item.title, item.state_label
            ));
            let _ = AppendMenuW(hmenu, MF_STRING, cmd, &text);
        }
        let _ = AppendMenuW(hmenu, MF_SEPARATOR, 0, None);
    }

    let _ = AppendMenuW(
        hmenu,
        MF_STRING,
        CMD_OPEN_WINDOW,
        w!("打开 / 唤起 Mica 窗口"),
    );
    let close_non_cf_lbl = HSTRING::from(format!(
        "仅关闭非 Conflux 终端 ({})",
        summary.user_panes.len()
    ));
    let non_cf_flags = if summary.user_panes.is_empty() {
        MF_STRING | MF_GRAYED
    } else {
        MF_STRING
    };
    let _ = AppendMenuW(
        hmenu,
        non_cf_flags,
        CMD_CLOSE_NON_CONFLUX,
        &close_non_cf_lbl,
    );
    let _ = AppendMenuW(
        hmenu,
        MF_STRING,
        CMD_KILL_ALL,
        w!("彻底退出 (终止全部后台会话)"),
    );

    let mut pt = POINT::default();
    let _ = GetCursorPos(&mut pt);
    let _ = SetForegroundWindow(hwnd);
    let chosen = TrackPopupMenu(
        hmenu,
        TPM_RETURNCMD | TPM_RIGHTBUTTON | TPM_BOTTOMALIGN,
        pt.x,
        pt.y,
        Some(0),
        hwnd,
        None,
    );
    let _ = DestroyMenu(hmenu);

    let cmd_id = chosen.0 as usize;
    if cmd_id == 0 {
        return;
    }

    if cmd_id == CMD_OPEN_WINDOW {
        TRAY_STATE.with(|cell| {
            if let Some(st) = cell.borrow().as_ref() {
                let _ = st.server.focus_or_launch_gui(None);
            }
        });
    } else if cmd_id == CMD_CLOSE_NON_CONFLUX {
        TRAY_STATE.with(|cell| {
            if let Some(st) = cell.borrow().as_ref() {
                st.server.close_non_conflux_panes();
            }
        });
        sync_tray_icon(hwnd);
    } else if cmd_id == CMD_KILL_ALL {
        let decision = if summary.requires_kill_confirmation() {
            let prompt = HSTRING::from(summary.kill_confirm_prompt());
            let title = w!("Mica Mux · 确认终止后台会话");
            let ret = MessageBoxW(
                Some(hwnd),
                &prompt,
                title,
                MB_YESNOCANCEL | MB_ICONWARNING | MB_DEFBUTTON3,
            );
            resolve_kill_dialog(ret.0)
        } else {
            KillDecision::KillAll
        };
        match decision {
            KillDecision::KillAll => {
                remove_tray_icon(hwnd);
                TRAY_STATE.with(|cell| {
                    if let Some(st) = cell.borrow_mut().as_mut() {
                        st.server.shutdown_graceful(GRACEFUL_KILL_MS);
                    }
                });
                PostQuitMessage(0);
            }
            KillDecision::CloseNonConflux => {
                TRAY_STATE.with(|cell| {
                    if let Some(st) = cell.borrow().as_ref() {
                        st.server.close_non_conflux_panes();
                    }
                });
                sync_tray_icon(hwnd);
            }
            KillDecision::Cancel => {}
        }
    } else if let Some(&(_, pane_id)) = pane_cmd_map.iter().find(|&&(c, _)| c == cmd_id) {
        TRAY_STATE.with(|cell| {
            if let Some(st) = cell.borrow().as_ref() {
                let _ = st.server.focus_or_launch_gui(Some(pane_id));
            }
        });
    }
}

unsafe extern "system" fn tray_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let taskbar_msg = TRAY_STATE.with(|c| c.borrow().as_ref().map(|s| s.taskbar_created_msg));
    if taskbar_msg.is_some_and(|tm| tm != 0 && msg == tm) {
        // Explorer restarted: force re-adding tray icon on next sync.
        TRAY_STATE.with(|cell| {
            if let Some(st) = cell.borrow_mut().as_mut() {
                st.icon_added = false;
            }
        });
        unsafe { sync_tray_icon(hwnd) };
        return LRESULT(0);
    }

    match msg {
        WM_TIMER if wparam.0 == TRAY_TIMER_ID => {
            unsafe { sync_tray_icon(hwnd) };
            LRESULT(0)
        }
        WM_TRAY_CALLBACK => {
            let ev = (lparam.0 & 0xFFFF) as u32;
            match ev {
                WM_LBUTTONDBLCLK => {
                    TRAY_STATE.with(|cell| {
                        if let Some(st) = cell.borrow().as_ref() {
                            let _ = st.server.focus_or_launch_gui(None);
                        }
                    });
                }
                WM_RBUTTONUP | WM_CONTEXTMENU => {
                    unsafe { show_context_menu(hwnd) };
                }
                _ => {}
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            unsafe { remove_tray_icon(hwnd) };
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mica_core::ipc::PaneBadge;
    use mica_mux::protocol::{MicaDomainKind, MicaDomainState, MicaPathStyle};

    fn fake_pane(
        pane_id: u64,
        owner: MicaPaneOwner,
        title: &str,
        badge: Option<BadgeState>,
        prompt: PromptState,
    ) -> MicaPaneInfo {
        MicaPaneInfo {
            pane_id,
            domain_id: "local".into(),
            domain_kind: MicaDomainKind::Local,
            domain_state: MicaDomainState::Connected,
            path_style: MicaPathStyle::Windows,
            gui_attached: false,
            window_id: None,
            tab_index: None,
            workspace_group: None,
            owner,
            metadata: Default::default(),
            pid: Some(1234),
            foreground_process: None,
            cwd: None,
            host_mapped_cwd: None,
            title: title.into(),
            is_active: false,
            is_focused: false,
            is_quick_terminal: false,
            prompt_state: prompt,
            last_exit_code: None,
            badge: badge.map(|s| PaneBadge::new(s, None, false)),
            progress: None,
        }
    }

    #[test]
    fn tray_summary_groups_conflux_and_gates_kill_confirmation() {
        // 0 panes -> no icon, no confirmation
        let empty = TraySummary::from_panes(&[]);
        assert!(!empty.should_show_icon());
        assert!(!empty.requires_kill_confirmation());

        // Idle user pane only -> show icon, no confirmation needed
        let idle_user = TraySummary::from_panes(&[fake_pane(
            1,
            MicaPaneOwner::User,
            "pwsh",
            None,
            PromptState::Idle,
        )]);
        assert!(idle_user.should_show_icon());
        assert!(!idle_user.requires_kill_confirmation());

        // Busy user pane (running) -> requires confirmation
        let busy_user = TraySummary::from_panes(&[fake_pane(
            2,
            MicaPaneOwner::User,
            "cargo build",
            Some(BadgeState::Running),
            PromptState::Running,
        )]);
        assert!(busy_user.requires_kill_confirmation());
        assert_eq!(busy_user.active_busy_count, 1);

        // Conflux pane + user pane -> grouped, requires confirmation, prompt lists Conflux
        let mixed = TraySummary::from_panes(&[
            fake_pane(
                3,
                MicaPaneOwner::Conflux,
                "claude-worker",
                Some(BadgeState::Attention),
                PromptState::Idle,
            ),
            fake_pane(4, MicaPaneOwner::User, "pwsh", None, PromptState::Idle),
        ]);
        assert_eq!(mixed.conflux_panes.len(), 1);
        assert_eq!(mixed.user_panes.len(), 1);
        assert!(mixed.requires_kill_confirmation());
        assert!(mixed.tooltip().contains("Conflux"));
        let prompt = mixed.kill_confirm_prompt();
        assert!(prompt.contains("[Conflux] #3 claude-worker"));
        assert!(prompt.contains("仅关闭非 Conflux"));
    }

    #[test]
    fn resolve_kill_dialog_maps_yes_no_cancel_safely() {
        assert_eq!(resolve_kill_dialog(IDYES.0), KillDecision::KillAll);
        assert_eq!(resolve_kill_dialog(IDNO.0), KillDecision::CloseNonConflux);
        assert_eq!(resolve_kill_dialog(2), KillDecision::Cancel);
        assert_eq!(resolve_kill_dialog(0), KillDecision::Cancel);
    }
}
