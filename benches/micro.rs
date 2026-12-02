// Copyright (c) 2026 Kristian Raymund A. Espedido
// SPDX-License-Identifier: Apache-2.0

//! Storage and planning microbenchmarks: B+tree insert/lookup/range scans,
//! WAL append with and without fsync, buffer pool hit rate, and the cost of
//! parsing, binding, and optimizing a multi-join query.
//!
//! Run with `cargo bench --bench micro` (see BENCHMARKS.md for results).

use std::hint::black_box;
use std::time::Duration;

use criterion::{criterion_group, criterion_main, BatchSize, Criterion};
use kestrel_sql::optimizer::Optimizer;
use kestrel_sql::sql::parser::parse_statements;
use kestrel_sql::storage::btree::{insert, search, Cursor};
use kestrel_sql::storage::wal::{Wal, WalRecord};
use kestrel_sql::storage::Storage;
use kestrel_sql::{binder::Binder, tpch};

const KEYS: u64 = 20_000;
const LOOKUPS: u64 = 1_000;

fn key(i: u64) -> Vec<u8> {
    format!("k-{i:08}").into_bytes()
}

fn loaded_tree(frames: usize) -> (Storage, u32) {
    let mut s = Storage::open(None, frames, false).expect("open storage");
    s.current_tx = Some(1);
    let mut root = 0;
    for i in 0..KEYS {
        insert(&mut s, &mut root, &key(i), i).expect("insert");
    }
    (s, root)
}

fn bench_btree(c: &mut Criterion) {
    let mut group = c.benchmark_group("btree");
    group.warm_up_time(Duration::from_millis(500));
    group.measurement_time(Duration::from_secs(3));

    {
        let (mut s, root) = loaded_tree(256);
        group.bench_function("point_lookup", |b| {
            b.iter(|| {
                for i in 0..LOOKUPS {
                    let probe = (i * 7919) % KEYS;
                    black_box(search(&mut s, root, &key(probe)).expect("search"));
                }
            })
        });
    }
    {
        let (mut s, root) = loaded_tree(256);
        group.bench_function("range_scan_1000", |b| {
            b.iter(|| {
                let low = key(10_000);
                let high = key(11_000);
                let mut cur = Cursor::seek(&mut s, root, Some(&low), Some(&high)).expect("seek");
                let mut n = 0u64;
                while cur.next(&mut s).expect("next").is_some() {
                    n += 1;
                }
                black_box(n);
            })
        });
    }
    group.bench_function("insert_1000", |b| {
        b.iter_batched(
            || {
                let mut s = Storage::open(None, 256, false).expect("open storage");
                s.current_tx = Some(1);
                (s, 0u32)
            },
            |(mut s, mut root)| {
                for i in 0..1_000u64 {
                    insert(&mut s, &mut root, &key(i), i).expect("insert");
                }
                black_box(root);
            },
            BatchSize::PerIteration,
        )
    });
    group.finish();
}

