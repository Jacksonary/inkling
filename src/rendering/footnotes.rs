//! Footnote numbering shared by Reading, HTML, and PDF export.
//!
//! Markdown footnote labels are arbitrary strings, but all three views present
//! a stable document-order number. References are numbered first (in source
//! order), then definitions without a reference claim the next number where
//! they appear. Keeping this traversal in one place makes the number (and the
//! superscript shown at the reference) identical everywhere.

use std::collections::HashMap;

use super::{Block, Inline};

pub(crate) fn footnote_numbers(blocks: &[Block]) -> HashMap<String, usize> {
    let mut numbers = HashMap::new();
    collect_references(blocks, &mut numbers);
    collect_definitions(blocks, &mut numbers);
    numbers
}

pub(crate) fn superscript_number(number: usize) -> String {
    const DIGITS: [char; 10] = ['⁰', '¹', '²', '³', '⁴', '⁵', '⁶', '⁷', '⁸', '⁹'];
    let mut text = number.to_string();
    let mut out = String::with_capacity(text.len());
    for digit in text.drain(..) {
        out.push(DIGITS[digit.to_digit(10).unwrap_or(0) as usize]);
    }
    out
}

fn collect_references(blocks: &[Block], numbers: &mut HashMap<String, usize>) {
    for block in blocks {
        match block {
            Block::Heading { inlines, .. } | Block::Paragraph(inlines) => {
                collect_inline_references(inlines, numbers);
            }
            Block::Quote { blocks, .. } | Block::Footnote { blocks, .. } => {
                collect_references(blocks, numbers);
            }
            Block::List { items, .. } => {
                for item in items {
                    collect_references(&item.blocks, numbers);
                }
            }
            Block::Table { headers, rows, .. } => {
                for cell in headers {
                    collect_inline_references(cell, numbers);
                }
                for row in rows {
                    for cell in row {
                        collect_inline_references(cell, numbers);
                    }
                }
            }
            Block::Details {
                summary, blocks, ..
            } => {
                collect_inline_references(summary, numbers);
                collect_references(blocks, numbers);
            }
            Block::Code { .. } | Block::Rule => {}
        }
    }
}

fn collect_inline_references(inlines: &[Inline], numbers: &mut HashMap<String, usize>) {
    for inline in inlines {
        match inline {
            Inline::Footnote(label) => {
                let next = numbers.len() + 1;
                numbers.entry(label.to_lowercase()).or_insert(next);
            }
            Inline::Emphasis(children)
            | Inline::Strong(children)
            | Inline::Strikethrough(children)
            | Inline::Subscript(children)
            | Inline::Superscript(children)
            | Inline::Link { children, .. } => collect_inline_references(children, numbers),
            Inline::Anchor(_) => {}
            _ => {}
        }
    }
}

/// Definitions without a reference still paint a number (Reader assigns the
/// next document-order number when it reaches the definition).
fn collect_definitions(blocks: &[Block], numbers: &mut HashMap<String, usize>) {
    for block in blocks {
        match block {
            Block::Footnote { label, blocks } => {
                let next = numbers.len() + 1;
                numbers.entry(label.to_lowercase()).or_insert(next);
                collect_definitions(blocks, numbers);
            }
            Block::Quote { blocks, .. } => collect_definitions(blocks, numbers),
            Block::List { items, .. } => {
                for item in items {
                    collect_definitions(&item.blocks, numbers);
                }
            }
            Block::Details { blocks, .. } => collect_definitions(blocks, numbers),
            Block::Heading { .. }
            | Block::Paragraph(_)
            | Block::Code { .. }
            | Block::Table { .. }
            | Block::Rule => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rendering::Inline;

    #[test]
    fn numbers_references_in_source_order_and_definitions_after() {
        let blocks = vec![
            Block::Paragraph(vec![
                Inline::Text("first".into()),
                Inline::Footnote("b".into()),
                Inline::Footnote("a".into()),
            ]),
            Block::Footnote {
                label: "orphan".into(),
                blocks: vec![Block::Paragraph(vec![Inline::Text("body".into())])],
            },
        ];
        let numbers = footnote_numbers(&blocks);
        assert_eq!(numbers["b"], 1);
        assert_eq!(numbers["a"], 2);
        assert_eq!(numbers["orphan"], 3);
    }

    #[test]
    fn labels_match_case_insensitively_across_references_and_definitions() {
        let blocks = vec![
            Block::Paragraph(vec![
                Inline::Text("first".into()),
                Inline::Footnote("note".into()),
            ]),
            Block::Footnote {
                label: "Note".into(),
                blocks: vec![Block::Paragraph(vec![Inline::Text("body".into())])],
            },
        ];
        let numbers = footnote_numbers(&blocks);
        assert_eq!(numbers.len(), 1);
        assert_eq!(numbers["note"], 1);
    }

    #[test]
    fn superscripts_cover_multiple_digits() {
        assert_eq!(superscript_number(1), "¹");
        assert_eq!(superscript_number(42), "⁴²");
    }
}
