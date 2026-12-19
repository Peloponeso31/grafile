//! Streamed results: rows produced on demand match materialized results,
//! interleave safely with other statements and release their lock.

mod support;

use std::path::Path;
use std::sync::Arc;

use grafile::ErrorCode;
use grafile::api::{Connection, Params, StreamId};
use grafile::record::Value;
use grafile::vfs::OpenMode;
use grafile::vfs::mem::MemVfs;
use support::{connection, seed};

/// Queries covering every kind of plan: scans, expansions, sorts,
/// aggregation, subqueries, unions, procedures, `EXPLAIN` and DDL.
const CORPUS: &[&str] = &[
    "MATCH (n) RETURN n",
    "MATCH (n:Person) RETURN n.name, n.age ORDER BY n.age DESC",
    "MATCH (a)-[r]->(b) RETURN a.name, type(r), b.name ORDER BY a.name, b.name",
    "MATCH (a:Person)-[:KNOWS*1..2]->(b) RETURN a.name, collect(b.name) AS reach \
     ORDER BY a.name",
    "MATCH (n:Person) OPTIONAL MATCH (n)-[:LIKES]->(m) RETURN n.name, m.name ORDER BY n.name",
    "MATCH (n:Person) RETURN count(*), avg(n.age), max(n.name)",
    "MATCH (n:Person) WITH DISTINCT n.age % 2 AS parity RETURN parity ORDER BY parity",
    "MATCH (n:Person) RETURN n.name SKIP 1 LIMIT 1",
    "UNWIND range(1, 2500) AS x WITH x WHERE x % 7 = 0 RETURN x, x * x",
    "UNWIND range(1, 2500) AS x WITH x ORDER BY x % 13, x DESC RETURN x",
    "MATCH p = (:Person {name: 'alice'})-[*]->() RETURN length(p) ORDER BY length(p)",
    "MATCH (n:Person) RETURN n.name, [(n)-->(m) | m.name] AS out ORDER BY n.name",
    "MATCH (n:Person) CALL { WITH n MATCH (n)-->(m) RETURN count(m) AS degree } \
     RETURN n.name, degree ORDER BY n.name",
    "MATCH (n:Person) RETURN n.name AS name UNION MATCH (n:Person) RETURN n.name AS name",
    "MATCH (n:Person) WHERE exists { (n)-[:KNOWS]->() } RETURN n.name ORDER BY n.name",
    "CALL db.labels() YIELD label RETURN label",
    "EXPLAIN MATCH (n:Person) RETURN n",
    "MATCH (n:Missing) RETURN n",
    "RETURN 1 AS one",
];

fn params() -> Params {
    Params::new()
}

fn streamed(conn: &mut Connection, source: &str) -> (Vec<String>, Vec<Vec<Value>>) {
    let mut stream = conn.stream(source, &params()).expect("stream opens");
    let columns = stream.columns().to_vec();
    let rows = stream
        .by_ref()
        .collect::<Result<Vec<_>, _>>()
        .expect("stream rows");
    assert!(stream.next().is_none(), "a finished stream stays finished");
    (columns, rows)
}

fn queried(conn: &mut Connection, source: &str) -> (Vec<String>, Vec<Vec<Value>>) {
    let rows = conn.query(source, &params()).expect("query");
    (rows.columns().to_vec(), rows.rows().to_vec())
}

fn shared_connections() -> (Connection, Connection) {
    let vfs = Arc::new(MemVfs::new());
    let path = Path::new("shared.db");
    let first = Connection::create_with_vfs(vfs.clone(), path, 4096).expect("create");
    let second = Connection::open_with_vfs(vfs, path, OpenMode::ReadWrite).expect("open");
    (first, second)
}

fn open_and_read_one(conn: &mut Connection, source: &str) -> (StreamId, Vec<Value>) {
    let id = conn.open_stream(source, &params()).expect("open stream");
    let row = conn.next_stream_row(id).expect("first row").expect("a row");
    (id, row)
}

fn rest_of(conn: &mut Connection, id: StreamId) -> Vec<Vec<Value>> {
    let mut rows = Vec::new();
    while let Some(row) = conn.next_stream_row(id).expect("row") {
        rows.push(row);
    }
    rows
}

#[test]
fn streamed_rows_match_materialized_rows() {
    let mut conn = connection();
    seed(&mut conn);
    for source in CORPUS {
        assert_eq!(
            streamed(&mut conn, source),
            queried(&mut conn, source),
            "{source}"
        );
    }
}

#[test]
fn writes_and_ddl_complete_before_their_first_row() {
    let mut conn = connection();
    let mut stream = conn
        .stream(
            "UNWIND range(1, 3) AS i CREATE (n:W {i: i}) RETURN n.i",
            &params(),
        )
        .expect("stream");
    assert_eq!(
        stream.next().transpose().expect("row"),
        Some(vec![Value::Int(1)])
    );
    // Dropping the stream early keeps the committed write.
    drop(stream);
    assert_eq!(
        queried(&mut conn, "MATCH (n:W) RETURN count(n)").1,
        vec![vec![Value::Int(3)]]
    );
    let (columns, rows) = streamed(&mut conn, "CREATE INDEX w_i FOR (n:W) ON (n.i)");
    assert!(columns.is_empty() && rows.is_empty());

    conn.begin().expect("begin");
    drop(conn.stream("CREATE (:W)", &params()).expect("stream"));
    conn.rollback().expect("rollback");
    assert_eq!(
        queried(&mut conn, "MATCH (n:W) RETURN count(n)").1,
        vec![vec![Value::Int(3)]]
    );
}

