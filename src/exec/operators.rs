// Copyright (c) 2026 Kristian Raymund A. Espedido
// SPDX-License-Identifier: Apache-2.0

//! Leaf and unary operators: scans, filter, projection, limit, distinct.

use std::collections::HashSet;

use crate::binder::BoundExpr;
use crate::encoding::decode_row;
use crate::error::{KestrelError, Result};
use crate::optimizer::KeyBounds;
use crate::storage::btree;
use crate::storage::heap::{self, RowHeader, RowId};
use crate::types::Value;

use super::{eval, key_bytes, ExecContext, Executor, Row};

pub struct SingleExec {
    pub done: bool,
}

impl Executor for SingleExec {
    fn next(&mut self, _ctx: &mut ExecContext) -> Result<Option<Row>> {
        if self.done {
            return Ok(None);
        }
        self.done = true;
        Ok(Some(Row::new(vec![])))
    }
}

/// Decode a heap version into column values when the reading transaction can
/// see it; tombstoned or invisible versions yield None.
pub fn visible_values(ctx: &mut ExecContext, rid: RowId) -> Result<Option<Vec<Value>>> {
    let bytes = heap::read_row(ctx.storage, rid)?;
    let header = RowHeader::decode(&bytes)?;
    if !ctx.tm.visible(&header, ctx.tx) {
        return Ok(None);
    }
    Ok(Some(decode_row(&bytes[heap::ROW_HEADER..])?))
}

pub struct SeqScanExec {
    columns: Vec<usize>,
    filter: Option<BoundExpr>,
    with_rid: bool,
    scan: heap::HeapScan,
}

impl SeqScanExec {
    pub fn new(
        ctx: &ExecContext,
        table_id: u32,
        columns: &[usize],
        filter: Option<BoundExpr>,
        with_rid: bool,
    ) -> Result<Self> {
        let meta = ctx.catalog.table_by_id(table_id).ok_or_else(|| {
            KestrelError::internal(format!("table id {table_id} is not in the catalog"))
        })?;
        Ok(Self {
            columns: columns.to_vec(),
            filter,
            with_rid,
            scan: heap::HeapScan::new(meta.first_page),
        })
    }
}

impl Executor for SeqScanExec {
    fn next(&mut self, ctx: &mut ExecContext) -> Result<Option<Row>> {
        loop {
            let Some((rid, bytes)) = self.scan.next(ctx.storage)? else {
                return Ok(None);
            };
            let header = RowHeader::decode(&bytes)?;
            if !ctx.tm.visible(&header, ctx.tx) {
                continue;
            }
            let values = decode_row(&bytes[heap::ROW_HEADER..])?;
            let row = self.project(values, rid)?;
            match self.passes(ctx, &row)? {
                true => return Ok(Some(row)),
                false => continue,
            }
        }
    }
}

impl SeqScanExec {
    fn project(&self, values: Vec<Value>, rid: RowId) -> Result<Row> {
        let mut row = Row::new(self.columns.iter().map(|&c| values[c].clone()).collect());
        if self.with_rid {
            row.rid = rid;
        }
        Ok(row)
    }

    fn passes(&self, ctx: &mut ExecContext, row: &Row) -> Result<bool> {
        match &self.filter {
            Some(f) => Ok(eval(f, &row.values, ctx.subquery_values)? == Value::Bool(true)),
            None => Ok(true),
        }
    }
}

/// Index range scan: walks the B+tree cursor over the key bounds, then fetches
/// each heap version for visibility and column projection.
pub struct IndexScanExec {
    columns: Vec<usize>,
    filter: Option<BoundExpr>,
    cursor: btree::Cursor,
}

impl IndexScanExec {
    pub fn new(
        ctx: &mut ExecContext,
        table_id: u32,
        columns: &[usize],
        index_id: u32,
        bounds: &KeyBounds,
        filter: Option<BoundExpr>,
    ) -> Result<Self> {
        let _ = table_id;
        let index = ctx
            .catalog
            .indexes
            .iter()
            .find(|i| i.id == index_id)
            .ok_or_else(|| {
                KestrelError::internal(format!("index id {index_id} is not in the catalog"))
            })?;
        let cursor = btree::Cursor::seek(
            ctx.storage,
            index.root,
            bounds.low.as_deref(),
            bounds.high.as_deref(),
        )?;
        Ok(Self {
            columns: columns.to_vec(),
            filter,
            cursor,
        })
    }
}

impl Executor for IndexScanExec {
    fn next(&mut self, ctx: &mut ExecContext) -> Result<Option<Row>> {
        loop {
            let Some((_key, packed)) = self.cursor.next(ctx.storage)? else {
                return Ok(None);
            };
            let rid = RowId::unpack(packed);
            let Some(values) = visible_values(ctx, rid)? else {
                continue;
            };
            let mut row = Row::new(self.columns.iter().map(|&c| values[c].clone()).collect());
            if let Some(f) = &self.filter {
                if eval(f, &row.values, ctx.subquery_values)? != Value::Bool(true) {
                    continue;
                }
            }
            row.rid = rid;
            return Ok(Some(row));
        }
    }
}

pub struct FilterExec {
    pub input: Box<dyn Executor>,
    pub predicate: BoundExpr,
}

impl Executor for FilterExec {
    fn next(&mut self, ctx: &mut ExecContext) -> Result<Option<Row>> {
        loop {
            let Some(row) = self.input.next(ctx)? else {
                return Ok(None);
            };
            if eval(&self.predicate, &row.values, ctx.subquery_values)? == Value::Bool(true) {
                return Ok(Some(row));
            }
        }
    }
}

pub struct ProjectExec {
    pub input: Box<dyn Executor>,
    pub exprs: Vec<BoundExpr>,
}

impl Executor for ProjectExec {
    fn next(&mut self, ctx: &mut ExecContext) -> Result<Option<Row>> {
        let Some(row) = self.input.next(ctx)? else {
            return Ok(None);
        };
        let mut out = Vec::with_capacity(self.exprs.len());
        for e in &self.exprs {
            out.push(eval(e, &row.values, ctx.subquery_values)?);
        }
        Ok(Some(Row::new(out)))
    }
}

pub struct LimitExec {
    pub input: Box<dyn Executor>,
    pub remaining: u64,
    pub to_skip: u64,
}

impl Executor for LimitExec {
    fn next(&mut self, ctx: &mut ExecContext) -> Result<Option<Row>> {
        while self.to_skip > 0 {
            match self.input.next(ctx)? {
                Some(_) => self.to_skip -= 1,
                None => return Ok(None),
            }
        }
        if self.remaining == 0 {
            return Ok(None);
        }
        match self.input.next(ctx)? {
            Some(row) => {
                self.remaining -= 1;
                Ok(Some(row))
            }
            None => Ok(None),
        }
    }
}

/// Hash-based distinct over the whole input row.
pub struct DistinctExec {
    pub input: Box<dyn Executor>,
    pub double_flags: Vec<bool>,
    pub seen: HashSet<Vec<u8>>,
}

impl Executor for DistinctExec {
    fn next(&mut self, ctx: &mut ExecContext) -> Result<Option<Row>> {
        loop {
            let Some(row) = self.input.next(ctx)? else {
                return Ok(None);
            };
            if self.seen.insert(key_bytes(&row.values, &self.double_flags)) {
                return Ok(Some(row));
            }
        }
    }
}
