//! Source visual-row mapping and wrap estimates.
//!
//! Source mode keeps one indexed entry per logical line. Exact measurements
//! are taken only for the viewport and caret windows; the rest use a cheap
//! conservative estimate until they enter that window.

use super::*;
use crate::rendering::{media_geometry, text_metrics};
/// Inputs shared by the Rich line estimators.
pub(super) struct RichLineContext<'a> {
    pub(super) text_system: &'a Arc<TextSystem>,
    pub(super) font: &'a Font,
    pub(super) doc: &'a LineDoc,
    pub(super) blocks: &'a blocks::BlockIndex,
}

/// One Source visual-row measurement for a logical line. Unmeasured lines get
/// an estimate from the same line wrapper the paint pass uses; once the line
/// enters the viewport, the measured count replaces the estimate.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct RowMeasure {
    pub(super) rows: usize,
    pub(super) exact: bool,
    /// Cheap byte-based upper bound, replaced by a real estimate when the
    /// line re-enters the bounded estimate window.
    pub(super) provisional: bool,
}

/// Geometry shared by the precise and provisional Rich line estimators.
pub(super) struct RichLineEstimate<'a> {
    pub(super) text: &'a str,
    pub(super) line_size: f32,
    pub(super) width: f32,
    pub(super) risky_inline: bool,
    /// Extra rows required by inline math/images on this line. Each media
    /// contributes its own conservative width/height bound instead of a
    /// single shared "+1 row" for the whole line.
    pub(super) media_rows: usize,
    pub(super) media_resolved: bool,
    /// Fenced/indented code paints with the monospace font and source
    /// wrapping, so estimating it with the proportional body font would
    /// systematically undercount rows.
    pub(super) monospace: bool,
}

/// Bounded rows that receive a real text-system estimate. The viewport and the
/// caret each contribute their own window, so a select-all caret at EOF cannot
/// turn the whole document into one precise range.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct PreciseRows {
    pub(super) viewport: Range<usize>,
    pub(super) cursor: Range<usize>,
}

impl PreciseRows {
    pub(super) fn new(viewport: Range<usize>, cursor: Range<usize>) -> Self {
        Self { viewport, cursor }
    }

    pub(super) fn rows(&self) -> impl Iterator<Item = usize> {
        self.viewport.clone().chain(self.cursor.clone())
    }

    pub(super) fn contains(&self, row: usize) -> bool {
        self.viewport.contains(&row) || self.cursor.contains(&row)
    }
}

impl From<Range<usize>> for PreciseRows {
    fn from(viewport: Range<usize>) -> Self {
        Self {
            viewport,
            cursor: 0..0,
        }
    }
}

/// Source has one indexed entry per visible logical line. Wrap counts are
/// estimated for every line under the current width/font key and replaced by
/// exact measurements as lines enter the viewport.
#[derive(Default)]
pub(super) struct SourceRows {
    pub(super) by_line: HashMap<usize, RowMeasure>,
    pub(super) heights: Fenwick,
    pub(super) fold_generation: u64,
    pub(super) width: f32,
    pub(super) font_size: f32,
    pub(super) dirty: bool,
    /// Rows that received a real estimate in the last complete pass. Pure
    /// scrolling moves the viewport window; the caret adds a separate bounded
    /// window so remote selections stay cheap.
    pub(super) precise_rows: PreciseRows,
    /// Test-only proof that a key change only shaped the bounded window.
    #[cfg(test)]
    pub(super) precise_estimate_calls: usize,
    /// Test-only proof that scrolling refines rows incrementally instead of
    /// resetting the complete Fenwick row map.
    #[cfg(test)]
    pub(super) full_layout_passes: usize,
}

/// Estimate how many visual rows `text` occupies at `width`. Line wrapping is
/// computed with the same `TextSystem` the paint pass uses and counted in
/// graphemes, so CJK/emoji lines are not underestimated by byte length.
pub(super) fn estimated_wrap_rows(
    text_system: &Arc<TextSystem>,
    font: &Font,
    font_size: f32,
    text: &str,
    width: f32,
) -> usize {
    if text.is_empty() {
        return 1;
    }
    let mut wrapper = text_system.line_wrapper(font.clone(), px(font_size.max(1.)));
    let fragments = [LineFragment::Text { text }];
    1 + wrapper
        .wrap_line(&fragments, px(width.max(1.)), IndentAdjustment::NoIndent)
        .take_while(|boundary| boundary.ix < text.len())
        .count()
}

