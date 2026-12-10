//! Runtime harness for the production writing-preference state.
//!
//! `preferences.rs` is included from the product tree. Its current save/load
//! path is exercised against fresh temporary application-data directories,
//! including restart, corruption, future versions, and atomic replacement.

// The included production module uses the crate-localized `tr!` macro. The
// persistence tests assert error kinds and persisted bytes rather than copy,
// so a pass-through shim keeps this headless crate independent of the platform
// language adapter.
macro_rules! tr {
    ($zh:literal, $en:literal $(,)?) => {
        $en
    };
}

#[path = "../../../../src/durability.rs"]
pub mod durability;

#[path = "../../../../src/diagnostics.rs"]
pub mod diagnostics;

#[path = "../../../../src/app/preferences.rs"]
#[allow(dead_code)]
pub mod preferences;

#[cfg(test)]
mod tests {
    use super::preferences::{FontPreference, WritingPreferences, load, save};
    use std::fs;
    use tempfile::tempdir;

    const CURRENT_FILE: &str = "writing-prefs.v2";

    fn configured() -> WritingPreferences {
        WritingPreferences {
            font: FontPreference::Mono,
            font_size: 19.,
            content_width: 920.,
        }
    }

    fn state_names(state: &std::path::Path) -> Vec<String> {
        let mut names = fs::read_dir(state)
            .unwrap()
            .map(|entry| {
                entry
                    .unwrap()
                    .file_name()
                    .into_string()
                    .expect("state file names should be UTF-8")
            })
            .collect::<Vec<_>>();
        names.sort();
        names
    }

    #[test]
    fn writing_settings_survive_simulated_restart() {
        let state = tempdir().unwrap();
        let expected = configured();
        save(Some(state.path()), &expected).unwrap();

        assert_eq!(load(Some(state.path())), expected);
        assert_eq!(state_names(state.path()), [CURRENT_FILE]);
        let saved = fs::read_to_string(state.path().join(CURRENT_FILE)).unwrap();
        assert!(saved.starts_with("version=2\nschema=2\nkind=writing-preferences\n"));
    }

    #[test]
    fn save_atomically_replaces_the_current_file() {
        let state = tempdir().unwrap();
        let path = state.path().join(CURRENT_FILE);
        fs::write(
            &path,
            "version=2\nschema=2\nkind=writing-preferences\nfont=system\nsize=15\nwidth=760\n",
        )
        .unwrap();

        save(Some(state.path()), &configured()).unwrap();
        assert_eq!(load(Some(state.path())), configured());
        assert_eq!(state_names(state.path()), [CURRENT_FILE]);
    }

    #[test]
    fn old_versions_are_not_read_compatibly() {
        let state = tempdir().unwrap();
        fs::write(
            state.path().join(CURRENT_FILE),
            "version=1\nfont=serif\nsize=18\nwidth=880\n",
        )
        .unwrap();

        assert_eq!(load(Some(state.path())), WritingPreferences::default());
        let error = save(Some(state.path()), &configured()).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
    }

    #[test]
    fn corrupt_current_state_falls_back_without_touching_the_file() {
        let state = tempdir().unwrap();
        let path = state.path().join(CURRENT_FILE);
        let corrupt =
            "version=2\nschema=2\nkind=other-preferences\nfont=mono\nsize=20\nwidth=960\n";
        fs::write(&path, corrupt).unwrap();

        assert_eq!(load(Some(state.path())), WritingPreferences::default());
        let error = save(Some(state.path()), &configured()).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
        assert_eq!(fs::read_to_string(path).unwrap(), corrupt);
    }

    #[test]
    fn current_state_requires_its_schema_and_kind() {
        let state = tempdir().unwrap();
        fs::write(
            state.path().join(CURRENT_FILE),
            "version=2\nfont=mono\nsize=20\nwidth=960\n",
        )
        .unwrap();

        assert_eq!(load(Some(state.path())), WritingPreferences::default());
    }

    #[test]
    fn unknown_fields_are_dropped_on_the_next_current_write() {
        let state = tempdir().unwrap();
        let path = state.path().join(CURRENT_FILE);
        fs::write(
            &path,
            "version=2\nschema=2\nkind=writing-preferences\nfont=serif\nsize=18\nwidth=880\nfuture=discard-me\n",
        )
        .unwrap();

        save(Some(state.path()), &configured()).unwrap();
        let saved = fs::read_to_string(path).unwrap();
        assert!(!saved.contains("future=discard-me"));
        assert_eq!(load(Some(state.path())), configured());
    }

    #[test]
    fn newer_version_is_never_overwritten() {
        let state = tempdir().unwrap();
        let path = state.path().join(CURRENT_FILE);
        let future = "version=3\nschema=3\nkind=writing-preferences\nfuture=true\n";
        fs::write(&path, future).unwrap();

        assert_eq!(load(Some(state.path())), WritingPreferences::default());
        let error = save(Some(state.path()), &configured()).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::Unsupported);
        assert_eq!(fs::read_to_string(path).unwrap(), future);
    }

    #[test]
    fn newer_envelope_schema_is_never_overwritten() {
        let state = tempdir().unwrap();
        let path = state.path().join(CURRENT_FILE);
        let future = "version=2\nschema=3\nkind=writing-preferences\nfuture=true\n";
        fs::write(&path, future).unwrap();

        assert_eq!(load(Some(state.path())), WritingPreferences::default());
        let error = save(Some(state.path()), &configured()).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::Unsupported);
        assert_eq!(fs::read_to_string(path).unwrap(), future);
    }

    #[test]
    fn oversized_current_state_is_not_read_or_overwritten() {
        let state = tempdir().unwrap();
        let path = state.path().join(CURRENT_FILE);
        let oversized = vec![b'x'; 300 * 1024];
        fs::write(&path, &oversized).unwrap();

        assert_eq!(load(Some(state.path())), WritingPreferences::default());
        let error = save(Some(state.path()), &configured()).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
        assert_eq!(fs::read(path).unwrap(), oversized);
    }

    #[cfg(unix)]
    #[test]
    fn current_state_symlink_is_neither_read_nor_replaced() {
        use std::os::unix::fs::symlink;

        let state = tempdir().unwrap();
        let target = state.path().join("outside-current-state");
        let target_text =
            "version=2\nschema=2\nkind=writing-preferences\nfont=serif\nsize=18\nwidth=880\n";
        fs::write(&target, target_text).unwrap();
        let current = state.path().join(CURRENT_FILE);
        symlink(&target, &current).unwrap();

        assert_eq!(load(Some(state.path())), WritingPreferences::default());
        let error = save(Some(state.path()), &configured()).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
        assert_eq!(fs::read_to_string(target).unwrap(), target_text);
        assert!(
            fs::symlink_metadata(current)
                .unwrap()
                .file_type()
                .is_symlink()
        );
    }

    #[cfg(unix)]
    #[test]
    fn state_directory_and_file_are_private() {
        use std::os::unix::fs::PermissionsExt;

        let state = tempdir().unwrap();
        save(Some(state.path()), &configured()).unwrap();
        let directory_mode = fs::metadata(state.path()).unwrap().permissions().mode() & 0o777;
        let file_mode = fs::metadata(state.path().join(CURRENT_FILE))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(directory_mode, 0o700);
        assert_eq!(file_mode, 0o600);
    }
}