fn bench_wal(c: &mut Criterion) {
    let mut group = c.benchmark_group("wal");
    group.warm_up_time(Duration::from_millis(500));
    group.measurement_time(Duration::from_secs(3));

    let dir = std::env::temp_dir().join(format!("kestrel-wal-bench-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    let record = WalRecord::Commit { tx: 7 };

    {
        let mut wal = Wal::open(None, false).expect("memory wal");
        group.bench_function("append_memory", |b| {
            b.iter(|| {
                black_box(wal.append(&record).expect("append"));
            })
        });
    }
    {
        let path = dir.join("async.wal");
        let mut wal = Wal::open(Some(&path), false).expect("file wal");
        group.bench_function("append_file_no_fsync", |b| {
            b.iter(|| {
                black_box(wal.append(&record).expect("append"));
            })
        });
    }
    {
        let path = dir.join("sync.wal");
        let mut wal = Wal::open(Some(&path), true).expect("file wal");
        group.bench_function("append_fsync", |b| {
            b.iter(|| {
                black_box(wal.append(&record).expect("append"));
                black_box(wal.flush().expect("fsync"));
            })
        });
    }
    let _ = std::fs::remove_dir_all(&dir);
    group.finish();
}

fn bench_buffer_pool(c: &mut Criterion) {
    let mut group = c.benchmark_group("buffer_pool");
    group.warm_up_time(Duration::from_millis(500));
    group.measurement_time(Duration::from_secs(3));

    // 4,096 pages in a 512-frame pool: two sequential passes over the file
    // hold a 12.5% resident set, so the second pass still misses.
    let frames = 512;
    let pages = 4_096u32;
    let mut storage = Storage::open(None, frames, false).expect("storage");
    for _ in 0..pages {
        storage.alloc_page().expect("alloc");
    }

    group.bench_function("get_page_hot", |b| {
        let hot = 64u32;
        b.iter(|| {
            for p in 1..=hot {
                let fid = storage.pin_read(p).expect("pin");
                black_box(storage.body(fid)[0]);
                storage.unpin(fid).expect("unpin");
            }
        })
    });

    group.bench_function("get_page_scan", |b| {
        b.iter(|| {
            for p in 1..=512u32 {
                let fid = storage.pin_read(p).expect("pin");
                black_box(storage.body(fid)[0]);
                storage.unpin(fid).expect("unpin");
            }
        })
    });

    // Hit rate over one scan of the whole file with a 512-frame pool. The
    // counters are cumulative, so take a snapshot before and after the scan.
    let before = storage.stats_snapshot();
    for p in 1..=pages {
        let fid = storage.pin_read(p).expect("pin");
        storage.unpin(fid).expect("unpin");
    }
    let after = storage.stats_snapshot();
    let hits = after.hits - before.hits;
    let misses = after.misses - before.misses;
    let rate = hits as f64 / (hits + misses) as f64;
    println!(
        "buffer pool hit rate over {pages} pages with {frames} frames: {:.1}% ({} hits, {} misses)",
        rate * 100.0,
        hits,
        misses
    );
    group.finish();
}

fn bench_planning(c: &mut Criterion) {
    let mut group = c.benchmark_group("planning");
    group.warm_up_time(Duration::from_millis(500));
    group.measurement_time(Duration::from_secs(3));

    let (db, stats) = tpch::open_loaded(0.01).expect("load tpch");
    println!(
        "planning benchmark catalog: {} rows in {:.2}s",
        stats.rows, stats.seconds
    );
    let catalog = db.catalog();
    let sql = tpch::QUERIES[4].1;
    group.bench_function("bind_and_optimize_q9", |b| {
        b.iter(|| {
            let stmts = parse_statements(sql).expect("parse");
            let bound = Binder::new(catalog)
                .bind_statement(&stmts[0])
                .expect("bind");
            let query = match bound {
                kestrel_sql::binder::BoundStmt::Select(q) => q,
                _ => panic!("expected select"),
            };
            let optimized = Optimizer::default()
                .optimize(&query, catalog)
                .expect("optimize");
            black_box(optimized.node_count());
        })
    });
    group.finish();
}

fn bench_end_to_end(c: &mut Criterion) {
    let mut group = c.benchmark_group("engine");
    group.warm_up_time(Duration::from_millis(500));
    group.measurement_time(Duration::from_secs(3));

    let (mut db, _stats) = tpch::open_loaded(0.01).expect("load tpch");
    let sql = "SELECT c.c_name, COUNT(*) AS n FROM customer c \
               JOIN orders o ON o.o_custkey = c.c_custkey \
               GROUP BY c.c_name ORDER BY n DESC LIMIT 10";
    group.bench_function("cached_plan_join_limit", |b| {
        b.iter(|| {
            let result = db.execute_simple(sql).expect("query");
            black_box(result[0].rows.len());
        })
    });
    group.finish();
}

criterion_group!(
    benches,
    bench_btree,
    bench_wal,
    bench_buffer_pool,
    bench_planning,
    bench_end_to_end
);
criterion_main!(benches);
