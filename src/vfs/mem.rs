//! In-memory VFS with fault injection, used for crash-recovery and fuzzing.
//!
//! The backing store is a plain `HashMap<PathBuf, Vec<u8>>` behind a mutex.
//! Several [`MemVfs`] handles can share one store, which is how tests simulate
//! a process crash: run until an injected fault trips, drop everything, then
//! reopen from the same store and assert recovery behavior.
//!
//! A process crash keeps every completed write. Power loss does not: with
//! [`MemVfs::track_power_loss`] the VFS also records what a disk would hold
//! for sure, and [`MemVfs::power_loss`] produces one possible post-outage
//! disk, where unsynced writes may be lost, reordered or torn and directory
//! changes not yet flushed by [`Vfs::sync_dir`] may be undone (POSIX
//! semantics, stricter than ext4's ordered mode).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use super::{File, LockLevel, OpenMode, Vfs};
use crate::error::{Error, ErrorCode, Result};

/// Shared in-memory file store. Clone the `Arc` to reuse it across reopens.
pub type MemStore = Arc<Mutex<HashMap<PathBuf, Vec<u8>>>>;

/// Create an empty store for [`MemVfs::from_store`].
pub fn new_store() -> MemStore {
    Arc::new(Mutex::new(HashMap::new()))
}

/// Fault-injection settings. Once the configured operation count is exceeded,
/// every operation fails, simulating a process or power failure mid-write.
#[derive(Debug, Clone, Copy, Default)]
pub struct FaultConfig {
    /// Number of successful I/O operations before the first failure.
    pub fail_after_ops: Option<u64>,
    /// If set, the first failing write persists only the first half of the
    /// buffer before returning an error (simulates a torn write).
    pub torn_write: bool,
}

#[derive(Debug, Default)]
struct FaultState {
    config: Option<FaultConfig>,
    ops: u64,
    tripped: bool,
}

#[derive(Debug, Default)]
struct LockTable {
    shared: HashMap<u64, u32>,
    exclusive: Option<u64>,
}

/// A write or truncation not yet flushed by a sync of its file.
#[derive(Debug, Clone)]
enum Pending {
    Write { offset: usize, data: Vec<u8> },
    SetLen(usize),
}

/// What power loss can leave of one file: the contents as of its last sync,
/// the changes made since, and whether its directory entry was flushed.
#[derive(Debug, Clone, Default)]
struct ShadowFile {
    synced: Vec<u8>,
    pending: Vec<Pending>,
    entry_durable: bool,
}

/// Durability bookkeeping for [`MemVfs::power_loss`].
#[derive(Debug, Default)]
struct Shadow {
    files: HashMap<PathBuf, ShadowFile>,
    /// Synced contents of files removed or renamed away while their
    /// directory entry was durable: until the directory is synced, power
    /// loss may bring them back.
    ghosts: HashMap<PathBuf, Vec<u8>>,
}

impl Shadow {
    /// Treat everything already in `store` as durable.
    fn from_store(store: &HashMap<PathBuf, Vec<u8>>) -> Self {
        let files = store
            .iter()
            .map(|(path, data)| {
                let file = ShadowFile {
                    synced: data.clone(),
                    pending: Vec::new(),
                    entry_durable: true,
                };
                (path.clone(), file)
            })
            .collect();
        Self {
            files,
            ghosts: HashMap::new(),
        }
    }

    /// Forget `path`, keeping its synced contents as a ghost when its entry
    /// was durable.
    fn unlink(&mut self, path: &Path) {
        if let Some(file) = self.files.remove(path)
            && file.entry_durable
        {
            self.ghosts.insert(path.to_path_buf(), file.synced);
        }
    }
}

/// In-memory [`Vfs`] implementation.
#[derive(Clone)]
pub struct MemVfs {
    store: MemStore,
    faults: Arc<Mutex<FaultState>>,
    /// Lock state of each file, by path: as with OS file locks, locks on
    /// one file never conflict with locks on another.
    locks: Arc<Mutex<HashMap<PathBuf, LockTable>>>,
    next_id: Arc<AtomicU64>,
    /// `Some` once [`MemVfs::track_power_loss`] was called.
    shadow: Arc<Mutex<Option<Shadow>>>,
    /// Maximum total bytes across all files, if limited.
    quota: Arc<Mutex<Option<u64>>>,
}

