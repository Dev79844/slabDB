//! SlabDB: a relational database built from scratch, following Umbra's
//! design: variable-size buffer pool, columnar data blocks, German strings,
//! push-based pipelines, and morsel-driven parallelism.
//!
//! A statement flows through [`sql`] (text to syntax tree), [`binder`]
//! (names and types to a [`plan`]) and [`exec`] (pipelines over morsels).
//! [`db::Database`] ties them together.

pub mod binder;
pub mod buffer;
pub mod catalog;
pub mod db;
pub mod error;
pub mod exec;
pub mod plan;
pub mod sql;
pub mod storage;
pub mod string;
pub mod value;
