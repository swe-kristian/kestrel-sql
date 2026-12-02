// Copyright (c) 2026 Kristian Raymund A. Espedido
// SPDX-License-Identifier: Apache-2.0

//! Binder: resolves names against the catalog, type-checks every expression,
//! and turns the AST into a logical plan whose expressions reference columns
//! by position in their input schema.
//!
//! Aggregation is bound in two passes. Select-list, HAVING, and ORDER BY
//! expressions are first bound against the pre-aggregation schema while
//! aggregate calls are collected; they are then lifted so that group keys
//! and aggregates become plain column references into the aggregate output.

use std::fmt;

use crate::catalog::{Catalog, TableMeta};
use crate::error::{KestrelError, Result, Span};
use crate::logical::{concat_schemas, ColumnSource, Field, LogicalPlan, Schema, SortKey};
use crate::sql::ast::{BinOp, Expr, SelectItem, SelectStmt, Stmt, TableRef, UnOp};
use crate::types::{DataType, Value};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScalarFunc {
    Abs,
    Length,
    Upper,
    Lower,
    Coalesce,
}

impl ScalarFunc {
    fn from_name(name: &str) -> Option<Self> {
        Some(match name {
            "ABS" => Self::Abs,
            "LENGTH" => Self::Length,
            "UPPER" => Self::Upper,
            "LOWER" => Self::Lower,
            "COALESCE" => Self::Coalesce,
            _ => return None,
        })
    }

