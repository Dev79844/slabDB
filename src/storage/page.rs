//! Page identifiers and the slotted page layout.
//!
//! Pages come in power-of-two size classes, Umbra-style: class `i` has size
//! `BASE_PAGE_SIZE << i`. The size class is encoded in the top bits of the
//! [`PageId`], so any component can derive a page's size from its id alone.

use crate::error::{DbError, DbResult};

/// Smallest page size: 64 KiB (Umbra's base size).
pub const BASE_PAGE_SHIFT: u32 = 16;
pub const BASE_PAGE_SIZE: usize = 1 << BASE_PAGE_SHIFT;

/// Size classes 0..8 cover 64 KiB up to 8 MiB.
pub const NUM_SIZE_CLASSES: usize = 8;

/// Largest page size supported.
pub const MAX_PAGE_SIZE: usize = BASE_PAGE_SIZE << (NUM_SIZE_CLASSES - 1);

const CLASS_SHIFT: u32 = 56;
const INDEX_MASK: u64 = (1 << CLASS_SHIFT) - 1;

/// Identifies a page on disk: 8 bits of size class, 56 bits of page index
/// within that class's file.
#[derive(Copy, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct PageId(u64);

impl PageId {
    pub fn new(size_class: u8, index: u64) -> Self {
        debug_assert!((size_class as usize) < NUM_SIZE_CLASSES);
        debug_assert!(index <= INDEX_MASK);
        PageId(((size_class as u64) << CLASS_SHIFT) | index)
    }

    pub fn size_class(self) -> u8 {
        (self.0 >> CLASS_SHIFT) as u8
    }

    /// Index of the page within its size class's file.
    pub fn index(self) -> u64 {
        self.0 & INDEX_MASK
    }

    /// Byte size of this page, derived from the size class.
    pub fn byte_size(self) -> usize {
        BASE_PAGE_SIZE << self.size_class()
    }

    pub fn to_raw(self) -> u64 {
        self.0
    }

    pub fn from_raw(raw: u64) -> Self {
        PageId(raw)
    }
}

impl std::fmt::Debug for PageId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "PageId(class={}, index={})", self.size_class(), self.index())
    }
}

/// Returns the smallest size class whose page can hold `bytes` of payload,
/// or an error if it exceeds [`MAX_PAGE_SIZE`].
pub fn size_class_for(bytes: usize) -> DbResult<u8> {
    for class in 0..NUM_SIZE_CLASSES {
        if (BASE_PAGE_SIZE << class) >= bytes {
            return Ok(class as u8);
        }
    }
    Err(DbError::InvalidSizeClass(NUM_SIZE_CLASSES as u8))
}

// ---------------------------------------------------------------------------
// Slotted page layout
// ---------------------------------------------------------------------------
//
//   +--------------+------------------+---------------+------------------+
//   | header (24B) | slot array  -->  |  free space   |  <-- cell data   |
//   +--------------+------------------+---------------+------------------+
//
// Header:
//   0..8   lsn          u64  (reserved for WAL integration)
//   8..12  slot_count   u32
//   12..16 free_start   u32  (end of slot array)
//   16..20 free_end     u32  (start of cell data, grows downward)
//   20..24 padding
//
// Slots are 8 bytes each: offset u32, len u32. A deleted slot has offset 0.

pub const PAGE_HEADER_SIZE: usize = 24;
const SLOT_SIZE: usize = 8;

const OFF_LSN: usize = 0;
const OFF_SLOT_COUNT: usize = 8;
const OFF_FREE_START: usize = 12;
const OFF_FREE_END: usize = 16;

/// A slotted page view over a byte buffer (typically a buffer pool frame).
/// Read-only methods need `S: AsRef<[u8]>`; mutation needs `AsMut` too.
pub struct SlottedPage<S> {
    data: S,
}

impl<S: AsRef<[u8]>> SlottedPage<S> {
    /// Wraps an existing, already-initialized page.
    pub fn from_bytes(data: S) -> Self {
        SlottedPage { data }
    }

    fn read_u32(&self, off: usize) -> u32 {
        let b = self.data.as_ref();
        u32::from_le_bytes(b[off..off + 4].try_into().unwrap())
    }

    pub fn lsn(&self) -> u64 {
        let b = self.data.as_ref();
        u64::from_le_bytes(b[OFF_LSN..OFF_LSN + 8].try_into().unwrap())
    }

    pub fn slot_count(&self) -> u32 {
        self.read_u32(OFF_SLOT_COUNT)
    }

    pub fn free_space(&self) -> usize {
        (self.read_u32(OFF_FREE_END) - self.read_u32(OFF_FREE_START)) as usize
    }

