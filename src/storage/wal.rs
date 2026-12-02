// Copyright (c) 2026 Kristian Raymund A. Espedido
// SPDX-License-Identifier: Apache-2.0

//! Write-ahead log with redo/undo deltas, LSNs, and checkpoint records.
//!
//! LSNs are byte offsets of record frames, so they are monotonic and cheap to
//! compare against the per-page LSN. Each record carries `prev_lsn` so undo
//! can walk a transaction's chain backwards without an in-memory index.

use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use crc32fast::Hasher;

use crate::error::{KestrelError, Result};

const TAG_BEGIN: u8 = 1;
const TAG_PAGE_DELTA: u8 = 2;
const TAG_COMMIT: u8 = 3;
const TAG_ABORT: u8 = 4;
const TAG_CHECKPOINT: u8 = 5;
const TAG_CLR: u8 = 6;

/// Upper bound on one encoded record, used to reject a garbage length field
/// before allocating for it.
const MAX_RECORD_BYTES: u64 = 1 << 30;

#[derive(Debug, Clone, PartialEq)]
pub struct Delta {
    pub offset: u16,
    pub old: Vec<u8>,
    pub new: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum WalRecord {
    Begin {
        tx: u64,
    },
    PageDelta {
        tx: u64,
        prev_lsn: u64,
        page: u32,
        deltas: Vec<Delta>,
    },
    Commit {
        tx: u64,
    },
    Abort {
        tx: u64,
    },
    Checkpoint {
        active: Vec<(u64, u64)>,
        /// Transaction state at the checkpoint. The log restart that follows
        /// drops every earlier commit record, so a reopened database learns
        /// which transactions committed only from here and from what was
        /// logged after.
        committed: Vec<u64>,
        aborted: Vec<u64>,
        next_tx: u64,
        /// LSN of the first byte of the restarted log. Record LSNs are
        /// `lsn_base + file offset`, so they keep growing across restarts and
        /// stay comparable with the LSN stamped on pages flushed earlier.
        lsn_base: u64,
    },
    Clr {
        tx: u64,
        prev_lsn: u64,
        page: u32,
        deltas: Vec<Delta>,
        undo_next: u64,
    },
}

impl WalRecord {
    pub fn tx(&self) -> Option<u64> {
        match self {
            Self::Begin { tx }
            | Self::PageDelta { tx, .. }
            | Self::Commit { tx }
            | Self::Abort { tx }
            | Self::Clr { tx, .. } => Some(*tx),
            Self::Checkpoint { .. } => None,
        }
    }

    pub fn prev_lsn(&self) -> u64 {
        match self {
            Self::PageDelta { prev_lsn, .. } | Self::Clr { prev_lsn, .. } => *prev_lsn,
            _ => 0,
        }
    }
}

pub struct Wal {
    path: Option<PathBuf>,
    file: Option<File>,
    mem: Vec<u8>,
    buf: Vec<u8>,
    /// LSN value of byte 0 of the current log. Zero for a log that was never
    /// restarted; set from the leading checkpoint record on open.
    base: u64,
    pub flushed_lsn: u64,
    pub last_lsn: u64,
    pub sync_commits: bool,
    pub bytes_written: u64,
}

impl Wal {
    pub fn open(path: Option<&Path>, sync_commits: bool) -> Result<Self> {
        let (file, mem) = match path {
            Some(p) => (
                Some(
                    OpenOptions::new()
                        .read(true)
                        .write(true)
                        .create(true)
                        .truncate(false)
                        .open(p)
                        .map_err(|e| KestrelError::io_at("open WAL file", &e))?,
                ),
                Vec::new(),
            ),
            None => (None, Vec::new()),
        };
        let mut wal = Self {
            path: path.map(|p| p.to_path_buf()),
            file,
            mem,
            buf: Vec::new(),
            base: 0,
            flushed_lsn: 0,
            last_lsn: 0,
            sync_commits,
            bytes_written: 0,
        };
        wal.base = wal.leading_checkpoint_base()?;
        wal.last_lsn = wal.base + wal.file_len()?;
        wal.flushed_lsn = wal.last_lsn;
        Ok(wal)
    }

