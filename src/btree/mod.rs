//! B+tree: sorted key/value storage on top of the pager.
//!
//! Two tree kinds share one implementation: **table** trees use fixed 8-byte
//! big-endian `u64` keys (node, edge and catalog records), while **index**
//! trees use arbitrary byte-string keys compared with `memcmp` (property
//! indexes and the fragment store).
//!
//! Interior pages store divider cells `(child, key)` where `key` is an upper
//! bound of the child's subtree. Descent picks the first divider `>= target`,
//! or the rightmost child when no divider qualifies. Deletion removes leaf
//! cells without rebalancing: dividers may become stale (larger than the
//! subtree maximum) but remain valid routing hints, and empty pages are
//! tolerated. Rebalancing is planned as a later optimization.

pub mod cursor;
pub mod page;

use std::collections::HashSet;

use crate::error::{Error, Result};
use crate::pager::{PAGE_HEADER_SIZE, PageHeader, PageNo, PageType, Pager};

use page::{
    CellValue, OVERFLOW_OVERHEAD, build_interior_cell, build_leaf_cell, cell_child, cell_key,
    cell_overflow, cell_pointer, cell_size, cell_value, free_cell_overflow, insert_cell_bytes,
    key_at, overwrite_cell_at, raw_cell_key, read_all_cells, read_overflow, read_u32, rebuild_page,
    remove_cell_at,
};

pub use cursor::Cursor;

/// Which flavor of B+tree this is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TreeKind {
    /// Fixed 8-byte keys; values are records.
    Table,
    /// Arbitrary byte keys; values are payloads.
    Index,
}

impl TreeKind {
    fn leaf_type(self) -> PageType {
        match self {
            Self::Table => PageType::TableLeaf,
            Self::Index => PageType::IndexLeaf,
        }
    }

    fn interior_type(self) -> PageType {
        match self {
            Self::Table => PageType::TableInterior,
            Self::Index => PageType::IndexInterior,
        }
    }
}

/// A handle to a B+tree. Cheap to copy; the root page may change on splits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Btree {
    root: PageNo,
    kind: TreeKind,
}

/// The leaf a table-tree lookup last read, so the next lookup of a nearby
/// id can skip the descent from the root. Scans look up ascending ids, which
/// mostly land on the leaf they just read.
///
/// The hint is trusted only while the tree keeps its root and the pager's
/// content epoch has not moved (no page changed since), and only for ids
/// within the leaf's own first and last keys: in a B+tree no other leaf can
/// hold such an id.
#[derive(Debug, Default, Clone, Copy)]
pub struct LeafHint {
    span: Option<LeafSpan>,
}

#[derive(Debug, Clone, Copy)]
struct LeafSpan {
    leaf: PageNo,
    root: PageNo,
    epoch: u64,
    first: u64,
    last: u64,
}

impl LeafHint {
    /// The remembered leaf when it is known to be the one for `id`.
    fn leaf_for(&self, root: PageNo, epoch: u64, id: u64) -> Option<PageNo> {
        self.span
            .filter(|span| {
                span.root == root && span.epoch == epoch && (span.first..=span.last).contains(&id)
            })
            .map(|span| span.leaf)
    }
}

/// Result of a child-page split, propagated upward during insertion.
struct Split {
    /// Upper bound (max key) of the left half that stayed in place.
    max_left: Vec<u8>,
    /// Newly allocated page holding the right half.
    right_page: PageNo,
}

impl Btree {
    /// Create an empty tree, allocating its root leaf page.
    pub fn create(pager: &mut Pager, kind: TreeKind) -> Result<Self> {
        if !pager.in_write_txn() {
            return Err(Error::misuse("Btree::create outside a write transaction"));
        }
        let root = pager.alloc_page()?;
        rebuild_page(pager, root, kind.leaf_type(), 0, &[])?;
        Ok(Self { root, kind })
    }

    /// Reopen an existing tree at `root`.
    pub fn from_root(root: PageNo, kind: TreeKind) -> Self {
        Self { root, kind }
    }

    /// Root page number.
    pub fn root(&self) -> PageNo {
        self.root
    }

    /// Tree flavor.
    pub fn kind(&self) -> TreeKind {
        self.kind
    }

    /// Insert `key`/`value`; duplicate keys are rejected.
    pub fn insert(&mut self, pager: &mut Pager, key: &[u8], value: &[u8]) -> Result<()> {
        if !pager.in_write_txn() {
            return Err(Error::misuse("Btree::insert outside a write transaction"));
        }
        match self.insert_rec(pager, self.root, key, value, false, true)? {
            None => Ok(()),
            Some(split) => {
                let cell = build_interior_cell(self.kind, self.root, &split.max_left)?;
                let new_root = pager.alloc_page()?;
                rebuild_page(
                    pager,
                    new_root,
                    self.kind.interior_type(),
                    split.right_page,
                    &[cell],
                )?;
                self.root = new_root;
                Ok(())
            }
        }
    }

