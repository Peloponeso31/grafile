//! Indexes, named DDL and constraints: creation, enforcement, backfill,
//! dropping and planner use.

mod support;

use support::{connection, query, seed};

#[test]
fn index_seek_is_used() {
    let mut conn = connection();
    seed(&mut conn);
    conn.create_node_index("name", Some("Person"), true)
        .expect("index");
    let plan = conn
        .explain("MATCH (n:Person {name: 'alice'}) RETURN n.age")
        .expect("explain");
    assert!(plan.contains("seek="), "{plan}");
    let rows = query(&mut conn, "MATCH (n:Person {name: 'alice'}) RETURN n.age");
    assert_eq!(rows, vec![vec!["30"]]);
}

#[test]
fn unique_constraint_via_cypher() {
    let mut conn = connection();
    conn.execute("CREATE (:Person {email: 'a@example.com'})")
        .expect("first");
    conn.create_node_index("email", Some("Person"), true)
        .expect("index");
    let err = conn
        .execute("CREATE (:Person {email: 'a@example.com'})")
        .expect_err("duplicate");
    assert_eq!(err.code(), grafile::ErrorCode::Constraint);
}

#[test]
fn edge_unique_constraint_survives_map_replacement() {
    let mut conn = connection();
    conn.execute("CREATE (:Person)-[:KNOWS {weight: 1}]->(:Person)")
        .expect("first edge");
    conn.execute("CREATE (:Person)-[:KNOWS {weight: 2}]->(:Person)")
        .expect("second edge");
    conn.create_edge_index("weight", Some("KNOWS"), true)
        .expect("index");
    conn.execute("MATCH ()-[r:KNOWS {weight: 2}]->() SET r = {weight: 3}")
        .expect("replace");
    let rows = query(
        &mut conn,
        "MATCH ()-[r:KNOWS]->() RETURN r.weight ORDER BY r.weight",
    );
    assert_eq!(rows, vec![vec!["1"], vec!["3"]]);
    let err = conn
        .execute("MATCH ()-[r:KNOWS {weight: 3}]->() SET r = {weight: 1}")
        .expect_err("duplicate");
    assert_eq!(err.code(), grafile::ErrorCode::Constraint);
}

#[test]
fn ddl_creates_and_drops_indexes() {
    let mut conn = connection();
    conn.execute("CREATE (:Person {name: 'alice'})")
        .expect("seed");
    conn.execute("CREATE INDEX person_name IF NOT EXISTS FOR (n:Person) ON (n.name)")
        .expect("create");
    let plan = conn
        .explain("MATCH (n:Person {name: 'alice'}) RETURN n")
        .expect("explain");
    assert!(!plan.contains("seek=-"), "{plan}");
    let schema = conn.schema();
    assert_eq!(schema.node_indexes.len(), 1);
    assert_eq!(schema.node_indexes[0].name.as_deref(), Some("person_name"));
    // IF NOT EXISTS tolerates the existing name; a plain CREATE does not.
    conn.execute("CREATE INDEX person_name IF NOT EXISTS FOR (n:Person) ON (n.name)")
        .expect("again");
    let err = conn
        .execute("CREATE INDEX person_name FOR (n:Person) ON (n.name)")
        .expect_err("duplicate");
    assert_eq!(err.code(), grafile::ErrorCode::Exists);
    conn.execute("DROP INDEX person_name").expect("drop");
    assert!(conn.schema().node_indexes.is_empty());
    let err = conn.execute("DROP INDEX person_name").expect_err("missing");
    assert_eq!(err.code(), grafile::ErrorCode::NotFound);
    conn.execute("DROP INDEX person_name IF EXISTS")
        .expect("tolerated");
}

