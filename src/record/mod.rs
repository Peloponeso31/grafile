//! Record and value encoding.
//!
//! Two encodings live here:
//!
//! * **Records** (node/edge payloads) use compact LEB128 varints and typed
//!   values, optimized for size and fast decoding.
//! * **Index keys** are order-preserving: `memcmp` on encoded bytes yields the
//!   same order as comparing the original values, so B+tree index scans need
//!   no value decoding.
//!
//! Layouts are specified in `docs/format.md`.

use std::sync::Arc;

use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;

use crate::error::{Error, Result};
use crate::temporal::civil::Date;
use crate::temporal::datetime::{DateTime, LocalDateTime, LocalTime, Time};
use crate::temporal::duration::Duration;
use crate::temporal::point::Point;

pub mod types;

/// A dynamically typed property or expression value.
///
/// Strings, byte arrays and lists are reference-counted so cloning a value
/// (for registers, result rows, or index entries) is cheap.
#[derive(Debug, Clone)]
pub enum Value {
    /// The absence of a value.
    Null,
    /// Boolean.
    Bool(bool),
    /// 64-bit signed integer.
    Int(i64),
    /// 64-bit floating point.
    Float(f64),
    /// Exact fixed-point number (96-bit mantissa, scale 0..=28).
    Decimal(Decimal),
    /// UTF-8 text.
    Text(Arc<str>),
    /// Raw bytes.
    Bytes(Arc<[u8]>),
    /// Ordered list of values.
    List(Arc<[Value]>),
    /// Map of string keys to values (engine-internal; not storable).
    Map(Arc<[(Arc<str>, Value)]>),
    /// Reference to a node by id (engine-internal; not storable).
    Node(u64),
    /// Reference to an edge by id (engine-internal; not storable).
    Edge(u64),
    /// A civil date.
    Date(Date),
    /// A wall-clock time.
    LocalTime(LocalTime),
    /// A wall-clock time with a fixed UTC offset.
    Time(Time),
    /// A civil datetime without a zone.
    LocalDateTime(LocalDateTime),
    /// A datetime with an offset and optional IANA zone.
    DateTime(DateTime),
    /// A duration of months, days and seconds.
    Duration(Duration),
    /// A spatial point.
    Point(Point),
}

/// The deepest lists and maps may nest in a value a query builds (a flat
/// list is one level). Comparing, encoding, formatting and dropping a value
/// recurse once per level, so the bound keeps them, and any caller walking
/// a returned value, within a small thread stack.
pub const MAX_VALUE_DEPTH: usize = 250;

impl Value {
    /// Whether lists and maps nest more than `levels` deep in this value: a
    /// scalar nests no levels and a flat list one. The walk stops at
    /// `levels`, so it never recurses deeper.
    ///
    /// # Examples
    ///
    /// ```
    /// use grafile::record::Value;
    ///
    /// let nested = Value::List(vec![Value::List(vec![Value::Int(1)].into())].into());
    /// assert!(nested.nests_deeper_than(1));
    /// assert!(!nested.nests_deeper_than(2));
    /// ```
    pub fn nests_deeper_than(&self, levels: usize) -> bool {
        let Some(below) = levels.checked_sub(1) else {
            return matches!(self, Self::List(_) | Self::Map(_));
        };
        match self {
            Self::List(items) => items.iter().any(|item| item.nests_deeper_than(below)),
            Self::Map(entries) => entries
                .iter()
                .any(|(_, value)| value.nests_deeper_than(below)),
            _ => false,
        }
    }

    /// Human-readable type name used in error messages and `type()`.
    pub fn type_name(&self) -> &'static str {
        match self {
            Self::Null => "null",
            Self::Bool(_) => "boolean",
            Self::Int(_) => "integer",
            Self::Float(_) => "float",
            Self::Decimal(_) => "decimal",
            Self::Text(_) => "string",
            Self::Bytes(_) => "bytes",
            Self::List(_) => "list",
            Self::Map(_) => "map",
            Self::Node(_) => "node",
            Self::Edge(_) => "relationship",
            Self::Date(_) => "date",
            Self::LocalTime(_) => "local time",
            Self::Time(_) => "time",
            Self::LocalDateTime(_) => "local datetime",
            Self::DateTime(_) => "datetime",
            Self::Duration(_) => "duration",
            Self::Point(_) => "point",
        }
    }

    /// Interpret the value as an integer, if possible.
    pub fn as_int(&self) -> Option<i64> {
        match self {
            Self::Int(value) => Some(*value),
            _ => None,
        }
    }

    /// Interpret the value as text, if possible.
    pub fn as_text(&self) -> Option<&str> {
        match self {
            Self::Text(value) => Some(value),
            _ => None,
        }
    }

    /// Whether the value is [`Value::Null`].
    pub fn is_null(&self) -> bool {
        matches!(self, Self::Null)
    }

    /// Borrow the value as a boolean, following Cypher truthiness rules
    /// (`null` is unknown).
    pub fn as_bool(&self) -> Option<bool> {
        match self {
            Self::Bool(value) => Some(*value),
            _ => None,
        }
    }

    /// Numeric value as `f64` for arithmetic (integers included).
    pub fn as_number(&self) -> Option<f64> {
        match self {
            Self::Int(value) => Some(*value as f64),
            Self::Float(value) => Some(*value),
            _ => None,
        }
    }
}

impl PartialEq for Value {
    /// Equality with NaN equal to itself so that `Eq` and `Ord` are
    /// consistent (needed for sorting and grouping).
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Null, Self::Null) => true,
            (Self::Bool(a), Self::Bool(b)) => a == b,
            (Self::Int(a), Self::Int(b)) => a == b,
            (Self::Float(a), Self::Float(b)) => a == b || (a.is_nan() && b.is_nan()),
            (Self::Decimal(a), Self::Decimal(b)) => a == b,
            (Self::Text(a), Self::Text(b)) => a == b,
            (Self::Bytes(a), Self::Bytes(b)) => a == b,
            (Self::List(a), Self::List(b)) => a == b,
            (Self::Map(a), Self::Map(b)) => a == b,
            (Self::Node(a), Self::Node(b)) => a == b,
            (Self::Edge(a), Self::Edge(b)) => a == b,
            (Self::Date(a), Self::Date(b)) => a == b,
            (Self::LocalTime(a), Self::LocalTime(b)) => a == b,
            (Self::Time(a), Self::Time(b)) => a == b,
            (Self::LocalDateTime(a), Self::LocalDateTime(b)) => a == b,
            (Self::DateTime(a), Self::DateTime(b)) => a == b,
            (Self::Duration(a), Self::Duration(b)) => a == b,
            (Self::Point(a), Self::Point(b)) => a == b,
            _ => false,
        }
    }
}

impl Eq for Value {}

impl PartialOrd for Value {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Value {
    /// Total order used for sorting and grouping.
    ///
    /// Across types the order is Neo4j's orderability (see `rank`);
    /// numbers compare numerically across integers, floats and decimals,
    /// with NaN above every other number.
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        use std::cmp::Ordering;
        match (self, other) {
            (Self::Null, Self::Null) => Ordering::Equal,
            (Self::Bool(a), Self::Bool(b)) => a.cmp(b),
            (Self::Int(a), Self::Int(b)) => a.cmp(b),
            (Self::Float(a), Self::Float(b)) => float_cmp(*a, *b),
            (Self::Int(a), Self::Float(b)) => float_cmp(*a as f64, *b),
            (Self::Float(a), Self::Int(b)) => float_cmp(*a, *b as f64),
            (Self::Decimal(a), Self::Decimal(b)) => a.cmp(b),
            (Self::Int(a), Self::Decimal(b)) => Decimal::from(*a).cmp(b),
            (Self::Decimal(a), Self::Int(b)) => a.cmp(&Decimal::from(*b)),
            (Self::Float(a), Self::Decimal(b)) => float_decimal_cmp(*a, *b),
            (Self::Decimal(a), Self::Float(b)) => float_decimal_cmp(*b, *a).reverse(),
            (Self::Text(a), Self::Text(b)) => a.as_bytes().cmp(b.as_bytes()),
            (Self::Bytes(a), Self::Bytes(b)) => a.cmp(b),
            (Self::List(a), Self::List(b)) => compare_lists(a, b),
            (Self::Map(a), Self::Map(b)) => a.cmp(b),
            (Self::Node(a), Self::Node(b)) => a.cmp(b),
            (Self::Edge(a), Self::Edge(b)) => a.cmp(b),
            (Self::Date(a), Self::Date(b)) => a.cmp(b),
            (Self::LocalTime(a), Self::LocalTime(b)) => a.cmp(b),
            (Self::Time(a), Self::Time(b)) => a.cmp(b),
            (Self::LocalDateTime(a), Self::LocalDateTime(b)) => a.cmp(b),
            (Self::DateTime(a), Self::DateTime(b)) => a.cmp(b),
            (Self::Duration(a), Self::Duration(b)) => a.cmp(b),
            (Self::Point(a), Self::Point(b)) => a.cmp(b),
            _ => rank(self).cmp(&rank(other)),
        }
    }
}

/// Text formatted into a fixed stack buffer, so number conversions do not
/// allocate. Formatting fails once the text outgrows the buffer, which no
/// decimal's text and no float text that a decimal can equal ever does.
struct StackText {
    bytes: [u8; 64],
    len: usize,
}

impl StackText {
    /// The `Display` text of `value`, or `None` when it exceeds the buffer.
    fn of(value: impl std::fmt::Display) -> Option<Self> {
        let mut text = Self {
            bytes: [0; 64],
            len: 0,
        };
        std::fmt::write(&mut text, format_args!("{value}")).ok()?;
        Some(text)
    }

    fn as_str(&self) -> &str {
        // Only `write_str` fills the buffer, and it copies whole `&str`s.
        std::str::from_utf8(&self.bytes[..self.len]).expect("formatted text is UTF-8")
    }
}

impl std::fmt::Write for StackText {
    fn write_str(&mut self, text: &str) -> std::fmt::Result {
        let end = self.len + text.len();
        self.bytes
            .get_mut(self.len..end)
            .ok_or(std::fmt::Error)?
            .copy_from_slice(text.as_bytes());
        self.len = end;
        Ok(())
    }
}

/// The nearest `f64` to a decimal, correctly rounded. Every decimal is
/// within the `f64` range, so the conversion never fails.
pub fn decimal_to_f64(value: Decimal) -> f64 {
    // `Decimal::to_f64` adds the integer and fraction parts as floats and is
    // off by one unit in the last place for many values; Rust's float parser
    // rounds the exact text correctly.
    StackText::of(value)
        .expect("a decimal's text fits the buffer")
        .as_str()
        .parse()
        .expect("a decimal's text is a valid float")
}

/// A decimal's canonical text, scale kept (`12.50`). Zero never prints a
/// sign, since `-0.00m` equals `0.00m`.
pub fn decimal_text(value: Decimal) -> String {
    if value.is_zero() {
        value.abs().to_string()
    } else {
        value.to_string()
    }
}

