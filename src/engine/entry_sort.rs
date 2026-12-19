//! Sorting index entries in bounded memory for bulk builds.
//!
//! Filling an index from existing records gathers one entry per indexed
//! entity, far more than memory may hold on a small device. Entries buffer
//! in one flat allocation until they pass a budget; each full buffer is
//! sorted on every core and written as a run to a spill file next to the
//! database. Finishing a sort that never spilled hands out the buffer in
//! place; otherwise a k-way merge streams entries from every run.

use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::mem::size_of;
use std::path::PathBuf;
use std::sync::Arc;

use crate::btree::Btree;
use crate::error::{Error, Result};
use crate::pager::Pager;
use crate::record::{decode_varint, encode_varint};
use crate::spill::{SpillReader, SpillWriter};
use crate::vfs::Vfs;

/// Entries in memory: one flat byte buffer plus the spans of each entry, so
/// millions of entries cost two allocations rather than one each.
#[derive(Debug, Default)]
pub(super) struct IndexKeys {
    bytes: Vec<u8>,
    spans: Vec<EntrySpan>,
}

/// Where one entry lives in [`IndexKeys::bytes`]: the key, then its value
/// up to `value_end`.
#[derive(Debug, Clone)]
struct EntrySpan {
    key: std::ops::Range<usize>,
    value_end: usize,
}

impl IndexKeys {
    /// Add an entry whose key is the concatenation of `key_parts`.
    pub fn push(&mut self, key_parts: &[&[u8]], value: &[u8]) {
        let start = self.bytes.len();
        for part in key_parts {
            self.bytes.extend_from_slice(part);
        }
        let key_end = self.bytes.len();
        self.bytes.extend_from_slice(value);
        self.spans.push(EntrySpan {
            key: start..key_end,
            value_end: self.bytes.len(),
        });
    }

    /// Move every entry of `other` to the end of `self` (the reduce step of
    /// a parallel gather).
    pub fn append(mut self, other: Self) -> Self {
        let offset = self.bytes.len();
        self.bytes.extend_from_slice(&other.bytes);
        self.spans
            .extend(other.spans.into_iter().map(|span| EntrySpan {
                key: span.key.start + offset..span.key.end + offset,
                value_end: span.value_end + offset,
            }));
        self
    }

    /// Bytes the entries take, counting each span.
    fn size(&self) -> usize {
        self.bytes.len() + self.spans.len() * size_of::<EntrySpan>()
    }

    fn entry(&self, span: &EntrySpan) -> (&[u8], &[u8]) {
        (
            &self.bytes[span.key.clone()],
            &self.bytes[span.key.end..span.value_end],
        )
    }

    /// Order the entries by key, then value, sorting on every core. Ties
    /// fall to the value so the order never depends on the input order.
    fn sort(&mut self) {
        use rayon::slice::ParallelSliceMut;
        let bytes = &self.bytes;
        let entry = |span: &EntrySpan| {
            (
                &bytes[span.key.clone()],
                &bytes[span.key.end..span.value_end],
            )
        };
        self.spans
            .par_sort_unstable_by(|a, b| entry(a).cmp(&entry(b)));
    }

    fn entries(&self) -> impl Iterator<Item = (&[u8], &[u8])> {
        self.spans.iter().map(|span| self.entry(span))
    }

    /// Drop every entry, keeping the allocations for the next run.
    fn clear(&mut self) {
        self.bytes.clear();
        self.spans.clear();
    }
}

/// Entries being gathered for a sort that spills to disk past its budget.
pub(super) struct EntrySorter {
    vfs: Arc<dyn Vfs>,
    database: PathBuf,
    budget: usize,
    buffer: IndexKeys,
    runs: Vec<SpillReader>,
}

impl EntrySorter {
    /// A sorter holding about `budget` bytes of entries in memory before it
    /// spills a run next to `database`.
    pub fn new(vfs: Arc<dyn Vfs>, database: PathBuf, budget: usize) -> Self {
        Self {
            vfs,
            database,
            budget,
            buffer: IndexKeys::default(),
            runs: Vec::new(),
        }
    }

