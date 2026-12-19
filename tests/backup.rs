//! Online backup: copies taken while another connection commits.

mod support;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::Duration;

use grafile::api::Connection;
use grafile::vfs::{OpenMode, StdVfs};
use proptest::prelude::*;
use support::{connection, query, seed};

/// Long enough that neither thread gives up while the other holds the lock.
const WAIT: Duration = Duration::from_secs(30);

fn open(path: &Path, mode: OpenMode) -> Connection {
    Connection::open_with_busy_timeout(Arc::new(StdVfs), path, mode, WAIT).expect("open")
}

/// Commit each batch as one transaction adding `:Item {seq}` nodes with
/// consecutive `seq` values and moving the `:Meta` high-water mark to the
/// last one. Signals `committed` after each commit without waiting, so the
/// next commit overlaps the backup it triggers.
fn run_writer(path: &Path, batches: &[u32], committed: Sender<()>) {
    let mut conn = open(path, OpenMode::ReadWrite);
    let mut top = 0u32;
    for batch in batches {
        let (from, to) = (top + 1, top + batch);
        conn.execute(&format!(
            "UNWIND range({from}, {to}) AS s CREATE (:Item {{seq: s}}) \
             WITH max(s) AS last MATCH (m:Meta) SET m.seq = last"
        ))
        .expect("commit batch");
        top = to;
        committed.send(()).expect("backup thread listens");
    }
}

/// Take one backup per commit signal until the writer finishes. Backup `i`
/// starts after commit `i + 1` (counting the setup as commit 0).
fn run_backups(path: &Path, dir: &Path, committed: Receiver<()>) -> Vec<PathBuf> {
    let mut conn = open(path, OpenMode::ReadWrite);
    // `iter` ends once the writer drops its `Sender`.
    committed
        .iter()
        .enumerate()
        .map(|(index, ())| {
            let dst = dir.join(format!("backup-{index}.db"));
            conn.backup(&dst).expect("backup");
            dst
        })
        .collect()
}

/// Assert `backup` is clean and holds exactly the state after some commit
/// no older than `oldest`: items `1..=top` once each, with `:Meta` at `top`.
fn assert_committed_state(backup: &Path, committed_tops: &[u32], oldest: u32) {
    let mut conn = open(backup, OpenMode::ReadOnly);
    let report = conn.database_mut().check_integrity().expect("check");
    assert!(report.is_clean(), "{}: {report}", backup.display());
    let rows = query(
        &mut conn,
        "MATCH (m:Meta) OPTIONAL MATCH (i:Item) \
         RETURN m.seq, count(i), count(DISTINCT i.seq), coalesce(max(i.seq), 0)",
    );
    let [row] = &rows[..] else {
        panic!("one :Meta node expected, got {rows:?}");
    };
    let top = &row[0];
    assert!(
        row.iter().all(|value| value == top),
        "{}: torn state {row:?}",
        backup.display()
    );
    let top: u32 = top.parse().expect("integer high-water mark");
    assert!(
        committed_tops.contains(&top),
        "{top} is not a committed state"
    );
    assert!(
        top >= oldest,
        "{}: stale backup at {top}, taken after commit {oldest}",
        backup.display()
    );
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(12))]

    /// Every backup taken while commits run opens with a clean checker
    /// report and equals one committed state.
    #[test]
    fn backups_interleaved_with_commits_equal_a_committed_state(
        batches in proptest::collection::vec(1u32..400, 1..12),
    ) {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("live.db");
        let mut setup = Connection::create(&path).expect("create");
        setup.execute("CREATE (:Meta {seq: 0})").expect("meta");
        drop(setup);
        let committed_tops: Vec<u32> = std::iter::once(0)
            .chain(batches.iter().scan(0, |top, batch| {
                *top += batch;
                Some(*top)
            }))
            .collect();

        let (committed, signals) = channel();
        // `thread::scope` joins the writer before returning, so it can
        // borrow `path` and `batches` from this stack frame.
        let taken = std::thread::scope(|scope| {
            scope.spawn(|| run_writer(&path, &batches, committed));
            run_backups(&path, dir.path(), signals)
        });

        prop_assert_eq!(taken.len(), batches.len());
        for (backup, &oldest) in taken.iter().zip(&committed_tops[1..]) {
            assert_committed_state(backup, &committed_tops, oldest);
        }
    }
}

#[test]
fn backup_answers_queries_like_the_source() {
    let mut conn = connection();
    seed(&mut conn);
    let vfs = Arc::clone(conn.database().vfs());
    let source = "MATCH (a)-[r]->(b) RETURN a.name, type(r), b.name ORDER BY a.name, b.name";

    conn.backup("copy.db").expect("backup");

    let mut copy = Connection::open_with_vfs(vfs, Path::new("copy.db"), OpenMode::ReadOnly)
        .expect("open the copy");
    assert_eq!(query(&mut copy, source), query(&mut conn, source));
}

#[test]
fn backup_from_a_read_only_connection() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (src, dst) = (dir.path().join("ro-src.db"), dir.path().join("ro-dst.db"));
    let mut setup = Connection::create(&src).expect("create");
    setup
        .execute("UNWIND range(1, 50) AS i CREATE (:N {v: i})")
        .expect("seed");
    drop(setup);
    let mut conn = open(&src, OpenMode::ReadOnly);

    conn.backup(&dst).expect("backup");

    assert_eq!(std::fs::read(&dst).ok(), std::fs::read(&src).ok());
}

