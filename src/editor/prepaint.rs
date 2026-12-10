//! Paint-phase helpers for the virtualized Source surface.
//!
//! These helpers keep the per-frame orchestration in `editor.rs` small while
//! preserving the exact geometry and paint output of the Native preview pass.

use super::*;

/// Shared inputs for painting one collapsed Native visual block.
type TableHeightUpdates = Vec<(blocks::BlockId, usize, Vec<(usize, f32)>)>;

pub(super) struct VisualSurfaceInput<'a> {
    pub(super) block: &'a native_blocks::VisualBlock,
    pub(super) editor: &'a Editor,
    pub(super) window: &'a mut Window,
    pub(super) cx: &'a App,
    pub(super) doc: &'a LineDoc,
    pub(super) bounds: Bounds<Pixels>,
    pub(super) palette: DocumentPalette,
    pub(super) base_font: &'a Font,
    pub(super) font_size: Pixels,
    pub(super) line_block: Option<&'a blocks::Block>,
    pub(super) caption: Option<(WrappedLine, Pixels)>,
    pub(super) top: f32,
    pub(super) row_height: f32,
    pub(super) text_left: f32,
    pub(super) text_width: f32,
    pub(super) cursor: Pos,
    pub(super) full_visual_selection: bool,
    pub(super) selection_color: gpui::Hsla,
    pub(super) editable: bool,
}

/// Accumulators mutated by one Native visual block.
#[derive(Default)]
pub(super) struct VisualSurfaceOutput {
    pub(super) surfaces: Vec<PaintQuad>,
    pub(super) surface_text: Vec<PreviewText>,
    pub(super) image_captions: Vec<ImageCaption>,
    pub(super) images: Vec<NativeImageQuad>,
    pub(super) image_grips: Vec<image_resize::Grip>,
    pub(super) table_cells: Vec<TableCellHit>,
    pub(super) painted_tables: Vec<table_chrome::PaintedTable>,
    pub(super) table_caret_bounds: Option<Bounds<Pixels>>,
    pub(super) table_height_updates: TableHeightUpdates,
    pub(super) inline_maths: Vec<InlineMathHit>,
    pub(super) inline_images: Vec<InlineImageHit>,
    pub(super) block_images: Vec<NativeImageHit>,
    pub(super) resize_preview: Option<NativeImageQuad>,
    pub(super) quads: Vec<PaintQuad>,
    pub(super) wrap_delta: f32,
    pub(super) viewport_wrap_delta: f32,
}

