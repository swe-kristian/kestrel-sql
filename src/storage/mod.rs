// Copyright (c) 2026 Kristian Raymund A. Espedido
// SPDX-License-Identifier: Apache-2.0

//! Storage layer: pager, buffer pool, WAL, delta-driven page edits, and
//! crash recovery (redo from the last checkpoint; MVCC visibility makes
//! uncommitted work invisible without a physical undo pass).

pub mod btree;
pub mod buffer;
pub mod disk;
pub mod heap;
pub mod page;
pub mod wal;

use std::collections::{HashMap, HashSet};

use crate::error::{KestrelError, Result};

use self::buffer::{BufferPool, FrameId};
use self::disk::Pager;
use self::page::{body_u32, Page, PAGE_SIZE};
use self::wal::{Delta, Wal, WalRecord};

pub struct Storage {
    pub pager: Pager,
    pub pool: BufferPool,
    pub wal: Wal,
    /// Last LSN each transaction appended, so PageDelta records can chain a
    /// transaction's own undo records through prev_lsn.
    pub tx_lsn: HashMap<u64, u64>,
    pub current_tx: Option<u64>,
    /// Test hook: skip the clean shutdown flush to simulate a crash.
    pub crash_on_drop: bool,
}

impl Storage {
    pub fn open(path: Option<&std::path::Path>, frames: usize, sync_commits: bool) -> Result<Self> {
        let wal_path = path.map(|p| {
            let mut s = p.as_os_str().to_os_string();
            s.push(".wal");
            std::path::PathBuf::from(s)
        });
        Ok(Self {
            pager: Pager::open(path)?,
            pool: BufferPool::new(frames),
            wal: Wal::open(wal_path.as_deref(), sync_commits)?,
            tx_lsn: HashMap::new(),
            current_tx: None,
            crash_on_drop: false,
        })
    }

    pub fn pin_read(&mut self, page: u32) -> Result<FrameId> {
        let Storage {
            ref mut pager,
            ref mut pool,
            ref mut wal,
            ..
        } = *self;
        pool.get(pager, wal, page, false)
    }

    pub fn pin_write(&mut self, page: u32) -> Result<FrameId> {
        let Storage {
            ref mut pager,
            ref mut pool,
            ref mut wal,
            ..
        } = *self;
        pool.get(pager, wal, page, true)
    }

    pub fn page(&self, fid: FrameId) -> &Page {
        self.pool.page(fid)
    }

    pub fn body(&self, fid: FrameId) -> &[u8] {
        self.pool.page(fid).body()
    }

    pub fn unpin(&mut self, fid: FrameId) -> Result<()> {
        self.pool.unlatch(fid);
        self.pool.unpin(fid)
    }

    /// Mutate one page under a write latch. The closure receives an editor
    /// whose writes are captured as deltas and logged as one WAL record.
    pub fn edit<F>(&mut self, page_id: u32, f: F) -> Result<u64>
    where
        F: FnOnce(&mut PageEditor) -> Result<()>,
    {
        let fid = self.pin_write(page_id)?;
        let result = self.edit_pinned(fid, f);
        self.pool.unlatch(fid);
        self.pool.unpin(fid)?;
        result
    }

    pub fn edit_pinned<F>(&mut self, fid: FrameId, f: F) -> Result<u64>
    where
        F: FnOnce(&mut PageEditor) -> Result<()>,
    {
        let page = self.pool.page_mut(fid);
        let mut editor = PageEditor {
            page,
            deltas: Vec::new(),
        };
        f(&mut editor)?;
        let page_id = editor.page.id();
        let page = editor.page;
        page.recompute_crc();
        let lsn = if editor.deltas.is_empty() {
            page.lsn()
        } else {
            let tx = self.current_tx.unwrap_or(0);
            let prev = self.tx_lsn.get(&tx).copied().unwrap_or(0);
            let lsn = self
                .wal
                .append(&WalRecord::PageDelta {
                    tx,
                    prev_lsn: prev,
                    page: page_id,
                    deltas: editor.deltas,
                })
                .map_err(|e| KestrelError::storage(format!("WAL append failed: {e}")))?;
            page.set_lsn(lsn);
            page.recompute_crc();
            self.tx_lsn.insert(tx, lsn);
            lsn
        };
        self.pool.mark_dirty(fid);
        Ok(lsn)
    }

    pub fn alloc_page(&mut self) -> Result<u32> {
        let id = self.pager.alloc_page()?;
        self.pool.discard(id);
        Ok(id)
    }

