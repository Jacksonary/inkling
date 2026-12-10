//! Offline Markmap-style tree rendering.
//!
//! Markmap fences contain a small Markdown outline. This renderer builds a real
//! parent/child tree from headings and indented lists, then lays it out as a
//! left-to-right mind map. It never evaluates JavaScript or fetches a resource.

use std::{collections::HashMap, fmt::Write as _, io};

use super::{
    AssetFormat, AssetTheme, RenderAsset,
    diagram_theme::{colors, push_text, text_width, wrap_text},
    graphics::asset_from_svg,
};

const MAX_SOURCE_BYTES: usize = 64 * 1024;
const MAX_NODES: usize = 256;
const MAX_LABEL_CHARS: usize = 120;

#[derive(Clone, Debug)]
struct Node {
    label: String,
    parent: Option<usize>,
    children: Vec<usize>,
    depth: usize,
}

#[derive(Debug)]
struct Map {
    nodes: Vec<Node>,
    root: usize,
}

pub(super) fn asset(
    source: &str,
    format: AssetFormat,
    theme: AssetTheme,
) -> io::Result<RenderAsset> {
    if source.len() > MAX_SOURCE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Markmap source exceeds the 64 KiB render budget",
        ));
    }
    let map = parse(source)?;
    let svg = render_svg(&map, theme)?;
    asset_from_svg(svg, format)
}

fn parse(source: &str) -> io::Result<Map> {
    let mut nodes = vec![Node {
        label: tr!("思维导图", "Mind map").to_string(),
        parent: None,
        children: Vec::new(),
        depth: 0,
    }];
    // (heading level, node index), deepest first.
    let mut headings: Vec<(u8, usize)> = Vec::new();
    // (indent columns, node index), deepest first.
    let mut lists: Vec<(usize, usize)> = Vec::new();
    let mut root = 0usize;
    let mut root_is_first_heading = false;
    let mut first_heading_seen = false;

    for raw in source.lines() {
        let line = raw.trim_end();
        let trimmed = line.trim_start();
        if trimmed.is_empty() || trimmed.starts_with("```") {
            continue;
        }
        if let Some((level, text)) = parse_heading(trimmed) {
            while headings.last().is_some_and(|(open, _)| *open >= level) {
                headings.pop();
            }
            let parent = headings
                .last()
                .map(|(_, node)| *node)
                .unwrap_or(if root_is_first_heading { root } else { 0 });
            let node = push_node(&mut nodes, text.as_str(), parent, level as usize)?;
            if !first_heading_seen && level == 1 {
                first_heading_seen = true;
                if nodes[node].parent == Some(0) && nodes[0].children.len() == 1 {
                    root_is_first_heading = true;
                    root = node;
                }
            }
            headings.push((level, node));
            lists.clear();
            continue;
        }
        if let Some((indent, text)) = parse_list_item(line) {
            while lists.last().is_some_and(|(open, _)| *open >= indent) {
                lists.pop();
            }
            let parent = lists
                .last()
                .map(|(_, node)| *node)
                .or_else(|| headings.last().map(|(_, node)| *node))
                .unwrap_or(if root_is_first_heading { root } else { 0 });
            let node = push_node(&mut nodes, text.as_str(), parent, indent / 2 + 1)?;
            lists.push((indent, node));
            continue;
        }
        let parent = lists
            .last()
            .map(|(_, node)| *node)
            .or_else(|| headings.last().map(|(_, node)| *node))
            .unwrap_or(if root_is_first_heading { root } else { 0 });
        let depth = parent_depth(&nodes, parent) + 1;
        let node = push_node(&mut nodes, trimmed, parent, depth)?;
        lists.push((leading_indent(line), node));
    }

    if nodes.len() == 1 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            tr!(
                "Markmap 内容为空：未找到标题或列表项",
                "Markmap content is empty: no headings or list items found"
            ),
        ));
    }

    if root_is_first_heading {
        // Remove the synthetic wrapper and shift indices so the first level-one
        // heading is the only root. Later top-level headings are attached to it
        // above.
        for child in nodes[0].children.clone() {
            if child != root {
                nodes[child].parent = Some(root);
            }
        }
        nodes[root].parent = None;
        nodes.remove(0);
        // After removing the synthetic node, every nonzero index shifts down.
        for node in &mut nodes {
            node.parent = node.parent.and_then(|parent| parent.checked_sub(1));
            node.children = node
                .children
                .iter()
                .filter_map(|child| child.checked_sub(1))
                .collect();
        }
        root -= 1;
    }
    rebuild_children(&mut nodes, root);
    Ok(Map { nodes, root })
}

