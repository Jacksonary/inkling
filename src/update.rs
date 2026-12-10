//! Verify release metadata and stage updates from the official release or its mirror.

#[cfg(target_os = "macos")]
pub(crate) mod install_macos;

use std::fmt;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use minisign_verify::{PublicKey, Signature};
use semver::Version;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use url::Url;

use crate::durability::{AtomicWriteOptions, Clobber, ParentSync, StagedWrite};

const GITHUB_REPO: &str = "Jacksonary/inkling";
const GITEE_REPO: &str = "weiguoliu/inkling";
const MANIFEST: &str = "inkling-update.json";
const SIGNATURE: &str = "inkling-update.json.sig";
// Tauri's outer base64 encoding of a two-line minisign public key.
// Shared by the Super apps and Nuncio. The signing key stays in release CI.
const PUBLIC_KEY: &str = include_str!("../assets/update-public-key.txt");

const CHECK_TIMEOUT: Duration = Duration::from_secs(30);
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(300);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const CHECK_REQUEST_TIMEOUT: Duration = Duration::from_secs(8);
const TRANSFER_IDLE_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_ASSET_REDIRECTS: usize = 3;
const RELEASES_PER_PAGE: usize = 100;
const MAX_RELEASE_PAGES: usize = 3;
const MAX_LIST_BYTES: u64 = 8 * 1024 * 1024;
const MAX_MANIFEST_BYTES: u64 = 32 * 1024;
const MAX_SIGNATURE_BYTES: u64 = 8 * 1024;
const MAX_ARTIFACT_BYTES: u64 = 512 * 1024 * 1024;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Channel {
    Stable,
    Beta,
    Alpha,
}

impl Channel {
    pub(crate) fn for_current_version() -> Self {
        Self::for_version(&current_version())
    }

    fn for_version(version: &Version) -> Self {
        match release_family(version) {
            Some("beta" | "rc") => Self::Beta,
            Some("alpha") => Self::Alpha,
            _ => Self::Stable,
        }
    }

    fn accepts(self, version: &Version) -> bool {
        match release_family(version) {
            None => true,
            Some("beta" | "rc") => self != Self::Stable,
            Some("alpha") => self == Self::Alpha,
            _ => false,
        }
    }
}

fn release_family(version: &Version) -> Option<&str> {
    version
        .pre
        .as_str()
        .split('.')
        .next()
        .filter(|part| !part.is_empty())
}