    /// A restarted log starts with its checkpoint record; that record is the
    /// only place the LSN base survives, since the offsets in the file start
    /// over at zero.
    fn leading_checkpoint_base(&mut self) -> Result<u64> {
        if self.file_len()? == 0 {
            return Ok(0);
        }
        let header = self.read_at(0, 8)?;
        let mut b = [0u8; 4];
        b.copy_from_slice(&header[..4]);
        let len = u32::from_be_bytes(b) as u64;
        if len > MAX_RECORD_BYTES {
            return Ok(0);
        }
        let frame = self.read_at(0, 8 + len)?;
        let records = decode_all(&frame)?;
        let Some((_, rec)) = records.first() else {
            return Ok(0);
        };
        Ok(match rec {
            WalRecord::Checkpoint { lsn_base, .. } => *lsn_base,
            _ => 0,
        })
    }

    fn read_at(&mut self, offset: u64, len: u64) -> Result<Vec<u8>> {
        if self.path.is_none() {
            let start = offset as usize;
            let end = (start + len as usize).min(self.mem.len());
            return Ok(self.mem[start..end].to_vec());
        }
        let f = self
            .file
            .as_mut()
            .ok_or_else(|| KestrelError::internal("missing WAL file handle"))?;
        f.seek(SeekFrom::Start(offset))
            .map_err(|e| KestrelError::io_at("seek WAL", &e))?;
        let mut out = vec![0u8; len as usize];
        let mut filled = 0usize;
        while filled < out.len() {
            let n = f
                .read(&mut out[filled..])
                .map_err(|e| KestrelError::io_at("read WAL", &e))?;
            if n == 0 {
                break;
            }
            filled += n;
        }
        out.truncate(filled);
        Ok(out)
    }

    /// Bytes in the current log generation.
    fn file_len(&mut self) -> Result<u64> {
        if self.path.is_none() {
            return Ok(self.mem.len() as u64);
        }
        let f = self
            .file
            .as_mut()
            .ok_or_else(|| KestrelError::internal("missing WAL file handle"))?;
        f.seek(SeekFrom::End(0))
            .map_err(|e| KestrelError::io_at("seek WAL end", &e))
    }

    pub fn append(&mut self, rec: &WalRecord) -> Result<u64> {
        let lsn = self.last_lsn;
        let payload = encode_record(rec);
        let mut frame = Vec::with_capacity(payload.len() + 8);
        frame.extend_from_slice(&(payload.len() as u32).to_be_bytes());
        let mut h = Hasher::new();
        h.update(&payload);
        frame.extend_from_slice(&h.finalize().to_be_bytes());
        frame.extend_from_slice(&payload);
        self.bytes_written += frame.len() as u64;
        self.last_lsn = lsn + frame.len() as u64;
        self.buf.extend_from_slice(&frame);
        Ok(lsn)
    }

    /// Write buffered frames to the OS, fsyncing when `sync_commits` is on.
    /// Returns the number of bytes written.
    pub fn flush(&mut self) -> Result<u64> {
        let n = self.buf.len() as u64;
        if n == 0 {
            return Ok(0);
        }
        if self.path.is_none() {
            self.mem.extend_from_slice(&self.buf);
            self.buf.clear();
            self.flushed_lsn = self.last_lsn;
            return Ok(n);
        }
        let f = self
            .file
            .as_mut()
            .ok_or_else(|| KestrelError::internal("missing WAL file handle"))?;
        f.seek(SeekFrom::End(0))
            .map_err(|e| KestrelError::io_at("seek WAL end", &e))?;
        f.write_all(&self.buf)
            .map_err(|e| KestrelError::io_at("write WAL", &e))?;
        if self.sync_commits {
            f.sync_data()
                .map_err(|e| KestrelError::io_at("fsync WAL", &e))?;
        }
        self.buf.clear();
        self.flushed_lsn = self.last_lsn;
        Ok(n)
    }

