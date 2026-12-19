//! Public API: connections, queries and result rows.
//!
//! ```no_run
//! use grafile::api::{Connection, Params};
//!
//! let mut conn = Connection::open("graph.grafile")?;
//! let rows = conn.query("MATCH (n:Person) RETURN n.name AS name", &Params::new())?;
//! for row in rows.iter() {
//!     println!("{:?}", row);
//! }
//! # Ok::<(), grafile::Error>(())
//! ```
//!
//! [`Connection::stream`] produces rows one at a time instead, so a large
//! read never holds its whole result in memory:
//!
//! ```no_run
//! use grafile::api::{Connection, Params};
//!
//! let mut conn = Connection::open("graph.grafile")?;
//! for row in conn.stream("MATCH (n:Person) RETURN n.name", &Params::new())? {
//!     println!("{:?}", row?);
//! }
//! # Ok::<(), grafile::Error>(())
//! ```

use std::collections::HashMap;
use std::fmt;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use crate::codegen;
use crate::cypher;
use crate::engine::Database;
use crate::error::{Error, Result};
use crate::pager::DEFAULT_PAGE_SIZE;
use crate::planner;
use crate::record::Value;
use crate::vdbe::{self, Execution};
use crate::vfs::{OpenMode, StdVfs, Vfs};

/// Named query parameters.
#[derive(Debug, Clone, Default)]
pub struct Params {
    values: HashMap<String, Value>,
}

impl Params {
    /// Create an empty parameter set.
    pub fn new() -> Self {
        Self::default()
    }

    /// Bind a parameter.
    pub fn insert(&mut self, name: impl Into<String>, value: impl Into<Value>) -> &mut Self {
        self.values.insert(name.into(), value.into());
        self
    }

    /// Builder-style binding.
    pub fn with(mut self, name: impl Into<String>, value: impl Into<Value>) -> Self {
        self.insert(name, value);
        self
    }

    /// The underlying map.
    pub fn values(&self) -> &HashMap<String, Value> {
        &self.values
    }

    /// Unbind a parameter, returning its value if it was bound.
    pub fn remove(&mut self, name: &str) -> Option<Value> {
        self.values.remove(name)
    }

    /// Unbind every parameter.
    pub fn clear(&mut self) {
        self.values.clear();
    }
}

/// The pipeline stage that produced a query failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Phase {
    /// Parsing, planning or compilation.
    Compile,
    /// Execution, including the commit of an auto-committed write.
    Runtime,
}

impl Phase {
    /// Stable name of the phase, used in error reports.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Compile => "compile time",
            Self::Runtime => "runtime",
        }
    }
}

impl fmt::Display for Phase {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A query failure tagged with the stage that produced it.
///
/// [`Connection::query`] collapses this into the underlying [`Error`]; use
/// [`Connection::query_with_phase`] when the distinction matters, for example
/// when checking a query against an expected error phase.
#[derive(Debug)]
pub struct PhaseError {
    phase: Phase,
    error: Error,
}

impl PhaseError {
    /// The stage that produced the error.
    pub fn phase(&self) -> Phase {
        self.phase
    }

    /// The underlying error.
    pub fn error(&self) -> &Error {
        &self.error
    }

    /// Consume the wrapper and return the underlying error.
    pub fn into_error(self) -> Error {
        self.error
    }
}

impl fmt::Display for PhaseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.phase, self.error)
    }
}

impl std::error::Error for PhaseError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.error)
    }
}

/// Materialized query results.
#[derive(Debug, Clone, Default)]
pub struct Rows {
    columns: Vec<String>,
    rows: Vec<Vec<Value>>,
    position: usize,
}

impl Rows {
    /// Output column names.
    pub fn columns(&self) -> &[String] {
        &self.columns
    }

    /// Number of result rows.
    pub fn len(&self) -> usize {
        self.rows.len()
    }

    /// Whether there are no rows.
    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    /// Advance to the next row.
    pub fn next_row(&mut self) -> Option<&[Value]> {
        if self.position >= self.rows.len() {
            return None;
        }
        self.position += 1;
        Some(&self.rows[self.position - 1])
    }

    /// Iterate rows.
    pub fn iter(&self) -> impl Iterator<Item = &[Value]> {
        self.rows.iter().map(Vec::as_slice)
    }

