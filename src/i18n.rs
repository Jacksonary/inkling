//! Process-wide UI language and the inline message helpers.
//!
//! The Chinese string is the stable source form. `tr!` keeps the English copy
//! next to it so a call site stays readable and reviewable. Parameterised
//! messages use named placeholders, which avoids the word-order problems of
//! positional `format!` strings.

use std::sync::atomic::{AtomicU8, Ordering};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Lang {
    ZhHans = 0,
    En = 1,
}

static LANG: AtomicU8 = AtomicU8::new(Lang::ZhHans as u8);

#[cfg(test)]
thread_local! {
    static TEST_LANG: std::cell::Cell<Option<Lang>> = const { std::cell::Cell::new(None) };
}

pub fn lang() -> Lang {
    #[cfg(test)]
    if let Some(lang) = TEST_LANG.with(std::cell::Cell::get) {
        return lang;
    }
    match LANG.load(Ordering::Relaxed) {
        1 => Lang::En,
        _ => Lang::ZhHans,
    }
}

pub fn set_lang(lang: Lang) {
    LANG.store(lang as u8, Ordering::Relaxed);
}

/// Run a test body under an explicit language without mutating the process
/// language used by other parallel tests.
#[cfg(test)]
pub fn with_lang<T>(lang: Lang, body: impl FnOnce() -> T) -> T {
    TEST_LANG.with(|cell| {
        let previous = cell.replace(Some(lang));
        let output = body();
        cell.set(previous);
        output
    })
}

/// The language to use when the preference is "follow system".
///
/// Use the primary system UI language. Traditional Chinese also uses the
/// Simplified Chinese catalog; every non-Chinese language uses English.
#[cfg(target_os = "macos")]
pub fn system_lang() -> Lang {
    use objc2_foundation::NSLocale;

    let languages: Vec<String> = NSLocale::preferredLanguages()
        .iter()
        .map(|language| language.to_string())
        .collect();
    effective_lang(languages.iter().map(String::as_str)).unwrap_or(Lang::En)
}

/// The macOS device/global preferred language.
///
/// `NSLocale::preferredLanguages` is application-aware: a per-app choice in
/// System Settings changes its first item. CLI commands, headless exports, and
/// diagnostics follow the device preference instead, so they read
/// `AppleLanguages` from the global defaults domain and never inherit the
/// application domain's override. If that value is absent or malformed, the
/// global `AppleLocale` and finally the generic system locale provide the
/// fallback; neither one reads the per-app choice.
#[cfg(target_os = "macos")]
pub fn global_system_lang() -> Lang {
    use objc2::runtime::AnyObject;
    use objc2_foundation::{NSArray, NSGlobalDomain, NSString, NSUserDefaults};

    let defaults = NSUserDefaults::standardUserDefaults();
    // SAFETY: `NSGlobalDomain` is Foundation's immutable, process-lifetime
    // `NSString` constant, so reading the exported reference is valid.
    let global_domain = unsafe { NSGlobalDomain };
    let (languages, apple_locale) = defaults
        .persistentDomainForName(global_domain)
        .map(|domain| {
            let languages = domain
                .objectForKey(&NSString::from_str("AppleLanguages"))
                .and_then(|value| value.downcast::<NSArray<AnyObject>>().ok())
                .map(|values| {
                    values
                        .iter()
                        .filter_map(|value| {
                            value
                                .downcast_ref::<NSString>()
                                .map(|language| language.to_string())
                        })
                        .collect::<Vec<_>>()
                });
            let apple_locale = domain
                .objectForKey(&NSString::from_str("AppleLocale"))
                .and_then(|value| value.downcast::<NSString>().ok())
                .map(|locale| locale.to_string());
            (languages, apple_locale)
        })
        .unwrap_or((None, None));

    global_lang_from_defaults(languages.as_deref(), apple_locale.as_deref()).unwrap_or_else(|| {
        locale_lang(
            &objc2_foundation::NSLocale::systemLocale()
                .languageCode()
                .to_string(),
        )
    })
}

#[cfg(not(target_os = "macos"))]
pub fn global_system_lang() -> Lang {
    system_lang()
}

