//! Obsidian links and embeds projected from the shared positioned Markdown.
//!
//! The editor, Reading, export, and reference facts all consume one Markdown
//! parse. This module synthesizes only the wiki-link events that the renderer
//! needs from eligible text spans in that existing event stream. Ordinary
//! documents keep borrowing the raw events unchanged.
//!
//! Standalone image embeds retain their Obsidian `|width` syntax as display
//! metadata; no source bytes are rewritten. Embeds that the visual editor does
//! not already treat as images stay literal text instead of becoming links.

use std::ops::Range;

use pulldown_cmark::{CowStr, Event, LinkType, Tag, TagEnd};

use super::{
    image_syntax::parse_display_width, markdown_input::PositionedEvent, safe_image_source,
};

/// Parsed contents of one standalone `![[target|width]]` paragraph.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct ObsidianEmbed<'a> {
    pub target: &'a str,
    pub width: Option<f32>,
}

pub(crate) fn standalone_embed(paragraph: &str) -> Option<ObsidianEmbed<'_>> {
    let text = paragraph.trim();
    if text.contains(['\r', '\n']) {
        return None;
    }
    let inner = text.strip_prefix("![[")?.strip_suffix("]]")?;
    let (target, alias) = match inner.split_once('|') {
        Some((target, rest)) => (target.trim(), rest.split('|').next().unwrap_or_default()),
        None => (inner.trim(), ""),
    };
    if target.is_empty() {
        return None;
    }
    // The editor has always treated the image alias slot as display width.
    // A non-numeric alias stays display-only and does not become a caption.
    // With no pipe, the target is always the target: `![[320]]` is not a
    // shorthand for width 320.
    let width = parse_display_width(alias.strip_suffix("px").unwrap_or(alias).trim());
    Some(ObsidianEmbed { target, width })
}

/// Synthesize source-mapped wiki links and standalone image embeds from the
/// existing raw event stream. Returns `None` when no eligible construct exists,
/// so callers can keep borrowing the ordinary raw events without a clone.
pub(crate) fn synthesize_events<'a>(
    source: &str,
    events: &[PositionedEvent<'a>],
) -> Option<Vec<PositionedEvent<'a>>> {
    if !source.contains("[[") || !has_projection(source, events) {
        return None;
    }
    let mut output = Vec::with_capacity(events.len() + 8);
    let mut protected = 0usize;
    let mut at = 0;
    while at < events.len() {
        let positioned = &events[at];
        match &positioned.event {
            Event::Start(tag) => {
                if protected == 0
                    && matches!(tag, Tag::Paragraph)
                    && let Some(embed) = standalone_image(source, events, at)
                {
                    output.push(positioned.clone());
                    output.push(PositionedEvent {
                        event: Event::Start(Tag::Image {
                            link_type: LinkType::WikiLink {
                                has_pothole: embed.has_pothole,
                            },
                            dest_url: CowStr::Boxed(embed.target.to_owned().into_boxed_str()),
                            title: CowStr::Borrowed(""),
                            id: CowStr::Borrowed(""),
                        }),
                        span: embed.span.clone(),
                        image_width: embed.width,
                    });
                    output.push(PositionedEvent::new(Event::End(TagEnd::Image), embed.span));
                    let end = matching_end(events, at, TagEnd::Paragraph);
                    output.push(events[end].clone());
                    at = end + 1;
                    continue;
                }
                if protects(tag) {
                    protected += 1;
                }
                output.push(positioned.clone());
                at += 1;
            }
            Event::End(end) => {
                if protects_end(*end) {
                    protected = protected.saturating_sub(1);
                }
                output.push(positioned.clone());
                at += 1;
            }
            Event::Text(value) if protected == 0 => {
                let (run_end, exact) = exact_text_run(source, events, at, value);
                if exact {
                    let run_span = events[at].span.start..events[run_end - 1].span.end;
                    if let Some(replacements) =
                        project_text_run(source, &source[run_span.clone()], run_span.start)
                    {
                        output.extend(replacements);
                        at = run_end;
                        continue;
                    }
                }
                output.extend(events[at..run_end].iter().cloned());
                at = run_end;
            }
            _ => {
                output.push(positioned.clone());
                at += 1;
            }
        }
    }
    Some(output)
}

