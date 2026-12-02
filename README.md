# kestrel-sql

kestrel-sql is an embedded SQL database engine written in Rust. It has a
hand-written SQL parser, a cost-based optimizer with join reordering and
histogram statistics, a B+tree storage engine with a buffer pool and WAL, and
MVCC snapshot isolation. The `kestrel` shell runs the same engine that the
benchmarks use.

Version 1.0.0. Author: Kristian Raymund A. Espedido. License: Apache-2.0.

## Why it exists

Most database courses stop at a parser and a row-at-a-time executor. Kestrel
goes further: it estimates cardinality, reorders joins, chooses between a
sequential scan and an index, and then executes the plan over pages, a buffer
pool, a WAL, and a transaction manager. The codebase is small enough to read
and complete enough to run TPC-H-shaped queries.

## Quick start

Requires Rust 1.83 or newer.

```bash
git clone https://github.com/swe-kristian/kestrel-sql.git
cd kestrel-sql
cargo build --release
./target/release/kestrel :memory: -e "CREATE TABLE t(a INT, b TEXT); INSERT INTO t VALUES (1,'x'); SELECT * FROM t;"
```

The shell accepts a database path as the first argument, `--execute` or `-e`
for a script, and reads standard input when it is not a terminal. Dot
commands: `.open`, `.schema`, `.tables`, `.indexes`, `.mode table|lines|csv`,
`.timer on|off`, `.quit`.

```text
$ kestrel demo.db
kestrel 1.0.0 (Rust SQL engine)
Open a database with .open FILE. Type .help for commands.
> CREATE TABLE emp(id INT PRIMARY KEY, name TEXT, salary DOUBLE, dept_id INT);
> INSERT INTO emp VALUES (1,'Ada',120.0,10), (2,'Lin',110.0,10), (3,'Grace',130.0,20);
> SELECT dept_id, COUNT(*), AVG(salary) FROM emp GROUP BY dept_id ORDER BY dept_id;
dept_id | COUNT(*) | AVG(salary)
--------+----------+------------
10      | 2        | 115.0
20      | 1        | 130.0
> EXPLAIN ANALYZE SELECT * FROM emp WHERE id = 1;
```

## What is implemented

- SQL: CREATE TABLE with INT, BIGINT, TEXT, VARCHAR(n), DOUBLE, BOOL;
  CREATE INDEX; DROP TABLE; INSERT, UPDATE, DELETE; SELECT with expressions,
  aliases, WHERE, AND/OR/NOT, IN, BETWEEN, LIKE, IS NULL, CASE, ABS, LENGTH,
  UPPER, LOWER, COALESCE, inner and left joins, GROUP BY, HAVING, ORDER BY,
  LIMIT/OFFSET, DISTINCT, scalar subqueries, and multi-column indexes.
- Parser and binder: a lexer with spans, a recursive-descent parser, a catalog
  with schema metadata, type checking, and name resolution.
- Optimizer: logical plan, predicate pushdown, projection pruning, constant
  folding, limit pushdown, join reordering with dynamic programming, index
  selection, row-count and distinct-count statistics, equi-depth histograms,
  selectivity estimation, a cost model, EXPLAIN, EXPLAIN ANALYZE, and a plan
  cache.
- Storage: 4 KB slotted pages with checksums, an LRU buffer pool with pins and
  dirty write-back, a B+tree with splits, merges, cursors, and page latches,
  and a WAL with redo/undo, LSNs, checkpointing, and crash recovery.
- Transactions: MVCC snapshot isolation with transaction IDs, version chains,
  write-write conflict detection, commit and rollback, and wait-for-graph
  deadlock detection.
- Execution: row-at-a-time operators, expression evaluation, hash aggregate,
  hash join, nested-loop join, merge sort, limit, and spill-to-disk for large
  sorts and aggregates.

## Measured results

All numbers were measured on the sandbox used to build this release: 2 CPU
cores, 4 GB RAM, Linux 5.10, Rust 1.83.0. Raw output is in
`docs/BENCHMARKS.md`.

### Optimizer versus naive execution

