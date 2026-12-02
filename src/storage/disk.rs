// Copyright (c) 2026 Kristian Raymund A. Espedido
// SPDX-License-Identifier: Apache-2.0

//! Pager: page allocation over the database file plus the file header.
//!
//! Page 0 is the file header. Its body stores a magic string, the page
//! count, the head of the free page list, and the head of the catalog page
//! chain. Freelist pages keep the next pointer in the first body bytes.

use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use crate::error::{KestrelError, Result};

use super::page::{body_put_u32, body_u32, Page, PAGE_SIZE};

const MAGIC: &[u8; 8] = b"KSTRLDB1";
const OFF_PAGE_COUNT: usize = 8;
const OFF_FREE_HEAD: usize = 12;
const OFF_CATALOG_HEAD: usize = 16;

pub struct Pager {
    path: Option<PathBuf>,
    file: Option<File>,
    mem: Vec<Page>,
    pub page_count: u32,
    pub free_head: u32,
    pub catalog_head: u32,
}

impl Pager {
    pub fn open(path: Option<&Path>) -> Result<Self> {
        match path {
            None => Ok(Self {
                path: None,
                file: None,
                mem: vec![Page::zeroed(0)],
                page_count: 1,
                free_head: 0,
                catalog_head: 0,
            }),
            Some(p) => Self::open_file(p),
        }
    }

    fn open_file(p: &Path) -> Result<Self> {
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(p)
            .map_err(|e| KestrelError::io_at("open database file", &e))?;
        let len = file
            .metadata()
            .map_err(|e| KestrelError::io_at("stat database file", &e))?
            .len();
        if len == 0 {
            let mut header = Page::zeroed(0);
            header.body_mut()[..8].copy_from_slice(MAGIC);
            header.recompute_crc();
            file.write_all(&header.data)
                .map_err(|e| KestrelError::io_at("write file header", &e))?;
            file.sync_all()
                .map_err(|e| KestrelError::io_at("sync file header", &e))?;
            return Ok(Self {
                path: Some(p.to_path_buf()),
                file: Some(file),
                mem: Vec::new(),
                page_count: 1,
                free_head: 0,
                catalog_head: 0,
            });
        }
        if len % PAGE_SIZE as u64 != 0 {
            return Err(KestrelError::storage(format!(
                "database file size {len} is not a multiple of the page size"
            )));
        }
        let mut raw = [0u8; PAGE_SIZE];
        file.seek(SeekFrom::Start(0))
            .map_err(|e| KestrelError::io_at("seek file header", &e))?;
        file.read_exact(&mut raw)
            .map_err(|e| KestrelError::io_at("read file header", &e))?;
        let header = Page::from_bytes(raw);
        if !header.verify() || &header.body()[..8] != MAGIC {
            return Err(KestrelError::storage(
                "file header checksum or magic mismatch; not a Kestrel database",
            ));
        }
        let body = header.body();
        Ok(Self {
            path: Some(p.to_path_buf()),
            file: Some(file),
            mem: Vec::new(),
            page_count: body_u32(body, OFF_PAGE_COUNT),
            free_head: body_u32(body, OFF_FREE_HEAD),
            catalog_head: body_u32(body, OFF_CATALOG_HEAD),
        })
    }

    pub fn is_memory(&self) -> bool {
        self.path.is_none()
    }

    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    pub fn read_page(&mut self, id: u32) -> Result<Page> {
        if id == 0 || id >= self.page_count {
            return Err(KestrelError::storage(format!(
                "page {id} out of range (page_count={})",
                self.page_count
            )));
        }
        if self.path.is_none() {
            return Ok(self.mem[id as usize].clone());
        }
        let file = self
            .file
            .as_mut()
            .ok_or_else(|| KestrelError::internal("missing database file handle"))?;
        let mut raw = [0u8; PAGE_SIZE];
        file.seek(SeekFrom::Start(id as u64 * PAGE_SIZE as u64))
            .map_err(|e| KestrelError::io_at("seek page", &e))?;
        file.read_exact(&mut raw)
            .map_err(|e| KestrelError::io_at("read page", &e))?;
        let page = Page::from_bytes(raw);
        if !page.verify() {
            return Err(KestrelError::storage(format!(
                "page {id} failed its checksum"
            )));
        }
        if page.id() != id {
            return Err(KestrelError::storage(format!(
                "page {id} contains id {}",
                page.id()
            )));
        }
        Ok(page)
    }

