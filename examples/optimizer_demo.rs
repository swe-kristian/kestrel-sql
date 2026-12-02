// Copyright (c) 2026 Kristian Raymund A. Espedido
// SPDX-License-Identifier: Apache-2.0

//! Optimizer demo: runs the same queries with every optimization disabled
//! and with the default configuration, then reports wall-clock times and the
//! plans each side produced.
//!
//! Run with `cargo run --release --example optimizer_demo`. The naive
//! configuration disables rule-based rewrites, index scans, hash joins, and
//! join reordering, so every scan is sequential and every join is a nested
//! loop in FROM-clause order.

use std::time::{Duration, Instant};

use kestrel_sql::optimizer::OptimizerOptions;
use kestrel_sql::{tpch, Config, Database};

const SF: f64 = 0.01;
const DEMO_QUERIES: &[(&str, &str)] = tpch::DEMO_QUERIES;

fn open(off: bool) -> Database {
    let config = Config {
        sync_commits: false,
        buffer_frames: 512,
        optimizer: if off {
            OptimizerOptions {
                enable_rules: false,
                enable_index_scan: false,
                enable_hash_join: false,
                enable_join_reorder: false,
                max_dp_relations: 8,
            }
        } else {
            OptimizerOptions::default()
        },
        ..Config::default()
    };
    let mut db = Database::open_with(config).expect("open database");
    let stats = tpch::load(&mut db, SF).expect("load tpch data");
    eprintln!(
        "loaded {} rows at SF {SF} in {:.2}s ({})",
        stats.rows,
        stats.seconds,
        if off { "naive" } else { "optimized" }
    );
    db
}

/// Best of up to `runs` executions, stopping early once `budget` elapses.
fn time_query(
    db: &mut Database,
    sql: &str,
    runs: usize,
    budget: Duration,
) -> (Duration, Vec<Vec<kestrel_sql::Value>>) {
    let _ = db.execute_simple(sql).expect("warm-up query");
    let mut best = Duration::MAX;
    let mut rows = Vec::new();
    let start = Instant::now();
    for _ in 0..runs {
        let t = Instant::now();
        let result = db.execute_simple(sql).expect("query");
        best = best.min(t.elapsed());
        rows = result[0].rows.clone();
        if start.elapsed() > budget {
            break;
        }
    }
    (best, rows)
}

fn explain(db: &mut Database, sql: &str) -> String {
    let result = db
        .execute_simple(&format!("EXPLAIN {sql}"))
        .expect("explain");
    result[0].raw.clone().unwrap_or_default()
}

fn main() {
    let mut naive = open(true);
    let mut optimized = open(false);
    println!(
        "\n{:44} {:>12} {:>14} {:>9}",
        "query", "naive ms", "optimized ms", "speedup"
    );
    println!("{}", "-".repeat(84));
    let mut results = Vec::new();
    for (name, sql) in DEMO_QUERIES {
        let (naive_time, naive_rows) = time_query(&mut naive, sql, 2, Duration::from_secs(20));
        let (opt_time, opt_rows) = time_query(&mut optimized, sql, 5, Duration::from_secs(10));
        assert_eq!(naive_rows, opt_rows, "{name}: results differ");
        let speedup = naive_time.as_secs_f64() / opt_time.as_secs_f64().max(1e-9);
        println!(
            "{:44} {:>12.3} {:>14.3} {:>8.1}x",
            name,
            naive_time.as_secs_f64() * 1e3,
            opt_time.as_secs_f64() * 1e3,
            speedup
        );
        results.push((name.to_string(), naive_time, opt_time));
    }
    println!(
        "\nGeometric mean speedup: {:.1}x over {} queries",
        results
            .iter()
            .map(|(_, n, o)| n.as_secs_f64() / o.as_secs_f64().max(1e-9))
            .product::<f64>()
            .powf(1.0 / results.len() as f64),
        results.len()
    );
    println!("\nPlans (naive first, then optimized):");
    for (name, sql) in DEMO_QUERIES {
        println!(
            "\n== {name}\n-- {sql}\n-- naive\n{}\n-- optimized\n{}",
            explain(&mut naive, sql),
            explain(&mut optimized, sql)
        );
    }
}