fn current_version() -> Version {
    Version::parse(env!("CARGO_PKG_VERSION")).expect("Cargo validates the package version")
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Target {
    MacosArm64,
    LinuxX86_64,
    WindowsX64,
}

impl Target {
    fn current() -> Result<Self, UpdateError> {
        match (std::env::consts::OS, std::env::consts::ARCH) {
            ("macos", "aarch64") => Ok(Self::MacosArm64),
            ("linux", "x86_64") => Ok(Self::LinuxX86_64),
            ("windows", "x86_64") => Ok(Self::WindowsX64),
            _ => Err(UpdateError::UnsupportedPlatform),
        }
    }

    fn file_name(self, version: &Version) -> String {
        let suffix = match self {
            Self::MacosArm64 => "macos-arm64.zip",
            Self::LinuxX86_64 => "linux-x86_64.tar.gz",
            Self::WindowsX64 => "windows-x64.zip",
        };
        format!("Inkling-{version}-{suffix}")
    }
}

pub(crate) fn is_configured() -> bool {
    matches!(option_env!("INKLING_RELEASE_UPDATES"), Some("1")) && Target::current().is_ok()
}

#[derive(Clone, Debug)]
pub(crate) struct AvailableUpdate {
    version: Version,
    artifact: VerifiedArtifact,
    source: Source,
    #[cfg(target_os = "macos")]
    manifest: Vec<u8>,
    #[cfg(target_os = "macos")]
    signature: Vec<u8>,
}

impl AvailableUpdate {
    pub(crate) fn version(&self) -> &Version {
        &self.version
    }

    pub(crate) fn release_url(&self) -> String {
        let (host, repo) = self.source.repository();
        format!("https://{host}/{repo}/releases/tag/v{}", self.version)
    }
}

#[derive(Debug)]
pub(crate) enum UpdateError {
    NotConfigured,
    UnsupportedPlatform,
    Network,
    HttpStatus(u16),
    InvalidResponse,
    InvalidSignature,
    InvalidManifest,
    InvalidArtifact,
    DestinationExists,
    Storage(io::Error),
    Sources {
        primary: Box<Self>,
        fallback: Box<Self>,
    },
}

impl fmt::Display for UpdateError {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotConfigured => out.write_str("Updates are disabled in this build"),
            Self::UnsupportedPlatform => out.write_str("Updates are unavailable on this platform"),
            Self::Network => out.write_str("Could not reach the update server"),
            Self::HttpStatus(status) => write!(out, "The update server returned HTTP {status}"),
            Self::InvalidResponse => out.write_str("The update server response was invalid"),
            Self::InvalidSignature => out.write_str("The update signature could not be verified"),
            Self::InvalidManifest => out.write_str("The signed update manifest was invalid"),
            Self::InvalidArtifact => {
                out.write_str("The downloaded update did not match its signed manifest")
            }
            Self::DestinationExists => {
                out.write_str("An update file already exists at the destination")
            }
            Self::Storage(error) => write!(out, "Could not save the update: {error}"),
            Self::Sources { primary, fallback } => {
                write!(
                    out,
                    "Update sources failed (first: {primary}, fallback: {fallback})"
                )
            }
        }
    }
}

impl std::error::Error for UpdateError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Storage(error) => Some(error),
            _ => None,
        }
    }
}

#[derive(Deserialize)]
struct Release {
    tag_name: String,
    #[serde(default)]
    draft: bool,
    prerelease: bool,
}

fn select_release(releases: Vec<Release>, current: &Version, channel: Channel) -> Option<Version> {
    releases
        .into_iter()
        .filter_map(|release| {
            if release.draft {
                return None;
            }
            let text = release.tag_name.strip_prefix('v')?;
            let version = Version::parse(text).ok()?;
            if !version.build.is_empty()
                || version.to_string() != text
                || release.prerelease == version.pre.is_empty()
                || !channel.accepts(&version)
                || !version.cmp_precedence(current).is_gt()
            {
                return None;
            }
            Some(version)
        })
        .max_by(Version::cmp_precedence)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    schema: u32,
    product: String,
    version: String,
    artifacts: Artifacts,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Artifacts {
    #[serde(rename = "macos-arm64")]
    macos_arm64: Artifact,
    #[serde(rename = "linux-x86_64")]
    linux_x86_64: Artifact,
    #[serde(rename = "windows-x64")]
    windows_x64: Artifact,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Artifact {
    file: String,
    size: u64,
    sha256: String,
}

#[derive(Clone, Debug)]
struct VerifiedArtifact {
    file: String,
    size: u64,
    sha256: [u8; 32],
}

fn check_artifact(
    artifact: Artifact,
    version: &Version,
    target: Target,
) -> Result<VerifiedArtifact, UpdateError> {
    if artifact.file != target.file_name(version)
        || !(1..=MAX_ARTIFACT_BYTES).contains(&artifact.size)
        || artifact.sha256.len() != 64
        || !artifact
            .sha256
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    {
        return Err(UpdateError::InvalidManifest);
    }

    let mut sha256 = [0; 32];
    for (index, byte) in sha256.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&artifact.sha256[index * 2..index * 2 + 2], 16)
            .map_err(|_| UpdateError::InvalidManifest)?;
    }

    Ok(VerifiedArtifact {
        file: artifact.file,
        size: artifact.size,
        sha256,
    })
}

