//! Several connections on one file: each sees the others' commits, both data
//! and schema, and builds on them without damaging the file.

mod support;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use grafile::ErrorCode;
use grafile::api::Connection;
use grafile::vfs::{OpenMode, StdVfs};
use support::query;

/// Long enough that no connection gives up while another holds the lock.
const WAIT: Duration = Duration::from_secs(30);

/// Enough nodes to split the node tree's root several times.
const INSERT_FOO: &str = "UNWIND range(1, 3000) AS i CREATE (:Foo {i: i})";

fn open(path: &Path) -> Connection {
    Connection::open_with_busy_timeout(Arc::new(StdVfs), path, OpenMode::ReadWrite, WAIT)
        .expect("open")
}

/// A new database holding one `:Seed` node, inside `dir`.
fn create(dir: &tempfile::TempDir) -> PathBuf {
    let path = dir.path().join("shared.db");
    Connection::create(&path)
        .expect("create")
        .execute("CREATE (:Seed)")
        .expect("seed");
    path
}

/// The single value of a one-row, one-column query.
fn scalar(conn: &mut Connection, source: &str) -> String {
    let rows = query(conn, source);
    let [row] = &rows[..] else {
        panic!("one row expected from {source}, got {rows:?}");
    };
    row[0].clone()
}

fn assert_clean(path: &Path) {
    let mut conn = open(path);
    let report = conn.database_mut().check_integrity().expect("check");
    assert!(report.is_clean(), "{report}");
}

#[test]
fn reads_see_commits_that_move_roots_and_add_labels() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = create(&dir);
    let mut writer = open(&path);
    let mut reader = open(&path);
    assert_eq!(scalar(&mut reader, "MATCH (n) RETURN count(n)"), "1");

    writer.execute(INSERT_FOO).expect("insert");

    assert_eq!(scalar(&mut reader, "MATCH (n:Foo) RETURN count(n)"), "3000");
    assert_eq!(scalar(&mut reader, "MATCH (n) RETURN count(n)"), "3001");
}

#[test]
fn writes_build_on_commits_from_another_connection() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = create(&dir);
    let mut first = open(&path);
    let mut second = open(&path);
    assert_eq!(scalar(&mut second, "MATCH (n) RETURN count(n)"), "1");

    first.execute(INSERT_FOO).expect("first writes");
    second
        .execute("UNWIND range(1, 50) AS i CREATE (:Bar {i: i})")
        .expect("second writes on top");
    first
        .execute("UNWIND range(1, 10) AS i CREATE (:Baz {i: i})")
        .expect("first writes on top again");

    let mut fresh = open(&path);
    for (label, count) in [("Foo", "3000"), ("Bar", "50"), ("Baz", "10")] {
        let source = format!("MATCH (n:{label}) RETURN count(n)");
        assert_eq!(scalar(&mut fresh, &source), count, "{label}");
    }
    drop((first, second, fresh));
    assert_clean(&path);
}

#[test]
fn constraints_created_and_dropped_elsewhere_are_enforced() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = create(&dir);
    let mut admin = open(&path);
    let mut app = open(&path);
    app.execute("CREATE (:K {id: 1})")
        .expect("before the constraint");

    admin
        .execute("CREATE CONSTRAINT k_id FOR (n:K) REQUIRE n.id IS UNIQUE")
        .expect("constraint");
    let err = app
        .execute("CREATE (:K {id: 1})")
        .expect_err("the constraint applies");
    assert_eq!(err.code(), ErrorCode::Constraint, "{err}");

    admin.execute("DROP CONSTRAINT k_id").expect("drop");
    app.execute("CREATE (:K {id: 1})")
        .expect("the constraint is gone");
    assert_eq!(scalar(&mut app, "MATCH (n:K) RETURN count(n)"), "2");
    drop((admin, app));
    assert_clean(&path);
}

#[test]
fn fulltext_index_created_elsewhere_is_queryable() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = create(&dir);
    let mut admin = open(&path);
    let mut app = open(&path);
    assert_eq!(scalar(&mut app, "MATCH (n) RETURN count(n)"), "1");

    admin
        .execute("CREATE FULLTEXT INDEX doc_body FOR (n:Doc) ON EACH [n.body]")
        .expect("index");
    admin
        .execute("CREATE (:Doc {body: 'graph storage'}), (:Doc {body: 'other'})")
        .expect("docs");

    assert_eq!(
        scalar(
            &mut app,
            "CALL db.index.fulltext.queryNodes('doc_body', 'graph') YIELD node \
             RETURN count(node)"
        ),
        "1"
    );
    let plan = query(
        &mut app,
        "EXPLAIN CALL db.index.fulltext.queryNodes('doc_body', 'graph') YIELD node \
         RETURN node",
    );
    assert!(!plan.is_empty());
}

