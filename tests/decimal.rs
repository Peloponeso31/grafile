//! Exact decimals end to end: literals, arithmetic, aggregates, conversions,
//! cross-type equality in indexes and constraints, and persistence.

mod support;

use grafile::ErrorCode;
use grafile::api::{Connection, Params};
use grafile::json::{JsonOptions, value_json};
use support::{connection, query};

/// The single value of a one-row, one-column query.
fn scalar(conn: &mut Connection, source: &str) -> String {
    let rows = query(conn, source);
    let [row] = &rows[..] else {
        panic!("one row expected from {source}, got {rows:?}");
    };
    row[0].clone()
}

/// The code and message of the error `source` fails with.
fn error(conn: &mut Connection, source: &str) -> (ErrorCode, String) {
    match conn.query(source, &Params::new()) {
        Ok(_) => panic!("query should fail: {source}"),
        Err(err) => (err.code(), err.message().to_owned()),
    }
}

#[test]
fn literals_keep_their_scale() {
    let mut conn = connection();
    assert_eq!(scalar(&mut conn, "RETURN 12.50m"), "12.50");
    assert_eq!(scalar(&mut conn, "RETURN 10M"), "10");
    assert_eq!(scalar(&mut conn, "RETURN .5m"), "0.5");
    assert_eq!(scalar(&mut conn, "RETURN -0.00m"), "0.00");
    assert_eq!(
        scalar(&mut conn, "RETURN valueType(1.5m)"),
        "DECIMAL NOT NULL"
    );
    assert_eq!(scalar(&mut conn, "RETURN 1.5m IS :: DECIMAL"), "true");
    assert_eq!(scalar(&mut conn, "RETURN 1.5 IS :: DECIMAL"), "false");
}

#[test]
fn literals_out_of_range_are_syntax_errors() {
    let mut conn = connection();
    let (code, message) = error(&mut conn, "RETURN 1.5e2m");
    assert_eq!(code, ErrorCode::Syntax);
    assert!(message.contains("exponent"), "{message}");
    let (code, message) = error(&mut conn, "RETURN 0.00000000000000000000000000001m");
    assert_eq!(code, ErrorCode::Syntax);
    assert!(message.contains("cannot be held exactly"), "{message}");
    let (code, _) = error(&mut conn, "RETURN 99999999999999999999999999999m");
    assert_eq!(code, ErrorCode::Syntax);
    let (code, _) = error(&mut conn, "RETURN -1e2m");
    assert_eq!(code, ErrorCode::Syntax);
}

#[test]
fn literals_drop_only_the_zeros_that_do_not_fit() {
    let mut conn = connection();
    // 30 places: the two zeros past the 28-digit scale go, the rest stay.
    assert_eq!(
        scalar(&mut conn, "RETURN 1.500000000000000000000000000000m"),
        "1.5000000000000000000000000000"
    );
    // 30 digits overflow the 96-bit mantissa until the zero goes.
    assert_eq!(
        scalar(&mut conn, "RETURN 7922816251426433759354395033.50m"),
        "7922816251426433759354395033.5"
    );
    assert_eq!(
        scalar(&mut conn, "RETURN 792281625142643375935439503.3500m"),
        "792281625142643375935439503.35"
    );
    assert_eq!(
        scalar(&mut conn, "RETURN .0000000000000000000000000000000m"),
        "0.0000000000000000000000000000"
    );
    assert_eq!(
        scalar(&mut conn, "RETURN 79228162514264337593543950335m"),
        "79228162514264337593543950335"
    );
    assert_eq!(
        scalar(&mut conn, "RETURN -79228162514264337593543950335m"),
        "-79228162514264337593543950335"
    );
}

#[test]
fn arithmetic_is_exact() {
    let mut conn = connection();
    assert_eq!(scalar(&mut conn, "RETURN 0.1m + 0.2m = 0.3m"), "true");
    assert_eq!(scalar(&mut conn, "RETURN 0.1m + 0.2m"), "0.3");
    assert_eq!(scalar(&mut conn, "RETURN 19.99m * 3"), "59.97");
    assert_eq!(scalar(&mut conn, "RETURN 2 - 0.75m"), "1.25");
    assert_eq!(scalar(&mut conn, "RETURN 10m / 4"), "2.5");
    assert_eq!(scalar(&mut conn, "RETURN 10.5m % 3"), "1.5");
    assert_eq!(scalar(&mut conn, "RETURN -(1.5m)"), "-1.5");
    assert_eq!(scalar(&mut conn, "RETURN 1.1m ^ 2"), "1.21");
    assert_eq!(
        scalar(&mut conn, "RETURN 'total: ' + 12.50m"),
        "total: 12.50"
    );
}

