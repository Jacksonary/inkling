//! Native PlantUML class-diagram parsing, layout, and SVG rendering.
//!
//! PlantUML's server output is the compatibility target. The layout keeps
//! class declarations in source order, ranks directed relations by distance
//! from a sink, and routes long or cyclic edges through exterior lanes.

use std::{collections::BTreeMap, fmt::Write as _, io};

use super::super::{
    AssetTheme,
    diagram_theme::{colors, escape_xml, push_text, text_width},
};

const MAX_CLASSES: usize = 40;
const MAX_MEMBERS: usize = 32;
const MAX_LABEL_CHARS: usize = 80;

const TITLE_SIZE: f32 = 14.0;
const BODY_SIZE: f32 = 14.0;
const HEADER_HEIGHT: f32 = 32.0;
const MEMBER_ROW_HEIGHT: f32 = 16.297;
const COMPARTMENT_PADDING: f32 = 8.0;
const BADGE_RADIUS: f32 = 11.0;
const MIN_CLASS_WIDTH: f32 = 96.0;
const MAX_CLASS_WIDTH: f32 = 360.0;
const HORIZONTAL_GAP: f32 = 28.0;
const RANK_GAP: f32 = 78.0;
const MARGIN: f32 = 24.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ClassKind {
    Class,
    AbstractClass,
    Interface,
    Annotation,
    Enum,
    Entity,
    Protocol,
    Struct,
}

impl ClassKind {
    fn badge(self) -> &'static str {
        match self {
            Self::Class | Self::Entity | Self::Protocol | Self::Struct => "C",
            Self::AbstractClass => "A",
            Self::Interface => "I",
            Self::Annotation => "@",
            Self::Enum => "E",
        }
    }
}

#[derive(Clone, Debug)]
struct ClassBox {
    title: String,
    kind: ClassKind,
    members: Vec<Member>,
}

#[derive(Clone, Debug)]
struct Member {
    text: String,
    visibility: Visibility,
    method: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Visibility {
    Private,
    Public,
    Protected,
    Package,
    None,
}

impl Visibility {
    fn label(self) -> &'static str {
        match self {
            Self::Private => "private",
            Self::Public => "public",
            Self::Protected => "protected",
            Self::Package => "package",
            Self::None => "default",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RelationKind {
    Inherit,
    Compose,
    Aggregate,
    Dependency,
    Association,
}

#[derive(Clone, Debug)]
struct Relation {
    from: String,
    to: String,
    label: String,
    kind: RelationKind,
}

#[derive(Clone, Debug)]
struct ClassDiagram {
    classes: Vec<ClassBox>,
    relations: Vec<Relation>,
}

#[derive(Clone, Copy, Debug, Default)]
struct Rect {
    x: f32,
    y: f32,
    width: f32,
    height: f32,
}

#[derive(Clone, Debug)]
struct ClassLayout {
    positions: Vec<Rect>,
    ranks: Vec<usize>,
    width: f32,
    height: f32,
    outer_routes: Vec<Option<OuterRoute>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LaneSide {
    Left,
    Right,
}

#[derive(Clone, Copy, Debug)]
struct OuterRoute {
    side: LaneSide,
    lane: usize,
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct Point {
    x: f32,
    y: f32,
}

#[derive(Clone, Debug)]
enum RouteGeometry {
    Cubic {
        start: Point,
        control_1: Point,
        control_2: Point,
        end: Point,
    },
    Orthogonal(Vec<Point>),
}

impl RouteGeometry {
    fn path_data(&self) -> String {
        match self {
            Self::Cubic {
                start,
                control_1,
                control_2,
                end,
            } => format!(
                "M{:.1},{:.1} C{:.1},{:.1} {:.1},{:.1} {:.1},{:.1}",
                start.x, start.y, control_1.x, control_1.y, control_2.x, control_2.y, end.x, end.y
            ),
            Self::Orthogonal(points) => {
                let mut path = String::new();
                for (index, point) in points.iter().enumerate() {
                    let command = if index == 0 { 'M' } else { 'L' };
                    let _ = write!(path, "{command}{:.1},{:.1}", point.x, point.y);
                    if index + 1 != points.len() {
                        path.push(' ');
                    }
                }
                path
            }
        }
    }

    fn midpoint(&self) -> Point {
        match self {
            Self::Cubic {
                start,
                control_1,
                control_2,
                end,
            } => {
                let t = 0.5;
                let one = 1.0 - t;
                Point {
                    x: one * one * one * start.x
                        + 3.0 * one * one * t * control_1.x
                        + 3.0 * one * t * t * control_2.x
                        + t * t * t * end.x,
                    y: one * one * one * start.y
                        + 3.0 * one * one * t * control_1.y
                        + 3.0 * one * t * t * control_2.y
                        + t * t * t * end.y,
                }
            }
            Self::Orthogonal(points) => {
                if points.is_empty() {
                    return Point { x: 0.0, y: 0.0 };
                }
                let index = (points.len() - 1) / 2;
                let start = points[index];
                let end = points[(index + 1).min(points.len() - 1)];
                Point {
                    x: (start.x + end.x) / 2.0,
                    y: (start.y + end.y) / 2.0,
                }
            }
        }
    }

    #[cfg(test)]
    fn sampled_points(&self) -> Vec<Point> {
        match self {
            Self::Cubic {
                start,
                control_1,
                control_2,
                end,
            } => (0..=24)
                .map(|step| {
                    let t = step as f32 / 24.0;
                    let one = 1.0 - t;
                    Point {
                        x: one * one * one * start.x
                            + 3.0 * one * one * t * control_1.x
                            + 3.0 * one * t * t * control_2.x
                            + t * t * t * end.x,
                        y: one * one * one * start.y
                            + 3.0 * one * one * t * control_1.y
                            + 3.0 * one * t * t * control_2.y
                            + t * t * t * end.y,
                    }
                })
                .collect(),
            Self::Orthogonal(points) => points.clone(),
        }
    }
}

#[derive(Clone, Debug)]
struct EdgeRoute {
    relation: Relation,
    geometry: RouteGeometry,
}

#[derive(Clone, Debug)]
struct LabelPlacement {
    x: f32,
    y: f32,
    width: f32,
    rect: Rect,
    anchor: &'static str,
    text: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum PortSide {
    Top,
    Bottom,
}

pub(super) fn svg(source: &str, theme: AssetTheme) -> io::Result<String> {
    let diagram = parse(source)?;
    let layout = layout(&diagram)?;
    render(&diagram, &layout, theme)
}

fn parse(source: &str) -> io::Result<ClassDiagram> {
    let mut classes = Vec::<ClassBox>::new();
    let mut indexes = BTreeMap::<String, usize>::new();
    let mut relations = Vec::<Relation>::new();
    let mut current = None::<usize>;

    for raw in source.lines() {
        let line = raw.trim();
        if line.is_empty()
            || line.starts_with('\'')
            || line.starts_with("/'")
            || line.starts_with("@start")
            || line.starts_with("@end")
            || line.starts_with("skinparam")
            || line.starts_with("hide ")
            || line.starts_with("show ")
            || line.starts_with("title ")
            || line.starts_with("scale ")
            || line.starts_with("set ")
        {
            continue;
        }
        if line == "}" {
            current = None;
            continue;
        }
        if let Some(index) = current {
            let class = &mut classes[index];
            if class.members.len() < MAX_MEMBERS {
                if let Some(member) = parse_member(line) {
                    class.members.push(member);
                }
            }
            continue;
        }
        if let Some((kind, declaration)) = class_declaration(line) {
            let (display, body_start) = parse_declaration_name(declaration);
            let key = display
                .alias
                .clone()
                .unwrap_or_else(|| display.name.clone());
            let index = if let Some(&index) = indexes.get(&key) {
                index
            } else {
                if classes.len() >= MAX_CLASSES {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "class fallback exceeds the class budget",
                    ));
                }
                indexes.insert(key, classes.len());
                classes.push(ClassBox {
                    title: display.name.clone(),
                    kind,
                    members: Vec::new(),
                });
                classes.len() - 1
            };
            classes[index].title = display.name;
            classes[index].kind = kind;
            if let Some(body) = body_start {
                let body = body.trim();
                if let Some(body) = body.strip_prefix('{') {
                    let closed = body.trim_end().ends_with('}');
                    let body = body.trim_end().trim_end_matches('}').trim();
                    if !body.is_empty() {
                        for member in body.lines() {
                            if classes[index].members.len() >= MAX_MEMBERS {
                                break;
                            }
                            if let Some(member) = parse_member(member.trim()) {
                                classes[index].members.push(member);
                            }
                        }
                    }
                    if !closed {
                        current = Some(index);
                    }
                }
            }
            continue;
        }
        let relation = parse_relation(line).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::Unsupported,
                "unsupported class diagram statement",
            )
        })?;
        relations.push(relation);
    }

