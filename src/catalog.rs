//! Tables and their persistent description.
//!
//! The catalog is one slotted page, page 0 of size class 0: a magic record,
//! then one record per table with its schema and the ids of its data blocks.
//! New rows collect in an in-memory tail block per table, which is sealed
//! into a data block when it is full, and at each checkpoint.
//!
//! Deviations from Umbra, which keeps a relation in a B+-tree on tuple ids:
//! the flat block list limits a database to some thousands of blocks, until
//! the B+-tree (M2) exists. There is no WAL before M7, so only checkpointed
//! data survives a crash, and a crash during a checkpoint can lose data.

use std::collections::BTreeMap;

use crate::buffer::BufferManager;
use crate::error::{DbError, DbResult};
use crate::storage::block::{BlockBuilder, BlockMeta};
use crate::storage::page::{BASE_PAGE_SIZE, PageId, SlottedPage, size_class_for};
use crate::value::{DataType, Value};

const MAGIC: &[u8] = b"SLABDB 1";

fn catalog_page() -> PageId {
    PageId::new(0, 0)
}

#[derive(Clone, Debug, PartialEq)]
pub struct Column {
    pub name: String,
    pub ty: DataType,
}

pub struct Table {
    pub columns: Vec<Column>,
    pub blocks: Vec<BlockMeta>,
    /// Rows that are not in a data block yet.
    pub tail: BlockBuilder,
}

impl Table {
    pub fn new(columns: Vec<Column>) -> Self {
        let tail = BlockBuilder::new(&types(&columns));
        Table { columns, blocks: Vec::new(), tail }
    }

    /// Appends one row, and seals the tail first if it is full. The table is
    /// unchanged on error.
    pub fn append(&mut self, bm: &BufferManager, row: &[Value]) -> DbResult<()> {
        if self.tail.push(row) {
            return Ok(());
        }
        let mut fresh = BlockBuilder::new(&types(&self.columns));
        if !fresh.push(row) {
            return Err(DbError::Execution("the row is larger than a data block".into()));
        }
        self.seal(bm)?;
        self.tail = fresh;
        Ok(())
    }

    /// Moves the tail into a data block.
    fn seal(&mut self, bm: &BufferManager) -> DbResult<()> {
        if self.tail.rows() == 0 {
            return Ok(());
        }
        let block = self.tail.encode();
        let pid = bm.allocate_page(size_class_for(block.len())?)?;
        bm.fix_write(pid)?[..block.len()].copy_from_slice(&block);
        self.blocks.push(BlockMeta { pid, rows: self.tail.rows(), smas: self.tail.smas() });
        self.tail = BlockBuilder::new(&types(&self.columns));
        Ok(())
    }

    /// Runs `load` and removes all rows that it appended if it fails.
    pub fn atomically<T>(
        &mut self,
        bm: &BufferManager,
        load: impl FnOnce(&mut Self) -> DbResult<T>,
    ) -> DbResult<T> {
        let (blocks, tail) = (self.blocks.len(), self.tail.clone());
        let result = load(self);
        if result.is_err() {
            for block in self.blocks.drain(blocks..) {
                bm.free_page(block.pid)?;
            }
            self.tail = tail;
        }
        result
    }
}

fn types(columns: &[Column]) -> Vec<DataType> {
    columns.iter().map(|c| c.ty).collect()
}

#[derive(Default)]
pub struct Catalog {
    pub tables: BTreeMap<String, Table>,
}

impl Catalog {
    pub fn table(&self, name: &str) -> DbResult<&Table> {
        self.tables.get(name).ok_or_else(|| no_table(name))
    }

    pub fn table_mut(&mut self, name: &str) -> DbResult<&mut Table> {
        self.tables.get_mut(name).ok_or_else(|| no_table(name))
    }

    /// Reads the catalog, or creates an empty one in a new database.
    pub fn load(bm: &BufferManager) -> DbResult<Self> {
        let mut catalog = Catalog::default();
        if bm.disk().page_count(0)? == 0 {
            bm.allocate_page(0)?;
            catalog.checkpoint(bm)?;
            return Ok(catalog);
        }
        let guard = bm.fix_read(catalog_page())?;
        let page = SlottedPage::from_bytes(&guard[..]);
        if page.get(0).ok() != Some(MAGIC) {
            return Err(DbError::Corrupt("page 0 is not a SlabDB catalog".into()));
        }
        for slot in 1..page.slot_count() {
            let (name, table) = decode_table(bm, page.get(slot)?)?;
            catalog.tables.insert(name, table);
        }
        Ok(catalog)
    }

    /// Makes all tables durable.
    pub fn checkpoint(&mut self, bm: &BufferManager) -> DbResult<()> {
        for table in self.tables.values_mut() {
            table.seal(bm)?;
        }
        // Build the new catalog aside: if it does not fit in a page, the old
        // one stays valid.
        let mut new = vec![0u8; BASE_PAGE_SIZE];
        let mut page = SlottedPage::init(&mut new[..]);
        page.insert(MAGIC)?;
        for (name, table) in &self.tables {
            page.insert(&encode_table(name, table))?;
        }
        // The blocks must be on disk before the catalog refers to them.
        bm.flush_all()?;
        bm.fix_write(catalog_page())?.copy_from_slice(&new);
        bm.flush_all()
    }
}

fn no_table(name: &str) -> DbError {
    DbError::Bind(format!("table \"{name}\" does not exist"))
}

fn encode_table(name: &str, table: &Table) -> Vec<u8> {
    let mut out = Vec::new();
    let put_str = |out: &mut Vec<u8>, s: &str| {
        out.extend_from_slice(&(s.len() as u32).to_le_bytes());
        out.extend_from_slice(s.as_bytes());
    };
    put_str(&mut out, name);
    out.extend_from_slice(&(table.columns.len() as u32).to_le_bytes());
    for c in &table.columns {
        put_str(&mut out, &c.name);
        out.push(c.ty as u8);
    }
    for b in &table.blocks {
        out.extend_from_slice(&b.pid.to_raw().to_le_bytes());
    }
    out
}

fn decode_table(bm: &BufferManager, mut record: &[u8]) -> DbResult<(String, Table)> {
    let corrupt = || DbError::Corrupt("a catalog record is damaged".into());
    let r = &mut record;
    let take = |r: &mut &[u8], n: usize| r.split_off(..n).map(<[u8]>::to_vec).ok_or_else(corrupt);
    let take_u32 = |r: &mut &[u8]| -> DbResult<usize> {
        Ok(u32::from_le_bytes(take(r, 4)?.try_into().unwrap()) as usize)
    };
    let take_str = |r: &mut &[u8]| -> DbResult<String> {
        let len = take_u32(r)?;
        String::from_utf8(take(r, len)?).map_err(|_| corrupt())
    };

    let name = take_str(r)?;
    let mut columns = Vec::new();
    for _ in 0..take_u32(r)? {
        let name = take_str(r)?;
        let ty = DataType::from_tag(take(r, 1)?[0]).ok_or_else(corrupt)?;
        columns.push(Column { name, ty });
    }
    let types = types(&columns);
    let mut table = Table::new(columns);
    let mut header = vec![0u8; BlockMeta::header_len(types.len())];
    while !r.is_empty() {
        let pid = PageId::from_raw(u64::from_le_bytes(take(r, 8)?.try_into().unwrap()));
        bm.disk().read_prefix(pid, &mut header)?;
        table.blocks.push(BlockMeta::parse(pid, &header, &types)?);
    }
    Ok((name, table))
}
