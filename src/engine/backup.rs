//! Online backup: copy a consistent snapshot, verify it, then publish it.
//!
//! The copy is taken under the shared lock, so writers wait only while the
//! pages are read. The integrity check and the publish run without any lock
//! on the source. A new destination is published by an atomic rename. An
//! existing database is overwritten in place, under its own exclusive lock
//! and rollback journal, as SQLite's backup API does: connections that
//! have it open then see the new contents at their next statement, where a
//! rename would leave them writing to the replaced file. Either way the
//! destination is never a partial or unchecked file.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use indicatif::ProgressBar;

use super::Database;
use crate::error::{Error, ErrorCode, Result};
use crate::pager::Pager;
use crate::vfs::OpenMode;

impl Database {
    /// Write a consistent copy of the committed database to `dst`.
    ///
    /// # Arguments
    ///
    /// * `dst` - Destination path; an existing file there is replaced
    ///
    /// # Errors
    ///
    /// See [`Self::backup_with_progress`].
    ///
    /// # Examples
    ///
    /// ```
    /// use std::{path::Path, sync::Arc};
    /// use grafile::engine::Database;
    /// use grafile::vfs::{OpenMode, mem::MemVfs};
    ///
    /// let vfs = Arc::new(MemVfs::new());
    /// let mut db = Database::create(vfs.clone(), Path::new("live.db"), 4096)?;
    /// db.write(|db| {
    ///     let person = db.ensure_label("Person")?;
    ///     db.create_node(&[person], vec![])
    /// })?;
    /// db.backup(Path::new("copy.db"))?;
    /// let mut copy = Database::open(vfs, Path::new("copy.db"), OpenMode::ReadOnly)?;
    /// assert!(copy.check_integrity()?.is_clean());
    /// # Ok::<(), grafile::Error>(())
    /// ```
    pub fn backup(&mut self, dst: &Path) -> Result<()> {
        self.backup_with_progress(dst, &ProgressBar::hidden())
    }

    /// [`Self::backup`] reporting progress to `progress`: first pages
    /// copied (message `copying`), then records checked (`checking`), then,
    /// when `dst` is an existing database, pages replaced (`replacing`).
    ///
    /// # Arguments
    ///
    /// * `dst` - Destination path; an existing file there is replaced
    /// * `progress` - Bar reused for every stage
    ///
    /// # Errors
    ///
    /// Returns `Misuse` inside a write transaction, when `dst` is the source
    /// file, or when `dst` is a database with another page size; `Busy` when
    /// a writer holds the source, or a connection holds `dst`, past the busy
    /// timeout; `Corrupt` with the report when the copy fails its integrity
    /// check, or when `dst` is a damaged database; and I/O errors. On any
    /// error `dst` keeps its contents and no temporary file is left.
    pub fn backup_with_progress(&mut self, dst: &Path, progress: &ProgressBar) -> Result<()> {
        if same_file(self.path(), dst) {
            return Err(Error::misuse(format!(
                "cannot back up {} onto itself",
                dst.display()
            )));
        }
        // `Arc::clone` copies the pointer, not the VFS.
        let vfs = Arc::clone(self.vfs());
        vfs.create_dir_all(dst)?;
        let temp = temp_sibling(dst, "backup");
        let outcome = self
            .write_verified_copy(&temp, progress)
            .and_then(|()| self.publish(&temp, dst, progress));
        // A rename already moved `temp` away; otherwise it is still there.
        let cleanup = vfs.remove(&temp);
        outcome.and(cleanup)
    }

    /// Copy the snapshot to `temp`, make it durable, and check it.
    fn write_verified_copy(&mut self, temp: &Path, progress: &ProgressBar) -> Result<()> {
        progress.set_message("copying");
        {
            let file = self.vfs().open(temp, OpenMode::Create)?;
            self.pager.copy_to(&*file, progress)?;
            file.sync_all()?;
        }
        progress.set_position(0);
        progress.set_message("checking");
        let mut copy = Database::open(Arc::clone(self.vfs()), temp, OpenMode::ReadOnly)?;
        let report = copy.check_integrity_with_progress(progress)?;
        if report.is_clean() {
            return Ok(());
        }
        Err(Error::corrupt(format!(
            "the backup failed its integrity check and was discarded:\n{report}"
        )))
    }

