// Copyright (c) 2026 Kristian Raymund A. Espedido
// SPDX-License-Identifier: Apache-2.0

//! Sort with three strategies: bounded top-N heap when a small LIMIT is
//! known, in-memory sort when the input fits the budget, and external merge
//! sort with spilled runs otherwise. NULLs order first ascending.
//!
//! Each row is reduced to one comparator byte string: every key value is
//! order-preserving encoded and inverted for DESC keys, so ordering is a
//! plain lexicographic comparison and spilled runs need no key decoding.

use std::cmp::Ordering;
use std::collections::BinaryHeap;
use std::fs::File;
use std::io::{BufReader, BufWriter, Read, Write};
use std::path::PathBuf;

use crate::encoding::{decode_row, encode_key, encode_row_full};
use crate::error::{KestrelError, Result};
use crate::logical::SortKey;
use crate::types::Value;

use super::{eval, ExecContext, Executor, Row};

fn comparator_bytes(keys: &[SortKey], values: &[Value]) -> Vec<u8> {
    let mut out = Vec::new();
    for (k, v) in keys.iter().zip(values) {
        let start = out.len();
        encode_key(v, &mut out);
        if !k.asc {
            for b in &mut out[start..] {
                *b = !*b;
            }
        }
    }
    out
}

struct Item {
    cmp: Vec<u8>,
    row: Row,
}

impl PartialEq for Item {
    fn eq(&self, other: &Self) -> bool {
        self.cmp == other.cmp
    }
}
impl Eq for Item {}
impl PartialOrd for Item {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for Item {
    fn cmp(&self, other: &Self) -> Ordering {
        self.cmp.cmp(&other.cmp)
    }
}

struct Head {
    item: Item,
    run: usize,
}

impl PartialEq for Head {
    fn eq(&self, other: &Self) -> bool {
        self.item == other.item
    }
}
impl Eq for Head {}
impl PartialOrd for Head {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for Head {
    fn cmp(&self, other: &Self) -> Ordering {
        self.item.cmp(&other.item)
    }
}

enum State {
    Drain,
    Emit(std::vec::IntoIter<Row>),
    Merge {
        heads: BinaryHeap<std::cmp::Reverse<Head>>,
        runs: Vec<RunReader>,
        remaining: u64,
    },
}

struct RunReader {
    reader: BufReader<File>,
}

impl RunReader {
    fn next(&mut self) -> Result<Option<Item>> {
        let mut record = Vec::new();
        for _ in 0..2 {
            let mut len = [0u8; 4];
            if self.reader.read_exact(&mut len).is_err() {
                if record.is_empty() {
                    return Ok(None);
                }
                return Err(KestrelError::storage("truncated sort spill record"));
            }
            let mut part = vec![0u8; u32::from_be_bytes(len) as usize];
            self.reader
                .read_exact(&mut part)
                .map_err(|e| KestrelError::io_at("read sort spill run", &e))?;
            record.push((len, part));
        }
        let cmp = record.pop().map(|(_, p)| p).unwrap_or_default();
        let row_bytes = record.pop().map(|(_, p)| p).unwrap_or_default();
        Ok(Some(Item {
            cmp,
            row: Row::new(decode_row(&row_bytes)?),
        }))
    }
}

fn write_run(ctx: &mut ExecContext, items: &[Item]) -> Result<PathBuf> {
    let (path, file) = ctx.spill.new_file()?;
    let mut w = BufWriter::new(file);
    for item in items {
        let row_bytes = encode_row_full(&item.row.values);
        for part in [&row_bytes, &item.cmp] {
            w.write_all(&(part.len() as u32).to_be_bytes())
                .and_then(|_| w.write_all(part))
                .map_err(|e| KestrelError::io_at("write sort spill run", &e))?;
        }
    }
    w.flush()
        .map_err(|e| KestrelError::io_at("flush sort spill run", &e))?;
    Ok(path)
}

pub struct SortExec {
    input: Box<dyn Executor>,
    keys: Vec<SortKey>,
    limit: Option<u64>,
    state: State,
}

impl SortExec {
    pub fn new(input: Box<dyn Executor>, keys: Vec<SortKey>, limit: Option<u64>) -> Self {
        Self {
            input,
            keys,
            limit,
            state: State::Drain,
        }
    }