    /// WAL rule: pages may only reach disk after the log tail covering them.
    pub fn flush_upto(&mut self, lsn: u64) -> Result<()> {
        if self.flushed_lsn < lsn {
            self.flush()?;
        }
        Ok(())
    }

    /// Length of the file after the last intact record.
    pub fn valid_len(&self, records: &[(u64, WalRecord)]) -> Result<u64> {
        let Some((lsn, rec)) = records.last() else {
            return Ok(self.base);
        };
        Ok(lsn + 8 + encode_record(rec).len() as u64)
    }

    /// LSN one past the last byte of the log.
    pub fn file_length(&mut self) -> Result<u64> {
        Ok(self.base + self.file_len()?)
    }

    /// Drop a torn or corrupt tail so new appends start at `lsn`.
    pub fn truncate(&mut self, lsn: u64) -> Result<()> {
        let offset = lsn.saturating_sub(self.base);
        if let Some(f) = self.file.as_mut() {
            f.set_len(offset)
                .map_err(|e| KestrelError::io_at("truncate WAL", &e))?;
            f.sync_data()
                .map_err(|e| KestrelError::io_at("sync WAL", &e))?;
        } else {
            self.mem.truncate(offset as usize);
        }
        self.buf.clear();
        self.last_lsn = lsn;
        self.flushed_lsn = lsn;
        Ok(())
    }

    /// Bytes logged since the last checkpoint restart. The engine uses this
    /// to decide when to checkpoint so the log cannot grow without bound.
    pub fn bytes_since_checkpoint(&self) -> u64 {
        self.last_lsn - self.base
    }

    /// Replace the log with a fresh one holding only `rec`, which must be a
    /// checkpoint written after every dirty page reached disk. The file
    /// variant writes a sibling file, fsyncs it, and renames it over the old
    /// log, so a crash leaves either the complete old log or the new one.
    pub fn restart(&mut self, state: &super::TxState) -> Result<()> {
        let base = self.last_lsn;
        let payload = encode_record(&WalRecord::Checkpoint {
            active: state.active.clone(),
            committed: state.committed.clone(),
            aborted: state.aborted.clone(),
            next_tx: state.next_tx,
            lsn_base: base,
        });
        let mut frame = Vec::with_capacity(payload.len() + 8);
        frame.extend_from_slice(&(payload.len() as u32).to_be_bytes());
        let mut h = Hasher::new();
        h.update(&payload);
        frame.extend_from_slice(&h.finalize().to_be_bytes());
        frame.extend_from_slice(&payload);
        let len = frame.len() as u64;
        match self.path.as_deref() {
            None => {
                self.mem = frame;
            }
            Some(p) => {
                let mut name = p.as_os_str().to_os_string();
                name.push(".tmp");
                let tmp = PathBuf::from(name);
                let mut f = OpenOptions::new()
                    .write(true)
                    .create(true)
                    .truncate(true)
                    .open(&tmp)
                    .map_err(|e| KestrelError::io_at("open checkpoint WAL", &e))?;
                f.write_all(&frame)
                    .map_err(|e| KestrelError::io_at("write checkpoint WAL", &e))?;
                f.sync_all()
                    .map_err(|e| KestrelError::io_at("fsync checkpoint WAL", &e))?;
                drop(f);
                std::fs::rename(&tmp, p)
                    .map_err(|e| KestrelError::io_at("install checkpoint WAL", &e))?;
                if let Some(dir) = p.parent() {
                    if let Ok(d) = File::open(dir) {
                        let _ = d.sync_all();
                    }
                }
                self.file = Some(
                    OpenOptions::new()
                        .read(true)
                        .write(true)
                        .truncate(false)
                        .open(p)
                        .map_err(|e| KestrelError::io_at("reopen WAL", &e))?,
                );
            }
        }
        self.buf.clear();
        self.base = base;
        self.last_lsn = base + len;
        self.flushed_lsn = self.last_lsn;
        Ok(())
    }

