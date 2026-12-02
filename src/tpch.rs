// Copyright (c) 2026 Kristian Raymund A. Espedido
// SPDX-License-Identifier: Apache-2.0

//! Deterministic TPC-H-like data generator and query set.
//!
//! The schema follows the TPC-H tables and key relationships; column lists
//! are trimmed to what the engine's SQL subset needs. Row counts follow the
//! TPC-H scale factors: `orders = 1_500_000 * sf`, `lineitem = 4 * orders`,
//! `customer = 150_000 * sf`, `part = 200_000 * sf`, `supplier = 10_000 * sf`.
//! Values come from a splitmix64 stream seeded by the scale factor, so a
//! given scale factor always produces the same database.
//!
//! This module is a benchmark helper. The engine never imports it.

use crate::error::Result;
use crate::{Config, Database};

/// Number of rows per INSERT statement; larger batches amortize parsing.
const BATCH: usize = 400;

pub struct Rng(pub u64);

impl Rng {
    pub fn new(seed: u64) -> Self {
        Self(seed.wrapping_mul(0x9E3779B97F4A7C15) ^ 0xD1B54A32D192ED03)
    }

    pub fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E3779B97F4A7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58476D1CE4E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D049BB133111EB);
        z ^ (z >> 31)
    }

    pub fn below(&mut self, n: u64) -> u64 {
        self.next_u64() % n.max(1)
    }

    pub fn text(&mut self, len: usize) -> String {
        const SYLLABLES: [&str; 16] = [
            "al", "be", "con", "de", "el", "fu", "ga", "ha", "in", "ju", "ki", "lo", "mo", "nu",
            "or", "pa",
        ];
        let mut out = String::new();
        while out.len() < len {
            out.push_str(SYLLABLES[self.below(16) as usize]);
        }
        out.truncate(len);
        out
    }

    pub fn money(&mut self, low: f64, high: f64) -> f64 {
        let f = (self.next_u64() % 10_000) as f64 / 10_000.0;
        (low + f * (high - low) * 100.0).round() / 100.0
    }

    pub fn date(&mut self, year: i64, day_span: u64) -> String {
        let day = 1 + self.below(day_span);
        let month = 1 + day / 28;
        format!("{year:04}-{month:02}-{day:02}")
    }
}

fn exec(db: &mut Database, sql: &str) -> Result<()> {
    db.execute_simple(sql).map(|_| ())
}

fn insert_batches(
    db: &mut Database,
    prefix: &str,
    rows: impl Iterator<Item = String>,
) -> Result<u64> {
    let mut count = 0u64;
    let mut batch: Vec<String> = Vec::with_capacity(BATCH);
    for row in rows {
        batch.push(row);
        if batch.len() == BATCH {
            exec(db, &format!("{prefix} VALUES {}", batch.join(", ")))?;
            count += batch.len() as u64;
            batch.clear();
        }
    }
    if !batch.is_empty() {
        exec(db, &format!("{prefix} VALUES {}", batch.join(", ")))?;
        count += batch.len() as u64;
    }
    Ok(count)
}

pub struct LoadStats {
    pub rows: u64,
    pub seconds: f64,
}

