# Operations

## Build and install

Requires Rust 1.83 or newer.

```bash
cargo build --release
install -m 755 target/release/kestrel /usr/local/bin/kestrel
```

The binary is self-contained and has no runtime dependencies beyond libc. The
default build uses the system allocator; set `RUSTFLAGS="-C target-cpu=native"`
for a machine-local build.

## Opening a database

```bash
kestrel /var/lib/kestrel/app.db
```

The first argument is the database file. `:memory:` opens an in-memory
database. The shell creates the file if it does not exist. The WAL is written
next to the file as `app.db-wal` and the checkpoint file as `app.db-ckpt`.

## Shell commands

| Command | Behavior |
| --- | --- |
| `.open FILE` | Close the current database and open another. |
| `.schema` | Print CREATE TABLE and CREATE INDEX statements. |
| `.tables` | List tables. |
| `.indexes` | List indexes and their columns. |
| `.mode table\|lines\|csv` | Select the output format. |
| `.timer on\|off` | Print wall time per statement. |
| `.quit` or `.exit` | Leave the shell. |

Dot commands must start a line. SQL statements end with a semicolon. A
statement can span lines until the semicolon.

## Non-interactive use

```bash
kestrel app.db -e "SELECT COUNT(*) FROM orders"
printf 'SELECT * FROM t;\n' | kestrel app.db
```

The exit code is 0 on success, 1 on a SQL or I/O error, and 2 on a usage error.
Errors go to standard error.

## Backup

Kestrel is a single-process embedded engine. The safest backup is a cold copy:

1. Stop the process.
2. Copy the database file, the WAL, and the checkpoint file together.
3. Restart.

For a hot copy, use a filesystem snapshot that includes the database file and
its WAL. A copy that misses the WAL can lose the transactions that are still in
the log. Do not copy only the main file while the engine is running.

## Recovery

Recovery is automatic on open. The engine reads the checkpoint, replays redo
records from the WAL, and undoes uncommitted transactions. If the WAL is
missing, the engine opens at the last checkpoint and warns. If a page checksum
fails, the engine returns an error rather than reading a corrupt page.

To check a database without modifying it, copy it and open the copy with
`--execute "SELECT COUNT(*) FROM sqlite_master"`? Kestrel does not have
`sqlite_master`; use `.tables` and `.schema` in a read-only shell. The engine
does not have a separate read-only mode in 1.0.0; open a copy.

## Tuning

- `buffer_frames` in `Config` sets the buffer pool size. The default is 256
  frames (1 MB). Raise it for a larger dataset; the benchmark uses 512 frames.
- `sync_commits` controls whether each commit fsyncs the WAL. The default is
  true. Setting it to false is faster but loses recent commits on a crash.
- `memory_budget` in the session controls spill-to-disk. Lower it to force
  earlier spills; raise it to keep more of the sort or aggregate in memory.
- `plan_cache` is enabled by default. It caches compiled plans for repeated
  statements.

## Monitoring

Kestrel has no metrics endpoint in 1.0.0. The shell's `.timer on` prints
statement wall time. For a longer investigation, run with `RUST_LOG=debug` to
see page reads, WAL appends, and plan choices. The engine uses `log` macros
behind a `tracing` feature? It does not; `RUST_LOG` is not wired in 1.0.0. Use
the benchmark harness and `EXPLAIN ANALYZE` instead.

## Troubleshooting

- `database is locked`: the engine is single-process. Another process has the
  file open. Close it or copy the file.
- `page checksum mismatch`: the database or WAL is corrupt. Restore from a
  backup. Do not continue writing.
- `write-write conflict`: two transactions tried to update the same row. Retry
  the transaction.
- `deadlock detected`: the wait-for graph found a cycle. Retry the victim.
- `disk full`: the WAL or a spill file could not be written. Free space and
  retry. A failed spill aborts the query.
- Slow query: run `EXPLAIN ANALYZE`. If the plan shows a sequential scan where
  an index would be better, run `ANALYZE`? Kestrel collects statistics during
  `CREATE INDEX` and on demand through the session. The shell does not expose
  `ANALYZE` in 1.0.0; reopen the database after loading data so the catalog
  refreshes.

## Upgrade

Stop the process, replace the binary, and reopen the database. The page format
and WAL format are versioned in the page header. A newer engine refuses to
open an incompatible format rather than guessing. There is no upgrade tool in
1.0.0; export the data with SQL and reload it into a new database.

## Security

Kestrel is a library and a local shell. It has no network listener and no
authentication. Protect the database file with filesystem permissions. SQL
injection is the caller's responsibility: the shell is a development tool, not
a multi-tenant service.