/// Parse plain decimal text (`-12.50`, `+3`, `.5`, `5.`) exactly, keeping
/// its scale where a decimal can hold it.
///
/// # Returns
///
/// `None` for text that is not plain digits with an optional sign and
/// point (exponents and digit separators included), and for values a
/// decimal cannot hold exactly: more than 28 fractional digits that are not
/// trailing zeros, or a magnitude above [`Decimal::MAX`]. Trailing
/// fractional zeros past what the decimal has room for are dropped, since
/// they change no value (`1.50…0` with 30 places keeps 28 of them).
pub fn parse_decimal(text: &str) -> Option<Decimal> {
    let unsigned = text.strip_prefix(['+', '-']).unwrap_or(text);
    let (whole, fraction) = unsigned.split_once('.').unwrap_or((unsigned, ""));
    let digits = |part: &str| part.bytes().all(|byte| byte.is_ascii_digit());
    if (whole.is_empty() && fraction.is_empty()) || !digits(whole) || !digits(fraction) {
        return None;
    }
    if let Ok(value) = Decimal::from_str_exact(text) {
        return Some(value);
    }
    let zeros = fraction.len() - fraction.trim_end_matches('0').len();
    if zeros == 0 {
        return None;
    }
    let mut value = if whole.is_empty() && zeros == fraction.len() {
        // `.000…`: nothing is left but the point once the zeros go.
        Decimal::ZERO
    } else {
        Decimal::from_str_exact(&text[..text.len() - zeros]).ok()?
    };
    // Raising the scale never rounds; `rescale` stops at the largest scale
    // the 96-bit mantissa can hold.
    value.rescale(fraction.len().min(28) as u32);
    Some(value)
}

/// The decimal a float equals under Cypher equality: the float's shortest
/// round-trip text read exactly, so `0.1` equals `0.1m`.
///
/// # Returns
///
/// `None` for NaN and infinities, and for floats whose shortest text needs
/// more than 28 fractional digits or exceeds [`Decimal::MAX`]; no decimal
/// equals those.
pub fn float_to_decimal(value: f64) -> Option<Decimal> {
    if !value.is_finite() {
        return None;
    }
    // `Display` for `f64` prints the shortest text that round-trips, never
    // in exponent form; text longer than the buffer has too many digits.
    Decimal::from_str_exact(StackText::of(value)?.as_str()).ok()
}

/// The decimal nearest a float, for `toDecimal()`: the float's shortest
/// text, rounded half away from zero at 28 fractional digits when it has
/// more (only floats nearer zero than about `1e-11` do).
///
/// # Returns
///
/// `None` for NaN, infinities and magnitudes beyond [`Decimal::MAX`].
pub fn float_to_rounded_decimal(value: f64) -> Option<Decimal> {
    if !value.is_finite() {
        return None;
    }
    match StackText::of(value) {
        // `from_str` (unlike `from_str_exact`) rounds digits past the 28th.
        // Float text has no trailing fractional zeros, so normalizing only
        // drops those rounding left behind (`4e-29` gives `0`, not
        // `0.0000000000000000000000000000`).
        Some(text) => text
            .as_str()
            .parse::<Decimal>()
            .ok()
            .map(|value| value.normalize()),
        // Text past the buffer below one has over 60 fractional digits, so
        // the float rounds to zero.
        None => (value.abs() < 1.0).then_some(Decimal::ZERO),
    }
}

/// The float that equals a decimal under Cypher equality (the inverse of
/// [`float_to_decimal`]), if one exists.
pub fn decimal_to_float(value: Decimal) -> Option<f64> {
    let float = decimal_to_f64(value);
    (float_to_decimal(float) == Some(value)).then_some(float)
}

/// The integer equal to a decimal, when it is integral and in range.
pub fn decimal_to_int(value: Decimal) -> Option<i64> {
    if value.fract().is_zero() {
        value.to_i64()
    } else {
        None
    }
}

/// Order a float against a decimal by the float's shortest text, the value
/// [`float_to_decimal`] gives it. That mapping is monotonic, so the order
/// agrees with float order and with equality, and stays transitive.
fn float_decimal_cmp(float: f64, decimal: Decimal) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    if float.is_nan() {
        // NaN sorts above every number, as in `float_cmp`.
        return Ordering::Greater;
    }
    if let Some(exact) = float_to_decimal(float) {
        return exact.cmp(&decimal);
    }
    let sign = if float > 0.0 {
        Ordering::Greater
    } else {
        Ordering::Less
    };
    if float.abs() >= 1.0 {
        // Infinite, or beyond `Decimal::MAX`: past every decimal.
        return sign;
    }
    // The float needs more than 28 fractional digits, so it equals no
    // decimal. Its text cut after 28 digits is an exact decimal `t` with the
    // float strictly between `t` and `t ± 1e-28` (away from zero). Decimals
    // sit on that same 28-digit grid, so `t` orders the two unless it equals
    // `decimal`, and then the float lies just past it, away from zero.
    let truncated = StackText::of(float)
        .and_then(|text| {
            let point = text.as_str().find('.')?;
            Decimal::from_str_exact(text.as_str().get(..point + 1 + 28)?).ok()
        })
        // Text past the buffer has over 60 fractional digits: within `1e-28`
        // of zero.
        .unwrap_or(Decimal::ZERO);
    truncated.cmp(&decimal).then(sign)
}

fn float_cmp(a: f64, b: f64) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    // `0.0 / 0.0` produces a negative NaN on x86 and a positive one on
    // aarch64; `total_cmp` would order the two differently. NaN is the
    // greatest number in every environment instead.
    match (a.is_nan(), b.is_nan()) {
        (true, true) => Ordering::Equal,
        (true, false) => Ordering::Greater,
        (false, true) => Ordering::Less,
        (false, false) => {
            if a == b {
                // Treat -0.0 and 0.0 as equal, matching `PartialEq`.
                return Ordering::Equal;
            }
            a.total_cmp(&b)
        }
    }
}

/// Order values that [`Value`]'s `Ord` finds equal by the numeric types
/// they hold, position by position through lists and maps (integers, then
/// floats, then decimals). `==` keeps those types apart, so as a tie-breaker
/// this puts values that are `==` next to each other; on its own it means
/// nothing.
pub fn numeric_type_cmp(a: &Value, b: &Value) -> std::cmp::Ordering {
    fn numeric_rank(value: &Value) -> Option<u8> {
        match value {
            Value::Int(_) => Some(0),
            Value::Float(_) => Some(1),
            Value::Decimal(_) => Some(2),
            _ => None,
        }
    }
    match (a, b) {
        (Value::List(a), Value::List(b)) => {
            first_difference(a.iter().zip(b.iter()).map(|(a, b)| numeric_type_cmp(a, b)))
        }
        (Value::Map(a), Value::Map(b)) => first_difference(
            a.iter()
                .zip(b.iter())
                .map(|((_, a), (_, b))| numeric_type_cmp(a, b)),
        ),
        _ => numeric_rank(a).cmp(&numeric_rank(b)),
    }
}

/// Map entries with every key once: a repeated key keeps the position of its
/// first occurrence and the value of its last, as successive assignments to
/// one key would (`{a: 1, b: 2, a: 3}` is `{a: 3, b: 2}`).
///
/// # Arguments
///
/// * `entries` - Key-value pairs in source order, possibly repeating keys
///
/// # Returns
///
/// The entries with repeated keys merged, in first-occurrence order
pub fn last_value_per_key<K: Eq + std::hash::Hash, V>(entries: Vec<(K, V)>) -> Vec<(K, V)> {
    use std::hash::BuildHasher;
    if entries.len() < 2 {
        return entries;
    }
    let state = hashbrown::DefaultHashBuilder::default();
    // Positions into `unique`, so keys are hashed in place, never cloned.
    let mut positions = hashbrown::HashTable::<usize>::with_capacity(entries.len());
    let mut unique: Vec<(K, V)> = Vec::with_capacity(entries.len());
    for (key, value) in entries {
        let hash = state.hash_one(&key);
        match positions.find(hash, |&index| unique[index].0 == key) {
            Some(&index) => unique[index].1 = value,
            None => {
                positions.insert_unique(hash, unique.len(), |&index| {
                    state.hash_one(&unique[index].0)
                });
                unique.push((key, value));
            }
        }
    }
    unique
}

/// The first unequal ordering, or `Equal` when every one is equal: the
/// lexicographic combination of element comparisons.
pub fn first_difference(
    mut orderings: impl Iterator<Item = std::cmp::Ordering>,
) -> std::cmp::Ordering {
    orderings
        .find(|ordering| ordering.is_ne())
        .unwrap_or(std::cmp::Ordering::Equal)
}

/// Cross-type orderability, matching Neo4j: maps first, then nodes,
/// relationships, lists, points, temporal values (zoned datetimes, local
/// datetimes, dates, zoned times, local times, durations), strings,
/// booleans and numbers, with null last (`ORDER BY` places nulls last
/// ascending). Paths are lists internally, so they rank with lists and
/// [`compare_lists`] puts them after plain lists, still before points.
/// Bytes have no Cypher counterpart and rank just before strings.
fn rank(value: &Value) -> u8 {
    match value {
        Value::Map(_) => 1,
        Value::Node(_) => 2,
        Value::Edge(_) => 3,
        Value::List(_) => 4,
        Value::Point(_) => 5,
        Value::DateTime(_) => 6,
        Value::LocalDateTime(_) => 7,
        Value::Date(_) => 8,
        Value::Time(_) => 9,
        Value::LocalTime(_) => 10,
        Value::Duration(_) => 11,
        Value::Bytes(_) => 12,
        Value::Text(_) => 13,
        Value::Bool(_) => 14,
        Value::Int(_) | Value::Float(_) | Value::Decimal(_) => 15,
        Value::Null => 16,
    }
}

/// Compare two lists: lexicographic element-wise, with path-shaped lists
/// (alternating nodes and relationships) ordering after plain lists like
/// Neo4j's `Path` type. Null elements compare last via [`rank`].
fn compare_lists(a: &[Value], b: &[Value]) -> std::cmp::Ordering {
    match (is_path_shaped(a), is_path_shaped(b)) {
        (false, true) => return std::cmp::Ordering::Less,
        (true, false) => return std::cmp::Ordering::Greater,
        _ => {}
    }
    a.cmp(b)
}

/// Whether a list has the shape of a path: `[node, edge, node, ..., node]`.
pub fn is_path_shaped(items: &[Value]) -> bool {
    items.len() >= 3
        && items.len() % 2 == 1
        && matches!(items[0], Value::Node(_))
        && items
            .iter()
            .skip(1)
            .step_by(2)
            .all(|item| matches!(item, Value::Edge(_)))
        && items
            .iter()
            .skip(2)
            .step_by(2)
            .all(|item| matches!(item, Value::Node(_)))
}