pub(super) fn paint_visual_surface(input: VisualSurfaceInput, out: &mut VisualSurfaceOutput) {
    let VisualSurfaceInput {
        block,
        editor,
        window,
        cx,
        doc,
        bounds,
        palette,
        base_font,
        font_size,
        line_block,
        caption,
        top,
        row_height,
        text_left,
        text_width,
        cursor,
        full_visual_selection,
        selection_color,
        editable,
    } = input;
    let surfaces = &mut out.surfaces;
    let surface_text = &mut out.surface_text;
    let image_captions = &mut out.image_captions;
    let images = &mut out.images;
    let image_grips = &mut out.image_grips;
    let table_cells = &mut out.table_cells;
    let painted_tables = &mut out.painted_tables;
    let table_caret_bounds = &mut out.table_caret_bounds;
    let table_height_updates = &mut out.table_height_updates;
    let inline_maths = &mut out.inline_maths;
    let inline_images = &mut out.inline_images;
    let block_images = &mut out.block_images;
    let resize_preview = &mut out.resize_preview;
    let quads = &mut out.quads;
    let wrap_delta = &mut out.wrap_delta;
    let viewport_wrap_delta = &mut out.viewport_wrap_delta;

    let table = block.kind == native_blocks::VisualKind::Table;
    let surface_top = bounds.top() + px(PAD_Y + top);
    let body_width = text_width;
    let body_height = if table {
        row_height
    } else {
        block
            .preview_body_height(editor.typography.size, body_width)
            .min(row_height)
    };
    if block.kind.is_diagram() {
        surfaces.push(
            fill(
                Bounds::new(
                    point(px(text_left), surface_top),
                    size(px(body_width), px(body_height)),
                ),
                palette.code_block_bg,
            )
            .corner_radii(px(8.)),
        );
    }

    match block.kind {
        native_blocks::VisualKind::Metadata => {
            surfaces.push(
                fill(
                    Bounds::new(
                        point(px(text_left - 8.), surface_top),
                        size(px(body_width + 16.), px(body_height)),
                    ),
                    palette.code_block_bg,
                )
                .corner_radii(px(6.)),
            );
            let label = shape_preview_cell(
                window,
                &block.label,
                base_font.clone(),
                palette.secondary,
                font_size,
                Some(px(body_width)),
            );
            surface_text.push(PreviewText {
                clip: None,
                origin: point(px(text_left), surface_top),
                shaped: label,
                line_height: px(body_height),
                align: TextAlign::Left,
                align_width: None,
            });
        }
        native_blocks::VisualKind::Table => {
            let fallback = native_blocks::PreviewTable {
                columns: 1,
                alignments: vec![native_blocks::CellAlignment::Left],
                column_units: vec![1.],
                source_len: 0,
                rows: Vec::new(),
            };
            let table = block.table().unwrap_or(&fallback);
            if block.table().is_none() {
                let run = TextRun {
                    len: tr!("正在解析表格…", "Parsing table…").len(),
                    font: base_font.clone(),
                    color: palette.secondary,
                    background_color: None,
                    underline: None,
                    strikethrough: None,
                };
                surface_text.push(PreviewText {
                    clip: None,
                    origin: point(px(text_left + 8.), surface_top + px(6.)),
                    shaped: window.text_system().shape_line(
                        SharedString::from(tr!("正在解析表格…", "Parsing table…")),
                        px((editor.typography.size * 0.86).max(10.)),
                        &[run],
                        None,
                    ),
                    line_height: px(20.),
                    align: TextAlign::Left,
                    align_width: None,
                });
            } else if table.row_count() == 0 {
                let label = tr!(
                    "表格无法解析，请切换到源码模式",
                    "The table couldn't be parsed. Switch to Source mode."
                );
                let run = TextRun {
                    len: label.len(),
                    font: base_font.clone(),
                    color: palette.error_text,
                    background_color: None,
                    underline: None,
                    strikethrough: None,
                };
                surface_text.push(PreviewText {
                    clip: None,
                    origin: point(px(text_left + 8.), surface_top + px(6.)),
                    shaped: window.text_system().shape_line(
                        SharedString::from(label),
                        px((editor.typography.size * 0.86).max(10.)),
                        &[run],
                        None,
                    ),
                    line_height: px(20.),
                    align: TextAlign::Left,
                    align_width: None,
                });
            }
            let columns = table.columns.max(1);
            let target = table_chrome::Target {
                block: block.block_id,
                header: block.lines.start,
                revision: editor.revision,
            };
            let metadata = &block.table_metadata;
            let widths = editor
                .native_table_resize
                .as_ref()
                .filter(|drag| drag.target == target)
                .map(|drag| drag.widths.clone())
                .unwrap_or_else(|| {
                    metadata.column_widths(&table.column_units, editor.typography.size, body_width)
                });
            let table_width: f32 = widths.iter().sum();
            let horizontal = editor
                .table_horizontal_scroll
                .offset(target.header)
                .clamp(0., (table_width - body_width).max(0.));
            let table_left = px(text_left - horizontal);
            let mut cursor_x = table_left;
            let column_layout = widths
                .iter()
                .copied()
                .map(|width| {
                    let column = (cursor_x, width);
                    cursor_x += px(width);
                    column
                })
                .collect::<Vec<_>>();
            let table_line_height = editor.typography.size * prose::TABLE_LINE_RATIO;
            let default_row_px = native_blocks::table_row_height(editor.typography.size);
            let cached_heights = editor
                .native_blocks
                .table_row_heights(block.block_id)
                .filter(|heights| heights.len() == table.row_count());
            let row_top = |row| {
                cached_heights.map_or(row as f32 * default_row_px, |heights| heights.top(row))
            };
            let row_at = |y: f32| {
                cached_heights
                    .map_or((y.max(0.) / default_row_px).floor() as usize, |heights| {
                        heights.row_at(y)
                    })
                    .min(table.row_count())
            };
            let horizontal_overflow = table_width > body_width + 0.5;
            let table_bottom = surface_top + px(row_top(table.row_count()));
            let strip_height = if horizontal_overflow
                && bounds.size.height >= px(scrollbar::TABLE_SCROLL_STRIP_HEIGHT + 1.)
            {
                scrollbar::TABLE_SCROLL_STRIP_HEIGHT
            } else {
                0.
            };
            let strip_sticks =
                strip_height > 0. && table_bottom + px(strip_height) > bounds.bottom();
            let strip = (strip_height > 0.).then(|| {
                let top = if strip_sticks {
                    bounds.bottom() - px(strip_height)
                } else {
                    table_bottom
                };
                Bounds::new(
                    point(px(text_left), top),
                    size(px(body_width), px(strip_height)),
                )
                .intersect(&bounds)
            });
            let grid_bottom = strip.map_or(bounds.bottom(), |strip| strip.top());
            let table_clip = Bounds::new(
                point(px(text_left), bounds.top()),
                size(px(body_width), (grid_bottom - bounds.top()).max(px(0.))),
            );
            let mut table_row_heights = Vec::new();
            let local_top = f32::from(bounds.top() - surface_top);
            let anchor_row = row_at(local_top);
            let first_row = row_at(local_top - default_row_px * 2.);
            let last_row = row_at(f32::from(grid_bottom - surface_top) + default_row_px * 2.)
                .saturating_add(1)
                .min(table.row_count());
            let mut table_y = surface_top + px(row_top(first_row));
            let painted_top = table_y;
            for row_index in first_row..last_row {
                let row = &table.rows[row_index];
                let y = table_y;
                let mut row_px = default_row_px;
                let mut cell_paints = Vec::new();
                let mut screen_cells = Vec::new();
                let style = metadata.style;
                let shaded = match style {
                    table_chrome::TableStyle::Header => row.header,
                    table_chrome::TableStyle::Striped => !row.header && row_index % 2 == 0,
                    _ => false,
                };
                let background = if shaded {
                    palette.table_header_bg
                } else {
                    palette.table_row_bg
                };
                for (column, &(x, cell_width)) in column_layout.iter().enumerate().take(columns) {
                    let selected = editor.active_table.as_ref().is_some_and(|table| {
                        table.selected_row == row_index && table.selected_column == column
                    });
                    screen_cells.push((x, cell_width, selected));
                    let source_line = block.lines.start + row.line_offset;
                    let line_start = doc.line_byte_start(source_line);
                    let local_cell = row.cells.get(column).cloned().unwrap_or_else(|| {
                        let at = doc.line(source_line).trim_ascii_end().len();
                        at..at
                    });
                    let cell_range = (line_start + local_cell.start)..(line_start + local_cell.end);
                    let value = doc.text_between(
                        doc.pos_of_byte(cell_range.start),
                        doc.pos_of_byte(cell_range.end),
                    );
                    let color = if row.header {
                        palette.table_header_text
                    } else {
                        palette.table_body_text
                    };
                    let font_size = px(prose::table_font_size(editor.typography.size));
                    let shown_len = shape_prefix_len(&value);
                    let shown_value = &value[..shown_len];
                    let mut inline_styles = Vec::new();
                    let projection = (!selected)
                        .then(|| {
                            let inline = native_markup::inline_projection(
                                shown_value,
                                |_| false,
                                None,
                                true,
                                editor.html_image_preview_enabled.get(),
                            );
                            inline_styles = inline.styles;
                            let scripts = html_scripts::project_line(
                                shown_value,
                                0,
                                usize::MAX,
                                None,
                                editor.html_image_preview_enabled.get(),
                                false,
                                [],
                            );
                            match scripts {
                                Some(scripts) => Some(scripts.omitting(shown_value, inline.hidden)),
                                None => {
                                    html_scripts::project_with_hidden(shown_value, inline.hidden)
                                }
                            }
                        })
                        .flatten();
                    let display = projection
                        .as_ref()
                        .map_or(shown_value, |projection| projection.display());
                    let display_index = |local| {
                        projection
                            .as_ref()
                            .map_or(local, |projection| projection.display_index(local))
                    };
                    let block_spans =
                        line_block.map_or(&[][..], |parsed| parsed.inline_maths.as_slice());
                    let span_start = block_spans
                        .partition_point(|span| span.source_range.start < cell_range.start);
                    let mut media_spans = block_spans[span_start..]
                        .iter()
                        .take_while(|span| span.source_range.start < cell_range.end)
                        .filter_map(|span| {
                            let end = span.source_range.end.checked_sub(cell_range.start)?;
                            if selected || end > shown_len {
                                return None;
                            }
                            let start = span.source_range.start - cell_range.start;
                            let media = editor.native_blocks.inline_math(&span.latex)?;
                            let (width, height) = native_blocks::paragraph_display_math_size(
                                media,
                                f32::from(font_size),
                                (cell_width - prose::TABLE_CELL_X * 2.).max(1.),
                                default_row_px - 4.,
                            );
                            Some((start..end, px(width), px(height), media))
                        })
                        .collect::<Vec<_>>();
                    if !selected && let Some(parsed) = line_block {
                        let images = &parsed.inline_images;
                        let first = images
                            .partition_point(|span| span.source_range.start < cell_range.start);
                        for span in images[first..]
                            .iter()
                            .take_while(|span| span.source_range.start < cell_range.end)
                        {
                            let start = span.source_range.start - cell_range.start;
                            let end = span.source_range.end - cell_range.start;
                            if end > shown_len {
                                continue;
                            }
                            if let Some(media) =
                                editor.native_blocks.inline_image(&span.image.destination)
                            {
                                let (width, height) = native_blocks::inline_image_display_size(
                                    media,
                                    span.image.width,
                                    (cell_width - prose::TABLE_CELL_X * 2.).max(1.),
                                    default_row_px - 4.,
                                );
                                media_spans.push((start..end, px(width), px(height), media));
                            }
                        }
                        media_spans.sort_unstable_by_key(|(span, ..)| span.start);
                    }
                    let masked;
                    let display = if media_spans.is_empty() {
                        display
                    } else {
                        masked = mask_inline_math_previews(
                            display,
                            &display_index,
                            media_spans.iter().map(|(span, ..)| span.clone()),
                        );
                        &masked
                    };
                    let cell_font = if row.header {
                        base_font.clone().bold()
                    } else {
                        base_font.clone()
                    };
                    let mut runs = native_table_runs(
                        display.len(),
                        display_index,
                        &cell_font,
                        color,
                        palette,
                        &inline_styles,
                    );
                    if runs.is_empty() && !display.is_empty() {
                        runs.push(TextRun {
                            len: display.len(),
                            font: cell_font.clone(),
                            color,
                            ..TextRun::default()
                        });
                    }
                    let full_shaped = shape_preview_cell_with_runs(
                        window,
                        display,
                        cell_font.clone(),
                        color,
                        font_size,
                        None,
                        &runs,
                    );
                    let text_width = px((cell_width - prose::TABLE_CELL_X * 2.).max(1.));
                    let scripts = projection.as_ref().map_or_else(Vec::new, |projection| {
                        projection.shape_scripts(&full_shaped, &runs, text_width, window)
                    });
                    let inline_math = InlineMathLine::new(
                        &full_shaped,
                        media_spans.iter().map(|(span, width, ..)| {
                            (display_index(span.start)..display_index(span.end), *width)
                        }),
                        scripts,
                    );
                    let mut wrap = None;
                    if !selected {
                        wrap = match inline_math.as_ref() {
                            Some(math) => {
                                native_wrap::NativeWrap::new(&full_shaped, Some(math), text_width)
                            }
                            None => native_wrap::NativeWrap::source(
                                &full_shaped,
                                text_width,
                                window,
                                cx,
                                font_size,
                                &runs,
                            ),
                        };
                        if let Some(wrap) = &wrap {
                            row_px = row_px.max(
                                wrap.len() as f32 * table_line_height
                                    + prose::TABLE_CELL_Y * 2.
                                    + 1.,
                            );
                        }
                    }
                    let shaped = if wrap.is_some()
                        || inline_math.is_some()
                        || selected
                        || full_shaped.width() <= text_width
                    {
                        full_shaped.clone()
                    } else {
                        shape_preview_cell_with_runs(
                            window,
                            display,
                            cell_font,
                            color,
                            font_size,
                            Some(text_width),
                            &runs,
                        )
                    };
                    let alignment = table
                        .alignments
                        .get(column)
                        .copied()
                        .unwrap_or(native_blocks::CellAlignment::Left);
                    let caret_x = selected.then(|| doc.byte_of(cursor)).and_then(|byte| {
                        cell_range
                            .contains(&byte)
                            .then_some(byte)
                            .or((byte == cell_range.end).then_some(byte))
                            .map(|byte| {
                                full_shaped.x_for_index((byte - cell_range.start).min(shown_len))
                            })
                    });
                    cell_paints.push((
                        column,
                        x,
                        cell_width,
                        cell_range,
                        shown_len,
                        projection,
                        full_shaped,
                        shaped,
                        inline_math,
                        wrap,
                        alignment,
                        caret_x,
                        media_spans,
                    ));
                }

                let row_px = row_px.ceil();
                let old_height =
                    cached_heights.map_or(default_row_px, |heights| heights.height(row_index));
                if (row_px - old_height).abs() > 0.01 {
                    let delta = row_px - old_height;
                    table_row_heights.push((row_index, row_px));
                    *wrap_delta += delta;
                    if row_index < anchor_row {
                        *viewport_wrap_delta += delta;
                    }
                }
                table_y += px(row_px);
                if y > grid_bottom || y + px(row_px) < bounds.top() {
                    continue;
                }
                let band = Bounds::new(point(px(text_left), y), size(px(body_width), px(row_px)))
                    .intersect(&table_clip);
                let row_bounds =
                    Bounds::new(point(table_left, y), size(px(table_width), px(row_px)))
                        .intersect(&band);
                surfaces.push(fill(row_bounds, background));
                if full_visual_selection {
                    quads.push(fill(row_bounds, selection_color));
                }
                let grid = palette.quote_border;
                let height = px(row_px);
                if style == table_chrome::TableStyle::Grid {
                    for edge in [table_left, table_left + px(table_width - 1.)] {
                        let rule =
                            Bounds::new(point(edge, y), size(px(1.), height)).intersect(&band);
                        if rule.size.width > px(0.) {
                            surfaces.push(fill(rule, grid));
                        }
                    }
                    surfaces.push(fill(
                        Bounds::new(
                            point(row_bounds.left(), y + height - px(1.)),
                            size(row_bounds.size.width, px(1.)),
                        ),
                        grid,
                    ));
                    if row_index == 0 {
                        surfaces.push(fill(
                            Bounds::new(
                                point(row_bounds.left(), y),
                                size(row_bounds.size.width, px(1.)),
                            ),
                            grid,
                        ));
                    }
                } else if row.header
                    && matches!(
                        style,
                        table_chrome::TableStyle::Striped | table_chrome::TableStyle::Minimal
                    )
                {
                    surfaces.push(fill(
                        Bounds::new(
                            point(row_bounds.left(), y + height - px(1.)),
                            size(row_bounds.size.width, px(1.)),
                        ),
                        grid,
                    ));
                }
                for (column, (x, cell_width, selected)) in screen_cells.into_iter().enumerate() {
                    let bounds =
                        Bounds::new(point(x, y), size(px(cell_width), px(row_px))).intersect(&band);
                    if bounds.size.width <= px(0.) {
                        continue;
                    }
                    if selected {
                        surfaces.push(fill(bounds, palette.selection));
                        surfaces.push(
                            fill(bounds, rgba(0x00000000))
                                .border_widths(px(1.5))
                                .border_color(palette.accent),
                        );
                    }
                    if column > 0
                        && style == table_chrome::TableStyle::Grid
                        && x >= band.left()
                        && x < band.right()
                    {
                        surfaces.push(fill(
                            Bounds::new(point(x, y), size(px(1.), px(row_px))),
                            grid,
                        ));
                    }
                }
                for (
                    column,
                    x,
                    cell_width,
                    cell_range,
                    shown_len,
                    projection,
                    full_shaped,
                    shaped,
                    inline_math,
                    wrap,
                    alignment,
                    caret_x,
                    media_spans,
                ) in cell_paints
                {
                    let text_width = px((cell_width - prose::TABLE_CELL_X * 2.).max(1.));
                    let width = inline_math
                        .as_ref()
                        .map_or(shaped.width(), |math| math.width);
                    let offset = if wrap.is_none() {
                        table_text_alignment(alignment, text_width, width)
                    } else {
                        px(0.)
                    };
                    let shift = caret_x.map_or(px(0.), |x| (x - text_width + px(2.)).max(px(0.)));
                    let text_origin = point(
                        x + px(prose::TABLE_CELL_X) + offset - shift,
                        y + px(prose::TABLE_CELL_Y),
                    );
                    let cell_bounds =
                        Bounds::new(point(x, y), size(px(cell_width), px(row_px))).intersect(&band);
                    if cell_bounds.size.width <= px(0.) {
                        continue;
                    }
                    let clip = Some(
                        Bounds::new(
                            point(x + px(prose::TABLE_CELL_X), y),
                            size(text_width, px(row_px)),
                        )
                        .intersect(&band),
                    );
                    let mut paint_text = |origin, shaped| {
                        surface_text.push(PreviewText {
                            clip,
                            origin,
                            shaped,
                            line_height: px(table_line_height),
                            align: TextAlign::Left,
                            align_width: None,
                        });
                    };
                    let row_shift = |row| {
                        wrap.as_ref().map_or(px(0.), |wrap| {
                            table_text_alignment(
                                alignment,
                                text_width,
                                table_wrap_width(wrap, &full_shaped, inline_math.as_ref(), row),
                            )
                        })
                    };
                    if let Some(wrap) = &wrap {
                        for (row, left, part) in &wrap.pieces {
                            paint_text(
                                point(
                                    text_origin.x + *left + row_shift(*row),
                                    text_origin.y + px(*row as f32 * table_line_height),
                                ),
                                part.clone(),
                            );
                        }
                    } else if let Some(math) = &inline_math {
                        for (_, left, part) in &math.pieces {
                            paint_text(point(text_origin.x + *left, text_origin.y), part.clone());
                        }
                    } else {
                        paint_text(text_origin, shaped);
                    }
                    if let Some(math) = &inline_math {
                        for (slot, script) in math.scripts() {
                            let row = wrap
                                .as_ref()
                                .map_or(0, |wrap| wrap.row_for_index(slot.display.start));
                            let left = slot.left
                                - wrap.as_ref().map_or(px(0.), |wrap| wrap.start(row).x)
                                + row_shift(row);
                            paint_text(
                                point(
                                    text_origin.x + left,
                                    text_origin.y
                                        + px(row as f32 * table_line_height)
                                        + script.top_offset,
                                ),
                                script.text.clone(),
                            );
                        }
                        for (span, width, height, media) in media_spans {
                            let display = projection
                                .as_ref()
                                .map_or(span.start, |p| p.display_index(span.start));
                            let row = wrap.as_ref().map_or(0, |wrap| wrap.row_for_index(display));
                            let left = math.x_for_index(&full_shaped, display)
                                - wrap.as_ref().map_or(px(0.), |wrap| wrap.start(row).x)
                                + row_shift(row);
                            let top = text_origin.y
                                + px(row as f32 * table_line_height)
                                + (px(table_line_height) - height) * 0.5;
                            let image_bounds =
                                Bounds::new(point(text_origin.x + left, top), size(width, height));
                            images.push(NativeImageQuad {
                                bounds: image_bounds,
                                image: media.image.clone(),
                                clip,
                                corner_radius: px(0.),
                                selected: full_visual_selection,
                            });
                            let source_range =
                                cell_range.start + span.start..cell_range.start + span.end;
                            if let Some(image) = line_block
                                .into_iter()
                                .flat_map(|parsed| parsed.inline_images.iter())
                                .find(|image| image.source_range == source_range)
                            {
                                inline_images.push(InlineImageHit {
                                    range: image.source_range.clone(),
                                    destination: image.image.destination.clone(),
                                    bounds: image_bounds,
                                    media: MediaBitmap {
                                        image: media.image.clone(),
                                        width: media.width,
                                        height: media.height,
                                    },
                                });
                            }
                        }
                    }
                    if let Some(caret_x) = caret_x
                        && (band.left()..band.right()).contains(&(text_origin.x + caret_x))
                    {
                        *table_caret_bounds = Some(Bounds::new(
                            point(text_origin.x + caret_x, text_origin.y),
                            size(px(2.), px(18.)),
                        ));
                    }
                    table_cells.push(TableCellHit {
                        block_id: block.block_id,
                        row: row_index,
                        column,
                        cell_range,
                        bounds: cell_bounds,
                        text_origin,
                        shaped: full_shaped,
                        inline_math,
                        wrap,
                        alignment,
                        text_width,
                        text_line_height: table_line_height,
                        projection,
                        shown_len,
                    });
                }
            }
            if table_y > painted_top && !widths.is_empty() {
                let painted = Bounds::new(
                    point(px(text_left), painted_top),
                    size(px(body_width), table_y - painted_top),
                )
                .intersect(&table_clip);
                if painted.size.height > px(0.) {
                    painted_tables.push(table_chrome::PaintedTable {
                        target,
                        bounds: painted,
                        scrollbar: strip.filter(|strip| strip.size.height > px(0.)),
                        widths,
                        scroll: horizontal,
                        can_resize: metadata.can_resize && editable && editor.composition.is_none(),
                    });
                }
            }
            if !table_row_heights.is_empty() {
                table_height_updates.push((block.block_id, table.row_count(), table_row_heights));
            }
        }
        native_blocks::VisualKind::Image
        | native_blocks::VisualKind::Math
        | native_blocks::VisualKind::Mermaid
        | native_blocks::VisualKind::PlantUml
        | native_blocks::VisualKind::Markmap => {
            if let Some(media) = block.media() {
                let available_width = if block.kind.is_diagram() {
                    body_width - 24.
                } else {
                    body_width
                };
                let (draw_w, draw_h) = block
                    .displayed_media_size(editor.typography.size, available_width)
                    .unwrap_or((1., 1.));
                let is_image = block.kind == native_blocks::VisualKind::Image;
                let x = px(if is_image {
                    text_left
                } else {
                    text_left + (body_width - draw_w) * 0.5
                });
                let y = surface_top + (px(body_height) - px(draw_h)) * 0.5;
                let mut image_bounds = Bounds::new(point(x, y), size(px(draw_w), px(draw_h)));
                let mut resizing = false;
                if editable
                    && editor.native_previews_enabled()
                    && editor.composition.is_none()
                    && let Some(indexed) = editor.blocks.block(block.block_id)
                    && let blocks::BlockPayload::Image { image } = &indexed.payload
                    && let Some(width_source) = &image.width_source
                    && let Some((limit, aspect)) = block.image_resize_limits(body_width)
                {
                    let max_width = limit
                        .min(f32::from(bounds.bottom() - y) / aspect)
                        .min(image_resize::MAX_WIDTH)
                        .floor();
                    if max_width >= 1. {
                        let target = image_resize::Target {
                            block: block.block_id,
                            revision: editor.revision,
                            block_start: indexed.source_range.start,
                            width: width_source.clone(),
                        };
                        if let Some(width) = editor
                            .native_image_resize
                            .as_ref()
                            .filter(|resize| resize.target == target)
                            .and_then(|resize| resize.preview_width(max_width))
                        {
                            // Paint the bitmap already used by
                            // this block. The document and media
                            // layout stay fixed until release.
                            image_bounds = Bounds::new(
                                point(x, y),
                                size(px(width), px((width * aspect).max(1.))),
                            );
                            resizing = true;
                        }
                        image_grips.push(image_resize::Grip {
                            target,
                            image: image_bounds,
                            clip: bounds,
                            viewport: window.viewport_size(),
                            max_width,
                            aspect,
                        });
                    }
                }
                if let Some(source) = block.image_source() {
                    let mut range = block.source_range.clone();
                    let markup =
                        doc.text_between(doc.pos_of_byte(range.start), doc.pos_of_byte(range.end));
                    range.end = range.start + markup.trim_end_matches(['\r', '\n']).len();
                    if block.lines.len() == 1
                        && editor
                            .blocks
                            .block(block.block_id)
                            .is_some_and(|block| block.parent.is_some())
                        && let Some(start) = markup
                            .find("![")
                            .or_else(|| markup.to_ascii_lowercase().find("<img"))
                    {
                        range.start += start;
                    }
                    block_images.push(NativeImageHit {
                        source: source.to_owned().into(),
                        range,
                        bounds: image_bounds,
                        media: Some(media.clone()),
                        block: true,
                    });
                }
                if block.kind == native_blocks::VisualKind::Math {
                    let raw = doc.text_between(
                        doc.pos_of_byte(block.source_range.start),
                        doc.pos_of_byte(block.source_range.end),
                    );
                    if let Some(open) = raw.find("$$")
                        && let Some(close) = raw.rfind("$$").filter(|&close| close > open)
                    {
                        inline_maths.push(InlineMathHit {
                            source_range: (block.source_range.start + open)
                                ..(block.source_range.start + close + 2),
                            bounds: image_bounds,
                        });
                    }
                }
                let image_quad = NativeImageQuad {
                    bounds: image_bounds,
                    image: media.image.clone(),
                    clip: None,
                    corner_radius: px(if is_image {
                        prose::BLOCK_IMAGE_RADIUS
                    } else {
                        0.
                    }),
                    selected: full_visual_selection,
                };
                if resizing {
                    *resize_preview = Some(image_quad);
                } else {
                    images.push(image_quad);
                }
                if let Some((text, line_height)) = caption {
                    image_captions.push(ImageCaption {
                        origin: point(
                            px(text_left) + (px(body_width) - text.width()) / 2.,
                            surface_top + px(body_height + 4.),
                        ),
                        line_height,
                        text,
                    });
                }
            } else {
                let label = match block.kind {
                    native_blocks::VisualKind::Mermaid
                    | native_blocks::VisualKind::PlantUml
                    | native_blocks::VisualKind::Markmap => {
                        trf!("正在绘制 {name}…", "Rendering {name}…", name = block.label)
                    }
                    native_blocks::VisualKind::Math => {
                        tr!("正在排版公式…", "Typesetting formula…").into()
                    }
                    native_blocks::VisualKind::Image => {
                        trf!(
                            "正在载入图片：{name}",
                            "Loading image: {name}",
                            name = block.label
                        )
                    }
                    native_blocks::VisualKind::Table | native_blocks::VisualKind::Metadata => {
                        unreachable!()
                    }
                };
                let run = TextRun {
                    len: label.len(),
                    font: base_font.clone(),
                    color: palette.secondary,
                    background_color: None,
                    underline: None,
                    strikethrough: None,
                };
                surface_text.push(PreviewText {
                    clip: None,
                    origin: point(px(text_left + 8.), surface_top + px(8.)),
                    shaped: window.text_system().shape_line(
                        SharedString::from(label),
                        px((editor.typography.size * 0.82).max(10.)),
                        &[run],
                        None,
                    ),
                    line_height: px(20.),
                    align: TextAlign::Left,
                    align_width: None,
                });
            }
        }
    }
}

