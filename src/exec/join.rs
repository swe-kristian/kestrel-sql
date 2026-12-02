// Copyright (c) 2026 Kristian Raymund A. Espedido
// SPDX-License-Identifier: Apache-2.0

//! Join operators. The nested loop join materializes its right input and is
//! chosen for cross products, non-equi conditions, or tiny inputs. The hash
//! join builds an in-memory table on the inner side and streams the other
//! side as the probe; non-equi conjuncts are evaluated as a residual over
//! the combined row. NULL key values never match.

use std::collections::HashMap;

use crate::binder::BoundExpr;
use crate::error::Result;
use crate::sql::ast::JoinKind;
use crate::types::Value;

use super::{double_flags, eval, key_bytes, ExecContext, Executor, Row};

fn concat(l: &[Value], r: &[Value]) -> Vec<Value> {
    let mut out = Vec::with_capacity(l.len() + r.len());
    out.extend_from_slice(l);
    out.extend_from_slice(r);
    out
}

fn null_extend(values: &[Value], total: usize) -> Row {
    let mut out = values.to_vec();
    out.resize(total, Value::Null);
    Row::new(out)
}

pub struct NestedLoopJoinExec {
    left: Box<dyn Executor>,
    right: Box<dyn Executor>,
    kind: JoinKind,
    condition: Option<BoundExpr>,
    right_len: usize,
    right_rows: Option<Vec<Row>>,
    current: Option<Row>,
    right_idx: usize,
    matched: bool,
}

impl NestedLoopJoinExec {
    pub fn new(
        left: Box<dyn Executor>,
        right: Box<dyn Executor>,
        kind: JoinKind,
        condition: Option<BoundExpr>,
        left_len: usize,
        right_len: usize,
    ) -> Self {
        let _ = left_len;
        Self {
            left,
            right,
            kind,
            condition,
            right_len,
            right_rows: None,
            current: None,
            right_idx: 0,
            matched: false,
        }
    }

    fn materialize_right(&mut self, ctx: &mut ExecContext) -> Result<()> {
        if self.right_rows.is_some() {
            return Ok(());
        }
        let mut rows = Vec::new();
        while let Some(r) = self.right.next(ctx)? {
            rows.push(r);
        }
        self.right_rows = Some(rows);
        Ok(())
    }
}

