// Copyright (c) 2026 Kristian Raymund A. Espedido
// SPDX-License-Identifier: Apache-2.0

//! Hash aggregate. Groups accumulate partial states in memory; once the group
//! count passes the budget, the map is sorted by key bytes and written to a
//! spill run, and the final output is a merge over runs that combines partial
//! states per key. Aggregates ignore NULL inputs; COUNT(*) counts rows.

use std::cmp::Ordering;
use std::collections::{BinaryHeap, HashMap};
use std::fs::File;
use std::io::{BufReader, BufWriter, Read, Write};
use std::path::PathBuf;

use crate::binder::{AggFunc, BoundExpr};
use crate::encoding::{decode_row, encode_row_full};
use crate::error::{KestrelError, Result};
use crate::types::{DataType, Value};

use super::{double_flags, eval, key_bytes, ExecContext, Executor, Row};

#[derive(Debug, Clone)]
enum State {
    Count(u64),
    SumInt(i128),
    SumFloat(f64),
    Avg { sum: f64, count: u64 },
    Min(Option<Value>),
    Max(Option<Value>),
}

const TAG_COUNT: u8 = 0;
const TAG_SUM_INT: u8 = 1;
const TAG_SUM_FLOAT: u8 = 2;
const TAG_AVG: u8 = 3;
const TAG_MIN: u8 = 4;
const TAG_MAX: u8 = 5;

impl State {
    fn new(func: AggFunc, arg_type: DataType) -> Self {
        match func {
            AggFunc::Count => Self::Count(0),
            AggFunc::Sum => {
                if arg_type == DataType::Double {
                    Self::SumFloat(0.0)
                } else {
                    Self::SumInt(0)
                }
            }
            AggFunc::Avg => Self::Avg { sum: 0.0, count: 0 },
            AggFunc::Min => Self::Min(None),
            AggFunc::Max => Self::Max(None),
        }
    }

    fn accumulate(&mut self, v: Value) -> Result<()> {
        if v.is_null() {
            return Ok(());
        }
        let numeric = |v: &Value| {
            v.as_f64()
                .ok_or_else(|| KestrelError::internal("aggregate over a non-numeric value"))
        };
        match self {
            Self::Count(n) => *n += 1,
            Self::SumInt(acc) => match v {
                Value::Int(i) => *acc += i as i128,
                Value::Double(d) => {
                    let moved = *acc as f64 + d;
                    *self = Self::SumFloat(moved);
                }
                _ => return Err(KestrelError::internal("SUM over a non-numeric value")),
            },
            Self::SumFloat(acc) => *acc += numeric(&v)?,
            Self::Avg { sum, count } => {
                *sum += numeric(&v)?;
                *count += 1;
            }
            Self::Min(cur) => {
                let take = cur
                    .as_ref()
                    .map(|c| v.total_cmp(c) == Ordering::Less)
                    .unwrap_or(true);
                if take {
                    *cur = Some(v);
                }
            }
            Self::Max(cur) => {
                let take = cur
                    .as_ref()
                    .map(|c| v.total_cmp(c) == Ordering::Greater)
                    .unwrap_or(true);
                if take {
                    *cur = Some(v);
                }
            }
        }
        Ok(())
    }

    fn combine(self, other: Self) -> Result<Self> {
        let mismatch = |a: &State, b: &State| {
            KestrelError::internal(format!("cannot combine {a:?} with {b:?}"))
        };
        Ok(match (self, other) {
            (Self::Count(a), Self::Count(b)) => Self::Count(a + b),
            (Self::SumInt(a), Self::SumInt(b)) => Self::SumInt(a + b),
            (Self::SumFloat(a), Self::SumFloat(b)) => Self::SumFloat(a + b),
            (Self::Avg { sum: a, count: ca }, Self::Avg { sum: b, count: cb }) => Self::Avg {
                sum: a + b,
                count: ca + cb,
            },
            (Self::Min(None), x) => x,
            (x, Self::Min(None)) => x,
            (Self::Min(Some(a)), Self::Min(Some(b))) => {
                Self::Min(Some(if a.total_cmp(&b) == Ordering::Less {
                    a
                } else {
                    b
                }))
            }
            (Self::Max(None), x) => x,
            (x, Self::Max(None)) => x,
            (Self::Max(Some(a)), Self::Max(Some(b))) => {
                Self::Max(Some(if a.total_cmp(&b) == Ordering::Greater {
                    a
                } else {
                    b
                }))
            }
            (a, b) => return Err(mismatch(&a, &b)),
        })
    }