impl Default for MemVfs {
    fn default() -> Self {
        Self::new()
    }
}

impl MemVfs {
    /// Create a VFS with a fresh, private store.
    pub fn new() -> Self {
        Self::from_store(new_store())
    }

    /// Create a VFS over an existing store (for reopen-after-crash tests).
    pub fn from_store(store: MemStore) -> Self {
        Self {
            store,
            faults: Arc::new(Mutex::new(FaultState::default())),
            locks: Arc::new(Mutex::new(HashMap::new())),
            next_id: Arc::new(AtomicU64::new(1)),
            shadow: Arc::new(Mutex::new(None)),
            quota: Arc::new(Mutex::new(None)),
        }
    }

    /// Start recording durability for [`MemVfs::power_loss`]. Files already
    /// in the store count as durable. Off by default, so other tests and
    /// benchmarks pay nothing for it.
    pub fn track_power_loss(&self) {
        let store = self.store.lock().expect("store mutex poisoned");
        let mut shadow = self.shadow.lock().expect("shadow mutex poisoned");
        *shadow = Some(Shadow::from_store(&store));
    }

    /// One disk state that power loss at this moment could leave behind.
    ///
    /// Synced data and flushed directory entries survive. Each unsynced
    /// write independently lands, is lost, or lands torn (a prefix only);
    /// each unsynced truncation lands or not. A file whose creation was not
    /// flushed may vanish, and a file whose removal was not flushed may come
    /// back with its synced contents.
    ///
    /// # Arguments
    ///
    /// * `seed` - Seed of the generator choosing among the possible states
    ///
    /// # Returns
    ///
    /// A new store holding the post-outage files, for [`MemVfs::from_store`]
    ///
    /// # Panics
    ///
    /// Panics if [`MemVfs::track_power_loss`] was never called.
    pub fn power_loss(&self, seed: u64) -> MemStore {
        let shadow = self.shadow.lock().expect("shadow mutex poisoned");
        let shadow = shadow
            .as_ref()
            .expect("power_loss requires track_power_loss first");
        let mut rng = fastrand::Rng::with_seed(seed);
        let mut disk: HashMap<PathBuf, Vec<u8>> = HashMap::new();
        // Sorted, so a seed always describes the same outcome.
        let mut paths: Vec<&PathBuf> = shadow.files.keys().chain(shadow.ghosts.keys()).collect();
        paths.sort_unstable();
        paths.dedup();
        for path in paths {
            let live = shadow.files.get(path);
            let entry_landed = live.is_some_and(|file| file.entry_durable || rng.bool());
            if let (true, Some(file)) = (entry_landed, live) {
                disk.insert(path.clone(), replay_some(file, &mut rng));
            } else if let Some(ghost) = shadow.ghosts.get(path)
                && (live.is_some() || rng.bool())
            {
                disk.insert(path.clone(), ghost.clone());
            }
        }
        Arc::new(Mutex::new(disk))
    }

    /// Limit the total size of all files to `bytes` (`None` lifts the
    /// limit). A write or extension past it fails with
    /// `std::io::ErrorKind::StorageFull`, as a full disk does.
    pub fn set_quota(&self, bytes: Option<u64>) {
        *self.quota.lock().expect("quota mutex poisoned") = bytes;
    }

    /// Fail with a full-disk error when growing `path` to `new_len` would
    /// exceed the quota.
    fn check_quota(
        &self,
        store: &HashMap<PathBuf, Vec<u8>>,
        path: &Path,
        new_len: usize,
    ) -> Result<()> {
        let Some(quota) = *self.quota.lock().expect("quota mutex poisoned") else {
            return Ok(());
        };
        let current = store.get(path).map_or(0, Vec::len);
        if new_len <= current {
            return Ok(());
        }
        let total: usize = store.values().map(Vec::len).sum();
        if (total - current + new_len) as u64 > quota {
            return Err(std::io::Error::from(std::io::ErrorKind::StorageFull).into());
        }
        Ok(())
    }

