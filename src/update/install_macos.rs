//! User-authorized replacement of a writable, signed Inkling app bundle.

use super::{
    AvailableUpdate, MAX_MANIFEST_BYTES, MAX_SIGNATURE_BYTES, PUBLIC_KEY, Target, UpdateError,
    current_version, is_configured, verify_manifest, write_verified_artifact,
};
use rustix::fs::{Access, CWD, Mode, OFlags, RenameFlags, access, open, renameat_with};
use semver::Version;
use serde::{Deserialize, Serialize};
use std::ffi::{OsStr, OsString};
use std::fs::{self, DirBuilder, File, Metadata, TryLockError};
use std::io::{self, Read, Seek, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};
use tempfile::{Builder, TempDir};

const BUNDLE: &str = "Inkling.app";
const EXECUTABLE: &str = "Contents/MacOS/Inkling";
const ARCHIVE: &str = "update.zip";
const TICKET: &str = "authorization.json";
const DATA_DIR_ENV: &str = "INKLING_DATA_DIR";
const STAGE_PREFIX: &str = ".inkling-install-";
const MAX_TICKET_BYTES: u64 = 4 * (MAX_MANIFEST_BYTES + MAX_SIGNATURE_BYTES) + 4096;
const AUTHORIZATION: &[u8] = b"Inkling install and restart\n";
const BUNDLE_IDENTIFIER: &str = "local.inkling.app";
const DEVELOPER_ID: &str =
    "anchor apple generic and certificate leaf[field.1.2.840.113635.100.6.1.13] exists";

unsafe extern "C" {
    fn geteuid() -> u32;
    fn getppid() -> i32;
}

#[derive(Debug)]
pub(crate) enum InstallError {
    Unsupported,
    Changed,
    InvalidAuthorization,
    Verification(&'static str),
    Update(UpdateError),
    Io(io::Error),
    RollbackChanged { backup: PathBuf },
    RollbackFailed { backup: PathBuf, error: io::Error },
}

impl std::fmt::Display for InstallError {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unsupported => {
                out.write_str("This Inkling installation requires a manual update")
            }
            Self::Changed => out.write_str("The installed app changed before the update"),
            Self::InvalidAuthorization => out.write_str("Invalid update authorization"),
            Self::Verification(step) => write!(out, "Could not verify the macOS update ({step})"),
            Self::Update(error) => error.fmt(out),
            Self::Io(error) => error.fmt(out),
            Self::RollbackChanged { backup } => write!(
                out,
                "An app moved during restart. Check the recovery location at {} before replacing either bundle",
                backup.display()
            ),
            Self::RollbackFailed { backup, error } => {
                write!(
                    out,
                    "Could not restore the previous app at {}: {error}",
                    backup.display()
                )
            }
        }
    }
}

impl std::error::Error for InstallError {}

impl From<io::Error> for InstallError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