    if classes.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "no class declarations",
        ));
    }
    for relation in &relations {
        for title in [&relation.from, &relation.to] {
            if indexes.contains_key(title) {
                continue;
            }
            if classes.len() >= MAX_CLASSES {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "class fallback exceeds the class budget",
                ));
            }
            indexes.insert(title.clone(), classes.len());
            classes.push(ClassBox {
                title: title.clone(),
                kind: ClassKind::Class,
                members: Vec::new(),
            });
        }
    }
    Ok(ClassDiagram { classes, relations })
}

fn parse_member(raw: &str) -> Option<Member> {
    let mut text = raw.trim();
    if text.is_empty() || text.starts_with('\'') {
        return None;
    }
    let visibility = match text.chars().next() {
        Some('-') => Visibility::Private,
        Some('+') => Visibility::Public,
        Some('#') => Visibility::Protected,
        Some('~') => Visibility::Package,
        _ => Visibility::None,
    };
    if visibility != Visibility::None {
        text = text[1..].trim_start();
    }
    for modifier in ["{static}", "{abstract}", "{classifier}"] {
        if let Some(rest) = text.strip_prefix(modifier) {
            text = rest.trim_start();
        }
    }
    if text.is_empty() {
        return None;
    }
    Some(Member {
        text: text.chars().take(160).collect(),
        visibility,
        method: text.contains('(') || text.contains(')'),
    })
}

struct DeclarationName {
    name: String,
    alias: Option<String>,
}

fn class_declaration(line: &str) -> Option<(ClassKind, &str)> {
    for (prefix, kind) in [
        ("abstract class", ClassKind::AbstractClass),
        ("interface", ClassKind::Interface),
        ("annotation", ClassKind::Annotation),
        ("enum", ClassKind::Enum),
        ("entity", ClassKind::Entity),
        ("class", ClassKind::Class),
        ("protocol", ClassKind::Protocol),
        ("struct", ClassKind::Struct),
    ] {
        if let Some(rest) = line.strip_prefix(prefix)
            && rest.starts_with(char::is_whitespace)
        {
            return Some((kind, rest.trim_start()));
        }
    }
    None
}

fn parse_declaration_name(declaration: &str) -> (DeclarationName, Option<&str>) {
    let mut rest = declaration.trim();
    let (name, remainder) = if let Some(value) = rest.strip_prefix('"') {
        if let Some(end) = value.find('"') {
            (value[..end].to_string(), value[end + 1..].trim_start())
        } else {
            (value.trim_end_matches('{').trim().to_string(), "")
        }
    } else {
        let end = rest
            .find(|ch: char| ch.is_whitespace() || ch == '{' || ch == '<')
            .unwrap_or(rest.len());
        (rest[..end].to_string(), rest[end..].trim_start())
    };
    rest = remainder;
    let alias = if let Some(value) = rest.strip_prefix("as ") {
        let end = value
            .find(|ch: char| ch.is_whitespace() || ch == '{')
            .unwrap_or(value.len());
        rest = value[end..].trim_start();
        Some(value[..end].to_string())
    } else {
        None
    };
    (
        DeclarationName { name, alias },
        (!rest.is_empty()).then_some(rest),
    )
}

fn parse_relation(line: &str) -> Option<Relation> {
    if line.contains("class ") || line.starts_with("note ") || line.starts_with("note as ") {
        return None;
    }
    let operators = [
        ("<|--", RelationKind::Inherit, false),
        ("--|>", RelationKind::Inherit, true),
        ("<|..", RelationKind::Dependency, false),
        ("..|>", RelationKind::Dependency, true),
        ("*--", RelationKind::Compose, false),
        ("--*", RelationKind::Compose, true),
        ("o--", RelationKind::Aggregate, false),
        ("--o", RelationKind::Aggregate, true),
        ("..>", RelationKind::Dependency, false),
        ("<..", RelationKind::Dependency, true),
        ("-->", RelationKind::Association, false),
        ("<--", RelationKind::Association, true),
        ("--", RelationKind::Association, false),
        ("..", RelationKind::Dependency, false),
    ];
    for (operator, kind, reverse) in operators {
        let Some(index) = line.find(operator) else {
            continue;
        };
        let left = clean_endpoint(&line[..index]);
        let after = &line[index + operator.len()..];
        let mut right_with_label = after.trim();
        let mut label = String::new();
        if let Some((right, rest)) = right_with_label.split_once(':') {
            right_with_label = right;
            label = rest.trim().chars().take(MAX_LABEL_CHARS).collect();
        }
        let right = clean_endpoint(right_with_label);
        if left.is_empty() || right.is_empty() || left == right {
            return None;
        }
        let (from, to) = if reverse {
            (right, left)
        } else {
            (left, right)
        };
        let from = strip_quotes(&from);
        let to = strip_quotes(&to);
        return Some(Relation {
            from,
            to,
            label,
            kind,
        });
    }
    None
}

