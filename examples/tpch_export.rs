// Copyright (c) 2026 Kristian Raymund A. Espedido
// SPDX-License-Identifier: Apache-2.0

//! Export the TPC-H-like dataset as one CSV file per table so another engine
//! can load exactly the same rows. `scripts/compare_postgres.sh` feeds the
//! files to PostgreSQL with COPY.
//!
//! Run with `cargo run --release --example tpch_export -- [SF] [OUT_DIR]`.
//! Defaults: SF 0.01, directory `target/tpch-export`.

use std::fs;
use std::io::{BufWriter, Write};
use std::path::PathBuf;
use std::time::Instant;

use kestrel_sql::tpch;
use kestrel_sql::{Config, Database, Value};

/// (table, column list in file order). The column order matches the DDL in
/// [`tpch::load`], which is also the order the comparison script creates in
/// PostgreSQL.
const TABLES: &[(&str, &[&str])] = &[
    ("region", &["r_regionkey", "r_name", "r_comment"]),
    ("nation", &["n_nationkey", "n_name", "n_regionkey"]),
    ("supplier", &["s_suppkey", "s_name", "s_nationkey"]),
    ("customer", &["c_custkey", "c_name", "c_nationkey"]),
    ("part", &["p_partkey", "p_name", "p_mfgr", "p_retailprice"]),
    (
        "partsupplier",
        &["ps_partkey", "ps_suppkey", "ps_supplycost", "ps_availqty"],
    ),
    (
        "orders",
        &[
            "o_orderkey",
            "o_custkey",
            "o_orderstatus",
            "o_totalprice",
            "o_orderdate",
        ],
    ),
    (
        "lineitem",
        &[
            "l_orderkey",
            "l_partkey",
            "l_suppkey",
            "l_quantity",
            "l_extendedprice",
            "l_discount",
            "l_shipdate",
        ],
    ),
];

fn csv_field(v: &Value) -> String {
    if v.is_null() {
        return String::new();
    }
    let s = v.to_string();
    if s.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", s.replace('"', "\"\""))
    } else {
        s
    }
}

fn main() {
    let mut args = std::env::args().skip(1);
    let sf: f64 = args
        .next()
        .map(|a| a.parse().expect("scale factor must be a number"))
        .unwrap_or(0.01);
    let out_dir = PathBuf::from(args.next().unwrap_or_else(|| "target/tpch-export".into()));
    fs::create_dir_all(&out_dir).expect("create output directory");

    let mut db = Database::open_with(Config {
        sync_commits: false,
        buffer_frames: 512,
        ..Config::default()
    })
    .expect("open database");
    let load_start = Instant::now();
    let stats = tpch::load(&mut db, sf).expect("load TPC-H-like data");
    eprintln!(
        "loaded {} rows at SF {sf} in {:.2}s",
        stats.rows,
        load_start.elapsed().as_secs_f64()
    );

    for (table, columns) in TABLES {
        let path = out_dir.join(format!("{table}.csv"));
        let file = fs::File::create(&path).expect("create csv file");
        let mut out = BufWriter::new(file);
        writeln!(out, "{}", columns.join(",")).expect("write header");
        let result = db
            .execute_simple(&format!("SELECT {} FROM {table}", columns.join(", ")))
            .expect("export query");
        let rows = &result[0].rows;
        for row in rows {
            let line: Vec<String> = row.iter().map(csv_field).collect();
            writeln!(out, "{}", line.join(",")).expect("write row");
        }
        out.flush().expect("flush csv");
        println!("{table:>12}: {:>8} rows -> {}", rows.len(), path.display());
    }
}
