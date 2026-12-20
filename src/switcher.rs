use std::cmp::Ordering;
use std::collections::HashMap;

use crate::config::{Config, SortMode};
use crate::desktop::DesktopIndex;
use crate::umbriel::{MruTracker, UmbrielWindow, UmbrielWorkspace};

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct WindowItem {
    pub id: String,
    pub app_id: String,
    pub app_name: String,
    pub title: String,
    pub shortcut: char,
    pub workspace_index: i32,
    pub workspace_label: String,
    pub output: String,
    pub active: bool,
    pub column: i32,
    pub row: i32,
    pub width: i32,
    pub height: i32,
}

#[derive(Debug, Clone)]
pub struct SwitcherState {
    pub items: Vec<WindowItem>,
    pub selected: Option<usize>,
    pub active_letter: Option<char>,
    pub cancelled: bool,
    /// Set briefly when user presses a letter that has no matching window
    pub unmatched_letter: Option<char>,
}

impl SwitcherState {
    pub fn from_umbriel(
        windows: Vec<UmbrielWindow>,
        workspaces: &[UmbrielWorkspace],
        desktop: &DesktopIndex,
        mru: &MruTracker,
        cfg: &Config,
    ) -> Self {
        let ws_map: HashMap<&str, (i32, String)> = workspaces
            .iter()
            .map(|ws| {
                let label = if !ws.name.is_empty() {
                    if ws.name.chars().all(|c| c.is_ascii_digit()) {
                        format!("W{}", ws.name)
                    } else {
                        ws.name.clone()
                    }
                } else if ws.index > 0 {
                    format!("W{}", ws.index)
                } else {
                    ws.id.clone()
                };
                (ws.id.as_str(), (ws.index, label))
            })
            .collect();

        let mut items: Vec<WindowItem> = windows
            .into_iter()
            .filter(|w| w.scratchpad.is_empty())
            .map(|w| {
                let (app_name, shortcut) = desktop.resolve_name_and_key(&w.app_id, &w.title, cfg);
                let (ws_idx, ws_label) = ws_map
                    .get(w.workspace.as_str())
                    .cloned()
                    .unwrap_or((999, String::new()));
                WindowItem {
                    id: w.id,
                    app_id: w.app_id,
                    app_name,
                    title: w.title,
                    shortcut,
                    workspace_index: ws_idx,
                    workspace_label: ws_label,
                    output: w.output,
                    active: w.active,
                    column: w.column,
                    row: w.row,
                    width: w.w,
                    height: w.h,
                }
            })
            .collect();

        match cfg.sort_mode {
            SortMode::App => {
                items.sort_by(|a, b| {
                    a.shortcut
                        .cmp(&b.shortcut)
                        .then_with(|| {
                            a.app_name
                                .to_ascii_lowercase()
                                .cmp(&b.app_name.to_ascii_lowercase())
                        })
                        .then_with(|| a.workspace_index.cmp(&b.workspace_index))
                        .then_with(|| a.column.cmp(&b.column))
                        .then_with(|| a.row.cmp(&b.row))
                        .then_with(|| a.id.cmp(&b.id))
                });
            }
            SortMode::Workspace => {
                items.sort_by(|a, b| {
                    a.workspace_index
                        .cmp(&b.workspace_index)
                        .then_with(|| a.column.cmp(&b.column))
                        .then_with(|| a.row.cmp(&b.row))
                        .then_with(|| a.id.cmp(&b.id))
                });
            }
            SortMode::Mru => {
                items.sort_by(|a, b| {
                    let ta = mru.last_active(&a.id);
                    let tb = mru.last_active(&b.id);
                    match (tb, ta) {
                        (Some(tb), Some(ta)) => tb.cmp(&ta),
                        (Some(_), None) => Ordering::Greater,
                        (None, Some(_)) => Ordering::Less,
                        (None, None) => a
                            .workspace_index
                            .cmp(&b.workspace_index)
                            .then_with(|| a.column.cmp(&b.column)),
                    }
                });
            }
        }

        Self {
            items,
            selected: None,
            active_letter: None,
            cancelled: false,
            unmatched_letter: None,
        }
    }

    pub fn new_from_items(items: Vec<WindowItem>) -> Self {
        Self {
            items,
            selected: None,
            active_letter: None,
            cancelled: false,
            unmatched_letter: None,
        }
    }

    #[cfg(test)]
    pub fn new_for_test(items: Vec<WindowItem>) -> Self {
        Self::new_from_items(items)
    }

    /// Press a letter/digit in rcmd style:
    /// - First press of letter `ch`: selects first matching window (preferring a non-active
    ///   window when multiple matches exist so pressing 'S' from Signal jumps straight to Slack).
    /// - Repeated press of the same letter `ch`: cycles through all windows starting with `ch`.
    /// - Pressing a different letter jumps immediately to its matches.
    pub fn press_char(&mut self, raw: char) -> bool {
        let ch = raw.to_ascii_uppercase();
        if !ch.is_ascii_alphanumeric() {
            return false;
        }
        let matches = self.matching_indices(ch);
        if matches.is_empty() {
            self.unmatched_letter = Some(ch);
            return false;
        }
        self.unmatched_letter = None;

        if self.active_letter == Some(ch) {
            if let Some(cur) = self.selected {
                if let Some(pos) = matches.iter().position(|&idx| idx == cur) {
                    let next = matches[(pos + 1) % matches.len()];
                    self.selected = Some(next);
                    return true;
                }
            }
        }

        // First press for this letter: if multiple matches exist and the first match is
        // already the currently active window, jump directly to the next match.
        let pick = if matches.len() > 1 {
            matches
                .iter()
                .copied()
                .find(|&idx| !self.items[idx].active)
                .unwrap_or(matches[0])
        } else {
            matches[0]
        };

        self.active_letter = Some(ch);
        self.selected = Some(pick);
        true
    }

