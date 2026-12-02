// Copyright (c) 2026 Kristian Raymund A. Espedido
// SPDX-License-Identifier: Apache-2.0

//! Catalog: schema, table, column, and index metadata plus statistics.
//!
//! The whole catalog serializes into one byte blob that the engine stores as
//! a linked page chain. Rewriting the blob on every DDL statement is cheap
//! because catalogs are small, and it keeps the on-disk format simple.

use std::collections::HashMap;

use crate::error::{KestrelError, Result};
use crate::types::{DataType, Value};

pub const HISTOGRAM_BUCKETS: usize = 16;

#[derive(Debug, Clone, Default, PartialEq)]
pub struct ColumnStats {
    pub null_count: u64,
    pub distinct_count: u64,
    pub min: Option<Value>,
    pub max: Option<Value>,
    /// Equi-depth histogram. Each entry is the inclusive upper bound of a
    /// bucket and the cumulative row count up to and including that bucket.
    pub histogram: Vec<(Value, u64)>,
}

impl ColumnStats {
    pub fn selectivity_eq(&self, total: u64) -> f64 {
        if self.distinct_count == 0 {
            return 0.0;
        }
        (1.0 / self.distinct_count as f64)
            .min(1.0)
            .max(1.0 / total.max(1) as f64)
    }

    /// Range selectivity via histogram interpolation. Falls back to a
    /// default when the column has no usable statistics.
    pub fn selectivity_range(&self, total: u64, low: &Value, high: &Value) -> f64 {
        if total == 0 || self.histogram.len() < 2 {
            return 0.25;
        }
        let cdf = |v: &Value| -> f64 {
            let mut prev_bound: Option<&Value> = None;
            let mut prev_cum = 0u64;
            for (bound, cum) in &self.histogram {
                if v.total_cmp(bound) != std::cmp::Ordering::Greater {
                    if let Some(pb) = prev_bound {
                        let bucket_rows = cum - prev_cum;
                        let span = bucket_rows as f64;
                        let pos = fraction_between(pb, bound, v);
                        return (prev_cum as f64 + span * pos) / total as f64;
                    }
                    return *cum as f64 / total as f64;
                }
                prev_bound = Some(bound);
                prev_cum = *cum;
            }
            1.0
        };
        let hi = cdf(high);
        let lo = cdf(low);
        (hi - lo).clamp(1.0 / total as f64, 1.0)
    }
}

