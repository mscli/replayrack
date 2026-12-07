//! Task 6: keyboard map.

use super::{UiAction, UiState, View};
use crate::library::Index;
use std::collections::HashSet;
use std::sync::Arc;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    Left,
    Right,
    Up,
    Down,
}

/// Next selection when moving through `groups` (ids per visible group, in
/// display order; each group starts a new grid row). Selects the first clip when
/// nothing (or something no longer visible) is selected; stays put at the ends.
pub fn navigate(
    groups: &[Vec<u32>],
    selected: Option<u32>,
    columns: usize,
    step: Step,
) -> Option<u32> {
    let first = groups.iter().find_map(|g| g.first().copied())?;
    let Some((g, i)) = selected.and_then(|s| {
        groups
            .iter()
            .enumerate()
            .find_map(|(g, ids)| ids.iter().position(|&x| x == s).map(|i| (g, i)))
    }) else {
        return Some(first);
    };
    let cols = columns.max(1);
    let len = groups[g].len();
    let last_row = (len - 1) / cols;
    let (row, col) = (i / cols, i % cols);
    let pick = |g: usize, row: usize| {
        let ids = &groups[g];
        let end = ((row + 1) * cols).min(ids.len());
        ids[(row * cols + col).min(end - 1)]
    };
    let prev = || (0..g).rev().find(|&p| !groups[p].is_empty());
    let next = || (g + 1..groups.len()).find(|&n| !groups[n].is_empty());
    let id = match step {
        Step::Left => match i.checked_sub(1) {
            Some(i) => groups[g][i],
            None => prev().map_or(groups[g][i], |p| groups[p][groups[p].len() - 1]),
        },
        Step::Right => match groups[g].get(i + 1) {
            Some(&id) => id,
            None => next().map_or(groups[g][i], |n| groups[n][0]),
        },
        Step::Up if row > 0 => pick(g, row - 1),
        Step::Up => prev().map_or(groups[g][i], |p| pick(p, (groups[p].len() - 1) / cols)),
        Step::Down if row < last_row => pick(g, row + 1),
        Step::Down => next().map_or(groups[g][i], |n| pick(n, 0)),
    };
    Some(id)
}

/// Handles global keys for this frame: navigation updates `state.selected`,
/// other keys produce actions. Collapsed groups are skipped when navigating.
/// F2 only emits `BeginRename`; the app sets `state.renaming` when it handles
/// it. While `state.renaming` is set nothing is consumed (the rename field
/// owns Enter and Escape).
pub fn handle(
    ctx: &egui::Context,
    view: &View,
    index: &Index,
    state: &mut UiState,
    collapsed: &HashSet<Arc<str>>,
) -> Vec<UiAction> {
    use egui::{Key, Modifiers};
    let mut actions = Vec::new();
    if state.renaming.is_some() {
        return actions;
    }

    if !state.query.is_empty() && ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape)) {
        state.query.clear();
    }
    if ctx.egui_wants_keyboard_input() {
        return actions;
    }

    let groups: Vec<Vec<u32>> = view
        .groups
        .iter()
        .filter(|g| !collapsed.contains(&g.name))
        .map(|g| {
            g.items
                .iter()
                .filter_map(|&p| index.clips.get(p).map(|c| c.id))
                .collect()
        })
        .collect();

    let steps = [
        (Key::ArrowLeft, Step::Left),
        (Key::ArrowRight, Step::Right),
        (Key::ArrowUp, Step::Up),
        (Key::ArrowDown, Step::Down),
    ];
    for (key, step) in steps {
        if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, key)) {
            if let Some(id) = navigate(&groups, state.selected, state.columns, step) {
                state.select(id);
            }
        }
    }

    let pressed = |m: Modifiers, k: Key| ctx.input_mut(|i| i.consume_key(m, k));
    if let Some(id) = state
        .selected
        .filter(|id| groups.iter().any(|g| g.contains(id)))
    {
        if pressed(Modifiers::NONE, Key::Enter) {
            actions.push(UiAction::Edit(id));
        }
        if pressed(Modifiers::COMMAND, Key::Enter) {
            actions.push(UiAction::Open(id));
        }
        if pressed(Modifiers::NONE, Key::Delete) {
            let on_screen: Vec<u32> = state
                .targets()
                .into_iter()
                .filter(|t| groups.iter().any(|g| g.contains(t)))
                .collect();
            actions.push(UiAction::Trash(on_screen));
        }
        if pressed(Modifiers::NONE, Key::F2) {
            actions.push(UiAction::BeginRename(id));
        }
    }
    // Ctrl+C arrives as a copy event rather than a key.
    let copy = ctx.input_mut(|i| {
        let before = i.events.len();
        i.events.retain(|e| !matches!(e, egui::Event::Copy));
        i.events.len() != before
    });
    if copy {
        let on_screen: Vec<u32> = state
            .targets()
            .into_iter()
            .filter(|t| groups.iter().any(|g| g.contains(t)))
            .collect();
        if !on_screen.is_empty() {
            actions.push(UiAction::CopyFile(on_screen));
        }
    }
    if pressed(Modifiers::COMMAND, Key::A) {
        let all: Vec<u32> = groups.iter().flatten().copied().collect();
        state.select_all(&all);
    }
    if pressed(Modifiers::NONE, Key::Slash) {
        actions.push(UiAction::FocusSearch);
    }
    if pressed(Modifiers::COMMAND, Key::L) {
        actions.push(UiAction::ChangeFolder);
    }
    actions
}

