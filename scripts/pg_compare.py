#!/usr/bin/env python3
"""Load the exported TPC-H CSVs into PostgreSQL and capture EXPLAIN plans.

The server is an embedded PostgreSQL from the pgserver package. The script
writes JSON and text plans under docs/plans/postgres and a timing CSV.
"""
import csv
import json
import pathlib
import subprocess
import sys

import pgserver

PGDATA = pathlib.Path("/home/z/my-project/work/pgdata")
CSV_DIR = pathlib.Path("/tmp/kestrel-tpch")
ROOT = pathlib.Path(__file__).resolve().parent.parent
KESTREL = ROOT / "docs" / "plans" / "kestrel"
OUT = ROOT / "docs" / "plans" / "postgres"
PSQL = pathlib.Path(pgserver.__file__).parent / "pginstall" / "bin" / "psql"


def run_sql(sql: str) -> str:
    cmd = [
        str(PSQL), "-h", str(PGDATA), "-U", "postgres", "-d", "postgres",
        "-t", "-A", "-v", "ON_ERROR_STOP=1", "-c", sql,
    ]
    proc = subprocess.run(cmd, capture_output=True, text=True)
    if proc.returncode != 0:
        raise RuntimeError(proc.stderr.strip())
    return proc.stdout

DDL = """
DROP TABLE IF EXISTS lineitem, orders, partsupplier, part, customer, supplier, nation, region CASCADE;
CREATE TABLE region (r_regionkey INT PRIMARY KEY, r_name TEXT NOT NULL, r_comment TEXT);
CREATE TABLE nation (n_nationkey INT PRIMARY KEY, n_name TEXT NOT NULL, n_regionkey INT NOT NULL);
CREATE TABLE supplier (s_suppkey INT PRIMARY KEY, s_name TEXT NOT NULL, s_nationkey INT NOT NULL);
CREATE TABLE customer (c_custkey INT PRIMARY KEY, c_name TEXT NOT NULL, c_nationkey INT NOT NULL);
CREATE TABLE part (p_partkey INT PRIMARY KEY, p_name TEXT NOT NULL, p_mfgr TEXT, p_retailprice DOUBLE PRECISION);
CREATE TABLE partsupplier (ps_partkey INT, ps_suppkey INT, ps_supplycost DOUBLE PRECISION, ps_availqty INT);
CREATE TABLE orders (o_orderkey INT PRIMARY KEY, o_custkey INT NOT NULL, o_orderstatus TEXT, o_totalprice DOUBLE PRECISION, o_orderdate TEXT NOT NULL);
CREATE TABLE lineitem (l_orderkey INT NOT NULL, l_partkey INT NOT NULL, l_suppkey INT NOT NULL, l_quantity DOUBLE PRECISION, l_extendedprice DOUBLE PRECISION, l_discount DOUBLE PRECISION, l_shipdate TEXT NOT NULL);
CREATE INDEX orders_cust ON orders (o_custkey);
CREATE INDEX orders_date ON orders (o_orderdate);
CREATE INDEX lineitem_order ON lineitem (l_orderkey);
CREATE INDEX lineitem_ship ON lineitem (l_shipdate);
CREATE INDEX lineitem_supp ON lineitem (l_suppkey);
CREATE INDEX customer_nation ON customer (c_nationkey);
CREATE INDEX supplier_nation ON supplier (s_nationkey);
"""

TABLES = ["region", "nation", "supplier", "customer", "part", "partsupplier", "orders", "lineitem"]


def main():
    OUT.mkdir(parents=True, exist_ok=True)
    srv = pgserver.get_server(PGDATA, cleanup_mode="stop")
    print(run_sql("select version();").strip())
    run_sql(DDL)
    for table in TABLES:
        path = CSV_DIR / f"{table}.csv"
        run_sql(f"COPY {table} FROM '{path}' WITH (FORMAT csv, HEADER true)")
        count = run_sql(f"select count(*) from {table};").strip()
        print(f"{table:>12}: {count} rows")
    run_sql("ANALYZE;")

    rows = []
    for sql_path in sorted(KESTREL.glob("*.sql")):
        name = sql_path.stem
        sql = sql_path.read_text().strip().rstrip(";")
        text = run_sql(f"EXPLAIN (ANALYZE, BUFFERS) {sql}")
        (OUT / f"{name}.explain.txt").write_text(text)
        raw = run_sql(f"EXPLAIN (ANALYZE, BUFFERS, FORMAT JSON) {sql}")
        (OUT / f"{name}.json").write_text(raw)
        plan = json.loads(raw)[0]
        exec_ms = float(plan["Execution Time"])
        rows.append((name, exec_ms))
        print(f"{name:<28} {exec_ms:9.3f} ms")

    with (OUT / "postgres_timings.csv").open("w", newline="") as f:
        w = csv.writer(f)
        w.writerow(["query", "postgres_ms"])
        for name, ms in rows:
            w.writerow([name, f"{ms:.3f}"])
    print(f"wrote {len(rows)} plans to {OUT}")


if __name__ == "__main__":
    sys.exit(main())