    /// Apply `record` to the shadow of `path`, if power loss is tracked.
    fn shadow_with(&self, record: impl FnOnce(&mut Shadow)) {
        if let Some(shadow) = self.shadow.lock().expect("shadow mutex poisoned").as_mut() {
            record(shadow);
        }
    }

    /// The shared store, for snapshotting file contents in assertions.
    pub fn store(&self) -> &MemStore {
        &self.store
    }

    /// Read the whole contents of `path`, if it exists.
    pub fn contents(&self, path: &Path) -> Option<Vec<u8>> {
        let store = self.store.lock().ok()?;
        store.get(path).cloned()
    }

    /// Arm fault injection. `fail_after_ops` counts reads, writes, syncs and
    /// truncations combined.
    pub fn inject_fault(&self, config: FaultConfig) {
        let mut faults = self.faults.lock().expect("fault mutex poisoned");
        *faults = FaultState {
            config: Some(config),
            ops: 0,
            tripped: false,
        };
    }

    /// Remove fault injection and reset the operation counter.
    pub fn clear_fault(&self) {
        let mut faults = self.faults.lock().expect("fault mutex poisoned");
        *faults = FaultState::default();
    }

    /// Number of I/O operations observed since the last fault reset.
    pub fn op_count(&self) -> u64 {
        self.faults.lock().expect("fault mutex poisoned").ops
    }

    /// Whether an injected fault has tripped.
    pub fn fault_tripped(&self) -> bool {
        self.faults.lock().expect("fault mutex poisoned").tripped
    }

    fn check_fault(&self, is_write: bool) -> Result<Option<u64>> {
        let mut faults = self.faults.lock().expect("fault mutex poisoned");
        if faults.tripped {
            return Err(simulated_failure());
        }
        faults.ops += 1;
        let limit = match faults.config {
            Some(config) => config.fail_after_ops,
            None => None,
        };
        if let Some(limit) = limit
            && faults.ops > limit
        {
            faults.tripped = true;
            let torn = is_write
                && faults
                    .config
                    .map(|config| config.torn_write)
                    .unwrap_or(false);
            return if torn {
                Ok(Some(0))
            } else {
                Err(simulated_failure())
            };
        }
        Ok(None)
    }
}

fn simulated_failure() -> Error {
    Error::new(ErrorCode::Io, "simulated crash (fault injection)")
}

/// The synced contents of `file` with a random selection of its pending
/// changes applied in order: each lands, is lost, or (writes only) lands
/// torn.
fn replay_some(file: &ShadowFile, rng: &mut fastrand::Rng) -> Vec<u8> {
    let mut data = file.synced.clone();
    for change in &file.pending {
        match change {
            Pending::Write {
                offset,
                data: bytes,
            } => {
                let landed = match rng.u8(..3) {
                    0 => continue,
                    1 => bytes.len(),
                    _ => rng.usize(..bytes.len().max(1)),
                };
                let end = offset + bytes.len();
                if data.len() < end {
                    data.resize(end, 0);
                }
                data[*offset..offset + landed].copy_from_slice(&bytes[..landed]);
            }
            Pending::SetLen(len) => {
                if rng.bool() {
                    data.resize(*len, 0);
                }
            }
        }
    }
    data
}

