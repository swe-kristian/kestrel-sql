// Copyright (c) 2026 Kristian Raymund A. Espedido
// SPDX-License-Identifier: Apache-2.0

//! EXPLAIN rendering: an indented logical tree and a fixed-width physical
//! table with estimates and, under ANALYZE, actual rows and timings.

use crate::catalog::Catalog;
use crate::exec::ExecStats;
use crate::logical::LogicalPlan;
use crate::optimizer::physical::{KeyBounds, PhysPlan};

pub fn logical_tree(plan: &LogicalPlan) -> String {
    let mut out = String::new();
    walk_logical(plan, 0, &mut out);
    out
}

fn walk_logical(p: &LogicalPlan, depth: usize, out: &mut String) {
    out.push_str(&"  ".repeat(depth));
    out.push_str(&p.label());
    match p {
        LogicalPlan::Filter { predicate, .. } => out.push_str(&format!(" [{predicate}]")),
        LogicalPlan::Project { exprs, .. } => out.push_str(&format!(" [{}]", join_exprs(exprs))),
        LogicalPlan::Join {
            condition: Some(c), ..
        } => out.push_str(&format!(" [on {c}]")),
        LogicalPlan::Sort { keys, .. } => out.push_str(&format!(" [{}]", join_keys(keys))),
        LogicalPlan::Aggregate {
            group_by,
            aggregates,
            ..
        } => out.push_str(&format!(
            " [groups: {}; aggs: {}]",
            join_exprs(group_by),
            join_exprs(aggregates)
        )),
        _ => {}
    }
    out.push('\n');
    for c in p.children() {
        walk_logical(c, depth + 1, out);
    }
}

fn join_exprs(exprs: &[crate::binder::BoundExpr]) -> String {
    exprs
        .iter()
        .map(|e| e.to_string())
        .collect::<Vec<_>>()
        .join(", ")
}

fn join_keys(keys: &[crate::logical::SortKey]) -> String {
    keys.iter()
        .map(|k| format!("{}{}", k.expr, if k.asc { "" } else { " DESC" }))
        .collect::<Vec<_>>()
        .join(", ")
}

struct Line {
    depth: usize,
    id: usize,
    detail: String,
    est: crate::optimizer::physical::Est,
}

pub fn physical_tree(plan: &PhysPlan, catalog: &Catalog, stats: Option<&ExecStats>) -> String {
    let mut lines = Vec::new();
    walk_physical(plan, 0, catalog, &mut lines);
    let analyze = stats.is_some();
    let mut width_node = 4;
    for l in &lines {
        width_node = width_node.max(l.detail.chars().count() + 2 * l.depth);
    }
    let header = format!(
        " id | {:<width$} | est. rows | est. cost | width",
        "node",
        width = width_node
    );
    let mut header = header;
    if analyze {
        header.push_str(" | actual rows | time ms");
    }
    let mut out = String::new();
    out.push_str(&header);
    out.push('\n');
    out.push_str(&"-".repeat(header.chars().count()));
    out.push('\n');
    for l in lines {
        let indent = "  ".repeat(l.depth);
        let padded = format!(
            "{:<width$}",
            format!("{indent}{}", l.detail),
            width = width_node
        );
        let mut row = format!(
            "{:>3} | {padded} | {:>9.0} | {:>9.2} | {:>5.0}",
            l.id, l.est.rows, l.est.cost, l.est.width
        );
        if let Some(s) = stats {
            let (rows, ms) = s.get(l.id);
            row.push_str(&format!(" | {:>11} | {:>7.3}", rows, ms));
        }
        out.push_str(&row);
        out.push('\n');
    }
    out
}

fn walk_physical(p: &PhysPlan, depth: usize, catalog: &Catalog, out: &mut Vec<Line>) {
    let est = p.est();
    let detail = match p {
        PhysPlan::Single { .. } => "Single".to_string(),
        PhysPlan::SeqScan { alias, filter, .. } => {
            let mut s = format!("Seq Scan on {alias}");
            if let Some(f) = filter {
                s.push_str(&format!(" [{f}]"));
            }
            s
        }
        PhysPlan::IndexScan {
            alias,
            index_id,
            bounds,
            filter,
            ..
        } => {
            let name = catalog
                .indexes
                .iter()
                .find(|i| i.id == *index_id)
                .map(|i| i.name.as_str())
                .unwrap_or("?");
            let mut s = format!("Index Scan on {alias} using {name}");
            if let Some(b) = describe_bounds(bounds) {
                s.push_str(&format!(" {b}"));
            }
            if let Some(f) = filter {
                s.push_str(&format!(" [{f}]"));
            }
            s
        }
        PhysPlan::Filter { predicate, .. } => format!("Filter [{predicate}]"),
        PhysPlan::Project { exprs, .. } => format!("Project [{}]", join_exprs(exprs)),
        PhysPlan::NestedLoopJoin {
            kind, condition, ..
        } => match condition {
            Some(c) => format!("Nested Loop Join ({kind:?}) [{c}]"),
            None => format!("Nested Loop Join ({kind:?}) [cross product]"),
        },
        PhysPlan::HashJoin {
            kind,
            left_keys,
            build_left,
            ..
        } => {
            let side = if *build_left { "left" } else { "right" };
            format!(
                "Hash Join ({kind:?}) [build {side}; keys {}]",
                join_exprs(left_keys)
            )
        }
        PhysPlan::Sort { keys, limit, .. } => match limit {
            Some(n) => format!("Sort top {} [{}]", n, join_keys(keys)),
            None => format!("Sort [{}]", join_keys(keys)),
        },
        PhysPlan::Limit { limit, offset, .. } => {
            format!(
                "Limit [limit={}, offset={}]",
                limit.unwrap_or(u64::MAX),
                offset
            )
        }
        PhysPlan::HashAggregate {
            group_by,
            aggregates,
            ..
        } => format!(
            "Hash Aggregate [groups: {}; aggs: {}]",
            join_exprs(group_by),
            join_exprs(aggregates)
        ),
        PhysPlan::Distinct { .. } => "Distinct".to_string(),
    };
    out.push(Line {
        depth,
        id: p.id(),
        detail,
        est,
    });
    for c in p.children() {
        walk_physical(c, depth + 1, catalog, out);
    }
}

fn describe_bounds(b: &KeyBounds) -> Option<String> {
    if b.low.is_none() && b.high.is_none() {
        return None;
    }
    let show = |bytes: &Option<Vec<u8>>| -> String {
        match bytes {
            None => "..".to_string(),
            Some(k) => {
                let mut cur = 0usize;
                let mut vals = Vec::new();
                while cur < k.len() {
                    match crate::encoding::decode_key_at(k, &mut cur) {
                        Ok(v) => vals.push(v.to_string()),
                        Err(_) => break,
                    }
                }
                vals.join(", ")
            }
        }
    };
    Some(format!("keys {} to {}", show(&b.low), show(&b.high)))
}