    pub fn name(&self) -> &'static str {
        match self {
            Self::Abs => "ABS",
            Self::Length => "LENGTH",
            Self::Upper => "UPPER",
            Self::Lower => "LOWER",
            Self::Coalesce => "COALESCE",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AggFunc {
    Count,
    Sum,
    Avg,
    Min,
    Max,
}

impl AggFunc {
    fn from_name(name: &str) -> Option<Self> {
        Some(match name {
            "COUNT" => Self::Count,
            "SUM" => Self::Sum,
            "AVG" => Self::Avg,
            "MIN" => Self::Min,
            "MAX" => Self::Max,
            _ => return None,
        })
    }

    pub fn name(&self) -> &'static str {
        match self {
            Self::Count => "COUNT",
            Self::Sum => "SUM",
            Self::Avg => "AVG",
            Self::Min => "MIN",
            Self::Max => "MAX",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum BoundExpr {
    Column {
        idx: usize,
        name: String,
        data_type: DataType,
        nullable: bool,
        span: Span,
    },
    Literal {
        value: Value,
    },
    Binary {
        op: BinOp,
        left: Box<BoundExpr>,
        right: Box<BoundExpr>,
    },
    Unary {
        op: UnOp,
        expr: Box<BoundExpr>,
    },
    Func {
        func: ScalarFunc,
        args: Vec<BoundExpr>,
    },
    Case {
        operand: Option<Box<BoundExpr>>,
        branches: Vec<(BoundExpr, BoundExpr)>,
        else_expr: Option<Box<BoundExpr>>,
        data_type: DataType,
    },
    In {
        expr: Box<BoundExpr>,
        list: Vec<BoundExpr>,
        negated: bool,
    },
    Between {
        expr: Box<BoundExpr>,
        low: Box<BoundExpr>,
        high: Box<BoundExpr>,
        negated: bool,
    },
    Like {
        expr: Box<BoundExpr>,
        pattern: Box<BoundExpr>,
        negated: bool,
    },
    IsNull {
        expr: Box<BoundExpr>,
        negated: bool,
    },
    Agg {
        func: AggFunc,
        arg: Option<Box<BoundExpr>>,
    },
    Subquery {
        idx: usize,
        data_type: DataType,
    },
}

impl BoundExpr {
    pub fn data_type(&self) -> DataType {
        match self {
            Self::Column { data_type, .. } => *data_type,
            Self::Literal { value } => value.data_type(),
            Self::Binary { op, left, right } => match op {
                BinOp::And | BinOp::Or => DataType::Bool,
                op if op.is_comparison() => DataType::Bool,
                _ => left
                    .data_type()
                    .arithmetic_result(&right.data_type())
                    .unwrap_or(DataType::Double),
            },
            Self::Unary { op, expr } => match op {
                UnOp::Neg => expr.data_type(),
                UnOp::Not => DataType::Bool,
            },
            Self::Func { func, args } => match func {
                ScalarFunc::Abs => args[0].data_type(),
                ScalarFunc::Length => DataType::Int,
                ScalarFunc::Upper | ScalarFunc::Lower => DataType::Text,
                ScalarFunc::Coalesce => args[0].data_type(),
            },
            Self::Case { data_type, .. } => *data_type,
            Self::In { .. } | Self::Between { .. } | Self::Like { .. } | Self::IsNull { .. } => {
                DataType::Bool
            }
            Self::Agg { func, arg } => match func {
                AggFunc::Count => DataType::BigInt,
                AggFunc::Sum => match arg.as_ref().map(|a| a.data_type()) {
                    Some(DataType::Double) => DataType::Double,
                    Some(DataType::Int) => DataType::Int,
                    _ => DataType::BigInt,
                },
                AggFunc::Avg => DataType::Double,
                AggFunc::Min | AggFunc::Max => arg
                    .as_ref()
                    .map(|a| a.data_type())
                    .unwrap_or(DataType::Text),
            },
            Self::Subquery { data_type, .. } => *data_type,
        }
    }

    pub fn nullable(&self) -> bool {
        match self {
            Self::Column { nullable, .. } => *nullable,
            Self::Literal { value } => value.is_null(),
            Self::Binary { op, left, right } => match op {
                BinOp::And | BinOp::Or => left.nullable() || right.nullable(),
                _ => left.nullable() || right.nullable(),
            },
            Self::Unary { op, expr } => match op {
                UnOp::Neg => expr.nullable(),
                UnOp::Not => expr.nullable(),
            },
            Self::Func { func, args } => match func {
                ScalarFunc::Coalesce => args.iter().all(|a| a.nullable()),
                _ => args.iter().any(|a| a.nullable()),
            },
            Self::Case {
                branches,
                else_expr,
                ..
            } => branches.iter().any(|(_, r)| r.nullable()) || else_expr.is_none(),
            Self::In { expr, list, .. } => expr.nullable() || list.iter().any(|e| e.nullable()),
            Self::Between {
                expr, low, high, ..
            } => expr.nullable() || low.nullable() || high.nullable(),
            Self::Like { expr, pattern, .. } => expr.nullable() || pattern.nullable(),
            Self::IsNull { .. } => false,
            Self::Agg { func, .. } => !matches!(func, AggFunc::Count),
            Self::Subquery { .. } => true,
        }
    }

    pub fn is_null_literal(&self) -> bool {
        matches!(self, Self::Literal { value: Value::Null })
    }

    /// Input column positions this expression reads.
    pub fn columns(&self) -> Vec<usize> {
        fn go(e: &BoundExpr, out: &mut Vec<usize>) {
            match e {
                BoundExpr::Column { idx, .. } => {
                    if !out.contains(idx) {
                        out.push(*idx);
                    }
                }
                BoundExpr::Literal { .. } | BoundExpr::Subquery { .. } => {}
                BoundExpr::Binary { left, right, .. } => {
                    go(left, out);
                    go(right, out);
                }
                BoundExpr::Unary { expr, .. } => go(expr, out),
                BoundExpr::Func { args, .. } => args.iter().for_each(|a| go(a, out)),
                BoundExpr::Case {
                    operand,
                    branches,
                    else_expr,
                    ..
                } => {
                    operand.iter().for_each(|o| go(o, out));
                    for (w, t) in branches {
                        go(w, out);
                        go(t, out);
                    }
                    else_expr.iter().for_each(|e| go(e, out));
                }
                BoundExpr::In { expr, list, .. } => {
                    go(expr, out);
                    list.iter().for_each(|e| go(e, out));
                }
                BoundExpr::Between {
                    expr, low, high, ..
                } => {
                    go(expr, out);
                    go(low, out);
                    go(high, out);
                }
                BoundExpr::Like { expr, pattern, .. } => {
                    go(expr, out);
                    go(pattern, out);
                }
                BoundExpr::IsNull { expr, .. } => go(expr, out),
                BoundExpr::Agg { arg, .. } => arg.iter().for_each(|a| go(a, out)),
            }
        }
        let mut out = Vec::new();
        go(self, &mut out);
        out
    }

    /// True when the expression can be evaluated without a row: no column
    /// references and no subquery lookups.
    pub fn is_constant(&self) -> bool {
        match self {
            Self::Column { .. } | Self::Subquery { .. } => false,
            Self::Literal { .. } => true,
            Self::Binary { left, right, .. } => left.is_constant() && right.is_constant(),
            Self::Unary { expr, .. } => expr.is_constant(),
            Self::Func { args, .. } => args.iter().all(|a| a.is_constant()),
            Self::Case {
                operand,
                branches,
                else_expr,
                ..
            } => {
                operand.iter().all(|o| o.is_constant())
                    && branches
                        .iter()
                        .all(|(w, t)| w.is_constant() && t.is_constant())
                    && else_expr.iter().all(|e| e.is_constant())
            }
            Self::In { expr, list, .. } => {
                expr.is_constant() && list.iter().all(|e| e.is_constant())
            }
            Self::Between {
                expr, low, high, ..
            } => expr.is_constant() && low.is_constant() && high.is_constant(),
            Self::Like { expr, pattern, .. } => expr.is_constant() && pattern.is_constant(),
            Self::IsNull { expr, .. } => expr.is_constant(),
            Self::Agg { .. } => false,
        }
    }

    pub fn contains_agg(&self) -> bool {
        match self {
            Self::Agg { .. } => true,
            Self::Column { .. } | Self::Literal { .. } | Self::Subquery { .. } => false,
            Self::Binary { left, right, .. } => left.contains_agg() || right.contains_agg(),
            Self::Unary { expr, .. } => expr.contains_agg(),
            Self::Func { args, .. } => args.iter().any(|a| a.contains_agg()),
            Self::Case {
                operand,
                branches,
                else_expr,
                ..
            } => {
                operand.iter().any(|o| o.contains_agg())
                    || branches
                        .iter()
                        .any(|(w, t)| w.contains_agg() || t.contains_agg())
                    || else_expr.iter().any(|e| e.contains_agg())
            }
            Self::In { expr, list, .. } => {
                expr.contains_agg() || list.iter().any(|e| e.contains_agg())
            }
            Self::Between {
                expr, low, high, ..
            } => expr.contains_agg() || low.contains_agg() || high.contains_agg(),
            Self::Like { expr, pattern, .. } => expr.contains_agg() || pattern.contains_agg(),
            Self::IsNull { expr, .. } => expr.contains_agg(),
        }
    }

    /// Rewrite every column reference through `map`.
    pub fn remap(&self, map: &dyn Fn(usize) -> usize) -> BoundExpr {
        match self {
            Self::Column { idx, .. } => {
                let mut c = self.clone();
                if let Self::Column { idx: i, .. } = &mut c {
                    *i = map(*idx);
                }
                c
            }
            Self::Literal { .. } | Self::Subquery { .. } => self.clone(),
            Self::Agg { func, arg } => Self::Agg {
                func: *func,
                arg: arg.as_ref().map(|a| Box::new(a.remap(map))),
            },
            Self::Binary { op, left, right } => Self::Binary {
                op: *op,
                left: Box::new(left.remap(map)),
                right: Box::new(right.remap(map)),
            },
            Self::Unary { op, expr } => Self::Unary {
                op: *op,
                expr: Box::new(expr.remap(map)),
            },
            Self::Func { func, args } => Self::Func {
                func: *func,
                args: args.iter().map(|a| a.remap(map)).collect(),
            },
            Self::Case {
                operand,
                branches,
                else_expr,
                data_type,
            } => Self::Case {
                operand: operand.as_ref().map(|o| Box::new(o.remap(map))),
                branches: branches
                    .iter()
                    .map(|(w, t)| (w.remap(map), t.remap(map)))
                    .collect(),
                else_expr: else_expr.as_ref().map(|e| Box::new(e.remap(map))),
                data_type: *data_type,
            },
            Self::In {
                expr,
                list,
                negated,
            } => Self::In {
                expr: Box::new(expr.remap(map)),
                list: list.iter().map(|e| e.remap(map)).collect(),
                negated: *negated,
            },
            Self::Between {
                expr,
                low,
                high,
                negated,
            } => Self::Between {
                expr: Box::new(expr.remap(map)),
                low: Box::new(low.remap(map)),
                high: Box::new(high.remap(map)),
                negated: *negated,
            },
            Self::Like {
                expr,
                pattern,
                negated,
            } => Self::Like {
                expr: Box::new(expr.remap(map)),
                pattern: Box::new(pattern.remap(map)),
                negated: *negated,
            },
            Self::IsNull { expr, negated } => Self::IsNull {
                expr: Box::new(expr.remap(map)),
                negated: *negated,
            },
        }
    }
}

impl fmt::Display for BoundExpr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Column { name, .. } => write!(f, "{name}"),
            Self::Literal {
                value: Value::Text(s),
            } => write!(f, "'{s}'"),
            Self::Literal { value } => write!(f, "{value}"),
            Self::Binary { op, left, right } => write!(f, "({left} {} {right})", op.symbol()),
            Self::Unary { op, expr } => match op {
                UnOp::Neg => write!(f, "-{expr}"),
                UnOp::Not => write!(f, "NOT {expr}"),
            },
            Self::Func { func, args } => {
                write!(f, "{}(", func.name())?;
                for (i, a) in args.iter().enumerate() {
                    if i > 0 {
                        write!(f, ", ")?;
                    }
                    write!(f, "{a}")?;
                }
                write!(f, ")")
            }
            Self::Case { .. } => write!(f, "CASE"),
            Self::In {
                expr,
                negated,
                list,
                ..
            } => {
                write!(f, "{expr}")?;
                if *negated {
                    write!(f, " NOT")?;
                }
                write!(f, " IN (")?;
                for (i, e) in list.iter().enumerate() {
                    if i > 0 {
                        write!(f, ", ")?;
                    }
                    write!(f, "{e}")?;
                }
                write!(f, ")")
            }
            Self::Between {
                expr,
                low,
                high,
                negated,
            } => {
                if *negated {
                    write!(f, "{expr} NOT BETWEEN {low} AND {high}")
                } else {
                    write!(f, "{expr} BETWEEN {low} AND {high}")
                }
            }
            Self::Like {
                expr,
                pattern,
                negated,
            } => {
                if *negated {
                    write!(f, "{expr} NOT LIKE {pattern}")
                } else {
                    write!(f, "{expr} LIKE {pattern}")
                }
            }
            Self::IsNull { expr, negated } => {
                if *negated {
                    write!(f, "{expr} IS NOT NULL")
                } else {
                    write!(f, "{expr} IS NULL")
                }
            }
            Self::Agg { func, arg } => match (func, arg) {
                (AggFunc::Count, Some(a))
                    if matches!(
                        **a,
                        Self::Literal {
                            value: Value::Int(1)
                        }
                    ) =>
                {
                    write!(f, "COUNT(*)")
                }
                (func, Some(a)) => write!(f, "{}({a})", func.name()),
                (func, None) => write!(f, "{}(*)", func.name()),
            },
            Self::Subquery { .. } => write!(f, "<subquery>"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AggMode {
    Forbidden(&'static str),
    Collect,
}

#[derive(Debug, Clone, PartialEq)]
pub struct BoundQuery {
    pub plan: LogicalPlan,
    /// Plans of scalar subqueries, referenced by index from expressions.
    pub subqueries: Vec<LogicalPlan>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum BoundStmt {
    Select(BoundQuery),
    Insert {
        table_id: u32,
        targets: Vec<usize>,
        rows: Vec<Vec<BoundExpr>>,
        subqueries: Vec<LogicalPlan>,
    },
    Update {
        table_id: u32,
        assignments: Vec<(usize, BoundExpr)>,
        selection: Option<BoundExpr>,
        subqueries: Vec<LogicalPlan>,
    },
    Delete {
        table_id: u32,
        selection: Option<BoundExpr>,
        subqueries: Vec<LogicalPlan>,
    },
    /// DDL and transaction control, executed directly by the engine.
    Other,
}

pub struct Binder<'a> {
    catalog: &'a Catalog,
    /// Lowercased alias and FROM ordinal of every table reference in scope.
    aliases: Vec<(String, u32)>,
    subqueries: Vec<LogicalPlan>,
    aggregates: Vec<BoundExpr>,
}

impl<'a> Binder<'a> {
    pub fn new(catalog: &'a Catalog) -> Self {
        Self {
            catalog,
            aliases: Vec::new(),
            subqueries: Vec::new(),
            aggregates: Vec::new(),
        }
    }

    pub fn bind_statement(&mut self, stmt: &Stmt) -> Result<BoundStmt> {
        match stmt {
            Stmt::Select(sel) => Ok(BoundStmt::Select(self.bind_query(sel)?)),
            Stmt::Insert {
                table,
                columns,
                rows,
            } => self.bind_insert(table, columns.as_deref(), rows),
            Stmt::Update {
                table,
                assignments,
                selection,
            } => self.bind_update(table, assignments, selection.as_ref()),
            Stmt::Delete { table, selection } => self.bind_delete(table, selection.as_ref()),
            _ => Ok(BoundStmt::Other),
        }
    }

    pub fn bind_query(&mut self, sel: &SelectStmt) -> Result<BoundQuery> {
        self.aliases.clear();
        self.aggregates.clear();
        let mut plan = self.bind_from(&sel.from)?;
        if let Some(w) = &sel.selection {
            let p = self.bind_expr(w, plan.schema(), AggMode::Forbidden("WHERE"))?;
            self.require_bool(&p, w.span(), "WHERE clause")?;
            plan = LogicalPlan::Filter {
                input: Box::new(plan),
                predicate: p,
            };
        }
        let has_agg = !sel.group_by.is_empty()
            || sel.having.is_some()
            || sel.items.iter().any(|i| match i {
                SelectItem::Expr { expr, .. } => ast_contains_agg(expr),
                SelectItem::Star { .. } => false,
            })
            || sel.order_by.iter().any(|k| ast_contains_agg(&k.expr));
        let pre_schema = plan.schema().clone();

        let group_by = if has_agg {
            sel.group_by
                .iter()
                .map(|e| self.bind_expr(e, &pre_schema, AggMode::Forbidden("GROUP BY")))
                .collect::<Result<Vec<_>>>()?
        } else {
            Vec::new()
        };
        let (mut proj_exprs, out_schema) =
            self.bind_select_items(&sel.items, &pre_schema, has_agg)?;
        let mut having = match &sel.having {
            Some(h) => {
                let b = self.bind_expr(h, &pre_schema, AggMode::Collect)?;
                self.require_bool(&b, h.span(), "HAVING clause")?;
                Some(b)
            }
            None => None,
        };
        let mut order_keys = Vec::new();
        for key in &sel.order_by {
            let bound =
                self.bind_order_key(&key.expr, &pre_schema, &proj_exprs, &out_schema, has_agg)?;
            order_keys.push(SortKey {
                expr: bound,
                asc: key.asc,
            });
        }

        if has_agg {
            let aggregates = std::mem::take(&mut self.aggregates);
            let mut agg_schema: Schema = group_by
                .iter()
                .map(|g| match g {
                    BoundExpr::Column { idx, .. } => pre_schema[*idx].clone(),
                    other => {
                        Field::computed(other.to_string(), other.data_type(), other.nullable())
                    }
                })
                .collect();
            for a in &aggregates {
                agg_schema.push(Field::computed(a.to_string(), a.data_type(), a.nullable()));
            }
            plan = LogicalPlan::Aggregate {
                input: Box::new(plan),
                group_by: group_by.clone(),
                aggregates: aggregates.clone(),
                schema: agg_schema,
            };
            let lift = |e: &BoundExpr| lift_to_agg_output(e, &group_by, &aggregates);
            proj_exprs = proj_exprs.iter().map(lift).collect::<Result<Vec<_>>>()?;
            having = having.as_ref().map(lift).transpose()?;
            for key in &mut order_keys {
                key.expr = lift(&key.expr)?;
            }
        }

        if let Some(h) = having {
            plan = LogicalPlan::Filter {
                input: Box::new(plan),
                predicate: h,
            };
        }
        if !order_keys.is_empty() {
            plan = LogicalPlan::Sort {
                input: Box::new(plan),
                keys: order_keys,
                limit: None,
            };
        }
        plan = LogicalPlan::Project {
            input: Box::new(plan),
            exprs: proj_exprs,
            schema: out_schema,
        };
        if sel.distinct {
            plan = LogicalPlan::Distinct {
                input: Box::new(plan),
            };
        }
        let limit = match &sel.limit {
            Some(e) => Some(const_uint(e, "LIMIT")?),
            None => None,
        };
        let offset = match &sel.offset {
            Some(e) => const_uint(e, "OFFSET")?,
            None => 0,
        };
        if limit.is_some() || offset > 0 {
            plan = LogicalPlan::Limit {
                input: Box::new(plan),
                limit,
                offset,
            };
        }
        Ok(BoundQuery {
            plan,
            subqueries: std::mem::take(&mut self.subqueries),
        })
    }

    fn bind_select_items(
        &mut self,
        items: &[SelectItem],
        pre_schema: &Schema,
        has_agg: bool,
    ) -> Result<(Vec<BoundExpr>, Schema)> {
        let mode = if has_agg {
            AggMode::Collect
        } else {
            AggMode::Forbidden("the select list of a non-aggregated query")
        };
        let mut exprs = Vec::new();
        let mut schema = Schema::new();
        for item in items {
            match item {
                SelectItem::Star { table } => {
                    let table_lower = table.as_ref().map(|t| t.name.to_ascii_lowercase());
                    let mut matched = false;
                    for (i, f) in pre_schema.iter().enumerate() {
                        let belongs = match (&f.source, &table_lower) {
                            (Some(src), Some(t)) => {
                                self.aliases.get(src.table as usize).map(|a| &a.0) == Some(t)
                            }
                            (None, Some(_)) => false,
                            (_, None) => true,
                        };
                        if !belongs {
                            continue;
                        }
                        matched = true;
                        exprs.push(BoundExpr::Column {
                            idx: i,
                            name: f.name.clone(),
                            data_type: f.data_type,
                            nullable: f.nullable,
                            span: Span::start(),
                        });
                        schema.push(f.clone());
                    }
                    if !matched {
                        let t = table.as_ref().map(|t| t.name.clone()).unwrap_or_default();
                        let span = table.as_ref().map(|t| t.span).unwrap_or_else(Span::start);
                        return Err(KestrelError::resolve(
                            format!("no table named '{t}' in FROM clause"),
                            span,
                        ));
                    }
                }
                SelectItem::Expr { expr, alias } => {
                    let b = self.bind_expr(expr, pre_schema, mode)?;
                    let name = match alias {
                        Some(a) => a.name.clone(),
                        None => match expr {
                            Expr::Column { name, .. } => name.clone(),
                            _ => b.to_string(),
                        },
                    };
                    schema.push(Field::computed(name, b.data_type(), b.nullable()));
                    exprs.push(b);
                }
            }
        }
        Ok((exprs, schema))
    }

    /// ORDER BY keys resolve against the select list first (aliases and
    /// identical expressions), then against the pre-projection schema.
    fn bind_order_key(
        &mut self,
        expr: &Expr,
        pre_schema: &Schema,
        proj_exprs: &[BoundExpr],
        out_schema: &Schema,
        has_agg: bool,
    ) -> Result<BoundExpr> {
        if let Expr::Column {
            table: None,
            name,
            span,
        } = expr
        {
            let by_alias = out_schema
                .iter()
                .position(|f| f.name.eq_ignore_ascii_case(name))
                .map(|i| proj_exprs[i].clone());
            if let Some(expr) = by_alias {
                return Ok(expr);
            }
            if pre_schema
                .iter()
                .all(|f| !f.name.eq_ignore_ascii_case(name))
            {
                return Err(KestrelError::resolve(
                    format!("ORDER BY column '{name}' does not exist"),
                    *span,
                ));
            }
        }
        let mode = if has_agg {
            AggMode::Collect
        } else {
            AggMode::Forbidden("ORDER BY")
        };
        let bound = self.bind_expr(expr, pre_schema, mode)?;
        if let Some(i) = proj_exprs.iter().position(|p| *p == bound) {
            return Ok(proj_exprs[i].clone());
        }
        Ok(bound)
    }

    fn bind_from(&mut self, from: &[TableRef]) -> Result<LogicalPlan> {
        if from.is_empty() {
            return Ok(LogicalPlan::Single);
        }
        let mut plan: Option<LogicalPlan> = None;
        for (i, tr) in from.iter().enumerate() {
            let meta = self
                .catalog
                .table(&tr.name.name)
                .ok_or_else(|| {
                    KestrelError::resolve(
                        format!("table '{}' does not exist", tr.name.name),
                        tr.name.span,
                    )
                })?
                .clone();
            let alias = tr
                .alias
                .as_ref()
                .map(|a| a.name.clone())
                .unwrap_or_else(|| tr.name.name.clone());
            let lower = alias.to_ascii_lowercase();
            if self.aliases.iter().any(|(a, _)| *a == lower) {
                return Err(KestrelError::resolve(
                    format!("table name '{alias}' is specified more than once"),
                    tr.name.span,
                ));
            }
            self.aliases.push((lower, i as u32));
            let scan = LogicalPlan::Scan {
                table_id: meta.id,
                alias,
                columns: (0..meta.columns.len()).collect(),
                schema: meta
                    .columns
                    .iter()
                    .enumerate()
                    .map(|(ci, c)| Field {
                        name: c.name.clone(),
                        data_type: c.data_type,
                        nullable: c.nullable,
                        source: Some(ColumnSource {
                            table: i as u32,
                            column: ci,
                        }),
                    })
                    .collect(),
            };
            plan = match (plan, &tr.join) {
                (None, _) => Some(scan),
                (Some(left), Some((kind, on))) => {
                    let combined = concat_schemas(left.schema(), scan.schema());
                    let condition = match on {
                        Some(e) => {
                            let c = self.bind_expr(e, &combined, AggMode::Forbidden("JOIN ON"))?;
                            self.require_bool(&c, e.span(), "JOIN condition")?;
                            Some(c)
                        }
                        None => None,
                    };
                    Some(LogicalPlan::Join {
                        left: Box::new(left),
                        right: Box::new(scan),
                        kind: *kind,
                        condition,
                        schema: combined,
                    })
                }
                (Some(left), None) => {
                    let combined = concat_schemas(left.schema(), scan.schema());
                    Some(LogicalPlan::Join {
                        left: Box::new(left),
                        right: Box::new(scan),
                        kind: crate::sql::ast::JoinKind::Inner,
                        condition: None,
                        schema: combined,
                    })
                }
            };
        }
        Ok(plan.unwrap_or(LogicalPlan::Single))
    }

    fn table_schema(meta: &TableMeta) -> Schema {
        meta.columns
            .iter()
            .enumerate()
            .map(|(ci, c)| Field {
                name: c.name.clone(),
                data_type: c.data_type,
                nullable: c.nullable,
                source: Some(ColumnSource {
                    table: 0,
                    column: ci,
                }),
            })
            .collect()
    }

    fn bind_insert(
        &mut self,
        table: &crate::sql::ast::Ident,
        columns: Option<&[crate::sql::ast::Ident]>,
        rows: &[Vec<Expr>],
    ) -> Result<BoundStmt> {
        let meta = self
            .catalog
            .table(&table.name)
            .ok_or_else(|| {
                KestrelError::resolve(format!("table '{}' does not exist", table.name), table.span)
            })?
            .clone();
        let targets: Vec<usize> = match columns {
            Some(cols) => {
                let mut t = Vec::new();
                for c in cols {
                    let idx = meta.column_index(&c.name).ok_or_else(|| {
                        KestrelError::resolve(
                            format!("column '{}.{}' does not exist", table.name, c.name),
                            c.span,
                        )
                    })?;
                    if t.contains(&idx) {
                        return Err(KestrelError::resolve(
                            format!("column '{}' appears twice in the column list", c.name),
                            c.span,
                        ));
                    }
                    t.push(idx);
                }
                t
            }
            None => (0..meta.columns.len()).collect(),
        };
        let empty = Schema::new();
        let mut bound_rows = Vec::new();
        for row in rows {
            if row.len() != targets.len() {
                return Err(KestrelError::ty(
                    format!(
                        "{} values supplied for {} column(s) in INSERT into '{}'",
                        row.len(),
                        targets.len(),
                        table.name
                    ),
                    table.span,
                ));
            }
            let mut bound = Vec::new();
            for (expr, &target) in row.iter().zip(&targets) {
                let b = self.bind_expr(expr, &empty, AggMode::Forbidden("VALUES"))?;
                check_assignable(
                    &meta.columns[target].data_type,
                    &meta.columns[target].name,
                    &b,
                    expr.span(),
                )?;
                bound.push(b);
            }
            bound_rows.push(bound);
        }
        Ok(BoundStmt::Insert {
            table_id: meta.id,
            targets,
            rows: bound_rows,
            subqueries: std::mem::take(&mut self.subqueries),
        })
    }

    fn bind_update(
        &mut self,
        table: &crate::sql::ast::Ident,
        assignments: &[(crate::sql::ast::Ident, Expr)],
        selection: Option<&Expr>,
    ) -> Result<BoundStmt> {
        let meta = self
            .catalog
            .table(&table.name)
            .ok_or_else(|| {
                KestrelError::resolve(format!("table '{}' does not exist", table.name), table.span)
            })?
            .clone();
        self.aliases = vec![(table.name.to_ascii_lowercase(), 0)];
        let schema = Self::table_schema(&meta);
        let mut bound_assignments = Vec::new();
        for (col, expr) in assignments {
            let idx = meta.column_index(&col.name).ok_or_else(|| {
                KestrelError::resolve(
                    format!("column '{}.{}' does not exist", table.name, col.name),
                    col.span,
                )
            })?;
            if bound_assignments.iter().any(|(i, _)| *i == idx) {
                return Err(KestrelError::resolve(
                    format!("column '{}' is assigned more than once", col.name),
                    col.span,
                ));
            }
            let b = self.bind_expr(expr, &schema, AggMode::Forbidden("UPDATE SET"))?;
            check_assignable(
                &meta.columns[idx].data_type,
                &meta.columns[idx].name,
                &b,
                expr.span(),
            )?;
            bound_assignments.push((idx, b));
        }
        let selection = match selection {
            Some(e) => {
                let b = self.bind_expr(e, &schema, AggMode::Forbidden("WHERE"))?;
                self.require_bool(&b, e.span(), "WHERE clause")?;
                Some(b)
            }
            None => None,
        };
        Ok(BoundStmt::Update {
            table_id: meta.id,
            assignments: bound_assignments,
            selection,
            subqueries: std::mem::take(&mut self.subqueries),
        })
    }

    fn bind_delete(
        &mut self,
        table: &crate::sql::ast::Ident,
        selection: Option<&Expr>,
    ) -> Result<BoundStmt> {
        let meta = self
            .catalog
            .table(&table.name)
            .ok_or_else(|| {
                KestrelError::resolve(format!("table '{}' does not exist", table.name), table.span)
            })?
            .clone();
        self.aliases = vec![(table.name.to_ascii_lowercase(), 0)];
        let schema = Self::table_schema(&meta);
        let selection = match selection {
            Some(e) => {
                let b = self.bind_expr(e, &schema, AggMode::Forbidden("WHERE"))?;
                self.require_bool(&b, e.span(), "WHERE clause")?;
                Some(b)
            }
            None => None,
        };
        Ok(BoundStmt::Delete {
            table_id: meta.id,
            selection,
            subqueries: std::mem::take(&mut self.subqueries),
        })
    }

    fn require_bool(&self, e: &BoundExpr, span: Span, what: &str) -> Result<()> {
        if e.data_type() == DataType::Bool {
            Ok(())
        } else {
            Err(KestrelError::ty(
                format!(
                    "{what} must be a boolean expression, found {}",
                    e.data_type()
                ),
                span,
            ))
        }
    }

    fn resolve_column(
        &self,
        schema: &Schema,
        table: Option<&str>,
        name: &str,
        span: Span,
    ) -> Result<usize> {
        let table_lower = table.map(|t| t.to_ascii_lowercase());
        let mut hits = schema.iter().enumerate().filter(|(_, f)| {
            f.name.eq_ignore_ascii_case(name)
                && match (&f.source, &table_lower) {
                    (Some(src), Some(t)) => {
                        self.aliases.get(src.table as usize).map(|a| &a.0) == Some(t)
                    }
                    (None, Some(_)) => false,
                    (_, None) => true,
                }
        });
        let first = hits.next().map(|(i, _)| i).ok_or_else(|| {
            KestrelError::resolve(
                match table {
                    Some(t) => format!("column '{t}.{name}' does not exist"),
                    None => format!("column '{name}' does not exist"),
                },
                span,
            )
        })?;
        if hits.next().is_some() {
            return Err(KestrelError::resolve(
                format!("column reference '{name}' is ambiguous"),
                span,
            ));
        }
        Ok(first)
    }

    fn bind_expr(&mut self, e: &Expr, schema: &Schema, agg: AggMode) -> Result<BoundExpr> {
        match e {
            Expr::Literal { value, .. } => Ok(BoundExpr::Literal {
                value: value.clone(),
            }),
            Expr::Column { table, name, span } => {
                let idx = self.resolve_column(schema, table.as_deref(), name, *span)?;
                let f = &schema[idx];
                Ok(BoundExpr::Column {
                    idx,
                    name: f.name.clone(),
                    data_type: f.data_type,
                    nullable: f.nullable,
                    span: *span,
                })
            }
            Expr::Binary {
                op,
                left,
                right,
                span,
            } => {
                let l = self.bind_expr(left, schema, agg)?;
                let r = self.bind_expr(right, schema, agg)?;
                self.check_binary(*op, &l, &r, *span)?;
                Ok(BoundExpr::Binary {
                    op: *op,
                    left: Box::new(l),
                    right: Box::new(r),
                })
            }
            Expr::Unary { op, expr, span } => {
                let x = self.bind_expr(expr, schema, agg)?;
                match op {
                    UnOp::Neg => {
                        if !x.data_type().is_numeric() {
                            return Err(KestrelError::ty(
                                format!(
                                    "unary '-' requires a numeric operand, found {}",
                                    x.data_type()
                                ),
                                *span,
                            ));
                        }
                    }
                    UnOp::Not => {
                        if !x.is_null_literal() && x.data_type() != DataType::Bool {
                            return Err(KestrelError::ty(
                                format!("NOT requires a boolean operand, found {}", x.data_type()),
                                *span,
                            ));
                        }
                    }
                }
                Ok(BoundExpr::Unary {
                    op: *op,
                    expr: Box::new(x),
                })
            }
            Expr::Func { name, args, span } => self.bind_func(name, args, schema, agg, *span),
            Expr::Case {
                operand,
                branches,
                else_expr,
                span,
            } => self.bind_case(operand, branches, else_expr, schema, agg, *span),
            Expr::In {
                expr,
                list,
                negated,
                span,
            } => {
                let x = self.bind_expr(expr, schema, agg)?;
                let mut bound = Vec::new();
                for item in list {
                    let b = self.bind_expr(item, schema, agg)?;
                    self.check_comparable(&x, &b, *span)?;
                    bound.push(b);
                }
                Ok(BoundExpr::In {
                    expr: Box::new(x),
                    list: bound,
                    negated: *negated,
                })
            }
            Expr::Between {
                expr,
                low,
                high,
                negated,
                span,
            } => {
                let x = self.bind_expr(expr, schema, agg)?;
                let l = self.bind_expr(low, schema, agg)?;
                let h = self.bind_expr(high, schema, agg)?;
                self.check_comparable(&x, &l, *span)?;
                self.check_comparable(&x, &h, *span)?;
                Ok(BoundExpr::Between {
                    expr: Box::new(x),
                    low: Box::new(l),
                    high: Box::new(h),
                    negated: *negated,
                })
            }
            Expr::Like {
                expr,
                pattern,
                negated,
                span,
            } => {
                let x = self.bind_expr(expr, schema, agg)?;
                let p = self.bind_expr(pattern, schema, agg)?;
                for v in [&x, &p] {
                    if !v.is_null_literal() && !v.data_type().is_text() {
                        return Err(KestrelError::ty(
                            format!("LIKE requires text operands, found {}", v.data_type()),
                            *span,
                        ));
                    }
                }
                Ok(BoundExpr::Like {
                    expr: Box::new(x),
                    pattern: Box::new(p),
                    negated: *negated,
                })
            }
            Expr::IsNull { expr, negated, .. } => {
                let x = self.bind_expr(expr, schema, agg)?;
                Ok(BoundExpr::IsNull {
                    expr: Box::new(x),
                    negated: *negated,
                })
            }
            Expr::Subquery { stmt, span } => {
                let mut sub = Binder::new(self.catalog);
                let q = sub.bind_query(stmt)?;
                if q.plan.schema().len() != 1 {
                    return Err(KestrelError::ty(
                        format!(
                            "scalar subquery must return exactly one column, got {}",
                            q.plan.schema().len()
                        ),
                        *span,
                    ));
                }
                let data_type = q.plan.schema()[0].data_type;
                let idx = self.subqueries.len() + sub.subqueries.len();
                self.subqueries.extend(sub.subqueries);
                self.subqueries.push(q.plan);
                Ok(BoundExpr::Subquery { idx, data_type })
            }
        }
    }

    fn bind_func(
        &mut self,
        name: &str,
        args: &[Expr],
        schema: &Schema,
        agg: AggMode,
        span: Span,
    ) -> Result<BoundExpr> {
        let upper = name.to_ascii_uppercase();
        if let Some(func) = AggFunc::from_name(&upper) {
            return match agg {
                AggMode::Forbidden(where_) => Err(KestrelError::ty(
                    format!("aggregate function {upper} is not allowed in {where_}"),
                    span,
                )),
                AggMode::Collect => self.bind_agg(func, args, schema, span),
            };
        }
        let Some(func) = ScalarFunc::from_name(&upper) else {
            return Err(KestrelError::resolve(
                format!("unknown function '{name}'"),
                span,
            ));
        };
        let expected = match func {
            ScalarFunc::Coalesce => 1..=usize::MAX,
            _ => 1..=1,
        };
        if args.is_empty() || !expected.contains(&args.len()) {
            return Err(KestrelError::ty(
                format!(
                    "function {} expects {} argument(s), got {}",
                    func.name(),
                    if func == ScalarFunc::Coalesce {
                        "at least one"
                    } else {
                        "exactly one"
                    },
                    args.len()
                ),
                span,
            ));
        }
        let mut bound = Vec::new();
        for a in args {
            bound.push(self.bind_expr(a, schema, agg)?);
        }
        match func {
            ScalarFunc::Abs => {
                if !bound[0].data_type().is_numeric() {
                    return Err(KestrelError::ty(
                        format!(
                            "ABS requires a numeric argument, found {}",
                            bound[0].data_type()
                        ),
                        span,
                    ));
                }
            }
            ScalarFunc::Length | ScalarFunc::Upper | ScalarFunc::Lower => {
                if !bound[0].is_null_literal() && !bound[0].data_type().is_text() {
                    return Err(KestrelError::ty(
                        format!(
                            "{} requires a text argument, found {}",
                            func.name(),
                            bound[0].data_type()
                        ),
                        span,
                    ));
                }
            }
            ScalarFunc::Coalesce => {
                unify_types(&bound, "COALESCE arguments", span)?;
            }
        }
        Ok(BoundExpr::Func { func, args: bound })
    }

    fn bind_agg(
        &mut self,
        func: AggFunc,
        args: &[Expr],
        schema: &Schema,
        span: Span,
    ) -> Result<BoundExpr> {
        if args.len() > 1 {
            return Err(KestrelError::ty(
                format!("{} takes at most one argument", func.name()),
                span,
            ));
        }
        let arg = match args.first() {
            Some(a) => {
                let b = self.bind_expr(a, schema, AggMode::Forbidden("an aggregate argument"))?;
                match func {
                    AggFunc::Sum | AggFunc::Avg => {
                        if !b.is_null_literal() && !b.data_type().is_numeric() {
                            return Err(KestrelError::ty(
                                format!(
                                    "{} requires a numeric argument, found {}",
                                    func.name(),
                                    b.data_type()
                                ),
                                span,
                            ));
                        }
                    }
                    _ => {}
                }
                Some(Box::new(b))
            }
            None => None,
        };
        let expr = BoundExpr::Agg { func, arg };
        if !self.aggregates.contains(&expr) {
            self.aggregates.push(expr.clone());
        }
        Ok(expr)
    }

    fn bind_case(
        &mut self,
        operand: &Option<Box<Expr>>,
        branches: &[(Expr, Expr)],
        else_expr: &Option<Box<Expr>>,
        schema: &Schema,
        agg: AggMode,
        span: Span,
    ) -> Result<BoundExpr> {
        let op = match operand {
            Some(o) => {
                let b = self.bind_expr(o, schema, agg)?;
                if b.is_null_literal() {
                    return Err(KestrelError::ty("CASE operand cannot be NULL", span));
                }
                Some(Box::new(b))
            }
            None => None,
        };
        let mut bound_branches = Vec::new();
        let mut result_types = Vec::new();
        for (when, then) in branches {
            let w = self.bind_expr(when, schema, agg)?;
            match &op {
                Some(o) => self.check_comparable(o, &w, when.span())?,
                None => {
                    if !w.is_null_literal() && w.data_type() != DataType::Bool {
                        return Err(KestrelError::ty(
                            format!(
                                "CASE WHEN must be a boolean condition, found {}",
                                w.data_type()
                            ),
                            when.span(),
                        ));
                    }
                }
            }
            let t = self.bind_expr(then, schema, agg)?;
            if !t.is_null_literal() {
                result_types.push(t.clone());
            }
            bound_branches.push((w, t));
        }
        let else_bound = match else_expr {
            Some(e) => {
                let b = self.bind_expr(e, schema, agg)?;
                if !b.is_null_literal() {
                    result_types.push(b.clone());
                }
                Some(Box::new(b))
            }
            None => None,
        };
        let data_type = unify_types(&result_types, "CASE result", span)?;
        Ok(BoundExpr::Case {
            operand: op,
            branches: bound_branches,
            else_expr: else_bound,
            data_type,
        })
    }

    fn check_binary(&self, op: BinOp, l: &BoundExpr, r: &BoundExpr, span: Span) -> Result<()> {
        let (lt, rt) = (l.data_type(), r.data_type());
        match op {
            BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div | BinOp::Mod => {
                if lt.arithmetic_result(&rt).is_none() {
                    return Err(KestrelError::ty(
                        format!(
                            "operator {} cannot be applied to {lt} and {rt}",
                            op.symbol()
                        ),
                        span,
                    ));
                }
            }
            BinOp::Eq | BinOp::Ne | BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge => {
                self.check_comparable(l, r, span)?;
            }
            BinOp::And | BinOp::Or => {
                for e in [l, r] {
                    if e.is_null_literal() {
                        continue;
                    }
                    let t = e.data_type();
                    if t != DataType::Bool {
                        return Err(KestrelError::ty(
                            format!(
                                "operator {} requires boolean operands, found {}",
                                op.symbol(),
                                t
                            ),
                            span,
                        ));
                    }
                }
            }
        }
        Ok(())
    }

    fn check_comparable(&self, l: &BoundExpr, r: &BoundExpr, span: Span) -> Result<()> {
        if l.is_null_literal() || r.is_null_literal() {
            return Ok(());
        }
        let (lt, rt) = (l.data_type(), r.data_type());
        if !(lt.comparable_to(&rt) || rt.comparable_to(&lt)) {
            return Err(KestrelError::ty(
                format!("cannot compare {lt} with {rt}"),
                span,
            ));
        }
        Ok(())
    }
}

fn check_assignable(target: &DataType, column: &str, value: &BoundExpr, span: Span) -> Result<()> {
    if value.is_null_literal() {
        return Ok(());
    }
    let vt = value.data_type();
    let ok = match (target, &vt) {
        (DataType::Bool, DataType::Bool) => true,
        (DataType::Int | DataType::BigInt | DataType::Double, t) => t.is_numeric(),
        (DataType::Text | DataType::Varchar(_), t) => t.is_text(),
        _ => false,
    };
    if !ok {
        return Err(KestrelError::ty(
            format!(
                "cannot assign {vt} to column '{column}' of type {}",
                target.full_name()
            ),
            span,
        ));
    }
    Ok(())
}

fn unify_types(exprs: &[BoundExpr], what: &str, span: Span) -> Result<DataType> {
    let mut result: Option<DataType> = None;
    for e in exprs {
        let t = e.data_type();
        result = Some(match result {
            None => t,
            Some(cur) if cur.is_text() && t.is_text() => DataType::Text,
            Some(cur) if cur == t => cur,
            Some(cur) if cur.is_numeric() && t.is_numeric() => {
                cur.arithmetic_result(&t).unwrap_or(DataType::Double)
            }
            Some(cur) => {
                return Err(KestrelError::ty(
                    format!("{what} have incompatible types {} and {t}", cur.full_name()),
                    span,
                ))
            }
        });
    }
    Ok(result.unwrap_or(DataType::Text))
}

/// Rewrite an expression over the pre-aggregation schema into one over the
/// aggregate output. Columns must be group keys; aggregates become
/// references to the aggregate output slots.
fn lift_to_agg_output(
    e: &BoundExpr,
    group_by: &[BoundExpr],
    aggregates: &[BoundExpr],
) -> Result<BoundExpr> {
    if let Some(pos) = group_by.iter().position(|g| same_shape(g, e)) {
        return Ok(BoundExpr::Column {
            idx: pos,
            name: e.to_string(),
            data_type: e.data_type(),
            nullable: e.nullable(),
            span: Span::start(),
        });
    }
    Ok(match e {
        BoundExpr::Agg { .. } => {
            let pos = aggregates
                .iter()
                .position(|a| a == e)
                .ok_or_else(|| KestrelError::internal("aggregate missing from collection"))?;
            BoundExpr::Column {
                idx: group_by.len() + pos,
                name: e.to_string(),
                data_type: e.data_type(),
                nullable: e.nullable(),
                span: Span::start(),
            }
        }
        BoundExpr::Column {
            idx,
            name,
            data_type,
            nullable,
            span,
        } => {
            let pos = group_by
                .iter()
                .position(|g| matches!(g, BoundExpr::Column { idx: gi, .. } if gi == idx))
                .ok_or_else(|| {
                    KestrelError::ty(
                        format!("column '{name}' must appear in GROUP BY or be used in an aggregate function"),
                        *span,
                    )
                })?;
            BoundExpr::Column {
                idx: pos,
                name: name.clone(),
                data_type: *data_type,
                nullable: *nullable,
                span: *span,
            }
        }
        BoundExpr::Literal { .. } | BoundExpr::Subquery { .. } => e.clone(),
        BoundExpr::Binary { op, left, right } => BoundExpr::Binary {
            op: *op,
            left: Box::new(lift_to_agg_output(left, group_by, aggregates)?),
            right: Box::new(lift_to_agg_output(right, group_by, aggregates)?),
        },
        BoundExpr::Unary { op, expr } => BoundExpr::Unary {
            op: *op,
            expr: Box::new(lift_to_agg_output(expr, group_by, aggregates)?),
        },
        BoundExpr::Func { func, args } => BoundExpr::Func {
            func: *func,
            args: args
                .iter()
                .map(|a| lift_to_agg_output(a, group_by, aggregates))
                .collect::<Result<_>>()?,
        },
        BoundExpr::Case {
            operand,
            branches,
            else_expr,
            data_type,
        } => BoundExpr::Case {
            operand: operand
                .as_ref()
                .map(|o| lift_to_agg_output(o, group_by, aggregates))
                .transpose()?
                .map(Box::new),
            branches: branches
                .iter()
                .map(|(w, t)| {
                    Ok((
                        lift_to_agg_output(w, group_by, aggregates)?,
                        lift_to_agg_output(t, group_by, aggregates)?,
                    ))
                })
                .collect::<Result<_>>()?,
            else_expr: else_expr
                .as_ref()
                .map(|x| lift_to_agg_output(x, group_by, aggregates))
                .transpose()?
                .map(Box::new),
            data_type: *data_type,
        },
        BoundExpr::In {
            expr,
            list,
            negated,
        } => BoundExpr::In {
            expr: Box::new(lift_to_agg_output(expr, group_by, aggregates)?),
            list: list
                .iter()
                .map(|x| lift_to_agg_output(x, group_by, aggregates))
                .collect::<Result<_>>()?,
            negated: *negated,
        },
        BoundExpr::Between {
            expr,
            low,
            high,
            negated,
        } => BoundExpr::Between {
            expr: Box::new(lift_to_agg_output(expr, group_by, aggregates)?),
            low: Box::new(lift_to_agg_output(low, group_by, aggregates)?),
            high: Box::new(lift_to_agg_output(high, group_by, aggregates)?),
            negated: *negated,
        },
        BoundExpr::Like {
            expr,
            pattern,
            negated,
        } => BoundExpr::Like {
            expr: Box::new(lift_to_agg_output(expr, group_by, aggregates)?),
            pattern: Box::new(lift_to_agg_output(pattern, group_by, aggregates)?),
            negated: *negated,
        },
        BoundExpr::IsNull { expr, negated } => BoundExpr::IsNull {
            expr: Box::new(lift_to_agg_output(expr, group_by, aggregates)?),
            negated: *negated,
        },
    })
}

/// Structural equality that ignores source spans. Select-list and GROUP BY
/// expressions come from different token positions, so spans cannot take part
/// in the match that lets `SELECT a + 1 ... GROUP BY a + 1` reference the
/// group key.
fn same_shape(a: &BoundExpr, b: &BoundExpr) -> bool {
    use BoundExpr::*;
    match (a, b) {
        (
            Column {
                idx: ai,
                data_type: at,
                nullable: an,
                ..
            },
            Column {
                idx: bi,
                data_type: bt,
                nullable: bn,
                ..
            },
        ) => ai == bi && at == bt && an == bn,
        (Literal { value: av }, Literal { value: bv }) => {
            av.total_cmp(bv) == std::cmp::Ordering::Equal
        }
        (
            Binary {
                op: ao,
                left: al,
                right: ar,
            },
            Binary {
                op: bo,
                left: bl,
                right: br,
            },
        ) => ao == bo && same_shape(al, bl) && same_shape(ar, br),
        (Unary { op: ao, expr: ae }, Unary { op: bo, expr: be }) => ao == bo && same_shape(ae, be),
        (Func { func: af, args: aa }, Func { func: bf, args: ba }) => {
            af == bf && args_equal(aa, ba)
        }
        (
            Case {
                operand: aop,
                branches: abr,
                else_expr: ael,
                data_type: adt,
            },
            Case {
                operand: bop,
                branches: bbr,
                else_expr: bel,
                data_type: bdt,
            },
        ) => {
            adt == bdt
                && optional_equal(aop.as_deref(), bop.as_deref())
                && abr.len() == bbr.len()
                && abr
                    .iter()
                    .zip(bbr)
                    .all(|((aw, at), (bw, bt))| same_shape(aw, bw) && same_shape(at, bt))
                && optional_equal(ael.as_deref(), bel.as_deref())
        }
        (
            In {
                expr: ae,
                list: al,
                negated: an,
            },
            In {
                expr: be,
                list: bl,
                negated: bn,
            },
        ) => an == bn && same_shape(ae, be) && args_equal(al, bl),
        (
            Between {
                expr: ae,
                low: al,
                high: ah,
                negated: an,
            },
            Between {
                expr: be,
                low: bl,
                high: bh,
                negated: bn,
            },
        ) => an == bn && same_shape(ae, be) && same_shape(al, bl) && same_shape(ah, bh),
        (
            Like {
                expr: ae,
                pattern: ap,
                negated: an,
            },
            Like {
                expr: be,
                pattern: bp,
                negated: bn,
            },
        ) => an == bn && same_shape(ae, be) && same_shape(ap, bp),
        (
            IsNull {
                expr: ae,
                negated: an,
            },
            IsNull {
                expr: be,
                negated: bn,
            },
        ) => an == bn && same_shape(ae, be),
        (Agg { func: af, arg: aa }, Agg { func: bf, arg: ba }) => {
            af == bf && optional_equal(aa.as_deref(), ba.as_deref())
        }
        (
            Subquery {
                idx: ai,
                data_type: at,
            },
            Subquery {
                idx: bi,
                data_type: bt,
            },
        ) => ai == bi && at == bt,
        _ => false,
    }
}

fn args_equal(a: &[BoundExpr], b: &[BoundExpr]) -> bool {
    a.len() == b.len() && a.iter().zip(b).all(|(x, y)| same_shape(x, y))
}

fn optional_equal(a: Option<&BoundExpr>, b: Option<&BoundExpr>) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(x), Some(y)) => same_shape(x, y),
        _ => false,
    }
}

fn const_uint(e: &Expr, what: &str) -> Result<u64> {
    let v = match e {
        Expr::Literal {
            value: Value::Int(i),
            ..
        } => *i,
        Expr::Unary {
            op: UnOp::Neg,
            expr,
            ..
        } => match &**expr {
            Expr::Literal {
                value: Value::Int(i),
                ..
            } => -i,
            _ => {
                return Err(KestrelError::ty(
                    format!("{what} must be an integer constant"),
                    e.span(),
                ))
            }
        },
        _ => {
            return Err(KestrelError::ty(
                format!("{what} must be an integer constant"),
                e.span(),
            ))
        }
    };
    u64::try_from(v).map_err(|_| KestrelError::ty(format!("{what} must not be negative"), e.span()))
}

fn ast_contains_agg(e: &Expr) -> bool {
    match e {
        Expr::Func { name, args, .. } => {
            AggFunc::from_name(&name.to_ascii_uppercase()).is_some()
                || args.iter().any(ast_contains_agg)
        }
        Expr::Literal { .. } | Expr::Column { .. } | Expr::Subquery { .. } => false,
        Expr::Binary { left, right, .. } => ast_contains_agg(left) || ast_contains_agg(right),
        Expr::Unary { expr, .. } => ast_contains_agg(expr),
        Expr::Case {
            operand,
            branches,
            else_expr,
            ..
        } => {
            operand.iter().any(|o| ast_contains_agg(o))
                || branches
                    .iter()
                    .any(|(w, t)| ast_contains_agg(w) || ast_contains_agg(t))
                || else_expr.iter().any(|x| ast_contains_agg(x))
        }
        Expr::In { expr, list, .. } => ast_contains_agg(expr) || list.iter().any(ast_contains_agg),
        Expr::Between {
            expr, low, high, ..
        } => ast_contains_agg(expr) || ast_contains_agg(low) || ast_contains_agg(high),
        Expr::Like { expr, pattern, .. } => ast_contains_agg(expr) || ast_contains_agg(pattern),
        Expr::IsNull { expr, .. } => ast_contains_agg(expr),
    }
}
