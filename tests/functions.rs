//! Scalar, conversion, list/string and math functions.

mod support;

use grafile::api::Params;
use support::{connection, query, seed};

#[test]
fn scalar_functions() {
    let mut conn = connection();
    seed(&mut conn);
    let rows = query(
        &mut conn,
        "MATCH (n:Person {name: 'alice'}) RETURN id(n) > 0, labels(n), n.age + 1, toString(n.age), size(n.name)",
    );
    assert_eq!(rows, vec![vec!["true", "[Person]", "31", "30", "5"]]);
    let rows = query(
        &mut conn,
        "MATCH (a)-[r:KNOWS]->(b) RETURN startNode(r).name, endNode(r).name ORDER BY startNode(r).name",
    );
    assert_eq!(rows, vec![vec!["alice", "bob"], vec!["bob", "carol"]]);
}

#[test]
fn case_and_null_handling() {
    let mut conn = connection();
    seed(&mut conn);
    let rows = query(
        &mut conn,
        "MATCH (n:Person) RETURN n.name, CASE WHEN n.age >= 30 THEN 'senior' ELSE 'junior' END AS band ORDER BY n.name",
    );
    assert_eq!(
        rows,
        vec![
            vec!["alice", "senior"],
            vec!["bob", "junior"],
            vec!["carol", "senior"]
        ]
    );
    let rows = query(
        &mut conn,
        "MATCH (n:Person {name: 'alice'}) RETURN n.missing IS NULL, n.missing",
    );
    assert_eq!(rows, vec![vec!["true", "null"]]);
}

#[test]
fn to_integer_truncates_and_parses() {
    let mut conn = connection();
    let rows = query(
        &mut conn,
        "WITH [82.9, 2, true, '2.9', 'foo', '', null] AS xs \
         RETURN [x IN xs | toInteger(x)] AS ints",
    );
    assert_eq!(rows, vec![vec!["[82, 2, 1, 2, null, null, null]"]]);
}

#[test]
fn to_float_converts_numbers_and_strings() {
    let mut conn = connection();
    let rows = query(
        &mut conn,
        "WITH [3.4, 3, '5', 'foo', null] AS xs RETURN [x IN xs | toFloat(x)] AS floats",
    );
    assert_eq!(rows, vec![vec!["[3.4, 3.0, 5.0, null, null]"]]);
}

#[test]
fn to_boolean_accepts_boolean_and_string() {
    let mut conn = connection();
    let rows = query(
        &mut conn,
        "WITH [true, 'TRUE', 'False', ' tru ', 'x', null] AS xs \
         RETURN [x IN xs | toBoolean(x)] AS bools",
    );
    assert_eq!(rows, vec![vec!["[true, true, false, null, null, null]"]]);
}

#[test]
fn to_string_renders_scalars() {
    let mut conn = connection();
    let rows = query(
        &mut conn,
        "WITH [42, 2.3, true, 'apa', null] AS xs RETURN [x IN xs | toString(x)] AS texts",
    );
    assert_eq!(rows, vec![vec!["[42, 2.3, true, apa, null]"]]);
}

#[test]
fn plus_coerces_the_non_string_operand() {
    let mut conn = connection();
    let rows = query(
        &mut conn,
        "RETURN 'p-' + 1 AS a, 1 + 'p' AS b, 'v' + true AS c, 'x' + 2.5 AS d, \
                'a' + null AS e, 'a' + [1, 2] AS f, 'd:' + date('2020-01-01') AS g",
    );
    assert_eq!(
        rows,
        vec![vec![
            "p-1",
            "1p",
            "vtrue",
            "x2.5",
            "null",
            "[a, 1, 2]",
            "d:2020-01-01"
        ]]
    );
    let err = conn
        .query("RETURN {a: 1} + 'x'", &Params::new())
        .expect_err("map plus string");
    assert_eq!(err.code(), grafile::ErrorCode::Type);
}

