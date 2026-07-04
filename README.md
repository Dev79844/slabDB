# SlabDB

A relational database built from scratch in Rust, following the design of
[Umbra](https://db.in.tum.de/~freitag/papers/p29-neumann-cidr20.pdf) (Neumann
& Freitag, CIDR 2020):

- **Variable-size buffer pool** — pages come in power-of-two size classes
  (64 KiB–8 MiB). Each class gets its own reserved virtual-memory region;
  a single global budget counts *resident* bytes, and eviction returns
  physical memory to the OS with `madvise` while the virtual slot stays
  reserved.
- **Query compilation to machine code** — plans will be compiled rather than
  interpreted (Cranelift backend planned), with an interpreter tier for
  low-latency startup.
- **Morsel-driven parallelism** — execution will parallelize over small
  tuple ranges ("morsels") pulled by worker threads, NUMA/core-count aware.

## Running

```sh
cargo test        # unit + concurrency tests
cargo run         # tiny demo: allocate, write, flush, re-read a page
```