/// The frame values shared by every projected row.
pub(super) struct RowProjectionInput<'a, 'b> {
    pub(super) render_line: usize,
    pub(super) render_top: f32,
    pub(super) render_height: f32,
    pub(super) doc: &'a LineDoc,
    pub(super) editor: &'a Editor,
    pub(super) window: &'b mut Window,
    pub(super) cx: &'b App,
    pub(super) bounds: Bounds<Pixels>,
    pub(super) palette: DocumentPalette,
    pub(super) base_font: &'b Font,
    pub(super) font_size: Pixels,
    pub(super) base_color: gpui::Hsla,
    pub(super) visual: bool,
    pub(super) mode: Mode,
    pub(super) editable: bool,
    pub(super) focused: bool,
    pub(super) edit_cursor_byte: usize,
    pub(super) edit_selection: Option<(usize, usize)>,
    pub(super) marked: &'b Option<Range<usize>>,
    pub(super) strike_caret: Option<usize>,
    pub(super) has_selection: bool,
    pub(super) cursor: Pos,
    pub(super) full_visual_selection: bool,
    pub(super) trailing_top: Option<f32>,
    pub(super) row_h: f32,
    pub(super) scroll_x: f32,
    pub(super) text_left: f32,
    pub(super) text_width: f32,
    pub(super) active_visuals: [Option<blocks::BlockId>; 2],
    pub(super) surfaces: &'b mut Vec<PaintQuad>,
    pub(super) surface_text: &'b mut Vec<PreviewText>,
    pub(super) hidden_backspace: &'b mut Option<HiddenBackspace>,
    pub(super) code_cards: &'b mut Vec<code_card::Buttons>,
    pub(super) wrap_updates: &'b mut Vec<(usize, f32)>,
    pub(super) wrap_delta: &'b mut f32,
    pub(super) viewport_wrap_delta: &'b mut f32,
}

