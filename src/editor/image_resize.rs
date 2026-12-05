//! Gesture geometry and source patches for the standalone Markdown image grip.

use std::ops::Range;

use gpui::{Bounds, Pixels, Point, Size, point, px, size};

use super::blocks::{BlockId, MarkdownImageWidth};

const GRIP_HIT: f32 = 14.;
const GRIP_INK: f32 = 8.;
const MIN_WIDTH: f32 = 40.;
pub(super) const MAX_WIDTH: f32 = 4096.;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Target {
    pub block: BlockId,
    pub revision: u64,
    pub block_start: usize,
    pub width: MarkdownImageWidth,
}

impl Target {
    pub fn patch(&self, width: Option<u32>) -> Option<(Range<usize>, String)> {
        let (range, text) = match (&self.width.attribute, width) {
            (Some((_, number)), Some(width)) => (number.clone(), width.to_string()),
            (Some((attribute, _)), None) => (attribute.clone(), String::new()),
            (None, Some(width)) => (
                self.width.insertion..self.width.insertion,
                format!("{{width={width}}}"),
            ),
            (None, None) => return None,
        };
        Some((
            self.block_start + range.start..self.block_start + range.end,
            text,
        ))
    }
}

pub(super) struct Grip {
    pub target: Target,
    pub image: Bounds<Pixels>,
    pub clip: Bounds<Pixels>,
    pub viewport: Size<Pixels>,
    pub max_width: f32,
    pub aspect: f32,
}

impl Grip {
    pub fn bounds(&self) -> Option<Bounds<Pixels>> {
        let bounds = corner(self.image, px(GRIP_HIT)).intersect(&self.clip);
        (bounds.size.width > px(0.) && bounds.size.height > px(0.)).then_some(bounds)
    }

    pub fn ink(&self) -> Bounds<Pixels> {
        corner(self.image, px(GRIP_INK))
    }
}

fn corner(image: Bounds<Pixels>, side: Pixels) -> Bounds<Pixels> {
    let width = side.min(image.size.width / 2.);
    let height = side.min(image.size.height / 2.);
    Bounds::new(
        point(image.right() - width, image.bottom() - height),
        size(width, height),
    )
}

pub(super) struct Drag {
    pub target: Target,
    start: Point<Pixels>,
    initial_width: f32,
    aspect: f32,
    requested: Option<f32>,
}

impl Drag {
    pub fn new(grip: &Grip, start: Point<Pixels>) -> Self {
        Self {
            target: grip.target.clone(),
            start,
            initial_width: f32::from(grip.image.size.width),
            aspect: grip.aspect,
            requested: None,
        }
    }

    pub fn move_to(&mut self, position: Point<Pixels>) {
        let delta = position - self.start;
        // Project onto the image diagonal. Either axis can drive the resize.
        let travel = (f32::from(delta.x) + f32::from(delta.y) * self.aspect)
            / (1. + self.aspect * self.aspect);
        self.requested = (travel.abs() >= 1.)
            .then(|| (self.initial_width + travel).max(MIN_WIDTH.min(self.initial_width)));
    }

    pub fn preview_width(&self, max_width: f32) -> Option<f32> {
        self.requested.map(|width| width.min(max_width))
    }

    pub fn released_width(&self, max_width: f32) -> Option<u32> {
        let width = self.preview_width(max_width)?.round();
        (width >= 1. && width != self.initial_width.round()).then_some(width as u32)
    }
}

#[cfg(test)]
mod tests {
    use std::{cell::RefCell, path::Path, rc::Rc, sync::Arc};

    use gpui::{
        Entity, Modifiers, MouseButton, MouseDownEvent, TestAppContext, VisualContext,
        VisualTestContext,
    };

    use super::*;
    use crate::editor::{Editor, EditorEvent, MediaProvider, Mode, RenderImage, RichSurface};

    struct Picture(Arc<RenderImage>);

    impl MediaProvider for Picture {
        fn image(&self, source: &str, _: Option<&Path>) -> Option<Arc<RenderImage>> {
            (source == "shared.png").then(|| self.0.clone())
        }
    }

    fn draw(cx: &mut VisualTestContext) {
        cx.update(|window, cx| window.draw(cx).clear(cx));
    }