#[cfg(test)]
mod tests {
    use super::*;

    // 3 columns: A = 4 clips (2 rows), B = 3 clips (1 row), C = 1 clip.
    fn groups() -> Vec<Vec<u32>> {
        vec![vec![1, 2, 3, 4], vec![11, 12, 13], vec![21]]
    }

    fn nav(sel: Option<u32>, cols: usize, step: Step) -> Option<u32> {
        navigate(&groups(), sel, cols, step)
    }

    #[test]
    fn selects_first_when_none() {
        assert_eq!(nav(None, 3, Step::Down), Some(1));
        assert_eq!(nav(Some(99), 3, Step::Left), Some(1));
        assert_eq!(navigate(&[], None, 3, Step::Down), None);
        assert_eq!(navigate(&[vec![], vec![5]], None, 3, Step::Down), Some(5));
    }

    #[test]
    fn horizontal_crosses_groups_and_clamps() {
        assert_eq!(nav(Some(2), 3, Step::Left), Some(1));
        assert_eq!(nav(Some(1), 3, Step::Left), Some(1));
        assert_eq!(nav(Some(4), 3, Step::Right), Some(11));
        assert_eq!(nav(Some(11), 3, Step::Left), Some(4));
        assert_eq!(nav(Some(21), 3, Step::Right), Some(21));
    }

    #[test]
    fn down_within_and_across_groups() {
        assert_eq!(nav(Some(1), 3, Step::Down), Some(4));
        // Column 2 of A's first row has no item below: clamp to the row end.
        assert_eq!(nav(Some(3), 3, Step::Down), Some(4));
        // Last row of A (column 0) goes to column 0 of B.
        assert_eq!(nav(Some(4), 3, Step::Down), Some(11));
        assert_eq!(nav(Some(2), 3, Step::Down), Some(4));
        // B -> C clamps the column to the row length.
        assert_eq!(nav(Some(13), 3, Step::Down), Some(21));
        assert_eq!(nav(Some(21), 3, Step::Down), Some(21));
    }

    #[test]
    fn up_within_and_across_groups() {
        assert_eq!(nav(Some(4), 3, Step::Up), Some(1));
        // First row of B goes to the last row of A, clamped to its length.
        assert_eq!(nav(Some(13), 3, Step::Up), Some(4));
        assert_eq!(nav(Some(11), 3, Step::Up), Some(4));
        assert_eq!(nav(Some(21), 3, Step::Up), Some(11));
        assert_eq!(nav(Some(2), 3, Step::Up), Some(2));
    }

    #[test]
    fn single_column_and_fallback() {
        assert_eq!(nav(Some(3), 0, Step::Down), Some(4));
        assert_eq!(nav(Some(4), 1, Step::Down), Some(11));
        assert_eq!(nav(Some(11), 1, Step::Up), Some(4));
    }

    #[test]
    fn skips_empty_groups() {
        let g = vec![vec![1], vec![], vec![3]];
        assert_eq!(navigate(&g, Some(1), 2, Step::Down), Some(3));
        assert_eq!(navigate(&g, Some(3), 2, Step::Up), Some(1));
    }
}
