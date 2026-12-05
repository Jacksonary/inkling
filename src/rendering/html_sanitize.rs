//! Conservative inline HTML allowlist.
//!
//! Markdown's raw HTML is parsed into a tiny set of native tags only when the
//! tags are balanced inside one inline region. Attributes other than a safe
//! `href`, `title`, or anchor `id` are discarded. Everything else stays an
//! `InlineHtml` event and is escaped by the HTML writer.

use pulldown_cmark::{CowStr, Event, HeadingLevel, LinkType, Tag, TagEnd};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TagName {
    Strong,
    Emphasis,
    Del,
    Subscript,
    Superscript,
    Link,
    Anchor,
    Break,
}

#[derive(Clone, Debug)]
struct ParsedTag {
    name: TagName,
    closing: bool,
    self_closing: bool,
    href: Option<String>,
    title: String,
    id: Option<String>,
}

#[derive(Clone, Debug)]
struct Token {
    raw: String,
    tag: Option<ParsedTag>,
}

#[derive(Clone, Debug)]
struct StackEntry {
    event: usize,
    token: usize,
    name: TagName,
}

pub(super) fn sanitize_events(events: Vec<Event<'static>>) -> Vec<Event<'static>> {
    sanitize_positioned_events(
        events
            .into_iter()
            .map(|event| (event, None::<()>))
            .collect(),
    )
    .into_iter()
    .map(|(event, _)| event)
    .collect()
}

pub(super) type PositionedEvent<T> = (Event<'static>, Option<T>);

/// Keep the caller's source provenance on surviving Markdown events. Events
/// synthesized from raw HTML do not represent Markdown source controls.
pub(super) fn sanitize_positioned_events<T>(
    events: Vec<PositionedEvent<T>>,
) -> Vec<PositionedEvent<T>> {
    let events = expand_safe_html_blocks(events);
    let tokenized: Vec<Vec<Token>> = events
        .iter()
        .map(|(event, _)| match event {
            Event::InlineHtml(raw) => tokenize(raw),
            _ => Vec::new(),
        })
        .collect();
    let mut actions: Vec<Vec<Option<Vec<Event<'static>>>>> = tokenized
        .iter()
        .map(|tokens| vec![None; tokens.len()])
        .collect();
    let mut stack: Vec<StackEntry> = Vec::new();

    for (event_index, (event, _)) in events.iter().enumerate() {
        if is_boundary(event) {
            stack.clear();
        }
        for (token_index, token) in tokenized[event_index].iter().enumerate() {
            let Some(tag) = &token.tag else {
                continue;
            };
            if matches!(tag.name, TagName::Break) {
                actions[event_index][token_index] = Some(vec![Event::HardBreak]);
                continue;
            }
            if tag.self_closing {
                if matches!(tag.name, TagName::Link) && tag.href.is_some() {
                    // A self-closing link has no text rectangle. Keep the raw
                    // markup rather than emitting a link with no children.
                } else if matches!(tag.name, TagName::Strong) {
                    actions[event_index][token_index] =
                        Some(vec![Event::Start(Tag::Strong), Event::End(TagEnd::Strong)]);
                } else {
                    // Anchor opens stay raw so the native AST can recover the
                    // id; all other self-closing tags remain escaped.
                }
                continue;
            }
            if tag.closing {
                let matches_opening = stack.last().is_some_and(|entry| {
                    entry.name == tag.name
                        || (tag.name == TagName::Link && entry.name == TagName::Anchor)
                });
                if !matches_opening {
                    continue;
                }
                let entry = stack.pop().expect("entry exists");
                let open = &tokenized[entry.event][entry.token];
                let Some(open_tag) = &open.tag else {
                    continue;
                };
                let (open_events, close_events) = converted_pair(open_tag);
                if let Some(open_events) = open_events {
                    actions[entry.event][entry.token] = Some(open_events);
                }
                actions[event_index][token_index] = Some(close_events);
                continue;
            }
            stack.push(StackEntry {
                event: event_index,
                token: token_index,
                name: tag.name.clone(),
            });
        }
    }

    let mut result = Vec::with_capacity(events.len());
    let mut converted_events = Vec::new();
    for (event_index, event) in events.into_iter().enumerate() {
        if tokenized[event_index].is_empty() {
            result.push(event);
            continue;
        }
        let mut raw = String::new();
        for (token_index, token) in tokenized[event_index].iter().enumerate() {
            match &actions[event_index][token_index] {
                Some(converted) => {
                    flush_raw(&mut raw, &mut converted_events);
                    converted_events.extend(converted.iter().cloned());
                }
                None => raw.push_str(&token.raw),
            }
        }
        flush_raw(&mut raw, &mut converted_events);
        result.extend(converted_events.drain(..).map(|event| (event, None)));
    }
    result
}

/// A tiny set of block elements that carry no styling or behavior of their
/// own. They are flattened into native paragraphs, headings, and rules; inline
/// formatting inside them is still handled by the balanced-tag pass below.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BlockTag {
    Paragraph,
    Division,
    Section,
    Article,
    Main,
    Header,
    Footer,
    Aside,
    Figure,
    Caption,
    Details,
    Summary,
    Heading(u8),
    Rule,
}

fn block_tag(name: &str) -> Option<BlockTag> {
    Some(match name {
        "p" => BlockTag::Paragraph,
        "div" => BlockTag::Division,
        "section" => BlockTag::Section,
        "article" => BlockTag::Article,
        "main" => BlockTag::Main,
        "header" => BlockTag::Header,
        "footer" => BlockTag::Footer,
        "aside" => BlockTag::Aside,
        "figure" => BlockTag::Figure,
        "figcaption" => BlockTag::Caption,
        "details" => BlockTag::Details,
        "summary" => BlockTag::Summary,
        "h1" => BlockTag::Heading(1),
        "h2" => BlockTag::Heading(2),
        "h3" => BlockTag::Heading(3),
        "h4" => BlockTag::Heading(4),
        "h5" => BlockTag::Heading(5),
        "h6" => BlockTag::Heading(6),
        "hr" => BlockTag::Rule,
        _ => return None,
    })
}

fn is_inline_tag_name(name: &str) -> bool {
    matches!(
        name,
        "b" | "strong"
            | "i"
            | "em"
            | "del"
            | "s"
            | "strike"
            | "sub"
            | "sup"
            | "a"
            | "span"
            | "br"
            | "img"
    )
}

fn is_void_inline_tag(name: &str) -> bool {
    matches!(name, "br" | "img")
}

fn raw_tag_shape(raw: &str) -> Option<(String, bool, bool)> {
    if raw.starts_with("<!--")
        || raw.starts_with("<!")
        || raw.starts_with("<?")
        || !raw.starts_with('<')
        || !raw.ends_with('>')
    {
        return None;
    }
    let mut inner = &raw[1..raw.len() - 1];
    if inner.contains('<') {
        return None;
    }
    let mut closing = false;
    if let Some(value) = inner.strip_prefix('/') {
        closing = true;
        inner = value;
    }
    let self_closing = inner.trim_end().ends_with('/');
    if self_closing {
        inner = inner.trim_end().trim_end_matches('/');
    }
    let inner = inner.trim_start();
    let name_end = inner
        .find(|c: char| !(c.is_ascii_alphanumeric() || c == '-'))
        .unwrap_or(inner.len());
    if name_end == 0 {
        return None;
    }
    Some((
        inner[..name_end].to_ascii_lowercase(),
        closing,
        self_closing,
    ))
}

fn expand_safe_html_blocks<T>(events: Vec<PositionedEvent<T>>) -> Vec<PositionedEvent<T>> {
    let mut result = Vec::with_capacity(events.len());
    let mut events = events.into_iter();
    while let Some(event) = events.next() {
        if !matches!(event.0, Event::Start(Tag::HtmlBlock)) {
            result.push(event);
            continue;
        }
        let mut original = vec![event];
        let mut raw = String::new();
        let mut closed = false;
        for inner in events.by_ref() {
            match &inner.0 {
                Event::Html(value) | Event::Text(value) | Event::Code(value) => {
                    raw.push_str(value);
                }
                Event::End(TagEnd::HtmlBlock) => {
                    closed = true;
                    original.push(inner);
                    break;
                }
                _ => {}
            }
            original.push(inner);
        }
        if closed {
            if let Some(expanded) = safe_block_events(&raw) {
                result.extend(expanded.into_iter().map(|event| (event, None)));
            } else {
                result.extend(original);
            }
        } else {
            result.extend(original);
        }
    }
    result
}

fn safe_block_events(raw: &str) -> Option<Vec<Event<'static>>> {
    let tokens = tokenize(raw);
    if tokens.iter().all(|token| token.raw.trim().is_empty()) {
        return Some(Vec::new());
    }
    let mut stack = Vec::new();
    let mut heading_open: Option<u8> = None;
    for token in &tokens {
        let trimmed = token.raw.trim_start();
        if !trimmed.starts_with('<') {
            continue;
        }
        let (name, closing, self_closing) = raw_tag_shape(&token.raw)?;
        if let Some(block) = block_tag(&name) {
            match block {
                BlockTag::Rule if !closing => continue,
                BlockTag::Rule => return None,
                BlockTag::Heading(level) if closing => {
                    if heading_open != Some(level) {
                        return None;
                    }
                    heading_open = None;
                }
                BlockTag::Heading(level) => {
                    if heading_open.is_some() || self_closing {
                        return None;
                    }
                    heading_open = Some(level);
                }
                _ if closing => {
                    if stack.pop() != Some(block) {
                        return None;
                    }
                }
                _ if self_closing => return None,
                _ => stack.push(block),
            }
        } else if !is_inline_tag_name(&name) || self_closing && !is_void_inline_tag(&name) {
            return None;
        }
    }
    if !stack.is_empty() || heading_open.is_some() {
        return None;
    }

    let mut events = Vec::new();
    let mut segment = Vec::new();
    let mut heading: Option<(u8, Vec<Event<'static>>)> = None;
    for token in &tokens {
        let trimmed = token.raw.trim_start();
        if !trimmed.starts_with('<') {
            let text = Event::Text(CowStr::from(decode_entities(&token.raw)));
            if let Some((_, content)) = heading.as_mut() {
                content.push(text);
            } else {
                segment.push(text);
            }
            continue;
        }
        let (name, closing, _) = raw_tag_shape(&token.raw)?;
        let Some(block) = block_tag(&name) else {
            let inline = Event::InlineHtml(CowStr::from(token.raw.clone()));
            if let Some((_, content)) = heading.as_mut() {
                content.push(inline);
            } else {
                segment.push(inline);
            }
            continue;
        };
        match block {
            BlockTag::Heading(level) if closing => {
                let (open_level, content) = heading.take()?;
                if open_level != level {
                    return None;
                }
                events.push(Event::Start(Tag::Heading {
                    level: heading_level(level),
                    id: None,
                    classes: Vec::new(),
                    attrs: Vec::new(),
                }));
                events.extend(content);
                events.push(Event::End(TagEnd::Heading(heading_level(level))));
            }
            BlockTag::Heading(level) => {
                flush_segment(&mut segment, &mut events);
                heading = Some((level, Vec::new()));
            }
            BlockTag::Rule => {
                flush_segment(&mut segment, &mut events);
                if !closing {
                    events.push(Event::Rule);
                }
            }
            _ => flush_segment(&mut segment, &mut events),
        }
    }
    flush_segment(&mut segment, &mut events);
    Some(events)
}

fn flush_segment(segment: &mut Vec<Event<'static>>, events: &mut Vec<Event<'static>>) {
    let meaningful = segment.iter().any(|event| match event {
        Event::Text(text) => !text.trim().is_empty(),
        Event::InlineHtml(raw) => !raw.trim().is_empty(),
        _ => true,
    });
    if meaningful {
        events.push(Event::Start(Tag::Paragraph));
        events.extend(std::mem::take(segment));
        events.push(Event::End(TagEnd::Paragraph));
    } else {
        segment.clear();
    }
}

fn heading_level(level: u8) -> HeadingLevel {
    match level {
        1 => HeadingLevel::H1,
        2 => HeadingLevel::H2,
        3 => HeadingLevel::H3,
        4 => HeadingLevel::H4,
        5 => HeadingLevel::H5,
        _ => HeadingLevel::H6,
    }
}

fn flush_raw(raw: &mut String, result: &mut Vec<Event<'static>>) {
    if !raw.is_empty() {
        result.push(Event::InlineHtml(CowStr::from(std::mem::take(raw))));
    }
}

fn converted_pair(tag: &ParsedTag) -> (Option<Vec<Event<'static>>>, Vec<Event<'static>>) {
    match tag.name {
        TagName::Strong => (
            Some(vec![Event::Start(Tag::Strong)]),
            vec![Event::End(TagEnd::Strong)],
        ),
        TagName::Emphasis => (
            Some(vec![Event::Start(Tag::Emphasis)]),
            vec![Event::End(TagEnd::Emphasis)],
        ),
        TagName::Del => (
            Some(vec![Event::Start(Tag::Strikethrough)]),
            vec![Event::End(TagEnd::Strikethrough)],
        ),
        TagName::Subscript => (
            Some(vec![Event::Start(Tag::Subscript)]),
            vec![Event::End(TagEnd::Subscript)],
        ),
        TagName::Superscript => (
            Some(vec![Event::Start(Tag::Superscript)]),
            vec![Event::End(TagEnd::Superscript)],
        ),
        TagName::Link => {
            let Some(href) = tag.href.as_ref().filter(|href| safe_link(href)) else {
                return (None, Vec::new());
            };
            (
                Some(vec![Event::Start(Tag::Link {
                    link_type: LinkType::Inline,
                    dest_url: CowStr::from(href.clone()),
                    title: CowStr::from(tag.title.clone()),
                    id: CowStr::from(""),
                })]),
                vec![Event::End(TagEnd::Link)],
            )
        }
        TagName::Anchor | TagName::Break => (None, Vec::new()),
    }
}

fn is_boundary(event: &Event<'static>) -> bool {
    matches!(
        event,
        Event::Start(
            Tag::Paragraph
                | Tag::Heading { .. }
                | Tag::TableCell
                | Tag::Item
                | Tag::FootnoteDefinition(_)
                | Tag::BlockQuote(_)
        ) | Event::End(
            TagEnd::Paragraph
                | TagEnd::Heading(_)
                | TagEnd::TableCell
                | TagEnd::Item
                | TagEnd::FootnoteDefinition
                | TagEnd::BlockQuote(_)
        )
    )
}

pub(super) fn anchor_from_html(raw: &str) -> Option<String> {
    let tokens = tokenize(raw);
    for token in tokens {
        let Some(tag) = token.tag else {
            continue;
        };
        if tag.closing || tag.href.is_some() {
            continue;
        }
        if matches!(tag.name, TagName::Link | TagName::Anchor) {
            if let Some(id) = tag.id.filter(|id| safe_anchor_id(id)) {
                return Some(id);
            }
        }
    }
    None
}

pub(super) fn isolated_anchor(raw: &str) -> Option<String> {
    let tokens = tokenize(raw);
    let mut anchor = None;
    for token in tokens {
        if token.raw.trim().is_empty() {
            continue;
        }
        let tag = token.tag?;
        match (tag.name, tag.closing) {
            (TagName::Link | TagName::Anchor, false) if tag.href.is_none() => {
                let id = tag.id?;
                if !safe_anchor_id(&id) || anchor.is_some() {
                    return None;
                }
                anchor = Some(id);
            }
            (TagName::Link | TagName::Anchor, true) => {}
            _ => return None,
        }
    }
    anchor
}

fn tokenize(raw: &str) -> Vec<Token> {
    let mut tokens = Vec::new();
    let mut rest = raw;
    while let Some(start) = rest.find('<') {
        if start > 0 {
            // InlineHtml is normally exactly one tag. Preserve any prefix as a
            // raw token so reconstruction remains lossless.
            tokens.push(Token {
                raw: rest[..start].to_string(),
                tag: None,
            });
        }
        rest = &rest[start..];
        let Some(end) = rest.find('>') else {
            tokens.push(Token {
                raw: rest.to_string(),
                tag: None,
            });
            break;
        };
        let raw_tag = &rest[..=end];
        tokens.push(Token {
            raw: raw_tag.to_string(),
            tag: parse_tag(raw_tag),
        });
        rest = &rest[end + 1..];
    }
    if !rest.is_empty() {
        tokens.push(Token {
            raw: rest.to_string(),
            tag: None,
        });
    }
    tokens
}

fn parse_tag(raw: &str) -> Option<ParsedTag> {
    if raw.starts_with("<!--")
        || raw.starts_with("<!")
        || raw.starts_with("<?")
        || !raw.starts_with('<')
        || !raw.ends_with('>')
    {
        return None;
    }
    let mut inner = &raw[1..raw.len() - 1];
    let mut closing = false;
    if let Some(value) = inner.strip_prefix('/') {
        closing = true;
        inner = value;
    }
    let self_closing = inner.trim_end().ends_with('/');
    if self_closing {
        inner = inner.trim_end().trim_end_matches('/');
    }
    let inner = inner.trim_start();
    let name_end = inner
        .find(|c: char| !(c.is_ascii_alphanumeric() || c == '-'))
        .unwrap_or(inner.len());
    let name = &inner[..name_end].to_ascii_lowercase();
    let name = match name.as_str() {
        "b" | "strong" => TagName::Strong,
        "i" | "em" => TagName::Emphasis,
        "del" | "s" | "strike" => TagName::Del,
        "sub" => TagName::Subscript,
        "sup" => TagName::Superscript,
        "a" => TagName::Link,
        "span" => TagName::Anchor,
        "br" => TagName::Break,
        _ => return None,
    };
    let attrs = &inner[name_end..];
    let href = attribute(attrs, "href").map(decode_entities);
    let title = attribute(attrs, "title")
        .map(decode_entities)
        .unwrap_or_default();
    let id = attribute(attrs, "id")
        .map(decode_entities)
        .filter(|id| safe_anchor_id(id));
    let name = if matches!(name, TagName::Link) && closing {
        TagName::Link
    } else if matches!(name, TagName::Link) && href.is_none() && id.is_some() {
        TagName::Anchor
    } else {
        name
    };
    Some(ParsedTag {
        name,
        closing,
        self_closing,
        href,
        title,
        id,
    })
}

fn attribute<'a>(attrs: &'a str, wanted: &str) -> Option<&'a str> {
    let mut index = 0usize;
    let bytes = attrs.as_bytes();
    while index < bytes.len() {
        while index < bytes.len() && (bytes[index].is_ascii_whitespace() || bytes[index] == b'/') {
            index += 1;
        }
        let name_start = index;
        while index < bytes.len()
            && !bytes[index].is_ascii_whitespace()
            && !matches!(bytes[index], b'=' | b'/' | b'>')
        {
            index += 1;
        }
        let name = &attrs[name_start..index];
        while index < bytes.len() && bytes[index].is_ascii_whitespace() {
            index += 1;
        }
        if index >= bytes.len() || bytes[index] != b'=' {
            continue;
        }
        index += 1;
        while index < bytes.len() && bytes[index].is_ascii_whitespace() {
            index += 1;
        }
        if index >= bytes.len() {
            break;
        }
        let (value_start, value_end) = if matches!(bytes[index], b'"' | b'\'') {
            let quote = bytes[index];
            index += 1;
            let start = index;
            while index < bytes.len() && bytes[index] != quote {
                index += 1;
            }
            let end = index;
            index = (index + 1).min(bytes.len());
            (start, end)
        } else {
            let start = index;
            while index < bytes.len() && !bytes[index].is_ascii_whitespace() && bytes[index] != b'/'
            {
                index += 1;
            }
            (start, index)
        };
        if name.eq_ignore_ascii_case(wanted) {
            return Some(&attrs[value_start..value_end]);
        }
    }
    None
}

