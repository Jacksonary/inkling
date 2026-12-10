#!/bin/sh
# Build a local Inkling Linux x86_64 archive.
#
# This packages a native binary plus a FreeDesktop entry and a small per-user
# installer. It does not use AppImage, .deb, Flatpak, code signing, or any
# release/publish service. The archive is not a self-contained runtime.

set -eu
umask 022
python=${INKLING_PYTHON:-python3}

usage() {
    cat <<'USAGE'
Usage: sh scripts/bundle-linux.sh [options]

Build target/release/inkling and create:
  target/linux/Inkling-VERSION-linux-x86_64/
  target/linux/Inkling-VERSION-linux-x86_64.tar.gz

The staged directory contains bin/inkling, a FreeDesktop launcher,
a per-user install.sh, and runtime notes.

Options:
  --version VERSION        Assert the full version in Cargo.toml.
  --output DIR             Output directory. Default: target/linux
  --artifact-name NAME     Directory and tar.gz base name (without .tar.gz).
                           Default: Inkling-VERSION-linux-x86_64
  --skip-build             Reuse an existing binary; useful for packaging checks.
  --no-archive             Stage without creating a tar.gz. BUILD-INFO records
                           artifact=none; staging output has no archive
                           acceptance evidence.
  -h, --help               Show this help.

Environment equivalents: INKLING_VERSION, INKLING_OUTPUT_DIR,
INKLING_ARTIFACT_NAME, INKLING_SKIP_BUILD=1, INKLING_NO_ARCHIVE=1.
Set INKLING_PACKAGE_MODE=public-release for the protected release workflow.

Build prerequisites (Ubuntu/Debian names): build-essential pkg-config
libfontconfig-dev libfreetype-dev libwayland-dev libxkbcommon-dev
libxkbcommon-x11-dev libx11-xcb-dev. Runtime also needs a Vulkan or
EGL/OpenGL renderer; system libraries are not bundled. Cargo also honours
CARGO_TARGET_DIR. Python 3.9+ is required for locked third-party notices and
build provenance; set INKLING_PYTHON to choose an executable.
Pass the same --version and --artifact-name to check-ci-package.py when
verifying a custom archive.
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

[ "$(uname -s)" = Linux ] || fail "此脚本只能在 Linux 上运行。"
host_arch=$(uname -m)
[ "$host_arch" = x86_64 ] || fail "Linux x86_64 是当前支持目标；检测到 ${host_arch}。"

version=${INKLING_VERSION:-}
output_dir=${INKLING_OUTPUT_DIR:-target/linux}
artifact_name=${INKLING_ARTIFACT_NAME:-}
skip_build=${INKLING_SKIP_BUILD:-0}
source_date_epoch=${SOURCE_DATE_EPOCH:-315532800}
case "$source_date_epoch" in
    ''|*[!0-9]*) fail "SOURCE_DATE_EPOCH 必须是非负整数：$source_date_epoch" ;;
esac
make_archive=1
if [ "${INKLING_NO_ARCHIVE:-0}" = 1 ]; then
    make_archive=0
fi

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
        --no-archive)
            make_archive=0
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
artifact_name=$("$python" -I "$version_tool" --platform linux --artifact-name "$artifact_name" artifact)
package_mode=${INKLING_PACKAGE_MODE:-trial}
case "$package_mode" in
    trial)
        label_en="local trial package"
        label_zh="本地试用包"
        ;;
    public-release)
        [ "$make_archive" = 1 ] || fail "公开发布需要 tar.gz 归档。"
        label_en="public release package"
        label_zh="公开发布包"
        ;;
    *) fail "INKLING_PACKAGE_MODE 必须为 trial 或 public-release。" ;;
esac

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
bundle_dir=$output_dir/$artifact_name
rm -rf "$bundle_dir"
mkdir -p "$bundle_dir/bin" "$bundle_dir/share/applications"