    pub fn write_page(&mut self, page: &Page) -> Result<()> {
        let id = page.id();
        if id >= self.page_count {
            return Err(KestrelError::storage(format!(
                "cannot write page {id} beyond page_count={}",
                self.page_count
            )));
        }
        if self.path.is_none() {
            while self.mem.len() <= id as usize {
                let nid = self.mem.len() as u32;
                self.mem.push(Page::zeroed(nid));
            }
            self.mem[id as usize] = page.clone();
            return Ok(());
        }
        let file = self
            .file
            .as_mut()
            .ok_or_else(|| KestrelError::internal("missing database file handle"))?;
        file.seek(SeekFrom::Start(id as u64 * PAGE_SIZE as u64))
            .map_err(|e| KestrelError::io_at("seek page", &e))?;
        file.write_all(&page.data)
            .map_err(|e| KestrelError::io_at("write page", &e))?;
        Ok(())
    }

    pub fn sync(&mut self) -> Result<()> {
        if let Some(f) = self.file.as_mut() {
            f.sync_data()
                .map_err(|e| KestrelError::io_at("sync database file", &e))?;
        }
        Ok(())
    }

    pub fn alloc_page(&mut self) -> Result<u32> {
        let id = if self.free_head != 0 {
            let id = self.free_head;
            let page = self.read_page(id)?;
            self.free_head = body_u32(page.body(), 0);
            id
        } else {
            let id = self.page_count;
            self.page_count += 1;
            id
        };
        let page = Page::zeroed(id);
        self.write_page(&page)?;
        self.persist_header()?;
        Ok(id)
    }

    pub fn free_page(&mut self, id: u32) -> Result<()> {
        let mut page = Page::zeroed(id);
        body_put_u32(page.body_mut(), 0, self.free_head);
        page.recompute_crc();
        self.write_page(&page)?;
        self.free_head = id;
        self.persist_header()
    }

    pub fn set_catalog_head(&mut self, head: u32) -> Result<()> {
        self.catalog_head = head;
        self.persist_header()
    }

    pub fn persist_header(&mut self) -> Result<()> {
        let mut header = Page::zeroed(0);
        header.body_mut()[..8].copy_from_slice(MAGIC);
        body_put_u32(header.body_mut(), OFF_PAGE_COUNT, self.page_count);
        body_put_u32(header.body_mut(), OFF_FREE_HEAD, self.free_head);
        body_put_u32(header.body_mut(), OFF_CATALOG_HEAD, self.catalog_head);
        header.recompute_crc();
        if self.path.is_none() {
            self.mem[0] = header;
            return Ok(());
        }
        let file = self
            .file
            .as_mut()
            .ok_or_else(|| KestrelError::internal("missing database file handle"))?;
        file.seek(SeekFrom::Start(0))
            .map_err(|e| KestrelError::io_at("seek file header", &e))?;
        file.write_all(&header.data)
            .map_err(|e| KestrelError::io_at("write file header", &e))?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn alloc_and_free_in_memory() {
        let mut p = Pager::open(None).unwrap();
        let a = p.alloc_page().unwrap();
        let b = p.alloc_page().unwrap();
        assert_eq!((a, b), (1, 2));
        p.free_page(a).unwrap();
        let c = p.alloc_page().unwrap();
        assert_eq!(c, a);
        let d = p.alloc_page().unwrap();
        assert_eq!(d, 3);
    }

    #[test]
    fn persistence_round_trip() {
        let dir = std::env::temp_dir().join(format!("kestrel-pager-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("t.kdb");
        let mut p = Pager::open(Some(&path)).unwrap();
        let id = p.alloc_page().unwrap();
        let mut page = p.read_page(id).unwrap();
        page.body_mut()[3] = 9;
        page.recompute_crc();
        p.write_page(&page).unwrap();
        p.set_catalog_head(id).unwrap();
        drop(p);
        let mut p2 = Pager::open(Some(&path)).unwrap();
        assert_eq!(p2.page_count, 2);
        assert_eq!(p2.catalog_head, id);
        assert_eq!(p2.read_page(id).unwrap().body()[3], 9);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn corrupt_file_rejected() {
        let dir = std::env::temp_dir().join(format!("kestrel-corrupt-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("t.kdb");
        drop(Pager::open(Some(&path)).unwrap());
        let mut f = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
        use std::io::{Seek, SeekFrom, Write};
        f.seek(SeekFrom::Start(20)).unwrap();
        f.write_all(&[1, 2, 3]).unwrap();
        drop(f);
        assert!(Pager::open(Some(&path)).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