/// Create the schema, load `sf` scale-factor rows, and build indexes.
pub fn load(db: &mut Database, sf: f64) -> Result<LoadStats> {
    let start = std::time::Instant::now();
    for ddl in [
        "CREATE TABLE region (r_regionkey INT PRIMARY KEY, r_name TEXT NOT NULL, r_comment TEXT)",
        "CREATE TABLE nation (n_nationkey INT PRIMARY KEY, n_name TEXT NOT NULL, n_regionkey INT NOT NULL)",
        "CREATE TABLE supplier (s_suppkey INT PRIMARY KEY, s_name TEXT NOT NULL, s_nationkey INT NOT NULL)",
        "CREATE TABLE customer (c_custkey INT PRIMARY KEY, c_name TEXT NOT NULL, c_nationkey INT NOT NULL)",
        "CREATE TABLE part (p_partkey INT PRIMARY KEY, p_name TEXT NOT NULL, p_mfgr TEXT, p_retailprice DOUBLE)",
        "CREATE TABLE partsupplier (ps_partkey INT, ps_suppkey INT, ps_supplycost DOUBLE, ps_availqty INT)",
        "CREATE TABLE orders (o_orderkey INT PRIMARY KEY, o_custkey INT NOT NULL, o_orderstatus TEXT, o_totalprice DOUBLE, o_orderdate TEXT NOT NULL)",
        "CREATE TABLE lineitem (l_orderkey INT NOT NULL, l_partkey INT NOT NULL, l_suppkey INT NOT NULL, l_quantity DOUBLE, l_extendedprice DOUBLE, l_discount DOUBLE, l_shipdate TEXT NOT NULL)",
    ] {
        exec(db, ddl)?;
    }
    let mut rng = Rng::new((sf * 1000.0) as u64 | 1);
    let regions = 5u64;
    let nations = 25u64;
    let suppliers = (10_000.0 * sf).max(10.0) as u64;
    let customers = (150_000.0 * sf).max(100.0) as u64;
    let parts = (200_000.0 * sf).max(200.0) as u64;
    let orders = (1_500_000.0 * sf).max(1_000.0) as u64;

    let mut rows = 0u64;
    rows += insert_batches(
        db,
        "INSERT INTO region (r_regionkey, r_name, r_comment)",
        (0..regions).map(|i| format!("({}, '{}', '{}')", i, rng.text(12), rng.text(40))),
    )?;
    rows += insert_batches(
        db,
        "INSERT INTO nation (n_nationkey, n_name, n_regionkey)",
        (0..nations).map(|i| {
            let region = i % regions;
            format!("({}, '{}', {})", i, rng.text(14), region)
        }),
    )?;
    rows += insert_batches(
        db,
        "INSERT INTO supplier (s_suppkey, s_name, s_nationkey)",
        (0..suppliers).map(|i| {
            let nation = i % nations;
            format!("({}, '{}', {})", i + 1, rng.text(22), nation)
        }),
    )?;
    rows += insert_batches(
        db,
        "INSERT INTO customer (c_custkey, c_name, c_nationkey)",
        (0..customers).map(|i| {
            let nation = i % nations;
            format!("({}, '{}', {})", i + 1, rng.text(24), nation)
        }),
    )?;
    rows += insert_batches(
        db,
        "INSERT INTO part (p_partkey, p_name, p_mfgr, p_retailprice)",
        (0..parts).map(|i| {
            format!(
                "({}, '{}', '{}', {})",
                i + 1,
                rng.text(30),
                rng.text(10),
                rng.money(1.0, 2000.0)
            )
        }),
    )?;
    rows += insert_batches(
        db,
        "INSERT INTO partsupplier (ps_partkey, ps_suppkey, ps_supplycost, ps_availqty)",
        (0..parts * 2).map(|i| {
            let part = i / 2 + 1;
            let supplier = rng.below(suppliers) + 1;
            format!(
                "({}, {}, {}, {})",
                part,
                supplier,
                rng.money(1.0, 1000.0),
                rng.below(10_000) + 1
            )
        }),
    )?;
    rows += insert_batches(
        db,
        "INSERT INTO orders (o_orderkey, o_custkey, o_orderstatus, o_totalprice, o_orderdate)",
        (0..orders).map(|i| {
            let status = ["O", "F", "P"][(i % 3) as usize];
            format!(
                "({}, {}, '{}', {}, '{}')",
                i + 1,
                rng.below(customers) + 1,
                status,
                rng.money(100.0, 400_000.0),
                rng.date(1993, 365 * 5)
            )
        }),
    )?;
    let lineitems = orders * 4;
    rows += insert_batches(
        db,
        "INSERT INTO lineitem (l_orderkey, l_partkey, l_suppkey, l_quantity, l_extendedprice, l_discount, l_shipdate)",
        (0..lineitems).map(|i| {
            let order = i / 4 + 1;
            let part = rng.below(parts) + 1;
            format!(
                "({}, {}, {}, {}, {}, {}, '{}')",
                order,
                part,
                rng.below(suppliers) + 1,
                rng.below(50) + 1,
                rng.money(100.0, 120_000.0),
                (rng.below(10) as f64) / 100.0,
                rng.date(1993, 365 * 5)
            )
        }),
    )?;
    for ddl in [
        "CREATE INDEX orders_cust ON orders (o_custkey)",
        "CREATE INDEX orders_date ON orders (o_orderdate)",
        "CREATE INDEX lineitem_order ON lineitem (l_orderkey)",
        "CREATE INDEX lineitem_ship ON lineitem (l_shipdate)",
        "CREATE INDEX lineitem_supp ON lineitem (l_suppkey)",
        "CREATE INDEX customer_nation ON customer (c_nationkey)",
        "CREATE INDEX supplier_nation ON supplier (s_nationkey)",
    ] {
        exec(db, ddl)?;
    }
    exec(db, "ANALYZE")?;
    Ok(LoadStats {
        rows,
        seconds: start.elapsed().as_secs_f64(),
    })
}

/// Open an in-memory database loaded at `sf` with fsync disabled.
pub fn open_loaded(sf: f64) -> Result<(Database, LoadStats)> {
    let mut db = Database::open_with(Config {
        sync_commits: false,
        buffer_frames: 512,
        ..Config::default()
    })?;
    let stats = load(&mut db, sf)?;
    Ok((db, stats))
}

