//! Typography shared by Inkling's rich editor and reading view.

pub const BODY_LINE_RATIO: f32 = 1.64;
pub const HEADING_LINE_RATIO: f32 = 1.4;
pub const PARAGRAPH_GAP_EM: f32 = 1.15;
pub const LIST_GAP_EM: f32 = 0.4;
pub const CONTENT_INSET: f32 = 52.;
pub const TABLE_CELL_X: f32 = 12.;
pub const TABLE_CELL_Y: f32 = 8.;
pub const TABLE_LINE_RATIO: f32 = 1.46;
pub const TABLE_SAMPLE_ROWS: usize = 128;
pub const BLOCK_IMAGE_RADIUS: f32 = 8.;
pub const BLOCK_IMAGE_MAX_HEIGHT: f32 = 520.;

pub fn content_width(viewport: f32, preferred: f32) -> f32 {
    (viewport - CONTENT_INSET * 2.).max(1.).min(preferred)
}

pub fn table_font_size(body_size: f32) -> f32 {
    (body_size - 1.).max(13.)
}

pub fn block_image_size(
    natural_width: f32,
    natural_height: f32,
    requested_width: Option<f32>,
    available: f32,
) -> (f32, f32) {
    let natural_width = natural_width.max(1.);
    let natural_height = natural_height.max(1.);
    let width = requested_width
        .filter(|width| width.is_finite() && *width > 0.)
        .unwrap_or(natural_width);
    let height = natural_height * (width / natural_width);
    let scale = (available.max(1.) / width)
        .min(BLOCK_IMAGE_MAX_HEIGHT / height)
        .min(1.);
    ((width * scale).max(1.), (height * scale).max(1.))
}

pub fn task_box_size(body_size: f32) -> f32 {
    (body_size * 0.94).clamp(13., 16.)
}

pub fn task_label_inset(body_size: f32) -> f32 {
    body_size * 1.15 + (body_size * 0.35).max(4.)
}

pub fn table_column_widths(units: &[f32], body_size: f32, available: f32) -> Vec<f32> {
    let minimum = 72_f32.min(available / units.len().max(1) as f32);
    let extra = (available - minimum * units.len() as f32).max(0.);
    let weights = units
        .iter()
        .map(|units| units * table_font_size(body_size) * 0.56 + TABLE_CELL_X * 2.)
        .collect::<Vec<_>>();
    let total = weights.iter().sum::<f32>().max(1.);
    weights
        .into_iter()
        .map(|weight| minimum + extra * weight / total)
        .collect()
}

pub fn heading_scale(level: u8) -> f32 {
    match level {
        1 => 1.76,
        2 => 1.41,
        3 => 1.18,
        _ => 1.0,
    }
}

pub fn heading_top_gap_em(level: u8) -> f32 {
    heading_scale(level) * 1.4
}

pub fn heading_bottom_gap_em(level: u8) -> f32 {
    heading_scale(level) * 0.4
}

/// Tracks the margin between visible source blocks. An existing editable
/// blank line can supply that margin without inserting it a second time.
#[derive(Default)]
pub struct Flow {
    has_block: bool,
    last_heading: Option<u8>,
    blank_height: f32,
}

impl Flow {
    pub fn blank_row_height(&self, font_size: f32) -> f32 {
        let scale = if !self.has_block || self.blank_height > 0. {
            BODY_LINE_RATIO
        } else {
            self.last_heading
                .map_or(PARAGRAPH_GAP_EM, heading_bottom_gap_em)
        };
        font_size * scale
    }

    pub fn lead(&self, heading: Option<u8>, blank: bool, font_size: f32) -> f32 {
        self.lead_with_minimum(heading, blank, font_size, 0.)
    }

    /// A visual block can request a minimum gap, still using any editable
    /// blank rows that already provide all or part of that space.
    pub fn lead_with_minimum(
        &self,
        heading: Option<u8>,
        blank: bool,
        font_size: f32,
        minimum_gap_em: f32,
    ) -> f32 {
        if !self.has_block || blank {
            return 0.;
        }
        let gap = if let Some(heading) = heading {
            heading_top_gap_em(heading)
        } else {
            self.last_heading.map_or(0., heading_bottom_gap_em)
        };
        (font_size * gap.max(minimum_gap_em) - self.blank_height).max(0.)
    }

    pub fn advance(&mut self, heading: Option<u8>, blank: bool, height: f32) {
        if height <= 0. {
            return;
        }
        if blank {
            self.blank_height += height;
        } else {
            self.blank_height = 0.;
            self.last_heading = heading;
            self.has_block = true;
        }
    }
}

pub fn table_cell_units(text: &str) -> f32 {
    let mut widest = 1f32;
    for line in text.lines() {
        let mut units = 0f32;
        for character in line.chars().take(4096) {
            units += if character == '\t' {
                4.
            } else if is_wide_cell_character(character) {
                2.
            } else {
                1.
            };
        }
        widest = widest.max(units);
    }
    widest
}

fn is_wide_cell_character(character: char) -> bool {
    matches!(
        character as u32,
        0x1100..=0x115f
            | 0x2329..=0x232a
            | 0x2600..=0x27bf
            | 0x2b00..=0x2bff
            | 0x2e80..=0xa4cf
            | 0xac00..=0xd7a3
            | 0xf900..=0xfaff
            | 0xfe10..=0xfe19
            | 0xfe30..=0xfe6f
            | 0xff00..=0xff60
            | 0xffe0..=0xffe6
            | 0x1f300..=0x1faff
            | 0x20000..=0x3fffd
    )
}
