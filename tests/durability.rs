//! Storage limits an embedded device runs into: a full disk and power loss
//! in the middle of statement-level writes.

mod support;

use std::path::Path;
use std::sync::Arc;

use grafile::ErrorCode;
use grafile::api::{Connection, Params};
use grafile::vfs::OpenMode;
use grafile::vfs::mem::{FaultConfig, MemVfs};

const PATH: &str = "durable.db";

/// A database with an index and `nodes` committed `Person` nodes.
fn seeded(vfs: &Arc<MemVfs>, nodes: u32) -> Connection {
    let mut conn = Connection::create_with_vfs(vfs.clone(), Path::new(PATH), 4096).expect("create");
    conn.execute("CREATE INDEX person_seed FOR (p:Person) ON (p.seed)")
        .expect("index");
    conn.execute(&format!(
        "UNWIND range(1, {nodes}) AS i CREATE (:Person {{seed: i, name: 'p' + toString(i)}})"
    ))
    .expect("seed");
    conn
}

/// Total bytes of every file in the VFS.
fn used_bytes(vfs: &MemVfs) -> u64 {
    vfs.store()
        .lock()
        .expect("store")
        .values()
        .map(|data| data.len() as u64)
        .sum()
}

/// Count `Person` nodes and assert a clean integrity report.
fn count_and_check(conn: &mut Connection) -> i64 {
    let report = conn
        .database_mut()
        .check_integrity()
        .expect("integrity check runs");
    assert!(report.is_clean(), "{report}");
    let rows = conn
        .query("MATCH (p:Person) RETURN count(p)", &Params::new())
        .expect("count");
    match rows.rows()[0][0] {
        grafile::record::Value::Int(count) => count,
        ref other => panic!("count returned {other:?}"),
    }
}

#[test]
fn a_full_disk_fails_writes_with_full_and_keeps_the_last_commit() {
    let mut failures = 0;
    for spare_kib in (0..96).step_by(4) {
        let vfs = Arc::new(MemVfs::new());
        let mut conn = seeded(&vfs, 200);
        vfs.set_quota(Some(used_bytes(&vfs) + spare_kib * 1024));

        let outcome = conn.execute(
            "UNWIND range(1000, 1600) AS i CREATE (:Person {seed: i, name: 'grown' + toString(i)})",
        );

        let expected = match outcome {
            Ok(()) => 801,
            Err(err) => {
                assert_eq!(err.code(), ErrorCode::Full, "{err}");
                failures += 1;
                200
            }
        };
        assert_eq!(count_and_check(&mut conn), expected);
        drop(conn);
        vfs.set_quota(None);
        let mut reopened =
            Connection::open_with_vfs(vfs.clone(), Path::new(PATH), OpenMode::ReadWrite)
                .expect("reopen");
        assert_eq!(count_and_check(&mut reopened), expected);
        reopened
            .execute("CREATE (:Person {seed: -1, name: 'after'})")
            .expect("writes work once space is freed");
        assert_eq!(count_and_check(&mut reopened), expected + 1);
    }
    assert!(failures > 0, "the quota never bit");
}

#[test]
fn a_tiny_page_cache_still_commits_and_rolls_back_large_transactions() {
    let vfs = Arc::new(MemVfs::new());
    let mut conn = seeded(&vfs, 100);
    conn.set_cache_size(8);
    assert_eq!(conn.cache_size(), 8);
    let grow = "UNWIND range(1, 5000) AS i \
                CREATE (a:Person {seed: 1000 + i, name: 'big' + toString(i)})\
                -[:KNOWS]->(:Person {seed: 100000 + i, name: 'friend'})";

    conn.begin().expect("begin");
    conn.execute(grow).expect("grow");
    conn.rollback().expect("rollback");
    let after_rollback = count_and_check(&mut conn);
    conn.begin().expect("begin");
    conn.execute(grow).expect("grow");
    conn.commit().expect("commit");

    assert_eq!(after_rollback, 100);
    assert_eq!(count_and_check(&mut conn), 10_100);
    drop(conn);
    let mut reopened =
        Connection::open_with_vfs(vfs, Path::new(PATH), OpenMode::ReadWrite).expect("reopen");
    assert_eq!(count_and_check(&mut reopened), 10_100);
}

#[test]
fn power_loss_during_a_statement_keeps_the_old_or_new_state() {
    let mut crash_points = 0;
    for fail_after in (0..).step_by(3) {
        let vfs = Arc::new(MemVfs::new());
        let mut conn = seeded(&vfs, 300);
        vfs.track_power_loss();
        vfs.inject_fault(FaultConfig {
            fail_after_ops: Some(fail_after),
            torn_write: true,
        });

        let committed = conn
            .execute("MATCH (p:Person) WHERE p.seed % 2 = 0 DETACH DELETE p")
            .is_ok();
        let finished = !vfs.fault_tripped();
        drop(conn);

        for outage in 0..6 {
            let disk = Arc::new(MemVfs::from_store(vfs.power_loss(outage)));
            let mut reopened =
                Connection::open_with_vfs(disk, Path::new(PATH), OpenMode::ReadWrite)
                    .unwrap_or_else(|err| panic!("op {fail_after}, outage {outage}: {err}"));
            let count = count_and_check(&mut reopened);
            assert!(
                count == 300 || count == 150,
                "op {fail_after}: {count} nodes"
            );
            assert!(!committed || count == 150, "op {fail_after}: lost a commit");
        }
        crash_points += 1;
        if finished {
            break;
        }
    }
    assert!(
        crash_points > 10,
        "only {crash_points} crash points exercised"
    );
}
