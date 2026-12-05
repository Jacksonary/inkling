use super::*;
use std::fs;

const FIXTURE_KEY: &str = include_str!("fixtures/test-public-key.txt");
const INKLING_MANIFEST: &[u8] = include_bytes!("fixtures/inkling.json");
const INKLING_SIGNATURE: &[u8] = include_bytes!("fixtures/inkling.json.sig");
const NUNCIO_MANIFEST: &[u8] = include_bytes!("fixtures/nuncio.json");
const NUNCIO_SIGNATURE: &[u8] = include_bytes!("fixtures/nuncio.json.sig");
const PACKAGE: &[u8] = b"Inkling test package\n";

fn release(tag_name: &str, prerelease: bool) -> Release {
    Release {
        tag_name: tag_name.to_owned(),
        draft: false,
        prerelease,
    }
}

fn verified_update() -> AvailableUpdate {
    verify_manifest(
        INKLING_MANIFEST,
        INKLING_SIGNATURE,
        FIXTURE_KEY,
        Version::parse("1.2.3-beta.2").unwrap(),
        Target::LinuxX86_64,
    )
    .unwrap()
}

#[test]
fn selects_highest_eligible_semver_without_downgrade() {
    let releases = || {
        vec![
            release("v1.2.0", false),
            release("v1.4.0-alpha.1", true),
            release("v1.3.0-beta.2", true),
            release("v1.3.0-beta.10", true),
            release("v1.3.0-rc.1", true),
            Release {
                draft: true,
                ..release("v9.0.0", false)
            },
            release("2.0.0", false),
            release("v2.00.0", false),
            release("v2.0.0-dev.1", true),
            release("v2.0.0+build", false),
            release("v2.0.0-beta.1", false),
            release("v2.0.0", true),
        ]
    };
    let current = Version::parse("1.1.0").unwrap();
    for (channel, expected) in [
        (Channel::Stable, "1.2.0"),
        (Channel::Beta, "1.3.0-rc.1"),
        (Channel::Alpha, "1.4.0-alpha.1"),
    ] {
        let expected = Version::parse(expected).unwrap();
        assert_eq!(
            select_release(releases(), &current, channel),
            Some(expected)
        );
    }
    let current = Version::parse("1.3.0-beta.10").unwrap();
    assert_eq!(Channel::for_version(&current), Channel::Beta);
    assert!(select_release(releases(), &current, Channel::Stable).is_none());
    assert!(
        select_release(
            vec![
                release("v1.3.0-beta.2", true),
                release("v1.3.0-beta.10", true)
            ],
            &current,
            Channel::Beta
        )
        .is_none()
    );
    assert_eq!(
        select_release(vec![release("v1.3.0", false)], &current, Channel::Stable),
        Some(Version::new(1, 3, 0))
    );
}

#[test]
fn accepts_tauri_signature_and_canonical_artifact() {
    let update = verified_update();
    assert_eq!(update.version().to_string(), "1.2.3-beta.2");
    assert_eq!(
        update.release_url(),
        "https://github.com/Jacksonary/inkling/releases/tag/v1.2.3-beta.2"
    );
    assert_eq!(
        update.artifact.file,
        "Inkling-1.2.3-beta.2-linux-x86_64.tar.gz"
    );
    assert_eq!(update.artifact.size, PACKAGE.len() as u64);

    // The test key verifies the fixtures only. The real key is public.
    PublicKey::decode(&unwrap_minisign(PUBLIC_KEY.as_bytes()).unwrap()).unwrap();
    assert!(matches!(
        verify_manifest(
            INKLING_MANIFEST,
            INKLING_SIGNATURE,
            PUBLIC_KEY,
            update.version,
            Target::LinuxX86_64
        ),
        Err(UpdateError::InvalidSignature)
    ));
}

#[test]
fn rejects_forged_bytes_before_parsing_the_manifest() {
    let version = Version::parse("1.2.3-beta.2").unwrap();
    for invalid in [
        b"not JSON".as_slice(),
        &INKLING_MANIFEST[..INKLING_MANIFEST.len() - 1],
    ] {
        assert!(matches!(
            verify_manifest(
                invalid,
                INKLING_SIGNATURE,
                FIXTURE_KEY,
                version.clone(),
                Target::MacosArm64
            ),
            Err(UpdateError::InvalidSignature)
        ));
    }
    assert!(matches!(
        verify_manifest(
            INKLING_MANIFEST,
            NUNCIO_SIGNATURE,
            FIXTURE_KEY,
            version,
            Target::MacosArm64
        ),
        Err(UpdateError::InvalidSignature)
    ));
}

