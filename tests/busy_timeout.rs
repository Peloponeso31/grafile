//! Busy timeout across processes: this test binary re-runs itself as a
//! child that holds a lock on a real database file while the parent waits.

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use grafile::ErrorCode;
use grafile::api::{Connection, Params};
use grafile::vfs::{OpenMode, StdVfs};

/// Set in the child to the database path; its absence means "not a child".
const HOLDER_DB: &str = "GRAFILE_TEST_HOLDER_DB";
/// `write` or `read`: which lock the child holds.
const HOLDER_MODE: &str = "GRAFILE_TEST_HOLDER_MODE";
/// File the child creates once it holds the lock.
const HOLDER_READY: &str = "GRAFILE_TEST_HOLDER_READY";
/// How long the child keeps the lock after signalling.
const HOLD: Duration = Duration::from_millis(400);
/// A wait comfortably shorter than `HOLD`.
const SHORT: Duration = Duration::from_millis(50);
/// A wait comfortably longer than `HOLD`.
const LONG: Duration = Duration::from_secs(30);

/// Child entry point. Under a normal `cargo test` run the variables are
/// unset and this returns at once.
#[test]
fn lock_holder() {
    let Ok(db_path) = std::env::var(HOLDER_DB) else {
        return;
    };
    let mode = std::env::var(HOLDER_MODE).expect("holder mode");
    let ready = std::env::var(HOLDER_READY).expect("holder ready file");
    let mut conn = Connection::open(&db_path).expect("holder opens");
    match mode.as_str() {
        "write" => {
            conn.begin().expect("holder begins");
            conn.query("CREATE (:Held)", &Params::new())
                .expect("holder writes");
        }
        "read" => conn.database_mut().begin_read().expect("holder reads"),
        other => panic!("unknown holder mode `{other}`"),
    }
    std::fs::write(&ready, b"").expect("signal ready");
    std::thread::sleep(HOLD);
    match mode.as_str() {
        "write" => conn.commit().expect("holder commits"),
        _ => conn.database_mut().end_read().expect("holder ends read"),
    }
}

/// A child process holding `mode`'s lock on `db`, returned once it holds it.
fn spawn_holder(db: &Path, mode: &str) -> Child {
    let ready: PathBuf = db.with_extension(format!("{mode}-ready"));
    let child = Command::new(std::env::current_exe().expect("test binary"))
        .args(["--exact", "lock_holder", "--test-threads=1"])
        .env(HOLDER_DB, db)
        .env(HOLDER_MODE, mode)
        .env(HOLDER_READY, &ready)
        .stdout(Stdio::null())
        .spawn()
        .expect("spawn holder");
    let deadline = Instant::now() + LONG;
    while !ready.exists() {
        assert!(Instant::now() < deadline, "holder never signalled");
        std::thread::sleep(Duration::from_millis(5));
    }
    child
}

fn create_db(dir: &Path) -> PathBuf {
    let path = dir.join("busy.db");
    drop(Connection::create(&path).expect("create"));
    path
}

fn open_with(path: &Path, timeout: Duration) -> grafile::Result<Connection> {
    Connection::open_with_busy_timeout(Arc::new(StdVfs), path, OpenMode::ReadWrite, timeout)
}

fn count(conn: &mut Connection, label: &str) -> i64 {
    let mut rows = conn
        .query(
            &format!("MATCH (n:{label}) RETURN count(n)"),
            &Params::new(),
        )
        .expect("count");
    let row = rows.next_row().expect("one row");
    match row[0] {
        grafile::record::Value::Int(value) => value,
        ref other => panic!("unexpected count {other:?}"),
    }
}

fn assert_clean(conn: &mut Connection) {
    let report = conn.database_mut().check_integrity().expect("check");
    assert!(report.is_clean(), "integrity check failed:\n{report}");
}

#[test]
fn open_waits_for_another_process_writer() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = create_db(dir.path());
    let mut holder = spawn_holder(&path, "write");

    let err = open_with(&path, SHORT).err().expect("open is busy");
    assert_eq!(err.code(), ErrorCode::Busy);
    let mut conn = open_with(&path, LONG).expect("open after the commit");

    assert!(holder.wait().expect("holder exits").success());
    assert_eq!(count(&mut conn, "Held"), 1);
    assert_clean(&mut conn);
}

#[test]
fn writer_waits_for_another_process_reader() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = create_db(dir.path());
    let mut holder = spawn_holder(&path, "read");
    let mut conn = open_with(&path, SHORT).expect("readers share the file");

    let err = conn
        .query("CREATE (:Mine)", &Params::new())
        .expect_err("write is busy");
    assert_eq!(err.code(), ErrorCode::Busy);
    conn.set_busy_timeout(LONG);
    conn.query("CREATE (:Mine)", &Params::new())
        .expect("write after the read ends");

    assert!(holder.wait().expect("holder exits").success());
    assert_eq!(count(&mut conn, "Mine"), 1);
    assert_clean(&mut conn);
}

#[test]
fn backup_waits_for_another_process_writer() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = create_db(dir.path());
    let backup = dir.path().join("backup.db");
    let mut conn = open_with(&path, SHORT).expect("open");
    let mut holder = spawn_holder(&path, "write");

    let err = conn.backup(&backup).expect_err("backup is busy");
    assert_eq!(err.code(), ErrorCode::Busy);
    assert!(!backup.exists(), "a failed backup leaves no file");
    conn.set_busy_timeout(LONG);
    conn.backup(&backup).expect("backup after the commit");

    assert!(holder.wait().expect("holder exits").success());
    let mut copy = open_with(&backup, SHORT).expect("open the backup");
    assert_eq!(count(&mut copy, "Held"), 1);
    assert_clean(&mut copy);
}
