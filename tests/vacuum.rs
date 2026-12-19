//! VACUUM: the file shrinks, the data, ids and indexes stay the same, and a
//! failure or power loss at any point leaves a clean database.

mod support;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use grafile::ErrorCode;
use grafile::api::Connection;
use grafile::vfs::mem::{FaultConfig, MemVfs};
use grafile::vfs::{OpenMode, StdVfs};
use support::query;

/// Queries whose answers a vacuum must not change: every property, the
/// ids, index seeks, fulltext search, traversals and overflow values.
const SNAPSHOT: &[&str] = &[
    "MATCH (n) RETURN count(n), sum(id(n)), max(id(n))",
    "MATCH (p:Person) RETURN id(p), p.seed, p.email, p.bio ORDER BY id(p)",
    "MATCH (p:Person {email: 'p42@example.org'}) RETURN id(p), p.seed",
    "MATCH (p:Person) WHERE p.seed > 10 AND p.seed < 20 RETURN p.seed ORDER BY p.seed",
    "MATCH (a)-[r:KNOWS]->(b) RETURN count(r), sum(id(r)), sum(r.since), sum(b.seed - a.seed)",
    "MATCH ()-[r:KNOWS {since: 1990}]->() RETURN count(r)",
    "CALL db.index.fulltext.queryNodes('bios', 'quick') YIELD node RETURN count(node)",
    "MATCH (a:Person {seed: 2})-[:KNOWS*1..3]->(b) RETURN b.seed ORDER BY b.seed",
    "MATCH (d:Doc) RETURN d.n, size(d.body) ORDER BY d.n",
    "CALL db.labels() YIELD label RETURN label ORDER BY label",
];

/// Persons `1..=persons` (only even seeds with `only_even`), each knowing the
/// person two seeds on, with a unique email, an indexed seed, an indexed
/// relationship property, a fulltext-indexed bio and a few overflow values.
fn populate(conn: &mut Connection, persons: u32, only_even: bool) {
    for statement in [
        "CREATE CONSTRAINT person_email FOR (p:Person) REQUIRE p.email IS UNIQUE",
        "CREATE INDEX person_seed FOR (p:Person) ON (p.seed)",
        "CREATE INDEX knows_since FOR ()-[r:KNOWS]-() ON (r.since)",
        "CREATE FULLTEXT INDEX bios FOR (p:Person) ON EACH [p.bio]",
    ] {
        conn.execute(statement).expect(statement);
    }
    let filter = if only_even { "WHERE i % 2 = 0" } else { "" };
    conn.execute(&format!(
        "UNWIND range(1, {persons}) AS i WITH i {filter} \
         CREATE (:Person {{seed: i, email: 'p' + toString(i) + '@example.org', \
                          bio: CASE i % 3 WHEN 0 THEN 'the quick fox' ELSE 'a slow dog' END}})"
    ))
    .expect("persons");
    conn.execute(
        "MATCH (a:Person) MATCH (b:Person {seed: a.seed + 2}) \
         CREATE (a)-[:KNOWS {since: 1980 + a.seed % 20}]->(b)",
    )
    .expect("relationships");
    conn.execute(
        "UNWIND range(1, 4) AS n WITH n WHERE n % 2 = 0 OR NOT $even \
         CREATE (:Doc {n: n, body: reduce(s = '', x IN range(1, 600) | s + 'block ')})"
            .replace("$even", if only_even { "true" } else { "false" })
            .as_str(),
    )
    .expect("documents");
}

/// Delete the odd persons and documents, as `populate(.., true)` omits them.
fn delete_odd(conn: &mut Connection) {
    conn.execute("MATCH (n) WHERE coalesce(n.seed, n.n) % 2 = 1 DETACH DELETE n")
        .expect("delete");
}

fn snapshot(conn: &mut Connection) -> Vec<Vec<Vec<String>>> {
    SNAPSHOT.iter().map(|source| query(conn, source)).collect()
}

fn file_size(path: &Path) -> u64 {
    std::fs::metadata(path).expect("metadata").len()
}

fn assert_clean(conn: &mut Connection) {
    let report = conn.database_mut().check_integrity().expect("check");
    assert!(report.is_clean(), "{report}");
}