    fn open<'a>(
        app: &'a mut TestAppContext,
        source: &str,
    ) -> (Entity<Editor>, &'a mut VisualTestContext) {
        app.update(crate::editor::bind_keys);
        let (view, cx) = app.add_window_view(|window, cx| Editor::new(window, cx));
        cx.simulate_resize(size(px(640.), px(560.)));
        cx.update_window_entity(&view, |editor, window, cx| {
            window.activate_window();
            let pixels = image::RgbaImage::from_pixel(180, 90, image::Rgba([200, 80, 64, 255]));
            let bitmap = Arc::new(RenderImage::new(vec![image::Frame::new(pixels)]));
            editor.load(source.to_owned(), window, cx);
            editor.set_media_provider(Picture(bitmap), cx);
            editor.force_native_rich = true;
            editor.set_mode(Mode::Rich, window, cx);
            editor.focus(window, cx);
            assert_eq!(editor.rich_surface(), Some(RichSurface::Native));
        });
        cx.run_until_parked();
        draw(cx);
        draw(cx);
        (view, cx)
    }

    fn corner_of(view: &Entity<Editor>, cx: &VisualTestContext, index: usize) -> Point<Pixels> {
        view.read_with(&cx.cx, |editor, _| {
            editor.last_image_grips[index]
                .bounds()
                .expect("visible grip")
                .center()
        })
    }

    #[test]
    fn native_image_grip_previews_then_commits_only_the_clicked_occurrence() {
        let source = concat!(
            "Intro\r\n\r\n",
            "![first](shared.png){width=100}\r\n\r\n",
            "![后\\[图\\]](<shared.png> \"caption (kept)\"){width= 120px}\r\n\r\n",
            "Tail",
        );
        let mut app = TestAppContext::single();
        let (view, cx) = open(&mut app, source);
        let previews = Rc::new(RefCell::new(Vec::new()));
        let captured = previews.clone();
        let _sub = cx.update_window_entity(&view, |_, _, cx| {
            cx.subscribe(&cx.entity(), move |_, _, event: &EditorEvent, _| {
                if let EditorEvent::ImageActivated { source_range, .. } = event {
                    captured.borrow_mut().push(source_range.clone());
                }
            })
        });
        let initial_revision = view.read_with(&cx.cx, |editor, _| editor.source_revision());
        let first_size =
            view.read_with(&cx.cx, |editor, _| editor.last_block_images[0].bounds.size);
        let modifiers = Modifiers::default();
        let grip = corner_of(&view, cx, 1);
        cx.simulate_click(grip, modifiers);
        assert!(
            previews.borrow().is_empty(),
            "a grip click must not preview the image body"
        );
        view.read_with(&cx.cx, |editor, app| {
            assert_eq!(editor.persistable_text(app), source);
            assert_eq!(editor.source_revision(), initial_revision);
            assert!(!editor.can_undo());
        });

        cx.simulate_mouse_down(grip, MouseButton::Left, modifiers);
        let end = grip + point(px(40.), px(20.));
        cx.simulate_mouse_move(end, Some(MouseButton::Left), modifiers);
        draw(cx);
        view.read_with(&cx.cx, |editor, app| {
            assert!(
                editor.native_image_press.is_none(),
                "no move gesture on the image body"
            );
            assert_eq!(editor.last_block_images[0].bounds.size, first_size,);
            assert_eq!(
                editor.last_block_images[1].bounds.size,
                size(px(160.), px(80.))
            );
            assert_eq!(editor.persistable_text(app), source);
            assert_eq!(editor.source_revision(), initial_revision);
            assert!(!editor.can_undo());
        });
        cx.simulate_mouse_up(end, MouseButton::Left, modifiers);
        draw(cx);
        let resized = source.replacen(" 120px}", " 160px}", 1);
        view.read_with(&cx.cx, |editor, app| {
            assert_eq!(editor.persistable_text(app), resized);
            assert_eq!(editor.source_revision(), initial_revision + 1);
            assert!(editor.native_image_resize.is_none());
        });
        cx.simulate_keystrokes("ctrl-z");
        view.read_with(&cx.cx, |editor, app| {
            assert_eq!(editor.persistable_text(app), source);
            assert!(!editor.can_undo(), "the release was one edit");
        });
        cx.simulate_keystrokes("ctrl-shift-z");
        draw(cx);

        let grip = corner_of(&view, cx, 1);
        cx.simulate_event(MouseDownEvent {
            button: MouseButton::Left,
            position: grip,
            click_count: 2,
            modifiers,
            ..Default::default()
        });
        cx.simulate_mouse_up(grip, MouseButton::Left, modifiers);
        draw(cx);
        view.read_with(&cx.cx, |editor, app| {
            assert_eq!(
                editor.persistable_text(app),
                source.replacen("{width= 120px}", "", 1)
            );
            assert_eq!(editor.last_block_images[0].bounds.size.width, px(100.));
            assert_eq!(editor.last_block_images[1].bounds.size.width, px(180.));
        });
        assert!(previews.borrow().is_empty());
        cx.simulate_keystrokes("ctrl-z");
        draw(cx);
        let body = view.read_with(&cx.cx, |editor, app| {
            assert_eq!(editor.persistable_text(app), resized);
            editor.last_block_images[1].bounds.center()
        });
        cx.simulate_click(body, modifiers);
        let previews = previews.borrow();
        assert_eq!(previews.len(), 1, "ordinary image body still previews");
        assert!(resized[previews[0].clone().unwrap()].contains("caption (kept)"));
    }

    #[test]
    fn native_image_grip_resize_clamps_to_narrow_window_and_escape_cancels() {
        let source = "Before\n\n![caption](shared.png \"keep\")  \n\nAfter";
        let mut app = TestAppContext::single();
        let (view, cx) = open(&mut app, source);
        let revision = view.read_with(&cx.cx, |editor, _| editor.source_revision());
        let modifiers = Modifiers::default();
        let start = corner_of(&view, cx, 0);
        cx.simulate_mouse_down(start, MouseButton::Left, modifiers);
        let far = start + point(px(120.), px(60.));
        cx.simulate_mouse_move(far, Some(MouseButton::Left), modifiers);
        draw(cx);
        view.read_with(&cx.cx, |editor, _| {
            assert_eq!(editor.last_block_images[0].bounds.size.width, px(300.));
        });

        // Shrink the writing column without restarting the gesture. Its live
        // width cannot exceed the current bounds, even with a far pointer.
        cx.simulate_resize(size(px(312.), px(320.)));
        draw(cx);
        let narrow_cap = view.read_with(&cx.cx, |editor, app| {
            let grip = &editor.last_image_grips[0];
            let bounds = editor.last_text_bounds.unwrap();
            assert!(grip.image.right() <= bounds.right() && grip.image.bottom() <= bounds.bottom());
            assert_eq!(grip.image.size.width, px(grip.max_width));
            assert!(grip.image.size.width > px(180.));
            assert_eq!(editor.source_revision(), revision);
            assert_eq!(editor.persistable_text(app), source);
            grip.max_width as u32
        });
        cx.simulate_keystrokes("escape");
        cx.simulate_mouse_up(far, MouseButton::Left, modifiers);
        draw(cx);
        view.read_with(&cx.cx, |editor, app| {
            assert!(editor.native_image_resize.is_none());
            assert_eq!(editor.last_block_images[0].bounds.size.width, px(180.));
            assert_eq!(editor.source_revision(), revision);
            assert_eq!(editor.persistable_text(app), source);
            assert!(!editor.can_undo());
        });

        let start = corner_of(&view, cx, 0);
        let end = start + point(px(54.), px(27.));
        cx.simulate_mouse_down(start, MouseButton::Left, modifiers);
        cx.simulate_mouse_move(end, Some(MouseButton::Left), modifiers);
        draw(cx);
        cx.simulate_mouse_up(end, MouseButton::Left, modifiers);
        draw(cx);
        view.read_with(&cx.cx, |editor, app| {
            let expected = source.replacen(")  ", &format!("){{width={narrow_cap}}}  "), 1);
            assert_eq!(editor.persistable_text(app), expected);
            assert_eq!(editor.source_revision(), revision + 1);
            assert_eq!(
                editor.last_block_images[0].bounds.size.width,
                px(narrow_cap as f32)
            );
        });
        cx.simulate_keystrokes("ctrl-z");
        view.read_with(&cx.cx, |editor, app| {
            assert_eq!(editor.persistable_text(app), source);
            assert!(!editor.can_undo());
        });
    }
}
