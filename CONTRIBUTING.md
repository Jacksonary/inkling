# Contributing to Inkling

Inkling is a local Markdown editor written in Rust + GPUI. Contributions are welcome.

## Before you start

- Read [README](README.md), [docs/user-guide.md](docs/user-guide.md) and [docs/known-limitations.md](docs/known-limitations.md).
- Inkling is a **new application**. Do not add compatibility layers, deprecated wrappers, dual code paths, or legacy fallbacks for previous versions. Replace the old implementation and all callers directly.
- Do not add non-business metadata to commits (for example, generated co-author lines).

## Build and test

Requires Rust 1.100.0 (see `rust-toolchain.toml`). The QA suite under `tests/qa` and `scripts/check-full-integration.py` require Python 3.11+ because they import `tomllib`; Python 3.9+ is only needed to run the release/packaging scripts and prove their syntax floor. CI runs QA on 3.12 and exercises the 3.9 release-script floor in a separate subprocess.

```sh
cargo fmt --all --check
cargo clippy --locked --all-targets --all-features -- \
  -D warnings -D clippy::correctness -D clippy::suspicious \
  -D clippy::style -D clippy::complexity -D clippy::perf
cargo test --release --locked
cargo test --locked --bin inkling
cargo test --locked --bin inkling -- --ignored --exact --nocapture \
  app::workspace_watch::tests::real_watcher_reports_create_write_and_delete
cargo test --release --locked --bin inkling -- --ignored --exact --nocapture \
  editor::blocks::tests::large_document_index_performance
python3 tests/qa/workspace-harness/crash_recovery_verify.py --rounds 3
cargo test --locked --release --manifest-path tests/qa/writing-harness/Cargo.toml
python3 -m unittest discover -s tests/qa -p 'test_*.py'
python3 scripts/release-metadata.py source-manifest
git diff --exit-code -- source-manifest.txt
python3 scripts/generate-third-party-notices.py --root . --check
cargo audit
cargo deny check
```

The two `--ignored` commands must print `test result: ok. 1 passed`; a renamed
test or an empty filter exits 0 with zero tests and is not a pass. CI runs the
watcher test on macOS, Linux, and Windows, and repeats the three-round crash,
watcher, full Debug-suite, writing-preference, release-profile large-document,
and `check-full-integration.py --quick --perf` gates in the tag release's
`safety-gates` job before packaging. The release `package` jobs depend on the
security and manifest/crash/watcher gates.

Useful local runs:

```sh
cargo run --release --locked -- examples/full-demo/home.zh-en.md
sh scripts/bundle-macos.sh
```

## Code expectations

- Keep the original Markdown bytes intact; editing must be source-of-truth.
- File writes must stay atomic and preserve permissions with explicit rollback.
- Do not introduce blocking filesystem or network work on the UI thread.
- Add tests next to the code you change; use the existing offscreen harness for editor behavior.
- User-visible strings use `tr!` / `trf!` / `trn!` and keep the Chinese and English variants consistent.
- Do not add a dependency without checking its license, size, and whether the platform supports it.

## License

By contributing, you agree that your contributions are licensed under the Apache License 2.0 (see [LICENSE](LICENSE)). Copyright attribution is recorded in [NOTICE](NOTICE).

## Security

Do not open public issues for vulnerabilities. See [SECURITY.md](SECURITY.md).
