// Copyright (c) 2026 Kristian Raymund A. Espedido
// SPDX-License-Identifier: Apache-2.0

//! Buffer pool with strict LRU eviction, pin counts, page latches, and
//! WAL-rule write-back. A dirty page only reaches disk after the WAL tail
//! covering its page LSN has been flushed.

use std::collections::{HashMap, VecDeque};

use crate::error::{KestrelError, Result};

use super::disk::Pager;
use super::page::Page;
use super::wal::Wal;

pub const LATCH_FREE: u32 = 0;
pub const LATCH_WRITER: u32 = u32::MAX;

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct PoolStats {
    pub hits: u64,
    pub misses: u64,
    pub evictions: u64,
    pub writebacks: u64,
}

impl PoolStats {
    pub fn hit_rate(&self) -> f64 {
        let total = self.hits + self.misses;
        if total == 0 {
            0.0
        } else {
            self.hits as f64 / total as f64
        }
    }
}

pub struct Frame {
    pub page: Page,
    pub pin_count: u32,
    pub dirty: bool,
    /// 0 = free, LATCH_WRITER = write latched, other = shared reader count.
    pub latch: u32,
}

pub type FrameId = usize;

pub struct BufferPool {
    frames: Vec<Frame>,
    map: HashMap<u32, FrameId>,
    lru: VecDeque<FrameId>,
    free: Vec<FrameId>,
    capacity: usize,
    pub stats: PoolStats,
}

impl BufferPool {
    pub fn new(capacity: usize) -> Self {
        Self {
            frames: Vec::with_capacity(capacity),
            map: HashMap::new(),
            lru: VecDeque::with_capacity(capacity),
            free: Vec::new(),
            capacity: capacity.max(2),
            stats: PoolStats::default(),
        }
    }

    /// Forget a page without writing it back. Used when a page is freed or
    /// reallocated at the pager level so stale frame contents can never be
    /// mistaken for the page's new life.
    pub fn discard(&mut self, page_id: u32) {
        if let Some(fid) = self.map.remove(&page_id) {
            self.lru.retain(|&f| f != fid);
            self.frames[fid].dirty = false;
            self.frames[fid].pin_count = 0;
            self.frames[fid].latch = LATCH_FREE;
            self.free.push(fid);
        }
    }

    pub fn capacity(&self) -> usize {
        self.capacity
    }

    fn touch(&mut self, fid: FrameId) {
        if let Some(pos) = self.lru.iter().position(|&f| f == fid) {
            self.lru.remove(pos);
        }
        self.lru.push_back(fid);
    }

    fn latch(&mut self, fid: FrameId, write: bool) -> Result<()> {
        let frame = &mut self.frames[fid];
        if write {
            if frame.latch != LATCH_FREE {
                return Err(KestrelError::storage(format!(
                    "page {} is latched",
                    frame.page.id()
                )));
            }
            frame.latch = LATCH_WRITER;
        } else {
            if frame.latch == LATCH_WRITER {
                return Err(KestrelError::storage(format!(
                    "page {} is write latched",
                    frame.page.id()
                )));
            }
            frame.latch += 1;
        }
        Ok(())
    }

    pub fn unlatch(&mut self, fid: FrameId) {
        let frame = &mut self.frames[fid];
        if frame.latch == LATCH_WRITER {
            frame.latch = LATCH_FREE;
        } else if frame.latch > 0 {
            frame.latch -= 1;
        }
    }

    /// Pin a page with the requested latch mode. Loading may evict an
    /// unpinned victim; eviction writes dirty pages back under the WAL rule.
    pub fn get(
        &mut self,
        pager: &mut Pager,
        wal: &mut Wal,
        page_id: u32,
        write: bool,
    ) -> Result<FrameId> {
        if let Some(&fid) = self.map.get(&page_id) {
            self.stats.hits += 1;
            self.touch(fid);
            self.latch(fid, write)?;
            self.frames[fid].pin_count += 1;
            return Ok(fid);
        }
        self.stats.misses += 1;
        let fid = if let Some(fid) = self.free.pop() {
            fid
        } else if self.frames.len() < self.capacity {
            self.frames.push(Frame {
                page: Page::zeroed(page_id),
                pin_count: 0,
                dirty: false,
                latch: LATCH_FREE,
            });
            self.frames.len() - 1
        } else {
            let victim = self
                .lru
                .iter()
                .copied()
                .find(|&f| self.frames[f].pin_count == 0 && self.frames[f].latch == LATCH_FREE)
                .ok_or_else(|| {
                    KestrelError::storage("buffer pool exhausted: every frame is pinned")
                })?;
            self.evict(pager, wal, victim)?;
            self.stats.evictions += 1;
            self.map.remove(&self.frames[victim].page.id());
            victim
        };
        let loaded = if page_id == 0 || page_id < pager.page_count {
            pager.read_page(page_id)?
        } else {
            Page::zeroed(page_id)
        };
        let frame = &mut self.frames[fid];
        frame.page = loaded;
        frame.pin_count = 1;
        frame.dirty = false;
        frame.latch = LATCH_FREE;
        self.map.insert(page_id, fid);
        self.latch(fid, write)?;
        self.touch(fid);
        Ok(fid)
    }

    fn evict(&mut self, pager: &mut Pager, wal: &mut Wal, fid: FrameId) -> Result<()> {
        let frame = &self.frames[fid];
        if frame.dirty {
            wal.flush_upto(frame.page.lsn())?;
            let page = frame.page.clone();
            pager.write_page(&page)?;
            self.frames[fid].dirty = false;
            self.stats.writebacks += 1;
        }
        let stale = self.frames[fid].page.id();
        self.lru.retain(|&f| f != fid);
        self.map.remove(&stale);
        Ok(())
    }

