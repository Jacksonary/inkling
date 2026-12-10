use super::*;

use crate::{
    app::{commands::Command, language::LanguagePreference},
    i18n::{self, Lang},
};

fn assert_inside(inner: Bounds<Pixels>, outer: Bounds<Pixels>, label: &str) {
    assert!(
        inner.left() >= outer.left()
            && inner.right() <= outer.right()
            && inner.top() >= outer.top()
            && inner.bottom() <= outer.bottom(),
        "{label} must stay inside {outer:?}, got {inner:?}"
    );
}

#[test]
fn narrow_command_palette_and_settings_keep_bilingual_language_hit_targets() {
    let _data_dir = ScopedDataDir::new();

    let narrow = size(px(520.), px(360.));
    for (
        lang,
        settings_command,
        search_placeholder,
        search_label,
        settings_title,
        interface_label,
        language_labels,
    ) in [
        (
            Lang::En,
            "Settings…",
            "Type a command…",
            "Search commands",
            "Settings",
            "Interface language",
            ["System default", "简体中文", "English"],
        ),
        (
            Lang::ZhHans,
            "设置…",
            "输入命令…",
            "搜索命令",
            "设置",
            "界面语言",
            ["跟随系统", "简体中文", "English"],
        ),
    ] {
        i18n::with_lang(lang, || {
            let shell = TestShell::with_bindings_and_setup(|test_app| {
                assert_eq!(
                    test_app.update(
                        |cx| window_options(cx, &mut StartupState::default()).window_min_size
                    ),
                    Some(size(px(440.), px(340.)))
                );
            });
            let view = shell.view.clone();
            let mut cx = shell.cx();
            cx.simulate_resize(narrow);
            cx.dispatch_action(OpenCommandPalette);
            settle_app(&mut cx);

            assert_eq!(cx.update(|window, _| window.viewport_size()), narrow);
            assert!(view.read_with(&cx.cx, |app, _| app.palette_visible));
            let palette = cx
                .debug_bounds("command-palette-panel")
                .expect("command palette is public UI");
            assert_eq!(palette.size.width, px(488.));
            assert_eq!(palette.center().x, px(260.));
            assert!(palette.left() >= px(16.) && palette.right() <= px(504.));
            assert!(palette.top() >= px(74.) && palette.bottom() <= px(344.));

            let (placeholder, role_label) = view.read_with(&cx.cx, |app, cx| {
                let input = app.search_input.read(cx);
                (input.placeholder, input.role_label)
            });
            assert_eq!(placeholder, search_placeholder);
            assert_eq!(role_label, search_label);
            let search = view.read_with(&cx.cx, |app, cx| {
                app.search_input
                    .read(cx)
                    .last_bounds
                    .expect("painted command palette search field")
            });
            assert_inside(search, palette, "command palette search field");
            cx.simulate_click(search.center(), Default::default());
            settle_app(&mut cx);
            assert!(
                view.read_with(&cx.cx, |app, _| app.palette_visible),
                "the command palette search hit target must remain active"
            );

            let query = Command::Preferences.label();
            assert_eq!(query, settings_command);
            cx.update_window_entity(&view, |app, _, cx| {
                app.search_input
                    .update(cx, |input, cx| input.set_content(query, cx));
            });
            settle_app(&mut cx);

            let rows = view.read_with(&cx.cx, |app, cx| {
                let commands = app.palette_commands(query, cx);
                assert_eq!(commands.first().copied(), Some(Command::Preferences));
                assert_eq!(app.palette_selection, 0);
                let item = app
                    .palette_scroll
                    .bounds_for_item(0)
                    .expect("selected command row is painted");
                let offset = app.palette_scroll.offset();
                let label = commands[0].label().to_owned();
                (label, Bounds::new(item.origin + offset, item.size))
            });
            assert_eq!(rows.0, settings_command);
            assert_eq!(rows.1.size.height, px(32.));
            assert_inside(rows.1, palette, "localized Settings command row");
            cx.simulate_click(rows.1.center(), Default::default());
            settle_app(&mut cx);

            assert!(!view.read_with(&cx.cx, |app, _| app.palette_visible));
            assert!(view.read_with(&cx.cx, |app, _| app.preferences_visible));
            let panel = cx
                .debug_bounds("preferences-panel")
                .expect("settings dialog is public UI");
            let header = cx
                .debug_bounds("preferences-header")
                .expect("settings header is painted");
            // The overlay gutter is the max of the 30px design inset and the
            // platform header height, so the panel is 520 - 2 * inset wide:
            // 460px on macOS (28px header) and 456px on Windows/Linux (32px).
            let inset = 30f32.max(crate::app::header::editor_header_height());
            assert_eq!(
                f32::from(panel.size.width),
                520. - inset * 2.0,
                "settings panel width must follow the platform overlay gutter"
            );
            assert_eq!(panel.center().x, px(260.));
            assert!(panel.left() >= px(30.) && panel.right() <= px(490.));
            assert!(panel.top() >= px(30.) && panel.bottom() <= px(330.));
            assert_inside(header, panel, "settings header");
            assert_eq!(tr!("设置", "Settings"), settings_title);
            assert_eq!(tr!("界面语言", "Interface language"), interface_label);

            let actual_labels = [
                LanguagePreference::System.label(),
                LanguagePreference::ZhHans.label(),
                LanguagePreference::En.label(),
            ];
            assert_eq!(actual_labels, language_labels);
            let mut option_bounds = [Bounds::default(); 3];
            for (index, selector) in [
                "pref-language-system",
                "pref-language-zh-hans",
                "pref-language-en",
            ]
            .into_iter()
            .enumerate()
            {
                let option = cx
                    .debug_bounds(selector)
                    .unwrap_or_else(|| panic!("{lang:?} language option {selector}"));
                assert!(option.size.width > px(44.), "{selector}: {option:?}");
                assert!(option.size.height >= px(26.), "{selector}: {option:?}");
                assert!(option.top() >= header.bottom(), "{selector}: {option:?}");
                assert_inside(option, panel, selector);
                option_bounds[index] = option;
            }
            assert_eq!(option_bounds[0].center().y, option_bounds[1].center().y);
            assert_eq!(option_bounds[1].center().y, option_bounds[2].center().y);
            assert!(option_bounds[0].right() < option_bounds[1].left());
            assert!(option_bounds[1].right() < option_bounds[2].left());
            assert_eq!(
                view.read_with(&cx.cx, |app, _| app.language_preference),
                LanguagePreference::System
            );

            let help = language_help_text();
            assert!(
                match lang {
                    Lang::En => help.starts_with("Restart Inkling after switching"),
                    Lang::ZhHans => help.starts_with("切换界面语言后需重启轻墨"),
                },
                "unexpected {lang:?} language help: {help}"
            );

            cx.simulate_keystrokes("escape");
            settle_app(&mut cx);
            assert!(cx.debug_bounds("preferences-panel").is_none());
        });
    }
}
