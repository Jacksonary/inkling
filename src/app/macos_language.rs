//! macOS bundle localization override.
//!
//! The bundle name (`CFBundleName` / `CFBundleDisplayName`) is resolved by
//! Launch Services from the app's `AppleLanguages` preference, before any of
//! Inkling's own code runs. The in-app language is stored separately in
//! `language.v1`, so we mirror the user's explicit choice into the app-domain
//! defaults as well. The bundle name then matches the UI language after the
//! next launch.
//!
//! "Follow system" removes the override, letting macOS pick the bundle
//! localization from the device language again. A first launch has no
//! `language.v1`, so startup does not touch an OS per-app language choice.
//!
//! A write followed by a failed `language.v1` save must restore the exact
//! app-domain value from before the write. Reading through
//! `objectForKey:` would include the global fallback and would turn an absent
//! app-domain value into an inherited global array; the transaction therefore
//! snapshots the persistent app domain named by the same bundle identifier (or
//! process-name fallback) that `standardUserDefaults` writes.
#![cfg(target_os = "macos")]

use std::io;

use objc2::{rc::Retained, runtime::AnyObject};
use objc2_foundation::{NSArray, NSString, NSUserDefaults};
#[cfg(not(test))]
use objc2_foundation::{NSBundle, NSProcessInfo};

use super::language::{LanguagePreference, SaveOutcome};

const APPLE_LANGUAGES_KEY: &str = "AppleLanguages";

/// The `AppleLanguages` value that matches a UI language preference.
///
/// `None` means "follow the device language", i.e. remove the app-domain
/// override instead of writing one.
pub(super) fn override_languages(
    preference: LanguagePreference,
) -> Option<&'static [&'static str]> {
    match preference {
        LanguagePreference::System => None,
        // Apple language tags are matched case-insensitively, but the
        // canonical tag for Simplified Chinese is `zh-Hans`.
        LanguagePreference::ZhHans => Some(&["zh-Hans"]),
        LanguagePreference::En => Some(&["en"]),
    }
}

/// Why changing the language preference failed.
///
/// The rollback error is kept separate from the primary error so the caller
/// can report the failed change and log a separate failed restore.
#[derive(Debug)]
pub(super) enum ChangeFailure {
    /// The app-domain value could not be read before changing it.
    Snapshot(io::Error),
    /// Writing the app-domain override failed; the snapshot was restored.
    OsWrite {
        error: io::Error,
        rollback: Option<io::Error>,
    },
    /// Committing `language.v1` failed before its rename; the snapshot was
    /// restored.
    StateSave {
        error: io::Error,
        rollback: Option<io::Error>,
    },
}

impl ChangeFailure {
    pub(super) fn rollback_error(&self) -> Option<&io::Error> {
        match self {
            Self::Snapshot(_) => None,
            Self::OsWrite { rollback, .. } | Self::StateSave { rollback, .. } => rollback.as_ref(),
        }
    }

    #[cfg(test)]
    fn primary_error(&self) -> &io::Error {
        match self {
            Self::Snapshot(error) | Self::OsWrite { error, .. } | Self::StateSave { error, .. } => {
                error
            }
        }
    }
}

/// Change the app-domain override and then commit the in-app preference.
///
/// The OS value is written first. A failure before the `language.v1` rename is
/// the commit point restores the exact pre-write app-domain value. Once the
/// rename has committed, including the parent-sync uncertainty case, the new
/// override is kept because disk readers can already see the new preference.
#[cfg(not(test))]
pub(super) fn change_preference(
    preference: LanguagePreference,
    save: impl FnOnce() -> io::Result<SaveOutcome>,
) -> Result<SaveOutcome, ChangeFailure> {
    change_with(&mut SystemDefaults, preference, save)
}

fn change_with<D: AppleLanguagesDomain>(
    domain: &mut D,
    preference: LanguagePreference,
    save: impl FnOnce() -> io::Result<SaveOutcome>,
) -> Result<SaveOutcome, ChangeFailure> {
    let saved = domain.snapshot().map_err(ChangeFailure::Snapshot)?;
    if let Err(error) = domain.write(preference) {
        let rollback = domain.restore(saved.as_ref()).err();
        return Err(ChangeFailure::OsWrite { error, rollback });
    }

    match save() {
        Ok(outcome) => Ok(outcome),
        Err(error) => {
            let rollback = domain.restore(saved.as_ref()).err();
            Err(ChangeFailure::StateSave { error, rollback })
        }
    }
}