fn fraction_between(low: &Value, high: &Value, v: &Value) -> f64 {
    match (low.as_f64(), high.as_f64(), v.as_f64()) {
        (Some(l), Some(h), Some(x)) if h > l => ((x - l) / (h - l)).clamp(0.0, 1.0),
        _ => 0.5,
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct TableStats {
    pub row_count: u64,
    pub columns: Vec<ColumnStats>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ColumnMeta {
    pub name: String,
    pub data_type: DataType,
    pub nullable: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct TableMeta {
    pub id: u32,
    pub name: String,
    pub columns: Vec<ColumnMeta>,
    pub pk_columns: Vec<usize>,
    /// Page holding the heap chain head and tail pointers (WAL-logged).
    pub heap_page: u32,
    /// Cached from `heap_page`; `row_count` is approximate between ANALYZE runs.
    pub first_page: u32,
    pub last_page: u32,
    pub row_count: u64,
    pub stats: TableStats,
    pub stats_dirty: bool,
}

impl TableMeta {
    /// Mark statistics stale once the row count drifts far from the count
    /// recorded by the last ANALYZE.
    pub fn note_row_change(&mut self, delta: i64) {
        let new = (self.row_count as i64 + delta).max(0) as u64;
        self.row_count = new;
        let baseline = self.stats.row_count.max(1);
        let drift = (new as f64 - baseline as f64).abs() / baseline as f64;
        if drift > 0.2 {
            self.stats_dirty = true;
        }
    }
}

impl TableMeta {
    pub fn column_index(&self, name: &str) -> Option<usize> {
        self.columns
            .iter()
            .position(|c| c.name.eq_ignore_ascii_case(name))
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct IndexMeta {
    pub id: u32,
    pub name: String,
    pub table_id: u32,
    pub columns: Vec<usize>,
    pub unique: bool,
    pub is_pk: bool,
    /// Page whose first body word holds the current root page id.
    pub header: u32,
    /// Current B+tree root, cached from `header`.
    pub root: u32,
}

#[derive(Debug, Clone, Default)]
pub struct Catalog {
    pub version: u64,
    pub tables: Vec<TableMeta>,
    pub indexes: Vec<IndexMeta>,
    pub next_table_id: u32,
    pub next_index_id: u32,
}

impl Catalog {
    pub fn new() -> Self {
        Self {
            version: 1,
            next_table_id: 1,
            next_index_id: 1,
            ..Default::default()
        }
    }

    pub fn table(&self, name: &str) -> Option<&TableMeta> {
        self.tables
            .iter()
            .find(|t| t.name.eq_ignore_ascii_case(name))
    }

    pub fn table_mut(&mut self, name: &str) -> Option<&mut TableMeta> {
        self.tables
            .iter_mut()
            .find(|t| t.name.eq_ignore_ascii_case(name))
    }

    pub fn table_by_id(&self, id: u32) -> Option<&TableMeta> {
        self.tables.iter().find(|t| t.id == id)
    }

    pub fn table_by_id_mut(&mut self, id: u32) -> Option<&mut TableMeta> {
        self.tables.iter_mut().find(|t| t.id == id)
    }

    pub fn index_by_id_mut(&mut self, id: u32) -> Option<&mut IndexMeta> {
        self.indexes.iter_mut().find(|i| i.id == id)
    }

    pub fn index(&self, name: &str) -> Option<&IndexMeta> {
        self.indexes
            .iter()
            .find(|i| i.name.eq_ignore_ascii_case(name))
    }

    pub fn indexes_of(&self, table_id: u32) -> impl Iterator<Item = &IndexMeta> {
        self.indexes.iter().filter(move |i| i.table_id == table_id)
    }

    pub fn pk_index(&self, table_id: u32) -> Option<&IndexMeta> {
        self.indexes
            .iter()
            .find(|i| i.table_id == table_id && i.is_pk)
    }

    /// Index whose leading columns exactly match `cols` in order.
    pub fn index_on(&self, table_id: u32, cols: &[usize]) -> Option<&IndexMeta> {
        self.indexes
            .iter()
            .find(|i| i.table_id == table_id && i.columns.starts_with(cols))
    }

    pub fn create_table(
        &mut self,
        name: &str,
        columns: Vec<ColumnMeta>,
        pk_columns: Vec<usize>,
    ) -> Result<&mut TableMeta> {
        if self.table(name).is_some() {
            return Err(KestrelError::catalog(format!(
                "table '{name}' already exists"
            )));
        }
        let mut seen = HashMap::new();
        for (i, c) in columns.iter().enumerate() {
            if let Some(_prev) = seen.insert(c.name.to_ascii_lowercase(), i) {
                return Err(KestrelError::constraint(format!(
                    "duplicate column name '{}' in table '{name}'",
                    c.name
                )));
            }
        }
        for &pk in &pk_columns {
            if pk >= columns.len() {
                return Err(KestrelError::constraint(format!(
                    "primary key references unknown column {} in table '{name}'",
                    pk
                )));
            }
        }
        let id = self.next_table_id;
        self.next_table_id += 1;
        self.tables.push(TableMeta {
            id,
            name: name.to_string(),
            columns,
            pk_columns,
            heap_page: 0,
            first_page: 0,
            last_page: 0,
            row_count: 0,
            stats: TableStats::default(),
            stats_dirty: true,
        });
        self.version += 1;
        self.tables
            .last_mut()
            .ok_or_else(|| KestrelError::internal("catalog lost the table it just added"))
    }

    pub fn drop_table(&mut self, name: &str) -> Result<Vec<IndexMeta>> {
        let idx = self
            .tables
            .iter()
            .position(|t| t.name.eq_ignore_ascii_case(name))
            .ok_or_else(|| KestrelError::catalog(format!("table '{name}' does not exist")))?;
        let table_id = self.tables[idx].id;
        let removed: Vec<IndexMeta> = self
            .indexes
            .iter()
            .filter(|i| i.table_id == table_id)
            .cloned()
            .collect();
        self.indexes.retain(|i| i.table_id != table_id);
        self.tables.remove(idx);
        self.version += 1;
        Ok(removed)
    }

    pub fn drop_index(&mut self, name: &str) -> Option<IndexMeta> {
        let idx = self
            .indexes
            .iter()
            .position(|i| i.name.eq_ignore_ascii_case(name))?;
        let removed = self.indexes.remove(idx);
        self.version += 1;
        Some(removed)
    }

    pub fn create_index(
        &mut self,
        name: &str,
        table: &str,
        columns: Vec<String>,
        unique: bool,
        is_pk: bool,
    ) -> Result<usize> {
        if self.index(name).is_some() {
            return Err(KestrelError::catalog(format!(
                "index '{name}' already exists"
            )));
        }
        let table_meta = self
            .table(table)
            .ok_or_else(|| KestrelError::catalog(format!("table '{table}' does not exist")))?
            .clone();
        let mut cols = Vec::new();
        for cname in &columns {
            let ci = table_meta.column_index(cname).ok_or_else(|| {
                KestrelError::catalog(format!(
                    "column '{cname}' does not exist in table '{table}'"
                ))
            })?;
            if cols.contains(&ci) {
                return Err(KestrelError::constraint(format!(
                    "column '{cname}' appears twice in index '{name}'"
                )));
            }
            cols.push(ci);
        }
        let id = self.next_index_id;
        self.next_index_id += 1;
        let table_id = table_meta.id;
        self.indexes.push(IndexMeta {
            id,
            name: name.to_string(),
            table_id,
            columns: cols,
            unique,
            is_pk,
            header: 0,
            root: 0,
        });
        self.version += 1;
        Ok(self.indexes.len() - 1)
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::new();
        put_u64(&mut out, self.version);
        put_u64(&mut out, self.next_table_id as u64);
        put_u64(&mut out, self.next_index_id as u64);
        put_u32(&mut out, self.tables.len() as u32);
        for t in &self.tables {
            put_u32(&mut out, t.id);
            put_str(&mut out, &t.name);
            put_u32(&mut out, t.columns.len() as u32);
            for c in &t.columns {
                put_str(&mut out, &c.name);
                encode_type(&mut out, &c.data_type);
                put_u8(&mut out, u8::from(c.nullable));
            }
            put_u32(&mut out, t.pk_columns.len() as u32);
            for &pk in &t.pk_columns {
                put_u32(&mut out, pk as u32);
            }
            put_u32(&mut out, t.heap_page);
            put_u64(&mut out, t.row_count);
            put_u8(&mut out, u8::from(t.stats_dirty));
            put_u32(&mut out, t.stats.columns.len() as u32);
            for cs in &t.stats.columns {
                put_u64(&mut out, cs.null_count);
                put_u64(&mut out, cs.distinct_count);
                put_opt_value(&mut out, &cs.min);
                put_opt_value(&mut out, &cs.max);
                put_u32(&mut out, cs.histogram.len() as u32);
                for (bound, cum) in &cs.histogram {
                    put_value(&mut out, bound);
                    put_u64(&mut out, *cum);
                }
            }
        }
        put_u32(&mut out, self.indexes.len() as u32);
        for i in &self.indexes {
            put_u32(&mut out, i.id);
            put_str(&mut out, &i.name);
            put_u32(&mut out, i.table_id);
            put_u32(&mut out, i.columns.len() as u32);
            for &c in &i.columns {
                put_u32(&mut out, c as u32);
            }
            put_u8(&mut out, u8::from(i.unique));
            put_u8(&mut out, u8::from(i.is_pk));
            put_u32(&mut out, i.header);
            put_u32(&mut out, i.root);
        }
        out
    }

    pub fn decode(bytes: &[u8]) -> Result<Self> {
        let mut c = Self::new();
        let mut r = Reader::new(bytes);
        c.version = r.u64()?;
        c.next_table_id = r.u64()? as u32;
        c.next_index_id = r.u64()? as u32;
        let ntables = r.u32()?;
        for _ in 0..ntables {
            let id = r.u32()?;
            let name = r.str()?;
            let ncols = r.u32()?;
            let mut columns = Vec::new();
            for _ in 0..ncols {
                let cname = r.str()?;
                let dt = decode_type(&mut r)?;
                let nullable = r.u8()? != 0;
                columns.push(ColumnMeta {
                    name: cname,
                    data_type: dt,
                    nullable,
                });
            }
            let npk = r.u32()?;
            let mut pk_columns = Vec::new();
            for _ in 0..npk {
                pk_columns.push(r.u32()? as usize);
            }
            let heap_page = r.u32()?;
            let row_count = r.u64()?;
            let stats_dirty = r.u8()? != 0;
            let nstats = r.u32()?;
            let mut stats_cols = Vec::new();
            for _ in 0..nstats {
                let null_count = r.u64()?;
                let distinct_count = r.u64()?;
                let min = r.opt_value()?;
                let max = r.opt_value()?;
                let nhist = r.u32()?;
                let mut histogram = Vec::new();
                for _ in 0..nhist {
                    let bound = r.value()?;
                    let cum = r.u64()?;
                    histogram.push((bound, cum));
                }
                stats_cols.push(ColumnStats {
                    null_count,
                    distinct_count,
                    min,
                    max,
                    histogram,
                });
            }
            c.tables.push(TableMeta {
                id,
                name,
                columns,
                pk_columns,
                heap_page,
                first_page: 0,
                last_page: 0,
                row_count,
                stats: TableStats {
                    row_count,
                    columns: stats_cols,
                },
                stats_dirty,
            });
        }
        let nidx = r.u32()?;
        for _ in 0..nidx {
            let id = r.u32()?;
            let name = r.str()?;
            let table_id = r.u32()?;
            let ncols = r.u32()?;
            let mut columns = Vec::new();
            for _ in 0..ncols {
                columns.push(r.u32()? as usize);
            }
            let unique = r.u8()? != 0;
            let is_pk = r.u8()? != 0;
            let header = r.u32()?;
            let root = r.u32()?;
            c.indexes.push(IndexMeta {
                id,
                name,
                table_id,
                columns,
                unique,
                is_pk,
                header,
                root,
            });
        }
        Ok(c)
    }
}

fn encode_type(out: &mut Vec<u8>, dt: &DataType) {
    match dt {
        DataType::Int => out.push(0),
        DataType::BigInt => out.push(1),
        DataType::Double => out.push(2),
        DataType::Bool => out.push(3),
        DataType::Text => out.push(4),
        DataType::Varchar(n) => {
            out.push(5);
            put_u32(out, *n);
        }
    }
}

fn decode_type(r: &mut Reader) -> Result<DataType> {
    match r.u8()? {
        0 => Ok(DataType::Int),
        1 => Ok(DataType::BigInt),
        2 => Ok(DataType::Double),
        3 => Ok(DataType::Bool),
        4 => Ok(DataType::Text),
        5 => Ok(DataType::Varchar(r.u32()?)),
        _ => Err(KestrelError::internal("bad data type tag in catalog")),
    }
}

fn put_u8(out: &mut Vec<u8>, v: u8) {
    out.push(v);
}

fn put_u32(out: &mut Vec<u8>, v: u32) {
    out.extend_from_slice(&v.to_be_bytes());
}

fn put_u64(out: &mut Vec<u8>, v: u64) {
    out.extend_from_slice(&v.to_be_bytes());
}

fn put_str(out: &mut Vec<u8>, s: &str) {
    put_u32(out, s.len() as u32);
    out.extend_from_slice(s.as_bytes());
}

fn put_value(out: &mut Vec<u8>, v: &Value) {
    let bytes = crate::encoding::encode_row_full(std::slice::from_ref(v));
    put_u32(out, bytes.len() as u32);
    out.extend_from_slice(&bytes);
}

fn put_opt_value(out: &mut Vec<u8>, v: &Option<Value>) {
    match v {
        Some(v) => {
            out.push(1);
            put_value(out, v);
        }
        None => out.push(0),
    }
}

struct Reader<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, pos: 0 }
    }

    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        let end = self.pos.checked_add(n).ok_or_else(bad)?;
        let s = self.bytes.get(self.pos..end).ok_or_else(bad)?;
        self.pos = end;
        Ok(s)
    }

    fn u8(&mut self) -> Result<u8> {
        Ok(self.take(1)?[0])
    }

    fn u32(&mut self) -> Result<u32> {
        Ok(u32::from_be_bytes(
            self.take(4)?.try_into().map_err(|_| bad())?,
        ))
    }

    fn u64(&mut self) -> Result<u64> {
        Ok(u64::from_be_bytes(
            self.take(8)?.try_into().map_err(|_| bad())?,
        ))
    }

    fn str(&mut self) -> Result<String> {
        let len = self.u32()? as usize;
        let raw = self.take(len)?;
        String::from_utf8(raw.to_vec()).map_err(|_| bad())
    }

    fn value(&mut self) -> Result<Value> {
        let len = self.u32()? as usize;
        let raw = self.take(len)?;
        let mut vals = crate::encoding::decode_row(raw)?;
        if vals.len() != 1 {
            return Err(bad());
        }
        Ok(vals.remove(0))
    }

    fn opt_value(&mut self) -> Result<Option<Value>> {
        if self.u8()? == 0 {
            Ok(None)
        } else {
            Ok(Some(self.value()?))
        }
    }
}

fn bad() -> KestrelError {
    KestrelError::storage("corrupt catalog")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip() {
        let mut c = Catalog::new();
        c.create_table(
            "t",
            vec![
                ColumnMeta {
                    name: "a".into(),
                    data_type: DataType::Int,
                    nullable: false,
                },
                ColumnMeta {
                    name: "b".into(),
                    data_type: DataType::Varchar(10),
                    nullable: true,
                },
            ],
            vec![0],
        )
        .unwrap();
        c.create_index("t_a", "t", vec!["a".into()], true, true)
            .unwrap();
        if let Some(t) = c.table_mut("t") {
            t.row_count = 42;
            t.stats.columns = vec![ColumnStats {
                null_count: 0,
                distinct_count: 10,
                min: Some(Value::Int(1)),
                max: Some(Value::Int(9)),
                histogram: vec![(Value::Int(5), 20), (Value::Int(9), 42)],
            }];
        }
        let bytes = c.encode();
        let back = Catalog::decode(&bytes).unwrap();
        assert_eq!(back.version, c.version);
        let t = back.table("t").unwrap();
        assert_eq!(t.columns.len(), 2);
        assert_eq!(t.columns[1].data_type, DataType::Varchar(10));
        assert_eq!(t.stats.columns[0].histogram.len(), 2);
        assert_eq!(back.index("t_a").unwrap().columns, vec![0]);
    }

    #[test]
    fn duplicate_table_rejected() {
        let mut c = Catalog::new();
        c.create_table("t", vec![], vec![]).unwrap();
        assert!(c.create_table("T", vec![], vec![]).is_err());
    }

    #[test]
    fn histogram_range_selectivity() {
        let stats = ColumnStats {
            null_count: 0,
            distinct_count: 100,
            min: Some(Value::Int(0)),
            max: Some(Value::Int(99)),
            histogram: vec![
                (Value::Int(24), 25),
                (Value::Int(49), 50),
                (Value::Int(74), 75),
                (Value::Int(99), 100),
            ],
        };
        let sel = stats.selectivity_range(100, &Value::Int(25), &Value::Int(50));
        assert!((0.2..=0.3).contains(&sel), "sel={sel}");
    }
}
