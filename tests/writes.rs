//! Write clauses: CREATE, SET, SET +=, REMOVE, DELETE, MERGE and FOREACH.

mod support;

use support::{connection, query, seed};

#[test]
fn set_and_delete() {
    let mut conn = connection();
    seed(&mut conn);
    conn.execute("MATCH (n:Person {name: 'bob'}) SET n.age = 26")
        .expect("set");
    let rows = query(&mut conn, "MATCH (n:Person {name: 'bob'}) RETURN n.age");
    assert_eq!(rows, vec![vec!["26"]]);

    // Deleting a connected node requires DETACH.
    let err = conn
        .execute("MATCH (n:Person {name: 'bob'}) DELETE n")
        .expect_err("constraint");
    assert_eq!(err.code(), grafile::ErrorCode::Constraint);
    conn.execute("MATCH (n:Person {name: 'bob'}) DETACH DELETE n")
        .expect("detach delete");
    let rows = query(&mut conn, "MATCH (n:Person) RETURN count(*)");
    assert_eq!(rows, vec![vec!["2"]]);
}

#[test]
fn merge_is_idempotent() {
    let mut conn = connection();
    conn.execute("MERGE (n:Person {name: 'dave'})")
        .expect("merge");
    conn.execute("MERGE (n:Person {name: 'dave'})")
        .expect("merge");
    let rows = query(&mut conn, "MATCH (n:Person) RETURN count(*)");
    assert_eq!(rows, vec![vec!["1"]]);
    conn.execute("MATCH (n:Person {name: 'dave'}) MERGE (n)-[:KNOWS]->(m:Person {name: 'eve'})")
        .expect("merge edge");
    let rows = query(
        &mut conn,
        "MATCH (:Person)-[r:KNOWS]->(:Person) RETURN count(r)",
    );
    assert_eq!(rows, vec![vec!["1"]]);
}

#[test]
fn merge_on_create_and_on_match() {
    let mut conn = connection();
    conn.execute("MERGE (n:Person {name: 'frank'}) ON CREATE SET n.created = true")
        .expect("merge create");
    conn.execute("MERGE (n:Person {name: 'frank'}) ON MATCH SET n.seen = true")
        .expect("merge match");
    let rows = query(
        &mut conn,
        "MATCH (n:Person {name: 'frank'}) RETURN n.created, n.seen",
    );
    assert_eq!(rows, vec![vec!["true", "true"]]);
}

#[test]
fn create_with_bound_variables() {
    let mut conn = connection();
    seed(&mut conn);
    conn.execute(
        "MATCH (a:Person {name: 'alice'}) CREATE (a)-[:WORKS_AT]->(c:Company {name: 'acme'})",
    )
    .expect("create with bound");
    let rows = query(
        &mut conn,
        "MATCH (:Person)-[:WORKS_AT]->(c:Company) RETURN c.name",
    );
    assert_eq!(rows, vec![vec!["acme"]]);
}

#[test]
fn set_append_merges_properties() {
    let mut conn = connection();
    conn.execute("CREATE (:A {name: 'a', keep: 1})")
        .expect("create");
    let rows = query(
        &mut conn,
        "MATCH (n:A) SET n += {name: 'b', extra: 2, gone: null} RETURN n.name AS name, n.keep AS keep, n.extra AS extra",
    );
    assert_eq!(rows, vec![vec!["b", "1", "2"]]);
    let rows = query(&mut conn, "MATCH (n:A) RETURN n.gone IS NULL");
    assert_eq!(rows, vec![vec!["true"]]);
}

#[test]
fn set_append_on_null_is_a_no_op() {
    let mut conn = connection();
    let rows = query(
        &mut conn,
        "OPTIONAL MATCH (n:Missing) SET n += {num: 1} RETURN n",
    );
    assert_eq!(rows, vec![vec!["null"]]);
}

#[test]
fn set_append_merges_relationship_properties() {
    let mut conn = connection();
    conn.execute("CREATE (:A)-[:T {since: 1}]->(:B)")
        .expect("create");
    let rows = query(
        &mut conn,
        "MATCH ()-[r:T]->() SET r += {since: 2, extra: 3} RETURN r.since AS since, r.extra AS extra",
    );
    assert_eq!(rows, vec![vec!["2", "3"]]);
}

