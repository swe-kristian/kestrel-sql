// Copyright (c) 2026 Kristian Raymund A. Espedido
// SPDX-License-Identifier: Apache-2.0

//! Logical plan and schema types produced by the binder.
//!
//! Expressions in the plan address columns by position in their input
//! schema, so a node never needs to know table names once it is bound.
//! Every node that changes the shape of its output carries the resulting
//! schema, which lets the optimizer reason about widths without a catalog.

use crate::binder::BoundExpr;
use crate::sql::ast::JoinKind;
use crate::types::DataType;

/// Identifies a base-table column: `table` is the ordinal of the table
/// reference in the FROM clause, `column` the ordinal in the table.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ColumnSource {
    pub table: u32,
    pub column: usize,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Field {
    pub name: String,
    pub data_type: DataType,
    pub nullable: bool,
    pub source: Option<ColumnSource>,
}

impl Field {
    pub fn computed(name: impl Into<String>, data_type: DataType, nullable: bool) -> Self {
        Self {
            name: name.into(),
            data_type,
            nullable,
            source: None,
        }
    }
}

pub type Schema = Vec<Field>;

/// Concatenate two schemas; the right-hand fields keep their order after
/// the left-hand ones, which is how join rows are laid out.
pub fn concat_schemas(left: &[Field], right: &[Field]) -> Schema {
    let mut out = Vec::with_capacity(left.len() + right.len());
    out.extend_from_slice(left);
    out.extend_from_slice(right);
    out
}

#[derive(Debug, Clone, PartialEq)]
pub struct SortKey {
    pub expr: BoundExpr,
    pub asc: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub enum LogicalPlan {
    /// One empty row, for SELECT without FROM.
    Single,
    Scan {
        table_id: u32,
        alias: String,
        /// Table column ordinals the scan must emit, in output order.
        columns: Vec<usize>,
        schema: Schema,
    },
    Filter {
        input: Box<LogicalPlan>,
        predicate: BoundExpr,
    },
    Project {
        input: Box<LogicalPlan>,
        exprs: Vec<BoundExpr>,
        schema: Schema,
    },
    Join {
        left: Box<LogicalPlan>,
        right: Box<LogicalPlan>,
        kind: JoinKind,
        /// Evaluated over the concatenated left and right row.
        condition: Option<BoundExpr>,
        schema: Schema,
    },
    Aggregate {
        input: Box<LogicalPlan>,
        group_by: Vec<BoundExpr>,
        aggregates: Vec<BoundExpr>,
        /// Group keys first, then one field per aggregate.
        schema: Schema,
    },
    Sort {
        input: Box<LogicalPlan>,
        keys: Vec<SortKey>,
        /// Top-N bound pushed down from a LIMIT, excluding OFFSET.
        limit: Option<u64>,
    },
    Limit {
        input: Box<LogicalPlan>,
        limit: Option<u64>,
        offset: u64,
    },
    Distinct {
        input: Box<LogicalPlan>,
    },
}

impl LogicalPlan {
    pub fn children(&self) -> Vec<&LogicalPlan> {
        match self {
            Self::Single | Self::Scan { .. } => Vec::new(),
            Self::Filter { input, .. }
            | Self::Project { input, .. }
            | Self::Sort { input, .. }
            | Self::Limit { input, .. }
            | Self::Distinct { input, .. }
            | Self::Aggregate { input, .. } => vec![input.as_ref()],
            Self::Join { left, right, .. } => vec![left.as_ref(), right.as_ref()],
        }
    }

    pub fn schema(&self) -> &Schema {
        match self {
            Self::Scan { schema, .. }
            | Self::Project { schema, .. }
            | Self::Join { schema, .. }
            | Self::Aggregate { schema, .. } => schema,
            Self::Single => &EMPTY_SCHEMA,
            Self::Filter { input, .. }
            | Self::Sort { input, .. }
            | Self::Limit { input, .. }
            | Self::Distinct { input, .. } => input.schema(),
        }
    }

    /// Short label for EXPLAIN output, without estimates.
    pub fn label(&self) -> String {
        match self {
            Self::Single => "Single".to_string(),
            Self::Scan { alias, columns, .. } => format!("Scan {alias} [{} cols]", columns.len()),
            Self::Filter { .. } => "Filter".to_string(),
            Self::Project { exprs, .. } => format!("Project [{}]", exprs.len()),
            Self::Join { kind, .. } => format!("Join ({kind:?})"),
            Self::Aggregate {
                group_by,
                aggregates,
                ..
            } => format!(
                "Aggregate [groups={}, aggs={}]",
                group_by.len(),
                aggregates.len()
            ),
            Self::Sort { keys, limit, .. } => match limit {
                Some(n) => format!("Sort [{} keys, top {}]", keys.len(), n),
                None => format!("Sort [{} keys]", keys.len()),
            },
            Self::Limit { limit, offset, .. } => format!(
                "Limit [limit={}, offset={}]",
                limit
                    .map(|n| n.to_string())
                    .unwrap_or_else(|| "none".into()),
                offset
            ),
            Self::Distinct { .. } => "Distinct".to_string(),
        }
    }
}

static EMPTY_SCHEMA: Schema = Vec::new();

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn schema_passthrough_and_concat() {
        let single = LogicalPlan::Single;
        assert!(single.schema().is_empty());
        let fields: Schema = (0..3)
            .map(|i| Field::computed(format!("c{i}"), DataType::Int, false))
            .collect();
        let both = concat_schemas(&fields, &fields);
        assert_eq!(both.len(), 6);
        assert_eq!(both[4].name, "c1");
    }
}
