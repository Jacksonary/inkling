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
const MAX_ATOM_BYTES: u64 = 1024 * 1024;
const MAX_ATOM_ENTRIES: usize = 100;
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

fn parse_tag_version(tag: &str) -> Option<Version> {
    let text = tag.strip_prefix('v')?;
    let version = Version::parse(text).ok()?;
    if text.is_empty() || !version.build.is_empty() || version.to_string() != text {
        return None;
    }
    Some(version)
}

fn select_release(releases: Vec<Release>, current: &Version, channel: Channel) -> Option<Version> {
    releases
        .into_iter()
        .filter_map(|release| {
            if release.draft {
                return None;
            }
            let version = parse_tag_version(&release.tag_name)?;
            if release.prerelease == version.pre.is_empty()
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

/// GitHub serves the release feed from its web tier, so it is not subject to
/// the unauthenticated REST API's hourly quota.
fn github_release_feed() -> Url {
    Url::parse(&format!("https://github.com/{GITHUB_REPO}/releases.atom"))
        .expect("canonical release feed URL")
}

#[derive(Debug)]
struct AtomEntry {
    version: Version,
    updated: String,
}

/// Local name of an XML start tag without its optional namespace prefix.
fn local_element_name(tag: &str) -> &str {
    let end = tag
        .find(|ch: char| ch.is_ascii_whitespace() || matches!(ch, '/' | '>'))
        .unwrap_or(tag.len());
    let qualified = &tag[..end];
    qualified
        .rsplit_once(':')
        .map_or(qualified, |(_, local)| local)
}

/// Byte index of the `>` ending a start tag, plus whether it is self-closing.
fn tag_end(xml: &str, start: usize) -> Option<(usize, bool)> {
    let mut quote = None;
    for (offset, ch) in xml[start + 1..].char_indices() {
        match quote {
            Some(expected) if ch == expected => quote = None,
            Some(_) => {}
            None if matches!(ch, '"' | '\'') => quote = Some(ch),
            None if ch == '>' => {
                let end = start + 1 + offset;
                let before = &xml[start + 1..end];
                return Some((end, before.trim_end().ends_with('/')));
            }
            None => {}
        }
    }
    None
}

/// Find an opening element by local name. Returns the tag start, the content
/// start (after `>`), and whether the element closes itself.
fn find_open_element(xml: &str, name: &str) -> Option<(usize, usize, bool)> {
    let mut search = 0;
    while let Some(offset) = xml[search..].find('<') {
        let start = search + offset;
        let tag = &xml[start + 1..];
        if tag.starts_with('!') || tag.starts_with('?') || tag.starts_with('/') {
            search = start + 1;
            continue;
        }
        if local_element_name(tag) == name {
            let (end, self_closing) = tag_end(xml, start)?;
            return Some((start, end + 1, self_closing));
        }
        search = start + 1;
    }
    None
}

fn find_close_element(xml: &str, from: usize, name: &str) -> Option<usize> {
    let mut search = from;
    while let Some(offset) = xml[search..].find("</") {
        let start = search + offset;
        if local_element_name(&xml[start + 2..]) == name {
            return Some(start);
        }
        search = start + 2;
    }
    None
}

fn element_inner<'a>(xml: &'a str, name: &str) -> Option<&'a str> {
    let (_, content, self_closing) = find_open_element(xml, name)?;
    if self_closing {
        return Some("");
    }
    let close = find_close_element(xml, content, name)?;
    Some(&xml[content..close])
}

/// Attribute text of each open element matching `name`, in document order.
fn element_attributes<'a>(xml: &'a str, name: &str) -> Vec<&'a str> {
    let mut attributes = Vec::new();
    let mut search = 0;
    while let Some(offset) = xml[search..].find('<') {
        let start = search + offset;
        let tag = &xml[start + 1..];
        if tag.starts_with('!') || tag.starts_with('?') || tag.starts_with('/') {
            search = start + 1;
            continue;
        }
        let name_end = tag
            .find(|ch: char| ch.is_ascii_whitespace() || matches!(ch, '/' | '>'))
            .unwrap_or(tag.len());
        if local_element_name(&tag[..name_end]) != name {
            search = start + 1;
            continue;
        }
        let Some((end, _)) = tag_end(xml, start) else {
            break;
        };
        attributes.push(&xml[start + 1 + name_end..end]);
        search = end + 1;
    }
    attributes
}

