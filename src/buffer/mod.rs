//! Variable-size buffer manager, following Umbra's design
//! ("Umbra: A Disk-Based System with In-Memory Performance", CIDR 2020).
//!
//! The key idea: instead of a single pool of fixed-size frames, reserve one
//! *virtual* memory region per size class, each large enough to hold the
//! entire memory budget in pages of that class. Virtual address space is
//! nearly free (8 classes x budget), and the OS only backs pages with
//! physical memory once they are touched. A single global budget counts
//! *resident* bytes across all classes, so memory can flow freely between
//! small B-tree pages and large blob pages. Evicting a page returns its
//! physical memory to the OS via `madvise`, while the virtual slot remains
//! reserved.
//!
//! Concurrency model (deliberately simple for now):
//! - A global mutex protects the page table, free-slot lists, the eviction
//!   queue, and the resident-byte counter. Pins are only *acquired* under
//!   this mutex; they are released with a plain atomic decrement, which is
//!   safe because eviction also runs under the mutex and treats any nonzero
//!   pin as "in use".
//! - Each frame has an `RwLock` arbitrating between concurrent readers and
//!   writers of the page *contents*. Guards hold the pin, so a frame with an
//!   outstanding guard can never be evicted or reused.
//!
//! Known simplifications, to be lifted later: page loads perform disk I/O
//! while holding the global mutex, and eviction is FIFO-with-pin-skip rather
//! than LRU/second-chance. Pointer swizzling and optimistic latching are
//! future milestones.

use std::collections::{HashMap, VecDeque};
use std::ops::{Deref, DerefMut};
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use parking_lot::{Mutex, RwLock, RwLockReadGuard, RwLockWriteGuard};

use crate::error::{DbError, DbResult};
use crate::storage::disk::DiskManager;
use crate::storage::page::{BASE_PAGE_SIZE, MAX_PAGE_SIZE, NUM_SIZE_CLASSES, PageId};

/// One reserved virtual-memory region for a size class.
struct Region {
    base: *mut u8,
    len: usize,
    page_size: usize,
    num_slots: usize,
}

// SAFETY: `base` points to a private anonymous mapping owned exclusively by
// the BufferManager; all access to slot contents is synchronized by frame
// pins and per-frame RwLocks.
unsafe impl Send for Region {}
unsafe impl Sync for Region {}

impl Region {
    fn reserve(page_size: usize, num_slots: usize) -> DbResult<Self> {
        let len = page_size * num_slots;
        // SAFETY: plain private anonymous mapping; we check the result.
        // MAP_NORESERVE (Linux) / default macOS behavior means physical
        // memory is only committed on first touch.
        let base = unsafe {
            libc::mmap(
                ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                map_flags(),
                -1,
                0,
            )
        };
        if base == libc::MAP_FAILED {
            return Err(DbError::Mmap(std::io::Error::last_os_error()));
        }
        Ok(Region { base: base as *mut u8, len, page_size, num_slots })
    }

    fn slot_ptr(&self, slot: u32) -> *mut u8 {
        debug_assert!((slot as usize) < self.num_slots);
        // SAFETY: slot is bounds-checked against the mapping.
        unsafe { self.base.add(slot as usize * self.page_size) }
    }

    /// Releases the physical memory behind a slot; the virtual range stays
    /// reserved and reads back as zeroes (or stale bytes on macOS with
    /// MADV_FREE, which is fine: slots are fully overwritten on reload).
    fn release_slot(&self, slot: u32) {
        // SAFETY: the range lies within our mapping and no guard references
        // it (callers evict only unpinned frames).
        unsafe {
            libc::madvise(self.slot_ptr(slot) as *mut libc::c_void, self.page_size, madv_release());
        }
    }
}

impl Drop for Region {
    fn drop(&mut self) {
        // SAFETY: unmapping the exact mapping created in `reserve`.
        unsafe {
            libc::munmap(self.base as *mut libc::c_void, self.len);
        }
    }
}

fn map_flags() -> libc::c_int {
    #[cfg(target_os = "linux")]
    {
        libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_NORESERVE
    }
    #[cfg(not(target_os = "linux"))]
    {
        libc::MAP_PRIVATE | libc::MAP_ANON
    }
}

