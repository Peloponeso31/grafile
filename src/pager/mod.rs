//! Pager: page cache, transactions, rollback journal, freelist.
//!
//! The pager is the only layer that knows about file offsets and page
//! allocation. All higher layers access pages through it, which guarantees
//! that every modified page is journaled before it is touched and that
//! checksums are verified on every read.

mod busy;
pub mod header;
pub mod journal;
mod writer_lock;

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use hashbrown::HashMap;
use hashlink::LinkedHashSet;
use indicatif::ProgressBar;

use crate::error::{Error, ErrorCode, Result};
use crate::vfs::{File, LockLevel, OpenMode, Vfs, journal_path};

pub use header::{
    DB_HEADER_END, DEFAULT_PAGE_SIZE, DatabaseHeader, INVALID_PAGE, MAX_PAGE_SIZE, MIN_PAGE_SIZE,
    PAGE_HEADER_SIZE, PageHeader, PageNo, PageType, verify_page_checksum, write_page_checksum,
};

/// Default number of pages kept in the cache (16 MiB at 8 KiB pages).
pub const DEFAULT_CACHE_PAGES: usize = 2048;

/// Bytes read and written per step when copying the file for a backup.
const COPY_CHUNK_BYTES: usize = 1 << 20;

/// Offset of the freelist trunk's next pointer within the page.
const FREELIST_NEXT_OFFSET: usize = header::PAGE_HEADER_SIZE;
/// Offset of the freelist trunk's entry count within the page.
const FREELIST_COUNT_OFFSET: usize = header::PAGE_HEADER_SIZE + 4;
/// Offset of the freelist trunk's first page-number entry.
const FREELIST_ENTRIES_OFFSET: usize = header::PAGE_HEADER_SIZE + 8;

/// Which lock the pager currently holds on the database file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LockState {
    None,
    Shared,
    Exclusive,
}

struct Frame {
    data: Box<[u8]>,
    dirty: bool,
    /// Bumped on every mutation so cursors can detect stale cached metadata.
    generation: u64,
}

/// State for an in-flight write transaction.
struct WriteTxn {
    journal: Box<dyn File>,
    /// Database header as it was before the transaction, restored on rollback.
    header_snapshot: DatabaseHeader,
    salt: u64,
    /// Pages whose original image is already in the journal.
    journaled: HashSet<u32>,
    journal_offset: u64,
    record_count: u64,
    /// Whether commit began writing pages to the database file; a rollback
    /// after that point must replay the journal to undo them.
    pages_written: bool,
    /// Whether the journal's directory entry has been flushed.
    entry_synced: bool,
}

impl WriteTxn {
    /// Write the journal header naming every record so far, then sync it.
    /// From here on the journal is hot: a crash rolls the database back.
    ///
    /// The first seal of a transaction also flushes the journal's directory
    /// entry. The journal is created anew in every transaction, and its
    /// records are worthless if power loss drops the file itself while the
    /// database already holds pages of the transaction. SQLite flushes the
    /// directory of a new journal for the same reason.
    fn seal(&mut self, page_size: usize, vfs: &dyn Vfs, journal_path: &Path) -> Result<()> {
        let mut header_block = vec![0u8; page_size];
        journal::JournalHeader {
            page_size: page_size as u32,
            change_counter: self.header_snapshot.change_counter,
            salt: self.salt,
            record_count: self.record_count,
        }
        .encode(&mut header_block);
        self.journal.write_at(&header_block, 0)?;
        self.journal.sync_all()?;
        if !self.entry_synced {
            vfs.sync_dir(journal_path)?;
            self.entry_synced = true;
        }
        Ok(())
    }
}

/// Visit pages `1..=page_count` of `file` in chunks of whole pages of at
/// most [`COPY_CHUNK_BYTES`] (at least one page), passing each chunk with
/// the number of its first page. Memory stays at one chunk whatever the
/// file size.
fn for_each_chunk(
    file: &dyn File,
    page_size: usize,
    page_count: u64,
    mut visit: impl FnMut(u64, &mut [u8]) -> Result<()>,
) -> Result<()> {
    let total_bytes = page_count * page_size as u64;
    let chunk_len = COPY_CHUNK_BYTES.max(page_size) / page_size * page_size;
    let mut buffer = vec![0u8; chunk_len];
    let mut offset = 0u64;
    while offset < total_bytes {
        // `min` keeps the value at most `chunk_len`, so the cast is lossless.
        let len = (total_bytes - offset).min(chunk_len as u64) as usize;
        let chunk = &mut buffer[..len];
        file.read_at(chunk, offset)?;
        visit(offset / page_size as u64 + 1, chunk)?;
        offset += len as u64;
    }
    Ok(())
}

/// Borrowed page contents plus the frame generation.
#[derive(Debug)]
pub struct PageRef<'a> {
    data: &'a [u8],
    generation: u64,
}

impl<'a> PageRef<'a> {
    /// The raw page bytes.
    pub fn data(&self) -> &'a [u8] {
        self.data
    }

    /// Generation of the cached frame; changes on every mutation.
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// Parsed page header.
    pub fn header(&self) -> Result<PageHeader> {
        PageHeader::parse(self.data)
    }
}

/// The pager: caches pages, journals writes, and manages the freelist.
pub struct Pager {
    vfs: Arc<dyn Vfs>,
    file: Box<dyn File>,
    path: PathBuf,
    /// `path` normalized for the process-wide writer registry.
    writer_key: PathBuf,
    journal_path: PathBuf,
    header: DatabaseHeader,
    header_dirty: bool,
    page_size: usize,
    cache: HashMap<u32, Frame>,
    /// Clean cached pages, least recently used first; dirty pages cannot be
    /// evicted, only spilled (see [`Pager::spill`]).
    clean_lru: LinkedHashSet<u32>,
    cache_capacity: usize,
    /// Number of dirty frames in `cache`.
    dirty_count: usize,
    /// Dirty frames a transaction may accumulate before they are spilled to
    /// the database file.
    spill_threshold: usize,
    writable: bool,
    txn: Option<WriteTxn>,
    lock: LockState,
    /// Process-global writer slot held while a write transaction is active.
    writer_claim: Option<std::sync::Arc<writer_lock::PathClaim>>,
    /// Bumped whenever a write transaction begins or ends; caches layered on
    /// top of the pager use it to invalidate themselves after rollback.
    txn_generation: u64,
    /// Bumped whenever the file changed under this connection (another
    /// connection committed, or a crashed writer's journal was replayed).
    data_version: u64,
    /// Bumped whenever any cached page may change contents (a write, an
    /// allocation, a transaction's end or a cache reload), so layers above
    /// can trust what they remember about pages while it stays put.
    content_epoch: u64,
    /// How long a lock request retries while another connection holds it.
    busy_timeout: Duration,
}

impl Pager {
    /// Create a new database file with the given page size.
    pub fn create(vfs: Arc<dyn Vfs>, path: &Path, page_size: u32) -> Result<Self> {
        let path = &vfs.full_path(path)?;
        let header = DatabaseHeader::new(page_size)?;
        if vfs.exists(path)? {
            return Err(Error::new(
                ErrorCode::Exists,
                format!("refusing to overwrite existing file {}", path.display()),
            ));
        }
        vfs.create_dir_all(path)?;
        let file = vfs.open(path, OpenMode::Create)?;
        let mut page_one = vec![0u8; header.page_size as usize];
        write_header_page(&mut page_one, &header)?;
        write_page_checksum(&mut page_one);
        file.write_at(&page_one, 0)?;
        file.sync_all()?;
        // Without this the new file itself could vanish at power loss.
        vfs.sync_dir(path)?;
        let mut pager = Self {
            vfs,
            file,
            path: path.to_path_buf(),
            writer_key: writer_lock::registry_path(path),
            journal_path: journal_path(path),
            page_size: header.page_size as usize,
            header,
            header_dirty: false,
            cache: HashMap::new(),
            clean_lru: LinkedHashSet::new(),
            cache_capacity: DEFAULT_CACHE_PAGES,
            dirty_count: 0,
            spill_threshold: DEFAULT_CACHE_PAGES,
            writable: true,
            txn: None,
            lock: LockState::None,
            writer_claim: None,
            txn_generation: 0,
            data_version: 0,
            content_epoch: 0,
            busy_timeout: Duration::ZERO,
        };
        pager.insert_clean(1, page_one.into_boxed_slice());
        Ok(pager)
    }

    /// Open an existing database file, recovering a hot journal if present.
    ///
    /// Fails with `Busy` at once if another connection holds the exclusive
    /// lock; see [`Pager::open_with_busy_timeout`] to wait instead.
    pub fn open(vfs: Arc<dyn Vfs>, path: &Path, mode: OpenMode) -> Result<Self> {
        Self::open_with_busy_timeout(vfs, path, mode, Duration::ZERO)
    }

    /// Open an existing database file, waiting up to `busy_timeout` for
    /// locks held by other connections, here and on every later lock request.
    ///
    /// # Arguments
    ///
    /// * `vfs` - Filesystem the database lives on
    /// * `path` - Database file path
    /// * `mode` - Read-only or read-write access
    /// * `busy_timeout` - Longest wait per lock request; zero fails at once
    ///
    /// # Errors
    ///
    /// Returns `Busy` if a lock stays taken past the timeout, and the usual
    /// I/O, format and corruption errors otherwise.
    pub fn open_with_busy_timeout(
        vfs: Arc<dyn Vfs>,
        path: &Path,
        mode: OpenMode,
        busy_timeout: Duration,
    ) -> Result<Self> {
        let path = &vfs.full_path(path)?;
        let file = vfs.open(path, mode)?;
        let jpath = journal_path(path);
        // Hold the shared lock while reading page 1 so a concurrent writer
        // cannot tear it or delete the journal between our checks.
        busy::retry_busy(busy_timeout, || file.lock(LockLevel::Shared))?;
        let read = Self::read_page_one(vfs.as_ref(), &*file, &jpath, mode, busy_timeout);
        let unlock = file.unlock(LockLevel::Shared);
        let (page_one, header) = read?;
        unlock?;
        let mut pager = Self {
            vfs,
            file,
            path: path.to_path_buf(),
            writer_key: writer_lock::registry_path(path),
            journal_path: jpath,
            page_size: page_one.len(),
            header,
            header_dirty: false,
            cache: HashMap::new(),
            clean_lru: LinkedHashSet::new(),
            cache_capacity: DEFAULT_CACHE_PAGES,
            dirty_count: 0,
            spill_threshold: DEFAULT_CACHE_PAGES,
            writable: mode.is_writable(),
            txn: None,
            lock: LockState::None,
            writer_claim: None,
            txn_generation: 0,
            data_version: 0,
            content_epoch: 0,
            busy_timeout,
        };
        pager.insert_clean(1, page_one.into_boxed_slice());
        Ok(pager)
    }

    /// Validate the file, recover a hot journal, and read page 1 with its
    /// header. Expects the shared lock held and leaves it held.
    fn read_page_one(
        vfs: &dyn Vfs,
        file: &dyn File,
        jpath: &Path,
        mode: OpenMode,
        busy_timeout: Duration,
    ) -> Result<(Vec<u8>, DatabaseHeader)> {
        let path = file.path();
        let size = file.size()?;
        if size < DB_HEADER_END as u64 {
            return Err(Error::new(
                ErrorCode::NotADb,
                format!("{} is too small to be a grafile database", path.display()),
            ));
        }
        let mut header_bytes = vec![0u8; DB_HEADER_END];
        file.read_at(&mut header_bytes, 0)?;
        let page_size = DatabaseHeader::parse(&header_bytes)?.page_size as usize;
        if size < page_size as u64 {
            return Err(Error::corrupt(format!(
                "{} is shorter than one page",
                path.display()
            )));
        }
        if vfs.exists(jpath)? {
            Self::recover_journal(vfs, file, jpath, mode, busy_timeout)?;
        }
        let mut page_one = vec![0u8; page_size];
        file.read_at(&mut page_one, 0)?;
        verify_page_checksum(&page_one, 1)?;
        let header = DatabaseHeader::parse(&page_one)?;
        if header.page_count < 1 {
            return Err(Error::corrupt("database header declares zero pages"));
        }
        Ok((page_one, header))
    }

