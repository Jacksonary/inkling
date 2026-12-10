#!/usr/bin/env python3
"""Focused tests for scripts/check-ci-package.py without building a package."""

from __future__ import annotations

import base64
import hashlib
import io
import json
import struct
import sys
import tarfile
import tempfile
import unittest
import zipfile
from pathlib import Path, PurePosixPath
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parent))

from lib.checker import load_module
from lib.fixtures import compiled_profile_marker

ROOT = Path(__file__).resolve().parents[2]
SCRIPT = ROOT / "scripts/check-ci-package.py"
checker = load_module("check_ci_package", SCRIPT)

VERSION = "0.1.0"
DISCLOSURE_FILES = ("THIRD_PARTY_NOTICES.txt", "sbom.spdx.json", "PACKAGE_METADATA.json")
LINUX_ICON_FILES = (
    "share/icons/hicolor/16x16/apps/inkling.png",
    "share/icons/hicolor/24x24/apps/inkling.png",
    "share/icons/hicolor/32x32/apps/inkling.png",
    "share/icons/hicolor/48x48/apps/inkling.png",
    "share/icons/hicolor/64x64/apps/inkling.png",
    "share/icons/hicolor/128x128/apps/inkling.png",
    "share/icons/hicolor/256x256/apps/inkling.png",
    "share/icons/hicolor/512x512/apps/inkling.png",
)


def zip_bytes(entries: list[tuple[str, bytes, int]]) -> bytes:
    output = io.BytesIO()
    with zipfile.ZipFile(output, "w") as bundle:
        for name, data, mode in entries:
            info = zipfile.ZipInfo(name)
            info.external_attr = mode << 16
            bundle.writestr(info, data)
    return output.getvalue()


def tar_bytes(entries: list[tuple[str, bytes, int, bool]]) -> bytes:
    output = io.BytesIO()
    with tarfile.open(fileobj=output, mode="w:gz") as bundle:
        for name, data, mode, directory in entries:
            info = tarfile.TarInfo(name)
            info.mode = mode
            if directory:
                info.type = tarfile.DIRTYPE
                bundle.addfile(info)
            else:
                info.size = len(data)
                bundle.addfile(info, io.BytesIO(data))
    return output.getvalue()


class LayoutTests(unittest.TestCase):
    def test_expected_platform_file_sets(self) -> None:
        macos = checker.expected_layout("macos", VERSION)
        self.assertEqual(macos.archive_name, "Inkling-0.1.0-macos-arm64.zip")
        self.assertEqual(
            macos.files,
            frozenset(
                {
                    "Contents/Info.plist",
                    "Contents/PkgInfo",
                    "Contents/MacOS/Inkling",
                    "Contents/Resources/Inkling.icns",
                    "Contents/Resources/BUILD-INFO.txt",
                    "Contents/Resources/DISTRIBUTION.txt",
                    "Contents/Resources/LICENSE",
                    "Contents/Resources/NOTICE",
                    "Contents/Resources/THIRD_PARTY_NOTICES.txt",
                    "Contents/Resources/sbom.spdx.json",
                    "Contents/Resources/en.lproj/InfoPlist.strings",
                    "Contents/Resources/zh-Hans.lproj/InfoPlist.strings",
                    "Contents/Resources/PACKAGE_METADATA.json",
                    "Contents/_CodeSignature/CodeResources",
                }
            ),
        )
        self.assertEqual(macos.binary, "Contents/MacOS/Inkling")

        linux = checker.expected_layout("linux", VERSION)
        self.assertEqual(linux.archive_name, "Inkling-0.1.0-linux-x86_64.tar.gz")
        self.assertEqual(
            linux.files,
            frozenset(
                {
                    "BUILD-INFO.txt",
                    "DISTRIBUTION.txt",
                    "bin/inkling",
                    "install.sh",
                    "README.txt",
                    "share/applications/local.inkling.app.desktop",
                    "share/doc/inkling/LICENSE",
                    "share/doc/inkling/NOTICE",
                    "share/doc/inkling/THIRD_PARTY_NOTICES.txt",
                    "share/doc/inkling/sbom.spdx.json",
                    "share/doc/inkling/PACKAGE_METADATA.json",
                    *LINUX_ICON_FILES,
                }
            ),
        )

        windows = checker.expected_layout("windows", VERSION)
        self.assertEqual(
            windows.files,
            frozenset(
                {
                    "BUILD-INFO.txt",
                    "DISTRIBUTION.txt",
                    "Inkling.exe",
                    "LICENSE",
                    "NOTICE",
                    "README.txt",
                    "THIRD_PARTY_NOTICES.txt",
                    "sbom.spdx.json",
                    "PACKAGE_METADATA.json",
                }
            ),
        )

    def test_archive_member_root_must_match_layout(self) -> None:
        layout = checker.expected_layout("windows", VERSION)
        with self.assertRaises(checker.CheckError):
            checker.validate_member_names(
                layout,
                {"Inkling-0.1.0-windows-x64/Inkling.exe"},
                {"Inkling-0.1.0-windows-x64"},
            )

    def test_custom_artifact_names_derive_matching_layouts(self) -> None:
        macos = checker.expected_layout("macos", "2.0.0", "Acme-mac.zip")
        self.assertEqual(macos.archive_name, "Acme-mac.zip")
        self.assertEqual(macos.root, "Inkling.app")

        linux = checker.expected_layout("linux", "2.0.0", "Acme-linux.tar.gz")
        self.assertEqual(linux.archive_name, "Acme-linux.tar.gz")
        self.assertEqual(linux.root, "Acme-linux")
        self.assertIn("Acme-linux/bin", checker.expected_directories(linux))

        windows = checker.expected_layout("windows", "2.0.0", "Acme-windows.zip")
        self.assertEqual(windows.archive_name, "Acme-windows.zip")
        self.assertEqual(windows.root, "Acme-windows")
        self.assertIn("Inkling.exe", windows.files)

        for invalid in ("../escape", "a/b", ".hidden", ".."):
            with self.subTest(invalid=invalid):
                with self.assertRaisesRegex(checker.CheckError, "invalid artifact name"):
                    checker.expected_layout("windows", "2.0.0", invalid)

    def test_extra_or_missing_files_are_rejected(self) -> None:
        layout = checker.expected_layout("windows", VERSION)
        directory = "Inkling-0.1.0-windows-x64"
        complete = {f"{directory}/{relative}" for relative in layout.files}
        checker.validate_member_names(layout, complete, {directory})
        with self.assertRaisesRegex(checker.CheckError, "missing files"):
            checker.validate_member_names(
                layout,
                {f"{directory}/Inkling.exe"},
                {directory},
            )
        with self.assertRaisesRegex(checker.CheckError, "unexpected files"):
            checker.validate_member_names(
                layout,
                complete | {f"{directory}/surprise.dll"},
                {directory},
            )
        with self.assertRaisesRegex(checker.CheckError, "missing files"):
            missing_notices = complete - {f"{directory}/THIRD_PARTY_NOTICES.txt"}
            checker.validate_member_names(layout, missing_notices, {directory})

    def test_missing_third_party_notice_is_rejected(self) -> None:
        layout = checker.expected_layout("windows", VERSION)
        directory = "Inkling-0.1.0-windows-x64"
        files = {
            f"{directory}/{relative}"
            for relative in layout.files
            if relative != checker.THIRD_PARTY_NOTICES_NAME
        }
        with self.assertRaisesRegex(
            checker.CheckError,
            "missing files: .*THIRD_PARTY_NOTICES\\.txt",
        ):
            checker.validate_member_names(layout, files, {directory})

    def test_missing_spdx_sbom_is_rejected(self) -> None:
        layout = checker.expected_layout("windows", VERSION)
        directory = "Inkling-0.1.0-windows-x64"
        files = {
            f"{directory}/{relative}"
            for relative in layout.files
            if relative != checker.SPDX_SBOM_NAME
        }
        with self.assertRaisesRegex(checker.CheckError, "missing files: .*sbom\\.spdx\\.json"):
            checker.validate_member_names(layout, files, {directory})

    def test_member_paths_reject_traversal_and_drive_names(self) -> None:
        for name in ("../inkling", "root/../../inkling", "/etc/passwd", "C:\\inkling.exe"):
            with self.subTest(name=name):
                with self.assertRaises(checker.CheckError):
                    checker.normalize_member(name, is_directory=False)


