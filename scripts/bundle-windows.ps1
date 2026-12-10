#Requires -Version 7.0
<#
.SYNOPSIS
Build a local Inkling Windows x64 ZIP.

.DESCRIPTION
Builds target/release/inkling.exe with Cargo and stages a branded folder with
Inkling.exe plus a short runtime note. Set INKLING_WINDOWS_SIGN_THUMBPRINT to
select a code-signing certificate in the current user's Personal store.
INKLING_WINDOWS_SIGNTOOL can locate signtool.exe; INKLING_WINDOWS_TIMESTAMP_URL
may override the default HTTPS RFC 3161 timestamp service.
Set INKLING_PACKAGE_MODE=public-release for a public ZIP. Authenticode is
optional; when configured, public packaging requires the expected
INKLING_WINDOWS_EXPECTED_THUMBPRINT of the publisher certificate.

A release build from source requires the MSVC build tools, the Windows SDK
(fxc.exe and rc.exe), and Rust 1.100.0. The -SkipBuild packaging path only
needs an existing target/release/inkling.exe plus Python 3.9+ for locked notices
and build provenance. Set INKLING_PYTHON to choose a Python executable.
PowerShell 7 or newer is required so the UTF-8 script and localized notes are
handled consistently.
Pass the same -Version and -ArtifactName to check-ci-package.py when verifying
a custom archive.
An unversioned snapshot requires source-manifest.txt.

.PARAMETER Version
Assert the full [package] version in Cargo.toml.

.PARAMETER OutputDir
Output directory. Defaults to target/windows.

.PARAMETER ArtifactName
ZIP and folder base name, with or without .zip.

.PARAMETER SkipBuild
Reuse an existing target/release/inkling.exe.

.PARAMETER NoZip
Stage the folder without creating a ZIP. BUILD-INFO records artifact=none;
staging output has no archive acceptance evidence.

.EXAMPLE
pwsh -NoProfile -File scripts/bundle-windows.ps1