    /// Replay a hot journal. Expects the shared lock held and leaves it held;
    /// a writable replay upgrades to the exclusive lock in between.
    fn recover_journal(
        vfs: &dyn Vfs,
        file: &dyn File,
        jpath: &Path,
        mode: OpenMode,
        busy_timeout: Duration,
    ) -> Result<()> {
        if !mode.is_writable() {
            if Self::journal_is_hot(vfs, jpath)? {
                return Err(Error::new(
                    ErrorCode::ReadOnly,
                    "database needs journal recovery but was opened read-only",
                ));
            }
            return Ok(());
        }
        file.unlock(LockLevel::Shared)?;
        busy::retry_busy(busy_timeout, || file.lock(LockLevel::Exclusive))?;
        let result = (|| {
            // Another process may have recovered and removed it first.
            if !vfs.exists(jpath)? {
                return Ok(());
            }
            let journal_file = vfs.open(jpath, OpenMode::ReadWrite)?;
            journal::recover(file, &*journal_file)?;
            drop(journal_file);
            vfs.remove(jpath)
        })();
        let unlock = file.unlock(LockLevel::Exclusive);
        let relock = busy::retry_busy(busy_timeout, || file.lock(LockLevel::Shared));
        result?;
        unlock?;
        relock
    }

    /// The VFS this pager opened its file through.
    pub fn vfs(&self) -> &Arc<dyn Vfs> {
        &self.vfs
    }

    /// Database path.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Whether the file was opened for writing.
    pub fn is_writable(&self) -> bool {
        self.writable
    }

    /// Page size in bytes.
    pub fn page_size(&self) -> usize {
        self.page_size
    }

    /// Current database header.
    pub fn header(&self) -> &DatabaseHeader {
        &self.header
    }

    /// Mutate the database header; changes are persisted on commit.
    pub fn update_header<R>(&mut self, f: impl FnOnce(&mut DatabaseHeader) -> R) -> R {
        let result = f(&mut self.header);
        self.header_dirty = true;
        result
    }

    /// Whether a write transaction is active.
    pub fn in_write_txn(&self) -> bool {
        self.txn.is_some()
    }

    /// Counter bumped whenever a cached page may have changed: while it
    /// holds still, every page reads as it did.
    pub fn content_epoch(&self) -> u64 {
        self.content_epoch
    }

    /// Counter bumped when a write transaction begins or ends.
    pub fn txn_generation(&self) -> u64 {
        self.txn_generation
    }

    /// Counter that moves whenever the file changed under this connection,
    /// like SQLite's `PRAGMA data_version`: another connection committed or
    /// a crashed writer's journal was replayed. This connection's own
    /// commits leave it unchanged. Layers above the pager compare it with a
    /// value they saved to learn that their cached state is stale.
    pub fn data_version(&self) -> u64 {
        self.data_version
    }

    /// How long a lock request waits for other connections before failing
    /// with `Busy`.
    pub fn busy_timeout(&self) -> Duration {
        self.busy_timeout
    }

    /// Set how long lock requests wait for other connections.
    ///
    /// # Arguments
    ///
    /// * `timeout` - Longest wait per lock request; zero fails at once
    pub fn set_busy_timeout(&mut self, timeout: Duration) {
        self.busy_timeout = timeout;
    }

    /// Acquire a file lock, retrying while another connection holds it.
    fn lock_file(&self, level: LockLevel) -> Result<()> {
        busy::retry_busy(self.busy_timeout, || self.file.lock(level))
    }

    /// Configure how many dirty pages a write transaction keeps in memory
    /// before writing them to the database file early (SQLite's
    /// `cache_spill`). Lower values bound a large transaction's memory at
    /// the cost of more journal syncs.
    ///
    /// # Arguments
    ///
    /// * `pages` - Dirty pages allowed in memory; 0 counts as 1
    pub fn set_spill_threshold(&mut self, pages: usize) {
        self.spill_threshold = pages.max(1);
    }

    /// Whether the open write transaction has written pages to the
    /// database file.
    #[cfg(test)]
    pub(crate) fn spilled(&self) -> bool {
        self.txn.as_ref().is_some_and(|txn| txn.pages_written)
    }

    /// Page cache capacity in pages.
    pub fn cache_capacity(&self) -> usize {
        self.cache_capacity
    }

    /// Configure the page cache capacity in pages.
    pub fn set_cache_capacity(&mut self, pages: usize) {
        self.cache_capacity = pages.max(8);
        self.evict_if_needed(None);
    }

    /// Acquire the shared lock for a read snapshot (idempotent).
    ///
    /// On the first acquisition the pager recovers a hot journal left by a
    /// crashed writer and drops its page cache if another connection has
    /// committed since the cache was filled, so readers never observe stale
    /// or partially committed state.
    pub fn begin_read(&mut self) -> Result<()> {
        match self.lock {
            LockState::None => {
                self.lock_file(LockLevel::Shared)?;
                self.lock = LockState::Shared;
                let refreshed = self
                    .ensure_no_hot_journal()
                    .and_then(|()| self.refresh_if_changed());
                if refreshed.is_err() && self.lock == LockState::Shared {
                    // A lock left held would read as a read in progress, and
                    // the next call would skip the refresh that just failed.
                    let _ = self.file.unlock(LockLevel::Shared);
                    self.lock = LockState::None;
                }
                refreshed
            }
            LockState::Shared | LockState::Exclusive => Ok(()),
        }
    }

    /// Recover a hot journal before reading. Assumes the shared lock is held
    /// and leaves it held afterwards.
    fn ensure_no_hot_journal(&mut self) -> Result<()> {
        if !self.vfs.exists(&self.journal_path)? {
            return Ok(());
        }
        if !self.writable {
            if Self::journal_is_hot(self.vfs.as_ref(), &self.journal_path)? {
                return Err(Error::new(
                    ErrorCode::ReadOnly,
                    "database needs journal recovery but was opened read-only",
                ));
            }
            return Ok(());
        }
        // Replay requires the exclusive lock.
        self.file.unlock(LockLevel::Shared)?;
        self.lock = LockState::None;
        self.lock_file(LockLevel::Exclusive)?;
        let result: Result<bool> = (|| {
            if !self.vfs.exists(&self.journal_path)? {
                // Another process recovered and removed it first.
                return Ok(false);
            }
            let journal_file = self.vfs.open(&self.journal_path, OpenMode::ReadWrite)?;
            journal::recover(&*self.file, &*journal_file)?;
            drop(journal_file);
            self.vfs.remove(&self.journal_path)?;
            Ok(true)
        })();
        let unlock = self.file.unlock(LockLevel::Exclusive);
        self.lock_file(LockLevel::Shared)?;
        self.lock = LockState::Shared;
        let recovered = result?;
        unlock?;
        if recovered {
            self.invalidate_cache()?;
        }
        Ok(())
    }

    /// Whether the journal file carries a valid transaction header.
    fn journal_is_hot(vfs: &dyn Vfs, path: &Path) -> Result<bool> {
        let journal_file = match vfs.open(path, OpenMode::ReadOnly) {
            Ok(file) => file,
            // A writer finished and removed it after our existence check.
            Err(err) if err.code() == ErrorCode::NotFound => return Ok(false),
            Err(err) => return Err(err),
        };
        let mut block = vec![0u8; journal::JOURNAL_HEADER_SIZE];
        journal_file.read_at(&mut block, 0)?;
        Ok(journal::JournalHeader::parse(&block)?.is_some())
    }

    /// Drop the cache when the on-disk change counter has moved past the
    /// cached header (another connection committed).
    fn refresh_if_changed(&mut self) -> Result<()> {
        if self.txn.is_some() {
            return Ok(());
        }
        let mut header_bytes = vec![0u8; DB_HEADER_END];
        self.file.read_at(&mut header_bytes, 0)?;
        let on_disk = DatabaseHeader::parse(&header_bytes)?;
        if on_disk.change_counter != self.header.change_counter {
            self.invalidate_cache()?;
        }
        Ok(())
    }

    /// Discard every cached page and reload page 1 from disk.
    fn invalidate_cache(&mut self) -> Result<()> {
        self.data_version = self.data_version.wrapping_add(1);
        self.content_epoch = self.content_epoch.wrapping_add(1);
        self.cache.clear();
        self.clean_lru.clear();
        self.dirty_count = 0;
        self.header_dirty = false;
        let mut page_one = vec![0u8; self.page_size];
        self.file.read_at(&mut page_one, 0)?;
        verify_page_checksum(&page_one, 1)?;
        self.header = DatabaseHeader::parse(&page_one)?;
        self.insert_clean(1, page_one.into_boxed_slice());
        Ok(())
    }

    fn release_writer_claim(&mut self) {
        if let Some(claim) = self.writer_claim.take() {
            writer_lock::release(&claim);
        }
    }

    /// Release a shared read lock if held.
    pub fn end_read(&mut self) -> Result<()> {
        if self.lock == LockState::Shared {
            self.file.unlock(LockLevel::Shared)?;
            self.lock = LockState::None;
        }
        Ok(())
    }

    /// Copy the committed database image into `dst`, holding the shared lock
    /// for the duration of the copy so no commit can tear it.
    ///
    /// Pages are read straight from the file, bypassing the page cache, so
    /// the copy does not evict this connection's working set. Writers wait
    /// (up to their busy timeout) until the copy finishes. A read lock the
    /// caller already holds stays held; otherwise the lock is released.
    ///
    /// # Arguments
    ///
    /// * `dst` - File to write the image into, at the same offsets
    /// * `progress` - Bar whose length is set to the page count; it is left
    ///   running so the caller can reuse it for a later stage
    ///
    /// # Returns
    ///
    /// The number of pages copied
    ///
    /// # Errors
    ///
    /// Returns `Misuse` inside a write transaction (the copy would omit its
    /// uncommitted pages), `Busy` if a writer keeps the lock past the busy
    /// timeout, and I/O errors from either file.
    pub fn copy_to(&mut self, dst: &dyn File, progress: &ProgressBar) -> Result<u64> {
        if self.txn.is_some() {
            return Err(Error::misuse("cannot back up inside a write transaction"));
        }
        let already_locked = self.lock != LockState::None;
        self.begin_read()?;
        let copied = self.copy_pages(dst, progress);
        if already_locked {
            return copied;
        }
        let unlock = self.end_read();
        let pages = copied?;
        unlock?;
        Ok(pages)
    }

    /// Copy pages `1..=page_count` into `dst`. Expects the shared lock held.
    fn copy_pages(&self, dst: &dyn File, progress: &ProgressBar) -> Result<u64> {
        let page_count = self.header.page_count;
        let page_size = self.page_size as u64;
        progress.set_length(page_count);
        for_each_chunk(&*self.file, self.page_size, page_count, |first, chunk| {
            dst.write_at(chunk, (first - 1) * page_size)?;
            progress.inc(chunk.len() as u64 / page_size);
            Ok(())
        })?;
        dst.set_len(page_count * page_size)?;
        Ok(page_count)
    }

    /// Replace the whole database with the file `image`, the way a commit
    /// changes pages: under the exclusive lock, after every current page is
    /// in the rollback journal. A crash therefore leaves the old or the new
    /// contents, and connections that have this file open read the new
    /// contents at their next statement, as after any other commit.
    ///
    /// Page 1 of the image gets a change counter past this file's, so every
    /// open connection notices the change; all other pages are copied as
    /// they are.
    ///
    /// # Arguments
    ///
    /// * `image` - A complete database file with this file's page size
    /// * `progress` - Bar whose length is set to the pages journaled and
    ///   written; it is left running
    ///
    /// # Errors
    ///
    /// Returns `Misuse` if the page sizes differ or a write transaction is
    /// open, `ReadOnly` if this pager is read-only, `Busy` if another
    /// connection keeps the lock past the busy timeout, `NotADb` if `image`
    /// is not a database, and I/O errors. On error the file is rolled back;
    /// if even that fails, its hot journal rolls it back at the next open.
    pub fn overwrite_from(&mut self, image: &dyn File, progress: &ProgressBar) -> Result<()> {
        self.overwrite(image, None, progress)
    }

    /// [`Self::overwrite_from`] for an image derived from this file as it
    /// was at `data_version` (see [`Self::data_version`]), such as a
    /// compacted copy: replacing the file after another connection committed
    /// would discard that commit.
    ///
    /// # Arguments
    ///
    /// * `image` - A complete database file with this file's page size
    /// * `data_version` - This pager's data version when `image` was read
    /// * `progress` - As for [`Self::overwrite_from`]
    ///
    /// # Errors
    ///
    /// Returns `Busy`, leaving the file unchanged, when another connection
    /// committed since `data_version`, and the errors of
    /// [`Self::overwrite_from`].
    pub fn overwrite_from_unchanged(
        &mut self,
        image: &dyn File,
        data_version: u64,
        progress: &ProgressBar,
    ) -> Result<()> {
        self.overwrite(image, Some(data_version), progress)
    }

