# Contributing to packset

## Branching and commits

1. Branch from `develop` (`feat/<slug>`, `fix/<slug>`, `docs/<slug>`).
2. Write Conventional Commits (`feat:`, `fix:`, `perf:`, `refactor:`, `docs:`, `test:`, `build:`, `ci:`, `chore:`, `style:`).
3. Merge `develop` into `main` with `--no-ff`.
4. Record user-visible changes as Towncrier fragments in `changelog.d/`. The type is the filename suffix: `.feature.md`, `.bugfix.md`, `.doc.md`, `.removal.md`, or `.misc.md`. A leading `+` marks a fragment with no pull request number.

## Verification

`packset-milli` and `packset-embed` stay out of the default checks. Each pulls a native dependency the writer does not need in order to answer.

```bash
cargo fmt
cargo clippy --locked --workspace --exclude packset-milli --exclude packset-embed --all-targets -- -D warnings
cargo test --locked --workspace --exclude packset-milli --exclude packset-embed
cargo deny check
python3 scripts/check_workflow_pins.py
```

## Workflows

Every GitHub Actions `uses:` step is pinned to a 40-character commit SHA. Every workflow sets a top-level `permissions:` block. `python3 scripts/check_workflow_pins.py` checks the pins.

## Security

See [SECURITY.md](SECURITY.md). Do not open a public GitHub issue for a vulnerability.