#[test]
fn vacuum_shrinks_the_file_and_keeps_data_ids_and_indexes() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("vacuum.db");
    let mut conn = Connection::create(&path).expect("create");
    populate(&mut conn, 20_000, false);
    delete_odd(&mut conn);
    let before = snapshot(&mut conn);
    let header = conn.database().header().clone();
    let size_before = file_size(&path);

    conn.vacuum().expect("vacuum");

    let size_after = file_size(&path);
    assert!(
        size_after < size_before * 2 / 3,
        "{size_before} -> {size_after} bytes"
    );
    let fresh_path = dir.path().join("fresh.db");
    let mut fresh = Connection::create(&fresh_path).expect("create fresh");
    populate(&mut fresh, 20_000, true);
    drop(fresh);
    let fresh_size = file_size(&fresh_path);
    assert!(
        size_after <= fresh_size + fresh_size / 10,
        "vacuumed {size_after} bytes, a fresh build of the survivors {fresh_size}"
    );

    assert_eq!(snapshot(&mut conn), before);
    let vacuumed = conn.database().header().clone();
    assert_eq!(vacuumed.next_node_id, header.next_node_id);
    assert_eq!(vacuumed.next_edge_id, header.next_edge_id);
    assert_eq!(vacuumed.uuid, header.uuid);
    assert_eq!(vacuumed.created_at, header.created_at);
    assert_eq!(vacuumed.format_minor, header.format_minor);
    assert_eq!(vacuumed.page_count * 8192, size_after);
    assert_clean(&mut conn);

    // Ids are never reused, and constraints still hold.
    let created = query(&mut conn, "CREATE (n:Person {email: 'new'}) RETURN id(n)");
    assert_eq!(created, vec![vec![header.next_node_id.to_string()]]);
    let duplicate = conn
        .execute("CREATE (:Person {email: 'p42@example.org'})")
        .expect_err("unique");
    assert_eq!(duplicate.code(), ErrorCode::Constraint);

    // A reopened connection reads the vacuumed file the same way.
    let current = snapshot(&mut conn);
    drop(conn);
    let mut reopened = Connection::open(&path).expect("reopen");
    assert_eq!(snapshot(&mut reopened), current);
    assert!(!dir.path().read_dir().expect("dir").any(|entry| {
        let name = entry.expect("entry").file_name();
        name.to_string_lossy().contains("vacuum-")
    }));
}

#[test]
fn connections_open_during_a_vacuum_read_the_new_file_next() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("shared.db");
    let mut conn = Connection::create(&path).expect("create");
    populate(&mut conn, 3_000, false);
    delete_odd(&mut conn);
    let mut other = Connection::open(&path).expect("open");
    let before = snapshot(&mut other);

    conn.vacuum().expect("vacuum");

    assert_eq!(snapshot(&mut other), before);
    other
        .execute("CREATE (:Person {email: 'later'})")
        .expect("write");
    assert_eq!(
        query(
            &mut conn,
            "MATCH (p:Person {email: 'later'}) RETURN count(p)"
        ),
        vec![vec!["1"]]
    );
    assert_clean(&mut other);
}

#[test]
fn vacuum_refuses_transactions_and_read_only_connections() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("refuse.db");
    let mut conn = Connection::create(&path).expect("create");
    conn.execute("CREATE (:A)").expect("seed");
    conn.begin().expect("begin");
    assert_eq!(conn.vacuum().expect_err("txn").code(), ErrorCode::Misuse);
    conn.rollback().expect("rollback");
    drop(conn);

    let mut read_only =
        Connection::open_with_vfs(Arc::new(StdVfs), &path, OpenMode::ReadOnly).expect("open");
    assert_eq!(
        read_only.vacuum().expect_err("read-only").code(),
        ErrorCode::ReadOnly
    );

    // A stream open on the connection keeps its rows.
    let mut conn = Connection::open(&path).expect("open");
    conn.execute("UNWIND range(1, 50) AS i CREATE (:B {i: i})")
        .expect("rows");
    let id = conn
        .open_stream("MATCH (b:B) RETURN b.i ORDER BY b.i", &Default::default())
        .expect("stream");
    assert!(conn.next_stream_row(id).expect("row").is_some());
    conn.vacuum().expect("vacuum");
    let mut rest = 0;
    while conn.next_stream_row(id).expect("row").is_some() {
        rest += 1;
    }
    assert_eq!(rest, 49);
}

/// A small database in memory with deletions to reclaim.
fn memory_database() -> (Arc<MemVfs>, Vec<Vec<Vec<String>>>) {
    let vfs = Arc::new(MemVfs::new());
    let mut conn =
        Connection::create_with_vfs(vfs.clone(), Path::new("faults.db"), 4096).expect("create");
    populate(&mut conn, 200, false);
    delete_odd(&mut conn);
    let expected = snapshot(&mut conn);
    (vfs, expected)
}

/// An independent copy of every file in `vfs`.
fn fork(vfs: &MemVfs) -> Arc<MemVfs> {
    let files: HashMap<PathBuf, Vec<u8>> = vfs.store().lock().expect("store").clone();
    Arc::new(MemVfs::from_store(Arc::new(Mutex::new(files))))
}

fn open_faults_db(vfs: &Arc<MemVfs>) -> Connection {
    Connection::open_with_vfs(vfs.clone(), Path::new("faults.db"), OpenMode::ReadWrite)
        .expect("open")
}

