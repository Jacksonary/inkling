//! Reader text with a measured baseline shift for arbitrary Unicode scripts.
//! Ordinary Reader text continues to use GPUI's native text elements.

use std::{
    cell::{Cell, RefCell},
    ops::Range,
    rc::Rc,
};

use gpui::{
    App, AvailableSpace, Bounds, CursorStyle, DispatchPhase, GlobalElementId, HighlightStyle,
    Hitbox, HitboxBehavior, LayoutId, MouseButton, MouseDownEvent, MouseUpEvent, Pixels, Point,
    ShapedLine, Size, TextAlign, TextRun, TextStyle, WhiteSpace, Window, point, px, size,
};

use super::{RichText, mono_font};
use crate::editor::{InlineMathLine, html_scripts::shape_script_runs, native_wrap::NativeWrap};

type ActivateLink = Rc<dyn Fn(usize, &mut Window, &mut App)>;
type MeasuredLayout = Rc<RefCell<Option<(Option<Pixels>, Rc<TextLayout>)>>>;

pub(super) struct ScriptText {
    input: Rc<TextInput>,
    activate: ActivateLink,
    measured: MeasuredLayout,
    links: Vec<(usize, Bounds<Pixels>)>,
}

struct TextInput {
    rich: RichText,
    highlights: Vec<(Range<usize>, HighlightStyle)>,
}

struct TextLayout {
    lines: Vec<VisualLine>,
    size: Size<Pixels>,
    line_height: Pixels,
    align: TextAlign,
}

struct VisualLine {
    width: Pixels,
    pieces: Vec<(Point<Pixels>, ShapedLine)>,
    links: Vec<(usize, Pixels, Pixels)>,
}

impl ScriptText {
    pub(super) fn new(
        rich: &RichText,
        highlights: Vec<(Range<usize>, HighlightStyle)>,
        activate: impl Fn(usize, &mut Window, &mut App) + 'static,
    ) -> Self {
        Self {
            input: Rc::new(TextInput {
                rich: rich.clone(),
                highlights,
            }),
            activate: Rc::new(activate),
            measured: Rc::default(),
            links: Vec::new(),
        }
    }

    pub(super) fn request_layout(&self, window: &mut Window) -> LayoutId {
        let input = self.input.clone();
        let measured = self.measured.clone();
        let style = window.text_style();
        window.request_measured_layout(Default::default(), move |known, available, window, _| {
            let width = if style.white_space == WhiteSpace::Normal {
                known.width.or(match available.width {
                    AvailableSpace::Definite(width) => Some(width),
                    _ => None,
                })
            } else {
                None
            };
            if let Some((current_width, layout)) = measured.borrow().as_ref()
                && *current_width == width
            {
                return layout.size;
            }
            let layout = TextLayout::new(&input, &style, width, window);
            let size = layout.size;
            measured.replace(Some((width, Rc::new(layout))));
            size
        })
    }

    pub(super) fn prepaint(
        &mut self,
        bounds: Bounds<Pixels>,
        window: &mut Window,
        _: &mut App,
    ) -> Option<Hitbox> {
        self.links.clear();
        let measured = self.measured.borrow();
        let (_, layout) = measured.as_ref()?;
        for (index, line) in layout.lines.iter().enumerate() {
            let origin = layout.origin(bounds, index, line.width);
            self.links
                .extend(line.links.iter().map(|&(link, left, right)| {
                    (
                        link,
                        Bounds::new(
                            origin + point(left, px(0.)),
                            size(right - left, layout.line_height),
                        ),
                    )
                }));
        }
        (!self.links.is_empty()).then(|| window.insert_hitbox(bounds, HitboxBehavior::Normal))
    }