fn clean_endpoint(value: &str) -> String {
    value.trim().to_string()
}

fn strip_quotes(value: &str) -> String {
    value.trim().trim_matches('"').to_string()
}

fn layout(diagram: &ClassDiagram) -> io::Result<ClassLayout> {
    if diagram.classes.len() > MAX_CLASSES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "class fallback exceeds the class budget",
        ));
    }
    let indexes = class_indexes(diagram);
    let ranks = rank_classes(diagram, &indexes);
    let mut by_rank = BTreeMap::<usize, Vec<usize>>::new();
    for (index, rank) in ranks.iter().copied().enumerate() {
        by_rank.entry(rank).or_default().push(index);
    }
    let widths = diagram.classes.iter().map(class_width).collect::<Vec<_>>();
    let heights = diagram.classes.iter().map(class_height).collect::<Vec<_>>();

    let content_width = by_rank
        .values()
        .map(|row| {
            row.iter().map(|&index| widths[index]).sum::<f32>()
                + row.len().saturating_sub(1) as f32 * HORIZONTAL_GAP
        })
        .fold(MIN_CLASS_WIDTH, f32::max);

    let mut outer_routes = vec![None; diagram.relations.len()];
    let mut left_lanes = 0usize;
    let mut right_lanes = 0usize;
    for (index, relation) in diagram.relations.iter().enumerate() {
        let Some(&from) = indexes.get(&relation.from) else {
            continue;
        };
        let Some(&to) = indexes.get(&relation.to) else {
            continue;
        };
        let difference = ranks[from].abs_diff(ranks[to]);
        if difference > 1 || ranks[from] == ranks[to] {
            let side = if index % 2 == 0 {
                let lane = left_lanes;
                left_lanes += 1;
                OuterRoute {
                    side: LaneSide::Left,
                    lane,
                }
            } else {
                let lane = right_lanes;
                right_lanes += 1;
                OuterRoute {
                    side: LaneSide::Right,
                    lane,
                }
            };
            outer_routes[index] = Some(side);
        }
    }
    let left_reserve = if left_lanes == 0 {
        0.0
    } else {
        12.0 + left_lanes as f32 * 12.0
    };
    let right_reserve = if right_lanes == 0 {
        0.0
    } else {
        12.0 + right_lanes as f32 * 12.0
    };
    let diagram_width = MARGIN * 2.0 + left_reserve + content_width + right_reserve;

    let mut positions = vec![Rect::default(); diagram.classes.len()];
    let mut row_top = MARGIN;
    let rank_count = by_rank.len();
    for (row_number, (_, row)) in by_rank.iter().enumerate() {
        let row_width = row.iter().map(|&index| widths[index]).sum::<f32>()
            + row.len().saturating_sub(1) as f32 * HORIZONTAL_GAP;
        let row_height = row
            .iter()
            .map(|&index| heights[index])
            .fold(HEADER_HEIGHT, f32::max);
        let mut x = left_reserve + MARGIN + (content_width - row_width) / 2.0;
        for &index in row {
            positions[index] = Rect {
                x,
                y: row_top + (row_height - heights[index]) / 2.0,
                width: widths[index],
                height: heights[index],
            };
            x += widths[index] + HORIZONTAL_GAP;
        }
        row_top += row_height;
        if row_number + 1 < rank_count {
            row_top += RANK_GAP;
        }
    }

    // A lone source with one edge to the next rank sits over its target.
    // This avoids a diagonal bend when the next rank contains several cards.
    if let Some(first) = by_rank.first_key_value().map(|(_, row)| row)
        && let [root] = first.as_slice()
        && let [target] = diagram
            .relations
            .iter()
            .filter(|edge| indexes.get(&edge.from) == Some(root))
            .filter_map(|edge| indexes.get(&edge.to).copied())
            .collect::<Vec<_>>()
            .as_slice()
        && ranks[*target] == ranks[*root] + 1
    {
        let target = positions[*target];
        let rect = &mut positions[*root];
        rect.x = (target.x + (target.width - rect.width) / 2.).clamp(
            left_reserve + MARGIN,
            left_reserve + MARGIN + content_width - rect.width,
        );
    }

    Ok(ClassLayout {
        positions,
        ranks,
        width: diagram_width.max(MIN_CLASS_WIDTH + MARGIN * 2.0),
        height: row_top + MARGIN,
        outer_routes,
    })
}

fn class_indexes(diagram: &ClassDiagram) -> BTreeMap<String, usize> {
    diagram
        .classes
        .iter()
        .enumerate()
        .map(|(index, class)| (class.title.clone(), index))
        .collect()
}

fn rank_classes(diagram: &ClassDiagram, indexes: &BTreeMap<String, usize>) -> Vec<usize> {
    let count = diagram.classes.len();
    let mut reciprocal = vec![None; diagram.relations.len()];
    let mut pairs = BTreeMap::<(usize, usize), Vec<usize>>::new();
    for (index, relation) in diagram.relations.iter().enumerate() {
        let (Some(&from), Some(&to)) = (indexes.get(&relation.from), indexes.get(&relation.to))
        else {
            continue;
        };
        if from == to {
            continue;
        }
        let key = if from < to { (from, to) } else { (to, from) };
        pairs.entry(key).or_default().push(index);
    }
    for group in pairs.values().filter(|group| group.len() > 1) {
        let is_reciprocal = group.iter().any(|&first| {
            group.iter().any(|&second| {
                first != second
                    && diagram.relations[first].from == diagram.relations[second].to
                    && diagram.relations[first].to == diagram.relations[second].from
            })
        });
        if !is_reciprocal {
            continue;
        }
        for (ordinal, &index) in group.iter().enumerate() {
            reciprocal[index] = Some((ordinal, group.len()));
        }
    }

    let mut enabled = vec![false; diagram.relations.len()];
    let mut adjacency = vec![Vec::<usize>::new(); count];
    let mut reciprocal_groups_used = BTreeMap::<(usize, usize), bool>::new();
    for (index, relation) in diagram.relations.iter().enumerate() {
        let (Some(&from), Some(&to)) = (indexes.get(&relation.from), indexes.get(&relation.to))
        else {
            continue;
        };
        if from == to {
            continue;
        }
        if reciprocal[index].is_some() {
            let key = if from < to { (from, to) } else { (to, from) };
            if reciprocal_groups_used.insert(key, true).is_some() {
                continue;
            }
        }
        enabled[index] = true;
        adjacency[from].push(index);
    }

    let mut state = vec![0u8; count];
    for node in 0..count {
        if state[node] == 0 {
            break_cycles(node, &adjacency, diagram, indexes, &mut enabled, &mut state);
        }
    }

    let mut outgoing = vec![Vec::<usize>::new(); count];
    for (index, relation) in diagram.relations.iter().enumerate() {
        if !enabled[index] {
            continue;
        }
        let (Some(&from), Some(&to)) = (indexes.get(&relation.from), indexes.get(&relation.to))
        else {
            continue;
        };
        outgoing[from].push(to);
    }
    let mut memo = vec![None::<usize>; count];
    let mut depths = vec![0usize; count];
    for node in 0..count {
        depths[node] = depth_to_sink(node, &outgoing, &mut memo);
    }
    let max_depth = depths.iter().copied().max().unwrap_or(0);
    let mut incident = vec![false; count];
    for relation in &diagram.relations {
        if let (Some(&from), Some(&to)) = (indexes.get(&relation.from), indexes.get(&relation.to))
            && from != to
        {
            incident[from] = true;
            incident[to] = true;
        }
    }
    depths
        .into_iter()
        .enumerate()
        .map(|(index, depth)| {
            if incident[index] {
                max_depth.saturating_sub(depth)
            } else {
                0
            }
        })
        .collect()
}