trait AppleLanguagesDomain {
    type Value;

    /// Read only the application's persistent domain. `None` means the key is
    /// absent there, even when the global domain supplies an inherited value.
    fn snapshot(&mut self) -> io::Result<Option<Self::Value>>;
    fn write(&mut self, preference: LanguagePreference) -> io::Result<()>;
    fn restore(&mut self, saved: Option<&Self::Value>) -> io::Result<()>;
}

#[cfg(not(test))]
struct SystemDefaults;

#[cfg(not(test))]
impl AppleLanguagesDomain for SystemDefaults {
    type Value = Retained<AnyObject>;

    fn snapshot(&mut self) -> io::Result<Option<Self::Value>> {
        let defaults = NSUserDefaults::standardUserDefaults();
        let domain_name = NSString::from_str(&application_domain_name());
        let Some(domain) = defaults.persistentDomainForName(&domain_name) else {
            return Ok(None);
        };
        Ok(domain.objectForKey(&NSString::from_str(APPLE_LANGUAGES_KEY)))
    }

    fn write(&mut self, preference: LanguagePreference) -> io::Result<()> {
        set_override(preference)
    }

    fn restore(&mut self, saved: Option<&Self::Value>) -> io::Result<()> {
        let defaults = NSUserDefaults::standardUserDefaults();
        let key = NSString::from_str(APPLE_LANGUAGES_KEY);
        match saved {
            Some(value) => {
                let object: &AnyObject = &**value;
                // SAFETY: `value` came from this same persistent domain and is
                // a property-list object, which is what this API accepts.
                unsafe {
                    defaults.setObject_forKey(Some(object), &key);
                }
            }
            None => defaults.removeObjectForKey(&key),
        }
        synchronize(&defaults)
    }
}

/// Write or remove the app-domain `AppleLanguages` preference.
///
/// This only affects the bundle localization on the next launch; the running
/// process keeps its current `CFBundle` localization. Errors are reported as
/// `io::Error` so callers can surface the same "couldn't save" alert they use
/// for `language.v1`.
pub(super) fn set_override(preference: LanguagePreference) -> io::Result<()> {
    let key = NSString::from_str(APPLE_LANGUAGES_KEY);
    let defaults = NSUserDefaults::standardUserDefaults();

    match override_languages(preference) {
        None => defaults.removeObjectForKey(&key),
        Some(languages) => {
            let values: Vec<_> = languages
                .iter()
                .map(|language| NSString::from_str(language))
                .collect();
            let array: Retained<NSArray<NSString>> = NSArray::from_retained_slice(&values);
            // SAFETY: `setObject:forKey:` stores a property-list value; the
            // value here is an `NSArray<NSString>`, which is a valid
            // property-list object. `&array` upcasts to `AnyObject` through
            // the generated `Deref` chain.
            let object: &AnyObject = &array;
            unsafe {
                defaults.setObject_forKey(Some(object), &key);
            }
        }
    }

    synchronize(&defaults)
}

fn synchronize(defaults: &NSUserDefaults) -> io::Result<()> {
    // `synchronize` is deprecated on modern macOS, but it is still the only
    // way to block until the write reaches disk. Keep it so a crash right
    // after the preference change cannot lose the override.
    if !defaults.synchronize() {
        return Err(io::Error::other(crate::tr!(
            "无法写入 macOS 语言偏好",
            "Couldn't write the macOS language preference"
        )));
    }
    Ok(())
}

/// The preferences domain that `standardUserDefaults` writes.
///
/// Bundled apps use `CFBundleIdentifier`. Core Foundation falls back to the
/// process name for an unbundled command-line binary, so the snapshot and
/// rollback must use the same fallback instead of assuming a bundle exists.
#[cfg(not(test))]
fn application_domain_name() -> String {
    let bundle_id = NSBundle::mainBundle()
        .bundleIdentifier()
        .map(|identifier| identifier.to_string());
    let process_name = NSProcessInfo::processInfo().processName().to_string();
    application_domain_name_from(bundle_id.as_deref(), &process_name)
}

