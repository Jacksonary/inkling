# Root project license decision

Status: **OWNER DECISION REQUIRED**. No license has been selected for the
Inkling root project, and the distribution tooling does not choose one on the
owner's behalf.

## Recorded facts

- `Cargo.toml` has no `[package] license` or `license-file` field.
- The repository contains no root `LICENSE`, `COPYING`, or equivalent file.
- `third_party/THIRD_PARTY_NOTICES.txt` therefore prints
  `ROOT PROJECT LICENSE: OWNER DECISION REQUIRED`, and `sbom.spdx.json`
  records the root `inkling` package as `licenseDeclared: NOASSERTION`.
- Third-party components keep the licenses declared by their own manifests
  and shipped license texts; this decision applies only to the root project.
- The project-owned files under `assets/` have no separate third-party
  license file. Their notices and SBOM records stay `NOASSERTION` until the
  owner confirms ownership and authorization.

## What the owner must decide

1. Choose the license (or a proprietary/no-public-license posture) for the
   root project.
2. Add the authoritative license text and the matching `license` /
   `license-file` metadata to `Cargo.toml`, or record a deliberate
   `NOASSERTION` posture.
3. Regenerate the disclosures so the notices, SBOM, and disclosure manifest
   agree with that decision:

   ```sh
   python3 -I scripts/generate-third-party-notices.py --root . --check
   ```

Until those steps happen, every package remains explicitly unlicensed for the
root project; nothing in this repository should be read as granting a root
project license.