fn break_cycles(
    node: usize,
    adjacency: &[Vec<usize>],
    diagram: &ClassDiagram,
    indexes: &BTreeMap<String, usize>,
    enabled: &mut [bool],
    state: &mut [u8],
) {
    state[node] = 1;
    for &relation_index in &adjacency[node] {
        if !enabled[relation_index] {
            continue;
        }
        let relation = &diagram.relations[relation_index];
        let Some(&to) = indexes.get(&relation.to) else {
            continue;
        };
        if state[to] == 1 {
            enabled[relation_index] = false;
        } else if state[to] == 0 {
            break_cycles(to, adjacency, diagram, indexes, enabled, state);
        }
    }
    state[node] = 2;
}

fn depth_to_sink(node: usize, outgoing: &[Vec<usize>], memo: &mut [Option<usize>]) -> usize {
    if let Some(depth) = memo[node] {
        return depth;
    }
    let depth = outgoing[node]
        .iter()
        .map(|&next| 1 + depth_to_sink(next, outgoing, memo))
        .max()
        .unwrap_or(0);
    memo[node] = Some(depth);
    depth
}

fn reciprocal_offsets(
    relation_index: usize,
    diagram: &ClassDiagram,
    indexes: &BTreeMap<String, usize>,
    layout: &ClassLayout,
) -> Option<(f32, f32)> {
    let relation = diagram.relations.get(relation_index)?;
    let from = *indexes.get(&relation.from)?;
    let to = *indexes.get(&relation.to)?;
    let mut group = Vec::new();
    for (index, candidate) in diagram.relations.iter().enumerate() {
        let (Some(&candidate_from), Some(&candidate_to)) =
            (indexes.get(&candidate.from), indexes.get(&candidate.to))
        else {
            continue;
        };
        if (candidate_from == from && candidate_to == to)
            || (candidate_from == to && candidate_to == from)
        {
            group.push(index);
        }
    }
    if group.len() < 2 {
        return None;
    }
    if layout.ranks[from] < layout.ranks[to] {
        let target_is_right = layout.positions[to].x >= layout.positions[from].x;
        Some(if target_is_right {
            (0.30, 0.18)
        } else {
            (0.70, 0.82)
        })
    } else if layout.ranks[from] > layout.ranks[to] {
        let target_is_left = layout.positions[to].x <= layout.positions[from].x;
        Some(if target_is_left {
            (0.52, 0.82)
        } else {
            (0.48, 0.18)
        })
    } else {
        let ordinal = group.iter().position(|&index| index == relation_index)?;
        let offset = (ordinal + 1) as f32 / (group.len() + 1) as f32;
        Some((offset, offset))
    }
}

fn class_width(class: &ClassBox) -> f32 {
    let title = 46.0 + text_width(&class.title, TITLE_SIZE) + 17.0;
    let members = class
        .members
        .iter()
        .map(|member| 20.0 + text_width(&member.text, BODY_SIZE) + 6.0)
        .fold(0.0, f32::max);
    title.max(members).max(MIN_CLASS_WIDTH).min(MAX_CLASS_WIDTH)
}

fn class_height(class: &ClassBox) -> f32 {
    if class.members.is_empty() {
        HEADER_HEIGHT + 16.0
    } else {
        HEADER_HEIGHT + COMPARTMENT_PADDING * 2.0 + class.members.len() as f32 * MEMBER_ROW_HEIGHT
    }
}