fn decode_entities(value: &str) -> String {
    const MAX_SEMICOLON_OFFSET: usize = 12;
    // Every replacement uses no more bytes than its source entity.
    let mut output = String::with_capacity(value.len());
    let mut rest = value;
    while let Some(index) = rest.find('&') {
        output.push_str(&rest[..index]);
        rest = &rest[index..];
        // Inspect bytes so a bounded window ending inside UTF-8 is safe. An
        // ASCII semicolon, if found, is always on a character boundary.
        let Some(end) = rest
            .as_bytes()
            .iter()
            .take(MAX_SEMICOLON_OFFSET + 1)
            .position(|&byte| byte == b';')
        else {
            output.push('&');
            rest = &rest[1..];
            continue;
        };
        let entity = &rest[1..end];
        let decoded = match entity {
            "amp" => Some('&'),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "quot" => Some('"'),
            "apos" | "#39" => Some('\''),
            value if value.starts_with("#x") || value.starts_with("#X") => {
                u32::from_str_radix(&value[2..], 16)
                    .ok()
                    .and_then(char::from_u32)
            }
            value if value.starts_with('#') => {
                value[1..].parse::<u32>().ok().and_then(char::from_u32)
            }
            _ => None,
        };
        if let Some(decoded) = decoded {
            output.push(decoded);
            rest = &rest[end + 1..];
        } else {
            output.push('&');
            rest = &rest[1..];
        }
    }
    output.push_str(rest);
    output
}