icon_src_dir=$repo_dir/assets/icons/app/linux
[ -d "$icon_src_dir" ] || fail "找不到图标目录：$icon_src_dir"
for size in 16 24 32 48 64 128 256 512; do
    icon_src=$icon_src_dir/inkling-$size.png
    [ -f "$icon_src" ] || fail "缺少图标：$icon_src"
    icon_dst=$bundle_dir/share/icons/hicolor/${size}x${size}/apps
    mkdir -p "$icon_dst"
    install -m 0644 "$icon_src" "$icon_dst/inkling.png"
done

install -m 0755 "$binary" "$bundle_dir/bin/inkling"

"$python" -I "$repo_dir/scripts/release-metadata.py" --root "$repo_dir" \
    --exclude "$output_dir" --exclude "$target_dir" distribution \
    --platform linux --package-mode "$package_mode" --output "$bundle_dir/DISTRIBUTION.txt"
disclosure_dir=$bundle_dir/share/doc/inkling
mkdir -p "$disclosure_dir"
# --check regenerates with the epoch recorded in DISCLOSURE_MANIFEST.json, not
# the packaging SOURCE_DATE_EPOCH used for archive timestamps.
"$python" -I "$repo_dir/scripts/generate-third-party-notices.py" \
    --root "$repo_dir" --check
install -m 0644 "$repo_dir/third_party/THIRD_PARTY_NOTICES.txt" \
    "$disclosure_dir/THIRD_PARTY_NOTICES.txt"
install -m 0644 "$repo_dir/third_party/sbom.spdx.json" \
    "$disclosure_dir/sbom.spdx.json"
install -m 0644 "$repo_dir/LICENSE" "$disclosure_dir/LICENSE"
install -m 0644 "$repo_dir/NOTICE" "$disclosure_dir/NOTICE"
"$python" -I "$repo_dir/scripts/write-package-metadata.py" \
    --platform linux \
    --version "$version" \
    --root "$repo_dir" \
    --binary "$bundle_dir/bin/inkling" \
    --disclosure-dir "$disclosure_dir" \
    --disclosure-manifest "$repo_dir/third_party/DISCLOSURE_MANIFEST.json" \
    --archive-name "$artifact_name.tar.gz" \
    --output "$disclosure_dir/PACKAGE_METADATA.json"
if [ "$make_archive" = 1 ]; then
    artifact_for_info=$artifact_name.tar.gz
else
    artifact_for_info=none
fi
"$python" -I "$repo_dir/scripts/release-metadata.py" --root "$repo_dir" \
    --exclude "$output_dir" --exclude "$target_dir" build-info \
    --platform linux \
    --architecture x86_64 \
    --package-mode "$package_mode" \
    --version "$version" \
    --artifact "$artifact_for_info" \
    --bundle-id not-applicable \
    --sbom "$disclosure_dir/sbom.spdx.json" \
    --binary "$bundle_dir/bin/inkling" \
    --binary-relative bin/inkling \
    --output "$bundle_dir/BUILD-INFO.txt"

cat > "$bundle_dir/share/applications/local.inkling.app.desktop" <<'DESKTOP'
[Desktop Entry]
Type=Application
Version=1.0
Name=Inkling
Name[zh]=轻墨
Name[zh_CN]=轻墨
GenericName=Markdown Editor
GenericName[zh]=Markdown 编辑器
GenericName[zh_CN]=Markdown 编辑器
Comment=Open and edit local Markdown notes
Comment[zh]=打开并编辑本地 Markdown 笔记
Comment[zh_CN]=打开并编辑本地 Markdown 笔记
Exec=inkling %F
TryExec=inkling
Icon=inkling
Terminal=false
Categories=Office;TextEditor;
Keywords=markdown;editor;notes;
Keywords[zh]=Markdown;编辑器;笔记;
Keywords[zh_CN]=Markdown;编辑器;笔记;
MimeType=text/markdown;text/plain;
StartupNotify=true
StartupWMClass=local.inkling.app
DESKTOP
chmod 0644 "$bundle_dir/share/applications/local.inkling.app.desktop"

cat > "$bundle_dir/install.sh" <<'INSTALL'
#!/bin/sh
set -eu
umask 022

fail() {
    printf '错误：%s\n' "$*" >&2
    exit 1
}