    fn overwrite(
        &mut self,
        image: &dyn File,
        unchanged_since: Option<u64>,
        progress: &ProgressBar,
    ) -> Result<()> {
        let mut header_bytes = vec![0u8; DB_HEADER_END];
        image.read_at(&mut header_bytes, 0)?;
        let image_header = DatabaseHeader::parse(&header_bytes)?;
        if image_header.page_size as usize != self.page_size {
            return Err(Error::misuse(format!(
                "{} uses {}-byte pages but the copy uses {}-byte pages; \
                 remove it or choose another path",
                self.path.display(),
                self.page_size,
                image_header.page_size
            )));
        }
        self.begin_write()?;
        // Taking the exclusive lock caught up with other connections' commits.
        if unchanged_since.is_some_and(|version| version != self.data_version) {
            let _ = self.finish_txn(false);
            return Err(Error::new(
                ErrorCode::Busy,
                "another connection changed the database while it was being copied; try again",
            ));
        }
        match self.overwrite_pages(image, image_header, progress) {
            Ok(()) => self.finish_txn(true),
            Err(err) => {
                // Best effort: the original error is the one worth reporting.
                let _ = self.finish_txn(false);
                Err(err)
            }
        }
    }

    /// Journal every current page, then write `image` over the file.
    /// Expects the write transaction [`Self::overwrite_from`] opened.
    fn overwrite_pages(
        &mut self,
        image: &dyn File,
        mut header: DatabaseHeader,
        progress: &ProgressBar,
    ) -> Result<()> {
        let page_size = self.page_size;
        let old_counter = self.header.change_counter;
        let old_generation = self.header.schema_generation;
        let (old_count, new_count) = (self.header.page_count, header.page_count);
        progress.set_length(old_count + new_count);
        // Separate fields, so borrowing the file and the transaction at once
        // is allowed (a `&self` method call would borrow all of `self`).
        let file = &*self.file;
        let txn = self
            .txn
            .as_mut()
            .expect("overwrite_from opened a transaction");
        for_each_chunk(file, page_size, old_count, |first, chunk| {
            for (page_no, page) in (first..).zip(chunk.chunks_exact(page_size)) {
                let page_no = u32::try_from(page_no)
                    .map_err(|_| Error::corrupt("page number exceeds 32 bits"))?;
                txn.journal_offset +=
                    journal::write_record(txn.journal.as_ref(), page_no, page, txn.journal_offset)?;
                txn.record_count += 1;
            }
            progress.inc((chunk.len() / page_size) as u64);
            Ok(())
        })?;
        txn.seal(page_size, &*self.vfs, &self.journal_path)?;
        txn.pages_written = true;
        // Any value other than the cached ones makes readers drop their
        // caches; keeping the image's own when it is already newer leaves an
        // otherwise untouched copy byte-identical to its source.
        if header.change_counter <= old_counter {
            header.change_counter = old_counter.wrapping_add(1);
        }
        // Connections reload their catalog only when the schema generation
        // moves, and the image's catalog (index roots included) may differ
        // from this file's even where the generations match.
        if header.schema_generation <= old_generation {
            header.schema_generation = old_generation.wrapping_add(1);
        }
        for_each_chunk(image, page_size, new_count, |first, chunk| {
            if first == 1 {
                let page_one = &mut chunk[..page_size];
                write_header_page(page_one, &header)?;
                write_page_checksum(page_one);
            }
            file.write_at(chunk, (first - 1) * page_size as u64)?;
            progress.inc((chunk.len() / page_size) as u64);
            Ok(())
        })?;
        file.set_len(new_count * page_size as u64)?;
        file.sync_all()?;
        self.invalidate_cache()
    }

    /// Begin a write transaction, acquiring the exclusive lock.
    ///
    /// Waits up to [`Pager::busy_timeout`] for other writers and readers.
    ///
    /// Also claims the process-global writer slot for this path: advisory
    /// file locks cannot stop two handles in the same process from both
    /// writing.
    pub fn begin_write(&mut self) -> Result<()> {
        if self.txn.is_some() {
            return Err(Error::misuse("nested write transactions are not supported"));
        }
        if !self.writable {
            return Err(Error::new(
                ErrorCode::ReadOnly,
                "database was opened read-only",
            ));
        }
        let claim = busy::retry_busy(self.busy_timeout, || {
            writer_lock::claim(self.vfs.namespace_id(), &self.writer_key)
        })?;
        self.writer_claim = Some(claim);
        self.txn_generation = self.txn_generation.wrapping_add(1);
        match self.start_write_txn() {
            Ok(()) => Ok(()),
            Err(err) => {
                self.release_writer_claim();
                Err(err)
            }
        }
    }

    fn start_write_txn(&mut self) -> Result<()> {
        match self.lock {
            LockState::None => {
                self.lock_file(LockLevel::Exclusive)?;
                self.lock = LockState::Exclusive;
            }
            LockState::Shared => {
                self.file.unlock(LockLevel::Shared)?;
                self.lock = LockState::None;
                self.lock_file(LockLevel::Exclusive)?;
                self.lock = LockState::Exclusive;
            }
            LockState::Exclusive => {}
        }
        let started = self.open_write_txn();
        if started.is_err() {
            // Whatever failed, the lock must not outlive the attempt.
            let _ = self.file.unlock(LockLevel::Exclusive);
            self.lock = LockState::None;
        }
        started
    }

    /// Catch up with the file and open the journal of a new transaction.
    /// Expects the exclusive lock.
    fn open_write_txn(&mut self) -> Result<()> {
        // A crashed writer may have left a hot journal; replay it before we
        // build on top of a partially committed state. Otherwise, pick up
        // commits made by other connections.
        if self.vfs.exists(&self.journal_path)? {
            let journal_file = self.vfs.open(&self.journal_path, OpenMode::ReadWrite)?;
            journal::recover(&*self.file, &*journal_file)?;
            drop(journal_file);
            self.vfs.remove(&self.journal_path)?;
            self.invalidate_cache()?;
        } else {
            self.refresh_if_changed()?;
        }
        let journal = self.vfs.open(&self.journal_path, OpenMode::Create)?;
        journal.set_len(0)?;
        // Any value distinct from the previous journal's will do; a seeded
        // generator avoids an entropy system call per transaction.
        let salt = fastrand::u64(..);
        self.txn = Some(WriteTxn {
            journal,
            header_snapshot: self.header.clone(),
            salt,
            journaled: HashSet::new(),
            journal_offset: self.page_size as u64,
            record_count: 0,
            pages_written: false,
            entry_synced: false,
        });
        Ok(())
    }

    /// Commit the active write transaction.
    pub fn commit(&mut self) -> Result<()> {
        if self.txn.is_none() {
            return Err(Error::misuse("no write transaction to commit"));
        }
        let spilled = self.txn.as_ref().is_some_and(|txn| txn.pages_written);
        let any_dirty = self.header_dirty || spilled || self.dirty_count > 0;
        if !any_dirty {
            return self.finish_txn(true);
        }
        // Page 1 must reflect the new change counter; serialize it now so the
        // journal captures the original bytes first.
        self.update_header(|header| header.change_counter = header.change_counter.wrapping_add(1));
        let header = self.header.clone();
        {
            let data = self.page_mut(1)?;
            write_header_page(data, &header)?;
        }
        let txn = self.txn.as_mut().expect("txn present");
        txn.seal(self.page_size, &*self.vfs, &self.journal_path)?;
        let dirty_pages: Vec<u32> = {
            let mut pages: Vec<u32> = self
                .cache
                .iter()
                .filter(|(_, frame)| frame.dirty)
                .map(|(page_no, _)| *page_no)
                .collect();
            pages.sort_unstable();
            pages
        };
        txn.pages_written = true;
        // Checksums are computed once per page here rather than on every
        // mutation: intermediate page states never reach the disk.
        for page_no in &dirty_pages {
            let frame = self.cache.get_mut(page_no).expect("dirty page in cache");
            write_page_checksum(&mut frame.data);
        }
        for page_no in &dirty_pages {
            let frame = self.cache.get(page_no).expect("dirty page in cache");
            let offset = (*page_no as u64 - 1) * self.page_size as u64;
            self.file.write_at(&frame.data, offset)?;
        }
        // Normal sync: the fully flushed journal is what guarantees
        // crash-consistency, as in SQLite.
        self.file.sync_data()?;
        self.finish_txn(true)
    }

    /// Roll back the active write transaction.
    pub fn rollback(&mut self) -> Result<()> {
        if self.txn.is_none() {
            return Err(Error::misuse("no write transaction to roll back"));
        }
        self.finish_txn(false)
    }

    fn finish_txn(&mut self, committed: bool) -> Result<()> {
        let txn = self.txn.take().expect("txn present");
        self.content_epoch = self.content_epoch.wrapping_add(1);
        let result: Result<()> = (|| {
            if !committed && txn.pages_written {
                // A commit failed midway: restore the original pages. If the
                // replay itself fails the journal stays hot for the next open.
                journal::recover(&*self.file, &*txn.journal)?;
                self.file.sync_data()?;
            }
            if committed {
                // Invalidate the journal so a resurrected file is ignored,
                // then delete it. A normal sync is enough: if the zeroing is
                // durable the resurrected journal is stale, and if it is not
                // the unlink was not durable either.
                txn.journal.write_at(&[0u8; 8], 0)?;
                txn.journal.sync_data()?;
            }
            self.vfs.remove(&self.journal_path)
        })();
        if committed && result.is_ok() {
            for (page_no, frame) in self.cache.iter_mut() {
                if frame.dirty {
                    frame.dirty = false;
                    self.clean_lru.insert(*page_no);
                }
            }
        } else if txn.pages_written {
            // Spilled frames are clean but hold the transaction's contents,
            // which the replay just undid on disk: drop every frame.
            self.header = txn.header_snapshot;
            self.cache.clear();
            self.clean_lru.clear();
            self.header_dirty = false;
        } else {
            // A rollback, or a commit whose journal cleanup failed: forget
            // the transaction's pages so later reads come from the file.
            self.header = txn.header_snapshot;
            self.cache.retain(|_, frame| !frame.dirty);
            self.header_dirty = false;
        }
        self.dirty_count = 0;
        self.evict_if_needed(None);
        // Release the writer slot and file lock even when cleanup failed.
        self.release_writer_claim();
        self.txn_generation = self.txn_generation.wrapping_add(1);
        let unlock = self.file.unlock(LockLevel::Exclusive);
        self.lock = LockState::None;
        result?;
        unlock?;
        Ok(())
    }