    pub fn matching_indices(&self, ch: char) -> Vec<usize> {
        let target = ch.to_ascii_uppercase();
        self.items
            .iter()
            .enumerate()
            .filter(|(_, item)| item.shortcut == target)
            .map(|(i, _)| i)
            .collect()
    }

    /// Returns `(1-based position, total matches)` for an item when it belongs to a multi-match letter group.
    pub fn letter_group_position(&self, index: usize) -> Option<(usize, usize)> {
        let ch = self.items.get(index)?.shortcut;
        let matches = self.matching_indices(ch);
        if matches.len() <= 1 {
            return None;
        }
        let pos = matches.iter().position(|&i| i == index)?;
        Some((pos + 1, matches.len()))
    }

    /// Move selection linearly (e.g. Tab / Shift+Tab / Left / Right / Up / Down).
    pub fn move_selection(&mut self, delta: isize) {
        if self.items.is_empty() {
            return;
        }
        self.active_letter = None;
        self.unmatched_letter = None;
        let len = self.items.len() as isize;
        let next = match self.selected {
            Some(cur) => ((cur as isize + delta).rem_euclid(len)) as usize,
            None => {
                // Start relative to the currently active window if present
                let active_idx = self.items.iter().position(|w| w.active).unwrap_or(0) as isize;
                ((active_idx + delta).rem_euclid(len)) as usize
            }
        };
        self.selected = Some(next);
    }

    pub fn select_index(&mut self, idx: usize) {
        if idx < self.items.len() {
            self.selected = Some(idx);
            self.active_letter = None;
            self.unmatched_letter = None;
        }
    }

    pub fn cancel(&mut self) {
        self.cancelled = true;
        self.selected = None;
        self.active_letter = None;
    }

    pub fn selected_window(&self) -> Option<&WindowItem> {
        if self.cancelled {
            return None;
        }
        self.selected.and_then(|i| self.items.get(i))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk(id: &str, name: &str, shortcut: char, active: bool) -> WindowItem {
        WindowItem {
            id: id.into(),
            app_id: name.to_ascii_lowercase(),
            app_name: name.into(),
            title: name.into(),
            shortcut,
            workspace_index: 1,
            workspace_label: "W1".into(),
            output: "eDP-1".into(),
            active,
            column: 0,
            row: 0,
            width: 1000,
            height: 800,
        }
    }

    #[test]
    fn single_and_cycling_letter_matches() {
        let mut st = SwitcherState::new_for_test(vec![
            mk("1", "Discord", 'D', false),
            mk("2", "Signal", 'S', true),
            mk("3", "Slack", 'S', false),
            mk("4", "Zen Browser", 'Z', false),
        ]);

        // Nothing selected initially so releasing CMD without typing is a no-op
        assert!(st.selected_window().is_none());

        // Pressing 's' while Signal is active jumps straight to Slack first
        assert!(st.press_char('s'));
        assert_eq!(st.selected_window().unwrap().id, "3");
        assert_eq!(st.active_letter, Some('S'));

        // Pressing 's' again cycles to Signal
        assert!(st.press_char('s'));
        assert_eq!(st.selected_window().unwrap().id, "2");

        // Pressing 's' a third time wraps back to Slack
        assert!(st.press_char('S'));
        assert_eq!(st.selected_window().unwrap().id, "3");

        // Switching to a different letter jumps cleanly
        assert!(st.press_char('z'));
        assert_eq!(st.selected_window().unwrap().id, "4");
        assert_eq!(st.active_letter, Some('Z'));

        // Non-matching letter preserves current selection
        assert!(!st.press_char('q'));
        assert_eq!(st.selected_window().unwrap().id, "4");
        assert_eq!(st.unmatched_letter, Some('Q'));
    }

    #[test]
    fn cancel_clears_selection() {
        let mut st = SwitcherState::new_for_test(vec![mk("1", "Zen", 'Z', false)]);
        assert!(st.press_char('z'));
        assert_eq!(st.selected_window().unwrap().id, "1");
        st.cancel();
        assert!(st.selected_window().is_none());
    }

    #[test]
    fn arrow_navigation_wraps() {
        let mut st = SwitcherState::new_for_test(vec![
            mk("1", "A", 'A', true),
            mk("2", "B", 'B', false),
            mk("3", "C", 'C', false),
        ]);
        st.move_selection(1);
        assert_eq!(st.selected_window().unwrap().id, "2");
        st.move_selection(-2);
        assert_eq!(st.selected_window().unwrap().id, "3");
    }
}