/// Cypher equality: `None` when either side is null or the types are
/// incomparable; integers and floats compare numerically.
pub fn value_equals(a: &Value, b: &Value) -> Option<bool> {
    match (a, b) {
        (Value::Null, _) | (_, Value::Null) => None,
        (Value::Int(x), Value::Int(y)) => Some(x == y),
        (Value::Float(x), Value::Float(y)) => Some(x == y),
        (Value::Int(x), Value::Float(y)) => Some(*x as f64 == *y),
        (Value::Float(x), Value::Int(y)) => Some(*x == *y as f64),
        (Value::Decimal(x), Value::Decimal(y)) => Some(x == y),
        (Value::Int(x), Value::Decimal(y)) | (Value::Decimal(y), Value::Int(x)) => {
            Some(Decimal::from(*x) == *y)
        }
        (Value::Float(x), Value::Decimal(y)) | (Value::Decimal(y), Value::Float(x)) => {
            Some(float_to_decimal(*x) == Some(*y))
        }
        (Value::Bool(x), Value::Bool(y)) => Some(x == y),
        (Value::Text(x), Value::Text(y)) => Some(x == y),
        (Value::Bytes(x), Value::Bytes(y)) => Some(x == y),
        (Value::Node(x), Value::Node(y)) => Some(x == y),
        (Value::Edge(x), Value::Edge(y)) => Some(x == y),
        (Value::Date(x), Value::Date(y)) => Some(x == y),
        (Value::LocalTime(x), Value::LocalTime(y)) => Some(x == y),
        (Value::Time(x), Value::Time(y)) => Some(x == y),
        (Value::LocalDateTime(x), Value::LocalDateTime(y)) => Some(x == y),
        (Value::DateTime(x), Value::DateTime(y)) => Some(x == y),
        (Value::Duration(x), Value::Duration(y)) => Some(x == y),
        (Value::Point(x), Value::Point(y)) => Some(x == y),
        // Temporal and spatial values never equal values of another type.
        (
            Value::Date(_)
            | Value::LocalTime(_)
            | Value::Time(_)
            | Value::LocalDateTime(_)
            | Value::DateTime(_)
            | Value::Duration(_)
            | Value::Point(_),
            _,
        )
        | (
            _,
            Value::Date(_)
            | Value::LocalTime(_)
            | Value::Time(_)
            | Value::LocalDateTime(_)
            | Value::DateTime(_)
            | Value::Duration(_)
            | Value::Point(_),
        ) => Some(false),
        (Value::List(x), Value::List(y)) => {
            if x.len() != y.len() {
                return Some(false);
            }
            let mut unknown = false;
            for (item_a, item_b) in x.iter().zip(y.iter()) {
                match value_equals(item_a, item_b) {
                    Some(true) => {}
                    Some(false) => return Some(false),
                    None => unknown = true,
                }
            }
            if unknown { None } else { Some(true) }
        }
        (Value::Map(x), Value::Map(y)) => {
            // Maps equal when they have the same keys and equal values;
            // `{k: null}` is not equal to `{}`.
            if x.len() != y.len() {
                return Some(false);
            }
            let mut unknown = false;
            for (key, value) in x.iter() {
                let Some((_, other)) = y.iter().find(|(name, _)| name == key) else {
                    return Some(false);
                };
                match value_equals(value, other) {
                    Some(true) => {}
                    Some(false) => return Some(false),
                    None => unknown = true,
                }
            }
            if unknown { None } else { Some(true) }
        }
        // Values of different types are never equal (not unknown).
        _ => Some(false),
    }
}

impl From<i64> for Value {
    fn from(value: i64) -> Self {
        Self::Int(value)
    }
}

impl From<f64> for Value {
    fn from(value: f64) -> Self {
        Self::Float(value)
    }
}

impl From<Decimal> for Value {
    fn from(value: Decimal) -> Self {
        Self::Decimal(value)
    }
}

impl From<bool> for Value {
    fn from(value: bool) -> Self {
        Self::Bool(value)
    }
}

impl From<&str> for Value {
    fn from(value: &str) -> Self {
        Self::Text(Arc::from(value))
    }
}

impl From<String> for Value {
    fn from(value: String) -> Self {
        Self::Text(Arc::from(value.as_str()))
    }
}

/// Encode an unsigned LEB128 varint.
pub fn encode_varint(out: &mut Vec<u8>, mut value: u64) {
    loop {
        let byte = (value & 0x7F) as u8;
        value >>= 7;
        if value == 0 {
            out.push(byte);
            return;
        }
        out.push(byte | 0x80);
    }
}

/// Decode an unsigned LEB128 varint, advancing `pos`.
pub fn decode_varint(input: &[u8], pos: &mut usize) -> Result<u64> {
    let mut value = 0u64;
    let mut shift = 0u32;
    loop {
        let byte = *input
            .get(*pos)
            .ok_or_else(|| Error::corrupt("varint runs past end of record"))?;
        *pos += 1;
        if shift >= 64 || (shift == 63 && byte > 1) {
            return Err(Error::corrupt("varint overflows 64 bits"));
        }
        value |= u64::from(byte & 0x7F) << shift;
        if byte & 0x80 == 0 {
            return Ok(value);
        }
        shift += 7;
    }
}

/// Encode an unsigned 128-bit LEB128 varint (decimal mantissas).
fn encode_varint_u128(out: &mut Vec<u8>, mut value: u128) {
    loop {
        let byte = (value & 0x7F) as u8;
        value >>= 7;
        if value == 0 {
            out.push(byte);
            return;
        }
        out.push(byte | 0x80);
    }
}

/// Decode an unsigned 128-bit LEB128 varint, advancing `pos`.
fn decode_varint_u128(input: &[u8], pos: &mut usize) -> Result<u128> {
    let mut value = 0u128;
    let mut shift = 0u32;
    loop {
        let byte = *input
            .get(*pos)
            .ok_or_else(|| Error::corrupt("varint runs past end of record"))?;
        *pos += 1;
        if shift >= 128 || (shift == 126 && byte > 3) {
            return Err(Error::corrupt("varint overflows 128 bits"));
        }
        value |= u128::from(byte & 0x7F) << shift;
        if byte & 0x80 == 0 {
            return Ok(value);
        }
        shift += 7;
    }
}

/// Zigzag-encode a signed integer for compact varint storage.
pub const fn zigzag_encode(value: i64) -> u64 {
    ((value << 1) ^ (value >> 63)) as u64
}

/// Decode a zigzag-encoded signed integer.
pub const fn zigzag_decode(value: u64) -> i64 {
    ((value >> 1) as i64) ^ -((value & 1) as i64)
}

/// Tag bytes for record values.
mod tag {
    pub const NULL: u8 = 0;
    pub const FALSE: u8 = 1;
    pub const TRUE: u8 = 2;
    pub const INT: u8 = 3;
    pub const FLOAT: u8 = 4;
    pub const TEXT: u8 = 5;
    pub const BYTES: u8 = 6;
    pub const LIST: u8 = 7;
    pub const DATE: u8 = 8;
    pub const LOCAL_TIME: u8 = 9;
    pub const TIME: u8 = 10;
    pub const LOCAL_DATETIME: u8 = 11;
    pub const DATETIME: u8 = 12;
    pub const DURATION: u8 = 13;
    pub const POINT: u8 = 14;
    pub const DECIMAL: u8 = 15;
}

/// Encode a value into a record buffer.
pub fn encode_value(out: &mut Vec<u8>, value: &Value) {
    match value {
        Value::Null => out.push(tag::NULL),
        Value::Bool(false) => out.push(tag::FALSE),
        Value::Bool(true) => out.push(tag::TRUE),
        Value::Int(value) => {
            out.push(tag::INT);
            encode_varint(out, zigzag_encode(*value));
        }
        Value::Float(value) => {
            out.push(tag::FLOAT);
            out.extend_from_slice(&value.to_bits().to_be_bytes());
        }
        Value::Decimal(value) => {
            out.push(tag::DECIMAL);
            let mantissa = value.mantissa();
            encode_varint_u128(out, ((mantissa << 1) ^ (mantissa >> 127)) as u128);
            // The scale is at most 28, so it always fits in one byte.
            out.push(value.scale() as u8);
        }
        Value::Text(value) => {
            out.push(tag::TEXT);
            encode_varint(out, value.len() as u64);
            out.extend_from_slice(value.as_bytes());
        }
        Value::Bytes(value) => {
            out.push(tag::BYTES);
            encode_varint(out, value.len() as u64);
            out.extend_from_slice(value);
        }
        Value::List(values) => {
            out.push(tag::LIST);
            encode_varint(out, values.len() as u64);
            for item in values.iter() {
                encode_value(out, item);
            }
        }
        Value::Date(date) => {
            out.push(tag::DATE);
            encode_varint(out, zigzag_encode(date.days()));
        }
        Value::LocalTime(time) => {
            out.push(tag::LOCAL_TIME);
            encode_varint(out, time.nanos() as u64);
        }
        Value::Time(time) => {
            out.push(tag::TIME);
            encode_varint(out, time.local().nanos() as u64);
            encode_varint(out, zigzag_encode(time.offset() as i64));
        }
        Value::LocalDateTime(datetime) => {
            out.push(tag::LOCAL_DATETIME);
            encode_varint(out, zigzag_encode(datetime.seconds()));
            encode_varint(out, datetime.nanos() as u64);
        }
        Value::DateTime(datetime) => {
            out.push(tag::DATETIME);
            encode_varint(out, zigzag_encode(datetime.local().seconds()));
            encode_varint(out, datetime.local().nanos() as u64);
            encode_varint(out, zigzag_encode(datetime.offset() as i64));
            match datetime.zone() {
                Some(zone) => {
                    encode_varint(out, zone.len() as u64 + 1);
                    out.extend_from_slice(zone.as_bytes());
                }
                None => encode_varint(out, 0),
            }
        }
        Value::Duration(duration) => {
            out.push(tag::DURATION);
            encode_varint(out, zigzag_encode(duration.months()));
            encode_varint(out, zigzag_encode(duration.days()));
            encode_varint(out, zigzag_encode(duration.seconds()));
            encode_varint(out, zigzag_encode(duration.nanos() as i64));
        }
        Value::Point(point) => {
            out.push(tag::POINT);
            out.extend_from_slice(&point.srid().to_le_bytes());
            out.extend_from_slice(&point.x().to_bits().to_le_bytes());
            out.extend_from_slice(&point.y().to_bits().to_le_bytes());
            out.extend_from_slice(&point.z().unwrap_or(f64::NAN).to_bits().to_le_bytes());
        }
        // Maps and entity references are engine-internal and never stored;
        // the engine validates property values before encoding.
        Value::Map(_) | Value::Node(_) | Value::Edge(_) => {
            debug_assert!(false, "attempted to encode an unstorable value");
            out.push(tag::NULL);
        }
    }
}

/// Decode a value from a record buffer, advancing `pos`.
pub fn decode_value(input: &[u8], pos: &mut usize) -> Result<Value> {
    decode_nested(input, pos, 0)
}

/// The error for lists nested deeper than any value can be: the bytes are
/// corrupt, and following them would recurse past the thread's stack.
fn too_deep() -> Error {
    Error::corrupt(format!(
        "lists nested more than {MAX_VALUE_DEPTH} levels deep in a record"
    ))
}

/// [`decode_value`] inside `depth` enclosing lists. Only this function and
/// [`decode_list`] recurse, so each level of nesting costs two small stack
/// frames rather than one frame of the scalar decoder.
fn decode_nested(input: &[u8], pos: &mut usize, depth: usize) -> Result<Value> {
    if input.get(*pos) == Some(&tag::LIST) {
        *pos += 1;
        return decode_list(input, pos, depth);
    }
    decode_scalar(input, pos)
}