pub(super) fn safe_anchor_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value
            .chars()
            .all(|c| c.is_alphanumeric() || matches!(c, '-' | '_' | ':' | '.'))
}

fn safe_link(url: &str) -> bool {
    let url = url.trim();
    if url.is_empty() || url.chars().any(char::is_control) || url.starts_with("//") {
        return false;
    }
    if let Some(colon) = url.find(':') {
        let scheme = &url[..colon];
        if !scheme
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
        {
            return false;
        }
        matches!(
            scheme.to_ascii_lowercase().as_str(),
            "http" | "https" | "mailto"
        )
    } else {
        true
    }
}

/// A sanitized raw `<img>` tag.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct SafeImage {
    pub src: String,
    pub alt: String,
    pub width: Option<f32>,
}

/// Convert one standalone safe `<img>` tag into media metadata.
///
/// Only `src`, `alt`, and a bounded numeric `width` survive. Event handlers,
/// styles, height, `srcset`, and every other attribute are dropped. Local
/// relative paths, MiaoYan-style `/i/...` paths, and HTTPS URLs are accepted;
/// every other scheme stays plain text.
pub(super) fn image_from_html(raw: &str) -> Option<SafeImage> {
    let tokens = tokenize(raw);
    let mut tag = None;
    for token in &tokens {
        if token.raw.trim().is_empty() {
            continue;
        }
        if tag.is_some() {
            return None;
        }
        let (name, closing, _) = raw_tag_shape(&token.raw)?;
        if name != "img" || closing {
            return None;
        }
        tag = Some(token.raw.as_str());
    }
    let tag = tag?;
    let inner = tag.strip_prefix('<')?.strip_suffix('>')?.trim();
    let name_end = inner
        .find(|c: char| !(c.is_ascii_alphanumeric() || c == '-'))
        .unwrap_or(inner.len());
    if !inner[..name_end].eq_ignore_ascii_case("img") {
        return None;
    }
    let attrs = &inner[name_end..];
    let src = decode_entities(attribute(attrs, "src")?).trim().to_string();
    if !safe_image_source(&src) {
        return None;
    }
    let alt = attribute(attrs, "alt")
        .map(decode_entities)
        .unwrap_or_default()
        .chars()
        .filter(|ch| !ch.is_control())
        .take(500)
        .collect();
    let width = attribute(attrs, "width")
        .and_then(parse_image_width)
        .filter(|width| (1.0..=4096.0).contains(width));
    Some(SafeImage { src, alt, width })
}

