from __future__ import annotations

import json
from pathlib import Path
import sys
import tempfile
import unittest
from unittest.mock import patch

SCRIPTS = Path(__file__).resolve().parents[2] / "scripts"
sys.path.insert(0, str(SCRIPTS))
try:
    import release_gitee as gitee
finally:
    sys.path.remove(str(SCRIPTS))

TAG = "v1.2.3-beta.1"
REVISION = "a" * 40
MACOS = "Inkling-1.2.3-beta.1-macos-arm64.zip"
LINUX = "Inkling-1.2.3-beta.1-linux-x86_64.tar.gz"
WINDOWS = "Inkling-1.2.3-beta.1-windows-x64.zip"
MANIFEST = "inkling-update.json"
SIGNATURE = MANIFEST + ".sig"
CHECKSUMS = "SHA256SUMS.txt"


class GiteeMirrorTests(unittest.TestCase):
    def setUp(self) -> None:
        self.files = {name: {"size": 20, "sha256": "b" * 64}
                      for name in [MACOS, LINUX, WINDOWS, MANIFEST, SIGNATURE, CHECKSUMS]}
        self.files[LINUX]["size"] = gitee.ATTACHMENT_LIMIT + 1
        self.release = {"id": 50, "tag_name": TAG, "target_commitish": REVISION, "prerelease": True}
        self.attachments = []
        self.events = []
        self.requests = []
        self.created = None

    def api(self, path, body=None, content_type=None):
        if path.startswith("/tags?"):
            return [{"name": TAG, "commit": {"sha": REVISION}}]
        if path == f"/releases/tags/{TAG}":
            return self.release if self.attachments else None
        if path == "/releases":
            self.created = json.loads(body)
            self.assertEqual(content_type, "application/json")
            return self.release
        if path.startswith("/releases/50/attach_files?"):
            self.requests.append("list")
            return [{"name": name} for name in self.attachments]
        raise AssertionError(f"Unexpected API path {path}")

    def run_mirror(self, failures=()) -> None:
        failures = list(failures)

        def upload(path, release_id, token):
            self.assertEqual(release_id, 50)
            self.assertNotIn(path.name, self.attachments)
            self.events.append(("upload", path.name))
            self.requests.append(path.name)
            if failures:
                error, committed = failures.pop(0)
                if committed:
                    self.attachments.append(path.name)
                raise error
            self.attachments.append(path.name)

        def reflect(tag, name, record):
            self.assertEqual(tag, TAG)
            self.assertEqual(record, self.files[name])
            self.events.append(("verify", name))

        with (
            patch.object(gitee, "json_api", side_effect=self.api),
            patch.object(gitee, "upload_file", side_effect=upload),
            patch.object(gitee, "reflect_file", side_effect=reflect),
            patch.object(gitee.time, "sleep"),
        ):
            gitee.mirror(Path("/unused"), TAG, REVISION, True, "test-token", self.files,
                         [MACOS, LINUX, WINDOWS], MANIFEST, SIGNATURE, CHECKSUMS)

    def test_partial_mirror_creates_prerelease_and_verifies_manifest_last(self) -> None:
        self.run_mirror()
        self.assertIs(self.created["prerelease"], True)
        self.assertEqual(self.created["target_commitish"], REVISION)
        self.assertIn(LINUX, self.created["body"])
        allowed = [MACOS, WINDOWS, CHECKSUMS, SIGNATURE, MANIFEST]
        self.assertEqual(self.events, [(operation, name) for name in allowed for operation in ["upload", "verify"]])
        self.events.clear()
        self.run_mirror()
        self.assertEqual(self.events, [("verify", name) for name in allowed])

    def test_timeout_after_commit_verifies_attachment_without_another_post(self) -> None:
        self.run_mirror([(TimeoutError("write operation timed out"), True)])
        self.assertEqual(self.requests[:4], ["list", MACOS, "list", WINDOWS])
        self.assertEqual(self.requests.count(MACOS), 1)
        self.assertEqual(self.events[:2], [("upload", MACOS), ("verify", MACOS)])
        self.assertEqual(self.events[-2:], [("upload", MANIFEST), ("verify", MANIFEST)])

    def test_timeout_and_rate_limit_without_commit_check_before_retry(self) -> None:
        self.run_mirror([
            (TimeoutError("write operation timed out"), False),
            (gitee.GiteeApiError(429, "/releases/50/attach_files"), False),
        ])
        self.assertEqual(self.requests[:6], ["list", MACOS, "list", MACOS, "list", MACOS])
        self.assertEqual(self.attachments.count(MACOS), 1)
        self.assertEqual(self.events[:4], [("upload", MACOS)] * 3 + [("verify", MACOS)])

    def test_repeated_transient_failure_stops_before_later_assets(self) -> None:
        failure = (TimeoutError("test-token"), False)
        with self.assertRaisesRegex(ValueError, "release 50 failed after 3 attempt") as raised:
            self.run_mirror([failure] * 3)
        self.assertNotIn("test-token", str(raised.exception))
        self.assertEqual(self.requests, ["list", MACOS, "list", MACOS, "list", MACOS, "list"])
        self.assertEqual(self.attachments, [])

    def test_post_uses_longer_timeout_than_read(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            archive = Path(temporary) / MACOS
            archive.write_bytes(b"archive")
            with patch.object(gitee, "json_api") as api:
                gitee.upload_file(archive, 50, "test-token")
        self.assertGreater(api.call_args.kwargs["timeout"], gitee.REQUEST_TIMEOUT)

    def test_existing_release_with_wrong_commit_is_not_modified(self) -> None:
        self.attachments = [MACOS]
        self.release["target_commitish"] = "c" * 40
        with self.assertRaisesRegex(ValueError, "does not match"):
            self.run_mirror()
        self.assertEqual(self.events, [])

    def test_exact_existing_gitee_tag_is_required(self) -> None:
        with patch.object(gitee, "json_api", return_value=[{"name": TAG, "commit": {"sha": "c" * 40}}]):
            with self.assertRaisesRegex(ValueError, "different commit"):
                gitee.verify_tag(TAG, REVISION)

    def test_no_archive_fits_without_creating_a_release(self) -> None:
        for name in (MACOS, LINUX, WINDOWS):
            self.files[name]["size"] = gitee.ATTACHMENT_LIMIT + 1
        self.run_mirror()
        self.assertIsNone(self.created)
        self.assertEqual(self.events, [])

    def test_public_attachment_hash_must_match(self) -> None:
        with patch.object(gitee, "public_record", return_value=(20, "c" * 64)):
            with self.assertRaisesRegex(ValueError, "public bytes differ"):
                gitee.reflect_file(TAG, MACOS, self.files[MACOS])

    def test_public_download_accepts_only_the_named_attachment_chain(self) -> None:
        initial = f"https://gitee.com/{gitee.REPO}/releases/download/{TAG}/{MACOS}"
        attachment = f"https://gitee.com/{gitee.REPO}/attach_files/123/download/{MACOS}"
        cdn = f"https://foruda.gitee.com/attach_file/321/{MACOS}"
        self.assertEqual(gitee.download_redirect(initial, attachment, MACOS), attachment)
        self.assertEqual(gitee.download_redirect(attachment, cdn, MACOS), cdn)
        for unexpected in (
            attachment.replace(gitee.REPO, "different/inkling"),
            attachment.replace(MACOS, "other.zip"),
            cdn.replace("foruda.gitee.com", "other.example"),
            cdn.replace("https://", "http://"),
        ):
            with self.subTest(unexpected=unexpected):
                with self.assertRaisesRegex(ValueError, "unexpected attachment redirect"):
                    gitee.download_redirect(initial, unexpected, MACOS)


if __name__ == "__main__":
    unittest.main()