/// Cheap upper-bound wrap count for a line outside the bounded estimate
/// window. It never touches the text system.
///
/// The shared [`text_metrics`] model uses the union of the Reading and editor
/// advance tables, so a line of `W`/`M`/`@`, East Asian glyphs, or emoji cannot
/// be mistaken for narrow Latin prose. Greedy word packing means a column that
/// fits one wide word per line charges every row it paints. Every advance is an
/// upper bound, so overestimating only makes the scroll extent generous until
/// the row enters the viewport and is measured exactly.
pub(super) fn preliminary_wrap_rows(
    text: &str,
    font_size: f32,
    width: f32,
    monospace: bool,
) -> usize {
    text_metrics::wrap_rows(text, font_size, width, monospace)
}

/// Conservative per-character advance for the provisional estimator.
pub(super) fn preliminary_glyph_em(ch: char, monospace: bool) -> f32 {
    text_metrics::glyph_em(ch, monospace)
}

impl SourceRows {
    pub(super) fn key_changed(&self, width: f32, font_size: f32) -> bool {
        (self.width - width).abs() > 0.01 || (self.font_size - font_size).abs() > 0.01
    }

    pub(super) fn reset_key(&mut self, width: f32, font_size: f32) {
        self.width = width;
        self.font_size = font_size;
        self.by_line.clear();
        self.dirty = true;
    }

    /// Extra rows for every inline formula/image on one source line. A raster
    /// formula can approach three text rows and an inline image is capped near
    /// 160px; accumulating each media prevents a multi-media line from reusing
    /// the old single "+1 row" bound.
    pub(super) fn rich_inline_media_rows(
        blocks: &blocks::BlockIndex,
        line: usize,
        line_size: f32,
        width: f32,
        media_resolved: bool,
    ) -> usize {
        if media_resolved {
            // The layout base already includes max(text, resolved media), and
            // paint feedback only measures prose wrap. Adding width/risky rows
            // here would force a full row-map rebuild whenever media scrolls in.
            return 0;
        }
        let Some(block) = blocks.block_at_line(line) else {
            return 0;
        };
        let size = line_size.max(1.);
        let available = width.max(1.);
        let mut media_width = 0.0f32;
        let mut height_rows = 1usize;
        for span in &block.inline_maths {
            if blocks.line_of_byte(span.source_range.start) != line {
                continue;
            }
            let height = if span.display {
                media_geometry::MATH_MAX_HEIGHT + 8.
            } else {
                size * 3. + 2.
            };
            height_rows = height_rows.max((height / size).ceil().max(1.) as usize);
            let latex_em = span
                .latex
                .chars()
                .map(|ch| preliminary_glyph_em(ch, false))
                .sum::<f32>()
                .max(2.0);
            media_width += (latex_em * size * 0.8).max(size * 2.0);
        }
        for span in &block.inline_images {
            if blocks.line_of_byte(span.source_range.start) != line {
                continue;
            }
            // `inline_image_display_size` caps loaded media at 160px, but
            // width-less inline images use a 40px limit. Media on one row share
            // the tallest height; they do not stack vertically.
            let cap = if span.image.width.is_some() {
                media_geometry::INLINE_IMAGE_MAX_HEIGHT
            } else {
                media_geometry::INLINE_IMAGE_WIDTHLESS_MAX_HEIGHT
            };
            height_rows = height_rows.max((cap / size).ceil().max(1.) as usize);
            media_width += available.max(size * 4.);
        }
        let width_rows = (media_width / available).ceil() as usize;
        height_rows
            .saturating_sub(1)
            .saturating_add(width_rows.saturating_sub(1))
    }