fn application_domain_name_from(bundle_id: Option<&str>, process_name: &str) -> String {
    bundle_id
        .filter(|identifier| !identifier.trim().is_empty())
        .unwrap_or(process_name)
        .to_owned()
}

#[cfg(test)]
mod tests {
    use std::{cell::Cell, io, rc::Rc};

    use super::*;

    #[derive(Clone, Debug, PartialEq, Eq)]
    enum RawLanguages {
        Strings(Vec<String>),
        Unexpected(String),
    }

    struct MemoryDefaults {
        app: Option<RawLanguages>,
        global: Option<RawLanguages>,
        fail_write: bool,
        fail_restore: bool,
    }

    impl MemoryDefaults {
        fn new(app: Option<RawLanguages>) -> Self {
            Self {
                app,
                global: None,
                fail_write: false,
                fail_restore: false,
            }
        }
    }

    impl AppleLanguagesDomain for MemoryDefaults {
        type Value = RawLanguages;

        fn snapshot(&mut self) -> io::Result<Option<Self::Value>> {
            Ok(self.app.clone())
        }

        fn write(&mut self, preference: LanguagePreference) -> io::Result<()> {
            self.app = match preference {
                LanguagePreference::System => None,
                LanguagePreference::ZhHans => {
                    Some(RawLanguages::Strings(vec!["zh-Hans".to_owned()]))
                }
                LanguagePreference::En => Some(RawLanguages::Strings(vec!["en".to_owned()])),
            };
            if self.fail_write {
                Err(io::Error::from(io::ErrorKind::PermissionDenied))
            } else {
                Ok(())
            }
        }

        fn restore(&mut self, saved: Option<&Self::Value>) -> io::Result<()> {
            if self.fail_restore {
                return Err(io::Error::from(io::ErrorKind::Other));
            }
            self.app = saved.cloned();
            Ok(())
        }
    }

    fn pre_commit_error() -> io::Error {
        io::Error::from(io::ErrorKind::InvalidData)
    }

    #[test]
    fn following_the_system_removes_the_override() {
        assert_eq!(override_languages(LanguagePreference::System), None);
    }

    #[test]
    fn simplified_chinese_maps_to_zh_hans() {
        assert_eq!(
            override_languages(LanguagePreference::ZhHans),
            Some(&["zh-Hans"][..])
        );
    }

    #[test]
    fn english_maps_to_en() {
        assert_eq!(
            override_languages(LanguagePreference::En),
            Some(&["en"][..])
        );
    }

    #[test]
    fn bundled_apps_use_their_bundle_identifier_as_the_defaults_domain() {
        assert_eq!(
            application_domain_name_from(Some("local.inkling.app"), "inkling"),
            "local.inkling.app"
        );
    }

    #[test]
    fn unbundled_binaries_fall_back_to_the_process_name() {
        assert_eq!(application_domain_name_from(None, "inkling"), "inkling");
        assert_eq!(
            application_domain_name_from(Some("  "), "inkling"),
            "inkling"
        );
    }

    #[test]
    fn pre_commit_failure_restores_an_absent_app_value_without_inheriting_global() {
        let mut domain = MemoryDefaults {
            app: None,
            global: Some(RawLanguages::Strings(vec![
                "zh-Hans".to_owned(),
                "en".to_owned(),
            ])),
            fail_write: false,
            fail_restore: false,
        };

        let result = change_with(&mut domain, LanguagePreference::En, || {
            Err(pre_commit_error())
        });

        assert!(matches!(result, Err(ChangeFailure::StateSave { .. })));
        assert_eq!(domain.app, None);
        assert_eq!(
            domain.global,
            Some(RawLanguages::Strings(vec![
                "zh-Hans".to_owned(),
                "en".to_owned(),
            ]))
        );
    }

    #[test]
    fn pre_commit_failure_restores_the_exact_ordered_plist_value() {
        let raw =
            RawLanguages::Strings(vec!["zh-Hans".to_owned(), "en".to_owned(), "ja".to_owned()]);
        let mut domain = MemoryDefaults::new(Some(raw.clone()));

        let result = change_with(&mut domain, LanguagePreference::En, || {
            Err(pre_commit_error())
        });

        assert!(matches!(result, Err(ChangeFailure::StateSave { .. })));
        assert_eq!(domain.app, Some(raw));
    }