fn route_edges(diagram: &ClassDiagram, layout: &ClassLayout) -> Vec<EdgeRoute> {
    let indexes = class_indexes(diagram);
    let mut side_members = BTreeMap::<(usize, PortSide), Vec<usize>>::new();
    let mut sides = Vec::<(PortSide, PortSide)>::with_capacity(diagram.relations.len());
    for (index, relation) in diagram.relations.iter().enumerate() {
        let (Some(&from), Some(&to)) = (indexes.get(&relation.from), indexes.get(&relation.to))
        else {
            sides.push((PortSide::Bottom, PortSide::Top));
            continue;
        };
        let (from_side, to_side) = if layout.ranks[to] > layout.ranks[from] {
            (PortSide::Bottom, PortSide::Top)
        } else if layout.ranks[to] < layout.ranks[from] {
            (PortSide::Top, PortSide::Bottom)
        } else if layout.positions[from].x <= layout.positions[to].x {
            (PortSide::Bottom, PortSide::Bottom)
        } else {
            (PortSide::Top, PortSide::Top)
        };
        sides.push((from_side, to_side));
        side_members
            .entry((from, from_side))
            .or_default()
            .push(index);
        side_members.entry((to, to_side)).or_default().push(index);
    }

    let port_at =
        |class_index: usize, side: PortSide, relation_index: usize, is_source: bool| -> Point {
            let rect = layout.positions[class_index];
            let members = side_members
                .get(&(class_index, side))
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let offset = reciprocal_offsets(relation_index, diagram, &indexes, layout).map_or_else(
                || {
                    let position = members
                        .iter()
                        .position(|&index| index == relation_index)
                        .unwrap_or(0);
                    (position + 1) as f32 / (members.len().max(1) + 1) as f32
                },
                |(source, target)| if is_source { source } else { target },
            );
            Point {
                x: rect.x + rect.width * offset.clamp(0.18, 0.82),
                y: match side {
                    PortSide::Top => rect.y,
                    PortSide::Bottom => rect.y + rect.height,
                },
            }
        };

    let mut routes = Vec::with_capacity(diagram.relations.len());
    for (index, relation) in diagram.relations.iter().enumerate() {
        let (Some(&from), Some(&to)) = (indexes.get(&relation.from), indexes.get(&relation.to))
        else {
            continue;
        };
        let (from_side, to_side) = sides[index];
        let start = port_at(from, from_side, index, true);
        let end = port_at(to, to_side, index, false);
        let geometry = if let Some(route) = layout.outer_routes[index] {
            let from_rect = layout.positions[from];
            let to_rect = layout.positions[to];
            let start_y = match from_side {
                PortSide::Bottom => from_rect.y + from_rect.height + 12.0,
                PortSide::Top => from_rect.y - 12.0,
            };
            let end_y = match to_side {
                PortSide::Bottom => to_rect.y + to_rect.height + 12.0,
                PortSide::Top => to_rect.y - 12.0,
            };
            let lane_x = match route.side {
                LaneSide::Left => 8.0 + route.lane as f32 * 12.0,
                LaneSide::Right => layout.width - 8.0 - route.lane as f32 * 12.0,
            };
            RouteGeometry::Orthogonal(vec![
                start,
                Point {
                    x: start.x,
                    y: start_y,
                },
                Point {
                    x: lane_x,
                    y: start_y,
                },
                Point {
                    x: lane_x,
                    y: end_y,
                },
                Point { x: end.x, y: end_y },
                end,
            ])
        } else {
            let reciprocal_offset =
                reciprocal_offsets(index, diagram, &indexes, layout).map(|(source, _)| source);
            let bend =
                reciprocal_offset.map_or(0.0, |offset| if offset < 0.5 { -14.0 } else { 14.0 });
            let delta = end.y - start.y;
            RouteGeometry::Cubic {
                start,
                control_1: Point {
                    x: start.x + bend,
                    y: start.y + delta * 0.44,
                },
                control_2: Point {
                    x: end.x + bend,
                    y: start.y + delta * 0.56,
                },
                end,
            }
        };
        routes.push(EdgeRoute {
            relation: relation.clone(),
            geometry,
        });
    }
    routes
}

fn render(diagram: &ClassDiagram, layout: &ClassLayout, theme: AssetTheme) -> io::Result<String> {
    let palette = colors(theme);
    let routes = route_edges(diagram, layout);
    let mut svg = String::new();
    let _ = write!(
        svg,
        "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"{:.0}\" height=\"{:.0}\" viewBox=\"0 0 {:.0} {:.0}\" role=\"img\" aria-label=\"PlantUML class diagram\">",
        layout.width.ceil(),
        layout.height.ceil(),
        layout.width.ceil(),
        layout.height.ceil()
    );
    let _ = write!(
        svg,
        "<defs><marker id=\"class-arrow\" viewBox=\"0 0 8 8\" refX=\"7.2\" refY=\"4\" markerWidth=\"8\" markerHeight=\"8\" orient=\"auto\"><path d=\"M0,0 L8,4 L0,8 z\" fill=\"{}\"/></marker>",
        palette.line
    );
    let _ = write!(
        svg,
        "<marker id=\"class-triangle\" viewBox=\"0 0 10 10\" refX=\"9\" refY=\"5\" markerWidth=\"10\" markerHeight=\"10\" orient=\"auto\"><path d=\"M1,1 L9,5 L1,9 z\" fill=\"{}\" stroke=\"{}\" stroke-width=\"1\"/></marker>",
        palette.node, palette.line
    );
    let _ = write!(
        svg,
        "<marker id=\"class-diamond-filled\" viewBox=\"0 0 12 8\" refX=\"1\" refY=\"4\" markerWidth=\"12\" markerHeight=\"8\" orient=\"auto\"><path d=\"M0,4 L6,0 L12,4 L6,8 z\" fill=\"{}\"/></marker>",
        palette.line
    );
    let _ = write!(
        svg,
        "<marker id=\"class-diamond-open\" viewBox=\"0 0 12 8\" refX=\"1\" refY=\"4\" markerWidth=\"12\" markerHeight=\"8\" orient=\"auto\"><path d=\"M0,4 L6,0 L12,4 L6,8 z\" fill=\"{}\" stroke=\"{}\" stroke-width=\"1\"/></marker></defs>",
        palette.node, palette.line
    );

    for route in &routes {
        let mut marker_start = String::new();
        let mut marker_end = " marker-end=\"url(#class-arrow)\"".to_string();
        let mut dash = String::new();
        match route.relation.kind {
            RelationKind::Inherit => {
                marker_end = " marker-end=\"url(#class-triangle)\"".to_string()
            }
            RelationKind::Compose => {
                marker_start = " marker-start=\"url(#class-diamond-filled)\"".to_string();
                marker_end.clear();
            }
            RelationKind::Aggregate => {
                marker_start = " marker-start=\"url(#class-diamond-open)\"".to_string();
                marker_end.clear();
            }
            RelationKind::Dependency => dash = " stroke-dasharray=\"5 4\"".to_string(),
            RelationKind::Association => {}
        }
        let _ = write!(
            svg,
            "<path class=\"relation\" data-from=\"{}\" data-to=\"{}\" data-kind=\"{:?}\" d=\"{}\" fill=\"none\" stroke=\"{}\" stroke-width=\"1.4\"{dash}{marker_start}{marker_end}/>",
            escape_xml(&route.relation.from),
            escape_xml(&route.relation.to),
            route.relation.kind,
            route.geometry.path_data(),
            palette.line
        );
    }

    for (index, class) in diagram.classes.iter().enumerate() {
        draw_class(&mut svg, class, layout.positions[index], theme, index);
    }
    draw_edge_labels(&mut svg, &edge_labels(&routes, diagram, layout), theme);
    svg.push_str("</svg>");
    Ok(svg)
}