    /// All rows.
    pub fn rows(&self) -> &[Vec<Value>] {
        &self.rows
    }
}

/// Identifies a query opened with [`Connection::open_stream`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct StreamId(u64);

/// A read-only query producing its rows on demand.
struct LiveQuery {
    id: StreamId,
    execution: Box<Execution>,
    /// Whether the query took the shared lock and must release it.
    read_lock: bool,
}

/// A query whose remaining rows are all in memory: a write (which runs to
/// completion before its first row), or a live query finished early.
struct BufferedQuery {
    columns: Vec<String>,
    rows: std::vec::IntoIter<Vec<Value>>,
    /// The error the query failed with, reported after its last row.
    error: Option<Error>,
}

/// Queries opened with [`Connection::open_stream`] and not yet closed.
#[derive(Default)]
struct Streams {
    next_id: u64,
    /// At most one query runs on demand: it alone may hold the shared lock.
    live: Option<LiveQuery>,
    buffered: HashMap<StreamId, BufferedQuery>,
}

/// A query that [`Connection::start`] prepared.
enum Started {
    /// Finished: a write, DDL or `EXPLAIN`.
    Done(Rows),
    /// A read-only query, not yet run.
    Live {
        execution: Box<Execution>,
        read_lock: bool,
    },
}

/// Rows of a query produced one at a time; see [`Connection::stream`].
///
/// The stream borrows its connection, so no other statement can run until
/// it is dropped. A read-only query holds the shared lock while the stream
/// is open (writers on other connections wait, up to their busy timeout);
/// dropping the stream releases it.
pub struct RowStream<'conn> {
    conn: &'conn mut Connection,
    id: StreamId,
    done: bool,
}

impl RowStream<'_> {
    /// Output column names.
    pub fn columns(&self) -> &[String] {
        self.conn.stream_columns(self.id).unwrap_or_default()
    }

    /// The underlying engine, for reading the entities a row refers to.
    /// See [`Connection::database_mut`] for what it may be used for while
    /// the stream is open.
    pub fn database_mut(&mut self) -> &mut Database {
        self.conn.database_mut()
    }
}

impl Iterator for RowStream<'_> {
    type Item = Result<Vec<Value>>;

    /// The next row; an error ends the stream.
    fn next(&mut self) -> Option<Self::Item> {
        if self.done {
            return None;
        }
        match self.conn.next_stream_row(self.id) {
            Ok(Some(row)) => Some(Ok(row)),
            Ok(None) => {
                self.done = true;
                None
            }
            Err(error) => {
                self.done = true;
                Some(Err(error))
            }
        }
    }
}

impl std::iter::FusedIterator for RowStream<'_> {}

impl Drop for RowStream<'_> {
    fn drop(&mut self) {
        self.conn.close_stream(self.id);
    }
}

/// An embedded database connection.
pub struct Connection {
    db: Database,
    auto_commit: bool,
    streams: Streams,
}

impl Connection {
    /// Create a new database file, failing if it already exists.
    pub fn create(path: impl AsRef<Path>) -> Result<Self> {
        Self::create_with_vfs(Arc::new(StdVfs), path.as_ref(), DEFAULT_PAGE_SIZE)
    }

    /// Create a new database through a custom VFS.
    pub fn create_with_vfs(vfs: Arc<dyn Vfs>, path: &Path, page_size: u32) -> Result<Self> {
        let db = Database::create(vfs, path, page_size)?;
        Ok(Self {
            db,
            auto_commit: true,
            streams: Streams::default(),
        })
    }

