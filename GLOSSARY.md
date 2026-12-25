# SlabDB

SlabDB is a relational database engine built from scratch in Rust, following
Umbra (Neumann & Freitag, CIDR 2020) and its lineage — HyPer and LeanStore.
This file is the glossary: the words we use for the concepts in this engine,
and the words we deliberately don't. It carries no implementation detail; the
plan lives in `ROADMAP.md`, the decisions in `docs/adr/`.

## Language

### Execution

**Pipeline**:
A maximal chain of operators a tuple can traverse without being materialised.
Pipelines are delimited by pipeline breakers.

**Pipeline breaker**:
An operator that must consume its entire input before producing output — a
hash-join build side, an aggregation, a sort. Ends the pipeline it consumes.

**Push-based execution**:
Tuples are pushed by the producer into the consumer's `consume` entry point,
rather than pulled by the consumer. The default and only operator model here.
_Avoid_: iterator model, Volcano, pull-based (used only to name what we rejected).

**Data-centric compilation**:
Compiling a pipeline into a single tight loop that keeps a tuple in registers
across every operator in that pipeline, instead of interpreting an operator
tree. Umbra's execution model and ours.
_Avoid_: JIT (imprecise — it says nothing about the tuple-at-a-time shape).

**Tuple-at-a-time**:
The granularity *above* the scan: one tuple flows through the whole pipeline
before the next begins.

**Block-at-a-time**:
The granularity *at and below* the scan: data-block decoding, decompression,
and SMA-based pruning operate over many values at once.
_Avoid_: vectorised execution — reserved for the operator model we rejected
(see `docs/adr/0001`), and using it for scan-level batching blurs the line
that decision drew.

**Morsel**:
A small, fixed-size range of tuples within a pipeline that a worker thread
claims as one unit of work. The unit of parallel scheduling.

**Sink**:
The end of a pipeline: a pipeline breaker's per-worker state. Workers fill
their own sinks without locks, and the sinks are merged when the pipeline ends.

### Storage

**Size class**:
One of the power-of-two page sizes the buffer manager supports (64 KiB–8 MiB),
each with its own reserved virtual-memory region.

**Resident bytes**:
Physical memory currently backing pages, counted against one global budget
across all size classes. The quantity eviction controls.
_Avoid_: pool size, cache size — both suggest a fixed frame count, which is
exactly the design we are not using.

**Frame**:
A slot in a size class's region that can hold one page.

**German string**:
The 16-byte string representation: 4-byte length, then either 12 inline bytes,
or a 4-byte prefix plus an 8-byte pointer (in memory) or offset (in a data
block). Umbra also tags the pointer with a 2-bit storage class; here the Rust
lifetime has that role.
Named for its origin in Umbra.
_Avoid_: Umbra string, short string optimisation.

**Data block**:
The unit of columnar table storage: a chunk of rows, per-column compressed,
carrying small materialised aggregates. The base-table format.
_Avoid_: page — a data block is not a B+-tree node (see below).

**Tail**:
The rows of a table that are not in a data block yet. It is kept in memory and
sealed into a data block when it is full, and at each checkpoint.

**Small materialised aggregate (SMA)**:
Per-data-block min/max (and related) summaries used to prune a block from a
scan without decoding it.
_Avoid_: zone map, min-max index.

**Node**:
A B+-tree node, stored in the slotted-page layout in `src/storage/page.rs`.
Distinct from a data block, and the reason "page" alone is ambiguous here.
