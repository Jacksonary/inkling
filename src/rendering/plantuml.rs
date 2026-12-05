//! PlantUML rendering without a browser or a remote service.
//!
//! Bounded native previews for basic class and sequence diagrams. The input
//! is parsed as data and never invokes an external renderer.

use std::{collections::BTreeMap, fmt::Write as _, io};

use super::{
    AssetFormat, AssetTheme, RenderAsset,
    diagram_theme::{colors, push_text},
    graphics::asset_from_svg,
};

#[path = "plantuml_class.rs"]
mod class;

const MAX_SOURCE_BYTES: usize = 64 * 1024;
const MAX_SEQUENCE_STEPS: usize = 80;

pub(super) fn asset(
    source: &str,
    format: AssetFormat,
    theme: AssetTheme,
) -> io::Result<RenderAsset> {
    if source.len() > MAX_SOURCE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            tr!(
                "PlantUML 源码超过 64 KiB，无法预览",
                "PlantUML source exceeds 64 KiB and cannot be previewed"
            ),
        ));
    }
    if source.trim().is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "empty PlantUML source",
        ));
    }
    reject_preprocessor(source)?;
    let svg = class::svg(source, theme)
        .or_else(|_| fallback_sequence_svg(source, theme))
        .map_err(|_| {
            io::Error::new(
                io::ErrorKind::Unsupported,
                tr!("暂不支持预览，目前仅支持基础类图和时序图", "Preview is not supported yet; only basic class and sequence diagrams are supported"),
            )
        })?;
    asset_from_svg(svg, format)
}

fn reject_preprocessor(source: &str) -> io::Result<()> {
    for line in source.lines() {
        let trimmed = line.trim_start();
        if trimmed.starts_with('!') {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                tr!(
                    "阅读视图不支持 PlantUML 预处理指令",
                    "Reading view does not support PlantUML preprocessor directives"
                ),
            ));
        }
    }
    Ok(())
}

#[derive(Clone, Debug)]
struct SequenceStep {
    from: String,
    to: String,
    label: String,
    dashed: bool,
}

fn fallback_sequence_svg(source: &str, theme: AssetTheme) -> io::Result<String> {
    let palette = colors(theme);
    let mut participants = Vec::<String>::new();
    let mut steps = Vec::<SequenceStep>::new();
    for raw in source.lines() {
        let line = raw.trim();
        if line.is_empty()
            || line.starts_with('\'')
            || line.starts_with("@start")
            || line.starts_with("@end")
            || line.starts_with("skinparam")
            || line.starts_with("title ")
            || line.starts_with("scale ")
            || line.starts_with("autonumber")
            || line.starts_with("hide ")
        {
            continue;
        }
        if let Some(name) = participant_name(line) {
            if !participants.contains(&name) && participants.len() < 20 {
                participants.push(name);
            }
            continue;
        }
        let Some(step) = sequence_step(line) else {
            continue;
        };
        for name in [&step.from, &step.to] {
            if !participants.contains(name) && participants.len() < 20 {
                participants.push(name.clone());
            }
        }
        if steps.len() < MAX_SEQUENCE_STEPS {
            steps.push(step);
        }
    }
    if steps.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "no sequence messages",
        ));
    }
    let column_width = 170.0f32;
    let left = 36.0f32;
    let top = 26.0f32;
    let box_width = 120.0f32;
    let box_height = 34.0f32;
    let step_height = 44.0f32;
    let width = left * 2.0 + column_width * participants.len() as f32;
    let height = top + box_height + 34.0 + steps.len() as f32 * step_height + 30.0;
    let centers = participants
        .iter()
        .enumerate()
        .map(|(index, name)| (name.clone(), left + column_width * (index as f32 + 0.5)))
        .collect::<BTreeMap<_, _>>();

    let mut svg = String::new();
    let _ = write!(
        svg,
        "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"{width:.0}\" height=\"{height:.0}\" viewBox=\"0 0 {width:.0} {height:.0}\">"
    );
    for name in &participants {
        let center = centers[name];
        let _ = write!(
            svg,
            "<line x1=\"{center:.1}\" y1=\"{:.1}\" x2=\"{center:.1}\" y2=\"{:.1}\" stroke=\"{}\" stroke-width=\"1\" stroke-dasharray=\"4 5\"/>",
            top + box_height,
            height - 18.0,
            palette.border
        );
        let _ = write!(
            svg,
            "<rect x=\"{:.1}\" y=\"{top:.1}\" width=\"{box_width:.1}\" height=\"{box_height:.1}\" rx=\"6\" fill=\"{}\" stroke=\"{}\" stroke-width=\"1.2\"/>",
            center - box_width / 2.0,
            palette.node,
            palette.border
        );
        push_text(
            &mut svg,
            center,
            top + 22.0,
            14.0,
            palette.text,
            Some("600"),
            Some("middle"),
            name,
        );
    }
    for (index, step) in steps.iter().enumerate() {
        let y = top + box_height + 34.0 + index as f32 * step_height;
        let Some(&from) = centers.get(&step.from) else {
            continue;
        };
        let Some(&to) = centers.get(&step.to) else {
            continue;
        };
        let dash = if step.dashed {
            " stroke-dasharray=\"5 4\""
        } else {
            ""
        };
        let direction = if to >= from { 1.0 } else { -1.0 };
        let end_x = to - direction * 4.0;
        let _ = write!(
            svg,
            "<line x1=\"{from:.1}\" y1=\"{y:.1}\" x2=\"{end_x:.1}\" y2=\"{y:.1}\" stroke=\"{}\" stroke-width=\"1.4\"{dash} marker-end=\"url(#seq-arrow)\"/>",
            palette.line
        );
        if !step.label.is_empty() {
            push_text(
                &mut svg,
                (from + to) / 2.0,
                y - 7.0,
                12.0,
                palette.text,
                None,
                Some("middle"),
                &step.label,
            );
        }
    }
    svg.push_str("<defs><marker id=\"seq-arrow\" viewBox=\"0 0 8 8\" refX=\"7\" refY=\"4\" markerWidth=\"7\" markerHeight=\"7\" orient=\"auto\"><path d=\"M0,0 L8,4 L0,8 z\" fill=\"");
    svg.push_str(palette.line);
    svg.push_str("\"/></marker></defs></svg>");
    Ok(svg)
}