fn attribute(attributes: &str, wanted: &str) -> Option<String> {
    let mut rest = attributes;
    loop {
        rest = rest.trim_start();
        if rest.is_empty() || rest.starts_with('/') {
            return None;
        }
        let equals = rest.find('=')?;
        let key = rest[..equals].trim_end();
        let value = rest[equals + 1..].trim_start();
        let (raw, consumed) = if let Some(inner) = value.strip_prefix('"') {
            let end = inner.find('"')?;
            (&inner[..end], end + 2)
        } else if let Some(inner) = value.strip_prefix('\'') {
            let end = inner.find('\'')?;
            (&inner[..end], end + 2)
        } else {
            let end = value
                .find(|ch: char| ch.is_ascii_whitespace() || ch == '>')
                .unwrap_or(value.len());
            (&value[..end], end)
        };
        if key == wanted {
            return Some(decode_entities(raw));
        }
        rest = &value[consumed..];
    }
}

fn decode_entities(text: &str) -> String {
    let mut decoded = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(position) = rest.find('&') {
        decoded.push_str(&rest[..position]);
        let candidate = &rest[position..];
        if let Some(end) = candidate.find(';')
            && let Some(ch) = decode_entity(&candidate[1..end])
        {
            decoded.push(ch);
            rest = &candidate[end + 1..];
            continue;
        }
        decoded.push('&');
        rest = &candidate[1..];
    }
    decoded.push_str(rest);
    decoded
}

fn decode_entity(entity: &str) -> Option<char> {
    match entity {
        "amp" => Some('&'),
        "lt" => Some('<'),
        "gt" => Some('>'),
        "quot" => Some('"'),
        "apos" => Some('\''),
        _ => {
            let number = entity.strip_prefix('#')?;
            let value = if let Some(hex) = number
                .strip_prefix('x')
                .or_else(|| number.strip_prefix('X'))
            {
                u32::from_str_radix(hex, 16).ok()?
            } else {
                number.parse().ok()?
            };
            char::from_u32(value)
        }
    }
}

fn tag_from_identifier(identifier: &str) -> Option<String> {
    let segment = identifier.rsplit('/').next()?.trim();
    (segment.starts_with('v') && segment.len() > 1).then(|| segment.to_owned())
}

fn tag_from_href(href: &str) -> Option<String> {
    let base = Url::parse("https://github.com/").ok()?;
    let url = base.join(href).ok()?;
    if url.scheme() != "https" || url.host_str() != Some("github.com") {
        return None;
    }
    let segments: Vec<_> = url.path_segments()?.collect();
    let position = segments.iter().position(|segment| *segment == "tag")?;
    let tag = *segments.get(position + 1)?;
    (tag.starts_with('v') && tag.len() > 1).then(|| tag.to_owned())
}

fn tag_from_title(title: &str) -> Option<String> {
    title.split_whitespace().find_map(|word| {
        let word = word.trim_matches(|ch: char| {
            !(ch.is_ascii_alphanumeric() || matches!(ch, '.' | '-' | '+'))
        });
        parse_tag_version(word).map(|_| word.to_owned())
    })
}

fn atom_entry_version(entry: &str) -> Option<Version> {
    let tag = element_inner(entry, "id")
        .map(|identifier| decode_entities(identifier.trim()))
        .and_then(|identifier| tag_from_identifier(&identifier))
        .or_else(|| {
            element_attributes(entry, "link")
                .into_iter()
                .find_map(|attributes| {
                    if attribute(attributes, "rel")
                        .is_some_and(|rel| !rel.eq_ignore_ascii_case("alternate"))
                    {
                        return None;
                    }
                    tag_from_href(&attribute(attributes, "href")?)
                })
        })
        .or_else(|| {
            element_inner(entry, "title")
                .map(decode_entities)
                .and_then(|title| tag_from_title(&title))
        })?;
    parse_tag_version(&tag)
}

fn parse_atom_feed(bytes: &[u8]) -> Result<Vec<AtomEntry>, UpdateError> {
    let text = std::str::from_utf8(bytes).map_err(|_| UpdateError::InvalidResponse)?;
    let (_, feed_content, self_closing) =
        find_open_element(text, "feed").ok_or(UpdateError::InvalidResponse)?;
    if self_closing {
        return Err(UpdateError::InvalidResponse);
    }
    let feed_end =
        find_close_element(text, feed_content, "feed").ok_or(UpdateError::InvalidResponse)?;
    let feed = &text[feed_content..feed_end];

    let mut entries = Vec::new();
    let mut scanned = 0;
    let mut rest = feed;
    while let Some((_, content, self_closing)) = find_open_element(rest, "entry") {
        scanned += 1;
        if scanned > MAX_ATOM_ENTRIES {
            return Err(UpdateError::InvalidResponse);
        }
        if self_closing {
            rest = &rest[content..];
            continue;
        }
        let close =
            find_close_element(rest, content, "entry").ok_or(UpdateError::InvalidResponse)?;
        let entry = &rest[content..close];
        if let Some(version) = atom_entry_version(entry) {
            let updated = element_inner(entry, "updated")
                .map(|updated| decode_entities(updated.trim()))
                .unwrap_or_default();
            entries.push(AtomEntry { version, updated });
        }
        rest = &rest[close..];
    }
    Ok(entries)
}

