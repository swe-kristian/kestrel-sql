# Architecture

## Context

kestrel-sql is an embedded, single-process SQL engine. A session parses SQL,
binds names, plans, executes, and reads pages through a buffer pool. The
storage layer owns a database file and a WAL. The CLI and the benchmarks share
the same `Database` and `Session` types.

```text
 SQL text
    |
    v
 lexer -> parser -> AST
                     |
                     v
                  binder -> catalog
                     |
                     v
               logical plan
                     |
          +----------+----------+
          |  rule-based rewrites |
          +----------+----------+
                     |
                     v
          cost-based optimizer
          (stats, histograms, DP)
                     |
                     v
               physical plan
                     |
                     v
                executor
        (hash join, aggregate, sort)
                     |
          +----------+----------+
          |                     |
          v                     v
       B+tree                WAL
          |                     |
          v                     v
      buffer pool          segments
          |
          v
        pages
```

## SQL front end

The lexer produces tokens with line and column positions. The parser is a
recursive-descent parser with the usual precedence ladder: OR, AND, NOT,
comparison, additive, multiplicative, unary, primary. The AST distinguishes
expressions, table references, joins, grouping, ordering, and subqueries. The
binder resolves names against the catalog, assigns types, checks function
arity, and rejects ambiguous or unknown columns with the original spans.

## Optimizer

The logical plan is a tree of scan, filter, project, join, aggregate, sort,
and limit nodes. Rule-based passes push predicates below joins, prune
projection columns, fold constants, and push limits. The cost-based pass uses
a dynamic-programming join reorder over the connected tables, with pruning by
row count and a cap on the number of relations.

Statistics come from the catalog: row count, distinct count, min and max per
column, and an equi-depth histogram. Selectivity for a range predicate is the
fraction of histogram buckets that overlap the range. Equality uses the
inverse of the distinct count. The cost model assigns a cost to sequential
scan, index scan, nested-loop join, hash join, sort, and aggregate. The
planner chooses the cheapest physical plan and prints it through EXPLAIN.

## Storage

Pages are 4 KB with a header, a slot directory, and a checksum. The buffer
pool is an LRU list of frames with pin counts and a dirty flag. A page read
checks the pool, loads from disk on a miss, and pins the frame until the
caller unpins it. Dirty pages are written back when evicted or on checkpoint.

The B+tree stores keys and row identifiers in interior and leaf pages. Leaves
are linked for range scans. Splits and merges maintain the height and fill
factor. Page latches protect concurrent access; the current implementation is
a single mutex per page, which is simple and correct but limits scan
parallelism.

The WAL is an append-only file of records with LSNs, transaction IDs, and
before/after images. Checkpoints flush dirty pages and truncate the log. On
recovery, the engine replays redo records from the last checkpoint and undoes
uncommitted transactions.

## Transactions

MVCC uses a transaction ID and a version chain per row. A snapshot records the
set of transactions visible to a reader. A write checks for a newer committed
version and raises a write-write conflict. A wait-for graph detects deadlocks;
the victim aborts with a typed error. Commit appends a commit record and makes
the new versions visible. Rollback discards them.

## Execution

The executor is a tree of operators that pull rows from children. Filter,
project, and limit are streaming. Hash aggregate builds a hash table keyed by
the group columns and spills to disk when the memory budget is exceeded. Hash
join builds the smaller side and probes with the larger. Nested-loop join is
used when the outer side is small or an index can be probed. Sort uses a merge
sort with spill files. The engine materializes rows into a result buffer and
returns them to the session.

## Failure model

- A committed transaction survives a crash because its commit record is in the
  WAL before the reply is sent.
- An uncommitted transaction is undone on recovery.
- A torn WAL page is detected by checksums and truncated.
- A buffer pool page is never written with a partially applied transaction
  because the WAL records the before image.

## Performance model

Parsing and binding are microseconds. Planning is dominated by the dynamic
programming join reorder and histogram lookup; q9 takes about 236 us. Execution
is dominated by the join strategy and the buffer pool hit rate. Sequential
scans are fast relative to index probes for large fractions of a table, but
the selectivity estimate must be right for that trade-off to work.

## ADR index

- ADR-0001: hand-written parser instead of a parser generator.
- ADR-0002: 4 KB pages and an LRU buffer pool.
- ADR-0003: version-chain MVCC with snapshot isolation.
- ADR-0004: hash join as the default, nested loop for small outer inputs.
- ADR-0005: equi-depth histograms for selectivity.
- ADR-0006: spill-to-disk with a configurable memory budget.
- ADR-0007: row-at-a-time executor in 1.0.0.
