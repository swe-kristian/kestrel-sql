# Stories

Status is Done only when the named test passes. Test names refer to files in
`tests/` and `src/`.

## E1: SQL parsing and binding

### Story 1.1: parse the supported subset
As a user, I want SQL with spans so that a syntax error points at the right
place.

Acceptance criteria:
- Given a valid SELECT with joins, grouping, ordering, and a subquery, when it
  is parsed, then the AST round-trips.
- Given an invalid token, when it is parsed, then the error names the line and
  column.

Tests: `tests/parser_golden.rs`, `tests/typecheck.rs::parse_errors_have_spans`.

### Story 1.2: resolve names and types
As a user, I want unknown columns, ambiguous names, and type mismatches to be
rejected before execution.

Acceptance criteria:
- An unknown table or column is an error with the original span.
- An ambiguous column is an error unless qualified.
- Arithmetic and comparison between incompatible types is an error.

Tests: `tests/typecheck.rs` (11 tests).

## E2: Planning and optimization

### Story 2.1: estimate cost from statistics
As a user, I want the planner to use table statistics rather than table order.

Acceptance criteria:
- Given a filter on a column with a histogram, when the plan is built, then the
  estimated rows reflect the histogram.
- Given a small outer table, when a join is planned, then the planner can
  choose a nested loop.

Tests: `tests/plan_snapshot.rs`, `benches/micro.rs::planning`.

### Story 2.2: reorder joins
As a user, I want the join order to follow the cost model.

Acceptance criteria:
- Given a three-way join with a selective filter, when optimized, then the
  filtered table is scanned first.
- The plan is cheaper than the original order.

Tests: `tests/plan_snapshot.rs`, `examples/optimizer_demo.rs`.

### Story 2.3: explain the plan
As a user, I want to see the logical and physical plan with estimated and
actual rows.

Acceptance criteria:
- EXPLAIN prints both plans with row estimates, cost, and width.
- EXPLAIN ANALYZE adds actual rows and time per node.

Tests: `tests/smoke.rs::explain_reports_plans`, `examples/tpch_plans.rs`.

### Story 2.4: beat naive execution
As a maintainer, I want proof that the optimizer improves real queries.

Acceptance criteria:
- At least three queries run 10x faster with the optimizer than with the
  naive plan.
- The timings are recorded in `docs/BENCHMARKS.md`.

Tests: `examples/optimizer_demo.rs` (4 queries, 126.9x geometric mean).

## E3: Storage and recovery

### Story 3.1: read and write B+tree pages
As a user, I want point lookups, range scans, and inserts to be correct.

Acceptance criteria:
- Inserting 20,000 keys and looking up 1,000 of them returns the right values.
- A range scan returns keys in order.
- Splits and merges preserve the B+tree invariants.

Tests: `tests/btree_property.rs`, `benches/micro.rs::btree`.

### Story 3.2: evict pages without losing data
As a user, I want a buffer pool smaller than the file to work.

Acceptance criteria:
- Scanning 4,096 pages through 512 frames produces a 12.5% hit rate and the
  correct rows.
- A dirty page is written before its frame is reused.

Tests: `benches/micro.rs::buffer_pool`, storage unit tests.

### Story 3.3: recover after a crash
As a user, I want a committed transaction to survive a restart.

Acceptance criteria:
- Given a committed insert, when the database is reopened, then the row is
  present.
- Given an uncommitted transaction, when the database is reopened, then its
  writes are absent.

Tests: `tests/recovery.rs`, `tests/mvcc_isolation.rs`.

## E4: Transactions and execution

### Story 4.1: isolate snapshots
As a user, I want snapshot isolation so that a reader sees a consistent
database.

Acceptance criteria:
- Two readers in different transactions see their own snapshot.
- A write-write conflict aborts one transaction.
- A deadlock is detected and the victim aborts.

Tests: `tests/mvcc_isolation.rs`.

### Story 4.2: execute joins and aggregates
As a user, I want joins, grouping, aggregation, and ordering to return correct
results.

Acceptance criteria:
- An inner join returns the matching rows.
- A left join returns nulls for unmatched rows.
- GROUP BY with HAVING and ORDER BY returns the expected groups.
- LIMIT and OFFSET are applied after ordering.

Tests: `tests/executor.rs`, `tests/smoke.rs`.

### Story 4.3: spill large operators
As a user, I want a large sort or aggregate to use disk instead of failing.

Acceptance criteria:
- Given a memory budget smaller than the input, when a sort spills, then the
  output is still ordered.
- The spill files are removed after the query.

Tests: `tests/executor.rs`.

## E5: Usability and verification

### Story 5.1: run from the shell
As a user, I want a REPL and a non-interactive mode.

Acceptance criteria:
- `kestrel db.sqlite` opens a database and accepts dot commands.
- `-e` runs a script and exits.
- Errors are printed with a non-zero exit code.

Tests: `tests/cli.rs`.

### Story 5.2: benchmark and compare
As a maintainer, I want reproducible benchmarks and a PostgreSQL comparison.

Acceptance criteria:
- `cargo bench --bench micro` and `--bench tpch` run.
- `cargo run --release --example tpch_plans` writes plans and timings.
- `scripts/pg_compare.py` writes PostgreSQL plans for the same queries.

Tests: manual benchmark run, results in `docs/BENCHMARKS.md` and
`docs/plans/`.