The same TPC-H-like dataset at scale factor 0.01 (82,630 rows) is run with a
naive logical plan and with the optimizer enabled. The naive plan keeps the
original join order and scans every column.

| Query | Naive | Optimized | Speedup |
| --- | --- | --- | --- |
| d1 point lookup | 7.143 ms | 0.019 ms | 377.7x |
| d2 top-N | 16.896 ms | 9.115 ms | 1.9x |
| d3 three-way join | 2,017.438 ms | 8.942 ms | 225.6x |
| d4 date range | 32.766 ms | 0.020 ms | 1,640.1x |
| Geometric mean | | | 126.9x |

The optimizer's wins come from index selection, join reordering, projection
pruning, and pushing a date predicate into an index scan. The top-N query
improves only 1.9x because the sort and aggregate still dominate.

### TPC-H-shaped queries at SF 0.01

| Query | Kestrel median | PostgreSQL 16.2 |
| --- | --- | --- |
| q1 order status summary | 0.026 ms | 0.063 ms |
| q3 shipping priority | 54.583 ms | 0.089 ms |
| q5 supplier volume | 43.039 ms | 0.098 ms |
| q6 forecast revenue change | 0.032 ms | 0.027 ms |
| q9 nation profit | 44.288 ms | 0.109 ms |

PostgreSQL is faster on the join-heavy queries by two orders of magnitude.
Kestrel's optimizer picks hash joins and sequential scans where PostgreSQL
picks nested loops and index scans. The cause is selectivity estimation:
Kestrel estimates one row for a date filter that matches thousands, so the
cost model prefers a hash build over repeated index probes. The plans and the
raw EXPLAIN output are under `docs/plans/`.

### Storage microbenchmarks

| Operation | Time |
| --- | --- |
| B+tree point lookup, 1,000 keys | 13.25 ms |
| B+tree range scan, 1,000 keys | 57.40 us |
| B+tree insert, 1,000 keys | 9.32 ms |
| WAL append, in memory | 55.5 ns |
| WAL append, file, no fsync | 54.5 ns |
| WAL append, file, fsync | 655.9 ns |
| Buffer pool get, hot | 1.80 us |
| Buffer pool get, scan | 15.03 us |
| Buffer pool hit rate, 4,096 pages in 512 frames | 12.5% |
| Bind and optimize q9 | 236 us |

## Project layout

```
src/sql/            lexer, parser, AST
src/binder.rs       name resolution and type checking
src/catalog.rs      schema metadata
src/logical.rs      logical plan nodes
src/optimizer/      rules, statistics, physical planning, EXPLAIN
src/exec/           operators, joins, aggregates, sort
src/storage/        pages, buffer pool, B+tree, heap, WAL, disk
src/transaction/    MVCC and deadlock detection
src/engine.rs       session and execution entry points
src/bin/kestrel.rs  command line shell
benches/            criterion micro and TPC-H benchmarks
examples/           optimizer demo, TPC-H export, plan dump, WAL dump
tests/              parser, typecheck, planner, MVCC, recovery, CLI
docs/               product brief, architecture, stories, QA, benchmarks, plans
```

## Development

```bash
make build
make test
make bench
make lint
```

`cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, and
`cargo test` are clean. The CI workflow runs the same commands.

## Known limitations

- The optimizer's selectivity estimates are coarse. A date range that matches
  thousands of rows can be estimated as one row, which leads to a hash join
  where PostgreSQL chooses a nested loop. This is the main reason for the
  TPC-H gap.
- The executor is row-at-a-time and materializes intermediate rows for hash
  joins and aggregates. A vectorized executor would be the next performance
  step.
- The SQL subset has no window functions, CTEs, or correlated subqueries.
- The buffer pool is LRU, not clock or ARC, and has no prefetch.
- The WAL uses a single active segment and a background fsync policy; there is
  no group commit across sessions.
- PostgreSQL comparison uses the same rows and indexes, but the schemas are
  simplified and the queries are TPC-H-shaped, not the official TPC-H kit.

## License

Apache-2.0. See `LICENSE`. Third-party notices are in `NOTICE` and
`THIRD_PARTY.md`. The project is maintained by Kristian Raymund A. Espedido.