/// TPC-H-like query set: (name, SQL). Every query runs against the schema
/// created by [`load`].
pub const QUERIES: &[(&str, &str)] = &[
    (
        "q1_order_status_summary",
        "SELECT o_orderstatus, COUNT(*) AS order_count, SUM(o_totalprice) AS revenue \
         FROM orders WHERE o_orderdate BETWEEN '1994-01-01' AND '1997-12-31' \
         GROUP BY o_orderstatus ORDER BY o_orderstatus",
    ),
    (
        "q3_shipping_priority",
        "SELECT c.c_name, o.o_orderkey, SUM(l.l_extendedprice * (1 - l.l_discount)) AS revenue, o.o_orderdate \
         FROM orders o JOIN lineitem l ON o.o_orderkey = l.l_orderkey \
         JOIN customer c ON o.o_custkey = c.c_custkey \
         WHERE o.o_orderdate BETWEEN '1995-01-01' AND '1995-12-31' \
         GROUP BY c.c_name, o.o_orderkey, o.o_orderdate \
         ORDER BY revenue DESC LIMIT 20",
    ),
    (
        "q5_supplier_volume",
        "SELECT n.n_name, SUM(l.l_extendedprice * (1 - l.l_discount)) AS revenue \
         FROM lineitem l JOIN supplier s ON l.l_suppkey = s.s_suppkey \
         JOIN orders o ON l.l_orderkey = o.o_orderkey \
         JOIN customer c ON o.o_custkey = c.c_custkey \
         JOIN nation n ON s.s_nationkey = n.n_nationkey \
         JOIN region r ON n.n_regionkey = r.r_regionkey \
         WHERE r.r_name <> '' AND o.o_orderdate BETWEEN '1994-01-01' AND '1995-12-31' \
         GROUP BY n.n_name ORDER BY revenue DESC",
    ),
    (
        "q6_forecast_revenue_change",
        "SELECT SUM(l.l_extendedprice * (1 - l.l_discount)) AS revenue \
         FROM lineitem l WHERE l.l_shipdate BETWEEN '1994-01-01' AND '1994-12-31' \
         AND l.l_discount BETWEEN 0.02 AND 0.06 AND l.l_quantity < 30",
    ),
    (
        "q9_nation_profit",
        "SELECT n.n_name, SUM(l.l_extendedprice * (1 - l.l_discount) - ps.ps_supplycost * l.l_quantity) AS profit \
         FROM lineitem l JOIN partsupplier ps ON l.l_partkey = ps.ps_partkey AND l.l_suppkey = ps.ps_suppkey \
         JOIN supplier s ON l.l_suppkey = s.s_suppkey JOIN nation n ON s.s_nationkey = n.n_nationkey \
         WHERE l.l_shipdate BETWEEN '1994-01-01' AND '1995-12-31' \
         GROUP BY n.n_name ORDER BY profit DESC",
    ),
];

/// Queries used by `optimizer_demo` and the PostgreSQL plan comparison. Each
/// one exercises a different optimizer decision: index vs seq scan, top-N,
/// join order and hash join with pushdown, and a range scan on a date index.
pub const DEMO_QUERIES: &[(&str, &str)] = &[
    (
        "d1_point_lookup",
        "SELECT o_orderkey, o_totalprice FROM orders WHERE o_orderkey = 12345",
    ),
    (
        "d2_top_n",
        "SELECT o_orderkey, o_totalprice FROM orders \
         ORDER BY o_totalprice DESC, o_orderkey LIMIT 10",
    ),
    (
        "d3_three_way_join",
        "SELECT c.c_name, COUNT(*) AS n FROM customer c \
         JOIN orders o ON o.o_custkey = c.c_custkey \
         WHERE c.c_nationkey = 4 GROUP BY c.c_name \
         ORDER BY n DESC, c.c_name LIMIT 5",
    ),
    (
        "d4_date_range",
        "SELECT COUNT(*) FROM lineitem WHERE l_shipdate BETWEEN '1995-06-01' AND '1995-06-30'",
    ),
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deterministic_rng() {
        let mut a = Rng::new(7);
        let mut b = Rng::new(7);
        for _ in 0..16 {
            assert_eq!(a.next_u64(), b.next_u64());
        }
        let mut c = Rng::new(7);
        assert_ne!(c.next_u64(), Rng::new(8).next_u64());
    }

    #[test]
    fn tiny_scale_factor_loads_and_queries() {
        let (mut db, stats) = open_loaded(0.001).unwrap();
        assert!(stats.rows > 1_000, "rows={}", stats.rows);
        for (name, sql) in QUERIES {
            let result = db
                .execute_simple(sql)
                .unwrap_or_else(|e| panic!("{name}: {e}"));
            assert_eq!(result.len(), 1, "{name}");
        }
    }
}