    /// Fill an empty tree from entries in strictly ascending key order,
    /// building packed leaves left to right and then each interior level,
    /// with the top node written into the existing root page (so the root
    /// does not move). This costs no descents or splits, which makes index
    /// backfill several times faster than inserting entry by entry.
    ///
    /// # Arguments
    ///
    /// * `entries` - `(key, value)` pairs in strictly ascending key order
    ///
    /// # Errors
    ///
    /// Returns a misuse error outside a write transaction, an internal error
    /// when the tree is not empty or the keys are not strictly ascending, and
    /// propagates storage errors.
    pub fn build_sorted<'a>(
        &mut self,
        pager: &mut Pager,
        entries: impl IntoIterator<Item = (&'a [u8], &'a [u8])>,
    ) -> Result<()> {
        self.try_build_sorted(pager, entries.into_iter().map(Ok))
    }

    /// [`Btree::build_sorted`] from entries that are produced as the build
    /// goes and may fail, such as a cursor over another tree: a tree of any
    /// size is copied holding one entry at a time.
    ///
    /// # Arguments
    ///
    /// * `entries` - `(key, value)` pairs in strictly ascending key order;
    ///   the first error stops the build
    ///
    /// # Errors
    ///
    /// Returns the first error `entries` yields, and the errors of
    /// [`Btree::build_sorted`].
    pub fn try_build_sorted<K: AsRef<[u8]>, V: AsRef<[u8]>>(
        &mut self,
        pager: &mut Pager,
        entries: impl IntoIterator<Item = Result<(K, V)>>,
    ) -> Result<()> {
        if !pager.in_write_txn() {
            return Err(Error::misuse(
                "Btree::build_sorted outside a write transaction",
            ));
        }
        let header = pager.page(self.root)?.header()?;
        if header.page_type != self.kind.leaf_type() || header.cell_count != 0 {
            return Err(Error::internal("bulk build into a non-empty tree"));
        }
        let capacity = pager.page_size() - PAGE_HEADER_SIZE;
        // Leaves stream out as they fill; each finished page is recorded as
        // `(page, largest key)` for the level above.
        let mut children: Vec<(PageNo, Vec<u8>)> = Vec::new();
        let mut cells: Vec<Vec<u8>> = Vec::new();
        let mut used = 0usize;
        let mut previous: Option<K> = None;
        for entry in entries {
            let (key, value) = entry?;
            if previous
                .as_ref()
                .is_some_and(|previous| previous.as_ref() >= key.as_ref())
            {
                return Err(Error::internal(
                    "bulk build keys are not strictly ascending",
                ));
            }
            let cell = build_leaf_cell(pager, self.kind, key.as_ref(), value.as_ref())?;
            previous = Some(key);
            if used + cell.len() + 2 > capacity {
                let page = pager.alloc_page()?;
                rebuild_page(pager, page, self.kind.leaf_type(), 0, &cells)?;
                children.push((page, last_key(&cells, self.kind, self.kind.leaf_type())?));
                cells.clear();
                used = 0;
            }
            used += cell.len() + 2;
            cells.push(cell);
        }
        if children.is_empty() {
            return rebuild_page(pager, self.root, self.kind.leaf_type(), 0, &cells);
        }
        if !cells.is_empty() {
            let page = pager.alloc_page()?;
            rebuild_page(pager, page, self.kind.leaf_type(), 0, &cells)?;
            children.push((page, last_key(&cells, self.kind, self.kind.leaf_type())?));
        }
        loop {
            let groups = self.interior_groups(&children, capacity);
            if groups.len() == 1 {
                let (cells, rightmost) = self.interior_cells(&children)?;
                return rebuild_page(
                    pager,
                    self.root,
                    self.kind.interior_type(),
                    rightmost,
                    &cells,
                );
            }
            let mut parents = Vec::with_capacity(groups.len());
            for group in groups {
                let members = &children[group];
                let (cells, rightmost) = self.interior_cells(members)?;
                let page = pager.alloc_page()?;
                rebuild_page(pager, page, self.kind.interior_type(), rightmost, &cells)?;
                let largest = members.last().expect("groups are non-empty").1.clone();
                parents.push((page, largest));
            }
            children = parents;
        }
    }

    /// Split a level's children into interior nodes that each fit a page
    /// and hold at least one cell (two children).
    fn interior_groups(
        &self,
        children: &[(PageNo, Vec<u8>)],
        capacity: usize,
    ) -> Vec<std::ops::Range<usize>> {
        let mut groups = Vec::new();
        let mut start = 0usize;
        let mut used = 0usize;
        // Every child but a node's last becomes a cell; the last is its
        // rightmost pointer and needs no cell. When child `index - 1` does
        // not fit as a cell, it closes the node as its rightmost child.
        for index in 1..children.len() {
            let size = interior_cell_len(self.kind, &children[index - 1].1) + 2;
            if used + size > capacity {
                groups.push(start..index);
                start = index;
                used = 0;
            } else {
                used += size;
            }
        }
        groups.push(start..children.len());
        // A lone trailing child would make an interior page without cells;
        // borrow the previous node's last child (full nodes hold at least
        // four children because keys are capped at a quarter page).
        let count = groups.len();
        if count > 1 && groups[count - 1].len() == 1 {
            groups[count - 2].end -= 1;
            groups[count - 1].start -= 1;
        }
        groups
    }

    /// Interior cells (every child but the last, keyed by its largest key)
    /// and the rightmost child of one node.
    fn interior_cells(&self, members: &[(PageNo, Vec<u8>)]) -> Result<(Vec<Vec<u8>>, PageNo)> {
        let (last, rest) = members
            .split_last()
            .ok_or_else(|| Error::internal("interior node without children"))?;
        let cells = rest
            .iter()
            .map(|(child, key)| build_interior_cell(self.kind, *child, key))
            .collect::<Result<_>>()?;
        Ok((cells, last.0))
    }

    /// Insert `key`/`value`, replacing any existing value.
    ///
    /// Replacing costs a single descent: the old cell is removed and the new
    /// one written back into the same leaf (overflow chains are freed and
    /// rewritten as needed), falling back to a split only when the new cell
    /// does not fit.
    pub fn replace(&mut self, pager: &mut Pager, key: &[u8], value: &[u8]) -> Result<()> {
        if !pager.in_write_txn() {
            return Err(Error::misuse("Btree::replace outside a write transaction"));
        }
        match self.insert_rec(pager, self.root, key, value, true, true)? {
            None => Ok(()),
            Some(split) => {
                let cell = build_interior_cell(self.kind, self.root, &split.max_left)?;
                let new_root = pager.alloc_page()?;
                rebuild_page(
                    pager,
                    new_root,
                    self.kind.interior_type(),
                    split.right_page,
                    &[cell],
                )?;
                self.root = new_root;
                Ok(())
            }
        }
    }

    fn insert_rec(
        &self,
        pager: &mut Pager,
        page_no: PageNo,
        key: &[u8],
        value: &[u8],
        replace: bool,
        right_edge: bool,
    ) -> Result<Option<Split>> {
        let (page_type, rightmost) = {
            let page = pager.page(page_no)?;
            let header = page.header()?;
            (header.page_type, header.rightmost)
        };
        if page_type == self.kind.leaf_type() {
            let (pos, duplicate) = search_cells(pager.page(page_no)?.data(), self.kind, key)?;
            if duplicate && !replace {
                return Err(Error::constraint(format!(
                    "duplicate key {}",
                    hex_preview(key)
                )));
            }
            let cell = build_leaf_cell(pager, self.kind, key, value)?;
            if duplicate {
                // A same-size cell (an update that keeps every field's
                // width) is written over the old one.
                if overwrite_cell_at(pager, page_no, self.kind, pos, &cell)? {
                    return Ok(None);
                }
                // Otherwise free the old cell and its overflow chain, then
                // reuse the freed space in the same leaf.
                remove_cell_at(pager, page_no, self.kind, pos)?;
            }
            if insert_cell_bytes(pager, page_no, self.kind, pos, &cell)? {
                return Ok(None);
            }
            if right_edge
                && let Some(max_left) = last_key_if_at_end(pager, page_no, self.kind, pos)?
            {
                // Appending past the largest key of the tree (ascending ids):
                // keep the full leaf and start the next one with the new cell,
                // like SQLite's quick balance, so append-only trees stay
                // packed and the split copies nothing.
                let right_page = pager.alloc_page()?;
                rebuild_page(pager, right_page, page_type, 0, std::slice::from_ref(&cell))?;
                return Ok(Some(Split {
                    max_left,
                    right_page,
                }));
            }
            let mut cells = read_all_cells(pager, page_no, self.kind)?;
            cells.insert(pos, cell);
            let split_at = balance_point(&cells);
            let max_left = raw_cell_key(&cells[split_at - 1], self.kind, page_type)?;
            let right_page = pager.alloc_page()?;
            rebuild_page(pager, page_no, page_type, 0, &cells[..split_at])?;
            rebuild_page(pager, right_page, page_type, 0, &cells[split_at..])?;
            return Ok(Some(Split {
                max_left,
                right_page,
            }));
        }

        let (child, is_rightmost, child_idx) = {
            let page = pager.page(page_no)?;
            let data = page.data();
            child_for(data, &PageHeader::parse(data)?, self.kind, key)?
        };
        let child_on_edge = right_edge && is_rightmost;
        let Some(split) = self.insert_rec(pager, child, key, value, replace, child_on_edge)? else {
            return Ok(None);
        };
        // Materialize the parent cells with the child update applied, then try
        // to rebuild in place. Rebuilding from a cell list keeps this simple
        // and correct even when a replacement cell changes size.
        let mut cells = read_all_cells(pager, page_no, self.kind)?;
        let (new_cell, new_rightmost) = if is_rightmost {
            let new_cell = build_interior_cell(self.kind, child, &split.max_left)?;
            cells.push(new_cell);
            (None, Some(split.right_page))
        } else {
            // The child's old divider now bounds the new right half.
            let divider = raw_cell_key(&cells[child_idx], self.kind, page_type)?;
            cells[child_idx] = build_interior_cell(self.kind, child, &split.max_left)?;
            let new_cell = build_interior_cell(self.kind, split.right_page, &divider)?;
            (Some((child_idx + 1, new_cell)), None)
        };
        let rightmost_now = new_rightmost.unwrap_or(rightmost);
        if let Some((at, cell)) = new_cell {
            cells.insert(at, cell);
        }
        if cells_fit(pager.page_size(), &cells) {
            rebuild_page(pager, page_no, page_type, rightmost_now, &cells)?;
            return Ok(None);
        }
        split_interior(pager, page_no, self.kind, &cells, rightmost_now)
    }

    /// Look up a key, returning its value.
    pub fn get(&self, pager: &mut Pager, key: &[u8]) -> Result<Option<Vec<u8>>> {
        self.get_with(pager, key, |value| Ok(value.to_vec()))
    }

    /// Look up a key and pass its value to `read`, which sees the bytes in
    /// place on the leaf page unless the value spills into overflow pages.
    /// Reading a field or two of a record this way copies nothing.
    ///
    /// # Arguments
    ///
    /// * `key` - The key to look up
    /// * `read` - Called with the value bytes when the key exists
    ///
    /// # Returns
    ///
    /// What `read` returned, or `None` when the key is absent
    ///
    /// # Errors
    ///
    /// Propagates storage and corruption errors, and errors from `read`.
    pub fn get_with<R>(
        &self,
        pager: &mut Pager,
        key: &[u8],
        read: impl FnOnce(&[u8]) -> Result<R>,
    ) -> Result<Option<R>> {
        let leaf = descend_leaf(pager, self.root, self.kind, key)?;
        self.read_in_leaf(pager, leaf, key, None, read)
    }

    /// [`Self::get_with`] for a table tree, starting from the leaf `hint`
    /// remembers when it covers `id`, and remembering the leaf it reads.
    ///
    /// # Arguments
    ///
    /// * `id` - The table key
    /// * `hint` - The caller's hint for this tree, updated by the lookup
    /// * `read` - Called with the value bytes when the key exists
    ///
    /// # Returns
    ///
    /// What `read` returned, or `None` when the key is absent
    ///
    /// # Errors
    ///
    /// Propagates storage and corruption errors, and errors from `read`.
    pub fn get_hinted<R>(
        &self,
        pager: &mut Pager,
        id: u64,
        hint: &mut LeafHint,
        read: impl FnOnce(&[u8]) -> Result<R>,
    ) -> Result<Option<R>> {
        let key = id.to_be_bytes();
        let leaf = match hint.leaf_for(self.root, pager.content_epoch(), id) {
            Some(leaf) => leaf,
            None => descend_leaf(pager, self.root, self.kind, &key)?,
        };
        self.read_in_leaf(pager, leaf, &key, Some(hint), read)
    }

    /// Look `key` up in `leaf` (the leaf a descent for it reaches), passing
    /// its value to `read`; with a `hint`, remember the leaf's key span.
    fn read_in_leaf<R>(
        &self,
        pager: &mut Pager,
        leaf: PageNo,
        key: &[u8],
        hint: Option<&mut LeafHint>,
        read: impl FnOnce(&[u8]) -> Result<R>,
    ) -> Result<Option<R>> {
        let epoch = pager.content_epoch();
        let (local, total, first) = {
            let page = pager.page(leaf)?;
            let data = page.data();
            let header = PageHeader::parse(data)?;
            if let Some(hint) = hint {
                hint.span = table_span(data, &header, self.kind)?.map(|(first, last)| LeafSpan {
                    leaf,
                    root: self.root,
                    epoch,
                    first,
                    last,
                });
            }
            let (pos, found) = search_parsed(data, &header, self.kind, key)?;
            if !found {
                return Ok(None);
            }
            match cell_value(data, self.kind, header.page_type, cell_pointer(data, pos)?)? {
                CellValue::Inline(value) => return read(value).map(Some),
                CellValue::Overflow {
                    local,
                    total,
                    first,
                } => (local.to_vec(), total, first),
            }
        };
        let value = read_overflow(pager, local, total, first)?;
        read(&value).map(Some)
    }

    /// Whether `key` exists.
    pub fn contains(&self, pager: &mut Pager, key: &[u8]) -> Result<bool> {
        Ok(self.get(pager, key)?.is_some())
    }

    /// Delete `key`; returns whether it existed. Overflow chains are freed.
    pub fn delete(&mut self, pager: &mut Pager, key: &[u8]) -> Result<bool> {
        if !pager.in_write_txn() {
            return Err(Error::misuse("Btree::delete outside a write transaction"));
        }
        let leaf = descend_leaf(pager, self.root, self.kind, key)?;
        let (pos, found) = search_cells(pager.page(leaf)?.data(), self.kind, key)?;
        if !found {
            return Ok(false);
        }
        remove_cell_at(pager, leaf, self.kind, pos)?;
        maybe_defragment(pager, leaf, self.kind)?;
        Ok(true)
    }

    /// Create a cursor positioned before the first key.
    pub fn cursor(&self) -> Cursor {
        Cursor::new(self.root, self.kind)
    }

    /// Free every page of this tree (interior, leaf and overflow pages).
    /// The tree handle is unusable afterwards.
    pub fn destroy(&self, pager: &mut Pager) -> Result<()> {
        if !pager.in_write_txn() {
            return Err(Error::misuse("Btree::destroy outside a write transaction"));
        }
        let mut stack = vec![self.root];
        while let Some(page_no) = stack.pop() {
            let (page_type, cell_count, rightmost) = {
                let page = pager.page(page_no)?;
                let header = PageHeader::parse(page.data())?;
                (header.page_type, header.cell_count, header.rightmost)
            };
            if page_type == self.kind.interior_type() {
                let children = {
                    let page = pager.page(page_no)?;
                    let data = page.data();
                    let mut children = Vec::with_capacity(cell_count as usize + 1);
                    for idx in 0..cell_count as usize {
                        children.push(cell_child(data, cell_pointer(data, idx)?)?);
                    }
                    children
                };
                stack.extend(children);
                if rightmost != 0 {
                    stack.push(rightmost);
                }
            } else if page_type == self.kind.leaf_type() {
                let cells = {
                    let page = pager.page(page_no)?;
                    let data = page.data();
                    let mut cells = Vec::with_capacity(cell_count as usize);
                    for idx in 0..cell_count as usize {
                        cells.push(cell_pointer(data, idx)?);
                    }
                    cells
                };
                // Overflow chains are read through the page, so they must be
                // freed before the page joins the freelist.
                for ptr in cells {
                    free_cell_overflow(pager, page_no, self.kind, ptr)?;
                }
            } else {
                return Err(Error::corrupt(format!(
                    "tree page {page_no} has unexpected type {page_type:?}"
                )));
            }
            pager.free_page(page_no)?;
        }
        Ok(())
    }

    /// Walk the whole tree validating structure, ordering, dividers and
    /// overflow chains.
    ///
    /// # Errors
    ///
    /// Returns a `Corrupt` error describing the first violation found.
    pub fn integrity_check(&self, pager: &mut Pager) -> Result<CheckStats> {
        self.integrity_check_into(pager, &mut HashSet::new())
    }

    /// [`Self::integrity_check`] that records every page the tree owns
    /// (interior, leaf and overflow) in `owned`.
    ///
    /// Sharing one set between several trees makes a page claimed by two
    /// trees an error, which is how page ownership is verified file-wide.
    ///
    /// # Errors
    ///
    /// Returns a `Corrupt` error describing the first violation found,
    /// including a page that `owned` already contains.
    pub fn integrity_check_into(
        &self,
        pager: &mut Pager,
        owned: &mut HashSet<PageNo>,
    ) -> Result<CheckStats> {
        let mut stats = CheckStats::default();
        let bounds = check_node(pager, self.root, self.kind, 0, owned, &mut stats)?;
        stats.root_min = bounds.0;
        stats.root_max = bounds.1;
        Ok(stats)
    }
}

