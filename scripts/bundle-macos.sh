#!/bin/sh
# Build a locally runnable Inkling app bundle for Apple Silicon macOS.
#
# Defaults keep the existing workflow working:
#   sh scripts/bundle-macos.sh
#   open target/macos/Inkling.app
#
# The default is ad-hoc signing for local use. A Developer ID identity and a
# notarytool profile enable hardened signing and notarization.

set -eu
umask 022
python=${INKLING_PYTHON:-python3}

usage() {
    cat <<'USAGE'
Usage: sh scripts/bundle-macos.sh [options]

Build target/release/inkling with Cargo and package an ad-hoc signed
target/macos/Inkling.app plus a ZIP archive.

Options:
  --version VERSION        Assert the full version in Cargo.toml.
  --build-number NUMBER    CFBundleVersion (one to three numerical components).
                           Default: $INKLING_BUILD_NUMBER or 1.
  --bundle-id ID           Stable local CFBundleIdentifier.
                           Default: local.inkling.app
  --output DIR             Output directory. Default: target/macos
  --artifact-name NAME     ZIP base name, with or without .zip.
                           Default: Inkling-$version-macos-arm64
  --skip-build             Reuse an existing binary; useful for packaging checks.
  --no-zip                 Build and sign without a ZIP. BUILD-INFO records
                           artifact=none; this staging output has no archive
                           acceptance evidence.
  -h, --help               Show this help.

Environment equivalents: INKLING_VERSION, INKLING_BUILD_NUMBER,
INKLING_BUNDLE_ID, INKLING_OUTPUT_DIR, INKLING_ARTIFACT_NAME,
INKLING_SKIP_BUILD=1, INKLING_NO_ZIP=1.

Set INKLING_MACOS_SIGN_IDENTITY and INKLING_MACOS_NOTARY_PROFILE together for
Developer ID signing and notarization. INKLING_MACOS_NOTARY_KEYCHAIN optionally
selects the keychain containing that profile. This mode requires a ZIP.
Set INKLING_PACKAGE_MODE=public-release for a public archive. Developer ID
signing is optional; when configured, public packaging requires the expected
INKLING_MACOS_TEAM_ID of the publisher.

This script requires Apple Silicon macOS and Python 3.9 or newer. Cargo also honours
CARGO_TARGET_DIR. Set INKLING_PYTHON to choose a Python executable.
Pass the same --version, --artifact-name, and --bundle-id to
check-ci-package.py when verifying a custom archive.
An unversioned snapshot requires source-manifest.txt.
USAGE
}

fail() {
    printf '错误：%s\n' "$*" >&2
    exit 1
}

script_dir=$(CDPATH='' cd "$(dirname "$0")" && pwd)
repo_dir=$(CDPATH='' cd "$script_dir/.." && pwd)
cd "$repo_dir"

[ "$(uname -s)" = Darwin ] || fail "此脚本只能在 macOS 上运行。"
host_arch=$(uname -m)
[ "$host_arch" = arm64 ] || fail "当前仅支持 Apple Silicon（arm64），检测到 ${host_arch}。"

version=${INKLING_VERSION:-}
build_number=${INKLING_BUILD_NUMBER:-1}
bundle_id=${INKLING_BUNDLE_ID:-local.inkling.app}
output_dir=${INKLING_OUTPUT_DIR:-target/macos}
artifact_name=${INKLING_ARTIFACT_NAME:-}
skip_build=${INKLING_SKIP_BUILD:-0}
make_zip=1
if [ "${INKLING_NO_ZIP:-0}" = 1 ]; then
    make_zip=0
fi
source_date_epoch=${SOURCE_DATE_EPOCH:-315532800}
case "$source_date_epoch" in
    ''|*[!0-9]*) fail "SOURCE_DATE_EPOCH 必须是非负整数：$source_date_epoch" ;;
esac

while [ "$#" -gt 0 ]; do
    case "$1" in
        --version)
            [ "$#" -ge 2 ] || fail "--version 需要参数。"
            version=$2
            shift 2
            ;;
        --version=*)
            version=${1#*=}
            shift
            ;;
        --build-number)
            [ "$#" -ge 2 ] || fail "--build-number 需要参数。"
            build_number=$2
            shift 2
            ;;
        --build-number=*)
            build_number=${1#*=}
            shift
            ;;
        --bundle-id)
            [ "$#" -ge 2 ] || fail "--bundle-id 需要参数。"
            bundle_id=$2
            shift 2
            ;;
        --bundle-id=*)
            bundle_id=${1#*=}
            shift
            ;;
        --output)
            [ "$#" -ge 2 ] || fail "--output 需要参数。"
            output_dir=$2
            shift 2
            ;;
        --output=*)
            output_dir=${1#*=}
            shift
            ;;
        --artifact-name)
            [ "$#" -ge 2 ] || fail "--artifact-name 需要参数。"
            artifact_name=$2
            shift 2
            ;;
        --artifact-name=*)
            artifact_name=${1#*=}
            shift
            ;;
        --skip-build)
            skip_build=1
            shift
            ;;
        --no-zip)
            make_zip=0
            shift
            ;;
        -h|--help)
            usage
            exit 0
            ;;
        *)
            fail "未知选项：$1（使用 --help 查看用法）"
            ;;
    esac