#[test]
fn merge_matches_whole_path_atomically() {
    let mut conn = connection();
    conn.execute("CREATE (:Person {name: 'gina'})-[:KNOWS]->(:Person {name: 'hank'})")
        .expect("seed");
    conn.execute("MERGE (:Person {name: 'gina'})-[:KNOWS]->(:Person {name: 'hank'})")
        .expect("merge path");
    // The whole path exists, so the MERGE matches it without creating.
    let rows = query(&mut conn, "MATCH (n:Person) RETURN count(*)");
    assert_eq!(rows, vec![vec!["2"]]);
    let rows = query(&mut conn, "MATCH ()-[r:KNOWS]->() RETURN count(r)");
    assert_eq!(rows, vec![vec!["1"]]);
}

#[test]
fn merge_creates_fresh_endpoints_when_path_is_absent() {
    let mut conn = connection();
    conn.execute("CREATE (:Person {name: 'iris'})")
        .expect("seed");
    conn.execute("MERGE (:Person {name: 'iris'})-[:KNOWS]->(:Person {name: 'jack'})")
        .expect("merge path");
    // The whole path is absent, so the existing `iris` node is not reused.
    let rows = query(&mut conn, "MATCH (n:Person) RETURN count(*)");
    assert_eq!(rows, vec![vec!["3"]]);
}

#[test]
fn merge_respects_relationship_direction_when_matching() {
    let mut conn = connection();
    conn.execute("CREATE (:Person {name: 'kim'})-[:KNOWS]->(:Person {name: 'lena'})")
        .expect("seed");
    conn.execute("MERGE (:Person {name: 'lena'})-[:KNOWS]->(:Person {name: 'kim'})")
        .expect("merge path");
    // The reverse edge is created; the existing edge is not reused.
    let rows = query(&mut conn, "MATCH ()-[r:KNOWS]->() RETURN count(r)");
    assert_eq!(rows, vec![vec!["2"]]);
    // An undirected pattern matches edges in both directions.
    conn.execute("MERGE (:Person {name: 'lena'})-[:KNOWS]-(:Person {name: 'kim'})")
        .expect("merge undirected");
    let rows = query(&mut conn, "MATCH ()-[r:KNOWS]->() RETURN count(r)");
    assert_eq!(rows, vec![vec!["2"]]);
}

#[test]
fn merge_binds_matched_path() {
    let mut conn = connection();
    conn.execute("CREATE (:Person {name: 'mia'})-[:KNOWS]->(:Person {name: 'nate'})")
        .expect("seed");
    let rows = query(
        &mut conn,
        "MERGE p = (:Person {name: 'mia'})-[:KNOWS]->(:Person {name: 'nate'}) RETURN length(p)",
    );
    assert_eq!(rows, vec![vec!["1"]]);
}

#[test]
fn merge_emits_one_row_per_match() {
    let mut conn = connection();
    conn.execute("CREATE (:Person {name: 'olga'})")
        .expect("seed");
    conn.execute("MATCH (a:Person) MERGE (a)-[:KNOWS]->(:Person {name: 'pete'})")
        .expect("merge edge");
    conn.execute("MATCH (a:Person) MERGE (a)-[:KNOWS]->(:Person {name: 'pete'})")
        .expect("merge edge again");
    let rows = query(
        &mut conn,
        "MATCH (:Person {name: 'olga'})-[r:KNOWS]->(:Person {name: 'pete'}) RETURN count(r)",
    );
    assert_eq!(rows, vec![vec!["1"]]);
}