#[test]
fn rejects_correctly_signed_manifest_for_another_product_or_version() {
    let target = Target::WindowsX64;
    assert!(matches!(
        verify_manifest(
            NUNCIO_MANIFEST,
            NUNCIO_SIGNATURE,
            FIXTURE_KEY,
            Version::parse("1.2.3-beta.2").unwrap(),
            target
        ),
        Err(UpdateError::InvalidManifest)
    ));
    assert!(matches!(
        verify_manifest(
            INKLING_MANIFEST,
            INKLING_SIGNATURE,
            FIXTURE_KEY,
            Version::parse("1.2.3-beta.3").unwrap(),
            target
        ),
        Err(UpdateError::InvalidManifest)
    ));
}

#[test]
fn publishes_only_a_complete_and_matching_package_without_replacement() {
    let update = verified_update();
    let directory = tempfile::tempdir().unwrap();
    let mut longer = PACKAGE.to_vec();
    longer.push(b'!');
    let mut tampered = PACKAGE.to_vec();
    tampered[0] = b'i';
    for bad in [&PACKAGE[..1], &longer, &tampered] {
        assert!(matches!(
            persist_artifact(&update, directory.path(), bad),
            Err(UpdateError::InvalidArtifact)
        ));
        assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 0);
    }

    let destination = directory.path().join(&update.artifact.file);
    fs::write(&destination, b"existing file").unwrap();
    assert!(matches!(
        persist_artifact(&update, directory.path(), PACKAGE),
        Err(UpdateError::DestinationExists)
    ));
    assert_eq!(fs::read(&destination).unwrap(), b"existing file");
    assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 1);
    fs::remove_file(&destination).unwrap();
    assert_eq!(
        persist_artifact(&update, directory.path(), PACKAGE).unwrap(),
        destination
    );
    assert_eq!(fs::read(destination).unwrap(), PACKAGE);
    assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 1);
}

#[test]
fn permits_only_https_github_release_storage_redirects() {
    let from = Source::Github.release_asset(&Version::new(1, 2, 3), MANIFEST);
    for host in [
        "release-assets.githubusercontent.com",
        "objects.githubusercontent.com",
    ] {
        let next = format!("https://{host}/github-production-release-asset/1/asset-id?se=2026");
        assert_eq!(
            redirect_asset(Source::Github, &from, &next)
                .unwrap()
                .as_str(),
            next
        );
    }
    for url in [
        "http://release-assets.githubusercontent.com/github-production-release-asset/1/asset-id",
        "https://release-assets.githubusercontent.com:8443/github-production-release-asset/1/asset-id",
        "https://release-assets.githubusercontent.com.evil.example/github-production-release-asset/1/asset-id",
        "https://user@release-assets.githubusercontent.com/github-production-release-asset/1/asset-id",
        "https://release-assets.githubusercontent.com/unrelated-path",
        "https://github.com/Someone/else/releases/download/v1.2.3/pack",
        "file:///tmp/package",
    ] {
        assert!(matches!(
            redirect_asset(Source::Github, &from, url),
            Err(UpdateError::InvalidResponse)
        ));
    }
}

#[test]
fn gitee_redirects_keep_the_repository_and_exact_filename() {
    let from = Source::Gitee.release_asset(&Version::new(1, 2, 3), MANIFEST);
    let attachment = redirect_asset(
        Source::Gitee,
        &from,
        "/weiguoliu/inkling/attach_files/3915728/download/inkling-update.json",
    )
    .unwrap();
    let download = "https://foruda.gitee.com/attach_file/1796113579257129479/inkling-update.json?download=1&expires=123";
    assert_eq!(
        redirect_asset(Source::Gitee, &attachment, download)
            .unwrap()
            .as_str(),
        download
    );
    for (from, url) in [
        (
            &from,
            "/someone/inkling/attach_files/3915728/download/inkling-update.json",
        ),
        (
            &from,
            "/weiguoliu/inkling/attach_files/3915728/download/inkling-update.json.sig",
        ),
        (
            &from,
            "/weiguoliu/inkling/attach_files/3915728/download/inkling-update.json?redirect=1",
        ),
        (
            &from,
            "https://foruda.gitee.com/attach_file/123/inkling-update.json",
        ),
        (
            &attachment,
            "https://foruda.gitee.com/attach_file/no-id/inkling-update.json",
        ),
        (
            &attachment,
            "https://foruda.gitee.com/attach_file/123/inkling-update.json.sig",
        ),
        (
            &attachment,
            "https://foruda.gitee.com.evil.test/attach_file/123/inkling-update.json",
        ),
    ] {
        assert!(matches!(
            redirect_asset(Source::Gitee, from, url),
            Err(UpdateError::InvalidResponse)
        ));
    }
}

