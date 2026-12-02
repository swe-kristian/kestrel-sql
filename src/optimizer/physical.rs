// Copyright (c) 2026 Kristian Raymund A. Espedido
// SPDX-License-Identifier: Apache-2.0

//! Physical plan and the planner that turns an optimized logical plan into
//! one. Scans choose between sequential and index access by cost, joins
//! pick hash or nested-loop execution, and inner-join trees are reordered
//! by dynamic programming over relation subsets.

use std::collections::HashMap;

use crate::binder::BoundExpr;
use crate::catalog::Catalog;
use crate::encoding::encode_key_prefix;
use crate::error::{KestrelError, Result, Span};
use crate::logical::{concat_schemas, LogicalPlan, Schema, SortKey};
use crate::optimizer::equivalence::EquivalenceClasses;
use crate::optimizer::rules::{combine_and, split_and};
use crate::optimizer::stats::{
    schema_width, StatsCtx, CPU_OPERATOR_COST, CPU_TUPLE_COST, RANDOM_PAGE_COST,
};
use crate::sql::ast::{BinOp, JoinKind};
use crate::types::Value;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Est {
    pub rows: f64,
    pub cost: f64,
    pub width: f64,
}

impl Est {
    fn passthrough(input: &Est, extra_cost: f64) -> Self {
        Self {
            rows: input.rows,
            cost: input.cost + extra_cost,
            width: input.width,
        }
    }
}

/// Half-open key range over encoded index keys; a missing bound is open.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct KeyBounds {
    pub low: Option<Vec<u8>>,
    pub high: Option<Vec<u8>>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum PhysPlan {
    Single {
        id: usize,
        est: Est,
    },
    SeqScan {
        id: usize,
        table_id: u32,
        alias: String,
        columns: Vec<usize>,
        schema: Schema,
        filter: Option<BoundExpr>,
        with_rid: bool,
        est: Est,
    },
    IndexScan {
        id: usize,
        table_id: u32,
        alias: String,
        columns: Vec<usize>,
        schema: Schema,
        index_id: u32,
        bounds: KeyBounds,
        filter: Option<BoundExpr>,
        est: Est,
    },
    Filter {
        id: usize,
        input: Box<PhysPlan>,
        predicate: BoundExpr,
        est: Est,
    },
    Project {
        id: usize,
        input: Box<PhysPlan>,
        exprs: Vec<BoundExpr>,
        schema: Schema,
        est: Est,
    },
    NestedLoopJoin {
        id: usize,
        left: Box<PhysPlan>,
        right: Box<PhysPlan>,
        kind: JoinKind,
        condition: Option<BoundExpr>,
        schema: Schema,
        est: Est,
    },
    HashJoin {
        id: usize,
        left: Box<PhysPlan>,
        right: Box<PhysPlan>,
        build_left: bool,
        left_keys: Vec<BoundExpr>,
        right_keys: Vec<BoundExpr>,
        residual: Option<BoundExpr>,
        kind: JoinKind,
        schema: Schema,
        est: Est,
    },
    Sort {
        id: usize,
        input: Box<PhysPlan>,
        keys: Vec<SortKey>,
        limit: Option<u64>,
        est: Est,
    },
    Limit {
        id: usize,
        input: Box<PhysPlan>,
        limit: Option<u64>,
        offset: u64,
        est: Est,
    },
    HashAggregate {
        id: usize,
        input: Box<PhysPlan>,
        group_by: Vec<BoundExpr>,
        aggregates: Vec<BoundExpr>,
        schema: Schema,
        est: Est,
    },
    Distinct {
        id: usize,
        input: Box<PhysPlan>,
        est: Est,
    },
}

impl PhysPlan {
    pub fn id(&self) -> usize {
        match self {
            Self::Single { id, .. }
            | Self::SeqScan { id, .. }
            | Self::IndexScan { id, .. }
            | Self::Filter { id, .. }
            | Self::Project { id, .. }
            | Self::NestedLoopJoin { id, .. }
            | Self::HashJoin { id, .. }
            | Self::Sort { id, .. }
            | Self::Limit { id, .. }
            | Self::HashAggregate { id, .. }
            | Self::Distinct { id, .. } => *id,
        }
    }

    pub fn est(&self) -> Est {
        match self {
            Self::Single { est, .. }
            | Self::SeqScan { est, .. }
            | Self::IndexScan { est, .. }
            | Self::Filter { est, .. }
            | Self::Project { est, .. }
            | Self::NestedLoopJoin { est, .. }
            | Self::HashJoin { est, .. }
            | Self::Sort { est, .. }
            | Self::Limit { est, .. }
            | Self::HashAggregate { est, .. }
            | Self::Distinct { est, .. } => *est,
        }
    }