#[test]
fn set_entity_copies_properties() {
    let mut conn = connection();
    conn.execute("CREATE (:Person {name: 'ravi', age: 40, city: 'oslo'})")
        .expect("seed");
    conn.execute("CREATE (:Person {name: 'sara'})")
        .expect("seed");
    conn.execute("MATCH (a:Person {name: 'ravi'}), (b:Person {name: 'sara'}) SET b = a")
        .expect("copy properties");
    // The copy replaces every property, including the name.
    let rows = query(
        &mut conn,
        "MATCH (n:Person {name: 'ravi'}) RETURN count(*), max(n.age)",
    );
    assert_eq!(rows, vec![vec!["2", "40"]]);
}

#[test]
fn writes_on_entities_unwound_from_lists() {
    let mut conn = connection();
    conn.execute("CREATE (:Person {name: 'ravi', age: 40})")
        .expect("seed");
    let rows = query(
        &mut conn,
        "MATCH (a:Person) WITH collect(a) AS people UNWIND people AS n \
         SET n.age = 41, n.city = 'oslo' RETURN n.age, n.city",
    );
    assert_eq!(rows, vec![vec!["41", "oslo"]]);
    let rows = query(
        &mut conn,
        "MATCH (a:Person) WITH collect(a) AS people UNWIND people AS n \
         REMOVE n.city RETURN n.city",
    );
    assert_eq!(rows, vec![vec!["null"]]);
    let rows = query(
        &mut conn,
        "MATCH (a:Person) WITH collect(a) AS people UNWIND people AS n \
         DETACH DELETE n RETURN count(*)",
    );
    assert_eq!(rows, vec![vec!["1"]]);
}

#[test]
fn dynamic_property_access_on_entities() {
    let mut conn = connection();
    conn.execute(
        "CREATE (:Person {name: 'tara'})-[:KNOWS {since: 2019}]->(:Person {name: 'umar'})",
    )
    .expect("seed");
    let rows = query(
        &mut conn,
        "MATCH (n:Person {name: 'tara'})-[r:KNOWS]->() RETURN n['name'], r['since'], n['missing']",
    );
    assert_eq!(rows, vec![vec!["tara", "2019", "null"]]);
}

#[test]
fn create_respects_relationship_direction() {
    let mut conn = connection();
    conn.execute("CREATE (:A)<-[:R]-(:B), (:C)-[:S]->(:D)")
        .expect("create");
    let rows = query(
        &mut conn,
        "MATCH (b:B)-[:R]->(a:A) RETURN labels(a), labels(b)",
    );
    assert_eq!(rows, vec![vec!["[A]", "[B]"]]);
    let rows = query(
        &mut conn,
        "MATCH (c:C)-[:S]->(d:D) RETURN labels(c), labels(d)",
    );
    assert_eq!(rows, vec![vec!["[C]", "[D]"]]);
}

#[test]
fn foreach_creates_per_element() {
    let mut conn = connection();
    seed(&mut conn);
    conn.execute(
        "MATCH (n:Person {name: 'alice'}) FOREACH (x IN [1, 2, 3] | CREATE (:Tag {v: x}))",
    )
    .expect("foreach create");
    let rows = query(&mut conn, "MATCH (t:Tag) RETURN count(*)");
    assert_eq!(rows, vec![vec!["3"]]);
    let rows = query(&mut conn, "MATCH (t:Tag) RETURN count(*) ORDER BY count(*)");
    assert_eq!(rows, vec![vec!["3"]]);
}

#[test]
fn foreach_updates_and_nests() {
    let mut conn = connection();
    seed(&mut conn);
    conn.execute("MATCH (n:Person {name: 'alice'}) FOREACH (x IN [1, 2] | SET n.step = x)")
        .expect("foreach set");
    let rows = query(&mut conn, "MATCH (n:Person {name: 'alice'}) RETURN n.step");
    assert_eq!(rows, vec![vec!["2"]]);
    conn.execute(
        "FOREACH (x IN [1, 2] | FOREACH (y IN [10, 20] | CREATE (:Pair {v: x * 100 + y})))",
    )
    .expect("nested foreach");
    let rows = query(&mut conn, "MATCH (p:Pair) RETURN count(*)");
    assert_eq!(rows, vec![vec!["4"]]);
}

