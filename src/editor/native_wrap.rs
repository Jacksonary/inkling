//! Soft wraps for the virtualized Rich editor. Byte offsets are display offsets;
//! the caller maps them to the unchanged Markdown source.

use gpui::{App, IndentAdjustment, LineFragment, Pixels, ShapedLine, TextRun, Window, px};
use gpui_bidi::{VisualMap, shaped::map_of};
use unicode_segmentation::UnicodeSegmentation;

use super::{InlineMathLine, is_grapheme_boundary, step_grapheme};

/// Caret geometry for the visual rows that actually get painted. A wrap
/// boundary belongs to the next row, just as it does in the source caret.
#[derive(Clone, Debug)]
pub(super) struct BidiCaretLayout {
    rows: Vec<BidiCaretRow>,
    base_rtl: bool,
}

#[derive(Clone, Debug)]
struct BidiCaretRow {
    start: usize,
    inset: Pixels,
    map: VisualMap,
    stops: Vec<(Pixels, usize)>,
    by_byte: Vec<usize>,
}

impl BidiCaretLayout {
    pub fn new(shaped: &ShapedLine, wrap: Option<&NativeWrap>) -> Option<Self> {
        let count = wrap.map_or(1, NativeWrap::len);
        let mut rows = Vec::with_capacity(count);
        for row in 0..count {
            let (line, start, inset) = if let Some(wrap) = wrap {
                (
                    wrap.source_row(row)?,
                    wrap.start(row).index,
                    wrap.inset(row),
                )
            } else {
                (shaped, 0, px(0.))
            };
            let map = map_of(line, line.len());
            let mut stops: Vec<_> = line
                .text
                .grapheme_indices(true)
                .map(|(index, _)| index)
                .chain((row + 1 == count || line.text.is_empty()).then_some(line.len()))
                .map(|index| (px(map.x_for_index(index)), start + index))
                .collect();
            // Distinct offsets at a direction change can share an x. Keep
            // both addresses and use the same stable tie order for arrows.
            stops.sort_unstable_by(|a, b| {
                f32::from(a.0)
                    .total_cmp(&f32::from(b.0))
                    .then(a.1.cmp(&b.1))
            });
            let mut by_byte: Vec<_> = (0..stops.len()).collect();
            by_byte.sort_unstable_by_key(|&i| stops[i].1);
            rows.push(BidiCaretRow {
                start,
                inset,
                map,
                stops,
                by_byte,
            });
        }
        Some(Self {
            rows,
            base_rtl: zorite_markdown::syntax::base_direction(&shaped.text).is_rtl(),
        })
    }

    fn row_for_index(&self, index: usize) -> usize {
        self.rows.partition_point(|row| row.start <= index) - 1
    }

    pub fn visual_order(&self, index: usize) -> Option<(usize, usize)> {
        let row = self.row_for_index(index);
        let line = &self.rows[row];
        let entry = line
            .by_byte
            .binary_search_by_key(&index, |&i| line.stops[i].1)
            .ok()?;
        Some((row, line.by_byte[entry]))
    }

    pub fn x_for_index(&self, row: usize, index: usize) -> Pixels {
        let line = &self.rows[row];
        line.inset + px(line.map.x_for_index(index.saturating_sub(line.start)))
    }

    pub fn index_for_x(&self, row: usize, x: Pixels) -> usize {
        let line = &self.rows[row.min(self.rows.len() - 1)];
        let x = x - line.inset;
        let after = line.stops.partition_point(|&(stop, _)| stop < x);
        match (after.checked_sub(1), line.stops.get(after)) {
            (Some(before), Some(&(right, _))) if x - line.stops[before].0 <= right - x => {
                line.stops[before].1
            }
            (_, Some(&(_, index))) => index,
            (Some(before), None) => line.stops[before].1,
            (None, None) => line.start,
        }
    }

    pub fn advances_row(&self, right: bool) -> bool {
        right != self.base_rtl
    }

    pub fn step(&self, order: (usize, usize), right: bool) -> Option<usize> {
        let (row, index) = order;
        let stops = &self.rows[row].stops;
        let neighbour = if right {
            stops.get(index + 1)
        } else {
            index.checked_sub(1).and_then(|i| stops.get(i))
        };
        if let Some(&(_, offset)) = neighbour {
            return Some(offset);
        }
        let next = if self.advances_row(right) {
            self.rows.get(row + 1)
        } else {
            row.checked_sub(1).and_then(|row| self.rows.get(row))
        }?;
        let entry = if right {
            next.stops.first()
        } else {
            next.stops.last()
        };
        entry.map(|&(_, offset)| offset)
    }