    pub(super) fn paint(
        &mut self,
        id: Option<&GlobalElementId>,
        bounds: Bounds<Pixels>,
        hitbox: Option<&Hitbox>,
        window: &mut Window,
        cx: &mut App,
    ) {
        let measured = self.measured.borrow();
        let Some((_, layout)) = measured.as_ref() else {
            return;
        };
        for (index, line) in layout.lines.iter().enumerate() {
            let origin = layout.origin(bounds, index, line.width);
            for (offset, text) in &line.pieces {
                let _ = text.paint_background(
                    origin + *offset,
                    layout.line_height,
                    TextAlign::Left,
                    None,
                    window,
                    cx,
                );
            }
            for (offset, text) in &line.pieces {
                let _ = text.paint(
                    origin + *offset,
                    layout.line_height,
                    TextAlign::Left,
                    None,
                    window,
                    cx,
                );
            }
        }
        let Some((id, hitbox)) = id.zip(hitbox.cloned()) else {
            return;
        };
        let link_at = {
            let links = Rc::new(std::mem::take(&mut self.links));
            move |position| link_at_point(&links, position)
        };
        if link_at(window.mouse_position()).is_some() {
            window.set_cursor_style(CursorStyle::PointingHand, &hitbox);
        }
        let activate = self.activate.clone();
        window.with_element_state::<Rc<Cell<Option<usize>>>, _>(id, |state, window| {
            let start = state.unwrap_or_default();
            window.on_mouse_event({
                let start = start.clone();
                let hitbox = hitbox.clone();
                let link_at = link_at.clone();
                move |event: &MouseDownEvent, phase, window, _| {
                    if phase == DispatchPhase::Bubble && event.button == MouseButton::Left {
                        start.set(
                            hitbox
                                .is_hovered(window)
                                .then(|| link_at(event.position))
                                .flatten(),
                        );
                    }
                }
            });
            window.on_mouse_event({
                let start = start.clone();
                move |event: &MouseUpEvent, phase, window, cx| {
                    if phase == DispatchPhase::Bubble
                        && event.button == MouseButton::Left
                        && let Some(index) = start.take()
                        && hitbox.is_hovered(window)
                        && link_at(event.position) == Some(index)
                    {
                        activate(index, window, cx);
                    }
                }
            });
            ((), start)
        });
    }
}

fn link_at_point(links: &[(usize, Bounds<Pixels>)], position: Point<Pixels>) -> Option<usize> {
    links
        .iter()
        .find(|(_, bounds)| bounds.contains(&position))
        .map(|(index, _)| *index)
}