#[test]
fn ddl_unique_constraint_is_enforced_and_backfill_is_atomic() {
    let mut conn = connection();
    conn.execute("CREATE (:Person {email: 'a@x'}), (:Person {email: 'a@x'})")
        .expect("seed");
    // Backfilling a unique constraint over duplicates fails and leaves no
    // schema change behind.
    let err = conn
        .execute("CREATE CONSTRAINT person_email FOR (n:Person) REQUIRE n.email IS UNIQUE")
        .expect_err("duplicate");
    assert_eq!(err.code(), grafile::ErrorCode::Constraint);
    assert!(conn.schema().node_indexes.is_empty());
    conn.execute("MATCH (n:Person) DETACH DELETE n")
        .expect("clean");
    conn.execute("CREATE CONSTRAINT person_email FOR (n:Person) REQUIRE n.email IS UNIQUE")
        .expect("constraint");
    conn.execute("CREATE (:Person {email: 'b@x'})").expect("ok");
    let err = conn
        .execute("CREATE (:Person {email: 'b@x'})")
        .expect_err("duplicate");
    assert_eq!(err.code(), grafile::ErrorCode::Constraint);
    // Constraint-backed names are dropped through DROP CONSTRAINT.
    let err = conn
        .execute("DROP INDEX person_email")
        .expect_err("is constraint");
    assert_eq!(err.code(), grafile::ErrorCode::Misuse);
    conn.execute("DROP CONSTRAINT person_email").expect("drop");
    assert!(conn.schema().node_indexes.is_empty());
}

#[test]
fn ddl_composite_and_edge_forms() {
    let mut conn = connection();
    conn.execute("CREATE (:Person {first: 'a', last: 'b'})")
        .expect("seed");
    conn.execute("CREATE INDEX person_name FOR (n:Person) ON (n.first, n.last)")
        .expect("composite");
    // Composite indexes are not seekable yet.
    let plan = conn
        .explain("MATCH (n:Person {first: 'a'}) RETURN n")
        .expect("explain");
    assert!(plan.contains("seek=-"), "{plan}");
    conn.execute("CREATE INDEX knows_weight FOR ()-[r:KNOWS]-() ON (r.weight)")
        .expect("edge index");
    let schema = conn.schema();
    assert_eq!(schema.edge_indexes.len(), 1);
    assert_eq!(schema.edge_indexes[0].name.as_deref(), Some("knows_weight"));
    conn.execute("DROP INDEX knows_weight").expect("drop edge");
    assert!(conn.schema().edge_indexes.is_empty());
    let err = conn
        .execute("DROP CONSTRAINT person_name")
        .expect_err("is index");
    assert_eq!(err.code(), grafile::ErrorCode::Misuse);
    conn.execute("DROP INDEX person_name")
        .expect("drop composite");
    assert!(conn.schema().node_indexes.is_empty());
}

#[test]
fn not_null_constraints_are_enforced() {
    let mut conn = connection();
    conn.execute("CREATE CONSTRAINT person_name FOR (n:Person) REQUIRE n.name IS NOT NULL")
        .expect("constraint");
    conn.execute("CREATE (:Person {name: 'alice'})")
        .expect("create ok");
    let err = conn.execute("CREATE (:Person)").expect_err("missing");
    assert_eq!(err.code(), grafile::ErrorCode::Constraint);
    // Property removal in all its spellings.
    let err = conn
        .execute("MATCH (n:Person {name: 'alice'}) SET n.name = null")
        .expect_err("set null");
    assert_eq!(err.code(), grafile::ErrorCode::Constraint);
    let err = conn
        .execute("MATCH (n:Person {name: 'alice'}) REMOVE n.name")
        .expect_err("remove");
    assert_eq!(err.code(), grafile::ErrorCode::Constraint);
    let err = conn
        .execute("MATCH (n:Person {name: 'alice'}) SET n = {other: 1}")
        .expect_err("replace");
    assert_eq!(err.code(), grafile::ErrorCode::Constraint);
    let err = conn
        .execute("MATCH (n:Person {name: 'alice'}) SET n += {name: null}")
        .expect_err("merge null");
    assert_eq!(err.code(), grafile::ErrorCode::Constraint);
    // Adding the label later still enforces existence.
    conn.execute("CREATE (:Other)").expect("other");
    let err = conn
        .execute("MATCH (n:Other) SET n:Person")
        .expect_err("label add");
    assert_eq!(err.code(), grafile::ErrorCode::Constraint);
    conn.execute("CREATE (:Other {name: 'bob'})")
        .expect("other with name");
    conn.execute("MATCH (n:Other {name: 'bob'}) SET n:Person")
        .expect("label add ok");
    // Dropping the constraint lifts the rule.
    conn.execute("DROP CONSTRAINT person_name").expect("drop");
    conn.execute("CREATE (:Person)").expect("now allowed");
}