    /// Returns the record stored in `slot`, or an error if the slot id is out
    /// of range or the slot was deleted.
    pub fn get(&self, slot: u32) -> DbResult<&[u8]> {
        if slot >= self.slot_count() {
            return Err(DbError::InvalidSlot(slot));
        }
        let slot_off = PAGE_HEADER_SIZE + slot as usize * SLOT_SIZE;
        let offset = self.read_u32(slot_off) as usize;
        let len = self.read_u32(slot_off + 4) as usize;
        if offset == 0 {
            return Err(DbError::InvalidSlot(slot));
        }
        Ok(&self.data.as_ref()[offset..offset + len])
    }
}

impl<S: AsRef<[u8]> + AsMut<[u8]>> SlottedPage<S> {
    /// Formats the buffer as an empty slotted page.
    pub fn init(mut data: S) -> Self {
        let len = data.as_mut().len() as u32;
        let mut page = SlottedPage { data };
        page.data.as_mut()[..PAGE_HEADER_SIZE].fill(0);
        page.write_u32(OFF_FREE_START, PAGE_HEADER_SIZE as u32);
        page.write_u32(OFF_FREE_END, len);
        page
    }

    fn write_u32(&mut self, off: usize, val: u32) {
        self.data.as_mut()[off..off + 4].copy_from_slice(&val.to_le_bytes());
    }

    pub fn set_lsn(&mut self, lsn: u64) {
        self.data.as_mut()[OFF_LSN..OFF_LSN + 8].copy_from_slice(&lsn.to_le_bytes());
    }

    /// Appends a record, returning its slot id.
    pub fn insert(&mut self, record: &[u8]) -> DbResult<u32> {
        if record.len() + SLOT_SIZE > self.free_space() {
            return Err(DbError::PageFull(record.len()));
        }
        let slot = self.slot_count();
        let free_start = self.read_u32(OFF_FREE_START);
        let free_end = self.read_u32(OFF_FREE_END);

        let cell_off = free_end as usize - record.len();
        self.data.as_mut()[cell_off..cell_off + record.len()].copy_from_slice(record);

        let slot_off = PAGE_HEADER_SIZE + slot as usize * SLOT_SIZE;
        self.write_u32(slot_off, cell_off as u32);
        self.write_u32(slot_off + 4, record.len() as u32);

        self.write_u32(OFF_SLOT_COUNT, slot + 1);
        self.write_u32(OFF_FREE_START, free_start + SLOT_SIZE as u32);
        self.write_u32(OFF_FREE_END, cell_off as u32);
        Ok(slot)
    }

    /// Tombstones a slot. Space is not reclaimed until compaction (TODO).
    pub fn delete(&mut self, slot: u32) -> DbResult<()> {
        if slot >= self.slot_count() {
            return Err(DbError::InvalidSlot(slot));
        }
        let slot_off = PAGE_HEADER_SIZE + slot as usize * SLOT_SIZE;
        self.write_u32(slot_off, 0);
        self.write_u32(slot_off + 4, 0);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn page_id_round_trip() {
        let pid = PageId::new(3, 42);
        assert_eq!(pid.size_class(), 3);
        assert_eq!(pid.index(), 42);
        assert_eq!(pid.byte_size(), BASE_PAGE_SIZE << 3);
        assert_eq!(PageId::from_raw(pid.to_raw()), pid);
    }

    #[test]
    fn size_class_selection() {
        assert_eq!(size_class_for(1).unwrap(), 0);
        assert_eq!(size_class_for(BASE_PAGE_SIZE).unwrap(), 0);
        assert_eq!(size_class_for(BASE_PAGE_SIZE + 1).unwrap(), 1);
        assert_eq!(size_class_for(MAX_PAGE_SIZE).unwrap(), (NUM_SIZE_CLASSES - 1) as u8);
        assert!(size_class_for(MAX_PAGE_SIZE + 1).is_err());
    }

    #[test]
    fn slotted_page_insert_get_delete() {
        let mut buf = vec![0u8; BASE_PAGE_SIZE];
        let mut page = SlottedPage::init(&mut buf[..]);

        let a = page.insert(b"hello").unwrap();
        let b = page.insert(b"world!").unwrap();
        assert_eq!(page.get(a).unwrap(), b"hello");
        assert_eq!(page.get(b).unwrap(), b"world!");
        assert_eq!(page.slot_count(), 2);

        page.delete(a).unwrap();
        assert!(page.get(a).is_err());
        assert_eq!(page.get(b).unwrap(), b"world!");

        // Reopen the same bytes read-only.
        let view = SlottedPage::from_bytes(&buf[..]);
        assert_eq!(view.get(1).unwrap(), b"world!");
    }

    #[test]
    fn slotted_page_full() {
        let mut buf = vec![0u8; 256];
        let mut page = SlottedPage::init(&mut buf[..]);
        let big = vec![0xABu8; 300];
        assert!(matches!(page.insert(&big), Err(DbError::PageFull(_))));
    }
}
