// Copyright (c) 2026 Kristian Raymund A. Espedido
// SPDX-License-Identifier: Apache-2.0

//! Rule-based rewrites over the logical plan: predicate pushdown, projection
//! pruning, constant folding, and limit pushdown into sorts (top-N).

use crate::binder::BoundExpr;
use crate::exec::eval;
use crate::logical::{concat_schemas, LogicalPlan, SortKey};
use crate::sql::ast::{BinOp, JoinKind};
use crate::types::Value;

/// Split a predicate on top-level ANDs.
pub fn split_and(e: &BoundExpr) -> Vec<BoundExpr> {
    match e {
        BoundExpr::Binary {
            op: BinOp::And,
            left,
            right,
        } => {
            let mut out = split_and(left);
            out.extend(split_and(right));
            out
        }
        other => vec![other.clone()],
    }
}

pub fn combine_and(mut parts: Vec<BoundExpr>) -> Option<BoundExpr> {
    parts.dedup();
    let mut it = parts.into_iter();
    let mut acc = it.next()?;
    for p in it {
        acc = BoundExpr::Binary {
            op: BinOp::And,
            left: Box::new(acc),
            right: Box::new(p),
        };
    }
    Some(acc)
}

/// Replace every column reference with the expression that produces it.
fn substitute_columns(e: &BoundExpr, producers: &[BoundExpr]) -> BoundExpr {
    match e {
        BoundExpr::Column { idx, .. } => producers[*idx].clone(),
        BoundExpr::Literal { .. } | BoundExpr::Subquery { .. } | BoundExpr::Agg { .. } => e.clone(),
        BoundExpr::Binary { op, left, right } => BoundExpr::Binary {
            op: *op,
            left: Box::new(substitute_columns(left, producers)),
            right: Box::new(substitute_columns(right, producers)),
        },
        BoundExpr::Unary { op, expr } => BoundExpr::Unary {
            op: *op,
            expr: Box::new(substitute_columns(expr, producers)),
        },
        BoundExpr::Func { func, args } => BoundExpr::Func {
            func: *func,
            args: args
                .iter()
                .map(|a| substitute_columns(a, producers))
                .collect(),
        },
        BoundExpr::Case {
            operand,
            branches,
            else_expr,
            data_type,
        } => BoundExpr::Case {
            operand: operand
                .as_ref()
                .map(|o| Box::new(substitute_columns(o, producers))),
            branches: branches
                .iter()
                .map(|(w, t)| {
                    (
                        substitute_columns(w, producers),
                        substitute_columns(t, producers),
                    )
                })
                .collect(),
            else_expr: else_expr
                .as_ref()
                .map(|x| Box::new(substitute_columns(x, producers))),
            data_type: *data_type,
        },
        BoundExpr::In {
            expr,
            list,
            negated,
        } => BoundExpr::In {
            expr: Box::new(substitute_columns(expr, producers)),
            list: list
                .iter()
                .map(|x| substitute_columns(x, producers))
                .collect(),
            negated: *negated,
        },
        BoundExpr::Between {
            expr,
            low,
            high,
            negated,
        } => BoundExpr::Between {
            expr: Box::new(substitute_columns(expr, producers)),
            low: Box::new(substitute_columns(low, producers)),
            high: Box::new(substitute_columns(high, producers)),
            negated: *negated,
        },
        BoundExpr::Like {
            expr,
            pattern,
            negated,
        } => BoundExpr::Like {
            expr: Box::new(substitute_columns(expr, producers)),
            pattern: Box::new(substitute_columns(pattern, producers)),
            negated: *negated,
        },
        BoundExpr::IsNull { expr, negated } => BoundExpr::IsNull {
            expr: Box::new(substitute_columns(expr, producers)),
            negated: *negated,
        },
    }
}