/// Every I/O operation of a vacuum fails in turn (torn or not): the vacuum
/// either completes or reports the error, and reopening always finds the
/// same data in a clean file with no temporary files left.
#[test]
fn a_failure_at_any_point_of_a_vacuum_keeps_the_database() {
    let (base, expected) = memory_database();
    let total = {
        let vfs = fork(&base);
        let mut conn = open_faults_db(&vfs);
        vfs.clear_fault();
        conn.vacuum().expect("vacuum");
        vfs.op_count()
    };
    assert!(total > 100, "{total} operations");
    for fail_after in 0..total {
        let vfs = fork(&base);
        let mut conn = open_faults_db(&vfs);
        vfs.inject_fault(FaultConfig {
            fail_after_ops: Some(fail_after),
            torn_write: fail_after % 2 == 1,
        });
        let outcome = conn.vacuum();
        vfs.clear_fault();

        // The connection that failed carries on, and so does a new one.
        let context = format!("fault after {fail_after}: {outcome:?}");
        assert_eq!(snapshot(&mut conn), expected, "{context}");
        let mut other = open_faults_db(&vfs);
        assert_eq!(snapshot(&mut other), expected, "{context}");
        let report = other.database_mut().check_integrity().expect("check");
        assert!(report.is_clean(), "{context}:\n{report}");
        let files: Vec<PathBuf> = vfs.store().lock().expect("store").keys().cloned().collect();
        assert_eq!(files, vec![PathBuf::from("faults.db")], "{context}");
    }
}

/// Power fails at points spread over a vacuum: writes not yet synced are
/// lost or torn at random, and the reopened database is still the same.
#[test]
fn power_loss_at_any_point_of_a_vacuum_keeps_the_database() {
    let (base, expected) = memory_database();
    let total = {
        let vfs = fork(&base);
        let mut conn = open_faults_db(&vfs);
        vfs.clear_fault();
        conn.vacuum().expect("vacuum");
        vfs.op_count()
    };
    let step = (total / 150).max(1);
    for cut in (0..=total).step_by(step as usize) {
        for seed in 0..3 {
            let vfs = fork(&base);
            vfs.track_power_loss();
            let mut conn = open_faults_db(&vfs);
            vfs.inject_fault(FaultConfig {
                fail_after_ops: Some(cut),
                torn_write: false,
            });
            let _ = conn.vacuum();
            drop(conn);
            let disk = Arc::new(MemVfs::from_store(vfs.power_loss(seed)));
            let mut recovered = Connection::open_with_vfs(
                disk.clone(),
                Path::new("faults.db"),
                OpenMode::ReadWrite,
            )
            .unwrap_or_else(|err| panic!("cut {cut}, seed {seed}: {err}"));
            let context = format!("power lost after {cut} operations, seed {seed}");
            assert_eq!(snapshot(&mut recovered), expected, "{context}");
            let report = recovered.database_mut().check_integrity().expect("check");
            assert!(report.is_clean(), "{context}:\n{report}");
        }
    }
}

/// Every record of a database, with ids, in a stable order.
const DUMP: &[&str] = &[
    "MATCH (n) RETURN id(n), labels(n), properties(n) ORDER BY id(n)",
    "MATCH (a)-[r]->(b) RETURN id(r), type(r), id(a), id(b), properties(r) ORDER BY id(r)",
    "MATCH (p:Person) WHERE p.age = 42 RETURN p.email ORDER BY p.email",
    "MATCH ()-[r:KNOWS {since: 2005}]->() RETURN count(r)",
    "SHOW INDEXES YIELD name RETURN name ORDER BY name",
    "SHOW CONSTRAINTS YIELD name RETURN name ORDER BY name",
];

/// Databases written by every release vacuum into the same records, which
/// stay readable and pass the integrity check.
#[test]
fn release_fixtures_vacuum_cleanly() {
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/versions");
    let dir = tempfile::tempdir().expect("tempdir");
    let mut vacuumed = 0;
    for entry in std::fs::read_dir(&fixtures).expect("fixtures") {
        let fixture = entry.expect("entry").path();
        if fixture.extension().is_none_or(|ext| ext != "grafile") {
            continue;
        }
        // A copy, so the checked-in file is never modified.
        let path = dir.path().join(fixture.file_name().expect("name"));
        std::fs::copy(&fixture, &path).expect("copy fixture");
        let mut conn = Connection::open(&path).expect("open");
        let dump = |conn: &mut Connection| -> Vec<Vec<Vec<String>>> {
            DUMP.iter().map(|source| query(conn, source)).collect()
        };
        let before = dump(&mut conn);
        let format_minor = conn.database().header().format_minor;

        conn.vacuum()
            .unwrap_or_else(|err| panic!("{}: {err}", fixture.display()));

        assert_eq!(dump(&mut conn), before, "{}", fixture.display());
        assert_eq!(conn.database().header().format_minor, format_minor);
        assert_clean(&mut conn);
        vacuumed += 1;
    }
    assert!(vacuumed >= 5, "{vacuumed} fixtures");
}