#[test]
fn edge_not_null_constraints_are_enforced() {
    let mut conn = connection();
    conn.execute("CREATE CONSTRAINT knows_weight FOR ()-[r:KNOWS]-() REQUIRE r.weight IS NOT NULL")
        .expect("constraint");
    conn.execute("CREATE (a:N)-[:KNOWS {weight: 1}]->(b:N)")
        .expect("create ok");
    let err = conn
        .execute("CREATE (a:N)-[:KNOWS]->(b:N)")
        .expect_err("missing");
    assert_eq!(err.code(), grafile::ErrorCode::Constraint);
    let err = conn
        .execute("MATCH ()-[r:KNOWS]->() SET r.weight = null")
        .expect_err("set null");
    assert_eq!(err.code(), grafile::ErrorCode::Constraint);
    let err = conn
        .execute("MATCH ()-[r:KNOWS]->() SET r = {}")
        .expect_err("replace");
    assert_eq!(err.code(), grafile::ErrorCode::Constraint);
}

#[test]
fn node_key_constraints_check_existence_and_uniqueness() {
    let mut conn = connection();
    conn.execute(
        "CREATE CONSTRAINT person_key FOR (n:Person) REQUIRE (n.first, n.last) IS NODE KEY",
    )
    .expect("constraint");
    conn.execute("CREATE (:Person {first: 'a', last: 'b'})")
        .expect("create ok");
    let err = conn
        .execute("CREATE (:Person {first: 'a'})")
        .expect_err("missing key");
    assert_eq!(err.code(), grafile::ErrorCode::Constraint);
    let err = conn
        .execute("CREATE (:Person {first: 'a', last: 'b'})")
        .expect_err("duplicate");
    assert_eq!(err.code(), grafile::ErrorCode::Constraint);
    conn.execute("CREATE (:Person {first: 'a', last: 'c'})")
        .expect("distinct ok");
    let err = conn
        .execute("MATCH (n:Person {last: 'c'}) SET n.last = 'b'")
        .expect_err("collision");
    assert_eq!(err.code(), grafile::ErrorCode::Constraint);
    let err = conn
        .execute("MATCH (n:Person {last: 'c'}) SET n.first = null")
        .expect_err("removal");
    assert_eq!(err.code(), grafile::ErrorCode::Constraint);
}

#[test]
fn label_expressions_do_not_seek_indexes() {
    let mut conn = connection();
    conn.execute("CREATE (:A {name: 'x'}), (:B {name: 'x'})")
        .expect("create");
    conn.create_node_index("name", Some("A"), false)
        .expect("index");
    // No label is guaranteed, so the literal property cannot use the index.
    let plan = conn
        .explain("MATCH (n:A|B {name: 'x'}) RETURN n")
        .expect("explain");
    assert!(plan.contains("seek=-"), "{plan}");
    // A conjunction guarantees both labels, so the index still applies.
    let plan = conn
        .explain("MATCH (n:A&:B {name: 'x'}) RETURN n")
        .expect("explain");
    assert!(!plan.contains("seek=-"), "{plan}");
}

#[test]
fn literal_pattern_properties_still_seek_indexes() {
    let mut conn = connection();
    conn.execute("CREATE (:Person {seed: 1})").expect("create");
    conn.create_node_index("seed", Some("Person"), false)
        .expect("index");
    let plan = conn
        .explain("MATCH (n:Person {seed: 1}) RETURN n")
        .expect("explain");
    assert!(!plan.contains("seek=-"), "{plan}");
    let plan = conn
        .explain("WITH 1 AS s MATCH (n:Person {seed: s}) RETURN n")
        .expect("explain");
    assert!(!plan.contains("seek=-"), "{plan}");
    let plan = conn
        .explain("WITH 1 AS s MATCH (n:Person) WHERE n.seed = s RETURN n")
        .expect("explain");
    assert!(!plan.contains("seek=-"), "{plan}");
}