    pub fn free_page(&mut self, page: u32) -> Result<()> {
        self.wal.flush()?;
        self.pool.discard(page);
        self.pager.free_page(page)
    }

    pub fn flush_wal(&mut self) -> Result<()> {
        self.wal.flush()?;
        Ok(())
    }

    /// Checkpoint: write all dirty pages back, then restart the log so it
    /// holds only the checkpoint record. The WAL is flushed before each page
    /// reaches disk, which the buffer pool enforces, so nothing logged before
    /// the checkpoint is needed again.
    pub fn checkpoint(&mut self, state: TxState) -> Result<usize> {
        let n = {
            let Storage {
                ref mut pager,
                ref mut pool,
                ref mut wal,
                ..
            } = *self;
            pool.flush_all(pager, wal)?
        };
        self.wal.restart(&state)?;
        Ok(n)
    }

    pub fn wal_bytes_since_checkpoint(&self) -> u64 {
        self.wal.bytes_since_checkpoint()
    }

    pub fn stats_snapshot(&self) -> buffer::PoolStats {
        self.pool.stats
    }
}

impl Drop for Storage {
    fn drop(&mut self) {
        if self.crash_on_drop {
            return;
        }
        let Storage {
            ref mut pager,
            ref mut pool,
            ref mut wal,
            ..
        } = *self;
        let _ = pool.flush_all(pager, wal);
        let _ = wal.flush();
    }
}

/// Outcome of crash recovery.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Recovery {
    pub committed: HashSet<u64>,
    pub aborted: HashSet<u64>,
    pub next_tx: u64,
    pub redone_records: usize,
    pub replayed_pages: usize,
    pub torn_tail_bytes: u64,
    pub checkpoint_found: bool,
}

/// Transaction state a checkpoint record carries. The log restart drops every
/// earlier commit record, so this is what lets a reopened database tell
/// committed versions from lost ones.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct TxState {
    pub active: Vec<(u64, u64)>,
    pub committed: Vec<u64>,
    pub aborted: Vec<u64>,
    pub next_tx: u64,
}

/// ARIES-style redo: replay every page delta logged after the last checkpoint
/// whose LSN is newer than the page's LSN, then truncate a torn WAL tail.
/// Transactions without a commit record stay uncommitted, so MVCC visibility
/// hides their rows without a physical undo pass; their index entries become
/// garbage that visibility checks skip.
pub fn recover(storage: &mut Storage) -> Result<Recovery> {
    let records = storage.wal.read_all()?;
    let mut info = Recovery::default();
    let mut checkpoint_at = None;
    for (i, (_, rec)) in records.iter().enumerate() {
        match rec {
            WalRecord::Begin { tx } => info.next_tx = info.next_tx.max(tx + 1),
            WalRecord::PageDelta { tx, .. } | WalRecord::Clr { tx, .. } => {
                info.next_tx = info.next_tx.max(tx + 1);
            }
            WalRecord::Commit { tx } => {
                info.committed.insert(*tx);
                info.next_tx = info.next_tx.max(tx + 1);
            }
            WalRecord::Abort { tx } => {
                info.aborted.insert(*tx);
            }
            WalRecord::Checkpoint {
                committed,
                aborted,
                next_tx,
                ..
            } => {
                checkpoint_at = Some(i);
                info.committed.extend(committed);
                info.aborted.extend(aborted);
                info.next_tx = info.next_tx.max(*next_tx);
            }
        }
    }
    info.checkpoint_found = checkpoint_at.is_some();
    let start = checkpoint_at.map(|i| i + 1).unwrap_or(0);
    let mut free_pages = HashSet::new();
    let mut cur = storage.pager.free_head;
    while cur != 0 && free_pages.insert(cur) {
        let page = storage.pager.read_page(cur)?;
        cur = body_u32(page.body(), 0);
    }
    let mut max_page = storage.pager.page_count.saturating_sub(1);
    let mut touched: Vec<(u32, Vec<Delta>, u64)> = Vec::new();
    for (lsn, rec) in &records[start..] {
        let (page, deltas) = match rec {
            WalRecord::PageDelta { page, deltas, .. } | WalRecord::Clr { page, deltas, .. } => {
                (*page, deltas)
            }
            _ => continue,
        };
        info.redone_records += 1;
        max_page = max_page.max(page);
        if free_pages.contains(&page) {
            continue;
        }
        match touched.last_mut() {
            Some(last) if last.0 == page => last.1.extend_from_slice(deltas),
            _ => touched.push((page, deltas.clone(), *lsn)),
        }
    }
    if max_page >= storage.pager.page_count {
        storage.pager.page_count = max_page + 1;
    }
    for (page_id, deltas, lsn) in touched {
        let mut page = match storage.pager.read_page(page_id) {
            Ok(p) => p,
            Err(_) => Page::zeroed(page_id),
        };
        // A never-logged page also carries LSN 0, so the first record of a
        // fresh log (LSN 0) must still be applied. Re-applying a record is
        // idempotent: deltas set fixed byte ranges.
        if lsn != 0 && page.lsn() >= lsn {
            continue;
        }
        for d in &deltas {
            let off = d.offset as usize;
            let end = off + d.new.len();
            if end <= page.body().len() {
                page.body_mut()[off..end].copy_from_slice(&d.new);
            }
        }
        page.set_lsn(lsn);
        page.recompute_crc();
        storage.pager.write_page(&page)?;
        info.replayed_pages += 1;
    }
    storage.pager.persist_header()?;
    let valid_end = storage.wal.valid_len(&records)?;
    let file_len = storage.wal.file_length()?;
    if valid_end < file_len {
        storage.wal.truncate(valid_end)?;
        info.torn_tail_bytes = file_len - valid_end;
    }
    Ok(info)
}

