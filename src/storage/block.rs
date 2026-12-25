//! Data blocks: the columnar base-table format (after "Data Blocks", Lang et
//! al., SIGMOD 2016).
//!
//! A block holds up to [`MAX_ROWS`] rows and is written once. It is stored in
//! the smallest size class that fits, which is where variable-size pages pay
//! off: string data stays inside the block, next to the rows that use it.
//!
//! ```text
//! header        magic u32 | rows u32 | columns u32 | heap offset u32
//! column meta   type u32 | null bitmap offset u32 | data offset u32 | pad u32
//!               | SMA min u64 | SMA max u64                    (per column)
//! column data   fixed-width values, then the null bitmap       (per column)
//! heap          bytes of the strings that are not inline
//! ```
//!
//! A text value is a 16-byte German string: length and 12 inline bytes, or
//! length, prefix and an offset into the heap. The scan turns the offset into
//! a pointer. All integers are little-endian.
//!
//! Not implemented yet: per-column compression.

use crate::error::{DbError, DbResult};
use crate::storage::page::{MAX_PAGE_SIZE, PageId};
use crate::string::{GermanString, INLINE_LEN};
use crate::value::{DataType, Value};

pub const MAX_ROWS: usize = 1 << 16;

const MAGIC: u32 = u32::from_le_bytes(*b"SLBK");
const HEADER: usize = 16;
const COLUMN_META: usize = 32;

/// Small materialised aggregate: min and max [`Value::order_key`] of the
/// non-NULL values. A column with only NULLs has `min > max`.
#[derive(Copy, Clone, Debug)]
pub struct Sma {
    pub min: u64,
    pub max: u64,
}

impl Sma {
    const EMPTY: Sma = Sma { min: u64::MAX, max: 0 };
}

/// What a table keeps in memory about each block, so that a scan can skip a
/// block without reading it from disk.
#[derive(Clone, Debug)]
pub struct BlockMeta {
    pub pid: PageId,
    pub rows: usize,
    pub smas: Vec<Sma>,
}

impl BlockMeta {
    pub fn header_len(columns: usize) -> usize {
        HEADER + columns * COLUMN_META
    }

    pub fn rows_of(block: &[u8]) -> usize {
        read_u32(block, 4) as usize
    }

    /// Decodes the header of a block with the given schema.
    pub fn parse(pid: PageId, bytes: &[u8], types: &[DataType]) -> DbResult<Self> {
        let valid = read_u32(bytes, 0) == MAGIC
            && read_u32(bytes, 8) as usize == types.len()
            && types.iter().enumerate().all(|(c, &t)| column_meta(bytes, c, 0) == t as usize);
        if !valid {
            return Err(DbError::Corrupt(format!("{pid:?} is not a data block of this table")));
        }
        let smas = (0..types.len())
            .map(|c| {
                let at = HEADER + c * COLUMN_META + 16;
                Sma { min: read_u64(bytes, at), max: read_u64(bytes, at + 8) }
            })
            .collect();
        Ok(BlockMeta { pid, rows: Self::rows_of(bytes), smas })
    }
}

fn read_u32(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(b[at..at + 4].try_into().unwrap())
}

fn read_u64(b: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(b[at..at + 8].try_into().unwrap())
}

fn column_meta(b: &[u8], column: usize, field: usize) -> usize {
    read_u32(b, HEADER + column * COLUMN_META + field * 4) as usize
}

#[derive(Clone)]
struct ColumnBuilder {
    ty: DataType,
    data: Vec<u8>,
    nulls: Vec<u8>,
    sma: Sma,
}

/// Collects rows in memory until they are sealed into a block.
#[derive(Clone)]
pub struct BlockBuilder {
    rows: usize,
    columns: Vec<ColumnBuilder>,
    heap: Vec<u8>,
}

impl BlockBuilder {
    pub fn new(types: &[DataType]) -> Self {
        let column =
            |&ty| ColumnBuilder { ty, data: Vec::new(), nulls: Vec::new(), sma: Sma::EMPTY };
        BlockBuilder { rows: 0, columns: types.iter().map(column).collect(), heap: Vec::new() }
    }

    pub fn rows(&self) -> usize {
        self.rows
    }

