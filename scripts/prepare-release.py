#!/usr/bin/env python3
"""Stage and verify the release assets, then promote a complete GitHub draft."""

from __future__ import annotations

import argparse
import base64
import hashlib
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

import release_gitee
from release_semver import package_version, parse_release_version

ROOT = Path(__file__).resolve().parents[1]
REPO = "Jacksonary/inkling"
MANIFEST = "inkling-update.json"
SIGNATURE = MANIFEST + ".sig"
CHECKSUMS = "SHA256SUMS.txt"
MAX_ARCHIVE_SIZE = 512 * 1024 * 1024
MAX_MANIFEST_SIZE = 32 * 1024
MAX_SIGNATURE_SIZE = 8 * 1024
PLATFORMS = {
    "macos-arm64": ("macos", "zip"),
    "linux-x86_64": ("linux", "tar.gz"),
    "windows-x64": ("windows", "zip"),
}
HEX_DIGEST = re.compile(r"[0-9a-f]{64}")


def require(condition: bool, message: str) -> None:
    if not condition:
        raise ValueError(message)


def release_version(tag: str) -> str:
    version = package_version(ROOT)
    require(tag == f"v{version}", "release tag must match the Cargo.toml version exactly")
    parse_release_version(version).windows_parts()
    return version


def archive_files(version: str) -> dict[str, str]:
    return {
        target: f"Inkling-{version}-{target}.{extension}"
        for target, (_, extension) in PLATFORMS.items()
    }


def file_record(path: Path, *, max_size: int | None = None) -> dict[str, str | int]:
    require(path.is_file() and not path.is_symlink(), f"missing release file: {path.name}")
    if max_size is not None:
        require(
            path.stat().st_size <= max_size,
            f"update archive exceeds 512 MiB: {path.name}",
        )
    digest = hashlib.sha256()
    size = 0
    with path.open("rb") as source:
        for chunk in iter(lambda: source.read(1024 * 1024), b""):
            digest.update(chunk)
            size += len(chunk)
    require(size > 0, f"empty release file: {path.name}")
    return {"file": path.name, "size": size, "sha256": digest.hexdigest()}


def build_manifest(directory: Path, version: str) -> dict:
    artifacts = {}
    for target, name in archive_files(version).items():
        artifacts[target] = file_record(
            directory / name, max_size=MAX_ARCHIVE_SIZE
        )
    return {
        "schema": 1,
        "product": "inkling",
        "version": version,
        "artifacts": artifacts,
    }


def json_bytes(data: dict) -> bytes:
    return (json.dumps(data, sort_keys=True, indent=2) + "\n").encode("utf-8")


def checksum_bytes(manifest: dict) -> bytes:
    return "".join(
        f"{archive['sha256']}  {archive['file']}\n"
        for archive in manifest["artifacts"].values()
    ).encode("ascii")


PARTIAL_RERUN_HINT = (
    " A partial re-run downloads only the artifacts produced by the current attempt; "
    "use 'Re-run all jobs' (not 'Re-run failed jobs') so every platform artifact "
    "belongs to the same attempt."
)


def single_file(directory: Path, name: str, hint: str = "") -> Path:
    paths = list(directory.rglob(name))
    require(len(paths) == 1, f"expected exactly one {name} in {directory.name}{hint}")
    return paths[0]


def package_directory(packages: Path, attempt: str, target: str) -> Path:
    """Locate one platform's downloaded artifact directory.

    GitHub only downloads artifacts produced by the *current* workflow attempt,
    so re-running a single failed job leaves the other platforms missing. Point
    that failure at the correct rerun action instead of a generic file error.
    """
    directory = packages / f"inkling-release-{attempt}-{target}"
    if not directory.is_dir():
        raise ValueError(
            f"missing release package for {target} from attempt {attempt}: {directory}."
            f"{PARTIAL_RERUN_HINT}"
        )
    return directory