    pub fn read_all(&mut self) -> Result<Vec<(u64, WalRecord)>> {
        let data: Vec<u8> = if self.path.is_none() {
            self.mem.clone()
        } else {
            let f = self
                .file
                .as_mut()
                .ok_or_else(|| KestrelError::internal("missing WAL file handle"))?;
            f.seek(SeekFrom::Start(0))
                .map_err(|e| KestrelError::io_at("seek WAL start", &e))?;
            let mut data = Vec::new();
            f.read_to_end(&mut data)
                .map_err(|e| KestrelError::io_at("read WAL", &e))?;
            data
        };
        let mut records = decode_all(&data)?;
        for (lsn, _) in records.iter_mut() {
            *lsn += self.base;
        }
        Ok(records)
    }
}

pub fn decode_all(data: &[u8]) -> Result<Vec<(u64, WalRecord)>> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    while pos + 8 <= data.len() {
        let len =
            u32::from_be_bytes(data[pos..pos + 4].try_into().map_err(|_| truncated())?) as usize;
        let crc = u32::from_be_bytes(data[pos + 4..pos + 8].try_into().map_err(|_| truncated())?);
        let start = pos + 8;
        let end = start.checked_add(len).ok_or_else(truncated)?;
        if end > data.len() {
            // Torn tail: the process died mid-append. Everything before is
            // still valid, so stop here.
            break;
        }
        let payload = &data[start..end];
        let mut h = Hasher::new();
        h.update(payload);
        if h.finalize() != crc {
            break;
        }
        match decode_record(payload) {
            Ok(rec) => out.push((pos as u64, rec)),
            Err(_) => break,
        }
        pos = end;
    }
    Ok(out)
}

fn truncated() -> KestrelError {
    KestrelError::storage("truncated WAL record")
}

fn encode_record(rec: &WalRecord) -> Vec<u8> {
    let mut out = Vec::new();
    match rec {
        WalRecord::Begin { tx } => {
            out.push(TAG_BEGIN);
            put_u64(&mut out, *tx);
        }
        WalRecord::PageDelta {
            tx,
            prev_lsn,
            page,
            deltas,
        } => {
            out.push(TAG_PAGE_DELTA);
            put_u64(&mut out, *tx);
            put_u64(&mut out, *prev_lsn);
            put_u32(&mut out, *page);
            put_deltas(&mut out, deltas);
        }
        WalRecord::Commit { tx } => {
            out.push(TAG_COMMIT);
            put_u64(&mut out, *tx);
        }
        WalRecord::Abort { tx } => {
            out.push(TAG_ABORT);
            put_u64(&mut out, *tx);
        }
        WalRecord::Checkpoint {
            active,
            committed,
            aborted,
            next_tx,
            lsn_base,
        } => {
            out.push(TAG_CHECKPOINT);
            put_u32(&mut out, active.len() as u32);
            for (tx, lsn) in active {
                put_u64(&mut out, *tx);
                put_u64(&mut out, *lsn);
            }
            put_u32(&mut out, committed.len() as u32);
            for tx in committed {
                put_u64(&mut out, *tx);
            }
            put_u32(&mut out, aborted.len() as u32);
            for tx in aborted {
                put_u64(&mut out, *tx);
            }
            put_u64(&mut out, *next_tx);
            put_u64(&mut out, *lsn_base);
        }
        WalRecord::Clr {
            tx,
            prev_lsn,
            page,
            deltas,
            undo_next,
        } => {
            out.push(TAG_CLR);
            put_u64(&mut out, *tx);
            put_u64(&mut out, *prev_lsn);
            put_u32(&mut out, *page);
            put_u64(&mut out, *undo_next);
            put_deltas(&mut out, deltas);
        }
    }
    out
}

