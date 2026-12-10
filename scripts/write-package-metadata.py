#!/usr/bin/env python3
"""Write PACKAGE_METADATA.json for a staged Inkling package.

The metadata binds the distribution to its inputs and to the disclosure files:
the candidate source-manifest digest, the compiled release-profile marker, the
SHA-256 of THIRD_PARTY_NOTICES.txt and sbom.spdx.json, and the detached archive
checksum sidecar name. The archive itself cannot contain its final digest, so
the sidecar (``<archive>.sha256``) is the sound record for that value.

The epoch recorded in ``DISCLOSURE_MANIFEST.json`` is authoritative because the
committed Notices/SBOM were generated with it. An explicit
``--source-date-epoch`` that disagrees with that manifest is rejected; the
packaging archive timestamp may still use a different epoch.
"""

from __future__ import annotations

import argparse
import json
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

from dist_common import (  # noqa: E402
    compiled_profile_markers,
    package_metadata_path,
    sha256_file,
    source_date_epoch,
    source_manifest_sha256,
    write_canonical_json,
    generated_at,
)

SCHEMA = "inkling-package-metadata/v1"


def parse_args(argv: list[str] | None = None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--platform", required=True, choices=("linux", "macos", "windows"))
    parser.add_argument("--version", required=True)
    parser.add_argument("--root", required=True, type=Path)
    parser.add_argument("--binary", required=True, type=Path)
    parser.add_argument("--disclosure-dir", required=True, type=Path)
    parser.add_argument(
        "--disclosure-manifest",
        type=Path,
        help="DISCLOSURE_MANIFEST.json source (default: <disclosure-dir>/DISCLOSURE_MANIFEST.json)",
    )
    parser.add_argument("--archive-name", required=True)
    parser.add_argument("--output", type=Path)
    parser.add_argument("--source-date-epoch", type=int, default=None)
    return parser.parse_args(argv)


def main(argv: list[str] | None = None) -> int:
    args = parse_args(argv)
    root = args.root.resolve()
    output = (
        args.output
        if args.output is not None
        else args.disclosure_dir / "PACKAGE_METADATA.json"
    )
    try:
        notices = args.disclosure_dir / "THIRD_PARTY_NOTICES.txt"
        sbom = args.disclosure_dir / "sbom.spdx.json"
        disclosure_manifest = (
            args.disclosure_manifest
            if args.disclosure_manifest is not None
            else args.disclosure_dir / "DISCLOSURE_MANIFEST.json"
        )
        for path in (notices, sbom, disclosure_manifest):
            if not path.is_file():
                raise ValueError(f"disclosure file is missing: {path}")
        manifest = json.loads(disclosure_manifest.read_text(encoding="utf-8"))
        manifest_epoch = manifest.get("source_date_epoch")
        if manifest_epoch is not None and (
            not isinstance(manifest_epoch, int) or isinstance(manifest_epoch, bool)
        ):
            raise ValueError(
                f"{disclosure_manifest} has an invalid source_date_epoch: "
                f"{manifest_epoch!r}"
            )
        requested_epoch = (
            source_date_epoch(args.source_date_epoch)
            if args.source_date_epoch is not None
            else None
        )
        if (
            manifest_epoch is not None
            and requested_epoch is not None
            and requested_epoch != manifest_epoch
        ):
            raise ValueError(
                "SOURCE_DATE_EPOCH/"
                f"--source-date-epoch {requested_epoch} differs from the epoch recorded in "
                f"{disclosure_manifest} ({manifest_epoch}). The committed disclosure manifest "
                "is authoritative because its Notices/SBOM and DISCLOSURE_MANIFEST bytes are "
                "generated with that epoch; use the recorded epoch or unset SOURCE_DATE_EPOCH."
            )
        if manifest_epoch is not None:
            epoch = manifest_epoch
        elif requested_epoch is not None:
            epoch = requested_epoch
        else:
            epoch = source_date_epoch()
        markers = sorted(compiled_profile_markers(args.binary))
        if len(markers) != 1:
            raise ValueError(
                "expected exactly one compiled profile marker in the packaged binary, "
                f"found {len(markers)}: {markers!r}"
            )
        marker = markers[0]
        if "profile=release" not in marker:
            raise ValueError(f"packaged binary is not a release build: {marker!r}")
        component_count = manifest.get("component_count")
        license_text_count = manifest.get("license_text_count")
        if not isinstance(component_count, int) or component_count < 1:
            raise ValueError("DISCLOSURE_MANIFEST.json has no positive component_count")
        if not isinstance(license_text_count, int) or license_text_count < 1:
            raise ValueError("DISCLOSURE_MANIFEST.json has no positive license_text_count")
        metadata = {
            "schema": SCHEMA,
            "platform": args.platform,
            "version": args.version,
            "generated_at": generated_at(epoch),
            "source_date_epoch": epoch,
            "source_manifest_sha256": source_manifest_sha256(root),
            "profile_marker": marker,
            "component_count": component_count,
            "license_text_count": license_text_count,
            "disclosure_manifest_sha256": sha256_file(disclosure_manifest),
            "disclosure_directory": package_metadata_path(args.platform).rsplit("/", 1)[0] if "/" in package_metadata_path(args.platform) else ".",
            "disclosure_files": {
                "THIRD_PARTY_NOTICES.txt": sha256_file(notices),
                "sbom.spdx.json": sha256_file(sbom),
            },
            "archive": {
                "name": args.archive_name,
                "sha256_sidecar": args.archive_name + ".sha256",
            },
        }
        write_canonical_json(output, metadata)
    except (OSError, ValueError) as error:
        print(f"FAIL {error}", file=sys.stderr)
        return 1
    print(f"Wrote {output}")
    print(f"Source manifest SHA-256: {metadata['source_manifest_sha256']}")
    print(f"Profile marker: {metadata['profile_marker']}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