def verify_package_evidence(
    directory: Path, archive: Path, target: str, version: str, revision: str, build_id: str
) -> tuple[str, dict]:
    evidence_path = single_file(
        directory, archive.name + ".evidence.json", PARTIAL_RERUN_HINT
    )
    evidence = json.loads(evidence_path.read_text(encoding="utf-8"))
    platform, _ = PLATFORMS[target]
    require(archive.stat().st_size <= MAX_ARCHIVE_SIZE, f"update archive exceeds 512 MiB: {archive.name}")
    record = file_record(archive)
    require(
        evidence["schema"] == 1
        and evidence["project"] == "Inkling"
        and evidence["package_version"] == version
        and evidence["package_mode"] == "public-release"
        and evidence["platform"] == platform
        and evidence["evidence_scope"] == "ci"
        and evidence["acceptance"] is True
        and evidence["build"]["id"] == build_id
        and evidence["source"]["revision"] == revision
        and evidence["source"]["source_state"] == "exact"
        and evidence["source"]["expected_revision"] == revision
        and evidence["source"]["source_set"] == "git-tracked"
        and evidence["source"]["revision_verifiable"] is True
        and evidence["source"]["dirty_tracked_files"] is False
        and evidence["archive"]["name"] == record["file"]
        and evidence["archive"]["size"] == record["size"]
        and evidence["archive"]["sha256"] == record["sha256"]
        and evidence["binding"]["archive_sha256"] == record["sha256"]
        and evidence["checks"]["native_metadata"] == "pass"
        and evidence["checks"]["headless_exports"] == "native_process",
        f"native evidence does not match the candidate: {target}",
    )
    require(evidence["checks"]["updates_enabled"] is True, f"updates not enabled: {target}")
    tree = evidence["source"]["source_tree_sha256"]
    require(
        HEX_DIGEST.fullmatch(tree) is not None
        and evidence["binding"]["source_tree_sha256"] == tree,
        f"missing source tree binding: {target}",
    )
    signing = evidence["signing"]
    identity = signing["publisher_identity"]
    require(identity == signing["expected_publisher_identity"], f"publisher pin differs: {target}")
    if platform == "macos":
        require(
            (signing["code_signing"] == "ad-hoc" and signing["notarized"] == "no" and identity is None)
            or (
                signing["code_signing"] == "developer-id"
                and signing["notarized"] == "yes"
                and isinstance(identity, str)
                and re.fullmatch(r"[A-Z0-9]{10}", identity) is not None
            ),
            "macOS release needs coherent ad-hoc or verified notarized Developer ID evidence",
        )
    if platform == "windows":
        require(
            signing["notarized"] == "not-applicable"
            and (
                (signing["code_signing"] == "none" and identity is None)
                or (
                    signing["code_signing"] == "authenticode"
                    and isinstance(identity, str)
                    and re.fullmatch(r"[A-F0-9]{40}", identity) is not None
                )
            ),
            "Windows release needs coherent unsigned or verified Authenticode evidence",
        )
    if platform == "linux":
        require(
            identity is None and signing["code_signing"] == "none" and signing["notarized"] == "not-applicable",
            "unexpected Linux signing",
        )
    return tree, record


def _tree_files(root: Path) -> dict[str, bytes]:
    return {
        path.relative_to(root).as_posix(): path.read_bytes()
        for path in sorted(root.rglob("*"))
        if path.is_file()
    }


def stage(
    packages: Path, output: Path, version: str, revision: str, build_id: str
) -> None:
    require(
        re.fullmatch(r"[0-9a-f]{40}", revision) is not None,
        "release requires the checked-out Git commit SHA",
    )
    build = re.fullmatch(r"[0-9]+-([1-9][0-9]*)", build_id)
    require(build is not None, "release requires the GitHub run id and attempt")
    attempt = build[1]
    archives = {}
    records = {}
    trees = set()
    for target, name in archive_files(version).items():
        directory = package_directory(packages, attempt, target)
        archive = single_file(directory, name, PARTIAL_RERUN_HINT)
        tree, records[target] = verify_package_evidence(
            directory, archive, target, version, revision, build_id
        )
        trees.add(tree)
        archives[target] = archive
    require(len(trees) == 1, "release packages were made from different source trees")
    # Keep incomplete staging out of the directory uploaded to the next job.
    output.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=output.parent, prefix=".inkling-release-") as work:
        staging = Path(work) / "assets"
        staging.mkdir()
        for archive in archives.values():
            shutil.copyfile(archive, staging / archive.name)
        manifest = build_manifest(staging, version)
        require(manifest["artifacts"] == records, "a release archive changed during staging")
        (staging / MANIFEST).write_bytes(json_bytes(manifest))
        (staging / CHECKSUMS).write_bytes(checksum_bytes(manifest))
        if output.exists():
            # A local or retried job may run the same stage twice. Reuse an
            # identical stage; never silently mix it with different bytes.
            require(output.is_dir(), f"release stage path is not a directory: {output}")
            require(
                _tree_files(staging) == _tree_files(output),
                f"release stage already exists with different content: {output}",
            )
            return
        try:
            staging.rename(output)
        except FileExistsError:
            require(output.is_dir(), f"release stage path is not a directory: {output}")
            require(
                _tree_files(staging) == _tree_files(output),
                f"release stage already exists with different content: {output}",
            )


