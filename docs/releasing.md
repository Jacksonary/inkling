# Inkling releases

## Versions and update channels

Set the full version in `Cargo.toml` and refresh `Cargo.lock`. The release tag is the same version with a leading `v`. The workflow builds the reviewed default branch commit named by that tag.

| Cargo version | Tag | GitHub release |
| --- | --- | --- |
| `1.2.3` | `v1.2.3` | Stable, eligible to become Latest |
| `1.2.3-alpha.1` | `v1.2.3-alpha.1` | Prerelease |
| `1.2.3-beta.1` | `v1.2.3-beta.1` | Prerelease |
| `1.2.3-rc.1` | `v1.2.3-rc.1` | Prerelease |

Additional dot separated SemVer identifiers work after `alpha`, `beta` or `rc`. Use a new version for every public build. Stable releases take precedence over prereleases of the same version. Publishing a stable maintenance release for an older line leaves a newer stable release as Latest. Release versions containing `+` build metadata are rejected.

The installed version determines which updates Inkling can receive. Stable builds receive stable releases. Beta and release candidates can also receive beta and release candidate builds. Alpha builds can receive any supported release. Inkling only offers versions newer than the installed build.

In Settings under Software Updates, use the refresh icon next to the version to check now or choose whether Inkling checks automatically. The About section at the end of Settings links to the GitHub repository (primary), the Gitee mirror (secondary), and the `LICENSE` on GitHub.

## Repository configuration

The only required repository secret is the existing shared `TAURI_SIGNING_PRIVATE_KEY`. Set `TAURI_SIGNING_PRIVATE_KEY_PASSWORD` if the key requires a password. Set `GITEE_TOKEN` for automatic Gitee mirroring.

Use tag rules to restrict creation of `v*` tags to release maintainers and prevent moving or deleting them. You can also protect the named release environments with reviewers and deployment tag rules and store the same secrets there instead. The project is licensed under `Apache-2.0`; see `LICENSE` and `NOTICE`, and review distribution rights before tagging.

| Environment | Secrets | Optional variables |
| --- | --- | --- |
| `release-macos` | Optional complete Apple signing and notarization group | `INKLING_MACOS_SIGN_IDENTITY`, `INKLING_MACOS_TEAM_ID`, `INKLING_MACOS_BUILD_NUMBER` |
| `release-linux` | None | None |
| `release-windows` | Optional complete Windows signing group | `INKLING_WINDOWS_EXPECTED_THUMBPRINT` |
| `release-signing` | `TAURI_SIGNING_PRIVATE_KEY`, `TAURI_SIGNING_PRIVATE_KEY_PASSWORD` if the key requires it | None |
| `release` | GitHub supplies the workflow token | None |
| `release-gitee` | Optional `GITEE_TOKEN` | None |