    pub fn schema(&self) -> &Schema {
        match self {
            Self::Single { .. } => &EMPTY,
            Self::SeqScan { schema, .. }
            | Self::IndexScan { schema, .. }
            | Self::Project { schema, .. }
            | Self::NestedLoopJoin { schema, .. }
            | Self::HashJoin { schema, .. }
            | Self::HashAggregate { schema, .. } => schema,
            Self::Filter { input, .. }
            | Self::Sort { input, .. }
            | Self::Limit { input, .. }
            | Self::Distinct { input, .. } => input.schema(),
        }
    }

    pub fn children_mut(&mut self) -> Vec<&mut PhysPlan> {
        match self {
            Self::Single { .. } | Self::SeqScan { .. } | Self::IndexScan { .. } => Vec::new(),
            Self::Filter { input, .. }
            | Self::Project { input, .. }
            | Self::Sort { input, .. }
            | Self::Limit { input, .. }
            | Self::HashAggregate { input, .. }
            | Self::Distinct { input, .. } => vec![input.as_mut()],
            Self::NestedLoopJoin { left, right, .. } | Self::HashJoin { left, right, .. } => {
                vec![left.as_mut(), right.as_mut()]
            }
        }
    }

    pub fn children(&self) -> Vec<&PhysPlan> {
        match self {
            Self::Single { .. } | Self::SeqScan { .. } | Self::IndexScan { .. } => Vec::new(),
            Self::Filter { input, .. }
            | Self::Project { input, .. }
            | Self::Sort { input, .. }
            | Self::Limit { input, .. }
            | Self::HashAggregate { input, .. }
            | Self::Distinct { input, .. } => vec![input],
            Self::NestedLoopJoin { left, right, .. } | Self::HashJoin { left, right, .. } => {
                vec![left, right]
            }
        }
    }

    pub fn name(&self) -> &'static str {
        match self {
            Self::Single { .. } => "Single",
            Self::SeqScan { .. } => "Seq Scan",
            Self::IndexScan { .. } => "Index Scan",
            Self::Filter { .. } => "Filter",
            Self::Project { .. } => "Project",
            Self::NestedLoopJoin { .. } => "Nested Loop Join",
            Self::HashJoin { .. } => "Hash Join",
            Self::Sort { .. } => "Sort",
            Self::Limit { .. } => "Limit",
            Self::HashAggregate { .. } => "Hash Aggregate",
            Self::Distinct { .. } => "Distinct",
        }
    }
}

static EMPTY: Schema = Vec::new();

#[derive(Debug, Clone)]
pub struct PlannerOptions {
    pub enable_index_scan: bool,
    pub enable_hash_join: bool,
    pub enable_join_reorder: bool,
    pub max_dp_relations: usize,
}

impl Default for PlannerOptions {
    fn default() -> Self {
        Self {
            enable_index_scan: true,
            enable_hash_join: true,
            enable_join_reorder: true,
            max_dp_relations: 8,
        }
    }
}

#[derive(Clone)]
struct Candidate {
    plan: PhysPlan,
    cost: f64,
    /// Relation indices in output order and the width of each one's schema.
    order: Vec<usize>,
    lengths: Vec<usize>,
}

impl Candidate {
    fn position(&self, rel: usize) -> Option<usize> {
        let i = self.order.iter().position(|r| *r == rel)?;
        Some(self.lengths[..i].iter().sum())
    }
}

pub struct Planner<'a> {
    catalog: &'a Catalog,
    stats: StatsCtx<'a>,
    opts: &'a PlannerOptions,
    next_id: usize,
}

/// Plan a logical plan physically.
pub fn plan(
    logical: &LogicalPlan,
    catalog: &Catalog,
    tables: &[u32],
    opts: &PlannerOptions,
) -> Result<PhysPlan> {
    let stats = StatsCtx::new(catalog, tables);
    let mut planner = Planner {
        catalog,
        stats,
        opts,
        next_id: 0,
    };
    planner.node(logical)
}

/// FROM ordinals referenced by a plan, indexed by ordinal, mapped to
/// catalog table ids. Ordinals that do not appear map to 0 and are never
/// looked up.
pub fn collect_tables(logical: &LogicalPlan) -> Vec<u32> {
    let mut found: Vec<(u32, u32)> = Vec::new();
    fn go(p: &LogicalPlan, out: &mut Vec<(u32, u32)>) {
        if let LogicalPlan::Scan {
            table_id, schema, ..
        } = p
        {
            if let Some(ord) = schema.first().and_then(|f| f.source).map(|s| s.table) {
                if !out.iter().any(|(o, _)| *o == ord) {
                    out.push((ord, *table_id));
                }
            }
        }
        for c in p.children() {
            go(c, out);
        }
    }
    go(logical, &mut found);
    let max_ord = found.iter().map(|(o, _)| *o as usize).max().unwrap_or(0);
    let mut tables = vec![0u32; max_ord + 1];
    for (o, id) in found {
        tables[o as usize] = id;
    }
    tables
}