fn unwrap_minisign(bytes: &[u8]) -> Result<String, UpdateError> {
    let text = std::str::from_utf8(bytes).map_err(|_| UpdateError::InvalidSignature)?;
    let decoded = STANDARD
        .decode(text.trim())
        .map_err(|_| UpdateError::InvalidSignature)?;
    String::from_utf8(decoded).map_err(|_| UpdateError::InvalidSignature)
}

fn verify_manifest(
    bytes: &[u8],
    signature: &[u8],
    public_key: &str,
    version: Version,
    target: Target,
) -> Result<AvailableUpdate, UpdateError> {
    let key = PublicKey::decode(&unwrap_minisign(public_key.as_bytes())?)
        .map_err(|_| UpdateError::InvalidSignature)?;
    let decoded_signature = Signature::decode(&unwrap_minisign(signature)?)
        .map_err(|_| UpdateError::InvalidSignature)?;
    key.verify(bytes, &decoded_signature, false)
        .map_err(|_| UpdateError::InvalidSignature)?;

    let manifest: Manifest =
        serde_json::from_slice(bytes).map_err(|_| UpdateError::InvalidManifest)?;
    if manifest.schema != 1
        || manifest.product != "inkling"
        || manifest.version != version.to_string()
    {
        return Err(UpdateError::InvalidManifest);
    }

    let macos = check_artifact(manifest.artifacts.macos_arm64, &version, Target::MacosArm64)?;
    let linux = check_artifact(
        manifest.artifacts.linux_x86_64,
        &version,
        Target::LinuxX86_64,
    )?;
    let windows = check_artifact(manifest.artifacts.windows_x64, &version, Target::WindowsX64)?;
    let artifact = match target {
        Target::MacosArm64 => macos,
        Target::LinuxX86_64 => linux,
        Target::WindowsX64 => windows,
    };
    Ok(AvailableUpdate {
        version,
        artifact,
        source: Source::Github,
        #[cfg(target_os = "macos")]
        manifest: bytes.to_vec(),
        #[cfg(target_os = "macos")]
        signature: signature.to_vec(),
    })
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Source {
    Github,
    Gitee,
}

impl Source {
    fn repository(self) -> (&'static str, &'static str) {
        match self {
            Self::Github => ("github.com", GITHUB_REPO),
            Self::Gitee => ("gitee.com", GITEE_REPO),
        }
    }

    fn release_list(self, page: usize) -> Url {
        let base = match self {
            Self::Github => format!("https://api.github.com/repos/{GITHUB_REPO}/releases?"),
            Self::Gitee => {
                format!("https://gitee.com/api/v5/repos/{GITEE_REPO}/releases?direction=desc&")
            }
        };
        Url::parse(&format!("{base}per_page={RELEASES_PER_PAGE}&page={page}"))
            .expect("release list API URL")
    }

    fn release_asset(self, version: &Version, file: &str) -> Url {
        let (host, repo) = self.repository();
        Url::parse(&format!(
            "https://{host}/{repo}/releases/download/v{version}/{file}"
        ))
        .expect("canonical release tag and file name")
    }

    fn fallback(self) -> Self {
        match self {
            Self::Github => Self::Gitee,
            Self::Gitee => Self::Github,
        }
    }
}

fn same_gitee_asset(from: &Url, next: &Url) -> bool {
    if from.host_str() != Some("gitee.com") {
        return false;
    }
    let from: Vec<_> = from.path_segments().into_iter().flatten().collect();
    let next_segments: Vec<_> = next.path_segments().into_iter().flatten().collect();
    let attachment_id =
        |segment: &str| !segment.is_empty() && segment.bytes().all(|byte| byte.is_ascii_digit());

    match (from.as_slice(), next.host_str(), next_segments.as_slice()) {
        (
            ["weiguoliu", "inkling", "releases", "download", _, file],
            Some("gitee.com"),
            [
                "weiguoliu",
                "inkling",
                "attach_files",
                id,
                "download",
                next_file,
            ],
        ) => attachment_id(id) && file == next_file && next.query().is_none(),
        (
            ["weiguoliu", "inkling", "attach_files", id, "download", file],
            Some("foruda.gitee.com"),
            ["attach_file", next_id, next_file],
        ) => attachment_id(id) && attachment_id(next_id) && file == next_file,
        _ => false,
    }
}

fn redirect_asset(source: Source, from: &Url, location: &str) -> Result<Url, UpdateError> {
    let next = from
        .join(location)
        .map_err(|_| UpdateError::InvalidResponse)?;
    let hosted_asset = match source {
        Source::Gitee => same_gitee_asset(from, &next),
        Source::Github => match next.host_str() {
            Some("release-assets.githubusercontent.com") => {
                next.path().starts_with("/github-production-release-asset/")
            }
            Some("objects.githubusercontent.com") => {
                next.path().starts_with("/github-production-release-asset/")
                    || next
                        .path()
                        .starts_with("/github-production-release-asset-2e65be/")
            }
            _ => false,
        },
    };
    if !hosted_asset
        || next.scheme() != "https"
        || next.port().is_some()
        || !next.username().is_empty()
        || next.password().is_some()
        || next.fragment().is_some()
    {
        return Err(UpdateError::InvalidResponse);
    }
    Ok(next)
}

#[derive(Clone, Copy)]
enum RequestTimeout {
    Metadata,
    Transfer,
}

fn request(
    mut url: Url,
    deadline: Instant,
    accept: &str,
    source: Option<Source>,
    timeout: RequestTimeout,
) -> Result<ureq::Response, UpdateError> {
    for redirects in 0..=MAX_ASSET_REDIRECTS {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(UpdateError::Network);
        }
        let agent = ureq::AgentBuilder::new()
            .https_only(true)
            .redirects(0)
            .try_proxy_from_env(false)
            .timeout_connect(remaining.min(CONNECT_TIMEOUT))
            .user_agent(concat!("Inkling/", env!("CARGO_PKG_VERSION")));
        let agent = match timeout {
            RequestTimeout::Metadata => agent.timeout(remaining.min(CHECK_REQUEST_TIMEOUT)),
            RequestTimeout::Transfer => agent
                .timeout_read(remaining.min(TRANSFER_IDLE_TIMEOUT))
                .timeout_write(remaining.min(TRANSFER_IDLE_TIMEOUT)),
        }
        .build();
        let response = agent
            .request_url("GET", &url)
            .set("Accept", accept)
            .set("Accept-Encoding", "identity")
            .call()
            .map_err(|error| match error {
                ureq::Error::Status(status, _) => UpdateError::HttpStatus(status),
                ureq::Error::Transport(_) => UpdateError::Network,
            })?;
        match response.status() {
            200 => return Ok(response),
            301 | 302 | 303 | 307 | 308 if redirects < MAX_ASSET_REDIRECTS => {
                let source = source.ok_or(UpdateError::InvalidResponse)?;
                let location = response
                    .header("Location")
                    .ok_or(UpdateError::InvalidResponse)?;
                url = redirect_asset(source, &url, location)?;
            }
            _ => return Err(UpdateError::InvalidResponse),
        }
    }
    unreachable!("the final request returns a result")
}