/// The sanitized header of a block-level `<details>` opener.
///
/// Only the boolean `open` attribute survives; every other attribute is
/// discarded. `summary` holds the raw inner HTML of an optional
/// `<summary>…</summary>` that appeared before the first blank line, so the
/// caller can parse safe inline content with the same allowlist used elsewhere.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct DetailsOpen {
    pub open: bool,
    pub summary: Option<String>,
}

/// Recognize a standalone block-level `<details>` opener.
///
/// The opener must be the first meaningful token, may contain a single
/// `<summary>…</summary>`, and must not carry any other text. That is the
/// CommonMark HTML-block shape produced by the MiaoYan fixture:
/// `<details>` and `<summary>` on adjacent lines followed by a blank line.
pub(super) fn details_open(raw: &str) -> Option<DetailsOpen> {
    let tokens = tokenize(raw);
    let mut index = 0;
    while index < tokens.len() && tokens[index].raw.trim().is_empty() {
        index += 1;
    }
    let first = tokens.get(index)?;
    let (name, closing, self_closing) = raw_tag_shape(&first.raw)?;
    if closing || self_closing || name != "details" {
        return None;
    }
    let attrs = opening_tag_attributes(&first.raw)?;
    let open = has_attribute(attrs, "open");
    index += 1;

    let mut summary = None;
    while index < tokens.len() {
        let token = &tokens[index];
        if token.raw.trim().is_empty() {
            index += 1;
            continue;
        }
        let (name, closing, self_closing) = raw_tag_shape(&token.raw)?;
        if closing || self_closing || name != "summary" || summary.is_some() {
            return None;
        }
        index += 1;
        let mut inner = String::new();
        let mut closed = false;
        while index < tokens.len() {
            let candidate = &tokens[index];
            index += 1;
            if let Some((name, closing, _)) = raw_tag_shape(&candidate.raw)
                && name == "summary"
                && closing
            {
                closed = true;
                break;
            }
            inner.push_str(&candidate.raw);
        }
        if !closed {
            return None;
        }
        summary = Some(inner);
    }
    Some(DetailsOpen { open, summary })
}