fn parse_heading(line: &str) -> Option<(u8, String)> {
    let level = line.chars().take_while(|ch| *ch == '#').count();
    if !(1..=6).contains(&level) {
        return None;
    }
    let rest = line[level..].strip_prefix(' ').unwrap_or(&line[level..]);
    let text = strip_markdown_inline(rest.trim());
    (!text.is_empty()).then_some((level as u8, text))
}

fn parse_list_item(line: &str) -> Option<(usize, String)> {
    let indent = leading_indent(line);
    let trimmed = line.trim_start();
    let rest = if let Some(rest) = trimmed
        .strip_prefix("- ")
        .or_else(|| trimmed.strip_prefix("* "))
        .or_else(|| trimmed.strip_prefix("+ "))
    {
        rest
    } else {
        let digits = trimmed.chars().take_while(char::is_ascii_digit).count();
        if digits == 0 || !trimmed[digits..].starts_with(". ") {
            return None;
        }
        &trimmed[digits + 2..]
    };
    let rest = rest.trim_start_matches("[ ] ").trim_start_matches("[x] ");
    let text = strip_markdown_inline(rest.trim());
    (!text.is_empty()).then_some((indent, text))
}

fn strip_markdown_inline(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '*' | '_' | '`' => {}
            '[' => {
                let mut label = String::new();
                for next in chars.by_ref() {
                    if next == ']' {
                        break;
                    }
                    label.push(next);
                }
                if chars.peek() == Some(&'(') {
                    for next in chars.by_ref() {
                        if next == ')' {
                            break;
                        }
                    }
                }
                out.push_str(&label);
            }
            '#' if out.is_empty() => {}
            ch => out.push(ch),
        }
    }
    out.trim().chars().take(MAX_LABEL_CHARS).collect()
}

fn leading_indent(line: &str) -> usize {
    line.chars()
        .take_while(|ch| ch.is_whitespace())
        .map(|ch| if ch == '\t' { 4 } else { 1 })
        .sum()
}

fn parent_depth(nodes: &[Node], parent: usize) -> usize {
    nodes.get(parent).map_or(0, |node| node.depth)
}

fn push_node(nodes: &mut Vec<Node>, label: &str, parent: usize, depth: usize) -> io::Result<usize> {
    if nodes.len() >= MAX_NODES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            trf!(
                "Markmap 超过 {max} 个节点的渲染上限",
                "Markmap exceeds the {max}-node render limit",
                max = MAX_NODES
            ),
        ));
    }
    let index = nodes.len();
    let label = label
        .trim()
        .chars()
        .take(MAX_LABEL_CHARS)
        .collect::<String>();
    nodes.push(Node {
        label,
        parent: Some(parent),
        children: Vec::new(),
        depth,
    });
    nodes[parent].children.push(index);
    Ok(index)
}