fn ok_response(body: &[u8]) -> Result<ureq::Response, UpdateError> {
    Ok(ureq::Response::new(200, "OK", std::str::from_utf8(body).unwrap()).unwrap())
}

fn release_response(source: Source) -> Result<ureq::Response, UpdateError> {
    match source {
        Source::Github => {
            ok_response(br#"[{"tag_name":"v1.2.3-beta.2","draft":false,"prerelease":true}]"#)
        }
        Source::Gitee => ok_response(br#"[{"tag_name":"v1.2.3-beta.2","prerelease":true}]"#),
    }
}

#[test]
fn healthy_github_checks_do_not_access_the_mirror() {
    for newer in [false, true] {
        let mut calls = 0;
        let result = check_with(
            Channel::Beta,
            Target::LinuxX86_64,
            &Version::new(1, 1, 0),
            FIXTURE_KEY,
            |url, _, _, source| {
                calls += 1;
                match source {
                    None => {
                        assert_eq!(url, Source::Github.release_list(1));
                        if newer {
                            release_response(Source::Github)
                        } else {
                            ok_response(b"[]")
                        }
                    }
                    Some(Source::Github) => match url.path_segments().unwrap().next_back() {
                        Some(MANIFEST) => ok_response(INKLING_MANIFEST),
                        Some(SIGNATURE) => ok_response(INKLING_SIGNATURE),
                        other => panic!("unexpected asset {other:?}"),
                    },
                    other => panic!("unexpected source {other:?}"),
                }
            },
        )
        .unwrap();
        assert_eq!(result.is_some(), newer);
        if let Some(result) = result {
            assert_eq!(result.source, Source::Github);
        }
        assert_eq!(calls, if newer { 3 } else { 1 });
    }
}

#[test]
fn stable_checks_choose_semver_across_bounded_list_pages() {
    let repeated_old =
        [r#"{"tag_name":"v1.0.0","draft":false,"prerelease":false}"#; RELEASES_PER_PAGE];
    let first_page = format!("[{}]", repeated_old.join(","));
    let mut urls = Vec::new();
    let result = check_with(
        Channel::Stable,
        Target::LinuxX86_64,
        &Version::new(0, 9, 0),
        FIXTURE_KEY,
        |url, _, _, _| {
            urls.push(url.clone());
            if url == Source::Github.release_list(1) {
                ok_response(first_page.as_bytes())
            } else if url == Source::Github.release_list(2) {
                ok_response(br#"[{"tag_name":"v1.1.0","draft":false,"prerelease":false},{"tag_name":"v1.2.0-beta.1","draft":false,"prerelease":true}]"#)
            } else if url == Source::Github.release_asset(&Version::new(1, 1, 0), MANIFEST) {
                Err(UpdateError::HttpStatus(404))
            } else {
                assert_eq!(url, Source::Gitee.release_list(1));
                ok_response(b"[]")
            }
        },
    );
    assert!(matches!(result, Err(UpdateError::HttpStatus(404))));
    assert_eq!(urls.len(), 4);
}

#[test]
fn unavailable_or_unverified_github_falls_back_to_verified_gitee() {
    for reachable in [false, true] {
        let mut requested_mirror = false;
        let result = check_with(
            Channel::Beta,
            Target::LinuxX86_64,
            &Version::new(1, 1, 0),
            FIXTURE_KEY,
            |url, _, _, source| {
                if url == Source::Github.release_list(1) {
                    return if reachable {
                        release_response(Source::Github)
                    } else {
                        Err(UpdateError::Network)
                    };
                }
                if url == Source::Gitee.release_list(1) {
                    requested_mirror = true;
                    return release_response(Source::Gitee);
                }
                let file = url.path_segments().unwrap().next_back().unwrap();
                match (source, file) {
                    (Some(_), MANIFEST) => ok_response(INKLING_MANIFEST),
                    (Some(Source::Github), SIGNATURE) => ok_response(NUNCIO_SIGNATURE),
                    (Some(Source::Gitee), SIGNATURE) => ok_response(INKLING_SIGNATURE),
                    _ => panic!("unexpected release request"),
                }
            },
        )
        .unwrap()
        .unwrap();
        assert!(requested_mirror);
        assert_eq!(result.source, Source::Gitee);
        assert_eq!(result.version().to_string(), "1.2.3-beta.2");
        assert_eq!(
            result.release_url(),
            "https://gitee.com/weiguoliu/inkling/releases/tag/v1.2.3-beta.2"
        );
    }
}

#[test]
fn failed_sources_do_not_claim_the_app_is_up_to_date() {
    for mirror_has_releases in [false, true] {
        let mut calls = Vec::new();
        let result = check_with(
            Channel::Beta,
            Target::LinuxX86_64,
            &Version::new(1, 1, 0),
            FIXTURE_KEY,
            |url, _, _, _| {
                calls.push(url.clone());
                if url == Source::Gitee.release_list(1) && !mirror_has_releases {
                    ok_response(b"[]")
                } else {
                    Err(UpdateError::Network)
                }
            },
        );
        if mirror_has_releases {
            assert!(matches!(result, Err(UpdateError::Sources { .. })));
        } else {
            assert!(matches!(result, Err(UpdateError::Network)));
        }
        assert_eq!(
            calls,
            [
                Source::Github.release_list(1),
                Source::Gitee.release_list(1)
            ]
        );
    }
}

#[test]
fn archive_fallback_keeps_one_signed_version_and_digest() {
    let invalid_body = b"inkling test package\n";
    for signed_by in [Source::Github, Source::Gitee] {
        for body_invalid in [false, true] {
            let update = AvailableUpdate {
                source: signed_by,
                ..verified_update()
            };
            let directory = tempfile::tempdir().unwrap();
            let mut attempted = Vec::new();
            let downloaded = download_with(&update, directory.path(), |url, _, _, source| {
                let source = source.unwrap();
                assert_eq!(
                    url,
                    source.release_asset(&update.version, &update.artifact.file)
                );
                attempted.push(source);
                if source == signed_by {
                    if body_invalid {
                        return ok_response(invalid_body);
                    }
                    return Err(UpdateError::HttpStatus(404));
                }
                ok_response(PACKAGE)
            })
            .unwrap();
            assert_eq!(attempted, [signed_by, signed_by.fallback()]);
            assert_eq!(fs::read(downloaded).unwrap(), PACKAGE);
            assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 1);
        }
    }
}

#[test]
fn healthy_download_or_destination_conflict_stops_at_verified_source() {
    let update = AvailableUpdate {
        source: Source::Gitee,
        ..verified_update()
    };
    let directory = tempfile::tempdir().unwrap();
    let mut serve = |_: Url, _: Instant, _: &str, source: Option<Source>| {
        assert_eq!(source, Some(Source::Gitee));
        ok_response(PACKAGE)
    };
    let downloaded = download_with(&update, directory.path(), &mut serve).unwrap();
    fs::write(&downloaded, b"sentinel").unwrap();
    assert!(matches!(
        download_with(&update, directory.path(), &mut serve),
        Err(UpdateError::DestinationExists)
    ));
    assert_eq!(fs::read(&downloaded).unwrap(), b"sentinel");
    assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 1);
}

#[test]
fn a_failed_download_from_both_sources_leaves_no_package() {
    let update = verified_update();
    let directory = tempfile::tempdir().unwrap();
    let result = download_with(&update, directory.path(), |_, _, _, source| {
        match source.unwrap() {
            Source::Github => ok_response(b"inkling test package\n"),
            Source::Gitee => Err(UpdateError::Network),
        }
    });
    assert!(matches!(
        result,
        Err(UpdateError::Sources { primary, fallback })
            if matches!(*primary, UpdateError::InvalidArtifact)
                && matches!(*fallback, UpdateError::Network)
    ));
    assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 0);
}