/// Whether an HTML block consists solely of a `</details>` closing tag.
pub(super) fn details_close(raw: &str) -> bool {
    let mut found = false;
    for token in tokenize(raw) {
        if token.raw.trim().is_empty() {
            continue;
        }
        if found {
            return false;
        }
        let Some((name, closing, _)) = raw_tag_shape(&token.raw) else {
            return false;
        };
        if !closing || name != "details" {
            return false;
        }
        found = true;
    }
    found
}

/// Return the attribute substring that follows an opening tag's name.
fn opening_tag_attributes(raw_tag: &str) -> Option<&str> {
    let inner = raw_tag.strip_prefix('<')?.strip_suffix('>')?;
    let inner = inner.trim_start();
    let name_end = inner
        .find(|c: char| !(c.is_ascii_alphanumeric() || c == '-'))
        .unwrap_or(inner.len());
    if name_end == 0 || raw_tag.starts_with("</") {
        return None;
    }
    Some(&inner[name_end..])
}

/// HTML boolean attributes are true when present, even without a value.
fn has_attribute(attrs: &str, wanted: &str) -> bool {
    let bytes = attrs.as_bytes();
    let mut index = 0usize;
    while index < bytes.len() {
        while index < bytes.len() && (bytes[index].is_ascii_whitespace() || bytes[index] == b'/') {
            index += 1;
        }
        let name_start = index;
        while index < bytes.len()
            && !bytes[index].is_ascii_whitespace()
            && !matches!(bytes[index], b'=' | b'/' | b'>')
        {
            index += 1;
        }
        let matched = attrs[name_start..index].eq_ignore_ascii_case(wanted);
        while index < bytes.len() && bytes[index].is_ascii_whitespace() {
            index += 1;
        }
        if index < bytes.len() && bytes[index] == b'=' {
            index += 1;
            while index < bytes.len() && bytes[index].is_ascii_whitespace() {
                index += 1;
            }
            if index < bytes.len() && matches!(bytes[index], b'"' | b'\'') {
                let quote = bytes[index];
                index += 1;
                while index < bytes.len() && bytes[index] != quote {
                    index += 1;
                }
                if index < bytes.len() {
                    index += 1;
                }
            } else {
                while index < bytes.len()
                    && !bytes[index].is_ascii_whitespace()
                    && bytes[index] != b'/'
                    && bytes[index] != b'>'
                {
                    index += 1;
                }
            }
        }
        if matched {
            return true;
        }
    }
    false
}