    /// Open an existing database for reading and writing.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        Self::open_with_vfs(Arc::new(StdVfs), path.as_ref(), OpenMode::ReadWrite)
    }

    /// Open an existing database through a custom VFS.
    ///
    /// Fails with `Busy` at once if another connection holds the lock; use
    /// [`Connection::open_with_busy_timeout`] to wait instead.
    pub fn open_with_vfs(vfs: Arc<dyn Vfs>, path: &Path, mode: OpenMode) -> Result<Self> {
        Self::open_with_busy_timeout(vfs, path, mode, Duration::ZERO)
    }

    /// Open an existing database, waiting up to `timeout` whenever another
    /// connection holds the lock, both now and for every later statement.
    ///
    /// # Arguments
    ///
    /// * `vfs` - Filesystem the database lives on
    /// * `path` - Database file path
    /// * `mode` - Read-only or read-write access
    /// * `timeout` - Longest wait per lock request; zero fails at once
    ///
    /// # Errors
    ///
    /// Returns an error with code `Busy` if the lock stays taken past the
    /// timeout, and the same errors as [`Connection::open_with_vfs`]
    /// otherwise.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use std::path::Path;
    /// use std::sync::Arc;
    /// use std::time::Duration;
    /// use grafile::api::Connection;
    /// use grafile::vfs::{OpenMode, StdVfs};
    ///
    /// let conn = Connection::open_with_busy_timeout(
    ///     Arc::new(StdVfs),
    ///     Path::new("graph.db"),
    ///     OpenMode::ReadWrite,
    ///     Duration::from_secs(5),
    /// )?;
    /// # Ok::<(), grafile::Error>(())
    /// ```
    pub fn open_with_busy_timeout(
        vfs: Arc<dyn Vfs>,
        path: &Path,
        mode: OpenMode,
        timeout: Duration,
    ) -> Result<Self> {
        let db = Database::open_with_busy_timeout(vfs, path, mode, timeout)?;
        Ok(Self {
            db,
            auto_commit: true,
            streams: Streams::default(),
        })
    }

    /// Begin an explicit transaction.
    pub fn begin(&mut self) -> Result<()> {
        self.finish_streams();
        self.db.begin_write()
    }

    /// Commit the active transaction.
    ///
    /// A statement that fails inside an explicit transaction may already
    /// have written part of its changes, so it dooms the transaction: later
    /// statements fail with `Misuse` until [`Connection::rollback`], and a
    /// commit rolls back instead.
    ///
    /// # Errors
    ///
    /// Returns `Misuse` without a transaction, or after rolling back a doomed
    /// one; otherwise the error that made the commit fail, after which the
    /// transaction is rolled back.
    pub fn commit(&mut self) -> Result<()> {
        self.finish_streams();
        self.db.commit()
    }

    /// Roll back the active transaction.
    pub fn rollback(&mut self) -> Result<()> {
        self.finish_streams();
        self.db.rollback()
    }

    /// Whether a write transaction is active.
    pub fn in_transaction(&self) -> bool {
        self.db.in_write_txn()
    }

    /// The schema, for introspection commands.
    pub fn schema(&self) -> &crate::catalog::Schema {
        self.db.schema()
    }

    /// Shared access to the underlying engine, for introspection.
    pub fn database(&self) -> &Database {
        &self.db
    }

    /// Direct access to the underlying engine, for bulk loading and
    /// introspection. Mutations must run inside [`Connection::begin`] /
    /// [`Connection::commit`].
    ///
    /// While a stream opened with [`Connection::open_stream`] is running,
    /// use it only to read entities (labels, properties, endpoints): locks,
    /// transactions, writes and integrity checks would pull the database out
    /// from under the stream. Call [`Connection::finish_streams`] first for
    /// anything else.
    pub fn database_mut(&mut self) -> &mut Database {
        &mut self.db
    }

    /// Set how many bytes of rows an unbounded `ORDER BY` or `DISTINCT`
    /// buffers before spilling sorted runs to `<db>-sort-*` files (default
    /// [`crate::engine::DEFAULT_SORT_MEMORY`]).
    pub fn set_sort_memory(&mut self, bytes: usize) {
        self.db.set_sort_memory(bytes);
    }

    /// Bytes of rows a sort buffers before spilling.
    pub fn sort_memory(&self) -> usize {
        self.db.sort_memory()
    }

    /// Pages of memory for the page cache.
    pub fn cache_size(&self) -> usize {
        self.db.cache_size()
    }

    /// Bound page memory to `pages` cached pages plus as many changed pages
    /// per write transaction (see [`Database::set_cache_size`]). Lower
    /// values suit boards with little RAM; transactions that change more
    /// pages write them to the file early, which costs extra syncs.
    ///
    /// # Arguments
    ///
    /// * `pages` - Pages to keep in memory; values below 8 count as 8
    pub fn set_cache_size(&mut self, pages: usize) {
        self.db.set_cache_size(pages);
    }

    /// How long lock requests wait for other connections before failing
    /// with `Busy` (zero by default).
    pub fn busy_timeout(&self) -> Duration {
        self.db.busy_timeout()
    }

    /// Set how long lock requests wait for other connections, as SQLite's
    /// `sqlite3_busy_timeout` does. Waiting retries with backoff; once the
    /// timeout passes the statement fails with `Busy`.
    ///
    /// # Arguments
    ///
    /// * `timeout` - Longest wait per lock request; zero fails at once
    pub fn set_busy_timeout(&mut self, timeout: Duration) {
        self.db.set_busy_timeout(timeout);
    }

    /// Write a consistent copy of the committed database to `path` while
    /// other connections keep working, as SQLite's backup API does.
    ///
    /// The pages are copied under the shared lock, so writers wait (up to
    /// their busy timeout) only for the copy itself. The copy is then synced
    /// and checked with the integrity checker. A new `path` receives it by an
    /// atomic rename; an existing database there is overwritten in place
    /// under its own lock and rollback journal, so connections that have it
    /// open see the backup at their next statement. `path` is never a
    /// partial or unchecked file.
    ///
    /// # Arguments
    ///
    /// * `path` - Destination file; an existing file there is replaced
    ///
    /// # Errors
    ///
    /// Returns `Misuse` inside a transaction, when `path` is this database,
    /// or when `path` is a database with another page size; `Busy` when a
    /// connection keeps either file locked past the busy timeout; `Corrupt`
    /// when the copy fails its integrity check or `path` is a damaged
    /// database; and I/O errors. On any error `path` keeps its contents.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use grafile::api::Connection;
    ///
    /// let mut conn = Connection::open("graph.db")?;
    /// conn.backup("graph-backup.db")?;
    /// # Ok::<(), grafile::Error>(())
    /// ```
    pub fn backup(&mut self, path: impl AsRef<Path>) -> Result<()> {
        self.finish_streams();
        self.db.backup(path.as_ref())
    }

    /// Rebuild the database into a compact file and replace this one with
    /// it, as SQLite's `VACUUM` does, so space that deleted records left
    /// behind returns to the filesystem. Ids do not change, and a crash at
    /// any point leaves the old or the vacuumed contents.
    ///
    /// Writers on other connections wait while the copy is made; readers
    /// only while the file is replaced. The vacuum needs free disk space of
    /// about twice the database (a copy and a rollback journal).
    ///
    /// # Errors
    ///
    /// Returns `Misuse` inside a transaction, `ReadOnly` on a read-only
    /// connection, `Busy` when another connection holds the lock past the
    /// busy timeout or commits during the copy (try again), `Full` when the
    /// disk cannot hold the copy, `Corrupt` when the database is damaged,
    /// and I/O errors. On any error the database keeps its contents.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use grafile::api::Connection;
    ///
    /// let mut conn = Connection::open("graph.db")?;
    /// conn.execute("MATCH (n:Expired) DETACH DELETE n")?;
    /// conn.vacuum()?;
    /// # Ok::<(), grafile::Error>(())
    /// ```
    pub fn vacuum(&mut self) -> Result<()> {
        self.finish_streams();
        self.db.vacuum()
    }

    /// Run a Cypher query and return all result rows.
    pub fn query(&mut self, source: &str, params: &Params) -> Result<Rows> {
        self.query_with_phase(source, params)
            .map_err(PhaseError::into_error)
    }

    /// Run a Cypher query, tagging any failure with the stage that produced it.
    ///
    /// Behaves exactly like [`Connection::query`], but distinguishes
    /// compile-time failures (parse, plan, compile) from runtime failures
    /// (execution, commit).
    pub fn query_with_phase(
        &mut self,
        source: &str,
        params: &Params,
    ) -> std::result::Result<Rows, PhaseError> {
        self.finish_streams();
        match self.start(source, params)? {
            Started::Done(rows) => Ok(rows),
            Started::Live {
                mut execution,
                read_lock,
            } => {
                let (rows, result) = execution.finish(&mut self.db);
                if read_lock {
                    let _ = self.db.end_read();
                }
                result.map_err(|error| PhaseError {
                    phase: Phase::Runtime,
                    error,
                })?;
                Ok(Rows {
                    columns: execution.into_program().columns,
                    rows,
                    position: 0,
                })
            }
        }
    }

    /// Run a Cypher query whose rows are produced one at a time, as the
    /// iterator asks for them, rather than all at once.
    ///
    /// A read-only query runs only as far as the rows read so far, so its
    /// memory stays flat however many rows it returns. A query that writes
    /// runs to completion (and commits, outside a transaction) before its
    /// first row, as [`Connection::query`] does.
    ///
    /// # Arguments
    ///
    /// * `source` - Cypher text
    /// * `params` - Values for its `$name` parameters
    ///
    /// # Errors
    ///
    /// Returns the errors of [`Connection::query`] that arise before the
    /// first row; errors after it end the iteration.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use grafile::api::{Connection, Params};
    ///
    /// let mut conn = Connection::open("graph.grafile")?;
    /// let mut names = conn.stream("MATCH (n:Person) RETURN n.name", &Params::new())?;
    /// let first_ten = names.by_ref().take(10).collect::<Result<Vec<_>, _>>()?;
    /// # Ok::<(), grafile::Error>(())
    /// ```
    pub fn stream(&mut self, source: &str, params: &Params) -> Result<RowStream<'_>> {
        let id = self.open_stream(source, params)?;
        Ok(RowStream {
            conn: self,
            id,
            done: false,
        })
    }

    /// Open a query whose rows are read with [`Connection::next_stream_row`],
    /// for callers that cannot hold the borrow of [`Connection::stream`],
    /// such as the C API. Close it with [`Connection::close_stream`].
    ///
    /// Several streams may be open at once, but only one runs on demand:
    /// any other statement on the connection first runs it to its end and
    /// keeps the rest of its rows (and any error) in memory for its next
    /// reads. Reading those rows needs no lock.
    ///
    /// # Arguments
    ///
    /// * `source` - Cypher text
    /// * `params` - Values for its `$name` parameters
    ///
    /// # Returns
    ///
    /// The id of the new stream.
    ///
    /// # Errors
    ///
    /// Returns the errors of [`Connection::query`] that arise before the
    /// first row.
    pub fn open_stream(&mut self, source: &str, params: &Params) -> Result<StreamId> {
        self.finish_streams();
        let started = self.start(source, params).map_err(PhaseError::into_error)?;
        let id = StreamId(self.streams.next_id);
        self.streams.next_id += 1;
        match started {
            Started::Done(rows) => {
                self.streams.buffered.insert(
                    id,
                    BufferedQuery {
                        columns: rows.columns,
                        rows: rows.rows.into_iter(),
                        error: None,
                    },
                );
            }
            Started::Live {
                execution,
                read_lock,
            } => {
                self.streams.live = Some(LiveQuery {
                    id,
                    execution,
                    read_lock,
                });
            }
        }
        Ok(id)
    }

    /// Output column names of an open stream, or `None` for an id that is
    /// not open.
    pub fn stream_columns(&self, id: StreamId) -> Option<&[String]> {
        match &self.streams.live {
            Some(live) if live.id == id => Some(&live.execution.program().columns),
            _ => self
                .streams
                .buffered
                .get(&id)
                .map(|query| query.columns.as_slice()),
        }
    }

    /// The next row of an open stream.
    ///
    /// # Arguments
    ///
    /// * `id` - A stream from [`Connection::open_stream`]
    ///
    /// # Returns
    ///
    /// The next row, or `None` once the stream has no more (and on every
    /// later call).
    ///
    /// # Errors
    ///
    /// Returns `Misuse` for an id that is not open, and otherwise the error
    /// the query failed with, once; the stream then has no more rows.
    pub fn next_stream_row(&mut self, id: StreamId) -> Result<Option<Vec<Value>>> {
        if let Some(live) = self.streams.live.as_mut().filter(|live| live.id == id) {
            let result = live.execution.next_row(&mut self.db);
            if let Ok(Some(row)) = result {
                return Ok(Some(row));
            }
            // Finished or failed: release the lock. The columns stay
            // readable until the stream is closed.
            self.finish_streams();
            return result;
        }
        let query = self
            .streams
            .buffered
            .get_mut(&id)
            .ok_or_else(|| Error::misuse("the stream is not open"))?;
        match (query.rows.next(), query.error.take()) {
            (Some(row), error) => {
                query.error = error;
                Ok(Some(row))
            }
            (None, Some(error)) => Err(error),
            (None, None) => Ok(None),
        }
    }

    /// Close a stream, releasing its lock and rows. Closing an id that is
    /// not open does nothing.
    pub fn close_stream(&mut self, id: StreamId) {
        match self.streams.live.take() {
            Some(live) if live.id == id => {
                if live.read_lock {
                    let _ = self.db.end_read();
                }
            }
            other => {
                self.streams.live = other;
                self.streams.buffered.remove(&id);
            }
        }
    }

    /// Run the stream that is producing rows on demand, if any, to its end
    /// and release its lock. Its remaining rows, and the error it failed
    /// with, wait in memory for its next reads.
    ///
    /// Every statement, transaction and backup on this connection does this
    /// first; call it before using [`Connection::database_mut`] for anything
    /// but reading entities while a stream is open.
    pub fn finish_streams(&mut self) {
        let Some(mut live) = self.streams.live.take() else {
            return;
        };
        let (rows, result) = live.execution.finish(&mut self.db);
        if live.read_lock {
            let _ = self.db.end_read();
        }
        self.streams.buffered.insert(
            live.id,
            BufferedQuery {
                columns: live.execution.into_program().columns,
                rows: rows.into_iter(),
                error: result.err(),
            },
        );
    }

    /// Parse, plan and compile `source`. A query that writes, DDL and
    /// `EXPLAIN` run to completion here; a read-only query is returned
    /// unrun, holding the shared lock unless a write transaction is open.
    fn start(&mut self, source: &str, params: &Params) -> std::result::Result<Started, PhaseError> {
        let compile = |error: Error| PhaseError {
            phase: Phase::Compile,
            error,
        };
        let runtime = |error: Error| PhaseError {
            phase: Phase::Runtime,
            error,
        };
        if self.db.txn_failed() {
            return Err(runtime(Error::misuse(
                "a statement failed in this transaction; roll it back",
            )));
        }
        let parsed = match cypher::parse_statement(source).map_err(compile)? {
            cypher::Statement::Query(parsed) => parsed,
            cypher::Statement::Ddl(ddl) => return self.execute_ddl(&ddl).map(Started::Done),
            cypher::Statement::Explain(statement) => {
                let plan = self
                    .explain_statement(*statement, params.values())
                    .map_err(compile)?;
                return Ok(Started::Done(Rows {
                    columns: vec!["plan".to_owned()],
                    rows: plan
                        .lines()
                        .map(|line| vec![Value::Text(line.into())])
                        .collect(),
                    position: 0,
                }));
            }
        };
        let plan = |db: &mut Database| {
            planner::plan_query(db, &parsed, params.values())
                .and_then(|prepared| codegen::compile(&prepared))
                .map_err(compile)
        };
        let started = self.db.in_write_txn();
        // Plan under the shared lock, which first catches up with other
        // connections' commits, so the plan sees the current schema (SQLite
        // likewise prepares against a schema checked under a lock). An open
        // write transaction is already current.
        if !started {
            self.db.begin_read().map_err(runtime)?;
        }
        let planned = plan(&mut self.db).and_then(|program| {
            if program.batch_transactions && (started || !self.auto_commit) {
                return Err(runtime(Error::misuse(
                    "CALL { ... } IN TRANSACTIONS cannot run inside an explicit transaction",
                )));
            }
            Ok(program)
        });
        let read_lock = planned.as_ref().is_ok_and(|program| !program.mutating) && !started;
        if !started && !read_lock {
            let _ = self.db.end_read();
        }
        let mut program = planned?;
        let auto_write = program.mutating && !started && self.auto_commit;
        if auto_write {
            let schema_version = self.db.schema_version();
            self.db.begin_write().map_err(runtime)?;
            // Another connection may change the schema between releasing the
            // shared lock and taking the exclusive one. The lock is held now,
            // so one more plan is current (where SQLite re-prepares on
            // SQLITE_SCHEMA). Whether a query mutates depends only on its
            // text, so the lock still fits the new plan.
            if self.db.schema_version() != schema_version {
                match plan(&mut self.db) {
                    Ok(replanned) => program = replanned,
                    Err(err) => {
                        let _ = self.db.rollback();
                        return Err(err);
                    }
                }
            }
        }
        if !program.mutating {
            let execution = Box::new(Execution::new(&mut self.db, program));
            return Ok(Started::Live {
                execution,
                read_lock,
            });
        }
        match vdbe::execute(&mut self.db, &program) {
            Ok(rows) => {
                if auto_write {
                    self.db.commit().map_err(runtime)?;
                }
                Ok(Started::Done(Rows {
                    columns: program.columns,
                    rows,
                    position: 0,
                }))
            }
            Err(error) => {
                if auto_write {
                    let _ = self.db.rollback();
                } else {
                    // Writes made before the failure stay in the open
                    // transaction; it must not commit them.
                    self.db.mark_txn_failed();
                }
                Err(runtime(error))
            }
        }
    }

    /// Run a query, discarding rows.
    pub fn execute(&mut self, source: &str) -> Result<()> {
        self.query(source, &Params::new()).map(|_| ())
    }

    /// Execute a schema DDL statement with the same transaction discipline as
    /// a query: auto-commit unless a transaction is already open.
    fn execute_ddl(&mut self, ddl: &cypher::DdlStatement) -> std::result::Result<Rows, PhaseError> {
        let runtime = |error: Error| PhaseError {
            phase: Phase::Runtime,
            error,
        };
        let started = self.db.in_write_txn();
        if !started && self.auto_commit {
            self.db.begin_write().map_err(runtime)?;
        }
        match self.db.execute_ddl(ddl) {
            Ok(()) => {
                if !started && self.auto_commit {
                    self.db.commit().map_err(runtime)?;
                }
                Ok(Rows {
                    columns: Vec::new(),
                    rows: Vec::new(),
                    position: 0,
                })
            }
            Err(error) => {
                if !started && self.auto_commit {
                    let _ = self.db.rollback();
                } else {
                    self.db.mark_txn_failed();
                }
                Err(runtime(error))
            }
        }
    }

    /// Return the query plan as text (like `EXPLAIN QUERY PLAN`). A
    /// leading `EXPLAIN` in `source` is accepted and changes nothing.
    pub fn explain(&mut self, source: &str) -> Result<String> {
        self.finish_streams();
        self.explain_statement(cypher::parse_statement(source)?, &HashMap::new())
    }

    /// The plan of a parsed statement, planned with `params`.
    fn explain_statement(
        &mut self,
        statement: cypher::Statement,
        params: &HashMap<String, Value>,
    ) -> Result<String> {
        let parsed = match statement {
            cypher::Statement::Query(parsed) => parsed,
            cypher::Statement::Ddl(ddl) => return Ok(ddl.describe()),
            cypher::Statement::Explain(inner) => return self.explain_statement(*inner, params),
        };
        // As for a query: plan under the shared lock, against a current schema.
        let read_lock = !self.db.in_write_txn();
        if read_lock {
            self.db.begin_read()?;
        }
        let prepared = planner::plan_query(&mut self.db, &parsed, params);
        if read_lock {
            self.db.end_read()?;
        }
        let prepared = prepared?;
        let mut out = String::new();
        planner::explain(&prepared.plan, 0, &mut out);
        Ok(out)
    }

    /// Return the compiled VDBE program as text (like SQLite's `EXPLAIN`).
    pub fn explain_program(&mut self, source: &str) -> Result<String> {
        self.finish_streams();
        let statement = match cypher::parse_statement(source)? {
            cypher::Statement::Explain(inner) => *inner,
            other => other,
        };
        let parsed = match statement {
            cypher::Statement::Query(parsed) => parsed,
            cypher::Statement::Explain(_) => {
                return Err(Error::internal("the parser rejects nested EXPLAIN"));
            }
            cypher::Statement::Ddl(_) => {
                return Err(Error::unsupported(
                    "DDL statements have no VDBE program; use explain",
                ));
            }
        };
        let prepared = planner::plan_query(&mut self.db, &parsed, &HashMap::new())?;
        let program = codegen::compile(&prepared)?;
        let mut out = String::new();
        for (pc, op) in program.ops.iter().enumerate() {
            out.push_str(&format!("{pc:4} {op:?}\n"));
        }
        Ok(out)
    }

    /// Create an index on a node property (DDL extension).
    pub fn create_node_index(
        &mut self,
        key: &str,
        label: Option<&str>,
        unique: bool,
    ) -> Result<u32> {
        self.finish_streams();
        let started = self.db.in_write_txn();
        if !started {
            self.db.begin_write()?;
        }
        let result = self.db.create_node_index(key, label, unique);
        match result {
            Ok(id) => {
                if !started {
                    self.db.commit()?;
                }
                Ok(id)
            }
            Err(err) => {
                if !started {
                    let _ = self.db.rollback();
                }
                Err(err)
            }
        }
    }

    /// Create an index on an edge property (DDL extension).
    pub fn create_edge_index(
        &mut self,
        key: &str,
        edge_type: Option<&str>,
        unique: bool,
    ) -> Result<u32> {
        self.finish_streams();
        let started = self.db.in_write_txn();
        if !started {
            self.db.begin_write()?;
        }
        let result = self.db.create_edge_index(key, edge_type, unique);
        match result {
            Ok(id) => {
                if !started {
                    self.db.commit()?;
                }
                Ok(id)
            }
            Err(err) => {
                if !started {
                    let _ = self.db.rollback();
                }
                Err(err)
            }
        }
    }
}

