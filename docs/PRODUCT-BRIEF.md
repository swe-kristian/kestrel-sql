# Product brief: kestrel-sql

## Problem

A database engine is usually taught as a list of components: parser, planner,
executor, storage. The connections between them are where the interesting
decisions live, and those connections are hard to see in a production engine
with millions of lines. Kestrel is a small engine where a reader can follow a
query from SQL text to a page read and see every decision.

## Target users

- Engineers who want to understand how a cost-based optimizer chooses a plan.
- Students and teachers who need a runnable engine for a databases course.
- Rust developers who need an embedded SQL engine with MVCC and a WAL and can
  accept a small SQL subset.

## Jobs to be done

1. Parse and type-check a useful SQL subset with precise error spans.
2. Produce a physical plan whose cost is estimated from statistics, not from
   the order in which tables were written.
3. Execute the plan over a B+tree and a buffer pool with correct MVCC
   semantics.
4. Recover a database after a crash without losing a committed transaction.
5. Explain a plan and compare it with PostgreSQL on the same rows.

## Scope

The SQL subset listed in the README, a cost-based optimizer, a B+tree storage
engine, a buffer pool, a WAL, MVCC snapshot isolation, a spill-to-disk
executor, a CLI shell, TPC-H-shaped benchmarks, and a PostgreSQL plan
comparison.

## Non-goals

Window functions, CTEs, correlated subqueries, stored procedures, a network
server, replication, and a full TPC-H certification kit. The engine is
embedded and single-process.

## Success metrics

- At least three queries where the optimizer beats naive execution by 10x or
  more, with measured timings.
- All 133 tests pass, including MVCC isolation and WAL crash recovery.
- TPC-H-shaped queries at SF 0.01 complete with correct results.
- The PostgreSQL comparison is captured with the same rows and indexes.
- Clippy and fmt are clean under `-D warnings`.

## Assumptions

- The dataset fits on one machine. The buffer pool is the main memory budget.
- Queries are analytical rather than high-concurrency OLTP. A single writer
  and a few readers are the target.
- PostgreSQL is available for the plan comparison, but the engine does not
  depend on it at runtime.

## Risks

- Selectivity estimation is coarse and can choose a hash join where a nested
  loop is much faster.
- The row-at-a-time executor materializes intermediate rows and allocates
  heavily.
- The B+tree page latch is a single mutex per page; it is correct but not
  tuned for multi-threaded scans.
- The WAL has one active segment and no group commit.

## Release criteria for 1.0.0

All stories in `docs/STORIES.md` are Done with a passing test. `cargo test`,
`cargo clippy --all-targets -- -D warnings`, and `cargo fmt --check` are
clean. The optimizer demo and TPC-H benchmarks are recorded. The PostgreSQL
comparison plans are stored under `docs/plans/postgres/`.
