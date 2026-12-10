# Privacy

Inkling is a local-first editor. It does not include telemetry, analytics, advertising, or crash upload.

## Local data

- Notes are ordinary files on disk; Inkling does not upload them.
- Session, preferences, recovery snapshots, and logs live in the application data directory. `INKLING_DATA_DIR` overrides it. On Unix the data directory and its `logs` subdirectory are created with mode `0700`, and log files with mode `0600`.
- Logs are local (`<data dir>/logs/inkling.log`) and contain timestamps, severity, lifecycle events, and error metadata. Messages may include absolute workspace or note file paths (for example, a session path that could not be restored); they do not include note bodies. Inkling does not intentionally log document text.

## Network requests

Inkling makes network requests only for:

- **Remote images** referenced by a document: HTTPS only, public addresses only, 32 MiB / 15 s / 4 redirect limits.
- **Update checks**: GitHub first, Gitee as fallback. The request includes the app version in the User-Agent.
- **Update downloads**: from the source of the signed manifest, with SHA-256 verification.

HTML/PDF export and printing work offline. Opening a document does not otherwise contact a server.

## Third parties

The project uses open-source dependencies listed in [third_party/THIRD_PARTY_NOTICES.txt](third_party/THIRD_PARTY_NOTICES.txt) and [third_party/sbom.spdx.json](third_party/sbom.spdx.json). Their licenses and provenance are disclosed there.

## Contact

For privacy questions, open a GitHub issue. For security reports, use [SECURITY.md](SECURITY.md).
