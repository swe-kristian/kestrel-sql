# Benchmarks

## Environment

| Item | Value |
| --- | --- |
| CPU | 2 cores, x86-64 |
| RAM | 4 GB |
| Kernel | Linux 5.10.134 |
| OS | Debian container |
| Rust | 1.83.0 |
| PostgreSQL | 16.2 (embedded, for the plan comparison) |
| Filesystem | overlayfs |

The machine is a shared sandbox. Absolute numbers are for comparing Kestrel
with itself and with PostgreSQL on the same box, not for capacity planning.

## Optimizer versus naive execution

Dataset: TPC-H-like, scale factor 0.01, 82,630 rows. The naive plan keeps the
source join order and reads every column. The optimized plan applies predicate
pushdown, projection pruning, join reordering, and index selection.

```text
query                                            naive ms   optimized ms   speedup
------------------------------------------------------------------------------------
d1_point_lookup                                     7.143          0.019    377.7x
d2_top_n                                           16.896          9.115      1.9x
d3_three_way_join                                2017.438          8.942    225.6x
d4_date_range                                      32.766          0.020   1640.1x

Geometric mean speedup: 126.9x over 4 queries
```

Reproduce with `cargo run --release --example optimizer_demo`.

The plans for the four queries are printed by the same example. The point
lookup and date range switch from a sequential scan to an index scan. The
three-way join reorders the filtered customer table ahead of the orders scan
and switches to a hash join. The top-N query keeps a hash aggregate and a
top-5 sort, so the improvement is smaller.

## TPC-H-shaped queries at SF 0.01

Kestrel medians over 5 runs, from `cargo run --release --example tpch_plans`.
PostgreSQL timings are `EXPLAIN (ANALYZE, BUFFERS)` execution times on the
same rows and indexes, from `scripts/pg_compare.py`.

| Query | Kestrel | PostgreSQL | Ratio |
| --- | --- | --- | --- |
| q1 order status summary | 0.026 ms | 0.063 ms | 0.4x |
| q3 shipping priority | 54.583 ms | 0.089 ms | 613x slower |
| q5 supplier volume | 43.039 ms | 0.098 ms | 439x slower |
| q6 forecast revenue change | 0.032 ms | 0.027 ms | 1.2x |
| q9 nation profit | 44.288 ms | 0.109 ms | 406x slower |

Kestrel wins on q1 because the query is a single-table aggregate and the row
count is small. It loses on the join-heavy queries because its selectivity
estimate for the date filter is one row, so the cost model prefers a hash
build over index probes. PostgreSQL estimates the range correctly and uses a
nested loop with index scans. The plans are in `docs/plans/kestrel` and
`docs/plans/postgres`.

This is the main known performance gap. The fix is better statistics and a
calibration pass on the cost model, not a faster executor.

## Storage microbenchmarks

From `cargo bench --bench micro` with a 1 second warm-up and 2 second
measurement.

| Benchmark | Time |
| --- | --- |
| btree/point_lookup (1,000 keys) | 13.25 ms |
| btree/range_scan_1000 | 57.40 us |
| btree/insert_1000 | 9.32 ms |
| wal/append_memory | 55.5 ns |
| wal/append_file_no_fsync | 54.5 ns |
| wal/append_fsync | 655.9 ns |
| buffer_pool/get_page_hot | 1.80 us |
| buffer_pool/get_page_scan | 15.03 us |
| planning/bind_and_optimize_q9 | 236.1 us |
| engine/cached_plan_join_limit | 18.44 ms |

Buffer pool hit rate over one scan of 4,096 pages with 512 frames: 12.5%
(512 hits, 3,584 misses). The first micro run printed 100% because the counters
were cumulative; the benchmark now snapshots before and after the scan.

The point lookup number is 13.25 us per lookup, not per 1,000. The benchmark
loop does 1,000 lookups per iteration and Criterion reports the loop time.

## TPC-H benchmark suite

From `cargo bench --bench tpch`:

| Query | Time |
| --- | --- |
| q1 order status summary | 25.4 us |
| q3 shipping priority | 44.9 ms |
| q5 supplier volume | 44.9 ms |
| q6 forecast revenue change | 29.5 us |
| q9 nation profit | 47.3 ms |

These are the same queries as the plan comparison, measured with Criterion
rather than the example's median-of-five. The difference between 44.9 ms and
54.6 ms for q3 is run-to-run variance and the different warm-up.

## Reproduction

```bash
cargo bench --bench micro -- --warm-up-time 1 --measurement-time 2
cargo bench --bench tpch -- --warm-up-time 1 --measurement-time 2
cargo run --release --example optimizer_demo
cargo run --release --example tpch_plans -- 0.01 docs/plans/kestrel
cargo run --release --example tpch_export -- 0.01 /tmp/kestrel-tpch
python3 scripts/pg_compare.py
```

The PostgreSQL comparison requires the `pgserver` Python package. It starts an
embedded PostgreSQL 16.2, loads the exported CSVs, creates the same indexes,
and writes `docs/plans/postgres`.

## Caveats

- The dataset is TPC-H-shaped, not the official TPC-H kit. Column types are
  simplified and dates are stored as text.
- PostgreSQL's executor is mature and JIT-free but heavily optimized;
  comparing a 20k-line engine with it is a measure of distance, not a
  regression test.
- The buffer pool is 512 frames in the benchmarks. A larger pool changes the
  hit rate and the scan cost.
- The benchmarks run on 2 cores. Parallel queries were not measured.