impl Vfs for MemVfs {
    fn open(&self, path: &Path, mode: OpenMode) -> Result<Box<dyn File>> {
        {
            let mut store = self.store.lock().expect("store mutex poisoned");
            if mode == OpenMode::Create {
                if !store.contains_key(path) {
                    self.shadow_with(|shadow| {
                        shadow
                            .files
                            .insert(path.to_path_buf(), ShadowFile::default());
                    });
                }
                store.entry(path.to_path_buf()).or_default();
            } else if !store.contains_key(path) {
                return Err(Error::new(
                    ErrorCode::NotFound,
                    format!("no such file: {}", path.display()),
                ));
            }
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        Ok(Box::new(MemFile {
            vfs: self.clone(),
            path: path.to_path_buf(),
            id,
        }))
    }

    fn remove(&self, path: &Path) -> Result<()> {
        let mut store = self.store.lock().expect("store mutex poisoned");
        if store.remove(path).is_some() {
            self.shadow_with(|shadow| shadow.unlink(path));
        }
        Ok(())
    }

    fn exists(&self, path: &Path) -> Result<bool> {
        let store = self.store.lock().expect("store mutex poisoned");
        Ok(store.contains_key(path))
    }

    /// Paths are plain keys in the store, so there are no directories to
    /// create (the default would create them on the real filesystem).
    fn create_dir_all(&self, _path: &Path) -> Result<()> {
        Ok(())
    }

    fn rename(&self, from: &Path, to: &Path) -> Result<()> {
        let mut store = self.store.lock().expect("store mutex poisoned");
        if let Some(data) = store.remove(from) {
            store.insert(to.to_path_buf(), data);
            self.shadow_with(|shadow| {
                let moved = shadow.files.get(from).cloned().unwrap_or_default();
                shadow.unlink(from);
                shadow.unlink(to);
                shadow.files.insert(
                    to.to_path_buf(),
                    ShadowFile {
                        entry_durable: false,
                        ..moved
                    },
                );
            });
        }
        Ok(())
    }

    /// Make every pending creation, removal and rename in the directory of
    /// `path` durable. Not an operation for fault injection: the real
    /// directory flush is best effort and never fails, and leaving it out
    /// keeps the operation numbering crash tests rely on.
    fn sync_dir(&self, path: &Path) -> Result<()> {
        let dir = path.parent();
        self.shadow_with(|shadow| {
            for (file_path, file) in shadow.files.iter_mut() {
                if file_path.parent() == dir {
                    file.entry_durable = true;
                }
            }
            shadow.ghosts.retain(|ghost, _| ghost.parent() != dir);
        });
        Ok(())
    }

    fn namespace_id(&self) -> usize {
        std::sync::Arc::as_ptr(&self.store) as usize
    }
}

struct MemFile {
    vfs: MemVfs,
    path: PathBuf,
    id: u64,
}

impl MemFile {
    /// Record a sync: the file's live contents become its durable contents.
    /// Its directory entry is not flushed; that takes [`Vfs::sync_dir`].
    fn flush_shadow(&self) {
        // The store lock is always taken before the shadow lock.
        let store = self.vfs.store.lock().expect("store mutex poisoned");
        self.vfs.shadow_with(|shadow| {
            if let Some(file) = shadow.files.get_mut(&self.path) {
                file.synced = store.get(&self.path).cloned().unwrap_or_default();
                file.pending.clear();
            }
        });
    }
}

impl File for MemFile {
    fn read_at(&self, buf: &mut [u8], offset: u64) -> Result<()> {
        self.vfs.check_fault(false)?;
        let store = self.vfs.store.lock().expect("store mutex poisoned");
        let data = store.get(&self.path).ok_or_else(|| {
            Error::new(
                ErrorCode::NotFound,
                format!("no such file: {}", self.path.display()),
            )
        })?;
        let start =
            usize::try_from(offset).map_err(|_| Error::new(ErrorCode::Range, "offset overflow"))?;
        let end = start
            .checked_add(buf.len())
            .ok_or_else(|| Error::new(ErrorCode::Range, "read range overflow"))?;
        if end > data.len() {
            return Err(Error::corrupt(format!(
                "short read: {} wants bytes {start}..{end}, file has {}",
                self.path.display(),
                data.len()
            )));
        }
        buf.copy_from_slice(&data[start..end]);
        Ok(())
    }