/// Project one source line into the display text, inline styles, media and
/// wrap geometry the paint phase consumes.
pub(super) struct RowProjection<'a> {
    pub(super) line: usize,
    pub(super) preview_surface: Option<&'a native_blocks::VisualBlock>,
    pub(super) collapsed_surface: bool,
    pub(super) shown_len: usize,
    pub(super) line_start: usize,
    pub(super) line_end: usize,
    pub(super) top: f32,
    pub(super) row_height: f32,
    pub(super) task_toggle: Option<rich_policy::TaskToggle>,
    pub(super) task_body_start: Option<usize>,
    pub(super) projected_list_prefix: Option<NativeListPrefix>,
    pub(super) quote_depth: usize,
    pub(super) quote_step: f32,
    pub(super) continuation_inset: f32,
    pub(super) callout_inset: f32,
    pub(super) task_inset: f32,
    pub(super) folded_callout: Option<&'a callout::Callout>,
    pub(super) row_inset: f32,
    pub(super) text_left: f32,
    pub(super) text_width: f32,
    pub(super) revealed: Vec<Range<usize>>,
    pub(super) prose_links: Vec<native_links::Link>,
    pub(super) script_projection: Option<html_scripts::LineProjection>,
    pub(super) inline_previews: Vec<(Range<usize>, Range<usize>, bool, MediaBitmap)>,
    pub(super) image_previews: Vec<(
        Range<usize>,
        &'a blocks::InlineImageSpan,
        &'a MediaBitmap,
        Pixels,
        Pixels,
    )>,
    pub(super) shaped: ShapedLine,
    pub(super) inline_math: Option<InlineMathLine>,
    pub(super) wrap: Option<native_wrap::NativeWrap>,
    pub(super) bidi_caret: Option<Arc<native_wrap::BidiCaretLayout>>,
    pub(super) wraps_prose: bool,
    pub(super) scroll_x: f32,
    pub(super) text_height: f32,
    pub(super) caret_height: f32,
    pub(super) caption: Option<(WrappedLine, Pixels)>,
    pub(super) extra: f32,
    pub(super) disclosure: Option<&'a Disclosure>,
    pub(super) line_block: Option<&'a blocks::Block>,
}