    /// Add an entry whose key is the concatenation of `key_parts`.
    ///
    /// # Errors
    ///
    /// Propagates spill-file I/O errors.
    pub fn push(&mut self, key_parts: &[&[u8]], value: &[u8]) -> Result<()> {
        self.buffer.push(key_parts, value);
        self.spill_if_full()
    }

    /// Add every entry of `batch`.
    ///
    /// # Errors
    ///
    /// Propagates spill-file I/O errors.
    pub fn extend(&mut self, batch: IndexKeys) -> Result<()> {
        self.buffer = std::mem::take(&mut self.buffer).append(batch);
        self.spill_if_full()
    }

    fn spill_if_full(&mut self) -> Result<()> {
        // Half the budget, as a growing buffer may hold up to twice its size.
        if self.buffer.size() >= self.budget / 2 {
            self.spill()?;
        }
        Ok(())
    }

    #[cold]
    fn spill(&mut self) -> Result<()> {
        self.buffer.sort();
        let mut writer = SpillWriter::create(&self.vfs, &self.database)?;
        let mut key_len = Vec::with_capacity(10);
        for (key, value) in self.buffer.entries() {
            key_len.clear();
            encode_varint(&mut key_len, key.len() as u64);
            writer.push(&[&key_len, key, value])?;
        }
        self.runs.push(writer.finish()?);
        self.buffer.clear();
        Ok(())
    }

    /// Sort what remains in memory and return every entry in order.
    ///
    /// # Errors
    ///
    /// Propagates spill-file I/O and decoding errors.
    pub fn finish(mut self) -> Result<SortedEntries> {
        self.buffer.sort();
        if self.runs.is_empty() {
            return Ok(SortedEntries::Memory(self.buffer));
        }
        EntryMerge::new(self.runs, self.buffer).map(SortedEntries::Merged)
    }
}

/// Every entry of a finished sort, in order.
pub(super) enum SortedEntries {
    /// The sort never spilled: entries are read in place.
    Memory(IndexKeys),
    /// Entries merged from the spilled runs and the last buffer.
    Merged(EntryMerge),
}

impl SortedEntries {
    /// Bulk-build the empty `tree` from the entries.
    ///
    /// # Errors
    ///
    /// Returns the errors of [`Btree::try_build_sorted`], including those of
    /// reading spilled runs.
    pub fn build(self, mut tree: Btree, pager: &mut Pager) -> Result<()> {
        match self {
            Self::Memory(keys) => tree.build_sorted(pager, keys.entries()),
            Self::Merged(merge) => tree.try_build_sorted(pager, merge),
        }
    }

    /// The value of the first entry whose key equals the previous entry's,
    /// for entries valued with an 8-byte big-endian id.
    ///
    /// # Errors
    ///
    /// Returns `Corrupt` for a value that is not 8 bytes, and propagates
    /// errors reading spilled runs.
    pub fn first_duplicate(self) -> Result<Option<u64>> {
        match self {
            Self::Memory(keys) => first_duplicate(keys.entries().map(Ok)),
            Self::Merged(merge) => first_duplicate(merge),
        }
    }
}

fn first_duplicate<K: AsRef<[u8]>, V: AsRef<[u8]>>(
    entries: impl Iterator<Item = Result<(K, V)>>,
) -> Result<Option<u64>> {
    let mut previous: Option<K> = None;
    for entry in entries {
        let (key, value) = entry?;
        if previous
            .as_ref()
            .is_some_and(|previous| previous.as_ref() == key.as_ref())
        {
            let id: [u8; 8] = value
                .as_ref()
                .try_into()
                .map_err(|_| Error::corrupt("sorted entry id is not 8 bytes"))?;
            return Ok(Some(u64::from_be_bytes(id)));
        }
        previous = Some(key);
    }
    Ok(None)
}

/// A merge-heap entry: `(key, value, source)`, so ties between equal keys
/// fall to the value as within a run. [`Reverse`] turns the standard
/// max-heap into the min-heap a merge needs.
type Head = Reverse<(Vec<u8>, Vec<u8>, usize)>;

/// A k-way merge over spilled runs plus the last in-memory run.
pub(super) struct EntryMerge {
    runs: Vec<SpillReader>,
    memory: IndexKeys,
    memory_next: usize,
    heap: BinaryHeap<Head>,
}