/// Captures deltas while applying them to the in-memory page.
pub struct PageEditor<'a> {
    page: &'a mut Page,
    deltas: Vec<Delta>,
}

impl PageEditor<'_> {
    pub fn get(&self, off: usize) -> &[u8] {
        &self.page.body()[off..]
    }

    pub fn get_u16(&self, off: usize) -> u16 {
        crate::storage::page::body_u16(self.page.body(), off)
    }

    pub fn get_u32(&self, off: usize) -> u32 {
        body_u32(self.page.body(), off)
    }

    pub fn put(&mut self, off: usize, bytes: &[u8]) {
        let end = off + bytes.len();
        if end > PAGE_SIZE - crate::storage::page::PAGE_HEADER {
            return;
        }
        let old = &self.page.body()[off..end];
        if old == bytes {
            return;
        }
        // B+tree nodes are rewritten as one region, so a whole-region delta
        // would log up to 8 KB per insert. Only the bytes that differ are
        // logged; recovery applies `new` at `offset` and gets the same page.
        let prefix = old.iter().zip(bytes).take_while(|(a, b)| a == b).count();
        let suffix = old[prefix..]
            .iter()
            .rev()
            .zip(bytes[prefix..].iter().rev())
            .take_while(|(a, b)| a == b)
            .count();
        let stop = bytes.len() - suffix;
        let delta_old = old[prefix..stop].to_vec();
        self.page.body_mut()[off..end].copy_from_slice(bytes);
        self.deltas.push(Delta {
            offset: (off + prefix) as u16,
            old: delta_old,
            new: bytes[prefix..stop].to_vec(),
        });
    }

    pub fn put_u16(&mut self, off: usize, v: u16) {
        self.put(off, &v.to_be_bytes());
    }

    pub fn put_u32(&mut self, off: usize, v: u32) {
        self.put(off, &v.to_be_bytes());
    }

    pub fn put_u64(&mut self, off: usize, v: u64) {
        self.put(off, &v.to_be_bytes());
    }

    pub fn raw(&self) -> &Page {
        self.page
    }
}

/// Read a linked page chain written by `write_blob`.
pub fn read_blob(storage: &mut Storage, head: u32) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    let mut cur = head;
    let mut visited = 0usize;
    while cur != 0 {
        visited += 1;
        if visited > 100_000 {
            return Err(KestrelError::storage("blob page chain is cyclic"));
        }
        let fid = storage.pin_read(cur)?;
        let next = body_u32(storage.body(fid), 0);
        let len = crate::storage::page::body_u16(storage.body(fid), 4) as usize;
        let chunk = storage.body(fid)[6..6 + len].to_vec();
        storage.unpin(fid)?;
        out.extend_from_slice(&chunk);
        cur = next;
    }
    Ok(out)
}

/// Write a blob as a fresh page chain and return its head. The caller must
/// point the catalog at the new head before freeing the old chain so a crash
/// between the two steps leaves the previous catalog readable.
pub fn write_blob(storage: &mut Storage, bytes: &[u8]) -> Result<u32> {
    const CHUNK: usize = crate::storage::page::BODY_SIZE - 6;
    let mut chunks: Vec<&[u8]> = Vec::new();
    if bytes.is_empty() {
        chunks.push(&[]);
    } else {
        let mut rest = bytes;
        while !rest.is_empty() {
            let n = rest.len().min(CHUNK);
            chunks.push(&rest[..n]);
            rest = &rest[n..];
        }
    }
    let mut next_head = 0u32;
    for chunk in chunks.iter().rev() {
        let page_id = storage.alloc_page()?;
        let chunk = chunk.to_vec();
        storage.edit(page_id, |ed| {
            ed.put_u32(0, next_head);
            ed.put_u16(4, chunk.len() as u16);
            ed.put(6, &chunk);
            Ok(())
        })?;
        next_head = page_id;
    }
    Ok(next_head)
}