/// Whether any eligible wiki construct exists in the raw event stream. This
/// keeps documents whose only `[[` occurrences are code, raw HTML, or escaped
/// text on the untouched borrowed path.
fn has_projection(source: &str, events: &[PositionedEvent<'_>]) -> bool {
    let mut protected = 0usize;
    let mut at = 0;
    while at < events.len() {
        match &events[at].event {
            Event::Start(tag) => {
                if protected == 0
                    && matches!(tag, Tag::Paragraph)
                    && standalone_image(source, events, at).is_some()
                {
                    return true;
                }
                if protects(tag) {
                    protected += 1;
                }
                at += 1;
            }
            Event::End(end) => {
                if protects_end(*end) {
                    protected = protected.saturating_sub(1);
                }
                at += 1;
            }
            Event::Text(value) if protected == 0 => {
                let (run_end, exact) = exact_text_run(source, events, at, value);
                if exact {
                    let run_span = events[at].span.start..events[run_end - 1].span.end;
                    if run_has_wiki(source, &source[run_span.clone()], run_span.start) {
                        return true;
                    }
                }
                at = run_end;
            }
            _ => at += 1,
        }
    }
    false
}

fn exact_text_run(
    source: &str,
    events: &[PositionedEvent<'_>],
    start: usize,
    value: &CowStr<'_>,
) -> (usize, bool) {
    let mut end = start + 1;
    let Some(first) = source.get(events[start].span.clone()) else {
        return (end, false);
    };
    if first != value.as_ref() {
        return (end, false);
    }
    let mut run_end = events[start].span.end;
    while let Some(positioned) = events.get(end) {
        let Event::Text(next) = &positioned.event else {
            break;
        };
        if positioned.span.start != run_end {
            break;
        }
        let Some(bytes) = source.get(positioned.span.clone()) else {
            break;
        };
        if bytes != next.as_ref() {
            break;
        }
        run_end = positioned.span.end;
        end += 1;
    }
    (end, true)
}

fn run_has_wiki(source: &str, run: &str, run_start: usize) -> bool {
    next_wiki(run, 0, source, run_start).is_some()
}

fn project_text_run<'a>(
    source: &str,
    run: &str,
    run_start: usize,
) -> Option<Vec<PositionedEvent<'a>>> {
    let mut output = Vec::new();
    let mut cursor = 0;
    while let Some(wiki) = next_wiki(run, cursor, source, run_start) {
        if wiki.start > cursor {
            output.push(text_event(
                &run[cursor..wiki.start],
                run_start + cursor..run_start + wiki.start,
            ));
        }
        let span = run_start + wiki.start..run_start + wiki.end;
        output.push(PositionedEvent::new(
            Event::Start(Tag::Link {
                link_type: LinkType::WikiLink {
                    has_pothole: wiki.has_alias,
                },
                dest_url: CowStr::Boxed(wiki.target.to_owned().into_boxed_str()),
                title: CowStr::Borrowed(""),
                id: CowStr::Borrowed(""),
            }),
            span.clone(),
        ));
        output.push(text_event(
            &wiki.display,
            run_start + wiki.display_start..run_start + wiki.display_end,
        ));
        output.push(PositionedEvent::new(Event::End(TagEnd::Link), span));
        cursor = wiki.end;
    }
    if output.is_empty() {
        return None;
    }
    if cursor < run.len() {
        output.push(text_event(
            &run[cursor..],
            run_start + cursor..run_start + run.len(),
        ));
    }
    Some(output)
}

fn text_event<'a>(value: &str, span: Range<usize>) -> PositionedEvent<'a> {
    PositionedEvent::new(
        Event::Text(CowStr::Boxed(value.to_owned().into_boxed_str())),
        span,
    )
}

struct WikiOccurrence<'a> {
    start: usize,
    end: usize,
    target: &'a str,
    display: String,
    display_start: usize,
    display_end: usize,
    has_alias: bool,
}

fn next_wiki<'a>(
    run: &'a str,
    from: usize,
    source: &str,
    run_start: usize,
) -> Option<WikiOccurrence<'a>> {
    let bytes = run.as_bytes();
    let mut at = from;
    while at + 1 < bytes.len() {
        if bytes[at] != b'[' || bytes[at + 1] != b'[' {
            at += 1;
            continue;
        }
        if at > 0 && bytes[at - 1] == b'!'
            || at == 0 && source.as_bytes().get(run_start.wrapping_sub(1)) == Some(&b'!')
        {
            at += 2;
            continue;
        }
        if preceded_by_backslash(run, at, source, run_start) {
            at += 2;
            continue;
        }
        let Some(close) = find_close(run, at + 2) else {
            at += 2;
            continue;
        };
        let inner_start = at + 2;
        let inner = &run[inner_start..close];
        let (target, display) = zorite_markdown::syntax::wiki_target_display(inner);
        if target.is_empty() {
            at += 2;
            continue;
        }
        let has_alias = inner.contains('|');
        let (display_start, display_end) = display_offsets(inner, inner_start);
        return Some(WikiOccurrence {
            start: at,
            end: close + 2,
            target,
            display: wiki_display(target, display),
            display_start,
            display_end,
            has_alias,
        });
    }
    None
}