impl EntryMerge {
    fn new(runs: Vec<SpillReader>, memory: IndexKeys) -> Result<Self> {
        let mut merge = Self {
            heap: BinaryHeap::with_capacity(runs.len() + 1),
            runs,
            memory,
            memory_next: 0,
        };
        for source in 0..=merge.runs.len() {
            merge.refill(source)?;
        }
        Ok(merge)
    }

    /// Push the next entry of `source` (the in-memory run is the last).
    fn refill(&mut self, source: usize) -> Result<()> {
        let entry = match self.runs.get_mut(source) {
            Some(run) => run.next_record()?.map(split_record).transpose()?,
            None => {
                let span = self.memory.spans.get(self.memory_next);
                self.memory_next += 1;
                span.map(|span| {
                    let (key, value) = self.memory.entry(span);
                    (key.to_vec(), value.to_vec())
                })
            }
        };
        if let Some((key, value)) = entry {
            self.heap.push(Reverse((key, value, source)));
        }
        Ok(())
    }
}

impl Iterator for EntryMerge {
    type Item = Result<(Vec<u8>, Vec<u8>)>;

    fn next(&mut self) -> Option<Self::Item> {
        let Reverse((key, value, source)) = self.heap.pop()?;
        if let Err(err) = self.refill(source) {
            // End the merge: entries after a failed read would be missing.
            self.heap.clear();
            return Some(Err(err));
        }
        Some(Ok((key, value)))
    }
}