/// Evaluate constant subtrees once at plan time. A constant that fails to
/// evaluate (division by zero) is left in place so the error surfaces at
/// execution with the rest of the query's diagnostics.
pub fn fold_constants(e: &BoundExpr) -> BoundExpr {
    let folded = match e {
        BoundExpr::Literal { .. }
        | BoundExpr::Column { .. }
        | BoundExpr::Subquery { .. }
        | BoundExpr::Agg { .. } => return e.clone(),
        BoundExpr::Binary { op, left, right } => {
            let l = fold_constants(left);
            let r = fold_constants(right);
            match simplify_bool(*op, &l, &r) {
                Some(s) => return s,
                None => BoundExpr::Binary {
                    op: *op,
                    left: Box::new(l),
                    right: Box::new(r),
                },
            }
        }
        BoundExpr::Unary { op, expr } => BoundExpr::Unary {
            op: *op,
            expr: Box::new(fold_constants(expr)),
        },
        BoundExpr::Func { func, args } => BoundExpr::Func {
            func: *func,
            args: args.iter().map(fold_constants).collect(),
        },
        BoundExpr::Case {
            operand,
            branches,
            else_expr,
            data_type,
        } => {
            let op = operand.as_ref().map(|o| Box::new(fold_constants(o)));
            let all_const = op.as_ref().map(|o| o.is_constant()).unwrap_or(true)
                && branches
                    .iter()
                    .all(|(w, t)| w.is_constant() && t.is_constant())
                && else_expr.as_ref().map(|x| x.is_constant()).unwrap_or(true);
            let br = branches
                .iter()
                .map(|(w, t)| (fold_constants(w), fold_constants(t)))
                .collect::<Vec<_>>();
            let el = else_expr.as_ref().map(|x| Box::new(fold_constants(x)));
            let built = BoundExpr::Case {
                operand: op,
                branches: br,
                else_expr: el,
                data_type: *data_type,
            };
            if all_const {
                if let Ok(v) = eval(&built, &[], &[]) {
                    return BoundExpr::Literal { value: v };
                }
            }
            return built;
        }
        BoundExpr::In {
            expr,
            list,
            negated,
        } => BoundExpr::In {
            expr: Box::new(fold_constants(expr)),
            list: list.iter().map(fold_constants).collect(),
            negated: *negated,
        },
        BoundExpr::Between {
            expr,
            low,
            high,
            negated,
        } => BoundExpr::Between {
            expr: Box::new(fold_constants(expr)),
            low: Box::new(fold_constants(low)),
            high: Box::new(fold_constants(high)),
            negated: *negated,
        },
        BoundExpr::Like {
            expr,
            pattern,
            negated,
        } => BoundExpr::Like {
            expr: Box::new(fold_constants(expr)),
            pattern: Box::new(fold_constants(pattern)),
            negated: *negated,
        },
        BoundExpr::IsNull { expr, negated } => BoundExpr::IsNull {
            expr: Box::new(fold_constants(expr)),
            negated: *negated,
        },
    };
    if folded.is_constant() {
        if let Ok(v) = eval(&folded, &[], &[]) {
            return BoundExpr::Literal { value: v };
        }
    }
    folded
}

fn simplify_bool(op: BinOp, l: &BoundExpr, r: &BoundExpr) -> Option<BoundExpr> {
    let truth = |e: &BoundExpr| -> Option<Option<bool>> {
        match e {
            BoundExpr::Literal {
                value: Value::Bool(b),
            } => Some(Some(*b)),
            BoundExpr::Literal { value: Value::Null } => Some(None),
            _ => None,
        }
    };
    match op {
        BinOp::And => {
            if truth(l) == Some(Some(false)) || truth(r) == Some(Some(false)) {
                return Some(BoundExpr::Literal {
                    value: Value::Bool(false),
                });
            }
            if truth(l) == Some(Some(true)) {
                return Some(r.clone());
            }
            if truth(r) == Some(Some(true)) {
                return Some(l.clone());
            }
            None
        }
        BinOp::Or => {
            if truth(l) == Some(Some(true)) || truth(r) == Some(Some(true)) {
                return Some(BoundExpr::Literal {
                    value: Value::Bool(true),
                });
            }
            if truth(l) == Some(Some(false)) {
                return Some(r.clone());
            }
            if truth(r) == Some(Some(false)) {
                return Some(l.clone());
            }
            None
        }
        _ => None,
    }
}