/// Seeks on bound values answer exactly what the label scan answers.
#[test]
fn bound_value_seeks_match_label_scans() {
    let mut conn = connection();
    conn.execute(
        "CREATE (:P {k: 1, i: 'int'}), (:P {k: 1.0, i: 'float'}), (:P {k: -0.0, i: 'negzero'}), \
         (:P {k: 0, i: 'zero'}), (:P {k: 'x', i: 'text'}), (:P {k: [1, 'a'], i: 'list'}), \
         (:P {k: [1.0, 'a'], i: 'flist'}), (:P {k: [], i: 'empty'}), \
         (:P {k: [null, false], i: 'nullfalse'}), (:P {k: 9007199254740993, i: 'big'}), \
         (:Q {k: 1, i: 'other label'})",
    )
    .expect("create");
    let probes = "[1, 1.0, 0, 0.0, 'x', [1, 'a'], [], 9007199254740992.0, null, 2, 0.0/0.0]";
    let source = |pattern: &str| {
        format!(
            "WITH {probes} AS probes UNWIND range(0, size(probes) - 1) AS p \
             WITH p, probes[p] AS v {pattern} \
             WITH p, n.i AS i ORDER BY i RETURN p, collect(i) ORDER BY p"
        )
    };
    let scanned = query(&mut conn, &source("MATCH (n:P) WHERE n.k = v"));
    conn.create_node_index("k", Some("P"), false)
        .expect("index");
    for pattern in ["MATCH (n:P {k: v})", "MATCH (n:P) WHERE v = n.k"] {
        assert!(
            !conn
                .explain(&source(pattern))
                .expect("explain")
                .contains("seek=-"),
            "{pattern}"
        );
        assert_eq!(query(&mut conn, &source(pattern)), scanned, "{pattern}");
    }
    assert_eq!(
        scanned
            .iter()
            .find(|row| row[0] == "0")
            .map(|row| row[1].as_str()),
        Some("[float, int]")
    );
}

/// Backfilling a large label builds a multi-level tree whose seeks agree with
/// label scans (the connection guard also requires a clean checker report).
#[test]
fn bulk_backfill_agrees_with_label_scans() {
    let mut conn = connection();
    conn.execute(
        "UNWIND range(1, 6000) AS i \
         CREATE (:P {k: CASE WHEN i % 7 = 0 THEN null ELSE 'v' + toString(i % 900) END}), \
         (:Q {k: 'v1'})",
    )
    .expect("create");
    let probe = "UNWIND ['v1', 'v899', 'v0', 'missing'] AS v \
                 MATCH (n:P) WHERE n.k = v RETURN v, count(n) ORDER BY v";
    let scanned = query(&mut conn, probe);
    conn.create_node_index("k", Some("P"), false)
        .expect("index");
    assert!(!conn.explain(probe).expect("explain").contains("seek=-"));
    assert_eq!(query(&mut conn, probe), scanned);
    assert_eq!(scanned.len(), 3, "{scanned:?}");
}