done

command -v "$python" >/dev/null 2>&1 || fail "找不到 Python 3.9+，可用 INKLING_PYTHON 指定。"
version_tool=$repo_dir/scripts/release_semver.py
version=$("$python" -I "$version_tool" --version "$version" version)
version_core=$("$python" -I "$version_tool" core)
build_number=$("$python" -I "$version_tool" --build-number "$build_number" build-number)
case "$bundle_id" in
    ''|*[!A-Za-z0-9.-]*|[.-]*|*[.-]|*..*) fail "Bundle ID 格式无效：$bundle_id" ;;
esac

artifact_name=$("$python" -I "$version_tool" --platform macos --artifact-name "$artifact_name" artifact)
zip_name=$artifact_name.zip
sign_identity=${INKLING_MACOS_SIGN_IDENTITY:-}
notary_profile=${INKLING_MACOS_NOTARY_PROFILE:-}
notary_keychain=${INKLING_MACOS_NOTARY_KEYCHAIN:-}
package_mode=${INKLING_PACKAGE_MODE:-trial}
expected_team_id=${INKLING_MACOS_TEAM_ID:-}
code_signing=ad-hoc
if [ -n "$sign_identity$notary_profile$notary_keychain" ]; then
    [ -n "$sign_identity" ] && [ "$sign_identity" != - ] && [ -n "$notary_profile" ] ||
        fail "Developer ID 签名和公证需同时指定签名身份与 notarytool profile。"
    [ "$make_zip" = 1 ] || fail "公证需要 ZIP 归档。"
    code_signing=developer-id
fi
case "$package_mode" in
    trial) ;;
    public-release)
        [ "$make_zip" = 1 ] || fail "公开发布需要 ZIP 归档。"
        if [ "$code_signing" = developer-id ]; then
            [ -n "$expected_team_id" ] || fail "Developer ID 公开发布需要 INKLING_MACOS_TEAM_ID。"
        fi
        ;;
    *) fail "INKLING_PACKAGE_MODE 必须为 trial 或 public-release。" ;;
esac
if [ -n "$expected_team_id" ]; then
    [ "$code_signing" = developer-id ] || fail "指定 INKLING_MACOS_TEAM_ID 时需要 Developer ID 签名和公证。"
    case "$expected_team_id" in
        *[!ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789]*) fail "INKLING_MACOS_TEAM_ID 只能包含大写字母和数字。" ;;
    esac
    [ "${#expected_team_id}" = 10 ] || fail "INKLING_MACOS_TEAM_ID 必须为 10 个字符。"
fi

if [ "$skip_build" != 1 ]; then
    cargo build --locked --release --bin inkling
fi

target_dir=${CARGO_TARGET_DIR:-target}
if [ -n "${CARGO_BUILD_TARGET:-}" ]; then
    binary_dir=$target_dir/$CARGO_BUILD_TARGET/release
else
    binary_dir=$target_dir/release
fi
binary=$binary_dir/inkling
[ -x "$binary" ] || fail "找不到可执行文件：${binary}（请先构建，或去掉 --skip-build）。"
"$python" -I "$version_tool" --binary "$binary" --package-mode "$package_mode" verify-binary

mkdir -p "$output_dir"
app=$output_dir/Inkling.app
if [ "$code_signing" = developer-id ]; then
    notary_tmp=$(mktemp -d "$output_dir/.notarization.XXXXXX")
    trap 'rm -rf "$notary_tmp"' 0
    trap 'exit 1' HUP INT TERM
    app=$notary_tmp/Inkling.app
fi
rm -rf "$app"
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"

install -m 0755 "$binary" "$app/Contents/MacOS/Inkling"
printf 'APPL????' > "$app/Contents/PkgInfo"

icon_src=$repo_dir/assets/icons/app/macos/Inkling.icns
[ -f "$icon_src" ] || fail "找不到图标：$icon_src"
install -m 0644 "$icon_src" "$app/Contents/Resources/Inkling.icns"