pub fn fold_plan_constants(plan: &LogicalPlan) -> LogicalPlan {
    match plan {
        LogicalPlan::Single => LogicalPlan::Single,
        LogicalPlan::Scan { .. } => plan.clone(),
        LogicalPlan::Filter { input, predicate } => LogicalPlan::Filter {
            input: Box::new(fold_plan_constants(input)),
            predicate: fold_constants(predicate),
        },
        LogicalPlan::Project {
            input,
            exprs,
            schema,
        } => LogicalPlan::Project {
            input: Box::new(fold_plan_constants(input)),
            exprs: exprs.iter().map(fold_constants).collect(),
            schema: schema.clone(),
        },
        LogicalPlan::Join {
            left,
            right,
            kind,
            condition,
            schema,
        } => LogicalPlan::Join {
            left: Box::new(fold_plan_constants(left)),
            right: Box::new(fold_plan_constants(right)),
            kind: *kind,
            condition: condition.as_ref().map(fold_constants),
            schema: schema.clone(),
        },
        LogicalPlan::Aggregate {
            input,
            group_by,
            aggregates,
            schema,
        } => LogicalPlan::Aggregate {
            input: Box::new(fold_plan_constants(input)),
            group_by: group_by.iter().map(fold_constants).collect(),
            aggregates: aggregates.clone(),
            schema: schema.clone(),
        },
        LogicalPlan::Sort { input, keys, limit } => LogicalPlan::Sort {
            input: Box::new(fold_plan_constants(input)),
            keys: keys
                .iter()
                .map(|k| SortKey {
                    expr: fold_constants(&k.expr),
                    asc: k.asc,
                })
                .collect(),
            limit: *limit,
        },
        LogicalPlan::Limit {
            input,
            limit,
            offset,
        } => LogicalPlan::Limit {
            input: Box::new(fold_plan_constants(input)),
            limit: *limit,
            offset: *offset,
        },
        LogicalPlan::Distinct { input } => LogicalPlan::Distinct {
            input: Box::new(fold_plan_constants(input)),
        },
    }
}

/// Move every pushable conjunct as close to its scan as the join type
/// allows. Inner-join ON conditions and WHERE conjuncts are treated alike.
pub fn push_predicates(plan: &LogicalPlan) -> LogicalPlan {
    match plan {
        LogicalPlan::Single | LogicalPlan::Scan { .. } => plan.clone(),
        LogicalPlan::Filter { input, predicate } => {
            let input = push_predicates(input);
            let parts = split_and(predicate);
            let (kept, input) = push_into(input, parts);
            match combine_and(kept) {
                Some(p) => LogicalPlan::Filter {
                    input: Box::new(input),
                    predicate: p,
                },
                None => input,
            }
        }
        LogicalPlan::Project {
            input,
            exprs,
            schema,
        } => LogicalPlan::Project {
            input: Box::new(push_predicates(input)),
            exprs: exprs.clone(),
            schema: schema.clone(),
        },
        LogicalPlan::Join {
            left,
            right,
            kind,
            condition,
            schema: _,
        } => {
            let left = push_predicates(left);
            let right = push_predicates(right);
            match condition {
                Some(c) => {
                    let left_len = left.schema().len();
                    let mut left_parts = Vec::new();
                    let mut right_parts = Vec::new();
                    let mut both = Vec::new();
                    for part in split_and(c) {
                        let cols = part.columns();
                        let all_left = cols.iter().all(|c| *c < left_len);
                        let all_right = cols.iter().all(|c| *c >= left_len);
                        let push_right_ok = *kind == JoinKind::Inner || all_right;
                        if all_left {
                            left_parts.push(part);
                        } else if all_right && push_right_ok {
                            right_parts.push(part.remap(&|i| i - left_len));
                        } else {
                            both.push(part);
                        }
                    }
                    let left = wrap_filter(left, left_parts);
                    let right = wrap_filter(right, right_parts);
                    LogicalPlan::Join {
                        schema: concat_schemas(left.schema(), right.schema()),
                        left: Box::new(left),
                        right: Box::new(right),
                        kind: *kind,
                        condition: combine_and(both),
                    }
                }
                None => {
                    let schema = concat_schemas(left.schema(), right.schema());
                    LogicalPlan::Join {
                        left: Box::new(left),
                        right: Box::new(right),
                        kind: *kind,
                        condition: None,
                        schema,
                    }
                }
            }
        }
        LogicalPlan::Aggregate {
            input,
            group_by,
            aggregates,
            schema,
        } => LogicalPlan::Aggregate {
            input: Box::new(push_predicates(input)),
            group_by: group_by.clone(),
            aggregates: aggregates.clone(),
            schema: schema.clone(),
        },
        LogicalPlan::Sort { input, keys, limit } => LogicalPlan::Sort {
            input: Box::new(push_predicates(input)),
            keys: keys.clone(),
            limit: *limit,
        },
        LogicalPlan::Limit {
            input,
            limit,
            offset,
        } => LogicalPlan::Limit {
            input: Box::new(push_predicates(input)),
            limit: *limit,
            offset: *offset,
        },
        LogicalPlan::Distinct { input } => LogicalPlan::Distinct {
            input: Box::new(push_predicates(input)),
        },
    }
}