/// Statistics returned by [`Btree::integrity_check`].
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct CheckStats {
    /// Number of B+tree pages reachable from the root.
    pub pages: u64,
    /// Number of overflow pages referenced by leaf cells.
    pub overflow_pages: u64,
    /// Number of leaf cells.
    pub keys: u64,
    /// Tree height (leaf level = 0).
    pub height: u32,
    /// Smallest key in the tree, if any.
    pub root_min: Option<Vec<u8>>,
    /// Largest key in the tree, if any.
    pub root_max: Option<Vec<u8>>,
}

fn hex_preview(key: &[u8]) -> String {
    let shown = key.len().min(16);
    let mut out = String::with_capacity(shown * 2);
    for byte in &key[..shown] {
        out.push_str(&format!("{byte:02x}"));
    }
    if key.len() > shown {
        out.push_str("..");
    }
    out
}

/// Split an interior page in place, returning the propagated split.
///
/// Left keeps cells `[0..m)`, with the child of cell `m` as rightmost. Right
/// gets cells `[m+1..)` and the page's rightmost child. The propagated upper
/// bound is the divider of cell `m`.
fn split_interior(
    pager: &mut Pager,
    page_no: PageNo,
    kind: TreeKind,
    cells: &[Vec<u8>],
    rightmost: PageNo,
) -> Result<Option<Split>> {
    let n = cells.len();
    if n < 2 {
        return Err(Error::internal("interior split with fewer than two cells"));
    }
    let m = n / 2;
    let max_left = raw_cell_key(&cells[m], kind, kind.interior_type())?;
    let left_rightmost = cell_child(&cells[m], 0)?;
    let right_page = pager.alloc_page()?;
    rebuild_page(
        pager,
        page_no,
        kind.interior_type(),
        left_rightmost,
        &cells[..m],
    )?;
    rebuild_page(
        pager,
        right_page,
        kind.interior_type(),
        rightmost,
        &cells[m + 1..],
    )?;
    Ok(Some(Split {
        max_left,
        right_page,
    }))
}

