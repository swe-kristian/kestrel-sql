# Third-party notices

kestrel-sql is written in Rust and depends on a small set of crates. The
PostgreSQL comparison is a development tool, not a runtime dependency.

| Component | Version | License | Use |
| --- | --- | --- | --- |
| thiserror | 2.x | Apache-2.0 OR MIT | typed error derivation |
| crc32fast | 1.x | Apache-2.0 OR MIT | page and WAL checksums |
| criterion | 0.5 | Apache-2.0 OR MIT | benchmarks only (dev-dependency) |
| PostgreSQL | 16.2 | PostgreSQL License | plan comparison only; not linked or distributed |
| pgserver | 1.x | Apache-2.0 OR MIT | embedded PostgreSQL runner for the comparison; not linked or distributed |

The PostgreSQL binaries and the pgserver package are installed by
`scripts/pg_compare.py` into the Python environment and a scratch data
directory. They are not part of the kestrel-sql distribution and are not
covered by the kestrel-sql Apache-2.0 license.

The SQL parser, planner, executor, B+tree, buffer pool, WAL, and MVCC code are
original. No SQLite, PostgreSQL, MySQL, DuckDB, or TiDB source is included.
