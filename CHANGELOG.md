# Changelog

All notable changes to kestrel-sql are documented here. The format follows
Keep a Changelog 1.1 and the project uses Semantic Versioning.

## [1.0.0] - 2026-12-01

### Added

- Hand-written SQL lexer, parser, and binder with error spans.
- Logical planner, rule-based rewrites, cost-based optimizer with dynamic
  programming join reordering, equi-depth histograms, index selection, and
  EXPLAIN ANALYZE.
- 4 KB slotted pages, LRU buffer pool, B+tree with splits and merges, WAL with
  redo/undo and checkpointing, and crash recovery.
- MVCC snapshot isolation with version chains, write-write conflict detection,
  and wait-for-graph deadlock detection.
- Executor with hash join, nested-loop join, hash aggregate, merge sort,
  limit, and spill-to-disk.
- `kestrel` shell with dot commands, table, lines, and CSV output.
- TPC-H-shaped data generator, microbenchmarks, TPC-H benchmarks, optimizer
  demo, and PostgreSQL plan comparison.
- Documentation, CI workflow, Dockerfile, and issue templates.

### Known limitations

- Selectivity estimation is coarse; join-heavy queries can choose a hash join
  where PostgreSQL chooses a nested loop.
- The executor is row-at-a-time and allocates per row.
- The SQL subset has no window functions, CTEs, or correlated subqueries.
- The buffer pool is LRU with no prefetch.
