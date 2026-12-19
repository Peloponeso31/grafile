//! VACUUM: rebuild the database into a compact file and put it in place.
//!
//! Deleting records frees pages but never shrinks the file. A vacuum copies
//! the catalog and the node and relationship tables, in key order, into a
//! new file whose pages they fill completely, regenerates the bitmaps and
//! indexes there, and checks the result. The copy then replaces the original
//! page by page under the rollback journal, as a backup onto an existing
//! database does: a crash at any point leaves the old or the vacuumed
//! contents, and other connections read the new file at their next
//! statement. Node and relationship ids do not change.
//!
//! While the copy is made the shared lock is held, so writers wait (up to
//! their busy timeout); readers are only kept out while the file is
//! replaced. At its peak the vacuum uses disk space for the original, the
//! copy and a journal of the original: about three times the database.

use std::path::Path;
use std::sync::Arc;

use indicatif::ProgressBar;

use super::Database;
use super::backup::temp_sibling;
use super::integrity::rebuild;
use crate::btree::{Btree, TreeKind};
use crate::error::{Error, ErrorCode, Result};
use crate::pager::Pager;
use crate::vfs::{OpenMode, journal_path};

impl Database {
    /// Rebuild the database into a compact file and replace this one with
    /// it, returning the space freed pages occupy to the filesystem.
    ///
    /// # Errors
    ///
    /// See [`Self::vacuum_with_progress`].
    ///
    /// # Examples
    ///
    /// ```
    /// use std::{path::Path, sync::Arc};
    /// use grafile::engine::Database;
    /// use grafile::vfs::mem::MemVfs;
    ///
    /// let vfs = Arc::new(MemVfs::new());
    /// let mut db = Database::create(vfs.clone(), Path::new("graph.db"), 4096)?;
    /// let ids = db.write(|db| {
    ///     let item = db.ensure_label("Item")?;
    ///     (0..2000).map(|_| db.create_node(&[item], vec![])).collect::<Result<Vec<_>, _>>()
    /// })?;
    /// db.write(|db| ids.iter().try_for_each(|id| db.delete_node(*id, true).map(drop)))?;
    /// let size = |vfs: &MemVfs| vfs.contents(Path::new("graph.db")).map_or(0, |bytes| bytes.len());
    /// let before = size(&vfs);
    /// db.vacuum()?;
    /// assert!(size(&vfs) < before);
    /// # Ok::<(), grafile::Error>(())
    /// ```
    pub fn vacuum(&mut self) -> Result<()> {
        self.vacuum_with_progress(&ProgressBar::hidden())
    }

    /// [`Self::vacuum`] reporting progress to `progress`: records copied
    /// (message `copying records`), then the regenerated bitmaps and
    /// indexes, the check of the copy (`checking`) and the pages replaced
    /// (`replacing`).
    ///
    /// # Arguments
    ///
    /// * `progress` - Bar reused for every stage
    ///
    /// # Errors
    ///
    /// Returns `Misuse` inside a write transaction; `ReadOnly` on a
    /// read-only connection; `Busy` when another connection holds the lock
    /// past the busy timeout, or committed while the copy was made (nothing
    /// is lost: try again); `Corrupt` when the database is damaged or the
    /// copy fails its integrity check; `Full` when the disk cannot hold the
    /// copy; and other I/O errors. On any error the database keeps its
    /// contents and no temporary file is left.
    pub fn vacuum_with_progress(&mut self, progress: &ProgressBar) -> Result<()> {
        if self.in_write_txn() {
            return Err(Error::misuse("VACUUM cannot run inside a transaction"));
        }
        if !self.pager.is_writable() {
            return Err(Error::new(
                ErrorCode::ReadOnly,
                "database was opened read-only",
            ));
        }
        // `Arc::clone` copies the pointer, not the VFS.
        let vfs = Arc::clone(self.vfs());
        let temp = temp_sibling(self.path(), "vacuum");
        let outcome = self
            .write_compacted_copy(&temp, progress)
            .and_then(|data_version| self.replace_with_copy(&temp, data_version, progress));
        // A copy that failed mid-transaction leaves its journal behind too.
        let cleanup = vfs
            .remove(&temp)
            .and_then(|()| vfs.remove(&journal_path(&temp)));
        if outcome.is_ok() && self.begin_read().is_ok() {
            // Taking the lock reloaded the catalog and the tree roots, which
            // all moved. Should it fail, the next statement reloads them.
            let _ = self.end_read();
        }
        outcome.and(cleanup)
    }