def verify(directory: Path, version: str) -> dict[str, dict]:
    manifest = build_manifest(directory, version)
    manifest_path = directory / MANIFEST
    signature_path = directory / SIGNATURE
    require(manifest_path.stat().st_size <= MAX_MANIFEST_SIZE, "release manifest is too large")
    require(signature_path.stat().st_size <= MAX_SIGNATURE_SIZE, "release signature is too large")
    require(
        manifest_path.read_bytes() == json_bytes(manifest), "release manifest changed"
    )
    require(
        (directory / CHECKSUMS).read_bytes() == checksum_bytes(manifest), "release checksums changed"
    )
    # Tauri wraps the ordinary minisign public key and signature in base64.
    # minisign validates the actual payload and global signature on the comment.
    public_key = (ROOT / "assets/update-public-key.txt").read_bytes()
    signature = signature_path.read_bytes()
    decoded_signature = base64.b64decode(signature.strip(), validate=True)
    lines = decoded_signature.splitlines()
    require(
        len(lines) == 4 and base64.b64decode(lines[1], validate=True).startswith(b"ED"),
        "updater requires a modern prehashed minisign signature",
    )
    with tempfile.TemporaryDirectory(prefix="inkling-release-verify-") as work:
        public_path = Path(work) / "key.pub"
        signature_path = Path(work) / "manifest.minisig"
        public_path.write_bytes(base64.b64decode(public_key.strip(), validate=True))
        signature_path.write_bytes(decoded_signature)
        subprocess.run(
            [
                "minisign", "-V", "-q", "-p", str(public_path), "-x", str(signature_path),
                "-m", str(directory / MANIFEST),
            ],
            check=True,
        )
    names = [*archive_files(version).values(), MANIFEST, SIGNATURE, CHECKSUMS]
    require(set(p.name for p in directory.iterdir()) == set(names), "unexpected files in release")
    return {name: file_record(directory / name) for name in names}


def gh_api(endpoint: str, *args: str) -> object:
    result = subprocess.run(
        ["gh", "api", endpoint, *args], check=True, stdout=subprocess.PIPE, text=True
    )
    return json.loads(result.stdout)


def published_stable_versions(releases: list[dict]) -> list[tuple[int, ...]]:
    versions = []
    for release in releases:
        if release["draft"] or release["prerelease"]:
            continue
        tag = release["tag_name"]
        if not tag.startswith("v"):
            continue
        try:
            version = parse_release_version(tag[1:])
        except ValueError:
            continue
        if version.prerelease is None:
            versions.append(tuple(map(int, version.core.split("."))))
    return versions


def verify_uploaded_assets(remote_assets: list[dict], files: dict[str, dict]) -> None:
    require(
        len(remote_assets) == len(files) and {asset["name"] for asset in remote_assets} == set(files),
        "draft asset names are incomplete or unexpected",
    )
    for asset in remote_assets:
        local = files[asset["name"]]
        require(
            asset["state"] == "uploaded"
            and asset["size"] == local["size"]
            and asset["digest"] == "sha256:" + local["sha256"],
            f"draft asset failed remote SHA-256 verification: {asset['name']}",
        )


def verify_remote_tag(tag: str, expected_commit: str) -> None:
    require(
        re.fullmatch(r"[0-9a-f]{40}", expected_commit) is not None,
        "release needs the exact Git checkout SHA",
    )
    target = gh_api(f"repos/{REPO}/git/ref/tags/{tag}")["object"]
    for _ in range(8):
        if target["type"] == "commit":
            require(target["sha"] == expected_commit, "release tag moved since packaging")
            return
        require(target["type"] == "tag", "release tag must resolve to a commit")
        object_id = target["sha"]
        require(re.fullmatch(r"[0-9a-f]{40}", object_id) is not None, "invalid signed tag object")
        target = gh_api(f"repos/{REPO}/git/tags/{object_id}")["object"]
    raise ValueError("release tag has too many annotations")


def release_pages(endpoint: str) -> list[dict]:
    pages = gh_api(endpoint + "?per_page=100", "--paginate", "--slurp")
    return [item for page in pages for item in page]


def upload_release_assets(tag: str, directory: Path, files: dict[str, dict]) -> None:
    """Upload (or replace) every verified asset on an existing release."""
    subprocess.run(
        [
            "gh", "release", "upload", tag, "--repo", REPO, "--clobber",
            *(str(directory / name) for name in files),
        ],
        check=True,
    )