fn find_close(run: &str, from: usize) -> Option<usize> {
    let bytes = run.as_bytes();
    let mut at = from;
    while at + 1 < bytes.len() {
        if bytes[at] == b']' && bytes[at + 1] == b']' {
            return Some(at);
        }
        at += 1;
    }
    None
}

/// Byte offsets of the displayed text inside the source run. An explicit alias
/// points at the alias bytes; a missing or empty alias points at the target
/// bytes, matching `wiki_target_display`.
fn display_offsets(inner: &str, inner_start: usize) -> (usize, usize) {
    if let Some(pipe) = inner.find('|') {
        let rest = &inner[pipe + 1..];
        let alias = rest.trim();
        if !alias.is_empty() {
            let lead = rest.len() - rest.trim_start().len();
            let start = inner_start + pipe + 1 + lead;
            return (start, start + alias.len());
        }
    }
    let target_end = inner.find('|').unwrap_or(inner.len());
    let target = &inner[..target_end];
    let lead = target.len() - target.trim_start().len();
    let start = inner_start + lead;
    (start, start + target.trim().len())
}

fn preceded_by_backslash(run: &str, at: usize, source: &str, run_start: usize) -> bool {
    let mut count = 0usize;
    let mut remaining = at;
    while remaining > 0 && run.as_bytes()[remaining - 1] == b'\\' {
        count += 1;
        remaining -= 1;
    }
    if remaining == 0 {
        let mut absolute = run_start;
        while absolute > 0 && source.as_bytes()[absolute - 1] == b'\\' {
            count += 1;
            absolute -= 1;
        }
    }
    count % 2 == 1
}

fn wiki_display(target: &str, alias: &str) -> String {
    if alias != target || alias.is_empty() {
        return alias.to_owned();
    }
    let (page, id) = zorite_markdown::syntax::split_block_anchor(target);
    if let Some(id) = id {
        return format!("{page} → {id}");
    }
    let (page, heading) = zorite_markdown::syntax::split_heading_anchor(target);
    heading.map_or_else(
        || target.to_owned(),
        |heading| format!("{page} → {}", heading.trim()),
    )
}

struct StandaloneImage<'a> {
    span: Range<usize>,
    target: &'a str,
    width: Option<f32>,
    has_pothole: bool,
}

fn standalone_image<'a>(
    source: &'a str,
    events: &[PositionedEvent<'a>],
    start: usize,
) -> Option<StandaloneImage<'a>> {
    let end = matching_end(events, start, TagEnd::Paragraph);
    let body = &events[start + 1..end];
    let first = body.first()?;
    let last = body.last()?;
    let body_span = first.span.start..last.span.end;
    let raw = source.get(body_span.clone())?;
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.contains(['\r', '\n']) {
        return None;
    }
    let embed = standalone_embed(trimmed)?;
    if !safe_image_source(embed.target) {
        return None;
    }
    let mut at = body_span.start;
    for positioned in body {
        let Event::Text(value) = &positioned.event else {
            return None;
        };
        if positioned.span.start != at
            || source.get(positioned.span.clone()) != Some(value.as_ref())
        {
            return None;
        }
        at = positioned.span.end;
    }
    let leading = raw.len() - raw.trim_start().len();
    let content_start = body_span.start + leading;
    (at == body_span.end).then_some(StandaloneImage {
        span: content_start..content_start + trimmed.len(),
        target: embed.target,
        width: embed.width,
        has_pothole: trimmed.contains('|'),
    })
}

fn protects(tag: &Tag<'_>) -> bool {
    matches!(
        tag,
        Tag::CodeBlock(_) | Tag::HtmlBlock | Tag::Link { .. } | Tag::Image { .. }
    )
}

fn protects_end(tag: TagEnd) -> bool {
    matches!(
        tag,
        TagEnd::CodeBlock | TagEnd::HtmlBlock | TagEnd::Link | TagEnd::Image
    )
}