impl Planner<'_> {
    fn id(&mut self) -> usize {
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    fn node(&mut self, plan: &LogicalPlan) -> Result<PhysPlan> {
        match plan {
            LogicalPlan::Single => Ok(PhysPlan::Single {
                id: self.id(),
                est: Est {
                    rows: 1.0,
                    cost: CPU_TUPLE_COST,
                    width: 0.0,
                },
            }),
            LogicalPlan::Scan { .. } => self.scan(plan, None),
            LogicalPlan::Filter { input, predicate } => match &**input {
                LogicalPlan::Scan { .. } => self.scan(input, Some(predicate)),
                other => {
                    let input = self.node(other)?;
                    let sel = self.stats.selectivity(predicate, input.schema());
                    let est =
                        Est::passthrough(&input.est(), input.est().rows * CPU_OPERATOR_COST * 2.0);
                    Ok(PhysPlan::Filter {
                        id: self.id(),
                        input: Box::new(input),
                        predicate: predicate.clone(),
                        est: Est {
                            rows: est.rows * sel,
                            cost: est.cost,
                            width: est.width,
                        },
                    })
                }
            },
            LogicalPlan::Project {
                input,
                exprs,
                schema,
            } => {
                let input = self.node(input)?;
                let est = Est {
                    rows: input.est().rows,
                    cost: input.est().cost + input.est().rows * CPU_TUPLE_COST * exprs.len() as f64,
                    width: schema_width(schema),
                };
                Ok(PhysPlan::Project {
                    id: self.id(),
                    input: Box::new(input),
                    exprs: exprs.clone(),
                    schema: schema.clone(),
                    est,
                })
            }
            LogicalPlan::Join { .. } => self.join(plan),
            LogicalPlan::Aggregate {
                input,
                group_by,
                aggregates,
                schema,
            } => {
                let input = self.node(input)?;
                let rows = self.estimate_groups(&input, group_by);
                let est = Est {
                    rows,
                    cost: input.est().cost
                        + input.est().rows * CPU_TUPLE_COST * 2.0
                        + rows * CPU_TUPLE_COST,
                    width: schema_width(schema),
                };
                Ok(PhysPlan::HashAggregate {
                    id: self.id(),
                    input: Box::new(input),
                    group_by: group_by.clone(),
                    aggregates: aggregates.clone(),
                    schema: schema.clone(),
                    est,
                })
            }
            LogicalPlan::Sort { input, keys, limit } => {
                let input = self.node(input)?;
                if self.input_already_sorted(&input, keys) {
                    let rows = limit.unwrap_or(u64::MAX).min(input.est().rows as u64) as f64;
                    let est = Est {
                        rows,
                        cost: input.est().cost,
                        width: input.est().width,
                    };
                    return Ok(match limit {
                        Some(n) => PhysPlan::Limit {
                            id: self.id(),
                            input: Box::new(input),
                            limit: Some(*n),
                            offset: 0,
                            est,
                        },
                        None => input,
                    });
                }
                let rows = input.est().rows;
                let n = limit.unwrap_or(u64::MAX).min(rows as u64).max(2) as f64;
                let spill = if rows > self.sort_budget_rows(&input) {
                    2.0
                } else {
                    1.0
                };
                let est = Est {
                    rows: limit.unwrap_or(u64::MAX).min(rows as u64) as f64,
                    cost: input.est().cost
                        + rows * n.log2() * CPU_OPERATOR_COST * 2.0 * spill
                        + rows * CPU_TUPLE_COST,
                    width: input.est().width,
                };
                Ok(PhysPlan::Sort {
                    id: self.id(),
                    input: Box::new(input),
                    keys: keys.clone(),
                    limit: *limit,
                    est,
                })
            }
            LogicalPlan::Limit {
                input,
                limit,
                offset,
            } => {
                let input = self.node(input)?;
                let est = Est {
                    rows: limit.unwrap_or(u64::MAX).min(input.est().rows as u64) as f64,
                    cost: input.est().cost + input.est().rows * CPU_OPERATOR_COST,
                    width: input.est().width,
                };
                Ok(PhysPlan::Limit {
                    id: self.id(),
                    input: Box::new(input),
                    limit: *limit,
                    offset: *offset,
                    est,
                })
            }
            LogicalPlan::Distinct { input } => {
                let input = self.node(input)?;
                let est = Est::passthrough(&input.est(), input.est().rows * CPU_TUPLE_COST * 2.0);
                Ok(PhysPlan::Distinct {
                    id: self.id(),
                    input: Box::new(input),
                    est: Est {
                        rows: (est.rows * 0.5).max(1.0),
                        cost: est.cost,
                        width: est.width,
                    },
                })
            }
        }
    }

    /// Rows that fit the sort memory budget at the input's width.
    pub fn sort_budget_rows(&self, input: &PhysPlan) -> f64 {
        let width = input.est().width.max(16.0);
        (64.0 * 1024.0 * 1024.0 / width).max(10_000.0)
    }

    fn estimate_groups(&self, input: &PhysPlan, group_by: &[BoundExpr]) -> f64 {
        if group_by.is_empty() {
            return 1.0;
        }
        let mut groups = 1.0;
        for g in group_by {
            groups *= match g {
                BoundExpr::Column { idx, .. } => {
                    self.stats
                        .distinct_estimate(input.schema(), *idx, input.est().rows)
                }
                _ => input.est().rows.max(1.0).sqrt(),
            };
        }
        groups.min(input.est().rows.max(1.0)).max(1.0)
    }

    /// True when an index scan already yields rows in sort-key order.
    fn input_already_sorted(&self, input: &PhysPlan, keys: &[SortKey]) -> bool {
        if keys.is_empty() || keys.iter().any(|k| !k.asc) {
            return false;
        }
        match input {
            PhysPlan::IndexScan {
                columns, index_id, ..
            } => {
                let Some(idx) = self.catalog.indexes.iter().find(|i| i.id == *index_id) else {
                    return false;
                };
                if idx.columns.len() < keys.len() {
                    return false;
                }
                keys.iter().enumerate().all(|(i, k)| {
                    matches!(
                        &k.expr,
                        BoundExpr::Column { idx: pos, .. } if columns.get(*pos) == Some(&idx.columns[i])
                    )
                })
            }
            PhysPlan::Filter { input, .. } => self.input_already_sorted(input, keys),
            _ => false,
        }
    }

    fn scan(&mut self, scan: &LogicalPlan, predicate: Option<&BoundExpr>) -> Result<PhysPlan> {
        let LogicalPlan::Scan {
            table_id,
            alias,
            columns,
            schema,
        } = scan
        else {
            return Err(KestrelError::internal("scan expected"));
        };
        let (table_id, alias, columns, schema) =
            (*table_id, alias.clone(), columns.clone(), schema.clone());
        let rows = self.stats.rows_of(table_id);
        let width = schema_width(&schema);
        let seq_cost = self.stats.seq_scan_cost(table_id, rows);
        let mut choice = None;
        if self.opts.enable_index_scan {
            if let Some(pred) = predicate {
                choice = self.choose_index(table_id, &columns, &schema, pred, seq_cost);
            }
        }
        match choice {
            Some((cost, index_id, bounds, residual)) => {
                let sel = self.stats.selectivity(predicate.unwrap_or(&TRUE), &schema);
                Ok(PhysPlan::IndexScan {
                    id: self.id(),
                    table_id,
                    alias,
                    columns,
                    schema,
                    index_id,
                    bounds,
                    filter: combine_and(residual),
                    est: Est {
                        rows: (rows * sel).max(0.0),
                        cost,
                        width,
                    },
                })
            }
            None => {
                let filter_cpu = predicate
                    .map(|p| split_and(p).len() as f64 * rows * CPU_OPERATOR_COST * 2.0)
                    .unwrap_or(0.0);
                let sel = predicate
                    .map(|p| self.stats.selectivity(p, &schema))
                    .unwrap_or(1.0);
                Ok(PhysPlan::SeqScan {
                    id: self.id(),
                    table_id,
                    alias,
                    columns,
                    schema,
                    filter: predicate.cloned(),
                    with_rid: false,
                    est: Est {
                        rows: rows * sel,
                        cost: seq_cost + filter_cpu,
                        width,
                    },
                })
            }
        }
    }

    /// Cheapest index path for a pushed-down predicate. Returns the path's
    /// cost, the index, the key bounds, and the conjuncts left over.
    fn choose_index(
        &self,
        table_id: u32,
        columns: &[usize],
        schema: &Schema,
        predicate: &BoundExpr,
        seq_cost: f64,
    ) -> Option<(f64, u32, KeyBounds, Vec<BoundExpr>)> {
        let conjuncts = split_and(predicate);
        let rows = self.stats.rows_of(table_id);
        let mut best: Option<(f64, u32, KeyBounds, Vec<BoundExpr>)> = None;
        for index in self.catalog.indexes_of(table_id) {
            if index.root == 0 {
                continue;
            }
            let mut used = vec![false; conjuncts.len()];
            let mut eq: Vec<Value> = Vec::new();
            let mut range: Option<Bound> = None;
            let mut sel = 1.0;
            for &col in &index.columns {
                let Some(pos) = columns.iter().position(|c| *c == col) else {
                    break;
                };
                let Some((ci, value)) = find_eq(&conjuncts, &used, pos) else {
                    break;
                };
                used[ci] = true;
                sel *= self
                    .stats
                    .selectivity(&column_eq(pos, schema, value.clone()), schema);
                eq.push(value);
            }
            if eq.len() < index.columns.len() {
                let col = index.columns[eq.len()];
                if let Some(pos) = columns.iter().position(|c| *c == col) {
                    if let Some((ci, bound)) = find_range(&conjuncts, &used, pos) {
                        used[ci] = true;
                        sel *= self.stats.selectivity(&conjuncts[ci], schema);
                        range = Some(bound);
                    }
                }
            }
            if eq.is_empty() && range.is_none() {
                continue;
            }
            let bounds = key_bounds(&eq, range);
            let matched = (rows * sel).max(1.0);
            let height = crate::optimizer::stats::index_height(rows);
            let cost = (height + 1.0) * RANDOM_PAGE_COST
                + matched * (RANDOM_PAGE_COST + CPU_TUPLE_COST + CPU_OPERATOR_COST);
            let residual: Vec<BoundExpr> = conjuncts
                .iter()
                .enumerate()
                .filter(|(i, _)| !used[*i])
                .map(|(_, c)| c.clone())
                .collect();
            if cost < seq_cost && best.as_ref().map(|b| cost < b.0).unwrap_or(true) {
                best = Some((cost, index.id, bounds, residual));
            }
        }
        best
    }

    fn join(&mut self, join: &LogicalPlan) -> Result<PhysPlan> {
        if self.opts.enable_join_reorder
            && join.all_inner()
            && join.rel_count() <= self.opts.max_dp_relations
        {
            return self.join_dp(join);
        }
        self.join_written(join)
    }

    fn join_written(&mut self, join: &LogicalPlan) -> Result<PhysPlan> {
        let LogicalPlan::Join {
            left,
            right,
            kind,
            condition,
            ..
        } = join
        else {
            return Err(KestrelError::internal("join expected"));
        };
        let l = self.node(left)?;
        let r = self.node(right)?;
        self.choose_join(l, r, *kind, condition.clone())
    }

    fn choose_join(
        &mut self,
        left: PhysPlan,
        right: PhysPlan,
        kind: JoinKind,
        condition: Option<BoundExpr>,
    ) -> Result<PhysPlan> {
        let left_len = left.schema().len();
        let schema = concat_schemas(left.schema(), right.schema());
        let conjuncts = condition.map(|c| split_and(&c)).unwrap_or_default();
        let classes = EquivalenceClasses::from_conjuncts(&conjuncts, schema.len());
        let mut counted_pairs: Vec<(usize, usize)> = Vec::new();
        let mut left_keys = Vec::new();
        let mut right_keys = Vec::new();
        let mut residual = Vec::new();
        let mut sel = 1.0;
        for c in &conjuncts {
            match equi_columns(c, left_len) {
                Some((l, r)) => {
                    let (a, b) = (classes.class_of(l), classes.class_of(r));
                    let pair = if a < b { (a, b) } else { (b, a) };
                    if !counted_pairs.contains(&pair) {
                        counted_pairs.push(pair);
                        sel *= self.stats.equi_join_sel(&schema, l, r);
                    }
                    left_keys.push(column_ref(l, &schema));
                    right_keys.push(column_ref(r - left_len, right.schema()));
                }
                None => {
                    sel *= self.stats.selectivity(c, &schema);
                    residual.push(c.clone());
                }
            }
        }
        let rows = (left.est().rows * right.est().rows * sel).max(1.0);
        let width = left.est().width + right.est().width;
        if !left_keys.is_empty() && self.opts.enable_hash_join {
            let build_left = kind == JoinKind::Inner && left.est().rows <= right.est().rows;
            let (build_rows, probe_rows) = if build_left {
                (left.est().rows, right.est().rows)
            } else {
                (right.est().rows, left.est().rows)
            };
            let cost = left.est().cost
                + right.est().cost
                + build_rows * CPU_TUPLE_COST * 2.0
                + probe_rows * (CPU_TUPLE_COST + CPU_OPERATOR_COST * left_keys.len() as f64);
            Ok(PhysPlan::HashJoin {
                id: self.id(),
                left: Box::new(left),
                right: Box::new(right),
                build_left,
                left_keys,
                right_keys,
                residual: combine_and(residual),
                kind,
                schema,
                est: Est { rows, cost, width },
            })
        } else {
            let cost = left.est().cost
                + right.est().cost
                + left.est().rows
                    * right.est().rows
                    * CPU_OPERATOR_COST
                    * (conjuncts.len() as f64 + 1.0)
                + right.est().rows * CPU_TUPLE_COST;
            Ok(PhysPlan::NestedLoopJoin {
                id: self.id(),
                left: Box::new(left),
                right: Box::new(right),
                kind,
                condition: combine_and(conjuncts),
                schema,
                est: Est { rows, cost, width },
            })
        }
    }

    /// Selinger-style enumeration: every subset of the relations keeps its
    /// cheapest plan; supersets are built by joining disjoint subsets.
    /// Cross products are only considered when no split has a joining
    /// predicate. A final projection restores the FROM-clause column order.
    fn join_dp(&mut self, join: &LogicalPlan) -> Result<PhysPlan> {
        let mut rels: Vec<LogicalPlan> = Vec::new();
        let mut conjuncts: Vec<BoundExpr> = Vec::new();
        flatten_inner(join, 0, &mut rels, &mut conjuncts);
        let original_schema = join.schema().clone();
        let n = rels.len();
        let mut offsets = Vec::with_capacity(n);
        let mut acc = 0usize;
        for r in &rels {
            offsets.push(acc);
            acc += r.schema().len();
        }
        let mut global_schema = Schema::new();
        for r in &rels {
            global_schema.extend_from_slice(r.schema());
        }
        // Close the equality graph before classifying conjuncts. The extra
        // edges let the dynamic program see connections that the written
        // join tree only implies transitively, and constants travel with
        // them so an index on the far side becomes usable.
        let classes = EquivalenceClasses::from_conjuncts(&conjuncts, global_schema.len());
        let existing_eq: Vec<(usize, usize)> = conjuncts
            .iter()
            .filter_map(|c| match c {
                BoundExpr::Binary {
                    op: BinOp::Eq,
                    left,
                    right,
                } => match (left.as_ref(), right.as_ref()) {
                    (BoundExpr::Column { idx: l, .. }, BoundExpr::Column { idx: r, .. }) => {
                        Some(if l < r { (*l, *r) } else { (*r, *l) })
                    }
                    _ => None,
                },
                _ => None,
            })
            .collect();
        let existing_const: Vec<usize> = conjuncts
            .iter()
            .filter_map(|c| match c {
                BoundExpr::Binary {
                    op: BinOp::Eq,
                    left,
                    right,
                } => match (left.as_ref(), right.as_ref()) {
                    (BoundExpr::Column { idx, .. }, BoundExpr::Literal { .. }) => Some(*idx),
                    (BoundExpr::Literal { .. }, BoundExpr::Column { idx, .. }) => Some(*idx),
                    _ => None,
                },
                _ => None,
            })
            .collect();
        for (l, r) in classes.derived_equalities(&existing_eq) {
            conjuncts.push(BoundExpr::Binary {
                op: BinOp::Eq,
                left: Box::new(column_ref(l, &global_schema)),
                right: Box::new(column_ref(r, &global_schema)),
            });
        }
        for (col, value) in classes.derived_constants(&existing_const) {
            conjuncts.push(column_eq(col, &global_schema, value));
        }
        let rel_of =
            |global: usize| -> usize { offsets.iter().rposition(|o| *o <= global).unwrap_or(0) };
        // Single-relation conjuncts go back onto their relation so the
        // dynamic program sees filtered base plans; multi-relation ones
        // drive the join order; constants stay for the top of the tree.
        let mut per_rel: Vec<Vec<BoundExpr>> = vec![Vec::new(); n];
        let mut join_conjuncts: Vec<(BoundExpr, u32)> = Vec::new();
        let mut leftover: Vec<BoundExpr> = Vec::new();
        for c in conjuncts {
            let t = c
                .columns()
                .iter()
                .fold(0u32, |m, col| m | (1 << rel_of(*col)));
            match t.count_ones() {
                0 => leftover.push(c),
                1 => {
                    let rel = t.trailing_zeros() as usize;
                    let base = offsets[rel];
                    per_rel[rel].push(c.remap(&|g| g - base));
                }
                _ => join_conjuncts.push((c, t)),
            }
        }
        let touch: Vec<u32> = join_conjuncts.iter().map(|(_, t)| *t).collect();
        let mut best: HashMap<u32, Candidate> = HashMap::new();
        for (i, rel) in rels.iter().enumerate() {
            let scan = self.node(rel)?;
            let plan = match combine_and(per_rel[i].clone()) {
                Some(pred) => {
                    let input = scan.est();
                    let sel = self.stats.selectivity(&pred, scan.schema());
                    PhysPlan::Filter {
                        id: self.id(),
                        input: Box::new(scan),
                        predicate: pred,
                        est: Est {
                            rows: input.rows * sel,
                            cost: input.cost + input.rows * CPU_OPERATOR_COST * 2.0,
                            width: input.width,
                        },
                    }
                }
                None => scan,
            };
            best.insert(
                1 << i,
                Candidate {
                    cost: plan.est().cost,
                    plan,
                    order: vec![i],
                    lengths: vec![rel.schema().len()],
                },
            );
        }
        let full = (1u32 << n) - 1;
        for size in 2..=n {
            for mask in masks_of_size(size, n) {
                let mut best_here: Option<Candidate> = None;
                let cross_ok = !has_connected_split(mask, &touch);
                let mut sub = (mask - 1) & mask;
                while sub != 0 {
                    let right_mask = mask ^ sub;
                    if sub > right_mask && right_mask != 0 {
                        if let Some(l) = best.get(&sub).cloned() {
                            if let Some(r) = best.get(&right_mask).cloned() {
                                let connecting: Vec<BoundExpr> = join_conjuncts
                                    .iter()
                                    .filter(|(_, t)| *t & sub != 0 && *t & right_mask != 0)
                                    .map(|(c, _)| {
                                        c.remap(&|g| {
                                            let rel = rel_of(g);
                                            let local = g - offsets[rel];
                                            match l.position(rel) {
                                                Some(p) => p + local,
                                                None => {
                                                    l.plan.schema().len()
                                                        + r.position(rel).unwrap_or(0)
                                                        + local
                                                }
                                            }
                                        })
                                    })
                                    .collect();
                                if !connecting.is_empty() || cross_ok {
                                    let cond = combine_and(connecting);
                                    let plan = self.choose_join(
                                        l.plan.clone(),
                                        r.plan.clone(),
                                        JoinKind::Inner,
                                        cond,
                                    )?;
                                    if best_here
                                        .as_ref()
                                        .map(|b| plan.est().cost < b.cost)
                                        .unwrap_or(true)
                                    {
                                        let mut order = l.order.clone();
                                        order.extend(r.order.iter().copied());
                                        let mut lengths = l.lengths.clone();
                                        lengths.extend(r.lengths.iter().copied());
                                        best_here = Some(Candidate {
                                            cost: plan.est().cost,
                                            plan,
                                            order,
                                            lengths,
                                        });
                                    }
                                }
                            }
                        }
                    }
                    sub = (sub - 1) & mask;
                }
                if let Some(c) = best_here {
                    best.insert(mask, c);
                }
            }
        }
        let Some(final_c) = best.get(&full) else {
            return self.join_written(join);
        };
        let mut plan = final_c.plan.clone();
        let mut exprs = Vec::with_capacity(original_schema.len());
        for (g, f) in original_schema.iter().enumerate() {
            let rel = rel_of(g);
            let local = g - offsets[rel];
            let pos = final_c.position(rel).unwrap_or(0) + local;
            exprs.push(BoundExpr::Column {
                idx: pos,
                name: f.name.clone(),
                data_type: f.data_type,
                nullable: f.nullable,
                span: Span::start(),
            });
        }
        let est = Est {
            rows: plan.est().rows,
            cost: plan.est().cost + plan.est().rows * CPU_TUPLE_COST,
            width: schema_width(&original_schema),
        };
        plan = PhysPlan::Project {
            id: self.id(),
            input: Box::new(plan),
            exprs,
            schema: original_schema.clone(),
            est,
        };
        if let Some(pred) = combine_and(leftover) {
            let sel = self.stats.selectivity(&pred, &original_schema);
            let input = plan.est();
            plan = PhysPlan::Filter {
                id: self.id(),
                input: Box::new(plan),
                predicate: pred,
                est: Est {
                    rows: input.rows * sel,
                    cost: input.cost + input.rows * CPU_OPERATOR_COST,
                    width: input.width,
                },
            };
        }
        Ok(plan)
    }
}