def promote_draft(
    draft_endpoint: str, tag: str, prerelease: bool, latest: bool
) -> None:
    released = gh_api(
        draft_endpoint, "--method", "PATCH", "-F", "draft=false",
        "-f", f"make_latest={'true' if latest else 'false'}",
    )
    require(
        released["tag_name"] == tag
        and released["draft"] is False
        and released["prerelease"] is prerelease,
        "GitHub did not promote the release on the expected channel",
    )
    if latest:
        selected = gh_api(f"repos/{REPO}/releases/latest")
        require(selected["tag_name"] == tag, "GitHub did not select this stable release as Latest")


def publish(directory: Path, tag: str, version: str) -> None:
    require(
        os.environ.get("GITHUB_ACTIONS") == "true"
        and os.environ.get("GITHUB_REPOSITORY") == REPO
        and os.environ.get("GITHUB_REF") == f"refs/tags/{tag}"
        and os.environ.get("GITHUB_EVENT_NAME") == "push",
        "publication requires the authorized native-release workflow",
    )
    revision = os.environ.get("GITHUB_SHA", "")
    files = verify(directory, version)
    verify_remote_tag(tag, revision)
    endpoint = f"repos/{REPO}/releases"
    releases = release_pages(endpoint)
    matching = [item for item in releases if item["tag_name"] == tag]
    require(
        len(matching) <= 1,
        f"multiple GitHub releases use {tag}; remove the duplicates before retrying",
    )
    parsed = parse_release_version(version)
    prerelease = parsed.prerelease is not None
    existing = published_stable_versions(
        [item for item in releases if item["tag_name"] != tag]
    )
    latest = not prerelease and (
        not existing or tuple(map(int, parsed.core.split("."))) > max(existing)
    )

    if matching:
        record = matching[0]
        require(
            record["prerelease"] is prerelease,
            f"existing release {tag} is on a different channel; "
            "delete or correct it before retrying",
        )
        draft_endpoint = f"{endpoint}/{int(record['id'])}"
        if record["draft"]:
            # A previous attempt created the draft but failed while uploading
            # assets or promoting it. Reuse that draft (GitHub rejects a second
            # release for the same tag) and replace every asset so a partial
            # upload converges on the verified local bytes.
            upload_release_assets(tag, directory, files)
        else:
            # Promotion already happened. A rerun is a no-op only when the
            # published release carries exactly the verified assets; otherwise
            # the immutable release no longer matches this build.
            assets = gh_api(draft_endpoint + "/assets?per_page=100")
            verify_uploaded_assets(assets, files)
            verify_remote_tag(tag, revision)
            if latest:
                # A rerun must not leave the GitHub Latest pointer stale. The
                # promotion path verifies it after PATCH; the no-op path has to
                # prove the already published release still owns that pointer.
                selected = gh_api(f"repos/{REPO}/releases/latest")
                require(
                    selected["tag_name"] == tag,
                    "GitHub Latest does not point at this published stable release",
                )
            print(
                f"Release {tag} is already published; its assets match the verified build, "
                "nothing to do"
            )
            return
    else:
        # Create as a draft. The immutable public release is created only after
        # every asset has been uploaded and checked against its local SHA-256.
        subprocess.run(
            [
                "gh", "release", "create", tag, "--repo", REPO, "--verify-tag", "--draft",
                "--title", f"Inkling {tag}", "--generate-notes", "--latest=false",
                *(["--prerelease"] if prerelease else []),
                *(str(directory / name) for name in files),
            ],
            check=True,
        )
        matching = [
            item for item in release_pages(endpoint) if item["tag_name"] == tag
        ]
        require(
            len(matching) == 1
            and matching[0]["draft"] is True
            and matching[0]["prerelease"] is prerelease,
            "could not identify the new draft with the expected channel",
        )
        draft_endpoint = f"{endpoint}/{int(matching[0]['id'])}"

    assets = gh_api(draft_endpoint + "/assets?per_page=100")
    verify_uploaded_assets(assets, files)
    verify_remote_tag(tag, revision)
    promote_draft(draft_endpoint, tag, prerelease, latest)
    print(f"Published {tag} on GitHub")


def mirror_version(tag: str) -> str:
    require(tag.startswith("v"), "the release tag must start with v")
    parsed = parse_release_version(tag[1:])
    parsed.windows_parts()
    return parsed.full


def git_output(*arguments: str) -> str:
    return subprocess.check_output(["git", "-C", str(ROOT), *arguments], text=True)


