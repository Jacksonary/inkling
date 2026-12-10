# Root project license decision

Status: **DECIDED — Apache-2.0** (2026-12-07). Copyright holder: `jacksonary`.

The Inkling root project is licensed under the Apache License, Version 2.0.

## Recorded facts

- `Cargo.toml` declares `license = "Apache-2.0"` in `[package]`.
- `LICENSE` contains the unmodified official Apache-2.0 license text.
- `NOTICE` records the product name and `Copyright 2026 jacksonary`.
- Copyright holders are never free text in `LICENSE`: for a non-Apache simple
  license (`MIT`, `MPL-2.0`, `Zlib`, `LGPL-2.1-or-later`) the root `NOTICE`
  is required, and every `Copyright` line in `LICENSE` must match a NOTICE
  `Copyright` line.
- `third_party/THIRD_PARTY_NOTICES.txt` prints
  `ROOT PROJECT LICENSE: Apache-2.0`, and `sbom.spdx.json` records the root
  `inkling` package as `licenseDeclared: Apache-2.0` with the NOTICE copyright
  line.
- The shared validator in `scripts/dist_common.py` (used by both
  `generate-third-party-notices.py` and `release-metadata.py`) requires the root
  `LICENSE` file whenever `Cargo.toml` declares a project license. Generation
  fails closed if `LICENSE` is missing or empty (a leading UTF-8 BOM is ignored
  only for the empty check; for the Apache-2.0 whole-file hash a BOM still
  changes the digest, while the simple-license body comparison drops it).
- SPDX tokens are normalized before matching: a trailing `+` is dropped,
  parentheses are stripped, and known identifiers are compared
  case-insensitively (`Apache-2.0+`, `apache-2.0`, `(Apache-2.0)` all match).
  When the declared expression contains `Apache-2.0`, the CRLF-normalized text
  must hash to an accepted official Apache-2.0 SHA-256 (apache.org
  `cfc7749b…` or SPDX `074e6e32…`); a substring check is not sufficient.
- A simple project license with a checked-in canonical text (`MIT`,
  `MPL-2.0`, `Zlib`, `LGPL-2.1-or-later`) is compared by a **position-aware,
  word-sequence** license body rather than by the whole file: the candidate
  `LICENSE` and the canonical text are split into non-empty lines with
  whitespace collapsed, the allowed attribution regions are removed, and the
  remaining body is compared as a whitespace-delimited word sequence. The same
  wording re-wrapped over different lines still matches; extra, missing, or
  rewritten words fail closed. Only two regions may differ:
  - a contiguous copyright/notice block at the very top, before the first
    canonical line;
  - the canonical MIT placeholder `Copyright (c) <year> <copyright holders>`,
    replaced in place by a copyright attribution block (its first line must be
    a `Copyright` line); a few common MIT title spellings (`The MIT License`,
    `The MIT License (MIT)`, …) are also normalized.

  The tolerated attribution syntax is:
  - `Copyright <year(s)> <holder>`, where an optional `(c)` or `©` may precede
    the year. For these non-Apache simple licenses the holder is **not free
    text**: the repository root `NOTICE` must exist and declare at least one
    `Copyright` line, and every `Copyright` line in the two regions above must
    match a NOTICE Copyright line after normalization. Normalization folds
    case and whitespace, drops the optional `(c)`/`©`, and treats comma,
    hyphen, en/em dash, and `and` year separators as equivalent, so
    `Copyright (C) 1991, 1999 Acme` and `Copyright 1991-1999 Acme` match. The
    holder text itself must match word for word; extra, missing, or reworded
    holder words fail closed. Multi-holder projects must list every holder as
    its own `Copyright` line in both files; bare holder continuation lines are
    not accepted in this NOTICE-bound mode. Common legal spellings
    are accepted when both files agree: comma-separated FSF years,
    `Acme, Inc.`, e-mail addresses, quoted names, and
    `The Regents of the University of California`.
  - `All rights reserved.` must be exactly that line (case-insensitive).
  - `SPDX-License-Identifier: <known-id>` must be exactly that line, with a
    known identifier and no additional text.

  A `Copyright` line that is not declared in `NOTICE` is never consumed as an
  exception; it fails generation. **Only the leading notice block and the MIT
  placeholder position may differ; every other position in the body must match
  the canonical word sequence.** A `Copyright`-prefixed line inserted into or
  appended after the body is a hard failure. Rewritten license wording also
  fails closed. Apache-2.0 does not use this comparison and still requires the
  whole file to match an accepted official SHA-256 (see above).
- An unknown simple identifier (`BSD-3-Clause`, `Unlicense`, `LicenseRef-*`,
  and so on) has no canonical text to compare against. Generation does not
  fail, but the notice/SBOM note records that the license id is not in the
  canonical set and that its text was not independently verified.
- Compound expressions (for example `MIT OR Apache-2.0`, `MIT AND Zlib`,
  `MIT/Apache-2.0`, or `Apache-2.0 WITH LLVM-exception`) are reported as a
  project-wide declaration instead, and the note names every license text that
  was not verified (for example `LLVM-exception`). The note describes the
  operator: AND means all listed licenses apply, while OR or a slash means the
  listed licenses are alternatives.
- An expression that yields several tokens but no recognized AND/OR/WITH
  operator (for example `MIT, Zlib`, `MIT Zlib`, or `MIT XOR Zlib`) is reported
  as unparsed (“expression could not be parsed; license texts not independently
  verified”) instead of being silently accepted as a simple identifier.
- The canonical texts under `scripts/license-texts/` are byte-exact copies of
  the SPDX `license-list-data` v3.27.0 files (LF, UTF-8, no BOM).
  `SOURCES.json` records the SHA-256 and upstream URL for each; the same
  digests are pinned in `dist_common.CANONICAL_LICENSE_SHA256` and cross-checked
  by the offline tests. The SPDX Apache-2.0 copy is `074e6e32…`, so the
  accepted-hash set is unchanged.
- A `license-file` declared in `Cargo.toml` must be a relative path inside the
  repository that names a non-empty regular file; absolute paths, Windows
  drive paths (including drive-relative `C:foo`), `..` components, missing
  files, and empty files fail generation.
- The NOTICE copyright line is only cited when a readable Copyright line
  exists; a missing `NOTICE` records NOASSERTION instead of claiming
  attribution that is not present. The packagers copy the repository's root
  `LICENSE` and `NOTICE`; only a `license-file` that is exactly one of those
  root files is called "shipped with this package". Any other `license-file`
  path is reported as declared in `Cargo.toml` and explicitly not shipped,
  with the notice pointing at the packaged `LICENSE`/`NOTICE` instead. When a
  project license is declared together with `license-file`, the SBOM license
  fields stay the declared license and `license-file` is only additional
  information. The shipped notice/SBOM never reference this repository-only
  `docs/` decision record, because `docs/` is not part of the distributed
  package.
- Third-party components keep the licenses declared by their own manifests
  and shipped license texts; this decision applies only to the root project.
- The project-owned files under `assets/` carry no separate third-party
  license file. Their notices and SBOM records stay `NOASSERTION` because the
  Apache-2.0 project license is not a third-party license statement for those
  files.

## Regenerating the disclosures

After changing dependencies, bundled assets, or the root license, regenerate
and verify the committed disclosures:

```sh
python3 scripts/generate-third-party-notices.py --root .
python3 scripts/generate-third-party-notices.py --root . --check
```

The generated notices, SBOM, and disclosure manifest must agree with
`Cargo.toml`, `LICENSE`, and `NOTICE`. Package verification fails if the root
package license in the SBOM differs from the license declared in `Cargo.toml`.
