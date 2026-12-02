// Copyright (c) 2026 Kristian Raymund A. Espedido
// SPDX-License-Identifier: Apache-2.0

//! Volcano-style executor: every node is an iterator pulling rows from its
//! child through a shared context that owns storage access, snapshot
//! visibility, subquery results, spill files, and per-node statistics.

use std::collections::HashSet;
use std::fs;
use std::path::PathBuf;
use std::time::Instant;

use crate::binder::{BoundExpr, ScalarFunc};
use crate::catalog::Catalog;
use crate::error::{KestrelError, Result};
use crate::storage::heap::RowId;
use crate::storage::Storage;
use crate::transaction::TransactionManager;
use crate::types::{like_match, DataType, Value};

mod aggregate;
mod join;
mod operators;
mod sort;

pub use aggregate::HashAggregateExec;
pub use join::{HashJoinExec, NestedLoopJoinExec};
pub use operators::{
    DistinctExec, FilterExec, IndexScanExec, LimitExec, ProjectExec, SeqScanExec, SingleExec,
};
pub use sort::SortExec;

/// A materialized row. `rid` is set only by scans that were asked to emit
/// it, which is how DML finds the version it must modify.
#[derive(Debug, Clone, PartialEq)]
pub struct Row {
    pub values: Vec<Value>,
    pub rid: RowId,
}

impl Row {
    pub fn new(values: Vec<Value>) -> Self {
        Self {
            values,
            rid: RowId::NONE,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct ExecStats {
    pub rows: Vec<u64>,
    pub time_ns: Vec<u64>,
}

impl ExecStats {
    pub fn new(nodes: usize) -> Self {
        Self {
            rows: vec![0; nodes],
            time_ns: vec![0; nodes],
        }
    }

    pub fn record(&mut self, id: usize, produced: bool, elapsed_ns: u128) {
        if let Some(r) = self.rows.get_mut(id) {
            if produced {
                *r += 1;
            }
        }
        if let Some(t) = self.time_ns.get_mut(id) {
            *t += elapsed_ns as u64;
        }
    }

    pub fn get(&self, id: usize) -> (u64, f64) {
        (
            self.rows.get(id).copied().unwrap_or(0),
            self.time_ns.get(id).copied().unwrap_or(0) as f64 / 1.0e6,
        )
    }
}

/// Temp directory for spilled sort runs and aggregate partitions, created on
/// first use and removed when the context is dropped.
#[derive(Debug, Default)]
pub struct SpillArea {
    dir: Option<PathBuf>,
    counter: u64,
}

impl SpillArea {
    pub fn new_file(&mut self) -> Result<(PathBuf, fs::File)> {
        if self.dir.is_none() {
            let dir = std::env::temp_dir().join(format!(
                "kestrel-spill-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_nanos())
                    .unwrap_or(0)
            ));
            fs::create_dir_all(&dir)
                .map_err(|e| KestrelError::io_at("create spill directory", &e))?;
            self.dir = Some(dir);
        }
        self.counter += 1;
        let dir = self
            .dir
            .as_ref()
            .ok_or_else(|| KestrelError::internal("spill directory missing after creation"))?;
        let path = dir.join(format!("spill-{}", self.counter));
        let file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&path)
            .map_err(|e| KestrelError::io_at("create spill file", &e))?;
        Ok((path, file))
    }
}

impl Drop for SpillArea {
    fn drop(&mut self) {
        if let Some(dir) = &self.dir {
            let _ = fs::remove_dir_all(dir);
        }
    }
}

pub struct ExecContext<'a> {
    pub storage: &'a mut Storage,
    pub catalog: &'a Catalog,
    pub tm: &'a TransactionManager,
    pub tx: u64,
    pub subquery_values: &'a [Value],
    pub subquery_sets: &'a [HashSet<Vec<u8>>],
    pub stats: ExecStats,
    pub sort_budget_rows: usize,
    pub agg_budget_groups: usize,
    pub spill: SpillArea,
}

impl<'a> ExecContext<'a> {
    pub fn new(
        storage: &'a mut Storage,
        catalog: &'a Catalog,
        tm: &'a TransactionManager,
        tx: u64,
        nodes: usize,
    ) -> Self {
        Self {
            storage,
            catalog,
            tm,
            tx,
            subquery_values: &[],
            subquery_sets: &[],
            stats: ExecStats::new(nodes),
            sort_budget_rows: 200_000,
            agg_budget_groups: 200_000,
            spill: SpillArea::default(),
        }
    }

