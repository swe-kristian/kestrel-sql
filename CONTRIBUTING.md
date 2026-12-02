# Contributing

Thanks for considering a change to kestrel-sql. This document covers the local
workflow and the bar a pull request needs to clear.

## Development setup

Requires Rust 1.83 or newer and, for the PostgreSQL comparison, Python 3.10
with the `pgserver` package.

```bash
git clone https://github.com/swe-kristian/kestrel-sql.git
cd kestrel-sql
cargo build
cargo test
```

## Before opening a pull request

```bash
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
cargo bench --bench micro -- --warm-up-time 1 --measurement-time 2
```

All four must pass. If you change the parser, add a golden test. If you change
the planner, add a plan snapshot. If you change storage or the WAL, add a
recovery test that fails without your change. If you change performance,
include before-and-after output from the same machine.

## Commit style

Use Conventional Commits: `feat:`, `fix:`, `docs:`, `test:`, `refactor:`,
`perf:`. Keep the subject under 72 characters. Explain why in the body when the
reason is not obvious.

## Pull request checklist

- [ ] The change has a test or a benchmark that proves it.
- [ ] `cargo test`, clippy, and fmt are clean.
- [ ] The README, SQL reference, and operations docs are updated when behavior
      changes.
- [ ] New dependencies are listed in `THIRD_PARTY.md` with version and license.
- [ ] No emoji, no decorative banner comments, and no comments that restate the
      next line.
- [ ] The commit history is readable; squash fixup commits before review.

## Code review

Reviewers look for correctness first, then clarity, then performance. A change
to the parser needs a span test. A change to the optimizer needs a plan
snapshot and a timing. A change to the WAL needs a crash recovery test. A
change to the page format needs a migration note.

## Reporting security issues

Do not open a public issue for a vulnerability. See `SECURITY.md`.

## License

By contributing, you agree that your contribution is licensed under the
Apache-2.0 license in `LICENSE`.