fn draw_class(svg: &mut String, class: &ClassBox, rect: Rect, theme: AssetTheme, index: usize) {
    let palette = colors(theme);
    let (badge_fill, private, public) = match theme {
        AssetTheme::Light => ("#dceadf", "#c63d4f", "#1f865d"),
        AssetTheme::Dark => ("#3b5c4e", "#f08a98", "#66d7a8"),
    };
    let _ = write!(
        svg,
        "<g class=\"class-node\" data-class-index=\"{index}\" data-class-kind=\"{:?}\">",
        class.kind
    );
    let _ = write!(
        svg,
        "<rect class=\"class-box\" x=\"{:.1}\" y=\"{:.1}\" width=\"{:.1}\" height=\"{:.1}\" rx=\"2.5\" ry=\"2.5\" fill=\"{}\" stroke=\"{}\" stroke-width=\"1\"/>",
        rect.x, rect.y, rect.width, rect.height, palette.node, palette.border
    );
    let _ = write!(
        svg,
        "<circle class=\"class-badge\" cx=\"{:.1}\" cy=\"{:.1}\" r=\"{BADGE_RADIUS:.1}\" fill=\"{badge_fill}\" stroke=\"{}\" stroke-width=\"1\"/>",
        rect.x + 29.0,
        rect.y + 16.0,
        palette.border
    );
    push_text(
        svg,
        rect.x + 29.0,
        rect.y + 20.7,
        12.0,
        palette.accent,
        Some("700"),
        Some("middle"),
        class.kind.badge(),
    );
    push_text(
        svg,
        rect.x + 46.0,
        rect.y + 20.9,
        TITLE_SIZE,
        palette.text,
        Some("400"),
        None,
        &class.title,
    );
    let _ = write!(
        svg,
        "<line class=\"title-separator\" x1=\"{:.1}\" y1=\"{:.1}\" x2=\"{:.1}\" y2=\"{:.1}\" stroke=\"{}\" stroke-width=\"1\"/>",
        rect.x + 1.0,
        rect.y + HEADER_HEIGHT,
        rect.x + rect.width - 1.0,
        rect.y + HEADER_HEIGHT,
        palette.border
    );

    let fields = class.members.iter().filter(|member| !member.method).count();
    let fields_end =
        rect.y + HEADER_HEIGHT + COMPARTMENT_PADDING + fields as f32 * MEMBER_ROW_HEIGHT;
    for (row, member) in class.members.iter().enumerate() {
        let baseline =
            rect.y + HEADER_HEIGHT + COMPARTMENT_PADDING + 9.0 + row as f32 * MEMBER_ROW_HEIGHT;
        draw_member(
            svg,
            member,
            rect.x,
            baseline,
            theme,
            private,
            public,
            palette.text,
        );
        if fields > 0 && row + 1 == fields && fields < class.members.len() {
            let _ = write!(
                svg,
                "<line class=\"member-separator\" x1=\"{:.1}\" y1=\"{fields_end:.1}\" x2=\"{:.1}\" y2=\"{fields_end:.1}\" stroke=\"{}\" stroke-width=\"1\"/>",
                rect.x + 1.0,
                rect.x + rect.width - 1.0,
                palette.border
            );
        }
    }
    svg.push_str("</g>");
}

fn draw_member(
    svg: &mut String,
    member: &Member,
    x: f32,
    baseline: f32,
    theme: AssetTheme,
    private: &str,
    public: &str,
    text_fill: &str,
) {
    let (kind, visibility) = if member.method {
        ("method", member.visibility.label())
    } else {
        ("field", member.visibility.label())
    };
    let _ = write!(
        svg,
        "<g class=\"member-row\" data-visibility=\"{visibility}\" data-member-kind=\"{kind}\">"
    );
    let icon_center_y = baseline - 3.4;
    match (member.visibility, member.method) {
        (Visibility::Private, false) => {
            let _ = write!(
                svg,
                "<rect class=\"private-field\" x=\"{:.1}\" y=\"{:.1}\" width=\"6\" height=\"6\" fill=\"none\" stroke=\"{private}\" stroke-width=\"1.4\"/>",
                x + 8.0,
                icon_center_y - 3.0
            );
        }
        (Visibility::Public, true) => {
            let _ = write!(
                svg,
                "<circle class=\"public-method\" cx=\"{:.1}\" cy=\"{icon_center_y:.1}\" r=\"3.2\" fill=\"{public}\"/>",
                x + 11.0
            );
        }
        (Visibility::Private, true) => {
            let _ = write!(
                svg,
                "<circle cx=\"{:.1}\" cy=\"{icon_center_y:.1}\" r=\"3.2\" fill=\"{}\" stroke=\"{private}\" stroke-width=\"1.2\"/>",
                x + 11.0,
                colors(theme).node
            );
        }
        (Visibility::Public, false) => {
            let _ = write!(
                svg,
                "<rect x=\"{:.1}\" y=\"{:.1}\" width=\"6\" height=\"6\" fill=\"{public}\"/>",
                x + 8.0,
                icon_center_y - 3.0
            );
        }
        (Visibility::Protected, _) => {
            let _ = write!(
                svg,
                "<path d=\"M{:.1},{:.1} L{:.1},{:.1} L{:.1},{:.1} L{:.1},{:.1} Z\" fill=\"none\" stroke=\"#c99a2e\" stroke-width=\"1.2\"/>",
                x + 11.0,
                icon_center_y - 4.0,
                x + 15.0,
                icon_center_y,
                x + 11.0,
                icon_center_y + 4.0,
                x + 7.0,
                icon_center_y
            );
        }
        (Visibility::Package, _) => {
            let _ = write!(
                svg,
                "<path d=\"M{:.1},{:.1} h6 v6 h-6 z\" fill=\"none\" stroke=\"#4d83b8\" stroke-width=\"1.2\"/>",
                x + 8.0,
                icon_center_y - 3.0
            );
        }
        (Visibility::None, _) => {}
    }
    push_text(
        svg,
        x + 20.0,
        baseline,
        BODY_SIZE,
        text_fill,
        None,
        None,
        &member.text,
    );
    svg.push_str("</g>");
}

fn edge_labels(
    routes: &[EdgeRoute],
    diagram: &ClassDiagram,
    layout: &ClassLayout,
) -> Vec<LabelPlacement> {
    let indexes = class_indexes(diagram);
    let mut gap_heights = BTreeMap::<(usize, usize), Vec<f32>>::new();
    for route in routes {
        if route.relation.label.is_empty() || matches!(route.geometry, RouteGeometry::Orthogonal(_))
        {
            continue;
        }
        let (Some(&from), Some(&to)) = (
            indexes.get(&route.relation.from),
            indexes.get(&route.relation.to),
        ) else {
            continue;
        };
        if layout.ranks[from].abs_diff(layout.ranks[to]) == 1 {
            let key = (
                layout.ranks[from].min(layout.ranks[to]),
                layout.ranks[from].max(layout.ranks[to]),
            );
            gap_heights
                .entry(key)
                .or_default()
                .push(route.geometry.midpoint().y);
        }
    }
    let gap_centers = gap_heights
        .into_iter()
        .map(|(key, values)| {
            let center = values.iter().sum::<f32>() / values.len().max(1) as f32;
            (key, center)
        })
        .collect::<BTreeMap<_, _>>();

    let mut placements = Vec::<LabelPlacement>::new();
    for route in routes {
        if route.relation.label.is_empty() {
            continue;
        }
        let midpoint = route.geometry.midpoint();
        let width = text_width(&route.relation.label, 13.0) + 10.0;
        let (desired_x, anchor) = match &route.geometry {
            RouteGeometry::Orthogonal(_) if midpoint.x < layout.width / 2.0 => {
                (midpoint.x + 6.0, "start")
            }
            RouteGeometry::Orthogonal(_) => (midpoint.x - 6.0, "end"),
            RouteGeometry::Cubic { .. } => (midpoint.x, "middle"),
        };
        let desired_y = indexes
            .get(&route.relation.from)
            .zip(indexes.get(&route.relation.to))
            .and_then(|(&from, &to)| {
                let key = (
                    layout.ranks[from].min(layout.ranks[to]),
                    layout.ranks[from].max(layout.ranks[to]),
                );
                gap_centers.get(&key).copied()
            })
            .unwrap_or(midpoint.y);
        let desired_x = clamp_label_x(desired_x, width, anchor, layout.width);
        let (x, y) = find_label_position(desired_x, desired_y, width, anchor, layout, &placements);
        let rect = label_rect(x, y, width, anchor);
        placements.push(LabelPlacement {
            x,
            y,
            width,
            rect,
            anchor,
            text: route.relation.label.clone(),
        });
    }
    placements
}