fn rebuild_children(nodes: &mut [Node], root: usize) {
    let mut children = vec![Vec::new(); nodes.len()];
    for (index, node) in nodes.iter().enumerate() {
        if let Some(parent) = node.parent
            && index != root
            && parent < nodes.len()
        {
            children[parent].push(index);
        }
    }
    for (node, children) in nodes.iter_mut().zip(children) {
        node.children = children;
    }
    // `depth` is also the visual column. Parent links decide the real depth;
    // this prevents odd source indentation from creating empty columns.
    let mut depths = vec![0usize; nodes.len()];
    let mut stack = vec![(root, 0usize)];
    while let Some((node, depth)) = stack.pop() {
        depths[node] = depth;
        for child in nodes[node].children.iter().rev() {
            stack.push((*child, depth + 1));
        }
    }
    for (node, depth) in nodes.iter_mut().zip(depths) {
        node.depth = depth;
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct Layout {
    x: f32,
    y: f32,
    width: f32,
    height: f32,
}

fn render_svg(map: &Map, theme: AssetTheme) -> io::Result<String> {
    let palette = colors(theme);
    let font = 14.0f32;
    let node_height = 30.0f32;
    let column_gap = 76.0f32;
    let row_gap = 18.0f32;
    let margin = 22.0f32;

    let mut widths = HashMap::<usize, f32>::new();
    let mut max_depth = 0usize;
    for (index, node) in map.nodes.iter().enumerate() {
        let label = wrap_text(&node.label, 34, 2).join(" ");
        widths.insert(index, (text_width(&label, font) + 24.0).clamp(72.0, 300.0));
        max_depth = max_depth.max(node.depth);
    }
    let mut column_width = vec![72.0f32; max_depth + 1];
    for (index, node) in map.nodes.iter().enumerate() {
        let width = widths[&index];
        if let Some(slot) = column_width.get_mut(node.depth) {
            *slot = slot.max(width);
        }
    }
    let mut column_x = vec![margin; max_depth + 1];
    for depth in 1..=max_depth {
        column_x[depth] = column_x[depth - 1] + column_width[depth - 1] + column_gap;
    }

    let mut positions = vec![Layout::default(); map.nodes.len()];
    let mut next_leaf = margin + node_height / 2.0;
    let mut visiting = vec![false; map.nodes.len()];
    place(
        map,
        map.root,
        &column_x,
        &widths,
        &mut positions,
        &mut next_leaf,
        node_height,
        row_gap,
        &mut visiting,
    );

    let max_right = positions
        .iter()
        .map(|layout| layout.x + layout.width)
        .fold(margin, f32::max);
    let height = (next_leaf + margin - row_gap).max(node_height + margin * 2.0);
    let width = max_right + margin;
    let mut svg = String::with_capacity(4096);
    let _ = write!(
        svg,
        "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"{width:.0}\" height=\"{height:.0}\" viewBox=\"0 0 {width:.0} {height:.0}\" role=\"img\">"
    );
    svg.push_str("<rect width=\"100%\" height=\"100%\" fill=\"transparent\"/>");

    for (index, node) in map.nodes.iter().enumerate() {
        for child in &node.children {
            let parent = positions[index];
            let child = positions[*child];
            let x1 = parent.x + parent.width;
            let y1 = parent.y + parent.height / 2.0;
            let x2 = child.x;
            let y2 = child.y + child.height / 2.0;
            let bend = (x1 + x2) / 2.0;
            let _ = write!(
                svg,
                "<path d=\"M{x1:.1},{y1:.1} C{bend:.1},{y1:.1} {bend:.1},{y2:.1} {x2:.1},{y2:.1}\" fill=\"none\" stroke=\"{}\" stroke-width=\"1.4\" stroke-linecap=\"round\"/>",
                palette.line
            );
        }
    }

    for (index, node) in map.nodes.iter().enumerate() {
        let layout = positions[index];
        let is_root = index == map.root;
        let fill = if is_root {
            palette.accent
        } else {
            palette.node
        };
        let stroke = if is_root {
            palette.accent
        } else {
            palette.border
        };
        let text = if is_root {
            palette.accent_text
        } else {
            palette.text
        };
        let _ = write!(
            svg,
            "<rect x=\"{:.1}\" y=\"{:.1}\" width=\"{:.1}\" height=\"{:.1}\" rx=\"9\" fill=\"{fill}\" stroke=\"{stroke}\" stroke-width=\"1\"/>",
            layout.x, layout.y, layout.width, layout.height
        );
        let label = wrap_text(&node.label, 34, 2);
        let line_height = font * 1.2;
        let first_y = layout.y + layout.height / 2.0
            - (label.len().saturating_sub(1) as f32 * line_height) / 2.0
            + font * 0.34;
        for (line_index, line) in label.iter().enumerate() {
            push_text(
                &mut svg,
                (
                    layout.x + layout.width / 2.0,
                    first_y + line_index as f32 * line_height,
                ),
                font,
                text,
                if is_root { Some("600") } else { None },
                Some("middle"),
                line,
            );
        }
    }
    svg.push_str("</svg>");
    Ok(svg)
}

#[allow(clippy::too_many_arguments)]
fn place(
    map: &Map,
    index: usize,
    column_x: &[f32],
    widths: &HashMap<usize, f32>,
    positions: &mut [Layout],
    next_leaf: &mut f32,
    node_height: f32,
    row_gap: f32,
    visiting: &mut [bool],
) -> f32 {
    if visiting[index] {
        // Malformed indentation must not recurse forever. Treat the node as a
        // leaf in its current column.
        let y = *next_leaf;
        *next_leaf += node_height + row_gap;
        positions[index] = Layout {
            x: column_x[map.nodes[index].depth],
            y: y - node_height / 2.0,
            width: widths[&index],
            height: node_height,
        };
        return y;
    }
    visiting[index] = true;
    let children = map.nodes[index].children.clone();
    let y = if children.is_empty() {
        let y = *next_leaf;
        *next_leaf += node_height + row_gap;
        y
    } else {
        let mut sum = 0.0;
        let mut count = 0usize;
        for child in children {
            sum += place(
                map,
                child,
                column_x,
                widths,
                positions,
                next_leaf,
                node_height,
                row_gap,
                visiting,
            );
            count += 1;
        }
        if count == 0 {
            *next_leaf
        } else {
            sum / count as f32
        }
    };
    visiting[index] = false;
    positions[index] = Layout {
        x: column_x[map.nodes[index].depth],
        y: y - node_height / 2.0,
        width: widths[&index],
        height: node_height,
    };
    y
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn headings_and_indented_lists_form_a_real_tree() {
        let map =
            parse("# Topic\n## Branch 1\n- Item 1\n  - Nested\n## Branch 2\n- Item 3\n").unwrap();
        assert_eq!(map.nodes[map.root].label, "Topic");
        assert!(
            map.nodes.iter().all(|node| node.label != "Mindmap"),
            "the synthetic wrapper must not become a visible node"
        );
        let root = &map.nodes[map.root];
        assert_eq!(root.children.len(), 2, "two top-level branches");
        let branch = &map.nodes[root.children[0]];
        assert_eq!(branch.label, "Branch 1");
        let item = &map.nodes[branch.children[0]];
        assert_eq!(item.label, "Item 1");
        assert_eq!(item.children.len(), 1, "indented list stays a child");
        assert_eq!(map.nodes[item.children[0]].label, "Nested");
    }

    #[test]
    fn renders_png_for_plain_headings_and_nested_lists() {
        let asset = asset(
            "# Plan\n## Render\n- Native\n  - Offline\n## Review\n- Visual",
            AssetFormat::Png,
            AssetTheme::Dark,
        )
        .unwrap();
        assert_eq!(asset.mime, "image/png");
        assert!(asset.width > 100 && asset.height > 40);
        assert!(asset.bytes.starts_with(b"\x89PNG"));
    }

    #[test]
    fn rejects_empty_and_oversized_trees() {
        assert!(asset("", AssetFormat::Png, AssetTheme::Light).is_err());
        let huge = (0..MAX_NODES + 2)
            .map(|index| format!("- item {index}"))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(asset(&huge, AssetFormat::Png, AssetTheme::Light).is_err());
    }
}
