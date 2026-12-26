# SlabDB

A relational database built from scratch in Rust, following the design of
[Umbra](https://db.in.tum.de/~freitag/papers/p29-neumann-cidr20.pdf) (Neumann
& Freitag, CIDR 2020):

- **Variable-size buffer pool** — pages come in power-of-two size classes
  (64 KiB–8 MiB). Each class gets its own reserved virtual-memory region;
  a single global budget counts *resident* bytes, and eviction returns
  physical memory to the OS with `madvise` while the virtual slot stays
  reserved.
- **Columnar data blocks** — a table is a list of blocks of up to 65,536
  rows. Min/max aggregates (SMAs) per column let a scan skip blocks.
- **German strings** — 16 bytes, with short strings inline and a prefix that
  settles most comparisons.
- **Morsel-driven parallelism** — push-based pipelines run on all cores;
  worker threads claim one data block at a time.

Queries are interpreted today. Compilation to machine code, through our own
query IR and a direct backend, is the last milestone. See
[ROADMAP.md](./ROADMAP.md) for the status of each part.

## Running

```sh
cargo test                    # unit, SQL and small TPC-H tests
cargo test --release          # also all 22 TPC-H queries at scale factor 1
cargo bench                   # all 22 TPC-H queries; TPCH_SCALE=0.1 for less data
cargo run --release           # SQL shell; the database is in ./data
cargo run --release -- DIR 64 # another directory, 64 MiB buffer pool
```

```sql
CREATE TABLE city (id BIGINT, name TEXT, area DOUBLE, founded DATE, capital BOOL);
INSERT INTO city VALUES (1, 'Munich', 310.7, date '1158-06-14', false);
COPY city FROM 'cities.csv' DELIMITER ',' HEADER;
SELECT capital, count(*), avg(area) FROM city GROUP BY capital ORDER BY 2 DESC LIMIT 5;
CHECKPOINT;
```

## TPC-H

The 22 queries are in [`tpch/`](./tpch). Their results at scale factor 1 agree
with the official answers. The text differs from the specification in these
points, so the times are not official TPC-H results:

- The `FROM` lists have a different order, because there is no optimizer.
- The columns are `DOUBLE` and `TEXT`, not `DECIMAL` and `CHAR`. Q6 has 0.05
  and 0.07 as literals, because `0.06 + 0.01` is less than 0.07 in binary
  floating point.
- Q13 names its columns in the subquery, and Q15 uses `WITH`, not a view.

## Limits of the MVP

- Data is safe only after `CHECKPOINT` or a clean exit. There is no WAL yet,
  and a crash during a checkpoint can lose data.
- There is no `UPDATE`, `DELETE`, `DROP`, `SELECT DISTINCT`, right or full
  outer join, `DECIMAL` or index.
- A subquery can use columns of the query directly around it, only in `WHERE`.
  `EXISTS` and `IN (SELECT ...)` cannot be part of an `OR`. A subquery that
  gives one value must be an aggregate.
- Joins run in the order of the `FROM` list. Name small tables first.
- Hash tables and sorts use heap memory outside the buffer pool budget, and do
  not spill to disk.
- The table list must fit in one 64 KiB page, which is some thousands of data
  blocks in total.