fn put_u32(out: &mut Vec<u8>, v: u32) {
    out.extend_from_slice(&v.to_be_bytes());
}

fn put_u64(out: &mut Vec<u8>, v: u64) {
    out.extend_from_slice(&v.to_be_bytes());
}

fn put_deltas(out: &mut Vec<u8>, deltas: &[Delta]) {
    put_u32(out, deltas.len() as u32);
    for d in deltas {
        out.extend_from_slice(&d.offset.to_be_bytes());
        out.extend_from_slice(&(d.old.len() as u16).to_be_bytes());
        out.extend_from_slice(&(d.new.len() as u16).to_be_bytes());
        out.extend_from_slice(&d.old);
        out.extend_from_slice(&d.new);
    }
}

fn decode_record(payload: &[u8]) -> Result<WalRecord> {
    let mut r = R { payload, pos: 0 };
    match r.u8()? {
        TAG_BEGIN => Ok(WalRecord::Begin { tx: r.u64()? }),
        TAG_PAGE_DELTA => {
            let tx = r.u64()?;
            let prev_lsn = r.u64()?;
            let page = r.u32()?;
            let deltas = r.deltas()?;
            Ok(WalRecord::PageDelta {
                tx,
                prev_lsn,
                page,
                deltas,
            })
        }
        TAG_COMMIT => Ok(WalRecord::Commit { tx: r.u64()? }),
        TAG_ABORT => Ok(WalRecord::Abort { tx: r.u64()? }),
        TAG_CHECKPOINT => {
            let n = r.u32()?;
            let mut active = Vec::new();
            for _ in 0..n {
                active.push((r.u64()?, r.u64()?));
            }
            let n = r.u32()?;
            let mut committed = Vec::new();
            for _ in 0..n {
                committed.push(r.u64()?);
            }
            let n = r.u32()?;
            let mut aborted = Vec::new();
            for _ in 0..n {
                aborted.push(r.u64()?);
            }
            let next_tx = r.u64()?;
            let lsn_base = r.u64()?;
            Ok(WalRecord::Checkpoint {
                active,
                committed,
                aborted,
                next_tx,
                lsn_base,
            })
        }
        TAG_CLR => {
            let tx = r.u64()?;
            let prev_lsn = r.u64()?;
            let page = r.u32()?;
            let undo_next = r.u64()?;
            let deltas = r.deltas()?;
            Ok(WalRecord::Clr {
                tx,
                prev_lsn,
                page,
                deltas,
                undo_next,
            })
        }
        _ => Err(KestrelError::storage("unknown WAL record tag")),
    }
}

struct R<'a> {
    payload: &'a [u8],
    pos: usize,
}