    /// Subquery results for this execution: scalar values and membership
    /// sets, in binder order.
    pub fn set_subqueries(&mut self, values: &'a [Value], sets: &'a [HashSet<Vec<u8>>]) {
        self.subquery_values = values;
        self.subquery_sets = sets;
    }

    /// Time one `next` call of node `id`.
    fn timed(
        &mut self,
        id: usize,
        f: impl FnOnce(&mut Self) -> Result<Option<Row>>,
    ) -> Result<Option<Row>> {
        let start = Instant::now();
        let out = f(self)?;
        let elapsed = start.elapsed().as_nanos();
        self.stats.record(id, out.is_some(), elapsed);
        Ok(out)
    }
}

pub trait Executor {
    fn next(&mut self, ctx: &mut ExecContext) -> Result<Option<Row>>;
}

/// Number of plan nodes, used to size the statistics table.
pub fn node_count(plan: &crate::optimizer::PhysPlan) -> usize {
    1 + plan.children().iter().map(|c| node_count(c)).sum::<usize>()
}

/// Build an executor tree; every node is wrapped so its rows and elapsed
/// time land in `ExecStats` under its plan id.
pub fn build(
    plan: &crate::optimizer::PhysPlan,
    ctx: &mut ExecContext,
) -> Result<Box<dyn Executor>> {
    use crate::optimizer::PhysPlan;
    let id = plan.id();
    let inner: Box<dyn Executor> = match plan {
        PhysPlan::Single { .. } => Box::new(SingleExec { done: false }),
        PhysPlan::SeqScan {
            table_id,
            columns,
            filter,
            with_rid,
            ..
        } => Box::new(SeqScanExec::new(
            ctx,
            *table_id,
            columns,
            filter.clone(),
            *with_rid,
        )?),
        PhysPlan::IndexScan {
            table_id,
            columns,
            index_id,
            bounds,
            filter,
            ..
        } => Box::new(IndexScanExec::new(
            ctx,
            *table_id,
            columns,
            *index_id,
            bounds,
            filter.clone(),
        )?),
        PhysPlan::Filter {
            input, predicate, ..
        } => {
            let input = build(input, ctx)?;
            Box::new(FilterExec {
                input,
                predicate: predicate.clone(),
            })
        }
        PhysPlan::Project { input, exprs, .. } => {
            let input = build(input, ctx)?;
            Box::new(ProjectExec {
                input,
                exprs: exprs.clone(),
            })
        }
        PhysPlan::NestedLoopJoin {
            left,
            right,
            kind,
            condition,
            ..
        } => {
            let l = build(left, ctx)?;
            let r = build(right, ctx)?;
            Box::new(NestedLoopJoinExec::new(
                l,
                r,
                *kind,
                condition.clone(),
                left.schema().len(),
                right.schema().len(),
            ))
        }
        PhysPlan::HashJoin {
            left,
            right,
            build_left,
            left_keys,
            right_keys,
            residual,
            kind,
            ..
        } => {
            let l = build(left, ctx)?;
            let r = build(right, ctx)?;
            Box::new(HashJoinExec::new(
                l,
                r,
                *build_left,
                left_keys.clone(),
                right_keys.clone(),
                residual.clone(),
                *kind,
                left.schema().len(),
                right.schema().len(),
            ))
        }
        PhysPlan::Sort {
            input, keys, limit, ..
        } => {
            let input = build(input, ctx)?;
            Box::new(SortExec::new(input, keys.clone(), *limit))
        }
        PhysPlan::Limit {
            input,
            limit,
            offset,
            ..
        } => {
            let input = build(input, ctx)?;
            Box::new(LimitExec {
                input,
                remaining: limit.unwrap_or(u64::MAX),
                to_skip: *offset,
            })
        }
        PhysPlan::HashAggregate {
            input,
            group_by,
            aggregates,
            schema,
            ..
        } => {
            let input = build(input, ctx)?;
            Box::new(HashAggregateExec::new(
                input,
                group_by.clone(),
                aggregates.clone(),
                schema.iter().map(|f| f.data_type).collect(),
            ))
        }
        PhysPlan::Distinct { input, .. } => {
            let flags = double_flags(
                &input
                    .schema()
                    .iter()
                    .enumerate()
                    .map(|(i, f)| BoundExpr::Column {
                        idx: i,
                        name: f.name.clone(),
                        data_type: f.data_type,
                        nullable: f.nullable,
                        span: crate::error::Span::start(),
                    })
                    .collect::<Vec<_>>(),
            );
            let input = build(input, ctx)?;
            Box::new(DistinctExec {
                input,
                double_flags: flags,
                seen: HashSet::new(),
            })
        }
    };
    Ok(Box::new(Timed { id, inner }))
}

struct Timed {
    id: usize,
    inner: Box<dyn Executor>,
}

impl Executor for Timed {
    fn next(&mut self, ctx: &mut ExecContext) -> Result<Option<Row>> {
        let id = self.id;
        let inner = &mut self.inner;
        ctx.timed(id, |ctx| inner.next(ctx))
    }
}

/// Drain an executor into a vector.
pub fn collect(exec: &mut dyn Executor, ctx: &mut ExecContext) -> Result<Vec<Row>> {
    let mut out = Vec::new();
    while let Some(row) = exec.next(ctx)? {
        out.push(row);
    }
    Ok(out)
}

/// Evaluate a bound expression against a row. NULL propagation follows
/// SQL three-valued logic for predicates.
pub fn eval(e: &BoundExpr, row: &[Value], subs: &[Value]) -> Result<Value> {
    match e {
        BoundExpr::Column { idx, .. } => row
            .get(*idx)
            .cloned()
            .ok_or_else(|| KestrelError::internal("column index out of range")),
        BoundExpr::Literal { value } => Ok(value.clone()),
        BoundExpr::Binary { op, left, right } => match op {
            crate::sql::ast::BinOp::And => {
                let l = bool3(eval(left, row, subs)?)?;
                if l == Some(false) {
                    return Ok(Value::Bool(false));
                }
                let r = bool3(eval(right, row, subs)?)?;
                if r == Some(false) {
                    return Ok(Value::Bool(false));
                }
                Ok(match (l, r) {
                    (Some(true), Some(true)) => Value::Bool(true),
                    _ => Value::Null,
                })
            }
            crate::sql::ast::BinOp::Or => {
                let l = bool3(eval(left, row, subs)?)?;
                if l == Some(true) {
                    return Ok(Value::Bool(true));
                }
                let r = bool3(eval(right, row, subs)?)?;
                if r == Some(true) {
                    return Ok(Value::Bool(true));
                }
                Ok(match (l, r) {
                    (Some(false), Some(false)) => Value::Bool(false),
                    _ => Value::Null,
                })
            }
            crate::sql::ast::BinOp::Eq
            | crate::sql::ast::BinOp::Ne
            | crate::sql::ast::BinOp::Lt
            | crate::sql::ast::BinOp::Le
            | crate::sql::ast::BinOp::Gt
            | crate::sql::ast::BinOp::Ge => {
                let l = eval(left, row, subs)?;
                let r = eval(right, row, subs)?;
                Ok(match l.sql_cmp(&r) {
                    None => Value::Null,
                    Some(ord) => Value::Bool(compare(*op, ord)),
                })
            }
            op => {
                let l = eval(left, row, subs)?;
                let r = eval(right, row, subs)?;
                if l.is_null() || r.is_null() {
                    return Ok(Value::Null);
                }
                arithmetic(*op, &l, &r)
            }
        },
        BoundExpr::Unary { op, expr } => {
            let v = eval(expr, row, subs)?;
            if v.is_null() {
                return Ok(Value::Null);
            }
            match op {
                crate::sql::ast::UnOp::Neg => match v {
                    Value::Int(i) => i
                        .checked_neg()
                        .map(Value::Int)
                        .ok_or_else(|| KestrelError::constraint("integer overflow in negation")),
                    Value::Double(d) => Ok(Value::Double(-d)),
                    other => Err(KestrelError::internal(format!("cannot negate {other}"))),
                },
                crate::sql::ast::UnOp::Not => Ok(Value::Bool(!v.as_bool().unwrap_or(false))),
            }
        }
        BoundExpr::Func { func, args } => {
            let mut vals = Vec::with_capacity(args.len());
            for a in args {
                vals.push(eval(a, row, subs)?);
            }
            scalar_func(*func, &vals)
        }
        BoundExpr::Case {
            operand,
            branches,
            else_expr,
            ..
        } => {
            if let Some(op) = operand {
                let v = eval(op, row, subs)?;
                for (w, t) in branches {
                    let wv = eval(w, row, subs)?;
                    if v.sql_cmp(&wv) == Some(std::cmp::Ordering::Equal) {
                        return eval(t, row, subs);
                    }
                }
            } else {
                for (w, t) in branches {
                    if bool3(eval(w, row, subs)?)? == Some(true) {
                        return eval(t, row, subs);
                    }
                }
            }
            match else_expr {
                Some(e) => eval(e, row, subs),
                None => Ok(Value::Null),
            }
        }
        BoundExpr::In {
            expr,
            list,
            negated,
        } => {
            let x = eval(expr, row, subs)?;
            let mut saw_null = x.is_null();
            let mut found = false;
            for item in list {
                let v = eval(item, row, subs)?;
                match x.sql_cmp(&v) {
                    Some(std::cmp::Ordering::Equal) => {
                        found = true;
                        break;
                    }
                    None => saw_null = true,
                    _ => {}
                }
            }
            let truth = if found {
                Some(true)
            } else if saw_null {
                None
            } else {
                Some(false)
            };
            Ok(match truth {
                None => Value::Null,
                Some(b) => Value::Bool(if *negated { !b } else { b }),
            })
        }
        BoundExpr::Between {
            expr,
            low,
            high,
            negated,
        } => {
            let x = eval(expr, row, subs)?;
            let l = eval(low, row, subs)?;
            let h = eval(high, row, subs)?;
            let ge = x.sql_cmp(&l).map(|o| o != std::cmp::Ordering::Less);
            let le = x.sql_cmp(&h).map(|o| o != std::cmp::Ordering::Greater);
            let both = match (ge, le) {
                (Some(false), _) | (_, Some(false)) => Some(false),
                (Some(true), Some(true)) => Some(true),
                _ => None,
            };
            Ok(match (both, negated) {
                (None, _) => Value::Null,
                (Some(b), false) => Value::Bool(b),
                (Some(b), true) => Value::Bool(!b),
            })
        }
        BoundExpr::Like {
            expr,
            pattern,
            negated,
        } => {
            let x = eval(expr, row, subs)?;
            let p = eval(pattern, row, subs)?;
            if x.is_null() || p.is_null() {
                return Ok(Value::Null);
            }
            let (Some(xt), Some(pt)) = (x.as_str(), p.as_str()) else {
                return Err(KestrelError::internal("LIKE on non-text value"));
            };
            let matched = like_match(pt, xt);
            Ok(Value::Bool(if *negated { !matched } else { matched }))
        }
        BoundExpr::IsNull { expr, negated } => {
            let v = eval(expr, row, subs)?;
            Ok(Value::Bool(v.is_null() != *negated))
        }
        BoundExpr::Agg { .. } => Err(KestrelError::internal(
            "aggregate evaluated outside HashAggregate",
        )),
        BoundExpr::Subquery { idx, .. } => subs
            .get(*idx)
            .cloned()
            .ok_or_else(|| KestrelError::internal("subquery result missing")),
    }
}

fn bool3(v: Value) -> Result<Option<bool>> {
    match v {
        Value::Null => Ok(None),
        Value::Bool(b) => Ok(Some(b)),
        other => Err(KestrelError::internal(format!(
            "expected boolean, got {other}"
        ))),
    }
}

fn compare(op: crate::sql::ast::BinOp, ord: std::cmp::Ordering) -> bool {
    use crate::sql::ast::BinOp;
    use std::cmp::Ordering;
    match op {
        BinOp::Eq => ord == Ordering::Equal,
        BinOp::Ne => ord != Ordering::Equal,
        BinOp::Lt => ord == Ordering::Less,
        BinOp::Le => ord != Ordering::Greater,
        BinOp::Gt => ord == Ordering::Greater,
        BinOp::Ge => ord != Ordering::Less,
        _ => false,
    }
}

fn arithmetic(op: crate::sql::ast::BinOp, l: &Value, r: &Value) -> Result<Value> {
    use crate::sql::ast::BinOp;
    let err = |what: &str| KestrelError::constraint(what.to_string());
    match (l, r) {
        (Value::Int(a), Value::Int(b)) => {
            let (a, b) = (*a, *b);
            let out = match op {
                BinOp::Add => a
                    .checked_add(b)
                    .ok_or_else(|| err("integer overflow in addition"))?,
                BinOp::Sub => a
                    .checked_sub(b)
                    .ok_or_else(|| err("integer overflow in subtraction"))?,
                BinOp::Mul => a
                    .checked_mul(b)
                    .ok_or_else(|| err("integer overflow in multiplication"))?,
                BinOp::Div => {
                    if b == 0 {
                        return Err(err("division by zero"));
                    }
                    a.checked_div(b)
                        .ok_or_else(|| err("integer overflow in division"))?
                }
                BinOp::Mod => {
                    if b == 0 {
                        return Err(err("division by zero"));
                    }
                    a.checked_rem(b)
                        .ok_or_else(|| err("integer overflow in modulo"))?
                }
                _ => return Err(KestrelError::internal("non-arithmetic operator")),
            };
            Ok(Value::Int(out))
        }
        _ => {
            let a = l
                .as_f64()
                .ok_or_else(|| KestrelError::internal("non-numeric operand"))?;
            let b = r
                .as_f64()
                .ok_or_else(|| KestrelError::internal("non-numeric operand"))?;
            let out = match op {
                BinOp::Add => a + b,
                BinOp::Sub => a - b,
                BinOp::Mul => a * b,
                BinOp::Div => {
                    if b == 0.0 {
                        return Err(err("division by zero"));
                    }
                    a / b
                }
                BinOp::Mod => {
                    if b == 0.0 {
                        return Err(err("division by zero"));
                    }
                    a % b
                }
                _ => return Err(KestrelError::internal("non-arithmetic operator")),
            };
            Ok(Value::Double(out))
        }
    }
}

fn scalar_func(func: ScalarFunc, args: &[Value]) -> Result<Value> {
    match func {
        ScalarFunc::Abs => match &args[0] {
            Value::Null => Ok(Value::Null),
            Value::Int(i) => i
                .checked_abs()
                .map(Value::Int)
                .ok_or_else(|| KestrelError::constraint("integer overflow in ABS")),
            Value::Double(d) => Ok(Value::Double(d.abs())),
            other => Err(KestrelError::internal(format!("ABS on {other}"))),
        },
        ScalarFunc::Length => match &args[0] {
            Value::Null => Ok(Value::Null),
            Value::Text(s) => Ok(Value::Int(s.chars().count() as i64)),
            other => Err(KestrelError::internal(format!("LENGTH on {other}"))),
        },
        ScalarFunc::Upper => match &args[0] {
            Value::Null => Ok(Value::Null),
            Value::Text(s) => Ok(Value::Text(s.to_uppercase())),
            other => Err(KestrelError::internal(format!("UPPER on {other}"))),
        },
        ScalarFunc::Lower => match &args[0] {
            Value::Null => Ok(Value::Null),
            Value::Text(s) => Ok(Value::Text(s.to_lowercase())),
            other => Err(KestrelError::internal(format!("LOWER on {other}"))),
        },
        ScalarFunc::Coalesce => Ok(args
            .iter()
            .find(|v| !v.is_null())
            .cloned()
            .unwrap_or(Value::Null)),
    }
}

/// Hashable key bytes for a tuple of values. Double-typed key columns
/// promote integers so 1 and 1.0 hash to the same bucket.
pub fn key_bytes(values: &[Value], double_flags: &[bool]) -> Vec<u8> {
    let mut out = Vec::new();
    for (i, v) in values.iter().enumerate() {
        let promoted = if double_flags.get(i) == Some(&true) {
            match v {
                Value::Int(n) => Value::Double(*n as f64),
                other => other.clone(),
            }
        } else {
            v.clone()
        };
        crate::encoding::encode_key(&promoted, &mut out);
    }
    out
}

pub fn double_flags(exprs: &[BoundExpr]) -> Vec<bool> {
    exprs
        .iter()
        .map(|e| e.data_type() == DataType::Double)
        .collect()
}