#[test]
fn an_explicit_transaction_starts_from_the_latest_commit() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = create(&dir);
    let mut first = open(&path);
    let mut second = open(&path);
    assert_eq!(scalar(&mut second, "MATCH (n) RETURN count(n)"), "1");
    first.execute(INSERT_FOO).expect("insert");

    second.begin().expect("begin");
    assert_eq!(scalar(&mut second, "MATCH (n:Foo) RETURN count(n)"), "3000");
    second.execute("CREATE (:Bar)").expect("write");
    second.commit().expect("commit");

    assert_eq!(scalar(&mut first, "MATCH (n) RETURN count(n)"), "3002");
    drop((first, second));
    assert_clean(&path);
}

/// Whether or not the other writer lands between two batches, the batched
/// statement either finishes or stops with `Busy`, and the file stays clean
/// with only whole batches committed.
#[test]
fn batched_transactions_stay_consistent_with_another_writer() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = create(&dir);

    let outcome = std::thread::scope(|scope| {
        let interloper = scope.spawn(|| {
            let mut conn = open(&path);
            for _ in 0..50 {
                conn.execute("CREATE (:Other)").expect("other writer");
            }
        });
        let mut batched = open(&path);
        let outcome = batched.execute(
            "UNWIND range(1, 2000) AS i \
             CALL { WITH i CREATE (:Batch {i: i}) } IN TRANSACTIONS OF 10 ROWS",
        );
        interloper.join().expect("interloper");
        outcome
    });

    if let Err(err) = &outcome {
        assert_eq!(err.code(), ErrorCode::Busy, "{err}");
    }
    let mut conn = open(&path);
    let batches: u32 = scalar(&mut conn, "MATCH (n:Batch) RETURN count(n)")
        .parse()
        .expect("count");
    assert_eq!(batches % 10, 0, "a partial batch was committed");
    if outcome.is_ok() {
        assert_eq!(batches, 2000);
    }
    assert_eq!(scalar(&mut conn, "MATCH (n:Other) RETURN count(n)"), "50");
    drop(conn);
    assert_clean(&path);
}

#[test]
fn record_reads_see_values_another_connection_rewrote() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = create(&dir);
    let mut writer = open(&path);
    let mut reader = open(&path);
    writer.execute(INSERT_FOO).expect("insert");
    // The scan leaves the reader remembering a leaf of the node tree; the
    // writer then rewrites the same records in place.
    assert_eq!(
        scalar(&mut reader, "MATCH (n:Foo) RETURN sum(n.i)"),
        "4501500"
    );
    writer
        .execute("MATCH (n:Foo) SET n.i = n.i + 1")
        .expect("update");
    assert_eq!(
        scalar(&mut reader, "MATCH (n:Foo) RETURN sum(n.i)"),
        "4504500"
    );
    assert_eq!(
        scalar(&mut reader, "MATCH (n:Foo {i: 3001}) RETURN count(n)"),
        "1"
    );
    writer
        .execute("MATCH (n:Foo) WHERE n.i % 2 = 0 DETACH DELETE n")
        .expect("delete");
    assert_eq!(scalar(&mut reader, "MATCH (n:Foo) RETURN count(n)"), "1500");
    assert_eq!(
        scalar(&mut reader, "MATCH (n:Foo) RETURN sum(n.i)"),
        "2253000"
    );
    assert_clean(&path);
}

#[test]
fn writers_exclude_each_other_under_different_path_spellings() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = create(&dir);
    let respelled = dir.path().join(".").join("shared.db");
    let mut first = open(&path);
    let mut second = Connection::open_with_busy_timeout(
        Arc::new(StdVfs),
        &respelled,
        OpenMode::ReadWrite,
        Duration::ZERO,
    )
    .expect("open");
    first.begin().expect("begin");
    first.execute("CREATE (:First)").expect("write");
    let err = second
        .execute("CREATE (:Second)")
        .expect_err("writer slot is held");
    assert_eq!(err.code(), ErrorCode::Busy, "{err}");
    first.commit().expect("commit");
    second
        .execute("CREATE (:Second)")
        .expect("write after commit");
    assert_eq!(scalar(&mut first, "MATCH (n) RETURN count(n)"), "3");
    assert_clean(&path);
}

/// Set for the child process of `journal_stays_beside_a_relatively_opened_database`.
const CHDIR_CHILD: &str = "GRAFILE_TEST_CHDIR_CHILD";