fn wrap_filter(input: LogicalPlan, parts: Vec<BoundExpr>) -> LogicalPlan {
    match combine_and(parts) {
        Some(p) => LogicalPlan::Filter {
            input: Box::new(input),
            predicate: p,
        },
        None => input,
    }
}

/// Push conjuncts one level into `input`; returns the conjuncts that must
/// stay above it. Recursion continues while conjuncts keep moving.
fn push_into(input: LogicalPlan, parts: Vec<BoundExpr>) -> (Vec<BoundExpr>, LogicalPlan) {
    match input {
        LogicalPlan::Scan { .. } | LogicalPlan::Single => (parts, input),
        LogicalPlan::Filter {
            input: inner,
            predicate,
        } => {
            let mut merged = split_and(&predicate);
            merged.extend(parts);
            push_into(*inner, merged)
        }
        LogicalPlan::Sort { input, keys, limit } => {
            let (kept, input) = push_into(*input, parts);
            (
                kept,
                LogicalPlan::Sort {
                    input: Box::new(input),
                    keys,
                    limit,
                },
            )
        }
        LogicalPlan::Distinct { input } => {
            let (kept, input) = push_into(*input, parts);
            (
                kept,
                LogicalPlan::Distinct {
                    input: Box::new(input),
                },
            )
        }
        LogicalPlan::Project {
            input,
            exprs,
            schema,
        } => {
            let mut below = Vec::new();
            let mut kept = Vec::new();
            for part in parts {
                // Only push through projections of plain columns; pushing
                // past a computed expression would re-evaluate it per row.
                let plain = part.columns().iter().all(|c| {
                    matches!(
                        &exprs[*c],
                        BoundExpr::Column { .. } | BoundExpr::Literal { .. }
                    )
                });
                if plain {
                    below.push(substitute_columns(&part, &exprs));
                } else {
                    kept.push(part);
                }
            }
            let input = push_into(*input, below).1;
            (
                kept,
                LogicalPlan::Project {
                    input: Box::new(input),
                    exprs,
                    schema,
                },
            )
        }
        LogicalPlan::Aggregate {
            input,
            group_by,
            aggregates,
            schema,
        } => {
            let mut below = Vec::new();
            let mut kept = Vec::new();
            for part in parts {
                let cols = part.columns();
                let all_grouped = cols.iter().all(|c| {
                    *c < group_by.len()
                        && matches!(
                            &group_by[*c],
                            BoundExpr::Column { .. } | BoundExpr::Literal { .. }
                        )
                });
                if all_grouped {
                    below.push(substitute_columns(&part, &group_by));
                } else {
                    kept.push(part);
                }
            }
            let (still_kept, input) = push_into(*input, below);
            kept.extend(still_kept);
            (
                kept,
                LogicalPlan::Aggregate {
                    input: Box::new(input),
                    group_by,
                    aggregates,
                    schema,
                },
            )
        }
        LogicalPlan::Join {
            left,
            right,
            kind,
            condition,
            schema,
        } => {
            if kind == JoinKind::Left {
                // WHERE conjuncts on the right side of a left join must stay
                // above it: pushing them down would keep null-extended rows
                // that the WHERE clause is supposed to remove.
                let left_len = left.schema().len();
                let mut left_parts = Vec::new();
                let mut kept = Vec::new();
                for part in parts {
                    if part.columns().iter().all(|c| *c < left_len) {
                        left_parts.push(part);
                    } else {
                        kept.push(part);
                    }
                }
                let left = wrap_filter(*left, left_parts);
                return (
                    kept,
                    LogicalPlan::Join {
                        schema: concat_schemas(left.schema(), right.schema()),
                        left: Box::new(left),
                        right,
                        kind,
                        condition: condition.clone(),
                    },
                );
            }
            let mut both = split_and(condition.as_ref().unwrap_or(&BoundExpr::Literal {
                value: Value::Bool(true),
            }))
            .into_iter()
            .filter(|p| {
                !matches!(
                    p,
                    BoundExpr::Literal {
                        value: Value::Bool(true)
                    }
                )
            })
            .collect::<Vec<_>>();
            both.extend(parts);
            let joined = LogicalPlan::Join {
                left,
                right,
                kind,
                condition: combine_and(both),
                schema,
            };
            let redone = push_predicates(&joined);
            match redone {
                LogicalPlan::Filter { input, predicate } => (split_and(&predicate), *input),
                other => (Vec::new(), other),
            }
        }
        LogicalPlan::Limit { .. } => (parts, input),
    }
}

