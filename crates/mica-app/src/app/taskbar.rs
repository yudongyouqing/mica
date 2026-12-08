//! Windows native taskbar progress bar synchronization (`ITaskbarList3`, #199).
//!
//! Translates aggregated `OSC 9;4` progress across the window's panes into
//! native Windows taskbar progress state & value, caching the last applied
//! state per UI thread so idle frames incur zero COM calls.

use std::cell::{Cell, RefCell};

use mica_core::protocol::sidecar::{OscProgress, OscProgressKind};
use windows::Win32::Foundation::HWND;
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
};
use windows::Win32::UI::Shell::{
    ITaskbarList3, TBPF_ERROR, TBPF_INDETERMINATE, TBPF_NOPROGRESS, TBPF_NORMAL, TBPF_PAUSED,
    TaskbarList,
};

thread_local! {
    static TASKBAR_INIT_ATTEMPTED: Cell<bool> = const { Cell::new(false) };
    static TASKBAR_LIST: RefCell<Option<ITaskbarList3>> = const { RefCell::new(None) };
    static LAST_APPLIED: Cell<Option<OscProgress>> = const { Cell::new(None) };
}

fn progress_rank(kind: OscProgressKind) -> u8 {
    match kind {
        OscProgressKind::None => 0,
        OscProgressKind::Indeterminate => 1,
        OscProgressKind::Normal => 2,
        OscProgressKind::Paused => 3,
        OscProgressKind::Error => 4,
    }
}

/// Select the single highest-priority active progress state from a set of panes
/// (Error > Paused > Normal > Indeterminate > None; ties prefer the higher value).
pub(super) fn highest_progress<I>(items: I) -> Option<OscProgress>
where
    I: IntoIterator<Item = Option<OscProgress>>,
{
    items
        .into_iter()
        .flatten()
        .filter(|p| p.state != OscProgressKind::None)
        .max_by_key(|p| (progress_rank(p.state), p.value.unwrap_or(0)))
}

/// Aggregate window-level taskbar progress: prefers the active pane if it has
/// active progress (unless another pane reports `Error`), otherwise falls back
/// to the highest-priority active progress across all tabs.
pub(super) fn aggregate_window_progress<I>(
    active_pane: Option<OscProgress>,
    all_panes: I,
) -> Option<OscProgress>
where
    I: IntoIterator<Item = Option<OscProgress>>,
{
    let best_all = highest_progress(all_panes);
    if best_all.is_some_and(|p| p.state == OscProgressKind::Error) {
        return best_all;
    }
    if let Some(p) = active_pane.filter(|p| p.state != OscProgressKind::None) {
        return Some(p);
    }
    best_all
}

fn ensure_taskbar() -> Option<ITaskbarList3> {
    TASKBAR_LIST.with(|cell| {
        if let Some(existing) = cell.borrow().clone() {
            return Some(existing);
        }
        if TASKBAR_INIT_ATTEMPTED.replace(true) {
            return None;
        }
        // SAFETY: STA COM init (harmless if already initialized on this UI thread)
        // followed by standard shell `TaskbarList` COM instantiation.
        unsafe {
            let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
            let list: ITaskbarList3 =
                CoCreateInstance(&TaskbarList, None, CLSCTX_INPROC_SERVER).ok()?;
            list.HrInit().ok()?;
            *cell.borrow_mut() = Some(list.clone());
            Some(list)
        }
    })
}

/// Synchronize the native Windows taskbar progress indicator for `hwnd`.
/// No-op when `progress` matches the last applied value on this UI thread.
pub(super) fn sync_taskbar_progress(hwnd: HWND, progress: Option<OscProgress>) {
    let normalized = progress.filter(|p| p.state != OscProgressKind::None);
    if LAST_APPLIED.with(|last| last.get()) == normalized {
        return;
    }
    LAST_APPLIED.with(|last| last.set(normalized));
    let Some(tb) = ensure_taskbar() else {
        return;
    };
    // SAFETY: Standard Win32 `ITaskbarList3` progress calls on a valid UI-thread HWND.
    unsafe {
        match normalized {
            None => {
                let _ = tb.SetProgressState(hwnd, TBPF_NOPROGRESS);
            }
            Some(OscProgress {
                state: OscProgressKind::Indeterminate,
                ..
            }) => {
                let _ = tb.SetProgressState(hwnd, TBPF_INDETERMINATE);
            }
            Some(OscProgress {
                state: OscProgressKind::Normal,
                value,
            }) => {
                let _ = tb.SetProgressState(hwnd, TBPF_NORMAL);
                let _ = tb.SetProgressValue(hwnd, u64::from(value.unwrap_or(0).min(100)), 100);
            }
            Some(OscProgress {
                state: OscProgressKind::Paused,
                value,
            }) => {
                let _ = tb.SetProgressState(hwnd, TBPF_PAUSED);
                if let Some(v) = value {
                    let _ = tb.SetProgressValue(hwnd, u64::from(v.min(100)), 100);
                }
            }
            Some(OscProgress {
                state: OscProgressKind::Error,
                value,
            }) => {
                let _ = tb.SetProgressState(hwnd, TBPF_ERROR);
                let _ = tb.SetProgressValue(hwnd, u64::from(value.unwrap_or(100).min(100)), 100);
            }
            Some(OscProgress {
                state: OscProgressKind::None,
                ..
            }) => {
                let _ = tb.SetProgressState(hwnd, TBPF_NOPROGRESS);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aggregate_progress_prioritizes_error_then_active_pane_then_others() {
        let normal_40 = Some(OscProgress {
            state: OscProgressKind::Normal,
            value: Some(40),
        });
        let paused_70 = Some(OscProgress {
            state: OscProgressKind::Paused,
            value: Some(70),
        });
        let err_80 = Some(OscProgress {
            state: OscProgressKind::Error,
            value: Some(80),
        });
        let indet = Some(OscProgress {
            state: OscProgressKind::Indeterminate,
            value: None,
        });

        assert_eq!(aggregate_window_progress(None, [None, None]), None);
        assert_eq!(
            aggregate_window_progress(normal_40, [normal_40, paused_70]),
            normal_40
        );
        assert_eq!(
            aggregate_window_progress(normal_40, [normal_40, err_80]),
            err_80
        );
        assert_eq!(
            aggregate_window_progress(None, [indet, paused_70]),
            paused_70
        );
    }
}