#[test]
fn range_builds_inclusive_sequences() {
    let mut conn = connection();
    let rows = query(
        &mut conn,
        "RETURN range(0, 5) AS a, range(5, 0, -2) AS b, range(0, -3) AS c, range(0, 0, -7) AS d",
    );
    assert_eq!(
        rows,
        vec![vec!["[0, 1, 2, 3, 4, 5]", "[5, 3, 1]", "[]", "[0]"]]
    );
}

#[test]
fn range_rejects_zero_step_and_fractional_bounds() {
    let mut conn = connection();
    let err = conn
        .query("RETURN range(2, 8, 0)", &Params::new())
        .expect_err("zero step");
    assert_eq!(err.code(), grafile::ErrorCode::Range);
    let err = conn
        .query("RETURN range(1.1, 8, 1)", &Params::new())
        .expect_err("float bound");
    assert_eq!(err.code(), grafile::ErrorCode::Misuse);
}

#[test]
fn head_last_and_tail() {
    let mut conn = connection();
    let rows = query(
        &mut conn,
        "RETURN head([1, 2, 3]) AS h, last([1, 2, 3]) AS l, tail([1, 2, 3]) AS t, \
         head([]) AS eh, tail([]) AS et, head(null) AS nh",
    );
    assert_eq!(rows, vec![vec!["1", "3", "[2, 3]", "null", "[]", "null"]]);
}

#[test]
fn reverse_strings_and_lists() {
    let mut conn = connection();
    let rows = query(
        &mut conn,
        "RETURN reverse('raksO') AS s, reverse([1, 2, 3]) AS l, reverse(null) AS n",
    );
    assert_eq!(rows, vec![vec!["Oskar", "[3, 2, 1]", "null"]]);
}

#[test]
fn split_and_substring() {
    let mut conn = connection();
    let rows = query(
        &mut conn,
        "RETURN split('one1two', '1') AS a, split('abc', '') AS b, split('', ',') AS c, \
         substring('0123456789', 1) AS d, substring('hello', 1, 3) AS e, substring('hi', 9) AS f",
    );
    assert_eq!(
        rows,
        vec![vec![
            "[one, two]",
            "[a, b, c]",
            "[]",
            "123456789",
            "ell",
            ""
        ]]
    );
}

#[test]
fn split_empty_input_keeps_one_empty_part() {
    let mut conn = connection();
    let rows = query(
        &mut conn,
        "RETURN size(split('', ',')) AS a, substring('hello', null) AS b",
    );
    assert_eq!(rows, vec![vec!["1", "null"]]);
}

#[test]
fn string_case_and_trimming_helpers() {
    let mut conn = connection();
    let rows = query(
        &mut conn,
        "RETURN toUpper('aBc') AS u, toLower('AbC') AS l, trim('  x  ') AS t, \
         ltrim('  x  ') AS lt, rtrim('  x  ') AS rt, left('hello', 2) AS le, \
         right('hello', 2) AS ri, left('hi', 9) AS lc, replace('hello', 'l', 'L') AS rp",
    );
    assert_eq!(
        rows,
        vec![vec![
            "ABC", "abc", "x", "x  ", "  x", "he", "lo", "hi", "heLLo"
        ]]
    );
}

#[test]
fn math_rounding_and_signs() {
    let mut conn = connection();
    let rows = query(
        &mut conn,
        "RETURN abs(-1) AS a, abs(-2.5) AS b, sign(-3) AS c, sign(0.0) AS d, \
         ceil(0.1) AS e, floor(-0.1) AS f, round(2.5) AS g, round(-2.5) AS h",
    );
    assert_eq!(
        rows,
        vec![vec!["1", "2.5", "-1", "0", "1", "-1", "3", "-3"]]
    );
}

#[test]
fn math_logarithms_and_roots() {
    let mut conn = connection();
    let rows = query(
        &mut conn,
        "RETURN sqrt(12.96) AS a, exp(0.0) AS b, log(1.0) AS c, log10(100.0) AS d, \
         log(null) AS e",
    );
    assert_eq!(rows, vec![vec!["3.6", "1", "0", "2", "null"]]);
}