fn response_length(response: &ureq::Response) -> Result<Option<u64>, UpdateError> {
    if response
        .header("Content-Encoding")
        .is_some_and(|encoding| !encoding.eq_ignore_ascii_case("identity"))
    {
        return Err(UpdateError::InvalidResponse);
    }
    response
        .header("Content-Length")
        .map(|length| length.parse().map_err(|_| UpdateError::InvalidResponse))
        .transpose()
}

fn response_bytes(response: ureq::Response, limit: u64) -> Result<Vec<u8>, UpdateError> {
    if response_length(&response)?.is_some_and(|length| length > limit) {
        return Err(UpdateError::InvalidResponse);
    }
    let mut bytes = Vec::new();
    response
        .into_reader()
        .take(limit + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| UpdateError::Network)?;
    if bytes.len() as u64 > limit {
        return Err(UpdateError::InvalidResponse);
    }
    Ok(bytes)
}

fn check_source(
    source: Source,
    channel: Channel,
    target: Target,
    current: &Version,
    public_key: &str,
    get: &mut impl FnMut(Url, Instant, &str, Option<Source>) -> Result<ureq::Response, UpdateError>,
) -> Result<Option<AvailableUpdate>, UpdateError> {
    let deadline = Instant::now() + CHECK_TIMEOUT;
    let accept = match source {
        Source::Github => "application/vnd.github+json",
        Source::Gitee => "application/json",
    };
    let mut releases = Vec::new();
    // Both APIs return recent releases first. Check at most 300 entries with
    // one shared network budget and never follow API-provided pagination URLs.
    for page in 1..=MAX_RELEASE_PAGES {
        let response = get(source.release_list(page), deadline, accept, None)?;
        let bytes = response_bytes(response, MAX_LIST_BYTES)?;
        let mut entries: Vec<Release> =
            serde_json::from_slice(&bytes).map_err(|_| UpdateError::InvalidResponse)?;
        if entries.len() > RELEASES_PER_PAGE {
            return Err(UpdateError::InvalidResponse);
        }
        let last = entries.len() < RELEASES_PER_PAGE;
        releases.append(&mut entries);
        if last {
            break;
        }
    }
    let Some(version) = select_release(releases, current, channel) else {
        return Ok(None);
    };
    let mut asset_bytes = |file, limit| {
        let response = get(
            source.release_asset(&version, file),
            deadline,
            "application/octet-stream",
            Some(source),
        )?;
        response_bytes(response, limit)
    };
    let manifest = asset_bytes(MANIFEST, MAX_MANIFEST_BYTES)?;
    let signature = asset_bytes(SIGNATURE, MAX_SIGNATURE_BYTES)?;
    let update = verify_manifest(&manifest, &signature, public_key, version, target)?;
    Ok(Some(AvailableUpdate { source, ..update }))
}