/// The elements of a list whose tag was just read, inside `depth` lists.
fn decode_list(input: &[u8], pos: &mut usize, depth: usize) -> Result<Value> {
    if depth >= MAX_VALUE_DEPTH {
        return Err(too_deep());
    }
    let count = decode_varint(input, pos)? as usize;
    // Every element takes at least one byte: a corrupt count must not
    // reserve more than the record could hold.
    let mut values = Vec::with_capacity(count.min(input.len().saturating_sub(*pos)));
    for _ in 0..count {
        values.push(decode_nested(input, pos, depth + 1)?);
    }
    Ok(Value::List(Arc::from(values)))
}

/// A value other than a list.
#[inline(never)]
fn decode_scalar(input: &[u8], pos: &mut usize) -> Result<Value> {
    let byte = *input
        .get(*pos)
        .ok_or_else(|| Error::corrupt("value tag runs past end of record"))?;
    *pos += 1;
    match byte {
        tag::NULL => Ok(Value::Null),
        tag::FALSE => Ok(Value::Bool(false)),
        tag::TRUE => Ok(Value::Bool(true)),
        tag::INT => {
            let raw = decode_varint(input, pos)?;
            Ok(Value::Int(zigzag_decode(raw)))
        }
        tag::FLOAT => {
            let bytes = take(input, pos, 8)?;
            let bits = u64::from_be_bytes(bytes.try_into().expect("slice length"));
            Ok(Value::Float(f64::from_bits(bits)))
        }
        tag::DECIMAL => {
            let raw = decode_varint_u128(input, pos)?;
            let mantissa = ((raw >> 1) as i128) ^ -((raw & 1) as i128);
            let scale = take(input, pos, 1)?[0];
            Decimal::try_from_i128_with_scale(mantissa, u32::from(scale))
                .map(Value::Decimal)
                .map_err(|_| Error::corrupt("invalid decimal in record"))
        }
        tag::TEXT => {
            let len = decode_varint(input, pos)? as usize;
            let bytes = take(input, pos, len)?;
            let text = std::str::from_utf8(bytes)
                .map_err(|_| Error::corrupt("invalid UTF-8 in text value"))?;
            Ok(Value::Text(Arc::from(text)))
        }
        tag::BYTES => {
            let len = decode_varint(input, pos)? as usize;
            let bytes = take(input, pos, len)?;
            Ok(Value::Bytes(Arc::from(bytes)))
        }
        tag::DATE => {
            let days = zigzag_decode(decode_varint(input, pos)?);
            Ok(Value::Date(Date::from_days(days)))
        }
        tag::LOCAL_TIME => {
            let nanos = decode_varint(input, pos)? as i64;
            LocalTime::from_nanos(nanos)
                .map(Value::LocalTime)
                .ok_or_else(|| Error::corrupt("invalid local time in record"))
        }
        tag::TIME => {
            let nanos = decode_varint(input, pos)? as i64;
            let offset = zigzag_decode(decode_varint(input, pos)?) as i32;
            let local = LocalTime::from_nanos(nanos)
                .ok_or_else(|| Error::corrupt("invalid time in record"))?;
            Time::new(local, offset)
                .map(Value::Time)
                .ok_or_else(|| Error::corrupt("invalid time offset in record"))
        }
        tag::LOCAL_DATETIME => {
            let seconds = zigzag_decode(decode_varint(input, pos)?);
            let nanos = decode_varint(input, pos)? as i64;
            LocalDateTime::from_epoch(seconds, nanos)
                .map(Value::LocalDateTime)
                .ok_or_else(|| Error::corrupt("invalid local datetime in record"))
        }
        tag::DATETIME => {
            let seconds = zigzag_decode(decode_varint(input, pos)?);
            let nanos = decode_varint(input, pos)? as i64;
            let offset = zigzag_decode(decode_varint(input, pos)?) as i32;
            let zone_len = decode_varint(input, pos)? as usize;
            let zone = if zone_len == 0 {
                None
            } else {
                let bytes = take(input, pos, zone_len - 1)?;
                let name = std::str::from_utf8(bytes)
                    .map_err(|_| Error::corrupt("invalid UTF-8 in zone name"))?;
                Some(Arc::<str>::from(name))
            };
            let local = LocalDateTime::from_epoch(seconds, nanos)
                .ok_or_else(|| Error::corrupt("invalid datetime in record"))?;
            DateTime::new(local, offset, zone)
                .map(Value::DateTime)
                .ok_or_else(|| Error::corrupt("invalid datetime offset in record"))
        }
        tag::DURATION => {
            let months = zigzag_decode(decode_varint(input, pos)?);
            let days = zigzag_decode(decode_varint(input, pos)?);
            let seconds = zigzag_decode(decode_varint(input, pos)?);
            let nanos = zigzag_decode(decode_varint(input, pos)?);
            Duration::new(months, days, seconds, nanos)
                .map(Value::Duration)
                .ok_or_else(|| Error::corrupt("invalid duration in record"))
        }
        tag::POINT => {
            let srid = i32::from_le_bytes(take(input, pos, 4)?.try_into().expect("slice length"));
            let x = f64::from_bits(u64::from_le_bytes(
                take(input, pos, 8)?.try_into().expect("slice length"),
            ));
            let y = f64::from_bits(u64::from_le_bytes(
                take(input, pos, 8)?.try_into().expect("slice length"),
            ));
            let z = f64::from_bits(u64::from_le_bytes(
                take(input, pos, 8)?.try_into().expect("slice length"),
            ));
            let z = (!z.is_nan()).then_some(z);
            Point::new(srid, x, y, z)
                .map(Value::Point)
                .ok_or_else(|| Error::corrupt("invalid point in record"))
        }
        other => Err(Error::corrupt(format!("unknown value tag {other}"))),
    }
}

/// Advance `pos` past one encoded value without building it (no
/// allocation), checking only that the bytes it spans are present.
fn skip_value(input: &[u8], pos: &mut usize) -> Result<()> {
    skip_nested(input, pos, 0)
}

/// [`skip_value`] inside `depth` enclosing lists.
fn skip_nested(input: &[u8], pos: &mut usize, depth: usize) -> Result<()> {
    let byte = *input
        .get(*pos)
        .ok_or_else(|| Error::corrupt("value tag runs past end of record"))?;
    *pos += 1;
    let varints = match byte {
        tag::NULL | tag::FALSE | tag::TRUE => 0,
        tag::INT | tag::DATE | tag::LOCAL_TIME => 1,
        tag::TIME | tag::LOCAL_DATETIME => 2,
        tag::DURATION => 4,
        tag::FLOAT => {
            take(input, pos, 8)?;
            0
        }
        // SRID, then x, y and z.
        tag::POINT => {
            take(input, pos, 4 + 3 * 8)?;
            0
        }
        tag::DECIMAL => {
            decode_varint_u128(input, pos)?;
            take(input, pos, 1)?;
            0
        }
        tag::TEXT | tag::BYTES => {
            let len = decode_varint(input, pos)? as usize;
            take(input, pos, len)?;
            0
        }
        tag::DATETIME => {
            for _ in 0..3 {
                decode_varint(input, pos)?;
            }
            // The zone name's length plus one, zero for an offset only.
            let zone_len = decode_varint(input, pos)? as usize;
            take(input, pos, zone_len.saturating_sub(1))?;
            0
        }
        tag::LIST => {
            if depth >= MAX_VALUE_DEPTH {
                return Err(too_deep());
            }
            let count = decode_varint(input, pos)?;
            for _ in 0..count {
                skip_nested(input, pos, depth + 1)?;
            }
            0
        }
        other => return Err(Error::corrupt(format!("unknown value tag {other}"))),
    };
    for _ in 0..varints {
        decode_varint(input, pos)?;
    }
    Ok(())
}

fn take<'a>(input: &'a [u8], pos: &mut usize, len: usize) -> Result<&'a [u8]> {
    let end = pos
        .checked_add(len)
        .ok_or_else(|| Error::corrupt("record field length overflow"))?;
    let slice = input
        .get(*pos..end)
        .ok_or_else(|| Error::corrupt("record field runs past end of record"))?;
    *pos = end;
    Ok(slice)
}

/// A node record: label ids plus properties sorted by key id.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct NodeRecord {
    /// Sorted, deduplicated label ids.
    pub labels: Vec<u32>,
    /// Properties sorted by key id.
    pub props: Vec<(u32, Value)>,
}

impl NodeRecord {
    /// Encode into a record buffer.
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(8 + self.labels.len() * 2 + self.props.len() * 6);
        encode_varint(&mut out, self.labels.len() as u64);
        let mut prev = 0u32;
        for label in &self.labels {
            encode_varint(&mut out, u64::from(label - prev));
            prev = *label;
        }
        encode_props(&mut out, &self.props);
        out
    }

    /// Decode from a record buffer.
    pub fn decode(bytes: &[u8]) -> Result<Self> {
        let mut pos = 0usize;
        let label_count = decode_varint(bytes, &mut pos)? as usize;
        // Each label takes at least a byte; the count itself may be corrupt.
        let mut labels = Vec::with_capacity(label_count.min(bytes.len() - pos));
        let mut prev = 0u32;
        for _ in 0..label_count {
            let label = decode_id_delta(bytes, &mut pos, prev, "label")?;
            labels.push(label);
            prev = label;
        }
        let props = decode_props(bytes, &mut pos)?;
        if pos != bytes.len() {
            return Err(Error::corrupt("trailing bytes after node record"));
        }
        Ok(Self { labels, props })
    }

    /// Read one property straight from an encoded node record, decoding
    /// only that value: cheaper than [`Self::decode`] when a query reads a
    /// few properties of many nodes.
    ///
    /// # Arguments
    ///
    /// * `bytes` - An encoded node record
    /// * `key_id` - The property key to read
    ///
    /// # Returns
    ///
    /// The value, or `None` when the node has no such property
    ///
    /// # Errors
    ///
    /// Returns a corruption error when the record is malformed up to and
    /// including the property.
    pub fn property_in(bytes: &[u8], key_id: u32) -> Result<Option<Value>> {
        let mut pos = 0usize;
        let label_count = decode_varint(bytes, &mut pos)?;
        for _ in 0..label_count {
            decode_varint(bytes, &mut pos)?;
        }
        find_encoded_property(bytes, &mut pos, key_id)
    }

    /// Whether an encoded node record carries `label_id`, reading only the
    /// labels up to it.
    ///
    /// # Arguments
    ///
    /// * `bytes` - An encoded node record
    /// * `label_id` - The label to look for
    ///
    /// # Returns
    ///
    /// Whether the node has the label
    ///
    /// # Errors
    ///
    /// Returns a corruption error when the label list is malformed.
    pub fn has_label_in(bytes: &[u8], label_id: u32) -> Result<bool> {
        let mut pos = 0usize;
        let label_count = decode_varint(bytes, &mut pos)?;
        let mut label = 0u32;
        for _ in 0..label_count {
            label = decode_id_delta(bytes, &mut pos, label, "label")?;
            if label >= label_id {
                return Ok(label == label_id);
            }
        }
        Ok(false)
    }

    /// Property lookup by key id.
    pub fn get(&self, key_id: u32) -> Option<&Value> {
        self.props
            .binary_search_by_key(&key_id, |(key, _)| *key)
            .ok()
            .map(|idx| &self.props[idx].1)
    }

    /// Insert or replace a property, keeping the map sorted.
    pub fn set(&mut self, key_id: u32, value: Value) {
        match self.props.binary_search_by_key(&key_id, |(key, _)| *key) {
            Ok(idx) => self.props[idx].1 = value,
            Err(idx) => self.props.insert(idx, (key_id, value)),
        }
    }

    /// Remove a property, returning whether it existed.
    pub fn remove(&mut self, key_id: u32) -> bool {
        match self.props.binary_search_by_key(&key_id, |(key, _)| *key) {
            Ok(idx) => {
                self.props.remove(idx);
                true
            }
            Err(_) => false,
        }
    }
}