# The committed third_party/ pair is the single canonical disclosure
# inventory. --check fails if the checked-in output is stale for this tree.
# It regenerates with the epoch recorded in DISCLOSURE_MANIFEST.json, so the
# packaging SOURCE_DATE_EPOCH above cannot make the disclosure gate drift.
"$python" -I "$repo_dir/scripts/generate-third-party-notices.py" \
    --root "$repo_dir" --check
resources=$app/Contents/Resources
install -m 0644 "$repo_dir/third_party/THIRD_PARTY_NOTICES.txt" \
    "$resources/THIRD_PARTY_NOTICES.txt"
install -m 0644 "$repo_dir/third_party/sbom.spdx.json" \
    "$resources/sbom.spdx.json"
install -m 0644 "$repo_dir/LICENSE" "$resources/LICENSE"
install -m 0644 "$repo_dir/NOTICE" "$resources/NOTICE"
"$python" -I "$repo_dir/scripts/write-package-metadata.py" \
    --platform macos \
    --version "$version" \
    --root "$repo_dir" \
    --binary "$app/Contents/MacOS/Inkling" \
    --disclosure-dir "$resources" \
    --disclosure-manifest "$repo_dir/third_party/DISCLOSURE_MANIFEST.json" \
    --archive-name "$zip_name" \
    --output "$resources/PACKAGE_METADATA.json"
"$python" -I "$repo_dir/scripts/release-metadata.py" --root "$repo_dir" \
    --exclude "$output_dir" --exclude "$target_dir" distribution \
    --platform macos --code-signing "$code_signing" --package-mode "$package_mode" \
    --output "$app/Contents/Resources/DISTRIBUTION.txt"

cat > "$app/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleDevelopmentRegion</key><string>en</string>
    <key>CFBundleDisplayName</key><string>Inkling</string>
    <key>CFBundleLocalizations</key>
    <array>
        <string>en</string>
        <string>zh-Hans</string>
    </array>
    <key>CFBundleName</key><string>Inkling</string>
    <key>LSHasLocalizedDisplayName</key><true/>
    <key>CFBundleExecutable</key><string>Inkling</string>
    <key>CFBundleIconFile</key><string>Inkling</string>
    <key>CFBundleIdentifier</key><string>$bundle_id</string>
    <key>CFBundleInfoDictionaryVersion</key><string>6.0</string>
    <key>CFBundlePackageType</key><string>APPL</string>
    <key>CFBundleSignature</key><string>????</string>
    <key>CFBundleShortVersionString</key><string>$version_core</string>
    <key>CFBundleVersion</key><string>$build_number</string>
    <key>InklingReleaseVersion</key><string>$version</string>
    <key>CFBundleDocumentTypes</key>
    <array>
        <dict>
            <key>CFBundleTypeName</key><string>Markdown Document</string>
            <key>CFBundleTypeRole</key><string>Editor</string>
            <key>LSHandlerRank</key><string>Alternate</string>
            <key>LSItemContentTypes</key>
            <array><string>net.daringfireball.markdown</string></array>
        </dict>
        <dict>
            <key>CFBundleTypeName</key><string>Plain Text Document</string>
            <key>CFBundleTypeRole</key><string>Editor</string>
            <key>LSHandlerRank</key><string>Alternate</string>
            <key>LSItemContentTypes</key>
            <array><string>public.plain-text</string></array>
        </dict>
    </array>
    <key>UTImportedTypeDeclarations</key>
    <array>
        <dict>
            <key>UTTypeIdentifier</key><string>net.daringfireball.markdown</string>
            <key>UTTypeDescription</key><string>Markdown Document</string>
            <key>UTTypeConformsTo</key>
            <array><string>public.plain-text</string></array>
            <key>UTTypeTagSpecification</key>
            <dict>
                <key>public.filename-extension</key>
                <array>
                    <string>md</string><string>markdown</string><string>mdown</string>
                    <string>mkd</string><string>mkdn</string>
                </array>
                <key>public.mime-type</key><string>text/markdown</string>
            </dict>
        </dict>
    </array>
    <key>NSDesktopFolderUsageDescription</key><string>Inkling uses the Desktop to open files and folders you choose and restore your workspace.</string>
    <key>NSDocumentsFolderUsageDescription</key><string>Inkling uses Documents to open files and folders you choose and restore your workspace.</string>
    <key>NSDownloadsFolderUsageDescription</key><string>Inkling uses Downloads to open files and folders you choose and restore your workspace.</string>
    <key>LSApplicationCategoryType</key><string>public.app-category.productivity</string>
    <key>NSHighResolutionCapable</key><true/>
    <key>NSPrincipalClass</key><string>NSApplication</string>
</dict>
</plist>
PLIST

plutil -lint "$app/Contents/Info.plist" >/dev/null
plutil -extract CFBundleIdentifier raw -o - "$app/Contents/Info.plist" >/dev/null