class ProjectLicenseLayoutTests(unittest.TestCase):
    """LICENSE/NOTICE are per-platform layout files, not metadata disclosures."""

    platforms = (
        ("macos", "Contents/Resources"),
        ("linux", "share/doc/inkling"),
        ("windows", ""),
    )

    def test_license_and_notice_paths_exist_in_every_platform_layout(self) -> None:
        for platform, directory in self.platforms:
            layout = checker.expected_layout(platform, VERSION)
            for name in checker.PROJECT_LICENSE_FILES:
                with self.subTest(platform=platform, name=name):
                    relative = checker.disclosure_member_path(platform, name)
                    expected = f"{directory}/{name}" if directory else name
                    self.assertEqual(relative, expected)
                    self.assertIn(relative, layout.files)
                    # LICENSE/NOTICE are verified separately by
                    # verify_license_files; they must not drift into the shared
                    # PACKAGE_METADATA disclosure_files set.
                    self.assertNotIn(name, checker.DISCLOSURE_FILES)
                    self.assertNotIn(name, DISCLOSURE_FILES)

    def test_missing_notice_is_rejected_for_every_platform(self) -> None:
        for platform, _directory in self.platforms:
            layout = checker.expected_layout(platform, VERSION)
            notice = checker.disclosure_member_path(platform, "NOTICE")
            complete = {f"{layout.root}/{relative}" for relative in layout.files}
            directories = checker.expected_directories(layout)
            checker.validate_member_names(layout, complete, directories)
            with self.subTest(platform=platform):
                with self.assertRaisesRegex(checker.CheckError, r"missing files: .*NOTICE"):
                    checker.validate_member_names(
                        layout,
                        complete - {f"{layout.root}/{notice}"},
                        directories,
                    )

    def test_notice_content_mismatch_is_rejected_for_every_platform(self) -> None:
        for platform, _directory in self.platforms:
            with self.subTest(platform=platform), tempfile.TemporaryDirectory() as temporary:
                layout = checker.expected_layout(platform, VERSION)
                root = Path(temporary)
                packaged = {}
                for name in checker.PROJECT_LICENSE_FILES:
                    relative = checker.disclosure_member_path(platform, name)
                    path = root.joinpath(*PurePosixPath(relative).parts)
                    path.parent.mkdir(parents=True, exist_ok=True)
                    path.write_bytes((ROOT / name).read_bytes())
                    packaged[name] = path

                checker.verify_license_files(root, layout)
                packaged["NOTICE"].write_bytes(b"tampered notice\n")
                with self.assertRaisesRegex(
                    checker.CheckError, "packaged NOTICE differs from the repository"
                ):
                    checker.verify_license_files(root, layout)


    def test_verify_license_files_reports_missing_notice(self) -> None:
        for platform, _directory in self.platforms:
            with self.subTest(platform=platform), tempfile.TemporaryDirectory() as temporary:
                layout = checker.expected_layout(platform, VERSION)
                root = Path(temporary)
                for name in checker.PROJECT_LICENSE_FILES:
                    relative = checker.disclosure_member_path(platform, name)
                    path = root.joinpath(*PurePosixPath(relative).parts)
                    path.parent.mkdir(parents=True, exist_ok=True)
                    path.write_bytes((ROOT / name).read_bytes())

                notice_relative = checker.disclosure_member_path(platform, "NOTICE")
                root.joinpath(*PurePosixPath(notice_relative).parts).unlink()
                with self.assertRaisesRegex(
                    checker.CheckError,
                    "archive is missing NOTICE at " + notice_relative,
                ):
                    checker.verify_license_files(root, layout)