/// Whether a cell list fits on one page.
fn cells_fit(page_size: usize, cells: &[Vec<u8>]) -> bool {
    let content: usize = cells.iter().map(|cell| cell.len()).sum();
    crate::pager::header::PAGE_HEADER_SIZE + 2 * cells.len() + content <= page_size
}

/// Choose how many cells stay in the left page (byte-balanced).
fn balance_point(cells: &[Vec<u8>]) -> usize {
    let total: usize = cells.iter().map(|cell| cell.len()).sum();
    let mut accumulated = 0usize;
    for (idx, cell) in cells.iter().enumerate() {
        accumulated += cell.len();
        if accumulated * 2 >= total {
            return (idx + 1).min(cells.len().saturating_sub(1)).max(1);
        }
    }
    1
}

/// Binary search of a page's cells (leaf keys or interior dividers): the
/// index of the first cell whose key is `>= key`, and whether that key
/// equals `key`.
fn search_cells(data: &[u8], kind: TreeKind, key: &[u8]) -> Result<(usize, bool)> {
    search_parsed(data, &PageHeader::parse(data)?, kind, key)
}

/// [`search_cells`] on a page whose header the caller already parsed.
fn search_parsed(
    data: &[u8],
    header: &PageHeader,
    kind: TreeKind,
    key: &[u8],
) -> Result<(usize, bool)> {
    let count = header.cell_count as usize;
    let page_type = header.page_type;
    if let (TreeKind::Table, Ok(target)) = (kind, <[u8; 8]>::try_from(key)) {
        // Table keys are 8-byte big-endian ids: one integer comparison each
        // instead of a byte-string comparison.
        let target = u64::from_be_bytes(target);
        let offset = match page_type {
            PageType::TableLeaf => 0,
            // An interior cell starts with its child page number.
            PageType::TableInterior => 4,
            other => {
                return Err(Error::corrupt(format!("table search on a {other:?} page")));
            }
        };
        let id_at = |index: usize| -> Result<u64> {
            let start = cell_pointer(data, index)? + offset;
            data.get(start..start + 8)
                .and_then(|bytes| <[u8; 8]>::try_from(bytes).ok())
                .map(u64::from_be_bytes)
                .ok_or_else(|| Error::corrupt("table key out of page bounds"))
        };
        let index = lower_bound(count, |index| Ok(id_at(index)? < target))?;
        let found = index < count && id_at(index)? == target;
        return Ok((index, found));
    }
    let key_of = |index: usize| key_at(data, kind, page_type, cell_pointer(data, index)?);
    let index = lower_bound(count, |index| Ok(key_of(index)? < key))?;
    let found = index < count && key_of(index)? == key;
    Ok((index, found))
}

/// The last key of a non-empty page when `pos` is past its last cell.
fn last_key_if_at_end(
    pager: &mut Pager,
    page_no: PageNo,
    kind: TreeKind,
    pos: usize,
) -> Result<Option<Vec<u8>>> {
    let page = pager.page(page_no)?;
    let data = page.data();
    let count = PageHeader::parse(data)?.cell_count as usize;
    if count == 0 || pos != count {
        return Ok(None);
    }
    Ok(Some(
        cell_key(data, kind, cell_pointer(data, count - 1)?)?.to_vec(),
    ))
}

/// The first and last ids of a non-empty table leaf.
fn table_span(data: &[u8], header: &PageHeader, kind: TreeKind) -> Result<Option<(u64, u64)>> {
    let count = header.cell_count as usize;
    if kind != TreeKind::Table || header.page_type != PageType::TableLeaf || count == 0 {
        return Ok(None);
    }
    let id_at = |index: usize| -> Result<u64> {
        let key = key_at(data, kind, header.page_type, cell_pointer(data, index)?)?;
        <[u8; 8]>::try_from(key)
            .map(u64::from_be_bytes)
            .map_err(|_| Error::corrupt("table key is not eight bytes"))
    };
    Ok(Some((id_at(0)?, id_at(count - 1)?)))
}

