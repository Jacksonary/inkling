//! Exact Markdown block indexing for the virtualized native Rich surface.
//!
//! The source string remains authoritative. This module only records block
//! ownership and a few small semantic payloads (fence language, math source,
//! image target and table shape). Parsing happens when a document is loaded or
//! when a caller deliberately rebuilds the index, never from a render frame.
//!
//! Block byte ranges are expanded to complete source lines. A block's range
//! includes the final newline of its last line; the following block starts at
//! the next line's first byte. Top-level roots are therefore non-overlapping.
//! Container ranges only overlap their descendants. Source mode can replace or
//! select a whole block without reconstructing Markdown.
//!
//! Container blocks (`BlockQuote`, `List`, `Item`) overlap their descendants.
//! `root_at_*` is O(log blocks) over the non-overlapping top-level roots, while
//! `block_at_*` returns the innermost block for the source line. This is the
//! distinction between laying out a quote container and finding the Mermaid
//! diagram, table or paragraph inside it.

use std::{collections::HashMap, ops::Range};

#[cfg(test)]
use std::str::Utf8Error;

use pulldown_cmark::{BlockQuoteKind, CodeBlockKind, Event, HeadingLevel, LinkType, Tag, TagEnd};

use crate::rendering::markdown_input::{PositionedEvent, PositionedMarkdown};

use super::{Fenwick, callout, fence_entry, native_markup};

/// Stable only until the next index rebuild.
pub(crate) type BlockId = usize;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BlockKind {
    Paragraph,
    Heading(u8),
    Metadata,
    FencedCode,
    IndentedCode,
    Mermaid,
    PlantUml,
    Markmap,
    DisplayMath,
    Image,
    Table,
    TableStyleComment,
    BlockQuote,
    List { ordered: bool },
    Item,
    Html,
    Rule,
    Footnote,
    Other,
}

impl BlockKind {
    /// Blocks whose rendered surface may replace one or more source lines.
    pub(crate) fn is_visual(self) -> bool {
        matches!(
            self,
            BlockKind::Metadata
                | BlockKind::Mermaid
                | BlockKind::PlantUml
                | BlockKind::Markmap
                | BlockKind::DisplayMath
                | BlockKind::Image
                | BlockKind::Table
        )
    }

