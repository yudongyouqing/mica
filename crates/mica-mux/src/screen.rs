//! Pure-text `ScreenFrame` builder for `pane.subscribe_screen` (#209).
//!
//! Uses `mica_core::surface::Surface::dump_text` as the single VT parser source of truth
//! (ANSI-stripped, soft-wrap joined, UTF-8 bounded) and computes `full` vs `append` frames.

use std::time::{Duration, Instant};

use mica_core::surface::Surface;

use crate::protocol::{
    DEFAULT_SCREEN_MAX_BYTES, DEFAULT_SCREEN_SCROLLBACK_LINES, DEFAULT_SCREEN_THROTTLE_MS,
    MIN_SCREEN_THROTTLE_MS, MicaScreenFrame, ScreenCursor, ScreenFrameMode,
};

#[derive(Debug, Clone)]
pub struct ScreenSubState {
    pub pane_id: u64,
    pub throttle: Duration,
    pub scrollback_lines: usize,
    pub max_bytes: usize,
    last_rev: u64,
    last_text: Option<String>,
    last_sent: Option<Instant>,
}

impl ScreenSubState {
    pub fn new(
        pane_id: u64,
        throttle_ms: Option<u64>,
        scrollback_lines: Option<usize>,
        max_bytes: Option<usize>,
    ) -> Self {
        let throttle_ms = throttle_ms
            .unwrap_or(DEFAULT_SCREEN_THROTTLE_MS)
            .max(MIN_SCREEN_THROTTLE_MS);
        Self {
            pane_id,
            throttle: Duration::from_millis(throttle_ms),
            scrollback_lines: scrollback_lines.unwrap_or(DEFAULT_SCREEN_SCROLLBACK_LINES),
            max_bytes: max_bytes
                .unwrap_or(DEFAULT_SCREEN_MAX_BYTES)
                .clamp(1024, DEFAULT_SCREEN_MAX_BYTES),
            last_rev: 0,
            last_text: None,
            last_sent: None,
        }
    }

    /// True if enough time has passed and `screen_rev` advanced since the last emitted frame.
    pub fn is_due(&self, current_rev: u64, now: Instant) -> bool {
        if self.last_sent.is_none() {
            return true;
        }
        if current_rev == self.last_rev {
            return false;
        }
        self.last_sent
            .is_none_or(|t| now.saturating_duration_since(t) >= self.throttle)
    }

    /// Build the next `MicaScreenFrame` from `surface`.
    /// First call always returns `Full`; subsequent calls emit `Append` when `text`
    /// is a pure line-aligned suffix extension of the previous snapshot, else `Full`.
    pub fn build_frame(
        &mut self,
        surface: &Surface,
        seq: u64,
        screen_rev: u64,
        now: Instant,
    ) -> MicaScreenFrame {
        let (hist, rows, grid) = surface.grid_dims();
        let total_lines = hist + rows;
        let max_lines = rows.saturating_add(self.scrollback_lines);
        let snap = surface.dump_text(max_lines, self.scrollback_lines > 0, self.max_bytes);
        let cur_pt = grid.cursor.point;
        let cursor = ScreenCursor {
            row: cur_pt.line.0.max(0) as usize,
            col: cur_pt.column.0,
            visible: surface.cursor_visible(),
        };

        let (mode, payload_text) = match &self.last_text {
            Some(prev) if !snap.truncated => compute_delta(prev, &snap.text),
            _ => (ScreenFrameMode::Full, snap.text.clone()),
        };

        self.last_rev = screen_rev;
        self.last_text = Some(snap.text);
        self.last_sent = Some(now);

        MicaScreenFrame {
            pane_id: self.pane_id,
            seq,
            screen_rev,
            mode,
            cols: snap.cols,
            rows: snap.rows,
            cursor,
            text: payload_text,
            total_lines,
            truncated: snap.truncated,
        }
    }
}

fn compute_delta(prev: &str, next: &str) -> (ScreenFrameMode, String) {
    // Trim trailing empty viewport lines so growing log output detects clean line-append deltas.
    let prev_trimmed = prev.trim_end_matches('\n');
    let next_trimmed = next.trim_end_matches('\n');
    if !prev_trimmed.is_empty()
        && next_trimmed.len() > prev_trimmed.len()
        && let Some(rest) = next_trimmed.strip_prefix(prev_trimmed)
        && rest.starts_with('\n')
    {
        return (
            ScreenFrameMode::Append,
            format!("{}\n", rest.trim_start_matches('\n')),
        );
    }
    (ScreenFrameMode::Full, next.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use mica_core::surface::ScreenSize;

    #[test]
    fn screen_sub_emits_full_then_append_then_full_on_clear() {
        let mut s = Surface::new(ScreenSize::new(40, 6));
        s.feed(b"line 1\r\nline 2\r\n");
        let mut sub = ScreenSubState::new(7, Some(100), Some(50), None);
        let t0 = Instant::now();
        assert!(sub.is_due(1, t0));
        let f1 = sub.build_frame(&s, 10, 1, t0);
        assert_eq!(f1.mode, ScreenFrameMode::Full);
        assert!(f1.text.contains("line 1"));
        assert!(f1.text.contains("line 2"));
        assert!(
            !sub.is_due(1, t0 + Duration::from_secs(1)),
            "no change -> no frame"
        );
        assert!(!sub.is_due(2, t0 + Duration::from_millis(20)), "throttled");
        assert!(sub.is_due(2, t0 + Duration::from_millis(120)));

        s.feed(b"line 3\r\n");
        let f2 = sub.build_frame(&s, 11, 2, t0 + Duration::from_millis(120));
        assert_eq!(f2.mode, ScreenFrameMode::Append);
        assert_eq!(f2.text, "line 3\n");

        // In-place cursor overwrite (TUI / progress bar redraw) triggers Full frame.
        s.feed(b"\x1b[Hrewritten");
        let f3 = sub.build_frame(&s, 12, 3, t0 + Duration::from_millis(250));
        assert_eq!(f3.mode, ScreenFrameMode::Full);
        assert!(f3.text.contains("rewritten"));

        // Clear viewport + scrollback (\x1b[2J\x1b[3J\x1b[H) also triggers Full frame.
        s.feed(b"\x1b[2J\x1b[3J\x1b[Hfresh");
        let f4 = sub.build_frame(&s, 13, 4, t0 + Duration::from_millis(400));
        assert_eq!(f4.mode, ScreenFrameMode::Full);
        assert!(f4.text.contains("fresh"));
    }
}