    fn finalize(self, func: AggFunc) -> Result<Value> {
        Ok(match (func, self) {
            (AggFunc::Count, Self::Count(n)) => Value::Int(n as i64),
            (AggFunc::Sum, Self::SumInt(a)) => Value::Int(
                i64::try_from(a)
                    .map_err(|_| KestrelError::constraint("integer overflow in SUM"))?,
            ),
            (AggFunc::Sum, Self::SumFloat(a)) => Value::Double(a),
            (AggFunc::Avg, Self::Avg { sum, count }) => {
                if count == 0 {
                    Value::Null
                } else {
                    Value::Double(sum / count as f64)
                }
            }
            (AggFunc::Min, Self::Min(v)) | (AggFunc::Max, Self::Max(v)) => v.unwrap_or(Value::Null),
            (f, s) => {
                return Err(KestrelError::internal(format!(
                    "aggregate {f:?} has state {s:?}"
                )))
            }
        })
    }

    fn encode(&self, out: &mut Vec<u8>) {
        let tag = match self {
            Self::Count(_) => TAG_COUNT,
            Self::SumInt(_) => TAG_SUM_INT,
            Self::SumFloat(_) => TAG_SUM_FLOAT,
            Self::Avg { .. } => TAG_AVG,
            Self::Min(_) => TAG_MIN,
            Self::Max(_) => TAG_MAX,
        };
        out.push(tag);
        match self {
            Self::Count(n) => out.extend_from_slice(&n.to_be_bytes()),
            Self::SumInt(a) => out.extend_from_slice(&a.to_be_bytes()),
            Self::SumFloat(a) => out.extend_from_slice(&a.to_bits().to_be_bytes()),
            Self::Avg { sum, count } => {
                out.extend_from_slice(&sum.to_bits().to_be_bytes());
                out.extend_from_slice(&count.to_be_bytes());
            }
            Self::Min(v) | Self::Max(v) => {
                let vals: Vec<Value> = v.iter().cloned().collect();
                out.extend_from_slice(&encode_row_full(&vals));
            }
        }
    }

    fn decode(bytes: &[u8]) -> Result<Self> {
        let bad = || KestrelError::storage("corrupt aggregate spill record");
        let (&tag, rest) = bytes.split_first().ok_or_else(bad)?;
        let take8 = |r: &[u8], at: usize| -> Result<[u8; 8]> {
            r.get(at..at + 8)
                .ok_or_else(bad)?
                .try_into()
                .map_err(|_| bad())
        };
        Ok(match tag {
            TAG_COUNT => Self::Count(u64::from_be_bytes(take8(rest, 0)?)),
            TAG_SUM_INT => {
                let mut raw = [0u8; 16];
                raw[..8].copy_from_slice(&take8(rest, 0)?);
                raw[8..].copy_from_slice(&take8(rest, 8)?);
                Self::SumInt(i128::from_be_bytes(raw))
            }
            TAG_SUM_FLOAT => Self::SumFloat(f64::from_bits(u64::from_be_bytes(take8(rest, 0)?))),
            TAG_AVG => Self::Avg {
                sum: f64::from_bits(u64::from_be_bytes(take8(rest, 0)?)),
                count: u64::from_be_bytes(take8(rest, 8)?),
            },
            TAG_MIN => Self::Min(decode_row(rest)?.into_iter().next()),
            TAG_MAX => Self::Max(decode_row(rest)?.into_iter().next()),
            _ => return Err(bad()),
        })
    }
}

#[derive(Clone)]
struct Group {
    values: Vec<Value>,
    states: Vec<State>,
}

enum Phase {
    Drain,
    Emit(std::vec::IntoIter<Row>),
    Merge {
        heads: BinaryHeap<std::cmp::Reverse<Head>>,
        runs: Vec<RunReader>,
        pending: Option<(Vec<u8>, Group)>,
    },
    Done,
}

struct Head {
    key: Vec<u8>,
    group: Group,
    run: usize,
}

impl PartialEq for Head {
    fn eq(&self, other: &Self) -> bool {
        self.key == other.key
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
        self.key.cmp(&other.key)
    }
}

struct RunReader {
    reader: BufReader<File>,
}

impl RunReader {
    fn read_part(&mut self, record_started: bool) -> Result<Option<Vec<u8>>> {
        let mut len = [0u8; 4];
        if self.reader.read_exact(&mut len).is_err() {
            if record_started {
                return Err(KestrelError::storage("truncated aggregate spill record"));
            }
            return Ok(None);
        }
        let mut part = vec![0u8; u32::from_be_bytes(len) as usize];
        self.reader
            .read_exact(&mut part)
            .map_err(|e| KestrelError::io_at("read aggregate spill run", &e))?;
        Ok(Some(part))
    }

