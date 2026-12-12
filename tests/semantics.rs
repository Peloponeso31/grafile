//! Comparison, membership and ordering semantics.

mod support;

use support::{connection, query};

#[test]
fn equality_is_false_across_types() {
    let mut conn = connection();
    let rows = query(
        &mut conn,
        "RETURN 1 = '1' AS a, [1] = 1 AS b, {k: null} = {} AS c, \
         {k: 1, l: 2} = {k: 1, l: 2} AS d, {k: null} = {k: null} AS e, \
         {k: 1} = {k: null} AS f",
    );
    assert_eq!(
        rows,
        vec![vec!["false", "false", "false", "true", "null", "null"]]
    );
}

#[test]
fn nan_is_not_equal_or_ordered() {
    let mut conn = connection();
    let rows = query(
        &mut conn,
        "RETURN (0.0 / 0.0 = 0.0 / 0.0) AS a, (0.0 / 0.0 <> 0.0 / 0.0) AS b, \
         (0.0 / 0.0 > 1) AS c, (0.0 / 0.0 = 1) AS d",
    );
    assert_eq!(rows, vec![vec!["false", "true", "false", "false"]]);
}

#[test]
fn list_comparisons_are_lexicographic_with_nulls_unknown() {
    let mut conn = connection();
    let rows = query(
        &mut conn,
        "RETURN [1, 0] >= [1] AS a, [1, null] >= [1] AS b, [1, 2] >= [1, null] AS c, \
         [1, 2] < [3, 4] AS d, [1] < [1, 2] AS e",
    );
    assert_eq!(rows, vec![vec!["true", "true", "null", "true", "true"]]);
}

#[test]
fn membership_type_mismatches_are_false() {
    let mut conn = connection();
    let rows = query(
        &mut conn,
        "RETURN 5 IN ['a'] AS a, null IN [] AS b, [1, 2] IN [[2, 1]] AS c, \
         2 IN [null, 1] AS d, [1, 2] IN [[1, 2]] AS e",
    );
    assert_eq!(rows, vec![vec!["false", "false", "false", "null", "true"]]);
}

#[test]
fn ordering_uses_the_neo4j_type_order_with_nulls_last() {
    let mut conn = connection();
    let rows = query(
        &mut conn,
        "UNWIND [1.5, ['list'], 'text', null, false, {a: 'map'}] AS types \
         WITH types ORDER BY types RETURN types",
    );
    assert_eq!(
        rows,
        vec![
            vec!["{a: map}"],
            vec!["[list]"],
            vec!["text"],
            vec!["false"],
            vec!["1.5"],
            vec!["null"],
        ]
    );
}

#[test]
fn ordering_places_points_and_temporal_values_between_paths_and_strings() {
    let mut conn = connection();
    conn.execute("CREATE (:O)-[:R]->(:O)").expect("seed");
    let source = "MATCH p = (n)-[r]->() WITH n, r, p LIMIT 1 \
         UNWIND [1, 'a', true, null, [1], {k: 1}, n, r, p, duration('P1D'), \
         localtime('10:00'), time('10:00Z'), date('2020-01-01'), \
         localdatetime('2020-01-01T00:00'), datetime('2020-01-01T00:00Z'), \
         point({x: 1, y: 1})] AS v \
         RETURN valueType(v) ORDER BY v";
    let expected = [
        "MAP NOT NULL",
        "NODE NOT NULL",
        "RELATIONSHIP NOT NULL",
        "LIST<INTEGER NOT NULL> NOT NULL",
        "PATH NOT NULL",
        "POINT NOT NULL",
        "ZONED DATETIME NOT NULL",
        "LOCAL DATETIME NOT NULL",
        "DATE NOT NULL",
        "ZONED TIME NOT NULL",
        "LOCAL TIME NOT NULL",
        "DURATION NOT NULL",
        "STRING NOT NULL",
        "BOOLEAN NOT NULL",
        "INTEGER NOT NULL",
        "NULL",
    ];
    let rows = query(&mut conn, source);
    assert_eq!(rows, expected.map(|name| vec![name.to_owned()]));
    let rows = query(&mut conn, &source.replace("ORDER BY v", "ORDER BY v DESC"));
    let mut descending = expected.map(|name| vec![name.to_owned()]);
    descending.reverse();
    assert_eq!(rows, descending);
    // min and max follow the same order across types.
    let rows = query(
        &mut conn,
        "UNWIND [date('2020-01-01'), 'a', point({x: 1, y: 1}), 2] AS v \
         RETURN valueType(min(v)), valueType(max(v))",
    );
    assert_eq!(rows, vec![vec!["POINT NOT NULL", "INTEGER NOT NULL"]]);
}

#[test]
fn durations_and_points_are_not_ordered_by_comparison_operators() {
    let mut conn = connection();
    let rows = query(
        &mut conn,
        "RETURN duration('P1M') < duration('P31D') AS a, \
         duration('P1D') >= duration('PT1H') AS b, \
         point({x: 1, y: 1}) < point({x: 2, y: 2}) AS c, \
         point({x: 1, y: 1}) <= point({x: 1, y: 1}) AS d, \
         duration('P1D') = duration('P1D') AS e, \
         date('2020-01-01') < date('2020-01-02') AS f",
    );
    assert_eq!(
        rows,
        vec![vec!["null", "null", "null", "null", "true", "true"]]
    );
}

#[test]
fn concatenation_operator_joins_strings_and_lists_only() {
    let mut conn = connection();
    let rows = query(
        &mut conn,
        "RETURN 'a' || 'b' || 'c', [1] || [2, 3], 'a' || null, null || [1]",
    );
    assert_eq!(rows, vec![vec!["abc", "[1, 2, 3]", "null", "null"]]);
    for source in ["RETURN 'a' || 1", "WITH 1 AS x RETURN [1] || x"] {
        conn.query(source, &grafile::api::Params::new())
            .expect_err("|| rejects other types");
    }
}

#[test]
fn type_predicates_check_types_nullability_and_unions() {
    let mut conn = connection();
    let rows = query(
        &mut conn,
        "RETURN 1 IS :: INTEGER, 1 IS :: INTEGER NOT NULL, null IS :: INTEGER, \
         null IS :: INTEGER NOT NULL, 1.5 IS :: INTEGER | FLOAT, 'x' IS NOT :: STRING, \
         [1, 2] IS :: LIST<INT NOT NULL>, [1, null] IS :: LIST<INTEGER NOT NULL>, \
         date('2026-11-07') IS TYPED DATE, localtime('12:00') IS :: TIME WITHOUT TIME ZONE, \
         {a: 1} IS :: ANY MAP, 1 IS :: ANY, null IS :: ANY NOT NULL, null IS :: NULL",
    );
    assert_eq!(
        rows,
        vec![vec![
            "true", "true", "true", "false", "true", "false", "true", "false", "true", "true",
            "true", "true", "false", "true"
        ]]
    );
    conn.query("RETURN 1 IS :: WIDGET", &grafile::api::Params::new())
        .expect_err("unknown type");
}

#[test]
fn sql_trim_forms_desugar_to_trim_functions() {
    let mut conn = connection();
    let rows = query(
        &mut conn,
        "RETURN trim('  a  '), trim(BOTH 'x' FROM 'xxaxx'), trim(LEADING 'x' FROM 'xxa'), \
         trim(TRAILING FROM 'a  '), trim('y' FROM 'yay')",
    );
    assert_eq!(rows, vec![vec!["a", "a", "a", "a", "a"]]);
}