here=$(CDPATH='' cd "$(dirname "$0")" && pwd)
data_home=${XDG_DATA_HOME:-$HOME/.local/share}
prefix=${INKLING_INSTALL_PREFIX:-$data_home/inkling}
bin_dir=${INKLING_BIN_DIR:-$HOME/.local/bin}
case "$bin_dir" in
    *\"*) fail "INKLING_BIN_DIR 不能包含双引号。" ;;
esac

mkdir -p "$prefix" "$bin_dir" "$data_home/applications"
rm -rf "$prefix/bin" "$prefix/share"
cp -R "$here/bin" "$prefix/bin"
cp -R "$here/share" "$prefix/share"
ln -sfn "$prefix/bin/inkling" "$bin_dir/inkling"

# Icons must live under the XDG icon theme path for the launcher to resolve Icon=inkling.
if [ -d "$here/share/icons" ]; then
    mkdir -p "$data_home/icons"
    cp -R "$here/share/icons/." "$data_home/icons/"
fi

escaped_bin=$(printf '%s' "$bin_dir/inkling" | sed 's/[\\&|]/\\&/g')
desktop_src=$here/share/applications/local.inkling.app.desktop
desktop_dst=$data_home/applications/local.inkling.app.desktop
sed \
    -e "s|^Exec=.*|Exec=\"$escaped_bin\" %F|" \
    -e "s|^TryExec=.*|TryExec=$escaped_bin|" \
    "$desktop_src" > "$desktop_dst"
chmod 0755 "$desktop_dst"

if command -v update-desktop-database >/dev/null 2>&1; then
    update-desktop-database "$data_home/applications" >/dev/null 2>&1 || true
fi

printf '已为当前用户安装 轻墨。\n'
printf '程序：%s\n' "$prefix/bin/inkling"
printf '运行：%s [FILE.md]\n' "$bin_dir/inkling"
printf '菜单项：%s\n' "$desktop_dst"
printf '如 %s 不在 PATH 中，可重新登录或把该目录加入 PATH。\n' "$bin_dir"
INSTALL
chmod 0755 "$bundle_dir/install.sh"

cat > "$bundle_dir/README.txt" <<README
Inkling $version — Linux $host_arch $label_en
轻墨 $version — Linux $host_arch $label_zh

Run / 运行:
  ./bin/inkling
  ./bin/inkling path/to/note.md
  ./bin/inkling --probe path/to/note.md

Install for the current user (binary, desktop menu entry, launcher):
  ./install.sh

This archive is not an AppImage, .deb, Flatpak, or a self-contained runtime.
It expects Linux x86_64 with glibc and system Wayland or X11 support, including
fontconfig/FreeType, libxkbcommon, and a Vulkan or EGL/OpenGL renderer.

The binary was built on the host shown below. Cross-machine runtime behavior,
desktop integration, input methods, accessibility, and older glibc versions
were not exercised by the packaging step.

  $(uname -srm)

There is no upload, release, or publishing step in this package.
README
chmod 0644 "$bundle_dir/README.txt"

if command -v ldd >/dev/null 2>&1; then
    missing_libs=$(ldd "$bundle_dir/bin/inkling" 2>/dev/null | awk '/not found/ {print}')
    [ -z "$missing_libs" ] || fail "打包机缺少运行时库：$missing_libs"
fi

printf 'Linux package directory: %s\n' "$bundle_dir"
printf 'Version:               %s\n' "$version"

if [ "$make_archive" = 1 ]; then
    archive=$output_dir/$artifact_name.tar.gz
    rm -f "$archive" "$archive.sha256"
    "$python" -I "$repo_dir/scripts/deterministic-archive.py" tar-gz \
        --source "$bundle_dir" \
        --prefix "$artifact_name" \
        --output "$archive" \
        --source-date-epoch "$source_date_epoch"
    printf 'Archive:               %s\n' "$archive"
    printf 'Sidecar:               %s\n' "$archive.sha256"
fi

printf '\nRun locally:\n  "%s/bin/inkling" examples/trial.md\n' "$bundle_dir"
printf 'Install for current user:\n  "%s/install.sh"\n' "$bundle_dir"
du -sh "$bundle_dir"
if [ "$make_archive" = 1 ]; then
    du -sh "$archive"
fi
