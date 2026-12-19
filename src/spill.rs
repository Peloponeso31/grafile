//! Temporary files for sorts that outgrow their memory budget.
//!
//! A spill file holds a sequence of length-prefixed records, written and
//! read in large blocks through the database's VFS. Files live next to the
//! database, like its journal, and are removed when dropped, whether the
//! sort finished, failed or was abandoned.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::error::{Error, Result};
use crate::record::{decode_varint, encode_varint};
use crate::vfs::{File, OpenMode, Vfs};

/// Bytes written or read per spill-file I/O call.
pub(crate) const BLOCK: usize = 64 << 10;

/// Distinguishes spill files of concurrent sorts in one process.
static NEXT_FILE: AtomicU64 = AtomicU64::new(0);

/// `<database>-sort-<pid>-<n>`, next to the database like its journal.
fn spill_path(database: &Path) -> PathBuf {
    let mut name = database.as_os_str().to_owned();
    name.push(format!(
        "-sort-{}-{}",
        std::process::id(),
        NEXT_FILE.fetch_add(1, Ordering::Relaxed)
    ));
    PathBuf::from(name)
}

/// A spill file being written: records collect in a block that is written
/// once it fills.
pub(crate) struct SpillWriter {
    file: SpillFile,
    block: Vec<u8>,
}

impl SpillWriter {
    /// Create an empty spill file next to `database`.
    ///
    /// # Errors
    ///
    /// Propagates VFS errors.
    pub fn create(vfs: &Arc<dyn Vfs>, database: &Path) -> Result<Self> {
        let path = spill_path(database);
        let file = vfs.open(&path, OpenMode::Create)?;
        let spill = SpillFile {
            vfs: Arc::clone(vfs),
            path,
            file: Some(file),
            len: 0,
        };
        // A crashed process may have left a longer file under a reused pid.
        spill.handle().set_len(0)?;
        Ok(Self {
            file: spill,
            block: Vec::with_capacity(BLOCK * 2),
        })
    }

    /// Append one record: the concatenation of `parts`.
    ///
    /// # Errors
    ///
    /// Propagates VFS errors.
    pub fn push(&mut self, parts: &[&[u8]]) -> Result<()> {
        let len: usize = parts.iter().map(|part| part.len()).sum();
        encode_varint(&mut self.block, len as u64);
        for part in parts {
            self.block.extend_from_slice(part);
        }
        if self.block.len() >= BLOCK {
            self.flush()?;
        }
        Ok(())
    }

    fn flush(&mut self) -> Result<()> {
        self.file.handle().write_at(&self.block, self.file.len)?;
        self.file.len += self.block.len() as u64;
        self.block.clear();
        Ok(())
    }

    /// Write the last block and return a reader over every record.
    ///
    /// # Errors
    ///
    /// Propagates VFS errors.
    pub fn finish(mut self) -> Result<SpillReader> {
        if !self.block.is_empty() {
            self.flush()?;
        }
        Ok(SpillReader {
            file: self.file,
            buffer: Vec::new(),
            pos: 0,
            offset: 0,
        })
    }
}

/// Sequential reader over a finished spill file, buffering a block at a
/// time.
pub(crate) struct SpillReader {
    file: SpillFile,
    buffer: Vec<u8>,
    pos: usize,
    offset: u64,
}

impl SpillReader {
    /// The next record, or `None` after the last.
    ///
    /// # Errors
    ///
    /// Propagates VFS errors, and returns `Corrupt` for a truncated record.
    pub fn next_record(&mut self) -> Result<Option<&[u8]>> {
        // A varint takes at most ten bytes.
        self.fill(10)?;
        if self.pos == self.buffer.len() {
            return Ok(None);
        }
        let len = decode_varint(&self.buffer, &mut self.pos)?;
        let len = usize::try_from(len).map_err(|_| Error::corrupt("spilled record too long"))?;
        self.fill(len)?;
        let start = self.pos;
        let record = self
            .buffer
            .get(start..start + len)
            .ok_or_else(|| Error::corrupt("truncated spilled record"))?;
        self.pos += len;
        Ok(Some(record))
    }

    /// Make at least `want` unread bytes available, or every remaining byte
    /// when the file ends first.
    fn fill(&mut self, want: usize) -> Result<()> {
        let available = self.buffer.len() - self.pos;
        let remaining = self.file.len - self.offset;
        if available >= want || remaining == 0 {
            return Ok(());
        }
        self.buffer.drain(..self.pos);
        self.pos = 0;
        let read = (want - available).max(BLOCK) as u64;
        let read = usize::try_from(read.min(remaining)).expect("block fits in memory");
        let start = self.buffer.len();
        self.buffer.resize(start + read, 0);
        self.file
            .handle()
            .read_at(&mut self.buffer[start..], self.offset)?;
        self.offset += read as u64;
        Ok(())
    }
}

/// The file under a writer or reader, removed when dropped.
struct SpillFile {
    vfs: Arc<dyn Vfs>,
    path: PathBuf,
    /// `Option` so `Drop` can close the handle before removing the file
    /// (Windows refuses to delete an open file).
    file: Option<Box<dyn File>>,
    len: u64,
}

impl SpillFile {
    fn handle(&self) -> &dyn File {
        self.file
            .as_deref()
            .expect("a spill file stays open until dropped")
    }
}

impl Drop for SpillFile {
    fn drop(&mut self) {
        drop(self.file.take());
        // Nothing can report an error from `drop`; a leftover file only
        // wastes space and is truncated if its name is ever reused.
        let _ = self.vfs.remove(&self.path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vfs::mem::MemVfs;

    #[test]
    fn records_round_trip_across_blocks_and_the_file_is_removed() {
        let mem = Arc::new(MemVfs::new());
        let vfs: Arc<dyn Vfs> = mem.clone();
        let records: Vec<Vec<u8>> = (0..2_000u32)
            .map(|n| vec![(n % 251) as u8; (n as usize * 37) % 700])
            .collect();
        let mut writer = SpillWriter::create(&vfs, Path::new("spill.db")).expect("create");
        for record in &records {
            let (head, tail) = record.split_at(record.len() / 2);
            writer.push(&[head, tail]).expect("push");
        }

        let mut reader = writer.finish().expect("finish");
        let mut read = Vec::new();
        while let Some(record) = reader.next_record().expect("read") {
            read.push(record.to_vec());
        }

        assert_eq!(read, records);
        assert_eq!(mem.store().lock().expect("store").len(), 1);
        drop(reader);
        assert!(mem.store().lock().expect("store").is_empty());
    }
}