const TRUE: BoundExpr = BoundExpr::Literal {
    value: Value::Bool(true),
};

struct Bound {
    low: Option<(Value, bool)>,
    high: Option<(Value, bool)>,
}

fn key_bounds(eq: &[Value], range: Option<Bound>) -> KeyBounds {
    let mut low = encode_key_prefix(eq);
    let mut high = encode_key_prefix(eq);
    high.push(0xFF);
    if let Some(r) = range {
        match r.low {
            Some((v, true)) => low.extend_from_slice(&encode_key_prefix(&[v])),
            Some((v, false)) => {
                low.extend_from_slice(&encode_key_prefix(&[v]));
                low.push(0xFF);
            }
            None => {
                low.clear();
                low.push(0x00);
            }
        }
        match r.high {
            Some((v, true)) => {
                high = encode_key_prefix(eq);
                high.extend_from_slice(&encode_key_prefix(&[v]));
                high.push(0xFF);
            }
            Some((v, false)) => {
                high = encode_key_prefix(eq);
                high.extend_from_slice(&encode_key_prefix(&[v]));
            }
            None => {
                high = vec![0xFF];
            }
        }
    }
    KeyBounds {
        low: Some(low),
        high: Some(high),
    }
}

fn has_connected_split(mask: u32, touch: &[u32]) -> bool {
    let mut sub = (mask - 1) & mask;
    while sub != 0 {
        let right = mask ^ sub;
        if right != 0 && sub < right && touch.iter().any(|t| *t & sub != 0 && *t & right != 0) {
            return true;
        }
        sub = (sub - 1) & mask;
    }
    false
}