/// An edge record: type, endpoints, and properties sorted by key id.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct EdgeRecord {
    /// Edge type id (never 0).
    pub edge_type: u32,
    /// Source node id.
    pub src: u64,
    /// Destination node id.
    pub dst: u64,
    /// Properties sorted by key id.
    pub props: Vec<(u32, Value)>,
}

impl EdgeRecord {
    /// Encode into a record buffer.
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(24 + self.props.len() * 6);
        encode_varint(&mut out, u64::from(self.edge_type));
        encode_varint(&mut out, self.src);
        encode_varint(&mut out, self.dst);
        encode_props(&mut out, &self.props);
        out
    }

    /// Decode from a record buffer.
    pub fn decode(bytes: &[u8]) -> Result<Self> {
        let mut pos = 0usize;
        let edge_type = u32::try_from(decode_varint(bytes, &mut pos)?)
            .map_err(|_| Error::corrupt("edge type out of range"))?;
        let src = decode_varint(bytes, &mut pos)?;
        let dst = decode_varint(bytes, &mut pos)?;
        let props = decode_props(bytes, &mut pos)?;
        if pos != bytes.len() {
            return Err(Error::corrupt("trailing bytes after edge record"));
        }
        Ok(Self {
            edge_type,
            src,
            dst,
            props,
        })
    }

    /// Read one property straight from an encoded edge record, decoding
    /// only that value (see [`NodeRecord::property_in`]).
    ///
    /// # Arguments
    ///
    /// * `bytes` - An encoded edge record
    /// * `key_id` - The property key to read
    ///
    /// # Returns
    ///
    /// The value, or `None` when the relationship has no such property
    ///
    /// # Errors
    ///
    /// Returns a corruption error when the record is malformed up to and
    /// including the property.
    pub fn property_in(bytes: &[u8], key_id: u32) -> Result<Option<Value>> {
        let mut pos = 0usize;
        // Type, source and destination.
        for _ in 0..3 {
            decode_varint(bytes, &mut pos)?;
        }
        find_encoded_property(bytes, &mut pos, key_id)
    }

    /// Property lookup by key id.
    pub fn get(&self, key_id: u32) -> Option<&Value> {
        self.props
            .binary_search_by_key(&key_id, |(key, _)| *key)
            .ok()
            .map(|idx| &self.props[idx].1)
    }

    /// Insert or replace a property, keeping the map sorted.
    pub fn set(&mut self, key_id: u32, value: Value) {
        match self.props.binary_search_by_key(&key_id, |(key, _)| *key) {
            Ok(idx) => self.props[idx].1 = value,
            Err(idx) => self.props.insert(idx, (key_id, value)),
        }
    }

    /// Remove a property, returning whether it existed.
    pub fn remove(&mut self, key_id: u32) -> bool {
        match self.props.binary_search_by_key(&key_id, |(key, _)| *key) {
            Ok(idx) => {
                self.props.remove(idx);
                true
            }
            Err(_) => false,
        }
    }
}

fn encode_props(out: &mut Vec<u8>, props: &[(u32, Value)]) {
    encode_varint(out, props.len() as u64);
    let mut prev = 0u32;
    for (key, value) in props {
        encode_varint(out, u64::from(key - prev));
        prev = *key;
        encode_value(out, value);
    }
}

/// The next id of an ascending, delta-encoded id list (labels or property
/// keys) after `prev`.
fn decode_id_delta(bytes: &[u8], pos: &mut usize, prev: u32, field: &str) -> Result<u32> {
    let delta = decode_varint(bytes, pos)?;
    let delta =
        u32::try_from(delta).map_err(|_| Error::corrupt(format!("{field} delta out of range")))?;
    prev.checked_add(delta)
        .ok_or_else(|| Error::corrupt(format!("{field} id overflow")))
}

/// The value under `key_id` in the encoded property list at `pos`. Keys are
/// stored in ascending order, so the scan stops at the first larger key and
/// skips the values before it without building them.
fn find_encoded_property(bytes: &[u8], pos: &mut usize, key_id: u32) -> Result<Option<Value>> {
    let count = decode_varint(bytes, pos)?;
    let mut key = 0u32;
    for _ in 0..count {
        key = decode_id_delta(bytes, pos, key, "key")?;
        match key.cmp(&key_id) {
            std::cmp::Ordering::Less => skip_value(bytes, pos)?,
            std::cmp::Ordering::Equal => return decode_value(bytes, pos).map(Some),
            std::cmp::Ordering::Greater => return Ok(None),
        }
    }
    Ok(None)
}

fn decode_props(bytes: &[u8], pos: &mut usize) -> Result<Vec<(u32, Value)>> {
    let count = decode_varint(bytes, pos)? as usize;
    // Each property takes at least two bytes; the count may be corrupt.
    let mut props = Vec::with_capacity(count.min(bytes.len().saturating_sub(*pos) / 2));
    let mut prev = 0u32;
    for _ in 0..count {
        let key = decode_id_delta(bytes, pos, prev, "key")?;
        let value = decode_value(bytes, pos)?;
        props.push((key, value));
        prev = key;
    }
    Ok(props)
}

/// Order-preserving type tags for index keys.
mod index_tag {
    pub const NULL: u8 = 0;
    pub const FALSE: u8 = 1;
    pub const TRUE: u8 = 2;
    pub const INT: u8 = 3;
    pub const FLOAT: u8 = 4;
    pub const TEXT: u8 = 5;
    pub const BYTES: u8 = 6;
    pub const LIST: u8 = 7;
    pub const DATE: u8 = 8;
    pub const LOCAL_TIME: u8 = 9;
    pub const TIME: u8 = 10;
    pub const LOCAL_DATETIME: u8 = 11;
    pub const DATETIME: u8 = 12;
    pub const DURATION: u8 = 13;
    pub const POINT: u8 = 14;
    pub const DECIMAL: u8 = 15;
}

/// Encode a value so that byte order equals value order.
///
/// Text and byte strings escape `0x00` as `0x00 0xFF` and terminate with
/// `0x00 0x01`, which keeps prefix-free ordering for composite keys.
pub fn encode_index_key(out: &mut Vec<u8>, value: &Value) {
    encode_index_key_with(out, value, &mut encode_number_key);
}

/// Encode a value as [`encode_index_key`] does, except that every number in
/// it, at any depth of lists, is handed to `number` to encode in its place.
/// Unique-index checks use this to try each numeric type an equal number
/// may be stored as.
///
/// # Arguments
///
/// * `out` - The key being built; `number` appends to it
/// * `value` - The value to encode
/// * `number` - Called with `out` and each number, in key order
pub fn encode_index_key_with<F>(out: &mut Vec<u8>, value: &Value, number: &mut F)
where
    F: FnMut(&mut Vec<u8>, &Value),
{
    match value {
        Value::Null => out.push(index_tag::NULL),
        Value::Bool(false) => out.push(index_tag::FALSE),
        Value::Bool(true) => out.push(index_tag::TRUE),
        Value::Int(_) | Value::Float(_) | Value::Decimal(_) => number(out, value),
        Value::Text(value) => {
            out.push(index_tag::TEXT);
            encode_escaped(out, value.as_bytes());
        }
        Value::Bytes(value) => {
            out.push(index_tag::BYTES);
            encode_escaped(out, value);
        }
        Value::List(values) => {
            out.push(index_tag::LIST);
            for item in values.iter() {
                encode_index_key_with(out, item, number);
            }
            out.extend_from_slice(&[0x00, 0x01]);
        }
        Value::Date(date) => {
            out.push(index_tag::DATE);
            encode_ordered_i128(out, date.days() as i128);
        }
        Value::LocalTime(time) => {
            out.push(index_tag::LOCAL_TIME);
            encode_ordered_i128(out, time.nanos() as i128);
        }
        Value::Time(time) => {
            out.push(index_tag::TIME);
            encode_ordered_i128(out, time.utc_nanos() as i128);
            encode_ordered_i128(out, time.offset() as i128);
        }
        Value::LocalDateTime(datetime) => {
            out.push(index_tag::LOCAL_DATETIME);
            encode_ordered_i128(out, datetime.epoch_nanos());
        }
        Value::DateTime(datetime) => {
            out.push(index_tag::DATETIME);
            encode_ordered_i128(out, datetime.instant_nanos());
            encode_ordered_i128(out, datetime.offset() as i128);
            encode_escaped(out, datetime.zone().unwrap_or_default().as_bytes());
        }
        Value::Duration(duration) => {
            out.push(index_tag::DURATION);
            // Durations order by their normalized length; the components
            // break ties so the encoding stays total and stable.
            encode_ordered_i128(out, duration.normalized_nanos());
            encode_ordered_i128(out, duration.months() as i128);
            encode_ordered_i128(out, duration.days() as i128);
            encode_ordered_i128(out, duration.seconds() as i128);
            encode_ordered_i128(out, duration.nanos() as i128);
        }
        Value::Point(point) => {
            out.push(index_tag::POINT);
            encode_ordered_i128(out, point.srid() as i128);
            encode_ordered_float(out, point.x());
            encode_ordered_float(out, point.y());
            match point.z() {
                Some(z) => {
                    out.push(1);
                    encode_ordered_float(out, z);
                }
                None => out.push(0),
            }
        }
        Value::Map(_) | Value::Node(_) | Value::Edge(_) => {
            debug_assert!(false, "attempted to index an unstorable value");
            out.push(index_tag::NULL);
        }
    }
}

/// The index key of a number; other values encode nothing.
fn encode_number_key(out: &mut Vec<u8>, value: &Value) {
    match value {
        Value::Int(value) => {
            out.push(index_tag::INT);
            let flipped = (*value as u64) ^ (1u64 << 63);
            out.extend_from_slice(&flipped.to_be_bytes());
        }
        Value::Float(value) => {
            out.push(index_tag::FLOAT);
            encode_ordered_float(out, *value);
        }
        Value::Decimal(value) => {
            out.push(index_tag::DECIMAL);
            encode_ordered_decimal(out, *value);
        }
        _ => debug_assert!(false, "encode_number_key takes numbers only"),
    }
}

/// A half-open range `[start, end)` of encoded index keys; `None` is unbounded.
pub type KeyRange = (Vec<u8>, Option<Vec<u8>>);