fn select_atom_candidates(
    entries: Vec<AtomEntry>,
    current: &Version,
    channel: Channel,
) -> Vec<Version> {
    let mut candidates: Vec<AtomEntry> = entries
        .into_iter()
        .filter(|entry| {
            channel.accepts(&entry.version) && entry.version.cmp_precedence(current).is_gt()
        })
        .collect();
    candidates.sort_by(|left, right| {
        right
            .version
            .cmp_precedence(&left.version)
            .then_with(|| right.updated.cmp(&left.updated))
    });
    candidates.dedup_by(|left, right| left.version == right.version);
    candidates.into_iter().map(|entry| entry.version).collect()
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

type Fetcher<'a> =
    dyn FnMut(Url, Instant, &str, Option<Source>) -> Result<ureq::Response, UpdateError> + 'a;

fn check_source(
    source: Source,
    channel: Channel,
    target: Target,
    current: &Version,
    public_key: &str,
    get: &mut Fetcher<'_>,
) -> Result<Option<AvailableUpdate>, UpdateError> {
    let deadline = Instant::now() + CHECK_TIMEOUT;
    match source {
        Source::Github => check_github(channel, target, current, public_key, deadline, get),
        Source::Gitee => check_api_source(
            Source::Gitee,
            channel,
            target,
            current,
            public_key,
            deadline,
            get,
        ),
    }
}

/// Prefer the Atom feed, which is not rate-limited like the REST API. Only a
/// feed that cannot be fetched or parsed falls back to the API; a feed that
/// lists candidates but has no published artifacts returns an explicit error.
fn check_github(
    channel: Channel,
    target: Target,
    current: &Version,
    public_key: &str,
    deadline: Instant,
    get: &mut Fetcher<'_>,
) -> Result<Option<AvailableUpdate>, UpdateError> {
    let entries = match fetch_github_atom(deadline, &mut *get) {
        Ok(entries) => entries,
        Err(atom_error) => {
            eprintln!(
                "Inkling update check via releases.atom: {atom_error}. Trying the GitHub API."
            );
            return check_api_source(
                Source::Github,
                channel,
                target,
                current,
                public_key,
                deadline,
                get,
            )
            .map_err(|api_error| UpdateError::Sources {
                primary: Box::new(atom_error),
                fallback: Box::new(api_error),
            });
        }
    };
    let candidates = select_atom_candidates(entries, current, channel);
    if candidates.is_empty() {
        return Ok(None);
    }
    let update = check_candidates(
        Source::Github,
        &candidates,
        target,
        public_key,
        deadline,
        get,
    )?;
    Ok(Some(update))
}

fn fetch_github_atom(
    deadline: Instant,
    get: &mut Fetcher<'_>,
) -> Result<Vec<AtomEntry>, UpdateError> {
    let response = get(
        github_release_feed(),
        deadline,
        "application/atom+xml",
        None,
    )?;
    parse_atom_feed(&response_bytes(response, MAX_ATOM_BYTES)?)
}

/// Try eligible versions newest first, skipping releases whose signed
/// manifest or signature has not been published yet.
fn check_candidates(
    source: Source,
    candidates: &[Version],
    target: Target,
    public_key: &str,
    deadline: Instant,
    get: &mut Fetcher<'_>,
) -> Result<AvailableUpdate, UpdateError> {
    let mut missing = None;
    for version in candidates {
        let mut fetch = |file: &str, limit: u64| -> Result<Vec<u8>, UpdateError> {
            let response = get(
                source.release_asset(version, file),
                deadline,
                "application/octet-stream",
                Some(source),
            )?;
            response_bytes(response, limit)
        };
        let fetched = (|| -> Result<AvailableUpdate, UpdateError> {
            let manifest = fetch(MANIFEST, MAX_MANIFEST_BYTES)?;
            let signature = fetch(SIGNATURE, MAX_SIGNATURE_BYTES)?;
            verify_manifest(&manifest, &signature, public_key, version.clone(), target)
        })();
        match fetched {
            Ok(update) => return Ok(update),
            Err(UpdateError::HttpStatus(404)) => missing = Some(UpdateError::HttpStatus(404)),
            Err(error) => return Err(error),
        }
    }
    // A parsed feed that listed only releases without artifacts is a real
    // failure, not evidence that the running version is current.
    Err(missing.unwrap_or(UpdateError::InvalidResponse))
}

fn check_api_source(
    source: Source,
    channel: Channel,
    target: Target,
    current: &Version,
    public_key: &str,
    deadline: Instant,
    get: &mut Fetcher<'_>,
) -> Result<Option<AvailableUpdate>, UpdateError> {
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
    let mut asset_bytes = |file: &str, limit: u64| -> Result<Vec<u8>, UpdateError> {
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