    fn write_at(&self, buf: &[u8], offset: u64) -> Result<()> {
        let torn = self.vfs.check_fault(true)?;
        let mut store = self.vfs.store.lock().expect("store mutex poisoned");
        let start =
            usize::try_from(offset).map_err(|_| Error::new(ErrorCode::Range, "offset overflow"))?;
        let end = start
            .checked_add(buf.len())
            .ok_or_else(|| Error::new(ErrorCode::Range, "write range overflow"))?;
        self.vfs.check_quota(&store, &self.path, end)?;
        let data = store.entry(self.path.clone()).or_default();
        if data.len() < end {
            data.resize(end, 0);
        }
        let effective = match torn {
            Some(_) => buf.len() / 2,
            None => buf.len(),
        };
        data[start..start + effective].copy_from_slice(&buf[..effective]);
        self.vfs.shadow_with(|shadow| {
            if let Some(file) = shadow.files.get_mut(&self.path) {
                file.pending.push(Pending::Write {
                    offset: start,
                    data: buf[..effective].to_vec(),
                });
            }
        });
        if torn.is_some() {
            return Err(simulated_failure());
        }
        Ok(())
    }

    fn size(&self) -> Result<u64> {
        let store = self.vfs.store.lock().expect("store mutex poisoned");
        let data = store.get(&self.path).ok_or_else(|| {
            Error::new(
                ErrorCode::NotFound,
                format!("no such file: {}", self.path.display()),
            )
        })?;
        Ok(data.len() as u64)
    }

    fn set_len(&self, len: u64) -> Result<()> {
        self.vfs.check_fault(false)?;
        let mut store = self.vfs.store.lock().expect("store mutex poisoned");
        let len =
            usize::try_from(len).map_err(|_| Error::new(ErrorCode::Range, "length overflow"))?;
        self.vfs.check_quota(&store, &self.path, len)?;
        let data = store.entry(self.path.clone()).or_default();
        data.resize(len, 0);
        self.vfs.shadow_with(|shadow| {
            if let Some(file) = shadow.files.get_mut(&self.path) {
                file.pending.push(Pending::SetLen(len));
            }
        });
        Ok(())
    }

    fn sync_data(&self) -> Result<()> {
        self.vfs.check_fault(false)?;
        self.flush_shadow();
        Ok(())
    }

    fn sync_all(&self) -> Result<()> {
        self.vfs.check_fault(false)?;
        self.flush_shadow();
        Ok(())
    }

    fn lock(&self, level: LockLevel) -> Result<()> {
        let mut table = self.vfs.locks.lock().expect("lock mutex poisoned");
        let locks = table.entry(self.path.clone()).or_default();
        match level {
            LockLevel::Shared => {
                if let Some(owner) = locks.exclusive
                    && owner != self.id
                {
                    return Err(Error::new(
                        ErrorCode::Busy,
                        format!("exclusive lock held on {}", self.path.display()),
                    ));
                }
                *locks.shared.entry(self.id).or_insert(0) += 1;
            }
            LockLevel::Exclusive => {
                if locks.exclusive.is_some() {
                    return Err(Error::new(
                        ErrorCode::Busy,
                        format!("exclusive lock already held on {}", self.path.display()),
                    ));
                }
                let others_reading = locks
                    .shared
                    .iter()
                    .any(|(id, count)| *id != self.id && *count > 0);
                if others_reading {
                    return Err(Error::new(
                        ErrorCode::Busy,
                        format!("readers active on {}", self.path.display()),
                    ));
                }
                locks.exclusive = Some(self.id);
            }
        }
        Ok(())
    }

