# grafile roadmap

This document tracks grafile from its v1 Cypher subset to full openCypher 9
conformance, plus the Neo4j extensions the project has chosen to support, and
the work that comes after. The [openCypher TCK](https://github.com/opencypher/openCypher/tree/main/tck)
is the conformance contract: a feature is "done" when the applicable TCK
scenarios pass without allow-list entries. Features the TCK does not exercise
are done when their unit and integration tests pass and the report does not
regress.

## Current state

- **Conformance:** 3844 of 3897 TCK scenarios pass (98.6%), which is every
  applicable scenario. The 53 allow-listed scenarios are 52 for registered
  test procedures (a non-goal) and one nested pattern comprehension.
- **Language:** every openCypher 9 clause, pattern, expression, aggregation
  and value type, plus Neo4j's schema DDL, constraints, fulltext indexes,
  `LOAD CSV`, `CALL { }` subqueries and `IN TRANSACTIONS`. The full list is in
  the [README](../README.md#what-is-supported).
- **Storage:** crash-safe rollback journal, per-page checksums, an integrity
  checker with rebuild, and files from every release since 0.2.0 checked in
  as compatibility fixtures.
- **Performance:** index seeks on bound values, spilling sorts, bitmap label
  intersection and bidirectional shortest paths. Numbers are in
  [benchmarks.md](benchmarks.md).

Known gaps, each failing with a clear `Unsupported` error:

- A pattern comprehension inside a list comprehension (one allow-listed
  scenario; a fix needs nested-plan evaluation).
- Nested `CALL { }` subqueries.
- `PROFILE`.

## Completed phases

| Phase | Delivered |
| --- | --- |
| 1. Core language | `UNION`, `SET +=`, aggregation with `DISTINCT`, map and list access; variable-length and named paths, `shortestPath`, pattern predicates and comprehensions; list comprehensions, quantifiers, `reduce`; `MERGE` conformance, `FOREACH`, `CALL … YIELD` for built-ins |
| 2. Function library | String, math, list and conversion functions following the TCK matrix; `stDev`, `percentileCont`/`percentileDisc` |
| 3. Temporal and spatial | `date`, `time`, `localtime`, `datetime`, `localdatetime`, `duration` and `point` values with IANA zones, arithmetic, truncation and `distance`; storage format minor 2 |
| 4. Semantic sweep | Null semantics, cross-type comparison and ordering, operator precedence, scope and aggregation rules, deleted-entity semantics, `EXISTS { }` |
| 5. Neo4j extensions | Index and constraint DDL (`IS UNIQUE`, `IS NOT NULL`, `IS NODE KEY`), `LOAD CSV`, label expressions; format minor 3 |
| 6. Bulk-load surface | Comment-aware script runner, `CALL { }` subqueries, `IN TRANSACTIONS`, fulltext indexes (format minor 4), the 1/100 seed script as acceptance fixture |
| 7. Integrity verification | `grafile check` and `--rebuild`, model-based property tests, id-boundary sweeps, interrupted-commit tests, cross-version fixtures, a clean check at the end of every test. Prompted by the 0.2.1 node-256 expansion bug |
| 8. Query performance | Runtime index seeks, a clean-page LRU (full seed load in 460 s), bitmap intersection, streaming `OPTIONAL MATCH` and variable-length expansion, bidirectional shortest paths, external merge sort, parallel index backfill. Columnar execution and SIMD were declined: scalar code already vectorizes |

Milestones reached:

| Milestone | Result |
| --- | --- |
| After Phases 1–2 | 2301 of 3897 scenarios (59.0%) |
| After Phase 3 | 3370 of 3897 scenarios (86.5%) |
| After Phase 4 | 3844 of 3897 scenarios (98.6%) |
| After Phase 5 | Allow-list holds only non-goals and one known limitation |
| After Phase 6 | 1/100 seed runs end to end |
| After Phase 7 | Checker clean on every suite, fixture and release file |
| After Phase 8 | All benchmark targets met (bitmap SIMD target withdrawn) |

The git history and [benchmarks.md](benchmarks.md) hold the detail for each
phase.

## Phase 9: Embedded production readiness [pending]

What an application needs to run grafile embedded in production, for example
inside a service on a small ARM board, with concurrent writes, report reads
and frequent backups.

Priorities:

- **High:** needed before an application can rely on grafile in production.
- **Medium:** removes a workaround that applications must otherwise build.
- **Low:** convenience or reach beyond the first embedding.

Items are ordered by implementation effort, easiest first.

### 9.1 Busy timeout — High [done]

Within one process, a writer that finds the writer slot taken fails at once
with `Busy`. Across processes, a lock request blocks until the other process
lets go, with no upper bound. Applications either write their own retry loop
or risk hanging behind a long transaction.

- Add `Connection::set_busy_timeout(duration)`, `grafile_busy_timeout()` in
  the C ABI and a `.timeout MS` shell command, mirroring SQLite. Opening
  takes a lock too, so `Connection::open_with_busy_timeout`,
  `grafile_open_v3()` and `--timeout MS` apply the timeout from the start.
- Retry lock acquisition with backoff until the timeout expires, then return
  `Busy`.
- Lock requests never block. The default timeout is zero, so contention
  fails at once with `Busy` in every case, as in SQLite.
- **Done when:** tests cover a writer waiting on another process's writer and
  on a long reader, within and past the timeout.

### 9.2 Regression suite from real workloads — High [done]

The node-256 bug returned wrong rows without any error. Model tests now cover
that class of bug, but they draw on random graphs, not on the shapes real
applications build.

- Add a `tests/workloads/` suite with schemas and queries taken from
  embedding applications: recursive expansion over variable-length
  patterns, idempotent `MERGE` on unique keys, transactional write bursts,
  and summary aggregations.
- Each workload asserts exact results against a reference computed outside
  grafile, and ends with a clean checker report.
- Run them at sizes that cross the fragment boundaries (more than 256 nodes
  per band, more than 65 536 ids).
- Delivered as four workloads (category hierarchy, MERGE upserts, order
  bursts, reports). The small sizes run with `cargo test`; the large ones
  run in CI with `cargo test --release --test workloads -- --ignored`, and
  each asserts its ids really cross the band. The suite found that reserved
  words were rejected as property keys after `.` (`line.order`), now fixed.

### 9.3 Online backup — High [done]

Copying the database file while a commit is in progress can produce a torn
copy, so today an application must stop writing to back up safely.

- Add `grafile backup SRC DST`, `Connection::backup(path)` and
  `grafile_backup()` in the C ABI.
- Copy a consistent snapshot page by page while holding a shared lock, so
  writers wait briefly instead of the application pausing them.
- Write to a temporary file, sync it, run the integrity checker on it, then
  rename it into place, so `DST` is never a partial file.
- **Done when:** a property test interleaves commits with a running backup
  and every backup opens with a clean checker report and equals a committed
  state.
- Delivered as `Pager::copy_to` (1 MiB sequential chunks read past the page
  cache under the shared lock) and `Database::backup`, plus `.backup FILE` in
  the shell. A backup is refused inside a transaction and onto the source
  file. A new destination gets the copy by a rename that syncs its directory
  on Unix (best effort, as in SQLite); an existing database is overwritten
  in place by `Pager::overwrite_from`, under its exclusive lock and rollback
  journal, so connections that have it open keep working.
  `tests/backup.rs` takes a backup after every commit while the next one
  runs and asserts each backup equals one committed state.

### 9.4 Decimal type — Medium [done]

Grafile has integers and floats only. Floats can't hold money exactly
(`0.1 + 0.2` returns `0.30000000000000004`), so applications store amounts as
integer cents and convert at every boundary.

- Add a fixed-point `Decimal` value with exact arithmetic, comparison and
  `sum`/`avg`, a `toDecimal()` conversion and a literal form.
- Add a record tag, an order-preserving index-key encoding, a JSON rendering
  and an FFI column kind. This bumps the format minor.
- openCypher and Neo4j have no decimal type, so this is a grafile extension,
  verified by unit and integration tests.
- Delivered on `rust_decimal` (96-bit mantissa, scale 0..=28) as record tag
  15 in format minor 5. Literals take an `m` suffix (`12.50m`); decimal with
  integer gives a decimal, decimal with float is a `TypeError`, and float
  functions (`sqrt`, `stDev`, ...) refuse decimals. Equality and ordering are
  numeric across all three types (`0.1 = 0.1m` through the float's shortest
  text), so index seeks and unique constraints treat `10`, `10.0` and
  `10.00m` as one value; the model tests store values in all three types.
  JSON and `grafile_column_text` (kind `GRAFILE_DECIMAL`) render the exact
  text. The cross-version fixture cannot hold decimals (older builds can't
  parse them); the 0.5.0 fixture will.
- Rules settled while hardening it:
  - Sums, differences and products keep their scale (`1.50m * 2` is `3.00`).
    Quotients, averages and negative powers drop trailing zeros
    (`10m / 4` is `2.5`), and results needing more than 28 fractional digits
    round there.
  - Literals and `toDecimal()` text are exact. Trailing fractional zeros past
    what fits are dropped; any other excess is an error. `toDecimal()` of a
    float nearer zero than 28 places rounds (`toDecimal(4e-29)` is `0`).
  - Row `DISTINCT` and `UNION` keep numeric types apart, as they did for
    `1` and `1.0`; aggregate `DISTINCT` unifies them.
  - Unique constraints compare numbers inside lists across types as well
    (`[1, 2]` collides with `[1.0m, 2]`). Each number costs a few index
    seeks, pruned to the types actually stored.
  - The same work fixed two older bugs: `DISTINCT`/`UNION` kept a duplicate
    when equal-ordering values of different types interleaved (`1, 1.0, 1`),
    and unique constraints let `[1, 2]` and `[1.0, 2]` coexist.

### 9.5 WAL mode — Medium

With the rollback journal, readers and the writer exclude each other while
the exclusive lock is held. A long report delays order writes, so
applications precompute summaries to keep reads short.

- Add a write-ahead log as an opt-in journal mode, so readers keep reading a
  consistent snapshot while a writer commits.
- Include checkpointing, recovery after a crash at any step, and checker
  coverage of the WAL.
- This is a storage format change: it follows [format.md](format.md) and
  bumps the format minor, and files in rollback mode stay readable.
- **Done when:** the interrupted-commit property tests pass in WAL mode, and
  a benchmark shows reads and commits running concurrently.

### 9.6 aarch64 and Raspberry Pi benchmarks — High [skipped]

Skipped for now: no Raspberry Pi is available to run on. Revisit when
hardware is at hand.

Every published number comes from an Apple M5. Small ARM boards are a natural
target for an embedded database, and their limits are unknown.

- Run the Criterion suites and the 1/100 seed load on a Raspberry Pi
  (aarch64 Linux), on both SD card and USB SSD storage.
- Record the results in [benchmarks.md](benchmarks.md) next to the M5
  numbers, including commit latency, which is dominated by `fsync`.
- Add an aarch64 Linux job to CI that builds and runs the test suite.

## Non-goals

- User-defined procedures and functions beyond built-ins.
- Remote `LOAD CSV` over HTTP (local files first; revisit on demand).
- GQL-only syntax beyond what openCypher 9 specifies.
- `db.schema.visualization()`: it returns virtual nodes and relationships,
  and grafile values can only reference stored entities.
- Lucene query syntax for fulltext, and `CALL {} IN TRANSACTIONS` inside
  explicit transactions.
- Language bindings in this repository beyond the C ABI and its examples:
  packages such as the Go bindings live in their own repositories, like
  `grafile_dart`.
- Online or incremental integrity checking during normal writes, and
  repairing primary records.
- The Phase 8 items declined for lack of a workload: a columnar pipeline,
  pager-parallel scans, bitmap OR/XOR/rank/select, batched expansion and
  group commits. A workload that needs one reopens it with a benchmark.

## Quality-of-life backlog

The conveniences listed against 0.3.0 have all shipped. New small items go
here.

## Sequencing rules

1. No feature ships without TCK coverage: a feature is done when its
   applicable scenarios pass and its allow-list entries are pruned in the
   same commit.
2. Each phase lands as conventional commits with tests; the TCK report must
   not regress between phases.
3. Storage-format changes follow `docs/format.md` and bump the format minor
   version; readers remain backward compatible.
4. Features the TCK does not exercise (DDL, fulltext, `CALL {}` subqueries,
   operator coercions, `stDev`) are planned here explicitly and verified by
   unit and integration tests; they must not regress the TCK report either.
5. Performance changes land with Criterion benchmark evidence: a vectorized or
   SIMD path ships only when it beats the scalar reference on the recorded
   machine, and the scalar path stays as the differential oracle.
6. Changes to storage, the incidence matrix or write paths land with
   checker coverage and a boundary case in the Phase 7 model tests. A
   release is cut only when every cross-version fixture opens with a clean
   checker report, and it adds its own fixture.