/// Top-N: fold `LIMIT n OFFSET m` above a sort into the sort's bound.
pub fn push_limits(plan: &LogicalPlan) -> LogicalPlan {
    match plan {
        LogicalPlan::Limit {
            input,
            limit,
            offset,
        } => match &**input {
            LogicalPlan::Sort {
                input: sorted,
                keys,
                ..
            } => {
                // The sort only needs the top limit+offset rows; the Limit
                // node stays above it to apply the offset.
                let bound = limit
                    .unwrap_or(u64::MAX.saturating_sub(*offset))
                    .saturating_add(*offset);
                LogicalPlan::Limit {
                    input: Box::new(LogicalPlan::Sort {
                        input: sorted.clone(),
                        keys: keys.clone(),
                        limit: Some(bound),
                    }),
                    limit: *limit,
                    offset: *offset,
                }
            }
            LogicalPlan::Project {
                input: inner,
                exprs,
                schema,
            } => {
                let limit_node = LogicalPlan::Limit {
                    input: inner.clone(),
                    limit: *limit,
                    offset: *offset,
                };
                LogicalPlan::Project {
                    input: Box::new(push_limits(&limit_node)),
                    exprs: exprs.clone(),
                    schema: schema.clone(),
                }
            }
            other => LogicalPlan::Limit {
                input: Box::new(push_limits(other)),
                limit: *limit,
                offset: *offset,
            },
        },
        LogicalPlan::Filter { input, predicate } => LogicalPlan::Filter {
            input: Box::new(push_limits(input)),
            predicate: predicate.clone(),
        },
        LogicalPlan::Project {
            input,
            exprs,
            schema,
        } => LogicalPlan::Project {
            input: Box::new(push_limits(input)),
            exprs: exprs.clone(),
            schema: schema.clone(),
        },
        LogicalPlan::Sort { input, keys, limit } => LogicalPlan::Sort {
            input: Box::new(push_limits(input)),
            keys: keys.clone(),
            limit: *limit,
        },
        LogicalPlan::Distinct { input } => LogicalPlan::Distinct {
            input: Box::new(push_limits(input)),
        },
        LogicalPlan::Join {
            left,
            right,
            kind,
            condition,
            schema,
        } => LogicalPlan::Join {
            left: Box::new(push_limits(left)),
            right: Box::new(push_limits(right)),
            kind: *kind,
            condition: condition.clone(),
            schema: schema.clone(),
        },
        LogicalPlan::Aggregate {
            input,
            group_by,
            aggregates,
            schema,
        } => LogicalPlan::Aggregate {
            input: Box::new(push_limits(input)),
            group_by: group_by.clone(),
            aggregates: aggregates.clone(),
            schema: schema.clone(),
        },
        LogicalPlan::Single | LogicalPlan::Scan { .. } => plan.clone(),
    }
}

/// Position reported for a column that pruning removed; never dereferenced.
const PRUNED: usize = usize::MAX / 2;