#[cfg(windows)]
pub fn system_lang() -> Lang {
    use windows::Win32::Globalization::GetUserDefaultUILanguage;

    let language_id = unsafe { GetUserDefaultUILanguage() };
    match language_id & 0x3ff {
        0x04 => Lang::ZhHans, // LANG_CHINESE, including Traditional
        _ => Lang::En,
    }
}

#[cfg(not(any(target_os = "macos", windows)))]
pub fn system_lang() -> Lang {
    posix_ui_lang(|name| std::env::var(name).ok())
}

#[cfg(any(test, not(any(target_os = "macos", windows))))]
fn posix_ui_lang(read_locale: impl Fn(&str) -> Option<String>) -> Lang {
    // LC_ALL, then LC_MESSAGES, then LANG selects the process locale. GNU
    // LANGUAGE is a colon-separated override of that locale, but gettext
    // ignores it in the C and POSIX locales. An explicit non-Chinese value
    // must not fall through to a lower-priority variable.
    let locale = ["LC_ALL", "LC_MESSAGES", "LANG"]
        .into_iter()
        .filter_map(|name| read_locale(name))
        .find(|value| !value.trim().is_empty());
    let base = locale.as_deref().map_or(Lang::En, locale_lang);
    // With none of LC_ALL, LC_MESSAGES, and LANG set, the process locale is
    // the default C locale, so LANGUAGE is ignored there as well.
    if locale.as_deref().is_none_or(is_c_locale) {
        return base;
    }
    read_locale("LANGUAGE")
        .filter(|value| !value.trim().is_empty())
        .map_or(base, |value| locale_lang(&value))
}

/// Select from an ordered app-aware macOS language list.
#[cfg(any(test, target_os = "macos"))]
fn effective_lang<'a>(languages: impl IntoIterator<Item = &'a str>) -> Option<Lang> {
    languages.into_iter().next().map(locale_lang)
}

/// Select the device language from the global defaults-domain values.
///
/// Only the first global `AppleLanguages` item is considered. `AppleLocale`
/// is a fallback for systems whose global language list is absent; callers
/// must not pass the application-aware list here.
#[cfg(any(test, target_os = "macos"))]
fn global_lang_from_defaults(
    apple_languages: Option<&[String]>,
    apple_locale: Option<&str>,
) -> Option<Lang> {
    apple_languages
        .and_then(|languages| {
            languages
                .iter()
                .find(|language| !language.trim().is_empty())
        })
        .map(|language| locale_lang(language))
        .or_else(|| {
            apple_locale
                .filter(|locale| !locale.trim().is_empty())
                .map(locale_lang)
        })
}

#[cfg(any(test, not(any(target_os = "macos", windows))))]
fn is_c_locale(value: &str) -> bool {
    matches!(value.trim(), "C" | "POSIX")
}

#[cfg(any(test, not(windows)))]
fn locale_lang(value: &str) -> Lang {
    let language = value.trim().split(['-', '_', '.', '@', ':']).next();
    if language.is_some_and(|language| language.eq_ignore_ascii_case("zh")) {
        Lang::ZhHans
    } else {
        Lang::En
    }
}

/// Replace `{name}` placeholders in a message template.
///
/// The template is scanned once so braces that arrive through a user value
/// (file names, headings, errors) are always copied literally. A marker is
/// replaced only when its complete name is an actual argument; unknown and
/// malformed markers stay in the message as written.
pub fn interpolate(template: &str, args: &[(&str, String)]) -> String {
    let mut output = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(open) = rest.find('{') {
        output.push_str(&rest[..open]);
        let candidate = &rest[open + 1..];
        let Some(close) = candidate.find('}') else {
            output.push_str(&rest[open..]);
            return output;
        };
        let name = &candidate[..close];
        if let Some((_, value)) = args.iter().find(|(arg, _)| *arg == name) {
            output.push_str(value);
        } else {
            output.push('{');
            output.push_str(name);
            output.push('}');
        }
        rest = &candidate[close + 1..];
    }
    output.push_str(rest);
    output
}

#[macro_export]
macro_rules! tr {
    ($zh:literal, $en:literal $(,)?) => {
        match $crate::i18n::lang() {
            $crate::i18n::Lang::ZhHans => $zh,
            $crate::i18n::Lang::En => $en,
        }
    };
}