impl TextLayout {
    fn new(input: &TextInput, style: &TextStyle, width: Option<Pixels>, window: &Window) -> Self {
        let font_size = style.font_size.to_pixels(window.rem_size());
        let line_height = window.pixel_snap(
            style
                .line_height
                .to_pixels(font_size.into(), window.rem_size()),
        );
        let width = width.unwrap_or(px(f32::INFINITY));
        let mut lines = Vec::new();
        let mut start = 0;
        for text in input.rich.text.split('\n') {
            let range = start..start + text.len();
            let runs = input.runs(range.clone(), style);
            let shaped =
                window
                    .text_system()
                    .shape_line(text.to_owned().into(), font_size, &runs, None);
            let script_ranges =
                input.rich.scripts.iter().filter_map(|(script, kind)| {
                    overlap(&range, script).map(|range| (range, *kind))
                });
            let scripts = shape_script_runs(&shaped, &runs, width, window, script_ranges);
            let adjusted = InlineMathLine::new(&shaped, [], scripts);
            let wrap = NativeWrap::new(&shaped, adjusted.as_ref(), width);
            let line_width = adjusted.as_ref().map_or(shaped.width(), |line| line.width);
            let position = |index| {
                adjusted.as_ref().map_or_else(
                    || shaped.x_for_index(index),
                    |line| line.x_for_index(&shaped, index),
                )
            };

            let first_line = lines.len();
            for index in 0..wrap.as_ref().map_or(1, NativeWrap::len) {
                let (left, from) = wrap.as_ref().map_or((px(0.), 0), |wrap| {
                    let start = wrap.start(index);
                    (start.x, start.index)
                });
                let end = wrap
                    .as_ref()
                    .map_or(shaped.len(), |wrap| wrap.end_index(index, shaped.len()));
                let right = wrap
                    .as_ref()
                    .filter(|wrap| index + 1 < wrap.len())
                    .map_or(line_width, |wrap| wrap.start(index + 1).x);
                let range = start + from..start + end;
                let links = input
                    .rich
                    .links
                    .iter()
                    .enumerate()
                    .filter_map(|(link, span)| {
                        let part = overlap(&range, &span.range)?;
                        Some((
                            link,
                            position(from + part.start) - left,
                            position(from + part.end) - left,
                        ))
                    })
                    .collect();
                lines.push(VisualLine {
                    width: right - left,
                    pieces: Vec::new(),
                    links,
                });
            }
            if let Some(wrap) = &wrap {
                for (index, left, text) in &wrap.pieces {
                    lines[first_line + index]
                        .pieces
                        .push((point(*left, px(0.)), text.clone()));
                }
            } else if let Some(adjusted) = &adjusted {
                for (_, left, text) in &adjusted.pieces {
                    lines[first_line]
                        .pieces
                        .push((point(*left, px(0.)), text.clone()));
                }
            } else {
                lines[first_line].pieces.push((Point::default(), shaped));
            }
            if let Some(adjusted) = adjusted {
                for (slot, script) in adjusted.scripts() {
                    let row = wrap
                        .as_ref()
                        .map_or(0, |wrap| wrap.row_for_index(slot.display.start));
                    let shift = wrap.as_ref().map_or(px(0.), |wrap| wrap.start(row).x);
                    lines[first_line + row].pieces.push((
                        point(slot.left - shift, script.top_offset),
                        script.text.clone(),
                    ));
                }
            }
            start += text.len() + 1;
        }
        let width = lines
            .iter()
            .map(|line| line.width)
            .fold(px(0.), Pixels::max)
            .ceil();
        Self {
            size: size(width, line_height * lines.len() as f32),
            lines,
            line_height,
            align: style.text_align,
        }
    }

    fn origin(&self, bounds: Bounds<Pixels>, index: usize, width: Pixels) -> Point<Pixels> {
        let space = bounds.size.width - width;
        let inset = match self.align {
            TextAlign::Left => px(0.),
            TextAlign::Center => space / 2.,
            TextAlign::Right => space,
        };
        bounds.origin + point(inset, self.line_height * index as f32)
    }
}

impl TextInput {
    fn runs(&self, line: Range<usize>, base: &TextStyle) -> Vec<TextRun> {
        let mut boundaries = vec![0, line.len()];
        let highlights: Vec<_> = self
            .highlights
            .iter()
            .filter_map(|(range, highlight)| {
                let range = overlap(&line, range)?;
                boundaries.extend([range.start, range.end]);
                Some((range, highlight))
            })
            .collect();
        let code: Vec<_> = self
            .rich
            .code_ranges
            .iter()
            .filter_map(|range| {
                let range = overlap(&line, range)?;
                boundaries.extend([range.start, range.end]);
                Some(range)
            })
            .collect();
        boundaries.sort_unstable();
        boundaries.dedup();
        boundaries
            .windows(2)
            .map(|range| {
                let mut style = base.clone();
                for (_, highlight) in highlights
                    .iter()
                    .filter(|(highlight, _)| highlight.contains(&range[0]))
                {
                    style = style.highlight(**highlight);
                }
                if code.iter().any(|code| code.contains(&range[0])) {
                    style.font_family = mono_font().family;
                }
                style.to_run(range[1] - range[0])
            })
            .collect()
    }
}

fn overlap(line: &Range<usize>, range: &Range<usize>) -> Option<Range<usize>> {
    let start = line.start.max(range.start);
    let end = line.end.min(range.end);
    (start < end).then(|| start - line.start..end - line.start)
}