    /// Put the verified copy at `temp` in place at `dst`: by rename when no
    /// database is there yet, or else page by page through `dst`'s own lock
    /// and journal (see the module docs for why).
    fn publish(&self, temp: &Path, dst: &Path, progress: &ProgressBar) -> Result<()> {
        let vfs = self.vfs();
        let opened = Pager::open_with_busy_timeout(
            Arc::clone(vfs),
            dst,
            OpenMode::ReadWrite,
            self.pager.busy_timeout(),
        );
        let mut target = match opened {
            Ok(target) => target,
            // No database to keep in step: nothing can have it open as one.
            Err(err) if matches!(err.code(), ErrorCode::NotFound | ErrorCode::NotADb) => {
                return vfs.rename(temp, dst);
            }
            Err(err) => return Err(err),
        };
        // The integrity check finished the bar; `reset` starts it again.
        progress.reset();
        progress.set_message("replacing");
        let image = vfs.open(temp, OpenMode::ReadOnly)?;
        target.overwrite_from(&*image, progress)
    }
}

/// A unique sibling of `path` named for `purpose`, so a final rename stays
/// on one filesystem and is atomic, and concurrent operations never share a
/// temporary file.
pub(super) fn temp_sibling(path: &Path, purpose: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(format!(".{purpose}-{}", uuid::Uuid::new_v4().simple()));
    PathBuf::from(name)
}

