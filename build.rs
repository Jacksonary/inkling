//! Emits compiled-profile metadata and embeds the Windows application icon.
//! No Windows icon work runs on other platforms.

use std::env;

fn emit_compiled_profile() {
    // Cargo sets these for every build script. Keep the values in the compiled
    // artifact so package verification can reject Debug binaries without
    // launching the GUI or adding a public CLI entry.
    for name in ["PROFILE", "OPT_LEVEL", "DEBUG"] {
        let value = env::var(name).unwrap_or_else(|_| "unknown".to_owned());
        println!("cargo:rustc-env=INKLING_COMPILED_{name}={value}");
        println!("cargo:rerun-if-env-changed={name}");
    }
}

fn main() {
    emit_compiled_profile();

    #[cfg(windows)]
    {
        use winres::VersionInfo;

        let icon = "assets/icons/app/windows/inkling.ico";
        let version = env::var("CARGO_PKG_VERSION").expect("Cargo package version");
        let [major, minor, patch] = ["MAJOR", "MINOR", "PATCH"].map(|part| {
            env::var(format!("CARGO_PKG_VERSION_{part}"))
                .expect("Cargo package version component")
                .parse::<u16>()
                .expect("each Windows version resource component must be at most 65535")
        });
        let numeric =
            (u64::from(major) << 48) | (u64::from(minor) << 32) | (u64::from(patch) << 16);
        let prerelease = env::var("CARGO_PKG_VERSION_PRE").is_ok_and(|value| !value.is_empty());
        println!("cargo:rerun-if-changed={icon}");
        let mut res = winres::WindowsResource::new();
        res.set_icon(icon);
        res.set("FileVersion", &version);
        res.set("ProductVersion", &version);
        res.set_version_info(VersionInfo::FILEVERSION, numeric);
        res.set_version_info(VersionInfo::PRODUCTVERSION, numeric);
        // VS_FF_PRERELEASE marks the fixed fields as a development release.
        res.set_version_info(VersionInfo::FILEFLAGS, if prerelease { 0x02 } else { 0 });
        // Keep Explorer/Task Manager metadata aligned with the brand name
        // instead of the lowercase Cargo package name.
        res.set("ProductName", "Inkling");
        res.set("FileDescription", "Inkling");
        res.set("OriginalFilename", "Inkling.exe");
        if let Err(err) = res.compile() {
            panic!("failed to embed Windows icon: {err}");
        }
    }
}