#[test]
fn decimal_and_float_do_not_mix() {
    let mut conn = connection();
    for source in [
        "RETURN 1.5m + 0.1",
        "RETURN 0.1 * 2m",
        "RETURN 1m / 2.0",
        "RETURN 1m % 2.0",
        "RETURN 2m ^ 0.5",
        "RETURN sqrt(4m)",
        "UNWIND [1.5m, 0.5] AS x RETURN sum(x)",
        "UNWIND [1.5m, 0.5m] AS x RETURN stDev(x)",
    ] {
        let (code, message) = error(&mut conn, source);
        assert_eq!(code, ErrorCode::Type, "{source}");
        assert!(message.contains("toFloat()"), "{source}: {message}");
    }
    assert_eq!(scalar(&mut conn, "RETURN toFloat(1.5m) + 0.1"), "1.6");
    assert_eq!(scalar(&mut conn, "RETURN 1.5m + toDecimal(0.1)"), "1.6");
}

#[test]
fn overflow_and_division_by_zero_fail() {
    let mut conn = connection();
    let (code, message) = error(&mut conn, "RETURN 79228162514264337593543950335m * 2");
    assert_eq!(code, ErrorCode::Range);
    assert!(message.contains("decimal overflow"), "{message}");
    let (code, message) = error(&mut conn, "RETURN 1.5m / 0");
    assert_eq!(code, ErrorCode::Range);
    assert!(message.contains("by zero"), "{message}");
    let (code, _) = error(&mut conn, "RETURN 1.5m % 0.0m");
    assert_eq!(code, ErrorCode::Range);
}

#[test]
fn rounding_follows_the_mode() {
    let mut conn = connection();
    let cases = [
        ("round(2.345m, 2)", "2.35"),
        ("round(2.345m, 2, 'HALF_EVEN')", "2.34"),
        ("round(2.345m, 2, 'HALF_DOWN')", "2.34"),
        ("round(-2.341m, 2, 'UP')", "-2.35"),
        ("round(2.349m, 2, 'DOWN')", "2.34"),
        ("round(-2.341m, 2, 'CEILING')", "-2.34"),
        ("round(2.341m, 2, 'FLOOR')", "2.34"),
        ("round(1250m, -2)", "1300"),
        ("round(2.5m)", "3"),
        ("ceil(1.2m)", "2"),
        ("floor(-1.2m)", "-2"),
        ("abs(-3.50m)", "3.50"),
        ("sign(-3.5m)", "-1"),
        ("isNaN(1.5m)", "false"),
    ];
    for (expression, expected) in cases {
        assert_eq!(
            scalar(&mut conn, &format!("RETURN {expression}")),
            expected,
            "{expression}"
        );
    }
}

#[test]
fn sums_and_averages_stay_exact() {
    let mut conn = connection();
    assert_eq!(
        scalar(&mut conn, "UNWIND range(1, 10000) AS i RETURN sum(0.01m)"),
        "100.00"
    );
    let rows = query(&mut conn, "UNWIND [1, 2.50m, 3] AS x RETURN sum(x), avg(x)");
    assert_eq!(
        rows,
        vec![vec![
            "6.50".to_owned(),
            "2.1666666666666666666666666667".to_owned()
        ]]
    );
    let rows = query(
        &mut conn,
        "UNWIND [1.5m, 0.5m, 2m] AS x RETURN min(x), max(x)",
    );
    assert_eq!(rows, vec![vec!["0.5".to_owned(), "2".to_owned()]]);
    // Integer averages are unchanged.
    assert_eq!(scalar(&mut conn, "UNWIND [1, 2] AS x RETURN avg(x)"), "1.5");
}

#[test]
fn conversions() {
    let mut conn = connection();
    let cases = [
        ("toDecimal(0.1)", "0.1"),
        ("toDecimal(7)", "7"),
        ("toDecimal('  -12.50 ')", "-12.50"),
        ("toDecimal('1e3')", "null"),
        ("toDecimal('1_000')", "null"),
        ("toDecimal('abc')", "null"),
        ("toDecimal(0.0 / 0.0)", "null"),
        ("toDecimal(1e300)", "null"),
        ("toDecimalOrNull(true)", "null"),
        ("toInteger(-7.9m)", "-7"),
        ("toInteger(10000000000000000000m)", "null"),
        ("toFloat(1.25m)", "1.25"),
        ("toString(1.50m)", "1.50"),
        ("toString(-0.00m)", "0.00"),
        // Floats nearer zero than 28 places round to the nearest decimal.
        ("toDecimal(4e-29)", "0"),
        ("toDecimal(5e-29)", "0.0000000000000000000000000001"),
        ("toDecimal(-5e-29)", "-0.0000000000000000000000000001"),
        (
            "toDecimal(1.23456789e-25)",
            "0.0000000000000000000000001235",
        ),
        ("toDecimal(5e-324)", "0"),
        ("toDecimal(1e28)", "10000000000000000000000000000"),
        ("toDecimal(1e29)", "null"),
        ("toDecimal('5.')", "5"),
        ("toDecimal('+.5')", "0.5"),
        ("toDecimal('.')", "null"),
        ("toDecimal('')", "null"),
        ("toDecimal('1.2.3')", "null"),
        (
            "toDecimal('7922816251426433759354395033.50')",
            "7922816251426433759354395033.5",
        ),
        ("toDecimalOrNull('x')", "null"),
        ("toDecimal(null)", "null"),
        ("toDecimal(toFloat(0.1m) + 0.2)", "0.30000000000000004"),
    ];
    for (expression, expected) in cases {
        assert_eq!(
            scalar(&mut conn, &format!("RETURN {expression}")),
            expected,
            "{expression}"
        );
    }
    let (code, _) = error(&mut conn, "RETURN toDecimal(true)");
    assert_eq!(code, ErrorCode::Type);
}

