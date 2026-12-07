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
    let entries = collect_entries();
    PALETTE_STATE.with(|s| s.borrow_mut().open_with(entries));
    let _ = hwnd;
    draw_frame();
}

fn collect_entries() -> Vec<PaletteEntry> {
    let mut entries = KEYMAP.with(|k| builtin_action_entries(&k.borrow()));

    // 1) Local open tabs/panes in this window.
    let mut seen_pane_ids = HashSet::new();
    TABS.with(|tabs| {
        for (ti, tab) in tabs.borrow().iter().enumerate() {
            for pane in &tab.panes {
                seen_pane_ids.insert(pane.id);
                let title = if tab.panes.len() > 1 {
                    format!(
                        "Tab {}: {} · #{} {}",
                        ti + 1,
                        tab.title,
                        pane.id,
                        pretty_title(&pane.terminal.observed_title)
                    )
                } else {
                    format!("Tab {}: {}", ti + 1, tab.title)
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

    // 2) Live `mica-mux` background/Conflux panes (fast read-only probe, never spawns daemon).
    let ctl_ep = mica_mux::endpoint::ctl_endpoint();
    if mica_mux::transport::probe_running(&ctl_ep)
        && let Ok(mut client) = mica_mux::client::MuxClient::connect(&ctl_ep)
        && client.hello("mica-palette", false).is_ok()
        && let Ok(resp) = client.call(
            "pane.list",
            serde_json::json!({}),
            Duration::from_millis(250),
        )
        && resp.ok
        && let Ok(panes) = serde_json::from_value::<Vec<mica_mux::protocol::MicaPaneInfo>>(
            resp.result.unwrap_or_default(),
        )
    {
        for p in panes {
            if seen_pane_ids.contains(&p.pane_id) {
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

    entries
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
            let ctl_ep = mica_mux::endpoint::ctl_endpoint();
            if let Ok(mut client) = mica_mux::client::MuxClient::connect(&ctl_ep) {
                let _ = client.hello("mica-palette", false);
                let _ = client.call(
                    "pane.focus",
                    serde_json::json!({ "pane_id": pane_id, "attach_gui": true }),
                    Duration::from_secs(3),
                );
            }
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