    /// Fetch a page for reading, verifying its checksum.
    pub fn page(&mut self, page_no: u32) -> Result<PageRef<'_>> {
        self.fetch(page_no)?;
        let frame = self.cache.get(&page_no).expect("fetched");
        // Only clean frames are in the LRU; dirty ones stay until the
        // transaction ends. Consecutive reads of one page skip the relink.
        if !frame.dirty && self.clean_lru.back() != Some(&page_no) {
            self.clean_lru.to_back(&page_no);
        }
        Ok(PageRef {
            data: &frame.data,
            generation: frame.generation,
        })
    }

    /// Fetch a page for mutation. Requires an active write transaction and
    /// journals the original image on first touch.
    pub fn page_mut(&mut self, page_no: u32) -> Result<&mut [u8]> {
        if self.txn.is_none() {
            return Err(Error::misuse("page_mut called outside a write transaction"));
        }
        self.fetch(page_no)?;
        if !self.cache[&page_no].dirty && self.dirty_count >= self.spill_threshold {
            self.spill(Some(page_no))?;
        }
        self.content_epoch = self.content_epoch.wrapping_add(1);
        let txn = self.txn.as_mut().expect("checked above");
        let frame = self.cache.get_mut(&page_no).expect("fetched");
        if !frame.dirty {
            // Pages appended by this transaction need no journal record:
            // rolling back restores the old page count, which drops them.
            let appended = u64::from(page_no) > txn.header_snapshot.page_count;
            if !appended && !txn.journaled.contains(&page_no) {
                let written = journal::write_record(
                    txn.journal.as_ref(),
                    page_no,
                    &frame.data,
                    txn.journal_offset,
                )?;
                txn.journal_offset += written;
                txn.record_count += 1;
                txn.journaled.insert(page_no);
            }
            frame.dirty = true;
            frame.generation += 1;
            self.dirty_count += 1;
            self.clean_lru.remove(&page_no);
        }
        Ok(&mut frame.data)
    }

    /// Write every dirty page to the database file mid-transaction, so a
    /// transaction of any size fits in [`Pager::set_spill_threshold`]
    /// pages of memory (SQLite's cache spill). The journal is sealed and synced first, covering the
    /// original of every page about to be overwritten; a crash or rollback
    /// from here on replays it. The spilled frames stay cached, now clean,
    /// and are evicted like any other clean frame, except `keep`.
    fn spill(&mut self, keep: Option<u32>) -> Result<()> {
        let txn = self
            .txn
            .as_mut()
            .expect("spill runs inside a write transaction");
        txn.seal(self.page_size, &*self.vfs, &self.journal_path)?;
        txn.pages_written = true;
        let mut dirty_pages: Vec<u32> = self
            .cache
            .iter()
            .filter(|(_, frame)| frame.dirty)
            .map(|(page_no, _)| *page_no)
            .collect();
        dirty_pages.sort_unstable();
        for page_no in &dirty_pages {
            let frame = self.cache.get_mut(page_no).expect("dirty page in cache");
            write_page_checksum(&mut frame.data);
            let offset = (u64::from(*page_no) - 1) * self.page_size as u64;
            self.file.write_at(&frame.data, offset)?;
            frame.dirty = false;
            self.dirty_count -= 1;
            self.clean_lru.insert(*page_no);
        }
        self.evict_if_needed(keep);
        Ok(())
    }

    fn fetch(&mut self, page_no: u32) -> Result<()> {
        if page_no == 0 || page_no as u64 > self.header.page_count {
            return Err(Error::corrupt(format!(
                "page {page_no} out of range (page count {})",
                self.header.page_count
            )));
        }
        if self.cache.contains_key(&page_no) {
            return Ok(());
        }
        let mut data = vec![0u8; self.page_size];
        let offset = (page_no as u64 - 1) * self.page_size as u64;
        self.file.read_at(&mut data, offset)?;
        verify_page_checksum(&data, page_no)?;
        let header = PageHeader::parse(&data)?;
        if header.page_no != page_no {
            return Err(Error::corrupt(format!(
                "page {page_no} claims to be page {}",
                header.page_no
            )));
        }
        self.insert_clean(page_no, data.into_boxed_slice());
        self.evict_if_needed(Some(page_no));
        Ok(())
    }

    fn insert_clean(&mut self, page_no: u32, data: Box<[u8]>) {
        self.cache.insert(
            page_no,
            Frame {
                data,
                dirty: false,
                generation: 1,
            },
        );
        self.clean_lru.insert(page_no);
    }

    /// Evict least recently used clean frames down to the capacity, keeping
    /// `keep` (the page being fetched). Dirty frames stay until the
    /// transaction ends, so a large transaction can hold the cache above its
    /// capacity.
    fn evict_if_needed(&mut self, keep: Option<u32>) {
        while self.cache.len() > self.cache_capacity {
            match self.clean_lru.front() {
                Some(page_no) if Some(*page_no) != keep => {
                    let page_no = *page_no;
                    self.clean_lru.pop_front();
                    self.cache.remove(&page_no);
                }
                // Only dirty frames or the requested page remain.
                _ => break,
            }
        }
    }

    /// Allocate a page, reusing the freelist first.
    ///
    /// The returned page's contents are zeroed and its type header unset; the
    /// caller is responsible for initializing and checksumming it.
    pub fn alloc_page(&mut self) -> Result<u32> {
        if self.txn.is_none() {
            return Err(Error::misuse(
                "alloc_page called outside a write transaction",
            ));
        }
        if self.header.freelist_trunk != INVALID_PAGE {
            return self.alloc_from_freelist();
        }
        let next = self
            .header
            .page_count
            .checked_add(1)
            .filter(|count| *count <= u32::MAX as u64)
            .ok_or_else(|| Error::new(ErrorCode::Range, "database reached maximum size"))?;
        if self.dirty_count >= self.spill_threshold {
            self.spill(None)?;
        }
        self.header.page_count = next;
        self.content_epoch = self.content_epoch.wrapping_add(1);
        let page_no = next as u32;
        self.cache.insert(
            page_no,
            Frame {
                data: vec![0u8; self.page_size].into_boxed_slice(),
                dirty: true,
                generation: 1,
            },
        );
        self.dirty_count += 1;
        self.evict_if_needed(Some(page_no));
        Ok(page_no)
    }

    fn alloc_from_freelist(&mut self) -> Result<u32> {
        let trunk_no = self.header.freelist_trunk;
        let (next_trunk, count) = {
            let page = self.page(trunk_no)?;
            let header = page.header()?;
            if header.page_type != PageType::FreelistTrunk {
                return Err(Error::corrupt(format!(
                    "freelist trunk {trunk_no} has type {:?}",
                    header.page_type
                )));
            }
            let next = u32::from_le_bytes(
                page.data()[FREELIST_NEXT_OFFSET..FREELIST_NEXT_OFFSET + 4]
                    .try_into()
                    .expect("slice length"),
            );
            let count = u32::from_le_bytes(
                page.data()[FREELIST_COUNT_OFFSET..FREELIST_COUNT_OFFSET + 4]
                    .try_into()
                    .expect("slice length"),
            );
            (next, count)
        };
        if count == 0 {
            self.header.freelist_trunk = next_trunk;
            self.header.freelist_count = self.header.freelist_count.saturating_sub(1);
            let data = self.page_mut(trunk_no)?;
            data.fill(0);
            return Ok(trunk_no);
        }
        let entry_offset = FREELIST_ENTRIES_OFFSET + (count as usize - 1) * 4;
        let page_no = {
            let page = self.page(trunk_no)?;
            u32::from_le_bytes(
                page.data()[entry_offset..entry_offset + 4]
                    .try_into()
                    .expect("slice length"),
            )
        };
        {
            let data = self.page_mut(trunk_no)?;
            data[FREELIST_COUNT_OFFSET..FREELIST_COUNT_OFFSET + 4]
                .copy_from_slice(&(count - 1).to_le_bytes());
        }
        self.header.freelist_count = self.header.freelist_count.saturating_sub(1);
        let data = self.page_mut(page_no)?;
        data.fill(0);
        Ok(page_no)
    }

    /// Return a page to the freelist.
    pub fn free_page(&mut self, page_no: u32) -> Result<()> {
        if self.txn.is_none() {
            return Err(Error::misuse(
                "free_page called outside a write transaction",
            ));
        }
        if page_no <= 1 || page_no as u64 > self.header.page_count {
            return Err(Error::corrupt(format!("cannot free page {page_no}")));
        }
        let capacity = (self.page_size - FREELIST_ENTRIES_OFFSET) / 4;
        let head = self.header.freelist_trunk;
        if head != INVALID_PAGE {
            let count = {
                let page = self.page(head)?;
                u32::from_le_bytes(
                    page.data()[FREELIST_COUNT_OFFSET..FREELIST_COUNT_OFFSET + 4]
                        .try_into()
                        .expect("slice length"),
                ) as usize
            };
            if count < capacity {
                let entry_offset = FREELIST_ENTRIES_OFFSET + count * 4;
                let data = self.page_mut(head)?;
                data[entry_offset..entry_offset + 4].copy_from_slice(&page_no.to_le_bytes());
                data[FREELIST_COUNT_OFFSET..FREELIST_COUNT_OFFSET + 4]
                    .copy_from_slice(&((count as u32) + 1).to_le_bytes());
                self.mark_freelist_leaf(page_no)?;
                self.header.freelist_count += 1;
                return Ok(());
            }
        }
        // `page_no` becomes a new trunk pointing at the previous head.
        let page_size = self.page_size;
        let data = self.page_mut(page_no)?;
        data.fill(0);
        let header = PageHeader {
            page_type: PageType::FreelistTrunk,
            flags: 0,
            cell_count: 0,
            content_start: page_size as u16,
            fragmented_free: 0,
            page_no,
            rightmost: 0,
        };
        header.write_to(data);
        data[FREELIST_NEXT_OFFSET..FREELIST_NEXT_OFFSET + 4].copy_from_slice(&head.to_le_bytes());
        data[FREELIST_COUNT_OFFSET..FREELIST_COUNT_OFFSET + 4].copy_from_slice(&0u32.to_le_bytes());
        self.header.freelist_trunk = page_no;
        self.header.freelist_count += 1;
        Ok(())
    }

    /// Every page on the freelist, trunks and leaves, in chain order.
    ///
    /// # Errors
    ///
    /// Returns a `Corrupt` error when a trunk or leaf has the wrong page
    /// type, a trunk overflows its capacity, the chain revisits a page, or
    /// the total disagrees with the header's `freelist_count`.
    pub fn freelist_pages(&mut self) -> Result<Vec<PageNo>> {
        let capacity = (self.page_size - FREELIST_ENTRIES_OFFSET) / 4;
        // The header's count may be corrupt; the file bounds the real one.
        let mut pages = Vec::with_capacity(
            u64::from(self.header.freelist_count).min(self.header.page_count) as usize,
        );
        let mut seen = HashSet::new();
        let mut trunk = self.header.freelist_trunk;
        while trunk != INVALID_PAGE {
            if !seen.insert(trunk) {
                return Err(Error::corrupt(format!(
                    "freelist revisits trunk page {trunk}"
                )));
            }
            let (next, entries) = {
                let page = self.page(trunk)?;
                let data = page.data();
                if page.header()?.page_type != PageType::FreelistTrunk {
                    return Err(Error::corrupt(format!(
                        "freelist trunk {trunk} has type {:?}",
                        page.header()?.page_type
                    )));
                }
                let read = |offset: usize| {
                    u32::from_le_bytes(data[offset..offset + 4].try_into().expect("slice length"))
                };
                let count = read(FREELIST_COUNT_OFFSET) as usize;
                if count > capacity {
                    return Err(Error::corrupt(format!(
                        "freelist trunk {trunk} lists {count} pages (capacity {capacity})"
                    )));
                }
                let entries: Vec<PageNo> = (0..count)
                    .map(|index| read(FREELIST_ENTRIES_OFFSET + index * 4))
                    .collect();
                (read(FREELIST_NEXT_OFFSET), entries)
            };
            pages.push(trunk);
            for leaf in entries {
                if !seen.insert(leaf) {
                    return Err(Error::corrupt(format!("freelist lists page {leaf} twice")));
                }
                if self.page(leaf)?.header()?.page_type != PageType::FreelistLeaf {
                    return Err(Error::corrupt(format!(
                        "freelist leaf {leaf} is not marked free"
                    )));
                }
                pages.push(leaf);
            }
            trunk = next;
        }
        if pages.len() != self.header.freelist_count as usize {
            return Err(Error::corrupt(format!(
                "freelist holds {} pages but the header counts {}",
                pages.len(),
                self.header.freelist_count
            )));
        }
        Ok(pages)
    }

    fn mark_freelist_leaf(&mut self, page_no: u32) -> Result<()> {
        let page_size = self.page_size;
        let data = self.page_mut(page_no)?;
        data.fill(0);
        let header = PageHeader {
            page_type: PageType::FreelistLeaf,
            flags: 0,
            cell_count: 0,
            content_start: page_size as u16,
            fragmented_free: 0,
            page_no,
            rightmost: 0,
        };
        header.write_to(data);
        Ok(())
    }
}

impl Drop for Pager {
    fn drop(&mut self) {
        // A handle dropped mid-transaction must not leave its writer slot
        // claimed; the journal is recovered by the next writer or reader.
        self.release_writer_claim();
    }
}