    pub fn smas(&self) -> Vec<Sma> {
        self.columns.iter().map(|c| c.sma).collect()
    }

    fn encoded_len(&self) -> usize {
        BlockMeta::header_len(self.columns.len())
            + self.columns.iter().map(|c| c.data.len() + c.nulls.len()).sum::<usize>()
            + self.heap.len()
    }

    /// Appends a row whose values match the column types. Returns false, and
    /// changes nothing, if the block has no space for the row.
    pub fn push(&mut self, row: &[Value]) -> bool {
        debug_assert_eq!(row.len(), self.columns.len());
        let added: usize = self
            .columns
            .iter()
            .zip(row)
            .map(|(c, v)| match v {
                Value::Text(s) if !s.is_inline() => c.ty.width() + 1 + s.len(),
                _ => c.ty.width() + 1,
            })
            .sum();
        if self.rows == MAX_ROWS || self.encoded_len() + added > MAX_PAGE_SIZE {
            return false;
        }

        let (byte, bit) = (self.rows / 8, self.rows % 8);
        for (c, v) in self.columns.iter_mut().zip(row) {
            if bit == 0 {
                c.nulls.push(0);
            }
            match v {
                Value::Null => {
                    c.nulls[byte] |= 1 << bit;
                    c.data.resize(c.data.len() + c.ty.width(), 0);
                }
                Value::Bool(v) => c.data.push(*v as u8),
                Value::Int(v) => c.data.extend_from_slice(&v.to_le_bytes()),
                Value::Double(v) => c.data.extend_from_slice(&v.to_le_bytes()),
                Value::Date(v) => c.data.extend_from_slice(&v.to_le_bytes()),
                Value::Text(s) => {
                    let bytes = s.as_bytes();
                    c.data.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
                    if s.is_inline() {
                        let mut inline = [0u8; INLINE_LEN];
                        inline[..bytes.len()].copy_from_slice(bytes);
                        c.data.extend_from_slice(&inline);
                    } else {
                        c.data.extend_from_slice(&bytes[..4]);
                        c.data.extend_from_slice(&(self.heap.len() as u64).to_le_bytes());
                        self.heap.extend_from_slice(bytes);
                    }
                }
            }
            if let Some(key) = v.order_key() {
                c.sma.min = c.sma.min.min(key);
                c.sma.max = c.sma.max.max(key);
            }
        }
        self.rows += 1;
        true
    }

    /// Encodes the rows so far as a data block.
    pub fn encode(&self) -> Vec<u8> {
        let total = self.encoded_len();
        let mut out = Vec::with_capacity(total);
        let put = |out: &mut Vec<u8>, v: usize| out.extend_from_slice(&(v as u32).to_le_bytes());
        put(&mut out, MAGIC as usize);
        put(&mut out, self.rows);
        put(&mut out, self.columns.len());
        put(&mut out, total - self.heap.len());

        let mut at = BlockMeta::header_len(self.columns.len());
        for c in &self.columns {
            put(&mut out, c.ty as usize);
            put(&mut out, at + c.data.len());
            put(&mut out, at);
            put(&mut out, 0);
            out.extend_from_slice(&c.sma.min.to_le_bytes());
            out.extend_from_slice(&c.sma.max.to_le_bytes());
            at += c.data.len() + c.nulls.len();
        }
        for c in &self.columns {
            out.extend_from_slice(&c.data);
            out.extend_from_slice(&c.nulls);
        }
        out.extend_from_slice(&self.heap);
        out
    }
}

/// Typed access to one column of an encoded block.
pub struct ColumnView<'a> {
    data: ColumnData<'a>,
    nulls: &'a [u8],
}