fn matching_end(events: &[PositionedEvent<'_>], start: usize, end: TagEnd) -> usize {
    let mut depth = 0usize;
    for (at, positioned) in events.iter().enumerate().skip(start + 1) {
        match &positioned.event {
            Event::Start(tag) if tag.to_end() == end => depth += 1,
            Event::End(actual) if *actual == end && depth == 0 => return at,
            Event::End(actual) if *actual == end => depth = depth.saturating_sub(1),
            _ => {}
        }
    }
    events.len() - 1
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rendering::{
        Block, Inline, image_syntax, markdown_input::PositionedMarkdown, parse_document,
    };

    #[test]
    fn standalone_embed_keeps_width_and_rejects_mixed_text() {
        assert_eq!(
            standalone_embed(" ![[note.assets/photo space.png|240px]] "),
            Some(ObsidianEmbed {
                target: "note.assets/photo space.png",
                width: Some(240.)
            })
        );
        assert_eq!(
            standalone_embed("![[asset.png|alias]]"),
            Some(ObsidianEmbed {
                target: "asset.png",
                width: None
            })
        );
        assert_eq!(
            standalone_embed("![[320]]"),
            Some(ObsidianEmbed {
                target: "320",
                width: None
            })
        );
        assert_eq!(standalone_embed("before ![[asset.png]]"), None);
        assert_eq!(standalone_embed("![[asset.png]] after"), None);
        assert_eq!(standalone_embed("![[asset.png|0]]").unwrap().width, None);
        assert_eq!(standalone_embed("![[asset.png|5000]]").unwrap().width, None);
    }

    #[test]
    fn projected_wiki_links_have_exact_spans_aliases_and_duplicates() {
        let source = "See [[Note#Part]] and [[Other|Alias]] then [[Note#Part]].\n";
        let input = PositionedMarkdown::new(source);
        let projected = input.projected_events();
        let links = projected
            .iter()
            .filter_map(|positioned| {
                let Event::Start(Tag::Link { dest_url, .. }) = &positioned.event else {
                    return None;
                };
                Some((dest_url.as_ref(), &source[positioned.span.clone()]))
            })
            .collect::<Vec<_>>();
        assert_eq!(
            links,
            [
                ("Note#Part", "[[Note#Part]]"),
                ("Other", "[[Other|Alias]]"),
                ("Note#Part", "[[Note#Part]]"),
            ]
        );
        let document = parse_document(source);
        let Block::Paragraph(inlines) = &document.blocks[0] else {
            panic!("paragraph");
        };
        assert!(matches!(
            &inlines[1],
            Inline::Link { url, children, .. }
                if url == "Note#Part" && matches!(children.as_slice(), [Inline::Text(text)] if text == "Note → Part")
        ));
        assert!(matches!(
            &inlines[3],
            Inline::Link { url, children, .. }
                if url == "Other" && matches!(children.as_slice(), [Inline::Text(text)] if text == "Alias")
        ));
    }

    #[test]
    fn raw_editor_events_remain_unchanged_while_projection_handles_nesting() {
        let source = "**[[A|one]] [[A|two]]** [![alt](pic.png)](target.md)";
        let input = PositionedMarkdown::new(source);
        assert!(!input.raw_events().iter().any(|positioned| {
            matches!(
                &positioned.event,
                Event::Start(Tag::Link {
                    link_type: LinkType::WikiLink { .. },
                    ..
                })
            )
        }));
        let projected = input.projected_events();
        let wiki = projected
            .iter()
            .filter(|positioned| {
                matches!(
                    &positioned.event,
                    Event::Start(Tag::Link {
                        link_type: LinkType::WikiLink { .. },
                        ..
                    })
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(wiki.len(), 2);
        assert_eq!(&source[wiki[0].span.clone()], "[[A|one]]");
        assert_eq!(&source[wiki[1].span.clone()], "[[A|two]]");
        assert!(
            projected
                .iter()
                .any(|positioned| matches!(positioned.event, Event::Start(Tag::Image { .. })))
        );
        assert!(projected.iter().any(|positioned| matches!(
            positioned.event,
            Event::Start(Tag::Link {
                link_type: LinkType::Inline,
                ..
            })
        )));
    }

    #[test]
    fn code_html_and_unknown_markdown_remain_literal() {
        let source = concat!(
            "---\nrender_html: false\n---\n\n",
            "`[[code]]` and ```literal [[fence]]```\n\n",
            "<span data-note=\"[[attr]]\">[[visible]]</span>\n\n",
            "[[unfinished and \\[[escaped\n",
        );
        let input = PositionedMarkdown::new(source);
        let projected = input.projected_events();
        assert!(projected.iter().any(|positioned| matches!(
            &positioned.event,
            Event::Code(value) if value.as_ref() == "[[code]]"
        )));
        assert!(!projected.iter().any(|positioned| {
            matches!(
                &positioned.event,
                Event::Start(Tag::Link {
                    link_type: LinkType::WikiLink { .. },
                    ..
                }) if source[positioned.span.clone()].contains("code")
                    || source[positioned.span.clone()].contains("fence")
                    || source[positioned.span.clone()].contains("attr")
                    || source[positioned.span.clone()].contains("escaped")
            )
        }));
    }

    #[test]
    fn code_only_wiki_markers_keep_the_borrowed_raw_path() {
        let source = "`[[code]]` and ```literal [[fence]]```\n";
        let input = PositionedMarkdown::new(source);
        assert!(std::ptr::eq(input.projected_events(), input.raw_events()));
    }

    #[test]
    fn standalone_image_embed_projects_to_one_empty_alt_image() {
        let source = "![[note.assets/photo space.png|240px]]\n\nAfter\n";
        let input = PositionedMarkdown::new(source);
        let projected = input.projected_events();
        let images = projected
            .iter()
            .filter(|positioned| matches!(positioned.event, Event::Start(Tag::Image { .. })))
            .collect::<Vec<_>>();
        assert_eq!(images.len(), 1);
        assert_eq!(
            images[0].span,
            0.."![[note.assets/photo space.png|240px]]".len()
        );
        assert_eq!(images[0].image_width, Some(240.));
        let document = parse_document(source);
        let Block::Paragraph(inlines) = &document.blocks[0] else {
            panic!("image paragraph");
        };
        assert!(matches!(
            inlines.as_slice(),
            [Inline::Image { url, alt, width, .. }]
                if url == "note.assets/photo space.png"
                    && alt.is_empty()
                    && *width == Some(240.)
        ));
    }

    #[test]
    fn standalone_embeds_with_layout_whitespace_keep_exact_spans() {
        let source = "> ![[asset.png|120]]  \n\n- ![[other.png]]\n";
        let document = parse_document(source);
        let blocks = document.blocks.as_slice();
        let quote = blocks
            .iter()
            .find_map(|block| match block {
                Block::Quote { blocks, .. } => Some(blocks),
                _ => None,
            })
            .expect("quote");
        assert!(matches!(
            quote.as_slice(),
            [Block::Paragraph(inlines)]
                if matches!(inlines.as_slice(), [Inline::Image { url, width: Some(120.), .. }] if url == "asset.png")
        ));
        let list = blocks
            .iter()
            .find_map(|block| match block {
                Block::List { items, .. } => Some(items),
                _ => None,
            })
            .expect("list");
        // The visual editor only classifies explicit paragraph content as a
        // standalone image block. A tight list item therefore keeps the same
        // literal embed text instead of gaining a new clickable-link form.
        assert!(matches!(
            list.as_slice(),
            [item] if matches!(
                item.blocks.as_slice(),
                [Block::Paragraph(inlines)]
                    if crate::rendering::plain_inlines(inlines) == "![[other.png]]"
                        && !inlines.iter().any(|inline| matches!(inline, Inline::Link { .. } | Inline::Image { .. }))
            )
        ));
        let input = PositionedMarkdown::new(source);
        let images = input
            .projected_events()
            .iter()
            .filter(|positioned| matches!(positioned.event, Event::Start(Tag::Image { .. })))
            .map(|positioned| &source[positioned.span.clone()])
            .collect::<Vec<_>>();
        assert_eq!(images, ["![[asset.png|120]]"]);
    }

    #[test]
    fn numeric_target_is_not_a_width_and_mid_text_embeds_stay_literal() {
        let source = "before ![[asset.png|120]] after\n\n![[320]]\n\n![[javascript:bad]]\n";
        let input = PositionedMarkdown::new(source);
        let projected = input.projected_events();
        assert!(!projected.iter().any(|positioned| {
            matches!(
                positioned.event,
                Event::Start(Tag::Link {
                    link_type: LinkType::WikiLink { .. },
                    ..
                })
            )
        }));
        let images = projected
            .iter()
            .filter(|positioned| matches!(positioned.event, Event::Start(Tag::Image { .. })))
            .collect::<Vec<_>>();
        assert_eq!(images.len(), 1);
        assert_eq!(images[0].image_width, None);
        assert_eq!(&source[images[0].span.clone()], "![[320]]");
        let document = parse_document(source);
        let Block::Paragraph(first) = &document.blocks[0] else {
            panic!("first paragraph");
        };
        assert_eq!(
            crate::rendering::plain_inlines(first),
            "before ![[asset.png|120]] after"
        );
        assert!(
            !first
                .iter()
                .any(|inline| matches!(inline, Inline::Link { .. } | Inline::Image { .. }))
        );
        let Block::Paragraph(second) = &document.blocks[1] else {
            panic!("numeric paragraph");
        };
        assert!(matches!(
            second.as_slice(),
            [Inline::Image { url, alt, width, .. }]
                if url == "320" && alt.is_empty() && width.is_none()
        ));
        let Block::Paragraph(third) = &document.blocks[2] else {
            panic!("unsafe paragraph");
        };
        assert_eq!(
            crate::rendering::plain_inlines(third),
            "![[javascript:bad]]"
        );
        assert!(
            !third
                .iter()
                .any(|inline| matches!(inline, Inline::Link { .. } | Inline::Image { .. }))
        );
    }

    #[test]
    fn no_alias_wiki_links_keep_the_target_text() {
        let source = "[[Note]] [[Note#Part]] [[ Note ]] [[Note|]]\n";
        let document = parse_document(source);
        let Block::Paragraph(inlines) = &document.blocks[0] else {
            panic!("paragraph");
        };
        let links = inlines
            .iter()
            .filter_map(|inline| {
                let Inline::Link { url, children, .. } = inline else {
                    return None;
                };
                Some((url.as_str(), crate::rendering::plain_inlines(children)))
            })
            .collect::<Vec<_>>();
        assert_eq!(
            links,
            [
                ("Note", "Note".to_owned()),
                ("Note#Part", "Note → Part".to_owned()),
                ("Note", "Note".to_owned()),
                ("Note", "Note".to_owned()),
            ]
        );
    }

    #[test]
    fn projected_text_spans_map_to_the_visible_source_bytes() {
        let source = "[[ Note ]] and [[Other | Alias ]]\n";
        let input = PositionedMarkdown::new(source);
        let projected = input.projected_events();
        let text = projected
            .iter()
            .filter_map(|positioned| {
                let Event::Text(value) = &positioned.event else {
                    return None;
                };
                Some((value.as_ref(), &source[positioned.span.clone()]))
            })
            .collect::<Vec<_>>();
        assert_eq!(
            text,
            [("Note", "Note"), (" and ", " and "), ("Alias", "Alias")]
        );
    }

    #[test]
    fn width_parser_is_shared_by_markdown_and_obsidian_metadata() {
        let source = "![a](a.png){width= 120px}\n\n![[b.png| 240px]]\n";
        let input = PositionedMarkdown::new(source);
        let widths = input
            .projected_events()
            .iter()
            .filter(|positioned| matches!(positioned.event, Event::Start(Tag::Image { .. })))
            .map(|positioned| positioned.image_width)
            .collect::<Vec<_>>();
        assert_eq!(widths, [Some(120.), Some(240.)]);
        assert_eq!(
            image_syntax::width_suffix("{width=120px}", 0)
                .unwrap()
                .value,
            120.
        );
    }

    #[test]
    fn details_summary_uses_the_same_wiki_projection_without_a_full_parse() {
        let source = "<details>\n<summary>See [[Note|Alias]]</summary>\n\nbody\n\n</details>\n";
        let document = parse_document(source);
        let Block::Details { summary, .. } = &document.blocks[0] else {
            panic!("details");
        };
        assert_eq!(crate::rendering::plain_inlines(summary), "See Alias");
        assert!(summary.iter().any(|inline| matches!(
            inline,
            Inline::Link { url, children, .. }
                if url == "Note" && matches!(children.as_slice(), [Inline::Text(text)] if text == "Alias")
        )));
    }

    #[test]
    fn projection_is_shared_with_static_source_facts() {
        let source: std::sync::Arc<str> = "[[One]] [[Two|Label]]".into();
        let input = PositionedMarkdown::new(source);
        let facts = input.into_reference_facts();
        assert_eq!(facts.targets().len(), 2);
        assert_eq!(
            facts.targets()[0].kind,
            super::super::markdown_targets::TargetKind::Link
        );
        assert_eq!(facts.targets()[1].label, "Label");
    }
}