fn check_with(
    channel: Channel,
    target: Target,
    current: &Version,
    public_key: &str,
    mut get: impl FnMut(Url, Instant, &str, Option<Source>) -> Result<ureq::Response, UpdateError>,
) -> Result<Option<AvailableUpdate>, UpdateError> {
    let primary = check_source(
        Source::Github,
        channel,
        target,
        current,
        public_key,
        &mut get,
    );
    match primary {
        Ok(update) => Ok(update),
        Err(primary_error) => {
            log_fallback("check", Source::Github, &primary_error);
            match check_source(
                Source::Gitee,
                channel,
                target,
                current,
                public_key,
                &mut get,
            ) {
                Ok(Some(update)) => Ok(Some(update)),
                // An empty mirror cannot establish the primary is up to date.
                Ok(None) => Err(primary_error),
                Err(mirror_error) => Err(UpdateError::Sources {
                    primary: Box::new(primary_error),
                    fallback: Box::new(mirror_error),
                }),
            }
        }
    }
}

/// Check for a newer signed release. Call outside the UI thread.
pub(crate) fn check(channel: Channel) -> Result<Option<AvailableUpdate>, UpdateError> {
    let target = Target::current()?;
    if !is_configured() {
        return Err(UpdateError::NotConfigured);
    }
    check_with(
        channel,
        target,
        &current_version(),
        PUBLIC_KEY,
        |url, deadline, accept, source| {
            request(url, deadline, accept, source, RequestTimeout::Metadata)
        },
    )
}

fn log_fallback(operation: &str, source: Source, error: &UpdateError) {
    let (host, _) = source.repository();
    eprintln!("Inkling update {operation} via {host}: {error}. Trying the backup source.");
}

