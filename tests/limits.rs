//! Resource bounds: how deep queries and values may nest, and builders that
//! must stay linear in their input.

mod support;

use grafile::ErrorCode;
use grafile::api::Params;
use support::{connection, query};

/// A thread stack well below the 8 MiB main-thread default. Debug builds use
/// several times more stack per frame, so they get more room.
const SMALL_STACK: usize = if cfg!(debug_assertions) {
    512 * 1024
} else {
    256 * 1024
};

/// A depth no construct accepts.
const TOO_DEEP: usize = 400;

/// Queries that nest one construct `depth` times.
fn deep_query(kind: &str, depth: usize) -> String {
    let nest = |open: &str, inner: &str, close: &str| {
        format!("{}{inner}{}", open.repeat(depth), close.repeat(depth))
    };
    let chain = |link: &str| link.repeat(depth);
    // `reduce` wraps the accumulator once per element, so `v` nests `depth`
    // lists deep.
    let value = format!("reduce(a = [], x IN range(1, {depth}) | [a])");
    match kind {
        "list" => format!("RETURN {}", nest("[", "1", "]")),
        "map" => format!("RETURN {}", nest("{a: ", "1", "}")),
        "paren" => format!("RETURN {}", nest("(", "1", ")")),
        "function" => format!("RETURN {}", nest("abs(", "1", ")")),
        "case" => format!("RETURN {}", nest("CASE WHEN true THEN ", "0", " END")),
        "comprehension" => format!("RETURN {}", nest("[x IN [", "1", "] | x]")),
        "reduce" => format!("RETURN {}", nest("reduce(s = 0, x IN [1] | ", "0", ")")),
        "mixed" => format!("RETURN {}", nest("[1 + ", "1", "]")),
        "not" => format!("RETURN {}true", chain("NOT ")),
        "negation" => format!("WITH 1 AS x RETURN {}x", chain("- ")),
        "plus" => format!("RETURN 1{}", chain(" + 1")),
        "concat" => format!("RETURN 'a'{}", chain(" + 'b'")),
        "or" => format!("RETURN false{}", chain(" OR false")),
        "and" => format!("MATCH (n) WHERE n.a = 1{} RETURN n", chain(" AND n.a = 1")),
        "comparison" => format!("RETURN 1{}", chain(" < 2")),
        "membership" => format!("RETURN 1{}", chain(" IN [true]")),
        // Null propagates through the links that run past the value.
        "property" => format!("WITH {{a: null}} AS m RETURN m{}", chain(".a")),
        "subscript" => format!("WITH [null] AS l RETURN l{}", chain("[0]")),
        "set" => format!("CREATE (n) SET n.p = 1{}", chain(" + 1")),
        "label" => format!("MATCH (n:{}) RETURN n", nest("(", "A", ")")),
        "label_not" => format!("MATCH (n:{}A) RETURN n", chain("!")),
        "type" => format!("RETURN [] IS :: {}", nest("LIST<", "INTEGER", ">")),
        "exists" => format!(
            "MATCH (n) WHERE {} RETURN n",
            nest("EXISTS {MATCH (m) WHERE ", "true", "}")
        ),
        "foreach" => nest("FOREACH (x IN [1] | ", "CREATE (:F)", ")"),
        "shortest" => format!(
            "MATCH p = {} RETURN p",
            nest("shortestPath(", "(a)-[*]-(b)", ")")
        ),
        "union" => format!("RETURN 1 AS x{}", chain(" UNION RETURN 1 AS x")),
        "value_return" => format!("RETURN {value} AS v"),
        "value_map" => {
            format!("RETURN reduce(a = {{}}, x IN range(1, {depth}) | {{k: a}}) AS v")
        }
        "value_compare" => format!("WITH {value} AS v RETURN v = v, v < [v], v IN [v]"),
        "value_sort" => {
            format!("UNWIND range(1, 3) AS i WITH i, {value} AS v RETURN v ORDER BY v DESC")
        }
        "value_distinct" => {
            format!("UNWIND [1, 1, 2] AS i WITH DISTINCT {value} AS v RETURN count(*)")
        }
        "value_group" => format!("UNWIND [1, 2, 1] AS i WITH {value} AS v RETURN v, count(*)"),
        "value_collect" => {
            format!("UNWIND range(1, 3) AS i WITH collect({value}) AS l RETURN size(l)")
        }
        "value_text" => {
            format!("WITH {value} AS v RETURN toString(size(v)), valueType(v), v IS :: LIST<ANY>")
        }
        other => panic!("unknown kind {other}"),
    }
}