#[test]
fn backup_carries_property_and_fulltext_indexes() {
    let mut conn = connection();
    conn.execute("CREATE INDEX post_year FOR (n:Post) ON (n.year)")
        .expect("property index");
    conn.execute("CREATE FULLTEXT INDEX post_text FOR (n:Post) ON EACH [n.title, n.body]")
        .expect("fulltext index");
    conn.execute(
        "UNWIND range(1, 200) AS i CREATE (:Post {year: 2000 + i % 20, \
         title: 'post ' + toString(i), \
         body: CASE i % 3 WHEN 0 THEN 'graph storage' ELSE 'other text' END})",
    )
    .expect("seed");
    let vfs = Arc::clone(conn.database().vfs());

    conn.backup("indexed-copy.db").expect("backup");

    let mut copy = Connection::open_with_vfs(vfs, Path::new("indexed-copy.db"), OpenMode::ReadOnly)
        .expect("open the copy");
    let report = copy.database_mut().check_integrity().expect("check");
    assert!(report.is_clean(), "{report}");
    for source in [
        "SHOW INDEXES YIELD name, type RETURN name, type ORDER BY name",
        "MATCH (n:Post) WHERE n.year = 2005 RETURN n.title ORDER BY n.title",
        "CALL db.index.fulltext.queryNodes('post_text', 'graph') YIELD node \
         RETURN node.title ORDER BY node.title",
    ] {
        let expected = query(&mut conn, source);
        assert!(!expected.is_empty(), "{source}");
        assert_eq!(query(&mut copy, source), expected, "{source}");
    }
}

/// A connection that has the destination open sees the backup at its next
/// statement, and its later writes land in the file, on top of the backup.
#[test]
fn backup_over_a_database_open_elsewhere_keeps_that_connection_working() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (src, dst) = (
        dir.path().join("open-src.db"),
        dir.path().join("open-dst.db"),
    );
    let mut source = Connection::create(&src).expect("create source");
    source
        .execute("UNWIND range(1, 3000) AS i CREATE (:A {i: i})")
        .expect("seed source");
    let mut other = Connection::create(&dst).expect("create destination");
    other.execute("CREATE (:B)").expect("seed destination");

    source.backup(&dst).expect("backup");

    let count = |conn: &mut Connection, label: &str| {
        query(conn, &format!("MATCH (n:{label}) RETURN count(n)"))
    };
    assert_eq!(count(&mut other, "A"), vec![vec!["3000".to_owned()]]);
    assert_eq!(count(&mut other, "B"), vec![vec!["0".to_owned()]]);
    other
        .execute("CREATE (:B)")
        .expect("write after the backup");
    drop(other);
    let mut reopened = open(&dst, OpenMode::ReadOnly);
    assert_eq!(count(&mut reopened, "A"), vec![vec!["3000".to_owned()]]);
    assert_eq!(count(&mut reopened, "B"), vec![vec!["1".to_owned()]]);
    let report = reopened.database_mut().check_integrity().expect("check");
    assert!(report.is_clean(), "{report}");
}

/// Renaming into a directory needs write and search permission, but syncing
/// it needs read permission too, so the publish succeeds and the sync fails.
#[cfg(unix)]
#[test]
fn a_failed_backup_never_leaves_a_destination_behind() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().expect("tempdir");
    let src = dir.path().join("sync-src.db");
    let mut conn = Connection::create(&src).expect("create");
    conn.execute("CREATE (:A)").expect("seed");
    let unreadable = dir.path().join("unreadable");
    std::fs::create_dir(&unreadable).expect("mkdir");
    let set_mode = |mode| {
        std::fs::set_permissions(&unreadable, std::fs::Permissions::from_mode(mode))
            .expect("chmod");
    };
    let dst = unreadable.join("copy.db");
    set_mode(0o300);

    let outcome = conn.backup(&dst);

    set_mode(0o700);
    assert!(
        outcome.is_ok() || !dst.exists(),
        "backup failed ({outcome:?}) yet {} exists",
        dst.display()
    );
}

/// Two databases built by the same statements share a schema generation,
/// but not their index roots when one holds extra pages. A connection open
/// on the destination must still drop its catalog when a backup of the
/// other lands there, or its index seeks follow the destination's old roots
/// into the new file.
#[test]
fn backup_over_a_database_with_the_same_schema_generation_reloads_its_catalog() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (src, dst) = (dir.path().join("src.db"), dir.path().join("dst.db"));
    for (path, padding, offset) in [(&src, 0, 0), (&dst, 5_000, 100_000)] {
        let mut conn = Connection::create(path).expect("create");
        conn.execute(&format!("UNWIND range(0, {padding}) AS s CREATE (:Item)"))
            .expect("padding");
        conn.execute("CREATE INDEX item_seq FOR (n:Item) ON (n.seq)")
            .expect("index");
        conn.execute(&format!(
            "UNWIND range(1, 20000) AS s CREATE (:Item {{seq: s + {offset}}})"
        ))
        .expect("items");
    }
    let mut source = open(&src, OpenMode::ReadWrite);
    let mut target = open(&dst, OpenMode::ReadWrite);
    let generation = |conn: &Connection| conn.database().header().schema_generation;
    assert_eq!(generation(&source), generation(&target));
    assert_ne!(
        source.schema().node_indexes[0].root,
        target.schema().node_indexes[0].root
    );
    assert_eq!(
        query(&mut target, "MATCH (n:Item {seq: 100005}) RETURN count(n)"),
        vec![vec!["1"]]
    );

    source.backup(&dst).expect("backup");

    assert_eq!(
        query(&mut target, "MATCH (n:Item {seq: 19999}) RETURN count(n)"),
        vec![vec!["1"]]
    );
    assert_eq!(
        query(&mut target, "MATCH (n:Item {seq: 100005}) RETURN count(n)"),
        vec![vec!["0"]]
    );
}