.EXAMPLE
pwsh -NoProfile -File scripts/bundle-windows.ps1 -Version 0.1.0 -NoZip
#>
[CmdletBinding()]
param(
    [string]$Version = $env:INKLING_VERSION,
    [string]$OutputDir = $env:INKLING_OUTPUT_DIR,
    [string]$ArtifactName = $env:INKLING_ARTIFACT_NAME,
    [switch]$SkipBuild,
    [switch]$NoZip
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

function Fail {
    param([Parameter(Mandatory = $true)][string]$Message)
    [Console]::Error.WriteLine("Inkling packaging error: $Message")
    exit 1
}

$Python = $env:INKLING_PYTHON
if ([string]::IsNullOrWhiteSpace($Python)) {
    $Python = 'python'
}
$SourceDateEpoch = $env:SOURCE_DATE_EPOCH
if ([string]::IsNullOrWhiteSpace($SourceDateEpoch)) {
    $SourceDateEpoch = '315532800'
}
if ($SourceDateEpoch -notmatch '^\d+$') {
    Fail "SOURCE_DATE_EPOCH must be a non-negative integer: $SourceDateEpoch"
}

if ($env:INKLING_SKIP_BUILD -eq '1') { $SkipBuild = $true }
if ($env:INKLING_NO_ZIP -eq '1') { $NoZip = $true }

if ($env:OS -ne 'Windows_NT') {
    Fail 'this script must run on Windows.'
}
if ($env:PROCESSOR_ARCHITECTURE -ne 'AMD64') {
    Fail "Windows x64 is the supported target; detected PROCESSOR_ARCHITECTURE=$($env:PROCESSOR_ARCHITECTURE)."
}

$RepoRoot = (Resolve-Path -LiteralPath (Join-Path $PSScriptRoot '..')).Path
Set-Location -LiteralPath $RepoRoot

$VersionTool = Join-Path $RepoRoot 'scripts/release_semver.py'
$Version = & $Python -I $VersionTool "--version=$Version" --platform windows version
if ($LASTEXITCODE -ne 0) {
    Fail 'invalid package version.'
}

if ([string]::IsNullOrWhiteSpace($OutputDir)) {
    $OutputDir = 'target/windows'
}
$OutputDir = [System.IO.Path]::GetFullPath($OutputDir)

$ArtifactName = & $Python -I $VersionTool --platform windows "--artifact-name=$ArtifactName" artifact
if ($LASTEXITCODE -ne 0) {
    Fail 'invalid artifact name.'
}

$CodeSigning = 'none'
$PackageMode = if ($env:INKLING_PACKAGE_MODE) { $env:INKLING_PACKAGE_MODE } else { 'trial' }
$LabelEn = 'local trial package'
$LabelZh = '本地试用包'
$SigningThumbprint = $env:INKLING_WINDOWS_SIGN_THUMBPRINT
$ExpectedThumbprint = $env:INKLING_WINDOWS_EXPECTED_THUMBPRINT
if (-not [string]::IsNullOrEmpty($SigningThumbprint)) {
    if ($SigningThumbprint -cnotmatch '\A[a-fA-F0-9]{40}\z') {
        Fail 'INKLING_WINDOWS_SIGN_THUMBPRINT must have exactly 40 hex characters.'
    }
    $CodeSigning = 'authenticode'
    $SignTool = if ($env:INKLING_WINDOWS_SIGNTOOL) { $env:INKLING_WINDOWS_SIGNTOOL } else { 'signtool.exe' }
    $Timestamp = if ($env:INKLING_WINDOWS_TIMESTAMP_URL) {
        $env:INKLING_WINDOWS_TIMESTAMP_URL
    } else {
        'https://timestamp.digicert.com'
    }
    $TimestampUri = $null
    if (-not [uri]::TryCreate($Timestamp, [UriKind]::Absolute, [ref]$TimestampUri) -or
        $TimestampUri.Scheme -ne 'https' -or -not $TimestampUri.Host -or $TimestampUri.UserInfo) {
        Fail 'INKLING_WINDOWS_TIMESTAMP_URL must name an HTTPS timestamp service.'
    }
}
switch -CaseSensitive ($PackageMode) {
    'trial' {}
    'public-release' {
        if ($NoZip) {
            Fail 'a public release requires a ZIP.'
        }
        if ($CodeSigning -eq 'authenticode' -and [string]::IsNullOrEmpty($ExpectedThumbprint)) {
            Fail 'an Authenticode-signed public release requires INKLING_WINDOWS_EXPECTED_THUMBPRINT.'
        }
        $LabelEn = 'public release package'
        $LabelZh = '公开发布包'
    }
    default { Fail 'INKLING_PACKAGE_MODE must be trial or public-release.' }
}
if (-not [string]::IsNullOrEmpty($ExpectedThumbprint)) {
    if ($CodeSigning -ne 'authenticode' -or
        $ExpectedThumbprint -cnotmatch '\A[a-fA-F0-9]{40}\z' -or
        $ExpectedThumbprint -ne $SigningThumbprint) {
        Fail 'the selected signing certificate must match INKLING_WINDOWS_EXPECTED_THUMBPRINT.'
    }
}
if ($CodeSigning -eq 'none' -and ($env:INKLING_WINDOWS_SIGNTOOL -or $env:INKLING_WINDOWS_TIMESTAMP_URL)) {
    Fail 'Windows signing options require INKLING_WINDOWS_SIGN_THUMBPRINT.'
}

if (-not $SkipBuild) {
    & cargo build --locked --release --bin inkling
    if ($LASTEXITCODE -ne 0) {
        Fail "cargo build failed with exit code $LASTEXITCODE."
    }
}

$TargetDir = $env:CARGO_TARGET_DIR
if ([string]::IsNullOrWhiteSpace($TargetDir)) {
    $TargetDir = Join-Path $RepoRoot 'target'
} elseif (-not [System.IO.Path]::IsPathRooted($TargetDir)) {
    $TargetDir = Join-Path $RepoRoot $TargetDir
}
$BinaryDir = $TargetDir
if (-not [string]::IsNullOrWhiteSpace($env:CARGO_BUILD_TARGET)) {
    $BinaryDir = Join-Path $TargetDir (Join-Path $env:CARGO_BUILD_TARGET 'release')
} else {
    $BinaryDir = Join-Path $TargetDir 'release'
}
$Binary = Join-Path $BinaryDir 'inkling.exe'
if (-not (Test-Path -LiteralPath $Binary -PathType Leaf)) {
    Fail "could not find $Binary (build first or omit -SkipBuild)."
}
& $Python -I $VersionTool --platform windows --binary $Binary --package-mode $PackageMode verify-binary
if ($LASTEXITCODE -ne 0) {
    Fail 'packaged binary did not match the Cargo version.'
}

New-Item -ItemType Directory -Force -Path $OutputDir | Out-Null
$BundleDir = Join-Path $OutputDir $ArtifactName
if (Test-Path -LiteralPath $BundleDir) {
    Remove-Item -LiteralPath $BundleDir -Recurse -Force
}
New-Item -ItemType Directory -Force -Path $BundleDir | Out-Null
$StagedBinary = Join-Path $BundleDir 'Inkling.exe'
Copy-Item -LiteralPath $Binary -Destination $StagedBinary

if ($CodeSigning -eq 'authenticode') {
    & $SignTool sign /s My /sha1 $SigningThumbprint /fd SHA256 /tr $Timestamp /td SHA256 $StagedBinary
    if ($LASTEXITCODE -ne 0) {
        Fail 'Authenticode signing failed.'
    }
    & $SignTool verify /pa /all /tw $StagedBinary
    if ($LASTEXITCODE -ne 0) {
        Fail 'Authenticode signature or timestamp verification failed.'
    }
}

$MetadataScript = Join-Path $RepoRoot 'scripts/release-metadata.py'
& $Python -I $MetadataScript --root $RepoRoot --exclude $OutputDir --exclude $TargetDir `
    distribution --platform windows --code-signing $CodeSigning --package-mode $PackageMode `
    --output (Join-Path $BundleDir 'DISTRIBUTION.txt')
if ($LASTEXITCODE -ne 0) {
    Fail 'could not generate DISTRIBUTION.txt.'
}
# The committed third_party/ pair is the single canonical disclosure inventory.
# --check regenerates with the epoch recorded in DISCLOSURE_MANIFEST.json, not
# the packaging SOURCE_DATE_EPOCH used for archive timestamps.
& $Python -I (Join-Path $RepoRoot 'scripts/generate-third-party-notices.py') --root $RepoRoot --check
if ($LASTEXITCODE -ne 0) {
    Fail 'third-party disclosures are stale; regenerate third_party/ and retry.'
}
$ThirdParty = Join-Path $RepoRoot 'third_party'
Copy-Item -LiteralPath (Join-Path $ThirdParty 'THIRD_PARTY_NOTICES.txt') -Destination (Join-Path $BundleDir 'THIRD_PARTY_NOTICES.txt')
Copy-Item -LiteralPath (Join-Path $ThirdParty 'sbom.spdx.json') -Destination (Join-Path $BundleDir 'sbom.spdx.json')
Copy-Item -LiteralPath (Join-Path $RepoRoot 'LICENSE') -Destination (Join-Path $BundleDir 'LICENSE')
Copy-Item -LiteralPath (Join-Path $RepoRoot 'NOTICE') -Destination (Join-Path $BundleDir 'NOTICE')
& $Python -I (Join-Path $RepoRoot 'scripts/write-package-metadata.py') `
    --platform windows `
    --version $Version `
    --root $RepoRoot `
    --binary (Join-Path $BundleDir 'Inkling.exe') `
    --disclosure-dir $BundleDir `
    --disclosure-manifest (Join-Path $ThirdParty 'DISCLOSURE_MANIFEST.json') `
    --archive-name "$ArtifactName.zip" `
    --output (Join-Path $BundleDir 'PACKAGE_METADATA.json')
if ($LASTEXITCODE -ne 0) {
    Fail 'could not write PACKAGE_METADATA.json.'
}
$ArtifactForInfo = if ($NoZip) { 'none' } else { "$ArtifactName.zip" }
& $Python -I $MetadataScript --root $RepoRoot --exclude $OutputDir --exclude $TargetDir build-info `
    --platform windows `
    --architecture x64 `
    --version $Version `
    --artifact $ArtifactForInfo `
    --bundle-id not-applicable `
    --code-signing $CodeSigning `
    --package-mode $PackageMode `
    --sbom (Join-Path $BundleDir 'sbom.spdx.json') `
    --binary (Join-Path $BundleDir 'Inkling.exe') `
    --binary-relative 'Inkling.exe' `
    --output (Join-Path $BundleDir 'BUILD-INFO.txt')
if ($LASTEXITCODE -ne 0) {
    Fail 'could not generate BUILD-INFO.txt.'
}

$SignatureNote = if ($CodeSigning -eq 'authenticode') {
    'The executable is Authenticode signed. / 可执行文件已完成 Authenticode 签名。'
} else {
    @'
The executable is unsigned, so Windows SmartScreen may ask for confirmation.
可执行文件未签名，Windows SmartScreen 可能要求确认。
'@
}
$Readme = @"
Inkling $Version - Windows x64 $LabelEn
轻墨 $Version - Windows x64 $LabelZh

Run / 运行:
  Inkling.exe
  Inkling.exe path\to\note.md
  Inkling.exe --probe path\to\note.md

This folder is portable, not a Windows installer.
此文件夹是便携版，不是 Windows 安装程序。
$SignatureNote

The release build uses the locked dependency set and was packaged on the host
below. Real Windows desktop behavior, input methods, accessibility, and other
machines were not exercised by the packaging step.
release 构建使用锁定依赖，打包主机如下。未在真实 Windows 桌面验证输入法、无障碍和其他机器。

  $([System.Environment]::OSVersion.VersionString)

There is no upload, release, or publishing step in this package.
"@
$ReadmePath = Join-Path $BundleDir 'README.txt'
[System.IO.File]::WriteAllText($ReadmePath, $Readme, [System.Text.UTF8Encoding]::new($false))

Write-Host "Windows package directory: $BundleDir"
Write-Host "Version:                   $Version"

if (-not $NoZip) {
    $ZipPath = Join-Path $OutputDir "$ArtifactName.zip"
    if (Test-Path -LiteralPath $ZipPath) {
        Remove-Item -LiteralPath $ZipPath -Force
    }
    $Sidecar = "$ZipPath.sha256"
    if (Test-Path -LiteralPath $Sidecar) {
        Remove-Item -LiteralPath $Sidecar -Force
    }
    & $Python -I (Join-Path $RepoRoot 'scripts/deterministic-archive.py') zip `
        --source $BundleDir `
        --prefix $ArtifactName `
        --output $ZipPath `
        --source-date-epoch $SourceDateEpoch
    if ($LASTEXITCODE -ne 0 -or -not (Test-Path -LiteralPath $ZipPath -PathType Leaf)) {
        Fail "deterministic ZIP was not created: $ZipPath"
    }
    Write-Host "Archive:                   $ZipPath"
    Write-Host "Sidecar:                   $Sidecar"
}

Write-Host ''
Write-Host 'Run locally:'
Write-Host "  `"$(Join-Path $BundleDir 'Inkling.exe')`""
Write-Host 'Unzip the archive on a Windows x64 machine and run Inkling.exe.'
