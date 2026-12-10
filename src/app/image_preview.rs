use std::{ops::Range, path::PathBuf, sync::Arc};

use gpui::{
    App, ClickEvent, IntoElement, Pixels, Role, Size, Window, canvas, div, prelude::*, px,
    relative, rgb, rgba, size,
};

use crate::editor::{DocumentImage, MediaBitmap};

use super::{
    navigation::{ImageTarget, image_in_occurrence},
    semantics::Lease,
};

pub(super) const TOOLBAR_HEIGHT: f32 = 42.;
pub(super) const CONTENT_PADDING: f32 = 16.;
const NAV_SIZE: f32 = 40.;
const NAV_INSET: f32 = 12.;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct ImagePreviewItem {
    pub source: String,
    pub range: Option<Range<usize>>,
}

pub(super) struct Occurrence<'a> {
    pub source: &'a str,
    pub range: Option<&'a Range<usize>>,
}

pub(super) struct ImagePreviewState {
    pub lease: Arc<Lease>,
    pub request: u64,
    pub path: Option<PathBuf>,
    /// The existing bitmap can open before the worker publishes the list.
    pub gallery: Option<Arc<[DocumentImage]>>,
    /// Before publication, or for a visible image with no identified source
    /// occurrence (for example synthesized HTML), keep the clicked item.
    pub pinned: Option<(usize, ImagePreviewItem)>,
    pub index: usize,
    pub target: Option<ImageTarget>,
    pub media: Option<MediaBitmap>,
    pub load_error: bool,
    pub retry_when_available: bool,
}

impl ImagePreviewState {
    pub(super) fn current(&self) -> Occurrence<'_> {
        self.occurrence(self.index)
    }

    pub(super) fn occurrence(&self, mut index: usize) -> Occurrence<'_> {
        if let Some((at, item)) = &self.pinned {
            if index == *at {
                return Occurrence {
                    source: &item.source,
                    range: item.range.as_ref(),
                };
            }
            index -= usize::from(index > *at);
        }
        let image = &self.gallery.as_ref().expect("published gallery")[index];
        Occurrence {
            source: &image.source,
            range: Some(&image.range),
        }
    }

    pub(super) fn len(&self) -> usize {
        self.gallery.as_ref().map_or(0, |images| images.len()) + usize::from(self.pinned.is_some())
    }

    pub(super) fn refresh_target(&mut self) {
        let current = self.current();
        self.target = current
            .range
            .and_then(|span| image_in_occurrence(&self.lease.source, span, current.source));
    }

    pub(super) fn apply_gallery(&mut self, images: Arc<[DocumentImage]>) {
        if self.gallery.is_some() {
            return;
        }
        let (_, clicked) = self.pinned.take().expect("initial clicked image");
        let matched = clicked.range.as_ref().and_then(|span| {
            images.iter().position(|image| {
                image.source == clicked.source
                    && !span.is_empty()
                    && image.range.start <= span.start
                    && span.end <= image.range.end
            })
        });
        self.index = matched.unwrap_or_else(|| {
            let start = clicked.range.as_ref().map_or(0, |span| span.start);
            let at = images.partition_point(|image| image.range.start <= start);
            // Unknown source stays unknown, even if some Markdown image has
            // the same URL. It is still the currently displayed bitmap.
            let at = if clicked.range.is_none() { 0 } else { at };
            self.pinned = Some((at, clicked));
            at
        });
        self.gallery = Some(images);
    }

    pub(super) fn previous_index(&self) -> Option<usize> {
        self.index.checked_sub(1)
    }

    pub(super) fn next_index(&self) -> Option<usize> {
        (self.index + 1 < self.len()).then_some(self.index + 1)
    }
}

/// Keep the image's hitbox identical to the pixels it paints. GPUI images first
/// adopt their intrinsic dimensions and only then apply min/max constraints, so
/// a wide image can otherwise retain unused vertical hitbox space after its
/// width shrinks.
pub(super) fn fitted_image_size(
    viewport: Size<Pixels>,
    media_width: f32,
    media_height: f32,
) -> Size<Pixels> {
    let media_width = media_width.max(1.);
    let media_height = media_height.max(1.);
    let available_width = (f32::from(viewport.width) - CONTENT_PADDING * 2.).max(1.);
    let available_height =
        (f32::from(viewport.height) - TOOLBAR_HEIGHT - CONTENT_PADDING * 2.).max(1.);
    let scale = (available_width / media_width)
        .min(available_height / media_height)
        .min(1.);

    size(px(media_width * scale), px(media_height * scale))
}

pub(super) fn nav_button(
    previous: bool,
    click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> impl IntoElement {
    let (id, label) = if previous {
        (
            "image-preview-previous",
            tr!("上一张图片", "Previous image"),
        )
    } else {
        ("image-preview-next", tr!("下一张图片", "Next image"))
    };
    let chevron = if previous {
        [(9., 2.), (3., 8.), (9., 14.)]
    } else {
        [(3., 2.), (9., 8.), (3., 14.)]
    };

    div()
        .id(id)
        .role(Role::Button)
        .aria_label(label)
        .debug_selector(move || id.to_owned())
        .absolute()
        .top(relative(0.5))
        .mt(px(-NAV_SIZE / 2.))
        .map(|button| {
            if previous {
                button.left(px(NAV_INSET))
            } else {
                button.right(px(NAV_INSET))
            }
        })
        .w(px(NAV_SIZE))
        .h(px(NAV_SIZE))
        .flex()
        .justify_center()
        .items_center()
        .rounded_full()
        .bg(rgba(0x00000080))
        .cursor_pointer()
        .hover(|style| style.bg(rgba(0x000000bf)))
        .on_click(click)
        .child(
            canvas(
                |_, _, _| (),
                move |bounds, (), window, _| {
                    crate::editor::icon::paint_round_polyline(
                        window,
                        bounds,
                        &chevron,
                        2.,
                        0.5,
                        false,
                        rgb(0xffffff).into(),
                    );
                },
            )
            .w(px(12.))
            .h(px(16.)),
        )
}