fn participant_name(line: &str) -> Option<String> {
    for kind in [
        "participant",
        "actor",
        "boundary",
        "control",
        "entity",
        "database",
        "collections",
        "queue",
    ] {
        if let Some(rest) = line.strip_prefix(kind)
            && rest.starts_with(char::is_whitespace)
        {
            return Some(strip_quotes(rest.trim()).chars().take(80).collect());
        }
    }
    None
}

fn strip_quotes(value: &str) -> String {
    value.trim().trim_matches('"').to_string()
}

fn sequence_step(line: &str) -> Option<SequenceStep> {
    for operator in ["-->>", "->>", "--)", "->)", "-->", "->", "<--", "<-"] {
        if let Some(index) = line.find(operator) {
            let left = line[..index].trim();
            let after = line[index + operator.len()..].trim();
            let (right, label) = after.split_once(':').unwrap_or((after, ""));
            let left = strip_quotes(left);
            let right = strip_quotes(right);
            if left.is_empty() || right.is_empty() {
                continue;
            }
            let (from, to) = if operator.starts_with('<') {
                (right, left)
            } else {
                (left, right)
            };
            return Some(SequenceStep {
                from,
                to,
                label: label.trim().chars().take(100).collect(),
                dashed: operator.starts_with("--"),
            });
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn offline_sequence_fallback_understands_the_official_template() {
        let source = "@startuml\nparticipant A\nparticipant B\nA -> B: Message\n@enduml";
        let svg = fallback_sequence_svg(source, AssetTheme::Light).unwrap();
        assert!(svg.contains("participant A") == false);
        assert!(svg.contains("Message"));
        assert!(asset(source, AssetFormat::Png, AssetTheme::Light).is_ok());
    }

    #[test]
    fn preprocessor_and_traversal_are_disabled() {
        assert!(asset("!include /etc/passwd", AssetFormat::Png, AssetTheme::Light).is_err());
        assert!(
            asset(
                "!includeurl https://example.com/x.puml",
                AssetFormat::Png,
                AssetTheme::Light
            )
            .is_err()
        );
    }

    #[test]
    fn offline_class_fallback_renders_real_png() {
        let source = "@startuml\nclass Note {\n +String title\n +save()\n}\nclass Draft\nNote <|-- Draft\n@enduml";
        let svg = class::svg(source, AssetTheme::Dark).unwrap();
        assert!(svg.contains("Note") && svg.contains("Draft"));
        let asset = asset(source, AssetFormat::Png, AssetTheme::Dark).unwrap();
        assert_eq!(asset.mime, "image/png");
        assert!(asset.bytes.starts_with(b"\x89PNG"));
    }
}
