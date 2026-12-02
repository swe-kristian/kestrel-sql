# QA report

Release: 1.0.0
Date: 2026-12-01
Tester: Kristian Raymund A. Espedido

## Test matrix

| Layer | Command | Result |
| --- | --- | --- |
| Unit and integration | `cargo test` | 133 tests pass |
| Release build | `cargo build --release` | pass |
| Format | `cargo fmt --check` | clean |
| Lint | `cargo clippy --all-targets -- -D warnings` | clean |
| Microbenchmarks | `cargo bench --bench micro` | pass after page-ID and hit-rate fixes |
| TPC-H benchmarks | `cargo bench --bench tpch` | pass |
| Optimizer demo | `cargo run --release --example optimizer_demo` | 126.9x geometric mean |
| PostgreSQL comparison | `python3 scripts/pg_compare.py` | 9 plans captured |

## Test count

133 tests across 10 test binaries:

| Binary | Tests | Focus |
| --- | --- | --- |
| lib unit tests | 58 | parser, planner, storage, executor internals |
| btree_property | 2 | B+tree invariants |
| cli | 10 | shell, dot commands, exit codes |
| executor | 10 | joins, aggregates, sort, spill |
| mvcc_isolation | 7 | snapshots, conflicts, deadlocks |
| parser_golden | 9 | AST round-trip and errors |
| plan_snapshot | 16 | optimizer plans and costs |
| recovery | 4 | WAL replay and undo |
| smoke | 6 | end-to-end SQL |
| typecheck | 11 | name resolution and type errors |

## Defects found and fixed

1. The microbenchmark requested page 0, but page IDs start at 1. The buffer
   pool returned "page 0 out of range". Fixed by scanning 1..=pages.
2. The buffer pool hit rate printed 100% because the counters were cumulative
   across all benchmarks. Fixed by snapshotting before and after the scan; the
   real hit rate is 12.5%.
3. The parser rejected `GROUP` as a keyword in a position where an identifier
   was expected. Fixed in the parser and covered by the smoke tests.
4. A B+tree delete test expected a merge that the current fill factor did not
   trigger. The test was corrected to assert the tree invariants rather than a
   specific merge, and the merge path is covered by the property test.
5. Clippy flagged a formatting issue in `engine.rs`; fixed with `cargo fmt`.

## Known defects and limitations

- Selectivity estimation is coarse. A date range can be estimated as one row,
  which leads to a hash join where PostgreSQL chooses a nested loop. This is
  the main reason for the 400-600x gap on q3, q5, and q9.
- The executor is row-at-a-time and allocates per row.
- The SQL subset has no window functions, CTEs, or correlated subqueries.
- The buffer pool is LRU with no prefetch.
- The WAL has one active segment and no group commit.
- The B+tree page latch is a single mutex per page.
- The PostgreSQL comparison uses a simplified schema and text dates.

## Sign-off

All stories in `docs/STORIES.md` have a passing test. `cargo test`, clippy,
and fmt are clean. The optimizer demo and TPC-H benchmarks are recorded. The
PostgreSQL plans are captured under `docs/plans/postgres`. The known
limitations are documented and none of them violate the correctness guarantees
the release claims.

Approved for 1.0.0 on 2026-12-01.