/// A spilled record: the key's length, the key, then the value.
fn split_record(record: &[u8]) -> Result<(Vec<u8>, Vec<u8>)> {
    let mut pos = 0;
    let key_len = usize::try_from(decode_varint(record, &mut pos)?)
        .map_err(|_| Error::corrupt("spilled key too long"))?;
    let rest = &record[pos..];
    if key_len > rest.len() {
        return Err(Error::corrupt("truncated spilled entry"));
    }
    let (key, value) = rest.split_at(key_len);
    Ok((key.to_vec(), value.to_vec()))
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;
    use crate::btree::TreeKind;
    use crate::vfs::mem::{FaultConfig, MemVfs};

    fn sorter(vfs: &Arc<MemVfs>, budget: usize) -> EntrySorter {
        EntrySorter::new(vfs.clone(), PathBuf::from("entries.db"), budget)
    }

    /// Shuffled `(key, value)` pairs with repeated keys of varied lengths.
    fn shuffled(count: u64) -> Vec<(Vec<u8>, Vec<u8>)> {
        let mut entries: Vec<(Vec<u8>, Vec<u8>)> = (0..count)
            .map(|n| {
                let key = vec![b'k'; (n % 7) as usize]
                    .into_iter()
                    .chain((n % 997).to_be_bytes())
                    .collect();
                (key, n.to_be_bytes().to_vec())
            })
            .collect();
        fastrand::Rng::with_seed(7).shuffle(&mut entries);
        entries
    }

    fn collect(sorted: SortedEntries) -> Vec<(Vec<u8>, Vec<u8>)> {
        match sorted {
            SortedEntries::Memory(keys) => keys
                .entries()
                .map(|(key, value)| (key.to_vec(), value.to_vec()))
                .collect(),
            SortedEntries::Merged(merge) => merge.collect::<Result<_>>().expect("merge"),
        }
    }

    fn spill_files(vfs: &MemVfs) -> usize {
        vfs.store()
            .lock()
            .expect("store")
            .keys()
            .filter(|path| path.to_string_lossy().contains("-sort-"))
            .count()
    }

    #[test]
    fn spilled_and_in_memory_sorts_order_entries_by_key_then_value() {
        let entries = shuffled(20_000);
        let mut expected = entries.clone();
        expected.sort();
        for budget in [usize::MAX, 64 << 10] {
            let vfs = Arc::new(MemVfs::new());
            let mut sorter = sorter(&vfs, budget);
            for (index, chunk) in entries.chunks(1_000).enumerate() {
                if index % 2 == 0 {
                    for (key, value) in chunk {
                        sorter.push(&[key], value).expect("push");
                    }
                } else {
                    let mut batch = IndexKeys::default();
                    for (key, value) in chunk {
                        batch.push(&[&key[..1], &key[1..]], value);
                    }
                    sorter.extend(batch).expect("extend");
                }
            }
            let spilled = !sorter.runs.is_empty();

            let sorted = sorter.finish().expect("finish");

            assert_eq!(spilled, budget != usize::MAX);
            assert_eq!(collect(sorted), expected, "budget {budget}");
            assert_eq!(spill_files(&vfs), 0);
        }
    }

    #[test]
    fn first_duplicate_names_the_later_id_of_the_least_repeated_key() {
        for budget in [usize::MAX, 4 << 10] {
            let vfs = Arc::new(MemVfs::new());
            let mut sorter = sorter(&vfs, budget);
            for id in (0..2_000u64).rev() {
                let key = if id == 1_500 || id == 900 {
                    b"b".to_vec()
                } else {
                    id.to_be_bytes().to_vec()
                };
                sorter.push(&[&key], &id.to_be_bytes()).expect("push");
            }
            sorter.push(&[b"c"], &7u64.to_be_bytes()).expect("push");
            sorter.push(&[b"c"], &3u64.to_be_bytes()).expect("push");

            let duplicate = sorter.finish().expect("finish").first_duplicate();

            assert_eq!(duplicate.expect("scan"), Some(1_500), "budget {budget}");
        }
        let vfs = Arc::new(MemVfs::new());
        let mut unique = sorter(&vfs, 1 << 10);
        for id in 0..500u64 {
            unique
                .push(&[&id.to_be_bytes()], &id.to_be_bytes())
                .expect("push");
        }
        assert_eq!(
            unique
                .finish()
                .expect("finish")
                .first_duplicate()
                .expect("scan"),
            None
        );
    }

    #[test]
    fn a_spilled_sort_builds_the_same_tree() {
        let vfs = Arc::new(MemVfs::new());
        let mut pager = Pager::create(vfs.clone(), Path::new("entries.db"), 4096).expect("create");
        let mut entries: Vec<(Vec<u8>, Vec<u8>)> = shuffled(5_000);
        entries.sort();
        entries.dedup_by(|a, b| a.0 == b.0);
        let mut sorter = sorter(&vfs, 16 << 10);
        for (key, value) in &entries {
            sorter.push(&[key], value).expect("push");
        }
        pager.begin_write().expect("begin");
        let tree = Btree::create(&mut pager, TreeKind::Index).expect("tree");

        sorter
            .finish()
            .expect("finish")
            .build(tree, &mut pager)
            .expect("build");

        let mut cursor = tree.cursor();
        let mut ok = cursor.first(&mut pager).expect("first");
        let mut read = Vec::new();
        while ok {
            read.push((
                cursor.key().to_vec(),
                cursor.value(&mut pager).expect("value"),
            ));
            ok = cursor.next(&mut pager).expect("next");
        }
        pager.commit().expect("commit");
        assert_eq!(read, entries);
    }

    #[test]
    fn spill_failures_surface_and_leave_no_files() {
        let entries = shuffled(3_000);
        let mut failures = 0;
        for fail_after in 0..40 {
            let vfs = Arc::new(MemVfs::new());
            vfs.inject_fault(FaultConfig {
                fail_after_ops: Some(fail_after),
                torn_write: fail_after % 2 == 1,
            });
            let outcome = (|| {
                let mut sorter = sorter(&vfs, 8 << 10);
                for (key, value) in &entries {
                    sorter.push(&[key], value)?;
                }
                match sorter.finish()? {
                    SortedEntries::Memory(keys) => Ok(keys.entries().count()),
                    SortedEntries::Merged(mut merge) => {
                        merge.try_fold(0, |count, entry| entry.map(|_| count + 1))
                    }
                }
            })();
            vfs.clear_fault();
            match outcome {
                Ok(count) => assert_eq!(count, entries.len()),
                Err(_) => failures += 1,
            }
            assert_eq!(spill_files(&vfs), 0, "fault after {fail_after}");
        }
        assert!(failures > 0);
    }
}