fn masks_of_size(size: usize, n: usize) -> Vec<u32> {
    (1..(1u32 << n))
        .filter(|m| m.count_ones() as usize == size)
        .collect()
}

fn flatten_inner(
    plan: &LogicalPlan,
    offset: usize,
    rels: &mut Vec<LogicalPlan>,
    conjuncts: &mut Vec<BoundExpr>,
) {
    match plan {
        LogicalPlan::Join {
            left,
            right,
            condition,
            ..
        } => {
            flatten_inner(left, offset, rels, conjuncts);
            let right_offset = offset + left.schema().len();
            flatten_inner(right, right_offset, rels, conjuncts);
            conjuncts.extend(
                condition
                    .iter()
                    .flat_map(split_and)
                    .map(|c| c.remap(&|g| g + offset)),
            );
        }
        LogicalPlan::Filter { input, predicate } => {
            flatten_inner(input, offset, rels, conjuncts);
            conjuncts.extend(
                split_and(predicate)
                    .into_iter()
                    .map(|c| c.remap(&|g| g + offset)),
            );
        }
        other => rels.push(other.clone()),
    }
}

impl LogicalPlan {
    fn all_inner(&self) -> bool {
        match self {
            LogicalPlan::Join {
                kind: JoinKind::Inner,
                left,
                right,
                ..
            } => left.all_inner() && right.all_inner(),
            LogicalPlan::Join { .. } => false,
            other => other.children().iter().all(|c| c.all_inner()),
        }
    }

