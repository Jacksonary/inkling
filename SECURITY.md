# Security Policy

## Supported versions

Inkling is currently an alpha (`0.0.1-alpha`). Only the latest published release is supported with security fixes.

## Reporting a vulnerability

Please use **GitHub Security Advisories → Report a vulnerability** on the repository. Do not open a public issue for a vulnerability, and do not attach private notes, credentials, or personal data.

Include:

- Inkling version and platform;
- a minimal malicious input or reproduction steps;
- the observed impact;
- whether the issue requires opening a file, a workspace, a remote image URL, or an update.

Reports are handled on a best-effort basis. There is no bug bounty.

## Threat model

Inkling opens ordinary local files and may be given a malicious `.md` file. The main boundaries are:

- **Document parsing and rendering**: raw HTML is allowlisted and never executed; exported HTML uses a strict CSP.
- **Remote images**: only HTTPS is accepted; DNS is resolved once and pinned; private/loopback/link-local addresses and environment proxies are rejected; redirects are checked per hop; size and time limits apply.
- **Local paths**: workspace moves, image imports, and deletions reject symlinks, `..`, and paths outside the workspace; writes use no-clobber and rollback.
- **Updates**: the update manifest is verified with minisign before parsing; the downloaded archive is checked against the signed SHA-256. macOS in-app installation additionally requires a notarized Developer ID signature.
- **Signing**: public builds may be unsigned or ad-hoc. Verify the SHA-256 sidecar and only download from the official Releases pages.

Out of scope: an attacker who can already modify the installed application, the repository, or the CI checkout; physical access; and third-party dependencies' own vulnerabilities that are not reachable through Inkling's inputs.