def mirror_revision(tag: str, version: str) -> str:
    require(
        os.environ.get("GITHUB_ACTIONS") == "true"
        and os.environ.get("GITHUB_REPOSITORY") == REPO,
        "mirroring requires the authorized Gitee release environment",
    )
    ref = os.environ.get("GITHUB_REF", "")
    event = os.environ.get("GITHUB_EVENT_NAME", "")
    checkout = os.environ.get("GITHUB_SHA", "")
    require(
        re.fullmatch(r"[0-9a-f]{40}", checkout) is not None and git_output("rev-parse", "HEAD").strip() == checkout,
        "mirror checkout must match the exact workflow revision",
    )
    if event in ("push", "workflow_dispatch") and ref == f"refs/tags/{tag}":
        require(release_version(tag) == version, "mirror tag does not match the release version")
        return checkout

    default_branch = os.environ.get("INKLING_DEFAULT_BRANCH", "")
    require(
        event == "workflow_dispatch" and bool(default_branch) and ref == f"refs/heads/{default_branch}",
        "select the release tag or manually repair from the default branch",
    )
    revision = git_output("rev-parse", "--verify", f"refs/tags/{tag}^{{commit}}").strip()
    require(re.fullmatch(r"[0-9a-f]{40}", revision) is not None, "invalid local release tag commit")
    relation = subprocess.run(
        ["git", "-C", str(ROOT), "merge-base", "--is-ancestor", revision, checkout], check=False
    )
    require(relation.returncode == 0, "release tag is not an ancestor of the default branch checkout")
    with tempfile.TemporaryDirectory(prefix="inkling-tag-manifest-") as temporary:
        manifest = Path(temporary) / "Cargo.toml"
        manifest.write_text(git_output("show", f"{revision}:Cargo.toml"), encoding="utf-8")
        require(package_version(manifest.parent) == version, "release tag does not match its Cargo.toml")
    return revision


def published_github_release(tag: str, version: str) -> dict:
    upstream = gh_api(f"repos/{REPO}/releases/tags/{tag}")
    prerelease = parse_release_version(version).prerelease is not None
    require(
        upstream["draft"] is False
        and upstream["tag_name"] == tag
        and upstream["prerelease"] is prerelease,
        "Gitee mirror needs a published GitHub release on the same channel",
    )
    return upstream


def mirror_target(tag: str, version: str) -> None:
    revision = mirror_revision(tag, version)
    verify_remote_tag(tag, revision)
    published_github_release(tag, version)
    print(revision)


def mirror_gitee(directory: Path, tag: str, version: str, expected_revision: str) -> None:
    revision = mirror_revision(tag, version)
    require(revision == expected_revision, "release tag moved after mirror validation")
    token = os.environ.get("GITEE_TOKEN", "")
    if not token:
        print("No Gitee token configured")
        return
    files = verify(directory, version)
    upstream = published_github_release(tag, version)
    verify_uploaded_assets(upstream["assets"], files)
    verify_remote_tag(tag, revision)
    release_gitee.mirror(
        directory, tag, revision, upstream["prerelease"], token, files,
        list(archive_files(version).values()), MANIFEST, SIGNATURE, CHECKSUMS,
    )


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    subcommands = parser.add_subparsers(dest="command", required=True)
    for command in ("tag", "stage", "verify", "publish", "mirror-target", "mirror-gitee"):
        subcommand = subcommands.add_parser(command)
        subcommand.add_argument("--tag", required=True)
        if command not in ("tag", "mirror-target"):
            subcommand.add_argument("--directory", type=Path, required=True)
        if command == "stage":
            subcommand.add_argument("--packages", type=Path, required=True)
            subcommand.add_argument("--revision", required=True)
            subcommand.add_argument("--build-id", required=True)
        if command == "mirror-gitee":
            subcommand.add_argument("--revision", required=True)
    args = parser.parse_args()
    try:
        if args.command in ("mirror-target", "mirror-gitee"):
            version = mirror_version(args.tag)
        else:
            version = release_version(args.tag)
        if args.command == "tag":
            print(version)
        elif args.command == "stage":
            stage(args.packages, args.directory, version, args.revision, args.build_id)
        elif args.command == "verify":
            verify(args.directory, version)
            print(f"Verified the signed manifest and all assets for {args.tag}")
        elif args.command == "publish":
            publish(args.directory.resolve(), args.tag, version)
        elif args.command == "mirror-target":
            mirror_target(args.tag, version)
        else:
            mirror_gitee(args.directory.resolve(), args.tag, version, args.revision)
    except (OSError, ValueError, KeyError, TypeError, subprocess.CalledProcessError) as error:
        print(f"Release failed: {error}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