fn draw_edge_labels(svg: &mut String, placements: &[LabelPlacement], theme: AssetTheme) {
    let palette = colors(theme);
    for label in placements {
        let _ = write!(
            svg,
            "<rect class=\"edge-label-bg\" x=\"{:.1}\" y=\"{:.1}\" width=\"{:.1}\" height=\"18\" rx=\"3\" fill=\"{}\" stroke=\"{}\" stroke-width=\"0.7\"/>",
            label.rect.x, label.rect.y, label.width, palette.node, palette.border
        );
        push_text(
            svg,
            label.x,
            label.y + 4.2,
            13.0,
            palette.text,
            Some("500"),
            Some(label.anchor),
            &label.text,
        );
    }
}

fn clamp_label_x(x: f32, width: f32, anchor: &str, diagram_width: f32) -> f32 {
    match anchor {
        "start" => x.clamp(2.0, (diagram_width - width - 2.0).max(2.0)),
        "end" => x.clamp((width + 2.0).min(diagram_width - 2.0), diagram_width - 2.0),
        _ => x.clamp(
            width / 2.0 + 2.0,
            (diagram_width - width / 2.0 - 2.0).max(width / 2.0 + 2.0),
        ),
    }
}

fn find_label_position(
    desired_x: f32,
    desired_y: f32,
    width: f32,
    anchor: &str,
    layout: &ClassLayout,
    placed: &[LabelPlacement],
) -> (f32, f32) {
    for shift_y in [0.0, -12.0, 12.0, -24.0, 24.0, -36.0, 36.0] {
        for shift_x in [0.0, 12.0, -12.0, 24.0, -24.0, 36.0, -36.0] {
            let x = clamp_label_x(desired_x + shift_x, width, anchor, layout.width);
            let y = (desired_y + shift_y).clamp(10.0, layout.height - 10.0);
            let rect = label_rect(x, y, width, anchor);
            if layout
                .positions
                .iter()
                .any(|class_rect| rectangles_overlap(rect, inset(*class_rect, 3.0)))
            {
                continue;
            }
            if placed
                .iter()
                .any(|label| rectangles_overlap(rect, label.rect))
            {
                continue;
            }
            return (x, y);
        }
    }
    let y = desired_y.clamp(10.0, layout.height - 10.0);
    (clamp_label_x(desired_x, width, anchor, layout.width), y)
}

fn label_rect(x: f32, y: f32, width: f32, anchor: &str) -> Rect {
    let left = match anchor {
        "start" => x,
        "end" => x - width,
        _ => x - width / 2.0,
    };
    Rect {
        x: left,
        y: y - 9.0,
        width,
        height: 18.0,
    }
}

fn inset(rect: Rect, amount: f32) -> Rect {
    Rect {
        x: rect.x + amount,
        y: rect.y + amount,
        width: (rect.width - amount * 2.0).max(0.0),
        height: (rect.height - amount * 2.0).max(0.0),
    }
}

fn rectangles_overlap(a: Rect, b: Rect) -> bool {
    a.x < b.x + b.width && a.x + a.width > b.x && a.y < b.y + b.height && a.y + a.height > b.y
}

#[cfg(test)]
mod tests {
    use super::*;

    const ACCEPTANCE_SOURCE: &str = r#"@startuml
class 王子服 {
  -姓名: String
  -身份: 书生
  -性格: 痴情
  +游学()
  +求婚()
}

class 婴宁 {
  -真身: 狐仙
  -特点: 善笑
  -美貌: 绝世
  +化身人形()
  +展现真容()
}

class 婴宁母亲 {
  -身份: 老狐仙
  -性格: 慈祥
  +保护女儿()
  +成全恋情()
}

class 鬼仆 {
  -职责: 护卫
  +服侍主人()
}

王子服 --> 婴宁 : 爱慕
婴宁 --> 王子服 : 钟情
婴宁母亲 --> 婴宁 : 母女情深
鬼仆 --> 婴宁母亲 : 忠心侍奉
@enduml"#;

    fn class_index(diagram: &ClassDiagram, name: &str) -> usize {
        diagram
            .classes
            .iter()
            .position(|class| class.title == name)
            .unwrap()
    }