/// Remove scan columns no consumer reads. Returns the rewritten plan and a
/// map from old output positions to new ones (pruned positions map to a
/// sentinel that is never dereferenced).
pub fn prune_columns(plan: &LogicalPlan, required: Option<&[usize]>) -> (LogicalPlan, Vec<usize>) {
    let identity = |n: usize| (0..n).collect::<Vec<_>>();
    match plan {
        LogicalPlan::Single => (plan.clone(), Vec::new()),
        LogicalPlan::Scan {
            table_id,
            alias,
            columns,
            schema,
        } => {
            let wanted: Vec<usize> = match required {
                None => columns.clone(),
                Some(req) => {
                    let mut w: Vec<usize> = req.to_vec();
                    w.sort_unstable();
                    w.dedup();
                    w.into_iter()
                        .filter(|p| *p < columns.len())
                        .map(|p| columns[p])
                        .collect()
                }
            };
            let mapping: Vec<usize> = columns
                .iter()
                .map(|c| wanted.iter().position(|w| w == c).unwrap_or(PRUNED))
                .collect();
            let new_schema: Vec<_> = wanted
                .iter()
                .filter_map(|c| {
                    columns
                        .iter()
                        .position(|o| o == c)
                        .map(|i| schema[i].clone())
                })
                .collect();
            (
                LogicalPlan::Scan {
                    table_id: *table_id,
                    alias: alias.clone(),
                    columns: wanted,
                    schema: new_schema,
                },
                mapping,
            )
        }
        LogicalPlan::Filter { input, predicate } => {
            let mut need = predicate.columns();
            if let Some(req) = required {
                need.extend_from_slice(req);
            }
            let (input, map) = prune_columns(input, Some(&need));
            (
                LogicalPlan::Filter {
                    input: Box::new(input),
                    predicate: predicate.remap(&|i| map[i]),
                },
                map,
            )
        }
        LogicalPlan::Project {
            input,
            exprs,
            schema,
        } => {
            let mut need = Vec::new();
            for e in exprs {
                need.extend(e.columns());
            }
            let (input, map) = prune_columns(input, Some(&need));
            let exprs = exprs.iter().map(|e| e.remap(&|i| map[i])).collect();
            (
                LogicalPlan::Project {
                    input: Box::new(input),
                    exprs,
                    schema: schema.clone(),
                },
                identity(schema.len()),
            )
        }
        LogicalPlan::Join {
            left,
            right,
            kind,
            condition,
            schema: _,
        } => {
            let left_len = left.schema().len();
            let cond_cols = condition.as_ref().map(|c| c.columns()).unwrap_or_default();
            let mut left_need: Vec<usize> = cond_cols
                .iter()
                .copied()
                .filter(|c| *c < left_len)
                .collect();
            let mut right_need: Vec<usize> = cond_cols
                .iter()
                .copied()
                .filter(|c| *c >= left_len)
                .map(|c| c - left_len)
                .collect();
            if let Some(req) = required {
                for c in req {
                    if *c < left_len {
                        left_need.push(*c);
                    } else {
                        right_need.push(*c - left_len);
                    }
                }
            }
            let (left, lmap) = prune_columns(left, Some(&left_need));
            let (right, rmap) = prune_columns(right, Some(&right_need));
            let new_left_len = left.schema().len();
            let full_map: Vec<usize> = lmap
                .iter()
                .copied()
                .chain(rmap.iter().map(|m| m + new_left_len))
                .collect();
            let condition = condition.as_ref().map(|c| c.remap(&|i| full_map[i]));
            let schema = concat_schemas(left.schema(), right.schema());
            (
                LogicalPlan::Join {
                    left: Box::new(left),
                    right: Box::new(right),
                    kind: *kind,
                    condition,
                    schema,
                },
                full_map,
            )
        }
        LogicalPlan::Aggregate {
            input,
            group_by,
            aggregates,
            schema,
        } => {
            let mut need = Vec::new();
            for g in group_by {
                need.extend(g.columns());
            }
            for a in aggregates {
                need.extend(a.columns());
            }
            let (input, map) = prune_columns(input, Some(&need));
            let group_by = group_by.iter().map(|g| g.remap(&|i| map[i])).collect();
            let aggregates = aggregates.iter().map(|a| a.remap(&|i| map[i])).collect();
            (
                LogicalPlan::Aggregate {
                    input: Box::new(input),
                    group_by,
                    aggregates,
                    schema: schema.clone(),
                },
                identity(schema.len()),
            )
        }
        LogicalPlan::Sort { input, keys, limit } => {
            let mut need: Vec<usize> = keys.iter().flat_map(|k| k.expr.columns()).collect();
            if let Some(req) = required {
                need.extend_from_slice(req);
            }
            let (input, map) = prune_columns(input, Some(&need));
            (
                LogicalPlan::Sort {
                    input: Box::new(input),
                    keys: keys
                        .iter()
                        .map(|k| SortKey {
                            expr: k.expr.remap(&|i| map[i]),
                            asc: k.asc,
                        })
                        .collect(),
                    limit: *limit,
                },
                map,
            )
        }
        LogicalPlan::Limit {
            input,
            limit,
            offset,
        } => {
            let (input, map) = prune_columns(input, required);
            (
                LogicalPlan::Limit {
                    input: Box::new(input),
                    limit: *limit,
                    offset: *offset,
                },
                map,
            )
        }
        LogicalPlan::Distinct { input } => {
            let (input, map) = prune_columns(input, required);
            (
                LogicalPlan::Distinct {
                    input: Box::new(input),
                },
                map,
            )
        }
    }
}
