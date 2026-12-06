from __future__ import annotations

import importlib.util
import io
import json
import os
import sys
import tempfile
import unittest
from contextlib import redirect_stdout
from pathlib import Path
from unittest.mock import patch

ROOT = Path(__file__).resolve().parents[2]
SCRIPTS = ROOT / "scripts"
sys.path.insert(0, str(SCRIPTS))
try:
    spec = importlib.util.spec_from_file_location("prepare_release", SCRIPTS / "prepare-release.py")
    assert spec is not None and spec.loader is not None
    release = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(release)
finally:
    sys.path.remove(str(SCRIPTS))

REVISION = "a" * 40
TREE_HASH = "b" * 64
BUILD_ID = "1234-1"
VERSION = "1.2.3-beta.1"
TAG = f"v{VERSION}"
BRANCH_REVISION = "e" * 40


class PrepareReleaseTests(unittest.TestCase):
    def setUp(self) -> None:
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.directory = Path(temporary.name)
        self.packages = self.directory / "packages"
        self.output = self.directory / "release-assets"
        self.evidence = {}
        for target, name in release.archive_files(VERSION).items():
            platform, _ = release.PLATFORMS[target]
            package = self.packages / f"inkling-release-1-{target}"
            package.mkdir(parents=True)
            archive = package / name
            archive.write_bytes(target.encode())
            record = release.file_record(archive)
            path = package / f"{name}.evidence.json"
            evidence = {
                "schema": 1,
                "project": "Inkling",
                "package_version": VERSION,
                "package_mode": "public-release",
                "platform": platform,
                "evidence_scope": "ci",
                "acceptance": True,
                "source": {
                    "revision": REVISION,
                    "expected_revision": REVISION,
                    "source_set": "git-tracked",
                    "source_state": "exact",
                    "source_tree_sha256": TREE_HASH,
                    "revision_verifiable": True,
                    "dirty_tracked_files": False,
                },
                "build": {"id": BUILD_ID},
                "archive": {
                    "name": record["file"], "size": record["size"], "sha256": record["sha256"]
                },
                "binding": {"source_tree_sha256": TREE_HASH, "archive_sha256": record["sha256"]},
                "checks": {
                    "native_metadata": "pass", "headless_exports": "native_process",
                    "updates_enabled": True,
                },
                "signing": {
                    "code_signing": {
                        "macos": "developer-id", "linux": "none", "windows": "authenticode"
                    }[platform],
                    "notarized": "yes" if platform == "macos" else "not-applicable",
                    "publisher_identity": {
                        "macos": "ABCDEFGHIJ", "linux": None, "windows": "A" * 40,
                    }[platform],
                    "expected_publisher_identity": {
                        "macos": "ABCDEFGHIJ", "linux": None, "windows": "A" * 40,
                    }[platform],
                },
            }
            path.write_text(json.dumps(evidence), encoding="utf-8")
            self.evidence[target] = path

    def change_evidence(self, target: str, section: str, **fields: str) -> None:
        path = self.evidence[target]
        evidence = json.loads(path.read_text(encoding="utf-8"))
        evidence[section].update(fields)
        path.write_text(json.dumps(evidence), encoding="utf-8")

    def stage(self) -> None:
        release.stage(self.packages, self.output, VERSION, REVISION, BUILD_ID)

    def test_stage_uses_tag_full_version_and_copy_of_checked_archives(self) -> None:
        self.stage()
        manifest = json.loads((self.output / release.MANIFEST).read_bytes())
        self.assertEqual((manifest["schema"], manifest["product"], manifest["version"]), (1, "inkling", VERSION))
        self.assertEqual(set(manifest["artifacts"]), {"macos-arm64", "linux-x86_64", "windows-x64"})
        for target, artifact in manifest["artifacts"].items():
            archive = self.output / artifact["file"]
            self.assertEqual(archive.read_bytes(), target.encode())
            self.assertEqual(artifact, release.file_record(archive))

    def test_different_run_and_incomplete_platform_fail_before_stage(self) -> None:
        self.change_evidence("linux-x86_64", "build", id="1234-2")
        with self.assertRaisesRegex(ValueError, "evidence does not match"):
            self.stage()
        self.assertFalse(self.output.exists())
        self.change_evidence("linux-x86_64", "build", id=BUILD_ID)
        self.evidence["windows-x64"].unlink()
        with self.assertRaisesRegex(ValueError, "expected exactly one"):
            self.stage()
        self.assertFalse(self.output.exists())

    def test_different_source_tree_fails_even_with_same_revision(self) -> None:
        self.change_evidence("windows-x64", "source", source_tree_sha256="c" * 64)
        self.change_evidence("windows-x64", "binding", source_tree_sha256="c" * 64)
        with self.assertRaisesRegex(ValueError, "different source trees"):
            self.stage()
        self.assertFalse(self.output.exists())

    def test_rejects_public_candidate_without_updater_capability(self) -> None:
        self.change_evidence("linux-x86_64", "checks", updates_enabled=False)
        with self.assertRaisesRegex(ValueError, "updates not enabled"):
            self.stage()
        self.assertFalse(self.output.exists())

    def test_signed_package_with_unexpected_publisher_cannot_be_staged(self) -> None:
        self.change_evidence("windows-x64", "signing", publisher_identity="B" * 40)
        with self.assertRaisesRegex(ValueError, "publisher pin differs"):
            self.stage()
        self.assertFalse(self.output.exists())

    def test_changes_to_the_archive_and_missing_notarization_fail(self) -> None:
        archive = self.evidence["windows-x64"].with_name(release.archive_files(VERSION)["windows-x64"])
        original = archive.read_bytes()
        archive.write_bytes(original[::-1])
        with self.assertRaisesRegex(ValueError, "evidence does not match"):
            self.stage()
        archive.write_bytes(original)
        self.change_evidence("macos-arm64", "signing", notarized="no")
        with self.assertRaisesRegex(ValueError, "verified notarized Developer ID"):
            self.stage()

    def test_public_packages_need_no_native_publisher_credentials(self) -> None:
        self.change_evidence("macos-arm64", "signing", code_signing="ad-hoc", notarized="no",
                             publisher_identity=None, expected_publisher_identity=None)
        self.change_evidence("windows-x64", "signing", code_signing="none",
                             publisher_identity=None, expected_publisher_identity=None)
        self.stage()
        self.assertTrue((self.output / release.MANIFEST).is_file())

    def test_oversized_candidate_fails_before_hashing(self) -> None:
        archive = self.evidence["linux-x86_64"].with_name(release.archive_files(VERSION)["linux-x86_64"])
        with archive.open("r+b") as output:
            output.truncate(release.MAX_ARCHIVE_SIZE + 1)
        with self.assertRaisesRegex(ValueError, "exceeds 512 MiB"):
            self.stage()
        self.assertFalse(self.output.exists())

    def test_uploaded_asset_digest_must_match_local_verified_bytes(self) -> None:
        files = {"a": {"size": 1, "sha256": "b" * 64}}
        remote = [{"name": "a", "size": 1, "state": "uploaded", "digest": "sha256:" + "c" * 64}]
        with self.assertRaisesRegex(ValueError, "remote SHA-256"):
            release.verify_uploaded_assets(remote, files)

    def test_annotated_tag_is_checked_against_packaged_commit(self) -> None:
        with patch.object(release, "gh_api", side_effect=[
            {"object": {"type": "tag", "sha": "c" * 40}},
            {"object": {"type": "commit", "sha": "d" * 40}},
        ]):
            with self.assertRaisesRegex(ValueError, "tag moved"):
                release.verify_remote_tag(f"v{VERSION}", REVISION)

    def test_stable_latest_ignores_drafts_and_all_prerelease_tags(self) -> None:
        def entry(tag: str, draft: bool = False, prerelease: bool = False) -> dict:
            return dict(tag_name=tag, draft=draft, prerelease=prerelease)

        self.assertEqual(
            release.published_stable_versions([
                entry("v1.2.3"), entry("v1.2.4", draft=True),
                entry("v2.0.0-rc.2", prerelease=True), entry("v3.0.0-beta.1"), entry("vnext"),
            ]),
            [(1, 2, 3)],
        )


