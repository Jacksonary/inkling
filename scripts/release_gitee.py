"""Mirror verified GitHub release assets to the public Inkling Gitee repository."""

from __future__ import annotations

import hashlib
import json
import os
import re
import time
from http.client import HTTPException
from pathlib import Path
from urllib.error import HTTPError
from urllib.parse import urljoin, urlsplit
from urllib.request import HTTPRedirectHandler, Request, build_opener

REPO = "weiguoliu/inkling"
ORIGIN = "https://gitee.com"
API = f"{ORIGIN}/api/v5/repos/{REPO}"
ATTACHMENT_LIMIT = 30 * 1024 * 1024
REQUEST_TIMEOUT = 30
UPLOAD_TIMEOUT = 120
UPLOAD_ATTEMPTS = 3


class GiteeApiError(ValueError):
    def __init__(self, status: int, path: str) -> None:
        self.status = status
        super().__init__(f"Gitee API returned HTTP {status} for {path}")


class NoRedirect(HTTPRedirectHandler):
    def redirect_request(self, req, fp, code, msg, headers, newurl):
        return None


def open_request(
    url: str, body: bytes | None = None, content_type: str | None = None,
    *, timeout: int = REQUEST_TIMEOUT,
):
    headers = {"User-Agent": "Inkling release mirror", "Accept-Encoding": "identity"}
    if content_type is not None:
        headers["Content-Type"] = content_type
    request = Request(url, data=body, headers=headers)
    return build_opener(NoRedirect()).open(request, timeout=timeout)


def json_api(
    path: str, body: bytes | None = None, content_type: str | None = None,
    *, timeout: int = REQUEST_TIMEOUT,
):
    try:
        with open_request(API + path, body, content_type, timeout=timeout) as response:
            data = response.read(2 * 1024 * 1024 + 1)
    except HTTPError as error:
        status = error.code
        error.close()
        if status == 404 and body is None:
            return None
        raise GiteeApiError(status, path) from None
    if len(data) > 2 * 1024 * 1024:
        raise ValueError("Gitee API response is too large")
    return json.loads(data)


def verify_tag(tag: str, revision: str) -> None:
    # Gitee exposes commit identities through its public tag listing.
    for page in range(1, 101):
        tags = json_api(f"/tags?per_page=100&page={page}")
        if tags is None:
            break
        for entry in tags:
            if entry["name"] == tag:
                if entry["commit"]["sha"] != revision:
                    raise ValueError("Gitee tag points to a different commit")
                return
        if len(tags) < 100:
            break
    raise ValueError("Gitee needs the exact existing tag before release mirroring")


def download_redirect(previous: str, location: str, name: str) -> str:
    url = urljoin(previous, location)
    parsed = urlsplit(url)
    if parsed.scheme == "https" and not parsed.username and not parsed.password and not parsed.fragment:
        if parsed.netloc == "gitee.com" and re.fullmatch(
            rf"/{re.escape(REPO)}/attach_files/[0-9]+/download/{re.escape(name)}", parsed.path
        ) and not parsed.query:
            return url
        if parsed.netloc == "foruda.gitee.com" and re.fullmatch(
            rf"/attach_file/[0-9]+/{re.escape(name)}", parsed.path
        ):
            return url
    raise ValueError(f"Gitee returned an unexpected attachment redirect: {name}")


def public_record(tag: str, name: str, maximum: int) -> tuple[int, str]:
    # Every request for reflected bytes is public and contains no write token.
    url = f"{ORIGIN}/{REPO}/releases/download/{tag}/{name}"
    for _ in range(4):
        try:
            with open_request(url) as response:
                size = 0
                digest = hashlib.sha256()
                for chunk in iter(lambda: response.read(1024 * 1024), b""):
                    size += len(chunk)
                    if size > maximum:
                        raise ValueError(f"Gitee attachment exceeds its signed length: {name}")
                    digest.update(chunk)
                return size, digest.hexdigest()
        except HTTPError as error:
            location = error.headers.get("Location")
            status = error.code
            error.close()
            if status not in (301, 302, 303, 307, 308) or not location:
                raise ValueError(f"Gitee public attachment returned HTTP {status}: {name}") from None
            url = download_redirect(url, location, name)
    raise ValueError(f"Gitee returned too many redirects: {name}")


def reflect_file(tag: str, name: str, record: dict) -> None:
    # An uploaded attachment can take a moment to appear on the public CDN.
    for attempt in range(4):
        try:
            size, digest = public_record(tag, name, record["size"])
            break
        except (OSError, ValueError) as error:
            if attempt == 3:
                raise error
            time.sleep(2 ** attempt)
    if size != record["size"] or digest != record["sha256"]:
        raise ValueError(f"Gitee public bytes differ from the canonical release: {name}")


