//! Shared pieces: deterministic data, batched loading and typed readers.

use std::sync::Arc;

use grafile::api::{Connection, Params};
use grafile::record::Value;

/// Rows sent per `UNWIND $rows` statement.
const BATCH_ROWS: usize = 1_000;

/// Which sizes a workload runs at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scale {
    /// Crosses the 256-id incidence bands; runs by default.
    Small,
    /// Also crosses the 65,536-id label and type bands; `#[ignore]`d and run
    /// in release builds.
    Large,
}

impl Scale {
    /// The fragment band every node and relationship id range must cross:
    /// incidence bands are 256 ids wide, label and type bands 65,536.
    pub fn band(self) -> i64 {
        match self {
            Self::Small => 256,
            Self::Large => 65_536,
        }
    }

    /// Pick the size for this scale.
    pub fn pick(self, small: usize, large: usize) -> usize {
        match self {
            Self::Small => small,
            Self::Large => large,
        }
    }
}

/// SplitMix64: a tiny seeded generator, so every run builds the same data.
pub struct Rng(u64);

impl Rng {
    pub fn new(seed: u64) -> Self {
        Self(seed)
    }

    pub fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// A value in `0..bound`; `bound` must be positive.
    pub fn below(&mut self, bound: usize) -> usize {
        (self.next_u64() % bound as u64) as usize
    }

    /// True with probability `percent / 100`.
    pub fn chance(&mut self, percent: usize) -> bool {
        self.below(100) < percent
    }
}

/// A Cypher map value from `(key, value)` pairs, for `UNWIND $rows` input.
pub fn map(entries: &[(&str, Value)]) -> Value {
    Value::Map(
        entries
            .iter()
            .map(|(key, value)| (Arc::<str>::from(*key), value.clone()))
            .collect(),
    )
}

pub fn int(value: usize) -> Value {
    Value::Int(i64::try_from(value).expect("test values fit in i64"))
}

pub fn text(value: &str) -> Value {
    Value::Text(value.into())
}

/// A list parameter from integers.
pub fn int_list(values: impl IntoIterator<Item = usize>) -> Value {
    Value::List(values.into_iter().map(int).collect())
}

/// Run `cypher` once per chunk of `rows`, bound as `$rows`.
pub fn batch(conn: &mut Connection, cypher: &str, rows: &[Value]) {
    for chunk in rows.chunks(BATCH_ROWS) {
        let params = Params::new().with("rows", Value::List(chunk.into()));
        conn.query(cypher, &params)
            .unwrap_or_else(|err| panic!("batch failed: {err}\n{cypher}"));
    }
}

/// All result rows of `cypher`, panicking with the query on failure.
pub fn rows(conn: &mut Connection, cypher: &str, params: &Params) -> Vec<Vec<Value>> {
    conn.query(cypher, params)
        .unwrap_or_else(|err| panic!("query failed: {err}\n{cypher}"))
        .rows()
        .to_vec()
}

pub fn as_int(value: &Value) -> i64 {
    match value {
        Value::Int(value) => *value,
        other => panic!("expected an integer, got {other:?}"),
    }
}

pub fn as_text(value: &Value) -> &str {
    match value {
        Value::Text(value) => value,
        other => panic!("expected text, got {other:?}"),
    }
}

/// The single integer a query returns.
pub fn scalar(conn: &mut Connection, cypher: &str, params: &Params) -> i64 {
    let rows = rows(conn, cypher, params);
    assert_eq!(rows.len(), 1, "expected one row from {cypher}");
    as_int(&rows[0][0])
}

/// The first column of every row, as integers.
pub fn int_column(conn: &mut Connection, cypher: &str, params: &Params) -> Vec<i64> {
    rows(conn, cypher, params)
        .iter()
        .map(|row| as_int(&row[0]))
        .collect()
}

/// Every row converted to integers.
pub fn int_rows(conn: &mut Connection, cypher: &str, params: &Params) -> Vec<Vec<i64>> {
    rows(conn, cypher, params)
        .iter()
        .map(|row| row.iter().map(as_int).collect())
        .collect()
}

/// Convert a count or id to the `i64` Cypher returns.
pub fn i(value: usize) -> i64 {
    i64::try_from(value).expect("test values fit in i64")
}

/// Assert the graph's node and relationship ids reach past `scale.band()`,
/// so the workload really spans more than one fragment band.
pub fn assert_crosses_bands(conn: &mut Connection, scale: Scale) {
    let none = Params::new();
    let nodes = scalar(conn, "MATCH (n) RETURN max(id(n))", &none);
    let edges = scalar(conn, "MATCH ()-[r]->() RETURN max(id(r))", &none);
    assert!(
        nodes > scale.band() && edges > scale.band(),
        "ids stay within one band: nodes up to {nodes}, relationships up to {edges}"
    );
}