class MirrorRepairTests(unittest.TestCase):
    def setUp(self) -> None:
        environment = patch.dict(os.environ, {
            "GITHUB_ACTIONS": "true",
            "GITHUB_REPOSITORY": release.REPO,
            "GITHUB_EVENT_NAME": "workflow_dispatch",
            "GITHUB_REF": "refs/heads/main",
            "GITHUB_SHA": BRANCH_REVISION,
            "INKLING_DEFAULT_BRANCH": "main",
            "GITEE_TOKEN": "test-token",
        }, clear=True)
        environment.start()
        self.addCleanup(environment.stop)

    def test_default_branch_repair_uses_the_published_tags_version_and_commit(self) -> None:
        manifest = f'[package]\nname = "inkling"\nversion = "{VERSION}"\n'
        with (
            patch.object(release, "git_output", side_effect=[BRANCH_REVISION, REVISION, manifest]) as git,
            patch.object(release.subprocess, "run") as ancestor,
            patch.object(release, "gh_api", side_effect=[
                {"object": {"type": "commit", "sha": REVISION}},
                {"tag_name": TAG, "draft": False, "prerelease": True},
            ]),
            redirect_stdout(io.StringIO()) as stdout,
        ):
            ancestor.return_value.returncode = 0
            release.mirror_target(TAG, VERSION)
        self.assertEqual(stdout.getvalue().strip(), REVISION)
        git.assert_any_call("show", f"{REVISION}:Cargo.toml")
        ancestor.assert_called_once_with(
            ["git", "-C", str(release.ROOT), "merge-base", "--is-ancestor", REVISION, BRANCH_REVISION],
            check=False,
        )

    def test_mirror_repair_rejects_invalid_ref_checkout_ancestor_and_version(self) -> None:
        bad_manifest = '[package]\nname = "inkling"\nversion = "9.9.9"\n'
        cases = (
            ({"GITHUB_REF": "refs/heads/feature"}, [BRANCH_REVISION], 0, "default branch"),
            ({"GITHUB_EVENT_NAME": "push"}, [BRANCH_REVISION], 0, "default branch"),
            ({}, ["f" * 40], 0, "exact workflow revision"),
            ({}, [BRANCH_REVISION, REVISION], 1, "not an ancestor"),
            ({}, [BRANCH_REVISION, REVISION, bad_manifest], 0, "does not match its Cargo.toml"),
        )
        for environment, git_output, branch_status, reason in cases:
            with (
                self.subTest(reason=reason),
                patch.dict(os.environ, environment),
                patch.object(release, "git_output", side_effect=git_output),
                patch.object(release.subprocess, "run") as ancestor,
                patch.object(release, "gh_api") as github,
                self.assertRaisesRegex(ValueError, reason),
            ):
                ancestor.return_value.returncode = branch_status
                release.mirror_target(TAG, VERSION)
            github.assert_not_called()

    def test_tag_movement_after_validation_prevents_mirroring(self) -> None:
        with (
            patch.object(release, "mirror_revision", return_value=BRANCH_REVISION),
            patch.object(release, "verify") as verify,
            patch.object(release.release_gitee, "mirror") as mirror,
            self.assertRaisesRegex(ValueError, "tag moved after mirror validation"),
        ):
            release.mirror_gitee(Path("verified-assets"), TAG, VERSION, REVISION)
        verify.assert_not_called()
        mirror.assert_not_called()

    def test_same_release_can_be_mirrored_from_a_tag_push_or_manual_tag(self) -> None:
        for event in ("push", "workflow_dispatch"):
            with (
                self.subTest(event=event),
                patch.dict(os.environ, GITHUB_REF=f"refs/tags/{TAG}",
                           GITHUB_EVENT_NAME=event, GITHUB_SHA=REVISION),
                patch.object(release, "git_output", return_value=REVISION),
                patch.object(release, "release_version", return_value=VERSION),
                patch.object(release, "verify", return_value={}),
                patch.object(release, "gh_api", side_effect=[
                    {"tag_name": TAG, "draft": False, "prerelease": True, "assets": []},
                    {"object": {"type": "commit", "sha": REVISION}},
                ]),
                patch.object(release.release_gitee, "mirror") as mirror,
            ):
                release.mirror_gitee(Path("verified-assets"), TAG, VERSION, REVISION)
            self.assertEqual(mirror.call_args.args[:4], (Path("verified-assets"), TAG, REVISION, True))


if __name__ == "__main__":
    unittest.main()
