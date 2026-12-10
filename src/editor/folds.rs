//! Heading, callout and HTML-disclosure fold projection.
//!
//! The document keeps every source line; this module maps those lines to
//! visible rows for painting and hit-testing. Structural edits rebase the
//! projection before the exact block index runs again.

use super::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct HeadingEntry {
    pub(super) line: usize,
    pub(super) level: u8,
    pub(super) body_start: usize,
    pub(super) end: usize,
}

impl HeadingEntry {
    pub(super) fn has_body(self) -> bool {
        self.body_start < self.end
    }
}

/// Use the parser's whole source rows, including a Setext underline, and
/// resolve section ends independently for each immediate container.
pub(super) fn fold_headings(
    index: &blocks::BlockIndex,
    disclosures: &[Disclosure],
) -> Vec<HeadingEntry> {
    let mut headings: Vec<HeadingEntry> = Vec::new();
    let mut open = HashMap::<(Option<blocks::BlockId>, Option<usize>), Vec<usize>>::new();
    let mut next_disclosure = disclosures.iter().peekable();
    let mut active_disclosures: Vec<&Disclosure> = Vec::new();
    for block in index.blocks() {
        let blocks::BlockKind::Heading(level) = block.kind else {
            continue;
        };
        let line = block.lines.start;
        while next_disclosure
            .peek()
            .is_some_and(|details| details.summary < line)
        {
            let details = next_disclosure.next().expect("peeked disclosure");
            while active_disclosures
                .last()
                .is_some_and(|outer| outer.closer <= details.summary)
            {
                active_disclosures.pop();
            }
            active_disclosures.push(details);
        }
        while active_disclosures
            .last()
            .is_some_and(|details| details.closer <= line)
        {
            active_disclosures.pop();
        }
        let disclosure = active_disclosures.last();
        let end = block
            .parent
            .and_then(|id| index.block(id))
            .map_or(index.line_count(), |parent| parent.lines.end)
            .min(disclosure.map_or(usize::MAX, |details| details.closer));
        let stack = open
            .entry((block.parent, disclosure.map(|details| details.summary)))
            .or_default();
        while let Some(&previous) = stack.last() {
            if headings[previous].level < level {
                break;
            }
            headings[previous].end = headings[previous].end.min(line);
            stack.pop();
        }
        stack.push(headings.len());
        headings.push(HeadingEntry {
            line,
            level,
            body_start: block.lines.end,
            end,
        });
    }
    headings
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct FoldSpan {
    pub(super) heading: usize,
    pub(super) level: usize,
    /// First hidden source line. The heading itself remains visible.
    pub(super) start: usize,
    /// Exclusive end of the hidden section.
    pub(super) end: usize,
}

/// Pre-edit heading boundary snapshot. Structural splices move later headings
/// by a line delta, while an edit on a heading's own line may keep that exact
/// heading when the resulting line text is unchanged (for example pressing
/// Enter at the start of a heading). Captured only when folds can be affected.
#[derive(Clone, Debug)]
pub(super) struct FoldEdit {
    pub(super) start_line: usize,
    pub(super) end_line: usize,
    pub(super) start_col: usize,
    pub(super) end_col: usize,
    pub(super) inserted: String,
    pub(super) inserted_lines: usize,
    pub(super) start_text: Option<String>,
    pub(super) end_text: Option<String>,
}

#[derive(Clone, Debug)]
pub(super) struct Disclosure {
    pub(super) opener: usize,
    pub(super) summary: usize,
    pub(super) closer: usize,
    /// Bytes of the title in the summary line.
    pub(super) title: Range<usize>,
    pub(super) default_open: bool,
    pub(super) open: bool,
}

// Headings use their Markdown level, while HTML disclosures use zero.
pub(super) const CALLOUT_FOLD_LEVEL: usize = usize::MAX;

/// View-only fold state plus a dense visible-row map. The plain document keeps
/// every source line; painting and hit-testing consult this map instead of
/// treating a logical source line as a viewport row.
#[derive(Clone, Debug, Default)]
pub(super) struct FoldLayout {
    pub(super) folded_heads: BTreeSet<usize>,
    pub(super) headings: Vec<HeadingEntry>,
    pub(super) disclosures: Vec<Disclosure>,
    pub(super) show_disclosures: bool,
    pub(super) callouts: Vec<callout::Callout>,
    pub(super) show_callouts: bool,
    pub(super) callout_caret: Option<usize>,
    pub(super) spans: Vec<FoldSpan>,
    /// Empty means identity (`visible row == source line`).
    pub(super) visible: Vec<usize>,
    pub(super) line_count: usize,
    /// Changes whenever the visible source-line map is rebuilt. Native block
    /// row geometry uses this as a cache key.
    pub(super) generation: u64,
    /// True while a structural edit is deferred and the heading table is
    /// intentionally stale. Only then may rebuild reuse the rebased spans.
    pub(super) deferred_projection: bool,
    /// Callout headers temporarily revealed by a hidden-range edit.
    pub(super) revealed_callouts: BTreeSet<usize>,
    /// Disclosure summary lines temporarily revealed for boundary edits.
    pub(super) revealed_disclosures: BTreeSet<usize>,
    /// Test-only count of full visible-map rebuilds.
    #[cfg(test)]
    pub(super) rebuilds: usize,
}

/// Map a folded heading identity across a splice. A heading on the edited
/// line survives only when the exact pre-edit text remains on the first or last
/// resulting row; Enter at column zero moves it to `start_line + inserted`.
pub(super) fn rebase_fold_heading_line(
    edit: &FoldEdit,
    doc: &LineDoc,
    line: usize,
) -> Option<usize> {
    let delta = edit.inserted_lines as isize - (edit.end_line - edit.start_line) as isize;
    if line < edit.start_line {
        Some(line)
    } else if line > edit.end_line {
        Some(line.saturating_add_signed(delta))
    } else if line == edit.start_line && edit.start_line == edit.end_line {
        edit.start_text.as_deref().and_then(|old| {
            if edit.inserted_lines == 0 {
                // A same-line text edit keeps the fold identity as long as the
                // heading level did not change. index_headings validates the
                // resulting heading and body on the next exact pass.
                return (heading_level_of(old) == heading_level_of(doc.line(edit.start_line)))
                    .then_some(edit.start_line);
            }
            (doc.line(edit.start_line) == old)
                .then_some(edit.start_line)
                .or_else(|| {
                    let last = edit.start_line + edit.inserted_lines;
                    if doc.line(last) == old {
                        return Some(last);
                    }
                    // Enter in the middle of a folded ATX heading splits the
                    // line; concatenating both halves proves the same heading
                    // identity even though neither half equals the old text.
                    (edit.inserted == "\n"
                        && format!("{}{}", doc.line(edit.start_line), doc.line(last)) == old)
                        .then_some(edit.start_line)
                })
        })
    } else if line == edit.start_line {
        edit.start_text
            .as_deref()
            .and_then(|old| (doc.line(edit.start_line) == old).then_some(edit.start_line))
    } else if line == edit.end_line {
        edit.end_text.as_deref().and_then(|old| {
            let new_line = edit.start_line + edit.inserted_lines;
            (doc.line(new_line) == old).then_some(new_line)
        })
    } else {
        None
    }
}

/// Byte range of the summary title within its source line.
pub(super) fn disclosure_title_range(doc: &LineDoc, summary: usize) -> Range<usize> {
    let line = doc.line(summary.min(doc.line_count().saturating_sub(1)));
    let lower = line.to_ascii_lowercase();
    lower
        .find("<summary")
        .and_then(|open| {
            let gt = lower[open..].find('>')? + open;
            let close = lower[gt + 1..].find("</summary>")? + gt + 1;
            (gt < close).then_some(gt + 1..close)
        })
        .unwrap_or_else(|| {
            // A legal <details> without <summary> has no title bytes; match
            // the constructor's end-of-line fallback instead of column zero.
            let end = line.len();
            end..end
        })
}

/// Dense visible source lines after removing the supplied fold spans.
pub(super) fn visible_lines_from_spans(spans: &[FoldSpan], line_count: usize) -> Vec<usize> {
    let mut spans = spans.to_vec();
    spans.sort_unstable_by_key(|span| (span.start, span.end));
    let mut visible = Vec::with_capacity(line_count);
    let mut span = 0usize;
    let mut line = 0usize;
    while line < line_count {
        while span < spans.len() && spans[span].end <= line {
            span += 1;
        }
        if let Some(hidden) = spans.get(span)
            && hidden.start <= line
            && line < hidden.end
        {
            line = hidden.end.min(line_count);
            continue;
        }
        visible.push(line);
        line += 1;
    }
    visible
}

impl FoldLayout {
    pub(super) fn heading(&self, line: usize) -> Option<HeadingEntry> {
        let at = self
            .headings
            .binary_search_by_key(&line, |heading| heading.line)
            .ok()?;
        Some(self.headings[at])
    }

    pub(super) fn index_headings(&mut self, doc: &LineDoc, blocks: &blocks::BlockIndex) {
        self.deferred_projection = false;
        self.headings = fold_headings(blocks, &self.disclosures);
        self.callouts = blocks.callouts().to_vec();
        self.line_count = doc.line_count();
        // New candidates alone do not change the viewport mapping. Keep the
        // geometry that a plain paragraph splice has already rebased.
        if !self.folded_heads.is_empty()
            || !self.spans.is_empty()
            || (self.show_disclosures && !self.disclosures.is_empty())
            || (self.show_callouts && !self.callouts.is_empty())
        {
            self.rebuild(doc);
        }
    }

    pub(super) fn show_callouts(
        &mut self,
        doc: &LineDoc,
        enabled: bool,
        caret: Option<usize>,
    ) -> bool {
        let old_revealed = self.revealed_callouts.len();
        if !enabled || caret.is_none() {
            self.revealed_callouts.clear();
        } else if let Some(caret) = caret {
            // Reveals are temporary: once the caret leaves the callout, the
            // next fold click must see the canonical folded marker again.
            self.revealed_callouts.retain(|header| {
                self.callouts
                    .iter()
                    .find(|callout| callout.header == *header)
                    .is_some_and(|callout| (callout.header..callout.end).contains(&caret))
            });
        }
        let revealed_changed = self.revealed_callouts.len() != old_revealed;
        if self.show_callouts == enabled && self.callout_caret == caret && !revealed_changed {
            return false;
        }
        let old_caret = self.callout_caret;
        let was_enabled = self.show_callouts;
        self.show_callouts = enabled;
        self.callout_caret = caret;
        let changed = revealed_changed
            || self.callouts.iter().any(|callout| {
                let hides_body = |enabled, caret: Option<usize>| {
                    enabled
                        && callout.folded
                        && callout.header + 1 < callout.end
                        && caret.is_none_or(|line| !(callout.header..callout.end).contains(&line))
                };
                hides_body(was_enabled, old_caret) != hides_body(enabled, caret)
            });
        if changed {
            self.rebuild(doc);
        }
        changed
    }

    /// Runtime visibility of one fold span under the current Source/Rich
    /// disclosure/callout controls.
    pub(super) fn span_is_active(&self, span: &FoldSpan) -> bool {
        match span.level {
            0 => {
                self.show_disclosures
                    && !self.revealed_disclosures.contains(&span.heading)
                    && self
                        .disclosures
                        .iter()
                        .find(|details| details.summary == span.heading)
                        .is_some_and(|details| {
                            if details.open {
                                // Open details keep their opener boundary and
                                // closer boundary hidden; the body is visible.
                                span.end <= details.summary || span.start >= details.closer
                            } else {
                                true
                            }
                        })
            }
            CALLOUT_FOLD_LEVEL => {
                self.show_callouts
                    && !self.revealed_callouts.contains(&span.heading)
                    && self
                        .callouts
                        .iter()
                        .find(|callout| callout.header == span.heading)
                        .is_some_and(|callout| {
                            callout.folded
                                && callout.header + 1 < callout.end
                                && self.callout_caret.is_none_or(|line| {
                                    !(callout.header..callout.end).contains(&line)
                                })
                        })
            }
            _ => true,
        }
    }

    pub(super) fn rebuild(&mut self, doc: &LineDoc) {
        #[cfg(test)]
        {
            self.rebuilds += 1;
        }
        self.generation = self.generation.wrapping_add(1);
        self.line_count = doc.line_count();
        let headings_current = self.folded_heads.iter().all(|line| {
            let Some(heading) = self.heading(*line) else {
                return false;
            };
            self.spans
                .iter()
                .find(|span| {
                    span.heading == *line && span.level != 0 && span.level != CALLOUT_FOLD_LEVEL
                })
                .is_some_and(|span| span.start == heading.body_start && span.end == heading.end)
        });
        if self.deferred_projection && !headings_current && !self.spans.is_empty() {
            // A deferred structural splice already rebased the spans; the
            // heading table is stale until adopt. Rebuild the visible map from
            // the rebased spans instead of deleting surviving folds, while
            // respecting the current Source/Rich visibility of details and
            // callouts so their source can never stay hidden.
            let spans = self
                .spans
                .iter()
                .filter(|span| self.span_is_active(span))
                .cloned()
                .collect::<Vec<_>>();
            self.line_count = doc.line_count();
            self.spans = spans;
            self.visible = visible_lines_from_spans(&self.spans, doc.line_count());
            return;
        }
        let headings = &self.headings;
        self.folded_heads.retain(|line| {
            headings
                .binary_search_by_key(line, |heading| heading.line)
                .is_ok_and(|index| headings[index].has_body())
        });
        let mut spans: Vec<_> = self
            .headings
            .iter()
            .filter(|heading| self.folded_heads.contains(&heading.line))
            .map(|heading| FoldSpan {
                heading: heading.line,
                level: usize::from(heading.level),
                start: heading.body_start,
                end: heading.end,
            })
            .collect();
        if self.show_disclosures {
            for details in &self.disclosures {
                if self.revealed_disclosures.contains(&details.summary) {
                    continue;
                }
                if details.opener < details.summary {
                    spans.push(FoldSpan {
                        heading: details.summary,
                        level: 0,
                        start: details.opener,
                        end: details.summary,
                    });
                }
                spans.push(FoldSpan {
                    heading: details.summary,
                    level: 0,
                    start: if details.open {
                        details.closer
                    } else {
                        details.summary + 1
                    },
                    end: details.closer + 1,
                });
            }
        }
        if self.show_callouts {
            spans.extend(self.callouts.iter().filter_map(|callout| {
                (callout.folded
                    && !self.revealed_callouts.contains(&callout.header)
                    && callout.header + 1 < callout.end
                    && self
                        .callout_caret
                        .is_none_or(|line| !(callout.header..callout.end).contains(&line)))
                .then_some(FoldSpan {
                    heading: callout.header,
                    level: CALLOUT_FOLD_LEVEL,
                    start: callout.header + 1,
                    end: callout.end,
                })
            }));
        }
        if spans.is_empty() {
            self.spans.clear();
            self.visible.clear();
            return;
        }
        spans.sort_unstable_by_key(|span| (span.start, span.end));
        self.spans = spans;
        self.rebuild_visible_from_spans(doc.line_count());
    }

    /// Refresh the cached summary title columns after an edit on `line`.
    pub(super) fn refresh_disclosure_title(&mut self, doc: &LineDoc, line: usize) -> bool {
        let mut changed = false;
        for details in &mut self.disclosures {
            if details.summary == line {
                let title = disclosure_title_range(doc, line);
                changed |= title != details.title;
                details.title = title;
            }
        }
        changed
    }

    pub(super) fn rebuild_visible_from_spans(&mut self, line_count: usize) {
        self.line_count = line_count;
        self.visible = visible_lines_from_spans(&self.spans, line_count);
    }

    /// Shift the parsed fold/details projection across one structural splice
    /// without reparsing. Line numbers move with the same delta rules as
    /// folded heads; byte offsets inside disclosure summaries stay stale until
    /// the next exact index pass.
    pub(super) fn rebase_projection_for_line_edit(&mut self, edit: &FoldEdit, doc: &LineDoc) {
        if edit.start_line == edit.end_line && edit.inserted_lines == 0 {
            for details in &mut self.disclosures {
                if details.summary == edit.start_line {
                    details.title = disclosure_title_range(doc, details.summary);
                }
            }
            // A same-line edit can drop a folded heading (for example a level
            // change). Remove its stale span immediately so the body is not
            // hidden until the next exact index pass.
            self.spans.retain(|span| {
                span.level == 0
                    || span.level == CALLOUT_FOLD_LEVEL
                    || self.folded_heads.contains(&span.heading)
            });
            self.generation = self.generation.wrapping_add(1);
            self.rebuild_visible_from_spans(doc.line_count());
            return;
        }
        let line_count = doc.line_count();
        let delta = edit.inserted_lines as isize - (edit.end_line - edit.start_line) as isize;
        // Exclusive boundaries at `end_line` belong after the replacement
        // (start_line + inserted lines), not at its first row.
        let end_boundary = edit.start_line + edit.inserted_lines;
        let map = |line: usize| {
            if line < edit.start_line {
                line
            } else if line == edit.start_line {
                // Both boundaries on the edited row keep their row; a folded
                // span that merely ends before this row must not be pushed.
                edit.start_line
            } else if line >= edit.end_line {
                if line == edit.end_line && edit.end_line > edit.start_line {
                    end_boundary
                } else {
                    line.saturating_add_signed(delta)
                }
            } else {
                edit.start_line
            }
        };
        // Inserting a newline at column zero shifts the whole edited row down;
        // a span starting on it must follow the content, while an exclusive
        // end boundary still belongs before the original row.
        let shifts_row_down = edit.start_line == edit.end_line
            && edit.start_col == 0
            && edit.inserted.starts_with('\n');
        let map_start = |line: usize| {
            if shifts_row_down && line == edit.start_line {
                edit.start_line.saturating_add(edit.inserted_lines)
            } else {
                map(line)
            }
        };
        let map_end = |line: usize| {
            if shifts_row_down && line == edit.start_line {
                edit.start_line
            } else {
                map(line)
            }
        };
        let old_spans = std::mem::take(&mut self.spans);
        self.spans = old_spans
            .into_iter()
            .filter_map(|mut span| {
                // Heading identity follows the same rule as folded_heads:
                // Enter at column zero moves the heading to the last inserted
                // row, so a collapsed span must move with its heading.
                span.heading = rebase_fold_heading_line(edit, doc, span.heading)?;
                let merged_next_line = edit.end_line > edit.start_line
                    && edit.end_col == 0
                    && edit.start_col != 0
                    && !edit.inserted.ends_with('\n')
                    && span.start == edit.end_line;
                span.start = if merged_next_line {
                    // Deleting the newline before the next block moves this
                    // span's start past the merged line, not back onto it.
                    end_boundary.saturating_add(1).min(line_count)
                } else {
                    map_start(span.start).min(line_count)
                };
                span.end = map_end(span.end).min(line_count);
                if span.level != 0 && span.level != CALLOUT_FOLD_LEVEL {
                    // Never hide the heading row itself.
                    span.start = span.start.max(span.heading.saturating_add(1));
                }
                (span.start < span.end).then_some(span)
            })
            .collect();
        for details in &mut self.disclosures {
            details.opener = map_start(details.opener);
            details.summary = map_start(details.summary);
            details.closer = map_start(details.closer);
            details.title = disclosure_title_range(doc, details.summary);
        }
        for callout in &mut self.callouts {
            callout.header = map_start(callout.header);
            callout.end = map_end(callout.end).min(line_count);
        }
        self.revealed_callouts = self
            .revealed_callouts
            .iter()
            .copied()
            .map(map_start)
            .collect();
        self.revealed_disclosures = self
            .revealed_disclosures
            .iter()
            .copied()
            .map(map_start)
            .collect();
        self.generation = self.generation.wrapping_add(1);
        self.rebuild_visible_from_spans(line_count);
    }

    /// Rebase collapsed heading identities across a source splice. Headings
    /// above the edit keep their line, headings below it move by the line
    /// delta, and a heading on an edited boundary survives only when the edit
    /// leaves its exact line text intact. Everything else is dropped; the next
    /// `index_headings` pass then confirms the survivors are still foldable.
    pub(super) fn rebase_folded_heads(&mut self, edit: &FoldEdit, doc: &LineDoc) {
        let mut rebased = BTreeSet::new();
        for &line in &self.folded_heads {
            if let Some(mapped) = rebase_fold_heading_line(edit, doc, line) {
                rebased.insert(mapped);
            }
        }
        self.folded_heads = rebased;
    }

    /// Drop the parsed projection around a structural history step while
    /// keeping the (already rebased) collapsed heading identities. The index
    /// refresh that follows repopulates headings, disclosures and callouts.
    pub(super) fn clear_projection_preserving_heads(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.headings.clear();
        self.disclosures.clear();
        self.show_disclosures = false;
        self.callouts.clear();
        self.show_disclosures = false;
        self.show_callouts = false;
        self.callout_caret = None;
        self.revealed_callouts.clear();
        self.revealed_disclosures.clear();
        self.deferred_projection = false;
        self.spans.clear();
        self.visible.clear();
        self.line_count = 0;
    }

    pub(super) fn clear(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.folded_heads.clear();
        self.headings.clear();
        self.disclosures.clear();
        self.callouts.clear();
        self.show_disclosures = false;
        self.show_callouts = false;
        self.callout_caret = None;
        self.revealed_callouts.clear();
        self.revealed_disclosures.clear();
        self.deferred_projection = false;
        self.spans.clear();
        self.visible.clear();
        self.line_count = 0;
    }

    pub(super) fn folded(&self, line: usize) -> bool {
        self.folded_heads.contains(&line)
    }

    pub(super) fn span_containing(&self, line: usize) -> Option<FoldSpan> {
        self.spans
            .iter()
            .copied()
            .find(|span| span.start <= line && line < span.end)
    }

    pub(super) fn visible_len(&self, doc: &LineDoc) -> usize {
        if self.spans.is_empty() {
            doc.line_count()
        } else {
            self.visible.len()
        }
    }

    pub(super) fn line_at(&self, doc: &LineDoc, visible_row: usize) -> Option<usize> {
        if self.spans.is_empty() {
            (visible_row < doc.line_count()).then_some(visible_row)
        } else {
            self.visible.get(visible_row).copied()
        }
    }

    pub(super) fn row_of(&self, line: usize) -> Option<usize> {
        if self.spans.is_empty() {
            (line < self.line_count).then_some(line)
        } else {
            self.visible.binary_search(&line).ok()
        }
    }

    pub(super) fn nearest_visible_line(&self, doc: &LineDoc, line: usize) -> usize {
        let visible_len = self.visible_len(doc);
        if visible_len == 0 {
            return 0;
        }
        if self.spans.is_empty() {
            return line.min(visible_len - 1);
        }
        let mut row = self.row_of(line).unwrap_or_else(|| {
            self.visible
                .partition_point(|visible| *visible < line)
                .min(visible_len - 1)
        });
        row = row.min(visible_len - 1);
        self.line_at(doc, row).unwrap_or(0)
    }

    pub(super) fn unfold_line(&mut self, doc: &LineDoc, line: usize) -> bool {
        let mut changed = false;
        let spans = self
            .spans
            .iter()
            .filter(|span| {
                span.level != 0
                    && span.level != CALLOUT_FOLD_LEVEL
                    && span.start <= line
                    && line < span.end
            })
            .cloned()
            .collect::<Vec<_>>();
        for span in spans {
            changed |= self.remove_span_fold(&span);
        }
        if self.show_disclosures {
            for details in &mut self.disclosures {
                if line < details.opener || line > details.closer {
                    continue;
                }
                if !details.open {
                    // Summary remains visible when closed; only opener/body/
                    // closer rows need to expand or reveal the disclosure.
                    if line != details.summary {
                        details.open = true;
                        changed |= self.revealed_disclosures.insert(details.summary);
                    }
                } else if line < details.summary || line >= details.closer {
                    // Open details already show the body; only its hidden
                    // opener/closer boundary rows need a temporary reveal.
                    changed |= self.revealed_disclosures.insert(details.summary);
                }
            }
        }
        // A folded callout is revealed by expanding the callout caret window
        // for this run; rebuilding then skips its hidden span.
        let callout_headers = self
            .spans
            .iter()
            .filter(|span| {
                span.level == CALLOUT_FOLD_LEVEL && span.start <= line && line < span.end
            })
            .map(|span| span.heading)
            .collect::<Vec<_>>();
        if !callout_headers.is_empty() {
            self.revealed_callouts.extend(callout_headers);
            self.callout_caret = Some(line);
            changed = true;
        }
        if changed {
            self.rebuild(doc);
        }
        changed
    }

    /// Expand every heading or disclosure whose hidden lines overlap the
    /// inclusive source-line range. A keyboard edit of a selection must not
    /// replace bytes the viewport is hiding, including when only the middle of
    /// the selection is folded.
    pub(super) fn unfold_overlapping(&mut self, doc: &LineDoc, start: usize, end: usize) -> bool {
        let mut headings = Vec::new();
        let mut disclosures = BTreeSet::new();
        let mut callout_headers = Vec::new();
        for span in self
            .spans
            .iter()
            .filter(|span| span.start <= end && span.end > start)
        {
            match span.level {
                CALLOUT_FOLD_LEVEL => callout_headers.push(span.heading),
                0 => {
                    disclosures.insert(span.heading);
                }
                _ => headings.push(*span),
            }
        }
        let mut changed = false;
        for span in headings {
            changed |= self.remove_span_fold(&span);
        }
        if self.show_disclosures {
            for details in &mut self.disclosures {
                if disclosures.contains(&details.summary) {
                    if !details.open {
                        details.open = true;
                    }
                    changed |= self.revealed_disclosures.insert(details.summary);
                }
            }
        }
        if !callout_headers.is_empty() {
            self.revealed_callouts.extend(callout_headers);
            self.callout_caret = Some(start);
            changed = true;
        }
        if changed {
            self.rebuild(doc);
        }
        changed
    }

    pub(super) fn overlaps_hidden_lines(&self, start: usize, end: usize) -> bool {
        self.spans.iter().any(|span| {
            let active = match span.level {
                0 => self.show_disclosures,
                CALLOUT_FOLD_LEVEL => self.show_callouts,
                _ => true,
            };
            active && span.start <= end && span.end > start
        })
    }

    /// Remove the fold that owns one heading span. Match by the span's heading,
    /// then fall back to the last folded head in the visible lead-in to the
    /// hidden range so a stale identity cannot leave the fold active.
    pub(super) fn remove_span_fold(&mut self, span: &FoldSpan) -> bool {
        let removed = if self.folded_heads.remove(&span.heading) {
            true
        } else {
            let fallback = self
                .folded_heads
                .iter()
                .rev()
                .copied()
                .find(|heading| *heading >= span.heading && *heading < span.start);
            fallback.is_some_and(|heading| self.folded_heads.remove(&heading))
        };
        if removed {
            self.spans.retain(|current| {
                current.heading != span.heading
                    || current.level != span.level
                    || current.start != span.start
                    || current.end != span.end
            });
        }
        removed
    }

    pub(super) fn disclosure_summary(&self, line: usize) -> Option<&Disclosure> {
        self.disclosures
            .binary_search_by_key(&line, |details| details.summary)
            .ok()
            .map(|index| &self.disclosures[index])
    }

    pub(super) fn is_disclosure_boundary(&self, pos: Pos, doc: &LineDoc, backwards: bool) -> bool {
        if !self.show_disclosures {
            return false;
        }
        if let Some(details) = self.disclosure_summary(pos.line) {
            if details.title.is_empty() {
                // A <details> without <summary> has no title byte range; the
                // opener row must stay ordinarily editable.
                return false;
            }
            return if backwards {
                pos.col <= details.title.start
            } else {
                pos.col >= details.title.end
            };
        }
        let neighbor = if backwards && pos.col == 0 {
            pos.line.checked_sub(1)
        } else if !backwards && pos.col == doc.line(pos.line).len() {
            Some(pos.line + 1)
        } else {
            None
        };
        neighbor.is_some_and(|line| {
            self.disclosure_summary(line).is_some()
                || self
                    .spans
                    .iter()
                    .any(|span| span.level == 0 && (span.start..span.end).contains(&line))
        })
    }
}

pub(super) fn disclosures_for_source(
    doc: &LineDoc,
    source: &str,
    disclosures: &[crate::rendering::SourceDisclosure],
) -> Vec<Disclosure> {
    disclosures
        .iter()
        .filter_map(|details| {
            let opener = doc.pos_of_byte(details.opener.start).line;
            let header = source.get(details.opener.clone())?;
            let lower = header.to_ascii_lowercase();
            let summary_tag = lower.find("<summary");
            let (summary, title) = if let Some(start) = summary_tag {
                let content = start + header[start..].find('>')? + 1;
                let end = content + lower[content..].find("</summary")?;
                let start_pos = doc.pos_of_byte(details.opener.start + content);
                let end_pos = doc.pos_of_byte(details.opener.start + end);
                if start_pos.line != end_pos.line {
                    return None;
                }
                (start_pos.line, start_pos.col..end_pos.col)
            } else {
                let end = doc.line(opener).len();
                (opener, end..end)
            };
            let closer = doc.pos_of_byte(details.closer.start).line;
            (closer > summary).then_some(Disclosure {
                opener,
                summary,
                closer,
                title,
                default_open: details.open,
                open: details.open,
            })
        })
        .collect()
}