#[test]
fn errors_end_the_stream_after_the_rows_before_them() {
    let mut conn = connection();
    let source = "UNWIND [1, 2, 0, 4] AS x RETURN 10 / x";
    let mut stream = conn.stream(source, &params()).expect("stream");
    assert_eq!(
        stream.next().transpose().expect("row"),
        Some(vec![Value::Int(10)])
    );
    assert_eq!(
        stream.next().transpose().expect("row"),
        Some(vec![Value::Int(5)])
    );
    let error = stream
        .next()
        .expect("an item")
        .expect_err("division by zero");
    let expected = conn_error(source);
    assert_eq!(error.code(), expected.code());
    assert!(stream.next().is_none());
    drop(stream);

    let error = conn
        .stream("MATCH (n RETURN n", &params())
        .map(|_| ())
        .expect_err("syntax");
    assert_eq!(error.code(), ErrorCode::Syntax);
}

fn conn_error(source: &str) -> grafile::Error {
    let mut conn = connection();
    conn.query(source, &params())
        .map(|_| ())
        .expect_err("fails")
}

#[test]
fn an_open_stream_holds_the_shared_lock_until_dropped() {
    let (mut reader, mut writer) = shared_connections();
    reader
        .execute("UNWIND range(1, 100) AS i CREATE (:N {i: i})")
        .expect("seed");
    let mut stream = reader
        .stream("MATCH (n:N) RETURN n.i", &params())
        .expect("stream");
    assert!(stream.next().is_some());
    let busy = writer
        .execute("CREATE (:N)")
        .expect_err("the reader holds the lock");
    assert_eq!(busy.code(), ErrorCode::Busy);
    drop(stream);
    writer.execute("CREATE (:N)").expect("the lock is free");

    // Reading to the end releases the lock too, before the stream is dropped.
    let mut stream = reader
        .stream("MATCH (n:N) RETURN n.i", &params())
        .expect("stream");
    assert_eq!(stream.by_ref().count(), 101);
    writer
        .execute("CREATE (:N)")
        .expect("a finished stream holds no lock");
}

#[test]
fn other_statements_finish_an_open_stream_without_changing_its_rows() {
    let (mut conn, mut other) = shared_connections();
    conn.execute("UNWIND range(1, 50) AS i CREATE (:N {i: i})")
        .expect("seed");
    let source = "MATCH (n:N) RETURN n.i ORDER BY n.i";
    let expected = queried(&mut conn, source).1;

    let (first, row) = open_and_read_one(&mut conn, source);
    assert_eq!(row, expected[0]);
    // A write on the same connection finishes the stream first: its rows
    // are the ones from before the write.
    conn.execute("MATCH (n:N) SET n.i = -n.i").expect("write");
    // The lock was released: another connection can write.
    other.execute("CREATE (:Other)").expect("other writer");
    let (second, row) = open_and_read_one(&mut conn, source);
    assert_eq!(row, vec![Value::Int(-50)]);
    assert_eq!(rest_of(&mut conn, first), expected[1..].to_vec());
    assert_eq!(rest_of(&mut conn, second).len(), 49);

    // Errors are kept for the stream that failed, after its rows.
    let (failing, _) = open_and_read_one(&mut conn, "UNWIND [1, 2, 0] AS x RETURN 10 / x");
    conn.begin().expect("begin");
    assert_eq!(
        conn.next_stream_row(failing).expect("second row"),
        Some(vec![Value::Int(5)])
    );
    assert!(conn.next_stream_row(failing).is_err());
    assert_eq!(conn.next_stream_row(failing).expect("finished"), None);
    conn.commit().expect("commit");

    for id in [first, second, failing] {
        assert!(conn.stream_columns(id).is_some());
        conn.close_stream(id);
        assert!(conn.stream_columns(id).is_none());
        let closed = conn.next_stream_row(id).expect_err("closed");
        assert_eq!(closed.code(), ErrorCode::Misuse);
    }
}

#[test]
fn streams_read_inside_a_write_transaction_see_its_writes() {
    let mut conn = connection();
    conn.begin().expect("begin");
    conn.execute("UNWIND range(1, 10) AS i CREATE (:T {i: i})")
        .expect("write");
    let (id, _) = open_and_read_one(&mut conn, "MATCH (n:T) RETURN n.i");
    conn.execute("CREATE (:T {i: 11})").expect("write");
    assert_eq!(rest_of(&mut conn, id).len(), 9);
    conn.close_stream(id);
    conn.commit().expect("commit");
    assert_eq!(
        queried(&mut conn, "MATCH (n:T) RETURN count(n)").1,
        vec![vec![Value::Int(11)]]
    );
}

#[test]
fn connections_with_streams_move_between_threads() {
    fn assert_send<T: Send>() {}
    assert_send::<Connection>();
}
