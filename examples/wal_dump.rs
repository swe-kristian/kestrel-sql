// Copyright (c) 2026 Kristian Raymund A. Espedido
// SPDX-License-Identifier: Apache-2.0

//! Print every record of a Kestrel write-ahead log. Use it after a crash or
//! when a file will not open: the dump shows which transactions have commit
//! records and which pages carry redo.
//!
//! Run with `cargo run --release --example wal_dump -- path/to/db.wal`.

use kestrel_sql::storage::wal::{decode_all, WalRecord};

fn main() {
    let Some(path) = std::env::args().nth(1) else {
        eprintln!("usage: wal_dump <database>.wal");
        std::process::exit(2);
    };
    let data = match std::fs::read(&path) {
        Ok(d) => d,
        Err(e) => {
            eprintln!("cannot read {path}: {e}");
            std::process::exit(1);
        }
    };
    println!("{path}: {} bytes", data.len());
    let records = match decode_all(&data) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("decode failed: {e}");
            std::process::exit(1);
        }
    };
    for (lsn, rec) in records {
        match rec {
            WalRecord::PageDelta {
                tx, page, deltas, ..
            }
            | WalRecord::Clr {
                tx, page, deltas, ..
            } => {
                let deltas_len = deltas.len();
                let bytes: usize = deltas.iter().map(|d| d.old.len() + d.new.len()).sum();
                println!("{lsn:>9}  PageDelta  tx={tx:<6} page={page:<6} deltas={deltas_len:<3} bytes={bytes}");
            }
            WalRecord::Checkpoint {
                active,
                committed,
                aborted,
                next_tx,
                lsn_base,
            } => {
                println!(
                    "{lsn:>9}  Checkpoint active={} committed={} aborted={} next_tx={next_tx} lsn_base={lsn_base}",
                    active.len(),
                    committed.len(),
                    aborted.len()
                );
            }
            other => println!("{lsn:>9}  {other:?}"),
        }
    }
}