#[test]
fn show_indexes_and_constraints_return_rows() {
    let mut conn = connection();
    seed(&mut conn);
    for ddl in [
        "CREATE INDEX person_age FOR (n:Person) ON (n.age)",
        "CREATE CONSTRAINT person_name FOR (n:Person) REQUIRE n.name IS UNIQUE",
        "CREATE CONSTRAINT knows_since FOR ()-[r:KNOWS]-() REQUIRE r.since IS NOT NULL",
        "CREATE FULLTEXT INDEX person_text FOR (n:Person) ON EACH [n.name]",
    ] {
        conn.execute(ddl).expect(ddl);
    }
    let rows = query(
        &mut conn,
        "SHOW INDEXES YIELD name, type, entityType, labelsOrTypes, properties, owningConstraint",
    );
    assert_eq!(
        rows,
        vec![
            vec!["person_age", "RANGE", "NODE", "[Person]", "[age]", "null"],
            vec![
                "person_name",
                "RANGE",
                "NODE",
                "[Person]",
                "[name]",
                "person_name"
            ],
            vec![
                "person_text",
                "FULLTEXT",
                "NODE",
                "[Person]",
                "[name]",
                "null"
            ],
        ]
    );
    let rows = query(
        &mut conn,
        "SHOW CONSTRAINTS YIELD name, type, ownedIndex WHERE type ENDS WITH 'EXISTENCE' \
         RETURN name, type, ownedIndex",
    );
    assert_eq!(
        rows,
        vec![vec![
            "knows_since",
            "RELATIONSHIP_PROPERTY_EXISTENCE",
            "null"
        ]]
    );
    let rows = query(&mut conn, "SHOW INDEXES WHERE type = 'FULLTEXT'");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0][1], "person_text");
    let rows = query(&mut conn, "SHOW ALL CONSTRAINTS YIELD * RETURN count(*)");
    assert_eq!(rows, vec![vec!["2"]]);
    let rows = query(
        &mut conn,
        "CALL db.indexes() YIELD name WHERE name STARTS WITH 'person_a' RETURN name",
    );
    assert_eq!(rows, vec![vec!["person_age"]]);
    let err = conn
        .query("SHOW FUNCTIONS", &grafile::api::Params::new())
        .expect_err("only indexes and constraints");
    assert!(err.to_string().contains("SHOW INDEXES"), "{err}");
}

#[test]
fn schema_procedures_describe_properties() {
    let mut conn = connection();
    seed(&mut conn);
    conn.execute("CREATE (:Person:Admin {name: 'root', tags: ['a']}), (:Empty)")
        .expect("extra nodes");
    let rows = query(
        &mut conn,
        "CALL db.schema.nodeTypeProperties() \
         YIELD nodeType, propertyName, propertyTypes, mandatory \
         RETURN nodeType, propertyName, propertyTypes, mandatory \
         ORDER BY nodeType, propertyName",
    );
    assert_eq!(
        rows,
        vec![
            vec![":`Empty`", "null", "null", "false"],
            vec![":`Person`", "age", "[INTEGER]", "true"],
            vec![":`Person`", "name", "[STRING]", "true"],
            vec![":`Person`:`Admin`", "name", "[STRING]", "true"],
            vec![
                ":`Person`:`Admin`",
                "tags",
                "[LIST<STRING NOT NULL>]",
                "true"
            ],
        ]
    );
    let rows = query(
        &mut conn,
        "CALL db.schema.relTypeProperties() YIELD relType, propertyName, mandatory \
         RETURN relType, propertyName, mandatory ORDER BY relType",
    );
    assert_eq!(
        rows,
        vec![
            vec![":`KNOWS`", "since", "true"],
            vec![":`LIKES`", "null", "false"],
        ]
    );
}

#[test]
fn unique_constraints_compare_integers_and_floats_by_value() {
    let mut conn = connection();
    conn.execute("CREATE CONSTRAINT uid FOR (u:U) REQUIRE u.id IS UNIQUE")
        .expect("constraint");
    conn.execute("CREATE (:U {id: 2.0})").expect("float");
    let err = conn
        .execute("CREATE (:U {id: 2})")
        .expect_err("equal integer");
    assert_eq!(err.code(), grafile::ErrorCode::Constraint);
    conn.execute("CREATE (:U {id: 2.5}), (:U {id: '2'}), (:U {id: 9223372036854775807})")
        .expect("distinct values");

    let mut backfill = connection();
    backfill
        .execute("CREATE (:V {k: 3}), (:V {k: 3.0})")
        .expect("seed");
    let err = backfill
        .execute("CREATE CONSTRAINT vk FOR (v:V) REQUIRE v.k IS UNIQUE")
        .expect_err("existing equal values");
    assert_eq!(err.code(), grafile::ErrorCode::Constraint);
}

