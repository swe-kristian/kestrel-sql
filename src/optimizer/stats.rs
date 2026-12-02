// Copyright (c) 2026 Kristian Raymund A. Espedido
// SPDX-License-Identifier: Apache-2.0

//! Statistics-based selectivity and the cost constants shared by every
//! physical operator.

use crate::binder::BoundExpr;
use crate::catalog::{Catalog, ColumnStats, TableMeta};
use crate::logical::{ColumnSource, Schema};
use crate::sql::ast::{BinOp, UnOp};
use crate::types::Value;

pub const SEQ_PAGE_COST: f64 = 1.0;
pub const RANDOM_PAGE_COST: f64 = 4.0;
pub const CPU_TUPLE_COST: f64 = 0.01;
pub const CPU_INDEX_TUPLE_COST: f64 = 0.005;
pub const CPU_OPERATOR_COST: f64 = 0.0025;
pub const DEFAULT_EQ_SEL: f64 = 0.1;
pub const DEFAULT_RANGE_SEL: f64 = 0.3;
pub const DEFAULT_LIKE_SEL: f64 = 0.1;
pub const DEFAULT_NULL_SEL: f64 = 0.05;
pub const DEFAULT_INNER_SEL: f64 = 0.33;
pub const PAGE_BODY: f64 = 4080.0;

/// Resolves schema fields to table statistics. `tables[from_ordinal]` is
/// the catalog id of each table reference in the block being planned.
pub struct StatsCtx<'a> {
    pub catalog: &'a Catalog,
    pub tables: &'a [u32],
}

impl<'a> StatsCtx<'a> {
    pub fn new(catalog: &'a Catalog, tables: &'a [u32]) -> Self {
        Self { catalog, tables }
    }

    pub fn table_of(&self, src: ColumnSource) -> Option<u32> {
        self.tables.get(src.table as usize).copied()
    }