    pub fn unpin(&mut self, fid: FrameId) -> Result<()> {
        let frame = &mut self.frames[fid];
        if frame.pin_count == 0 {
            return Err(KestrelError::storage("unpin of an unpinned page"));
        }
        frame.pin_count -= 1;
        Ok(())
    }

    pub fn page(&self, fid: FrameId) -> &Page {
        &self.frames[fid].page
    }

    pub fn page_mut(&mut self, fid: FrameId) -> &mut Page {
        &mut self.frames[fid].page
    }

    pub fn mark_dirty(&mut self, fid: FrameId) {
        self.frames[fid].dirty = true;
    }

    /// Flush every dirty page. Used by checkpoints and clean shutdown.
    pub fn flush_all(&mut self, pager: &mut Pager, wal: &mut Wal) -> Result<usize> {
        let fids: Vec<FrameId> = (0..self.frames.len())
            .filter(|&f| self.frames[f].dirty)
            .collect();
        for fid in &fids {
            let frame = &self.frames[*fid];
            wal.flush_upto(frame.page.lsn())?;
            let page = frame.page.clone();
            pager.write_page(&page)?;
            self.frames[*fid].dirty = false;
        }
        pager.sync()?;
        Ok(fids.len())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn setup(capacity: usize) -> (Pager, Wal, BufferPool) {
        (
            Pager::open(None).unwrap(),
            Wal::open(None, false).unwrap(),
            BufferPool::new(capacity),
        )
    }

    #[test]
    fn pin_prevents_eviction() {
        let (mut pager, mut wal, mut pool) = setup(3);
        for _ in 0..4 {
            pager.alloc_page().unwrap();
        }
        let a = pool.get(&mut pager, &mut wal, 1, true).unwrap();
        let b = pool.get(&mut pager, &mut wal, 2, true).unwrap();
        let c = pool.get(&mut pager, &mut wal, 3, true).unwrap();
        // All three frames are pinned, so a fourth pin must fail.
        assert!(pool.get(&mut pager, &mut wal, 4, true).is_err());
        pool.unlatch(a);
        pool.unpin(a).unwrap();
        assert!(pool.get(&mut pager, &mut wal, 4, true).is_ok());
        pool.unlatch(b);
        pool.unpin(b).unwrap();
        pool.unlatch(c);
        pool.unpin(c).unwrap();
    }

    #[test]
    fn lru_eviction_order() {
        let (mut pager, mut wal, mut pool) = setup(2);
        for _ in 0..3 {
            pager.alloc_page().unwrap();
        }
        let a = pool.get(&mut pager, &mut wal, 1, false).unwrap();
        let b = pool.get(&mut pager, &mut wal, 2, false).unwrap();
        pool.unlatch(a);
        pool.unpin(a).unwrap();
        pool.unlatch(b);
        pool.unpin(b).unwrap();
        // Touch page 1 again so page 2 becomes the LRU victim.
        let a2 = pool.get(&mut pager, &mut wal, 1, false).unwrap();
        pool.unlatch(a2);
        pool.unpin(a2).unwrap();
        let _c = pool.get(&mut pager, &mut wal, 3, false).unwrap();
        assert_eq!(pool.stats.evictions, 1);
        assert!(pool.map.contains_key(&1));
        assert!(!pool.map.contains_key(&2));
    }

    #[test]
    fn write_latch_conflicts() {
        let (mut pager, mut wal, mut pool) = setup(2);
        pager.alloc_page().unwrap();
        let a = pool.get(&mut pager, &mut wal, 1, true).unwrap();
        assert!(pool.get(&mut pager, &mut wal, 1, false).is_err());
        pool.unlatch(a);
        let b = pool.get(&mut pager, &mut wal, 1, false).unwrap();
        assert!(pool.get(&mut pager, &mut wal, 1, true).is_err());
        pool.unlatch(b);
        pool.unpin(a).unwrap();
        pool.unpin(b).unwrap();
    }

    #[test]
    fn dirty_page_written_back_on_eviction() {
        let (mut pager, mut wal, mut pool) = setup(2);
        for _ in 0..3 {
            pager.alloc_page().unwrap();
        }
        let a = pool.get(&mut pager, &mut wal, 1, true).unwrap();
        pool.page_mut(a).body_mut()[0] = 42;
        pool.page_mut(a).recompute_crc();
        pool.mark_dirty(a);
        pool.unlatch(a);
        pool.unpin(a).unwrap();
        let b = pool.get(&mut pager, &mut wal, 2, true).unwrap();
        pool.unlatch(b);
        pool.unpin(b).unwrap();
        let c = pool.get(&mut pager, &mut wal, 3, true).unwrap();
        pool.unlatch(c);
        pool.unpin(c).unwrap();
        assert_eq!(pool.stats.writebacks, 1);
        let page = pager.read_page(1).unwrap();
        assert_eq!(page.body()[0], 42);
        assert!(page.verify());
    }

    #[test]
    fn hit_rate_counter() {
        let (mut pager, mut wal, mut pool) = setup(4);
        pager.alloc_page().unwrap();
        for _ in 0..3 {
            let f = pool.get(&mut pager, &mut wal, 1, false).unwrap();
            pool.unlatch(f);
            pool.unpin(f).unwrap();
        }
        assert!((pool.stats.hit_rate() - 2.0 / 3.0).abs() < 1e-9);
    }
}