class MacLocalizationTests(unittest.TestCase):
    base_plist = {
        "CFBundleName": "Inkling",
        "CFBundleDisplayName": "Inkling",
        "CFBundleLocalizations": ["en", "zh-Hans"],
        "LSHasLocalizedDisplayName": True,
    }

    def make_app(self, root: Path) -> Path:
        app = root / "Inkling.app"
        for locale in checker.MACOS_LOCALIZATIONS:
            path = app / "Contents/Resources" / f"{locale}.lproj/InfoPlist.strings"
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text("CFBundleName = \"Inkling\";\n", encoding="utf-8")
        return app

    def plutil_results(self, localized_names=None):
        names = localized_names or checker.MACOS_LOCALIZED_NAMES

        def result(command: list[str], *, timeout: float) -> checker.CommandResult:
            path = Path(command[-1])
            locale = path.parent.name.removesuffix(".lproj")
            return checker.CommandResult(
                returncode=0,
                output=json.dumps(names[locale], ensure_ascii=False),
            )

        return result

    def test_accepts_exact_localized_names_through_plutil(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            app = self.make_app(Path(temporary))
            with mock.patch.object(
                checker,
                "run_command",
                side_effect=self.plutil_results(),
            ) as runner:
                checker.verify_macos_localization(app, self.base_plist, timeout=7)

        commands = [call.args[0] for call in runner.call_args_list]
        self.assertEqual(
            commands,
            [
                [
                    "plutil",
                    "-convert",
                    "json",
                    "-o",
                    "-",
                    str(app / "Contents/Resources/en.lproj/InfoPlist.strings"),
                ],
                [
                    "plutil",
                    "-convert",
                    "json",
                    "-o",
                    "-",
                    str(app / "Contents/Resources/zh-Hans.lproj/InfoPlist.strings"),
                ],
            ],
        )
        self.assertTrue(all(call.kwargs["timeout"] == 7 for call in runner.call_args_list))

    def test_rejects_wrong_localized_branding(self) -> None:
        names = {
            **checker.MACOS_LOCALIZED_NAMES,
            "zh-Hans": {"CFBundleName": "轻墨", "CFBundleDisplayName": "Inkling"},
        }
        with tempfile.TemporaryDirectory() as temporary:
            app = self.make_app(Path(temporary))
            with mock.patch.object(
                checker,
                "run_command",
                side_effect=self.plutil_results(names),
            ):
                with self.assertRaisesRegex(
                    checker.CheckError,
                    r"zh-Hans\.lproj/InfoPlist\.strings CFBundleDisplayName",
                ):
                    checker.verify_macos_localization(app, self.base_plist, timeout=5)

    def test_rejects_wrong_localization_metadata(self) -> None:
        wrong_values = (
            ("CFBundleLocalizations", ["en"]),
            ("LSHasLocalizedDisplayName", False),
            ("CFBundleName", "Inkling Notes"),
        )
        with tempfile.TemporaryDirectory() as temporary:
            app = self.make_app(Path(temporary))
            for key, value in wrong_values:
                with self.subTest(key=key):
                    with mock.patch.object(
                        checker,
                        "run_command",
                        side_effect=self.plutil_results(),
                    ):
                        with self.assertRaisesRegex(checker.CheckError, key):
                            checker.verify_macos_localization(
                                app,
                                {**self.base_plist, key: value},
                                timeout=5,
                            )


class ExtractionTests(unittest.TestCase):
    def test_extracts_expected_windows_zip_with_backslash_directory_entry(self) -> None:
        directory = "Inkling-0.1.0-windows-x64"
        archive = zip_bytes(
            [
                (directory + "\\", b"", 0o40755),
                (directory + "\\Inkling.exe", b"MZfixture", 0o100644),
                (directory + "\\README.txt", b"windows package", 0o100644),
                (directory + "\\BUILD-INFO.txt", b"build info", 0o100644),
                (directory + "\\DISTRIBUTION.txt", b"distribution", 0o100644),
                (directory + "\\LICENSE", b"license", 0o100644),
                (directory + "\\NOTICE", b"notice", 0o100644),
                (directory + "\\THIRD_PARTY_NOTICES.txt", b"notices", 0o100644),
                (directory + "\\sbom.spdx.json", b"{}", 0o100644),
                (directory + "\\PACKAGE_METADATA.json", b"{}", 0o100644),
            ]
        )
        layout = checker.expected_layout("windows", VERSION)
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            path = root / layout.archive_name
            path.write_bytes(archive)
            destination = root / "out"
            checker.extract_archive(path, destination, layout)
            self.assertEqual((destination / directory / "Inkling.exe").read_bytes(), b"MZfixture")
            self.assertEqual((destination / directory / "README.txt").read_bytes(), b"windows package")

    def test_extracts_exact_linux_tar_and_rejects_an_extra_file(self) -> None:
        root = "Inkling-0.1.0-linux-x86_64"
        entries = [
            (root + "/", b"", 0o755, True),
            (root + "/bin/", b"", 0o755, True),
            (root + "/bin/inkling", b"ELFfixture", 0o755, False),
            (root + "/BUILD-INFO.txt", b"build info", 0o644, False),
            (root + "/DISTRIBUTION.txt", b"distribution", 0o644, False),
            (root + "/install.sh", b"#!/bin/sh\n", 0o755, False),
            (root + "/share/doc/inkling/LICENSE", b"license", 0o644, False),
            (root + "/share/doc/inkling/NOTICE", b"notice", 0o644, False),
            (root + "/README.txt", b"linux package", 0o644, False),
            (
                root + "/share/applications/local.inkling.app.desktop",
                b"[Desktop Entry]\n",
                0o644,
                False,
            ),
            *(
                (root + "/share/doc/inkling/" + name, b"disclosure", 0o644, False)
                for name in DISCLOSURE_FILES
            ),
            *((root + "/" + icon, b"PNGfixture", 0o644, False) for icon in LINUX_ICON_FILES),
        ]
        layout = checker.expected_layout("linux", VERSION)
        with tempfile.TemporaryDirectory() as temporary:
            base = Path(temporary)
            archive = base / layout.archive_name
            archive.write_bytes(tar_bytes(entries))
            checker.extract_archive(archive, base / "out", layout)
            self.assertEqual((base / "out" / root / "bin/inkling").read_bytes(), b"ELFfixture")
            self.assertEqual((base / "out" / root / LINUX_ICON_FILES[-1]).read_bytes(), b"PNGfixture")

            archive.write_bytes(tar_bytes(entries + [(root + "/extra.txt", b"x", 0o644, False)]))
            with self.assertRaisesRegex(checker.CheckError, "unexpected files"):
                checker.extract_archive(archive, base / "bad", layout)


class NativeHeaderTests(unittest.TestCase):
    def test_parses_x86_64_elf(self) -> None:
        header = bytearray(64)
        header[:4] = b"\x7fELF"
        header[4] = 2
        header[5] = 1
        struct.pack_into("<H", header, 16, 3)
        struct.pack_into("<H", header, 18, 62)
        self.assertEqual(checker.parse_elf_headers(bytes(header)), (3, 62))

    def test_uses_elf_machine_to_report_non_x86_64(self) -> None:
        header = bytearray(64)
        header[:4] = b"\x7fELF"
        header[4] = 2
        header[5] = 1
        struct.pack_into("<H", header, 16, 3)
        struct.pack_into("<H", header, 18, 183)
        self.assertEqual(checker.parse_elf_headers(bytes(header))[1], 183)

    def test_parses_pe32_plus_amd64(self) -> None:
        header = bytearray(0x200)
        header[:2] = b"MZ"
        struct.pack_into("<I", header, 0x3C, 0x80)
        header[0x80:0x84] = b"PE\0\0"
        struct.pack_into("<HH", header, 0x84, 0x8664, 1)
        struct.pack_into("<H", header, 0x94, 0xF0)
        struct.pack_into("<H", header, 0x98, 0x20B)
        struct.pack_into("<H", header, 0x98 + 68, 2)
        self.assertEqual(checker.parse_pe_headers(bytes(header)), (0x8664, 2, 1))

    def test_rejects_pe32_optional_header(self) -> None:
        header = bytearray(0x200)
        header[:2] = b"MZ"
        struct.pack_into("<I", header, 0x3C, 0x80)
        header[0x80:0x84] = b"PE\0\0"
        struct.pack_into("<HH", header, 0x84, 0x8664, 1)
        struct.pack_into("<H", header, 0x94, 0xF0)
        struct.pack_into("<H", header, 0x98, 0x10B)
        with self.assertRaisesRegex(ValueError, "PE32\\+"):
            checker.parse_pe_headers(bytes(header))


class CompletedProcessStub:
    def __init__(self, returncode: int = 0, stdout: bytes = b"", stderr: bytes = b"") -> None:
        self.returncode = returncode
        self.stdout = stdout
        self.stderr = stderr


class WindowsVersionInfoTests(unittest.TestCase):
    prerelease = "2.3.4-beta.2"
    version_info = {
        "ProductName": "Inkling",
        "FileDescription": "Inkling",
        "OriginalFilename": "Inkling.exe",
        "FileVersion": prerelease,
        "ProductVersion": prerelease,
        "FileParts": [2, 3, 4, 0],
        "ProductParts": [2, 3, 4, 0],
        "IsPreRelease": True,
    }

    def test_native_query_passes_path_through_environment_and_parses_utf8(self) -> None:
        binary = Path("package") / "Inkling.exe"
        payload = {**self.version_info, "FileDescription": "Inkling – 轻墨"}
        stdout = json.dumps(payload, ensure_ascii=False).encode("utf-8")
        with mock.patch.object(
            checker.subprocess,
            "run",
            return_value=CompletedProcessStub(stdout=stdout),
        ) as runner:
            info = checker.read_windows_file_version_info(binary, timeout=9)

        self.assertEqual(info, payload)
        args, kwargs = runner.call_args
        command = args[0]
        self.assertEqual(command[0], "pwsh")
        self.assertIn("-EncodedCommand", command)
        self.assertNotIn(str(binary), command)
        script = base64.b64decode(command[-1]).decode("utf-16le")
        self.assertIn("[System.Diagnostics.FileVersionInfo]::GetVersionInfo", script)
        self.assertIn("UTF8Encoding", script)
        self.assertNotIn(str(binary), script)
        self.assertEqual(kwargs["env"]["INKLING_VERSION_FILE"], str(binary))
        self.assertEqual(kwargs["timeout"], 9)
        self.assertIs(kwargs["stdout"], checker.subprocess.PIPE)
        self.assertIs(kwargs["stderr"], checker.subprocess.PIPE)

    def test_native_query_error_includes_stderr(self) -> None:
        with mock.patch.object(
            checker.subprocess,
            "run",
            return_value=CompletedProcessStub(
                returncode=1, stderr=b"GetVersionInfo failed"
            ),
        ):
            with self.assertRaisesRegex(checker.CheckError, "GetVersionInfo failed"):
                checker.read_windows_file_version_info(Path("Inkling.exe"), timeout=5)

    def test_native_query_timeout_is_reported(self) -> None:
        timeout = checker.subprocess.TimeoutExpired(["pwsh"], 3)
        with mock.patch.object(checker.subprocess, "run", side_effect=timeout):
            with self.assertRaisesRegex(checker.CheckError, "timed out"):
                checker.read_windows_file_version_info(Path("Inkling.exe"), timeout=3)

    def test_native_field_comparison_accepts_inkling_metadata(self) -> None:
        checker.check_windows_version_fields(self.version_info, self.prerelease)

    def test_native_field_comparison_fails_on_missing_field(self) -> None:
        for missing in self.version_info:
            with self.subTest(missing=missing):
                incomplete = {
                    key: value for key, value in self.version_info.items() if key != missing
                }
                with self.assertRaisesRegex(checker.CheckError, missing):
                    checker.check_windows_version_fields(incomplete, self.prerelease)

    def test_native_field_comparison_fails_on_wrong_value(self) -> None:
        wrong = {**self.version_info, "FileDescription": "Something else"}
        with self.assertRaisesRegex(checker.CheckError, "FileDescription"):
            checker.check_windows_version_fields(wrong, self.prerelease)

    def test_numeric_fields_cannot_substitute_for_the_full_prerelease(self) -> None:
        wrong = {**self.version_info, "ProductVersion": "2.3.4"}
        with self.assertRaisesRegex(checker.CheckError, "ProductVersion"):
            checker.check_windows_version_fields(wrong, self.prerelease)

    def test_windows_publisher_must_match_the_pinned_thumbprint(self) -> None:
        thumbprint = "1a" * 20
        info = {
            "SignatureStatus": "Valid",
            "SignatureType": "Authenticode",
            "Timestamped": True,
            "PublisherThumbprint": thumbprint,
        }
        self.assertEqual(checker.windows_publisher_identity(info, thumbprint.upper()), thumbprint.upper())
        with self.assertRaisesRegex(checker.CheckError, "pinned identity"):
            checker.windows_publisher_identity(info, "2B" * 20)
        with self.assertRaisesRegex(checker.CheckError, "timestamped"):
            checker.windows_publisher_identity({**info, "Timestamped": False}, thumbprint.upper())


class CompiledProfileTests(unittest.TestCase):
    @staticmethod
    def marker(profile: str = "release", opt_level: str = "3", debug: str = "false") -> bytes:
        return compiled_profile_marker(profile, opt_level, debug)

    def write_binary(self, root: Path, payload: bytes) -> Path:
        binary = root / "inkling"
        binary.write_bytes(b"\x7fELF-padding\0" + payload + b"\0trailing")
        return binary

    def test_accepts_and_reports_release_profile(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            binary = self.write_binary(Path(temporary), self.marker())
            detail = checker.verify_compiled_profile(binary)
        self.assertIn("release", detail)
        self.assertIn("opt_level=3", detail)
        self.assertIn("debug=false", detail)

    def test_finds_marker_split_across_read_chunks(self) -> None:
        marker = self.marker()
        with tempfile.TemporaryDirectory() as temporary:
            binary = Path(temporary) / "inkling"
            binary.write_bytes(b"x" * (1024 * 1024 - 10) + marker)
            self.assertEqual(checker.read_compiled_profiles(binary), {marker.decode("ascii")})
            self.assertIn("release", checker.verify_compiled_profile(binary))

    def test_rejects_debug_profile(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            binary = self.write_binary(
                Path(temporary), self.marker(profile="debug", opt_level="0")
            )
            with self.assertRaisesRegex(checker.CheckError, "'debug' profile"):
                checker.verify_compiled_profile(binary)

    def test_rejects_unstamped_binary(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            binary = self.write_binary(Path(temporary), b"ordinary Debug symbols")
            with self.assertRaisesRegex(checker.CheckError, "no compiled profile marker"):
                checker.verify_compiled_profile(binary)

    def test_rejects_conflicting_markers(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            binary = self.write_binary(
                Path(temporary),
                self.marker() + b"\0" + self.marker(profile="debug", opt_level="0"),
            )
            with self.assertRaisesRegex(checker.CheckError, "conflicting"):
                checker.verify_compiled_profile(binary)

    def test_rejects_unoptimized_release_label(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            binary = self.write_binary(Path(temporary), self.marker(opt_level="0"))
            with self.assertRaisesRegex(checker.CheckError, "not an optimized release artifact"):
                checker.verify_compiled_profile(binary)


class VerifyArchiveProfileGateTests(unittest.TestCase):
    def archive_fixture(self, root: Path, *, updates: bool = False) -> tuple[Path, checker.Layout]:
        layout = checker.expected_layout("windows", VERSION)
        archive = root / layout.archive_name
        archive.write_bytes(b"placeholder archive; extraction is patched")
        digest = hashlib.sha256(archive.read_bytes()).hexdigest()
        (root / (archive.name + ".sha256")).write_text(
            f"{digest}  {archive.name}\n", encoding="ascii"
        )

        def extract(_archive, destination, _layout):
            binary = destination / layout.root / layout.binary
            binary.parent.mkdir(parents=True)
            binary.write_bytes(
                b"MZ-release-placeholder"
                + f"INKLING_COMPILED_VERSION_V1;version={VERSION};end".encode("ascii")
                + (b"INKLING_COMPILED_UPDATES_V1;enabled=yes;end" if updates else b"")
            )

        return archive, layout, extract

    def test_public_release_requires_updates_embedded_in_the_verified_binary(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            archive, layout, extract = self.archive_fixture(Path(temporary))
            with (
                mock.patch.object(checker, "extract_archive", side_effect=extract),
                mock.patch.object(checker, "verify_compiled_profile", return_value="release profile"),
                mock.patch.object(checker, "verify_release_metadata") as metadata,
                self.assertRaisesRegex(checker.CheckError, "INKLING_RELEASE_UPDATES=1"),
            ):
                checker.verify_archive(
                    archive, layout, VERSION, "local.inkling.app",
                    command_timeout=5, export_timeout=5, smoke_timeout=None, run_exports=False,
                    public_release=True, expected_windows_thumbprint="1a" * 20,
                )
            metadata.assert_not_called()

    def test_signed_public_release_requires_an_explicit_platform_pin(self) -> None:
        layout = checker.expected_layout("macos", VERSION, notarized=True)
        with self.assertRaisesRegex(checker.CheckError, "expected-macos-team-id"):
            checker.verify_archive(
                Path(layout.archive_name), layout, VERSION, "local.inkling.app",
                command_timeout=5, export_timeout=5, smoke_timeout=None, run_exports=False,
                public_release=True,
                require_macos_notarization=True,
            )

    def test_unsigned_public_release_records_unsigned_archive_and_no_publisher(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            archive, layout, extract = self.archive_fixture(Path(temporary), updates=True)
            metadata = self.release_metadata(layout)
            with (
                mock.patch.object(checker, "extract_archive", side_effect=extract),
                mock.patch.object(checker, "read_compiled_profiles", return_value={"marker"}),
                mock.patch.object(checker, "verify_compiled_profile", return_value="release profile"),
                mock.patch.object(checker, "verify_release_metadata", return_value=metadata) as verify_metadata,
                mock.patch.object(checker, "verify_package_disclosures"),
                mock.patch.object(checker, "verify_windows", return_value=("native x64, unsigned", None)) as verify_native,
            ):
                evidence = checker.verify_archive(
                    archive, layout, VERSION, "local.inkling.app",
                    command_timeout=5, export_timeout=5, smoke_timeout=None, run_exports=False,
                    public_release=True,
                )
            self.assertTrue(evidence["checks"]["updates_enabled"])
            self.assertEqual(evidence["package_mode"], "public-release")
            self.assertEqual(evidence["licenses"]["project_license"], "Apache-2.0")
            self.assertEqual(evidence["signing"]["code_signing"], "none")
            self.assertIsNone(evidence["signing"]["publisher_identity"])
            self.assertIsNone(evidence["signing"]["expected_publisher_identity"])
            self.assertFalse(verify_native.call_args.kwargs["require_signature"])
            self.assertEqual(verify_metadata.call_args.kwargs["package_mode"], "public-release")

    def test_public_release_evidence_records_measured_and_expected_signers(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            archive, layout, extract = self.archive_fixture(Path(temporary), updates=True)
            publisher = "1A" * 20
            metadata = self.release_metadata(layout)
            metadata[0]["code_signing"] = "authenticode"
            with (
                mock.patch.object(checker, "extract_archive", side_effect=extract),
                mock.patch.object(checker, "read_compiled_profiles", return_value={"marker"}),
                mock.patch.object(checker, "verify_compiled_profile", return_value="release profile"),
                mock.patch.object(checker, "verify_release_metadata", return_value=metadata) as verify_metadata,
                mock.patch.object(checker, "verify_package_disclosures"),
                mock.patch.object(checker, "verify_windows", return_value=("native x64", publisher)) as verify_native,
            ):
                evidence = checker.verify_archive(
                    archive, layout, VERSION, "local.inkling.app",
                    command_timeout=5, export_timeout=5, smoke_timeout=None, run_exports=False,
                    public_release=True, expected_windows_thumbprint=publisher.lower(),
                )
            self.assertTrue(evidence["checks"]["updates_enabled"])
            self.assertEqual(evidence["package_mode"], "public-release")
            self.assertEqual(evidence["signing"]["publisher_identity"], publisher)
            self.assertEqual(evidence["signing"]["expected_publisher_identity"], publisher)
            self.assertEqual(verify_native.call_args.kwargs["expected_thumbprint"], publisher)
            self.assertTrue(verify_native.call_args.kwargs["require_signature"])
            self.assertEqual(verify_metadata.call_args.kwargs["package_mode"], "public-release")

    @staticmethod
    def release_metadata(layout: checker.Layout):
        info = {
            "source_revision": "1" * 40,
            "source_state": "exact",
            "source_verifiable": "yes",
            "source_tree_sha256": "2" * 64,
            "source_set": "git-tracked",
            "source_excludes": "[]",
            "build_id": "123-1",
            "build_host": "windows-amd64",
            "rustc": "rustc 1.100.0",
            "python": "3.12.0",
            "evidence_scope": "ci",
            "acceptance_eligible": "yes",
            "sbom_sha256": "c" * 64,
            "sbom_package_count": "1",
            "code_signing": "none",
            "notarized": "not-applicable",
        }
        current = {
            "source_set": "git-tracked",
            "source_excludes": [],
            "source_tree_sha256": "2" * 64,
            "revision": "1" * 40,
            "revision_verifiable": True,
            "dirty_tracked_files": False,
        }
        notice = {
            "project_license": "Apache-2.0",
            "license_text_package_count": "4",
            "license_text_present_package_count": "3",
            "license_text_missing_count": "1",
            "asset_count": "1",
            "asset_license_not_declared_count": "1",
        }
        spdx = {
            "spdxVersion": "SPDX-2.3",
            "packages": [{"SPDXID": "SPDXRef-Package-inkling-0.1.0"}],
            "relationships": [],
        }
        return info, current, notice, spdx

    def test_profile_gate_runs_with_exports_and_smoke_disabled(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            archive, layout, extract = self.archive_fixture(root)
            marker = "INKLING_COMPILED_PROFILE_V1;profile=release;opt_level=3;debug=false"
            with (
                mock.patch.dict(checker.os.environ, {"GITHUB_ACTIONS": "false"}),
                mock.patch.object(checker, "extract_archive", side_effect=extract),
                mock.patch.object(checker, "read_compiled_profiles", return_value={marker}),
                mock.patch.object(checker, "verify_compiled_profile", return_value="release profile") as profile,
                mock.patch.object(
                    checker,
                    "verify_release_metadata",
                    side_effect=lambda _root, layout, _version, _bundle, **_kwargs: self.release_metadata(layout),
                ),
                mock.patch.object(
                    checker,
                    "verify_package_disclosures",
                    return_value={"component_count": 4},
                ) as disclosures,
                mock.patch.object(checker, "verify_windows", return_value=("x64", None)) as windows,
            ):
                evidence = checker.verify_archive(
                    archive,
                    layout,
                    VERSION,
                    "local.inkling.app",
                    command_timeout=5,
                    export_timeout=5,
                    smoke_timeout=None,
                    run_exports=False,
                )
            profile.assert_called_once()
            disclosures.assert_called_once()
            windows.assert_called_once()
            self.assertEqual(evidence["evidence_scope"], "local")
            self.assertIs(evidence["acceptance"], False)

    def test_ci_scope_acceptance_requires_expected_revision(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            archive, layout, extract = self.archive_fixture(root)
            revision = "1" * 40
            with (
                mock.patch.dict(checker.os.environ, {"GITHUB_ACTIONS": "true"}),
                mock.patch.object(checker, "extract_archive", side_effect=extract),
                mock.patch.object(
                    checker,
                    "read_compiled_profiles",
                    return_value={
                        "INKLING_COMPILED_PROFILE_V1;profile=release;opt_level=3;debug=false"
                    },
                ),
                mock.patch.object(checker, "verify_compiled_profile", return_value="release profile"),
                mock.patch.object(
                    checker,
                    "verify_release_metadata",
                    side_effect=lambda _root, layout, _version, _bundle, **_kwargs: self.release_metadata(layout),
                ),
                mock.patch.object(
                    checker,
                    "verify_package_disclosures",
                    return_value={"component_count": 4},
                ),
                mock.patch.object(checker, "verify_windows", return_value=("x64", None)),
            ):
                evidence = checker.verify_archive(
                    archive,
                    layout,
                    VERSION,
                    "local.inkling.app",
                    command_timeout=5,
                    export_timeout=5,
                    smoke_timeout=None,
                    run_exports=False,
                    expected_source_revision=revision,
                )
        self.assertEqual(evidence["evidence_scope"], "ci")
        self.assertIs(evidence["acceptance"], True)

    def test_profile_failure_stops_before_architecture_checks(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            archive, layout, extract = self.archive_fixture(root)
            with (
                mock.patch.object(checker, "extract_archive", side_effect=extract),
                mock.patch.object(
                    checker,
                    "read_compiled_profiles",
                    return_value={
                        "INKLING_COMPILED_PROFILE_V1;profile=debug;opt_level=0;debug=true"
                    },
                ),
                mock.patch.object(
                    checker,
                    "verify_compiled_profile",
                    side_effect=checker.CheckError("compiled profile is debug"),
                ),
                mock.patch.object(checker, "verify_package_disclosures") as disclosures,
                mock.patch.object(checker, "verify_windows") as windows,
            ):
                with self.assertRaisesRegex(checker.CheckError, "compiled profile is debug"):
                    checker.verify_archive(
                        archive,
                        layout,
                        VERSION,
                        "local.inkling.app",
                        command_timeout=5,
                        export_timeout=5,
                        smoke_timeout=None,
                        run_exports=False,
                    )
            windows.assert_not_called()
            disclosures.assert_not_called()


class ReleaseEvidenceNegativeTests(unittest.TestCase):
    def package_fixture(self, base: Path):
        layout = checker.expected_layout("windows", VERSION)
        root = base / "package"
        binary = root / layout.binary
        binary.parent.mkdir(parents=True)
        binary.write_bytes(b"MZ-release-placeholder")
        return layout, root, binary

    def write_build_info(self, root: Path, binary: Path, layout: checker.Layout) -> dict[str, str]:
        info = {
            "schema": "1",
            "product": "Inkling",
            "version": VERSION,
            "platform": layout.platform,
            "architecture": "x64",
            "artifact": layout.archive_name,
            "artifact_kind": "archive",
            "package_mode": "trial",
            "binary_relative": layout.binary,
            "source_tree_sha256": "a" * 64,
            "source_set": "git-tracked",
            "source_excludes": "[]",
            "source_revision": "1" * 40,
            "source_state": "exact",
            "source_verifiable": "yes",
            "build_id": "100-1",
            "build_host": "windows-amd64",
            "rustc": "rustc 1.100.0",
            "python": "3.12.0",
            "evidence_scope": "ci",
            "acceptance_eligible": "yes",
            "bundle_id": "not-applicable",
            "sbom_sha256": "c" * 64,
            "sbom_package_count": "1",
            "code_signing": "none",
            "notarized": "not-applicable",
        }
        (root / checker.BUILD_INFO_NAME).write_text(
            "".join(f"{key}={value}\n" for key, value in info.items()),
            encoding="utf-8",
        )
        return info

    @staticmethod
    def source_state(**overrides):
        value = {
            "source_set": "git-tracked",
            "source_excludes": [],
            "source_tree_sha256": "a" * 64,
            "revision": "1" * 40,
            "revision_verifiable": True,
            "dirty_tracked_files": False,
        }
        value.update(overrides)
        return value

    def verify(self, root: Path, layout: checker.Layout, base: Path, expected=None):
        return checker.verify_release_metadata(
            root,
            layout,
            VERSION,
            "local.inkling.app",
            work=base,
            expected_source_revision=expected,
            timeout=5,
        )

    def test_wrong_source_tree_hash_fails(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            base = Path(temporary)
            layout, root, binary = self.package_fixture(base)
            self.write_build_info(root, binary, layout)
            with mock.patch.object(
                checker,
                "current_source_state",
                return_value=self.source_state(source_tree_sha256="b" * 64),
            ):
                with self.assertRaisesRegex(checker.CheckError, "source tree SHA-256"):
                    self.verify(root, layout, base)

    def test_wrong_required_source_revision_fails(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            base = Path(temporary)
            layout, root, binary = self.package_fixture(base)
            self.write_build_info(root, binary, layout)
            with mock.patch.object(checker, "current_source_state", return_value=self.source_state()):
                with self.assertRaisesRegex(checker.CheckError, "source revision"):
                    self.verify(root, layout, base, expected="3" * 40)

    def test_custom_layout_must_match_build_info_names(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            base = Path(temporary)
            _, root, binary = self.package_fixture(base)
            default_layout = checker.expected_layout("windows", VERSION)
            self.write_build_info(root, binary, default_layout)
            custom_layout = checker.expected_layout("windows", VERSION, "Acme.zip")
            with mock.patch.object(checker, "current_source_state", return_value=self.source_state()):
                with self.assertRaisesRegex(checker.CheckError, "artifact=.*expected"):
                    self.verify(root, custom_layout, base)

    def test_tampered_notice_fails(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            base = Path(temporary)
            layout, root, binary = self.package_fixture(base)
            self.write_build_info(root, binary, layout)
            (root / checker.DISTRIBUTION_NAME).write_text(
                "platform=windows\nproject_license=Apache-2.0\n"
                "public_distribution_claim=no\ncode_signing=none\n",
                encoding="utf-8",
            )
            (root / checker.THIRD_PARTY_NOTICES_NAME).write_text(
                "tampered notice without the committed disclosure facts\n",
                encoding="utf-8",
            )
            with mock.patch.object(
                checker, "current_source_state", return_value=self.source_state()
            ):
                with self.assertRaisesRegex(checker.CheckError, "omits required fact"):
                    self.verify(root, layout, base)

    def test_tampered_spdx_sbom_fails(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            base = Path(temporary)
            layout, root, binary = self.package_fixture(base)
            self.write_build_info(root, binary, layout)
            notice = (
                "INKLING THIRD-PARTY NOTICES\n"
                "ROOT PROJECT LICENSE: Apache-2.0\n"
                "KaTeX fonts\nMermaid\nzorite-editor (derived portions)\n"
            )
            (root / checker.THIRD_PARTY_NOTICES_NAME).write_text(notice, encoding="utf-8")
            (root / checker.SPDX_SBOM_NAME).write_text('{"tampered":true}\n', encoding="utf-8")
            with mock.patch.object(
                checker, "current_source_state", return_value=self.source_state()
            ):
                with self.assertRaisesRegex(checker.CheckError, "SPDX SBOM is missing"):
                    self.verify(root, layout, base)

    def test_spdx_relationship_ids_are_validated(self) -> None:
        document = {
            "SPDXID": "SPDXRef-DOCUMENT",
            "spdxVersion": "SPDX-2.3",
            "dataLicense": "CC0-1.0",
            "name": "Inkling-0.1.0",
            "documentNamespace": "https://spdx.org/spdxdocs/test",
            "creationInfo": {"created": "1980-01-01T00:00:00Z", "creators": ["Tool: test"]},
            "documentDescribes": ["SPDXRef-Package-inkling-0.1.0"],
            "packages": [
                {
                    "SPDXID": "SPDXRef-Package-inkling-0.1.0",
                    "name": "inkling",
                    "licenseConcluded": "NOASSERTION",
                    "licenseDeclared": "NOASSERTION",
                    "copyrightText": "NOASSERTION",
                }
            ],
            "relationships": [
                {
                    "spdxElementId": "SPDXRef-Package-inkling-0.1.0",
                    "relationshipType": "DEPENDS_ON",
                    "relatedSpdxElement": "SPDXRef-Package-missing",
                }
            ],
        }
        with self.assertRaisesRegex(checker.CheckError, "unknown identifier"):
            checker.validate_spdx_document(document)

    def test_empty_build_field_fails(self) -> None:
        for field in ("build_id", "build_host", "rustc", "python"):
            with self.subTest(field=field), tempfile.TemporaryDirectory() as temporary:
                base = Path(temporary)
                layout, root, binary = self.package_fixture(base)
                info = self.write_build_info(root, binary, layout)
                info[field] = ""
                (root / checker.BUILD_INFO_NAME).write_text(
                    "".join(f"{key}={value}\n" for key, value in info.items()),
                    encoding="utf-8",
                )
                with self.assertRaisesRegex(checker.CheckError, f"empty value for {field}"):
                    checker.read_key_values(root / checker.BUILD_INFO_NAME)

    def test_archive_digest_tamper_fails(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            archive = Path(temporary) / checker.expected_layout("windows", VERSION).archive_name
            archive.write_bytes(b"tampered archive")
            with self.assertRaisesRegex(checker.CheckError, "does not match the recorded digest"):
                checker.verify_archive_digest(archive, "0" * 64)


class OutputTests(unittest.TestCase):
    def test_smoke_success_marker_requires_every_capability(self) -> None:
        line = (
            "Inkling: tri-view source-line continuity, real Reader layout, undo, "
            "recovery state, atomic save, workspace scan/search passed; "
            "no global recovery writes"
        )
        self.assertEqual(checker.smoke_success_marker(line), line)
        self.assertIsNone(checker.smoke_success_marker(line.replace("scan/search", "search")))

    def test_linux_desktop_probe_detects_a_launcher_rewrite(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            work = Path(temporary)
            env, snapshot = checker.prepare_desktop_probe(work, "linux", timeout=5)
            self.assertIn("XDG_DATA_HOME", env)
            self.assertIsNone(checker.desktop_probe_problem(snapshot))
            self.assertIsInstance(snapshot, Path)
            snapshot.write_text("[Desktop Entry]\nName=轻墨\n", encoding="utf-8")
            self.assertRegex(
                checker.desktop_probe_problem(snapshot) or "",
                "rewrote",
            )

    def test_html_and_pdf_validators_accept_expected_output(self) -> None:
        html = (
            "<!doctype html><html><head>"
            f"<title>{checker.TITLE}</title></head><body><h1>{checker.TITLE}</h1>"
            f"<p><strong>{checker.MARKER}</strong></p></body></html>"
        )
        pdf = (
            b"%PDF-1.7\n1 0 obj << /Type /Page /Resources << "
            b"/Font << /F1 2 0 R >> >> /Contents 3 0 R >> endobj\n"
            b"/FontFile2 4 0 R /ToUnicode 5 0 R\n"
            + b"x" * 1100
            + b"\n%%EOF\n"
        )
        with tempfile.TemporaryDirectory() as temporary:
            base = Path(temporary)
            html_path = base / "note.html"
            pdf_path = base / "note.pdf"
            html_path.write_text(html, encoding="utf-8")
            pdf_path.write_bytes(pdf)
            self.assertIsNone(checker.html_problem(html_path))
            self.assertIsNone(checker.pdf_problem(pdf_path))

            html_path.write_text(html + "<script>alert(1)</script>", encoding="utf-8")
            self.assertRegex(checker.html_problem(html_path) or "", "unsafe")
            pdf_path.write_bytes(b"not a pdf")
            self.assertRegex(checker.pdf_problem(pdf_path) or "", "header")


class DisclosureGateTests(unittest.TestCase):
    def test_evidence_counts_components_sharing_one_license_text(self) -> None:
        entries = [b"COMPONENT INVENTORY"]
        for number, (kind, license_value, text) in enumerate(
            (
                ("cargo", "MIT", "LT-shared"),
                ("cargo", "MIT", "LT-shared"),
                ("cargo", "MIT", "none attached (see component note)"),
                ("logical", "OFL-1.1", "LT-font"),
                ("project-asset", "NOASSERTION", "none attached (see component note)"),
            ),
            1,
        ):
            entries.append(
                f"[{number}] example\n    Kind: {kind}\n"
                f"    Normalized SPDX: {license_value}\n    License texts: {text}\n".encode("ascii")
            )
        notices = b"\n" + b"\n".join([*entries, b"LICENSE TEXTS", b""])
        self.assertEqual(
            checker.disclosure_inventory_counts(notices, 5),
            {
                "license_text_package_count": "3",
                "license_text_present_package_count": "2",
                "license_text_missing_count": "1",
                "asset_count": "2",
                "asset_license_not_declared_count": "1",
            },
        )

    marker = "INKLING_COMPILED_PROFILE_V1;profile=release;opt_level=3;debug=false"

    @staticmethod
    def anchor_for(root: Path) -> Path:
        """Synthetic repository anchor shaped like ROOT/third_party/.

        It lives under the test's temporary directory so TemporaryDirectory
        removes it; verify_package_disclosures only reads the anchor path.
        """
        return root / ".repository-anchor"

    def write_fixture(
        self,
        root: Path,
        *,
        source_digest: str | None = None,
        reverse_packages: bool = False,
    ) -> tuple[checker.Layout, Path]:
        layout = checker.expected_layout("windows", VERSION)
        notices = (
            "INKLING THIRD-PARTY NOTICES\n"
            "ROOT PROJECT LICENSE: Apache-2.0\n"
            f"Candidate source manifest SHA-256: {checker.source_manifest_sha256(ROOT)}\n"
            "KaTeX fonts\nMermaid\nzorite-editor (derived portions)\n"
        )
        packages = [
            {
                "SPDXID": "SPDXRef-Package-inkling-0.1.0",
                "name": "inkling",
                "versionInfo": VERSION,
                "licenseDeclared": "Apache-2.0",
                "licenseConcluded": "Apache-2.0",
                "copyrightText": checker.declared_project_copyright(ROOT),
                "downloadLocation": "NOASSERTION",
                "filesAnalyzed": False,
            },
            {
                "SPDXID": "SPDXRef-Package-alpha-1.0.0",
                "name": "alpha",
                "versionInfo": "1.0.0",
                "licenseDeclared": "MIT",
                "downloadLocation": "https://crates.io/crates/alpha/1.0.0",
                "filesAnalyzed": False,
            },
            {
                "SPDXID": "SPDXRef-Package-KaTeX-fonts",
                "name": "KaTeX fonts",
                "versionInfo": "NOASSERTION",
                "licenseDeclared": "OFL-1.1",
                "downloadLocation": "https://github.com/KaTeX/KaTeX",
                "filesAnalyzed": False,
            },
            {
                "SPDXID": "SPDXRef-Package-Mermaid",
                "name": "Mermaid",
                "versionInfo": "12.3.0",
                "licenseDeclared": "MIT",
                "downloadLocation": "https://github.com/mermaid-js/mermaid",
                "filesAnalyzed": False,
            },
            {
                "SPDXID": "SPDXRef-Package-zorite-editor-derived-portions-0.11.7",
                "name": "zorite-editor (derived portions)",
                "versionInfo": "0.11.7",
                "licenseDeclared": "MIT",
                "downloadLocation": "https://crates.io/crates/zorite-editor/0.11.7",
                "filesAnalyzed": False,
            },
        ]
        packages.sort(key=lambda item: item["SPDXID"], reverse=reverse_packages)
        sbom = {
            "spdxVersion": "SPDX-2.3",
            "dataLicense": "CC0-1.0",
            "SPDXID": "SPDXRef-DOCUMENT",
            "name": f"Inkling-{VERSION}",
            "documentNamespace": (
                "https://inkling.invalid/spdx/"
                + checker.source_manifest_sha256(ROOT)
            ),
            "creationInfo": {
                "created": "1980-01-01T00:00:00Z",
                "creators": ["Tool: fixture"],
            },
            "packages": packages,
            "relationships": [
                {
                    "spdxElementId": "SPDXRef-DOCUMENT",
                    "relationshipType": "DESCRIBES",
                    "relatedSpdxElement": "SPDXRef-Package-inkling-0.1.0",
                }
            ],
        }
        (root / "THIRD_PARTY_NOTICES.txt").write_text(notices, encoding="utf-8")
        (root / "sbom.spdx.json").write_text(json.dumps(sbom), encoding="utf-8")
        (root / "LICENSE").write_bytes((ROOT / "LICENSE").read_bytes())
        (root / "NOTICE").write_bytes((ROOT / "NOTICE").read_bytes())
        anchor = self.anchor_for(root)
        anchor_third_party = anchor / "third_party"
        anchor_third_party.mkdir(parents=True, exist_ok=True)
        (anchor_third_party / "THIRD_PARTY_NOTICES.txt").write_bytes(
            (root / "THIRD_PARTY_NOTICES.txt").read_bytes()
        )
        (anchor_third_party / "sbom.spdx.json").write_bytes(
            (root / "sbom.spdx.json").read_bytes()
        )
        (anchor_third_party / "DISCLOSURE_MANIFEST.json").write_bytes(
            b'{"component_count": 4, "license_text_count": 2, '
            b'"source_date_epoch": 315532800}\n'
        )
        metadata = {
            "schema": "inkling-package-metadata/v1",
            "platform": "windows",
            "version": VERSION,
            "generated_at": "1980-01-01T00:00:00Z",
            "source_date_epoch": 315_532_800,
            "source_manifest_sha256": source_digest or checker.source_manifest_sha256(ROOT),
            "profile_marker": self.marker,
            "component_count": 4,
            "license_text_count": 2,
            "disclosure_manifest_sha256": hashlib.sha256(
                (anchor_third_party / "DISCLOSURE_MANIFEST.json").read_bytes()
            ).hexdigest(),
            "disclosure_directory": ".",
            "disclosure_files": {
                "THIRD_PARTY_NOTICES.txt": hashlib.sha256(
                    (root / "THIRD_PARTY_NOTICES.txt").read_bytes()
                ).hexdigest(),
                "sbom.spdx.json": hashlib.sha256(
                    (root / "sbom.spdx.json").read_bytes()
                ).hexdigest(),
            },
            "archive": {
                "name": layout.archive_name,
                "sha256_sidecar": layout.archive_name + ".sha256",
            },
        }
        (root / "PACKAGE_METADATA.json").write_text(json.dumps(metadata), encoding="utf-8")
        return layout, root

    def test_accepts_bound_disclosures(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            layout, root = self.write_fixture(Path(temporary))
            metadata = checker.verify_package_disclosures(
                root,
                layout,
                VERSION,
                self.marker,
                layout.archive_name,
                anchor_root=self.anchor_for(root),
            )
            self.assertEqual(metadata["component_count"], 4)

    def test_tampered_notices_fail(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            layout, root = self.write_fixture(Path(temporary))
            (root / "THIRD_PARTY_NOTICES.txt").write_text("tampered\n", encoding="utf-8")
            with self.assertRaisesRegex(checker.CheckError, "modified after package metadata"):
                checker.verify_package_disclosures(
                    root,
                    layout,
                    VERSION,
                    self.marker,
                    layout.archive_name,
                    anchor_root=self.anchor_for(root),
                )

    def test_wrong_source_manifest_digest_fails(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            layout, root = self.write_fixture(
                Path(temporary), source_digest="0" * 64
            )
            with self.assertRaisesRegex(checker.CheckError, "source manifest digest"):
                checker.verify_package_disclosures(
                    root,
                    layout,
                    VERSION,
                    self.marker,
                    layout.archive_name,
                    anchor_root=self.anchor_for(root),
                )

    def test_missing_notices_fails(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            layout, root = self.write_fixture(Path(temporary))
            (root / "THIRD_PARTY_NOTICES.txt").unlink()
            with self.assertRaisesRegex(checker.CheckError, "missing disclosure file"):
                checker.verify_package_disclosures(
                    root,
                    layout,
                    VERSION,
                    self.marker,
                    layout.archive_name,
                    anchor_root=self.anchor_for(root),
                )

    def test_missing_sbom_fails(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            layout, root = self.write_fixture(Path(temporary))
            (root / "sbom.spdx.json").unlink()
            with self.assertRaisesRegex(checker.CheckError, "missing disclosure file"):
                checker.verify_package_disclosures(
                    root,
                    layout,
                    VERSION,
                    self.marker,
                    layout.archive_name,
                    anchor_root=self.anchor_for(root),
                )

    def test_missing_license_fails(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            layout, root = self.write_fixture(Path(temporary))
            (root / "LICENSE").unlink()
            with self.assertRaisesRegex(checker.CheckError, "archive is missing LICENSE"):
                checker.verify_package_disclosures(
                    root,
                    layout,
                    VERSION,
                    self.marker,
                    layout.archive_name,
                    anchor_root=self.anchor_for(root),
                )

    def test_license_must_match_the_repository(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            layout, root = self.write_fixture(Path(temporary))
            (root / "LICENSE").write_bytes(b"tampered license\n")
            with self.assertRaisesRegex(
                checker.CheckError, "packaged LICENSE differs from the repository"
            ):
                checker.verify_package_disclosures(
                    root,
                    layout,
                    VERSION,
                    self.marker,
                    layout.archive_name,
                    anchor_root=self.anchor_for(root),
                )

    def test_wrong_archive_name_fails(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            layout, root = self.write_fixture(Path(temporary))
            with self.assertRaisesRegex(checker.CheckError, "archive name"):
                checker.verify_package_disclosures(
                    root,
                    layout,
                    VERSION,
                    self.marker,
                    "Inkling-0.1.0-windows-arm64.zip",
                    anchor_root=self.anchor_for(root),
                )

    def test_root_license_must_match_cargo_toml(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            layout, root = self.write_fixture(Path(temporary))
            sbom = json.loads((root / "sbom.spdx.json").read_text(encoding="utf-8"))
            root_package = next(
                package for package in sbom["packages"] if package["name"] == "inkling"
            )
            root_package["licenseDeclared"] = "MIT"
            (root / "sbom.spdx.json").write_text(json.dumps(sbom), encoding="utf-8")
            metadata = json.loads((root / "PACKAGE_METADATA.json").read_text(encoding="utf-8"))
            metadata["disclosure_files"]["sbom.spdx.json"] = hashlib.sha256(
                (root / "sbom.spdx.json").read_bytes()
            ).hexdigest()
            (root / "PACKAGE_METADATA.json").write_text(json.dumps(metadata), encoding="utf-8")
            with self.assertRaisesRegex(checker.CheckError, "expected 'Apache-2.0'"):
                checker.verify_package_disclosures(
                    root,
                    layout,
                    VERSION,
                    self.marker,
                    layout.archive_name,
                    anchor_root=self.anchor_for(root),
                )

    def test_notices_must_match_declared_root_license(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            layout, root = self.write_fixture(Path(temporary))
            notices = (root / "THIRD_PARTY_NOTICES.txt").read_text(encoding="utf-8")
            (root / "THIRD_PARTY_NOTICES.txt").write_text(
                notices.replace(
                    "ROOT PROJECT LICENSE: Apache-2.0",
                    "ROOT PROJECT LICENSE: MIT",
                ),
                encoding="utf-8",
            )
            metadata = json.loads((root / "PACKAGE_METADATA.json").read_text(encoding="utf-8"))
            metadata["disclosure_files"]["THIRD_PARTY_NOTICES.txt"] = hashlib.sha256(
                (root / "THIRD_PARTY_NOTICES.txt").read_bytes()
            ).hexdigest()
            (root / "PACKAGE_METADATA.json").write_text(json.dumps(metadata), encoding="utf-8")
            with self.assertRaisesRegex(checker.CheckError, "missing required facts"):
                checker.verify_package_disclosures(
                    root,
                    layout,
                    VERSION,
                    self.marker,
                    layout.archive_name,
                    anchor_root=self.anchor_for(root),
                )

    def test_regenerated_disclosures_must_match_the_archive(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            layout, root = self.write_fixture(Path(temporary))

            def regenerate(_epoch: int, _output_dir: Path) -> dict[str, bytes]:
                return {
                    "THIRD_PARTY_NOTICES.txt": b"regenerated notices\n",
                    "sbom.spdx.json": b"{}\n",
                }

            with self.assertRaisesRegex(
                checker.CheckError, "does not match deterministic regeneration"
            ):
                checker.verify_package_disclosures(
                    root,
                    layout,
                    VERSION,
                    self.marker,
                    layout.archive_name,
                    anchor_root=self.anchor_for(root),
                    regenerate=regenerate,
                )

    def test_package_epoch_must_match_the_committed_disclosure_manifest(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            layout, root = self.write_fixture(Path(temporary))
            metadata_path = root / "PACKAGE_METADATA.json"
            metadata = json.loads(metadata_path.read_text(encoding="utf-8"))
            metadata["source_date_epoch"] = 1_234_567_890
            metadata_path.write_text(json.dumps(metadata), encoding="utf-8")
            with self.assertRaisesRegex(
                checker.CheckError,
                "source_date_epoch does not match the committed .*DISCLOSURE_MANIFEST",
            ):
                checker.verify_package_disclosures(
                    root,
                    layout,
                    VERSION,
                    self.marker,
                    layout.archive_name,
                    anchor_root=self.anchor_for(root),
                )

    def test_unsorted_sbom_fails(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            layout, root = self.write_fixture(Path(temporary), reverse_packages=True)
            # Refresh the metadata digest so the sort order is the only defect.
            metadata = json.loads((root / "PACKAGE_METADATA.json").read_text(encoding="utf-8"))
            metadata["disclosure_files"]["sbom.spdx.json"] = hashlib.sha256(
                (root / "sbom.spdx.json").read_bytes()
            ).hexdigest()
            (root / "PACKAGE_METADATA.json").write_text(json.dumps(metadata), encoding="utf-8")
            with self.assertRaisesRegex(checker.CheckError, "not sorted"):
                checker.verify_package_disclosures(
                    root,
                    layout,
                    VERSION,
                    self.marker,
                    layout.archive_name,
                    anchor_root=self.anchor_for(root),
                )

    def test_archive_notices_must_match_repository_third_party(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            layout, root = self.write_fixture(Path(temporary))
            anchor = self.anchor_for(root)
            notices = anchor / "third_party" / "THIRD_PARTY_NOTICES.txt"
            notices.write_bytes(notices.read_bytes() + b"repository-only edit\n")
            with self.assertRaisesRegex(
                checker.CheckError,
                "archive THIRD_PARTY_NOTICES.txt is not byte-identical to the "
                "committed repository third_party/THIRD_PARTY_NOTICES.txt",
            ):
                checker.verify_package_disclosures(
                    root,
                    layout,
                    VERSION,
                    self.marker,
                    layout.archive_name,
                    anchor_root=anchor,
                )

    def test_archive_sbom_must_match_repository_third_party(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            layout, root = self.write_fixture(Path(temporary))
            anchor = self.anchor_for(root)
            sbom = anchor / "third_party" / "sbom.spdx.json"
            sbom.write_bytes(sbom.read_bytes() + b"\n")
            with self.assertRaisesRegex(
                checker.CheckError,
                "archive sbom.spdx.json is not byte-identical to the committed "
                "repository third_party/sbom.spdx.json",
            ):
                checker.verify_package_disclosures(
                    root,
                    layout,
                    VERSION,
                    self.marker,
                    layout.archive_name,
                    anchor_root=anchor,
                )

    def test_disclosure_manifest_digest_must_match_repository(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            layout, root = self.write_fixture(Path(temporary))
            metadata_path = root / "PACKAGE_METADATA.json"
            metadata = json.loads(metadata_path.read_text(encoding="utf-8"))
            metadata["disclosure_manifest_sha256"] = "0" * 64
            metadata_path.write_text(json.dumps(metadata), encoding="utf-8")
            with self.assertRaisesRegex(
                checker.CheckError, "disclosure_manifest_sha256 does not match"
            ):
                checker.verify_package_disclosures(
                    root,
                    layout,
                    VERSION,
                    self.marker,
                    layout.archive_name,
                    anchor_root=self.anchor_for(root),
                )

    def test_missing_disclosure_manifest_digest_fails(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            layout, root = self.write_fixture(Path(temporary))
            metadata_path = root / "PACKAGE_METADATA.json"
            metadata = json.loads(metadata_path.read_text(encoding="utf-8"))
            metadata.pop("disclosure_manifest_sha256")
            metadata_path.write_text(json.dumps(metadata), encoding="utf-8")
            with self.assertRaisesRegex(
                checker.CheckError, "missing disclosure_manifest_sha256"
            ):
                checker.verify_package_disclosures(
                    root,
                    layout,
                    VERSION,
                    self.marker,
                    layout.archive_name,
                    anchor_root=self.anchor_for(root),
                )

    def test_repository_license_must_be_official_apache_text(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            layout, root = self.write_fixture(Path(temporary))
            license_root = Path(temporary) / "edited-license"
            license_root.mkdir()
            (license_root / "LICENSE").write_bytes(
                b"Copyright 2026 jacksonary\n\nA modified Apache-2.0 text.\n"
            )
            with self.assertRaisesRegex(
                checker.CheckError, "accepted official Apache"
            ):
                checker.verify_package_disclosures(
                    root,
                    layout,
                    VERSION,
                    self.marker,
                    layout.archive_name,
                    anchor_root=self.anchor_for(root),
                    license_root=license_root,
                )

    def test_root_license_concluded_must_match_declared_license(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            layout, root = self.write_fixture(Path(temporary))
            sbom_path = root / "sbom.spdx.json"
            sbom = json.loads(sbom_path.read_text(encoding="utf-8"))
            root_package = next(
                package for package in sbom["packages"] if package["name"] == "inkling"
            )
            root_package["licenseConcluded"] = "MIT"
            sbom_path.write_text(json.dumps(sbom), encoding="utf-8")
            metadata_path = root / "PACKAGE_METADATA.json"
            metadata = json.loads(metadata_path.read_text(encoding="utf-8"))
            metadata["disclosure_files"]["sbom.spdx.json"] = hashlib.sha256(
                sbom_path.read_bytes()
            ).hexdigest()
            metadata_path.write_text(json.dumps(metadata), encoding="utf-8")
            with self.assertRaisesRegex(checker.CheckError, "licenseConcluded"):
                checker.verify_package_disclosures(
                    root,
                    layout,
                    VERSION,
                    self.marker,
                    layout.archive_name,
                    anchor_root=self.anchor_for(root),
                )

    def test_root_copyright_text_must_match_notice(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            layout, root = self.write_fixture(Path(temporary))
            sbom_path = root / "sbom.spdx.json"
            sbom = json.loads(sbom_path.read_text(encoding="utf-8"))
            root_package = next(
                package for package in sbom["packages"] if package["name"] == "inkling"
            )
            root_package["copyrightText"] = "Copyright 2020 someone else"
            sbom_path.write_text(json.dumps(sbom), encoding="utf-8")
            metadata_path = root / "PACKAGE_METADATA.json"
            metadata = json.loads(metadata_path.read_text(encoding="utf-8"))
            metadata["disclosure_files"]["sbom.spdx.json"] = hashlib.sha256(
                sbom_path.read_bytes()
            ).hexdigest()
            metadata_path.write_text(json.dumps(metadata), encoding="utf-8")
            with self.assertRaisesRegex(checker.CheckError, "copyrightText"):
                checker.verify_package_disclosures(
                    root,
                    layout,
                    VERSION,
                    self.marker,
                    layout.archive_name,
                    anchor_root=self.anchor_for(root),
                )

    def test_sidecar_missing_and_mismatch_fail(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            base = Path(temporary)
            archive = base / "Inkling-0.1.0-windows-x64.zip"
            archive.write_bytes(b"archive")
            with self.assertRaisesRegex(checker.CheckError, "sidecar is missing"):
                checker.verify_archive_sidecar(archive)
            (base / (archive.name + ".sha256")).write_text(
                f"{'0' * 64}  {archive.name}\n", encoding="ascii"
            )
            with self.assertRaisesRegex(checker.CheckError, "sidecar mismatch"):
                checker.verify_archive_sidecar(archive)
            correct = hashlib.sha256(archive.read_bytes()).hexdigest()
            (base / (archive.name + ".sha256")).write_text(
                f"{correct}  {archive.name}\n", encoding="ascii"
            )
            self.assertEqual(checker.verify_archive_sidecar(archive), correct)


class VersionTests(unittest.TestCase):
    def test_declared_project_license_reads_repository_and_falls_back(self) -> None:
        self.assertEqual(checker.declared_project_license(ROOT), "Apache-2.0")
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            (root / "Cargo.toml").write_text(
                '[package]\nname = "inkling"\nversion = "0.1.0"\n', encoding="utf-8"
            )
            self.assertEqual(checker.declared_project_license(root), "NOASSERTION")

    def test_reads_package_version_without_using_a_dependency_version(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            (root / "Cargo.toml").write_text(
                '[package] # desktop app\nname = "inkling"\nversion = "2.3.4-alpha.1" # app\n'
                '[dependencies.example]\nversion = "1.2.3"\n',
                encoding="utf-8",
            )
            self.assertEqual(checker.package_version(root), "2.3.4-alpha.1")

    def test_full_prerelease_names_and_native_macos_fields(self) -> None:
        version = "2.3.4-beta.10"
        for platform, extension in (("macos", ".zip"), ("linux", ".tar.gz"), ("windows", ".zip")):
            with self.subTest(platform=platform):
                layout = checker.expected_layout(platform, version)
                self.assertIn(f"Inkling-{version}-{platform}-", layout.archive_name)
                self.assertTrue(layout.archive_name.endswith(extension))
        plist = {
            "CFBundleShortVersionString": "2.3.4",
            "CFBundleVersion": "48.2",
            "InklingReleaseVersion": version,
        }
        checker.verify_macos_version(plist, version)
        with self.assertRaisesRegex(checker.CheckError, "CFBundleShortVersionString"):
            checker.verify_macos_version({**plist, "CFBundleShortVersionString": version}, version)
        with self.assertRaisesRegex(checker.CheckError, "InklingReleaseVersion"):
            checker.verify_macos_version({**plist, "InklingReleaseVersion": "2.3.4"}, version)
        with self.assertRaisesRegex(checker.CheckError, "CFBundleVersion"):
            checker.verify_macos_version({**plist, "CFBundleVersion": "1.2.3.4"}, version)

    def test_notarized_archive_layout_requires_the_stapled_ticket(self) -> None:
        version = "2.3.4-rc.1"
        local = checker.expected_layout("macos", version)
        official = checker.expected_layout("macos", version, notarized=True)
        self.assertEqual(official.files - local.files, {"Contents/CodeResources"})
        self.assertFalse(local.files - official.files)

    def test_signed_macos_publisher_must_match_the_configured_team(self) -> None:
        output = "Authority=Developer ID Application: Inkling\nTeamIdentifier=A12345678Z\n"
        self.assertEqual(checker.macos_publisher_identity(output, "A12345678Z"), "A12345678Z")
        with self.assertRaisesRegex(checker.CheckError, "pinned identity"):
            checker.macos_publisher_identity(output, "B12345678Z")
        with self.assertRaisesRegex(checker.CheckError, "single Developer ID"):
            checker.macos_publisher_identity(output + "TeamIdentifier=X12345678Z\n", "A12345678Z")

    def test_rejects_noncanonical_prerelease_and_unsafe_names(self) -> None:
        for version in ("v2.3.4", "02.3.4", "2.3.4-beta.01", "2.3.4-preview", "2.3.4+local", "2.3.4-rc."):
            with self.subTest(version=version), self.assertRaisesRegex(ValueError, "version|prerelease"):
                checker.parse_release_version(version)
        for name in ("../escape.zip", "sub\\escape.zip", "COM1.zip", "A\nB.zip", "A:drive.zip"):
            with self.subTest(name=name), self.assertRaisesRegex(checker.CheckError, "invalid artifact name"):
                checker.expected_layout("windows", "2.3.4", name)

    def test_skip_build_rejects_a_binary_from_another_version(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            version = "2.3.4-rc.2"
            root = Path(temporary)
            (root / "Cargo.toml").write_text(f"[package]\nversion = \"{version}\"\n", encoding="utf-8")
            self.assertEqual(checker.matching_package_version(root, version).full, version)
            with self.assertRaisesRegex(ValueError, "differs from Cargo.toml"):
                checker.matching_package_version(root, "2.3.4")
            binary = root / "inkling"
            binary.write_bytes(b"x" * (1024 * 1024 - 15) + b"INKLING_COMPILED_VERSION_V1;version=2.3.4-rc.1;end")
            with self.assertRaisesRegex(ValueError, "rebuild"):
                checker.verify_compiled_version(binary, version)
            checker.verify_compiled_version(binary, "2.3.4-rc.1")


if __name__ == "__main__":
    unittest.main()