    fn item_of(&self, row: Row, ctx: &ExecContext) -> Result<Item> {
        let mut values = Vec::with_capacity(self.keys.len());
        for k in &self.keys {
            values.push(eval(&k.expr, &row.values, ctx.subquery_values)?);
        }
        Ok(Item {
            cmp: comparator_bytes(&self.keys, &values),
            row,
        })
    }

    fn drain(&mut self, ctx: &mut ExecContext) -> Result<()> {
        let budget = ctx.sort_budget_rows.max(16);
        if let Some(n) = self.limit.filter(|n| *n < budget as u64) {
            let mut heap: BinaryHeap<Item> = BinaryHeap::new();
            while let Some(row) = self.input.next(ctx)? {
                heap.push(self.item_of(row, ctx)?);
                if heap.len() as u64 > n {
                    heap.pop();
                }
            }
            let mut items: Vec<Item> = heap.into_iter().collect();
            items.sort();
            let rows: Vec<Row> = items.into_iter().map(|i| i.row).collect();
            self.state = State::Emit(rows.into_iter());
            return Ok(());
        }
        let mut buffer: Vec<Item> = Vec::new();
        let mut runs: Vec<PathBuf> = Vec::new();
        while let Some(row) = self.input.next(ctx)? {
            buffer.push(self.item_of(row, ctx)?);
            if buffer.len() >= budget {
                buffer.sort();
                runs.push(write_run(ctx, &buffer)?);
                buffer.clear();
            }
        }
        if runs.is_empty() {
            buffer.sort();
            let rows: Vec<Row> = buffer.into_iter().map(|i| i.row).collect();
            self.state = State::Emit(rows.into_iter());
            return Ok(());
        }
        buffer.sort();
        runs.push(write_run(ctx, &buffer)?);
        let mut readers = Vec::with_capacity(runs.len());
        let mut heads = BinaryHeap::new();
        for (i, path) in runs.iter().enumerate() {
            let file =
                File::open(path).map_err(|e| KestrelError::io_at("reopen sort spill run", &e))?;
            let mut reader = RunReader {
                reader: BufReader::new(file),
            };
            if let Some(item) = reader.next()? {
                heads.push(std::cmp::Reverse(Head { item, run: i }));
            }
            readers.push(reader);
        }
        self.state = State::Merge {
            heads,
            runs: readers,
            remaining: self.limit.unwrap_or(u64::MAX),
        };
        Ok(())
    }
}

impl Executor for SortExec {
    fn next(&mut self, ctx: &mut ExecContext) -> Result<Option<Row>> {
        match &mut self.state {
            State::Drain => {
                self.drain(ctx)?;
                self.next(ctx)
            }
            State::Emit(rows) => Ok(rows.next()),
            State::Merge {
                heads,
                runs,
                remaining,
            } => {
                if *remaining == 0 {
                    return Ok(None);
                }
                let Some(std::cmp::Reverse(head)) = heads.pop() else {
                    return Ok(None);
                };
                if let Some(item) = runs[head.run].next()? {
                    heads.push(std::cmp::Reverse(Head {
                        item,
                        run: head.run,
                    }));
                }
                *remaining -= 1;
                Ok(Some(head.item.row))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(asc: bool) -> SortKey {
        SortKey {
            expr: crate::binder::BoundExpr::Column {
                idx: 0,
                name: "k".into(),
                data_type: crate::types::DataType::Int,
                nullable: true,
                span: crate::error::Span::start(),
            },
            asc,
        }
    }

    #[test]
    fn comparator_bytes_match_total_order() {
        let asc = vec![key(true)];
        let vals = [Value::Int(5), Value::Null, Value::Int(-3), Value::Int(9)];
        let mut encoded: Vec<(Vec<u8>, &Value)> = vals
            .iter()
            .map(|v| (comparator_bytes(&asc, std::slice::from_ref(v)), v))
            .collect();
        encoded.sort_by(|a, b| a.0.cmp(&b.0));
        let order: Vec<i64> = encoded
            .iter()
            .map(|(_, v)| v.as_i64().unwrap_or(i64::MIN))
            .collect();
        assert_eq!(order, vec![i64::MIN, -3, 5, 9]);

        let desc = vec![key(false)];
        let enc_desc: Vec<Vec<u8>> = [Value::Int(1), Value::Int(9), Value::Null]
            .iter()
            .map(|v| comparator_bytes(&desc, std::slice::from_ref(v)))
            .collect();
        assert!(enc_desc[1] < enc_desc[0]);
        assert!(enc_desc[0] < enc_desc[2]);
    }
}