/// Serialize the database header into a page-sized buffer (page 1).
fn write_header_page(page: &mut [u8], header: &DatabaseHeader) -> Result<()> {
    if page.len() < DB_HEADER_END {
        return Err(Error::internal("page buffer too small for database header"));
    }
    let page_header = PageHeader {
        page_type: PageType::Header,
        flags: 0,
        cell_count: 0,
        content_start: DB_HEADER_END as u16,
        fragmented_free: 0,
        page_no: 1,
        rightmost: 0,
    };
    page_header.write_to(page);
    header.write_to(page);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vfs::mem::{FaultConfig, MemStore, MemVfs, new_store};
    use proptest::prelude::*;

    const PAGE_SIZE: u32 = 4096;

    fn init_page(pager: &mut Pager, page_no: u32, page_type: PageType) -> Result<()> {
        let page_size = pager.page_size();
        let data = pager.page_mut(page_no)?;
        data.fill(0);
        let header = PageHeader {
            page_type,
            flags: 0,
            cell_count: 0,
            content_start: page_size as u16,
            fragmented_free: 0,
            page_no,
            rightmost: 0,
        };
        header.write_to(data);
        write_page_checksum(data);
        Ok(())
    }

    fn create_pager(vfs: Arc<dyn Vfs>, path: &Path) -> Pager {
        Pager::create(vfs, path, PAGE_SIZE).expect("create pager")
    }

    #[test]
    fn create_commit_reopen_roundtrip() {
        let store = new_store();
        let path = Path::new("roundtrip.db");
        {
            let vfs = Arc::new(MemVfs::from_store(store.clone()));
            let mut pager = create_pager(vfs, path);
            assert_eq!(pager.header().change_counter, 0);
            pager.begin_write().expect("begin");
            pager.update_header(|header| header.user_version = 7);
            pager.commit().expect("commit");
            assert_eq!(pager.header().change_counter, 1);
        }
        let vfs = Arc::new(MemVfs::from_store(store));
        let pager = Pager::open(vfs, path, OpenMode::ReadWrite).expect("reopen");
        assert_eq!(pager.header().user_version, 7);
        assert_eq!(pager.header().change_counter, 1);
        assert_eq!(pager.header().page_size, PAGE_SIZE);
    }

    #[test]
    fn rollback_after_a_failed_commit_restores_the_file() {
        let path = Path::new("failed_commit.db");
        for fail_after in 0.. {
            // Arrange: five committed pages, then a transaction rewriting them.
            let vfs = Arc::new(MemVfs::new());
            let mut pager = create_pager(vfs.clone(), path);
            pager.begin_write().expect("begin");
            let pages: Vec<u32> = (0..5).map(|_| pager.alloc_page().expect("alloc")).collect();
            for &page_no in &pages {
                init_page(&mut pager, page_no, PageType::TableLeaf).expect("init");
            }
            pager.commit().expect("commit");
            let before = vfs.contents(path).expect("database file");
            pager.begin_write().expect("begin");
            for &page_no in &pages {
                init_page(&mut pager, page_no, PageType::IndexLeaf).expect("rewrite");
            }

            // Act: fail the commit after `fail_after` I/O operations, then
            // roll back with the fault cleared.
            vfs.inject_fault(FaultConfig {
                fail_after_ops: Some(fail_after),
                torn_write: false,
            });
            let committed = pager.commit();
            vfs.clear_fault();
            if committed.is_ok() {
                break;
            }
            if !pager.in_write_txn() {
                // The pages landed and only the journal cleanup failed: the
                // next open settles the file from the journal's state.
                drop(pager);
                Pager::open(vfs.clone(), path, OpenMode::ReadWrite).expect("reopen");
                assert!(vfs.contents(&journal_path(path)).is_none());
                continue;
            }
            pager.rollback().expect("rollback");

            // Assert: the file is byte-for-byte what was last committed.
            assert_eq!(vfs.contents(path).expect("database file"), before);
            assert!(vfs.contents(&journal_path(path)).is_none());
        }
    }

    #[test]
    fn alloc_and_free_reuse_pages() {
        let store = new_store();
        let path = Path::new("alloc.db");
        let vfs = Arc::new(MemVfs::from_store(store));
        let mut pager = create_pager(vfs, path);

        pager.begin_write().expect("begin");
        let p1 = pager.alloc_page().expect("alloc");
        init_page(&mut pager, p1, PageType::TableLeaf).expect("init");
        let p2 = pager.alloc_page().expect("alloc");
        init_page(&mut pager, p2, PageType::TableLeaf).expect("init");
        pager.commit().expect("commit");
        assert_eq!(pager.header().page_count, 3);
        assert_eq!((p1, p2), (2, 3));

        pager.begin_write().expect("begin");
        pager.free_page(p2).expect("free");
        pager.commit().expect("commit");
        assert_eq!(pager.header().freelist_count, 1);

        pager.begin_write().expect("begin");
        let reused = pager.alloc_page().expect("alloc");
        pager.commit().expect("commit");
        assert_eq!(reused, p2);
        assert_eq!(pager.header().freelist_count, 0);
    }

    #[test]
    fn rollback_restores_header_and_pages() {
        let store = new_store();
        let path = Path::new("rollback.db");
        let vfs = Arc::new(MemVfs::from_store(store));
        let mut pager = create_pager(vfs, path);

        pager.begin_write().expect("begin");
        let p1 = pager.alloc_page().expect("alloc");
        init_page(&mut pager, p1, PageType::TableLeaf).expect("init");
        pager.commit().expect("commit");
        let original = pager.page(p1).expect("page").data().to_vec();

        pager.begin_write().expect("begin");
        {
            let data = pager.page_mut(p1).expect("mutate");
            data[100] = 0xAB;
            write_page_checksum(data);
        }
        pager.update_header(|header| header.user_version = 99);
        pager.rollback().expect("rollback");

        assert_eq!(pager.header().user_version, 0);
        assert_eq!(pager.header().page_count, 2);
        assert_eq!(pager.page(p1).expect("page").data(), original.as_slice());
    }

    #[test]
    fn commit_failure_after_db_writes_recovers_on_reopen() {
        let store = new_store();
        let path = Path::new("crash-replay.db");
        let original;
        {
            let vfs = MemVfs::from_store(store.clone());
            let shared: Arc<dyn Vfs> = Arc::new(vfs.clone());
            let mut pager = create_pager(shared, path);
            pager.begin_write().expect("begin");
            let p1 = pager.alloc_page().expect("alloc");
            init_page(&mut pager, p1, PageType::TableLeaf).expect("init");
            pager.commit().expect("commit");
            original = pager.page(p1).expect("page").data().to_vec();

            pager.begin_write().expect("begin");
            {
                let data = pager.page_mut(p1).expect("mutate");
                data[200] = 0xFF;
                write_page_checksum(data);
            }
            // Op sequence after arming: 1 page-1 journal record, 2 journal
            // header, 3 journal sync, 4 db page 1, 5 db page 2, 6 db sync,
            // 7 journal magic zeroing (fails here).
            vfs.inject_fault(FaultConfig {
                fail_after_ops: Some(6),
                torn_write: false,
            });
            let err = pager.commit().expect_err("commit fails");
            assert_eq!(err.code(), ErrorCode::Io);
        }
        let vfs = Arc::new(MemVfs::from_store(store));
        let mut pager = Pager::open(vfs, path, OpenMode::ReadWrite).expect("reopen recovers");
        assert_eq!(pager.page(2).expect("page").data(), original.as_slice());
        assert_eq!(pager.header().change_counter, 1);
    }

    #[test]
    fn torn_write_during_commit_recovers_on_reopen() {
        let store = new_store();
        let path = Path::new("crash-torn.db");
        let original;
        {
            let vfs = MemVfs::from_store(store.clone());
            let shared: Arc<dyn Vfs> = Arc::new(vfs.clone());
            let mut pager = create_pager(shared, path);
            pager.begin_write().expect("begin");
            let p1 = pager.alloc_page().expect("alloc");
            init_page(&mut pager, p1, PageType::TableLeaf).expect("init");
            pager.commit().expect("commit");
            original = pager.page(p1).expect("page").data().to_vec();

            pager.begin_write().expect("begin");
            {
                let data = pager.page_mut(p1).expect("mutate");
                data[300] = 0xEE;
                write_page_checksum(data);
            }
            // Op 5 is the db write of page 2; make it a torn write.
            vfs.inject_fault(FaultConfig {
                fail_after_ops: Some(4),
                torn_write: true,
            });
            pager.commit().expect_err("commit fails");
        }
        let vfs = Arc::new(MemVfs::from_store(store));
        let mut pager = Pager::open(vfs, path, OpenMode::ReadWrite).expect("reopen recovers");
        assert_eq!(pager.page(2).expect("page").data(), original.as_slice());
    }

    #[test]
    fn crash_before_journal_header_leaves_db_untouched() {
        let store = new_store();
        let path = Path::new("crash-early.db");
        let original;
        {
            let vfs = MemVfs::from_store(store.clone());
            let shared: Arc<dyn Vfs> = Arc::new(vfs.clone());
            let mut pager = create_pager(shared, path);
            pager.begin_write().expect("begin");
            let p1 = pager.alloc_page().expect("alloc");
            init_page(&mut pager, p1, PageType::TableLeaf).expect("init");
            pager.commit().expect("commit");
            original = pager.page(p1).expect("page").data().to_vec();

            pager.begin_write().expect("begin");
            {
                let data = pager.page_mut(p1).expect("mutate");
                data[400] = 0x11;
                write_page_checksum(data);
            }
            // Op 2 is the journal header write; failing there leaves a journal
            // with zeroed magic, so the database is never modified.
            vfs.inject_fault(FaultConfig {
                fail_after_ops: Some(1),
                torn_write: false,
            });
            pager.commit().expect_err("commit fails");
        }
        let vfs = Arc::new(MemVfs::from_store(store));
        let mut pager = Pager::open(vfs, path, OpenMode::ReadWrite).expect("reopen");
        assert_eq!(pager.page(2).expect("page").data(), original.as_slice());
        assert_eq!(pager.header().change_counter, 1);
    }

    #[test]
    fn checksum_corruption_is_detected_on_read() {
        let store = new_store();
        let path = Path::new("corrupt.db");
        {
            let vfs = Arc::new(MemVfs::from_store(store.clone()));
            let mut pager = create_pager(vfs, path);
            pager.begin_write().expect("begin");
            let p1 = pager.alloc_page().expect("alloc");
            init_page(&mut pager, p1, PageType::TableLeaf).expect("init");
            pager.commit().expect("commit");
        }
        {
            let mut guard = store.lock().expect("store");
            let bytes = guard.get_mut(path).expect("file");
            bytes[PAGE_SIZE as usize + 100] ^= 0xFF;
        }
        let vfs = Arc::new(MemVfs::from_store(store));
        let mut pager = Pager::open(vfs, path, OpenMode::ReadWrite).expect("open");
        let err = pager.page(2).expect_err("corrupt page");
        assert!(err.code().is_corruption());
    }

    #[test]
    fn read_only_open_rejects_writes() {
        let store = new_store();
        let path = Path::new("readonly.db");
        {
            let vfs = Arc::new(MemVfs::from_store(store.clone()));
            let pager = create_pager(vfs, path);
            drop(pager);
        }
        let vfs = Arc::new(MemVfs::from_store(store));
        let mut pager = Pager::open(vfs, path, OpenMode::ReadOnly).expect("open");
        let err = pager.begin_write().expect_err("read-only");
        assert_eq!(err.code(), ErrorCode::ReadOnly);
    }

    #[test]
    fn header_only_commit_persists_change_counter() {
        let store = new_store();
        let path = Path::new("headeronly.db");
        {
            let vfs = Arc::new(MemVfs::from_store(store.clone()));
            let mut pager = create_pager(vfs, path);
            pager.begin_write().expect("begin");
            pager.update_header(|header| header.user_version = 3);
            pager.commit().expect("commit");
        }
        let vfs = Arc::new(MemVfs::from_store(store));
        let pager = Pager::open(vfs, path, OpenMode::ReadWrite).expect("reopen");
        assert_eq!(pager.header().user_version, 3);
        assert_eq!(pager.header().change_counter, 1);
    }
    #[test]
    fn reading_a_page_when_every_other_frame_is_dirty_keeps_it_cached() {
        let store = new_store();
        let path = Path::new("dirty-cache.db");
        let vfs = Arc::new(MemVfs::from_store(store));
        let mut pager = create_pager(vfs, path);
        pager.begin_write().expect("begin");
        let clean = pager.alloc_page().expect("alloc");
        init_page(&mut pager, clean, PageType::TableLeaf).expect("init");
        pager.commit().expect("commit");
        pager.set_cache_capacity(8);
        pager.begin_write().expect("begin");
        for _ in 0..16 {
            let page = pager.alloc_page().expect("alloc");
            init_page(&mut pager, page, PageType::TableLeaf).expect("init");
        }
        // Evict the committed page, then read it back while only dirty
        // frames remain to compete with it.
        pager.cache.remove(&clean);
        pager.clean_lru.remove(&clean);
        assert_eq!(pager.page(clean).expect("page").data()[100], 0);
        pager.rollback().expect("rollback");
    }

    #[test]
    fn transactions_end_with_every_frame_clean_and_within_capacity() {
        let vfs = Arc::new(MemVfs::from_store(new_store()));
        let mut pager = create_pager(vfs, Path::new("lru.db"));
        pager.set_cache_capacity(8);
        for commit in [true, false] {
            pager.begin_write().expect("begin");
            for _ in 0..32 {
                let page = pager.alloc_page().expect("alloc");
                init_page(&mut pager, page, PageType::TableLeaf).expect("init");
            }
            assert!(pager.cache.len() > 8, "dirty frames are pinned");
            if commit {
                pager.commit().expect("commit");
            } else {
                pager.rollback().expect("rollback");
            }
            assert!(pager.cache.len() <= 8);
            assert_eq!(pager.clean_lru.len(), pager.cache.len());
            assert!(pager.cache.values().all(|frame| !frame.dirty));
        }
        pager.begin_read().expect("read");
        for page_no in 2..=33 {
            pager.page(page_no).expect("committed page");
        }
        assert!(pager.cache.len() <= 8);
        pager.end_read().expect("end read");
    }

    #[test]
    fn reader_refreshes_cache_after_other_handle_commits() {
        let store = new_store();
        let path = Path::new("refresh.db");
        {
            let vfs = Arc::new(MemVfs::from_store(store.clone()));
            let mut pager = create_pager(vfs, path);
            pager.begin_write().expect("begin");
            let page = pager.alloc_page().expect("alloc");
            init_page(&mut pager, page, PageType::TableLeaf).expect("init");
            pager.commit().expect("commit");
        }
        let vfs = Arc::new(MemVfs::from_store(store.clone()));
        let mut reader = Pager::open(vfs, path, OpenMode::ReadWrite).expect("reader");
        reader.begin_read().expect("read");
        assert_eq!(reader.page(2).expect("page").data()[100], 0);
        reader.end_read().expect("end read");

        {
            let vfs = Arc::new(MemVfs::from_store(store.clone()));
            let mut writer = Pager::open(vfs, path, OpenMode::ReadWrite).expect("writer");
            writer.begin_write().expect("begin");
            {
                let data = writer.page_mut(2).expect("mutate");
                data[100] = 0xAB;
                write_page_checksum(data);
            }
            writer.commit().expect("commit");
        }

        // Stale until the reader takes a read lock again.
        reader.begin_read().expect("refresh");
        assert_eq!(reader.page(2).expect("page").data()[100], 0xAB);
        reader.end_read().expect("end read");
    }

    #[test]
    fn reader_recovers_hot_journal_on_begin_read() {
        let store = new_store();
        let path = Path::new("hot-reader.db");
        let original;
        {
            let vfs = Arc::new(MemVfs::from_store(store.clone()));
            let mut pager = create_pager(vfs, path);
            pager.begin_write().expect("begin");
            let page = pager.alloc_page().expect("alloc");
            init_page(&mut pager, page, PageType::TableLeaf).expect("init");
            pager.commit().expect("commit");
            original = pager.page(page).expect("page").data().to_vec();
        }
        let vfs = Arc::new(MemVfs::from_store(store.clone()));
        let mut reader = Pager::open(vfs, path, OpenMode::ReadWrite).expect("reader");
        assert_eq!(reader.page(2).expect("page").data(), original.as_slice());

        // A second handle crashes mid-commit after writing database pages.
        {
            let vfs = MemVfs::from_store(store.clone());
            let shared: Arc<dyn Vfs> = Arc::new(vfs.clone());
            let mut writer = Pager::open(shared, path, OpenMode::ReadWrite).expect("writer");
            writer.begin_write().expect("begin");
            {
                let data = writer.page_mut(2).expect("mutate");
                data[100] = 0xEE;
                write_page_checksum(data);
            }
            vfs.inject_fault(FaultConfig {
                fail_after_ops: Some(6),
                torn_write: false,
            });
            writer.commit().expect_err("crash");
        }

        // The reader detects the hot journal and rolls it back before reading.
        reader.begin_read().expect("recover");
        assert_eq!(reader.page(2).expect("page").data(), original.as_slice());
        reader.end_read().expect("end read");
    }

    #[test]
    fn read_only_reader_rejects_hot_journal() {
        let store = new_store();
        let path = Path::new("hot-readonly.db");
        {
            let vfs = Arc::new(MemVfs::from_store(store.clone()));
            let mut pager = create_pager(vfs, path);
            pager.begin_write().expect("begin");
            let page = pager.alloc_page().expect("alloc");
            init_page(&mut pager, page, PageType::TableLeaf).expect("init");
            pager.commit().expect("commit");
        }
        let vfs = Arc::new(MemVfs::from_store(store.clone()));
        let mut reader = Pager::open(vfs, path, OpenMode::ReadOnly).expect("reader");
        {
            let vfs = MemVfs::from_store(store.clone());
            let shared: Arc<dyn Vfs> = Arc::new(vfs.clone());
            let mut writer = Pager::open(shared, path, OpenMode::ReadWrite).expect("writer");
            writer.begin_write().expect("begin");
            {
                let data = writer.page_mut(2).expect("mutate");
                data[100] = 0xEE;
                write_page_checksum(data);
            }
            vfs.inject_fault(FaultConfig {
                fail_after_ops: Some(6),
                torn_write: false,
            });
            writer.commit().expect_err("crash");
        }
        let err = reader.begin_read().expect_err("hot journal");
        assert_eq!(err.code(), ErrorCode::ReadOnly);
    }

    #[test]
    fn second_writer_handle_is_busy_until_released() {
        let store = new_store();
        let path = Path::new("one-writer.db");
        {
            let vfs = Arc::new(MemVfs::from_store(store.clone()));
            drop(create_pager(vfs, path));
        }
        let mut a = Pager::open(
            Arc::new(MemVfs::from_store(store.clone())),
            path,
            OpenMode::ReadWrite,
        )
        .expect("a");
        let mut b = Pager::open(
            Arc::new(MemVfs::from_store(store.clone())),
            path,
            OpenMode::ReadWrite,
        )
        .expect("b");
        a.begin_write().expect("a writes");
        let err = b.begin_write().expect_err("b blocked");
        assert_eq!(err.code(), ErrorCode::Busy);
        a.commit().expect("commit");
        b.begin_write().expect("b after commit");
        b.rollback().expect("rollback");
        // Dropping a handle mid-transaction releases the slot.
        a.begin_write().expect("a again");
        drop(a);
        b.begin_write().expect("b after drop");
        b.rollback().expect("rollback");
    }

    /// A database at `path` on a fresh shared VFS, so every handle opened
    /// through it sees the others' locks.
    fn shared_db(path: &Path) -> Arc<dyn Vfs> {
        let vfs: Arc<dyn Vfs> = Arc::new(MemVfs::new());
        drop(create_pager(vfs.clone(), path));
        vfs
    }

    fn open_with_timeout(vfs: &Arc<dyn Vfs>, path: &Path, timeout: Duration) -> Pager {
        Pager::open_with_busy_timeout(vfs.clone(), path, OpenMode::ReadWrite, timeout)
            .expect("open")
    }

    /// Run `release` on `holder` after `delay` in another thread while the
    /// current thread runs `wait`, returning `wait`'s result and duration.
    fn release_later<T>(
        mut holder: Pager,
        delay: Duration,
        release: impl FnOnce(&mut Pager) -> Result<()> + Send,
        wait: impl FnOnce() -> Result<T>,
    ) -> (Result<T>, Duration) {
        // `thread::scope` lets the spawned thread borrow from this stack
        // frame and joins it before returning.
        std::thread::scope(|scope| {
            scope.spawn(move || {
                std::thread::sleep(delay);
                release(&mut holder).expect("release");
            });
            let start = std::time::Instant::now();
            let outcome = wait();
            (outcome, start.elapsed())
        })
    }

    #[test]
    fn writer_waits_for_another_writer_within_the_timeout() {
        let path = Path::new("wait-writer.db");
        let vfs = shared_db(path);
        let mut first = open_with_timeout(&vfs, path, Duration::ZERO);
        let mut second = open_with_timeout(&vfs, path, Duration::from_secs(10));
        first.begin_write().expect("first writes");

        let delay = Duration::from_millis(50);
        let (outcome, waited) = release_later(first, delay, Pager::commit, || second.begin_write());

        outcome.expect("second writes after the commit");
        assert!(waited >= delay / 2, "returned after {waited:?}");
        second.rollback().expect("rollback");
    }

    #[test]
    fn writer_gives_up_once_the_timeout_passes() {
        let path = Path::new("give-up.db");
        let vfs = shared_db(path);
        let mut first = open_with_timeout(&vfs, path, Duration::ZERO);
        let timeout = Duration::from_millis(40);
        let mut second = open_with_timeout(&vfs, path, timeout);
        first.begin_write().expect("first writes");

        let start = std::time::Instant::now();
        let err = second.begin_write().expect_err("still held");

        assert_eq!(err.code(), ErrorCode::Busy);
        assert!(start.elapsed() >= timeout);
        first.rollback().expect("rollback");
        second.begin_write().expect("free again");
        second.rollback().expect("rollback");
    }

    #[test]
    fn writer_waits_for_a_long_reader() {
        let path = Path::new("wait-reader.db");
        let vfs = shared_db(path);
        let mut reader = open_with_timeout(&vfs, path, Duration::ZERO);
        let mut writer = open_with_timeout(&vfs, path, Duration::from_secs(10));
        reader.begin_read().expect("read");

        let (outcome, _) =
            release_later(reader, Duration::from_millis(50), Pager::end_read, || {
                writer.begin_write()
            });

        outcome.expect("writer proceeds after the read ends");
        writer.rollback().expect("rollback");
    }

    #[test]
    fn open_waits_for_a_writer() {
        let path = Path::new("wait-open.db");
        let vfs = shared_db(path);
        let mut writer = open_with_timeout(&vfs, path, Duration::ZERO);
        writer.begin_write().expect("write");
        let err = Pager::open(vfs.clone(), path, OpenMode::ReadWrite).err();
        assert_eq!(err.map(|err| err.code()), Some(ErrorCode::Busy));

        let (outcome, _) = release_later(writer, Duration::from_millis(50), Pager::commit, || {
            Pager::open_with_busy_timeout(
                vfs.clone(),
                path,
                OpenMode::ReadWrite,
                Duration::from_secs(10),
            )
        });

        let opened = outcome.expect("open after the commit");
        assert_eq!(opened.busy_timeout(), Duration::from_secs(10));
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(64))]

        /// A commit interrupted at a random I/O operation (with or without a
        /// torn write) must leave the database at a consistent state: either
        /// every page and the version show the committed prefix, or all of
        /// them show the new transaction. Mixed states are corruption.
        #[test]
        fn interrupted_commits_recover_to_a_consistent_state(
            committed_txns in 1u32..4,
            fail_after in proptest::option::of(0u64..45),
            torn in any::<bool>(),
        ) {
            let store = new_store();
            let path = Path::new("proptest-recovery.db");
            let mut allocated: Vec<(u32, u8)> = Vec::new();
            let result;
            {
                let vfs = MemVfs::from_store(store.clone());
                let shared: Arc<dyn Vfs> = Arc::new(vfs.clone());
                let mut pager = create_pager(shared, path);
                for round in 1..=committed_txns {
                    pager.begin_write().expect("begin");
                    let page = pager.alloc_page().expect("alloc");
                    init_page(&mut pager, page, PageType::TableLeaf).expect("init");
                    {
                        let data = pager.page_mut(page).expect("mutate");
                        data[512] = round as u8;
                        write_page_checksum(data);
                    }
                    pager.update_header(|header| header.user_version = round);
                    pager.commit().expect("commit");
                    allocated.push((page, round as u8));
                }

                pager.begin_write().expect("begin");
                for (page, _) in &allocated {
                    let data = pager.page_mut(*page).expect("mutate");
                    data[512] = data[512].wrapping_add(100);
                    write_page_checksum(data);
                }
                pager.update_header(|header| header.user_version = committed_txns + 1);
                vfs.inject_fault(FaultConfig { fail_after_ops: fail_after, torn_write: torn });
                result = pager.commit();
            }

            let vfs = Arc::new(MemVfs::from_store(store));
            let mut pager = Pager::open(vfs, path, OpenMode::ReadWrite).expect("reopen recovers");
            for page in 2..pager.header().page_count as u32 {
                pager.page(page).expect("every page passes its checksum");
            }

            let version = pager.header().user_version;
            let counter = pager.header().change_counter;
            assert_eq!(counter, version, "version and change counter move together");
            let old_state = version == committed_txns;
            let new_state = version == committed_txns + 1;
            assert!(old_state || new_state, "no mixed state: version {version}");
            if result.is_ok() {
                assert!(new_state, "a successful commit is visible");
            }
            for (page, round) in &allocated {
                let byte = pager.page(*page).expect("page").data()[512];
                let expected = if new_state { round.wrapping_add(100) } else { *round };
                assert_eq!(byte, expected, "page {page} belongs to the same state");
            }
        }
    }

    #[test]
    fn data_version_moves_only_for_other_connections_commits() {
        let path = Path::new("data-version.db");
        let vfs = shared_db(path);
        let mut mine = open_with_timeout(&vfs, path, Duration::ZERO);
        let mut other = open_with_timeout(&vfs, path, Duration::ZERO);
        let commit_one_page = |pager: &mut Pager| {
            pager.begin_write().expect("begin");
            let page = pager.alloc_page().expect("alloc");
            init_page(pager, page, PageType::TableLeaf).expect("init");
            pager.commit().expect("commit");
        };
        let start = mine.data_version();

        commit_one_page(&mut mine);
        mine.begin_read().expect("read");
        mine.end_read().expect("end read");
        assert_eq!(mine.data_version(), start, "own commit");

        commit_one_page(&mut other);
        mine.begin_read().expect("read");
        mine.end_read().expect("end read");
        assert_ne!(mine.data_version(), start, "another connection's commit");
    }

    /// A committed pager over `vfs` with `pages` initialized data pages.
    fn pager_with_pages(vfs: Arc<dyn Vfs>, path: &Path, pages: u32) -> Pager {
        let mut pager = create_pager(vfs, path);
        pager.begin_write().expect("begin");
        for _ in 0..pages {
            let page = pager.alloc_page().expect("alloc");
            init_page(&mut pager, page, PageType::TableLeaf).expect("init");
        }
        pager.commit().expect("commit");
        pager
    }

    #[test]
    fn copy_to_reproduces_the_committed_file() {
        // More pages than one copy chunk holds, to cross a chunk boundary.
        let pages = (COPY_CHUNK_BYTES / PAGE_SIZE as usize) as u32 + 3;
        let path = Path::new("copy-src.db");
        let vfs = Arc::new(MemVfs::new());
        let mut pager = pager_with_pages(vfs.clone(), path, pages);
        let dst_path = Path::new("copy-dst.db");
        let dst = vfs.open(dst_path, OpenMode::Create).expect("dst");

        let copied = pager.copy_to(&*dst, &ProgressBar::hidden()).expect("copy");

        assert_eq!(copied, u64::from(pages) + 1);
        assert_eq!(vfs.contents(dst_path), vfs.contents(path));
    }

    #[test]
    fn copy_to_leaves_the_progress_bar_running() {
        let vfs = Arc::new(MemVfs::new());
        let mut pager = pager_with_pages(vfs.clone(), Path::new("copy-bar.db"), 3);
        let dst = vfs
            .open(Path::new("copy-bar-dst.db"), OpenMode::Create)
            .expect("dst");
        let progress = ProgressBar::hidden();

        pager.copy_to(&*dst, &progress).expect("copy");

        assert!(!progress.is_finished(), "the caller owns the bar");
    }

    /// Commit one data page to `path`, then crash a second writer midway
    /// through a commit that changed it, leaving a hot journal behind.
    /// Returns the file as it was before the crash.
    fn crash_mid_commit(store: &MemStore, path: &Path) -> Vec<u8> {
        drop(pager_with_pages(
            Arc::new(MemVfs::from_store(store.clone())),
            path,
            1,
        ));
        let vfs = MemVfs::from_store(store.clone());
        let committed = vfs.contents(path).expect("committed file");
        let shared: Arc<dyn Vfs> = Arc::new(vfs.clone());
        let mut writer = Pager::open(shared, path, OpenMode::ReadWrite).expect("writer");
        writer.begin_write().expect("begin");
        {
            let data = writer.page_mut(2).expect("mutate");
            data[100] = 0xEE;
            write_page_checksum(data);
        }
        vfs.inject_fault(FaultConfig {
            fail_after_ops: Some(6),
            torn_write: false,
        });
        writer.commit().expect_err("crash");
        drop(writer);
        vfs.clear_fault();
        committed
    }

    #[test]
    fn copy_to_recovers_a_hot_journal_before_copying() {
        let store = new_store();
        let path = Path::new("copy-hot.db");
        let committed = crash_mid_commit(&store, path);
        let vfs = Arc::new(MemVfs::from_store(store));
        assert!(
            vfs.exists(&journal_path(path)).expect("exists"),
            "hot journal"
        );
        assert_ne!(vfs.contents(path), Some(committed.clone()), "torn file");
        let mut pager = Pager::open(vfs.clone(), path, OpenMode::ReadWrite).expect("open");
        let dst_path = Path::new("copy-hot-dst.db");
        let dst = vfs.open(dst_path, OpenMode::Create).expect("dst");

        pager.copy_to(&*dst, &ProgressBar::hidden()).expect("copy");

        assert_eq!(vfs.contents(dst_path), Some(committed));
        assert!(!vfs.exists(&journal_path(path)).expect("exists"));
    }

    #[test]
    fn read_only_copy_to_refuses_a_hot_journal() {
        let store = new_store();
        let path = Path::new("copy-hot-ro.db");
        crash_mid_commit(&store, path);
        let vfs = Arc::new(MemVfs::from_store(store));
        let dst = vfs
            .open(Path::new("copy-hot-ro-dst.db"), OpenMode::Create)
            .expect("dst");

        let err = Pager::open(vfs.clone(), path, OpenMode::ReadOnly)
            .and_then(|mut pager| pager.copy_to(&*dst, &ProgressBar::hidden()))
            .expect_err("needs recovery");

        assert_eq!(err.code(), ErrorCode::ReadOnly);
        assert!(vfs.exists(&journal_path(path)).expect("exists"));
    }

    #[test]
    fn overwrite_from_leaves_the_old_or_the_new_file_whatever_fails() {
        let (path, image_path) = (Path::new("target.db"), Path::new("image.db"));
        let page = PAGE_SIZE as usize;
        for fail_after in 0u64.. {
            assert!(fail_after < 10_000, "the overwrite never completed");
            let store = new_store();
            drop(pager_with_pages(
                Arc::new(MemVfs::from_store(store.clone())),
                path,
                3,
            ));
            drop(pager_with_pages(
                Arc::new(MemVfs::from_store(store.clone())),
                image_path,
                40,
            ));
            let vfs = MemVfs::from_store(store.clone());
            let old = vfs.contents(path).expect("old file");
            let new = vfs.contents(image_path).expect("image");
            let shared: Arc<dyn Vfs> = Arc::new(vfs.clone());
            let mut target = Pager::open(shared.clone(), path, OpenMode::ReadWrite).expect("open");
            let image = shared.open(image_path, OpenMode::ReadOnly).expect("image");
            vfs.inject_fault(FaultConfig {
                fail_after_ops: Some(fail_after),
                torn_write: false,
            });

            let outcome = target.overwrite_from(&*image, &ProgressBar::hidden());

            drop((target, image));
            vfs.clear_fault();
            // Opening replays a hot journal left by the failure.
            let reopened = Pager::open(
                Arc::new(MemVfs::from_store(store)),
                path,
                OpenMode::ReadWrite,
            )
            .expect("reopen");
            let now = vfs.contents(path).expect("file");
            let is_new = now.len() == new.len() && now[page..] == new[page..];
            let is_old = now[..old.len()] == old[..] && reopened.header().page_count == 4;
            assert!(
                is_new || is_old,
                "torn file after failing at op {fail_after}"
            );
            if outcome.is_ok() {
                assert!(is_new, "success must leave the new contents");
                return;
            }
        }
    }

    fn commit_new_page(pager: &mut Pager) {
        pager.begin_write().expect("begin");
        let page = pager.alloc_page().expect("alloc");
        init_page(pager, page, PageType::TableLeaf).expect("init");
        pager.commit().expect("commit");
    }

    /// Fail each I/O operation of `begin` in turn while the pager must catch
    /// up with another connection's commit: a failed `begin` releases its
    /// lock, and the next one still catches up.
    fn failed_lock_attempts_release_the_lock(
        begin: fn(&mut Pager) -> Result<()>,
        end: fn(&mut Pager) -> Result<()>,
    ) {
        let path = Path::new("begin-fault.db");
        for fail_after in 0u64.. {
            assert!(fail_after < 1_000, "begin never succeeded");
            let vfs = MemVfs::new();
            let shared: Arc<dyn Vfs> = Arc::new(vfs.clone());
            drop(pager_with_pages(shared.clone(), path, 2));
            let mut pager = open_with_timeout(&shared, path, Duration::ZERO);
            let mut other = open_with_timeout(&shared, path, Duration::ZERO);
            commit_new_page(&mut other);
            vfs.inject_fault(FaultConfig {
                fail_after_ops: Some(fail_after),
                torn_write: false,
            });

            let outcome = begin(&mut pager);

            vfs.clear_fault();
            if outcome.is_err() {
                other
                    .begin_write()
                    .unwrap_or_else(|err| panic!("failing at op {fail_after} kept a lock: {err}"));
                other.rollback().expect("rollback");
                begin(&mut pager).expect("retry");
            }
            assert_eq!(
                pager.header().page_count,
                other.header().page_count,
                "stale after failing at op {fail_after}"
            );
            end(&mut pager).expect("end");
            if outcome.is_ok() {
                return;
            }
        }
    }

    #[test]
    fn a_failed_begin_read_releases_its_lock() {
        failed_lock_attempts_release_the_lock(Pager::begin_read, Pager::end_read);
    }

    #[test]
    fn a_failed_begin_write_releases_its_lock() {
        failed_lock_attempts_release_the_lock(Pager::begin_write, Pager::rollback);
    }

    #[test]
    fn copy_to_is_refused_inside_a_write_transaction() {
        let vfs = Arc::new(MemVfs::new());
        let mut pager = create_pager(vfs.clone(), Path::new("copy-txn.db"));
        let dst = vfs
            .open(Path::new("copy-txn-dst.db"), OpenMode::Create)
            .expect("dst");
        pager.begin_write().expect("begin");

        let err = pager
            .copy_to(&*dst, &ProgressBar::hidden())
            .expect_err("in txn");

        assert_eq!(err.code(), ErrorCode::Misuse);
        pager.rollback().expect("rollback");
    }

    #[test]
    fn copy_to_releases_the_lock_when_the_destination_fails() {
        let path = Path::new("copy-fault.db");
        let vfs = shared_db(path);
        let mut source = open_with_timeout(&vfs, path, Duration::ZERO);
        let mut writer = open_with_timeout(&vfs, path, Duration::ZERO);
        // The destination lives on its own VFS so only its writes fail.
        let dst_vfs = MemVfs::new();
        let dst = dst_vfs
            .open(Path::new("dst.db"), OpenMode::Create)
            .expect("dst");
        dst_vfs.inject_fault(FaultConfig {
            fail_after_ops: Some(0),
            torn_write: false,
        });

        source
            .copy_to(&*dst, &ProgressBar::hidden())
            .expect_err("destination fails");

        writer.begin_write().expect("the shared lock was released");
        writer.rollback().expect("rollback");
    }

    #[test]
    fn writer_is_busy_while_a_copy_holds_the_lock() {
        let path = Path::new("copy-busy.db");
        let vfs = shared_db(path);
        let mut source = open_with_timeout(&vfs, path, Duration::ZERO);
        let mut writer = open_with_timeout(&vfs, path, Duration::ZERO);
        // A destination whose writes call back into the writer models a
        // commit attempt landing in the middle of the copy.
        struct Probe<'a> {
            inner: Box<dyn File>,
            writer: std::sync::Mutex<&'a mut Pager>,
            outcome: std::sync::Mutex<Option<Result<()>>>,
        }
        impl File for Probe<'_> {
            fn read_at(&self, buf: &mut [u8], offset: u64) -> Result<()> {
                self.inner.read_at(buf, offset)
            }
            fn write_at(&self, buf: &[u8], offset: u64) -> Result<()> {
                let mut writer = self.writer.lock().expect("writer");
                *self.outcome.lock().expect("outcome") = Some(writer.begin_write());
                self.inner.write_at(buf, offset)
            }
            fn size(&self) -> Result<u64> {
                self.inner.size()
            }
            fn set_len(&self, len: u64) -> Result<()> {
                self.inner.set_len(len)
            }
            fn sync_data(&self) -> Result<()> {
                self.inner.sync_data()
            }
            fn sync_all(&self) -> Result<()> {
                self.inner.sync_all()
            }
            fn lock(&self, level: LockLevel) -> Result<()> {
                self.inner.lock(level)
            }
            fn unlock(&self, level: LockLevel) -> Result<()> {
                self.inner.unlock(level)
            }
            fn path(&self) -> &Path {
                self.inner.path()
            }
        }
        let probe = Probe {
            inner: vfs
                .open(Path::new("probe.db"), OpenMode::Create)
                .expect("dst"),
            writer: std::sync::Mutex::new(&mut writer),
            outcome: std::sync::Mutex::new(None),
        };

        source
            .copy_to(&probe, &ProgressBar::hidden())
            .expect("copy");

        let outcome = probe
            .outcome
            .lock()
            .expect("outcome")
            .take()
            .expect("probed");
        assert_eq!(
            outcome.expect_err("copy holds the lock").code(),
            ErrorCode::Busy
        );
        drop(probe);
        writer.begin_write().expect("free after the copy");
        writer.rollback().expect("rollback");
    }

    #[test]
    fn corrupt_freelist_count_is_an_error_not_a_huge_allocation() {
        let vfs = Arc::new(MemVfs::new());
        let mut pager = create_pager(vfs, Path::new("freelist-count.db"));
        pager.begin_write().expect("begin");
        pager.update_header(|header| header.freelist_count = u32::MAX);
        let err = pager.freelist_pages().expect_err("count disagrees");
        assert_eq!(err.code(), ErrorCode::Corrupt, "{err}");
        pager.rollback().expect("rollback");
    }

    /// Every page up to the header's page count reads back with a valid
    /// checksum and its own page number.
    fn assert_pages_readable(pager: &mut Pager) {
        let page_count = u32::try_from(pager.header().page_count).expect("page count");
        for page_no in 1..=page_count {
            if let Err(err) = pager.page(page_no) {
                panic!("page {page_no} unreadable after power loss: {err}");
            }
        }
    }

    /// Change page 2 and append page 3 in one transaction on a database of
    /// one data page. Returns page 2's contents before and after.
    fn grow_and_change(pager: &mut Pager) -> Result<(Vec<u8>, Vec<u8>)> {
        let old = pager.page(2)?.data().to_vec();
        pager.begin_write()?;
        {
            let data = pager.page_mut(2)?;
            data[100] = 0xEE;
            write_page_checksum(data);
        }
        let grown = pager.alloc_page()?;
        init_page(pager, grown, PageType::TableLeaf)?;
        let new = pager.page(2)?.data().to_vec();
        Ok((old, new))
    }

    #[test]
    fn power_loss_at_any_point_of_a_growing_commit_keeps_the_old_or_new_state() {
        let path = Path::new("power.db");
        let mut crash_points = 0;
        for fail_after in 0.. {
            let vfs = MemVfs::new();
            let mut pager = pager_with_pages(Arc::new(vfs.clone()), path, 1);
            vfs.track_power_loss();
            let (old, new) = grow_and_change(&mut pager).expect("transaction");
            vfs.inject_fault(FaultConfig {
                fail_after_ops: Some(fail_after),
                torn_write: true,
            });
            let committed = pager.commit().is_ok();
            let finished = !vfs.fault_tripped();
            drop(pager);

            for seed in 0..24 {
                let disk = vfs.power_loss(seed);
                let reopened = Arc::new(MemVfs::from_store(disk.clone()));
                let mut pager = Pager::open(reopened, path, OpenMode::ReadWrite)
                    .unwrap_or_else(|err| panic!("op {fail_after}, seed {seed}: {err}"));
                let page = pager.page(2).expect("page 2").data().to_vec();
                let page_count = pager.header().page_count;

                assert!(
                    page == old || page == new,
                    "op {fail_after}, seed {seed}: mixed page"
                );
                assert!(
                    !committed || page == new,
                    "op {fail_after}, seed {seed}: lost commit"
                );
                assert_eq!(page_count, if page == new { 3 } else { 2 });
                assert_pages_readable(&mut pager);
                let len = disk.lock().expect("store").get(path).map_or(0, Vec::len);
                assert_eq!(len as u64, page_count * u64::from(PAGE_SIZE), "seed {seed}");
            }
            crash_points += 1;
            if finished {
                break;
            }
        }
        assert!(
            crash_points > 8,
            "only {crash_points} crash points exercised"
        );
    }

    #[test]
    fn recovery_truncates_pages_appended_by_the_rolled_back_transaction() {
        let path = Path::new("truncate.db");
        let mut truncated = 0;
        for fail_after in 0.. {
            let store = new_store();
            let vfs = MemVfs::from_store(store.clone());
            let mut pager = pager_with_pages(Arc::new(vfs.clone()), path, 1);
            grow_and_change(&mut pager).expect("transaction");
            vfs.inject_fault(FaultConfig {
                fail_after_ops: Some(fail_after),
                torn_write: false,
            });
            let finished = pager.commit().is_ok();
            // A process crash: the pager's rollback never runs.
            std::mem::forget(pager);
            if finished {
                break;
            }
            let grown = vfs.contents(path).expect("file").len() == 3 * PAGE_SIZE as usize;

            let mut reopened = Pager::open(
                Arc::new(MemVfs::from_store(store)),
                path,
                OpenMode::ReadWrite,
            )
            .expect("reopen recovers");

            // A crash after the journal was invalidated keeps the commit.
            let page_count = reopened.header().page_count;
            assert_pages_readable(&mut reopened);
            let len = reopened
                .vfs()
                .open(path, OpenMode::ReadOnly)
                .expect("open")
                .size()
                .expect("size");
            assert_eq!(len, page_count * u64::from(PAGE_SIZE), "op {fail_after}");
            truncated += usize::from(grown && page_count == 2);
        }
        assert!(truncated > 0, "no crash left an appended page behind");
    }

    #[test]
    fn a_full_disk_fails_with_full_and_leaves_the_database_usable() {
        let path = Path::new("full.db");
        let mut failures = 0;
        for spare_pages in 0..8u64 {
            let vfs = MemVfs::new();
            let mut pager = pager_with_pages(Arc::new(vfs.clone()), path, 1);
            let used: u64 = vfs
                .store()
                .lock()
                .expect("store")
                .values()
                .map(|data| data.len() as u64)
                .sum();
            vfs.set_quota(Some(used + spare_pages * u64::from(PAGE_SIZE)));

            let outcome = grow_and_change(&mut pager).and_then(|(_, new)| {
                pager.commit()?;
                Ok(new)
            });

            let expected = match outcome {
                Ok(new) => new,
                Err(err) => {
                    assert_eq!(err.code(), ErrorCode::Full, "{err}");
                    if pager.in_write_txn() {
                        pager.rollback().expect("rollback");
                    }
                    failures += 1;
                    pager.page(2).expect("page").data().to_vec()
                }
            };
            drop(pager);
            vfs.set_quota(None);
            let mut reopened =
                Pager::open(Arc::new(vfs.clone()), path, OpenMode::ReadWrite).expect("reopen");
            assert_eq!(reopened.page(2).expect("page").data(), expected.as_slice());
            assert_pages_readable(&mut reopened);
            grow_and_change(&mut reopened).expect("space freed");
            reopened.commit().expect("commit after space freed");
        }
        assert!(failures > 0, "the quota never bit");
    }

    /// On a database of `base` data pages, change every data page and
    /// append `appended` more in one transaction. Returns the expected page
    /// count and contents of the changed pages afterwards.
    fn change_all_and_append(
        pager: &mut Pager,
        base: u32,
        appended: u32,
    ) -> Result<(u64, Vec<Vec<u8>>)> {
        pager.begin_write()?;
        let mut changed = Vec::new();
        for page_no in 2..=base + 1 {
            let data = pager.page_mut(page_no)?;
            data[200] = data[200].wrapping_add(1);
            write_page_checksum(data);
            changed.push(data.to_vec());
            assert!(pager.dirty_count <= pager.spill_threshold);
        }
        for _ in 0..appended {
            let page = pager.alloc_page()?;
            init_page(pager, page, PageType::TableLeaf)?;
            assert!(pager.dirty_count <= pager.spill_threshold);
        }
        Ok((u64::from(base + appended + 1), changed))
    }

    #[test]
    fn spilled_transactions_commit_every_page_within_the_threshold() {
        let store = new_store();
        let path = Path::new("spill-commit.db");
        let expected = {
            let vfs = Arc::new(MemVfs::from_store(store.clone()));
            let mut pager = pager_with_pages(vfs, path, 20);
            pager.set_spill_threshold(8);
            let (page_count, changed) =
                change_all_and_append(&mut pager, 20, 40).expect("transaction");
            assert!(pager.txn.as_ref().expect("txn").pages_written, "spilled");
            pager.commit().expect("commit");
            assert_eq!(pager.header().page_count, page_count);
            changed
        };

        let mut reopened = Pager::open(
            Arc::new(MemVfs::from_store(store)),
            path,
            OpenMode::ReadWrite,
        )
        .expect("reopen");

        assert_eq!(reopened.header().page_count, 61);
        assert_pages_readable(&mut reopened);
        for (page_no, data) in (2..).zip(&expected) {
            assert_eq!(
                reopened.page(page_no).expect("page").data(),
                data.as_slice()
            );
        }
    }

    #[test]
    fn rolling_back_a_spilled_transaction_restores_pages_and_length() {
        let vfs = MemVfs::new();
        let path = Path::new("spill-rollback.db");
        let mut pager = pager_with_pages(Arc::new(vfs.clone()), path, 20);
        let before: Vec<Vec<u8>> = (2..=21)
            .map(|page_no| pager.page(page_no).expect("page").data().to_vec())
            .collect();
        pager.set_spill_threshold(8);
        change_all_and_append(&mut pager, 20, 40).expect("transaction");

        pager.rollback().expect("rollback");

        assert_eq!(pager.header().page_count, 21);
        assert_eq!(pager.dirty_count, 0);
        for (page_no, data) in (2..).zip(&before) {
            assert_eq!(pager.page(page_no).expect("page").data(), data.as_slice());
        }
        assert_eq!(
            vfs.contents(path).expect("file").len(),
            21 * PAGE_SIZE as usize,
            "appended pages truncated"
        );
        assert!(!vfs.exists(&journal_path(path)).expect("exists"));
    }

    #[test]
    fn power_loss_while_spilling_keeps_the_old_or_new_state() {
        let path = Path::new("spill-power.db");
        let mut crash_points = 0;
        for fail_after in (0..).step_by(2) {
            let vfs = MemVfs::new();
            let mut pager = pager_with_pages(Arc::new(vfs.clone()), path, 12);
            let before: Vec<Vec<u8>> = (2..=13)
                .map(|page_no| pager.page(page_no).expect("page").data().to_vec())
                .collect();
            let after: Vec<Vec<u8>> = before
                .iter()
                .map(|page| {
                    let mut page = page.clone();
                    page[200] = page[200].wrapping_add(1);
                    write_page_checksum(&mut page);
                    page
                })
                .collect();
            pager.set_spill_threshold(8);
            vfs.track_power_loss();
            vfs.inject_fault(FaultConfig {
                fail_after_ops: Some(fail_after),
                torn_write: true,
            });
            let outcome = change_all_and_append(&mut pager, 12, 24).and_then(|(count, changed)| {
                pager.commit()?;
                Ok((count, changed))
            });
            let finished = !vfs.fault_tripped();
            let committed = outcome.as_ref().ok().cloned();
            std::mem::forget(pager);

            for seed in 0..12 {
                let disk = vfs.power_loss(seed);
                let mut reopened = Pager::open(
                    Arc::new(MemVfs::from_store(disk.clone())),
                    path,
                    OpenMode::ReadWrite,
                )
                .unwrap_or_else(|err| panic!("op {fail_after}, seed {seed}: {err}"));
                let page_count = reopened.header().page_count;
                let pages: Vec<Vec<u8>> = (2..=13)
                    .map(|page_no| reopened.page(page_no).expect("page").data().to_vec())
                    .collect();

                match (&committed, page_count) {
                    (_, 13) => assert!(
                        committed.is_none() && pages == before,
                        "op {fail_after}: mixed"
                    ),
                    (Some((count, changed)), _) => {
                        assert_eq!(page_count, *count);
                        assert_eq!(&pages, changed);
                    }
                    (None, 37) => assert_eq!(pages, after, "op {fail_after}: mixed"),
                    (None, other) => panic!("op {fail_after}, seed {seed}: page count {other}"),
                }
                assert_pages_readable(&mut reopened);
                let len = disk.lock().expect("store").get(path).map_or(0, Vec::len);
                assert_eq!(len as u64, page_count * u64::from(PAGE_SIZE), "seed {seed}");
            }
            crash_points += 1;
            if finished {
                break;
            }
        }
        assert!(
            crash_points > 20,
            "only {crash_points} crash points exercised"
        );
    }
}