fn parse_image_width(value: &str) -> Option<f32> {
    let value = value
        .trim()
        .strip_suffix("px")
        .unwrap_or(value.trim())
        .trim();
    value.parse::<f32>().ok().filter(|width| width.is_finite())
}

/// Whether a raw image source is a local path, a MiaoYan note-relative path, or
/// an HTTPS URL. Protocol-relative and executable/file schemes are refused.
pub(super) fn safe_image_source(src: &str) -> bool {
    let src = src.trim();
    if src.is_empty()
        || src.len() > 8 * 1024
        || src.starts_with("//")
        || src.starts_with('#')
        || src.chars().any(|ch| ch.is_control() || ch == '\\')
    {
        return false;
    }
    if let Some(colon) = src.find(':') {
        if cfg!(windows) && windows_drive(src) {
            return true;
        }
        let scheme = &src[..colon];
        if !scheme
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '+' | '-' | '.'))
        {
            return false;
        }
        let remote = &src[colon + 1..];
        return scheme.eq_ignore_ascii_case("https")
            && remote.starts_with("//")
            && src.len() > colon + 3
            && !src.chars().any(char::is_whitespace);
    }
    // Local filenames commonly contain spaces. Markdown allows that source
    // spelling even though CommonMark requires it to be escaped or wrapped for
    // parsing; the image compatibility parser handles that separately.
    !src.chars().any(|ch| ch.is_whitespace() && ch != ' ')
}