    fn next(&mut self, nstates: usize) -> Result<Option<(Vec<u8>, Group)>> {
        let Some(key) = self.read_part(false)? else {
            return Ok(None);
        };
        let values = decode_row(&self.read_part(true)?.ok_or_else(truncated)?)?;
        let states_bytes = self.read_part(true)?.ok_or_else(truncated)?;
        let mut states = Vec::with_capacity(nstates);
        let mut rest = states_bytes.as_slice();
        for _ in 0..nstates {
            let (len_bytes, tail) = rest.split_first_chunk::<4>().ok_or_else(truncated)?;
            let len = u32::from_be_bytes(*len_bytes) as usize;
            let (chunk, tail) = tail.split_at_checked(len).ok_or_else(truncated)?;
            states.push(State::decode(chunk)?);
            rest = tail;
        }
        Ok(Some((key, Group { values, states })))
    }
}

fn truncated() -> KestrelError {
    KestrelError::storage("truncated aggregate spill record")
}

pub struct HashAggregateExec {
    input: Box<dyn Executor>,
    group_by: Vec<BoundExpr>,
    aggregates: Vec<BoundExpr>,
    out_types: Vec<DataType>,
    flags: Vec<bool>,
    groups: HashMap<Vec<u8>, Group>,
    runs: Vec<PathBuf>,
    phase: Phase,
}

impl HashAggregateExec {
    pub fn new(
        input: Box<dyn Executor>,
        group_by: Vec<BoundExpr>,
        aggregates: Vec<BoundExpr>,
        out_types: Vec<DataType>,
    ) -> Self {
        let flags = double_flags(&group_by);
        Self {
            input,
            group_by,
            aggregates,
            out_types,
            flags,
            groups: HashMap::new(),
            runs: Vec::new(),
            phase: Phase::Drain,
        }
    }

    fn empty_states(&self) -> Vec<State> {
        self.aggregates
            .iter()
            .map(|a| match a {
                BoundExpr::Agg { func, arg } => State::new(
                    *func,
                    arg.as_ref()
                        .map(|x| x.data_type())
                        .unwrap_or(DataType::BigInt),
                ),
                _ => State::Count(0),
            })
            .collect()
    }

    fn consume(&mut self, row: Row, ctx: &ExecContext) -> Result<()> {
        let mut key_vals = Vec::with_capacity(self.group_by.len());
        for g in &self.group_by {
            key_vals.push(eval(g, &row.values, ctx.subquery_values)?);
        }
        let key = key_bytes(&key_vals, &self.flags);
        let states_new = self.empty_states();
        let group = self.groups.entry(key).or_insert_with(|| Group {
            values: key_vals,
            states: states_new,
        });
        for (state, agg) in group.states.iter_mut().zip(&self.aggregates) {
            let BoundExpr::Agg { func, arg } = agg else {
                return Err(KestrelError::internal("non-aggregate in aggregate list"));
            };
            let v = match arg {
                Some(a) => eval(a, &row.values, ctx.subquery_values)?,
                None => match func {
                    AggFunc::Count => Value::Int(1),
                    _ => return Err(KestrelError::internal("aggregate without an argument")),
                },
            };
            state.accumulate(v)?;
        }
        Ok(())
    }

    fn write_run(&mut self, ctx: &mut ExecContext) -> Result<()> {
        let (path, file) = ctx.spill.new_file()?;
        let mut w = BufWriter::new(file);
        let mut entries: Vec<(&Vec<u8>, &Group)> = self.groups.iter().collect();
        entries.sort_by(|a, b| a.0.cmp(b.0));
        for (key, group) in entries {
            let values = encode_row_full(&group.values);
            let mut states = Vec::new();
            for s in &group.states {
                let mut bytes = Vec::new();
                s.encode(&mut bytes);
                states.extend_from_slice(&(bytes.len() as u32).to_be_bytes());
                states.extend_from_slice(&bytes);
            }
            for part in [key.as_slice(), values.as_slice(), states.as_slice()] {
                w.write_all(&(part.len() as u32).to_be_bytes())
                    .and_then(|_| w.write_all(part))
                    .map_err(|e| KestrelError::io_at("write aggregate spill run", &e))?;
            }
        }
        w.flush()
            .map_err(|e| KestrelError::io_at("flush aggregate spill run", &e))?;
        self.runs.push(path);
        self.groups.clear();
        Ok(())
    }