    #[test]
    fn pre_commit_failure_restores_an_override_after_follow_system_removes_it() {
        let raw = RawLanguages::Strings(vec!["en".to_owned(), "zh-Hans".to_owned()]);
        let mut domain = MemoryDefaults::new(Some(raw.clone()));

        let result = change_with(&mut domain, LanguagePreference::System, || {
            Err(pre_commit_error())
        });

        assert!(matches!(result, Err(ChangeFailure::StateSave { .. })));
        assert_eq!(domain.app, Some(raw));
    }

    #[test]
    fn pre_commit_failure_restores_an_unexpected_raw_value() {
        let raw = RawLanguages::Unexpected("legacy string plist value".to_owned());
        let mut domain = MemoryDefaults::new(Some(raw.clone()));

        let result = change_with(&mut domain, LanguagePreference::ZhHans, || {
            Err(pre_commit_error())
        });

        assert!(matches!(result, Err(ChangeFailure::StateSave { .. })));
        assert_eq!(domain.app, Some(raw));
    }

    #[test]
    fn os_write_failure_restores_the_exact_value_and_does_not_save_state() {
        let raw = RawLanguages::Strings(vec!["en".to_owned(), "zh-Hans".to_owned()]);
        let mut domain = MemoryDefaults::new(Some(raw.clone()));
        domain.fail_write = true;
        let saved = Rc::new(Cell::new(false));
        let saved_flag = saved.clone();

        let result = change_with(&mut domain, LanguagePreference::ZhHans, || {
            saved_flag.set(true);
            Ok(SaveOutcome::Durable)
        });

        assert!(matches!(result, Err(ChangeFailure::OsWrite { .. })));
        assert!(
            !saved.get(),
            "state must not be saved after an OS write failure"
        );
        assert_eq!(domain.app, Some(raw));
    }

    #[test]
    fn committed_but_uncertain_keeps_the_new_override() {
        let mut domain = MemoryDefaults::new(Some(RawLanguages::Strings(vec![
            "zh-Hans".to_owned(),
            "en".to_owned(),
        ])));

        let result = change_with(&mut domain, LanguagePreference::En, || {
            Ok(SaveOutcome::CommittedButUncertain(io::Error::from(
                io::ErrorKind::PermissionDenied,
            )))
        })
        .expect("the committed preference is kept");

        assert_eq!(
            result.durability_error().map(io::Error::kind),
            Some(io::ErrorKind::PermissionDenied)
        );
        assert_eq!(
            domain.app,
            Some(RawLanguages::Strings(vec!["en".to_owned()]))
        );
    }

    #[test]
    fn durable_save_keeps_the_new_override() {
        let mut domain = MemoryDefaults::new(None);

        let result = change_with(&mut domain, LanguagePreference::ZhHans, || {
            Ok(SaveOutcome::Durable)
        })
        .expect("durable save");

        assert!(result.durability_error().is_none());
        assert_eq!(
            domain.app,
            Some(RawLanguages::Strings(vec!["zh-Hans".to_owned()]))
        );
    }

    #[test]
    fn an_matching_os_value_still_saves_the_in_app_preference() {
        let mut domain = MemoryDefaults::new(Some(RawLanguages::Strings(vec!["en".to_owned()])));
        let saved = Rc::new(Cell::new(false));
        let saved_flag = saved.clone();

        change_with(&mut domain, LanguagePreference::En, || {
            saved_flag.set(true);
            Ok(SaveOutcome::Durable)
        })
        .expect("matching OS value must not skip the state save");

        assert!(saved.get());
    }

    #[test]
    fn failed_restore_is_reported_separately_from_the_primary_failure() {
        let mut domain =
            MemoryDefaults::new(Some(RawLanguages::Strings(vec!["zh-Hans".to_owned()])));
        domain.fail_write = true;
        domain.fail_restore = true;

        let result = change_with(&mut domain, LanguagePreference::En, || {
            Ok(SaveOutcome::Durable)
        });

        let Err(failure) = result else {
            panic!("write failure must be reported");
        };
        assert_eq!(
            failure.rollback_error().map(io::Error::kind),
            Some(io::ErrorKind::Other)
        );
        assert_eq!(
            failure.primary_error().kind(),
            io::ErrorKind::PermissionDenied
        );
    }
}