#[test]
fn relationships_never_attach_to_nodes_deleted_by_the_statement() {
    let mut conn = connection();
    for source in [
        "CREATE (n:D) WITH n DELETE n CREATE (n)-[:R]->(:M)",
        "CREATE (n:D) WITH n DELETE n CREATE (:M)-[:R]->(n)",
        "CREATE (n:D) WITH n DELETE n MERGE (n)-[:R]->(:M)",
        "CREATE (n:D) WITH n DELETE n FOREACH (x IN [1] | CREATE (n)-[:R]->(:M))",
    ] {
        let err = conn.execute(source).expect_err(source);
        assert_eq!(err.code(), grafile::ErrorCode::NotFound, "{source}");
    }
    // Every statement rolled back whole, and the integrity check that runs
    // when `conn` drops finds no dangling relationship.
    let rows = query(&mut conn, "MATCH (n) RETURN count(n)");
    assert_eq!(rows, vec![vec!["0"]]);
}

#[test]
fn repeated_map_keys_keep_their_last_value() {
    let mut conn = connection();
    let rows = query(
        &mut conn,
        "WITH 5 AS x RETURN {a: 1, b: 2, a: 3} AS m, {a: x, a: null} AS n, \
         {a: x, b: 1, a: x + 1} AS o",
    );
    assert_eq!(
        rows,
        vec![vec!["{a: 3, b: 2}", "{a: null}", "{a: 6, b: 1}"]]
    );
    // Created entities store each key once, with its last value: literal and
    // computed values mix in source order, and a null winner drops the key.
    conn.execute(
        "WITH 5 AS x CREATE (:K {i: 1, a: x, a: 2}), (:K {i: 2, a: 2, a: x}), \
         (:K {i: 3, a: 1, a: null}), (:K {i: 4})-[:R {w: 1, w: 2}]->(:K {i: 5})",
    )
    .expect("create");
    let rows = query(
        &mut conn,
        "MATCH (n:K) RETURN n.i, n.a, size(keys(n)) ORDER BY n.i",
    );
    assert_eq!(
        rows,
        vec![
            vec!["1", "2", "2"],
            vec!["2", "5", "2"],
            vec!["3", "null", "1"],
            vec!["4", "null", "1"],
            vec!["5", "null", "1"],
        ]
    );
    let rows = query(&mut conn, "MATCH ()-[r:R]->() RETURN r.w, size(keys(r))");
    assert_eq!(rows, vec![vec!["2", "1"]]);
    conn.execute("MATCH (n:K {i: 1}) SET n = {b: 1, b: 2}")
        .expect("replace");
    let rows = query(
        &mut conn,
        "MATCH (n:K) WHERE n.b IS NOT NULL RETURN keys(n), n.b",
    );
    assert_eq!(rows, vec![vec!["[b]", "2"]]);
    // MERGE looks for the winning value.
    conn.execute("MERGE (n:K {i: 2, i: 5})").expect("merge");
    let rows = query(&mut conn, "MATCH (n:K) RETURN count(n)");
    assert_eq!(rows, vec![vec!["5"]]);
}

#[test]
fn set_copies_entity_properties_with_either_operator() {
    let mut conn = connection();
    conn.execute("CREATE (:A {x: 1})-[:R {w: 5}]->(:B {z: 3})")
        .expect("seed");
    let rows = query(
        &mut conn,
        "MATCH (a:A)-[r]->(b) SET b += r, r += a RETURN b.z, b.w, r.w, r.x",
    );
    assert_eq!(rows, vec![vec!["3", "5", "5", "1"]]);
    let rows = query(&mut conn, "MATCH (b:B) SET b = null RETURN keys(b)");
    assert_eq!(rows, vec![vec!["[]"]]);
    let err = conn
        .execute("MATCH (a:A) SET a += 5")
        .expect_err("not a map");
    assert_eq!(err.code(), grafile::ErrorCode::Type);
}

