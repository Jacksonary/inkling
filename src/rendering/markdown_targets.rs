//! Reference queries over raw Markdown events. These facts do not decide what
//! the renderer can display or whether a destination is safe to open.

use std::{
    borrow::Borrow,
    ops::{ControlFlow, Range},
};

use pulldown_cmark::{Event, LinkType, Tag, TagEnd};

use super::markdown_input::{PositionedEvent, ReferenceDefinition};

/// The opening event's ordinal within one positioned input. Two occurrences
/// with the same destination, label and line still have distinct identities.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct TargetId(pub(crate) usize);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TargetKind {
    Link,
    Image,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct TargetFact {
    pub id: TargetId,
    pub kind: TargetKind,
    pub range: Range<usize>,
    pub label: String,
    pub destination: String,
    pub reference_label: Option<String>,
    /// One-based physical line of the opening marker.
    pub line: usize,
}

pub(crate) struct RawTarget<'a> {
    pub kind: TargetKind,
    pub destination: &'a str,
    pub reference_label: Option<&'a str>,
}

pub(crate) fn target_start<'a>(event: &'a Event<'_>) -> Option<RawTarget<'a>> {
    let (kind, link_type, dest_url, id) = match event {
        Event::Start(Tag::Link {
            link_type,
            dest_url,
            id,
            ..
        }) => (TargetKind::Link, link_type, dest_url, id),
        Event::Start(Tag::Image {
            link_type,
            dest_url,
            id,
            ..
        }) => (TargetKind::Image, link_type, dest_url, id),
        _ => return None,
    };
    let reference_label = matches!(
        link_type,
        LinkType::Reference | LinkType::Collapsed | LinkType::Shortcut
    )
    .then_some(id.as_ref());
    Some(RawTarget {
        kind,
        destination: dest_url.as_ref(),
        reference_label,
    })
}

/// Visit completed targets in closing order. The visitor can stop without
/// consuming the rest of the event stream. An outer link and its inner image
/// each keep their own span and label.
pub(crate) fn scan_targets<'a, B>(
    source: &str,
    events: impl IntoIterator<Item = impl Borrow<PositionedEvent<'a>>>,
    mut visit: impl FnMut(TargetFact) -> ControlFlow<B>,
) -> ControlFlow<B> {
    let mut open = Vec::<(TargetFact, usize)>::new();
    let mut label_text = String::new();
    let mut lines = LineCursor::new(source);
    for (index, positioned) in events.into_iter().enumerate() {
        let PositionedEvent { event, span, .. } = positioned.borrow();
        if let Some(target) = target_start(event) {
            open.push((
                TargetFact {
                    id: TargetId(index),
                    kind: target.kind,
                    range: span.clone(),
                    label: String::new(),
                    destination: target.destination.to_owned(),
                    reference_label: target.reference_label.map(str::to_owned),
                    line: lines.at(span.start),
                },
                label_text.len(),
            ));
        } else if !open.is_empty() {
            match event {
                Event::Text(value)
                | Event::Code(value)
                | Event::InlineMath(value)
                | Event::DisplayMath(value) => label_text.push_str(value),
                Event::SoftBreak | Event::HardBreak => label_text.push(' '),
                Event::End(TagEnd::Link | TagEnd::Image) => {
                    let (mut target, start) = open.pop().expect("checked target stack");
                    debug_assert_eq!(target.range, *span);
                    debug_assert_eq!(
                        target.kind == TargetKind::Image,
                        matches!(event, Event::End(TagEnd::Image))
                    );
                    target.label = label_text[start..].trim().to_owned();
                    visit(target)?;
                    if open.is_empty() {
                        label_text.clear();
                    }
                }
                _ => {}
            }
        }
    }
    ControlFlow::Continue(())
}

#[allow(
    dead_code,
    reason = "open document navigation cache will read definition facts"
)]
pub(crate) struct DefinitionFact {
    pub definition: ReferenceDefinition,
    pub line: usize,
}

/// Compact reference facts to keep with the projected document after dropping
/// the parser event snapshot.
pub(crate) struct ReferenceFacts {
    targets: Vec<TargetFact>,
    max_target_end: Vec<usize>,
    #[allow(
        dead_code,
        reason = "open document navigation cache will read definition facts"
    )]
    definitions: Vec<DefinitionFact>,
}