fn madv_release() -> libc::c_int {
    #[cfg(target_os = "linux")]
    {
        libc::MADV_DONTNEED
    }
    #[cfg(not(target_os = "linux"))]
    {
        libc::MADV_FREE
    }
}

/// Per-slot bookkeeping. `pin > 0` means the frame cannot be evicted.
struct Frame {
    latch: RwLock<()>,
    pin: AtomicU32,
    dirty: AtomicBool,
}

impl Frame {
    fn new() -> Self {
        Frame { latch: RwLock::new(()), pin: AtomicU32::new(0), dirty: AtomicBool::new(false) }
    }
}

struct Inner {
    /// pid -> slot within its class's region.
    page_table: HashMap<PageId, u32>,
    /// Free slots per size class.
    free_slots: Vec<Vec<u32>>,
    /// Eviction order (FIFO with pin-skip) across all classes.
    fifo: VecDeque<PageId>,
    /// Total bytes of resident pages across all classes.
    resident_bytes: usize,
}

pub struct BufferManager {
    disk: DiskManager,
    budget: usize,
    regions: Vec<Region>,
    frames: Vec<Vec<Frame>>,
    inner: Mutex<Inner>,
}

impl BufferManager {
    /// Creates a buffer manager with a physical-memory budget in bytes.
    /// The budget must be at least [`MAX_PAGE_SIZE`].
    pub fn new(disk: DiskManager, budget: usize) -> DbResult<Self> {
        if budget < MAX_PAGE_SIZE {
            return Err(DbError::BudgetTooSmall { budget, max_page_size: MAX_PAGE_SIZE });
        }
        let mut regions = Vec::with_capacity(NUM_SIZE_CLASSES);
        let mut frames = Vec::with_capacity(NUM_SIZE_CLASSES);
        let mut free_slots = Vec::with_capacity(NUM_SIZE_CLASSES);
        for class in 0..NUM_SIZE_CLASSES {
            let page_size = BASE_PAGE_SIZE << class;
            // Each class can, on its own, use the entire budget.
            let num_slots = budget / page_size;
            regions.push(Region::reserve(page_size, num_slots)?);
            frames.push((0..num_slots).map(|_| Frame::new()).collect());
            free_slots.push((0..num_slots as u32).rev().collect());
        }
        Ok(BufferManager {
            disk,
            budget,
            regions,
            frames,
            inner: Mutex::new(Inner {
                page_table: HashMap::new(),
                free_slots,
                fifo: VecDeque::new(),
                resident_bytes: 0,
            }),
        })
    }

    pub fn disk(&self) -> &DiskManager {
        &self.disk
    }

    /// Allocates a new zeroed page of the given size class on disk.
    pub fn allocate_page(&self, size_class: u8) -> DbResult<PageId> {
        self.disk.allocate(size_class)
    }

    /// Frees a page, dropping it from the pool if resident. The caller must
    /// ensure no guards for it are alive.
    pub fn free_page(&self, pid: PageId) -> DbResult<()> {
        let mut inner = self.inner.lock();
        if let Some(slot) = inner.page_table.remove(&pid) {
            let class = pid.size_class() as usize;
            self.frames[class][slot as usize].dirty.store(false, Ordering::Relaxed);
            self.regions[class].release_slot(slot);
            inner.free_slots[class].push(slot);
            inner.resident_bytes -= pid.byte_size();
            inner.fifo.retain(|&p| p != pid);
        }
        drop(inner);
        self.disk.free(pid)
    }

