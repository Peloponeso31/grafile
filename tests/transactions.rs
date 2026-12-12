//! Transactions, persistence across reopen and cross-connection visibility.

mod support;

use std::path::Path;
use std::sync::Arc;

use grafile::ErrorCode;
use grafile::api::Connection;
use grafile::vfs::OpenMode;
use grafile::vfs::mem::MemVfs;
use support::{query, seed};

#[test]
fn persistence_across_reopen() {
    let store = grafile::vfs::mem::new_store();
    {
        let vfs = Arc::new(MemVfs::from_store(store.clone()));
        let mut conn =
            Connection::create_with_vfs(vfs, Path::new("persist.db"), 4096).expect("create");
        seed(&mut conn);
    }
    let vfs = Arc::new(MemVfs::from_store(store));
    let mut conn = Connection::open_with_vfs(vfs, Path::new("persist.db"), OpenMode::ReadWrite)
        .expect("reopen");
    let rows = query(&mut conn, "MATCH (n:Person) RETURN count(*)");
    assert_eq!(rows, vec![vec!["3"]]);
    let rows = query(
        &mut conn,
        "MATCH (:Person)-[:KNOWS]->(:Person) RETURN count(*)",
    );
    assert_eq!(rows, vec![vec!["2"]]);
}

#[test]
fn explicit_transaction_rollback() {
    let mut conn = support::connection();
    conn.begin().expect("begin");
    conn.execute("CREATE (:Person {name: 'temp'})")
        .expect("create");
    conn.rollback().expect("rollback");
    let rows = query(&mut conn, "MATCH (n:Person) RETURN count(*)");
    assert_eq!(rows, vec![vec!["0"]]);
}

#[test]
fn second_connection_sees_committed_changes() {
    let store = grafile::vfs::mem::new_store();
    let mut writer = Connection::create_with_vfs(
        Arc::new(MemVfs::from_store(store.clone())),
        Path::new("two-conn.db"),
        4096,
    )
    .expect("create");
    writer
        .execute("CREATE (:Person {name: 'alice'})")
        .expect("seed");

    let mut reader = Connection::open_with_vfs(
        Arc::new(MemVfs::from_store(store)),
        Path::new("two-conn.db"),
        OpenMode::ReadWrite,
    )
    .expect("open");
    let rows = query(&mut reader, "MATCH (n:Person) RETURN count(*) AS n");
    assert_eq!(rows, vec![vec!["1"]]);

    // The writer commits another node; the reader's next statement sees it
    // (its page cache is invalidated by the change counter).
    writer
        .execute("CREATE (:Person {name: 'bob'})")
        .expect("seed");
    let rows = query(&mut reader, "MATCH (n:Person) RETURN count(*) AS n");
    assert_eq!(rows, vec![vec!["2"]]);
}

#[test]
fn a_statement_failing_after_writes_dooms_the_explicit_transaction() {
    let mut conn = support::connection();
    conn.execute("CREATE (:T {k: 1})").expect("seed");
    conn.begin().expect("begin");
    conn.execute("CREATE (:T {k: 2})").expect("create");
    // Failures that write nothing leave the transaction usable.
    let err = conn.execute("MATCH (n").expect_err("syntax");
    assert_eq!(err.code(), ErrorCode::Syntax);
    let err = conn.execute("RETURN 1 / 0").expect_err("read");
    assert_eq!(err.code(), ErrorCode::Range);
    let rows = query(&mut conn, "MATCH (n:T) RETURN n.k ORDER BY n.k");
    assert_eq!(rows, vec![vec!["1"], vec!["2"]]);
    // This statement creates two nodes before failing on the third row; its
    // writes cannot be undone alone, so nothing may commit them.
    let err = conn
        .execute("UNWIND [3, 4, 0] AS x CREATE (:T {k: 10 / x})")
        .expect_err("division by zero");
    assert_eq!(err.code(), ErrorCode::Range);
    let err = conn.execute("MATCH (n) RETURN n").expect_err("doomed");
    assert_eq!(err.code(), ErrorCode::Misuse);
    let err = conn.commit().expect_err("commit rolls back");
    assert_eq!(err.code(), ErrorCode::Misuse);
    assert!(!conn.in_transaction());
    let rows = query(&mut conn, "MATCH (n:T) RETURN collect(n.k)");
    assert_eq!(rows, vec![vec!["[1]"]]);

    // A failing DDL statement dooms it as well; rollback starts afresh.
    conn.begin().expect("begin");
    conn.execute("CREATE (:U {k: 1}), (:U {k: 1})")
        .expect("duplicates");
    let err = conn
        .execute("CREATE CONSTRAINT uk FOR (n:U) REQUIRE n.k IS UNIQUE")
        .expect_err("violated");
    assert_eq!(err.code(), ErrorCode::Constraint);
    conn.rollback().expect("rollback");
    conn.begin().expect("begin");
    conn.execute("CREATE (:T {k: 9})").expect("create");
    conn.commit().expect("commit");
    let rows = query(&mut conn, "MATCH (n) RETURN count(n), collect(n.k)");
    assert_eq!(rows, vec![vec!["2", "[1, 9]"]]);
}