def upload_file(path: Path, release_id: int, token: str) -> None:
    boundary = "InklingRelease" + os.urandom(24).hex()
    parts = [
        f"--{boundary}\r\nContent-Disposition: form-data; name=\"access_token\"\r\n\r\n{token}\r\n".encode(),
        (
            f"--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; "
            f"filename=\"{path.name}\"\r\nContent-Type: application/octet-stream\r\n\r\n"
        ).encode(),
        path.read_bytes(),
        f"\r\n--{boundary}--\r\n".encode(),
    ]
    json_api(
        f"/releases/{release_id}/attach_files",
        b"".join(parts),
        f"multipart/form-data; boundary={boundary}",
        timeout=UPLOAD_TIMEOUT,
    )


def attachment_names(release_id: int) -> set[str]:
    attachments = json_api(f"/releases/{release_id}/attach_files?per_page=100")
    if attachments is None:
        raise ValueError("Gitee release attachment listing is unavailable")
    names = {attachment["name"] for attachment in attachments}
    if len(names) != len(attachments) or len(names) >= 100:
        raise ValueError("Gitee release has ambiguous attachment names")
    return names


def upload_with_retry(path: Path, release_id: int, token: str, tag: str, record: dict) -> None:
    for attempt in range(1, UPLOAD_ATTEMPTS + 1):
        try:
            upload_file(path, release_id, token)
        except GiteeApiError as error:
            status = error.status
            detail = f"HTTP {status}"
            retryable = status in (408, 429) or 500 <= status < 600
            if not retryable and status != 409:
                raise ValueError(f"Gitee refused {path.name} on release {release_id} ({detail})") from None
        except (OSError, HTTPException, UnicodeError, json.JSONDecodeError) as error:
            # Request bodies contain the token. Log the class, not request or
            # exception details that could include the body.
            detail = type(error).__name__
            retryable = True
        else:
            reflect_file(tag, path.name, record)
            return

        # An error response or a lost connection can follow a committed POST.
        # Check the current attachment list before issuing another POST.
        time.sleep(2 ** attempt)
        try:
            names = attachment_names(release_id)
        except (OSError, HTTPException, ValueError) as error:
            raise ValueError(
                f"Gitee upload of {path.name} on release {release_id} failed ({detail}) "
                f"and its attachment could not be reconciled ({type(error).__name__})"
            ) from None
        if path.name in names:
            reflect_file(tag, path.name, record)
            return
        if not retryable or attempt == UPLOAD_ATTEMPTS:
            raise ValueError(
                f"Gitee upload of {path.name} on release {release_id} "
                f"failed after {attempt} attempt(s) ({detail})"
            )
        print(f"Retrying Gitee upload of {path.name} after {detail} ({attempt}/{UPLOAD_ATTEMPTS})")


def mirror(
    directory: Path, tag: str, revision: str, prerelease: bool, token: str,
    files: dict[str, dict], archives: list[str], manifest: str, signature: str, checksums: str,
) -> None:
    if not token or any(character.isspace() for character in token):
        raise ValueError("GITEE_TOKEN must be set for the Gitee release environment")
    eligible = [name for name in archives if files[name]["size"] <= ATTACHMENT_LIMIT]
    missing = sorted(set(archives) - set(eligible))
    if missing:
        print("Gitee attachment limit exceeded, download these on GitHub: " + ", ".join(missing))
    if not eligible:
        print("No platform archive fits the Gitee attachment limit")
        return
    verify_tag(tag, revision)
    endpoint = f"/releases/tags/{tag}"
    release = json_api(endpoint)
    if release is None:
        body = (
            f"Canonical release: https://github.com/Jacksonary/inkling/releases/tag/{tag}\n\n"
            "Download the available platform archives from the attachments below. "
            "The signed update manifest describes all GitHub archives.\n"
        )
        if missing:
            body += "\nGitHub only (Gitee attachment limit):\n" + "".join(f"- {name}\n" for name in missing)
        release = json_api(
            "/releases",
            json.dumps({
                "access_token": token, "tag_name": tag, "target_commitish": revision,
                "name": f"Inkling {tag}", "body": body, "prerelease": prerelease,
            }).encode(),
            "application/json",
        )
    if (
        release["tag_name"] != tag
        or release["target_commitish"] != revision
        or release["prerelease"] is not prerelease
    ):
        raise ValueError("Existing Gitee release does not match the reviewed tag, commit and channel")
    release_id = int(release["id"])
    names = attachment_names(release_id)
    if set(missing).intersection(names):
        raise ValueError("Gitee already contains archives excluded by the mirror size limit")
    # Refuse existing mismatches before making any uploads.
    state = eligible + [checksums, signature, manifest]
    for name in state:
        if name in names:
            reflect_file(tag, name, files[name])

    def ensure_file(name: str) -> None:
        if name not in names:
            upload_with_retry(directory / name, release_id, token, tag, files[name])

    for name in eligible:
        ensure_file(name)
    ensure_file(checksums)
    # An updater cannot discover an update until both the signature and the
    # original manifest are publicly readable. Publish the manifest last.
    verify_tag(tag, revision)
    ensure_file(signature)
    ensure_file(manifest)
    print("Verified Gitee mirror: " + ", ".join(eligible))