fn windows_drive(path: &str) -> bool {
    let bytes = path.as_bytes();
    bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && matches!(bytes[2], b'\\' | b'/')
}

#[cfg(test)]
mod tests {
    use super::super::parse_document;
    use super::{image_from_html, safe_image_source};

    #[test]
    fn long_html_text_with_literal_ampersands_keeps_text_and_decodes_entities() {
        let ampersands = "&".repeat(1_000_000);
        let source =
            format!("<p>界 &amp; &#x1F600; &#0000000001; &#00000000001; &无分号 {ampersands}</p>");
        let document = parse_document(&source);
        let [super::super::Block::Paragraph(inlines)] = document.blocks.as_slice() else {
            panic!("expected a sanitized paragraph");
        };
        let [super::super::Inline::Text(text)] = inlines.as_slice() else {
            panic!("expected text");
        };
        assert_eq!(
            text,
            &format!("界 & 😀 \u{1} &#00000000001; &无分号 {ampersands}")
        );
    }

    #[test]
    fn converts_balanced_inline_formatting_only() {
        let document =
            parse_document("A <strong>bold</strong>, <em>italic</em>, <del>gone</del>, <br> next.");
        let super::super::Block::Paragraph(inlines) = &document.blocks[0] else {
            panic!("paragraph");
        };
        assert!(
            inlines
                .iter()
                .any(|inline| matches!(inline, super::super::Inline::Strong(_)))
        );
        assert!(
            inlines
                .iter()
                .any(|inline| matches!(inline, super::super::Inline::Emphasis(_)))
        );
        assert!(
            inlines
                .iter()
                .any(|inline| matches!(inline, super::super::Inline::Strikethrough(_)))
        );
        assert!(
            inlines
                .iter()
                .any(|inline| matches!(inline, super::super::Inline::HardBreak))
        );
    }