const KINDS: [&str; 33] = [
    "list",
    "map",
    "paren",
    "function",
    "case",
    "comprehension",
    "reduce",
    "mixed",
    "not",
    "negation",
    "plus",
    "concat",
    "or",
    "and",
    "comparison",
    "membership",
    "property",
    "subscript",
    "set",
    "label",
    "label_not",
    "type",
    "exists",
    "foreach",
    "shortest",
    "value_return",
    "value_map",
    "value_compare",
    "value_sort",
    "value_distinct",
    "value_group",
    "value_collect",
    "value_text",
];

/// Whether a query of `kind` nested `depth` times runs (`true`) or is
/// refused as too deep (`false`); any other outcome fails the test.
fn accepts(kind: &str, depth: usize) -> bool {
    let source = deep_query(kind, depth);
    let mut conn = connection();
    match conn.query(&source, &Params::new()) {
        Ok(_) => true,
        Err(err) if err.message().contains("nested too deeply") => false,
        Err(err) => panic!("{kind} at depth {depth}: {err}"),
    }
}

/// The deepest nesting of `kind` that runs, found by bisection.
fn deepest_accepted(kind: &str) -> usize {
    assert!(accepts(kind, 1), "{kind} runs at depth 1");
    assert!(!accepts(kind, TOO_DEEP), "{kind} is refused at {TOO_DEEP}");
    let (mut accepted, mut refused) = (1, TOO_DEEP);
    while refused - accepted > 1 {
        let depth = accepted + (refused - accepted) / 2;
        if accepts(kind, depth) {
            accepted = depth;
        } else {
            refused = depth;
        }
    }
    accepted
}

/// Every construct runs at the deepest nesting the limits admit on a small
/// thread stack: the limits stop a query before it can overflow the stack,
/// which would abort the process instead of failing the query.
#[test]
fn deepest_accepted_queries_fit_a_small_stack() {
    let worker = std::thread::Builder::new()
        .stack_size(SMALL_STACK)
        .spawn(|| {
            // UNION parts sit side by side rather than nested, so any number
            // of them runs.
            assert!(accepts("union", 5_000));
            KINDS
                .iter()
                .map(|kind| (*kind, deepest_accepted(kind)))
                .collect::<Vec<_>>()
        })
        .expect("spawn");
    // A stack overflow aborts the whole test binary; a panic here is a
    // failed assertion inside the probes.
    let depths = worker.join().expect("depth probes pass");
    for (kind, depth) in depths {
        // A limit this low would refuse reasonable queries.
        assert!(depth >= 100, "{kind} only nests {depth} deep");
    }
}

#[test]
fn values_nest_at_most_the_limit() {
    let mut conn = connection();
    let deepest = grafile::record::MAX_VALUE_DEPTH;
    let at_limit = format!("RETURN size(reduce(a = [], x IN range(2, {deepest}) | [a])) AS n");
    assert_eq!(query(&mut conn, &at_limit), [["1"]]);
    let deepest_map = format!("reduce(a = {{}}, x IN range(2, {deepest}) | {{k: a}})");
    for source in [
        format!("RETURN reduce(a = [], x IN range(1, {deepest}) | [a]) AS v"),
        format!("RETURN reduce(a = {{}}, x IN range(1, {deepest}) | {{k: a}}) AS v"),
        format!("WITH {deepest_map} AS m RETURN [] + m AS v"),
        format!("WITH {deepest_map} AS m RETURN m + [] AS v"),
        format!("RETURN reduce(a = [], x IN range(1, {deepest}) | [y IN [1] | a]) AS v"),
        format!("WITH reduce(a = [], x IN range(2, {deepest}) | [a]) AS v RETURN collect(v) AS l"),
    ] {
        let err = conn
            .query(&source, &Params::new())
            .expect_err("one level past the limit");
        assert_eq!(err.code(), ErrorCode::Range, "{source}");
        assert!(err.message().contains("nested too deeply"), "{err}");
    }
}

/// A quadratic builder would take minutes on these sizes.
#[test]
fn list_comprehensions_build_in_linear_time() {
    let mut conn = connection();
    assert_eq!(
        query(
            &mut conn,
            "WITH 200000 AS n \
             RETURN size([x IN range(1, n) | x * 2]) AS mapped, \
                    last([x IN range(1, n) WHERE x % 2 = 0 | x]) AS filtered"
        ),
        [["200000", "200000"]]
    );
}