    pub fn width(&self) -> Pixels {
        self.rows
            .iter()
            .map(|row| row.inset + px(row.map.width()))
            .fold(px(0.), Pixels::max)
    }

    pub fn rects_for_range(
        &self,
        range: std::ops::Range<usize>,
    ) -> impl Iterator<Item = (usize, Pixels, Pixels)> + '_ {
        self.rows.iter().enumerate().flat_map(move |(row, line)| {
            let local =
                range.start.saturating_sub(line.start)..range.end.saturating_sub(line.start);
            line.map
                .rects_for_range(local)
                .into_iter()
                .map(move |(left, right)| (row, line.inset + px(left), px(right - left)))
        })
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Start {
    pub index: usize,
    pub x: Pixels,
}

#[derive(Clone, Debug)]
pub(crate) struct NativeWrap {
    starts: Vec<Start>,
    pub pieces: Vec<(usize, Pixels, ShapedLine)>,
    hanging: Pixels,
}

impl NativeWrap {
    pub fn source(
        shaped: &ShapedLine,
        width: Pixels,
        window: &Window,
        cx: &App,
        font_size: Pixels,
        runs: &[TextRun],
    ) -> Option<Self> {
        if shaped.width() <= width {
            return None;
        }
        if let Some(wrap) = Self::new(shaped, None, width) {
            return Some(wrap);
        }
        Self::logical_rows(shaped, width, window, cx, font_size, runs)
    }

    pub fn bidi(
        shaped: &ShapedLine,
        width: Pixels,
        window: &Window,
        cx: &App,
        font_size: Pixels,
        runs: &[TextRun],
    ) -> Option<Self> {
        if shaped.width() <= width {
            return None;
        }
        Self::logical_rows(shaped, width, window, cx, font_size, runs)
    }

    fn logical_rows(
        shaped: &ShapedLine,
        width: Pixels,
        window: &Window,
        cx: &App,
        font_size: Pixels,
        runs: &[TextRun],
    ) -> Option<Self> {
        // Reordered glyphs cannot be cut by visual x. Break on logical UTF-8
        // boundaries and shape each resulting row as its own bidi line.
        let font = runs.first()?.font.clone();
        let mut wrapper = cx.text_system().line_wrapper(font, font_size);
        let fragments = [LineFragment::Text {
            text: shaped.text.as_ref(),
        }];
        let mut starts: Vec<_> = std::iter::once(0)
            .chain(
                wrapper
                    .wrap_line(&fragments, width, IndentAdjustment::NoIndent)
                    .map(|boundary| boundary.ix)
                    .filter(|&index| index < shaped.len())
                    .map(|index| {
                        if is_grapheme_boundary(&shaped.text, index) {
                            index
                        } else {
                            step_grapheme(&shaped.text, index, false).unwrap_or(0)
                        }
                    }),
            )
            .collect();
        starts.dedup();
        if starts.len() <= 1 {
            return None;
        }
        let mut pieces = Vec::with_capacity(starts.len());
        for (row, &start) in starts.iter().enumerate() {
            let end = starts.get(row + 1).copied().unwrap_or(shaped.len());
            let mut offset = 0;
            let runs: Vec<_> = runs
                .iter()
                .filter_map(|run| {
                    let from = offset.max(start);
                    offset += run.len;
                    let to = offset.min(end);
                    (from < to).then(|| TextRun {
                        len: to - from,
                        ..run.clone()
                    })
                })
                .collect();
            let piece = window.text_system().shape_line(
                shaped.text[start..end].to_owned().into(),
                font_size,
                &runs,
                None,
            );
            pieces.push((row, px(0.), piece));
        }
        Some(Self {
            starts: starts
                .into_iter()
                .map(|index| Start { index, x: px(0.) })
                .collect(),
            pieces,
            hanging: px(0.),
        })
    }

    pub fn source_row(&self, row: usize) -> Option<&ShapedLine> {
        self.pieces
            .get(row)
            .filter(|(index, _, _)| *index == row)
            .map(|(_, _, line)| line)
    }

    pub fn new(shaped: &ShapedLine, math: Option<&InlineMathLine>, width: Pixels) -> Option<Self> {
        Self::with_hanging(shaped, math, width, px(0.))
    }