fn write_verified_artifact(
    mut input: impl Read,
    mut output: impl Write,
    artifact: &VerifiedArtifact,
) -> Result<(), UpdateError> {
    let mut remaining = artifact.size;
    let mut digest = Sha256::new();
    let mut buffer = [0; 64 * 1024];
    while remaining > 0 {
        let limit = remaining.min(buffer.len() as u64) as usize;
        let count = input
            .read(&mut buffer[..limit])
            .map_err(|_| UpdateError::Network)?;
        if count == 0 {
            return Err(UpdateError::InvalidArtifact);
        }
        remaining -= count as u64;
        digest.update(&buffer[..count]);
        output
            .write_all(&buffer[..count])
            .map_err(UpdateError::Storage)?;
    }
    let digest: [u8; 32] = digest.finalize().into();
    if input
        .read(&mut buffer[..1])
        .map_err(|_| UpdateError::Network)?
        != 0
        || digest != artifact.sha256
    {
        return Err(UpdateError::InvalidArtifact);
    }
    Ok(())
}

fn persist_artifact(
    update: &AvailableUpdate,
    directory: &Path,
    input: impl Read,
) -> Result<PathBuf, UpdateError> {
    let destination = directory.join(&update.artifact.file);
    // The artifact is verified while it streams into the staged file, then
    // published with a no-clobber rename. This path historically does not sync
    // the parent directory.
    let mut staged = StagedWrite::create(
        &destination,
        &AtomicWriteOptions {
            clobber: Clobber::NoClobber,
            parent_sync: ParentSync::Skip,
            temp_prefix: Some(".inkling-update-"),
            ..AtomicWriteOptions::default()
        },
    )
    .map_err(UpdateError::Storage)?;
    write_verified_artifact(input, staged.file_mut(), &update.artifact)?;
    staged.sync().map_err(UpdateError::Storage)?;
    staged.commit_noclobber().map_err(|error| {
        if error.kind() == io::ErrorKind::AlreadyExists {
            UpdateError::DestinationExists
        } else {
            UpdateError::Storage(error)
        }
    })?;
    Ok(destination)
}

/// Download and verify an update in a temporary file before publishing its
/// canonical filename in the user's chosen directory. Call off the UI thread.
pub(crate) fn download(update: &AvailableUpdate, directory: &Path) -> Result<PathBuf, UpdateError> {
    download_with(update, directory, |url, deadline, accept, source| {
        request(url, deadline, accept, source, RequestTimeout::Transfer)
    })
}

struct TransferReader<R> {
    inner: R,
    deadline: Instant,
}

impl<R: Read> Read for TransferReader<R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if Instant::now() < self.deadline {
            let count = self.inner.read(buffer)?;
            if Instant::now() < self.deadline {
                return Ok(count);
            }
        }
        Err(io::Error::from(io::ErrorKind::TimedOut))
    }
}

fn download_with(
    update: &AvailableUpdate,
    directory: &Path,
    mut get: impl FnMut(Url, Instant, &str, Option<Source>) -> Result<ureq::Response, UpdateError>,
) -> Result<PathBuf, UpdateError> {
    let mut from_source = |source: Source| {
        let deadline = Instant::now() + DOWNLOAD_TIMEOUT;
        let response = get(
            source.release_asset(&update.version, &update.artifact.file),
            deadline,
            "application/octet-stream",
            Some(source),
        )?;
        if response_length(&response)?.is_some_and(|length| length != update.artifact.size) {
            return Err(UpdateError::InvalidArtifact);
        }
        persist_artifact(
            update,
            directory,
            TransferReader {
                inner: response.into_reader(),
                deadline,
            },
        )
    };
    match from_source(update.source) {
        Err(primary_error)
            if !matches!(
                primary_error,
                UpdateError::Storage(_) | UpdateError::DestinationExists
            ) =>
        {
            log_fallback("download", update.source, &primary_error);
            from_source(update.source.fallback()).map_err(|fallback| match fallback {
                UpdateError::Storage(_) | UpdateError::DestinationExists => fallback,
                _ => UpdateError::Sources {
                    primary: Box::new(primary_error),
                    fallback: Box::new(fallback),
                },
            })
        }
        result => result,
    }
}

#[cfg(test)]
mod tests;