/// Reject a query that did not produce any output columns, for callers that
/// require rows.
pub fn require_columns(rows: &Rows) -> Result<()> {
    if rows.columns().is_empty() {
        return Err(Error::misuse("query does not return rows"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::ErrorCode;
    use crate::vfs::mem::MemVfs;

    fn connection() -> Connection {
        Connection::create_with_vfs(Arc::new(MemVfs::new()), Path::new("test.db"), 4096)
            .expect("create connection")
    }

    /// Every row of `source` under a sort budget of `budget` bytes, and the
    /// number of runs the query spilled.
    fn sorted_rows(conn: &mut Connection, source: &str, budget: usize) -> (Vec<Vec<Value>>, u64) {
        use crate::vdbe::sorter::SPILLED_RUNS;
        conn.set_sort_memory(budget);
        let before = SPILLED_RUNS.with(std::cell::Cell::get);
        let rows = conn.query(source, &Params::new()).expect("query");
        let spilled = SPILLED_RUNS.with(std::cell::Cell::get) - before;
        (rows.rows().to_vec(), spilled)
    }

    #[test]
    fn spilled_order_by_and_distinct_match_in_memory_results() {
        let vfs = Arc::new(MemVfs::new());
        let mut conn = Connection::create_with_vfs(vfs.clone(), Path::new("sort.db"), 4096)
            .expect("create connection");
        conn.execute(
            "UNWIND range(1, 20000) AS x \
             CREATE (:N {k: x % 997, name: 'n' + toString(x), tags: [x % 3, x % 7]})",
        )
        .expect("seed");
        for source in [
            "MATCH (n:N) RETURN n, {p: n.k % 5, t: n.tags} AS m ORDER BY n.k DESC, m",
            "MATCH (n:N) RETURN DISTINCT n.k, {t: n.tags} AS m",
            "MATCH (n:N) WITH n ORDER BY n.k LIMIT 15000 RETURN n.name ORDER BY n.name",
        ] {
            let (in_memory, unspilled) = sorted_rows(&mut conn, source, usize::MAX);
            let (spilled, runs) = sorted_rows(&mut conn, source, 64 << 10);
            assert_eq!(unspilled, 0, "{source}");
            assert!(runs > 1, "{source} did not spill");
            assert_eq!(spilled, in_memory, "{source}");
        }
        let store = vfs.store().lock().expect("store");
        assert!(
            !store
                .keys()
                .any(|path| path.to_string_lossy().contains("-sort-"))
        );
    }

    #[test]
    fn syntax_error_is_compile_time() {
        let mut conn = connection();
        let err = conn
            .query_with_phase("MATCH", &Params::new())
            .expect_err("syntax error");
        assert_eq!(err.phase(), Phase::Compile);
        assert_eq!(err.error().code(), ErrorCode::Syntax);
        assert!(err.to_string().contains("compile time"));
    }

    #[test]
    fn execution_failure_is_runtime() {
        let mut conn = connection();
        let err = conn
            .query_with_phase(
                "RETURN date('2020-01-01') < datetime('2020-01-01T00:00:00')",
                &Params::new(),
            )
            .expect_err("type error");
        assert_eq!(err.phase(), Phase::Runtime);
        assert_eq!(err.error().code(), ErrorCode::Type);
    }

    #[test]
    fn query_still_reports_plain_errors() {
        let mut conn = connection();
        let err = conn.query("MATCH", &Params::new()).expect_err("syntax");
        assert_eq!(err.code(), ErrorCode::Syntax);
    }
}