#[test]
fn every_duplicate_key_filters_an_index_seek() {
    let mut conn = connection();
    conn.execute("CREATE INDEX item_p FOR (n:Item) ON (n.p)")
        .expect("index");
    conn.execute("CREATE (:Item {p: 0}), (:Item {p: 1})")
        .expect("seed");
    let plan = conn
        .explain("MATCH (n:Item {p: 0, p: 1}) RETURN n")
        .expect("explain");
    assert!(!plan.contains("seek=-"), "{plan}");
    assert_eq!(
        query(&mut conn, "MATCH (n:Item {p: 0, p: 1}) RETURN count(n)"),
        [["0"]]
    );
    assert_eq!(
        query(&mut conn, "MATCH (n:Item {p: 1, p: 1}) RETURN count(n)"),
        [["1"]]
    );
}

#[test]
fn many_indexes_per_label_and_type_follow_every_kind_of_write() {
    let mut conn = connection();
    for ddl in [
        "CREATE INDEX p_a FOR (n:P) ON (n.a)",
        "CREATE INDEX p_b FOR (n:P) ON (n.b)",
        "CREATE INDEX p_ab FOR (n:P) ON (n.a, n.b)",
        "CREATE CONSTRAINT p_c FOR (n:P) REQUIRE n.c IS UNIQUE",
        "CREATE INDEX r_w FOR ()-[r:R]-() ON (r.w)",
        "CREATE CONSTRAINT r_k FOR ()-[r:R]-() REQUIRE r.k IS UNIQUE",
    ] {
        conn.execute(ddl).expect(ddl);
    }
    conn.execute(
        "UNWIND range(1, 300) AS i \
         CREATE (x:P {a: i % 7, b: i % 5, c: i})-[:R {w: i % 3, k: i}]->(:Q {a: i % 7})",
    )
    .expect("seed");
    for write in [
        // Same-width rewrites, width changes, removals and label moves.
        "MATCH (n:P) WHERE n.c % 2 = 0 SET n.a = n.a + 1",
        "MATCH (n:P) WHERE n.c % 3 = 0 SET n.b = 'wide text value ' + n.c",
        "MATCH (n:P) WHERE n.c % 5 = 0 REMOVE n.a",
        "MATCH (n:P) WHERE n.c % 11 = 0 REMOVE n:P SET n:Gone",
        "MATCH (n:Q) WHERE n.a = 3 SET n:P, n.c = 1000 + id(n), n.b = 0",
        "MATCH (n:P) WHERE n.c % 13 = 0 SET n = {a: 1, b: 2, c: n.c}",
        "MATCH ()-[r:R]->() WHERE r.k % 2 = 0 SET r.w = r.w + 10",
        "MATCH ()-[r:R]->() WHERE r.k % 7 = 0 SET r = {w: 'w', k: r.k + 5000}",
        "MATCH ()-[r:R]->() WHERE r.k % 9 = 0 REMOVE r.w",
        "MATCH (n:P) WHERE n.c % 17 = 0 DETACH DELETE n",
    ] {
        conn.execute(write).expect(write);
    }
    // A unique violation rolls back the whole statement.
    let before = query(&mut conn, "MATCH (n:P) RETURN sum(n.c)");
    let err = conn
        .execute("MATCH (n:P) WHERE n.c IN [2, 4] SET n.c = 4")
        .expect_err("unique");
    assert_eq!(err.code(), grafile::ErrorCode::Constraint, "{err}");
    let err = conn
        .execute("MATCH ()-[r:R]->() WHERE r.k IN [1, 3] SET r.k = 3")
        .expect_err("unique");
    assert_eq!(err.code(), grafile::ErrorCode::Constraint, "{err}");
    assert_eq!(query(&mut conn, "MATCH (n:P) RETURN sum(n.c)"), before);
    // Each seek agrees with a filtered label or type scan.
    for (seek, scan) in [
        (
            "MATCH (n:P {a: 2}) RETURN count(n)",
            "MATCH (n) WHERE n:P AND n.a = 2 RETURN count(n)",
        ),
        (
            "MATCH (n:P {b: 0}) RETURN count(n)",
            "MATCH (n) WHERE n:P AND n.b = 0 RETURN count(n)",
        ),
        (
            "MATCH (n:P {a: 1, b: 2}) RETURN count(n)",
            "MATCH (n) WHERE n:P AND n.a = 1 AND n.b = 2 RETURN count(n)",
        ),
        (
            "MATCH (n:P {c: 26}) RETURN count(n)",
            "MATCH (n) WHERE n:P AND n.c = 26 RETURN count(n)",
        ),
        (
            "MATCH ()-[r:R {w: 11}]->() RETURN count(r)",
            "MATCH ()-[r]->() WHERE type(r) = 'R' AND r.w = 11 RETURN count(r)",
        ),
        (
            "MATCH ()-[r:R {k: 5007}]->() RETURN count(r)",
            "MATCH ()-[r]->() WHERE type(r) = 'R' AND r.k = 5007 RETURN count(r)",
        ),
    ] {
        assert_eq!(query(&mut conn, seek), query(&mut conn, scan), "{seek}");
    }
}