#[test]
fn math_trigonometry_and_constants() {
    let mut conn = connection();
    let rows = query(
        &mut conn,
        "RETURN degrees(pi()) AS a, radians(180.0) AS b, sin(0.0) AS c, cos(0.0) AS d, \
         atan2(1.0, 1.0) AS e, haversin(pi()) AS f, e() > 2.7 AS g",
    );
    assert_eq!(
        rows,
        vec![vec![
            "180",
            "3.141592653589793",
            "0",
            "1",
            "0.7853981633974483",
            "1",
            "true"
        ]]
    );
}

#[test]
fn math_functions_reject_non_numbers() {
    let mut conn = connection();
    let err = conn
        .query("RETURN abs('x')", &Params::new())
        .expect_err("string argument");
    assert_eq!(err.code(), grafile::ErrorCode::Type);
}

#[test]
fn conversions_reject_incompatible_types() {
    let mut conn = connection();
    for source in [
        "RETURN toInteger([1])",
        "RETURN toFloat(true)",
        "RETURN toBoolean(1.0)",
        "RETURN toString([1, 2])",
        "RETURN toString({a: 1})",
    ] {
        let err = conn
            .query(source, &Params::new())
            .expect_err("conversion must reject the type");
        assert_eq!(err.code(), grafile::ErrorCode::Type, "{source}");
    }
}

#[test]
fn null_safe_and_list_conversions() {
    let mut conn = connection();
    let rows = query(
        &mut conn,
        "RETURN toIntegerOrNull('7'), toIntegerOrNull([1]), toFloatOrNull({a: 1}), \
         toStringOrNull(1.5), toStringOrNull([1]), toBooleanOrNull(1), toBooleanOrNull('TRUE'), \
         toIntegerOrNull(null)",
    );
    assert_eq!(
        rows,
        vec![vec![
            "7", "null", "null", "1.5", "null", "null", "true", "null"
        ]]
    );
    let rows = query(
        &mut conn,
        "RETURN toIntegerList(['1', 2.9, 'x', [3], null]), toFloatList([1, '2.5']), \
         toStringList([1, true, {a: 1}]), toBooleanList(['false', 0, true]), \
         toIntegerList(null)",
    );
    assert_eq!(
        rows,
        vec![vec![
            "[1, 2, null, null, null]",
            "[1.0, 2.5]",
            "[1, true, null]",
            "[false, null, true]",
            "null"
        ]]
    );
    for source in ["RETURN toIntegerList('1')", "RETURN toStringList(5)"] {
        conn.query(source, &Params::new())
            .expect_err("list conversions require a list");
    }
}

#[test]
fn predicate_and_type_helpers() {
    let mut conn = connection();
    let rows = query(
        &mut conn,
        "RETURN isEmpty(''), isEmpty([1]), isEmpty({}), isEmpty(null), \
         isNaN(0.0 / 0.0), isNaN(1), isNaN(null), \
         nullIf(1, 1), nullIf(1, 2), nullIf(null, 1)",
    );
    assert_eq!(
        rows,
        vec![vec![
            "true", "false", "true", "null", "true", "false", "null", "null", "1", "null"
        ]]
    );
    let rows = query(
        &mut conn,
        "RETURN valueType(1), valueType(null), valueType([1, null]), valueType('a'), \
         valueType(date('2026-11-07')), valueType({a: 1})",
    );
    assert_eq!(
        rows,
        vec![vec![
            "INTEGER NOT NULL",
            "NULL",
            "LIST<INTEGER> NOT NULL",
            "STRING NOT NULL",
            "DATE NOT NULL",
            "MAP NOT NULL"
        ]]
    );
    for source in ["RETURN isEmpty(1)", "RETURN isNaN('x')"] {
        conn.query(source, &Params::new())
            .expect_err("helpers reject other types");
    }
}