impl Executor for NestedLoopJoinExec {
    fn next(&mut self, ctx: &mut ExecContext) -> Result<Option<Row>> {
        loop {
            if let Some(lrow) = self.current.take() {
                let right_len = self.right_len;
                let rows_len = self.right_rows.as_ref().map_or(0, Vec::len);
                while self.right_idx < rows_len {
                    let combined = {
                        let rrow = &self.right_rows.as_deref().unwrap_or(&[])[self.right_idx];
                        concat(&lrow.values, &rrow.values)
                    };
                    self.right_idx += 1;
                    if let Some(c) = &self.condition {
                        if eval(c, &combined, ctx.subquery_values)? != Value::Bool(true) {
                            continue;
                        }
                    }
                    self.matched = true;
                    // Put the row back so the next call resumes this left
                    // row's remaining right rows instead of pulling a new one.
                    self.current = Some(lrow);
                    return Ok(Some(Row::new(combined)));
                }
                if !self.matched && self.kind == JoinKind::Left {
                    return Ok(Some(null_extend(
                        &lrow.values,
                        lrow.values.len() + right_len,
                    )));
                }
                continue;
            }
            let Some(lrow) = self.left.next(ctx)? else {
                return Ok(None);
            };
            self.materialize_right(ctx)?;
            self.right_idx = 0;
            self.matched = false;
            self.current = Some(lrow);
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    Build,
    Probe,
    DrainUnmatched,
    Done,
}

pub struct HashJoinExec {
    left: Box<dyn Executor>,
    right: Box<dyn Executor>,
    build_left: bool,
    left_keys: Vec<BoundExpr>,
    right_keys: Vec<BoundExpr>,
    residual: Option<BoundExpr>,
    kind: JoinKind,
    width: usize,
    build_rows: Vec<(Vec<u8>, Row)>,
    buckets: HashMap<Vec<u8>, Vec<usize>>,
    matched: Vec<bool>,
    phase: Phase,
    probe: Option<Row>,
    bucket: Vec<usize>,
    bucket_idx: usize,
    matched_current: bool,
    unmatched_idx: usize,
}

impl HashJoinExec {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        left: Box<dyn Executor>,
        right: Box<dyn Executor>,
        build_left: bool,
        left_keys: Vec<BoundExpr>,
        right_keys: Vec<BoundExpr>,
        residual: Option<BoundExpr>,
        kind: JoinKind,
        left_len: usize,
        right_len: usize,
    ) -> Self {
        Self {
            left,
            right,
            build_left,
            left_keys,
            right_keys,
            residual,
            kind,
            width: left_len + right_len,
            build_rows: Vec::new(),
            buckets: HashMap::new(),
            matched: Vec::new(),
            phase: Phase::Build,
            probe: None,
            bucket: Vec::new(),
            bucket_idx: 0,
            matched_current: false,
            unmatched_idx: 0,
        }
    }

    fn is_left_join(&self) -> bool {
        self.kind == JoinKind::Left
    }

    /// Evaluate the key expressions of one side; None when any part is NULL.
    fn key_of(&self, build_side: bool, row: &Row, ctx: &ExecContext) -> Result<Option<Vec<u8>>> {
        let keys = if build_side == self.build_left {
            self.left_keys.as_slice()
        } else {
            self.right_keys.as_slice()
        };
        let mut vals = Vec::with_capacity(keys.len());
        for k in keys {
            let v = eval(k, &row.values, ctx.subquery_values)?;
            if v.is_null() {
                return Ok(None);
            }
            vals.push(v);
        }
        Ok(Some(key_bytes(&vals, &double_flags(keys))))
    }

    fn build(&mut self, ctx: &mut ExecContext) -> Result<()> {
        let track_matched = self.is_left_join() && self.build_left;
        loop {
            let next = {
                let input = if self.build_left {
                    &mut self.left
                } else {
                    &mut self.right
                };
                input.next(ctx)?
            };
            let Some(row) = next else {
                return Ok(());
            };
            let key = self.key_of(true, &row, ctx)?;
            let slot = self.build_rows.len();
            self.build_rows.push((key.clone().unwrap_or_default(), row));
            if track_matched {
                self.matched.push(false);
            }
            if let Some(k) = key {
                self.buckets.entry(k).or_default().push(slot);
            }
        }
    }

    /// Pull the next probe row and load its bucket. Returns false at end of
    /// input, switching the phase for left joins that built on the outer side.
    fn advance_probe(&mut self, ctx: &mut ExecContext) -> Result<bool> {
        let next = {
            // The probe side is the opposite of the build side.
            let input = if self.build_left {
                &mut self.right
            } else {
                &mut self.left
            };
            input.next(ctx)?
        };
        let Some(row) = next else {
            if self.is_left_join() && self.build_left {
                self.phase = Phase::DrainUnmatched;
            } else {
                self.phase = Phase::Done;
            }
            return Ok(false);
        };
        let key = self.key_of(false, &row, ctx)?;
        self.bucket = key
            .and_then(|k| self.buckets.get(&k).cloned())
            .unwrap_or_default();
        self.bucket_idx = 0;
        self.matched_current = false;
        self.probe = Some(row);
        Ok(true)
    }

    fn emit(
        &mut self,
        probe: &Row,
        build: &Row,
        slot: usize,
        ctx: &ExecContext,
    ) -> Result<Option<Row>> {
        let (l, r) = if self.build_left {
            (build.values.as_slice(), probe.values.as_slice())
        } else {
            (probe.values.as_slice(), build.values.as_slice())
        };
        let combined = concat(l, r);
        if let Some(res) = &self.residual {
            if eval(res, &combined, ctx.subquery_values)? != Value::Bool(true) {
                return Ok(None);
            }
        }
        self.matched_current = true;
        if self.is_left_join() && self.build_left {
            self.matched[slot] = true;
        }
        Ok(Some(Row::new(combined)))
    }
}

impl Executor for HashJoinExec {
    fn next(&mut self, ctx: &mut ExecContext) -> Result<Option<Row>> {
        loop {
            match self.phase {
                Phase::Build => {
                    self.build(ctx)?;
                    self.phase = Phase::Probe;
                }
                Phase::Probe => loop {
                    if let Some(probe) = self.probe.take() {
                        while self.bucket_idx < self.bucket.len() {
                            let slot = self.bucket[self.bucket_idx];
                            self.bucket_idx += 1;
                            let build = self.build_rows[slot].1.clone();
                            if let Some(row) = self.emit(&probe, &build, slot, ctx)? {
                                self.probe = Some(probe);
                                return Ok(Some(row));
                            }
                        }
                        if self.is_left_join() && !self.build_left && !self.matched_current {
                            return Ok(Some(null_extend(&probe.values, self.width)));
                        }
                    }
                    if !self.advance_probe(ctx)? {
                        break;
                    }
                },
                Phase::DrainUnmatched => {
                    while self.unmatched_idx < self.build_rows.len() {
                        let i = self.unmatched_idx;
                        self.unmatched_idx += 1;
                        if !self.matched[i] {
                            return Ok(Some(null_extend(&self.build_rows[i].1.values, self.width)));
                        }
                    }
                    self.phase = Phase::Done;
                }
                Phase::Done => return Ok(None),
            }
        }
    }
}
