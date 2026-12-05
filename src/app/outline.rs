//! Document-outline visibility and TOC tree state.

use super::Heading;
use gpui::{Bounds, Pixels, Point};
use std::{
    cell::Cell,
    collections::{BTreeSet, HashMap},
    rc::Rc,
};

/// A heading as it is shown in the TOC after parent branches are expanded.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct OutlineRow {
    pub(super) heading_index: usize,
    /// Nesting depth in the heading tree rather than the Markdown heading level.
    pub(super) depth: usize,
    /// Content-derived key, stable when edits move the heading to another line.
    pub(super) key: String,
    pub(super) has_children: bool,
    pub(super) expanded: bool,
}

/// Build stable per-heading keys. As in MarkText's keyed TOC, the base comes
/// from the heading identity and duplicates are disambiguated in document
/// order. Source line numbers stay out of the key so editing prose above a
/// heading does not reset its expansion state.
pub(super) fn heading_keys(headings: &[Heading]) -> Vec<String> {
    let mut occurrences = HashMap::<String, usize>::new();
    headings
        .iter()
        .map(|heading| {
            let base = heading
                .id
                .as_deref()
                .map(str::trim)
                .filter(|id| !id.is_empty())
                .map(ToOwned::to_owned)
                .unwrap_or_else(|| crate::rendering::heading_slug(&heading.text));
            let base = if base.is_empty() {
                "heading".to_owned()
            } else {
                base
            };
            let occurrence = occurrences.entry(base.clone()).or_default();
            let key = format!("{occurrence}:{}", escape_key_base(&base));
            *occurrence += 1;
            key
        })
        .collect()
}

fn escape_key_base(base: &str) -> String {
    base.replace('\\', "\\\\").replace(':', "\\:")
}

/// Resolve a displayed row against the current source. A pending outline
/// refresh must never turn a click into a jump to the row's old line number.
/// Same-named headings retain their document order; if their count changed,
/// redraw the outline instead of guessing which occurrence the click meant.
pub(super) fn resolve_navigation_line(
    displayed: &[Heading],
    index: usize,
    current: &[Heading],
) -> Option<usize> {
    let target = displayed.get(index)?;
    let same_heading = |heading: &Heading| {
        heading.level == target.level && heading.text == target.text && heading.id == target.id
    };
    let occurrence = displayed[..index]
        .iter()
        .filter(|heading| same_heading(heading))
        .count();
    let expected_count = occurrence
        + displayed[index..]
            .iter()
            .filter(|heading| same_heading(heading))
            .count();
    let mut candidates = current.iter().filter(|heading| same_heading(heading));
    let resolved = candidates.nth(occurrence)?;
    (occurrence + 1 + candidates.count() == expected_count).then_some(resolved.line)
}

/// Return the visible rows of the heading tree. A collapsed key hides that
/// branch's descendants, while rows outside its subtree remain visible. Leaf
/// rows never consult the collapsed set for themselves, so a stale key cannot
/// hide a heading that currently has no children.
pub(super) fn visible_rows(headings: &[Heading], collapsed: &BTreeSet<String>) -> Vec<OutlineRow> {
    let keys = heading_keys(headings);
    let mut parents = vec![None; headings.len()];
    let mut has_children = vec![false; headings.len()];
    let mut stack = Vec::<usize>::new();

    for (index, heading) in headings.iter().enumerate() {
        while stack
            .last()
            .is_some_and(|&ancestor| headings[ancestor].level >= heading.level)
        {
            stack.pop();
        }
        if let Some(&parent) = stack.last() {
            parents[index] = Some(parent);
            has_children[parent] = true;
        }
        stack.push(index);
    }

    let mut rows = Vec::with_capacity(headings.len());
    for index in 0..headings.len() {
        let mut depth = 0;
        let mut ancestor = parents[index];
        let mut visible = true;
        while let Some(parent) = ancestor {
            depth += 1;
            if has_children[parent] && collapsed.contains(&keys[parent]) {
                visible = false;
                break;
            }
            ancestor = parents[parent];
        }
        if visible {
            rows.push(OutlineRow {
                heading_index: index,
                depth,
                key: keys[index].clone(),
                has_children: has_children[index],
                expanded: !collapsed.contains(&keys[index]),
            });
        }
    }
    rows
}