impl<'a> R<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        let end = self.pos.checked_add(n).ok_or_else(truncated)?;
        let s = self.payload.get(self.pos..end).ok_or_else(truncated)?;
        self.pos = end;
        Ok(s)
    }

    fn u8(&mut self) -> Result<u8> {
        Ok(self.take(1)?[0])
    }

    fn u16(&mut self) -> Result<u16> {
        Ok(u16::from_be_bytes(
            self.take(2)?.try_into().map_err(|_| truncated())?,
        ))
    }

    fn u32(&mut self) -> Result<u32> {
        Ok(u32::from_be_bytes(
            self.take(4)?.try_into().map_err(|_| truncated())?,
        ))
    }

    fn u64(&mut self) -> Result<u64> {
        Ok(u64::from_be_bytes(
            self.take(8)?.try_into().map_err(|_| truncated())?,
        ))
    }

    fn deltas(&mut self) -> Result<Vec<Delta>> {
        let n = self.u32()?;
        let mut out = Vec::new();
        for _ in 0..n {
            let offset = self.u16()?;
            let old_len = self.u16()? as usize;
            let new_len = self.u16()? as usize;
            let old = self.take(old_len)?.to_vec();
            let new = self.take(new_len)?.to_vec();
            out.push(Delta { offset, old, new });
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mem_wal() -> Wal {
        Wal::open(None, false).unwrap()
    }

    #[test]
    fn round_trip_records() {
        let mut wal = mem_wal();
        let d = vec![Delta {
            offset: 4,
            old: vec![1, 2],
            new: vec![3, 4, 5],
        }];
        wal.append(&WalRecord::Begin { tx: 1 }).unwrap();
        wal.append(&WalRecord::PageDelta {
            tx: 1,
            prev_lsn: 0,
            page: 3,
            deltas: d.clone(),
        })
        .unwrap();
        wal.append(&WalRecord::Commit { tx: 1 }).unwrap();
        wal.append(&WalRecord::Checkpoint {
            active: vec![(7, 99)],
            committed: vec![1, 2, 5],
            aborted: vec![3],
            next_tx: 8,
            lsn_base: 0,
        })
        .unwrap();
        wal.flush().unwrap();
        let recs = wal.read_all().unwrap();
        assert_eq!(recs.len(), 4);
        match &recs[3].1 {
            WalRecord::Checkpoint {
                active,
                committed,
                aborted,
                next_tx,
                lsn_base,
            } => {
                assert_eq!(active, &vec![(7, 99)]);
                assert_eq!(committed, &vec![1, 2, 5]);
                assert_eq!(aborted, &vec![3]);
                assert_eq!(*next_tx, 8);
                assert_eq!(*lsn_base, 0);
            }
            other => panic!("unexpected {other:?}"),
        }
        match &recs[1].1 {
            WalRecord::PageDelta { deltas, page, .. } => {
                assert_eq!(deltas, &d);
                assert_eq!(*page, 3);
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn torn_tail_ignored() {
        let mut wal = mem_wal();
        wal.append(&WalRecord::Begin { tx: 1 }).unwrap();
        wal.append(&WalRecord::Commit { tx: 1 }).unwrap();
        wal.flush().unwrap();
        let mut data = wal.mem.clone();
        data.extend_from_slice(&[0, 0, 0, 99, 1, 2]);
        let recs = decode_all(&data).unwrap();
        assert_eq!(recs.len(), 2);
    }

    #[test]
    fn corrupt_crc_stops_scan() {
        let mut wal = mem_wal();
        wal.append(&WalRecord::Begin { tx: 1 }).unwrap();
        wal.append(&WalRecord::Commit { tx: 1 }).unwrap();
        wal.flush().unwrap();
        let mut data = wal.mem.clone();
        let len = data.len();
        data[len - 1] ^= 0xFF;
        let recs = decode_all(&data).unwrap();
        assert_eq!(recs.len(), 1);
    }

    #[test]
    fn lsns_are_monotonic_offsets() {
        let mut wal = mem_wal();
        let a = wal.append(&WalRecord::Begin { tx: 1 }).unwrap();
        let b = wal.append(&WalRecord::Commit { tx: 1 }).unwrap();
        assert!(b > a);
    }

    #[test]
    fn file_wal_round_trip() {
        let dir = std::env::temp_dir().join(format!("kestrel-wal-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("t.wal");
        {
            let mut wal = Wal::open(Some(&path), true).unwrap();
            wal.append(&WalRecord::Begin { tx: 5 }).unwrap();
            wal.append(&WalRecord::Commit { tx: 5 }).unwrap();
            wal.flush().unwrap();
        }
        let mut wal = Wal::open(Some(&path), true).unwrap();
        assert_eq!(wal.last_lsn, wal.flushed_lsn);
        let recs = wal.read_all().unwrap();
        assert_eq!(recs.len(), 2);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