/// Child entry point: opens `rel.db` relative to its starting directory,
/// then changes directory before writing. Under a normal `cargo test` run
/// the variable is unset and this returns at once.
#[test]
fn chdir_child() {
    let Ok(elsewhere) = std::env::var(CHDIR_CHILD) else {
        return;
    };
    let home = std::env::current_dir().expect("cwd");
    let mut conn = Connection::create(Path::new("rel.db")).expect("create relative");
    std::env::set_current_dir(&elsewhere).expect("chdir");
    conn.begin().expect("begin");
    conn.execute("CREATE (:Moved)").expect("write");
    assert!(
        home.join("rel.db-journal").exists(),
        "the open transaction's journal sits beside the database"
    );
    assert!(!Path::new(&elsewhere).join("rel.db-journal").exists());
    conn.commit().expect("commit");
    assert!(!home.join("rel.db-journal").exists(), "commit removed it");
    // A second connection opened by the same relative name now resolves
    // elsewhere: it is another file, not a second writer on this one.
    assert!(Connection::open(Path::new("rel.db")).is_err());
    conn.execute("CREATE (:Moved)").expect("autocommit write");
}

#[test]
fn journal_stays_beside_a_relatively_opened_database() {
    let dir = tempfile::tempdir().expect("tempdir");
    let elsewhere = dir.path().join("elsewhere");
    std::fs::create_dir(&elsewhere).expect("mkdir");
    let status = std::process::Command::new(std::env::current_exe().expect("test binary"))
        .args(["--exact", "chdir_child", "--test-threads=1", "--nocapture"])
        .current_dir(dir.path())
        .env(CHDIR_CHILD, &elsewhere)
        .status()
        .expect("spawn child");
    assert!(status.success(), "child failed: {status}");
    let path = dir.path().join("rel.db");
    let mut conn = open(&path);
    assert_eq!(scalar(&mut conn, "MATCH (n:Moved) RETURN count(n)"), "2");
    assert_eq!(std::fs::read_dir(&elsewhere).expect("list").count(), 0);
    assert_clean(&path);
}

/// A writer that opened the database through a symlink keeps its journal
/// beside the real file, where a connection opening that file looks for it.
#[cfg(unix)]
#[test]
fn journal_of_a_symlinked_database_sits_beside_the_real_file() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = create(&dir);
    let links = dir.path().join("links");
    std::fs::create_dir(&links).expect("mkdir");
    let link = links.join("link.db");
    std::os::unix::fs::symlink(&path, &link).expect("symlink");
    let mut writer = open(&link);
    writer.begin().expect("begin");
    writer.execute("CREATE (:ThroughLink)").expect("write");
    assert!(dir.path().join("shared.db-journal").exists());
    assert!(!links.join("link.db-journal").exists());
    writer.commit().expect("commit");
    let mut reader = open(&path);
    assert_eq!(
        scalar(&mut reader, "MATCH (n:ThroughLink) RETURN count(n)"),
        "1"
    );
    assert_clean(&path);
}

/// A writer whose inserts split an index root moves it; another connection
/// must follow the move, or its seeks see only the old root's part of the
/// tree and miss rows (and duplicate keys).
#[test]
fn index_roots_moved_by_another_connection_are_followed() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = create(&dir);
    let mut writer = open(&path);
    writer
        .execute("CREATE CONSTRAINT p_seed FOR (n:P) REQUIRE n.seed IS UNIQUE")
        .expect("constraint");
    writer
        .execute("CREATE INDEX r_w FOR ()-[r:R]-() ON (r.w)")
        .expect("edge index");
    writer
        .execute("CREATE FULLTEXT INDEX p_text FOR (n:P) ON EACH [n.text]")
        .expect("fulltext index");
    writer
        .execute("CREATE (:P {seed: 0, text: 'word0'})-[:R {w: 0}]->(:Q)")
        .expect("first rows");
    let mut reader = open(&path);
    assert_eq!(
        scalar(&mut reader, "MATCH (n:P {seed: 0}) RETURN count(n)"),
        "1"
    );
    assert_eq!(
        scalar(&mut reader, "MATCH ()-[r:R {w: 0}]->() RETURN count(r)"),
        "1"
    );

    writer
        .execute(
            "UNWIND range(1, 20000) AS i \
             CREATE (:P {seed: i, text: 'word' + toString(i)})-[:R {w: i}]->(:Q)",
        )
        .expect("bulk insert");

    assert_eq!(
        scalar(&mut reader, "MATCH (n:P {seed: 19999}) RETURN count(n)"),
        "1"
    );
    assert_eq!(
        scalar(&mut reader, "MATCH ()-[r:R {w: 19999}]->() RETURN count(r)"),
        "1"
    );
    assert_eq!(
        scalar(
            &mut reader,
            "CALL db.index.fulltext.queryNodes('p_text', 'word19999') YIELD node \
             RETURN count(node)"
        ),
        "1"
    );
    let duplicate = reader
        .execute("CREATE (:P {seed: 19999})")
        .expect_err("the unique constraint holds across connections");
    assert_eq!(duplicate.code(), ErrorCode::Constraint, "{duplicate}");
    drop((writer, reader));
    assert_clean(&path);
}