    pub fn table(&self, src: ColumnSource) -> Option<&'a TableMeta> {
        let id = self.table_of(src)?;
        self.catalog.table_by_id(id)
    }

    pub fn rows_of(&self, table_id: u32) -> f64 {
        self.catalog
            .table_by_id(table_id)
            .map(|t| t.row_count.max(1) as f64)
            .unwrap_or(1.0)
    }

    fn stats_for(&self, schema: &Schema, idx: usize) -> Option<&'a ColumnStats> {
        let f = schema.get(idx)?;
        let src = f.source?;
        let meta = self.table(src)?;
        if meta.stats_dirty || meta.stats.columns.len() != meta.columns.len() {
            return None;
        }
        let s = meta.stats.columns.get(src.column)?;
        // An all-zero entry carries no information (never analyzed).
        (s.distinct_count > 0 || s.null_count > 0).then_some(s)
    }

    fn total(&self, schema: &Schema) -> f64 {
        schema
            .iter()
            .find_map(|f| f.source.map(|s| self.table(s).map(|t| self.rows_of(t.id))))
            .flatten()
            .unwrap_or(1000.0)
    }

    fn eq_sel(&self, schema: &Schema, idx: usize, total: f64) -> f64 {
        match self.stats_for(schema, idx) {
            Some(s) => s.selectivity_eq(total as u64),
            None => DEFAULT_EQ_SEL,
        }
    }

    pub fn selectivity(&self, expr: &BoundExpr, schema: &Schema) -> f64 {
        let total = self.total(schema);
        self.sel(expr, schema, total)
    }

    fn sel(&self, expr: &BoundExpr, schema: &Schema, total: f64) -> f64 {
        match expr {
            BoundExpr::Literal {
                value: Value::Bool(b),
            } => f64::from(*b),
            BoundExpr::Literal { value: Value::Null } => 0.0,
            BoundExpr::Binary { op, left, right } => match op {
                BinOp::And => self.sel(left, schema, total) * self.sel(right, schema, total),
                BinOp::Or => {
                    let a = self.sel(left, schema, total);
                    let b = self.sel(right, schema, total);
                    (a + b - a * b).clamp(0.0, 1.0)
                }
                BinOp::Eq | BinOp::Ne | BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge => {
                    self.comparison(*op, left, right, schema, total)
                }
                _ => DEFAULT_INNER_SEL,
            },
            BoundExpr::Unary {
                op: UnOp::Not,
                expr,
            } => (1.0 - self.sel(expr, schema, total)).clamp(0.0, 1.0),
            BoundExpr::Between {
                expr,
                low,
                high,
                negated,
            } => {
                let s = match (expr.as_ref(), literal(low), literal(high)) {
                    (BoundExpr::Column { idx, .. }, Some(l), Some(h)) => {
                        match self.stats_for(schema, *idx) {
                            Some(s) => s.selectivity_range(total as u64, &l, &h),
                            None => DEFAULT_RANGE_SEL,
                        }
                    }
                    _ => DEFAULT_RANGE_SEL,
                };
                negate(s, *negated)
            }
            BoundExpr::Like {
                expr,
                pattern,
                negated,
            } => {
                let s = match (expr.as_ref(), pattern.as_ref()) {
                    (
                        BoundExpr::Column { idx, .. },
                        BoundExpr::Literal {
                            value: Value::Text(p),
                        },
                    ) => match self.stats_for(schema, *idx) {
                        Some(s) if p.ends_with('%') && !p[..p.len() - 1].contains(['%', '_']) => {
                            (10.0 / s.distinct_count.max(1) as f64).clamp(0.01, DEFAULT_LIKE_SEL)
                        }
                        _ => DEFAULT_LIKE_SEL,
                    },
                    _ => DEFAULT_LIKE_SEL,
                };
                negate(s, *negated)
            }
            BoundExpr::IsNull { expr, negated } => {
                let s = match expr.as_ref() {
                    BoundExpr::Column { idx, .. } => match self.stats_for(schema, *idx) {
                        Some(s) => (s.null_count as f64 / total.max(1.0)).clamp(0.001, 0.9),
                        None => DEFAULT_NULL_SEL,
                    },
                    _ => DEFAULT_NULL_SEL,
                };
                negate(s, *negated)
            }
            BoundExpr::In {
                expr,
                list,
                negated,
            } => {
                let per = match expr.as_ref() {
                    BoundExpr::Column { idx, .. } => self.eq_sel(schema, *idx, total),
                    _ => DEFAULT_EQ_SEL,
                };
                negate((per * list.len() as f64).min(1.0), *negated)
            }
            _ => DEFAULT_INNER_SEL,
        }
    }

    fn comparison(
        &self,
        op: BinOp,
        left: &BoundExpr,
        right: &BoundExpr,
        schema: &Schema,
        total: f64,
    ) -> f64 {
        let (col, lit, flipped) = match (left, right) {
            (BoundExpr::Column { idx, .. }, r) => (*idx, literal(r), false),
            (l, BoundExpr::Column { idx, .. }) => (*idx, literal(l), true),
            _ => return DEFAULT_INNER_SEL,
        };
        let Some(v) = lit else {
            return DEFAULT_INNER_SEL;
        };
        if v.is_null() {
            return 0.0;
        }
        let op = if flipped {
            match op {
                BinOp::Lt => BinOp::Gt,
                BinOp::Le => BinOp::Ge,
                BinOp::Gt => BinOp::Lt,
                BinOp::Ge => BinOp::Le,
                other => other,
            }
        } else {
            op
        };
        let stats = self.stats_for(schema, col);
        match op {
            BinOp::Eq => self.eq_sel(schema, col, total),
            BinOp::Ne => 1.0 - self.eq_sel(schema, col, total),
            BinOp::Lt | BinOp::Le => match stats {
                Some(s) if s.min.is_some() => {
                    let min = s.min.clone().unwrap_or(Value::Null);
                    s.selectivity_range(total as u64, &min, &v)
                }
                _ => DEFAULT_RANGE_SEL / 2.0,
            },
            BinOp::Gt | BinOp::Ge => match stats {
                Some(s) if s.max.is_some() => {
                    let max = s.max.clone().unwrap_or(Value::Null);
                    s.selectivity_range(total as u64, &v, &max)
                }
                _ => DEFAULT_RANGE_SEL / 2.0,
            },
            _ => DEFAULT_INNER_SEL,
        }
    }

    /// Distinct count of a column; without statistics a default of 200 is
    /// used, capped at the input row count.
    pub fn distinct_estimate(&self, schema: &Schema, idx: usize, rows: f64) -> f64 {
        let d = match self.stats_for(schema, idx) {
            Some(s) if s.distinct_count > 0 => s.distinct_count as f64,
            _ => 200.0,
        };
        d.min(rows.max(1.0))
    }

    /// Equi-join selectivity from the denser side's distinct count.
    pub fn equi_join_sel(&self, schema: &Schema, l: usize, r: usize) -> f64 {
        let rows = self.total(schema);
        (1.0 / self
            .distinct_estimate(schema, l, rows)
            .max(self.distinct_estimate(schema, r, rows)))
        .clamp(1.0e-9, 1.0)
    }

    pub fn seq_scan_cost(&self, table_id: u32, rows: f64) -> f64 {
        let pages = self
            .catalog
            .table_by_id(table_id)
            .map(table_pages)
            .unwrap_or(1.0);
        pages * SEQ_PAGE_COST + rows * CPU_TUPLE_COST
    }
}

