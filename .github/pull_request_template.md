## Summary

<!-- What changed and why. Link the issue if one exists. -->

## Behavior and compatibility

<!-- Describe user-visible behavior. Inkling is a new app: do not add compatibility layers or deprecated wrappers. -->

## Verification

- [ ] `cargo fmt --all --check`
- [ ] full Clippy gate
- [ ] `cargo test --release --locked`
- [ ] `cargo test --locked --bin inkling` (when editor/UI behavior changed)
- [ ] `python3 -m unittest discover -s tests/qa -p 'test_*.py'`
- [ ] `python3 scripts/generate-third-party-notices.py --root . --check` (when dependencies, assets, or licenses changed)

## Risks

<!-- Data loss, large files, IME, accessibility, packaging, or platform-specific behavior. -->