    fn unlock(&self, level: LockLevel) -> Result<()> {
        let mut table = self.vfs.locks.lock().expect("lock mutex poisoned");
        let Some(locks) = table.get_mut(&self.path) else {
            return Ok(());
        };
        match level {
            LockLevel::Shared => {
                if let Some(count) = locks.shared.get_mut(&self.id) {
                    *count = count.saturating_sub(1);
                }
            }
            LockLevel::Exclusive => {
                if locks.exclusive == Some(self.id) {
                    locks.exclusive = None;
                }
            }
        }
        Ok(())
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn open(vfs: &MemVfs, path: &Path) -> Box<dyn File> {
        vfs.open(path, OpenMode::Create).expect("open failed")
    }

    #[test]
    fn write_read_roundtrip_and_extend() {
        let vfs = MemVfs::new();
        let path = PathBuf::from("db");
        let file = open(&vfs, &path);
        file.write_at(b"hello", 2).expect("write");
        assert_eq!(file.size().expect("size"), 7);
        let mut buf = [0u8; 5];
        file.read_at(&mut buf, 2).expect("read");
        assert_eq!(&buf, b"hello");
        let mut zeros = [0u8; 2];
        file.read_at(&mut zeros, 0).expect("read zeros");
        assert_eq!(zeros, [0, 0]);
    }

    #[test]
    fn short_read_is_corruption() {
        let vfs = MemVfs::new();
        let file = open(&vfs, Path::new("db"));
        file.write_at(b"abc", 0).expect("write");
        let mut buf = [0u8; 4];
        let err = file.read_at(&mut buf, 0).expect_err("should fail");
        assert_eq!(err.code(), ErrorCode::Corrupt);
    }

    #[test]
    fn fault_injection_trips_and_stays_tripped() {
        let vfs = MemVfs::new();
        let file = open(&vfs, Path::new("db"));
        vfs.inject_fault(FaultConfig {
            fail_after_ops: Some(2),
            torn_write: false,
        });
        file.write_at(b"a", 0).expect("op 1");
        file.write_at(b"b", 1).expect("op 2");
        let err = file.write_at(b"c", 2).expect_err("op 3 fails");
        assert_eq!(err.code(), ErrorCode::Io);
        assert!(vfs.fault_tripped());
        let err = file.read_at(&mut [0u8; 1], 0).expect_err("reads fail too");
        assert_eq!(err.code(), ErrorCode::Io);
    }

    #[test]
    fn torn_write_persists_half_buffer() {
        let vfs = MemVfs::new();
        let file = open(&vfs, Path::new("db"));
        vfs.inject_fault(FaultConfig {
            fail_after_ops: Some(0),
            torn_write: true,
        });
        let err = file.write_at(b"abcdef", 0).expect_err("write fails");
        assert_eq!(err.code(), ErrorCode::Io);
        // The file is extended by the full write, but only the first half of
        // the buffer lands: the rest stays zero (freshly allocated blocks).
        assert_eq!(
            vfs.contents(Path::new("db")).expect("contents"),
            [b'a', b'b', b'c', 0, 0, 0]
        );
    }

    #[test]
    fn shared_locks_coexist_exclusive_conflicts() {
        let vfs = MemVfs::new();
        let path = Path::new("db");
        let reader = open(&vfs, path);
        let writer = open(&vfs, path);
        reader.lock(LockLevel::Shared).expect("shared ok");
        writer.lock(LockLevel::Shared).expect("shared ok");
        let err = writer.lock(LockLevel::Exclusive).expect_err("conflict");
        assert_eq!(err.code(), ErrorCode::Busy);
        reader.unlock(LockLevel::Shared).expect("unlock");
        writer.unlock(LockLevel::Shared).expect("unlock");
        writer.lock(LockLevel::Exclusive).expect("exclusive now ok");
    }

    /// The outcomes of power loss over `seeds` seeds, as the contents of
    /// `path` (`None` when the file is gone).
    fn outcomes(vfs: &MemVfs, path: &Path, seeds: u64) -> Vec<Option<Vec<u8>>> {
        let mut seen: Vec<Option<Vec<u8>>> = (0..seeds)
            .map(|seed| {
                let disk = vfs.power_loss(seed);
                let disk = disk.lock().expect("store");
                disk.get(path).cloned()
            })
            .collect();
        seen.sort();
        seen.dedup();
        seen
    }

    #[test]
    fn power_loss_keeps_synced_data_and_may_drop_or_tear_the_rest() {
        let vfs = MemVfs::new();
        vfs.track_power_loss();
        let path = Path::new("db");
        let file = open(&vfs, path);
        vfs.sync_dir(path).expect("dir");
        file.write_at(b"durable", 0).expect("write");
        file.sync_data().expect("sync");
        file.write_at(b"VOLATILE", 0).expect("write");

        let seen = outcomes(&vfs, path, 64);

        assert!(seen.contains(&Some(b"durable".to_vec())), "write lost");
        assert!(seen.contains(&Some(b"VOLATILE".to_vec())), "write landed");
        assert!(
            seen.iter()
                .flatten()
                .any(|data| { data.len() == 8 && data != b"VOLATILE" && data[..7] != *b"durable" }),
            "torn write: {seen:?}"
        );
        assert!(seen.iter().all(Option::is_some), "the entry was flushed");
    }

    #[test]
    fn power_loss_may_drop_a_created_file_until_its_directory_is_synced() {
        let vfs = MemVfs::new();
        vfs.track_power_loss();
        let path = Path::new("dir/journal");
        let file = open(&vfs, path);
        file.write_at(b"records", 0).expect("write");
        file.sync_all().expect("sync");

        let before = outcomes(&vfs, path, 32);
        vfs.sync_dir(path).expect("dir");
        let after = outcomes(&vfs, path, 32);

        assert_eq!(before, vec![None, Some(b"records".to_vec())]);
        assert_eq!(after, vec![Some(b"records".to_vec())]);
    }

    #[test]
    fn power_loss_may_restore_a_removed_file_until_its_directory_is_synced() {
        let vfs = MemVfs::new();
        let path = Path::new("journal");
        open(&vfs, path).write_at(b"old", 0).expect("write");
        vfs.track_power_loss();
        vfs.remove(path).expect("remove");

        let before = outcomes(&vfs, path, 32);
        vfs.sync_dir(path).expect("dir");
        let after = outcomes(&vfs, path, 32);

        assert_eq!(before, vec![None, Some(b"old".to_vec())]);
        assert_eq!(after, vec![None]);
    }

    #[test]
    fn power_loss_after_a_rename_keeps_one_of_the_two_names() {
        let vfs = MemVfs::new();
        let (from, to) = (Path::new("new"), Path::new("live"));
        open(&vfs, to).write_at(b"old", 0).expect("write");
        open(&vfs, from).write_at(b"new", 0).expect("write");
        vfs.track_power_loss();
        vfs.rename(from, to).expect("rename");

        let live = outcomes(&vfs, to, 32);
        vfs.sync_dir(to).expect("dir");
        let synced = outcomes(&vfs, to, 32);

        assert_eq!(live, vec![Some(b"new".to_vec()), Some(b"old".to_vec())]);
        assert_eq!(synced, vec![Some(b"new".to_vec())]);
        assert_eq!(outcomes(&vfs, from, 32), vec![None]);
    }

    #[test]
    fn quota_fails_growth_with_a_full_disk_error() {
        let vfs = MemVfs::new();
        let file = open(&vfs, Path::new("db"));
        vfs.set_quota(Some(10));
        file.write_at(b"0123456789", 0).expect("fits");
        file.write_at(b"ab", 0).expect("overwrite needs no space");

        let err = file.write_at(b"x", 10).expect_err("full");
        let truncate_err = file.set_len(11).expect_err("full");

        assert_eq!(err.code(), ErrorCode::Full);
        assert_eq!(truncate_err.code(), ErrorCode::Full);
        file.set_len(4).expect("shrinking needs no space");
        vfs.set_quota(None);
        file.write_at(b"x", 10).expect("limit lifted");
    }

    #[test]
    fn store_shared_across_reopen() {
        let store = new_store();
        {
            let vfs = MemVfs::from_store(store.clone());
            let file = open(&vfs, Path::new("db"));
            file.write_at(b"persisted", 0).expect("write");
            file.sync_all().expect("sync");
        }
        let vfs2 = MemVfs::from_store(store);
        let file = open(&vfs2, Path::new("db"));
        let mut buf = [0u8; 9];
        file.read_at(&mut buf, 0).expect("read");
        assert_eq!(&buf, b"persisted");
    }
}
