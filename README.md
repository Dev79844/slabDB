# SlabDB

SlabDB is a cloud-native, object-storage–backed storage engine built from scratch in C++.  
It takes inspiration from LevelDB, RocksDB, SlateDB, DuckDB, Tantivy, and HNSW-based vector indexes — but is designed to be simple, modular, and modern.

At its core, SlabDB is:

- **An LSM-based key–value storage engine** with memtables, WAL, and immutable SST segments.
- **Object-storage–first**: S3/MinIO/GCS become the durable source of truth; local disk acts as a performance cache.
- **Modular indexing system** for point lookups, range scans, full-text search, and approximate nearest neighbor (ANN).
- **A SQL query layer** that parses SQL and compiles it into low-level operations over LSM tables and secondary indexes.

SlabDB is not trying to be a general-purpose distributed database. It is for learning purposes.

- Cloud-native LSM designs
- Multi-index query planning
- ANN + FTS integration
- Custom SQL execution engines
- Modern C++ systems development

## Project Goals

- Build a readable, approachable LSM implementation in C++
- Use object storage as the durable ground-truth without assuming local disk persistence
- Add pluggable index types (secondary, inverted, ANN)
- Expose a SQL interface through a custom execution engine
- Support multi-node safe compaction using object-store semantics
- Keep the codebase educational, modular, and well-tested