/// One property per stored value type, including lists, zoned
/// datetimes and 3D points, so single-property reads must step over every
/// encoding to reach later keys.
const EVERY_TYPE: [(&str, &str); 16] = [
    ("t", "true"),
    ("f", "false"),
    ("i", "-9223372036854775807"),
    ("x", "-0.25"),
    ("m", "-12.50m"),
    ("s", "'grüße'"),
    ("l", "['a', '', 'grüße']"),
    (
        "lz",
        "[datetime('2020-01-01T00:00[Asia/Tokyo]'), datetime('2020-06-01T00:00Z')]",
    ),
    ("d", "date('2020-02-29')"),
    ("lt", "localtime('12:34:56.789')"),
    ("tm", "time('12:00:00.5+02:00')"),
    ("ldt", "localdatetime('1999-12-31T23:59:59.999999999')"),
    ("dt", "datetime('2021-03-28T03:30[Europe/Berlin]')"),
    ("du", "duration('P1Y2M3DT4H5M6.7S')"),
    ("p2", "point({x: 1.5, y: -2})"),
    ("p3", "point({longitude: 10, latitude: 20, height: 30})"),
];

#[test]
fn single_property_reads_match_whole_record_reads() {
    let mut conn = connection();
    // Key ids follow first use: `Keys` holds every key with a gap key
    // before each, so `Sparse` (no gap keys) leaves holes between ids.
    let all: Vec<String> = EVERY_TYPE
        .iter()
        .flat_map(|(key, value)| [format!("g_{key}: 0"), format!("{key}: {value}")])
        .collect();
    let some: Vec<String> = EVERY_TYPE
        .iter()
        .map(|(key, value)| format!("{key}: {value}"))
        .collect();
    conn.execute(&format!("CREATE (:Keys {{{}}})", all.join(", ")))
        .expect("keys");
    conn.execute(&format!(
        "CREATE (a:A:C:E {{{0}}})-[:R {{{0}}}]->(b:B:D)",
        some.join(", ")
    ))
    .expect("sparse");
    for (key, _) in EVERY_TYPE {
        for (pattern, var) in [("(n:A)", "n"), ("()-[n:R]->()", "n")] {
            let rows = query(
                &mut conn,
                &format!(
                    "MATCH {pattern} RETURN {var}.{key}, properties({var}).{key}, \
                     {var}.g_{key}, {var}.zz_{key}, {var}['{key}']"
                ),
            );
            let [row] = &rows[..] else {
                panic!("one row expected, got {rows:?}");
            };
            assert_eq!(row[0], row[1], "{pattern} key {key}");
            assert_ne!(row[0], "null", "{pattern} key {key}");
            assert_eq!(row[2], "null", "{pattern} gap key g_{key}");
            assert_eq!(row[3], "null", "{pattern} unknown key zz_{key}");
            assert_eq!(row[0], row[4], "{pattern} dynamic key {key}");
        }
    }
    let rows = query(
        &mut conn,
        "MATCH (n) WHERE NOT n:Keys \
         RETURN n:A, n:B, n:C, n:D, n:E, n:Keys, n:Missing ORDER BY n:A DESC",
    );
    assert_eq!(
        rows,
        vec![
            vec!["true", "false", "true", "false", "true", "false", "false"],
            vec!["false", "true", "false", "true", "false", "false", "false"],
        ]
    );
}

/// About 200 characters: enough that rewriting every record splits leaves.
const PAD: &str = "reduce(s = '', x IN range(1, 20) | s + 'abcdefghij')";
/// About 3 000 characters: more than a 4 KiB page stores inline.
const BIG: &str = "reduce(s = '', x IN range(1, 300) | s + 'abcdefghij')";

