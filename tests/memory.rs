//! Peak heap use of large operations under the default settings, which
//! must fit a board with 512 MB of RAM.
//!
//! A counting global allocator measures every byte the process allocates.
//! This file holds a single test, so no other test shares the process and
//! the scenarios run one after another.

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};

use grafile::api::{Connection, Params};

/// Heap budget per connection with default settings.
const BUDGET: usize = 64 << 20;

static CURRENT: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

/// Forwards to the system allocator, tracking live and peak bytes.
struct Counting;

fn grew(bytes: usize) {
    let now = CURRENT.fetch_add(bytes, Ordering::Relaxed) + bytes;
    PEAK.fetch_max(now, Ordering::Relaxed);
}

// SAFETY: every method forwards to `System` with the caller's arguments
// unchanged, so `System`'s guarantees carry over; the counters are plain
// atomics and never touch the allocation.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let ptr = unsafe { System.alloc(layout) };
        if !ptr.is_null() {
            grew(layout.size());
        }
        ptr
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        let ptr = unsafe { System.alloc_zeroed(layout) };
        if !ptr.is_null() {
            grew(layout.size());
        }
        ptr
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) };
        CURRENT.fetch_sub(layout.size(), Ordering::Relaxed);
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let new_ptr = unsafe { System.realloc(ptr, layout, new_size) };
        if !new_ptr.is_null() {
            CURRENT.fetch_sub(layout.size(), Ordering::Relaxed);
            grew(new_size);
        }
        new_ptr
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

/// Run `scenario` and return the most heap it held above what was live
/// when it started.
fn peak_heap_of(scenario: impl FnOnce()) -> usize {
    let baseline = CURRENT.load(Ordering::Relaxed);
    PEAK.store(baseline, Ordering::Relaxed);
    scenario();
    PEAK.load(Ordering::Relaxed) - baseline
}

fn run(conn: &mut Connection, source: &str) -> Vec<Vec<grafile::record::Value>> {
    let rows = conn
        .query(source, &Params::new())
        .unwrap_or_else(|err| panic!("{source}: {err}"));
    rows.rows().to_vec()
}

/// Stream every row of `source`, keeping none, and return how many there
/// were.
fn stream_count(conn: &mut Connection, source: &str) -> usize {
    let stream = conn
        .stream(source, &Params::new())
        .unwrap_or_else(|err| panic!("{source}: {err}"));
    let mut rows = 0;
    for row in stream {
        row.unwrap_or_else(|err| panic!("{source}: {err}"));
        rows += 1;
    }
    rows
}

#[test]
fn large_operations_stay_within_the_heap_budget() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut conn = Connection::create(dir.path().join("memory.grafile")).expect("create");
    run(
        &mut conn,
        "CREATE INDEX person_seed FOR (p:Person) ON (p.seed)",
    );

    let import = peak_heap_of(|| {
        run(
            &mut conn,
            "UNWIND range(1, 300000) AS i \
             CREATE (:Person {seed: i, name: 'person number ' + toString(i)})",
        );
    });
    let sort = peak_heap_of(|| {
        let rows = run(
            &mut conn,
            "MATCH (p:Person) WITH p.name AS name ORDER BY name DESC RETURN count(name)",
        );
        assert_eq!(rows, vec![vec![grafile::record::Value::Int(300_000)]]);
    });

    let million_sort = peak_heap_of(|| {
        let rows = run(
            &mut conn,
            "UNWIND range(1, 1000000) AS x WITH x ORDER BY (x * 7919) % 1000003 \
             RETURN count(x)",
        );
        assert_eq!(rows, vec![vec![grafile::record::Value::Int(1_000_000)]]);
    });

    let scan = "MATCH (p:Person) RETURN p.name, p.seed";
    let collected_scan = peak_heap_of(|| {
        let rows = conn.query(scan, &Params::new()).expect("scan");
        assert_eq!(rows.len(), 300_000);
    });
    let streamed_scan = peak_heap_of(|| assert_eq!(stream_count(&mut conn, scan), 300_000));
    let streamed_range = peak_heap_of(|| {
        let rows = stream_count(&mut conn, "UNWIND range(1, 1000000) AS x RETURN x");
        assert_eq!(rows, 1_000_000);
    });

    let unique_backfill = peak_heap_of(|| {
        run(
            &mut conn,
            "CREATE CONSTRAINT person_name FOR (p:Person) REQUIRE p.name IS UNIQUE",
        );
    });
    let fulltext_backfill = peak_heap_of(|| {
        run(
            &mut conn,
            "CREATE FULLTEXT INDEX person_names FOR (p:Person) ON EACH [p.name]",
        );
    });
    run(&mut conn, "MATCH (p:Person) WHERE p.seed % 2 = 0 DELETE p");
    let vacuum = peak_heap_of(|| conn.vacuum().expect("vacuum"));

    let report = conn.database_mut().check_integrity().expect("check");
    assert!(report.is_clean(), "{report}");
    let mib = |bytes: usize| bytes as f64 / f64::from(1 << 20);
    eprintln!(
        "peak heap: import {:.1} MiB, sort {:.1} MiB, 1M-row sort {:.1} MiB, \
         300k-row scan {:.1} MiB collected / {:.1} MiB streamed, \
         1M-row range streamed {:.2} MiB, unique backfill {:.1} MiB, \
         fulltext backfill {:.1} MiB, vacuum {:.1} MiB",
        mib(import),
        mib(sort),
        mib(million_sort),
        mib(collected_scan),
        mib(streamed_scan),
        mib(streamed_range),
        mib(unique_backfill),
        mib(fulltext_backfill),
        mib(vacuum)
    );
    assert!(
        import < BUDGET,
        "300k-node import peaked at {:.1} MiB",
        mib(import)
    );
    assert!(
        sort < BUDGET,
        "300k-row sort peaked at {:.1} MiB",
        mib(sort)
    );
    assert!(
        million_sort < BUDGET,
        "1M-row sort peaked at {:.1} MiB",
        mib(million_sort)
    );
    // Filling indexes from existing records sorts their entries within
    // the sort budget, spilling the rest to disk.
    for (scenario, peak) in [
        ("unique index backfill", unique_backfill),
        ("fulltext index backfill", fulltext_backfill),
        ("vacuum", vacuum),
    ] {
        assert!(peak < BUDGET, "{scenario} peaked at {:.1} MiB", mib(peak));
    }
    // A collected result grows with its rows; a streamed one holds a row at
    // a time, plus the scan's node ids and the page cache.
    assert!(
        streamed_scan * 4 < collected_scan,
        "streaming saved too little: {:.1} MiB streamed, {:.1} MiB collected",
        mib(streamed_scan),
        mib(collected_scan)
    );
    assert!(
        streamed_range < 1 << 20,
        "streaming 1M generated rows peaked at {:.2} MiB",
        mib(streamed_range)
    );
}
