//! Read-only internal proof surface for the disposable editor harness.
//!
//! This module is compiled only for `inkling-qa-editor` with the default-off
//! `harness-observability` feature. It is a child of `editor`, so it can read
//! the exact block index and committed revision without widening production
//! visibility or changing an edit path.

use std::sync::Arc;

use super::blocks::{BlockIndex, BlockKind};
use super::{CommittedMarkdown, Editor};

/// The block kinds the measured proofs distinguish without exposing the full
/// production index API.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ObservedBlockKind {
    Heading(u8),
    Paragraph,
    Other,
}

impl From<BlockKind> for ObservedBlockKind {
    fn from(kind: BlockKind) -> Self {
        match kind {
            BlockKind::Heading(level) => Self::Heading(level),
            BlockKind::Paragraph => Self::Paragraph,
            _ => Self::Other,
        }
    }
}

/// A point-in-time view of the editor's exact index and its committed parser
/// root. Read this outside timed regions.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EditorProof {
    /// Process-local identity of the committed `CommittedMarkdown` root.
    pub committed_root_id: usize,
    /// Actual parse attempts recorded by that committed root.
    pub parser_runs: usize,
    pub overlapping_parser_runs: usize,
    pub committed_source_len: usize,
    pub committed_source_matches_document: bool,
    /// Process-local identity of the root named by `block_index_origin`.
    pub origin_root_id: Option<usize>,
    pub blocks_source_len: usize,
    pub blocks_dirty: bool,
    pub block_count: usize,
    pub document_bytes: usize,
    pub document_lines: usize,
    pub edit_serial: u64,
    pub block_index_serial_matches: bool,
    pub line: usize,
    pub line_block_id: Option<usize>,
    pub line_block_kind: Option<ObservedBlockKind>,
    pub line_block_parent: Option<usize>,
    pub line_block_lines: Option<std::ops::Range<usize>>,
}

impl Editor {
    /// Match the committed-source attachment performed by App-owned tabs.
    pub fn harness_attach_committed_markdown(&mut self) {
        self.attach_committed_markdown();
    }

    /// Compare every retained block, line, markup, link and callout range
    /// against a fresh offline parse. This is deliberately separate from
    /// timing regions because it parses the complete source.
    pub fn harness_index_matches_fresh_parse(&self) -> bool {
        let source = self.doc.text();
        self.blocks.exactly_matches(&BlockIndex::new(&source))
    }

    /// Capture the current source lease, then report its parser counters.
    pub fn harness_snapshot_parser_counts(&self, cx: &gpui::App) -> (usize, usize) {
        self.snapshot_committed_markdown(cx).parser_counts()
    }

    /// Let the coalesced committed revision build its semantic projection.
    /// Callers read `harness_snapshot_parser_counts` to prove it is shared.
    pub fn harness_build_committed_semantics(&self, cx: &gpui::App) {
        self.snapshot_committed_markdown(cx).build_semantics();
    }

    pub fn harness_selected_utf16(&self) -> std::ops::Range<usize> {
        let selection = self.selection();
        self.doc.utf16_of(selection.start)..self.doc.utf16_of(selection.end)
    }

    pub fn harness_scroll_y(&self) -> f32 {
        self.scroll_y
    }

    pub fn harness_layout_snapshot(&mut self) -> (f32, Vec<(usize, f32, f32)>, f32, bool) {
        self.ensure_native_layout();
        let layout = self.native_blocks.layout();
        let rows = (0..layout.row_count())
            .map(|row| {
                (
                    layout.line_at(row).unwrap_or(usize::MAX),
                    layout.top(row),
                    layout.height(row),
                )
            })
            .collect();
        (
            layout.font_size(),
            rows,
            layout.total_height(),
            self.native_blocks.layout_is_current(),
        )
    }

    pub fn harness_layout_incremental_rebases(&self) -> u64 {
        super::native_blocks::harness_layout_incremental_rebases()
    }

    pub fn harness_outline_len(&self, cx: &gpui::App) -> usize {
        let text = self.persistable_text(cx);
        self.outline_source(&text, cx).len()
    }

    /// Read exact ownership and parser evidence without materializing a new
    /// source revision or touching the block index.
    pub fn harness_proof(&self, line: usize) -> EditorProof {
        let current_root = self
            .committed_markdown
            .as_ref()
            .and_then(|slot| slot.borrow().clone());
        let origin_root = self
            .block_index_origin
            .borrow()
            .as_ref()
            .and_then(|origin| origin.root.upgrade());
        let root = current_root.as_ref().or(origin_root.as_ref());
        let (parser_runs, overlapping_parser_runs) =
            root.map_or((0, 0), |root: &Arc<CommittedMarkdown>| root.parser_counts());
        let root_source_len = root.map_or(0, |root| root.source.len());
        let committed_source_matches_document =
            root.is_some_and(|root| root.source.as_ref() == self.doc.text());
        let block = self.blocks.root_at_line(line);

        EditorProof {
            committed_root_id: root.map_or(0, |root| Arc::as_ptr(root) as usize),
            parser_runs,
            overlapping_parser_runs,
            committed_source_len: root_source_len,
            committed_source_matches_document,
            origin_root_id: origin_root.as_ref().map(|root| Arc::as_ptr(root) as usize),
            blocks_source_len: self.blocks.source_len(),
            blocks_dirty: self.blocks_dirty,
            block_count: self.blocks.blocks().len(),
            document_bytes: self.doc.total_bytes(),
            document_lines: self.doc.line_count(),
            edit_serial: self.doc.edit_serial,
            block_index_serial_matches: self
                .block_index_edit
                .is_some_and(|(serial, _)| serial == self.doc.edit_serial),
            line,
            line_block_id: block.map(|block| block.id),
            line_block_kind: block.map(|block| block.kind.into()),
            line_block_parent: block.and_then(|block| block.parent),
            line_block_lines: block.map(|block| block.lines.clone()),
        }
    }
}