/// Index key ranges that hold every stored value equal to `value` under
/// Cypher equality.
///
/// Numbers match across `Int` and `Float` (and both float zeros). List keys
/// are not prefix-free and lists compare equal across numeric types, so list
/// lookups return a superset that callers must re-check; every other lookup
/// is exact.
///
/// # Arguments
///
/// * `value` - The value an indexed property must equal
///
/// # Returns
///
/// The ranges to scan, disjoint and in ascending key order; empty when
/// nothing can be equal (null, NaN, or a value that cannot be stored as a
/// property)
pub fn equality_key_ranges(value: &Value) -> smallvec::SmallVec<[KeyRange; 4]> {
    let mut ranges = smallvec::SmallVec::new();
    match value {
        Value::Null | Value::Map(_) | Value::Node(_) | Value::Edge(_) => {}
        Value::Float(float) if float.is_nan() => {}
        Value::Int(int) => {
            ranges.push(exact_key_range(value));
            ranges.push(exact_key_range(&Value::Float(*int as f64)));
            if *int == 0 {
                ranges.push(exact_key_range(&Value::Float(-0.0)));
            }
            ranges.push(exact_key_range(&Value::Decimal(Decimal::from(*int))));
        }
        Value::Float(float) => {
            ranges.push(exact_key_range(value));
            if *float == 0.0 {
                ranges.push(exact_key_range(&Value::Float(-float)));
            }
            if let Some((first, last)) = ints_equal_to(*float) {
                let (start, _) = exact_key_range(&Value::Int(first));
                let (_, end) = exact_key_range(&Value::Int(last));
                ranges.push((start, end));
            }
            if let Some(decimal) = float_to_decimal(*float) {
                ranges.push(exact_key_range(&Value::Decimal(decimal)));
            }
        }
        Value::Decimal(decimal) => {
            ranges.push(exact_key_range(value));
            if let Some(int) = decimal_to_int(*decimal) {
                ranges.push(exact_key_range(&Value::Int(int)));
            }
            if let Some(float) = decimal_to_float(*decimal) {
                ranges.push(exact_key_range(&Value::Float(float)));
                if float == 0.0 {
                    ranges.push(exact_key_range(&Value::Float(-0.0)));
                }
            }
        }
        Value::List(items) if items.iter().any(contains_number) => {
            ranges.push((vec![index_tag::LIST], Some(vec![index_tag::LIST + 1])));
        }
        Value::Bool(_)
        | Value::Text(_)
        | Value::Bytes(_)
        | Value::List(_)
        | Value::Date(_)
        | Value::LocalTime(_)
        | Value::Time(_)
        | Value::LocalDateTime(_)
        | Value::DateTime(_)
        | Value::Duration(_)
        | Value::Point(_) => ranges.push(exact_key_range(value)),
    }
    ranges.sort_unstable_by(|a: &KeyRange, b: &KeyRange| a.0.cmp(&b.0));
    ranges
}

/// The range of keys that start with the encoding of `value`.
fn exact_key_range(value: &Value) -> KeyRange {
    let mut start = Vec::with_capacity(16);
    encode_index_key(&mut start, value);
    let end = prefix_successor(&start);
    (start, end)
}

/// The smallest byte string greater than every string starting with
/// `prefix`, or `None` when no such string exists (all bytes `0xFF`).
fn prefix_successor(prefix: &[u8]) -> Option<Vec<u8>> {
    let last = prefix.iter().rposition(|byte| *byte != 0xFF)?;
    let mut end = prefix[..=last].to_vec();
    end[last] += 1;
    Some(end)
}

/// The inclusive range of integers `i` with `i as f64 == value`, if any.
fn ints_equal_to(value: f64) -> Option<(i64, i64)> {
    const TWO_POW_63: f64 = 9_223_372_036_854_775_808.0;
    const TWO_POW_53: f64 = 9_007_199_254_740_992.0;
    if value.fract() != 0.0 || !(-TWO_POW_63..=TWO_POW_63).contains(&value) {
        return None;
    }
    // `as` saturates for out-of-range floats, so 2^63 maps to `i64::MAX`.
    let center = value as i64;
    if value.abs() < TWO_POW_53 {
        return Some((center, center));
    }
    // From 2^53 on, neighbouring integers round to the same float; adjacent
    // floats are at most 2^11 apart below 2^63.
    let first = (center.saturating_sub(2048)..=center).find(|int| *int as f64 == value)?;
    let last = (center..=center.saturating_add(2048))
        .rev()
        .find(|int| *int as f64 == value)?;
    Some((first, last))
}

/// Whether a value is a number or a list that contains one at any depth.
fn contains_number(value: &Value) -> bool {
    match value {
        Value::Int(_) | Value::Float(_) | Value::Decimal(_) => true,
        Value::List(items) => items.iter().any(contains_number),
        _ => false,
    }
}

/// Encode a signed integer so that byte order matches numeric order.
fn encode_ordered_i128(out: &mut Vec<u8>, value: i128) {
    let flipped = (value as u128) ^ (1u128 << 127);
    out.extend_from_slice(&flipped.to_be_bytes());
}

/// Encode a decimal as its floor (order-preserving `i128`) followed by its
/// fraction in units of `10^-28` (big-endian `u128`, always non-negative).
/// Equal decimals encode identically whatever their scale.
fn encode_ordered_decimal(out: &mut Vec<u8>, value: Decimal) {
    let floor = value.floor();
    let fraction = value - floor;
    let integer = floor.mantissa() / 10i128.pow(floor.scale());
    let units =
        fraction.mantissa().unsigned_abs() * 10u128.pow(Decimal::MAX_SCALE - fraction.scale());
    encode_ordered_i128(out, integer);
    out.extend_from_slice(&units.to_be_bytes());
}

/// Encode a float with the usual sign-flipping trick; NaN sorts last.
///
/// NaNs are canonicalized to the positive quiet NaN first: the sign bit of
/// an arithmetic NaN is platform-dependent (`0.0 / 0.0` is negative on x86),
/// and without canonicalization a negative NaN would encode smallest.
fn encode_ordered_float(out: &mut Vec<u8>, value: f64) {
    let bits = if value.is_nan() {
        f64::NAN.to_bits()
    } else {
        value.to_bits()
    };
    let flipped = if bits >> 63 == 1 {
        !bits
    } else {
        bits ^ (1u64 << 63)
    };
    out.extend_from_slice(&flipped.to_be_bytes());
}