#[test]
fn equality_and_order_cross_numeric_types() {
    let mut conn = connection();
    assert_eq!(
        scalar(&mut conn, "RETURN 1.00m = 1 AND 1 = 1.0 AND 1.0 = 1.00m"),
        "true"
    );
    assert_eq!(scalar(&mut conn, "RETURN 0.1 = 0.1m"), "true");
    assert_eq!(scalar(&mut conn, "RETURN 0.1 + 0.2 = 0.3m"), "false");
    assert_eq!(scalar(&mut conn, "RETURN 1.5m < 2 AND 1.5m > 1.4"), "true");
    assert_eq!(scalar(&mut conn, "RETURN 1.5m < 0.0 / 0.0"), "false");
    let rows = query(
        &mut conn,
        "UNWIND [3, 1.5m, 2.25, 1, 2m] AS x RETURN x ORDER BY x",
    );
    let order: Vec<&str> = rows.iter().map(|row| row[0].as_str()).collect();
    assert_eq!(order, ["1", "1.5", "2", "2.25", "3"]);
    assert_eq!(
        scalar(
            &mut conn,
            "UNWIND [1, 1.0m, 1.00m] AS x RETURN count(DISTINCT x)"
        ),
        "1"
    );
}

#[test]
fn index_seeks_find_equal_numbers_of_every_type() {
    let mut conn = connection();
    conn.execute("CREATE INDEX item_price FOR (n:Item) ON (n.price)")
        .expect("index");
    conn.execute(
        "CREATE (:Item {name: 'dec', price: 10.00m}), (:Item {name: 'int', price: 10}), \
         (:Item {name: 'float', price: 10.0}), (:Item {name: 'tenth', price: 0.1m}), \
         (:Item {name: 'other', price: 10.01m})",
    )
    .expect("seed");
    let plan = query(
        &mut conn,
        "EXPLAIN MATCH (n:Item {price: 10}) RETURN n.name",
    );
    assert!(
        plan.iter()
            .flatten()
            .any(|line| line.contains("seek=") && !line.contains("seek=-")),
        "{plan:?}"
    );
    for probe in ["10", "10.0", "10m", "10.000m"] {
        let rows = query(
            &mut conn,
            &format!("MATCH (n:Item {{price: {probe}}}) RETURN n.name ORDER BY n.name"),
        );
        let names: Vec<&str> = rows.iter().map(|row| row[0].as_str()).collect();
        assert_eq!(names, ["dec", "float", "int"], "{probe}");
    }
    let rows = query(&mut conn, "MATCH (n:Item {price: 0.1}) RETURN n.name");
    assert_eq!(rows, vec![vec!["tenth".to_owned()]]);
}

#[test]
fn unique_constraints_treat_equal_numbers_as_duplicates() {
    let mut conn = connection();
    conn.execute("CREATE CONSTRAINT sku FOR (n:Sku) REQUIRE n.code IS UNIQUE")
        .expect("constraint");
    conn.execute("CREATE (:Sku {code: 1.0m})").expect("first");
    for duplicate in ["1", "1.0", "1.00m"] {
        let result = conn.execute(&format!("CREATE (:Sku {{code: {duplicate}}})"));
        assert!(result.is_err(), "{duplicate} should collide with 1.0m");
    }
    conn.execute("CREATE (:Sku {code: 0.1m})").expect("second");
    assert!(conn.execute("CREATE (:Sku {code: 0.1})").is_err());

    // Backfilling a constraint over existing equal numbers also fails.
    conn.execute("CREATE (:Lot {code: 2}), (:Lot {code: 2.00m})")
        .expect("lots");
    assert!(
        conn.execute("CREATE CONSTRAINT lot FOR (n:Lot) REQUIRE n.code IS UNIQUE")
            .is_err()
    );
}

