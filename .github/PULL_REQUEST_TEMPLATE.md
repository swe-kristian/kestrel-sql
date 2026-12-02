## What changed

Describe the change in a few sentences. Explain why it is needed.

## How it was tested

- [ ] `cargo test`
- [ ] `cargo clippy --all-targets -- -D warnings`
- [ ] `cargo fmt --check`
- [ ] A parser, planner, or recovery test was added when the change touches
      that layer

If the change is performance related, include before-and-after output from
`cargo bench` or `examples/optimizer_demo`.

## Risk

What could this break? Does it change the SQL grammar, the page format, the
WAL format, or the transaction semantics?

## Checklist

- [ ] The change has a test.
- [ ] The README, SQL reference, and operations docs are updated when behavior
      changes.
- [ ] New dependencies are listed in THIRD_PARTY.md.