    pub(crate) fn is_code(self) -> bool {
        matches!(
            self,
            BlockKind::FencedCode
                | BlockKind::IndentedCode
                | BlockKind::Mermaid
                | BlockKind::PlantUml
                | BlockKind::Markmap
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TableAlignment {
    None,
    Left,
    Center,
    Right,
}

impl From<pulldown_cmark::Alignment> for TableAlignment {
    fn from(value: pulldown_cmark::Alignment) -> Self {
        match value {
            pulldown_cmark::Alignment::None => Self::None,
            pulldown_cmark::Alignment::Left => Self::Left,
            pulldown_cmark::Alignment::Center => Self::Center,
            pulldown_cmark::Alignment::Right => Self::Right,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ImageRef {
    /// Exactly as written in the Markdown destination or safe HTML `src`.
    pub destination: String,
    /// Exact Markdown image title, if present.
    pub title: String,
    /// Plain text gathered from the image label or safe HTML `alt`.
    pub alt: String,
    /// Optional display width in logical pixels.
    pub width: Option<f32>,
    /// Exact edit addresses for a standalone Markdown image's width syntax.
    pub width_source: Option<MarkdownImageWidth>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct MarkdownImageWidth {
    /// Block-relative byte just after the parsed image, before any suffix.
    pub insertion: usize,
    /// The whole width attribute and just its numeric value, respectively.
    pub attribute: Option<(Range<usize>, Range<usize>)>,
}

impl MarkdownImageWidth {
    fn make_relative(&mut self, start: usize) {
        self.insertion -= start;
        if let Some((attribute, number)) = &mut self.attribute {
            attribute.start -= start;
            attribute.end -= start;
            number.start -= start;
            number.end -= start;
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum BlockPayload {
    None,
    Alert(BlockQuoteKind),
    ListItem {
        marker: usize,
        number: Option<u64>,
        task: bool,
    },
    FencedCode {
        info: String,
    },
    Mermaid {
        info: String,
        /// Pulldown's parsed code text, suitable for `MediaProvider::mermaid`.
        source: String,
    },
    PlantUml {
        info: String,
        /// Pulldown's parsed code text, suitable for `MediaProvider::diagram`.
        source: String,
    },
    Markmap {
        info: String,
        /// Pulldown's parsed code text, suitable for `MediaProvider::diagram`.
        source: String,
    },
    DisplayMath {
        /// Pulldown's TeX text without the surrounding `$$` delimiters.
        latex: String,
    },
    Image {
        image: ImageRef,
    },
    Table {
        columns: usize,
        alignments: Vec<TableAlignment>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum DocumentMarkup {
    FootnoteReference { number: usize, label: String },
    FootnoteDefinition(String),
    ReferenceLink(String),
    ReferenceDefinition,
}

impl Default for BlockPayload {
    fn default() -> Self {
        Self::None
    }
}

/// One formula span embedded in a text block. `source_range` is the exact absolute
/// byte range including both `$` delimiters; `latex` is the parser's inner TeX.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct InlineMathSpan {
    pub source_range: Range<usize>,
    pub latex: String,
    /// A display equation on a separate source line within a prose paragraph.
    /// Equations sharing a source line with text use the normal inline advance.
    pub display: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct InlineImageSpan {
    pub source_range: Range<usize>,
    pub image: ImageRef,
    pub html: bool,
}

/// A document image occurrence suitable for full-size preview navigation.
/// The range distinguishes repeated references to the same source file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct DocumentImage {
    pub source: String,
    pub range: Range<usize>,
}

/// One exact source block.
///
/// `lines` uses the same line numbers as `LineDoc`: line zero starts at byte
/// zero, and lines start immediately after each `\n`. `source_range` is the
/// complete half-open byte range from the first line start through the end of
/// the last line, including its trailing newline when one exists.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Block {
    pub id: BlockId,
    pub kind: BlockKind,
    pub source_range: Range<usize>,
    pub lines: Range<usize>,
    pub parent: Option<BlockId>,
    pub depth: usize,
    pub payload: BlockPayload,
    /// Embedded formulas in this block, ordered by source position.
    /// The previews paint inside the shaped line or table cell.
    pub inline_maths: Vec<InlineMathSpan>,
    pub inline_images: Vec<InlineImageSpan>,
}

impl Block {
    pub(crate) fn contains_line(&self, line: usize) -> bool {
        self.lines.contains(&line)
    }
}

/// Additive, source-exact Markdown block index.
///
/// It is intentionally independent of GPUI, the app and `Editor`. Callers may
/// build one index per loaded document revision and query it without touching
/// the Markdown source.
#[derive(Clone, Debug)]
pub(crate) struct BlockIndex {
    blocks: Vec<Block>,
    roots: Vec<BlockId>,
    /// Source byte lengths including each line terminator. Prefix sums map
    /// to line starts without moving every following line after a same-line edit.
    line_bytes: Fenwick,
    /// Innermost block per source line, or `u32::MAX`.
    line_owners: Vec<u32>,
    source_len: usize,
    document_markup: Vec<(Range<usize>, DocumentMarkup)>,
    inline_markup: Vec<(usize, native_markup::CrosslineInlineMarkup)>,
    /// Cross-line opaque inline spans, sorted by start with prefix maximum ends.
    /// Same-line spans already come from the visible row's inline parser.
    link_literals: Vec<(usize, Range<usize>)>,
    callouts: Vec<callout::Callout>,
    footnote_numbers: HashMap<String, usize>,
}

impl Default for BlockIndex {
    fn default() -> Self {
        Builder::new(&PositionedMarkdown::new("")).build(std::iter::empty::<PositionedEvent<'_>>())
    }
}

impl BlockIndex {
    pub(crate) fn requires_native_metadata(&self) -> bool {
        self.blocks
            .first()
            .is_some_and(|block| block.kind == BlockKind::Metadata)
            || !self.document_markup.is_empty()
    }

    pub(crate) fn document_markup(
        &self,
        start: usize,
        end: usize,
    ) -> impl Iterator<Item = &(Range<usize>, DocumentMarkup)> {
        let first = self
            .document_markup
            .partition_point(|(range, _)| range.start < start);
        self.document_markup[first..]
            .iter()
            .take_while(move |(range, _)| range.start < end)
            .filter(move |(range, _)| range.end <= end)
    }

    pub(super) fn inline_markup(
        &self,
        start: usize,
        end: usize,
    ) -> impl Iterator<Item = &native_markup::CrosslineInlineMarkup> {
        // Nested constructs overlap. Use the maximum end of each prefix,
        // rather than assuming the spans themselves are ordered by end.
        let first = self
            .inline_markup
            .partition_point(|(max_end, _)| *max_end <= start);
        self.inline_markup[first..]
            .iter()
            .map(|(_, span)| span)
            .take_while(move |span| span.source_range.start < end)
            .filter(move |span| span.source_range.end > start)
    }

    pub(super) fn callouts(&self) -> &[callout::Callout] {
        &self.callouts
    }

    pub(super) fn foldable_callout(&self, line: usize) -> Option<&callout::Callout> {
        let at = self
            .callouts
            .binary_search_by_key(&line, |callout| callout.header)
            .ok()?;
        self.callouts.get(at)
    }

    pub(super) fn link_literals(
        &self,
        start: usize,
        end: usize,
    ) -> impl Iterator<Item = &Range<usize>> {
        let first = self
            .link_literals
            .partition_point(|(max_end, _)| *max_end <= start);
        self.link_literals[first..]
            .iter()
            .map(|(_, range)| range)
            .take_while(move |range| range.start < end)
            .filter(move |range| range.end > start)
    }

    pub(crate) fn requires_native_inline_markup(&self) -> bool {
        !self.inline_markup.is_empty()
    }

    pub(crate) fn has_inline_markup_after(&self, offset: usize) -> bool {
        self.inline_markup
            .last()
            .is_some_and(|(end, _)| *end >= offset)
            || self
                .link_literals
                .last()
                .is_some_and(|(end, _)| *end >= offset)
    }

    pub(crate) fn footnote_number(&self, label: &str) -> usize {
        self.footnote_numbers
            .get(&label.to_lowercase())
            .copied()
            .unwrap_or(1)
    }

    pub(crate) fn footnote_definition_line(&self, label: &str) -> Option<usize> {
        self.document_markup.iter().find_map(|(range, markup)| {
            let DocumentMarkup::FootnoteDefinition(definition) = markup else {
                return None;
            };
            (definition.to_lowercase() == label).then(|| self.line_of_byte(range.start))
        })
    }

    pub(crate) fn has_document_markup_after(&self, offset: usize) -> bool {
        self.document_markup
            .last()
            .is_some_and(|(range, _)| range.end >= offset)
    }

    pub(crate) fn requires_native_inline_images(&self) -> bool {
        self.blocks.iter().any(|block| {
            block.inline_images.iter().any(|span| span.html)
                || (block.kind == BlockKind::Table && !block.inline_images.is_empty())
        })
    }

    pub(crate) fn requires_native_math(&self) -> bool {
        self.blocks.iter().any(|block| {
            (block.kind == BlockKind::Table && !block.inline_maths.is_empty())
                || (block.kind == BlockKind::DisplayMath && block.parent.is_some())
                || block.inline_maths.iter().any(|span| {
                    self.line_of_byte(span.source_range.start)
                        != self.line_of_byte(span.source_range.end.saturating_sub(1))
                })
        })
    }

    pub(crate) fn new(source: &str) -> Self {
        Self::from_streaming_markdown(&PositionedMarkdown::new(source))
    }

    fn from_streaming_markdown(input: &PositionedMarkdown<&str>) -> Self {
        let mut builder = Builder::new(input);
        input.with_stream(|stream| {
            builder.add_reference_spans(stream.reference_spans());
            builder.build(stream.events())
        })
    }

    /// Reuse the same source facts as the Reading and export AST.
    pub(crate) fn from_positioned_markdown(input: &PositionedMarkdown<impl AsRef<str>>) -> Self {
        let mut builder = Builder::new(input);
        builder.add_reference_spans(
            input
                .reference_definitions()
                .iter()
                .map(|def| def.span.clone()),
        );
        builder.build(input.raw_events())
    }

    /// Build the native Rich view index while one newly typed opener remains a
    /// draft paragraph. Only that source line is masked for the parser; all
    /// byte ranges still refer to the untouched note. Committed documents and
    /// Source mode continue to use [`Self::new`] and exact CommonMark pairing.
    pub(crate) fn new_with_draft_fence(source: &str, line: usize) -> Self {
        match fence_entry::masked_source(source, line) {
            // Draft fence masking is a transient, editor-only input. Its
            // events do not belong in the cache for the unmasked revision.
            Some(masked) => Self::new(&masked),
            None => Self::new(source),
        }
    }

    /// Parse UTF-8 Markdown bytes without retaining a borrow of the input.
    #[cfg(test)]
    pub(crate) fn from_bytes(bytes: &[u8]) -> Result<Self, Utf8Error> {
        std::str::from_utf8(bytes).map(Self::new)
    }

    pub(crate) fn blocks(&self) -> &[Block] {
        &self.blocks
    }

    pub(crate) fn block(&self, id: BlockId) -> Option<&Block> {
        self.blocks.get(id)
    }

    /// Return every image the parser will preview, in source order. Standalone
    /// images use their line range; inline and HTML images keep their exact
    /// spans. Code fences, disabled raw HTML, and unsafe sources are excluded.
    pub(crate) fn document_images(&self) -> Vec<DocumentImage> {
        let mut images = Vec::new();
        for block in &self.blocks {
            if let BlockPayload::Image { image } = &block.payload {
                images.push(DocumentImage {
                    source: image.destination.clone(),
                    range: block.source_range.clone(),
                });
            }
            for span in &block.inline_images {
                images.push(DocumentImage {
                    source: span.image.destination.clone(),
                    range: span.source_range.clone(),
                });
            }
        }
        images.sort_unstable_by(|a, b| {
            (a.range.start, a.range.end, &a.source).cmp(&(b.range.start, b.range.end, &b.source))
        });
        images.dedup_by(|current, previous| {
            current.range == previous.range && current.source == previous.source
        });
        images
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.blocks.len()
    }

    pub(crate) fn line_count(&self) -> usize {
        self.line_bytes.len()
    }

    pub(crate) fn source_len(&self) -> usize {
        self.source_len
    }

    #[cfg(test)]
    pub(crate) fn line_starts(&self) -> Vec<usize> {
        (0..self.line_count())
            .map(|line| self.line_bytes.prefix(line))
            .collect()
    }

    /// Byte on a newline belongs to the line containing that newline.
    pub(crate) fn line_of_byte(&self, byte: usize) -> usize {
        let byte = byte.min(self.source_len);
        self.line_bytes.index_at(byte)
    }

    /// Whole source line including its `\n`, when present.
    pub(crate) fn line_source_range(&self, line: usize) -> Range<usize> {
        let line = line.min(self.line_count().saturating_sub(1));
        let start = self.line_bytes.prefix(line);
        let end = self.line_bytes.prefix(line + 1);
        start..end
    }

    /// Source line excluding only its final `\n`. This matches `LineDoc`.
    pub(crate) fn line_content_range(&self, line: usize) -> Range<usize> {
        let range = self.line_source_range(line);
        let end = if line + 1 < self.line_count() {
            range.end.saturating_sub(1)
        } else {
            range.end
        };
        range.start..end.max(range.start)
    }

    pub(crate) fn line_owner(&self, line: usize) -> Option<BlockId> {
        let owner = *self.line_owners.get(line)?;
        (owner != u32::MAX).then_some(owner as usize)
    }

    /// Innermost block on a source line. O(1) after index construction.
    pub(crate) fn block_at_line(&self, line: usize) -> Option<&Block> {
        self.line_owner(line).and_then(|id| self.blocks.get(id))
    }

    /// Innermost block containing a source byte. O(log lines).
    pub(crate) fn block_at_byte(&self, byte: usize) -> Option<&Block> {
        self.block_at_line(self.line_of_byte(byte))
    }

    /// Top-level non-overlapping block on a line. O(log blocks).
    pub(crate) fn root_at_line(&self, line: usize) -> Option<&Block> {
        let index = self
            .roots
            .partition_point(|id| self.blocks[*id].lines.start <= line);
        let id = *self.roots.get(index.checked_sub(1)?)?;
        self.blocks[id]
            .lines
            .contains(&line)
            .then_some(&self.blocks[id])
    }

    /// Top-level blocks intersect a half-open source-line interval.
    ///
    /// The returned iterator is ordered by source position and costs
    /// O(log roots + output length).
    #[cfg(test)]
    pub(crate) fn roots_intersecting(
        &self,
        lines: Range<usize>,
    ) -> impl Iterator<Item = BlockId> + '_ {
        let first = self
            .roots
            .partition_point(|id| self.blocks[*id].lines.end <= lines.start);
        let blocks = &self.blocks;
        let roots = &self.roots;
        roots[first..]
            .iter()
            .copied()
            .take_while(move |id| blocks[*id].lines.start < lines.end)
    }

    /// Parent chain from the immediate parent outwards.
    pub(crate) fn ancestors(&self, id: BlockId) -> impl Iterator<Item = BlockId> + '_ {
        std::iter::successors(
            self.blocks.get(id).and_then(|block| block.parent),
            |parent| self.blocks[*parent].parent,
        )
    }

    /// Root-to-innermost container path for a source line.
    #[cfg(test)]
    pub(crate) fn path_at_line(&self, line: usize) -> Vec<BlockId> {
        let Some(mut id) = self.line_owner(line) else {
            return Vec::new();
        };
        let mut path = vec![id];
        while let Some(parent) = self.blocks[id].parent {
            path.push(parent);
            id = parent;
        }
        path.reverse();
        path
    }

    /// The closest block on the line whose kind satisfies `wanted`.
    pub(crate) fn kind_at_line(
        &self,
        line: usize,
        wanted: impl Fn(BlockKind) -> bool,
    ) -> Option<&Block> {
        let mut current = self.line_owner(line);
        while let Some(id) = current {
            let block = &self.blocks[id];
            if wanted(block.kind) {
                return Some(block);
            }
            current = block.parent;
        }
        None
    }

    /// Structural list nesting for a source line, as `(depth, ordered)`.
    ///
    /// `depth` is zero for a top-level list and counts every enclosing parsed
    /// `List`, so it is independent of the document's spaces-per-level setting.
    /// `ordered` describes the innermost list. `None` means the line is outside
    /// a list.
    pub(crate) fn list_depth_at_line(&self, line: usize) -> Option<(usize, bool)> {
        let mut current = self.line_owner(line);
        let mut depth = 0usize;
        let mut ordered = false;
        while let Some(id) = current {
            let block = &self.blocks[id];
            if let BlockKind::List {
                ordered: current_ordered,
            } = block.kind
            {
                if depth == 0 {
                    ordered = current_ordered;
                }
                depth += 1;
            }
            current = block.parent;
        }
        depth.checked_sub(1).map(|depth| (depth, ordered))
    }

    /// Keep the same top-level plain paragraph and shift later blocks after
    /// a line split/join. The caller verifies both versions of the complete
    /// paragraph contain ordinary prose only and no other Markdown block is
    /// touched. `line_starts` also includes newly created trailing blank lines.
    pub(super) fn rebase_plain_paragraph(
        &mut self,
        id: BlockId,
        edited_end: usize,
        paragraph: Range<usize>,
        paragraph_end: usize,
        line_starts: Vec<usize>,
        source_len: usize,
    ) -> bool {
        let Some(old) = self.blocks.get(id) else {
            return false;
        };
        let old_lines = old.lines.start..old.lines.end.max(edited_end);
        let boundary = self.line_bytes.prefix(old_lines.end);
        if old.kind != BlockKind::Paragraph
            || old.parent.is_some()
            || paragraph.is_empty()
            || paragraph.start != old_lines.start
            || paragraph.len() > line_starts.len()
            || self.line_owners[old.lines.clone()]
                .iter()
                .any(|&owner| owner as usize != id)
            || self.line_owners[old.lines.end..old_lines.end]
                .iter()
                .any(|&owner| owner != u32::MAX)
            || self
                .document_markup(old.source_range.start, boundary)
                .next()
                .is_some()
            || self
                .inline_markup(old.source_range.start, boundary)
                .next()
                .is_some()
            || self
                .link_literals(old.source_range.start, boundary)
                .next()
                .is_some()
            || !old.inline_maths.is_empty()
            || !old.inline_images.is_empty()
            || self.blocks[id + 1..]
                .iter()
                .any(|block| block.source_range.start < boundary)
        {
            return false;
        }

        let byte_delta = source_len as isize - self.source_len as isize;
        let line_delta = line_starts.len() as isize - old_lines.len() as isize;
        let replacement_end = old_lines.start + line_starts.len();
        let new_boundary = boundary.saturating_add_signed(byte_delta);
        let old_lines_end = old_lines.end;
        let mut widths = self.line_bytes.values();
        widths.splice(
            old_lines.clone(),
            widths_from_offsets(&line_starts, new_boundary),
        );
        self.line_bytes.reset(widths.into_iter());
        self.line_owners.splice(
            old_lines,
            std::iter::repeat_n(id as u32, paragraph.len()).chain(std::iter::repeat_n(
                u32::MAX,
                replacement_end - paragraph.end,
            )),
        );
        self.source_len = source_len;
        for callout in &mut self.callouts {
            if callout.header >= old_lines_end {
                callout.header = callout.header.saturating_add_signed(line_delta);
                callout.end = callout.end.saturating_add_signed(line_delta);
            }
        }
        self.blocks[id].source_range.end = paragraph_end;
        self.blocks[id].lines = paragraph;
        for block in &mut self.blocks[id + 1..] {
            shift_range(&mut block.lines, line_delta);
            shift_range(&mut block.source_range, byte_delta);
            if let BlockPayload::ListItem { marker, .. } = &mut block.payload {
                *marker = marker.saturating_add_signed(byte_delta);
            }
            for span in &mut block.inline_maths {
                shift_range(&mut span.source_range, byte_delta);
            }
            for span in &mut block.inline_images {
                shift_range(&mut span.source_range, byte_delta);
            }
        }
        for (range, _) in &mut self.document_markup {
            if range.start >= boundary {
                shift_range(range, byte_delta);
            }
        }
        for (max_end, span) in &mut self.inline_markup {
            if span.source_range.start >= boundary {
                *max_end = max_end.saturating_add_signed(byte_delta);
                shift_range(&mut span.source_range, byte_delta);
                shift_range(&mut span.style_range, byte_delta);
                for hidden in &mut span.hidden {
                    shift_range(hidden, byte_delta);
                }
            }
        }
        for (max_end, range) in &mut self.link_literals {
            if range.start >= boundary {
                *max_end = max_end.saturating_add_signed(byte_delta);
                shift_range(range, byte_delta);
            }
        }
        true
    }

    /// Fast range rebasing for an edit that stays on one source line and does
    /// not change a visual block whose payload is stored in this index.
    ///
    /// The caller must rebuild after adding/removing a newline, after an edit
    /// to a fence/table/math/image marker, or when it wants newly parsed
    /// semantics. A `false` result means the caller should rebuild instead.
    pub(crate) fn rebase_single_line_edit(&mut self, edit: Range<usize>, inserted: &str) -> bool {
        self.rebase_single_line_edit_impl(edit, inserted, false)
    }

    /// Fast rebasing for an edit restricted to one table cell's content. The
    /// caller normalizes the input so cells and columns keep their exact shape;
    /// only byte ranges move. Media/TeX payloads still require a rebuild.
    pub(crate) fn rebase_table_cell_edit(&mut self, edit: Range<usize>, inserted: &str) -> bool {
        self.rebase_single_line_edit_impl(edit, inserted, true)
    }

    /// Demote one isolated top-level heading after text is inserted before its
    /// marker. Callers prove the new line is a paragraph and that blank lines
    /// isolate the block; this method verifies the old structural shape and
    /// rebases every later source range.
    pub(crate) fn rebase_heading_prefix_to_paragraph(
        &mut self,
        edit: Range<usize>,
        inserted: &str,
    ) -> bool {
        let line = self.line_of_byte(edit.start);
        let Some(block) = self.root_at_line(line) else {
            return false;
        };
        let expected_lines = line..line + 1;
        if block.parent.is_some()
            || !matches!(block.kind, BlockKind::Heading(_))
            || block.lines != expected_lines
            || block.source_range.start != self.line_bytes.prefix(line)
        {
            return false;
        }
        let id = block.id;
        if !self.rebase_single_line_edit_impl(edit, inserted, false) {
            return false;
        }
        let block = &mut self.blocks[id];
        block.kind = BlockKind::Paragraph;
        block.payload = BlockPayload::None;
        true
    }

    /// Insert one blank source line before a top-level paragraph. The
    /// caller has already proved the new blank cannot change the paragraph's
    /// CommonMark meaning. Existing content and every nested parser payload
    /// stay byte-identical; only their absolute ranges and row ownership move.
    pub(super) fn rebase_leading_blank_line_insert(
        &mut self,
        line: usize,
        inserted_len: usize,
        source_len: usize,
    ) -> bool {
        if inserted_len == 0
            || line >= self.line_count()
            || source_len != self.source_len.saturating_add(inserted_len)
        {
            return false;
        }
        let boundary = self.line_bytes.prefix(line);
        let Some(block) = self.root_at_line(line) else {
            return false;
        };
        if block.parent.is_some()
            || block.kind != BlockKind::Paragraph
            || block.lines.start != line
            || block.source_range.start != boundary
        {
            return false;
        }

        let mut widths = self.line_bytes.values();
        widths.splice(line..line, std::iter::once(inserted_len));
        self.line_bytes.reset(widths.into_iter());
        self.line_owners
            .splice(line..line, std::iter::once(u32::MAX));

        for block in &mut self.blocks {
            if block.lines.start < line {
                continue;
            }
            shift_range(&mut block.lines, 1);
            shift_range(&mut block.source_range, inserted_len as isize);
            if let BlockPayload::ListItem { marker, .. } = &mut block.payload {
                *marker = marker.saturating_add(inserted_len);
            }
            for span in &mut block.inline_maths {
                shift_range(&mut span.source_range, inserted_len as isize);
            }
            for span in &mut block.inline_images {
                shift_range(&mut span.source_range, inserted_len as isize);
            }
        }
        for (range, _) in &mut self.document_markup {
            if range.start >= boundary {
                shift_range(range, inserted_len as isize);
            }
        }
        for (max_end, span) in &mut self.inline_markup {
            if span.source_range.start >= boundary {
                *max_end = max_end.saturating_add(inserted_len);
                shift_range(&mut span.source_range, inserted_len as isize);
                shift_range(&mut span.style_range, inserted_len as isize);
                for hidden in &mut span.hidden {
                    shift_range(hidden, inserted_len as isize);
                }
            }
        }
        for (max_end, range) in &mut self.link_literals {
            if range.start >= boundary {
                *max_end = max_end.saturating_add(inserted_len);
                shift_range(range, inserted_len as isize);
            }
        }
        for callout in &mut self.callouts {
            if callout.header >= line {
                callout.header += 1;
                callout.end += 1;
            }
        }
        self.source_len = source_len;
        true
    }

    /// Remove the exact blank line immediately before a top-level paragraph.
    /// This is the inverse of [`Self::rebase_leading_blank_line_insert`] and is
    /// used by structural undo/redo without rebuilding the whole index.
    pub(super) fn rebase_leading_blank_line_remove(
        &mut self,
        line: usize,
        removed_len: usize,
        source_len: usize,
    ) -> bool {
        if removed_len == 0
            || line + 1 >= self.line_count()
            || self.line_owner(line).is_some()
            || self.line_bytes.values().get(line).copied() != Some(removed_len)
            || source_len != self.source_len.saturating_sub(removed_len)
        {
            return false;
        }
        let boundary = self.line_bytes.prefix(line).saturating_add(removed_len);
        let Some(block) = self.root_at_line(line + 1) else {
            return false;
        };
        if block.parent.is_some()
            || block.kind != BlockKind::Paragraph
            || block.lines.start != line + 1
            || block.source_range.start != boundary
        {
            return false;
        }

        let mut widths = self.line_bytes.values();
        widths.remove(line);
        self.line_bytes.reset(widths.into_iter());
        self.line_owners.remove(line);

        for block in &mut self.blocks {
            if block.lines.start <= line {
                continue;
            }
            shift_range(&mut block.lines, -1);
            shift_range(&mut block.source_range, -(removed_len as isize));
            if let BlockPayload::ListItem { marker, .. } = &mut block.payload {
                *marker = marker.saturating_sub(removed_len);
            }
            for span in &mut block.inline_maths {
                shift_range(&mut span.source_range, -(removed_len as isize));
            }
            for span in &mut block.inline_images {
                shift_range(&mut span.source_range, -(removed_len as isize));
            }
        }
        for (range, _) in &mut self.document_markup {
            if range.start >= boundary {
                shift_range(range, -(removed_len as isize));
            }
        }
        for (max_end, span) in &mut self.inline_markup {
            if span.source_range.start >= boundary {
                *max_end = max_end.saturating_sub(removed_len);
                shift_range(&mut span.source_range, -(removed_len as isize));
                shift_range(&mut span.style_range, -(removed_len as isize));
                for hidden in &mut span.hidden {
                    shift_range(hidden, -(removed_len as isize));
                }
            }
        }
        for (max_end, range) in &mut self.link_literals {
            if range.start >= boundary {
                *max_end = max_end.saturating_sub(removed_len);
                shift_range(range, -(removed_len as isize));
            }
        }
        for callout in &mut self.callouts {
            if callout.header > line {
                callout.header -= 1;
                callout.end -= 1;
            }
        }
        self.source_len = source_len;
        true
    }

    #[cfg(feature = "harness-observability")]
    pub(crate) fn exactly_matches(&self, other: &Self) -> bool {
        self.blocks == other.blocks
            && self.roots == other.roots
            && self.line_bytes.values() == other.line_bytes.values()
            && self.line_owners == other.line_owners
            && self.source_len == other.source_len
            && self.document_markup == other.document_markup
            && self.inline_markup == other.inline_markup
            && self.link_literals == other.link_literals
            && self.footnote_numbers == other.footnote_numbers
            && format!("{:?}", self.callouts) == format!("{:?}", other.callouts)
    }

    fn rebase_single_line_edit_impl(
        &mut self,
        edit: Range<usize>,
        inserted: &str,
        allow_table: bool,
    ) -> bool {
        if edit.start > edit.end || edit.end > self.source_len || inserted.contains('\n') {
            return false;
        }
        let line = self.line_of_byte(edit.start);
        let content_end = if line + 1 < self.line_count() {
            self.line_bytes.prefix(line + 1).saturating_sub(1)
        } else {
            self.source_len
        };
        if edit.end > content_end {
            return false;
        }

        if self
            .link_literals(edit.start, edit.end.max(edit.start.saturating_add(1)))
            .next()
            .is_some()
        {
            // Editing opaque source can unpair it. Let the normal index
            // builder decide whether its later lines still belong to it.
            return false;
        }

        // An edit inside an inline formula changes its TeX payload and must
        // reparse. Edits elsewhere on the line can safely shift the exact span.
        for block in &self.blocks {
            if !block.lines.contains(&line) {
                continue;
            }
            for span in &block.inline_maths {
                if edit.start < span.source_range.end && edit.end > span.source_range.start {
                    return false;
                }
            }
            if block.inline_images.iter().any(|span| {
                edit.start < span.source_range.end && edit.end > span.source_range.start
            }) {
                return false;
            }
        }

        // Payloads such as TeX, Mermaid source or image destinations cannot be
        // patched safely without reparsing their delimiters.
        let mut owner = self.line_owner(line);
        let mut table_owner = false;
        while let Some(id) = owner {
            let kind = self.blocks[id].kind;
            if kind == BlockKind::Table {
                table_owner = true;
            }
            if kind.is_visual() && !(allow_table && kind == BlockKind::Table) {
                return false;
            }
            owner = self.blocks[id].parent;
        }
        if allow_table && !table_owner {
            return false;
        }

        let old_len = edit.end - edit.start;
        let new_len = inserted.len();
        let Some(delta) = (new_len as isize).checked_sub(old_len as isize) else {
            return false;
        };
        let Some(new_source_len) = self.source_len.checked_add_signed(delta) else {
            return false;
        };

        self.line_bytes.add(line, delta);
        self.source_len = new_source_len;

        for block in &mut self.blocks {
            if block.lines.end <= line {
                continue;
            }
            if block.lines.start > line {
                shift_range(&mut block.source_range, delta);
            } else {
                // A block that owns this source line keeps its line start,
                // even when text is inserted in column zero.
                block.source_range.end = block.source_range.end.saturating_add_signed(delta);
            }
            if let BlockPayload::ListItem { marker, .. } = &mut block.payload {
                *marker = remap_start(*marker, &edit, delta as i64);
            }
            for span in &mut block.inline_maths {
                span.source_range.start = remap_start(span.source_range.start, &edit, delta as i64);
                span.source_range.end =
                    remap_end(span.source_range.end, &edit, new_len, delta as i64);
            }
            for span in &mut block.inline_images {
                span.source_range.start = remap_start(span.source_range.start, &edit, delta as i64);
                span.source_range.end =
                    remap_end(span.source_range.end, &edit, new_len, delta as i64);
            }
        }
        for (range, _) in &mut self.document_markup {
            range.start = remap_start(range.start, &edit, delta as i64);
            range.end = remap_end(range.end, &edit, new_len, delta as i64);
        }
        for (max_end, span) in &mut self.inline_markup {
            *max_end = remap_end(*max_end, &edit, new_len, delta as i64);
            rebase_range(&mut span.source_range, &edit, new_len, delta as i64);
            rebase_range(&mut span.style_range, &edit, new_len, delta as i64);
            for range in &mut span.hidden {
                rebase_range(range, &edit, new_len, delta as i64);
            }
        }
        for (max_end, range) in &mut self.link_literals {
            *max_end = remap_end(*max_end, &edit, new_len, delta as i64);
            rebase_range(range, &edit, new_len, delta as i64);
        }
        true
    }
}

fn remap_start(pos: usize, edit: &Range<usize>, delta: i64) -> usize {
    if pos < edit.start {
        pos
    } else if pos >= edit.end {
        pos.checked_add_signed(delta as isize).unwrap_or(pos)
    } else {
        edit.start
    }
}

fn shift_range(range: &mut Range<usize>, delta: isize) {
    range.start = range.start.saturating_add_signed(delta);
    range.end = range.end.saturating_add_signed(delta);
}

fn remap_end(pos: usize, edit: &Range<usize>, inserted_len: usize, delta: i64) -> usize {
    if pos <= edit.start {
        pos
    } else if pos >= edit.end {
        pos.checked_add_signed(delta as isize).unwrap_or(pos)
    } else {
        edit.start.saturating_add(inserted_len)
    }
}

fn rebase_range(range: &mut Range<usize>, edit: &Range<usize>, inserted_len: usize, delta: i64) {
    range.start = remap_start(range.start, edit, delta);
    range.end = remap_end(range.end, edit, inserted_len, delta);
}

// ---------------------------------------------------------------------------
// Parsing
// ---------------------------------------------------------------------------

struct Builder<'a> {
    source: &'a str,
    render_html: bool,
    blocks: Vec<Block>,
    stack: Vec<BlockId>,
    images: HashMap<BlockId, Vec<ImageCandidate>>,
    active_image: Option<ActiveImage>,
    math: HashMap<BlockId, MathCandidate>,
    code_bodies: HashMap<BlockId, String>,
    html_bodies: HashMap<BlockId, String>,
    diagrams: HashMap<BlockId, DiagramCandidate>,
    list_numbers: Vec<Option<u64>>,
    document_markup: Vec<(Range<usize>, DocumentMarkup)>,
    inline_markup: Vec<native_markup::CrosslineInlineMarkup>,
    link_literals: Vec<Range<usize>>,
    active_crossline_link: Option<CrosslineLink>,
    footnote_numbers: HashMap<String, usize>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DiagramKind {
    Mermaid,
    PlantUml,
    Markmap,
}

struct DiagramCandidate {
    kind: DiagramKind,
    info: String,
}

struct ImageCandidate {
    range: Range<usize>,
    destination: String,
    title: String,
    alt: String,
}

struct ActiveImage {
    owner: BlockId,
    range: Range<usize>,
    destination: String,
    title: String,
    alt: String,
}

struct MathCandidate {
    range: Range<usize>,
    latex: String,
    count: usize,
}

struct CrosslineLink {
    range: Range<usize>,
    label_end: usize,
    target: String,
}

impl<'a> Builder<'a> {
    fn new(input: &'a PositionedMarkdown<impl AsRef<str>>) -> Self {
        let mut builder = Self {
            source: input.source(),
            render_html: input.front_matter().render_html(),
            blocks: Vec::new(),
            stack: Vec::new(),
            images: HashMap::new(),
            active_image: None,
            math: HashMap::new(),
            code_bodies: HashMap::new(),
            html_bodies: HashMap::new(),
            diagrams: HashMap::new(),
            list_numbers: Vec::new(),
            document_markup: Vec::new(),
            inline_markup: Vec::new(),
            link_literals: Vec::new(),
            active_crossline_link: None,
            footnote_numbers: HashMap::new(),
        };
        if let Some(span) = input.front_matter_span() {
            builder.leaf(BlockKind::Metadata, 0..span.end);
        }
        builder
    }

    fn add_reference_spans(&mut self, spans: impl IntoIterator<Item = Range<usize>>) {
        self.document_markup.extend(
            spans
                .into_iter()
                .map(|span| (span, DocumentMarkup::ReferenceDefinition)),
        );
    }

    fn build<'event>(
        mut self,
        events: impl IntoIterator<Item = impl std::borrow::Borrow<PositionedEvent<'event>>>,
    ) -> BlockIndex {
        for positioned in events {
            let PositionedEvent { event, span, .. } = positioned.borrow();
            let range = span.clone();
            if let Some(link) = &mut self.active_crossline_link
                && range.start > link.range.start
                && range.end < link.range.end
            {
                link.label_end = link.label_end.max(range.end);
            }
            if matches!(
                event,
                Event::Code(_)
                    | Event::InlineHtml(_)
                    | Event::Start(Tag::Link { .. } | Tag::Image { .. })
            ) && self.source[range.clone()].contains('\n')
            {
                self.link_literals.push(range.clone());
            }
            match event {
                Event::Start(tag) => self.start(tag, range),
                Event::End(end) => self.end(*end, range),
                Event::TaskListMarker(_) => {
                    if let Some(item) = self
                        .stack
                        .iter()
                        .rev()
                        .copied()
                        .find(|&id| self.blocks[id].kind == BlockKind::Item)
                        && let BlockPayload::ListItem { task, .. } = &mut self.blocks[item].payload
                    {
                        *task = true;
                    }
                }
                Event::Text(text) => {
                    if let Some(image) = &mut self.active_image {
                        image.alt.push_str(text);
                    }
                    if let Some(id) = self.active_code_block() {
                        self.code_bodies.entry(id).or_default().push_str(text);
                    }
                    if let Some(id) = self.active_html_block() {
                        self.html_bodies.entry(id).or_default().push_str(text);
                    }
                }
                Event::Code(text) => {
                    if let Some(image) = &mut self.active_image {
                        image.alt.push_str(text);
                    }
                }
                Event::InlineMath(text) => {
                    if let Some(image) = &mut self.active_image {
                        image.alt.push_str(text);
                    } else if let Some(owner) = self.inline_math_owner() {
                        self.blocks[owner].inline_maths.push(InlineMathSpan {
                            source_range: range,
                            latex: text.to_string(),
                            display: false,
                        });
                    }
                }
                Event::DisplayMath(text) => {
                    if let Some(image) = &mut self.active_image {
                        image.alt.push_str(text);
                        continue;
                    }
                    if let Some(owner) = self.inline_math_owner() {
                        let display = self.display_math_has_own_line(&range);
                        let multiline = self.source[range.clone()].contains('\n');
                        if multiline && display {
                            self.display_math_leaf(text.as_ref(), range);
                            continue;
                        }
                        self.blocks[owner].inline_maths.push(InlineMathSpan {
                            source_range: range.clone(),
                            latex: text.to_string(),
                            display,
                        });
                    }
                    self.display_math(text.as_ref(), range);
                }
                Event::Html(text) => {
                    if let Some(id) = self.active_html_block() {
                        self.html_bodies.entry(id).or_default().push_str(text);
                    }
                }
                Event::InlineHtml(text) if self.render_html && self.active_image.is_none() => {
                    if let Some(owner) = self.inline_math_owner()
                        && let Some((destination, width, alt)) =
                            crate::rendering::html_image_preview_with_alt(text)
                    {
                        self.blocks[owner].inline_images.push(InlineImageSpan {
                            source_range: range,
                            image: ImageRef {
                                destination,
                                title: String::new(),
                                alt,
                                width,
                                width_source: None,
                            },
                            html: true,
                        });
                    }
                }
                Event::SoftBreak | Event::HardBreak => {
                    if let Some(image) = &mut self.active_image {
                        image.alt.push(' ');
                    }
                }
                Event::FootnoteReference(label) => {
                    let next = self.footnote_numbers.len() + 1;
                    let label = label.to_lowercase();
                    let number = *self.footnote_numbers.entry(label.clone()).or_insert(next);
                    self.document_markup
                        .push((range, DocumentMarkup::FootnoteReference { number, label }));
                }
                Event::Rule => self.leaf(BlockKind::Rule, range),
                _ => {}
            }
        }

        // Pulldown balances its events. This is only a defensive fallback for
        // a future parser change.
        while let Some(id) = self.stack.pop() {
            self.finish_range(id, self.source.len());
        }

        let line_starts = line_starts(self.source);
        let line_count = line_starts.len();
        for block in &mut self.blocks {
            let (lines, source_range) =
                source_lines(self.source, &line_starts, &block.source_range);
            block.lines = lines;
            if let BlockPayload::Image { image } = &mut block.payload
                && let Some(width_source) = &mut image.width_source
            {
                width_source.make_relative(source_range.start);
            }
            block.source_range = source_range;
        }

        let roots = self
            .blocks
            .iter()
            .filter(|block| block.parent.is_none())
            .map(|block| block.id)
            .collect();
        let line_owners = line_owners(&self.blocks, line_count);
        self.document_markup.sort_by_key(|(range, _)| range.start);
        self.inline_markup
            .sort_by_key(|span| span.source_range.start);

        self.link_literals.sort_unstable_by_key(|range| range.start);
        let callouts = callout::collect(
            self.source,
            &line_starts,
            &self.blocks,
            &line_owners,
            &self.link_literals,
        );

        BlockIndex {
            blocks: self.blocks,
            roots,
            line_bytes: Fenwick::build(widths_from_offsets(&line_starts, self.source.len())),
            line_owners,
            callouts,
            source_len: self.source.len(),
            document_markup: self.document_markup,
            inline_markup: self
                .inline_markup
                .into_iter()
                .scan(0, |max_end, span| {
                    *max_end = (*max_end).max(span.source_range.end);
                    Some((*max_end, span))
                })
                .collect(),
            link_literals: self
                .link_literals
                .into_iter()
                .scan(0, |max_end, range| {
                    *max_end = (*max_end).max(range.end);
                    Some((*max_end, range))
                })
                .collect(),
            footnote_numbers: self.footnote_numbers,
        }
    }

    fn start(&mut self, tag: &Tag<'_>, range: Range<usize>) {
        // Quoted inline markup needs cross-line records because the native row
        // parser is line-local. Strikethrough is tracked everywhere so the
        // same GFM span can continue onto the next paragraph line.
        let quoted = self
            .stack
            .iter()
            .any(|&id| self.blocks[id].kind == BlockKind::BlockQuote);
        if matches!(
            tag,
            Tag::Strong | Tag::Emphasis | Tag::Strikethrough | Tag::Link { .. }
        ) && self.active_image.is_none()
            && (matches!(tag, Tag::Strikethrough) || quoted)
        {
            let markup = &self.source[range.clone()];
            if markup.contains('\n') {
                if let Some((style, delimiter)) = native_markup::inline_delimiter_style(tag, markup)
                    && markup.len() > delimiter * 2
                {
                    self.inline_markup
                        .push(native_markup::CrosslineInlineMarkup::new(
                            range.clone(),
                            range.start + delimiter..range.end - delimiter,
                            style,
                            None,
                        ));
                } else if let Tag::Link { dest_url, .. } = tag
                    && markup.starts_with('[')
                {
                    self.active_crossline_link = Some(CrosslineLink {
                        range: range.clone(),
                        label_end: range.start + 1,
                        target: dest_url.to_string(),
                    });
                }
            }
        }
        match tag {
            Tag::Paragraph => self.open(BlockKind::Paragraph, BlockPayload::None, range),
            Tag::Heading { level, .. } => self.open(
                BlockKind::Heading(heading_number(*level)),
                BlockPayload::None,
                range,
            ),
            Tag::BlockQuote(alert) => self.open(
                BlockKind::BlockQuote,
                alert.map_or(BlockPayload::None, BlockPayload::Alert),
                range,
            ),
            Tag::CodeBlock(CodeBlockKind::Fenced(info)) => {
                let info = info.trim().to_owned();
                let diagram = diagram_info(&info);
                let kind = match diagram.as_ref().map(|diagram| diagram.0) {
                    Some(DiagramKind::Mermaid) => BlockKind::Mermaid,
                    Some(DiagramKind::PlantUml) => BlockKind::PlantUml,
                    Some(DiagramKind::Markmap) => BlockKind::Markmap,
                    None => BlockKind::FencedCode,
                };
                let id = self.push(kind, BlockPayload::FencedCode { info }, range);
                if let Some((kind, info)) = diagram {
                    self.code_bodies.insert(id, String::new());
                    self.diagrams.insert(id, DiagramCandidate { kind, info });
                }
            }
            Tag::CodeBlock(CodeBlockKind::Indented) => {
                self.open(BlockKind::IndentedCode, BlockPayload::None, range)
            }
            Tag::HtmlBlock => {
                let id = self.push(BlockKind::Html, BlockPayload::None, range);
                self.html_bodies.insert(id, String::new());
            }
            Tag::List(start) => {
                self.list_numbers.push(*start);
                self.open(
                    BlockKind::List {
                        ordered: start.is_some(),
                    },
                    BlockPayload::None,
                    range,
                );
            }
            Tag::Item => {
                let number = self.list_numbers.last_mut().and_then(|number| {
                    let value = (*number)?;
                    *number = Some(value.saturating_add(1));
                    Some(value)
                });
                let marker = range.start;
                self.open(
                    BlockKind::Item,
                    BlockPayload::ListItem {
                        marker,
                        number,
                        task: false,
                    },
                    range,
                );
            }
            Tag::FootnoteDefinition(label) => {
                if let Some(end) = self.source[range.clone()].find("]:") {
                    self.document_markup.push((
                        range.start..range.start + end + 2,
                        DocumentMarkup::FootnoteDefinition(label.to_string()),
                    ));
                }
                self.open(BlockKind::Footnote, BlockPayload::None, range);
            }
            Tag::Table(alignments) => {
                let alignments = alignments
                    .iter()
                    .copied()
                    .map(Into::into)
                    .collect::<Vec<_>>();
                self.open(
                    BlockKind::Table,
                    BlockPayload::Table {
                        columns: alignments.len(),
                        alignments,
                    },
                    range,
                )
            }
            Tag::Image {
                dest_url, title, ..
            } => {
                if let Some(owner) = self.inline_math_owner() {
                    self.active_image = Some(ActiveImage {
                        owner,
                        range,
                        destination: dest_url.to_string(),
                        title: title.to_string(),
                        alt: String::new(),
                    });
                }
            }
            Tag::DefinitionList | Tag::DefinitionListTitle | Tag::DefinitionListDefinition => {
                self.open(BlockKind::Other, BlockPayload::None, range)
            }
            Tag::Link {
                link_type: LinkType::Reference | LinkType::Collapsed | LinkType::Shortcut,
                dest_url,
                ..
            } if self.active_image.is_none() => {
                self.document_markup
                    .push((range, DocumentMarkup::ReferenceLink(dest_url.to_string())));
            }
            Tag::Emphasis
            | Tag::Strong
            | Tag::Strikethrough
            | Tag::Superscript
            | Tag::Subscript
            | Tag::Link { .. }
            | Tag::TableHead
            | Tag::TableRow
            | Tag::TableCell
            | Tag::MetadataBlock(_) => {}
        }
    }

    fn end(&mut self, tag: TagEnd, range: Range<usize>) {
        if tag == TagEnd::Link
            && self
                .active_crossline_link
                .as_ref()
                .is_some_and(|link| link.range == range)
            && let Some(link) = self.active_crossline_link.take()
            // Child events include bracket characters inside code or escapes.
            // Only search for the label closer after the parsed child events.
            && let Some(close) = self.source[link.label_end..range.end].find(']')
            && link.label_end + close > range.start + 1
        {
            self.inline_markup
                .push(native_markup::CrosslineInlineMarkup::new(
                    range.clone(),
                    range.start + 1..link.label_end + close,
                    native_markup::InlineStyle::Link,
                    Some(link.target),
                ));
        }
        match tag {
            TagEnd::Paragraph => {
                self.finish(range.end);
                let Some(id) = self.pop(|kind| kind == BlockKind::Paragraph) else {
                    return;
                };
                self.classify_paragraph(id);
            }
            TagEnd::Image => {
                if let Some(mut image) = self.active_image.take() {
                    image.range.end = image.range.end.max(range.end);
                    if crate::rendering::safe_image_source(&image.destination) {
                        self.blocks[image.owner]
                            .inline_images
                            .push(InlineImageSpan {
                                source_range: image.range.clone(),
                                image: ImageRef {
                                    destination: image.destination.clone(),
                                    title: image.title.clone(),
                                    alt: image.alt.clone(),
                                    width: None,
                                    width_source: None,
                                },
                                html: false,
                            });
                    }
                    self.images
                        .entry(image.owner)
                        .or_default()
                        .push(ImageCandidate {
                            range: image.range,
                            destination: image.destination,
                            title: image.title,
                            alt: image.alt,
                        });
                }
            }
            TagEnd::Heading(_) => {
                self.finish_and_pop(range.end, |kind| matches!(kind, BlockKind::Heading(_)))
            }
            TagEnd::BlockQuote(_) => {
                self.finish_and_pop(range.end, |kind| kind == BlockKind::BlockQuote)
            }
            TagEnd::CodeBlock => {
                self.finish(range.end);
                let Some(id) = self.pop(|kind| kind.is_code()) else {
                    return;
                };
                if matches!(
                    self.blocks[id].kind,
                    BlockKind::Mermaid | BlockKind::PlantUml | BlockKind::Markmap
                ) {
                    let source = self.code_bodies.remove(&id).unwrap_or_default();
                    let diagram = self.diagrams.remove(&id);
                    let info = diagram
                        .as_ref()
                        .map_or_else(String::new, |candidate| candidate.info.clone());
                    self.blocks[id].payload = match diagram.map(|candidate| candidate.kind) {
                        Some(DiagramKind::Mermaid) => BlockPayload::Mermaid { info, source },
                        Some(DiagramKind::PlantUml) => BlockPayload::PlantUml { info, source },
                        Some(DiagramKind::Markmap) => BlockPayload::Markmap { info, source },
                        None => BlockPayload::FencedCode { info },
                    };
                }
            }
            TagEnd::HtmlBlock => {
                self.finish(range.end);
                let Some(id) = self.pop(|kind| kind == BlockKind::Html) else {
                    return;
                };
                let raw = self.html_bodies.remove(&id).unwrap_or_default();
                if self.render_html && crate::rendering::is_table_style_comment(&raw) {
                    self.blocks[id].kind = BlockKind::TableStyleComment;
                } else if self.render_html
                    && let Some((destination, width, alt)) =
                        crate::rendering::html_image_preview_with_alt(&raw)
                {
                    self.blocks[id].kind = BlockKind::Image;
                    self.blocks[id].payload = BlockPayload::Image {
                        image: ImageRef {
                            destination,
                            title: String::new(),
                            alt,
                            width,
                            width_source: None,
                        },
                    };
                }
            }
            TagEnd::List(_) => {
                self.list_numbers.pop();
                self.finish_and_pop(range.end, |kind| matches!(kind, BlockKind::List { .. }))
            }
            TagEnd::Item => self.finish_and_pop(range.end, |kind| kind == BlockKind::Item),
            TagEnd::FootnoteDefinition => {
                self.finish_and_pop(range.end, |kind| kind == BlockKind::Footnote)
            }
            TagEnd::Table => self.finish_and_pop(range.end, |kind| kind == BlockKind::Table),
            TagEnd::DefinitionList
            | TagEnd::DefinitionListTitle
            | TagEnd::DefinitionListDefinition => {
                self.finish_and_pop(range.end, |kind| kind == BlockKind::Other)
            }
            TagEnd::Emphasis
            | TagEnd::Strong
            | TagEnd::Strikethrough
            | TagEnd::Superscript
            | TagEnd::Subscript
            | TagEnd::Link
            | TagEnd::TableHead
            | TagEnd::TableRow
            | TagEnd::TableCell
            | TagEnd::MetadataBlock(_) => {}
        }
    }

    fn display_math(&mut self, latex: &str, range: Range<usize>) {
        if let Some(paragraph) = self.current_paragraph() {
            let candidate = self.math.entry(paragraph).or_insert_with(|| MathCandidate {
                range: range.clone(),
                latex: latex.to_owned(),
                count: 0,
            });
            candidate.count += 1;
        } else if self.inline_math_owner().is_none() {
            self.display_math_leaf(latex, range);
        }
    }

    fn display_math_leaf(&mut self, latex: &str, range: Range<usize>) {
        self.leaf(BlockKind::DisplayMath, range);
        let id = self.blocks.len() - 1;
        self.blocks[id].payload = BlockPayload::DisplayMath {
            latex: latex.to_owned(),
        };
    }

    fn classify_paragraph(&mut self, id: BlockId) {
        let raw = self.blocks[id].source_range.clone();
        if let Some(math) = self.math.remove(&id) {
            if math.count == 1 && only_markup(self.source, &raw, &math.range) {
                self.blocks[id].kind = BlockKind::DisplayMath;
                self.blocks[id].payload = BlockPayload::DisplayMath { latex: math.latex };
                return;
            }
        }

        if let Some(mut images) = self.images.remove(&id) {
            if images.len() == 1 {
                let image = images.pop().expect("one image");
                if let Some((width, width_source)) =
                    image_block_width(self.source, &raw, &image.range)
                    && crate::rendering::safe_image_source(&image.destination)
                {
                    self.blocks[id].kind = BlockKind::Image;
                    self.blocks[id].inline_images.clear();
                    self.blocks[id].payload = BlockPayload::Image {
                        image: ImageRef {
                            destination: image.destination,
                            title: image.title,
                            alt: image.alt,
                            width,
                            width_source: Some(width_source),
                        },
                    };
                    return;
                }
            }
        }

        if let Some((destination, width)) = self
            .source
            .get(raw)
            .and_then(crate::rendering::image_syntax::obsidian_embed)
            && crate::rendering::safe_image_source(destination)
        {
            self.blocks[id].kind = BlockKind::Image;
            self.blocks[id].payload = BlockPayload::Image {
                image: ImageRef {
                    destination: destination.to_owned(),
                    title: String::new(),
                    alt: String::new(),
                    width,
                    width_source: None,
                },
            };
        }
    }

    fn active_code_block(&self) -> Option<BlockId> {
        self.stack
            .iter()
            .rev()
            .copied()
            .find(|id| self.blocks[*id].kind.is_code())
    }

    fn active_html_block(&self) -> Option<BlockId> {
        self.stack
            .iter()
            .rev()
            .copied()
            .find(|id| self.blocks[*id].kind == BlockKind::Html)
    }

    fn current_paragraph(&self) -> Option<BlockId> {
        self.stack
            .iter()
            .rev()
            .copied()
            .find(|id| self.blocks[*id].kind == BlockKind::Paragraph)
    }

    fn inline_math_owner(&self) -> Option<BlockId> {
        self.stack.iter().rev().copied().find(|&id| {
            matches!(
                self.blocks[id].kind,
                BlockKind::Paragraph | BlockKind::Heading(_) | BlockKind::Item | BlockKind::Table
            )
        })
    }

    // A display expression sharing a physical row with text must reserve its
    // advance in that row. Centering a raster there covers the neighboring text.
    fn display_math_has_own_line(&self, range: &Range<usize>) -> bool {
        let before = self.source[..range.start].rsplit('\n').next().unwrap_or("");
        let after = self.source[range.end..].split('\n').next().unwrap_or("");
        let quote_end = native_markup::quote_prefixes(before)
            .last()
            .map_or(0, |prefix| prefix.end);
        let prefix = before[quote_end..].trim();
        let list_prefix = before.ends_with(char::is_whitespace)
            && (matches!(prefix, "-" | "+" | "*")
                || prefix.strip_suffix(['.', ')']).is_some_and(|number| {
                    !number.is_empty() && number.bytes().all(|ch| ch.is_ascii_digit())
                }));
        (prefix.is_empty() || list_prefix) && after.trim().is_empty()
    }

    fn leaf(&mut self, kind: BlockKind, range: Range<usize>) {
        let parent = self.stack.last().copied();
        let depth = parent.map_or(0, |parent| self.blocks[parent].depth + 1);
        let id = self.blocks.len();
        self.blocks.push(Block {
            id,
            kind,
            source_range: range.clone(),
            lines: 0..0,
            parent,
            depth,
            payload: BlockPayload::None,
            inline_maths: Vec::new(),
            inline_images: Vec::new(),
        });
        self.finish_range(id, range.end);
    }

    fn open(&mut self, kind: BlockKind, payload: BlockPayload, range: Range<usize>) {
        self.push(kind, payload, range);
    }

    fn push(&mut self, kind: BlockKind, payload: BlockPayload, range: Range<usize>) -> BlockId {
        let parent = self.stack.last().copied();
        let depth = parent.map_or(0, |parent| self.blocks[parent].depth + 1);
        let id = self.blocks.len();
        self.blocks.push(Block {
            id,
            kind,
            source_range: range.clone(),
            lines: 0..0,
            parent,
            depth,
            payload,
            inline_maths: Vec::new(),
            inline_images: Vec::new(),
        });
        self.stack.push(id);
        id
    }

    fn finish(&mut self, end: usize) {
        if let Some(&id) = self.stack.last() {
            self.finish_range(id, end);
        }
    }

    fn finish_range(&mut self, id: BlockId, end: usize) {
        self.blocks[id].source_range.end = self.blocks[id].source_range.end.max(end);
    }

    fn finish_and_pop(&mut self, end: usize, wanted: impl Fn(BlockKind) -> bool) {
        self.finish(end);
        self.pop(wanted);
    }

    fn pop(&mut self, wanted: impl Fn(BlockKind) -> bool) -> Option<BlockId> {
        let position = self
            .stack
            .iter()
            .rposition(|id| wanted(self.blocks[*id].kind))?;
        let id = self.stack.remove(position);
        self.stack.truncate(position);
        Some(id)
    }
}

fn heading_number(level: HeadingLevel) -> u8 {
    level as u8
}

fn diagram_info(info: &str) -> Option<(DiagramKind, String)> {
    let first = info.split_ascii_whitespace().next()?;
    let first = first
        .trim_matches(|ch| ch == '{' || ch == '}')
        .trim_start_matches('.');
    let kind = if first.eq_ignore_ascii_case("mermaid") {
        DiagramKind::Mermaid
    } else if first.eq_ignore_ascii_case("plantuml") || first.eq_ignore_ascii_case("puml") {
        DiagramKind::PlantUml
    } else if first.eq_ignore_ascii_case("markmap") {
        DiagramKind::Markmap
    } else {
        return None;
    };
    Some((kind, info.to_owned()))
}

/// True when removing `inner` from `outer` leaves only Markdown whitespace.
fn only_markup(source: &str, outer: &Range<usize>, inner: &Range<usize>) -> bool {
    if inner.start < outer.start || inner.end > outer.end {
        return false;
    }
    source[outer.start..inner.start]
        .bytes()
        .chain(source[inner.end..outer.end].bytes())
        .all(|byte| byte.is_ascii_whitespace())
}

/// Match a standalone Markdown image plus its optional `{width=N}` suffix.
///
/// Returns the width and its precise edit addresses when only whitespace
/// and a safe numeric width attribute surround the image.
fn image_block_width(
    source: &str,
    outer: &Range<usize>,
    image: &Range<usize>,
) -> Option<(Option<f32>, MarkdownImageWidth)> {
    if image.start < outer.start || image.end > outer.end {
        return None;
    }
    if !source[outer.start..image.start]
        .bytes()
        .all(|byte| byte.is_ascii_whitespace())
    {
        return None;
    }
    let suffix = &source[image.end..outer.end];
    let mut width_source = MarkdownImageWidth {
        insertion: image.end,
        attribute: None,
    };
    if suffix.trim().is_empty() {
        return Some((None, width_source));
    }
    let width = crate::rendering::image_syntax::width_suffix(suffix, image.end)?;
    width_source.attribute = Some((width.attribute, width.number));
    Some((Some(width.value), width_source))
}

fn line_starts(source: &str) -> Vec<usize> {
    let mut starts = vec![0];
    starts.extend(
        source
            .bytes()
            .enumerate()
            .filter_map(|(index, byte)| (byte == b'\n').then_some(index + 1)),
    );
    starts
}

fn widths_from_offsets(starts: &[usize], end: usize) -> impl ExactSizeIterator<Item = usize> {
    starts
        .iter()
        .enumerate()
        .map(move |(index, start)| starts.get(index + 1).copied().unwrap_or(end) - start)
}

fn source_lines(
    source: &str,
    starts: &[usize],
    raw: &Range<usize>,
) -> (Range<usize>, Range<usize>) {
    let start = raw.start.min(source.len());
    let end = raw.end.min(source.len());
    let first_line = starts
        .partition_point(|value| *value <= start)
        .saturating_sub(1);
    let last_byte = end.saturating_sub(1).max(start);
    let last_line = starts
        .partition_point(|value| *value <= last_byte)
        .saturating_sub(1);
    let line_end = last_line.saturating_add(1).min(starts.len());
    let byte_start = starts[first_line];
    let byte_end = starts.get(line_end).copied().unwrap_or(source.len());
    (first_line..line_end, byte_start..byte_end)
}

fn line_owners(blocks: &[Block], line_count: usize) -> Vec<u32> {
    let mut owners = vec![u32::MAX; line_count];
    // Parents are pushed before children, so a later write is always the
    // innermost block for that line.
    for block in blocks {
        let owner = block.id as u32;
        for line in block.lines.clone() {
            if let Some(slot) = owners.get_mut(line) {
                *slot = owner;
            }
        }
    }
    owners
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    fn source_of<'a>(index: &BlockIndex, id: BlockId, source: &'a str) -> &'a str {
        &source[index.block(id).unwrap().source_range.clone()]
    }

    fn blocks_of_kind(index: &BlockIndex, kind: BlockKind) -> Vec<&Block> {
        index
            .blocks()
            .iter()
            .filter(|block| block.kind == kind)
            .collect()
    }

    #[test]
    fn native_one_pass_borrows_source_without_materializing_the_snapshot() {
        let source = String::from("中文 with *emphasis* and [ref][id].\n\n[id]: note.md\n");
        let input = PositionedMarkdown::new(source.as_str());
        assert!(std::ptr::eq(source.as_str(), input.source()));
        let index = BlockIndex::from_streaming_markdown(&input);
        assert_eq!(index.root_at_line(0).unwrap().kind, BlockKind::Paragraph);
        assert!(
            index
                .document_markup(0, source.len())
                .any(|(span, markup)| {
                    matches!(markup, DocumentMarkup::ReferenceDefinition)
                        && &source[span.clone()] == "[id]: note.md"
                })
        );
        assert_eq!(input.materialized(), (false, false));
    }

    #[test]
    fn one_positioned_revision_drives_rendered_ast_and_native_blocks() {
        use crate::rendering::{self, Block as RenderBlock, Inline};
        use std::sync::Arc;

        let source: Arc<str> = "\u{feff}---\r\ntitle: 同一原文\r\n---\r\n# 图 {#top}\r\n\r\n![图](assets/有 空.png)\r\n\r\n[![内](small.png)](target.md)\r\n".into();
        let input = PositionedMarkdown::new(Arc::clone(&source));
        assert!(std::ptr::eq(source.as_ref(), input.source()));
        assert_eq!(input.materialized(), (false, false));

        let ast = rendering::parse_positioned_document(&input);
        let raw = input.raw_events();
        let native = BlockIndex::from_positioned_markdown(&input);
        assert!(std::ptr::eq(raw, input.raw_events()));
        assert_eq!(input.materialized(), (true, false));
        assert_eq!(ast.document.title.as_deref(), Some("同一原文"));
        let [heading, standalone, nested] = ast.document.blocks.as_slice() else {
            panic!("unexpected blocks: {:?}", ast.document.blocks);
        };
        assert!(
            matches!(heading, RenderBlock::Heading { id, source_range: Some(span), .. }
            if id == "top" && &source[span.clone()] == "# 图 {#top}\r\n")
        );
        assert!(matches!(standalone, RenderBlock::Paragraph(inlines)
            if matches!(inlines.as_slice(), [Inline::Image { url, alt, .. }]
                if url == "assets/有%20空.png" && alt == "图")));
        assert!(matches!(nested, RenderBlock::Paragraph(inlines)
            if matches!(inlines.as_slice(), [Inline::Link { url, children, .. }]
                if url == "target.md" && matches!(children.as_slice(), [Inline::Image { url, .. }] if url == "small.png"))));

        assert_eq!(native.root_at_line(0).unwrap().kind, BlockKind::Metadata);
        assert_eq!(native.root_at_line(3).unwrap().kind, BlockKind::Heading(1));
        let image = native.root_at_line(5).unwrap();
        assert_eq!(image.kind, BlockKind::Image);
        assert_eq!(
            &source[image.source_range.clone()],
            "![图](assets/有 空.png)\r\n"
        );
        assert!(matches!(&image.payload, BlockPayload::Image { image }
            if image.destination == "assets/有%20空.png" && image.alt == "图"));
    }

    #[test]
    fn raw_html_facts_survive_rendering_and_the_html_opt_out() {
        use crate::rendering::{self, Block as RenderBlock, Inline};

        for (setting, enabled) in [("true", true), ("false", false)] {
            let source = format!(
                "---\nrender_html: {setting}\n---\n\nbefore <strong>值</strong>\n\n<img src=\"image.png\">\n"
            );
            let input = PositionedMarkdown::new(source.as_str());
            let ast = rendering::parse_positioned_document(&input);
            let native = BlockIndex::from_positioned_markdown(&input);
            let RenderBlock::Paragraph(inlines) = &ast.document.blocks[0] else {
                panic!("missing rendered paragraph");
            };
            assert_eq!(
                inlines
                    .iter()
                    .any(|inline| matches!(inline, Inline::Strong(_))),
                enabled
            );
            assert_eq!(
                native.root_at_line(6).unwrap().kind == BlockKind::Image,
                enabled
            );
            for html in ["<strong>", "<img src=\"image.png\">"] {
                assert!(input.raw_events().iter().any(|positioned| {
                    matches!(positioned.event, Event::Html(_) | Event::InlineHtml(_))
                        && source[positioned.span.clone()].contains(html)
                }));
            }
        }
    }

    #[test]
    fn parses_utf8_markdown_bytes_to_exact_source_lines() {
        let source = "# 标题\n\n第一段\n第二行\n\nlast paragraph\n";
        let index = BlockIndex::from_bytes(source.as_bytes()).unwrap();
        assert_eq!(index.line_count(), 7);
        assert_eq!(index.len(), 3);

        let root = index.root_at_line(2).unwrap();
        assert_eq!(root.kind, BlockKind::Paragraph);
        assert_eq!(root.lines, 2..4);
        assert_eq!(source_of(&index, root.id, source), "第一段\n第二行\n");
        assert_eq!(index.line_of_byte(root.source_range.start + 3), 2);
        assert_eq!(
            index.path_at_line(3),
            vec![root.id],
            "the paragraph is its own top-level block"
        );

        assert!(BlockIndex::from_bytes(b"bad \xff utf8").is_err());
    }

    #[test]
    fn gfm_tables_keep_escaped_pipes_and_fence_precedence() {
        let source = "before\n\n\
| name | note |\n\
| :--- | ---: |\n\
| a \\| b | `x|y` |\n\
\n\
```md\n\
| not | a table |\n\
| --- | --- |\n\
```\n\
\nafter";
        let index = BlockIndex::new(source);
        let tables = blocks_of_kind(&index, BlockKind::Table);
        assert_eq!(tables.len(), 1);
        let table = tables[0];
        assert_eq!(table.lines, 2..5);
        assert_eq!(
            source_of(&index, table.id, source),
            "| name | note |\n| :--- | ---: |\n| a \\| b | `x|y` |\n"
        );
        match &table.payload {
            BlockPayload::Table {
                columns,
                alignments,
            } => {
                assert_eq!(*columns, 2);
                assert_eq!(
                    alignments,
                    &vec![TableAlignment::Left, TableAlignment::Right]
                );
            }
            other => panic!("unexpected table payload: {other:?}"),
        }
        assert_eq!(blocks_of_kind(&index, BlockKind::FencedCode).len(), 1);
        assert_eq!(
            index.line_owner(7).map(|id| index.block(id).unwrap().kind),
            Some(BlockKind::FencedCode)
        );
    }

    #[test]
    fn display_math_inside_prose_remains_a_span_of_its_paragraph() {
        let source = "前文保持：\n$$\\sum_{n=1}^{\\infty} n$$\n后文保持。\n";
        let index = BlockIndex::new(source);
        let paragraph = index.root_at_line(0).unwrap();
        assert_eq!(paragraph.kind, BlockKind::Paragraph);
        assert_eq!(paragraph.inline_maths.len(), 1);
        let span = &paragraph.inline_maths[0];
        assert!(span.display);
        assert_eq!(span.latex, "\\sum_{n=1}^{\\infty} n");
        assert!(source[span.source_range.clone()].starts_with("$$"));
        assert!(source[span.source_range.clone()].ends_with("$$"));
    }

    #[test]
    fn plantuml_puml_markmap_and_inline_math_keep_exact_source_ranges() {
        let source = "Energy $E = mc^2$ stays constant, and $\\frac{1}{2}$ remains editable.\n\n```puml\n@startuml\nA --> B\n@enduml\n```\n\n```markmap\n# Topic\n- Branch\n```\n\n```plantuml\n@startuml\nC --> D\n@enduml\n```\n";
        let index = BlockIndex::new(source);
        let paragraph = index.block_at_line(0).unwrap();
        assert_eq!(paragraph.inline_maths.len(), 2);
        assert_eq!(paragraph.inline_maths[0].latex, "E = mc^2");
        assert_eq!(
            &source[paragraph.inline_maths[0].source_range.clone()],
            "$E = mc^2$"
        );
        assert_eq!(paragraph.inline_maths[1].latex, "\\frac{1}{2}");

        let puml = index.block_at_line(2).unwrap();
        assert_eq!(puml.kind, BlockKind::PlantUml);
        assert!(matches!(
            &puml.payload,
            BlockPayload::PlantUml { source, .. }
                if source == "@startuml\nA --> B\n@enduml\n"
        ));
        let markmap = index.block_at_line(8).unwrap();
        assert_eq!(markmap.kind, BlockKind::Markmap);
        assert!(matches!(
            &markmap.payload,
            BlockPayload::Markmap { source, .. } if source == "# Topic\n- Branch\n"
        ));
        let plantuml = index.block_at_line(13).unwrap();
        assert_eq!(plantuml.kind, BlockKind::PlantUml);
        assert_eq!(
            &source[plantuml.source_range.clone()],
            "```plantuml\n@startuml\nC --> D\n@enduml\n```\n"
        );
    }

    #[test]
    fn display_math_and_svg_image_are_exact_standalone_blocks() {
        let source = "$$\n\\begin{aligned}\na &= b \\\\\nc &= d\n\\end{aligned}\n$$\n\n![diagram](assets/flow%20chart.svg \"A flow chart\")\n\n![[assets/icons/logo.svg|320]]\n";
        let index = BlockIndex::new(source);
        let math = blocks_of_kind(&index, BlockKind::DisplayMath);
        assert_eq!(math.len(), 1);
        assert_eq!(math[0].lines, 0..6);
        match &math[0].payload {
            BlockPayload::DisplayMath { latex } => {
                assert!(latex.contains("\\begin{aligned}"));
                assert!(latex.contains("c &= d"));
            }
            other => panic!("unexpected math payload: {other:?}"),
        }

        let images = blocks_of_kind(&index, BlockKind::Image);
        assert_eq!(images.len(), 2);
        assert_eq!(
            source_of(&index, images[0].id, source),
            "![diagram](assets/flow%20chart.svg \"A flow chart\")\n"
        );
        match &images[0].payload {
            BlockPayload::Image { image } => {
                assert_eq!(image.destination, "assets/flow%20chart.svg");
                assert_eq!(image.title, "A flow chart");
                assert_eq!(image.alt, "diagram");
                assert!(image.destination.ends_with(".svg"));
            }
            other => panic!("unexpected image payload: {other:?}"),
        }
        match &images[1].payload {
            BlockPayload::Image { image } => {
                assert_eq!(image.destination, "assets/icons/logo.svg");
                assert_eq!(image.title, "");
            }
            other => panic!("unexpected Obsidian image payload: {other:?}"),
        }
    }

    #[test]
    fn absolute_markdown_image_paths_with_spaces_are_exact_image_blocks() {
        let source =
            "before\n\n![shot](/Users/alice/Library/Application Support/app/shot.png)\n\nafter\n";
        let index = BlockIndex::new(source);
        let images = blocks_of_kind(&index, BlockKind::Image);
        assert_eq!(images.len(), 1);
        assert_eq!(
            source_of(&index, images[0].id, source),
            "![shot](/Users/alice/Library/Application Support/app/shot.png)\n"
        );
        match &images[0].payload {
            BlockPayload::Image { image } => {
                assert_eq!(
                    image.destination,
                    "/Users/alice/Library/Application%20Support/app/shot.png"
                );
                assert_eq!(image.alt, "shot");
            }
            other => panic!("unexpected image payload: {other:?}"),
        }
    }

    #[test]
    fn standalone_safe_html_images_are_exact_image_blocks() {
        let source = "## 链接与图片\n\n<img src=\"https://miaoyan.app/assets/notes/liaozhai.jpg\" width=\"500\">\n\n更多内容\n";
        let index = BlockIndex::new(source);
        let images = blocks_of_kind(&index, BlockKind::Image);
        assert_eq!(images.len(), 1);
        assert_eq!(
            source_of(&index, images[0].id, source),
            "<img src=\"https://miaoyan.app/assets/notes/liaozhai.jpg\" width=\"500\">\n"
        );
        match &images[0].payload {
            BlockPayload::Image { image } => {
                assert_eq!(
                    image.destination,
                    "https://miaoyan.app/assets/notes/liaozhai.jpg"
                );
                assert_eq!(image.width, Some(500.0));
            }
            other => panic!("unexpected image payload: {other:?}"),
        }
        assert_eq!(blocks_of_kind(&index, BlockKind::Html).len(), 0);
    }

    #[test]
    fn markdown_image_width_suffix_is_part_of_the_exact_image_block() {
        let source = "before\n\n![remote](https://example.com/a.png){width=320}\n\n![local](assets/b.png){width=240px}\n\n![[assets/c.svg|180]]\n";
        let index = BlockIndex::new(source);
        let images = blocks_of_kind(&index, BlockKind::Image);
        assert_eq!(images.len(), 3);
        let widths = images
            .iter()
            .map(|block| match &block.payload {
                BlockPayload::Image { image } => image.width,
                other => panic!("unexpected payload: {other:?}"),
            })
            .collect::<Vec<_>>();
        assert_eq!(widths, vec![Some(320.0), Some(240.0), Some(180.0)]);
        assert_eq!(
            source_of(&index, images[0].id, source),
            "![remote](https://example.com/a.png){width=320}\n"
        );
    }

    #[test]
    fn image_and_implicit_table_have_exact_edit_ranges_in_live_preview() {
        let header = (1..=14)
            .map(|i| format!("Col_{i}"))
            .collect::<Vec<_>>()
            .join(" | ");
        let header = format!(" {header}");
        let delimiter = format!("-|{}", [" - "; 13].join("|").trim_end());
        let body = (1..=14)
            .map(|i| i.to_string())
            .collect::<Vec<_>>()
            .join("|");
        let table = format!("{header}\r\n{delimiter}\r\n{body}\r\n");
        let image = "![sample](image.png){width=760}\r\n";
        let source = format!("# Demo\r\n\r\n{image}说明\r\n\r\n分布\r\n{table}后文\r\n");
        let index = BlockIndex::new(&source);
        let images = blocks_of_kind(&index, BlockKind::Image);
        let [image_block] = images.as_slice() else {
            panic!("expected exactly one image block");
        };
        assert_eq!(&source[image_block.source_range.clone()], image);
        let BlockPayload::Image { image: image_ref } = &image_block.payload else {
            panic!("expected image metadata");
        };
        assert_eq!(image_ref.width, Some(760.));
        let width = image_ref.width_source.as_ref().unwrap();
        let (attribute, number) = width.attribute.as_ref().unwrap();
        assert_eq!(&image[attribute.clone()], "{width=760}");
        assert_eq!(&image[number.clone()], "760");
        assert_eq!(&image[..width.insertion], "![sample](image.png)");
        let table_start = source.find(&header).unwrap();
        let native_table = index.block_at_line(6).unwrap();
        assert!(matches!(
            native_table.payload,
            BlockPayload::Table { columns: 14, .. }
        ));
        assert_eq!(
            native_table.source_range,
            table_start..table_start + table.len()
        );
        let cell = source.find(&body).unwrap();
        let editable_table = crate::tables::find_table(&source, cell).unwrap();
        assert_eq!(editable_table.range, native_table.source_range);
        let (patch, replacement) = crate::tables::apply(
            &source,
            cell,
            crate::tables::TableOp::SetCell {
                row: 1,
                column: 13,
                text: "updated".into(),
            },
        )
        .unwrap();
        assert_eq!(&source[patch.clone()], "14");
        assert_eq!(replacement, "updated");
    }

    #[test]
    fn unsafe_or_mixed_html_and_markdown_images_stay_unpreviewed() {
        let source = "<img src=\"javascript:alert(1)\">\n\n<img src=\"https://example.com/a.png\"> tail\n\n![bad](javascript:alert(1))\n";
        let index = BlockIndex::new(source);
        assert_eq!(blocks_of_kind(&index, BlockKind::Image).len(), 0);
        assert!(
            index
                .blocks()
                .iter()
                .any(|block| block.kind == BlockKind::Html),
            "unsafe raw HTML must remain literal HTML"
        );
    }

    #[test]
    fn render_html_false_keeps_safe_html_images_literal() {
        let source = "---\nrender_html: false\n---\n\n<img src=\"https://example.com/a.png\" width=\"500\">\n";
        let index = BlockIndex::new(source);
        assert_eq!(blocks_of_kind(&index, BlockKind::Image).len(), 0);
        let html = blocks_of_kind(&index, BlockKind::Html);
        assert_eq!(html.len(), 1);
        assert!(html[0].source_range.start >= source.find("<img").unwrap());
    }

    #[test]
    fn containers_and_fences_disambiguate_innermost_blocks() {
        let source = "> intro\n>\n> ```mermaid\n> graph TD;\n>   A-->B\n> ```\n>\n> | h |\n> | - |\n> | c |\n\n```\nnot a table | ---\n![x](not-an-image.svg)\n$$\nnot math\n$$\n```\n";
        let index = BlockIndex::new(source);

        let quote = index.root_at_line(0).unwrap();
        assert_eq!(quote.kind, BlockKind::BlockQuote);
        assert_eq!(quote.lines, 0..10);
        assert_eq!(
            index.block_at_line(1).map(|block| block.kind),
            Some(BlockKind::BlockQuote),
            "the paragraph-less quote prefix belongs to the quote container"
        );
        let mermaid = index.block_at_line(3).unwrap();
        assert_eq!(mermaid.kind, BlockKind::Mermaid);
        assert_eq!(mermaid.parent, Some(quote.id));
        assert_eq!(mermaid.lines, 2..6);
        match &mermaid.payload {
            BlockPayload::Mermaid { info, source } => {
                assert_eq!(info, "mermaid");
                assert!(source.contains("graph TD;"));
                assert!(source.contains("A-->B"));
            }
            other => panic!("unexpected Mermaid payload: {other:?}"),
        }

        let table = index.block_at_line(8).unwrap();
        assert_eq!(table.kind, BlockKind::Table);
        assert_eq!(index.root_at_line(8).unwrap().kind, BlockKind::BlockQuote);
        assert!(index.ancestors(table.id).any(|id| id == quote.id));

        let fenced = index.root_at_line(11).unwrap();
        assert_eq!(fenced.kind, BlockKind::FencedCode);
        assert_eq!(fenced.lines, 11..18);
        for line in 12..18 {
            assert_eq!(
                index.block_at_line(line).map(|block| block.kind),
                Some(BlockKind::FencedCode),
                "fence contents must not be reinterpreted as rich blocks"
            );
        }
    }

    #[test]
    fn crlf_rules_and_unclosed_fences_keep_exact_bytes() {
        let source = "alpha\r\n\r\n---\r\n\r\n```mermaid\r\ngraph TD;\r\n";
        let index = BlockIndex::from_bytes(source.as_bytes()).unwrap();
        assert_eq!(index.len(), 3);

        let rule = index.root_at_line(2).unwrap();
        assert_eq!(rule.kind, BlockKind::Rule);
        assert_eq!(source_of(&index, rule.id, source), "---\r\n");
        assert_eq!(&source[index.line_content_range(2)], "---\r");

        let fence = index.root_at_line(4).unwrap();
        assert_eq!(fence.kind, BlockKind::Mermaid);
        assert_eq!(fence.lines, 4..6);
        assert_eq!(
            source_of(&index, fence.id, source),
            "```mermaid\r\ngraph TD;\r\n"
        );
        assert_eq!(
            index.block_at_line(5).map(|block| block.kind),
            Some(BlockKind::Mermaid)
        );
        assert!(rule.parent.is_none());
    }

    #[test]
    fn draft_fence_mask_keeps_downstream_blocks_and_exact_source() {
        let source = "intro\n```go\nbody\n```js\nlet x = 1;\n```\nafter\n";

        let exact = BlockIndex::new(source);
        let captured = exact.block_at_line(2).unwrap();
        assert_eq!(captured.kind, BlockKind::FencedCode);
        assert_eq!(
            captured.lines,
            1..6,
            "an installed unclosed fence pairs later"
        );

        let draft = BlockIndex::new_with_draft_fence(source, 1);
        assert_eq!(draft.source_len(), source.len());
        assert_eq!(draft.line_count(), exact.line_count());
        assert_eq!(draft.line_starts(), exact.line_starts());
        assert_eq!(
            draft.root_at_line(1).map(|block| block.kind),
            Some(BlockKind::Paragraph),
            "the draft opener remains ordinary editable text"
        );
        assert_ne!(
            draft.block_at_line(2).map(|block| block.kind),
            Some(BlockKind::FencedCode)
        );
        let downstream = draft.block_at_line(4).unwrap();
        assert_eq!(downstream.kind, BlockKind::FencedCode);
        assert_eq!(downstream.lines, 3..6);
        assert_eq!(
            source_of(&draft, downstream.id, source),
            "```js\nlet x = 1;\n```\n"
        );
        assert_eq!(
            source,
            "intro\n```go\nbody\n```js\nlet x = 1;\n```\nafter\n"
        );
    }

    #[test]
    fn committing_a_draft_adds_one_pair_without_duplicating_existing_fence() {
        let source = "```js\nold\n```\nintro\n```go\nbody\n```js\nnew\n```\nafter\n";
        let draft = BlockIndex::new_with_draft_fence(source, 4);
        assert_eq!(blocks_of_kind(&draft, BlockKind::FencedCode).len(), 2);

        let line_start = source
            .lines()
            .take(4)
            .map(|line| line.len() + 1)
            .sum::<usize>();
        let commit = fence_entry::commit_edit(source, line_start).unwrap();
        let mut committed = source.to_owned();
        committed.replace_range(commit.range, &commit.replacement);
        let exact = BlockIndex::new(&committed);
        let fences = blocks_of_kind(&exact, BlockKind::FencedCode);
        assert_eq!(
            fences.len(),
            3,
            "two existing pairs plus one new pair, with no duplicate"
        );
        assert_eq!(
            committed,
            "```js\nold\n```\nintro\n```go\n\n```\nbody\n```js\nnew\n```\nafter\n"
        );
        assert!(
            exact
                .block_at_line(8)
                .is_some_and(|block| block.kind == BlockKind::FencedCode),
            "the existing downstream pair still owns its exact source range"
        );
    }

    #[test]
    fn ownership_invariants_hold_for_mixed_containers() {
        let source = "> quote\n> \n> - one\n> - two\n>\n> | a | b |\n> | - | - |\n> | 1 | 2 |\n\n- item\n\n  ```js\n  let x = 1;\n  ```\n\n![img](a.svg)\n\n---\n";
        let index = BlockIndex::new(source);

        for block in index.blocks() {
            let first = index.line_source_range(block.lines.start);
            let last = index.line_source_range(block.lines.end - 1);
            assert_eq!(
                block.source_range,
                first.start..last.end,
                "source range must cover all owned lines for {:?}",
                block.kind
            );
            if let Some(parent) = block.parent {
                assert!(parent < block.id);
                let parent = index.block(parent).unwrap();
                assert!(parent.lines.start <= block.lines.start);
                assert!(parent.lines.end >= block.lines.end);
                assert_eq!(block.depth, parent.depth + 1);
            }
        }

        for pair in index.roots.windows(2) {
            assert!(
                index.block(pair[0]).unwrap().lines.end
                    <= index.block(pair[1]).unwrap().lines.start
            );
        }
        for line in 0..index.line_count() {
            if let Some(owner) = index.line_owner(line) {
                assert!(index.block(owner).unwrap().contains_line(line));
                assert_eq!(index.path_at_line(line).last(), Some(&owner));
            }
        }
    }

    #[test]
    fn inline_images_remain_paragraphs() {
        let source = "text before ![inline](a.svg) and after\n";
        let index = BlockIndex::new(source);
        assert_eq!(index.len(), 1);
        let block = index.root_at_line(0).unwrap();
        assert_eq!(block.kind, BlockKind::Paragraph);
        assert_eq!(block.payload, BlockPayload::None);
    }

    #[test]
    fn range_queries_and_single_line_rebasing_follow_line_doc_numbers() {
        let source = "alpha\n\nbeta\n\n```\ncode\n```\n";
        let mut index = BlockIndex::new(source);
        assert_eq!(index.root_at_line(0).unwrap().kind, BlockKind::Paragraph);
        assert_eq!(index.root_at_line(1), None);
        assert_eq!(index.root_at_line(2).unwrap().kind, BlockKind::Paragraph);
        assert_eq!(
            index
                .roots_intersecting(0..4)
                .map(|id| index.block(id).unwrap().lines.clone())
                .collect::<Vec<_>>(),
            vec![0..1, 2..3]
        );

        let paragraph = index.root_at_line(2).unwrap().id;
        let old = source.find("beta").unwrap();
        assert!(index.rebase_single_line_edit(old + 1..old + 3, "ETA"));
        let shifted = index.block(paragraph).unwrap();
        assert_eq!(shifted.lines, 2..3);
        assert_eq!(shifted.source_range, index.line_source_range(2));
        assert_eq!(index.source_len(), source.len() + 1);
        assert!(!index.rebase_single_line_edit(old..old, "\n"));
    }

    #[test]
    fn inline_math_ranges_rebase_outside_the_formula_and_reparse_inside() {
        let source = "before $x + y$ after\nnext\n";
        let mut index = BlockIndex::new(source);
        let formula_start = source.find("$x").unwrap();
        let formula_end = source[formula_start + 1..].find('$').unwrap() + formula_start + 2;
        let insert = source.find(" $x").unwrap();
        assert!(index.rebase_single_line_edit(insert..insert, "very "));
        let span = &index.block_at_line(0).unwrap().inline_maths[0];
        assert_eq!(span.latex, "x + y");
        assert_eq!(
            span.source_range,
            (formula_start + 5)..(formula_end + 5),
            "an edit before the formula shifts both delimiters"
        );

        let inside = formula_start + 5 + 3;
        assert!(
            !index.rebase_single_line_edit(inside..inside, "1"),
            "editing TeX must rebuild its parsed payload"
        );
    }

    #[test]
    fn table_cell_rebase_preserves_shape_and_shifts_following_blocks() {
        let source = "| A | B |\n| --- | --- |\n| one | two |\n\n![x](a.png)\n";
        let mut index = BlockIndex::new(source);
        let table_line = 2;
        let table_id = index.block_at_line(table_line).unwrap().id;
        let image_id = index.block_at_line(4).unwrap().id;
        let table_before = index.block(table_id).unwrap().clone();
        let image_before = index.block(image_id).unwrap().clone();
        let edit = source.find("one").unwrap();
        assert!(index.rebase_table_cell_edit(edit..edit, "ONE!"));
        let table_after = index.block(table_id).unwrap();
        assert_eq!(table_after.lines, table_before.lines);
        assert_eq!(
            table_after.source_range.start,
            table_before.source_range.start
        );
        assert_eq!(
            table_after.source_range.end,
            table_before.source_range.end + 4
        );
        assert_eq!(table_after.payload, table_before.payload);
        assert_eq!(
            index.block(image_id).unwrap().source_range.start,
            image_before.source_range.start + 4
        );
        assert_eq!(image_before.lines, index.block(image_id).unwrap().lines);
    }

    #[test]
    fn list_depth_comes_from_parsed_nesting_not_indent_width() {
        let source = "# Lists\n\n- outer\n  - inner\n    - deep\n- sibling\n\n1. one\n   1. nested\n\n```md\n- code, not a list\n```\n";
        let index = BlockIndex::new(source);
        assert_eq!(index.list_depth_at_line(2), Some((0, false)));
        assert_eq!(index.list_depth_at_line(3), Some((1, false)));
        assert_eq!(index.list_depth_at_line(4), Some((2, false)));
        assert_eq!(index.list_depth_at_line(5), Some((0, false)));
        assert_eq!(index.list_depth_at_line(7), Some((0, true)));
        assert_eq!(index.list_depth_at_line(8), Some((1, true)));
        assert_eq!(index.list_depth_at_line(11), None);
        assert_eq!(index.list_depth_at_line(0), None);
    }

    #[test]
    #[ignore = "release performance smoke test"]
    fn large_document_index_performance() {
        fn document(target: usize) -> String {
            let unit = "# Heading\n\nA paragraph with **bold**, [link](a.svg), and `code`.\n\n\
| column | value |\n| --- | --- |\n| one | two |\n\n\
```mermaid\ngraph TD; A-->B\n```\n\n$$\nx^2 + y^2\n$$\n\n";
            let mut text = String::with_capacity(target + unit.len());
            while text.len() < target {
                text.push_str(unit);
            }
            text
        }

        for mebibyte in [1usize, 5] {
            let source = document(mebibyte * 1024 * 1024);
            let started = Instant::now();
            let index = BlockIndex::new(&source);
            let elapsed = started.elapsed();
            assert!(index.len() > 0);
            eprintln!(
                "{} MiB: {} bytes, {} lines, {} blocks, {:?}",
                mebibyte,
                source.len(),
                index.line_count(),
                index.len(),
                elapsed
            );
            assert!(
                elapsed < Duration::from_secs(15),
                "indexing {mebibyte} MiB took {elapsed:?}"
            );
            let probe = (0..index.line_count())
                .step_by(index.line_count().max(1) / 64)
                .find_map(|line| index.block_at_line(line));
            assert!(probe.is_some());
        }
    }
}