fn negate(s: f64, negated: bool) -> f64 {
    if negated {
        (1.0 - s).clamp(0.0, 1.0)
    } else {
        s
    }
}

fn literal(e: &BoundExpr) -> Option<Value> {
    match e {
        BoundExpr::Literal { value } => Some(value.clone()),
        _ => None,
    }
}

/// Estimated heap pages for a table from its row count and column widths.
pub fn table_pages(meta: &TableMeta) -> f64 {
    let width: f64 = meta
        .columns
        .iter()
        .map(|c| c.data_type.avg_width())
        .sum::<f64>()
        + 24.0;
    ((meta.row_count.max(1) as f64 * width) / PAGE_BODY).max(1.0)
}

/// Estimated B+tree height for `rows` entries at roughly 150 per leaf.
pub fn index_height(rows: f64) -> f64 {
    if rows <= 150.0 {
        1.0
    } else {
        (rows / 150.0).log2().ceil().clamp(2.0, 5.0)
    }
}

/// Average row width in bytes over a schema.
pub fn schema_width(schema: &Schema) -> f64 {
    schema
        .iter()
        .map(|f| f.data_type.avg_width())
        .sum::<f64>()
        .max(4.0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::binder::AggFunc;
    use crate::catalog::{Catalog, ColumnMeta};
    use crate::error::Span;
    use crate::logical::{ColumnSource, Field};
    use crate::sql::ast::BinOp;

    fn schema_with_stats(distinct: u64) -> (Catalog, Schema, Vec<u32>) {
        let mut c = Catalog::new();
        c.create_table(
            "t",
            vec![
                ColumnMeta {
                    name: "a".into(),
                    data_type: crate::types::DataType::Int,
                    nullable: false,
                },
                ColumnMeta {
                    name: "b".into(),
                    data_type: crate::types::DataType::Int,
                    nullable: false,
                },
            ],
            vec![0],
        )
        .unwrap();
        {
            let t = c.table_mut("t").unwrap();
            t.row_count = 10_000;
            t.stats_dirty = false;
            t.stats.columns = vec![
                ColumnStats {
                    null_count: 0,
                    distinct_count: distinct,
                    min: Some(Value::Int(0)),
                    max: Some(Value::Int(9999)),
                    histogram: Vec::new(),
                },
                ColumnStats::default(),
            ];
        }
        let schema: Schema = (0..2)
            .map(|i| Field {
                name: format!("c{i}"),
                data_type: crate::types::DataType::Int,
                nullable: false,
                source: Some(ColumnSource {
                    table: 0,
                    column: i,
                }),
            })
            .collect();
        let tables = vec![1u32];
        (c, schema, tables)
    }

    fn col(idx: usize) -> BoundExpr {
        BoundExpr::Column {
            idx,
            name: format!("c{idx}"),
            data_type: crate::types::DataType::Int,
            nullable: false,
            span: Span::start(),
        }
    }

    #[test]
    fn equality_uses_distinct_count() {
        let (c, schema, tables) = schema_with_stats(100);
        let ctx = StatsCtx::new(&c, &tables);
        let eq = BoundExpr::Binary {
            op: BinOp::Eq,
            left: Box::new(col(0)),
            right: Box::new(BoundExpr::Literal {
                value: Value::Int(5),
            }),
        };
        let s = ctx.selectivity(&eq, &schema);
        assert!((s - 0.01).abs() < 1e-9, "sel={s}");
        let unknown = BoundExpr::Binary {
            op: BinOp::Eq,
            left: Box::new(col(1)),
            right: Box::new(BoundExpr::Literal {
                value: Value::Int(5),
            }),
        };
        assert_eq!(ctx.selectivity(&unknown, &schema), DEFAULT_EQ_SEL);
    }

    #[test]
    fn and_or_not_compose() {
        let (c, schema, tables) = schema_with_stats(100);
        let ctx = StatsCtx::new(&c, &tables);
        let t = BoundExpr::Literal {
            value: Value::Bool(true),
        };
        let f = BoundExpr::Literal {
            value: Value::Bool(false),
        };
        let and = BoundExpr::Binary {
            op: BinOp::And,
            left: Box::new(t.clone()),
            right: Box::new(f.clone()),
        };
        assert_eq!(ctx.selectivity(&and, &schema), 0.0);
        let not = BoundExpr::Unary {
            op: UnOp::Not,
            expr: Box::new(f),
        };
        assert_eq!(ctx.selectivity(&not, &schema), 1.0);
        let agg = BoundExpr::Agg {
            func: AggFunc::Count,
            arg: None,
        };
        assert_eq!(ctx.selectivity(&agg, &schema), DEFAULT_INNER_SEL);
    }
}
