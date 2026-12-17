## What and why

<!-- What does this change, and why is it needed? Link the issue if there is one. -->

## How it was tested

<!-- Commands run and the macOS version. Remove lines that do not apply. -->

- [ ] `cargo fmt --all --check`
- [ ] `cargo clippy --workspace --all-targets --locked -- -D warnings`
- [ ] `cargo test --workspace --locked`
- [ ] `./scripts/check-engine.sh`
- [ ] `./scripts/check-engine.sh --virtual` (NTFS backend, C bridge or durability changes)
- [ ] `./scripts/check-engine.sh --safety` (unsafe code or C bridge changes)

## Checklist

- [ ] A test fails without this change and passes with it.
- [ ] Docs and `CHANGELOG.md` (under `Unreleased`) are updated.
- [ ] On-disk identifiers and the 1.x command line are unchanged, or the change is discussed in an issue.
