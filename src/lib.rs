//! SlabDB: a relational database built from scratch, following Umbra's
//! design: variable-size buffer pool, query compilation to machine code,
//! and morsel-driven parallelism.

pub mod buffer;
pub mod error;
pub mod storage;