    fn rel_count(&self) -> usize {
        match self {
            LogicalPlan::Scan { .. } => 1,
            other => other.children().iter().map(|c| c.rel_count()).sum(),
        }
    }
}

fn column_ref(idx: usize, schema: &Schema) -> BoundExpr {
    let f = &schema[idx];
    BoundExpr::Column {
        idx,
        name: f.name.clone(),
        data_type: f.data_type,
        nullable: f.nullable,
        span: Span::start(),
    }
}

fn column_eq(pos: usize, schema: &Schema, value: Value) -> BoundExpr {
    BoundExpr::Binary {
        op: BinOp::Eq,
        left: Box::new(column_ref(pos, schema)),
        right: Box::new(BoundExpr::Literal { value }),
    }
}

/// Column positions of `a = b` when one side belongs to the left input.
fn equi_columns(c: &BoundExpr, left_len: usize) -> Option<(usize, usize)> {
    let BoundExpr::Binary {
        op: BinOp::Eq,
        left,
        right,
    } = c
    else {
        return None;
    };
    match (left.as_ref(), right.as_ref()) {
        (BoundExpr::Column { idx: l, .. }, BoundExpr::Column { idx: r, .. }) => {
            match (*l < left_len, *r < left_len) {
                (true, false) => Some((*l, *r)),
                (false, true) => Some((*r, *l)),
                _ => None,
            }
        }
        _ => None,
    }
}