#[macro_export]
macro_rules! trf {
    ($zh:literal, $en:literal $(, $name:ident = $value:expr)* $(,)?) => {{
        let template = $crate::tr!($zh, $en);
        let args: &[(&str, String)] = &[$((stringify!($name), ($value).to_string())),*];
        $crate::i18n::interpolate(template, args)
    }};
}

#[macro_export]
macro_rules! trn {
    ($zh_one:literal, $zh_other:literal, $en_one:literal, $en_other:literal, $count:ident = $value:expr $(,)?) => {{
        let count = $value;
        let template = match $crate::i18n::lang() {
            $crate::i18n::Lang::ZhHans => {
                if count == 1 {
                    $zh_one
                } else {
                    $zh_other
                }
            }
            $crate::i18n::Lang::En => {
                if count == 1 {
                    $en_one
                } else {
                    $en_other
                }
            }
        };
        $crate::i18n::interpolate(template, &[(stringify!($count), count.to_string())])
    }};
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn locale_detection_uses_chinese_only_for_chinese_language_tags() {
        for locale in [
            "zh",
            "zh_CN.UTF-8",
            "zh-Hans-CN",
            "zh-Hant-TW",
            "ZH_TW",
            "zh_CN:en",
        ] {
            assert_eq!(locale_lang(locale), Lang::ZhHans, "{locale}");
        }
        for locale in [
            "en-GB",
            "C",
            "C.UTF-8",
            "POSIX",
            "fr_FR.UTF-8",
            "zhother",
            "",
        ] {
            assert_eq!(locale_lang(locale), Lang::En, "{locale}");
        }
    }

    #[test]
    fn mac_effective_and_global_language_selection_use_their_own_first_item() {
        // These tests exercise the selection rules with in-memory lists. They
        // do not read or write the host's NSUserDefaults domains.
        let effective = ["en-US", "zh-Hans"];
        let global = vec!["zh-Hans".to_owned(), "en".to_owned()];

        assert_eq!(effective_lang(effective), Some(Lang::En));
        assert_eq!(
            global_lang_from_defaults(Some(&global), Some("en_US")),
            Some(Lang::ZhHans)
        );
    }

    #[test]
    fn mac_global_selection_falls_back_without_using_the_app_aware_list() {
        let effective = ["en".to_owned()];
        assert_eq!(
            effective_lang(effective.iter().map(String::as_str)),
            Some(Lang::En)
        );
        assert_eq!(
            global_lang_from_defaults(None, Some("zh_CN")),
            Some(Lang::ZhHans)
        );
        assert_eq!(
            global_lang_from_defaults(Some(&[]), Some("en_US")),
            Some(Lang::En)
        );
        assert_eq!(
            global_lang_from_defaults(Some(&["".to_owned()]), Some("zh_CN")),
            Some(Lang::ZhHans)
        );
        assert_eq!(global_lang_from_defaults(None, None), None);
    }

    #[test]
    fn posix_uses_the_first_nonempty_ui_locale_even_if_it_is_not_chinese() {
        let detect = |locales: [Option<&str>; 4]| {
            posix_ui_lang(|name| {
                let index = ["LANGUAGE", "LC_ALL", "LC_MESSAGES", "LANG"]
                    .iter()
                    .position(|key| *key == name)?;
                locales[index].map(str::to_owned)
            })
        };

        assert_eq!(
            detect([None, Some("C"), Some("zh_CN"), Some("zh_CN")]),
            Lang::En
        );
        assert_eq!(detect([None, None, Some("fr_FR"), Some("zh_CN")]), Lang::En);
        assert_eq!(
            detect([None, None, Some("C.UTF-8"), Some("zh_CN")]),
            Lang::En
        );
        assert_eq!(
            detect([None, Some(""), Some("zh_TW"), Some("en")]),
            Lang::ZhHans
        );
        assert_eq!(
            detect([None, None, Some("  "), Some("zh_CN")]),
            Lang::ZhHans
        );
        assert_eq!(detect([None, None, None, None]), Lang::En);
        assert_eq!(detect([Some("zh_CN"), None, None, None]), Lang::En);
        assert_eq!(
            detect([Some("zh_CN:en"), None, None, Some("en_US.UTF-8"),]),
            Lang::ZhHans
        );
        assert_eq!(detect([Some("fr_FR"), Some("zh_CN"), None, None]), Lang::En);
        // LANGUAGE is a preference list, but the product follows only its
        // primary UI locale rather than searching it for a supported catalog.
        assert_eq!(
            detect([Some("ja_JP:zh_CN"), Some("en_US.UTF-8"), None, None]),
            Lang::En
        );
        // GNU gettext ignores LANGUAGE while the selected locale is C or
        // POSIX, but C.UTF-8 is a normal locale and may use LANGUAGE.
        assert_eq!(
            detect([Some("zh_CN"), Some("C"), None, Some("en_US")]),
            Lang::En
        );
        assert_eq!(
            detect([Some("zh_CN"), Some("C.UTF-8"), None, Some("en_US"),]),
            Lang::ZhHans
        );
        assert_eq!(detect([Some(""), Some("POSIX"), None, None]), Lang::En);
    }

    #[test]
    fn messages_switch_language() {
        with_lang(Lang::ZhHans, || assert_eq!(tr!("保存", "Save"), "保存"));
        with_lang(Lang::En, || assert_eq!(tr!("保存", "Save"), "Save"));
    }

    #[test]
    fn interpolates_named_placeholders() {
        let message = trf!(
            "无法读取 {path}：{error}",
            "Couldn't read {path}: {error}",
            path = "/notes/a.md",
            error = "permission denied",
        );
        let expected = match lang() {
            Lang::ZhHans => "无法读取 /notes/a.md：permission denied",
            Lang::En => "Couldn't read /notes/a.md: permission denied",
        };
        assert_eq!(message, expected);
    }

    #[test]
    fn interpolation_is_single_pass_for_user_values() {
        let message = interpolate(
            "{path}: {error}",
            &[
                ("error", "{path}: denied".to_owned()),
                ("path", "/notes/{error}.md".to_owned()),
            ],
        );
        assert_eq!(message, "/notes/{error}.md: {path}: denied");
    }

    #[test]
    fn interpolation_keeps_unknown_and_malformed_markers_literal() {
        assert_eq!(
            interpolate(
                "A{path}B {path2} {format:?} {bad-name} {} {unclosed",
                &[
                    ("path", "/tmp/a.md".to_owned()),
                    ("format", "Png".to_owned())
                ],
            ),
            "A/tmp/a.mdB {path2} {format:?} {bad-name} {} {unclosed",
        );
        assert_eq!(interpolate("hello {name}", &[]), "hello {name}",);
    }

    #[test]
    fn bilingual_interpolation_keeps_braces_in_paths_headings_and_errors() {
        let path = "/notes/{error}/# 标题 {path}.md";
        let error = "could not read {path}: {format:?}";
        with_lang(Lang::ZhHans, || {
            assert_eq!(
                trf!(
                    "无法读取 {path}：{error}",
                    "Couldn't read {path}: {error}",
                    path = path,
                    error = error,
                ),
                "无法读取 /notes/{error}/# 标题 {path}.md：could not read {path}: {format:?}",
            );
        });
        with_lang(Lang::En, || {
            assert_eq!(
                trf!(
                    "无法读取 {path}：{error}",
                    "Couldn't read {path}: {error}",
                    path = path,
                    error = error,
                ),
                "Couldn't read /notes/{error}/# 标题 {path}.md: could not read {path}: {format:?}",
            );
        });
    }

    #[test]
    fn plural_messages_use_the_right_form() {
        with_lang(Lang::En, || {
            assert_eq!(
                trn!(
                    "{count} 处匹配",
                    "{count} 处匹配",
                    "{count} match",
                    "{count} matches",
                    count = 1,
                ),
                "1 match",
            );
            assert_eq!(
                trn!(
                    "{count} 处匹配",
                    "{count} 处匹配",
                    "{count} match",
                    "{count} matches",
                    count = 3,
                ),
                "3 matches",
            );
        });
        with_lang(Lang::ZhHans, || {
            assert_eq!(
                trn!(
                    "{count} 处匹配",
                    "{count} 处匹配",
                    "{count} match",
                    "{count} matches",
                    count = 3,
                ),
                "3 处匹配",
            );
        });
    }
}