# Finder uses the localized display name; the executable and bundle name stay
# stable so paths, signing identifiers, and automation do not change.
mkdir -p "$app/Contents/Resources/en.lproj" "$app/Contents/Resources/zh-Hans.lproj"
cat > "$app/Contents/Resources/en.lproj/InfoPlist.strings" <<'STRINGS'
CFBundleDisplayName = "Inkling";
CFBundleName = "Inkling";
STRINGS
cat > "$app/Contents/Resources/zh-Hans.lproj/InfoPlist.strings" <<'STRINGS'
CFBundleDisplayName = "轻墨";
CFBundleName = "轻墨";
NSDesktopFolderUsageDescription = "轻墨需要访问桌面，以打开你选择的文件和文件夹并恢复工作区。";
NSDocumentsFolderUsageDescription = "轻墨需要访问文稿，以打开你选择的文件和文件夹并恢复工作区。";
NSDownloadsFolderUsageDescription = "轻墨需要访问下载文件夹，以打开你选择的文件和文件夹并恢复工作区。";
STRINGS

if [ "$make_zip" = 1 ]; then
    artifact_for_info=$zip_name
else
    artifact_for_info=none
fi
"$python" -I "$repo_dir/scripts/release-metadata.py" --root "$repo_dir" \
    --exclude "$output_dir" --exclude "$target_dir" build-info \
    --platform macos \
    --architecture arm64 \
    --version "$version" \
    --artifact "$artifact_for_info" \
    --bundle-id "$bundle_id" \
    --code-signing "$code_signing" \
    --package-mode "$package_mode" \
    --sbom "$app/Contents/Resources/sbom.spdx.json" \
    --binary "$app/Contents/MacOS/Inkling" \
    --binary-relative Contents/MacOS/Inkling \
    --output "$app/Contents/Resources/BUILD-INFO.txt"

# Sign only after every resource, including BUILD-INFO, is present. The final
# executable and archive hashes are recorded by check-ci-package.py because
# codesign may rewrite the Mach-O signature whenever the bundle is sealed.
if [ "$code_signing" = developer-id ]; then
    codesign --force --sign "$sign_identity" --timestamp --options runtime --identifier "$bundle_id" "$app"
    requirement='anchor apple generic and certificate leaf[field.1.2.840.113635.100.6.1.13] exists'
    if [ -n "$expected_team_id" ]; then
        requirement="$requirement and certificate leaf[subject.OU] = \"$expected_team_id\""
    fi
    codesign --verify --strict "-R=$requirement" "$app"
else
    codesign --force --sign - --timestamp=none --identifier "$bundle_id" "$app"
fi
codesign --verify --strict --verbose=2 "$app"

if [ "$code_signing" = developer-id ]; then
    ditto -c -k --keepParent "$app" "$notary_tmp/submission.zip"
    set -- xcrun notarytool submit "$notary_tmp/submission.zip" \
        --wait --output-format json --keychain-profile "$notary_profile"
    if [ -n "$notary_keychain" ]; then
        set -- "$@" --keychain "$notary_keychain"
    fi
    "$@" > "$notary_tmp/result.json"
    "$python" -I -c '
import json, sys
with open(sys.argv[1], encoding="utf-8") as file:
    result = json.load(file)
if result.get("status") != "Accepted":
    submission = result.get("id")
    sys.exit(f"Apple notarization did not accept the app (submission {submission!r})")
' "$notary_tmp/result.json"
    xcrun stapler staple "$app"
    xcrun stapler validate "$app"
    codesign --verify --strict --verbose=2 "$app"
    rm -rf "$output_dir/Inkling.app"
    mv "$app" "$output_dir/Inkling.app"
    app=$output_dir/Inkling.app
fi

printf '\nApp bundle: %s\n' "$app"
printf 'Version:    %s (%s)\n' "$version" "$build_number"
printf 'Bundle ID:  %s\n' "$bundle_id"

if [ "$make_zip" = 1 ]; then
    zip_path=$output_dir/$zip_name
    rm -f "$zip_path" "$zip_path.sha256"
    "$python" -I "$repo_dir/scripts/deterministic-archive.py" zip \
        --source "$app" \
        --prefix "Inkling.app" \
        --output "$zip_path" \
        --source-date-epoch "$source_date_epoch"
    printf 'ZIP:        %s\n' "$zip_path"
    printf 'Sidecar:    %s\n' "$zip_path.sha256"
fi

printf '\nRun locally:\n  open "%s"\n' "$app"
printf 'Probe:\n  "%s/Contents/MacOS/Inkling" --probe examples/trial.md\n' "$app"
du -sh "$app"
if [ "$make_zip" = 1 ]; then
    du -sh "$zip_path"
fi