enum ColumnData<'a> {
    BigInt(&'a [[u8; 8]]),
    Double(&'a [[u8; 8]]),
    Bool(&'a [u8]),
    Date(&'a [[u8; 4]]),
    Text { strings: &'a [[u8; 16]], heap: &'a [u8] },
}

impl<'a> ColumnView<'a> {
    /// `block` must have passed [`BlockMeta::parse`] or come from
    /// [`BlockBuilder::encode`], with `ty` as the type of this column.
    pub fn new(block: &'a [u8], column: usize, ty: DataType) -> Self {
        let rows = BlockMeta::rows_of(block);
        let nulls = &block[column_meta(block, column, 1)..][..rows.div_ceil(8)];
        let raw = &block[column_meta(block, column, 2)..][..rows * ty.width()];
        let data = match ty {
            DataType::BigInt => ColumnData::BigInt(raw.as_chunks().0),
            DataType::Double => ColumnData::Double(raw.as_chunks().0),
            DataType::Bool => ColumnData::Bool(raw),
            DataType::Date => ColumnData::Date(raw.as_chunks().0),
            DataType::Text => ColumnData::Text {
                strings: raw.as_chunks().0,
                heap: &block[read_u32(block, 12) as usize..],
            },
        };
        ColumnView { data, nulls }
    }

    pub fn get(&self, row: usize) -> Value<'a> {
        if self.nulls[row / 8] & (1 << (row % 8)) != 0 {
            return Value::Null;
        }
        match &self.data {
            ColumnData::BigInt(v) => Value::Int(i64::from_le_bytes(v[row])),
            ColumnData::Double(v) => Value::Double(f64::from_le_bytes(v[row])),
            ColumnData::Bool(v) => Value::Bool(v[row] != 0),
            ColumnData::Date(v) => Value::Date(i32::from_le_bytes(v[row])),
            ColumnData::Text { strings, heap } => {
                let raw: &'a [u8; 16] = &strings[row];
                let len = read_u32(raw, 0) as usize;
                Value::Text(GermanString::new(if len <= INLINE_LEN {
                    &raw[4..4 + len]
                } else {
                    &heap[read_u64(raw, 8) as usize..][..len]
                }))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TYPES: [DataType; 5] =
        [DataType::BigInt, DataType::Double, DataType::Bool, DataType::Date, DataType::Text];

    fn text(s: &str) -> Value<'_> {
        Value::Text(GermanString::new(s.as_bytes()))
    }

    #[test]
    fn every_type_and_null_round_trips() {
        let long = "a string that does not fit inline";
        let rows: Vec<Vec<Value>> = (0..100)
            .map(|i: i32| {
                let mut row = vec![
                    Value::Int(i as i64 - 50),
                    Value::Double(i as f64 / 3.0),
                    Value::Bool(i % 2 == 0),
                    Value::Date(i * 100),
                    text(&long[..i as usize % long.len()]),
                ];
                row[i as usize % 5] = Value::Null;
                row
            })
            .collect();
        let mut builder = BlockBuilder::new(&TYPES);
        assert!(rows.iter().all(|r| builder.push(r)));

        let block = builder.encode();
        let meta = BlockMeta::parse(PageId::new(0, 0), &block, &TYPES).unwrap();
        assert_eq!(meta.rows, rows.len());
        for (c, &ty) in TYPES.iter().enumerate() {
            let column = ColumnView::new(&block, c, ty);
            for (r, row) in rows.iter().enumerate() {
                assert_eq!(column.get(r), row[c]);
                if let Some(key) = row[c].order_key() {
                    assert!((meta.smas[c].min..=meta.smas[c].max).contains(&key));
                }
            }
        }
    }

    #[test]
    fn a_full_block_fits_the_largest_page_and_rejects_more_rows() {
        let wide = "x".repeat(10_000);
        for value in ["short", &wide] {
            let mut builder = BlockBuilder::new(&[DataType::Text]);
            while builder.push(&[text(value)]) {}
            let rows = builder.rows();
            assert!(rows > 0 && rows <= MAX_ROWS);
            let block = builder.encode();
            assert!(block.len() <= MAX_PAGE_SIZE);
            assert_eq!(ColumnView::new(&block, 0, DataType::Text).get(rows - 1), text(value));
        }
    }

    #[test]
    fn a_block_of_another_table_is_rejected() {
        let block = BlockBuilder::new(&[DataType::Text]).encode();
        let pid = PageId::new(0, 0);
        assert!(BlockMeta::parse(pid, &block, &[DataType::Text]).is_ok());
        assert!(BlockMeta::parse(pid, &block, &[DataType::Date]).is_err());
        assert!(BlockMeta::parse(pid, &[0; 100], &[DataType::Text]).is_err());
    }
}