    pub fn with_hanging(
        shaped: &ShapedLine,
        math: Option<&InlineMathLine>,
        width: Pixels,
        hanging: Pixels,
    ) -> Option<Self> {
        if math.map_or(shaped.width(), |math| math.width) <= width {
            return None;
        }
        let hanging = hanging.min(width / 2.);
        let end = shaped.len();
        let ordinary_breaks: Vec<_> = unicode_linebreak::linebreaks(&shaped.text)
            .map(|(index, _)| index)
            .collect();
        let mut starts = vec![Start {
            index: 0,
            x: px(0.),
        }];
        let mut last_break = None;
        let mut previous = starts[0];
        let mut math_slots = math.into_iter().flat_map(|math| &math.slots).peekable();
        let mut shift = px(0.);
        let mut glyphs = shaped.runs.iter().flat_map(|run| &run.glyphs).peekable();
        while let Some(glyph) = glyphs.next() {
            let index = glyph.index;
            let next = glyphs.peek().map_or(end, |glyph| glyph.index);
            // Reordered glyphs need bidirectional layout; never cut the
            // unwrapped visual stream at nonmonotonic source offsets.
            if next < index {
                return None;
            }
            if index == next || !shaped.text.is_char_boundary(index) {
                continue;
            }
            while let Some(slot) = math_slots.next_if(|slot| slot.display.end <= index) {
                shift = slot.shift_after;
            }
            let slot = math_slots
                .peek()
                .filter(|slot| slot.display.contains(&index));
            if slot.is_some_and(|slot| slot.display.start != index) {
                continue;
            }
            let (x, right) = if let Some(slot) = slot {
                (slot.left, slot.right)
            } else {
                let right = glyphs
                    .peek()
                    .map_or(shaped.width(), |glyph| glyph.position.x);
                (glyph.position.x + shift, right + shift)
            };
            let here = Start { index, x };
            if index > starts.last()?.index
                && (ordinary_breaks.binary_search(&index).is_ok() || slot.is_some())
            {
                last_break = Some(here);
            }
            let row_width = if starts.len() > 1 {
                width - hanging
            } else {
                width
            };
            if right - starts.last()?.x > row_width && index > starts.last()?.index {
                let chosen = last_break.take().unwrap_or(here);
                // A long token can overflow again after wrapping at a word
                // boundary. Keep the token on screen by breaking the next
                // overflowing glyph at its actual shaped boundary.
                starts.push(chosen);
                if right - chosen.x > width - hanging && here.index > chosen.index {
                    starts.push(here);
                }
            }
            previous = here;
        }
        if starts.len() <= 1 || previous.index == 0 {
            return None;
        }
        let mut pieces = Vec::new();
        let mut add_pieces = |start: usize, x: Pixels, text: &ShapedLine| {
            let mut first = start;
            let end = start + text.len();
            let mut pen = x;
            let mut cursor = text.cursor();
            let first_row = starts.partition_point(|row| row.index <= start) - 1;
            for (row, boundary) in starts.iter().enumerate().skip(first_row) {
                let last = starts.get(row + 1).map_or(end, |next| next.index.min(end));
                let piece = cursor.take_until(last - start);
                let width = piece.width();
                if first < last {
                    let inset = if row == 0 { px(0.) } else { hanging };
                    pieces.push((row, pen - boundary.x + inset, piece));
                }
                first = last;
                pen += width;
                if first == end {
                    break;
                }
            }
        };
        if let Some(math) = math {
            for (start, x, text) in &math.pieces {
                add_pieces(*start, *x, text);
            }
        } else {
            add_pieces(0, px(0.), shaped);
        }
        Some(Self {
            starts,
            pieces,
            hanging,
        })
    }

    pub fn len(&self) -> usize {
        self.starts.len()
    }

    pub fn row_for_index(&self, index: usize) -> usize {
        self.starts.partition_point(|row| row.index <= index) - 1
    }

    pub fn start(&self, row: usize) -> Start {
        self.starts[row.min(self.len() - 1)]
    }

    pub fn inset(&self, row: usize) -> Pixels {
        if row == 0 { px(0.) } else { self.hanging }
    }

    pub fn end_index(&self, row: usize, end: usize) -> usize {
        self.starts.get(row + 1).map_or(end, |next| next.index)
    }
}
