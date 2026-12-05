//! Bounded YAML-style front matter used by MarkText-compatible documents.
//!
//! This is intentionally a small, data-only subset. It never evaluates tags,
//! anchors, aliases, or other YAML features and never exposes the front matter
//! to HTML as raw markup.

use std::collections::BTreeMap;

use super::source_lines::lines_with_endings;

const MAX_FRONT_MATTER_BYTES: usize = 256 * 1024;
const MAX_FRONT_MATTER_LINES: usize = 512;
const MAX_FIELDS: usize = 256;
const MAX_VALUE_BYTES: usize = 64 * 1024;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FrontMatter {
    values: BTreeMap<String, String>,
    lists: BTreeMap<String, Vec<String>>,
}

impl FrontMatter {
    pub fn get(&self, key: &str) -> Option<&str> {
        self.values
            .get(&key.to_ascii_lowercase())
            .map(String::as_str)
    }

    pub fn title(&self) -> Option<&str> {
        self.get("title").filter(|value| !value.trim().is_empty())
    }

    pub fn author(&self) -> Option<&str> {
        self.get("author")
            .or_else(|| self.get("authors"))
            .filter(|value| !value.trim().is_empty())
    }

    pub fn date(&self) -> Option<&str> {
        self.get("date")
            .or_else(|| self.get("created"))
            .filter(|value| !value.trim().is_empty())
    }

    pub fn summary(&self) -> Option<&str> {
        self.get("summary")
            .or_else(|| self.get("description"))
            .or_else(|| self.get("abstract"))
            .filter(|value| !value.trim().is_empty())
    }

    pub fn language(&self) -> Option<&str> {
        self.get("lang")
            .or_else(|| self.get("language"))
            .filter(|value| !value.trim().is_empty())
    }

    pub fn tags(&self) -> &[String] {
        self.lists.get("tags").map(Vec::as_slice).unwrap_or(&[])
    }

    /// Whether safe raw HTML structures and inline formatting may be parsed.
    ///
    /// Raw HTML is enabled by default. The YAML-style value `false` (in any
    /// ASCII letter case) turns every raw HTML event into literal text for this
    /// document. Unrecognized values retain the default because this switch
    /// only gates the conservative HTML allowlist, not arbitrary HTML.
    pub fn render_html(&self) -> bool {
        !self
            .get("render_html")
            .is_some_and(|value| value.trim().eq_ignore_ascii_case("false"))
    }

    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.values.is_empty() && self.lists.is_empty()
    }
}

pub(crate) fn split(text: &str) -> (FrontMatter, &str) {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut lines = lines_with_endings(text);
    let Some(first) = lines.next().filter(|line| line.trim() == "---") else {
        return (FrontMatter::default(), text);
    };

    let content_start = first.len();
    let mut cursor = content_start;
    for line in lines.take(MAX_FRONT_MATTER_LINES) {
        if cursor - content_start > MAX_FRONT_MATTER_BYTES {
            return (FrontMatter::default(), text);
        }
        if matches!(line.trim(), "---" | "...") {
            let content = &text[content_start..cursor];
            if looks_like_mapping(content) {
                return (parse_mapping(content), &text[cursor + line.len()..]);
            }
            return (FrontMatter::default(), text);
        }
        cursor += line.len();
    }
    (FrontMatter::default(), text)
}

fn mapping_lines(content: &str) -> impl Iterator<Item = &str> {
    lines_with_endings(content).map(|line| line.trim_end_matches(['\r', '\n']))
}

fn looks_like_mapping(content: &str) -> bool {
    mapping_lines(content).any(|line| {
        if line.is_empty() || line.starts_with(['\t', ' ']) || line.trim_start().starts_with('#') {
            return false;
        }
        let Some((key, _)) = line.split_once(':') else {
            return false;
        };
        !key.trim().is_empty()
            && key
                .trim()
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    })
}