    fn drain(&mut self, ctx: &mut ExecContext) -> Result<()> {
        let budget = ctx.agg_budget_groups.max(16);
        let splittable = !self.group_by.is_empty();
        while let Some(row) = self.input.next(ctx)? {
            self.consume(row, ctx)?;
            if splittable && self.groups.len() > budget {
                self.write_run(ctx)?;
            }
        }
        if self.runs.is_empty() {
            let mut entries: Vec<(&Vec<u8>, &Group)> = self.groups.iter().collect();
            entries.sort_by(|a, b| a.0.cmp(b.0));
            let rows = entries
                .into_iter()
                .map(|(_, g)| finalize_group(g, &self.aggregates, &self.out_types))
                .collect::<Result<Vec<_>>>()?;
            self.phase = Phase::Emit(rows.into_iter());
            return Ok(());
        }
        self.write_run(ctx)?;
        let nstates = self.aggregates.len();
        let mut readers = Vec::with_capacity(self.runs.len());
        let mut heads = BinaryHeap::new();
        for (i, path) in self.runs.iter().enumerate() {
            let file = File::open(path)
                .map_err(|e| KestrelError::io_at("reopen aggregate spill run", &e))?;
            let mut reader = RunReader {
                reader: BufReader::new(file),
            };
            if let Some((key, group)) = reader.next(nstates)? {
                heads.push(std::cmp::Reverse(Head { key, group, run: i }));
            }
            readers.push(reader);
        }
        self.phase = Phase::Merge {
            heads,
            runs: readers,
            pending: None,
        };
        Ok(())
    }

    /// Fold the next merge head into the pending group while keys are equal,
    /// then emit the pending group once a different key arrives.
    fn merge_step(&mut self) -> Result<Option<Row>> {
        let Phase::Merge {
            heads,
            runs,
            pending,
        } = &mut self.phase
        else {
            return Ok(None);
        };
        let aggregates = &self.aggregates;
        let out_types = &self.out_types;
        loop {
            match heads.pop() {
                Some(std::cmp::Reverse(head)) => {
                    let nstates = aggregates.len();
                    if let Some((key, next)) = runs[head.run].next(nstates)? {
                        heads.push(std::cmp::Reverse(Head {
                            key,
                            group: next,
                            run: head.run,
                        }));
                    }
                    match pending.take() {
                        None => *pending = Some((head.key, head.group)),
                        Some((k, mut g)) if k == head.key => {
                            for (s, o) in g.states.iter_mut().zip(head.group.states) {
                                let combined = s.clone().combine(o)?;
                                *s = combined;
                            }
                            *pending = Some((k, g));
                        }
                        Some(ready) => {
                            *pending = Some((head.key, head.group));
                            return Ok(Some(finalize_group(&ready.1, aggregates, out_types)?));
                        }
                    }
                }
                None => {
                    let out = match pending.take() {
                        Some((_, g)) => Some(finalize_group(&g, aggregates, out_types)?),
                        None => None,
                    };
                    return Ok(out);
                }
            }
        }
    }
}

fn finalize_group(group: &Group, aggregates: &[BoundExpr], out_types: &[DataType]) -> Result<Row> {
    let mut values = group.values.clone();
    for (state, agg) in group.states.iter().zip(aggregates) {
        let BoundExpr::Agg { func, .. } = agg else {
            return Err(KestrelError::internal("non-aggregate in aggregate list"));
        };
        let v = state.clone().finalize(*func)?;
        let dt = out_types
            .get(values.len())
            .copied()
            .unwrap_or(DataType::Text);
        values.push(v.cast_to(&dt).unwrap_or(v));
    }
    Ok(Row::new(values))
}

impl Executor for HashAggregateExec {
    fn next(&mut self, ctx: &mut ExecContext) -> Result<Option<Row>> {
        loop {
            match &mut self.phase {
                Phase::Drain => {
                    self.drain(ctx)?;
                    if self.groups.is_empty() && self.group_by.is_empty() && self.runs.is_empty() {
                        let group = Group {
                            values: Vec::new(),
                            states: self.empty_states(),
                        };
                        let row = finalize_group(&group, &self.aggregates, &self.out_types)?;
                        self.phase = Phase::Emit(vec![row].into_iter());
                    }
                }
                Phase::Emit(rows) => return Ok(rows.next()),
                Phase::Merge { .. } => {
                    let out = self.merge_step()?;
                    if out.is_none() {
                        self.phase = Phase::Done;
                    }
                    return Ok(out);
                }
                Phase::Done => return Ok(None),
            }
        }
    }
}