    /// Fixes a page for shared (read) access.
    pub fn fix_read(&self, pid: PageId) -> DbResult<PageReadGuard<'_>> {
        let slot = self.pin_frame(pid)?;
        Ok(self.read_guard(pid, slot))
    }

    /// Latches a frame that the caller has pinned; the guard takes over the pin.
    fn read_guard(&self, pid: PageId, slot: u32) -> PageReadGuard<'_> {
        let class = pid.size_class() as usize;
        let frame = &self.frames[class][slot as usize];
        let guard = frame.latch.read();
        // SAFETY: the pin keeps this slot mapped and un-reused; the read
        // latch excludes concurrent writers to the contents.
        let data = unsafe {
            std::slice::from_raw_parts(self.regions[class].slot_ptr(slot), pid.byte_size())
        };
        PageReadGuard { frame, _latch: guard, data }
    }

    /// Fixes a page for exclusive (write) access and marks it dirty.
    pub fn fix_write(&self, pid: PageId) -> DbResult<PageWriteGuard<'_>> {
        let slot = self.pin_frame(pid)?;
        let class = pid.size_class() as usize;
        let frame = &self.frames[class][slot as usize];
        let guard = frame.latch.write();
        frame.dirty.store(true, Ordering::Relaxed);
        // SAFETY: as in `fix_read`, but the write latch grants exclusivity.
        let data = unsafe {
            std::slice::from_raw_parts_mut(self.regions[class].slot_ptr(slot), pid.byte_size())
        };
        Ok(PageWriteGuard { frame, _latch: guard, data })
    }

    /// Writes back all dirty resident pages and fsyncs.
    ///
    /// The global mutex is never held while waiting for a page latch: a
    /// writer may hold that latch and need the mutex to fix its next page.
    /// The calling thread must not hold a write guard itself.
    pub fn flush_all(&self) -> DbResult<()> {
        let resident: Vec<PageId> = self.inner.lock().page_table.keys().copied().collect();
        for pid in resident {
            // A page that is gone by now was written back by its eviction.
            let Some(slot) = self.pin_resident(pid) else { continue };
            let guard = self.read_guard(pid, slot);
            self.write_back(pid, guard.frame, &guard)?;
        }
        self.disk.sync()
    }

    /// Writes a page if it is dirty. The page stays dirty if the write fails,
    /// so that a later flush tries again. The caller excludes writers.
    fn write_back(&self, pid: PageId, frame: &Frame, data: &[u8]) -> DbResult<()> {
        if frame.dirty.swap(false, Ordering::Relaxed)
            && let Err(e) = self.disk.write_page(pid, data)
        {
            frame.dirty.store(true, Ordering::Relaxed);
            return Err(e);
        }
        Ok(())
    }

    fn pin_resident(&self, pid: PageId) -> Option<u32> {
        let inner = self.inner.lock();
        let slot = *inner.page_table.get(&pid)?;
        self.frames[pid.size_class() as usize][slot as usize].pin.fetch_add(1, Ordering::Relaxed);
        Some(slot)
    }

    /// Bytes of physical memory currently accounted to resident pages.
    pub fn resident_bytes(&self) -> usize {
        self.inner.lock().resident_bytes
    }

    /// Looks up or loads `pid` and takes a pin on its frame.
    fn pin_frame(&self, pid: PageId) -> DbResult<u32> {
        let class = pid.size_class() as usize;
        let page_size = pid.byte_size();
        let mut inner = self.inner.lock();

        if let Some(&slot) = inner.page_table.get(&pid) {
            self.frames[class][slot as usize].pin.fetch_add(1, Ordering::Relaxed);
            return Ok(slot);
        }

        // Make room under the global budget.
        while inner.resident_bytes + page_size > self.budget {
            self.evict_one(&mut inner)?;
        }

        // A free slot must exist: resident-in-class <= budget implies not
        // all of this class's slots are taken once the budget check passes.
        let slot = inner.free_slots[class]
            .pop()
            .expect("size-class region exhausted despite available budget");

        let dst = self.regions[class].slot_ptr(slot);
        // SAFETY: slot is ours (just popped from the free list); no other
        // thread can reference it until it appears in the page table.
        let buf = unsafe { std::slice::from_raw_parts_mut(dst, page_size) };
        if let Err(e) = self.disk.read_page(pid, buf) {
            inner.free_slots[class].push(slot);
            return Err(e);
        }

        let frame = &self.frames[class][slot as usize];
        frame.pin.store(1, Ordering::Relaxed);
        frame.dirty.store(false, Ordering::Relaxed);
        inner.page_table.insert(pid, slot);
        inner.fifo.push_back(pid);
        inner.resident_bytes += page_size;
        Ok(slot)
    }

    /// Evicts one unpinned page (writing it back if dirty). Called with the
    /// global mutex held.
    fn evict_one(&self, inner: &mut Inner) -> DbResult<()> {
        for _ in 0..inner.fifo.len() {
            let pid = inner.fifo.pop_front().expect("fifo tracked resident pages");
            let class = pid.size_class() as usize;
            let slot = inner.page_table[&pid];
            let frame = &self.frames[class][slot as usize];

            if frame.pin.load(Ordering::Acquire) > 0 {
                inner.fifo.push_back(pid);
                continue;
            }

            // SAFETY: pin == 0 and new pins require the mutex we hold, so
            // nothing can touch the contents concurrently.
            let data = unsafe {
                std::slice::from_raw_parts(self.regions[class].slot_ptr(slot), pid.byte_size())
            };
            if let Err(e) = self.write_back(pid, frame, data) {
                inner.fifo.push_back(pid);
                return Err(e);
            }

            inner.page_table.remove(&pid);
            self.regions[class].release_slot(slot);
            inner.free_slots[class].push(slot);
            inner.resident_bytes -= pid.byte_size();
            return Ok(());
        }
        Err(DbError::NoEvictablePage)
    }
}