/// Backfills that outgrow the sort budget spill sorted runs to disk and
/// merge them; indexes, fulltext search and uniqueness checks come out as
/// they do in memory, down to the entity a violation names.
#[test]
fn backfills_past_the_sort_budget_match_in_memory_backfills() {
    let probes = [
        "MATCH (p:P) WHERE p.k = 42 RETURN count(p)",
        "MATCH (p:P) WHERE p.k >= 2990 RETURN p.k, count(p) ORDER BY p.k",
        "MATCH (p:P {id: 4321}) RETURN p.k",
        "CALL db.index.fulltext.queryNodes('texts', 'word7') YIELD node RETURN count(node)",
        "CALL db.index.fulltext.queryNodes('texts', '\"common text 77\"') \
         YIELD node RETURN node.id ORDER BY node.id",
        "SHOW CONSTRAINTS YIELD name RETURN name ORDER BY name",
    ];
    let mut answers = Vec::new();
    // 16 KiB holds a few hundred entries, so every backfill below spills.
    for sort_memory in [16 << 20, 16 << 10] {
        let mut conn = connection();
        conn.set_sort_memory(sort_memory);
        conn.execute(
            "UNWIND range(1, 8000) AS i \
             CREATE (:P {id: i, k: i % 3000, \
                         t: 'word' + toString(i % 50) + ' common text ' + toString(i)})",
        )
        .expect("nodes");
        // The equal float lands in another run than the integer it repeats.
        conn.execute("UNWIND range(1, 5000) AS i CREATE (:W {k: i})")
            .expect("integers");
        conn.execute("CREATE (:W {k: 2500.0})").expect("float");

        for ddl in [
            "CREATE INDEX pk FOR (p:P) ON (p.k)",
            "CREATE CONSTRAINT pid FOR (p:P) REQUIRE p.id IS UNIQUE",
            "CREATE FULLTEXT INDEX texts FOR (p:P) ON EACH [p.t]",
        ] {
            conn.execute(ddl).expect(ddl);
        }
        let violations: Vec<String> = [
            "CREATE CONSTRAINT pk_unique FOR (p:P) REQUIRE p.k IS UNIQUE",
            "CREATE CONSTRAINT wk FOR (w:W) REQUIRE w.k IS UNIQUE",
        ]
        .iter()
        .map(|ddl| {
            let err = conn.execute(ddl).expect_err(ddl);
            assert_eq!(err.code(), grafile::ErrorCode::Constraint, "{ddl}");
            err.to_string()
        })
        .collect();
        let results: Vec<Vec<Vec<String>>> =
            probes.iter().map(|probe| query(&mut conn, probe)).collect();
        answers.push((results, violations));
    }
    assert_eq!(answers[0], answers[1]);
    assert_eq!(answers[0].0[0], vec![vec!["3"]]);
    assert_eq!(answers[0].0[4], vec![vec!["77"]]);
}
