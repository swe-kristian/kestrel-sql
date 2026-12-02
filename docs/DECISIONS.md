# Architecture decision records

## ADR-0001: hand-written parser

Status: accepted.

Context. A parser generator gives concise grammar rules and error recovery, but
it adds a build dependency and makes the AST harder to shape for the binder.
The SQL subset is small enough to parse by hand.

Decision. Write a lexer and a recursive-descent parser. Tokens carry line and
column spans. The parser builds a typed AST with separate node kinds for
expressions, table references, joins, grouping, and ordering.

Consequences. The parser is about 1,500 lines and easy to debug. Error
recovery is limited to the first error; the parser stops instead of collecting
multiple errors. That is acceptable for a shell and a library that returns a
typed error.

## ADR-0002: 4 KB pages and an LRU buffer pool

Status: accepted.

Context. Page size trades transfer efficiency against memory granularity. A
buffer pool policy trades hit rate against implementation complexity.

Decision. Use 4 KB pages, a slot directory, and a per-page checksum. Use an LRU
buffer pool with pin counts and a dirty flag.

Consequences. 4 KB matches the operating system page size and keeps page I/O
simple. LRU is easy to reason about but can thrash on a scan larger than the
pool; the benchmark shows a 12.5% hit rate for a 4,096-page scan in 512
frames. Clock or ARC would be the next step for mixed workloads.

## ADR-0003: version-chain MVCC

Status: accepted.

Context. Snapshot isolation needs a way for a reader to see a consistent
snapshot while writers create new versions. Two common designs are version
chains and undo logs.

Decision. Use version chains attached to rows. A transaction ID stamps each
version. A snapshot records the visible transaction set. A write checks for a
newer committed version and raises a conflict. A wait-for graph detects
deadlocks.

Consequences. Reads do not block writes and writers do not block readers. A
long-running snapshot keeps old versions alive, which grows the chain. The
current implementation does not have a vacuum process; a production version
would need one.

## ADR-0004: hash join as the default

Status: accepted for 1.0.0.

Context. Hash join is good for large unsorted inputs. Nested loop is good when
the outer side is small and the inner side has an index. A cost model can
choose between them.

Decision. Implement hash join as the default for equijoins and nested loop as
the alternative when the outer side is estimated to be small or an index probe
is available.

Consequences. Hash join is simple and fast for the TPC-H joins, but it
materializes the build side and allocates heavily. The cost model sometimes
chooses hash join where PostgreSQL chooses a nested loop because the
selectivity estimate is off. Better statistics are the fix.

## ADR-0005: equi-depth histograms

Status: accepted.

Context. Selectivity estimation needs a summary of a column's distribution.
Equi-height histograms are more accurate for skewed data than a single min/max
range.

Decision. Build an equi-depth histogram per indexed column when statistics are
collected. Range selectivity is the fraction of buckets that overlap the
range; equality selectivity is the inverse of the distinct count.

Consequences. The estimates are better than min/max alone but still coarse for
correlated columns and for range predicates that span many buckets. The
optimizer's q3 estimate of one row for a date range that matches thousands is
an example of the limitation.

## ADR-0006: spill-to-disk with a memory budget

Status: accepted.

Context. A sort or aggregate larger than memory must either fail or spill.

Decision. Give the executor a configurable memory budget. A sort writes runs
to temporary files and merges them. An aggregate partitions the hash table to
disk when the budget is exceeded.

Consequences. Large queries complete instead of failing. Spill I/O is slower
than in-memory work and the temporary files must be cleaned up on error. The
current implementation writes to the operating system temporary directory.

## ADR-0007: row-at-a-time executor

Status: accepted for 1.0.0.

Context. A vectorized executor processes batches and reduces interpretation
overhead. A row-at-a-time executor is simpler and easier to debug.

Decision. Use a pull-based row-at-a-time executor with operator nodes for
filter, project, join, aggregate, sort, and limit.

Consequences. The executor is correct and readable, but it allocates per row
and spends time in the interpreter loop. A vectorized executor is the main
performance upgrade path for 1.1.