/// The first index in `0..count` for which `before` is false, for a
/// predicate that holds on a prefix of the range.
fn lower_bound(count: usize, mut before: impl FnMut(usize) -> Result<bool>) -> Result<usize> {
    let (mut lo, mut hi) = (0usize, count);
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        if before(mid)? {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    Ok(lo)
}

/// Descend to the leaf that would contain `key`, reading each page once.
fn descend_leaf(pager: &mut Pager, root: PageNo, kind: TreeKind, key: &[u8]) -> Result<PageNo> {
    let mut page_no = root;
    loop {
        let page = pager.page(page_no)?;
        let data = page.data();
        let header = PageHeader::parse(data)?;
        if header.page_type == kind.leaf_type() {
            return Ok(page_no);
        }
        if header.page_type != kind.interior_type() {
            return Err(Error::corrupt(format!(
                "expected interior page, found {:?} at page {page_no}",
                header.page_type
            )));
        }
        page_no = child_for(data, &header, kind, key)?.0;
    }
}

/// Size of an interior cell for `key` (see `build_interior_cell`): child
/// page number, plus a length prefix for index keys.
fn interior_cell_len(kind: TreeKind, key: &[u8]) -> usize {
    match kind {
        TreeKind::Table => 4 + key.len(),
        TreeKind::Index => 6 + key.len(),
    }
}

/// Largest key among a finished page's cells.
fn last_key(cells: &[Vec<u8>], kind: TreeKind, page_type: PageType) -> Result<Vec<u8>> {
    let last = cells
        .last()
        .ok_or_else(|| Error::internal("empty page in bulk build"))?;
    raw_cell_key(last, kind, page_type)
}

/// The child of an interior page to descend into for `key`:
/// `(child, is_rightmost, cell_index)`.
fn child_for(
    data: &[u8],
    header: &PageHeader,
    kind: TreeKind,
    key: &[u8],
) -> Result<(PageNo, bool, usize)> {
    let (index, _) = search_parsed(data, header, kind, key)?;
    if index < header.cell_count as usize {
        Ok((cell_child(data, cell_pointer(data, index)?)?, false, index))
    } else {
        Ok((header.rightmost, true, index))
    }
}

fn maybe_defragment(pager: &mut Pager, page_no: PageNo, kind: TreeKind) -> Result<()> {
    let (fragmented, page_size) = {
        let page = pager.page(page_no)?;
        let header = page.header()?;
        (header.fragmented_free as usize, pager.page_size())
    };
    if fragmented > page_size / 8 {
        page::defragment(pager, page_no, kind)?;
    }
    Ok(())
}

/// A recursive integrity-check result: `(min key, max key)` of the subtree.
type KeyBounds = (Option<Vec<u8>>, Option<Vec<u8>>);

fn check_node(
    pager: &mut Pager,
    page_no: PageNo,
    kind: TreeKind,
    depth: u32,
    visited: &mut HashSet<PageNo>,
    stats: &mut CheckStats,
) -> Result<KeyBounds> {
    if !visited.insert(page_no) {
        return Err(Error::corrupt(format!(
            "page {page_no} reachable more than once (cycle or shared child)"
        )));
    }
    stats.pages += 1;
    let page_size = pager.page_size();
    let page = pager.page(page_no)?;
    let data = page.data();
    let header = PageHeader::parse(data)?;
    if header.page_no != page_no {
        return Err(Error::corrupt(format!(
            "page {page_no} header claims page {}",
            header.page_no
        )));
    }
    let content_start = page::content_start_offset(header.content_start, page_size);
    let count = header.cell_count as usize;
    let pointer_end = crate::pager::header::PAGE_HEADER_SIZE + 2 * count;
    if content_start < pointer_end || content_start > page_size {
        return Err(Error::corrupt(format!(
            "page {page_no}: content start {content_start} outside cell area"
        )));
    }
    // Cell ranges: in bounds and non-overlapping.
    let mut ranges = Vec::with_capacity(count);
    for idx in 0..count {
        let ptr = cell_pointer(data, idx)?;
        let size = cell_size(data, kind, ptr)?;
        if ptr < content_start || ptr + size > page_size {
            return Err(Error::corrupt(format!(
                "page {page_no}: cell {idx} outside content area"
            )));
        }
        ranges.push((ptr, ptr + size));
    }
    let mut sorted = ranges.clone();
    sorted.sort_unstable();
    for pair in sorted.windows(2) {
        if pair[0].1 > pair[1].0 {
            return Err(Error::corrupt(format!("page {page_no}: overlapping cells")));
        }
    }

    match header.page_type {
        t if t == kind.leaf_type() => {
            let mut min = None;
            let mut max: Option<Vec<u8>> = None;
            let mut chains = Vec::new();
            for idx in 0..count {
                let ptr = cell_pointer(data, idx)?;
                let key = cell_key(data, kind, ptr)?.to_vec();
                if let Some(prev) = &max
                    && key.as_slice() <= prev.as_slice()
                {
                    return Err(Error::corrupt(format!(
                        "page {page_no}: keys out of order at cell {idx}"
                    )));
                }
                if min.is_none() {
                    min = Some(key.clone());
                }
                max = Some(key);
                stats.keys += 1;
                if let Some(chain) = cell_overflow(data, kind, ptr)? {
                    chains.push(chain);
                }
            }
            stats.height = stats.height.max(depth);
            for (first, remote) in chains {
                check_overflow_chain(pager, page_no, first, remote, visited, stats)?;
            }
            Ok((min, max))
        }
        t if t == kind.interior_type() => {
            if count == 0 && header.rightmost == 0 {
                return Err(Error::corrupt(format!(
                    "page {page_no}: empty interior page"
                )));
            }
            let mut prev_divider: Option<Vec<u8>> = None;
            let mut min: Option<Vec<u8>> = None;
            let mut max: Option<Vec<u8>> = None;
            let mut dividers: Vec<Vec<u8>> = Vec::with_capacity(count);
            let mut children: Vec<PageNo> = Vec::with_capacity(count + 1);
            for idx in 0..count {
                let ptr = cell_pointer(data, idx)?;
                let divider = cell_key(data, kind, ptr)?.to_vec();
                if let Some(prev) = &prev_divider
                    && divider.as_slice() <= prev.as_slice()
                {
                    return Err(Error::corrupt(format!(
                        "page {page_no}: dividers out of order at cell {idx}"
                    )));
                }
                prev_divider = Some(divider.clone());
                dividers.push(divider);
                children.push(cell_child(data, ptr)?);
            }
            if header.rightmost == 0 {
                return Err(Error::corrupt(format!(
                    "page {page_no}: interior page without rightmost child"
                )));
            }
            children.push(header.rightmost);
            for (idx, child) in children.iter().enumerate() {
                let (child_min, child_max) =
                    check_node(pager, *child, kind, depth + 1, visited, stats)?;
                if let Some(child_max) = &child_max
                    && idx < dividers.len()
                    && child_max.as_slice() > dividers[idx].as_slice()
                {
                    return Err(Error::corrupt(format!(
                        "page {page_no}: child {child} exceeds divider"
                    )));
                }
                if let Some(child_min) = &child_min {
                    if idx > 0 && child_min.as_slice() <= dividers[idx - 1].as_slice() {
                        return Err(Error::corrupt(format!(
                            "page {page_no}: child {child} below previous divider"
                        )));
                    }
                    if min.is_none() {
                        min = Some(child_min.clone());
                    }
                }
                if let Some(child_max) = child_max {
                    max = Some(child_max);
                }
            }
            stats.height = stats.height.max(depth);
            Ok((min, max))
        }
        other => Err(Error::corrupt(format!(
            "page {page_no}: unexpected page type {other:?} in B+tree"
        ))),
    }
}

/// Verify an overflow chain holds exactly the pages needed for `remote`
/// bytes, each typed as overflow and owned by nothing else.
fn check_overflow_chain(
    pager: &mut Pager,
    leaf: PageNo,
    first: PageNo,
    remote: usize,
    visited: &mut HashSet<PageNo>,
    stats: &mut CheckStats,
) -> Result<()> {
    let capacity = pager.page_size() - OVERFLOW_OVERHEAD;
    let expected = remote.div_ceil(capacity);
    let mut page_no = first;
    for _ in 0..expected {
        if page_no == 0 {
            return Err(Error::corrupt(format!(
                "page {leaf}: overflow chain ends before its {remote} bytes"
            )));
        }
        if !visited.insert(page_no) {
            return Err(Error::corrupt(format!(
                "overflow page {page_no} reachable more than once"
            )));
        }
        let page = pager.page(page_no)?;
        let data = page.data();
        if PageHeader::parse(data)?.page_type != PageType::Overflow {
            return Err(Error::corrupt(format!(
                "page {leaf}: overflow chain reaches non-overflow page {page_no}"
            )));
        }
        stats.overflow_pages += 1;
        page_no = read_u32(data, crate::pager::PAGE_HEADER_SIZE)?;
    }
    if page_no != 0 {
        return Err(Error::corrupt(format!(
            "page {leaf}: overflow chain continues past its {remote} bytes"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vfs::mem::MemVfs;
    use proptest::prelude::*;
    use std::collections::BTreeMap;
    use std::sync::Arc;

    fn test_pager() -> Pager {
        Pager::create(
            Arc::new(MemVfs::new()),
            std::path::Path::new("btree.db"),
            4096,
        )
        .expect("pager")
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(32))]

        /// A bulk-built tree checks clean, scans back its input in order,
        /// answers seeks, and keeps working under ordinary inserts.
        #[test]
        fn bulk_build_matches_its_sorted_input(
            keys in proptest::collection::btree_set(
                proptest::collection::vec(any::<u8>(), 1..=1019), 0..1500),
            later in proptest::collection::btree_set(
                proptest::collection::vec(any::<u8>(), 1..40), 0..50),
        ) {
            let mut pager = test_pager();
            pager.begin_write().expect("begin");
            let mut tree = Btree::create(&mut pager, TreeKind::Index).expect("create");
            tree.build_sorted(&mut pager, keys.iter().map(|key| (key.as_slice(), &[][..])))
                .expect("build");
            tree.integrity_check(&mut pager).expect("clean after build");
            let mut cursor = tree.cursor();
            let mut scanned = Vec::new();
            let mut ok = cursor.first(&mut pager).expect("first");
            while ok {
                scanned.push(cursor.key().to_vec());
                ok = cursor.next(&mut pager).expect("next");
            }
            let expected: Vec<Vec<u8>> = keys.iter().cloned().collect();
            prop_assert_eq!(&scanned, &expected);
            for key in keys.iter().step_by(97) {
                prop_assert!(tree.contains(&mut pager, key).expect("contains"));
            }
            for key in &later {
                if !keys.contains(key) {
                    tree.insert(&mut pager, key, &[]).expect("insert");
                }
            }
            tree.integrity_check(&mut pager).expect("clean after inserts");
            pager.commit().expect("commit");
        }
    }

    #[test]
    fn bulk_build_rejects_unsorted_keys_and_non_empty_trees() {
        let mut pager = test_pager();
        pager.begin_write().expect("begin");
        let mut tree = Btree::create(&mut pager, TreeKind::Index).expect("create");
        let unsorted: [(&[u8], &[u8]); 2] = [(b"b", b""), (b"a", b"")];
        assert!(tree.build_sorted(&mut pager, unsorted).is_err());
        let mut filled = Btree::create(&mut pager, TreeKind::Index).expect("create");
        filled.insert(&mut pager, b"a", &[]).expect("insert");
        let one: [(&[u8], &[u8]); 1] = [(b"z", b"")];
        assert!(filled.build_sorted(&mut pager, one).is_err());
    }

    #[test]
    fn table_tree_crud_roundtrip() {
        let mut pager = test_pager();
        pager.begin_write().expect("begin");
        let mut tree = Btree::create(&mut pager, TreeKind::Table).expect("create");
        for key in 0..100u64 {
            tree.insert(&mut pager, &key.to_be_bytes(), format!("v{key}").as_bytes())
                .expect("insert");
        }
        for key in 0..100u64 {
            let value = tree.get(&mut pager, &key.to_be_bytes()).expect("get");
            assert_eq!(value, Some(format!("v{key}").into_bytes()));
        }
        for key in (0..100u64).step_by(3) {
            assert!(tree.delete(&mut pager, &key.to_be_bytes()).expect("delete"));
        }
        for key in (0..100u64).step_by(3) {
            assert_eq!(tree.get(&mut pager, &key.to_be_bytes()).expect("get"), None);
        }
        for key in (1..100u64).step_by(3) {
            assert!(
                tree.contains(&mut pager, &key.to_be_bytes())
                    .expect("contains")
            );
        }
        let stats = tree.integrity_check(&mut pager).expect("integrity");
        assert_eq!(stats.keys, 66);
        pager.commit().expect("commit");
    }

    #[test]
    fn duplicate_insert_is_rejected() {
        let mut pager = test_pager();
        pager.begin_write().expect("begin");
        let mut tree = Btree::create(&mut pager, TreeKind::Table).expect("create");
        tree.insert(&mut pager, &1u64.to_be_bytes(), b"a")
            .expect("insert");
        let err = tree
            .insert(&mut pager, &1u64.to_be_bytes(), b"b")
            .expect_err("duplicate");
        assert_eq!(err.code(), crate::error::ErrorCode::Constraint);
        pager.commit().expect("commit");
    }

    #[test]
    fn sequential_inserts_split_and_scan_in_order() {
        let mut pager = test_pager();
        pager.begin_write().expect("begin");
        let mut tree = Btree::create(&mut pager, TreeKind::Table).expect("create");
        const N: u64 = 3000;
        for key in 0..N {
            tree.insert(&mut pager, &key.to_be_bytes(), &(key as u32).to_le_bytes())
                .expect("insert");
        }
        let stats = tree.integrity_check(&mut pager).expect("integrity");
        assert_eq!(stats.keys, N);
        assert!(stats.height >= 1, "expected at least two levels");
        let mut cursor = tree.cursor();
        let mut count = 0u64;
        let mut ok = cursor.first(&mut pager).expect("first");
        while ok {
            let key = u64::from_be_bytes(cursor.key().try_into().expect("key"));
            assert_eq!(key, count);
            count += 1;
            ok = cursor.next(&mut pager).expect("next");
        }
        assert_eq!(count, N);
        // Reverse scan.
        let mut ok = cursor.last(&mut pager).expect("last");
        let mut expected = N;
        while ok {
            expected -= 1;
            let key = u64::from_be_bytes(cursor.key().try_into().expect("key"));
            assert_eq!(key, expected);
            ok = cursor.prev(&mut pager).expect("prev");
        }
        assert_eq!(expected, 0);
        pager.commit().expect("commit");
    }

    #[test]
    fn descending_inserts_are_valid_too() {
        let mut pager = test_pager();
        pager.begin_write().expect("begin");
        let mut tree = Btree::create(&mut pager, TreeKind::Table).expect("create");
        for key in (0..1500u64).rev() {
            tree.insert(&mut pager, &key.to_be_bytes(), b"x")
                .expect("insert");
        }
        let stats = tree.integrity_check(&mut pager).expect("integrity");
        assert_eq!(stats.keys, 1500);
        pager.commit().expect("commit");
    }

    #[test]
    fn cursor_seek_ge_and_le() {
        let mut pager = test_pager();
        pager.begin_write().expect("begin");
        let mut tree = Btree::create(&mut pager, TreeKind::Table).expect("create");
        for key in [10u64, 20, 30, 40, 50] {
            tree.insert(&mut pager, &key.to_be_bytes(), b"v")
                .expect("insert");
        }
        let mut cursor = tree.cursor();
        assert!(
            cursor
                .seek_ge(&mut pager, &25u64.to_be_bytes())
                .expect("seek")
        );
        assert_eq!(
            u64::from_be_bytes(cursor.key().try_into().expect("key")),
            30
        );
        assert!(
            cursor
                .seek_le(&mut pager, &25u64.to_be_bytes())
                .expect("seek")
        );
        assert_eq!(
            u64::from_be_bytes(cursor.key().try_into().expect("key")),
            20
        );
        assert!(
            !cursor
                .seek_ge(&mut pager, &51u64.to_be_bytes())
                .expect("seek")
        );
        assert!(
            !cursor
                .seek_le(&mut pager, &9u64.to_be_bytes())
                .expect("seek")
        );
        assert!(
            cursor
                .seek_le(&mut pager, &10u64.to_be_bytes())
                .expect("seek")
        );
        assert_eq!(
            u64::from_be_bytes(cursor.key().try_into().expect("key")),
            10
        );
        pager.commit().expect("commit");
    }

    #[test]
    fn overflow_values_roundtrip_and_free() {
        let mut pager = test_pager();
        pager.begin_write().expect("begin");
        let mut tree = Btree::create(&mut pager, TreeKind::Table).expect("create");
        let big = vec![0xA5u8; 30_000];
        tree.insert(&mut pager, &1u64.to_be_bytes(), &big)
            .expect("insert");
        tree.insert(&mut pager, &2u64.to_be_bytes(), b"small")
            .expect("insert");
        assert_eq!(
            tree.get(&mut pager, &1u64.to_be_bytes()).expect("get"),
            Some(big)
        );
        let pages_with_big = pager.header().page_count;
        tree.delete(&mut pager, &1u64.to_be_bytes())
            .expect("delete");
        tree.insert(&mut pager, &3u64.to_be_bytes(), b"small")
            .expect("insert");
        let pages_after = pager.header().page_count;
        assert!(
            pages_after <= pages_with_big,
            "overflow pages should be reused ({pages_after} > {pages_with_big})"
        );
        pager.commit().expect("commit");
    }

    #[test]
    fn destroy_frees_every_page_and_overflow() {
        let mut pager = test_pager();
        pager.begin_write().expect("begin");
        let mut tree = Btree::create(&mut pager, TreeKind::Index).expect("create");
        // Enough keys for interior pages and a value that overflows.
        for i in 0..200u32 {
            let key = format!("key{i:04}");
            tree.insert(&mut pager, key.as_bytes(), &[])
                .expect("insert");
        }
        let big = vec![7u8; 20_000];
        tree.insert(&mut pager, b"overflow", &big)
            .expect("insert big");
        let pages = pager.header().page_count;
        let before_free = pager.header().freelist_count;
        tree.destroy(&mut pager).expect("destroy");
        let freed = pager.header().freelist_count - before_free;
        assert!(
            freed >= 3,
            "expected interior, leaf and overflow pages, freed {freed}"
        );
        // Every freed page is reusable without growing the file.
        for _ in 0..freed {
            pager.alloc_page().expect("alloc");
        }
        assert_eq!(pager.header().page_count, pages);
        pager.commit().expect("commit");
    }

    #[test]
    fn index_tree_with_variable_keys() {
        let mut pager = test_pager();
        pager.begin_write().expect("begin");
        let mut tree = Btree::create(&mut pager, TreeKind::Index).expect("create");
        let mut model: BTreeMap<Vec<u8>, Vec<u8>> = BTreeMap::new();
        for i in 0..500u32 {
            let mut key = b"prefix/".to_vec();
            key.extend_from_slice(&i.to_be_bytes());
            let value = vec![i as u8; (i % 7) as usize];
            tree.insert(&mut pager, &key, &value).expect("insert");
            model.insert(key, value);
        }
        for (key, value) in &model {
            assert_eq!(tree.get(&mut pager, key).expect("get"), Some(value.clone()));
        }
        let mut cursor = tree.cursor();
        let mut seen = 0usize;
        let mut ok = cursor.first(&mut pager).expect("first");
        while ok {
            assert_eq!(cursor.value(&mut pager).expect("value").len(), seen % 7);
            seen += 1;
            ok = cursor.next(&mut pager).expect("next");
        }
        assert_eq!(seen, model.len());
        tree.integrity_check(&mut pager).expect("integrity");
        pager.commit().expect("commit");
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(48))]

        #[test]
        fn table_tree_matches_btreemap(
            ops in prop::collection::vec(
                (0u8..3, any::<u64>(), prop::collection::vec(any::<u8>(), 0..48)),
                1..400,
            ),
        ) {
            let mut pager = test_pager();
            pager.begin_write().expect("begin");
            let mut tree = Btree::create(&mut pager, TreeKind::Table).expect("create");
            let mut model: BTreeMap<u64, Vec<u8>> = BTreeMap::new();
            for (op, key, value) in ops {
                let key_bytes = key.to_be_bytes();
                match op % 3 {
                    0 => {
                        let result = tree.insert(&mut pager, &key_bytes, &value);
                        if let std::collections::btree_map::Entry::Vacant(entry) = model.entry(key) {
                            result.expect("insert");
                            entry.insert(value);
                        } else {
                            prop_assert!(result.is_err());
                        }
                    }
                    1 => {
                        let deleted = tree.delete(&mut pager, &key_bytes).expect("delete");
                        prop_assert_eq!(deleted, model.remove(&key).is_some());
                    }
                    _ => {
                        let got = tree.get(&mut pager, &key_bytes).expect("get");
                        prop_assert_eq!(got, model.get(&key).cloned());
                    }
                }
            }
            let mut cursor = tree.cursor();
            let mut found = Vec::new();
            let mut ok = cursor.first(&mut pager).expect("first");
            while ok {
                let key = u64::from_be_bytes(cursor.key().try_into().expect("key len"));
                let value = cursor.value(&mut pager).expect("value");
                found.push((key, value));
                ok = cursor.next(&mut pager).expect("next");
            }
            prop_assert_eq!(found, model.into_iter().collect::<Vec<_>>());
            let stats = tree.integrity_check(&mut pager).expect("integrity");
            prop_assert_eq!(stats.keys, cursor_count(&mut pager, &tree));
            pager.commit().expect("commit");
        }

        #[test]
        fn index_tree_matches_btreemap(
            ops in prop::collection::vec(
                (0u8..3, prop::collection::vec(any::<u8>(), 1..12), prop::collection::vec(any::<u8>(), 0..24)),
                1..300,
            ),
        ) {
            let mut pager = test_pager();
            pager.begin_write().expect("begin");
            let mut tree = Btree::create(&mut pager, TreeKind::Index).expect("create");
            let mut model: BTreeMap<Vec<u8>, Vec<u8>> = BTreeMap::new();
            for (op, key, value) in ops {
                match op % 3 {
                    0 => {
                        let result = tree.insert(&mut pager, &key, &value);
                        if let std::collections::btree_map::Entry::Vacant(entry) = model.entry(key) {
                            result.expect("insert");
                            entry.insert(value);
                        } else {
                            prop_assert!(result.is_err());
                        }
                    }
                    1 => {
                        let deleted = tree.delete(&mut pager, &key).expect("delete");
                        prop_assert_eq!(deleted, model.remove(&key).is_some());
                    }
                    _ => {
                        let got = tree.get(&mut pager, &key).expect("get");
                        prop_assert_eq!(got, model.get(&key).cloned());
                    }
                }
            }
            let mut cursor = tree.cursor();
            let mut found = Vec::new();
            let mut ok = cursor.first(&mut pager).expect("first");
            while ok {
                found.push((cursor.key().to_vec(), cursor.value(&mut pager).expect("value")));
                ok = cursor.next(&mut pager).expect("next");
            }
            prop_assert_eq!(found, model.into_iter().collect::<Vec<_>>());
            tree.integrity_check(&mut pager).expect("integrity");
            pager.commit().expect("commit");
        }
    }

    fn cursor_count(pager: &mut Pager, tree: &Btree) -> u64 {
        let mut cursor = tree.cursor();
        let mut count = 0u64;
        let mut ok = cursor.first(pager).expect("first");
        while ok {
            count += 1;
            ok = cursor.next(pager).expect("next");
        }
        count
    }
    #[test]
    fn replace_overwrites_and_inserts() {
        let mut pager = test_pager();
        pager.begin_write().expect("begin");
        let mut tree = Btree::create(&mut pager, TreeKind::Table).expect("create");
        tree.insert(&mut pager, &1u64.to_be_bytes(), b"one")
            .expect("insert");
        tree.insert(&mut pager, &2u64.to_be_bytes(), b"two")
            .expect("insert");
        // Replace an existing key with a longer value.
        tree.replace(&mut pager, &1u64.to_be_bytes(), b"one-longer")
            .expect("replace");
        assert_eq!(
            tree.get(&mut pager, &1u64.to_be_bytes()).expect("get"),
            Some(b"one-longer".to_vec())
        );
        // Replace with an overflowing value and back again.
        let big = vec![0x5A; 30_000];
        tree.replace(&mut pager, &1u64.to_be_bytes(), &big)
            .expect("replace big");
        assert_eq!(
            tree.get(&mut pager, &1u64.to_be_bytes()).expect("get"),
            Some(big)
        );
        tree.replace(&mut pager, &1u64.to_be_bytes(), b"small")
            .expect("replace small");
        assert_eq!(
            tree.get(&mut pager, &1u64.to_be_bytes()).expect("get"),
            Some(b"small".to_vec())
        );
        // Replace a missing key inserts it.
        tree.replace(&mut pager, &3u64.to_be_bytes(), b"three")
            .expect("replace missing");
        assert_eq!(
            tree.get(&mut pager, &3u64.to_be_bytes()).expect("get"),
            Some(b"three".to_vec())
        );
        // Other keys are untouched and the tree stays valid.
        assert_eq!(
            tree.get(&mut pager, &2u64.to_be_bytes()).expect("get"),
            Some(b"two".to_vec())
        );
        let stats = tree.integrity_check(&mut pager).expect("integrity");
        assert_eq!(stats.keys, 3);
        pager.commit().expect("commit");
    }

    #[test]
    fn replace_works_across_splits() {
        let mut pager = test_pager();
        pager.begin_write().expect("begin");
        let mut tree = Btree::create(&mut pager, TreeKind::Table).expect("create");
        for key in 0..3000u64 {
            tree.insert(&mut pager, &key.to_be_bytes(), b"x")
                .expect("insert");
        }
        // Rewrite every key with a differently sized value, exercising leaves
        // and interior routing.
        for key in (0..3000u64).step_by(2) {
            let value = vec![key as u8; 1 + (key as usize % 64)];
            tree.replace(&mut pager, &key.to_be_bytes(), &value)
                .expect("replace");
        }
        for key in 0..3000u64 {
            let expected: Vec<u8> = if key % 2 == 0 {
                vec![key as u8; 1 + (key as usize % 64)]
            } else {
                b"x".to_vec()
            };
            assert_eq!(
                tree.get(&mut pager, &key.to_be_bytes()).expect("get"),
                Some(expected)
            );
        }
        tree.integrity_check(&mut pager).expect("integrity");
        pager.commit().expect("commit");
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(24))]

        #[test]
        fn replace_matches_btreemap(
            ops in prop::collection::vec(
                (0u8..3, any::<u64>(), prop::collection::vec(any::<u8>(), 0..64)),
                1..300,
            ),
        ) {
            let mut pager = test_pager();
            pager.begin_write().expect("begin");
            let mut tree = Btree::create(&mut pager, TreeKind::Table).expect("create");
            let mut model: BTreeMap<u64, Vec<u8>> = BTreeMap::new();
            for (op, key, value) in ops {
                let key_bytes = key.to_be_bytes();
                match op % 3 {
                    0 => {
                        let result = tree.insert(&mut pager, &key_bytes, &value);
                        if let std::collections::btree_map::Entry::Vacant(entry) =
                            model.entry(key)
                        {
                            result.expect("insert");
                            entry.insert(value);
                        } else {
                            prop_assert!(result.is_err());
                        }
                    }
                    1 => {
                        let deleted = tree.delete(&mut pager, &key_bytes).expect("delete");
                        prop_assert_eq!(deleted, model.remove(&key).is_some());
                    }
                    _ => {
                        tree.replace(&mut pager, &key_bytes, &value).expect("replace");
                        model.insert(key, value);
                    }
                }
            }
            let mut cursor = tree.cursor();
            let mut found = Vec::new();
            let mut ok = cursor.first(&mut pager).expect("first");
            while ok {
                found.push((
                    u64::from_be_bytes(cursor.key().try_into().expect("key")),
                    cursor.value(&mut pager).expect("value"),
                ));
                ok = cursor.next(&mut pager).expect("next");
            }
            prop_assert_eq!(found, model.into_iter().collect::<Vec<_>>());
            tree.integrity_check(&mut pager).expect("integrity");
            pager.commit().expect("commit");
        }
    }

    /// A table tree of `count` keys with 100-byte values: many leaves.
    fn hinted_model(pager: &mut Pager, count: u64) -> (Btree, BTreeMap<u64, Vec<u8>>) {
        let mut tree = Btree::create(pager, TreeKind::Table).expect("create");
        let mut model = BTreeMap::new();
        for id in (0..count).map(|index| index * 3) {
            let value = vec![(id % 251) as u8; 100];
            tree.insert(pager, &id.to_be_bytes(), &value)
                .expect("insert");
            model.insert(id, value);
        }
        (tree, model)
    }

    /// Every hinted lookup over `ids` answers what the model holds.
    fn assert_hinted_reads(
        pager: &mut Pager,
        tree: &Btree,
        hint: &mut LeafHint,
        model: &BTreeMap<u64, Vec<u8>>,
        ids: impl Iterator<Item = u64>,
    ) {
        for id in ids {
            let found = tree
                .get_hinted(pager, id, hint, |bytes| Ok(bytes.to_vec()))
                .expect("hinted get");
            assert_eq!(found.as_ref(), model.get(&id), "id {id}");
        }
    }

    #[test]
    fn hinted_lookups_follow_writes_rollbacks_and_gaps() {
        let mut pager = test_pager();
        pager.begin_write().expect("begin");
        let (mut tree, mut model) = hinted_model(&mut pager, 2000);
        pager.commit().expect("commit");
        let mut hint = LeafHint::default();
        // Ascending, descending and strided reads, including the absent
        // ids between and beyond the stored ones.
        assert_hinted_reads(&mut pager, &tree, &mut hint, &model, 0..6010);
        assert_hinted_reads(&mut pager, &tree, &mut hint, &model, (0..6010).rev());
        assert_hinted_reads(&mut pager, &tree, &mut hint, &model, (0..6010).step_by(97));

        // Writes between reads: in-place updates, resized values that move
        // cells, deletions that empty whole leaves, and splits.
        pager.begin_write().expect("begin");
        for id in (0u64..6000).step_by(3) {
            assert_hinted_reads(
                &mut pager,
                &tree,
                &mut hint,
                &model,
                [id, id + 3].into_iter(),
            );
            let value = match id % 4 {
                0 => vec![1u8; 100],
                1 => vec![2u8; 300],
                _ => {
                    tree.delete(&mut pager, &id.to_be_bytes()).expect("delete");
                    model.remove(&id);
                    continue;
                }
            };
            tree.replace(&mut pager, &id.to_be_bytes(), &value)
                .expect("replace");
            model.insert(id, value);
        }
        for id in 6000u64..6400 {
            tree.insert(&mut pager, &id.to_be_bytes(), &[7u8; 50])
                .expect("insert");
            model.insert(id, vec![7u8; 50]);
            assert_hinted_reads(
                &mut pager,
                &tree,
                &mut hint,
                &model,
                [id - 1, id].into_iter(),
            );
        }
        assert_hinted_reads(&mut pager, &tree, &mut hint, &model, 0..6410);
        pager.commit().expect("commit");

        // A rollback restores the committed pages under the same root.
        let committed = model.clone();
        pager.begin_write().expect("begin");
        for id in (0u64..3000).step_by(3) {
            tree.replace(&mut pager, &id.to_be_bytes(), &[9u8; 100])
                .expect("replace");
            model.insert(id, vec![9u8; 100]);
        }
        assert_hinted_reads(&mut pager, &tree, &mut hint, &model, 0..3000);
        pager.rollback().expect("rollback");
        assert_hinted_reads(&mut pager, &tree, &mut hint, &committed, 0..3000);
    }

    /// Scan a tree with a cursor, returning its keys and values in order.
    fn scan_all(pager: &mut Pager, tree: &Btree) -> Vec<(Vec<u8>, Vec<u8>)> {
        let mut cursor = tree.cursor();
        let mut rows = Vec::new();
        let mut ok = cursor.first(pager).expect("first");
        while ok {
            let value = cursor.value(pager).expect("value");
            rows.push((cursor.key().to_vec(), value));
            ok = cursor.next(pager).expect("next");
        }
        rows
    }

    #[test]
    fn ascending_appends_pack_leaves_and_accept_later_gap_inserts() {
        let mut pager = test_pager();
        pager.begin_write().expect("begin");
        let mut table = Btree::create(&mut pager, TreeKind::Table).expect("create");
        let mut index = Btree::create(&mut pager, TreeKind::Index).expect("create");
        let mut table_model = BTreeMap::new();
        let mut index_model = BTreeMap::new();
        // Even ids only, so gaps remain; every 500th value overflows its leaf.
        for id in (0u64..6000).step_by(2) {
            let value = if id % 500 == 0 {
                vec![(id % 251) as u8; 5000]
            } else {
                vec![(id % 251) as u8; 100]
            };
            table
                .insert(&mut pager, &id.to_be_bytes(), &value)
                .expect("append");
            table_model.insert(id.to_be_bytes().to_vec(), value);
            let key = format!("k{id:08}{}", "x".repeat((id % 97) as usize)).into_bytes();
            index.insert(&mut pager, &key, &[]).expect("append");
            index_model.insert(key, Vec::new());
        }
        let packed = table.integrity_check(&mut pager).expect("clean table");
        index.integrity_check(&mut pager).expect("clean index");
        // About 35 hundred-byte cells fit a 4 KiB leaf: 3000 appends need
        // about 86 leaves when full, about twice that if split in halves.
        assert!(
            packed.pages < 110,
            "append-only leaves not packed: {packed:?}"
        );
        // Inserts into the full leaves split them in the ordinary way.
        for id in (1u64..6000).step_by(6) {
            let value = vec![7u8; 100];
            table
                .insert(&mut pager, &id.to_be_bytes(), &value)
                .expect("gap insert");
            table_model.insert(id.to_be_bytes().to_vec(), value);
            let key = format!("k{id:08}").into_bytes();
            index.insert(&mut pager, &key, &[]).expect("gap insert");
            index_model.insert(key, Vec::new());
        }
        table
            .integrity_check(&mut pager)
            .expect("clean table after gaps");
        index
            .integrity_check(&mut pager)
            .expect("clean index after gaps");
        let expected: Vec<_> = table_model.into_iter().collect();
        assert_eq!(scan_all(&mut pager, &table), expected);
        let expected: Vec<_> = index_model.into_iter().collect();
        assert_eq!(scan_all(&mut pager, &index), expected);
        pager.commit().expect("commit");
    }
}