#[test]
fn string_helpers_and_aliases() {
    let mut conn = connection();
    seed(&mut conn);
    let rows = query(
        &mut conn,
        "RETURN btrim('  a  '), btrim('xxaxx', 'x'), ltrim('xya', 'yx'), rtrim('ayx', 'xy'), \
         btrim(null), btrim('a', null), char_length('héllo'), upper('a'), lower('B'), \
         point.distance(point({x: 0, y: 0}), point({x: 3, y: 4}))",
    );
    assert_eq!(
        rows,
        vec![vec!["a", "a", "a", "a", "null", "null", "5", "A", "b", "5"]]
    );
    let rows = query(
        &mut conn,
        "MATCH (a:Person {name: 'alice'})-[r:KNOWS]->() \
         RETURN elementId(a) = toString(id(a)), elementId(r) = toString(id(r)), elementId(null)",
    );
    assert_eq!(rows, vec![vec!["true", "true", "null"]]);
}

#[test]
fn round_honours_precision_and_mode() {
    let mut conn = connection();
    let rows = query(
        &mut conn,
        "RETURN round(1.2345, 2), round(2.5), round(-2.5, 0, 'HALF_EVEN'), \
         round(1.25, 1, 'HALF_DOWN'), round(1.21, 1, 'UP'), round(1234, -2)",
    );
    assert_eq!(rows, vec![vec!["1.23", "3", "-2", "1.2", "1.3", "1200"]]);
    let err = conn
        .query("RETURN round(1.5, 0, 'SIDEWAYS')", &Params::new())
        .expect_err("unknown mode");
    assert_eq!(err.code(), grafile::ErrorCode::Range);
}

#[test]
fn function_calls_check_their_argument_count() {
    let mut conn = connection();
    for (source, message) in [
        (
            "RETURN sqrt(4, 5)",
            "Too many parameters for function 'sqrt'",
        ),
        (
            "RETURN toUpper()",
            "Insufficient parameters for function 'toUpper'",
        ),
        (
            "RETURN coalesce()",
            "Insufficient parameters for function 'coalesce'",
        ),
    ] {
        let err = conn.query(source, &Params::new()).expect_err(source);
        assert_eq!(err.code(), grafile::ErrorCode::Syntax, "{source}");
        assert!(err.message().contains(message), "{err}");
    }
    let rows = query(
        &mut conn,
        "RETURN substring('abc', 1), range(1, 5, 2), trim(' a ')",
    );
    assert_eq!(rows, vec![vec!["bc", "[1, 3, 5]", "a"]]);
}

#[test]
fn integer_overflow_and_division_by_zero_are_errors() {
    let mut conn = connection();
    for source in [
        "RETURN 9223372036854775807 + 1",
        "RETURN -9223372036854775807 - 2",
        "RETURN 4611686018427387904 * 2",
        "RETURN -9223372036854775808 / -1",
        "RETURN -(-9223372036854775808)",
        "RETURN abs(-9223372036854775808)",
        "UNWIND [9223372036854775807, 1] AS x RETURN sum(x)",
        "RETURN 5 / 0",
        "RETURN 5 % 0",
    ] {
        let err = conn.query(source, &Params::new()).expect_err(source);
        assert!(
            err.message().starts_with("ArithmeticError"),
            "{source}: {err}"
        );
    }
    let rows = query(&mut conn, "RETURN 5.0 / 0, -9223372036854775808 % -1");
    assert_eq!(rows, vec![vec!["inf", "0"]]);
}

#[test]
fn float_to_string_matches_neo4j() {
    let mut conn = connection();
    let rows = query(
        &mut conn,
        "RETURN toString(1e20), toString(1e7), toString(1234567.5), toString(0.001), \
         toString(-1.5e-7), toString(1.0 / 0), 'x' + 2.5",
    );
    assert_eq!(
        rows,
        vec![vec![
            "1.0E20",
            "1.0E7",
            "1234567.5",
            "0.001",
            "-1.5E-7",
            "Infinity",
            "x2.5"
        ]]
    );
}