/// Render-row geometry shared with the paint phase.
#[derive(Clone, Copy)]
pub(super) struct RenderRow {
    pub(super) line: usize,
    pub(super) top: f32,
    pub(super) height: f32,
}

pub(super) fn project_row<'a, 'b>(input: RowProjectionInput<'a, 'b>) -> RowProjection<'a> {
    let RowProjectionInput {
        render_line,
        render_top,
        render_height,
        doc,
        editor,
        window,
        cx,
        bounds,
        palette,
        base_font,
        font_size,
        base_color,
        visual,
        mode,
        editable,
        focused,
        edit_cursor_byte,
        edit_selection,
        marked,
        strike_caret,
        has_selection,
        cursor,
        full_visual_selection,
        trailing_top,
        row_h,
        scroll_x,
        text_left,
        text_width,
        active_visuals,
        surfaces,
        surface_text,
        hidden_backspace,
        code_cards,
        wrap_updates,
        wrap_delta,
        viewport_wrap_delta,
    } = input;
    let line = render_line;

    let measured_height = render_height.max(1.);
    let text = doc.line(line);
    let visual_block = if visual && editor.native_previews_enabled() {
        editor.native_blocks.visual_for_line(&editor.blocks, line)
    } else {
        None
    };
    let preview_surface = visual_block
        .filter(|block| block.lines.start == line && block.should_collapse(active_visuals));
    let collapsed_surface = preview_surface.is_some();
    let shown_len = if collapsed_surface {
        0
    } else {
        editor.shown_line_len(text)
    };
    let shown = &text[..shown_len];
    let line_start = doc.line_byte_start(line);
    let line_end = line_start + text.len();
    let top = render_top + *wrap_delta;
    let has_image_caption = preview_surface.is_some_and(|block| block.image_caption().is_some());
    let previous_extra = if visual && (!collapsed_surface || has_image_caption) {
        editor.native_blocks.wrap_height(line)
    } else {
        0.
    };
    let row_height = (measured_height - previous_extra).max(1.);
    let task_toggle = if visual && !collapsed_surface {
        native_task_toggle_at(doc, &editor.blocks, line).filter(|toggle| {
            toggle.marker_range.start >= line_start
                && toggle.marker_range.end <= line_start + shown_len
        })
    } else {
        None
    };
    let list_prefix = if visual && !collapsed_surface && task_toggle.is_none() {
        native_list_prefix_at(doc, &editor.blocks, line)
    } else {
        None
    };
    // Reveal on caret: only a caret inside the
    // source marker reveals it. Body carets and selections keep the
    // projected marker.
    let reveal_list_prefix = list_prefix.is_some_and(|prefix| {
        focused
            && edit_cursor_byte >= line_start
            && edit_cursor_byte < line_start + prefix.prefix_len
    });
    let projected_list_prefix = list_prefix.filter(|_| !reveal_list_prefix);
    let hidden_list_prefix = projected_list_prefix
        .filter(|prefix| prefix.number.is_none() && !prefix.continuation)
        .map(|prefix| prefix.indent..prefix.prefix_len);
    let line_block = visual.then(|| editor.blocks.block_at_line(line)).flatten();
    let preserve_source_range = |range: &Range<usize>| {
        (focused && range.contains(&edit_cursor_byte))
            || edit_selection.is_some_and(|(a, b)| a < range.end && b > range.start)
            || marked
                .as_ref()
                .is_some_and(|marked| marked.start < range.end && marked.end > range.start)
    };
    let preserve = |range: &Range<usize>| {
        preserve_source_range(&(line_start + range.start..line_start + range.end))
    };
    let source_heading = line_block.is_some_and(|block| {
        if !matches!(block.kind, blocks::BlockKind::Heading(_)) {
            return false;
        }
        let start = doc.line_byte_start(block.lines.start);
        let last = block.lines.end - 1;
        let end = doc.line_byte_start(last) + doc.line(last).len();
        preserve_source_range(&(start..end)) || (focused && edit_cursor_byte == end)
    });
    let projected_list_prefix = projected_list_prefix.filter(|_| !source_heading);
    let hidden_list_prefix = hidden_list_prefix.filter(|_| !source_heading);
    let shown_end = line_start + shown_len;
    let line_local = |range: &Range<usize>| native_links::overlap(&(line_start..shown_end), range);
    let media_active = |range: &Range<usize>| {
        (focused && range.start < edit_cursor_byte && edit_cursor_byte < range.end)
            || edit_selection.is_some_and(|(start, end)| start < range.end && end > range.start)
            || marked
                .as_ref()
                .is_some_and(|marked| marked.start < range.end && marked.end > range.start)
    };
    let source_active = preserve(&(0..shown_len.saturating_add(1)));
    let quote_depth = if visual {
        native_markup::quote_depth(&editor.blocks, line)
    } else {
        0
    };
    let quote_prefixes: Vec<_> = native_markup::quote_prefixes(shown)
        .into_iter()
        .take(quote_depth)
        .collect();
    // Reading advances 12 pixels for each quote border and its gap.
    let quote_step = (text_width / 2. / quote_depth.max(1) as f32).min(12.);
    let quote_inset = quote_step * quote_depth as f32;
    let continuation_inset = projected_list_prefix
        .filter(|prefix| prefix.continuation)
        .map_or(0., |prefix| {
            let layout_prefix =
                native_list_item_display_prefix(doc, &editor.blocks, prefix.item_line);
            let run = TextRun {
                len: layout_prefix.len(),
                font: base_font.clone(),
                color: palette.body,
                ..TextRun::default()
            };
            let width = window
                .text_system()
                .shape_line(SharedString::from(layout_prefix), font_size, &[run], None)
                .width();
            f32::from(width).min((text_width - quote_inset) / 2.)
        });
    let task_body_start = task_toggle.as_ref().map(|task| {
        let end = task.marker_range.end - line_start;
        end + shown[end..].len() - shown[end..].trim_start_matches([' ', '\t']).len()
    });
    let task_inset =
        task_body_start.map_or(0., |_| prose::task_label_inset(editor.typography.size));
    let folded_callout = (visual && !collapsed_surface)
        .then(|| editor.blocks.foldable_callout(line))
        .flatten()
        .filter(|callout| callout.marker.end <= shown_len);
    let callout_inset = folded_callout.map_or(0., |_| 22.);
    let row_inset = quote_inset + continuation_inset + task_inset + callout_inset;
    let text_left = text_left + row_inset;
    let text_width = (text_width - row_inset).max(1.);
    let quote_end = quote_prefixes.last().map_or(0, |range| range.end);
    let alert = (quote_depth > 0)
        .then(|| {
            editor
                .blocks
                .kind_at_line(line, |kind| kind == blocks::BlockKind::BlockQuote)
        })
        .flatten()
        .and_then(|block| {
            let blocks::BlockPayload::Alert(kind) = block.payload else {
                return None;
            };
            (block.lines.start == line).then(|| {
                let label = native_markup::alert_label(kind);
                let start = shown[quote_end..]
                    .find("[!")
                    .map_or(quote_end, |at| quote_end + at);
                let end = shown[start..].find(']').map_or(start, |at| start + at + 1);
                (start..end, label)
            })
        })
        .filter(|(range, _)| !range.is_empty() && !preserve(range));
    let mut document_labels = Vec::new();
    if let Some(callout) = folded_callout {
        if !source_active {
            let suffix = shown[callout.marker.end..].trim_end_matches('\r');
            let label = callout::label(callout.kind);
            let label = if suffix.is_empty() {
                label.to_owned()
            } else {
                format!("{label} ")
            };
            document_labels.push((callout.marker.clone(), label));
        }
    } else if let Some((range, label)) = alert.filter(|_| !source_active) {
        document_labels.push((range, label.to_owned()));
    }
    let disclosure = visual
        .then(|| editor.folds.disclosure_summary(line))
        .flatten();
    let heading = visual
        .then(|| native_blocks::heading_at_line(&editor.blocks, line))
        .flatten();
    let heading_start = list_prefix
        .as_ref()
        .map_or(quote_end, |prefix| prefix.prefix_len)
        .max(quote_end);
    let heading_prefix = heading
        .filter(|_| line_block.is_some_and(|block| line == block.lines.start))
        .and_then(|_| native_markup::heading_prefix(shown, heading_start));
    let heading_suffix = heading_prefix
        .as_ref()
        .and_then(|prefix| native_markup::heading_suffix(shown, prefix));
    // A setext heading's text row has no ATX prefix, but its trailing
    // attribute block is still hidden metadata.
    let setext_attribute_suffix = heading
        .filter(|_| {
            line_block.is_some_and(|block| {
                matches!(block.kind, blocks::BlockKind::Heading(_))
                    && block.lines.len() > 1
                    && line == block.lines.start
            })
        })
        .and_then(|_| native_markup::heading_attribute_suffix(shown, heading_start));
    let setext_underline = visual
        && line_block.is_some_and(|block| {
            matches!(block.kind, blocks::BlockKind::Heading(_))
                && block.lines.start != line
                && block.lines.end == line + 1
        });
    let code_block = line_block.filter(|block| {
        visual
            && !collapsed_surface
            && matches!(
                block.kind,
                blocks::BlockKind::FencedCode | blocks::BlockKind::IndentedCode
            )
    });
    let mut hidden = Vec::new();
    let mut inline_styles = Vec::new();
    let mut revealed = Vec::new();
    let mut backspace_pair = None;
    let mut prose_links = Vec::new();
    let mut code_header = None;
    let displayed_heading = heading.filter(|_| !source_heading);
    let source_summary = (disclosure.is_some() || folded_callout.is_some()) && source_active;
    if source_heading || source_summary {
        revealed.push(0..shown_len);
    }
    if let Some(details) = disclosure.filter(|_| !source_summary) {
        if details.title.is_empty() || details.title.start >= shown_len {
            document_labels.push((0..shown_len, tr!("详情", "Details").to_owned()));
        } else {
            hidden.push(0..details.title.start);
            let end = details.title.end.min(shown_len);
            if end < shown_len {
                hidden.push(end..shown_len);
            }
        }
    }
    if let Some(block) = code_block {
        // The fence syntax belongs to the source while editing the
        // block; outside it the opener becomes the language label.
        let active_code = (focused
            && !full_visual_selection
            && trailing_top.is_none()
            && block.contains_line(cursor.line))
            || edit_selection.is_some_and(|(start, end)| {
                block.source_range.start < end && block.source_range.end > start
            });
        let first = line == block.lines.start;
        let last = line + 1 == block.lines.end;
        let bracket = block.kind == blocks::BlockKind::FencedCode
            && (first || (last && native_fence_closes(doc.line(block.lines.start), text)));
        if !active_code && bracket {
            hidden.push(0..shown_len);
        }
        if first
            && mode == Mode::Rich
            && editable
            && editor.composition.is_none()
            && let blocks::BlockPayload::FencedCode { info } = &block.payload
        {
            let language = info
                .split_ascii_whitespace()
                .next()
                .filter(|token| !code_card::has_attributes(token));
            code_header = Some((
                code_card::Target {
                    block: block.id,
                    header_line: line,
                    revision: editor.revision,
                },
                language,
            ));
        }
    }
    if visual
        && !collapsed_surface
        && !source_active
        && line_block.is_some_and(|block| block.kind == blocks::BlockKind::Rule)
    {
        hidden.push(quote_end..shown_len);
        surfaces.push(fill(
            Bounds::new(
                point(
                    px(text_left),
                    bounds.top() + px(PAD_Y + top + (row_height - 1.) * 0.5),
                ),
                size(px(text_width), px(1.)),
            ),
            palette.rule,
        ));
    }
    if visual
        && !collapsed_surface
        && !line_block
            .is_some_and(|block| block.kind.is_code() || block.kind == blocks::BlockKind::Metadata)
    {
        for range in &quote_prefixes {
            if !source_heading && !source_summary && !preserve(range) {
                hidden.push(range.clone());
            }
        }
        if let Some(callout) = folded_callout
            && !source_summary
            && callout.last_quote_prefix.end > quote_end
            && !preserve(&callout.last_quote_prefix)
        {
            hidden.push(callout.last_quote_prefix.clone());
        }
        if let Some(prefix) = projected_list_prefix.filter(|prefix| prefix.continuation)
            && quote_end < prefix.prefix_len
            && prefix.prefix_len <= shown_len
        {
            hidden.push(quote_end..prefix.prefix_len);
        }
        if !source_heading {
            hidden.extend(heading_prefix);
            hidden.extend(heading_suffix.filter(|suffix| !preserve(suffix)));
            hidden.extend(setext_attribute_suffix.filter(|suffix| !preserve(suffix)));
        }
        if setext_underline && !source_heading {
            hidden.push(quote_end..shown_len);
        }
        if let Some(body_start) = task_body_start {
            hidden.push(0..body_start);
        }
        if !source_active
            && editor.html_image_preview_enabled.get()
            && native_markup::is_empty_anchor(shown)
        {
            hidden.push(0..shown_len);
        } else {
            let caret = strike_caret.and_then(|caret| caret.checked_sub(line_start));
            let render_html = editor.html_image_preview_enabled.get()
                && !line_block.is_some_and(|block| block.kind == blocks::BlockKind::Html);
            if edit_selection.is_some() || caret.is_some_and(|caret| caret <= shown_len) {
                revealed.extend(html_scripts::revealed_scripts(
                    shown,
                    render_html,
                    |range| preserve(range) || caret == Some(range.end),
                ));
            }
            let external_markup = || editor.blocks.inline_markup(line_start, shown_end);
            for span in external_markup() {
                if (preserve_source_range(&span.source_range)
                    || (span.style == native_markup::InlineStyle::Strike
                        && native_markup::strike_at_caret(&span.source_range, strike_caret)))
                    && let Some(range) = line_local(&span.source_range)
                {
                    revealed.push(range);
                }
            }
            for (range, _) in editor.blocks.document_markup(line_start, shown_end) {
                if preserve_source_range(range) {
                    revealed.extend(line_local(range));
                }
            }
            if let Some(block) = line_block {
                let first_math = block
                    .inline_maths
                    .partition_point(|span| span.source_range.end <= line_start);
                let first_image = block
                    .inline_images
                    .partition_point(|span| span.source_range.end <= line_start);
                revealed.extend(
                    block.inline_maths[first_math..]
                        .iter()
                        .map(|span| &span.source_range)
                        .chain(
                            block.inline_images[first_image..]
                                .iter()
                                .map(|span| &span.source_range),
                        )
                        .filter(|span| span.start < shown_end && media_active(span))
                        .filter_map(line_local),
                );
            }
            let link_protected = if editor.native_previews_enabled()
                && !line_block.is_some_and(|block| {
                    matches!(
                        block.kind,
                        blocks::BlockKind::Html
                            | blocks::BlockKind::DisplayMath
                            | blocks::BlockKind::Image
                    )
                })
                && shown_len == text.len()
                && native_links::has_candidates(shown)
            {
                let line_range = line_start..line_end;
                let mut protected = editor
                    .blocks
                    .document_markup(line_start, line_end)
                    .map(|(range, _)| range.start - line_start..range.end - line_start)
                    .collect::<Vec<_>>();
                protected.extend(
                    editor
                        .blocks
                        .link_literals(line_start, line_end)
                        .filter_map(|span| native_links::overlap(&line_range, span)),
                );
                if let Some(block) = line_block {
                    let math = &block.inline_maths;
                    let images = &block.inline_images;
                    let first_math =
                        math.partition_point(|span| span.source_range.end <= line_start);
                    let first_image =
                        images.partition_point(|span| span.source_range.end <= line_start);
                    protected.extend(
                        math[first_math..]
                            .iter()
                            .map(|span| &span.source_range)
                            .take_while(|span| span.start < line_end)
                            .chain(
                                images[first_image..]
                                    .iter()
                                    .map(|span| &span.source_range)
                                    .take_while(|span| span.start < line_end),
                            )
                            .filter_map(|span| native_links::overlap(&line_range, span)),
                    );
                }
                Some(protected)
            } else {
                None
            };
            let projection = native_markup::line_projection(
                shown,
                preserve,
                caret,
                render_html,
                link_protected,
                revealed,
            );
            prose_links = projection.links;
            hidden.extend(projection.hidden);
            inline_styles = projection.styles;
            backspace_pair = projection.backspace_pair;
            revealed = projection.revealed;
            for span in external_markup() {
                if line_local(&span.source_range)
                    .is_some_and(|range| native_markup::overlaps_revealed(&range, &revealed))
                {
                    continue;
                }
                if let Some(range) = line_local(&span.style_range) {
                    inline_styles.push((range, span.style));
                }
                hidden.extend(span.hidden.iter().filter_map(line_local));
            }
        }
        use blocks::DocumentMarkup;
        for (range, markup) in editor
            .blocks
            .document_markup(line_start, line_start + shown_len)
        {
            let local = range.start - line_start..range.end - line_start;
            if native_markup::overlaps_revealed(&local, &revealed) {
                continue;
            }
            match markup {
                DocumentMarkup::FootnoteReference { number, .. } => {
                    let label = number
                        .to_string()
                        .chars()
                        .filter_map(|ch| {
                            inline_script::script_char(inline_script::InlineScript::Sup, ch)
                        })
                        .collect::<String>();
                    document_labels.push((local, label));
                }
                DocumentMarkup::FootnoteDefinition(label) => {
                    let number = editor.blocks.footnote_number(label);
                    document_labels.push((local, format!("{number}.")));
                }
                DocumentMarkup::ReferenceLink(_) => {
                    if let Some(close) = native_markup::label_end(&shown[local.clone()]) {
                        hidden.push(local.start..local.start + 1);
                        hidden.push(local.start + close..local.end);
                    }
                }
                DocumentMarkup::ReferenceDefinition => hidden.push(local),
            }
        }
    }
    let code_spans = visual
        .then(|| editor.native_code_spans_for_line(line))
        .flatten()
        .or_else(|| code_block.map(|_| &[][..]));
    let code_literal = line_block.is_some_and(|block| block.kind.is_code()) || code_spans.is_some();
    let line_math = line_block.map_or(&[][..], |block| block.inline_maths.as_slice());
    let first_math = line_math.partition_point(|span| span.source_range.end <= line_start);
    let math_spans = line_math[first_math..]
        .iter()
        .take_while(|span| span.source_range.start < shown_end);
    let inline_media_is_source = |range: &Range<usize>| {
        media_active(range)
            || line_local(range)
                .is_some_and(|range| native_markup::overlaps_revealed(&range, &revealed))
    };
    if visual && visual_block.is_none() {
        for span in math_spans.clone() {
            let range = &span.source_range;
            if range.start >= line_start && range.end <= line_end {
                continue;
            }
            let local =
                range.start.saturating_sub(line_start)..range.end.min(shown_end) - line_start;
            // Markdown-looking content inside a cross-line formula belongs to TeX.
            hidden.retain(|marker| marker.start >= local.end || marker.end <= local.start);
            inline_styles
                .retain(|(styled, _)| styled.start >= local.end || styled.end <= local.start);
            // The preview is anchored to its first source row. Hide only the
            // TeX on later rows and leave adjacent prose in those rows editable.
            if range.start < line_start
                && !inline_media_is_source(range)
                && editor.native_blocks.inline_math(&span.latex).is_some()
            {
                hidden.push(local);
            }
        }
    }
    let inline_media_ranges: Vec<Range<usize>> = line_block
        .map(|block| {
            math_spans
                .clone()
                .map(|span| &span.source_range)
                .chain(block.inline_images.iter().map(|span| &span.source_range))
                .filter(|span| span.start < shown_end && span.end > line_start)
                .cloned()
                .collect()
        })
        .unwrap_or_default();
    let script_projection = (visual
        && editor.native_previews_enabled()
        && visual_block.is_none()
        && !line_block.is_some_and(|block| {
            matches!(
                block.kind,
                blocks::BlockKind::Html | blocks::BlockKind::Metadata
            )
        })
        && !collapsed_surface)
        .then(|| {
            html_scripts::project_line(
                shown,
                line_start,
                if focused {
                    edit_cursor_byte
                } else {
                    usize::MAX
                },
                edit_selection,
                editor.html_image_preview_enabled.get(),
                code_literal,
                inline_media_ranges
                    .iter()
                    .cloned()
                    .chain(editor.blocks.link_literals(line_start, shown_end).cloned())
                    .chain(
                        revealed
                            .iter()
                            .map(|range| line_start + range.start..line_start + range.end),
                    )
                    .chain(marked.as_ref().and_then(|range| {
                        line_local(range).map(|part| line_start + part.start..line_start + part.end)
                    })),
            )
        })
        .flatten();
    let script_projection = match script_projection {
        Some(projection) => Some(projection.omitting(shown, hidden)),
        None => html_scripts::project_with_hidden(shown, hidden),
    };
    let script_projection = match projected_list_prefix {
        Some(prefix) if !prefix.continuation && prefix.prefix_len <= shown_len => {
            if let Some(number) = prefix.number {
                Some(html_scripts::project_with_label(
                    shown,
                    script_projection,
                    prefix.indent..prefix.prefix_len,
                    &format!("{number}. "),
                ))
            } else {
                script_projection
            }
        }
        _ => script_projection,
    };
    let script_projection =
        document_labels
            .into_iter()
            .fold(script_projection, |projection, (range, label)| {
                Some(html_scripts::project_with_label(
                    shown, projection, range, &label,
                ))
            });
    let mut display = script_projection.as_ref().map_or_else(
        || shown.to_owned(),
        |projection| projection.display().to_owned(),
    );
    let display_index = |source_local: usize| {
        script_projection
            .as_ref()
            .map_or(source_local.min(shown_len), |projection| {
                projection.display_index(source_local.min(shown_len))
            })
    };
    let mut inline_previews = Vec::new();
    let mut image_previews = Vec::new();
    if visual
        && editor.native_previews_enabled()
        && visual_block.is_none()
        && let Some(block) = line_block
    {
        for span in math_spans {
            if span.source_range.start < line_start
                || (span.source_range.end <= line_end && span.source_range.end > shown_end)
                || inline_media_is_source(&span.source_range)
            {
                continue;
            }
            let Some(media) = editor.native_blocks.inline_math(&span.latex).cloned() else {
                // Keep the exact Markdown visible until the raster is ready.
                continue;
            };
            inline_previews.push((
                span.source_range.start - line_start
                    ..span.source_range.end.min(shown_end) - line_start,
                span.source_range.clone(),
                span.display,
                media,
            ));
        }
        let first = block
            .inline_images
            .partition_point(|image| image.source_range.start < line_start);
        for span in block.inline_images[first..]
            .iter()
            .take_while(|image| image.source_range.start < line_end)
        {
            let range = span.source_range.clone();
            if range.end > line_start + shown_len || inline_media_is_source(&range) {
                continue;
            }
            if let Some(media) = editor.native_blocks.inline_image(&span.image.destination) {
                let (width, height) = native_blocks::inline_image_display_size(
                    media,
                    span.image.width,
                    text_width,
                    160.,
                );
                image_previews.push((
                    (range.start - line_start)..(range.end - line_start),
                    span,
                    media,
                    px(width),
                    px(height),
                ));
            }
        }
        if !inline_previews.is_empty() || !image_previews.is_empty() {
            display = mask_inline_math_previews(
                &display,
                &display_index,
                inline_previews
                    .iter()
                    .map(|(local, ..)| local.clone())
                    .chain(image_previews.iter().map(|(local, ..)| local.clone())),
            );
        }
    }

    if editor.native_previews_enabled()
        && focused
        && !has_selection
        && editor.composition.is_none()
        && line == cursor.line
        && shown_len == text.len()
        && let Some(pair) = backspace_pair
    {
        *hidden_backspace = HiddenBackspace::from_display(
            editor.revision,
            cursor,
            line_start,
            shown,
            &display,
            display_index,
            pair,
        );
    }

    let checked_task_body = task_body_start.filter(|_| {
        task_toggle
            .as_ref()
            .is_some_and(|toggle| !toggle.checked_after)
    });
    let row_font = if displayed_heading.is_some() || (disclosure.is_some() && !source_summary) {
        base_font.clone().bold()
    } else if code_literal {
        mono_font()
    } else {
        base_font.clone()
    };
    let line_color = if quote_depth > 0 {
        palette.quote_text
    } else {
        text_color(mode, text, base_color, palette)
    };
    let source_runs =
        if visual && !line_block.is_some_and(|block| block.kind == blocks::BlockKind::Metadata) {
            visual_runs(VisualRunInput {
                shown,
                font: row_font.clone(),
                color: line_color,
                palette,
                checked_task_body,
                hidden_list_prefix: hidden_list_prefix.clone(),
                code_spans,
                inline_styles: &inline_styles,
            })
        } else {
            vec![TextRun {
                len: shown.len(),
                font: base_font.clone(),
                color: line_color,
                ..TextRun::default()
            }]
        };
    let runs = remap_text_runs_for_projection(
        source_runs,
        script_projection.as_ref(),
        shown_len,
        display.len(),
    );
    // Mark the exact display bytes after Markdown projections have
    // hidden delimiters and remapped inline styles. A composition may
    // start or end inside a style run or span several visual rows.
    let display_marked = marked.as_ref().and_then(|range| {
        let start = range.start.max(line_start);
        let end = range.end.min(line_start + shown_len);
        (start < end).then(|| display_index(start - line_start)..display_index(end - line_start))
    });
    let runs = underline_composition(runs, display_marked);
    let line_font_size = displayed_heading.map_or(font_size, |level| {
        px(editor.typography.size * prose::heading_scale(level))
    });
    let base_text_height = if displayed_heading.is_some() {
        f32::from(line_font_size) * prose::HEADING_LINE_RATIO
    } else {
        row_h
    }
    .min(row_height);
    let shaped =
        window
            .text_system()
            .shape_line(SharedString::from(display), line_font_size, &runs, None);
    let media_slots = inline_previews
        .iter()
        .map(|(local, _, display, media)| {
            let width = if *display {
                // The centered raster owns this row's formula geometry.
                // Skip painting and wrapping the masked source spaces.
                0.
            } else {
                native_blocks::inline_math_display_size(media, editor.typography.size, text_width).0
            };
            (
                display_index(local.start)..display_index(local.end),
                px(width),
            )
        })
        .chain(image_previews.iter().map(|(local, _, _, width, _)| {
            (display_index(local.start)..display_index(local.end), *width)
        }));
    let scripts = script_projection
        .as_ref()
        .map_or_else(Vec::new, |projection| {
            projection.shape_scripts(&shaped, &runs, px(text_width), window)
        });
    let inline_math = InlineMathLine::new(&shaped, media_slots, scripts);
    let prose = visual && !collapsed_surface && !code_literal;
    let bidi_text = mode == Mode::Rich
        && editable
        && !collapsed_surface
        && inline_math.is_none()
        && shown_len == text.len()
        && !shaped.text.is_ascii()
        && zorite_markdown::syntax::contains_rtl(&shaped.text);
    let wrap = if bidi_text {
        native_wrap::NativeWrap::bidi(&shaped, px(text_width), window, cx, line_font_size, &runs)
    } else if mode == Mode::Source || (visual && !collapsed_surface && code_literal) {
        native_wrap::NativeWrap::source(&shaped, px(text_width), window, cx, line_font_size, &runs)
    } else if prose {
        let body = task_toggle
            .as_ref()
            .map(|task| task.marker_range.end - line_start)
            .or_else(|| {
                projected_list_prefix
                    .filter(|list| !list.continuation)
                    .map(|list| list.prefix_len)
            });
        let hanging = body.map_or(px(0.), |body| shaped.x_for_index(display_index(body)));
        native_wrap::NativeWrap::with_hanging(
            &shaped,
            inline_math.as_ref(),
            px(text_width),
            hanging,
        )
    } else {
        None
    };
    let bidi_caret = bidi_text
        .then(|| native_wrap::BidiCaretLayout::new(&shaped, wrap.as_ref()))
        .flatten()
        .map(Arc::new);
    let wraps_prose = mode == Mode::Source
        || (visual && !collapsed_surface && code_literal)
        || prose
            && (wrap.is_some()
                || inline_math
                    .as_ref()
                    .map_or(shaped.width(), |math| math.width)
                    <= px(text_width));
    let scroll_x = if wraps_prose { 0. } else { scroll_x };
    let text_height = if wrap.is_some() {
        row_height
    } else {
        base_text_height
    };
    // Painting decides whether a row visually contains whitespace.
    // This is not the CommonMark blankness used by structural proofs.
    let prose_blank = visual && !collapsed_surface && !code_literal && text.trim().is_empty();
    let caret_height = if prose_blank && wrap.is_none() {
        let desired = f32::from(font_size) * prose::BODY_LINE_RATIO;
        // A paragraph-break row is often only the margin itself
        // (1.15em after body text, or a heading's smaller bottom
        // margin). Keep a body-height caret when a run of blank rows
        // supplies the room, but fit it into the real whitespace
        // before the next nonblank row so it cannot paint over a
        // heading, paragraph, or table surface.
        let layout = editor.native_blocks.layout();
        let available = layout.row_of_line(line).map_or(row_height, |row| {
            let mut available = layout.height(row).max(1.);
            let mut next = row + 1;
            while available < desired && next < layout.row_count() {
                let Some(next_line) = layout.line_at(next) else {
                    break;
                };
                // UI spacing follows visual whitespace, including
                // rows that are Markdown paragraph content.
                let next_blank = doc.line(next_line).trim().is_empty()
                    && !editor
                        .blocks
                        .block_at_line(next_line)
                        .is_some_and(|block| block.kind.is_code());
                if !next_blank {
                    break;
                }
                available += layout.height(next);
                next += 1;
            }
            available
        });
        desired.min(available)
    } else {
        text_height
    };
    let caption = preview_surface.and_then(|block| {
        let alt = block.image_caption()?;
        block.media()?;
        shape_image_caption(
            window,
            alt,
            base_font,
            palette.secondary,
            font_size,
            px(text_width),
        )
    });
    let caption_extra = caption.as_ref().map_or(0., |(text, line_height)| {
        4. + f32::from(*line_height) * (text.wrap_boundaries().len() + 1) as f32
    });
    let extra = caption_extra
        + wrap
            .as_ref()
            .map_or(0., |wrap| text_height * (wrap.len() - 1) as f32);
    if mode != Mode::Source && (extra - previous_extra).abs() >= 0.01 {
        let delta = extra - previous_extra;
        *wrap_delta += delta;
        // Use the row's position before this frame's measurements.
        // Changes above the viewport contribute in full, and changes
        // to the anchor row preserve its intra-row fraction.
        let fraction = (-render_top / measured_height).clamp(0., 1.);
        *viewport_wrap_delta += fraction * delta;
        wrap_updates.push((line, extra));
    }
    let row_height = row_height + extra;
    if let Some(block) = code_block {
        let top_radius = if line == block.lines.start {
            px(6.)
        } else {
            px(0.)
        };
        let bottom_radius = if line + 1 == block.lines.end {
            px(6.)
        } else {
            px(0.)
        };
        surfaces.push(
            fill(
                Bounds::new(
                    point(px(text_left - 8.), bounds.top() + px(PAD_Y + top)),
                    size(px(text_width + 16.), px(row_height)),
                ),
                palette.code_block_bg,
            )
            .corner_radii(Corners {
                top_left: top_radius,
                top_right: top_radius,
                bottom_left: bottom_radius,
                bottom_right: bottom_radius,
            }),
        );
    }
    if let Some((target, language)) = code_header
        && wrap.is_none()
    {
        let height = px(18.).min(px(row_height));
        let pad = px(6.);
        let gap = px(4.);
        let right = px(text_left + text_width - 8.).min(bounds.right() - px(4.));
        let left = (px(text_left + row_inset - scroll_x) + shaped.width() + px(8.))
            .max(bounds.left() + px(4.));
        let available = right - left;
        let y = bounds.top() + px(PAD_Y + top) + (px(row_height) - height) * 0.5;
        // While the raw fence is revealed, the controls may use only
        // unoccupied space. Never add a hit over editable glyphs.
        if available >= px(94.)
            && height >= px(12.)
            && y >= bounds.top()
            && y + height <= bounds.bottom()
        {
            let shape = |window: &mut Window, text: &str, max: Pixels| {
                shape_preview_cell(
                    window,
                    text,
                    base_font.clone(),
                    palette.secondary,
                    px(11.),
                    Some(max - pad * 2.),
                )
            };
            let copy_limit = (available * 0.48).min(px(72.));
            let copy_label = shape(window, tr!("复制", "Copy"), copy_limit);
            let copied_label = shape(window, tr!("已复制", "Copied"), copy_limit);
            let copy_width =
                (copy_label.width().max(copied_label.width()) + pad * 2.).min(copy_limit);
            let name = language.map_or(tr!("纯文本", "Plain Text"), |language| {
                crate::rendering::code_language_name(language)
            });
            let limit = (available - copy_width - gap).min(px(134.));
            let language_label = shape(window, &format!("{name} ▾"), limit);
            let language_width = (language_label.width() + pad * 2.).min(limit);
            let copy = Bounds::new(point(right - copy_width, y), size(copy_width, height));
            let language = Bounds::new(
                point(copy.left() - gap - language_width, y),
                size(language_width, height),
            );
            let copy_label = if editor.copied_code_card == Some(target) {
                copied_label
            } else {
                copy_label
            };
            for (button, label) in [(language, language_label), (copy, copy_label)] {
                surfaces.push(fill(button, palette.code_inline_bg).corner_radii(px(4.)));
                surface_text.push(PreviewText {
                    clip: Some(button),
                    origin: button.origin + point(pad, px(0.)),
                    shaped: label,
                    line_height: height,
                    align: TextAlign::Left,
                    align_width: None,
                });
            }
            code_cards.push(code_card::Buttons {
                target,
                language,
                copy,
            });
        }
    }
    RowProjection {
        line,
        preview_surface,
        collapsed_surface,
        shown_len,
        line_start,
        line_end,
        top,
        row_height,
        task_toggle,
        task_body_start,
        projected_list_prefix,
        quote_depth,
        quote_step,
        continuation_inset,
        callout_inset,
        task_inset,
        folded_callout,
        row_inset,
        text_left,
        text_width,
        revealed,
        prose_links,
        script_projection,
        inline_previews,
        image_previews,
        shaped,
        inline_math,
        wrap,
        bidi_caret,
        wraps_prose,
        scroll_x,
        text_height,
        caret_height,
        caption,
        extra,
        disclosure,
        line_block,
    }
}