fn parse_mapping(content: &str) -> FrontMatter {
    let mut front = FrontMatter::default();
    let lines: Vec<&str> = mapping_lines(content).collect();
    let mut index = 0usize;
    while index < lines.len() && front.values.len() + front.lists.len() < MAX_FIELDS {
        let line = lines[index];
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            index += 1;
            continue;
        }
        if line.starts_with([' ', '\t']) {
            index += 1;
            continue;
        }
        let Some((key, raw_value)) = line.split_once(':') else {
            index += 1;
            continue;
        };
        let key = key.trim().to_ascii_lowercase();
        if key.is_empty()
            || !key
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        {
            index += 1;
            continue;
        }
        let mut value = strip_inline_comment(raw_value.trim()).to_string();
        index += 1;
        if matches!(value.as_str(), "|" | ">" | "|-" | ">-" | "|+" | ">+") {
            let folded = value.starts_with('>');
            let mut block = Vec::new();
            while index < lines.len() {
                let next = lines[index];
                if !next.trim().is_empty() && !next.starts_with([' ', '\t']) {
                    break;
                }
                block.push(next.trim_start());
                index += 1;
            }
            while block.last().is_some_and(|line| line.is_empty()) {
                block.pop();
            }
            let text = if folded {
                block.join(" ")
            } else {
                block.join("\n")
            };
            value = text;
        } else if value.is_empty() {
            let mut list = Vec::new();
            while index < lines.len() {
                let next = lines[index];
                let item = next.trim_start();
                if !next.starts_with([' ', '\t']) && !item.is_empty() {
                    break;
                }
                if item.is_empty() || item.starts_with('#') {
                    index += 1;
                    continue;
                }
                if let Some(item) = item.strip_prefix('-') {
                    let item = parse_scalar(item.trim());
                    if !item.is_empty() {
                        list.push(item);
                    }
                    index += 1;
                } else {
                    break;
                }
            }
            if !list.is_empty() {
                front.lists.insert(key, list);
                continue;
            }
        }

        if value.starts_with('[') && value.ends_with(']') {
            let list = value[1..value.len().saturating_sub(1)]
                .split(',')
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(parse_scalar)
                .collect::<Vec<_>>();
            if !list.is_empty() {
                front.lists.insert(key, list);
                continue;
            }
        }
        let value = parse_scalar(&value);
        if !value.is_empty() && value.len() <= MAX_VALUE_BYTES {
            front.values.insert(key, value);
        }
    }
    front
}

fn strip_inline_comment(value: &str) -> &str {
    let mut single = false;
    let mut double = false;
    let bytes = value.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        let byte = bytes[index];
        match byte {
            b'\'' if !double => single = !single,
            b'"' if !single => double = !double,
            b'#' if !single
                && !double
                && (index == 0 || bytes[index - 1].is_ascii_whitespace()) =>
            {
                return value[..index].trim_end();
            }
            _ => {}
        }
        index += 1;
    }
    value
}

fn parse_scalar(value: &str) -> String {
    let value = value.trim();
    let value = if value.len() >= 2
        && ((value.starts_with('"') && value.ends_with('"'))
            || (value.starts_with('\'') && value.ends_with('\'')))
    {
        &value[1..value.len() - 1]
    } else {
        value
    };
    let mut output = String::with_capacity(value.len());
    let mut chars = value.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.next() {
                Some('n') => output.push('\n'),
                Some('t') => output.push('\t'),
                Some('r') => output.push('\r'),
                Some('"') => output.push('"'),
                Some('\\') => output.push('\\'),
                Some(other) => {
                    output.push('\\');
                    output.push(other);
                }
                None => output.push('\\'),
            }
        } else {
            output.push(c);
        }
    }
    output
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_bounded_yaml_subset_and_keeps_body() {
        let source = "---\ntitle: \"Demo # not a comment\"\ncreated: 2026-11-25\ntags:\n  - markdown\n  - native\nsummary: >\n  one line\n  and another\n---\n# Body\n";
        let (front, body) = split(source);
        assert_eq!(front.title(), Some("Demo # not a comment"));
        assert_eq!(front.date(), Some("2026-11-25"));
        assert_eq!(front.tags(), ["markdown", "native"]);
        assert_eq!(front.summary(), Some("one line and another"));
        assert!(body.starts_with("# Body"));
    }

    #[test]
    fn leaves_plain_horizontal_rule_as_markdown() {
        let source = "---\n\n# Body\n";
        let (front, body) = split(source);
        assert!(front.is_empty());
        assert_eq!(body, source);
    }

    #[test]
    fn render_html_is_enabled_unless_explicitly_false() {
        assert!(FrontMatter::default().render_html());

        let (front, _) = split("---\nrender_html: true\n---\nbody");
        assert!(front.render_html());

        let (front, _) = split("---\nrender_html: FALSE\n---\nbody");
        assert!(!front.render_html());

        let (front, _) = split("---\nrender_html: maybe\n---\nbody");
        assert!(front.render_html());
    }
}