    #[test]
    fn leaves_unsafe_or_unbalanced_html_raw() {
        let document = parse_document("<script>alert(1)</script> <strong>open");
        let super::super::Block::Paragraph(inlines) = &document.blocks[0] else {
            panic!("paragraph");
        };
        assert!(
            !inlines
                .iter()
                .any(|inline| matches!(inline, super::super::Inline::Strong(_)))
        );
    }

    #[test]
    fn accepts_safe_links_and_anchors() {
        let document = parse_document(
            "<a id=\"top\"></a>\n\n<a href=\"https://example.com\" title=\"x\">site</a> [bad](javascript:x)",
        );
        let text = format!("{document:?}");
        assert!(text.contains("Anchor(\"top\")"));
        assert!(text.contains("https://example.com"));
    }

    #[test]
    fn admits_safe_img_and_keeps_only_media_attributes() {
        let image = image_from_html(
            r#"<img src="/i/architecture.png" alt="Architecture" width="500" onerror="alert(1)" style="color:red">"#,
        )
        .expect("safe image");
        assert_eq!(image.src, "/i/architecture.png");
        assert_eq!(image.alt, "Architecture");
        assert_eq!(image.width, Some(500.0));

        let remote =
            image_from_html(r#"<img src="https://example.com/a.png" alt="Remote" width="500px">"#)
                .unwrap();
        assert_eq!(remote.width, Some(500.0));
        assert!(safe_image_source(&remote.src));
    }

    #[test]
    fn safe_img_inside_a_safe_block_renders_as_native_media() {
        let document = parse_document(
            r#"<p><img src="/i/architecture.png" alt="Architecture" width="500"></p>"#,
        );
        let text = format!("{document:?}");
        assert!(text.contains("Image {"));
        assert!(text.contains("/i/architecture.png"));
        assert!(text.contains("Some(500.0)"));
    }

    #[test]
    fn leaves_unsafe_or_compound_img_markup_as_text() {
        assert!(image_from_html(r#"<img src="javascript:alert(1)">"#).is_none());
        assert!(image_from_html(r#"<img src="data:text/html;base64,AAAA">"#).is_none());
        assert!(image_from_html(r#"<img src="file:///etc/passwd">"#).is_none());
        assert!(image_from_html(r#"<img src="//example.com/a.png">"#).is_none());
        assert!(image_from_html(r#"<p><img src="/i/a.png"></p>"#).is_none());
    }

    #[test]
    fn details_helpers_keep_only_the_boolean_open_and_summary_text() {
        let header = super::details_open(
            "<details open onclick=\"alert(1)\" data-x=\"y\">\n<summary>Show <strong>more</strong></summary>\n",
        )
        .expect("safe details header");
        assert!(header.open);
        assert_eq!(
            header.summary.as_deref(),
            Some("Show <strong>more</strong>")
        );

        let attributed = super::details_open(
            "<details OPEN=\"open\" class=\"x\">\n<summary id=\"s\">Title</summary>\n",
        )
        .expect("boolean attribute value still means open");
        assert!(attributed.open);
        assert_eq!(attributed.summary.as_deref(), Some("Title"));

        let closed = super::details_open("<details>\n<summary>Title</summary>\n").unwrap();
        assert!(!closed.open);

        assert!(super::details_close("</details>\n"));
        assert!(super::details_close("  </DETAILS>  "));
    }

    #[test]
    fn details_helpers_reject_malformed_markup_and_other_text() {
        assert!(super::details_open("</details>\n").is_none());
        assert!(super::details_open("<details> trailing\n").is_none());
        assert!(super::details_open("<details>\n<summary>unterminated\n").is_none());
        assert!(super::details_open("<detailsx>\n").is_none());
        assert!(
            super::details_open("<details><summary>header</summary> trailing</details>\n")
                .is_none()
        );
        assert!(!super::details_close("</details> trailing"));
        assert!(!super::details_close("<details>"));
        assert!(!super::details_close(""));
    }
}
