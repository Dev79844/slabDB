use thiserror::Error;

use crate::storage::page::PageId;

#[derive(Debug, Error)]
pub enum DbError {
    #[error("i/o error: {0}")]
    Io(#[from] std::io::Error),

    #[error("mmap failed: {0}")]
    Mmap(std::io::Error),

    #[error("buffer pool budget {budget} is smaller than the largest page size {max_page_size}")]
    BudgetTooSmall { budget: usize, max_page_size: usize },

    #[error("no evictable page: every resident page is pinned")]
    NoEvictablePage,

    #[error("invalid size class {0}")]
    InvalidSizeClass(u8),

    #[error("page {0:?} was freed or never allocated")]
    PageNotAllocated(PageId),

    #[error("not enough free space in page for a {0}-byte record")]
    PageFull(usize),

    #[error("invalid slot id {0}")]
    InvalidSlot(u32),

    #[error("syntax error: {0}")]
    Syntax(String),

    #[error("{0}")]
    Bind(String),

    #[error("{0}")]
    Execution(String),

    #[error(transparent)]
    Eval(#[from] crate::plan::EvalError),

    #[error("database is corrupt: {0}")]
    Corrupt(String),
}

pub type DbResult<T> = Result<T, DbError>;