/// Whether `a` and `b` name the same file: resolved through symlinks when
/// both exist on disk, compared as absolute paths otherwise.
fn same_file(a: &Path, b: &Path) -> bool {
    if let (Ok(a), Ok(b)) = (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        return a == b;
    }
    match (std::path::absolute(a), std::path::absolute(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => a == b,
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::error::ErrorCode;
    use crate::pager::MAX_PAGE_SIZE;
    use crate::record::Value;
    use crate::vfs::{File, LockLevel, MemVfs, Vfs};

    const PAGE_SIZE: u32 = 4096;

    /// A committed database at `path` holding `nodes` labelled nodes.
    fn database_with_nodes(vfs: &Arc<MemVfs>, path: &Path, nodes: usize) -> Database {
        let mut db = Database::create(vfs.clone(), path, PAGE_SIZE).expect("create");
        db.write(|db| {
            let label = db.ensure_label("Item")?;
            (0..nodes).try_for_each(|_| db.create_node(&[label], vec![]).map(drop))
        })
        .expect("seed");
        db
    }

    /// Paths in the store other than `keep`, to catch leftover temp files.
    fn stray_files(vfs: &MemVfs, keep: &[&Path]) -> Vec<PathBuf> {
        let store = vfs.store().lock().expect("store");
        store
            .keys()
            .filter(|path| !keep.contains(&path.as_path()))
            .cloned()
            .collect()
    }

    #[test]
    fn backup_to_a_new_path_is_byte_identical() {
        let vfs = Arc::new(MemVfs::new());
        let (src, dst) = (Path::new("src.db"), Path::new("dst.db"));
        let mut db = database_with_nodes(&vfs, src, 500);

        db.backup(dst).expect("backup");

        assert_eq!(vfs.contents(dst), vfs.contents(src));
        assert!(stray_files(&vfs, &[src, dst]).is_empty());
    }

    /// The `:Item` nodes `db` sees in a fresh read snapshot.
    fn items(db: &mut Database) -> usize {
        db.begin_read().expect("begin read");
        let label = db.label_id("Item").expect("label");
        let count = db.nodes_with_labels(&[label]).expect("scan").len();
        db.end_read().expect("end read");
        count
    }

    #[test]
    fn backup_over_an_open_database_replaces_it_in_place() {
        let vfs = Arc::new(MemVfs::new());
        let (src, dst) = (Path::new("live.db"), Path::new("open.db"));
        let mut db = database_with_nodes(&vfs, src, 500);
        let mut open_elsewhere = database_with_nodes(&vfs, dst, 1);
        let counter_before = open_elsewhere.header().change_counter;

        db.backup(dst).expect("backup");

        let (copy, source) = (vfs.contents(dst).expect("copy"), vfs.contents(src));
        let source = source.expect("source");
        let page = PAGE_SIZE as usize;
        assert_eq!(copy.len(), source.len());
        assert_eq!(copy[page..], source[page..], "pages past the header");
        assert!(stray_files(&vfs, &[src, dst]).is_empty(), "no journal left");
        assert_eq!(items(&mut open_elsewhere), 500, "sees the backup");
        assert!(open_elsewhere.header().change_counter > counter_before);
        open_elsewhere
            .write(|db| {
                let label = db.ensure_label("Item")?;
                db.create_node(&[label], vec![])
            })
            .expect("write on top of the backup");
        drop(open_elsewhere);
        let mut reopened = Database::open(vfs, dst, OpenMode::ReadOnly).expect("reopen");
        assert_eq!(items(&mut reopened), 501);
        assert!(reopened.check_integrity().expect("check").is_clean());
    }

    /// A database of 400 nodes whose `v` is `value`. Built the same way
    /// twice, two of them share their page layout, roots and counters.
    fn database_with_values(vfs: &Arc<MemVfs>, path: &Path, value: &str) -> Database {
        let mut db = Database::create(vfs.clone(), path, PAGE_SIZE).expect("create");
        db.write(|db| {
            let key = db.ensure_property_key("v")?;
            (0..400).try_for_each(|_| {
                db.create_node(&[], vec![(key, Value::Text(value.into()))])
                    .map(drop)
            })
        })
        .expect("seed");
        db
    }

    /// Every node's `v`, read one property at a time in descending order.
    fn values(db: &mut Database) -> Vec<Value> {
        db.begin_read().expect("read");
        let key = db.property_key_id("v").expect("key");
        let ids = db.all_node_ids().expect("ids");
        let values = ids
            .iter()
            .rev()
            .map(|id| db.node_property(*id, key).expect("read").expect("value"))
            .collect();
        db.end_read().expect("end read");
        values
    }

    #[test]
    fn backup_over_a_reader_with_the_same_layout_replaces_what_it_reads() {
        let vfs = Arc::new(MemVfs::new());
        let (src, dst) = (Path::new("same-src.db"), Path::new("same-dst.db"));
        let mut source = database_with_values(&vfs, src, "new");
        let mut reader = database_with_values(&vfs, dst, "old");
        let old = Value::Text("old".into());
        assert!(values(&mut reader).iter().all(|value| *value == old));

        source.backup(dst).expect("backup");

        let new = Value::Text("new".into());
        let read = values(&mut reader);
        assert_eq!(read.len(), 400);
        assert!(
            read.iter().all(|value| *value == new),
            "stale reads after backup"
        );
        assert!(reader.check_integrity().expect("check").is_clean());
    }

    #[test]
    fn backup_onto_the_source_is_refused() {
        let vfs = Arc::new(MemVfs::new());
        let src = Path::new("self.db");
        let mut db = database_with_nodes(&vfs, src, 1);

        let err = db.backup(src).expect_err("same file");

        assert_eq!(err.code(), ErrorCode::Misuse);
    }

    #[test]
    fn backup_over_a_database_with_another_page_size_is_refused() {
        let vfs = Arc::new(MemVfs::new());
        let (src, dst) = (Path::new("ps-src.db"), Path::new("ps-dst.db"));
        let mut db = database_with_nodes(&vfs, src, 1);
        drop(Database::create(vfs.clone(), dst, PAGE_SIZE * 2).expect("create"));
        let before = vfs.contents(dst);

        let err = db.backup(dst).expect_err("page sizes differ");

        assert_eq!(err.code(), ErrorCode::Misuse, "{err}");
        assert_eq!(vfs.contents(dst), before);
        assert!(stray_files(&vfs, &[src, dst]).is_empty());
    }

    #[test]
    fn backup_over_a_damaged_database_is_refused() {
        let vfs = Arc::new(MemVfs::new());
        let (src, dst) = (Path::new("dmg-src.db"), Path::new("dmg-dst.db"));
        let mut db = database_with_nodes(&vfs, src, 1);
        drop(database_with_nodes(&vfs, dst, 1));
        {
            // Past the header fields, inside page 1's checksummed bytes.
            let mut store = vfs.store().lock().expect("store");
            store.get_mut(dst).expect("destination")[PAGE_SIZE as usize - 1] ^= 0xff;
        }
        let before = vfs.contents(dst);

        let err = db.backup(dst).expect_err("damaged destination");

        assert_eq!(err.code(), ErrorCode::Corrupt, "{err}");
        assert_eq!(vfs.contents(dst), before);
        assert!(stray_files(&vfs, &[src, dst]).is_empty());
    }

    #[test]
    fn backup_of_an_empty_database_opens_clean() {
        let vfs = Arc::new(MemVfs::new());
        let (src, dst) = (Path::new("empty-src.db"), Path::new("empty-dst.db"));
        let mut db = Database::create(vfs.clone(), src, PAGE_SIZE).expect("create");

        db.backup(dst).expect("backup");

        assert_eq!(vfs.contents(dst), vfs.contents(src));
        let mut copy = Database::open(vfs, dst, OpenMode::ReadOnly).expect("open copy");
        assert!(copy.check_integrity().expect("check").is_clean());
    }

    #[test]
    fn backup_at_the_largest_page_size_is_byte_identical() {
        let vfs = Arc::new(MemVfs::new());
        let (src, dst) = (Path::new("wide-src.db"), Path::new("wide-dst.db"));
        let mut db = Database::create(vfs.clone(), src, MAX_PAGE_SIZE).expect("create");
        db.write(|db| {
            let label = db.ensure_label("Item")?;
            (0..2_000).try_for_each(|_| db.create_node(&[label], vec![]).map(drop))
        })
        .expect("seed");

        db.backup(dst).expect("backup");

        assert_eq!(vfs.contents(dst), vfs.contents(src));
    }

    #[test]
    fn backup_after_deletes_keeps_the_free_pages_consistent() {
        let vfs = Arc::new(MemVfs::new());
        let (src, dst) = (Path::new("freed-src.db"), Path::new("freed-dst.db"));
        let mut db = Database::create(vfs.clone(), src, PAGE_SIZE).expect("create");
        let ids = db
            .write(|db| {
                let label = db.ensure_label("Item")?;
                (0..2_000)
                    .map(|_| db.create_node(&[label], vec![]))
                    .collect::<Result<Vec<u64>>>()
            })
            .expect("seed");
        db.write(|db| {
            ids.iter()
                .skip(100)
                .try_for_each(|&id| db.delete_node(id, true).map(drop))
        })
        .expect("delete");

        db.backup(dst).expect("backup");

        assert_eq!(vfs.contents(dst), vfs.contents(src));
        let mut copy = Database::open(vfs, dst, OpenMode::ReadOnly).expect("open copy");
        assert!(copy.check_integrity().expect("check").is_clean());
    }

    #[test]
    fn backup_keeps_a_read_lock_the_caller_holds() {
        let vfs = Arc::new(MemVfs::new());
        let (src, dst) = (Path::new("held-src.db"), Path::new("held-dst.db"));
        let mut db = database_with_nodes(&vfs, src, 1);
        let mut writer =
            Database::open_with_busy_timeout(vfs, src, OpenMode::ReadWrite, Duration::ZERO)
                .expect("writer");
        db.begin_read().expect("read lock");

        db.backup(dst).expect("backup");

        let err = writer
            .begin_write()
            .expect_err("the reader still holds its lock");
        assert_eq!(err.code(), ErrorCode::Busy);
        db.end_read().expect("end read");
        writer
            .begin_write()
            .expect("lock free once the reader ends");
        writer.rollback().expect("rollback");
    }

    #[test]
    fn in_memory_backup_leaves_the_real_filesystem_alone() {
        let dir = tempfile::tempdir().expect("tempdir");
        let nested = dir.path().join("nested");
        let vfs = Arc::new(MemVfs::new());
        let mut db = database_with_nodes(&vfs, Path::new("mem-src.db"), 1);

        db.backup(&nested.join("copy.db")).expect("backup");

        assert!(!nested.exists(), "{} was created on disk", nested.display());
    }

    /// Where [`FailingVfs`] injects its I/O error.
    #[derive(Debug, Clone, Copy, PartialEq)]
    enum FailPoint {
        /// `sync_all` on the temporary copy.
        TempSync,
        /// The rename that publishes the copy.
        Rename,
    }

    /// A [`MemVfs`] that fails once the backup reaches `fail`.
    struct FailingVfs {
        inner: Arc<MemVfs>,
        fail: FailPoint,
    }

    fn injected() -> Error {
        Error::new(ErrorCode::Io, "injected failure")
    }

    impl Vfs for FailingVfs {
        fn open(&self, path: &Path, mode: OpenMode) -> Result<Box<dyn File>> {
            let file = self.inner.open(path, mode)?;
            let is_temp = path.to_string_lossy().contains(".backup-");
            if self.fail == FailPoint::TempSync && is_temp {
                return Ok(Box::new(FailingSync(file)));
            }
            Ok(file)
        }
        fn remove(&self, path: &Path) -> Result<()> {
            self.inner.remove(path)
        }
        fn exists(&self, path: &Path) -> Result<bool> {
            self.inner.exists(path)
        }
        fn create_dir_all(&self, _path: &Path) -> Result<()> {
            Ok(())
        }
        fn rename(&self, from: &Path, to: &Path) -> Result<()> {
            match self.fail {
                FailPoint::Rename => Err(injected()),
                FailPoint::TempSync => self.inner.rename(from, to),
            }
        }
        fn namespace_id(&self) -> usize {
            self.inner.namespace_id()
        }
    }

    /// A file whose `sync_all` always fails.
    struct FailingSync(Box<dyn File>);

    impl File for FailingSync {
        fn read_at(&self, buf: &mut [u8], offset: u64) -> Result<()> {
            self.0.read_at(buf, offset)
        }
        fn write_at(&self, buf: &[u8], offset: u64) -> Result<()> {
            self.0.write_at(buf, offset)
        }
        fn size(&self) -> Result<u64> {
            self.0.size()
        }
        fn set_len(&self, len: u64) -> Result<()> {
            self.0.set_len(len)
        }
        fn sync_data(&self) -> Result<()> {
            self.0.sync_data()
        }
        fn sync_all(&self) -> Result<()> {
            Err(injected())
        }
        fn lock(&self, level: LockLevel) -> Result<()> {
            self.0.lock(level)
        }
        fn unlock(&self, level: LockLevel) -> Result<()> {
            self.0.unlock(level)
        }
        fn path(&self) -> &Path {
            self.0.path()
        }
    }

    #[test]
    fn an_io_failure_leaves_the_destination_and_no_temp_file() {
        for fail in [FailPoint::TempSync, FailPoint::Rename] {
            let inner = Arc::new(MemVfs::new());
            let (src, dst) = (Path::new("io-src.db"), Path::new("io-dst.db"));
            drop(database_with_nodes(&inner, src, 50));
            let vfs = Arc::new(FailingVfs {
                inner: Arc::clone(&inner),
                fail,
            });
            let mut db = Database::open(vfs, src, OpenMode::ReadWrite).expect("open");

            let err = db.backup(dst).expect_err("injected failure");

            assert_eq!(err.code(), ErrorCode::Io, "{fail:?}");
            assert!(inner.contents(dst).is_none(), "{fail:?}");
            assert!(stray_files(&inner, &[src, dst]).is_empty(), "{fail:?}");
        }
    }

    #[test]
    fn a_copy_that_fails_its_check_is_discarded() {
        let vfs = Arc::new(MemVfs::new());
        let (src, dst) = (Path::new("bad-src.db"), Path::new("bad-dst.db"));
        let mut db = database_with_nodes(&vfs, src, 500);
        {
            // Flip a byte past page 1, where the node records live.
            let mut store = vfs.store().lock().expect("store");
            let file = store.get_mut(src).expect("source");
            let last = file.len() - 1;
            file[last] ^= 0xff;
        }

        let err = db.backup(dst).expect_err("corrupt source");

        assert_eq!(err.code(), ErrorCode::Corrupt);
        assert!(vfs.contents(dst).is_none());
        assert!(stray_files(&vfs, &[src]).is_empty());
    }
}