#[test]
fn scans_that_rewrite_their_own_records_visit_each_row_once() {
    let mut conn = connection();
    conn.execute("UNWIND range(1, 1500) AS i CREATE (:N {i: i})-[:R {i: i}]->(:M {i: i})")
        .expect("seed");
    let visits = |conn: &mut support::Checked, pattern: &str, var: &str| {
        query(
            conn,
            &format!("MATCH {pattern} RETURN count({var}), min({var}.v), max({var}.v)"),
        )
    };
    for (write, expected) in [
        // Growing every record splits the leaves the scan walks.
        (
            format!("MATCH (n) SET n.v = coalesce(n.v, 0) + 1, n.pad = {PAD}"),
            1,
        ),
        // Same-size rewrites happen in place.
        ("MATCH (n) SET n.v = n.v + 1".to_owned(), 2),
        // Shrinking leaves fragmented space behind.
        ("MATCH (n) SET n.v = n.v + 1 REMOVE n.pad".to_owned(), 3),
        // Values too large for the page move to overflow chains and back.
        (format!("MATCH (n) SET n.v = n.v + 1, n.big = {BIG}"), 4),
        ("MATCH (n) SET n.v = n.v + 1 REMOVE n.big".to_owned(), 5),
    ] {
        conn.execute(&write).expect(&write);
        let expected = expected.to_string();
        assert_eq!(
            visits(&mut conn, "(n)", "n"),
            [["3000", expected.as_str(), expected.as_str()]],
            "{write}"
        );
    }
    for (write, expected) in [
        (
            format!("MATCH ()-[r]->() SET r.v = coalesce(r.v, 0) + 1, r.pad = {PAD}"),
            1,
        ),
        (
            format!("MATCH ()-[r]->() SET r.v = r.v + 1, r.big = {BIG}"),
            2,
        ),
        (
            "MATCH ()-[r]->() SET r.v = r.v + 1 REMOVE r.big, r.pad".to_owned(),
            3,
        ),
    ] {
        conn.execute(&write).expect(&write);
        let expected = expected.to_string();
        assert_eq!(
            visits(&mut conn, "()-[r]->()", "r"),
            [["1500", expected.as_str(), expected.as_str()]],
            "{write}"
        );
    }
    // Deleting while scanning removes exactly the matching rows.
    conn.execute("MATCH (n:N) WHERE n.i % 3 = 0 DETACH DELETE n")
        .expect("delete");
    assert_eq!(query(&mut conn, "MATCH (n:N) RETURN count(n)"), [["1000"]]);
    assert_eq!(
        query(&mut conn, "MATCH (n:N) WHERE n.i % 3 = 0 RETURN count(n)"),
        [["0"]]
    );
    assert_eq!(
        query(&mut conn, "MATCH ()-[r]->() RETURN count(r)"),
        [["1000"]]
    );
}

/// Writes over graph-free input apply row by row; the result must be what
/// eager evaluation gives: rows in input order, and a failing row undoes
/// the rows already applied.
#[test]
fn streamed_bulk_writes_match_eager_semantics() {
    let mut conn = connection();
    conn.execute("UNWIND [3, 1, 2] AS i CREATE (:Row {i: i})")
        .expect("create");
    assert_eq!(
        query(&mut conn, "MATCH (n:Row) RETURN n.i ORDER BY id(n)"),
        vec![vec!["3"], vec!["1"], vec!["2"]]
    );

    let failed = conn.execute("UNWIND [1, 2, 0] AS i CREATE (:Row {inverse: 10 / i})");
    assert!(failed.is_err(), "the third row divides by zero");
    assert_eq!(
        query(&mut conn, "MATCH (n:Row) RETURN count(n)"),
        vec![vec!["3"]]
    );

    conn.begin().expect("begin");
    let failed = conn.execute("UNWIND [5, 0] AS i CREATE (:Row {inverse: 10 / i})");
    assert!(failed.is_err());
    assert!(
        conn.commit().is_err(),
        "the failed statement dooms the transaction"
    );
    assert_eq!(
        query(&mut conn, "MATCH (n:Row) RETURN count(n)"),
        vec![vec!["3"]]
    );

    // A write whose input reads the graph still sees only the rows that
    // existed before it began.
    conn.execute("MATCH (n:Row) CREATE (:Row {copy: true})")
        .expect("copy");
    assert_eq!(
        query(&mut conn, "MATCH (n:Row) RETURN count(n)"),
        vec![vec!["6"]]
    );
    conn.execute("UNWIND range(1, 4) AS i MERGE (:Key {k: i % 2})")
        .expect("merge");
    assert_eq!(
        query(&mut conn, "MATCH (k:Key) RETURN count(k)"),
        vec![vec!["2"]]
    );
}