fn literal_of(e: &BoundExpr) -> Option<Value> {
    match e {
        BoundExpr::Literal { value } if !value.is_null() => Some(value.clone()),
        _ => None,
    }
}

fn find_eq(conjuncts: &[BoundExpr], used: &[bool], pos: usize) -> Option<(usize, Value)> {
    conjuncts.iter().enumerate().find_map(|(i, c)| {
        if used[i] {
            return None;
        }
        let BoundExpr::Binary {
            op: BinOp::Eq,
            left,
            right,
        } = c
        else {
            return None;
        };
        match (left.as_ref(), right.as_ref()) {
            (BoundExpr::Column { idx, .. }, r) if *idx == pos => literal_of(r).map(|v| (i, v)),
            (l, BoundExpr::Column { idx, .. }) if *idx == pos => literal_of(l).map(|v| (i, v)),
            _ => None,
        }
    })
}

fn find_range(conjuncts: &[BoundExpr], used: &[bool], pos: usize) -> Option<(usize, Bound)> {
    let is_col = |e: &BoundExpr| matches!(e, BoundExpr::Column { idx, .. } if *idx == pos);
    conjuncts.iter().enumerate().find_map(|(i, c)| {
        if used[i] {
            return None;
        }
        match c {
            BoundExpr::Between {
                expr,
                low,
                high,
                negated: false,
            } if is_col(expr) => Some((
                i,
                Bound {
                    low: Some((literal_of(low)?, true)),
                    high: Some((literal_of(high)?, true)),
                },
            )),
            BoundExpr::Binary { op, left, right } => {
                if *op == BinOp::Eq {
                    return None;
                }
                let (col_left, v) = match (is_col(left), is_col(right)) {
                    (true, false) => (true, literal_of(right)?),
                    (false, true) => (false, literal_of(left)?),
                    _ => return None,
                };
                let op = if col_left { *op } else { flip(*op) };
                let bound = match op {
                    BinOp::Lt => Bound {
                        low: None,
                        high: Some((v, false)),
                    },
                    BinOp::Le => Bound {
                        low: None,
                        high: Some((v, true)),
                    },
                    BinOp::Gt => Bound {
                        low: Some((v, false)),
                        high: None,
                    },
                    BinOp::Ge => Bound {
                        low: Some((v, true)),
                        high: None,
                    },
                    _ => return None,
                };
                Some((i, bound))
            }
            _ => None,
        }
    })
}

fn flip(op: BinOp) -> BinOp {
    match op {
        BinOp::Lt => BinOp::Gt,
        BinOp::Le => BinOp::Ge,
        BinOp::Gt => BinOp::Lt,
        BinOp::Ge => BinOp::Le,
        other => other,
    }
}