    /// Geometry shared by the precise and provisional Rich estimators. Raw
    /// Markdown is an upper bound for the visible text in almost every case
    /// (hidden markers only shorten it); the container insets and inline-media
    /// margin cover the common cases where the rendered line is wider than its
    /// source.
    pub(super) fn rich_line_estimate<'a>(
        doc: &'a LineDoc,
        blocks: &blocks::BlockIndex,
        line: usize,
        content_width: f32,
        font_size: f32,
        media_resolved: bool,
    ) -> Option<RichLineEstimate<'a>> {
        if line >= doc.line_count() || content_width <= 0. || font_size <= 0. {
            return None;
        }
        let text = doc.grapheme_line(line);
        if text.trim().is_empty() {
            return None;
        }
        if blocks.source_len() != doc.total_bytes() {
            // A deferred structural splice owns stale byte offsets until
            // adopt; do not ask block-index helpers to slice them.
            return Some(RichLineEstimate {
                text,
                line_size: font_size,
                width: content_width.max(1.),
                risky_inline: false,
                media_rows: 0,
                media_resolved: false,
                monospace: false,
            });
        }
        let heading = native_blocks::heading_at_line(blocks, line);
        let line_size = heading.map_or(font_size, |level| font_size * prose::heading_scale(level));
        let quote_depth = native_markup::quote_depth(blocks, line);
        let mut inset = 12. * quote_depth as f32;
        if native_task_toggle_at(doc, blocks, line).is_some() {
            inset += prose::task_label_inset(font_size);
        }
        if blocks.foldable_callout(line).is_some() {
            inset += 22.;
        }
        if native_list_prefix_at(doc, blocks, line).is_some_and(|prefix| prefix.continuation) {
            // Hanging list continuation rows can lose up to half the column to
            // alignment. Overestimating here is safe and self-corrects.
            inset += (content_width - inset).max(0.) * 0.5;
        }
        let width = (content_width - inset).max(1.);
        let risky_inline = text.matches('$').count() >= 2
            || text.contains("![")
            || text.contains("<img")
            || zorite_markdown::syntax::contains_rtl(text);
        let media_rows =
            Self::rich_inline_media_rows(blocks, line, line_size, width, media_resolved);
        Some(RichLineEstimate {
            text,
            line_size,
            width,
            risky_inline,
            media_rows,
            media_resolved,
            monospace: blocks
                .block_at_line(line)
                .is_some_and(|block| block.kind.is_code()),
        })
    }

    /// Estimate one Rich logical line. Bidi and wide inline math stay
    /// conservative: they receive one extra row rather than an exact
    /// measurement. Code lines use the monospace font and source wrapping the
    /// paint pass uses, plus one slack row, so their estimate stays an upper
    /// bound.
    #[cfg(test)]
    pub(super) fn estimate_rich_line(
        text_system: &Arc<TextSystem>,
        font: &Font,
        doc: &LineDoc,
        blocks: &blocks::BlockIndex,
        line: usize,
        content_width: f32,
        font_size: f32,
    ) -> usize {
        Self::estimate_rich_line_with_media(
            RichLineContext {
                text_system,
                font,
                doc,
                blocks,
            },
            line,
            content_width,
            font_size,
            false,
        )
    }

    pub(super) fn rich_line_context<'a>(
        text_system: &'a Arc<TextSystem>,
        font: &'a Font,
        doc: &'a LineDoc,
        blocks: &'a blocks::BlockIndex,
    ) -> RichLineContext<'a> {
        RichLineContext {
            text_system,
            font,
            doc,
            blocks,
        }
    }

    pub(super) fn estimate_rich_line_with_media(
        context: RichLineContext<'_>,
        line: usize,
        content_width: f32,
        font_size: f32,
        media_resolved: bool,
    ) -> usize {
        let RichLineContext {
            text_system,
            font,
            doc,
            blocks,
        } = context;
        let Some(line_estimate) =
            Self::rich_line_estimate(doc, blocks, line, content_width, font_size, media_resolved)
        else {
            return 1;
        };
        let code_font;
        let font = if line_estimate.monospace {
            code_font = mono_font();
            &code_font
        } else {
            font
        };
        let rows = estimated_wrap_rows(
            text_system,
            font,
            line_estimate.line_size,
            line_estimate.text,
            line_estimate.width,
        );
        let rows = if line_estimate.monospace && rows > 1 {
            rows.saturating_add(1)
        } else {
            rows
        };
        rows.saturating_add(line_estimate.media_rows)
            .saturating_add(usize::from(
                line_estimate.risky_inline && !line_estimate.media_resolved,
            ))
    }

    /// Cheap upper bound for a Rich line outside the bounded estimate window.
    pub(super) fn estimate_rich_line_preliminary(
        doc: &LineDoc,
        blocks: &blocks::BlockIndex,
        line: usize,
        content_width: f32,
        font_size: f32,
    ) -> usize {
        Self::estimate_rich_line_preliminary_with_media(
            doc,
            blocks,
            line,
            content_width,
            font_size,
            false,
        )
    }

    pub(super) fn estimate_rich_line_preliminary_with_media(
        doc: &LineDoc,
        blocks: &blocks::BlockIndex,
        line: usize,
        content_width: f32,
        font_size: f32,
        media_resolved: bool,
    ) -> usize {
        let Some(line_estimate) =
            Self::rich_line_estimate(doc, blocks, line, content_width, font_size, media_resolved)
        else {
            return 1;
        };
        preliminary_wrap_rows(
            line_estimate.text,
            line_estimate.line_size,
            line_estimate.width,
            line_estimate.monospace,
        )
        .saturating_add(line_estimate.media_rows)
        .saturating_add(usize::from(
            line_estimate.risky_inline && !line_estimate.media_resolved,
        ))
    }

    pub(super) fn estimate(
        &self,
        line: usize,
        doc: &LineDoc,
        text_system: &Arc<TextSystem>,
    ) -> usize {
        if self.width <= 0. || self.font_size <= 0. || line >= doc.line_count() {
            return 1;
        }
        let text = doc.grapheme_line(line);
        if text.trim().is_empty() {
            return 1;
        }
        estimated_wrap_rows(text_system, &mono_font(), self.font_size, text, self.width).max(1)
    }

    pub(super) fn estimate_preliminary(&self, line: usize, doc: &LineDoc) -> usize {
        if self.width <= 0. || self.font_size <= 0. || line >= doc.line_count() {
            return 1;
        }
        let text = doc.grapheme_line(line);
        if text.trim().is_empty() {
            return 1;
        }
        preliminary_wrap_rows(text, self.font_size, self.width, true)
    }

    pub(super) fn ensure(
        &mut self,
        folds: &FoldLayout,
        doc: &LineDoc,
        text_system: &Arc<TextSystem>,
        precise_rows: impl Into<PreciseRows>,
    ) {
        let precise_rows = precise_rows.into();
        let len = folds.visible_len(doc);
        let geometry_current =
            !self.dirty && self.heights.len() == len && self.fold_generation == folds.generation;
        if geometry_current {
            if self.precise_rows == precise_rows {
                return;
            }
            let provisional = precise_rows.rows().any(|row| {
                folds.line_at(doc, row).is_some_and(|line| {
                    self.by_line
                        .get(&line)
                        .is_some_and(|measure| measure.provisional)
                })
            });
            if !provisional {
                self.precise_rows = precise_rows;
                return;
            }
            // Bound the refinement rate while scrolling: an eighth of the
            // viewport window (at least four rows) still leaves screens of
            // lead time. A caret-only window change refines immediately.
            let stride = (precise_rows.viewport.len() / 8).max(4);
            let viewport_moved = precise_rows.viewport != self.precise_rows.viewport;
            if viewport_moved
                && precise_rows
                    .viewport
                    .start
                    .abs_diff(self.precise_rows.viewport.start)
                    < stride
            {
                return;
            }
            let mut rows = precise_rows.rows().collect::<Vec<_>>();
            rows.sort_unstable();
            rows.dedup();
            let candidates = rows
                .into_iter()
                .filter_map(|row| {
                    let line = folds.line_at(doc, row)?;
                    let measure = self.by_line.get(&line).copied()?;
                    measure
                        .provisional
                        .then_some((row, line, measure.rows.max(1)))
                })
                .collect::<Vec<_>>();
            for (row, line, old_rows) in candidates {
                #[cfg(test)]
                {
                    self.precise_estimate_calls += 1;
                }
                let rows = self.estimate(line, doc, text_system).max(1);
                if old_rows > 1 {
                    self.heights.add(row, -(old_rows as isize - 1));
                }
                if rows > 1 {
                    self.heights.add(row, rows as isize - 1);
                    self.by_line.insert(
                        line,
                        RowMeasure {
                            rows,
                            exact: false,
                            provisional: false,
                        },
                    );
                } else {
                    self.by_line.remove(&line);
                }
            }
            self.precise_rows = precise_rows;
            return;
        }
        #[cfg(test)]
        {
            self.full_layout_passes += 1;
        }
        self.heights.reset_ones(len);
        for row in 0..len {
            let Some(line) = folds.line_at(doc, row) else {
                continue;
            };
            let precise = precise_rows.contains(row);
            let cached = self.by_line.get(&line).copied();
            let refine = cached.is_some_and(|measure| measure.provisional && precise);
            let rows = match cached.filter(|_| !refine) {
                Some(measure) => measure.rows.max(1),
                None => {
                    #[cfg(test)]
                    if precise {
                        self.precise_estimate_calls += 1;
                    }
                    let estimate = if precise {
                        self.estimate(line, doc, text_system)
                    } else {
                        self.estimate_preliminary(line, doc)
                    };
                    if estimate > 1 {
                        self.by_line.insert(
                            line,
                            RowMeasure {
                                rows: estimate,
                                exact: false,
                                provisional: !precise,
                            },
                        );
                    } else {
                        self.by_line.remove(&line);
                    }
                    estimate
                }
            };
            if rows > 1 {
                self.heights.add(row, rows as isize - 1);
            }
        }
        self.fold_generation = folds.generation;
        self.dirty = false;
        self.precise_rows = precise_rows;
    }

    /// Test-only proof that a key change only shaped the bounded window.
    #[cfg(test)]
    pub(super) fn precise_estimate_calls(&self) -> usize {
        self.precise_estimate_calls
    }

    #[cfg(test)]
    pub(super) fn full_layout_passes(&self) -> usize {
        self.full_layout_passes
    }

    pub(super) fn edit(
        &mut self,
        start: Pos,
        end: Pos,
        inserted: &str,
        folds: &FoldLayout,
        doc: &LineDoc,
        text_system: &Arc<TextSystem>,
    ) {
        if start.line == end.line && !inserted.contains('\n') {
            // The measured count belongs to the previous text. Re-estimate the
            // edited line so an off-screen edit cannot keep its stale height.
            let line = start.line;
            let row = if folds.spans.is_empty() {
                (line < doc.line_count()).then_some(line)
            } else {
                folds.row_of(line)
            };
            let old = self.by_line.get(&line).map_or(1, |measure| measure.rows);
            let rows = self.estimate(line, doc, text_system);
            if rows > 1 {
                self.by_line.insert(
                    line,
                    RowMeasure {
                        rows,
                        exact: false,
                        provisional: false,
                    },
                );
            } else {
                self.by_line.remove(&line);
            }
            if let Some(row) = row.filter(|row| *row < self.heights.len()) {
                self.heights.add(row, rows as isize - old as isize);
            }
            return;
        }
        let added = inserted.bytes().filter(|byte| *byte == b'\n').count();
        let removed = end.line - start.line;
        self.by_line = self
            .by_line
            .drain()
            .filter_map(|(line, measure)| {
                if line < start.line {
                    Some((line, measure))
                } else if line > end.line {
                    Some((line - removed + added, measure))
                } else {
                    None
                }
            })
            .collect();
        self.dirty = true;
    }

    pub(super) fn set(&mut self, line: usize, row: usize, count: usize) -> bool {
        let count = count.max(1);
        let old = self.by_line.get(&line).map_or(1, |measure| measure.rows);
        self.by_line.insert(
            line,
            RowMeasure {
                rows: count,
                exact: true,
                provisional: false,
            },
        );
        self.heights.add(row, count as isize - old as isize);
        count != old
    }
}