/// Release the pages of a blob chain that is no longer referenced.
pub fn free_blob(storage: &mut Storage, head: u32) -> Result<()> {
    let mut pages = Vec::new();
    let mut cur = head;
    while cur != 0 {
        pages.push(cur);
        let fid = storage.pin_read(cur)?;
        let next = body_u32(storage.body(fid), 0);
        storage.unpin(fid)?;
        cur = next;
    }
    storage.flush_wal()?;
    for p in pages {
        storage.free_page(p)?;
    }
    Ok(())
}

pub fn set_catalog_head(storage: &mut Storage, head: u32) -> Result<()> {
    storage.wal.flush()?;
    storage.pager.set_catalog_head(head)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn page_deltas_log_only_changed_bytes() {
        let mut page = Page::zeroed(9);
        let big = vec![7u8; 3000];
        let deltas = {
            let mut editor = PageEditor {
                page: &mut page,
                deltas: Vec::new(),
            };
            editor.put(100, &big);
            editor.deltas
        };
        assert_eq!(deltas.len(), 1);
        assert_eq!(deltas[0].offset, 100);
        assert_eq!(deltas[0].old.len(), 3000);
        let deltas = {
            let mut editor = PageEditor {
                page: &mut page,
                deltas: Vec::new(),
            };
            let mut next = big.clone();
            next.push(9);
            editor.put(100, &next);
            editor.put(50, &[0u8; 8]);
            editor.deltas
        };
        assert_eq!(deltas.len(), 1, "unchanged writes log nothing");
        assert_eq!(deltas[0].offset, 100 + 3000);
        assert_eq!(deltas[0].old, vec![0], "only the byte that changes");
        assert_eq!(deltas[0].new, vec![9]);
    }

    #[test]
    fn checkpoint_restart_keeps_only_the_checkpoint_record() {
        let dir = std::env::temp_dir().join(format!("kestrel-ckp-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("d.kdb");
        let wal_path = dir.join("d.kdb.wal");
        let mut storage = Storage::open(Some(&path), 8, true).unwrap();
        let page = storage.alloc_page().unwrap();
        storage
            .edit(page, |ed| {
                ed.put(0, &[1, 2, 3]);
                Ok(())
            })
            .unwrap();
        for i in 0..10u8 {
            storage
                .edit(page, |ed| {
                    ed.put(20, &[i]);
                    Ok(())
                })
                .unwrap();
        }
        let logged = storage.wal_bytes_since_checkpoint();
        assert!(logged > 300, "ten edits log more than 300 bytes: {logged}");
        let flushed = storage
            .checkpoint(TxState {
                committed: vec![1, 2],
                next_tx: 3,
                ..TxState::default()
            })
            .unwrap();
        assert!(flushed >= 1, "the edited page reached disk");
        let after = std::fs::metadata(&wal_path).unwrap().len();
        assert!(
            after < logged && after < 100,
            "log restarted: {after} bytes"
        );
        drop(storage);
        let mut storage = Storage::open(Some(&path), 8, true).unwrap();
        let records = storage.wal.read_all().unwrap();
        assert_eq!(records.len(), 1, "only the checkpoint record survives");
        assert!(matches!(records[0].1, WalRecord::Checkpoint { .. }));
        match &records[0].1 {
            WalRecord::Checkpoint { lsn_base, .. } => assert!(*lsn_base > 0),
            _ => unreachable!(),
        }
        assert!(records[0].0 > 0, "LSNs keep counting across the restart");
        assert_eq!(std::fs::metadata(&wal_path).unwrap().len(), after);
        let info = recover(&mut storage).unwrap();
        assert_eq!(info.committed, [1u64, 2].into_iter().collect());
        assert_eq!(info.next_tx, 3);
        assert_eq!(info.redone_records, 0);
        storage
            .edit(3, |ed| {
                ed.put(0, &[9]);
                Ok(())
            })
            .unwrap();
        let lsn = storage.wal.append(&WalRecord::Commit { tx: 3 }).unwrap();
        assert!(lsn > records[0].0, "appends continue above the base");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
