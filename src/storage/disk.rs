//! On-disk page storage.
//!
//! Each size class gets its own file (`class_0.slab`, `class_1.slab`, ...);
//! a page lives at byte offset `index * page_size` in its class's file. This
//! keeps variable-size pages trivially addressable without an extent map.
//!
//! Allocation state (next index + free list) is currently in-memory only and
//! rebuilt as "everything below file length is live" on reopen; persisting
//! the free list belongs to the WAL/checkpoint milestone.

use std::fs::{self, File, OpenOptions};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};

use parking_lot::Mutex;

use crate::error::{DbError, DbResult};
use crate::storage::page::{BASE_PAGE_SIZE, NUM_SIZE_CLASSES, PageId};

struct ClassFile {
    file: File,
    state: Mutex<AllocState>,
}

struct AllocState {
    next_index: u64,
    free_list: Vec<u64>,
}

pub struct DiskManager {
    #[allow(dead_code)]
    dir: PathBuf,
    classes: Vec<ClassFile>,
}

impl DiskManager {
    /// Opens (or creates) a database directory.
    pub fn open(dir: impl AsRef<Path>) -> DbResult<Self> {
        let dir = dir.as_ref().to_path_buf();
        fs::create_dir_all(&dir)?;

        let mut classes = Vec::with_capacity(NUM_SIZE_CLASSES);
        for class in 0..NUM_SIZE_CLASSES {
            let path = dir.join(format!("class_{class}.slab"));
            let file = OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(&path)?;
            let page_size = (BASE_PAGE_SIZE << class) as u64;
            let next_index = file.metadata()?.len() / page_size;
            classes.push(ClassFile {
                file,
                state: Mutex::new(AllocState { next_index, free_list: Vec::new() }),
            });
        }
        Ok(DiskManager { dir, classes })
    }

    fn class(&self, class: u8) -> DbResult<&ClassFile> {
        self.classes
            .get(class as usize)
            .ok_or(DbError::InvalidSizeClass(class))
    }

    /// Allocates a page of the given size class, extending the file if needed.
    /// Fresh pages read back as zeroes.
    pub fn allocate(&self, size_class: u8) -> DbResult<PageId> {
        let cf = self.class(size_class)?;
        let page_size = (BASE_PAGE_SIZE << size_class) as u64;
        let mut state = cf.state.lock();
        let index = match state.free_list.pop() {
            Some(idx) => idx,
            None => {
                let idx = state.next_index;
                state.next_index += 1;
                cf.file.set_len((idx + 1) * page_size)?;
                idx
            }
        };
        Ok(PageId::new(size_class, index))
    }

    /// Returns a page to the free list for reuse.
    pub fn free(&self, pid: PageId) -> DbResult<()> {
        let cf = self.class(pid.size_class())?;
        cf.state.lock().free_list.push(pid.index());
        Ok(())
    }

    /// Reads a full page into `buf`, which must be exactly the page's size.
    pub fn read_page(&self, pid: PageId, buf: &mut [u8]) -> DbResult<()> {
        debug_assert_eq!(buf.len(), pid.byte_size());
        let cf = self.class(pid.size_class())?;
        if pid.index() >= cf.state.lock().next_index {
            return Err(DbError::PageNotAllocated(pid));
        }
        cf.file.read_exact_at(buf, pid.index() * pid.byte_size() as u64)?;
        Ok(())
    }

    /// Reads only the first `buf.len()` bytes of a page, bypassing the pool.
    pub fn read_prefix(&self, pid: PageId, buf: &mut [u8]) -> DbResult<()> {
        let cf = self.class(pid.size_class())?;
        cf.file.read_exact_at(buf, pid.index() * pid.byte_size() as u64)?;
        Ok(())
    }

    /// Number of pages in a size class, including freed ones.
    pub fn page_count(&self, size_class: u8) -> DbResult<u64> {
        Ok(self.class(size_class)?.state.lock().next_index)
    }

    /// Writes a full page from `buf`, which must be exactly the page's size.
    pub fn write_page(&self, pid: PageId, buf: &[u8]) -> DbResult<()> {
        debug_assert_eq!(buf.len(), pid.byte_size());
        let cf = self.class(pid.size_class())?;
        cf.file.write_all_at(buf, pid.index() * pid.byte_size() as u64)?;
        Ok(())
    }

    /// Fsyncs every class file.
    pub fn sync(&self) -> DbResult<()> {
        for cf in &self.classes {
            cf.file.sync_data()?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allocate_write_read_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let dm = DiskManager::open(dir.path()).unwrap();

        let pid = dm.allocate(0).unwrap();
        assert_eq!(pid.size_class(), 0);

        let data = vec![0x5Au8; pid.byte_size()];
        dm.write_page(pid, &data).unwrap();

        let mut back = vec![0u8; pid.byte_size()];
        dm.read_page(pid, &mut back).unwrap();
        assert_eq!(back, data);
    }

    #[test]
    fn fresh_pages_are_zeroed() {
        let dir = tempfile::tempdir().unwrap();
        let dm = DiskManager::open(dir.path()).unwrap();
        let pid = dm.allocate(1).unwrap();
        let mut buf = vec![0xFFu8; pid.byte_size()];
        dm.read_page(pid, &mut buf).unwrap();
        assert!(buf.iter().all(|&b| b == 0));
    }

    #[test]
    fn free_list_reuses_indices() {
        let dir = tempfile::tempdir().unwrap();
        let dm = DiskManager::open(dir.path()).unwrap();
        let a = dm.allocate(0).unwrap();
        dm.free(a).unwrap();
        let b = dm.allocate(0).unwrap();
        assert_eq!(a, b);
    }

    #[test]
    fn survives_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let pid;
        {
            let dm = DiskManager::open(dir.path()).unwrap();
            pid = dm.allocate(2).unwrap();
            dm.write_page(pid, &vec![7u8; pid.byte_size()]).unwrap();
            dm.sync().unwrap();
        }
        let dm = DiskManager::open(dir.path()).unwrap();
        let mut buf = vec![0u8; pid.byte_size()];
        dm.read_page(pid, &mut buf).unwrap();
        assert!(buf.iter().all(|&b| b == 7));
        // Allocator resumed past the existing page.
        let next = dm.allocate(2).unwrap();
        assert_eq!(next.index(), pid.index() + 1);
    }
}
