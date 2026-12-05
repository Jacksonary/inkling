//! Shared colors and small text helpers for native diagrams.
//!
//! The light and dark values follow the Reader's warm paper palette. Mermaid,
//! PlantUML, and Markmap all use these exact values so a page does not switch
//! between unrelated diagram palettes when the appearance changes.

use std::fmt::Write as _;

use super::AssetTheme;

#[derive(Clone, Copy, Debug)]
pub(super) struct DiagramColors {
    pub panel: &'static str,
    pub node: &'static str,
    pub node_alt: &'static str,
    pub border: &'static str,
    pub text: &'static str,
    pub line: &'static str,
    pub accent: &'static str,
    pub accent_text: &'static str,
}

pub(super) fn colors(theme: AssetTheme) -> DiagramColors {
    match theme {
        AssetTheme::Light => DiagramColors {
            panel: "#f3f0ea",
            node: "#fbfaf6",
            node_alt: "#eeeae1",
            border: "#cfc8bb",
            text: "#292724",
            line: "#328a73",
            accent: "#25735f",
            accent_text: "#fffaf5",
        },
        AssetTheme::Dark => DiagramColors {
            panel: "#292725",
            node: "#343230",
            node_alt: "#3c3935",
            border: "#5a544d",
            text: "#e8e2d8",
            line: "#50c3a4",
            accent: "#50c3a4",
            accent_text: "#201e1c",
        },
    }
}

/// Approximate rendered width without doing font discovery in a background
/// raster job. CJK glyphs are counted as one em and ASCII as roughly 0.56 em.
/// This is deterministic on all platforms; the final text still uses system
/// fonts through resvg.
pub(super) fn text_width(text: &str, font_size: f32) -> f32 {
    text.chars()
        .map(|ch| {
            if ch.is_whitespace() {
                font_size * 0.32
            } else if ch.is_ascii() {
                font_size * 0.57
            } else {
                font_size
            }
        })
        .sum::<f32>()
        .max(font_size * 0.5)
}

pub(super) fn escape_xml(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            ch if ch.is_control() && !matches!(ch, '\t') => out.push(' '),
            ch => out.push(ch),
        }
    }
    out
}

pub(super) fn push_text(
    out: &mut String,
    x: f32,
    y: f32,
    size: f32,
    fill: &str,
    weight: Option<&str>,
    anchor: Option<&str>,
    text: &str,
) {
    let _ = write!(
        out,
        "<text x=\"{x:.1}\" y=\"{y:.1}\" font-family=\"-apple-system,BlinkMacSystemFont,Segoe UI,Noto Sans CJK SC,Noto Sans,sans-serif\" font-size=\"{size:.1}\" fill=\"{fill}\""
    );
    if let Some(weight) = weight {
        let _ = write!(out, " font-weight=\"{weight}\"");
    }
    if let Some(anchor) = anchor {
        let _ = write!(out, " text-anchor=\"{anchor}\"");
    }
    let _ = write!(out, ">{}</text>", escape_xml(text));
}

pub(super) fn wrap_text(text: &str, max_chars: usize, max_lines: usize) -> Vec<String> {
    let mut lines = Vec::new();
    let mut current = String::new();
    let mut count = 0usize;
    for word in text.split_whitespace() {
        let added = word.chars().count() + usize::from(!current.is_empty());
        if count + added > max_chars && !current.is_empty() {
            lines.push(std::mem::take(&mut current));
            count = 0;
            if lines.len() == max_lines {
                break;
            }
        }
        if !current.is_empty() {
            current.push(' ');
            count += 1;
        }
        current.push_str(word);
        count += word.chars().count();
    }
    if lines.len() < max_lines && !current.is_empty() {
        lines.push(current);
    }
    if lines.len() == max_lines
        && let Some(last) = lines.last_mut()
        && last.chars().count() >= max_chars
    {
        let mut clipped = last
            .chars()
            .take(max_chars.saturating_sub(1))
            .collect::<String>();
        clipped.push('…');
        *last = clipped;
    }
    if lines.is_empty() {
        lines.push(String::new());
    }
    lines
}
