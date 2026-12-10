//! Foldable callouts use the positioned quote and list boundaries in BlockIndex.

use std::ops::Range;

use zorite_markdown::syntax::{AlertKind, alert_prefix};

use super::{
    blocks::{Block, BlockKind, BlockPayload},
    native_markup,
};

#[derive(Clone, Debug)]
pub(super) struct Callout {
    pub header: usize,
    pub end: usize,
    /// Line-relative source columns, including the fold byte and separator.
    pub marker: Range<usize>,
    pub last_quote_prefix: Range<usize>,
    pub sign: usize,
    pub kind: AlertKind,
    pub folded: bool,
}

#[derive(Clone, Copy, Debug)]
pub(super) struct Hit {
    pub header: usize,
    pub sign: usize,
    pub folded: bool,
    pub revision: u64,
    pub generation: u64,
    pub bounds: gpui::Bounds<gpui::Pixels>,
    pub viewport: gpui::Size<gpui::Pixels>,
}

fn path(blocks: &[Block], owner: u32) -> impl Iterator<Item = &Block> {
    std::iter::successors(blocks.get(owner as usize), |block| {
        block.parent.and_then(|id| blocks.get(id))
    })
}

/// Consume exactly the physical container prefixes. Parsed list ownership
/// distinguishes a quote after a list marker from a literal "- >" in its body.
fn quote_prefix(line: &str, start: usize, blocks: &[Block], owner: u32) -> (Range<usize>, usize) {
    let mut at = 0;
    let mut quote_start = 0;
    let mut depth = 0;
    loop {
        let rest = &line[at..];
        let trimmed = rest.trim_start_matches([' ', '\t', '\u{feff}']);
        let marker = at + rest.len() - trimmed.len();
        if line.as_bytes().get(marker) == Some(&b'>') {
            at = marker + 1;
            at += usize::from(matches!(line.as_bytes().get(at), Some(b' ' | b'\t')));
            depth += 1;
            continue;
        }
        if let Some((len, _, _, _)) = super::list_syntax::list_prefix(trimmed)
            && path(blocks, owner).any(|block| {
                matches!(block.payload, BlockPayload::ListItem { marker: item, .. } if item == start + marker)
            })
        {
            at = marker + len;
            quote_start = at;
            continue;
        }
        return (quote_start..at, depth);
    }
}

pub(super) fn collect(
    source: &str,
    starts: &[usize],
    blocks: &[Block],
    owners: &[u32],
    literals: &[Range<usize>],
) -> Vec<Callout> {
    if !source.contains("[!") {
        return Vec::new();
    }
    let line = |row: usize| {
        source[starts[row]..starts.get(row + 1).copied().unwrap_or(source.len())]
            .trim_end_matches(['\n', '\r'])
    };
    let mut literal = 0;
    let mut literal_end = 0;
    let mut markers = Vec::new();
    let mut callouts = Vec::new();
    for (row, &owner) in owners.iter().enumerate() {
        let text = line(row);
        if !text.contains("[!") {
            continue;
        }
        let mut chain = path(blocks, owner);
        let Some(leaf) = chain.next() else { continue };
        if !matches!(leaf.kind, BlockKind::Paragraph | BlockKind::BlockQuote) {
            continue;
        }
        let chain = std::iter::once(leaf).chain(chain);
        let quotes = chain
            .filter(|block| block.kind == BlockKind::BlockQuote)
            .collect::<Vec<_>>();
        let (quote_prefix, depth) = quote_prefix(text, starts[row], blocks, owner);
        let prefix = quote_prefix.end;
        let at = starts[row] + prefix;
        while let Some(span) = literals.get(literal).filter(|span| span.start <= at) {
            literal_end = literal_end.max(span.end);
            literal += 1;
        }
        if at < literal_end {
            continue;
        }
        let Some(quote) = depth
            .checked_sub(1)
            .and_then(|index| quotes.iter().rev().nth(index))
        else {
            continue;
        };
        let Some((kind, marker_len, folded)) = alert_prefix(&text[prefix..]) else {
            continue;
        };
        markers.push((row, quote.id));
        if let Some(folded) = folded {
            let sign = prefix + text[prefix..].find(']').expect("recognized alert marker") + 1;
            callouts.push((
                quote.id,
                depth,
                Callout {
                    header: row,
                    end: quote.lines.end,
                    marker: prefix..prefix + marker_len,
                    last_quote_prefix: quote_prefix,
                    sign,
                    kind,
                    folded,
                },
            ));
        }
    }

    callouts
        .into_iter()
        .map(|(quote, depth, mut callout)| {
            let mut marker = markers.partition_point(|(line, _)| *line <= callout.header);
            for row in callout.header + 1..callout.end {
                let owner = owners[row];
                if !path(blocks, owner).any(|block| block.id == quote)
                    || quote_prefix(line(row), starts[row], blocks, owner).1 < depth
                {
                    callout.end = row;
                    break;
                }
                if let Some(&(next, owner)) = markers.get(marker)
                    && next == row
                {
                    marker += 1;
                    if owner == quote {
                        callout.end = row;
                        break;
                    }
                }
            }
            callout
        })
        .collect()
}

pub(super) fn label(kind: AlertKind) -> &'static str {
    use pulldown_cmark::BlockQuoteKind;
    native_markup::alert_label(match kind {
        AlertKind::Note => BlockQuoteKind::Note,
        AlertKind::Tip => BlockQuoteKind::Tip,
        AlertKind::Important => BlockQuoteKind::Important,
        AlertKind::Warning => BlockQuoteKind::Warning,
        AlertKind::Caution => BlockQuoteKind::Caution,
    })
}