    /// Write the compacted copy to `temp` and check it.
    ///
    /// # Returns
    ///
    /// The pager's data version the copy was read at.
    fn write_compacted_copy(&mut self, temp: &Path, progress: &ProgressBar) -> Result<u64> {
        self.begin_read()?;
        let built = self
            .build_copy(temp, progress)
            .map(|()| self.pager.data_version());
        let released = self.end_read();
        let data_version = built?;
        released?;
        progress.set_position(0);
        progress.set_message("checking");
        let mut copy = Database::open(Arc::clone(self.vfs()), temp, OpenMode::ReadOnly)?;
        let report = copy.check_integrity_with_progress(progress)?;
        if report.is_clean() {
            return Ok(data_version);
        }
        Err(Error::corrupt(format!(
            "the vacuumed copy failed its integrity check and was discarded:\n{report}"
        )))
    }

    /// Copy the primary trees in key order into a new database at `temp`,
    /// then regenerate its bitmaps and indexes. Expects the shared lock.
    fn build_copy(&mut self, temp: &Path, progress: &ProgressBar) -> Result<()> {
        let page_size = u32::try_from(self.pager.page_size())
            .map_err(|_| Error::internal("page size exceeds 32 bits"))?;
        let mut copy = Database::create(Arc::clone(self.vfs()), temp, page_size)?;
        copy.set_cache_size(self.cache_size());
        copy.set_sort_memory(self.sort_memory());
        let header = self.header().clone();
        let schema = self.schema().clone();
        let sources = [
            Btree::from_root(self.catalog.root(), TreeKind::Table),
            self.nodes,
            self.edges,
        ];
        copy.write(|copy| {
            progress.set_message("copying records");
            let targets = [
                Btree::from_root(copy.catalog.root(), TreeKind::Table),
                copy.nodes,
                copy.edges,
            ];
            for (source, mut target) in sources.into_iter().zip(targets) {
                // A bulk build writes the top of the tree into its existing
                // root page, so the roots in the header stay valid.
                target.try_build_sorted(
                    &mut copy.pager,
                    tree_entries(&mut self.pager, source, progress),
                )?;
            }
            // Ids, counters and identity come from the original; the page
            // layout is the copy's own.
            copy.pager.update_header(|copied| {
                let layout = (
                    copied.page_count,
                    copied.freelist_trunk,
                    copied.freelist_count,
                    copied.catalog_root,
                    copied.node_root,
                    copied.edge_root,
                    copied.fragment_root,
                );
                *copied = header.clone();
                (
                    copied.page_count,
                    copied.freelist_trunk,
                    copied.freelist_count,
                    copied.catalog_root,
                    copied.node_root,
                    copied.edge_root,
                    copied.fragment_root,
                ) = layout;
            });
            copy.reload_catalog()?;
            // The copied index entries name pages of the original file. Give
            // each index an empty tree for the rebuild to replace and fill.
            for def in &schema.node_indexes {
                let root = Btree::create(&mut copy.pager, TreeKind::Index)?.root();
                copy.replace_node_index_root(def.id, root)?;
            }
            for def in &schema.edge_indexes {
                let root = Btree::create(&mut copy.pager, TreeKind::Index)?.root();
                copy.replace_edge_index_root(def.id, root)?;
            }
            for def in &schema.fulltext_indexes {
                let root = Btree::create(&mut copy.pager, TreeKind::Index)?.root();
                copy.catalog
                    .set_fulltext_root(&mut copy.pager, def.id, root)?;
            }
            rebuild(copy, progress).map(drop)
        })
    }

    /// Replace this database with the checked copy at `temp`, unless another
    /// connection committed since `data_version`.
    fn replace_with_copy(
        &mut self,
        temp: &Path,
        data_version: u64,
        progress: &ProgressBar,
    ) -> Result<()> {
        // The integrity check finished the bar; `reset` starts it again.
        progress.reset();
        progress.set_message("replacing");
        let image = self.vfs().open(temp, OpenMode::ReadOnly)?;
        self.pager
            .overwrite_from_unchanged(&*image, data_version, progress)
    }
}

/// The entries of `tree` in key order, read one at a time, counting each
/// on `progress`.
fn tree_entries<'a>(
    pager: &'a mut Pager,
    tree: Btree,
    progress: &'a ProgressBar,
) -> impl Iterator<Item = Result<(Vec<u8>, Vec<u8>)>> + 'a {
    let mut cursor = tree.cursor();
    let mut started = false;
    // `from_fn` turns the closure into an iterator: each call yields the
    // next entry, and `None` ends it.
    std::iter::from_fn(move || {
        let advanced = if started {
            cursor.next(pager)
        } else {
            started = true;
            cursor.first(pager)
        };
        match advanced {
            Ok(true) => {
                progress.inc(1);
                Some(
                    cursor
                        .value(pager)
                        .map(|value| (cursor.key().to_vec(), value)),
                )
            }
            Ok(false) => None,
            Err(err) => Some(Err(err)),
        }
    })
}
