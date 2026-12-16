//! Pure fuzzy-matching & state machine for Mica's Command Palette (`Ctrl+Shift+P`, #192).
//!
//! Zero GUI dependencies: scores Actions (with live keymap shortcuts), live Sessions/Tabs,
//! shell Profiles, and Themes using case-insensitive word-boundary subsequence matching.

use crate::keymap::{Action, Keymap};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PaletteCategory {
    Action,
    Domain,
    Session,
    Profile,
    Theme,
}

impl PaletteCategory {
    pub const fn tag(self) -> &'static str {
        match self {
            Self::Action => "Action",
            Self::Domain => "Domain",
            Self::Session => "Session",
            Self::Profile => "Profile",
            Self::Theme => "Theme",
        }
    }

    const fn base_priority(self) -> i32 {
        match self {
            Self::Action => 30,
            Self::Domain => 25,
            Self::Session => 20,
            Self::Profile => 10,
            Self::Theme => 0,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PaletteTarget {
    Action(Action),
    SwitchTab {
        tab_index: usize,
        pane_id: Option<u64>,
    },
    FocusMuxPane(u64),
    OpenDomain(String),
    ReconnectDomain(String),
    OpenProfile(String),
    ApplyTheme(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaletteEntry {
    pub category: PaletteCategory,
    pub title: String,
    pub keywords: String,
    pub shortcut: Option<String>,
    pub target: PaletteTarget,
}

impl PaletteEntry {
    pub fn action(
        title: impl Into<String>,
        keywords: impl Into<String>,
        action: Action,
        km: &Keymap,
    ) -> Self {
        Self {
            category: PaletteCategory::Action,
            title: title.into(),
            keywords: keywords.into(),
            shortcut: km.shortcut_for(action),
            target: PaletteTarget::Action(action),
        }
    }
}

/// Case-insensitive subsequence fuzzy scorer with exact-prefix, word-boundary, and
/// consecutive-run bonuses. Returns `None` if `query` is not a subsequence of `text`.
pub fn fuzzy_score(query: &str, text: &str) -> Option<i32> {
    let q_chars: Vec<char> = query
        .trim()
        .chars()
        .flat_map(|c| c.to_lowercase())
        .collect();
    if q_chars.is_empty() {
        return Some(0);
    }
    let t_chars: Vec<char> = text.chars().flat_map(|c| c.to_lowercase()).collect();
    if q_chars.len() > t_chars.len() {
        return None;
    }

    let mut score: i32 = 0;
    let mut qi = 0usize;
    let mut prev_match: Option<usize> = None;

    for (ti, &tc) in t_chars.iter().enumerate() {
        if qi < q_chars.len() && tc == q_chars[qi] {
            score += 10;
            if ti == 0 {
                score += 45;
            } else if is_boundary(t_chars[ti - 1]) {
                score += 35;
            }
            if prev_match == Some(ti.saturating_sub(1)) {
                score += 25;
            } else if let Some(prev) = prev_match {
                let gap = (ti - prev - 1) as i32;
                score -= gap.min(12);
            }
            prev_match = Some(ti);
            qi += 1;
        }
    }

    if qi != q_chars.len() {
        return None;
    }

    // Exact prefix match gets a decisive bonus.
    if t_chars.starts_with(&q_chars) {
        score += 90;
    }
    // Slight preference for tighter labels.
    score -= (t_chars.len().saturating_sub(q_chars.len()) as i32).min(40);
    Some(score)
}

fn is_boundary(prev: char) -> bool {
    matches!(prev, ' ' | '-' | '_' | '/' | '\\' | ':' | '.' | '[' | '(')
}

/// Multi-token query scoring against an entry's category tag, title, and keywords.
pub fn score_entry(query: &str, entry: &PaletteEntry) -> Option<i32> {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return Some(entry.category.base_priority());
    }
    let haystack = format!(
        "{} {} {}",
        entry.category.tag(),
        entry.title,
        entry.keywords
    );
    let mut total = entry.category.base_priority();
    for token in trimmed.split_whitespace() {
        let title_hit = fuzzy_score(token, &entry.title).map(|s| s + 25);
        let full_hit = fuzzy_score(token, &haystack);
        let best = match (title_hit, full_hit) {
            (Some(a), Some(b)) => a.max(b),
            (Some(a), None) => a,
            (None, Some(b)) => b,
            (None, None) => return None,
        };
        total += best;
    }
    Some(total)
}

/// Build the canonical list of built-in Command Palette actions annotated with live shortcuts.
pub fn builtin_action_entries(km: &Keymap) -> Vec<PaletteEntry> {
    use crate::layout::ResizeDir;
    vec![
        PaletteEntry::action(
            "Toggle Pane Zoom",
            "maximize split pane zoom",
            Action::TogglePaneZoom,
            km,
        ),
        PaletteEntry::action(
            "Split Pane Right",
            "horizontal split vertical divider",
            Action::SplitRight,
            km,
        ),
        PaletteEntry::action(
            "Split Pane Down",
            "vertical split horizontal divider",
            Action::SplitDown,
            km,
        ),
        PaletteEntry::action(
            "Equalize Splits",
            "balance reset split ratios",
            Action::EqualizeSplits,
            km,
        ),
        PaletteEntry::action(
            "Swap Pane with Next",
            "reorder switch split panes",
            Action::SwapPaneNext,
            km,
        ),
        PaletteEntry::action(
            "Break Pane to New Tab",
            "detach split pane into tab",
            Action::BreakPaneToTab,
            km,
        ),
        PaletteEntry::action(
            "Resize Pane Left",
            "shrink grow split left",
            Action::ResizePane(ResizeDir::Left),
            km,
        ),
        PaletteEntry::action(
            "Resize Pane Right",
            "shrink grow split right",
            Action::ResizePane(ResizeDir::Right),
            km,
        ),
        PaletteEntry::action(
            "Resize Pane Up",
            "shrink grow split up",
            Action::ResizePane(ResizeDir::Up),
            km,
        ),
        PaletteEntry::action(
            "Resize Pane Down",
            "shrink grow split down",
            Action::ResizePane(ResizeDir::Down),
            km,
        ),
        PaletteEntry::action("New Tab", "open shell tab", Action::NewTab, km),
        PaletteEntry::action("New Window", "open window instance", Action::NewWindow, km),
        PaletteEntry::action(
            "Close Pane",
            "kill close current pane",
            Action::ClosePane,
            km,
        ),
        PaletteEntry::action("Close Tab", "kill close current tab", Action::CloseTab, km),
        PaletteEntry::action(
            "Reopen Closed Tab",
            "undo restore tab",
            Action::ReopenTab,
            km,
        ),
        PaletteEntry::action("Rename Tab", "edit custom title", Action::RenameTab, km),
        PaletteEntry::action(
            "Search Scrollback",
            "find text history",
            Action::SearchScrollback,
            km,
        ),
        PaletteEntry::action(
            "Toggle Background Opacity",
            "translucent transparency alpha",
            Action::ToggleBackgroundOpacity,
            km,
        ),
        PaletteEntry::action(
            "Restart Pane",
            "respawn exited shell",
            Action::RestartPane,
            km,
        ),
        PaletteEntry::action(
            "Export Scrollback to File",
            "write dump history",
            Action::WriteScrollback,
            km,
        ),
        PaletteEntry::action(
            "Jump to Previous Prompt",
            "osc 133 command up",
            Action::JumpPrevPrompt,
            km,
        ),
        PaletteEntry::action(
            "Jump to Next Prompt",
            "osc 133 command down",
            Action::JumpNextPrompt,
            km,
        ),
        PaletteEntry::action(
            "Jump to Next Attention",
            "notification alert badge",
            Action::JumpNextAttention,
            km,
        ),
        PaletteEntry::action(
            "Toggle Broadcast Input",
            "sync send input all split panes broadcast",
            Action::ToggleBroadcast,
            km,
        ),
        PaletteEntry::action("Scroll to Top", "history home", Action::ScrollTop, km),
        PaletteEntry::action("Scroll to Bottom", "history end", Action::ScrollBottom, km),
        PaletteEntry::action(
            "Check for Updates",
            "version upgrade release github check",
            Action::CheckForUpdates,
            km,
        ),
        PaletteEntry::action(
            "Install Update",
            "download msi upgrade self update installer",
            Action::InstallUpdate,
            km,
        ),
        PaletteEntry::action(
            "Next Window",
            "switch focus cycle window",
            Action::NextWindow,
            km,
        ),
        PaletteEntry::action(
            "Previous Window",
            "switch focus cycle window back",
            Action::PrevWindow,
            km,
        ),
        PaletteEntry::action(
            "Merge All Windows",
            "combine consolidate move tabs into one window",
            Action::MergeAllWindows,
            km,
        ),
    ]
}

#[derive(Debug, Default)]
pub struct PaletteState {
    pub open: bool,
    pub query: String,
    pub selected: usize,
    pub scroll: usize,
    entries: Vec<PaletteEntry>,
    filtered: Vec<(usize, i32)>,
}

impl PaletteState {
    pub fn open_with(&mut self, entries: Vec<PaletteEntry>) {
        self.open = true;
        self.query.clear();
        self.selected = 0;
        self.scroll = 0;
        self.entries = entries;
        self.refilter();
    }

    pub fn close(&mut self) {
        self.open = false;
        self.query.clear();
        self.selected = 0;
        self.scroll = 0;
        self.entries.clear();
        self.filtered.clear();
    }

    pub fn push_char(&mut self, ch: char) {
        if self.query.chars().count() < 120 {
            self.query.push(ch);
            self.selected = 0;
            self.scroll = 0;
            self.refilter();
        }
    }

    pub fn pop_char(&mut self) {
        if self.query.pop().is_some() {
            self.selected = 0;
            self.scroll = 0;
            self.refilter();
        }
    }

    pub fn move_selection(&mut self, delta: isize, max_visible: usize) {
        let len = self.filtered.len();
        if len == 0 {
            self.selected = 0;
            self.scroll = 0;
            return;
        }
        let next = (self.selected as isize + delta).rem_euclid(len as isize) as usize;
        self.selected = next;
        let vis = max_visible.max(1);
        if self.selected < self.scroll {
            self.scroll = self.selected;
        } else if self.selected >= self.scroll + vis {
            self.scroll = self.selected + 1 - vis;
        }
    }

    pub fn total_matches(&self) -> usize {
        self.filtered.len()
    }

    pub fn visible_rows(&self, max_visible: usize) -> Vec<(&PaletteEntry, bool)> {
        self.filtered
            .iter()
            .enumerate()
            .skip(self.scroll)
            .take(max_visible)
            .map(|(rank, &(idx, _))| (&self.entries[idx], rank == self.selected))
            .collect()
    }

    pub fn selected_entry(&self) -> Option<&PaletteEntry> {
        let &(idx, _) = self.filtered.get(self.selected)?;
        self.entries.get(idx)
    }

    fn refilter(&mut self) {
        let mut hits: Vec<(usize, i32)> = self
            .entries
            .iter()
            .enumerate()
            .filter_map(|(i, e)| score_entry(&self.query, e).map(|s| (i, s)))
            .collect();
        // Sort by descending score, preserving original registration order on ties.
        hits.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        self.filtered = hits;
        if self.selected >= self.filtered.len() {
            self.selected = 0;
            self.scroll = 0;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fuzzy_matcher_ranks_prefix_and_word_boundary_above_loose_subsequence() {
        let prefix = fuzzy_score("zoom", "Zoom Pane").unwrap();
        let boundary = fuzzy_score("zp", "Zoom Pane").unwrap();
        let loose = fuzzy_score("zp", "Zero Split Option").unwrap();
        assert!(prefix > boundary);
        assert!(boundary > loose);
        assert!(fuzzy_score("xyz", "Zoom Pane").is_none());
    }

    #[test]
    fn palette_state_filters_navigates_and_wraps() {
        let km = Keymap::wt_default();
        let mut entries = builtin_action_entries(&km);
        entries.push(PaletteEntry {
            category: PaletteCategory::Theme,
            title: "Kanagawa Wave".into(),
            keywords: "dark theme".into(),
            shortcut: None,
            target: PaletteTarget::ApplyTheme("Kanagawa Wave".into()),
        });
        let mut st = PaletteState::default();
        st.open_with(entries);
        assert!(st.open);
        assert!(st.total_matches() > 10);

        for c in "zoom".chars() {
            st.push_char(c);
        }
        let top = st.selected_entry().expect("matched zoom");
        assert_eq!(top.target, PaletteTarget::Action(Action::TogglePaneZoom));
        assert_eq!(top.shortcut.as_deref(), Some("Ctrl+Shift+Enter"));

        // Clear query and test wrap-around selection
        for _ in 0..4 {
            st.pop_char();
        }
        st.move_selection(-1, 8);
        assert_eq!(st.selected, st.total_matches() - 1);
        st.move_selection(1, 8);
        assert_eq!(st.selected, 0);
    }

    #[test]
    fn broadcast_query_matches_toggle_broadcast_with_shortcut() {
        let km = Keymap::wt_default();
        let mut st = PaletteState::default();
        st.open_with(builtin_action_entries(&km));
        for c in "broadcast".chars() {
            st.push_char(c);
        }
        let top = st.selected_entry().expect("matched broadcast");
        assert_eq!(top.target, PaletteTarget::Action(Action::ToggleBroadcast));
        assert_eq!(top.shortcut.as_deref(), Some("Ctrl+Alt+B"));
    }

    /// Phase B 多窗导航:NextWindow/PrevWindow/MergeAllWindows 都在面板可寻址。
    #[test]
    fn window_management_actions_are_palette_addressable() {
        let km = Keymap::wt_default();
        let mut st = PaletteState::default();
        st.open_with(builtin_action_entries(&km));
        for c in "merge windows".chars() {
            st.push_char(c);
        }
        let top = st.selected_entry().expect("matched merge");
        assert_eq!(top.target, PaletteTarget::Action(Action::MergeAllWindows));
        for _ in 0.."merge windows".len() {
            st.pop_char();
        }
        for c in "next window".chars() {
            st.push_char(c);
        }
        let top = st.selected_entry().expect("matched next window");
        assert_eq!(top.target, PaletteTarget::Action(Action::NextWindow));
    }
}