impl Drop for BufferManager {
    fn drop(&mut self) {
        // Best-effort writeback; explicit flush_all() is the reliable path.
        let _ = self.flush_all();
    }
}

/// Shared access to a resident page. Holds a pin (blocks eviction) and a
/// read latch (blocks writers).
pub struct PageReadGuard<'a> {
    frame: &'a Frame,
    _latch: RwLockReadGuard<'a, ()>,
    data: &'a [u8],
}

impl Deref for PageReadGuard<'_> {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        self.data
    }
}

impl Drop for PageReadGuard<'_> {
    fn drop(&mut self) {
        self.frame.pin.fetch_sub(1, Ordering::Release);
    }
}

/// Exclusive access to a resident page. Creation marks the page dirty.
pub struct PageWriteGuard<'a> {
    frame: &'a Frame,
    _latch: RwLockWriteGuard<'a, ()>,
    data: &'a mut [u8],
}

impl Deref for PageWriteGuard<'_> {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        self.data
    }
}

impl DerefMut for PageWriteGuard<'_> {
    fn deref_mut(&mut self) -> &mut [u8] {
        self.data
    }
}

impl Drop for PageWriteGuard<'_> {
    fn drop(&mut self) {
        self.frame.pin.fetch_sub(1, Ordering::Release);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::page::SlottedPage;

    fn make_bm(budget: usize) -> (tempfile::TempDir, BufferManager) {
        let dir = tempfile::tempdir().unwrap();
        let disk = DiskManager::open(dir.path()).unwrap();
        let bm = BufferManager::new(disk, budget).unwrap();
        (dir, bm)
    }

    #[test]
    fn write_then_read_back() {
        let (_dir, bm) = make_bm(MAX_PAGE_SIZE);
        let pid = bm.allocate_page(0).unwrap();
        {
            let mut guard = bm.fix_write(pid).unwrap();
            let mut page = SlottedPage::init(&mut guard[..]);
            page.insert(b"slabdb").unwrap();
        }
        let guard = bm.fix_read(pid).unwrap();
        let page = SlottedPage::from_bytes(&guard[..]);
        assert_eq!(page.get(0).unwrap(), b"slabdb");
    }

    #[test]
    fn eviction_under_pressure_preserves_data() {
        // Budget of 8 MiB holds 128 base pages; write 300 so most get
        // evicted (and dirty pages written back) along the way.
        let (_dir, bm) = make_bm(MAX_PAGE_SIZE);
        let n = 300u32;
        let pids: Vec<PageId> = (0..n)
            .map(|i| {
                let pid = bm.allocate_page(0).unwrap();
                let mut g = bm.fix_write(pid).unwrap();
                let mut page = SlottedPage::init(&mut g[..]);
                page.insert(&i.to_le_bytes()).unwrap();
                pid
            })
            .collect();

        assert!(bm.resident_bytes() <= MAX_PAGE_SIZE);

        for (i, &pid) in pids.iter().enumerate() {
            let g = bm.fix_read(pid).unwrap();
            let page = SlottedPage::from_bytes(&g[..]);
            assert_eq!(page.get(0).unwrap(), &(i as u32).to_le_bytes());
        }
    }

    #[test]
    fn mixed_size_classes_share_budget() {
        let (_dir, bm) = make_bm(MAX_PAGE_SIZE);
        // One max-size page uses the whole budget...
        let big = bm.allocate_page((NUM_SIZE_CLASSES - 1) as u8).unwrap();
        {
            let mut g = bm.fix_write(big).unwrap();
            g[0] = 0xEE;
        }
        assert_eq!(bm.resident_bytes(), MAX_PAGE_SIZE);
        // ...then loading small pages forces it out.
        let small = bm.allocate_page(0).unwrap();
        {
            let mut g = bm.fix_write(small).unwrap();
            g[0] = 0x11;
        }
        assert!(bm.resident_bytes() <= MAX_PAGE_SIZE);
        // Big page reloads from disk intact.
        let g = bm.fix_read(big).unwrap();
        assert_eq!(g[0], 0xEE);
    }

    #[test]
    fn pinned_pages_cannot_all_be_evicted() {
        let (_dir, bm) = make_bm(MAX_PAGE_SIZE);
        let big = bm.allocate_page((NUM_SIZE_CLASSES - 1) as u8).unwrap();
        let _hold = bm.fix_read(big).unwrap();
        // Budget is exhausted by the pinned page; fixing another must fail.
        let other = bm.allocate_page(0).unwrap();
        assert!(matches!(bm.fix_read(other), Err(DbError::NoEvictablePage)));
    }

    #[test]
    fn flush_persists_across_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let pid;
        {
            let disk = DiskManager::open(dir.path()).unwrap();
            let bm = BufferManager::new(disk, MAX_PAGE_SIZE).unwrap();
            pid = bm.allocate_page(0).unwrap();
            let mut g = bm.fix_write(pid).unwrap();
            let mut page = SlottedPage::init(&mut g[..]);
            page.insert(b"durable").unwrap();
            drop(g);
            bm.flush_all().unwrap();
        }
        let disk = DiskManager::open(dir.path()).unwrap();
        let bm = BufferManager::new(disk, MAX_PAGE_SIZE).unwrap();
        let g = bm.fix_read(pid).unwrap();
        let page = SlottedPage::from_bytes(&g[..]);
        assert_eq!(page.get(0).unwrap(), b"durable");
    }

    #[test]
    fn concurrent_readers_and_writers() {
        use std::sync::Arc;
        let dir = tempfile::tempdir().unwrap();
        let disk = DiskManager::open(dir.path()).unwrap();
        let bm = Arc::new(BufferManager::new(disk, MAX_PAGE_SIZE).unwrap());

        let pids: Vec<PageId> = (0..64)
            .map(|_| {
                let pid = bm.allocate_page(0).unwrap();
                let mut g = bm.fix_write(pid).unwrap();
                SlottedPage::init(&mut g[..]);
                pid
            })
            .collect();

        let handles: Vec<_> = (0..8)
            .map(|t| {
                let bm = Arc::clone(&bm);
                let pids = pids.clone();
                std::thread::spawn(move || {
                    for round in 0..50u32 {
                        for &pid in &pids {
                            if (round + t) % 4 == 0 {
                                let mut g = bm.fix_write(pid).unwrap();
                                let mut page = SlottedPage::from_bytes(&mut g[..]);
                                page.insert(&t.to_le_bytes()).unwrap();
                            } else {
                                let g = bm.fix_read(pid).unwrap();
                                let page = SlottedPage::from_bytes(&g[..]);
                                let n = page.slot_count();
                                for s in 0..n {
                                    let _ = page.get(s);
                                }
                            }
                        }
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
    }

    #[test]
    fn flush_does_not_block_a_writer_that_fixes_a_second_page() {
        use std::sync::{Arc, mpsc};
        use std::time::Duration;
        let (_dir, bm) = make_bm(MAX_PAGE_SIZE);
        let bm = Arc::new(bm);
        let (a, b) = (bm.allocate_page(0).unwrap(), bm.allocate_page(0).unwrap());
        let (held_tx, held) = mpsc::channel();
        let (done_tx, done) = mpsc::channel();
        let writer = Arc::clone(&bm);
        std::thread::spawn(move || {
            let _a = writer.fix_write(a).unwrap();
            held_tx.send(()).unwrap();
            // Gives the flush time to reach the latch on page A.
            std::thread::sleep(Duration::from_millis(100));
            let _b = writer.fix_write(b).unwrap();
            done_tx.send(()).unwrap();
        });
        held.recv().unwrap();
        let flusher = Arc::clone(&bm);
        std::thread::spawn(move || flusher.flush_all().unwrap());
        let finished = done.recv_timeout(Duration::from_secs(5)).is_ok();
        if !finished {
            std::mem::forget(bm); // Drop would flush, and block as well.
        }
        assert!(finished, "flush_all and the writer are deadlocked");
    }
}