- The default macOS package uses an ad-hoc signature. Optional Developer ID signing and notarization require `APPLE_CERTIFICATE_BASE64` (a PKCS#12 with its private key), `APPLE_CERTIFICATE_PASSWORD`, `APPLE_NOTARY_KEY_BASE64` (the App Store Connect team API private key), `APPLE_NOTARY_KEY_ID`, and `APPLE_NOTARY_ISSUER`. The CI imports one valid Developer ID Application identity and derives its fingerprint and Team ID. Optional `INKLING_MACOS_SIGN_IDENTITY` and `INKLING_MACOS_TEAM_ID` must match it. The checker verifies the Team ID and stapled ticket. The default numeric bundle build version is `1`. Set a monotonically increasing `INKLING_MACOS_BUILD_NUMBER` with one to three numeric components when needed.
- The default Windows ZIP carries an unsigned executable. Optional Authenticode signing uses `WINDOWS_CERTIFICATE_BASE64` and `WINDOWS_CERTIFICATE_PASSWORD` to import one signing identity. Optional `INKLING_WINDOWS_EXPECTED_THUMBPRINT` must match its certificate fingerprint. The checker verifies the Authenticode signature and fingerprint. Certificate providers that keep signing keys in hardware or a managed signing service need their own runner signing integration.
- Use the existing shared updater private key in `release-signing`. The repository holds its public half in `assets/update-public-key.txt`. The shared signing credential covers update manifests. Apple and Windows publisher credentials authenticate the executable on their respective platforms.

Partial native signing configuration or failed signing stops publication. If all native signing settings are absent, the workflow verifies the default packages and still signs the complete updater manifest.

## Build and promotion

Before tagging, confirm all of the following:

- Bump the full version in `Cargo.toml` and refresh `Cargo.lock`; do not reuse a version that was already published.
- Confirm the new tag is unused, both locally and on the remote (`git tag --list 'v*'` and `git ls-remote --tags origin 'refs/tags/v*'`).
- Run the regular CI on the exact release commit.

The release tag must match the bumped `Cargo.toml` version exactly with a leading `v`; `prepare-release.py tag` rejects a mismatch. Check the version locally with:

```sh
python3 scripts/prepare-release.py tag --tag v1.2.3-beta.1
```

After changing dependencies or bundled assets, refresh the notices and SBOM with `python3 scripts/generate-third-party-notices.py` and commit the resulting disclosure changes before tagging. The packaging scripts run the generator with `--check` and also include the repository `LICENSE`/`NOTICE`; `check-ci-package.py` validates the archive bytes against the `PACKAGE_METADATA.json` digests and anchors the notices/SBOM to the committed repository `third_party/` copies. It never reruns Cargo, regenerates disclosures, or independently verifies `Cargo.lock` checksums.

The root `LICENSE` and the Settings → About link to it (`https://github.com/Jacksonary/inkling/blob/main/LICENSE`) must reach `main` in the same merge batch. The link only resolves once both are present on `main`; if one lands without the other, About → License returns 404. As a release smoke check, open Settings → About → License from a build of the release commit and confirm the GitHub page resolves before tagging.

A matching tag pushed by a release maintainer starts [native-release](../.github/workflows/native-release.yml). Three native runners test and build locked dependencies, package the exact tested commit and check the final archives. The staging job requires successful native metadata and CLI checks, identical revision and build identity, and a single source tree hash for all three packages. It also checks the Apple and Windows signing results. Because `native-build`'s `push` trigger has no tag filter, the same tag push also starts an ordinary `native-build` run in parallel; that run produces trial artifacts only and never signs or publishes. `native-release`'s `validate` job also runs for a supported mirror-only `workflow_dispatch`, but `safety-gates` and all packaging/publication jobs run only on tag pushes.

The release contains:

- `Inkling-VERSION-macos-arm64.zip`
- `Inkling-VERSION-linux-x86_64.tar.gz`
- `Inkling-VERSION-windows-x64.zip`
- `SHA256SUMS.txt`
- `inkling-update.json` and its detached `inkling-update.json.sig`

The signed manifest binds the product, version, filenames, byte lengths and SHA-256 digests of the three exact archives. The workflow verifies its signature with the public key in the app before promotion. Automatic checks use the official GitHub repository. The app verifies the signed manifest and the downloaded archive.

On macOS, **Install and Restart** is available for a writable, user owned Developer ID installation at `/Applications/Inkling.app` or `~/Applications/Inkling.app`. After you confirm, Inkling follows its normal quit process to protect open documents. The installer verifies the publisher and notarization, waits for Inkling to exit, and atomically swaps in the new app on the same volume while retaining the previous copy. **Show in Finder** reveals the verified ZIP for manual installation.

On Linux, quit Inkling and run `install.sh` from the extracted, verified archive. On Windows, quit Inkling and open `inkling.exe` from the extracted, verified ZIP.

The final job creates a draft only after it has verified the complete signed asset set. It checks uploaded names, sizes and GitHub's SHA-256 digests, then publishes the release with the matching stable or prerelease flag. Publication is idempotent: a rerun that finds an existing draft for the tag reuses it, replaces every asset with the verified bytes, and promotes it; a rerun that finds an already published release verifies its remote assets against the same local digests and exits as a no-op when they match (failing loudly when they do not). For a stable release the no-op path also rechecks `/releases/latest`, so a rerun cannot leave the Latest pointer stale. There is no need to delete a partial draft before retrying. Because uploaded artifact names include the workflow attempt number, use **Re-run all jobs** rather than re-running only the failed job; a partial rerun cannot download packages or signed assets uploaded by an earlier attempt.

Ordinary [native-build CI](../.github/workflows/native-build.yml) produces downloadable test artifacts with local package signing defaults and update checks disabled. Its `push` trigger has no tag filter, so a release tag starts it alongside `native-release`; that parallel run only produces trial artifacts. To validate a build or runner-image change without cutting a tag, use **Actions → native-build → Run workflow** (`workflow_dispatch`); select `desktop_smoke` only when the optional macOS or Windows desktop check is needed.

## Optional Gitee mirror

GitHub is the canonical source. Inkling checks GitHub first and checks Gitee if GitHub fails. Download starts with the source of the verified manifest and retries the other source on failure. Either source must pass the same signature and archive hash checks.

The mirror currently has no mirrored platform archives; its Gitee release entry carries only Gitee's source archives. Set a repository or `release-gitee` environment secret named `GITEE_TOKEN` with attachment publishing access to `weiguoliu/inkling`. The mirror runs when the token is configured. The destination must already contain the exact tag and commit from GitHub. The mirror job verifies that tag and publishes attachments after GitHub succeeds.

Gitee limits individual attachments to about 30 MiB. The mirror copies each eligible platform archive byte for byte and lists larger archives as GitHub only. After verifying the reflected archive downloads, it adds the original detached signature and manifest. If no platform archive fits, it skips the Gitee release. If the current platform has no mirrored archive, its download needs GitHub.

To recover a partial mirror, open **Actions → native-release → Run workflow**, select the default branch, keep `mirror_only` enabled, and enter the already published tag in `release_tag`. The job uses the branch's current mirror code and copies the verified assets from that GitHub release. The tag must match its own Cargo version and point to a commit already on the default branch. The job verifies existing Gitee attachments and uploads only missing ones. A conflicting attachment or tag requires maintainer review. `mirror_only=false`, or running from a branch other than the default branch, is not a supported manual dispatch: no downstream job can run, so `reject-unsupported-dispatch` fails the run explicitly instead of reporting an all-skipped success.

## Credentials and recovery

Rotate native publisher credentials in their protected environments together with the corresponding identity or fingerprint. Keep the same Apple Team ID when replacing an expiring Developer ID certificate so existing eligible installations can update in place.

The updater verification key is shared with the Super projects and Nuncio. Coordinate any rotation across those projects. While the old key is still trusted, publish a transition build that contains the new public key and verify that currently installed versions can receive it. Use the new key to sign subsequent releases. An older build that missed the transition needs a manual installation from the verified release page. If the shared private key is suspected to be compromised, disable signing, remove signed manifests from both release sources, revoke access to the key, and distribute a clean build with a new public key through a trusted manual channel.