fn encode_escaped(out: &mut Vec<u8>, bytes: &[u8]) {
    for byte in bytes {
        if *byte == 0x00 {
            out.extend_from_slice(&[0x00, 0xFF]);
        } else {
            out.push(*byte);
        }
    }
    out.extend_from_slice(&[0x00, 0x01]);
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn ints_equal_to_covers_rounding_neighbours() {
        assert_eq!(ints_equal_to(3.0), Some((3, 3)));
        assert_eq!(ints_equal_to(-0.0), Some((0, 0)));
        assert_eq!(ints_equal_to(0.5), None);
        assert_eq!(ints_equal_to(f64::INFINITY), None);
        let two_pow_53 = 1i64 << 53;
        assert_eq!(
            ints_equal_to(two_pow_53 as f64),
            Some((two_pow_53, two_pow_53 + 1))
        );
        let (_, last) = ints_equal_to(9_223_372_036_854_775_808.0).expect("2^63");
        assert_eq!(last, i64::MAX);
    }

    #[test]
    fn equality_ranges_skip_values_equal_to_nothing() {
        assert!(equality_key_ranges(&Value::Null).is_empty());
        assert!(equality_key_ranges(&Value::Float(f64::NAN)).is_empty());
        assert!(equality_key_ranges(&Value::Node(1)).is_empty());
        assert_eq!(equality_key_ranges(&Value::from("x")).len(), 1);
        assert_eq!(equality_key_ranges(&Value::Int(0)).len(), 4);
    }

    #[test]
    fn nesting_counts_list_and_map_levels() {
        let list = |items: Vec<Value>| Value::List(items.into());
        let scalar = Value::Int(1);
        let flat = list(vec![scalar.clone()]);
        let in_map = Value::Map(vec![(Arc::<str>::from("k"), flat.clone())].into());
        assert!(!scalar.nests_deeper_than(0));
        assert!(list(Vec::new()).nests_deeper_than(0));
        assert!(!list(Vec::new()).nests_deeper_than(1));
        assert!(flat.nests_deeper_than(0));
        assert!(!flat.nests_deeper_than(1));
        assert!(in_map.nests_deeper_than(1));
        assert!(!in_map.nests_deeper_than(2));
        let mut deep = scalar;
        for _ in 0..MAX_VALUE_DEPTH {
            deep = list(vec![deep]);
        }
        assert!(!deep.nests_deeper_than(MAX_VALUE_DEPTH));
        assert!(list(vec![deep]).nests_deeper_than(MAX_VALUE_DEPTH));
    }

    #[test]
    fn decimal_keeps_value_size() {
        assert_eq!(size_of::<Value>(), 40);
    }

    fn decimal(text: &str) -> Decimal {
        Decimal::from_str_exact(text).expect("decimal literal")
    }

    #[test]
    fn decimal_keys_ignore_scale() {
        let mut one = Vec::new();
        let mut one_point_zero_zero = Vec::new();
        encode_index_key(&mut one, &Value::Decimal(decimal("1")));
        encode_index_key(&mut one_point_zero_zero, &Value::Decimal(decimal("1.00")));
        assert_eq!(one, one_point_zero_zero);
    }

    #[test]
    fn decimal_record_keeps_scale() {
        let value = Value::Decimal(decimal("-12.50"));
        let mut buf = Vec::new();
        encode_value(&mut buf, &value);
        let decoded = decode_value(&buf, &mut 0).expect("decode");
        assert_eq!(format!("{decoded:?}"), format!("{value:?}"));
    }

    #[test]
    fn decimal_record_rejects_bad_scale() {
        let buf = [tag::DECIMAL, 2, 29];
        assert!(decode_value(&buf, &mut 0).is_err());
    }

    #[test]
    fn floats_equal_their_shortest_decimal() {
        assert_eq!(float_to_decimal(0.1), Some(decimal("0.1")));
        assert_eq!(float_to_decimal(f64::NAN), None);
        assert_eq!(float_to_decimal(1e-30), None);
        assert_eq!(float_to_decimal(1e30), None);
        assert_eq!(decimal_to_float(decimal("0.10")), Some(0.1));
        // No float's shortest text is 0.1000000000000000001.
        assert_eq!(decimal_to_float(decimal("0.1000000000000000001")), None);
        assert_eq!(decimal_to_int(decimal("7.000")), Some(7));
        assert_eq!(decimal_to_int(decimal("7.5")), None);
        let point_one = Value::Decimal(decimal("0.1"));
        assert_eq!(value_equals(&Value::Float(0.1), &point_one), Some(true));
        assert_eq!(
            value_equals(&Value::Int(1), &Value::Decimal(decimal("1.0"))),
            Some(true)
        );
        assert_eq!(
            value_equals(&Value::Float(0.1 + 0.2), &Value::Decimal(decimal("0.3"))),
            Some(false)
        );
    }

    #[test]
    fn decimal_ranges_reach_every_equal_number() {
        // 1.0m equals Int 1 and Float 1.0; 0m also equals -0.0.
        assert_eq!(
            equality_key_ranges(&Value::Decimal(decimal("1.0"))).len(),
            3
        );
        assert_eq!(equality_key_ranges(&Value::Decimal(decimal("0"))).len(), 4);
        assert_eq!(
            equality_key_ranges(&Value::Decimal(decimal("0.5"))).len(),
            2
        );
        assert_eq!(equality_key_ranges(&Value::Float(0.5)).len(), 2);
    }

    #[test]
    fn decimal_text_drops_negative_zero_sign() {
        assert_eq!(decimal_text(-decimal("0.00")), "0.00");
        assert_eq!(decimal_text(decimal("-1.50")), "-1.50");
    }

    #[test]
    fn parse_decimal_keeps_what_fits() {
        assert_eq!(
            parse_decimal("-12.50").map(|d| d.to_string()),
            Some("-12.50".into())
        );
        assert_eq!(parse_decimal("+.5"), Some(decimal("0.5")));
        assert_eq!(parse_decimal("5."), Some(decimal("5")));
        let padded = parse_decimal("1.500000000000000000000000000000").expect("fits");
        assert_eq!(padded.scale(), 28);
        assert_eq!(padded, decimal("1.5"));
        let wide = parse_decimal("792281625142643375935439503.3500").expect("fits");
        assert_eq!(wide.to_string(), "792281625142643375935439503.35");
        assert_eq!(
            parse_decimal(".0000000000000000000000000000000").map(|d| d.scale()),
            Some(28)
        );
        for rejected in [
            "",
            ".",
            "+",
            "-.",
            "1e3",
            "1_000",
            " 1",
            "1.2.3",
            "--1",
            "0x10",
            "0.00000000000000000000000000001",
            "79228162514264337593543950336",
        ] {
            assert_eq!(parse_decimal(rejected), None, "{rejected:?}");
        }
    }

    #[test]
    fn rounded_decimals_of_tiny_floats() {
        assert_eq!(float_to_rounded_decimal(0.1), Some(decimal("0.1")));
        assert_eq!(
            float_to_rounded_decimal(4e-29).map(|d| d.to_string()),
            Some("0".into())
        );
        assert_eq!(
            float_to_rounded_decimal(5e-29),
            Some(decimal("0.0000000000000000000000000001"))
        );
        assert_eq!(
            float_to_rounded_decimal(-5e-29),
            Some(-decimal("0.0000000000000000000000000001"))
        );
        // `5e-324` prints 326 characters, past the stack buffer.
        assert_eq!(float_to_rounded_decimal(5e-324), Some(Decimal::ZERO));
        assert_eq!(float_to_rounded_decimal(1e29), None);
        assert_eq!(float_to_rounded_decimal(f64::NAN), None);
        assert_eq!(float_to_rounded_decimal(f64::NEG_INFINITY), None);
    }

    #[test]
    fn stack_text_fails_past_its_buffer() {
        assert_eq!(
            StackText::of("x".repeat(64)).map(|t| t.as_str().len()),
            Some(64)
        );
        assert!(StackText::of("x".repeat(65)).is_none());
        assert_eq!(StackText::of(1.5).expect("fits").as_str(), "1.5");
    }

    #[test]
    fn numeric_types_break_order_ties() {
        use std::cmp::Ordering::{Equal, Greater, Less};
        let one = [
            Value::Int(1),
            Value::Float(1.0),
            Value::Decimal(decimal("1.0")),
        ];
        assert_eq!(numeric_type_cmp(&one[0], &one[1]), Less);
        assert_eq!(numeric_type_cmp(&one[2], &one[1]), Greater);
        assert_eq!(
            numeric_type_cmp(&one[2], &Value::Decimal(decimal("1.00"))),
            Equal
        );
        let list = |items: &[Value]| Value::List(Arc::from(items.to_vec()));
        assert_eq!(
            numeric_type_cmp(
                &list(&[Value::Int(2), one[1].clone()]),
                &list(&[Value::Int(2), one[0].clone()])
            ),
            Greater
        );
        assert_eq!(
            numeric_type_cmp(&Value::from("a"), &Value::from("b")),
            Equal
        );
        assert_eq!(first_difference([Equal, Less, Greater].into_iter()), Less);
        assert_eq!(first_difference(std::iter::empty()), Equal);
    }

    #[test]
    fn encode_with_hands_over_nested_numbers_in_order() {
        let value = Value::List(Arc::from(vec![
            Value::Int(1),
            Value::from("a"),
            Value::Decimal(decimal("2.5")),
        ]));
        let mut seen = Vec::new();
        let mut custom = Vec::new();
        encode_index_key_with(
            &mut custom,
            &value,
            &mut |out: &mut Vec<u8>, number: &Value| {
                seen.push(number.clone());
                encode_index_key(out, number);
            },
        );
        assert_eq!(seen, [Value::Int(1), Value::Decimal(decimal("2.5"))]);
        let mut plain = Vec::new();
        encode_index_key(&mut plain, &value);
        assert_eq!(custom, plain);
    }

    /// The exact order of two plain decimal texts (`-12.5`, `0.001`).
    fn plain_text_cmp(a: &str, b: &str) -> std::cmp::Ordering {
        fn parts(text: &str) -> (bool, &str, &str) {
            let unsigned = text.strip_prefix('-').unwrap_or(text);
            let (whole, fraction) = unsigned.split_once('.').unwrap_or((unsigned, ""));
            let (whole, fraction) = (
                whole.trim_start_matches('0'),
                fraction.trim_end_matches('0'),
            );
            let zero = whole.is_empty() && fraction.is_empty();
            (text.starts_with('-') && !zero, whole, fraction)
        }
        let (a_negative, a_whole, a_fraction) = parts(a);
        let (b_negative, b_whole, b_fraction) = parts(b);
        let magnitude = a_whole
            .len()
            .cmp(&b_whole.len())
            .then(a_whole.cmp(b_whole))
            .then(a_fraction.cmp(b_fraction));
        match (a_negative, b_negative) {
            (false, false) => magnitude,
            (true, true) => magnitude.reverse(),
            (false, true) => std::cmp::Ordering::Greater,
            (true, false) => std::cmp::Ordering::Less,
        }
    }

    /// Floats in every region the float-decimal conversions treat apart:
    /// ordinary, beyond the decimal range, and nearer zero than 28 places.
    fn float_strategy() -> impl Strategy<Value = f64> {
        prop_oneof![
            any::<f64>(),
            -1e3f64..1e3,
            -1e29f64..1e29,
            -1e-20f64..1e-20,
            (any::<i32>(), -40i32..20)
                .prop_map(|(mantissa, exponent)| { f64::from(mantissa) * 10f64.powi(exponent) }),
        ]
    }

    /// Whether one of `ranges` holds the index key of `value`.
    fn ranges_reach(ranges: &[KeyRange], value: &Value) -> bool {
        let mut key = Vec::new();
        encode_index_key(&mut key, value);
        ranges
            .iter()
            .any(|(start, end)| key >= *start && end.as_ref().is_none_or(|end| key < *end))
    }

    fn decimal_strategy() -> impl Strategy<Value = Decimal> {
        let bound = (1i128 << 96) - 1;
        (-bound..=bound, 0u32..=Decimal::MAX_SCALE).prop_map(|(mantissa, scale)| {
            Decimal::try_from_i128_with_scale(mantissa, scale).expect("96-bit mantissa")
        })
    }

    proptest! {
        #[test]
        fn ints_equal_to_contains_every_rounding_int(int in any::<i64>()) {
            let (first, last) = ints_equal_to(int as f64).expect("integral");
            prop_assert!(first <= int && int <= last);
            prop_assert_eq!(first as f64, int as f64);
            prop_assert_eq!(last as f64, int as f64);
            prop_assert!(first == i64::MIN || (first - 1) as f64 != int as f64);
            prop_assert!(last == i64::MAX || (last + 1) as f64 != int as f64);
        }
    }

    fn value_strategy() -> impl Strategy<Value = Value> {
        let leaf = prop_oneof![
            Just(Value::Null),
            any::<bool>().prop_map(Value::Bool),
            any::<i64>().prop_map(Value::Int),
            any::<f64>().prop_map(Value::Float),
            decimal_strategy().prop_map(Value::Decimal),
            "\\PC{0,20}".prop_map(|s| Value::Text(Arc::from(s.as_str()))),
            prop::collection::vec(any::<u8>(), 0..20).prop_map(|b| Value::Bytes(Arc::from(b))),
        ];
        leaf.prop_recursive(2, 16, 4, |inner| {
            prop::collection::vec(inner, 0..4).prop_map(|values| Value::List(Arc::from(values)))
        })
    }

    proptest! {
        #[test]
        fn value_roundtrip(value in value_strategy()) {
            let mut buf = Vec::new();
            encode_value(&mut buf, &value);
            let mut pos = 0;
            let decoded = decode_value(&buf, &mut pos).expect("decode");
            prop_assert_eq!(pos, buf.len());
            // Compare re-encoded bytes: NaN floats are not `PartialEq`.
            let mut reencoded = Vec::new();
            encode_value(&mut reencoded, &decoded);
            prop_assert_eq!(reencoded, buf);
        }

        #[test]
        fn varint_u128_roundtrip(value in any::<u128>()) {
            let mut buf = Vec::new();
            encode_varint_u128(&mut buf, value);
            let mut pos = 0;
            prop_assert_eq!(decode_varint_u128(&buf, &mut pos).expect("decode"), value);
            prop_assert_eq!(pos, buf.len());
        }

        #[test]
        fn decimal_keys_are_order_preserving(a in decimal_strategy(), b in decimal_strategy()) {
            let mut ka = Vec::new();
            let mut kb = Vec::new();
            encode_index_key(&mut ka, &Value::Decimal(a));
            encode_index_key(&mut kb, &Value::Decimal(b));
            prop_assert_eq!(ka.cmp(&kb), a.cmp(&b));
        }

        #[test]
        fn float_decimal_order_agrees_with_equality(
            float in any::<f64>(),
            decimal in decimal_strategy(),
        ) {
            let (a, b) = (Value::Float(float), Value::Decimal(decimal));
            let equal = value_equals(&a, &b) == Some(true);
            prop_assert_eq!(a.cmp(&b) == std::cmp::Ordering::Equal, equal);
            prop_assert_eq!(a.cmp(&b), b.cmp(&a).reverse());
            // Every float equal to a decimal is reached by an index seek.
            if equal {
                let mut key = Vec::new();
                encode_index_key(&mut key, &a);
                let ranges = equality_key_ranges(&b);
                let reached = ranges
                    .iter()
                    .any(|(start, end)| key >= *start && end.as_ref().is_none_or(|end| key < *end));
                prop_assert!(reached);
            }
        }

        #[test]
        fn equality_ranges_ascend_without_overlap(value in value_strategy()) {
            let ranges = equality_key_ranges(&value);
            for pair in ranges.windows(2) {
                let end = pair[0].1.as_ref().expect("only the last range may be unbounded");
                prop_assert!(*end <= pair[1].0);
            }
        }

        #[test]
        fn floats_survive_a_decimal_round_trip(float in float_strategy()) {
            if let Some(decimal) = float_to_decimal(float) {
                prop_assert_eq!(decimal_to_f64(decimal), float);
                prop_assert_eq!(decimal_to_float(decimal), Some(float));
                let (a, b) = (Value::Float(float), Value::Decimal(decimal));
                prop_assert!(ranges_reach(&equality_key_ranges(&a), &b));
                prop_assert!(ranges_reach(&equality_key_ranges(&b), &a));
            }
        }

        #[test]
        fn float_decimal_order_is_exact(
            float in float_strategy(),
            decimal in decimal_strategy(),
            offset in -2i128..=2,
        ) {
            prop_assume!(float.is_finite());
            // Besides an arbitrary decimal, one on the 28-place grid right
            // next to the float, where the order is decided by its digits
            // past the 28th.
            let grid = (float * 1e28).clamp(-7.9e28, 7.9e28) as i128 + offset;
            let near = Decimal::try_from_i128_with_scale(grid, 28).expect("in range");
            for decimal in [decimal, near] {
                let (a, b) = (Value::Float(float), Value::Decimal(decimal));
                prop_assert_eq!(
                    a.cmp(&b),
                    plain_text_cmp(&format!("{float}"), &decimal.to_string()),
                    "{} vs {}", float, decimal
                );
            }
        }

        #[test]
        fn decimal_to_float_is_monotonic(a in decimal_strategy(), b in decimal_strategy()) {
            let (low, high) = if a <= b { (a, b) } else { (b, a) };
            prop_assert!(decimal_to_f64(low) <= decimal_to_f64(high));
            // The nearest float equals the decimal exactly when it converts
            // back to it.
            let nearest = Value::Float(decimal_to_f64(a));
            prop_assert_eq!(
                nearest.cmp(&Value::Decimal(a)).is_eq(),
                decimal_to_float(a).is_some()
            );
        }

        #[test]
        fn varint_roundtrip(value in any::<u64>()) {
            let mut buf = Vec::new();
            encode_varint(&mut buf, value);
            let mut pos = 0;
            prop_assert_eq!(decode_varint(&buf, &mut pos).expect("decode"), value);
            prop_assert_eq!(pos, buf.len());
        }

        #[test]
        fn node_record_roundtrip(
            mut labels in prop::collection::vec(1u32..50, 0..5),
            props in prop::collection::vec((1u32..50, value_strategy()), 0..6),
        ) {
            labels.sort_unstable();
            labels.dedup();
            let mut map: std::collections::BTreeMap<u32, Value> = props.into_iter().collect();
            // Null-valued properties are not stored.
            map.retain(|_, value| !value.is_null());
            let record = NodeRecord {
                labels,
                props: map.into_iter().collect(),
            };
            let encoded = record.encode();
            let decoded = NodeRecord::decode(&encoded).expect("decode");
            prop_assert_eq!(decoded.labels.clone(), record.labels);
            prop_assert_eq!(decoded.encode(), encoded);
        }

        #[test]
        fn index_keys_are_order_preserving(
            a in prop_oneof![
                any::<i64>().prop_map(Value::Int),
                any::<f64>().prop_map(Value::Float),
                "\\PC{0,8}".prop_map(|s| Value::Text(Arc::from(s.as_str()))),
            ],
            b in prop_oneof![
                any::<i64>().prop_map(Value::Int),
                any::<f64>().prop_map(Value::Float),
                "\\PC{0,8}".prop_map(|s| Value::Text(Arc::from(s.as_str()))),
            ],
        ) {
            let mut ka = Vec::new();
            let mut kb = Vec::new();
            encode_index_key(&mut ka, &a);
            encode_index_key(&mut kb, &b);
            let ordering = compare_values(&a, &b);
            prop_assert_eq!(ka.cmp(&kb), ordering);
        }
    }

    /// Total order used by the index encoding, for test comparison.
    ///
    /// Within a type, values compare naturally; floats by `total_cmp` with
    /// NaN canonicalized last (matching the bit transform). Across types,
    /// tag order decides.
    fn compare_values(a: &Value, b: &Value) -> std::cmp::Ordering {
        use std::cmp::Ordering;
        match (a, b) {
            (Value::Int(x), Value::Int(y)) => x.cmp(y),
            (Value::Float(x), Value::Float(y)) => match (x.is_nan(), y.is_nan()) {
                (true, true) => Ordering::Equal,
                (true, false) => Ordering::Greater,
                (false, true) => Ordering::Less,
                (false, false) => x.total_cmp(y),
            },
            (Value::Decimal(x), Value::Decimal(y)) => x.cmp(y),
            (Value::Text(x), Value::Text(y)) => x.as_bytes().cmp(y.as_bytes()),
            (Value::Null, Value::Null) => Ordering::Equal,
            (Value::Bool(x), Value::Bool(y)) => x.cmp(y),
            (Value::Bytes(x), Value::Bytes(y)) => x.cmp(y),
            _ => index_tag_of(a).cmp(&index_tag_of(b)),
        }
    }

    fn index_tag_of(value: &Value) -> u8 {
        match value {
            Value::Null => 0,
            Value::Bool(false) => 1,
            Value::Bool(true) => 2,
            Value::Int(_) => 3,
            Value::Float(_) => 4,
            Value::Text(_) => 5,
            Value::Bytes(_) => 6,
            Value::List(_) => 7,
            Value::Date(_) => 8,
            Value::LocalTime(_) => 9,
            Value::Time(_) => 10,
            Value::LocalDateTime(_) => 11,
            Value::DateTime(_) => 12,
            Value::Duration(_) => 13,
            Value::Point(_) => 14,
            Value::Decimal(_) => 15,
            Value::Map(_) | Value::Node(_) | Value::Edge(_) => 16,
        }
    }

    #[test]
    fn negative_ints_sort_before_positive() {
        let mut neg = Vec::new();
        let mut zero = Vec::new();
        let mut pos = Vec::new();
        encode_index_key(&mut neg, &Value::Int(-5));
        encode_index_key(&mut zero, &Value::Int(0));
        encode_index_key(&mut pos, &Value::Int(5));
        assert!(neg < zero && zero < pos);
    }

    #[test]
    fn negative_floats_sort_before_positive() {
        let mut neg = Vec::new();
        let mut pos = Vec::new();
        encode_index_key(&mut neg, &Value::Float(-1.5));
        encode_index_key(&mut pos, &Value::Float(1.5));
        assert!(neg < pos);
    }

    #[test]
    fn nan_orders_last_regardless_of_its_sign_bit() {
        use std::cmp::Ordering;
        // x86_64's SSE produces a negative NaN for `0.0 / 0.0`; aarch64 a
        // positive one. Both must order like the greatest number and must
        // encode to the same index key.
        let negative_nan = Value::Float(f64::from_bits(0xFFF8_0000_0000_0000));
        let positive_nan = Value::Float(f64::NAN);
        for nan in [&negative_nan, &positive_nan] {
            assert_eq!(nan.cmp(&Value::Float(1.5)), Ordering::Greater);
            assert_eq!(nan.cmp(&Value::Float(f64::INFINITY)), Ordering::Greater);
            assert_eq!(Value::Float(1.5).cmp(nan), Ordering::Less);
        }
        assert_eq!(
            negative_nan.cmp(&positive_nan),
            Ordering::Equal,
            "all NaNs are one group"
        );

        let mut negative_key = Vec::new();
        let mut positive_key = Vec::new();
        encode_index_key(&mut negative_key, &negative_nan);
        encode_index_key(&mut positive_key, &positive_nan);
        assert_eq!(negative_key, positive_key);
        let mut one_and_a_half = Vec::new();
        encode_index_key(&mut one_and_a_half, &Value::Float(1.5));
        assert!(one_and_a_half < negative_key, "NaN keys sort last");
    }

    #[test]
    fn embedded_zero_text_orders_before_terminated() {
        let mut with_zero = Vec::new();
        let mut plain = Vec::new();
        encode_index_key(&mut with_zero, &Value::Text(Arc::from("a\0b")));
        encode_index_key(&mut plain, &Value::Text(Arc::from("ab")));
        // "a" < "a\0b" < "ab": escaped bytes preserve the raw comparison.
        assert!(with_zero < plain);
    }

    #[test]
    fn null_property_is_absent() {
        let mut record = NodeRecord::default();
        record.set(3, Value::Int(1));
        record.set(1, Value::Text(Arc::from("x")));
        assert_eq!(record.props[0].0, 1);
        assert_eq!(record.props[1].0, 3);
        assert!(record.remove(3));
        assert!(!record.remove(3));
    }

    #[test]
    fn last_value_per_key_keeps_first_positions_and_last_values() {
        let entries = vec![("a", 1), ("b", 2), ("a", 3), ("c", 4), ("b", 5), ("a", 6)];
        assert_eq!(
            last_value_per_key(entries),
            vec![("a", 6), ("b", 5), ("c", 4)]
        );
        assert_eq!(last_value_per_key(vec![("a", 1)]), vec![("a", 1)]);
        assert!(last_value_per_key(Vec::<(String, i64)>::new()).is_empty());
    }

    /// A node record with one property: `levels` lists nested in each
    /// other around an integer.
    fn nested_list_record(levels: usize) -> Vec<u8> {
        let mut bytes = vec![0, 1, 1];
        for _ in 0..levels {
            bytes.extend_from_slice(&[tag::LIST, 1]);
        }
        bytes.extend_from_slice(&[tag::INT, 0]);
        bytes
    }

    #[test]
    fn deeply_nested_lists_in_a_record_are_corrupt_not_a_stack_overflow() {
        // Two bytes a level: a corrupt or crafted record of a few hundred
        // kilobytes would otherwise recurse past any thread stack.
        let bytes = nested_list_record(200_000);
        for result in [
            NodeRecord::decode(&bytes).map(drop),
            NodeRecord::property_in(&bytes, 1).map(drop),
            NodeRecord::property_in(&bytes, 2).map(drop),
        ] {
            let err = result.expect_err("too deep");
            assert_eq!(err.code(), crate::error::ErrorCode::Corrupt, "{err}");
        }
        // Skipping the value to reach a later key hits the same bound.
        let mut skipped = nested_list_record(200_000);
        skipped[1] = 2;
        skipped.extend_from_slice(&[1, tag::INT, 0]);
        let err = NodeRecord::property_in(&skipped, 2).expect_err("too deep");
        assert_eq!(err.code(), crate::error::ErrorCode::Corrupt, "{err}");
    }

    #[test]
    fn lists_as_deep_as_a_query_may_build_still_decode() {
        let mut value = Value::Int(7);
        for _ in 1..MAX_VALUE_DEPTH {
            value = Value::List(Arc::from(vec![value]));
        }
        let mut bytes = Vec::new();
        encode_value(&mut bytes, &value);
        let mut pos = 0;
        assert_eq!(decode_value(&bytes, &mut pos).expect("decode"), value);
        assert_eq!(pos, bytes.len());
        let mut pos = 0;
        skip_value(&bytes, &mut pos).expect("skip");
        assert_eq!(pos, bytes.len());
        let record = nested_list_record(MAX_VALUE_DEPTH);
        assert!(NodeRecord::decode(&record).is_ok());
        assert!(NodeRecord::property_in(&record, 1).expect("read").is_some());
    }

    #[test]
    fn corrupt_counts_are_errors_not_huge_allocations() {
        let mut huge = Vec::new();
        encode_varint(&mut huge, 1 << 60);
        // Label count, property count and list length in turn.
        let labels = [&huge[..], &[0]].concat();
        let props = [&[0][..], &huge].concat();
        let list = [&[0, 1, 1, tag::LIST][..], &huge].concat();
        for bytes in [labels, props, list] {
            let err = NodeRecord::decode(&bytes).expect_err("corrupt");
            assert_eq!(err.code(), crate::error::ErrorCode::Corrupt, "{err}");
        }
        let edge = [&[1, 1, 1][..], &huge].concat();
        let err = EdgeRecord::decode(&edge).expect_err("corrupt");
        assert_eq!(err.code(), crate::error::ErrorCode::Corrupt, "{err}");
    }
}
