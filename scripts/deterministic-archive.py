#!/usr/bin/env python3
"""Create a deterministic tar.gz or ZIP for an Inkling package directory.

Archive members are sorted by their POSIX archive name. mtime comes from
SOURCE_DATE_EPOCH (fixed default 1980-01-01T00:00:00Z), owners are zeroed, and
modes are normalised to 0755 for directories/executables and 0644 otherwise.
gzip is written with an explicit mtime and no original filename. The sibling
``<archive>.sha256`` sidecar records the final archive digest; an archive
cannot contain its own final digest, so the sidecar is the sound detached
record.

ZIP members also use a fixed DOS timestamp and Unix mode bits. Deflate output
is bit-identical on the same zlib implementation; a different zlib build is a
recorded residual risk for cross-host ZIP reproducibility, not for the Linux
tar.gz gate exercised locally.
"""

from __future__ import annotations

import argparse
import gzip
import io
import stat
import sys
import tarfile
import time
import zipfile
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

from dist_common import (  # noqa: E402
    normalized_members,
    sha256_file,
    source_date_epoch,
    write_archive_sidecar,
)


def zip_timestamp(epoch: int) -> tuple[int, int, int, int, int, int]:
    """DOS timestamps cannot represent dates before 1980-01-01."""
    fields = time.gmtime(max(epoch, 315_532_800))
    return (fields.tm_year, fields.tm_mon, fields.tm_mday, fields.tm_hour, fields.tm_min, fields.tm_sec)


def write_tar_gz(source: Path, prefix: str, output: Path, epoch: int) -> None:
    raw = io.BytesIO()
    with tarfile.open(fileobj=raw, mode="w", format=tarfile.USTAR_FORMAT) as bundle:
        for name, path, mode in normalized_members(source, prefix):
            info = tarfile.TarInfo(name)
            info.mtime = epoch
            info.uid = 0
            info.gid = 0
            info.uname = ""
            info.gname = ""
            info.mode = mode
            if path is None:
                info.type = tarfile.DIRTYPE
                info.size = 0
                bundle.addfile(info)
            else:
                info.type = tarfile.REGTYPE
                info.size = path.stat().st_size
                with path.open("rb") as source_file:
                    bundle.addfile(info, source_file)
    output.parent.mkdir(parents=True, exist_ok=True)
    with output.open("wb") as destination:
        with gzip.GzipFile(
            filename="",
            mode="wb",
            fileobj=destination,
            compresslevel=9,
            mtime=epoch,
        ) as compressed:
            compressed.write(raw.getvalue())


def write_zip(source: Path, prefix: str, output: Path, epoch: int) -> None:
    timestamp = zip_timestamp(epoch)
    output.parent.mkdir(parents=True, exist_ok=True)
    with zipfile.ZipFile(
        output,
        mode="w",
        compression=zipfile.ZIP_DEFLATED,
        compresslevel=9,
    ) as bundle:
        for name, path, mode in normalized_members(source, prefix):
            directory = path is None
            info = zipfile.ZipInfo(name + "/" if directory else name, timestamp)
            info.create_system = 3  # Unix, so external_attr carries the mode.
            file_type = stat.S_IFDIR if directory else stat.S_IFREG
            info.external_attr = (file_type | mode) << 16
            info.compress_type = zipfile.ZIP_STORED if directory else zipfile.ZIP_DEFLATED
            info.extra = b""
            if directory:
                bundle.writestr(info, b"")
            else:
                bundle.writestr(info, path.read_bytes())


def parse_args(argv: list[str] | None = None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("format", choices=("tar-gz", "zip"))
    parser.add_argument("--source", required=True, type=Path, help="directory to archive")
    parser.add_argument("--prefix", required=True, help="top-level archive directory name")
    parser.add_argument("--output", required=True, type=Path, help="archive file to create")
    parser.add_argument(
        "--source-date-epoch",
        type=int,
        default=None,
        help="fixed mtime; defaults to SOURCE_DATE_EPOCH or 1980-01-01T00:00:00Z",
    )
    return parser.parse_args(argv)


def main(argv: list[str] | None = None) -> int:
    args = parse_args(argv)
    try:
        epoch = (
            source_date_epoch(args.source_date_epoch)
            if args.source_date_epoch is not None
            else source_date_epoch()
        )
        if not args.source.is_dir():
            raise ValueError(f"source directory does not exist: {args.source}")
        if args.output.exists():
            args.output.unlink()
        if args.format == "tar-gz":
            write_tar_gz(args.source, args.prefix, args.output, epoch)
        else:
            write_zip(args.source, args.prefix, args.output, epoch)
    except (OSError, ValueError, tarfile.TarError) as error:
        print(f"FAIL {error}", file=sys.stderr)
        return 1
    digest = sha256_file(args.output)
    sidecar = write_archive_sidecar(args.output, digest)
    print(f"Archive:   {args.output}")
    print(f"Sidecar:   {sidecar}")
    print(f"mtime:     {epoch}")
    print(f"SHA-256:   {digest}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