#[test]
fn decimals_persist_with_their_scale() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("decimal.db");
    {
        let mut conn = Connection::create(&path).expect("create");
        conn.execute("CREATE (:Price {amount: 12.50m, history: [1.10m, -0.005m]})")
            .expect("write");
    }
    let mut conn = Connection::open(&path).expect("open");
    let rows = query(&mut conn, "MATCH (p:Price) RETURN p.amount, p.history");
    assert_eq!(
        rows,
        vec![vec!["12.50".to_owned(), "[1.10, -0.005]".to_owned()]]
    );
    let report = conn.database_mut().check_integrity().expect("check");
    assert!(report.is_clean(), "integrity check failed:\n{report}");
}

#[test]
fn json_renders_decimals_as_exact_text() {
    let mut conn = connection();
    let mut rows = conn
        .query("RETURN [12.50m, 1.5]", &Params::new())
        .expect("query");
    let row = rows.next_row().expect("one row").to_vec();
    drop(rows);
    let json = value_json(conn.database_mut(), &row[0], JsonOptions::default(), 0).expect("json");
    assert_eq!(json, r#"["12.50",1.5]"#);
}

#[test]
fn negative_powers_divide() {
    let mut conn = connection();
    let cases = [
        ("2m ^ -1", "0.5"),
        ("(-2m) ^ -3", "-0.125"),
        ("3m ^ -1", "0.3333333333333333333333333333"),
        ("0.5m ^ -3", "8"),
        ("10m ^ -28", "0.0000000000000000000000000001"),
        // Past 28 places the quotient rounds to zero.
        ("10m ^ -29", "0"),
        ("2m ^ -200", "0"),
        ("0.1m ^ -28", "10000000000000000000000000000"),
        ("1.5m ^ 2", "2.25"),
        ("0m ^ 0", "1"),
        ("0m ^ 3", "0"),
        ("null ^ 1m", "null"),
        ("1m ^ null", "null"),
    ];
    for (expression, expected) in cases {
        assert_eq!(
            scalar(&mut conn, &format!("RETURN {expression}")),
            expected,
            "{expression}"
        );
    }
    let (code, message) = error(&mut conn, "RETURN 0m ^ -1");
    assert_eq!(code, ErrorCode::Range);
    assert!(message.contains("by zero"), "{message}");
    for overflow in ["RETURN 0.1m ^ -29", "RETURN 2m ^ 100"] {
        let (code, message) = error(&mut conn, overflow);
        assert_eq!(code, ErrorCode::Range, "{overflow}");
        assert!(
            message.contains("decimal overflow"),
            "{overflow}: {message}"
        );
    }
    let (code, _) = error(&mut conn, "RETURN 2 ^ 1.5m");
    assert_eq!(code, ErrorCode::Type);
}

#[test]
fn rounding_reaches_past_the_decimal_range() {
    let mut conn = connection();
    let cases = [
        ("round(12345m, -29)", "0"),
        ("round(-1m, -40, 'CEILING')", "0"),
        ("round(1m, -40, 'DOWN')", "0"),
        ("round(0m, -40, 'UP')", "0"),
        // Half of 10^29 is the one midpoint a decimal can reach.
        (
            "round(50000000000000000000000000000m, -29, 'HALF_EVEN')",
            "0",
        ),
        (
            "round(50000000000000000000000000000m, -29, 'HALF_DOWN')",
            "0",
        ),
        ("round(49999999999999999999999999999m, -29)", "0"),
        ("round(1.5m, 40)", "1.5"),
        ("round(1.25m, 1, 'half_even')", "1.2"),
        ("round(1.25, 1, 'Half_Down')", "1.2"),
        ("round(1.5m, -1)", "0"),
        ("round(-15m, -1, 'HALF_EVEN')", "-20"),
        ("round(5m, -1)", "10"),
        ("round(1m, null)", "null"),
    ];
    for (expression, expected) in cases {
        assert_eq!(
            scalar(&mut conn, &format!("RETURN {expression}")),
            expected,
            "{expression}"
        );
    }
    for overflow in [
        "RETURN round(12345m, -29, 'UP')",
        "RETURN round(-1m, -40, 'FLOOR')",
        "RETURN round(1m, -29, 'CEILING')",
        "RETURN round(50000000000000000000000000000m, -29)",
        "RETURN round(60000000000000000000000000000m, -29, 'HALF_DOWN')",
        "RETURN round(79228162514264337593543950335m, -28)",
    ] {
        let (code, message) = error(&mut conn, overflow);
        assert_eq!(code, ErrorCode::Range, "{overflow}");
        assert!(
            message.contains("decimal overflow"),
            "{overflow}: {message}"
        );
    }
    let (code, message) = error(&mut conn, "RETURN round(1.5m, 0, 'SIDEWAYS')");
    assert_eq!(code, ErrorCode::Range);
    assert!(message.contains("SIDEWAYS"), "{message}");
    let (code, _) = error(&mut conn, "RETURN round(1.5m, 3000000000)");
    assert_eq!(code, ErrorCode::Range);
}

#[test]
fn float_conversions_round_correctly() {
    let mut conn = connection();
    // `rust_decimal`'s own `to_f64` gives 394.3013383563369 here.
    assert_eq!(
        scalar(&mut conn, "RETURN toFloat(394.3013383563368m)"),
        "394.3013383563368"
    );
    assert_eq!(
        scalar(
            &mut conn,
            "RETURN toFloat(394.3013383563368m) = 394.3013383563368"
        ),
        "true"
    );
    conn.execute("CREATE INDEX reading FOR (n:Reading) ON (n.value)")
        .expect("index");
    conn.execute("CREATE (:Reading {value: 394.3013383563368})")
        .expect("float");
    assert_eq!(
        scalar(
            &mut conn,
            "MATCH (n:Reading {value: 394.3013383563368m}) RETURN count(n)"
        ),
        "1"
    );
    conn.execute("CREATE CONSTRAINT exact FOR (n:Exact) REQUIRE n.value IS UNIQUE")
        .expect("constraint");
    conn.execute("CREATE (:Exact {value: 394.3013383563368})")
        .expect("float");
    assert!(
        conn.execute("CREATE (:Exact {value: 394.3013383563368m})")
            .is_err()
    );
}

#[test]
fn tiny_floats_order_against_decimals() {
    let mut conn = connection();
    let cases = [
        // No decimal equals these floats, which lie between decimals.
        ("1e-30 < 0.0000000000000000000000000001m", "true"),
        ("1e-30 > 0m", "true"),
        ("-1e-30 < 0m", "true"),
        ("-1e-30 > -0.0000000000000000000000000001m", "true"),
        ("1.5e-28 > 0.0000000000000000000000000001m", "true"),
        ("1.5e-28 < 0.0000000000000000000000000002m", "true"),
        ("-1.5e-28 < -0.0000000000000000000000000001m", "true"),
        ("5e-324 > 0m", "true"),
        ("1e30 > 79228162514264337593543950335m", "true"),
        ("-1e30 < -79228162514264337593543950335m", "true"),
        ("1.5e-28 = 0.0000000000000000000000000002m", "false"),
    ];
    for (expression, expected) in cases {
        assert_eq!(
            scalar(&mut conn, &format!("RETURN {expression}")),
            expected,
            "{expression}"
        );
    }
    let rows = query(
        &mut conn,
        "UNWIND [0.0000000000000000000000000002m, 1.5e-28, 0m, 1e-30, \
         0.0000000000000000000000000001m] AS x RETURN toString(x) ORDER BY x",
    );
    let order: Vec<&str> = rows.iter().map(|row| row[0].as_str()).collect();
    assert_eq!(
        order,
        [
            "0",
            "1.0E-30",
            "0.0000000000000000000000000001",
            "1.5E-28",
            "0.0000000000000000000000000002"
        ]
    );
}

/// The type and text of each value `source` binds to `x`, ordered by value
/// and then type name (`1` and `1.0` render alike otherwise).
fn typed(conn: &mut Connection, source: &str) -> Vec<String> {
    query(
        conn,
        &format!("{source} RETURN valueType(x) + ' ' + toString(x) ORDER BY x, valueType(x)"),
    )
    .into_iter()
    .map(|mut row| row.remove(0))
    .collect()
}

#[test]
fn distinct_and_union_drop_every_equal_row() {
    let mut conn = connection();
    // Row DISTINCT keeps numeric types apart, as it does for 1 and 1.0, but
    // must drop every repeat even when equal-ordering types interleave.
    assert_eq!(
        typed(
            &mut conn,
            "UNWIND [1, 1.0, 1, 1.00m, 1.0m, 1.0, 1] AS x WITH DISTINCT x"
        ),
        [
            "DECIMAL NOT NULL 1.00",
            "FLOAT NOT NULL 1.0",
            "INTEGER NOT NULL 1"
        ]
    );
    assert_eq!(
        scalar(
            &mut conn,
            "UNWIND [[1], [1.0], [1], [1.0m], [1.00m], [1.0]] AS x \
             WITH DISTINCT x RETURN count(*)"
        ),
        "3"
    );
    assert_eq!(
        scalar(
            &mut conn,
            "UNWIND [{a: 1}, {a: 1.0}, {a: 1}, {a: 1m}] AS x WITH DISTINCT x RETURN count(*)"
        ),
        "3"
    );
    // UNION sorts by the value first, so the two `1`s only meet if the
    // dedup order puts equal rows side by side.
    let mut types: Vec<String> = query(
        &mut conn,
        "RETURN 1 AS x, valueType(1) AS t UNION RETURN 1.0 AS x, valueType(1.0) AS t \
         UNION RETURN 1 AS x, valueType(1) AS t UNION RETURN 1.0m AS x, valueType(1.0m) AS t \
         UNION RETURN 1.00m AS x, valueType(1.00m) AS t",
    )
    .into_iter()
    .map(|mut row| row.remove(1))
    .collect();
    types.sort();
    assert_eq!(
        types,
        ["DECIMAL NOT NULL", "FLOAT NOT NULL", "INTEGER NOT NULL"]
    );
    // Aggregate DISTINCT compares by value, so all three are one.
    assert_eq!(
        scalar(
            &mut conn,
            "UNWIND [1, 1.0, 1.00m] AS x RETURN count(DISTINCT x)"
        ),
        "1"
    );
}

#[test]
fn spilled_sorts_keep_scale_and_drop_duplicates() {
    let mut conn = connection();
    let distinct = "UNWIND range(1, 3000) AS i \
         WITH CASE i % 3 WHEN 0 THEN i % 10 WHEN 1 THEN toFloat(i % 10) \
         ELSE toDecimal(i % 10) + 0.0m END AS x WITH DISTINCT x";
    let ordered = "UNWIND range(3000, 1, -1) AS i \
         RETURN toString(toDecimal(i % 50) * 1.50m) AS x ORDER BY toDecimal(i % 50) * 1.50m";
    let in_memory = (typed(&mut conn, distinct), query(&mut conn, ordered));
    assert_eq!(in_memory.0.len(), 30, "{:?}", in_memory.0);
    assert_eq!(in_memory.1.last(), Some(&vec!["73.50".to_owned()]));
    conn.set_sort_memory(1024);
    let spilled = (typed(&mut conn, distinct), query(&mut conn, ordered));
    assert_eq!(spilled, in_memory);
}

#[test]
fn aggregates_cover_every_numeric_mix() {
    let mut conn = connection();
    let cases = [
        ("UNWIND [1.50m, 2.50m] AS x RETURN sum(x)", "4.00"),
        // Averages divide, so like `/` they drop trailing zeros.
        ("UNWIND [1.50m, 2.50m] AS x RETURN avg(x)", "2"),
        ("UNWIND [1.5m, null, 2m] AS x RETURN sum(x)", "3.5"),
        (
            "UNWIND [1.5m, 1.50m, 2m] AS x RETURN sum(DISTINCT x)",
            "3.5",
        ),
        ("UNWIND [2, 1.5m, 1.75] AS x RETURN min(x)", "1.5"),
        ("UNWIND [2, 1.5m, 1.75] AS x RETURN max(x)", "2"),
        (
            "UNWIND [1.5m, 0.5m, 2.5m] AS x RETURN percentileDisc(x, 0.5)",
            "1.5",
        ),
        ("UNWIND [1.50m, 2] AS x RETURN collect(x)", "[1.50, 2]"),
        ("UNWIND [] AS x RETURN sum(x)", "0"),
        ("UNWIND [] AS x RETURN avg(x)", "null"),
        (
            "UNWIND [9223372036854775807, 1m] AS x RETURN sum(x)",
            "9223372036854775808",
        ),
    ];
    for (source, expected) in cases {
        assert_eq!(scalar(&mut conn, source), expected, "{source}");
    }
    for source in [
        "UNWIND [0.5, 1.5m] AS x RETURN sum(x)",
        "UNWIND [1.5m, 0.5] AS x RETURN avg(x)",
        "UNWIND [0.5, 1.5m] AS x RETURN avg(x)",
        "UNWIND [1.5m, 0.5m] AS x RETURN percentileCont(x, 0.5)",
        "UNWIND [1.5m, 0.5m] AS x RETURN stDevP(x)",
        "UNWIND [1, 2] AS x RETURN percentileCont(x, 0.5m)",
        "UNWIND [1, 2] AS x RETURN percentileDisc(x, 0.5m)",
    ] {
        let (code, message) = error(&mut conn, source);
        assert_eq!(code, ErrorCode::Type, "{source}");
        assert!(message.contains("toFloat()"), "{source}: {message}");
    }
    let (code, message) = error(
        &mut conn,
        "UNWIND [79228162514264337593543950335m, 1m] AS x RETURN sum(x)",
    );
    assert_eq!(code, ErrorCode::Range);
    assert!(message.contains("decimal overflow"), "{message}");
}

#[test]
fn decimals_stay_out_of_integer_and_float_only_places() {
    let mut conn = connection();
    for (source, code) in [
        ("RETURN 1 LIMIT 1m", ErrorCode::Syntax),
        ("RETURN 1 SKIP 1m", ErrorCode::Syntax),
        ("RETURN [1, 2, 3][1m]", ErrorCode::Type),
        ("RETURN duration('P1D') * 1.5m", ErrorCode::Type),
        ("RETURN toBoolean(1m)", ErrorCode::Type),
        ("RETURN point({x: 1.5m, y: 2})", ErrorCode::Type),
    ] {
        assert_eq!(error(&mut conn, source).0, code, "{source}");
    }
    assert!(
        error(&mut conn, "RETURN point({x: 1.5m, y: 2})")
            .1
            .contains("toFloat()")
    );
    assert!(conn.query("RETURN range(1m, 3)", &Params::new()).is_err());
    let cases = [
        ("sign(0m)", "0"),
        ("sign(-0.00m)", "0"),
        ("sign(2.5m)", "1"),
        ("abs(-0.0m)", "0.0"),
        ("ceil(-0.5m)", "0"),
        ("floor(2.00m)", "2"),
        ("12.50m + ' total'", "12.50 total"),
    ];
    for (expression, expected) in cases {
        assert_eq!(
            scalar(&mut conn, &format!("RETURN {expression}")),
            expected,
            "{expression}"
        );
    }
}

#[test]
fn comparisons_reach_inside_collections() {
    let mut conn = connection();
    let cases = [
        ("1.5m < 'a'", "null"),
        ("1.5m = '1.5'", "false"),
        ("null = 1m", "null"),
        ("[1, 2.0m] = [1.0, 2]", "true"),
        ("[1.5m] < [2]", "true"),
        ("{a: 1.0m} = {a: 1}", "true"),
        ("1.5m IN [1.50, 2]", "true"),
        ("2.5m IN [1, 2]", "false"),
        ("0.0m = -0.0", "true"),
        ("1.5m <> 1.50m", "false"),
        ("1.5m >= 1.5 AND 1.5m <= 1.5", "true"),
    ];
    for (expression, expected) in cases {
        assert_eq!(
            scalar(&mut conn, &format!("RETURN {expression}")),
            expected,
            "{expression}"
        );
    }
}

#[test]
fn graph_writes_find_equal_numbers() {
    let mut conn = connection();
    // SET keeps the new scale; the index follows the value.
    conn.execute("CREATE INDEX p_v FOR (n:P) ON (n.v)")
        .expect("index");
    conn.execute("CREATE (:P {v: 1.0m})").expect("create");
    conn.execute("MATCH (n:P) SET n.v = 1.000m").expect("set");
    assert_eq!(
        query(&mut conn, "MATCH (n:P {v: 1}) RETURN n.v"),
        vec![vec!["1.000".to_owned()]]
    );

    // MERGE matches an equal number of another type, with or without an index.
    for label in ["P", "Unindexed"] {
        conn.execute(&format!("CREATE (:{label}x {{v: 2.50m}})"))
            .expect("create");
        conn.execute(&format!("MERGE (:{label}x {{v: 2.5}})"))
            .expect("merge");
        assert_eq!(
            scalar(&mut conn, &format!("MATCH (n:{label}x) RETURN count(n)")),
            "1",
            "{label}"
        );
    }

    // Composite indexes seek every numeric type of every key.
    conn.execute("CREATE INDEX c_ab FOR (n:C) ON (n.a, n.b)")
        .expect("composite");
    conn.execute("CREATE (:C {a: 1.0m, b: 0.1m}), (:C {a: 1, b: 0.2})")
        .expect("create");
    assert_eq!(
        scalar(&mut conn, "MATCH (n:C {a: 1, b: 0.1}) RETURN count(n)"),
        "1"
    );
    assert_eq!(
        scalar(&mut conn, "MATCH (n:C {a: 1.00m, b: 0.2m}) RETURN count(n)"),
        "1"
    );

    // A backfilled index holds both representations of 0.1.
    conn.execute("CREATE (:B {v: 0.1}), (:B {v: 0.1m}), (:B {v: 0.10000000000000001m})")
        .expect("create");
    conn.execute("CREATE INDEX b_v FOR (n:B) ON (n.v)")
        .expect("backfill");
    for probe in ["0.1", "0.1m", "0.10m"] {
        assert_eq!(
            scalar(
                &mut conn,
                &format!("MATCH (n:B {{v: {probe}}}) RETURN count(n)")
            ),
            "2",
            "{probe}"
        );
    }

    // List lookups compare elements across numeric types.
    conn.execute("CREATE INDEX l_v FOR (n:L) ON (n.v)")
        .expect("index");
    conn.execute("CREATE (:L {v: [1, 2.5m]}), (:L {v: [1.0, 2.5]}), (:L {v: [1, 2.6m]})")
        .expect("create");
    assert_eq!(
        scalar(&mut conn, "MATCH (n:L {v: [1.0m, 2.50m]}) RETURN count(n)"),
        "2"
    );

    // Edge properties too.
    conn.execute("CREATE ()-[:PAID {amount: 12.50m}]->(), ()-[:PAID {amount: 3}]->()")
        .expect("edges");
    assert_eq!(
        scalar(
            &mut conn,
            "MATCH ()-[r:PAID]->() WHERE r.amount > 10.0 RETURN toString(r.amount)"
        ),
        "12.50"
    );
}

#[test]
fn unique_constraints_compare_lists_across_numeric_types() {
    let mut conn = connection();
    conn.execute("CREATE CONSTRAINT tags FOR (n:T) REQUIRE n.v IS UNIQUE")
        .expect("constraint");
    conn.execute("CREATE (:T {v: [1, 2]})").expect("first");
    for duplicate in ["[1.0, 2]", "[1.00m, 2.0]", "[1m, 2m]"] {
        assert!(
            conn.execute(&format!("CREATE (:T {{v: {duplicate}}})"))
                .is_err(),
            "{duplicate} should collide with [1, 2]"
        );
    }
    conn.execute("CREATE (:T {v: [1, 3]}), (:T {v: [1.5m, 2]}), (:T {v: [1]})")
        .expect("distinct lists");
    // Zeros of every type, including the negative float zero.
    conn.execute("CREATE (:T {v: [-1 * 0.0]})").expect("zero");
    for zero in ["[0]", "[0.0]", "[0m]"] {
        assert!(
            conn.execute(&format!("CREATE (:T {{v: {zero}}})")).is_err(),
            "{zero}"
        );
    }

    // Backfilling compares lists the same way.
    conn.execute("CREATE (:W {v: [1, 2]}), (:W {v: [1.0m, 2.0]})")
        .expect("lists");
    assert!(
        conn.execute("CREATE CONSTRAINT w FOR (n:W) REQUIRE n.v IS UNIQUE")
            .is_err()
    );

    // Relationship constraints share the check.
    conn.execute("CREATE CONSTRAINT paid FOR ()-[r:PAID]-() REQUIRE r.ref IS UNIQUE")
        .expect("edge constraint");
    conn.execute("CREATE ()-[:PAID {ref: [7, 0.5m]}]->()")
        .expect("edge");
    assert!(
        conn.execute("CREATE ()-[:PAID {ref: [7.0, 0.5]}]->()")
            .is_err()
    );
}

#[test]
fn old_files_take_decimals() {
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/versions/0.4.0.grafile");
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("old.grafile");
    std::fs::copy(&fixture, &path).expect("copy fixture");
    {
        let mut conn = Connection::open(&path).expect("open old file");
        conn.execute("CREATE INDEX ledger FOR (n:Ledger) ON (n.amount)")
            .expect("index");
        conn.execute("CREATE (:Ledger {amount: 12.50m}), (:Ledger {amount: 12.5})")
            .expect("write decimals");
    }
    let mut conn = Connection::open(&path).expect("reopen");
    assert_eq!(
        scalar(&mut conn, "MATCH (n:Ledger {amount: 12.5}) RETURN count(n)"),
        "2"
    );
    assert_eq!(
        scalar(
            &mut conn,
            "MATCH (n:Ledger) WHERE n.amount IS :: DECIMAL RETURN toString(n.amount)"
        ),
        "12.50"
    );
    let report = conn.database_mut().check_integrity().expect("check");
    assert!(report.is_clean(), "integrity check failed:\n{report}");
}

#[test]
fn parameters_carry_decimals() {
    let mut conn = connection();
    let mut params = Params::new();
    params.insert("amount", rust_decimal::Decimal::new(1250, 2));
    let mut rows = conn
        .query(
            "RETURN $amount * 2 AS doubled, valueType($amount) AS type",
            &params,
        )
        .expect("query");
    let row = support::rows_to_strings(&mut rows);
    assert_eq!(
        row,
        vec![vec!["25.00".to_owned(), "DECIMAL NOT NULL".to_owned()]]
    );
    drop(rows);
    conn.execute("CREATE CONSTRAINT price FOR (n:Price) REQUIRE n.amount IS UNIQUE")
        .expect("constraint");
    conn.query("CREATE (:Price {amount: $amount})", &params)
        .expect("create");
    assert!(conn.execute("CREATE (:Price {amount: 12.5})").is_err());
}

#[test]
fn schema_introspection_names_decimal_properties() {
    let mut conn = connection();
    conn.execute("CREATE (:Item {price: 1.50m})")
        .expect("create");
    let rows = query(
        &mut conn,
        "CALL db.schema.nodeTypeProperties() YIELD propertyName, propertyTypes \
         RETURN propertyName, propertyTypes",
    );
    assert!(
        rows.iter()
            .any(|row| row[0] == "price" && row[1].contains("DECIMAL")),
        "{rows:?}"
    );
}