#[test]
fn regex_matches_whole_strings() {
    let mut conn = connection();
    seed(&mut conn);
    let rows = query(
        &mut conn,
        "RETURN 'abc' =~ 'b', 'abc' =~ 'a.*', 'ab' =~ 'a|ab', null =~ 'a', 1 =~ '1'",
    );
    assert_eq!(rows, [["false", "true", "true", "null", "null"]]);
    // One pattern for every row, then a pattern per row.
    let rows = query(
        &mut conn,
        "MATCH (n:Person) \
         RETURN n.name =~ '.*o.*', n.name =~ (left(n.name, 1) + '.*') ORDER BY n.name",
    );
    assert_eq!(
        rows,
        [["false", "true"], ["true", "true"], ["true", "true"]]
    );
    let err = conn
        .query("RETURN 'x' =~ '('", &Params::new())
        .expect_err("unclosed group");
    assert_eq!(err.code(), grafile::ErrorCode::Range);
    assert!(
        err.message().contains("invalid regular expression"),
        "{err}"
    );
}

#[test]
fn point_maps_take_a_crs_and_reject_unknown_keys() {
    let mut conn = connection();
    let rows = query(
        &mut conn,
        "RETURN point({x: 1, y: 2, crs: 'wgs-84'}).srid, \
                point({x: 1, y: 2, z: 3, crs: 'cartesian-3d'}).crs",
    );
    assert_eq!(rows, [["4326", "cartesian-3d"]]);
    for source in [
        "RETURN point({x: 1, y: 2, foo: 3})",
        "RETURN point({x: 1, y: 2, crs: 'mars'})",
        "RETURN point({longitude: 0, latitude: 91})",
    ] {
        let err = conn.query(source, &Params::new()).expect_err(source);
        assert_eq!(err.code(), grafile::ErrorCode::Type, "{source}");
    }
}

/// `UNWIND range(...)` generates its integers lazily; it must produce
/// exactly what the materialized `range()` list holds, and fail the same
/// way.
#[test]
fn unwound_ranges_match_materialized_ranges() {
    let mut conn = connection();
    let max = i64::MAX;
    let min = i64::MIN;
    let cases = [
        "0, 5".to_owned(),
        "5, 0, -2".to_owned(),
        "0, -3".to_owned(),
        "0, 0, -7".to_owned(),
        "1, 0, 2".to_owned(),
        "0, 1, -2".to_owned(),
        "-7, 7, 3".to_owned(),
        "7, -7, -3".to_owned(),
        "1, 10, 9".to_owned(),
        "1, 10, 10".to_owned(),
        format!("{}, {max}", max - 2),
        format!("{}, {min}, -1", min + 2),
        format!("{min}, {max}, {max}"),
        format!("{max}, {min}, {min}"),
        format!("{}, {max}, 2", max - 3),
        "null, 3".to_owned(),
        "1, null".to_owned(),
        "1, 3, null".to_owned(),
    ];
    for args in &cases {
        let lazy = query(
            &mut conn,
            &format!("UNWIND range({args}) AS x RETURN collect(x) AS xs"),
        );
        let eager = query(
            &mut conn,
            &format!("RETURN coalesce(range({args}), []) AS xs"),
        );
        assert_eq!(lazy, eager, "range({args})");
    }
    for args in ["2, 8, 0", "1.1, 8, 1", "1, 'x'", "0, 10000000"] {
        let lazy = conn
            .query(
                &format!("UNWIND range({args}) AS x RETURN count(x)"),
                &Params::new(),
            )
            .map(|_| ())
            .expect_err("lazy range fails");
        let eager = conn
            .query(&format!("RETURN range({args})"), &Params::new())
            .map(|_| ())
            .expect_err("range fails");
        assert_eq!(lazy.code(), eager.code(), "range({args})");
        assert_eq!(lazy.message(), eager.message(), "range({args})");
    }
    let counted = query(
        &mut conn,
        "UNWIND range(1, 9999999) AS x RETURN count(x), sum(x)",
    );
    assert_eq!(counted, vec![vec!["9999999", "49999995000000"]]);
}