    #[test]
    fn acceptance_graph_has_plantuml_ranks_and_compartments() {
        let diagram = parse(ACCEPTANCE_SOURCE).unwrap();
        let layout = layout(&diagram).unwrap();
        let a = class_index(&diagram, "王子服");
        let child = class_index(&diagram, "婴宁");
        let mother = class_index(&diagram, "婴宁母亲");
        let servant = class_index(&diagram, "鬼仆");

        assert_eq!(layout.ranks[servant], 0);
        assert_eq!(layout.ranks[a], 1);
        assert_eq!(layout.ranks[mother], 1);
        assert_eq!(layout.ranks[child], 2);
        assert!(layout.positions[a].x < layout.positions[mother].x);
        let a_center = layout.positions[a].y + layout.positions[a].height / 2.0;
        let mother_center = layout.positions[mother].y + layout.positions[mother].height / 2.0;
        assert!((a_center - mother_center).abs() < 0.01);
        assert!(layout.positions[servant].y < layout.positions[mother].y);
        assert!(layout.positions[child].y > layout.positions[a].y);
        for (index, class) in diagram.classes.iter().enumerate() {
            let expected = HEADER_HEIGHT
                + COMPARTMENT_PADDING * 2.0
                + class.members.len() as f32 * MEMBER_ROW_HEIGHT;
            assert!((layout.positions[index].height - expected).abs() < 0.01);
        }

        let svg = render(&diagram, &layout, AssetTheme::Light).unwrap();
        assert_eq!(svg.matches(">C</text>").count(), 4);
        assert_eq!(svg.matches("class=\"private-field\"").count(), 9);
        assert_eq!(svg.matches("class=\"public-method\"").count(), 7);
        assert_eq!(svg.matches("class=\"member-separator\"").count(), 4);
        assert_eq!(svg.matches("class=\"relation\"").count(), 4);
        for label in ["爱慕", "钟情", "母女情深", "忠心侍奉"] {
            assert_eq!(svg.matches(label).count(), 1, "{label}");
        }
        let labels = edge_labels(&route_edges(&diagram, &layout), &diagram, &layout);
        assert_eq!(labels.len(), 4);
        for label in &labels {
            assert!(label.rect.x >= 0.0);
            assert!(label.rect.y >= 0.0);
            assert!(label.rect.x + label.rect.width <= layout.width);
            assert!(label.rect.y + label.rect.height <= layout.height);
            assert!(
                layout
                    .positions
                    .iter()
                    .all(|class_rect| !rectangles_overlap(label.rect, *class_rect))
            );
        }
        assert!((labels[0].y - labels[1].y).abs() < 0.01);
        assert!((labels[1].y - labels[2].y).abs() < 0.01);
        assert!(svg.contains(">姓名: String</text>"));
        assert!(!svg.contains(">-姓名: String</text>"));
    }

    #[test]
    fn acceptance_edges_are_distinct_and_clear_of_class_boxes() {
        let diagram = parse(ACCEPTANCE_SOURCE).unwrap();
        let layout = layout(&diagram).unwrap();
        let routes = route_edges(&diagram, &layout);
        assert_eq!(routes.len(), 4);
        for route in &routes {
            for point in route.geometry.sampled_points() {
                for rect in &layout.positions {
                    let inner = inset(*rect, 3.0);
                    assert!(
                        !(point.x > inner.x
                            && point.x < inner.x + inner.width
                            && point.y > inner.y
                            && point.y < inner.y + inner.height),
                        "edge {:?} -> {:?} crosses {:?}",
                        route.relation.from,
                        route.relation.to,
                        rect
                    );
                }
                assert!(point.x >= 0.0 && point.x <= layout.width);
                assert!(point.y >= 0.0 && point.y <= layout.height);
            }
        }
        let a_child = routes
            .iter()
            .find(|route| route.relation.from == "王子服" && route.relation.to == "婴宁")
            .unwrap();
        let child_a = routes
            .iter()
            .find(|route| route.relation.from == "婴宁" && route.relation.to == "王子服")
            .unwrap();
        assert_ne!(a_child.geometry.path_data(), child_a.geometry.path_data());
        match (&a_child.geometry, &child_a.geometry) {
            (
                RouteGeometry::Cubic {
                    start: a_start,
                    end: a_end,
                    ..
                },
                RouteGeometry::Cubic {
                    start: child_start,
                    end: child_end,
                    ..
                },
            ) => {
                assert_ne!(a_start.x, child_end.x);
                assert_ne!(a_end.x, child_start.x);
            }
            _ => panic!("reciprocal edges should be cubic"),
        }
        let down = a_child.geometry.sampled_points();
        let up = child_a.geometry.sampled_points();
        for index in 0..down.len() {
            assert!(down[index].x < up[up.len() - 1 - index].x);
        }
    }

    #[test]
    fn class_theme_changes_palette_without_changing_geometry() {
        let diagram = parse(ACCEPTANCE_SOURCE).unwrap();
        let layout = layout(&diagram).unwrap();
        let light = render(&diagram, &layout, AssetTheme::Light).unwrap();
        let dark = render(&diagram, &layout, AssetTheme::Dark).unwrap();
        assert_ne!(light, dark);
        assert!(light.contains(colors(AssetTheme::Light).node));
        assert!(dark.contains(colors(AssetTheme::Dark).node));
        assert_eq!(
            light.matches("class=\"class-box\"").count(),
            dark.matches("class=\"class-box\"").count()
        );
        for route in route_edges(&diagram, &layout) {
            let path = route.geometry.path_data();
            assert!(light.contains(&path));
            assert!(dark.contains(&path));
        }
    }

    #[test]
    fn cycles_and_long_edges_are_deterministic_and_bounded() {
        let source = "@startuml\nclass A\nclass B\nclass C\nclass D\nA --> B\nB --> C\nC --> A\nA --> D\nD --> B\n@enduml";
        let diagram = parse(source).unwrap();
        let first_layout = layout(&diagram).unwrap();
        let second_layout = layout(&diagram).unwrap();
        let first = render(&diagram, &first_layout, AssetTheme::Dark).unwrap();
        let second = render(&diagram, &second_layout, AssetTheme::Dark).unwrap();
        assert_eq!(first, second);
        assert_eq!(first.matches("class=\"relation\"").count(), 5);
        assert!(first_layout.width > 0.0 && first_layout.height > 0.0);
        let routes = route_edges(&diagram, &first_layout);
        for route in &routes {
            for point in route.geometry.sampled_points() {
                assert!(point.x >= 0.0 && point.x <= first_layout.width);
                assert!(point.y >= 0.0 && point.y <= first_layout.height);
            }
        }
        for label in edge_labels(&routes, &diagram, &first_layout) {
            assert!(label.rect.x >= 0.0 && label.rect.y >= 0.0);
            assert!(label.rect.x + label.rect.width <= first_layout.width);
            assert!(label.rect.y + label.rect.height <= first_layout.height);
        }
    }

    #[test]
    fn notes_and_other_unsupported_statements_fall_back_explicitly() {
        assert!(parse("@startuml\nclass A\nnote left of A: private\n@enduml").is_err());
        assert!(parse("@startuml\npackage n { class A }\n@enduml").is_err());
    }

    #[test]
    fn relation_parser_does_not_trim_class_name_suffixes_as_arrows() {
        let relation = parse_relation("Foo --> Bar").unwrap();
        assert_eq!(relation.from, "Foo");
        assert_eq!(relation.to, "Bar");
        let relation = parse_relation(r#""Two words" ..> "Other class""#).unwrap();
        assert_eq!(relation.from, "Two words");
        assert_eq!(relation.to, "Other class");
    }

    #[test]
    fn relation_parser_keeps_inheritance_direction() {
        let relation = parse_relation("Note <|-- Draft : extends").unwrap();
        assert_eq!(relation.from, "Note");
        assert_eq!(relation.to, "Draft");
        assert_eq!(relation.kind, RelationKind::Inherit);
        assert_eq!(relation.label, "extends");
    }
}