impl ReferenceFacts {
    pub(super) fn collect(
        source: &str,
        events: &[PositionedEvent<'static>],
        definitions: Vec<ReferenceDefinition>,
    ) -> Self {
        let mut targets = Vec::new();
        let _: ControlFlow<()> = scan_targets(source, events, |target| {
            targets.push(target);
            ControlFlow::Continue(())
        });
        targets.sort_unstable_by_key(|target| target.id);
        let max_target_end = targets
            .iter()
            .scan(0, |max_end, target| {
                *max_end = (*max_end).max(target.range.end);
                Some(*max_end)
            })
            .collect();
        let mut lines = LineCursor::new(source);
        let definitions = definitions
            .into_iter()
            .map(|definition| DefinitionFact {
                line: lines.at(definition.span.start),
                definition,
            })
            .collect();
        Self {
            targets,
            max_target_end,
            definitions,
        }
    }

    pub(crate) fn target(&self, id: TargetId) -> Option<&TargetFact> {
        let index = self
            .targets
            .binary_search_by_key(&id, |target| target.id)
            .ok()?;
        self.targets.get(index)
    }

    /// Prefer the closest opening marker, with actual containment taking
    /// precedence over the caret immediately after a target.
    pub(crate) fn target_at(&self, offset: usize) -> Option<&TargetFact> {
        let end = self
            .targets
            .partition_point(|target| target.range.start <= offset);
        let start = self.max_target_end[..end].partition_point(|&end| end < offset);
        self.targets[start..end]
            .iter()
            .filter(|target| target.range.end >= offset)
            .min_by_key(|target| {
                (
                    !target.range.contains(&offset),
                    offset - target.range.start,
                    target.range.len(),
                )
            })
    }

    #[allow(
        dead_code,
        reason = "open document navigation cache will read source ordered facts"
    )]
    pub(crate) fn targets(&self) -> &[TargetFact] {
        &self.targets
    }

    #[allow(
        dead_code,
        reason = "open document navigation cache will read definition facts"
    )]
    pub(crate) fn definitions(&self) -> &[DefinitionFact] {
        &self.definitions
    }
}

/// Each pass advances through the source at most once, including CR, CRLF
/// and LF. Pulldown target openers are presented in source order.
struct LineCursor<'a> {
    bytes: &'a [u8],
    at: usize,
    line: usize,
}

impl<'a> LineCursor<'a> {
    fn new(source: &'a str) -> Self {
        Self {
            bytes: source.as_bytes(),
            at: 0,
            line: 1,
        }
    }

    fn at(&mut self, offset: usize) -> usize {
        debug_assert!(self.at <= offset);
        while self.at < offset {
            let byte = self.bytes[self.at];
            self.at += 1;
            if byte == b'\n' || (byte == b'\r' && self.bytes.get(self.at) != Some(&b'\n')) {
                self.line += 1;
            }
        }
        self.line
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rendering::markdown_input::PositionedMarkdown;

    #[test]
    fn nested_repeated_and_multiline_references_keep_source_identity() {
        let text = "前言\r\n[![alt](pic.png)](target.md) [again](target.md)\r\n\r\n[second\r\nline][ref] ![photo][pic]\n\n[ref]: target.md\n[pic]: pic.png\n";
        let input = PositionedMarkdown::new(text);
        let facts = input.into_reference_facts();
        let targets = facts.targets();
        assert_eq!(targets.len(), 5);
        assert_eq!(
            targets
                .iter()
                .map(|f| (&text[f.range.clone()], f.line))
                .collect::<Vec<_>>(),
            [
                ("[![alt](pic.png)](target.md)", 2),
                ("![alt](pic.png)", 2),
                ("[again](target.md)", 2),
                ("[second\r\nline][ref]", 4),
                ("![photo][pic]", 5),
            ]
        );
        assert_eq!(targets[0].label, "alt");
        assert_eq!(targets[1].kind, TargetKind::Image);
        assert_eq!(targets[2].destination, targets[0].destination);
        assert_ne!(targets[2].id, targets[0].id);
        assert_eq!(targets[3].label, "second line");
        assert_eq!(targets[3].reference_label.as_deref(), Some("ref"));
        assert_eq!(targets[4].reference_label.as_deref(), Some("pic"));
        assert_eq!(
            facts
                .definitions()
                .iter()
                .map(|f| (
                    f.definition.label.as_str(),
                    f.definition.destination.as_str(),
                    f.line
                ))
                .collect::<Vec<_>>(),
            [("ref", "target.md", 7), ("pic", "pic.png", 8)]
        );
    }

    #[test]
    fn streamed_target_query_stops_after_the_requested_match() {
        let text = "[one](one.md) [two](two.md)";
        let input = PositionedMarkdown::new(text);
        let result = input.with_stream(|stream| {
            scan_targets(text, stream.events(), |target| {
                assert_eq!(target.destination, "one.md");
                ControlFlow::Break(target.range)
            })
        });
        assert_eq!(result, ControlFlow::Break(0..13));
        assert_eq!(input.materialized(), (false, false));
    }
}