/// Toggle one branch's descendants and return whether it is now expanded.
/// Keeping descendant keys untouched while an ancestor is collapsed is what
/// lets nested collapse state survive a parent collapse/expand cycle.
pub(super) fn toggle_branch(collapsed: &mut BTreeSet<String>, key: &str) -> bool {
    if collapsed.remove(key) {
        true
    } else {
        collapsed.insert(key.to_owned());
        false
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum PointerTransition {
    Unchanged,
    Entered { opened: bool },
    Left { generation: u64 },
}

#[derive(Clone, Debug, Default)]
pub(super) struct PopoverState {
    open: bool,
    pinned: bool,
    scrollbar_dragging: bool,
    opened_by_hover: bool,
    hover_generation: u64,
    pointer_inside: bool,
    anchor_bounds: Rc<Cell<Option<Bounds<Pixels>>>>,
}

impl PopoverState {
    pub(super) fn is_open(&self) -> bool {
        self.open
    }

    pub(super) fn is_pinned(&self) -> bool {
        self.pinned
    }

    pub(super) fn anchor_bounds(&self) -> Rc<Cell<Option<Bounds<Pixels>>>> {
        self.anchor_bounds.clone()
    }

    /// Apply a pointer position as an edge transition. Mouse move events can
    /// arrive many times while the pointer stays outside the anchor; only the
    /// first one starts the close delay.
    pub(super) fn pointer_transition(&mut self, inside: bool) -> PointerTransition {
        if self.pointer_inside == inside {
            return PointerTransition::Unchanged;
        }
        self.pointer_inside = inside;
        if inside {
            PointerTransition::Entered {
                opened: self.pointer_entered(),
            }
        } else {
            PointerTransition::Left {
                generation: self.pointer_left(),
            }
        }
    }

    /// Pointer entry opens a transient panel. The generation token makes a
    /// pending leave harmless when the pointer reaches another part of the
    /// connected trigger/panel hover region first.
    pub(super) fn pointer_entered(&mut self) -> bool {
        self.pointer_inside = true;
        self.hover_generation = self.hover_generation.wrapping_add(1);
        let was_open = self.open;
        if !self.open {
            self.open = true;
            self.pinned = false;
            self.opened_by_hover = true;
        }
        was_open != self.open
    }

    pub(super) fn pointer_left(&mut self) -> u64 {
        self.pointer_inside = false;
        self.hover_generation = self.hover_generation.wrapping_add(1);
        self.hover_generation
    }

    pub(super) fn pointer_exited(&mut self) -> Option<u64> {
        if self.pointer_inside {
            Some(self.pointer_left())
        } else if self.open {
            Some(self.hover_generation)
        } else {
            None
        }
    }

    pub(super) fn finish_pointer_leave(&mut self, generation: u64) -> bool {
        if generation != self.hover_generation || self.scrollbar_dragging {
            return false;
        }
        let was_open = self.open;
        self.dismiss_if_transient();
        was_open != self.open
    }

    /// Reconcile a pending leave against the anchor geometry from the latest
    /// frame. The panel can appear after the move that left the closed trigger
    /// bounds, before GPUI has produced another mouse event for the expanded
    /// anchor.
    pub(super) fn finish_pointer_leave_at(
        &mut self,
        generation: u64,
        pointer: Point<Pixels>,
    ) -> bool {
        if generation != self.hover_generation {
            return false;
        }
        if self
            .anchor_bounds
            .get()
            .is_some_and(|bounds| bounds.contains(&pointer))
        {
            self.pointer_inside = true;
            return false;
        }
        self.finish_pointer_leave(generation)
    }

    /// The first click on a trigger that opened the panel via hover should not
    /// immediately undo that hover. A second click can still toggle it closed.
    pub(super) fn toggle_from_button(&mut self) {
        if self.open {
            if self.opened_by_hover {
                self.opened_by_hover = false;
                return;
            }
            self.dismiss();
        } else {
            self.hover_generation = self.hover_generation.wrapping_add(1);
            self.open = true;
            self.pinned = false;
            self.opened_by_hover = false;
        }
    }

    pub(super) fn toggle_pin(&mut self) {
        if self.open {
            self.pinned = !self.pinned;
        }
    }

    pub(super) fn set_scrollbar_dragging(&mut self, dragging: bool) {
        self.scrollbar_dragging = dragging;
        if !dragging && !self.pointer_inside {
            self.dismiss_if_transient();
        }
    }

    pub(super) fn after_jump(&mut self) {
        self.dismiss_if_transient();
    }

    pub(super) fn after_document_switch(&mut self) {
        self.dismiss_if_transient();
    }

    pub(super) fn after_outside_click(&mut self) {
        self.dismiss_if_transient();
    }

    pub(super) fn after_focus_leave(&mut self) -> bool {
        let was_open = self.open;
        self.dismiss_if_transient();
        was_open != self.open
    }

    pub(super) fn dismiss(&mut self) {
        self.hover_generation = self.hover_generation.wrapping_add(1);
        self.open = false;
        self.pinned = false;
        self.scrollbar_dragging = false;
        self.opened_by_hover = false;
    }

    fn dismiss_if_transient(&mut self) {
        if !self.pinned {
            self.dismiss();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        Heading, PointerTransition, PopoverState, heading_keys, resolve_navigation_line,
        toggle_branch, visible_rows,
    };
    use gpui::{Bounds, point, px};
    use std::collections::BTreeSet;

    fn heading(level: usize, text: &str, line: usize) -> Heading {
        Heading {
            level,
            text: text.to_owned(),
            line,
            id: None,
            anchor: crate::rendering::heading_slug(text),
        }
    }

    fn tree() -> Vec<Heading> {
        vec![
            heading(1, "A", 1),
            heading(2, "B", 3),
            heading(3, "C", 5),
            heading(2, "D", 7),
            heading(1, "E", 9),
            heading(2, "F", 11),
            heading(2, "G", 13),
        ]
    }

    fn row_indices(rows: &[super::OutlineRow]) -> Vec<usize> {
        rows.iter().map(|row| row.heading_index).collect()
    }

    #[test]
    fn toc_tree_marks_branches_and_leaves_with_nested_depths() {
        let headings = tree();
        let rows = visible_rows(&headings, &BTreeSet::new());
        assert_eq!(row_indices(&rows), (0..7).collect::<Vec<_>>());
        assert_eq!(
            rows.iter().map(|row| row.depth).collect::<Vec<_>>(),
            vec![0, 1, 2, 1, 0, 1, 1]
        );
        assert_eq!(
            rows.iter().map(|row| row.has_children).collect::<Vec<_>>(),
            vec![true, true, false, false, true, false, false]
        );
    }

    #[test]
    fn collapsing_a_branch_hides_its_descendants_and_restores_them() {
        let headings = tree();
        let keys = heading_keys(&headings);
        let mut collapsed = BTreeSet::new();

        assert!(!toggle_branch(&mut collapsed, &keys[0]));
        assert_eq!(
            row_indices(&visible_rows(&headings, &collapsed)),
            vec![0, 4, 5, 6],
            "only the top-level A branch remains with its unrelated siblings"
        );
        assert!(toggle_branch(&mut collapsed, &keys[0]));
        assert_eq!(
            row_indices(&visible_rows(&headings, &collapsed)),
            (0..7).collect::<Vec<_>>()
        );
    }

    #[test]
    fn hidden_descendant_collapse_state_survives_an_ancestor_cycle() {
        let headings = tree();
        let keys = heading_keys(&headings);
        let mut collapsed = BTreeSet::new();

        toggle_branch(&mut collapsed, &keys[1]);
        toggle_branch(&mut collapsed, &keys[0]);
        assert_eq!(
            row_indices(&visible_rows(&headings, &collapsed)),
            vec![0, 4, 5, 6]
        );

        toggle_branch(&mut collapsed, &keys[0]);
        assert_eq!(
            row_indices(&visible_rows(&headings, &collapsed)),
            vec![0, 1, 3, 4, 5, 6],
            "B's hidden C child stays collapsed after A is expanded again"
        );

        toggle_branch(&mut collapsed, &keys[1]);
        assert_eq!(
            row_indices(&visible_rows(&headings, &collapsed)),
            (0..7).collect::<Vec<_>>()
        );
    }

    #[test]
    fn leaf_rows_never_hide_themselves() {
        let headings = tree();
        let keys = heading_keys(&headings);
        let collapsed = BTreeSet::from([keys[2].clone()]);

        let rows = visible_rows(&headings, &collapsed);
        let leaf = rows.iter().find(|row| row.heading_index == 2).unwrap();
        assert!(!leaf.has_children);
        assert!(!leaf.expanded, "the stale leaf key is still reported");
        assert_eq!(row_indices(&rows), (0..7).collect::<Vec<_>>());
    }

    #[test]
    fn toc_keys_ignore_line_changes_and_disambiguate_duplicate_titles() {
        let before = vec![
            heading(1, "Same", 1),
            heading(2, "Same", 3),
            heading(2, "Different", 5),
        ];
        let after = vec![
            heading(1, "Same", 41),
            heading(2, "Same", 57),
            heading(2, "Different", 83),
        ];
        assert_eq!(heading_keys(&before), heading_keys(&after));

        let keys = heading_keys(&before);
        assert_ne!(keys[0], keys[1]);
        assert_eq!(keys[0], "0:same");
        assert_eq!(keys[1], "1:same");
    }

    #[test]
    fn stale_outline_jumps_to_the_updated_line_of_the_same_occurrence() {
        let displayed = super::super::parse_headings("# 第一回\n\n## 文本格式\n\n## 文本格式\n");
        let current = super::super::parse_headings(
            "# 第一回\n\n新加的一段。\n\n## 文本格式\n\n更长的正文。\n\n## 文本格式\n",
        );
        assert_eq!(resolve_navigation_line(&displayed, 1, &current), Some(5));
        assert_eq!(resolve_navigation_line(&displayed, 2, &current), Some(9));
    }

    #[test]
    fn stale_outline_does_not_jump_to_a_renamed_or_ambiguous_heading() {
        let displayed = super::super::parse_headings("# Details\n\nMarked text.\n");
        let renamed = super::super::parse_headings("# DETAILS\n\nMarked text.\n");
        let ambiguous = super::super::parse_headings("# Details\n\n# Details\n");
        assert_eq!(resolve_navigation_line(&displayed, 0, &renamed), None);
        assert_eq!(resolve_navigation_line(&displayed, 0, &ambiguous), None);
    }

    #[test]
    fn transient_outline_closes_after_navigation_and_outside_click() {
        for close in [
            PopoverState::after_jump,
            PopoverState::after_document_switch,
            PopoverState::after_outside_click,
        ] {
            let mut outline = PopoverState::default();
            outline.toggle_from_button();
            close(&mut outline);
            assert!(!outline.is_open());
        }
    }

    #[test]
    fn pinned_outline_survives_navigation_and_manual_dismiss_unpins() {
        let mut outline = PopoverState::default();
        outline.toggle_from_button();
        outline.toggle_pin();

        outline.after_jump();
        outline.after_document_switch();
        outline.after_outside_click();
        assert!(outline.is_open());
        assert!(outline.is_pinned());

        outline.toggle_pin();
        assert!(outline.is_open(), "unpinning keeps the panel open");
        outline.after_outside_click();
        assert!(!outline.is_open());
        assert!(!outline.is_pinned());

        outline.toggle_from_button();
        outline.dismiss();
        assert!(!outline.is_open());
        assert!(!outline.is_pinned());
    }

    #[test]
    fn hover_opens_transiently_and_adjacent_entry_cancels_pending_leave() {
        let mut outline = PopoverState::default();
        assert!(outline.pointer_entered());
        assert!(outline.is_open());
        assert!(!outline.is_pinned());

        let stale_leave = outline.pointer_left();
        outline.pointer_entered();
        assert!(!outline.finish_pointer_leave(stale_leave));
        assert!(outline.is_open());

        let leave = outline.pointer_left();
        assert!(outline.finish_pointer_leave(leave));
        assert!(!outline.is_open());
    }

    #[test]
    fn pointer_state_only_emits_edge_transitions() {
        let mut outline = PopoverState::default();
        assert_eq!(
            outline.pointer_transition(false),
            PointerTransition::Unchanged
        );
        assert_eq!(
            outline.pointer_transition(true),
            PointerTransition::Entered { opened: true }
        );
        assert_eq!(
            outline.pointer_transition(true),
            PointerTransition::Unchanged
        );
        let generation = outline.pointer_left();
        assert_eq!(
            outline.pointer_transition(false),
            PointerTransition::Unchanged
        );
        assert_eq!(
            outline.pointer_transition(false),
            PointerTransition::Unchanged
        );
        assert_eq!(outline.finish_pointer_leave(generation), true);
        assert!(!outline.is_open());
    }

    #[test]
    fn pending_leave_uses_latest_anchor_geometry() {
        let mut outline = PopoverState::default();
        outline.pointer_transition(true);
        let generation = match outline.pointer_transition(false) {
            PointerTransition::Left { generation } => generation,
            transition => panic!("expected a leave transition, got {transition:?}"),
        };
        outline.anchor_bounds().set(Some(Bounds::new(
            point(px(223.), px(142.)),
            gpui::size(px(286.), px(208.)),
        )));

        assert!(!outline.finish_pointer_leave_at(generation, point(px(330.), px(186.))));
        assert!(outline.is_open());
        assert_eq!(
            outline.pointer_transition(true),
            PointerTransition::Unchanged,
            "reconciliation restores the inside edge for the latest geometry"
        );
        let leave = match outline.pointer_transition(false) {
            PointerTransition::Left { generation } => generation,
            transition => panic!("expected a new leave transition, got {transition:?}"),
        };
        assert!(outline.finish_pointer_leave_at(leave, point(px(100.), px(100.))));
        assert!(!outline.is_open());
    }

    #[test]
    fn first_click_keeps_hover_opened_outline_available() {
        let mut outline = PopoverState::default();
        outline.pointer_entered();

        outline.toggle_from_button();
        assert!(outline.is_open(), "the hover-opened panel stays visible");
        assert!(!outline.is_pinned());

        outline.toggle_from_button();
        assert!(
            !outline.is_open(),
            "a second explicit click toggles it closed"
        );

        outline.pointer_entered();
        outline.toggle_from_button();
        let leave = outline.pointer_left();
        assert!(outline.finish_pointer_leave(leave));
        assert!(!outline.is_open());
    }

    #[test]
    fn pinned_outline_survives_hover_and_focus_leave_until_unpinned() {
        let mut outline = PopoverState::default();
        outline.pointer_entered();
        outline.toggle_pin();

        let leave = outline.pointer_left();
        assert!(!outline.finish_pointer_leave(leave));
        assert!(!outline.after_focus_leave());
        assert!(outline.is_open());
        assert!(outline.is_pinned());

        outline.toggle_pin();
        assert!(!outline.is_pinned());
        assert!(outline.after_focus_leave());
        assert!(!outline.is_open());

        outline.pointer_entered();
        let leave = outline.pointer_left();
        assert!(outline.finish_pointer_leave(leave));
        assert!(!outline.is_open());
    }
}