impl From<UpdateError> for InstallError {
    fn from(error: UpdateError) -> Self {
        Self::Update(error)
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
struct FileIdentity {
    device: u64,
    inode: u64,
}

impl From<&Metadata> for FileIdentity {
    fn from(metadata: &Metadata) -> Self {
        Self {
            device: metadata.dev(),
            inode: metadata.ino(),
        }
    }
}

#[derive(PartialEq, Eq, Serialize, Deserialize)]
struct BundleIdentity {
    app: FileIdentity,
    executable: FileIdentity,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Ticket {
    target: BundleIdentity,
    version: String,
    manifest: Vec<u8>,
    signature: Vec<u8>,
}

// A directory or an executable moved into place by another process is a
// different install even if its bundle ID is the same.
fn bundle_identity(path: &Path) -> Result<BundleIdentity, InstallError> {
    let app = fs::symlink_metadata(path)?;
    let executable = path.join(EXECUTABLE);
    let executable_meta = fs::symlink_metadata(&executable)?;
    if !app.is_dir()
        || !executable_meta.is_file()
        || app.dev() != executable_meta.dev()
        || executable.canonicalize()? != executable
    {
        return Err(InstallError::Unsupported);
    }
    Ok(BundleIdentity {
        app: (&app).into(),
        executable: (&executable_meta).into(),
    })
}

fn user_id() -> u32 {
    // SAFETY: geteuid has no arguments and returns a scalar.
    unsafe { geteuid() }
}

fn parent_pid() -> i32 {
    // SAFETY: getppid has no arguments and returns a scalar.
    unsafe { getppid() }
}

fn eligible_bundle() -> Result<PathBuf, InstallError> {
    let user = user_id();
    if user == 0 || !is_configured() {
        return Err(InstallError::Unsupported);
    }
    let exe = std::env::current_exe()?;
    let bundle = exe.ancestors().nth(3).ok_or(InstallError::Unsupported)?;
    let parent = bundle.parent().ok_or(InstallError::Unsupported)?;
    let user_applications = std::env::home_dir().map(|directory| directory.join("Applications"));
    if bundle.file_name() != Some(OsStr::new(BUNDLE))
        || bundle.join(EXECUTABLE) != exe
        || (parent != Path::new("/Applications") && Some(parent) != user_applications.as_deref())
        || fs::symlink_metadata(bundle)?.uid() != user
        || bundle.canonicalize()? != bundle
    {
        return Err(InstallError::Unsupported);
    }
    bundle_identity(bundle)?;
    access(parent, Access::WRITE_OK | Access::EXEC_OK).map_err(|_| InstallError::Unsupported)?;
    access(bundle, Access::WRITE_OK | Access::EXEC_OK).map_err(|_| InstallError::Unsupported)?;
    Ok(bundle.into())
}

/// Cheap checks for displaying the install option. `prepare` verifies the
/// actual publisher, bundle contents, and signed archive off the UI thread.
pub(crate) fn is_eligible_location() -> bool {
    eligible_bundle().is_ok()
}

fn private_dir(parent: &Path) -> io::Result<TempDir> {
    Builder::new()
        .prefix(STAGE_PREFIX)
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir_in(parent)
}

fn stage_is_private(stage: &Path, parent: &Path) -> Result<(), InstallError> {
    let meta = fs::symlink_metadata(stage)?;
    if !meta.is_dir()
        || meta.uid() != user_id()
        || meta.permissions().mode() & 0o777 != 0o700
        || stage.canonicalize()? != stage
        || meta.dev() != fs::metadata(parent)?.dev()
    {
        return Err(InstallError::InvalidAuthorization);
    }
    Ok(())
}

fn installation_lock(parent: &Path, exclusive: bool) -> Result<File, InstallError> {
    lock_file(parent, "install", exclusive)
}

fn lock_file(parent: &Path, operation: &str, exclusive: bool) -> Result<File, InstallError> {
    let path = parent.join(format!(".inkling-{operation}-{}.lock", user_id()));
    let lock = File::from(
        open(
            &path,
            OFlags::CREATE | OFlags::RDWR | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::RUSR | Mode::WUSR,
        )
        .map_err(io::Error::from)?,
    );
    let meta = lock.metadata()?;
    if !meta.is_file()
        || meta.uid() != user_id()
        || meta.nlink() != 1
        || meta.mode() & 0o777 != 0o600
    {
        return Err(InstallError::InvalidAuthorization);
    }
    match if exclusive {
        lock.try_lock()
    } else {
        lock.try_lock_shared()
    } {
        Ok(()) => (),
        Err(TryLockError::WouldBlock) => return Err(InstallError::Changed),
        Err(TryLockError::Error(error)) => return Err(error.into()),
    }
    if FileIdentity::from(&fs::symlink_metadata(path)?) != FileIdentity::from(&meta) {
        return Err(InstallError::Changed);
    }
    Ok(lock)
}

/// A normal desktop process keeps this shared lock while it uses the app.
/// The updater can only replace the bundle once all such processes have exited.
pub(crate) fn guard_gui_startup() -> Result<Option<File>, InstallError> {
    let Ok(bundle) = eligible_bundle() else {
        return Ok(None);
    };
    let parent = bundle.parent().ok_or(InstallError::Unsupported)?;
    let lock = match installation_lock(parent, false) {
        Ok(lock) => lock,
        Err(InstallError::Changed) => return Err(InstallError::Changed),
        // An inaccessible lock also prevents the helper from installing.
        // Keep the GUI available for a manual update.
        Err(error) => {
            eprintln!("Inkling update lock: {error}");
            return Ok(None);
        }
    };
    // Launch Services may have loaded the old executable just before the
    // helper swapped the directory. Do not open its state as the new version.
    if plist_value(&bundle, "InklingReleaseVersion")
        .is_ok_and(|value| value != current_version().to_string())
    {
        return Err(InstallError::Changed);
    }
    Ok(Some(lock))
}

fn retain_previous(parent: &Path, previous: &Path) -> Result<PathBuf, InstallError> {
    let backup = parent.join(format!(".inkling-previous-{}", user_id()));
    match DirBuilder::new().mode(0o700).create(&backup) {
        Ok(()) => (),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => (),
        Err(error) => return Err(error.into()),
    }
    stage_is_private(&backup, parent)?;
    let retained = backup.join(BUNDLE);
    match fs::symlink_metadata(&retained) {
        Ok(_) => {
            bundle_identity(&retained)?;
            exchange(&retained, previous)?;
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            renameat_with(CWD, previous, CWD, &retained, RenameFlags::NOREPLACE)
                .map_err(io::Error::from)?;
        }
        Err(error) => return Err(error.into()),
    }
    Ok(retained)
}

fn read_regular(path: &Path) -> Result<File, InstallError> {
    // O_NONBLOCK prevents waiting on a FIFO such as a replaced download.
    let file = File::from(
        open(
            path,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(io::Error::from)?,
    );
    let meta = file.metadata()?;
    if !meta.is_file() || meta.nlink() != 1 {
        return Err(InstallError::Verification("ordinary file required"));
    }
    Ok(file)
}

fn tool(path: &str, args: &[&OsStr], timeout: Duration) -> Result<String, InstallError> {
    // Each tool gets absolute paths and a clean environment. Capture output
    // in a file so a child cannot wait for an undrained pipe.
    let mut output = tempfile::tempfile()?;
    let mut command = Command::new(path);
    command.args(args).env_clear().env("LC_ALL", "C");
    if path == "/usr/bin/open"
        && let Some(home) = std::env::home_dir()
    {
        command.env("HOME", home);
    }
    let mut child = command
        .current_dir("/")
        .stdin(Stdio::null())
        .stdout(Stdio::from(output.try_clone()?))
        .stderr(Stdio::from(output.try_clone()?))
        .spawn()?;
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(status) = child.try_wait()? {
            if !status.success() {
                return Err(InstallError::Verification(match path {
                    "/usr/bin/ditto" => "archive extraction",
                    "/usr/bin/plutil" => "bundle metadata",
                    "/usr/bin/codesign" => "Apple code signature",
                    "/usr/sbin/spctl" => "Gatekeeper assessment",
                    "/usr/bin/open" => "relaunch",
                    _ => "system tool",
                }));
            }
            break;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(io::Error::new(io::ErrorKind::TimedOut, path).into());
        }
        thread::sleep(Duration::from_millis(25));
    }
    output.rewind()?;
    let mut text = String::new();
    output.take(32 * 1024).read_to_string(&mut text)?;
    Ok(text)
}

fn verify_apple_signature(bundle: &Path, requirement: &str) -> Result<(), InstallError> {
    let requirement = format!("-R={requirement}");
    tool(
        "/usr/bin/codesign",
        &[
            OsStr::new("--verify"),
            OsStr::new("--strict"),
            OsStr::new("--deep"),
            OsStr::new(&requirement),
            bundle.as_os_str(),
        ],
        Duration::from_secs(30),
    )?;
    Ok(())
}

/// Ad-hoc signatures are valid signatures without a Developer ID chain.
/// `--deep` is intentionally omitted here; the bundle seal is still verified.
fn verify_bundle_signature(bundle: &Path) -> Result<(), InstallError> {
    tool(
        "/usr/bin/codesign",
        &[
            OsStr::new("--verify"),
            OsStr::new("--strict"),
            bundle.as_os_str(),
        ],
        Duration::from_secs(30),
    )?;
    Ok(())
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum SignatureKind {
    DeveloperId,
    AdHoc,
    Other,
}

/// Parse `codesign -dv --verbose=2` output. `tool` merges stdout and stderr,
/// so the informational lines appear in one stream.
fn classify_codesign_details(details: &str) -> SignatureKind {
    let mut adhoc = false;
    let mut saw_team_identifier = false;
    let mut team_identifier = false;
    let mut developer_id_authority = false;
    for line in details.lines().map(str::trim) {
        if let Some(value) = line.strip_prefix("Signature=") {
            adhoc |= value.eq_ignore_ascii_case("adhoc");
        } else if let Some(value) = line.strip_prefix("TeamIdentifier=") {
            saw_team_identifier = true;
            let value = value.trim();
            team_identifier |= !value.is_empty() && !value.eq_ignore_ascii_case("not set");
        } else if line.starts_with("Authority=Developer ID Application:") {
            developer_id_authority = true;
        }
    }
    if adhoc || (saw_team_identifier && !team_identifier) {
        SignatureKind::AdHoc
    } else if team_identifier && developer_id_authority {
        SignatureKind::DeveloperId
    } else {
        SignatureKind::Other
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum SignaturePolicy {
    DeveloperId,
    AdHoc,
}

/// A verified Developer ID bundle always uses the strict path. Otherwise only
/// an explicit ad-hoc signature (or absent team identifier) may downgrade.
fn publisher_policy(developer_id_verified: bool, details: &str) -> Option<SignaturePolicy> {
    if developer_id_verified {
        Some(SignaturePolicy::DeveloperId)
    } else {
        match classify_codesign_details(details) {
            SignatureKind::AdHoc => Some(SignaturePolicy::AdHoc),
            SignatureKind::DeveloperId | SignatureKind::Other => None,
        }
    }
}

struct Publisher {
    identifier: String,
    policy: SignaturePolicy,
    designated: Option<String>,
}

fn plist_value(bundle: &Path, key: &str) -> Result<String, InstallError> {
    tool(
        "/usr/bin/plutil",
        &[
            OsStr::new("-extract"),
            OsStr::new(key),
            OsStr::new("raw"),
            OsStr::new("-o"),
            OsStr::new("-"),
            bundle.join("Contents/Info.plist").as_os_str(),
        ],
        Duration::from_secs(5),
    )
    .map(|result| result.trim_end_matches(['\n', '\r']).to_owned())
}

fn designated_requirement(bundle: &Path) -> Result<String, InstallError> {
    let requirements = tool(
        "/usr/bin/codesign",
        &[OsStr::new("-dr"), OsStr::new("-"), bundle.as_os_str()],
        Duration::from_secs(10),
    )?;
    requirements
        .lines()
        .find_map(|line| line.strip_prefix("designated => "))
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .ok_or(InstallError::Verification("publisher requirement"))
}

fn current_publisher(bundle: &Path) -> Result<Publisher, InstallError> {
    if plist_value(bundle, "InklingReleaseVersion")? != current_version().to_string()
        || plist_value(bundle, "CFBundleExecutable")? != "Inkling"
    {
        return Err(InstallError::Changed);
    }
    let identifier = plist_value(bundle, "CFBundleIdentifier")?;
    match verify_apple_signature(bundle, DEVELOPER_ID) {
        Ok(()) => {
            let designated = designated_requirement(bundle)?;
            // Require both bundles to satisfy the designated requirement and
            // the separate Developer ID requirement.
            verify_apple_signature(bundle, &designated)?;
            Ok(Publisher {
                identifier,
                policy: SignaturePolicy::DeveloperId,
                designated: Some(designated),
            })
        }
        Err(developer_id_error) => {
            let details = tool(
                "/usr/bin/codesign",
                &[
                    OsStr::new("-dv"),
                    OsStr::new("--verbose=2"),
                    bundle.as_os_str(),
                ],
                Duration::from_secs(10),
            )?;
            if publisher_policy(false, &details) != Some(SignaturePolicy::AdHoc) {
                return Err(developer_id_error);
            }
            // Ad-hoc builds cannot prove a publisher chain, so the fixed
            // product identifier carries the identity check.
            if identifier != BUNDLE_IDENTIFIER {
                return Err(InstallError::Verification("bundle identifier"));
            }
            Ok(Publisher {
                identifier,
                policy: SignaturePolicy::AdHoc,
                designated: None,
            })
        }
    }
}

fn verify_candidate(
    bundle: &Path,
    publisher: &Publisher,
    version: &Version,
) -> Result<(), InstallError> {
    bundle_identity(bundle)?;
    match publisher.policy {
        SignaturePolicy::DeveloperId => {
            verify_apple_signature(bundle, DEVELOPER_ID)?;
            let designated = publisher
                .designated
                .as_deref()
                .ok_or(InstallError::Verification("publisher requirement"))?;
            verify_apple_signature(bundle, designated)?;
        }
        SignaturePolicy::AdHoc => verify_bundle_signature(bundle)?,
    }
    if plist_value(bundle, "CFBundleIdentifier")? != publisher.identifier
        || plist_value(bundle, "CFBundleExecutable")? != "Inkling"
        || plist_value(bundle, "InklingReleaseVersion")? != version.to_string()
    {
        return Err(InstallError::Verification("bundle identity or version"));
    }
    if publisher.policy == SignaturePolicy::DeveloperId {
        let assessment = tool(
            "/usr/sbin/spctl",
            &[
                OsStr::new("--assess"),
                OsStr::new("--type"),
                OsStr::new("execute"),
                OsStr::new("--ignore-cache"),
                OsStr::new("--no-cache"),
                OsStr::new("-vv"),
                bundle.as_os_str(),
            ],
            Duration::from_secs(30),
        )?;
        if !assessment
            .lines()
            .any(|line| line == "source=Notarized Developer ID")
        {
            return Err(InstallError::Verification("Apple notarization"));
        }
    }
    Ok(())
}

fn unpack_archive(archive: &Path, output: &Path) -> Result<PathBuf, InstallError> {
    fs::create_dir(output)?;
    // Only the bytes already verified against the signed manifest reach
    // ditto. The release builder emits an ordinary tree rooted at Inkling.app.
    tool(
        "/usr/bin/ditto",
        &[
            OsStr::new("-x"),
            OsStr::new("-k"),
            archive.as_os_str(),
            output.as_os_str(),
        ],
        Duration::from_secs(90),
    )?;
    Ok(output.join(BUNDLE))
}

pub(crate) struct PreparedInstall {
    stage: TempDir,
    target: PathBuf,
    target_identity: BundleIdentity,
}

/// Prepare the install before asking the existing quit path to close the app.
pub(crate) fn prepare(
    update: &AvailableUpdate,
    archive: &Path,
) -> Result<PreparedInstall, InstallError> {
    let target = eligible_bundle()?;
    let identity = bundle_identity(&target)?;
    let publisher = current_publisher(&target)?;
    if !update.version.cmp_precedence(&current_version()).is_gt() {
        return Err(InstallError::Verification("update version"));
    }
    let parent = target.parent().ok_or(InstallError::Unsupported)?;
    let stage = private_dir(parent)?;
    stage_is_private(stage.path(), parent)?;

    let staged_archive = stage.path().join(ARCHIVE);
    let mut staged_file = File::create_new(&staged_archive)?;
    write_verified_artifact(read_regular(archive)?, &mut staged_file, &update.artifact)?;
    staged_file.sync_all()?;
    drop(staged_file);

    let extracted = stage.path().join("unpacked");
    let candidate = unpack_archive(&staged_archive, &extracted)?;
    verify_candidate(&candidate, &publisher, &update.version)?;
    fs::remove_dir_all(extracted)?;
    let ticket = Ticket {
        target: bundle_identity(&target)?,
        version: update.version.to_string(),
        manifest: update.manifest.clone(),
        signature: update.signature.clone(),
    };
    if ticket.target != identity {
        return Err(InstallError::Changed);
    }
    let mut file = File::create_new(stage.path().join(TICKET))?;
    serde_json::to_writer(&mut file, &ticket).map_err(io::Error::from)?;
    file.sync_all()?;
    Ok(PreparedInstall {
        stage,
        target,
        target_identity: ticket.target,
    })
}

impl PreparedInstall {
    #[cfg(test)]
    pub(crate) fn test_only_unspawnable(path: &Path) -> Self {
        Self {
            stage: private_dir(path).unwrap(),
            target: path.join("not-an-app"),
            target_identity: BundleIdentity {
                app: FileIdentity {
                    device: 0,
                    inode: 0,
                },
                executable: FileIdentity {
                    device: 0,
                    inode: 0,
                },
            },
        }
    }

    #[cfg(test)]
    pub(crate) fn stage_path(&self) -> &Path {
        self.stage.path()
    }

    /// Called only after Inkling has saved or recovered the current session.
    pub(crate) fn spawn(self) -> Result<(), InstallError> {
        if bundle_identity(&self.target)? != self.target_identity {
            return Err(InstallError::Changed);
        }
        let log = File::create_new(self.stage.path().join("install.log"))?;
        let mut command = Command::new(self.target.join(EXECUTABLE));
        command.env_clear();
        if let Some(home) = std::env::home_dir() {
            command.env("HOME", home);
        }
        if std::env::var_os(DATA_DIR_ENV).is_some_and(|value| !value.is_empty()) {
            // The primary has already pinned the directory it uses to a
            // canonical path. Use it before entering the helper's cwd.
            command.env(DATA_DIR_ENV, crate::workspace::app_data_dir()?);
        }
        let mut child = command
            .arg("--install-update-helper")
            .arg(
                self.stage
                    .path()
                    .file_name()
                    .ok_or(InstallError::InvalidAuthorization)?,
            )
            .arg(std::process::id().to_string())
            .current_dir("/")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::from(log))
            .spawn()?;
        let mut input = child
            .stdin
            .take()
            .ok_or(InstallError::InvalidAuthorization)?;
        input.write_all(AUTHORIZATION)?;
        drop(input);
        // The helper waits for this process to exit before touching either
        // bundle, so ownership can pass to it after sending authorization.
        let _ = self.stage.keep();
        Ok(())
    }
}

fn valid_stage_name(name: &OsStr) -> bool {
    name.to_str()
        .and_then(|name| name.strip_prefix(STAGE_PREFIX))
        .is_some_and(|suffix| {
            !suffix.is_empty()
                && suffix.len() <= 32
                && suffix.bytes().all(|byte| byte.is_ascii_alphanumeric())
        })
}

fn validate_ticket(stage: &Path) -> Result<(Ticket, AvailableUpdate), InstallError> {
    let mut bytes = Vec::new();
    read_regular(&stage.join(TICKET))?
        .take(MAX_TICKET_BYTES + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_TICKET_BYTES {
        return Err(InstallError::InvalidAuthorization);
    }
    let ticket: Ticket =
        serde_json::from_slice(&bytes).map_err(|_| InstallError::InvalidAuthorization)?;
    let version =
        Version::parse(&ticket.version).map_err(|_| InstallError::InvalidAuthorization)?;
    if !version.build.is_empty()
        || !version.cmp_precedence(&current_version()).is_gt()
        || ticket.manifest.len() as u64 > MAX_MANIFEST_BYTES
        || ticket.signature.len() as u64 > MAX_SIGNATURE_BYTES
    {
        return Err(InstallError::InvalidAuthorization);
    }
    let update = verify_manifest(
        &ticket.manifest,
        &ticket.signature,
        PUBLIC_KEY,
        version,
        Target::MacosArm64,
    )?;
    Ok((ticket, update))
}

fn wait_for_parent(expected: i32) -> Result<(), InstallError> {
    if expected <= 1 {
        return Err(InstallError::InvalidAuthorization);
    }
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        // The actual child is reparented to launchd after its parent exits.
        // Querying our ancestry cannot mistake a recycled PID for Inkling.
        match parent_pid() {
            1 => return Ok(()),
            pid if pid == expected => (),
            _ => return Err(InstallError::InvalidAuthorization),
        }
        if Instant::now() >= deadline {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "Inkling did not exit").into());
        }
        thread::sleep(Duration::from_millis(50));
    }
}

fn exchange(left: &Path, right: &Path) -> io::Result<()> {
    renameat_with(CWD, left, CWD, right, RenameFlags::EXCHANGE).map_err(Into::into)
}

fn launch(path: &Path) -> Result<(), InstallError> {
    let data_dir = std::env::var_os(DATA_DIR_ENV);
    let arguments = relaunch_args(path, data_dir.as_deref());
    tool(
        "/usr/bin/open",
        &arguments
            .iter()
            .map(OsString::as_os_str)
            .collect::<Vec<_>>(),
        Duration::from_secs(15),
    )?;
    Ok(())
}

fn relaunch_args(path: &Path, data_dir: Option<&OsStr>) -> Vec<OsString> {
    let mut arguments = vec![OsString::from("-n")];
    if let Some(data_dir) = data_dir {
        let mut assignment = OsString::from(DATA_DIR_ENV);
        assignment.push("=");
        assignment.push(data_dir);
        arguments.extend([OsString::from("--env"), assignment]);
    }
    arguments.push(path.into());
    arguments
}

fn install_with(
    target: &Path,
    candidate: &Path,
    lock: File,
    launch: impl Fn(&Path) -> Result<(), InstallError>,
) -> Result<(), InstallError> {
    let previous = bundle_identity(target)?;
    let update = bundle_identity(candidate)?;
    exchange(target, candidate)?;
    // Launch Services can wait for the new GUI to start. Its startup needs a
    // shared lock, so release our exclusive lock when the swap has committed.
    drop(lock);
    if let Err(launch_error) = launch(target) {
        // A timed-out Launch Services request could have been accepted. In
        // that case, leave both versions where they are rather than moving a
        // bundle that could already be running.
        if matches!(&launch_error, InstallError::Io(error) if error.kind() == io::ErrorKind::TimedOut)
        {
            return Err(launch_error);
        }
        let parent = target.parent().ok_or(InstallError::Unsupported)?;
        let _lock =
            installation_lock(parent, true).map_err(|error| InstallError::RollbackFailed {
                backup: candidate.to_path_buf(),
                error: io::Error::other(error),
            })?;
        if !bundle_identity(target).is_ok_and(|identity| identity == update)
            || !bundle_identity(candidate).is_ok_and(|identity| identity == previous)
        {
            return Err(InstallError::RollbackChanged {
                backup: candidate.to_path_buf(),
            });
        }
        exchange(target, candidate).map_err(|error| InstallError::RollbackFailed {
            backup: candidate.to_path_buf(),
            error,
        })?;
        return Err(launch_error);
    }
    Ok(())
}

/// Private CLI entry, before GPUI or the primary instance lock.
pub(crate) fn run_helper(
    mut arguments: impl Iterator<Item = OsString>,
) -> Result<(), InstallError> {
    let stage_name = arguments
        .next()
        .filter(|name| valid_stage_name(name))
        .ok_or(InstallError::InvalidAuthorization)?;
    let expected_parent = arguments
        .next()
        .and_then(|pid| pid.to_str()?.parse().ok())
        .ok_or(InstallError::InvalidAuthorization)?;
    let mut authorization = [0; AUTHORIZATION.len()];
    if arguments.next().is_some()
        || io::stdin().read_exact(&mut authorization).is_err()
        || authorization != AUTHORIZATION
    {
        return Err(InstallError::InvalidAuthorization);
    }
    let target = eligible_bundle()?;
    let parent = target.parent().ok_or(InstallError::Unsupported)?;
    let stage = parent.join(stage_name);
    stage_is_private(&stage, parent)?;
    let (ticket, update) = validate_ticket(&stage)?;

    wait_for_parent(expected_parent)?;
    let lock = installation_lock(parent, true)?;
    // On failure leave the private files and log available for recovery, and
    // reopen the original app if it still has the expected file identity.
    let result = (|| {
        if bundle_identity(&target)? != ticket.target {
            return Err(InstallError::Changed);
        }
        let publisher = current_publisher(&target)?;
        let mut verified = Builder::new().prefix(".verified-").tempfile_in(&stage)?;
        write_verified_artifact(
            read_regular(&stage.join(ARCHIVE))?,
            verified.as_file_mut(),
            &update.artifact,
        )?;
        let candidate = unpack_archive(verified.path(), &stage.join("unpacked"))?;
        verify_candidate(&candidate, &publisher, &update.version)?;
        let installed = bundle_identity(&candidate)?;
        // A second updater or a user moving the app while we checked it
        // invalidates this authorization.
        if bundle_identity(&target)? != ticket.target {
            return Err(InstallError::Changed);
        }
        install_with(&target, &candidate, lock, launch)?;
        // An accepted open request does not prove healthy startup. Retain a
        // restorable copy of the previous signed app, replacing any older copy.
        // Current GUIs can take the shared lock while we record the backup.
        // If another helper wins the exclusive lock, keep our backup at its
        // private staging path instead of competing over the backup slot.
        let _installation = installation_lock(parent, false)?;
        let _backup_lock = lock_file(parent, "backup", true)?;
        if bundle_identity(&target)? != installed || bundle_identity(&candidate)? != ticket.target {
            return Err(InstallError::RollbackChanged { backup: candidate });
        }
        let backup = retain_previous(parent, &candidate)?;
        eprintln!("Previous Inkling bundle retained at {}", backup.display());
        Ok(())
    })();

    if result.is_ok() {
        if let Err(error) = fs::remove_dir_all(&stage) {
            eprintln!("Inkling update clean-up at {}: {error}", stage.display());
        }
    } else if bundle_identity(&target).is_ok_and(|identity| identity == ticket.target)
        && let Err(error) = launch(&target)
    {
        eprintln!("Could not reopen the previous Inkling: {error}");
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::symlink;

    const ADHOC_DETAILS: &str = "\
Executable=/Applications/Inkling.app/Contents/MacOS/Inkling
Identifier=local.inkling.app
Format=app bundle with Mach-O thin (arm64)
Signature=adhoc
TeamIdentifier=not set
";
    const DEVELOPER_ID_DETAILS: &str = "\
Executable=/Applications/Inkling.app/Contents/MacOS/Inkling
Identifier=local.inkling.app
Authority=Developer ID Application: Example Corp (ABCDE12345)
Authority=Developer ID Certification Authority
Authority=Apple Root CA
Signature=Developer ID Application: Example Corp (ABCDE12345)
TeamIdentifier=ABCDE12345
";

    #[test]
    fn macos_signature_details_classify_adhoc_and_developer_id() {
        assert_eq!(
            classify_codesign_details(ADHOC_DETAILS),
            SignatureKind::AdHoc
        );
        assert_eq!(
            classify_codesign_details("Signature=adhoc\n"),
            SignatureKind::AdHoc
        );
        assert_eq!(
            classify_codesign_details(DEVELOPER_ID_DETAILS),
            SignatureKind::DeveloperId
        );
        // A team identifier without a Developer ID authority (Mac App Store
        // or a private certificate) keeps the strict path unavailable.
        assert_eq!(
            classify_codesign_details(
                "Authority=Apple Distribution: Example (ABCDE12345)\nTeamIdentifier=ABCDE12345\n"
            ),
            SignatureKind::Other
        );
        assert_eq!(classify_codesign_details(""), SignatureKind::Other);
        assert_eq!(
            classify_codesign_details("TeamIdentifier=not set\n"),
            SignatureKind::AdHoc
        );
    }

    #[test]
    fn macos_publisher_policy_keeps_developer_id_strict() {
        assert_eq!(
            publisher_policy(true, ADHOC_DETAILS),
            Some(SignaturePolicy::DeveloperId)
        );
        assert_eq!(publisher_policy(false, DEVELOPER_ID_DETAILS), None);
        assert_eq!(
            publisher_policy(false, ADHOC_DETAILS),
            Some(SignaturePolicy::AdHoc)
        );
        assert_eq!(publisher_policy(false, ""), None);
        assert_eq!(
            publisher_policy(
                false,
                "Authority=Apple Distribution: Example (ABCDE12345)\nTeamIdentifier=ABCDE12345\n"
            ),
            None
        );
    }

    #[test]
    fn macos_relaunch_passes_custom_data_dir_as_one_launchservices_argument() {
        let app = Path::new("/Applications/Inkling.app");
        assert_eq!(
            relaunch_args(app, None),
            [OsStr::new("-n"), app.as_os_str()]
        );
        let path = OsStr::from_bytes(b"/private/tmp/notes = \xff");
        assert_eq!(
            relaunch_args(app, Some(path)),
            [
                OsStr::new("-n"),
                OsStr::new("--env"),
                OsStr::from_bytes(b"INKLING_DATA_DIR=/private/tmp/notes = \xff"),
                app.as_os_str(),
            ]
        );
    }

    fn test_bundle(path: &Path, marker: &str) {
        fs::create_dir_all(path.join("Contents/MacOS")).unwrap();
        fs::write(path.join(EXECUTABLE), marker).unwrap();
        fs::write(path.join(marker), marker).unwrap();
    }

    #[test]
    fn macos_swap_preserves_original_until_launch_is_accepted() {
        let directory = tempfile::tempdir().unwrap();
        let parent = directory.path().canonicalize().unwrap();
        let target = parent.join("Inkling.app");
        let candidate = parent.join("candidate.app");
        test_bundle(&target, "old");
        test_bundle(&candidate, "new");
        let lock = installation_lock(&parent, true).unwrap();
        let result = install_with(&target, &candidate, lock, |installed| {
            assert!(installed.join("new").exists());
            assert!(candidate.join("old").exists());
            Err(InstallError::Verification("launch test"))
        });
        assert!(matches!(
            result,
            Err(InstallError::Verification("launch test"))
        ));
        assert!(target.join("old").exists());
        assert!(candidate.join("new").exists());
        let lock = installation_lock(&parent, true).unwrap();
        install_with(&target, &candidate, lock, |_| {
            let _gui = installation_lock(&parent, false).unwrap();
            Ok(())
        })
        .unwrap();
        assert!(target.join("new").exists());
        assert!(candidate.join("old").exists());
    }

    #[test]
    fn macos_stage_rejects_replaced_files_and_paths() {
        let parent = tempfile::tempdir().unwrap();
        let parent_path = parent.path().canonicalize().unwrap();
        let stage = private_dir(&parent_path).unwrap();
        assert!(valid_stage_name(stage.path().file_name().unwrap()));
        assert!(!valid_stage_name(OsStr::new(
            ".inkling-install-../../other"
        )));
        assert!(stage_is_private(stage.path(), &parent_path).is_ok());
        let link = parent_path.join(".inkling-install-link");
        symlink(stage.path(), &link).unwrap();
        assert!(stage_is_private(&link, &parent_path).is_err());
        let file = stage.path().join(ARCHIVE);
        fs::write(&file, "archive").unwrap();
        let link = stage.path().join("archive-link");
        symlink(&file, &link).unwrap();
        assert!(read_regular(&file).is_ok());
        assert!(read_regular(&link).is_err());
        let hard_link = stage.path().join("hard-link");
        fs::hard_link(&file, &hard_link).unwrap();
        assert!(read_regular(&file).is_err());
    }

    #[test]
    fn macos_install_lock_serializes_writers_and_keeps_a_previous_bundle() {
        let directory = tempfile::tempdir().unwrap();
        let parent = directory.path().canonicalize().unwrap();
        let lock = installation_lock(&parent, true).unwrap();
        assert!(matches!(
            installation_lock(&parent, true),
            Err(InstallError::Changed)
        ));
        assert!(matches!(
            installation_lock(&parent, false),
            Err(InstallError::Changed)
        ));
        drop(lock);
        let lock = installation_lock(&parent, false).unwrap();
        let second_gui = installation_lock(&parent, false).unwrap();
        assert!(matches!(
            installation_lock(&parent, true),
            Err(InstallError::Changed)
        ));
        drop(second_gui);
        drop(lock);
        let lock = installation_lock(&parent, true).unwrap();

        let previous = parent.join("previous.app");
        fs::create_dir_all(previous.join("Contents/MacOS")).unwrap();
        fs::write(previous.join(EXECUTABLE), "original").unwrap();
        let backup = retain_previous(&parent, &previous).unwrap();
        assert_eq!(
            fs::read_to_string(backup.join(EXECUTABLE)).unwrap(),
            "original"
        );
        fs::create_dir_all(previous.join("Contents/MacOS")).unwrap();
        fs::write(previous.join(EXECUTABLE), "second").unwrap();
        assert_eq!(backup, retain_previous(&parent, &previous).unwrap());
        assert_eq!(
            fs::read_to_string(backup.join(EXECUTABLE)).unwrap(),
            "second"
        );
        assert_eq!(
            fs::read_to_string(previous.join(EXECUTABLE)).unwrap(),
            "original"
        );
        drop(lock);
    }

    #[test]
    fn macos_uncertain_launch_keeps_both_versions() {
        let directory = tempfile::tempdir().unwrap();
        let parent = directory.path().canonicalize().unwrap();
        let target = parent.join("Inkling.app");
        let candidate = parent.join("candidate.app");
        test_bundle(&target, "old");
        test_bundle(&candidate, "new");
        let lock = installation_lock(&parent, true).unwrap();
        let result = install_with(&target, &candidate, lock, |_| {
            Err(io::Error::new(io::ErrorKind::TimedOut, "launch test").into())
        });
        assert!(
            matches!(result, Err(InstallError::Io(error)) if error.kind() == io::ErrorKind::TimedOut)
        );
        assert!(target.join("new").exists());
        assert!(candidate.join("old").exists());
    }

    #[test]
    fn macos_rollback_does_not_swap_over_a_bundle_moved_during_launch() {
        for replace_target in [true, false] {
            let directory = tempfile::tempdir().unwrap();
            let parent = directory.path().canonicalize().unwrap();
            let target = parent.join("Inkling.app");
            let candidate = parent.join("candidate.app");
            let moved = parent.join("moved.app");
            test_bundle(&target, "old");
            test_bundle(&candidate, "new");
            let lock = installation_lock(&parent, true).unwrap();
            let replaced = if replace_target { &target } else { &candidate };
            let result = install_with(&target, &candidate, lock, |_| {
                fs::rename(replaced, &moved).unwrap();
                test_bundle(replaced, "manually installed");
                Err(InstallError::Verification("launch test"))
            });
            assert!(
                matches!(result, Err(InstallError::RollbackChanged { backup }) if backup == candidate)
            );
            assert!(replaced.join("manually installed").exists());
            if replace_target {
                assert!(candidate.join("old").exists());
                assert!(moved.join("new").exists());
            } else {
                assert!(target.join("new").exists());
                assert!(moved.join("old").exists());
            }
        }
    }
}
