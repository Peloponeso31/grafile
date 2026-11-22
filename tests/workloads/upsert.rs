//! Event ingestion: idempotent `MERGE` on unique keys, with counters on
//! nodes and relationships.

use std::collections::BTreeMap;

use grafile::ErrorCode;
use grafile::api::{Connection, Params};
use grafile::record::Value;

use crate::common::{
    Rng, Scale, as_int, as_text, assert_crosses_bands, batch, i, int, map, rows, scalar, text,
};
use crate::support::connection;

/// Share of events that view the popular product 0, making its node wider
/// than an incidence band.
const POPULAR_PERCENT: usize = 10;

const UPSERT: &str = "UNWIND $rows AS e \
    MERGE (c:Customer {email: e.email}) \
      ON CREATE SET c.first = e.ts, c.last = e.ts, c.visits = 1 \
      ON MATCH SET c.visits = c.visits + 1, c.last = e.ts \
    MERGE (p:Product {sku: e.sku}) \
    MERGE (c)-[v:VIEWED]->(p) \
      ON CREATE SET v.n = 1 \
      ON MATCH SET v.n = v.n + 1";

/// The same keys without counters: replaying it must change nothing.
const ENSURE: &str = "UNWIND $rows AS e \
    MERGE (c:Customer {email: e.email}) \
    MERGE (p:Product {sku: e.sku}) \
    MERGE (c)-[:VIEWED]->(p)";

struct Event {
    email: String,
    sku: usize,
}

#[derive(Debug, PartialEq)]
struct Visits {
    count: i64,
    first: i64,
    last: i64,
}

fn email(customer: usize) -> String {
    format!("c{customer:06}@shop.test")
}

fn generate(events: usize, customers: usize, products: usize, rng: &mut Rng) -> Vec<Event> {
    (0..events)
        .map(|_| Event {
            email: email(rng.below(customers)),
            sku: if rng.chance(POPULAR_PERCENT) {
                0
            } else {
                rng.below(products)
            },
        })
        .collect()
}

fn as_rows(events: &[Event], first_ts: usize) -> Vec<Value> {
    events
        .iter()
        .enumerate()
        .map(|(offset, event)| {
            map(&[
                ("email", text(&event.email)),
                ("sku", int(event.sku)),
                ("ts", int(first_ts + offset)),
            ])
        })
        .collect()
}

/// Reference results, keyed by email and by (email, sku).
struct Reference<'a> {
    visits: BTreeMap<&'a str, Visits>,
    views: BTreeMap<(&'a str, i64), i64>,
}

fn reference(events: &[Event]) -> Reference<'_> {
    let mut visits: BTreeMap<&str, Visits> = BTreeMap::new();
    let mut views = BTreeMap::new();
    for (ts, event) in events.iter().enumerate() {
        let ts = i(ts);
        visits
            .entry(&event.email)
            .and_modify(|seen| {
                seen.count += 1;
                seen.last = ts;
            })
            .or_insert(Visits {
                count: 1,
                first: ts,
                last: ts,
            });
        *views
            .entry((event.email.as_str(), i(event.sku)))
            .or_insert(0) += 1;
    }
    Reference { visits, views }
}

fn stored_visits(conn: &mut Connection) -> Vec<(String, Visits)> {
    rows(
        conn,
        "MATCH (c:Customer) RETURN c.email, c.visits, c.first, c.last ORDER BY c.email",
        &Params::new(),
    )
    .iter()
    .map(|row| {
        let visits = Visits {
            count: as_int(&row[1]),
            first: as_int(&row[2]),
            last: as_int(&row[3]),
        };
        (as_text(&row[0]).to_owned(), visits)
    })
    .collect()
}

fn stored_views(conn: &mut Connection) -> Vec<(String, i64, i64)> {
    rows(
        conn,
        "MATCH (c:Customer)-[v:VIEWED]->(p:Product) \
         RETURN c.email, p.sku, v.n ORDER BY c.email, p.sku",
        &Params::new(),
    )
    .iter()
    .map(|row| {
        (
            as_text(&row[0]).to_owned(),
            as_int(&row[1]),
            as_int(&row[2]),
        )
    })
    .collect()
}

/// Node and relationship totals, which a no-op replay must leave alone.
fn totals(conn: &mut Connection) -> [i64; 4] {
    let none = Params::new();
    [
        scalar(conn, "MATCH (c:Customer) RETURN count(c)", &none),
        scalar(conn, "MATCH (p:Product) RETURN count(p)", &none),
        scalar(conn, "MATCH ()-[v:VIEWED]->() RETURN count(v)", &none),
        scalar(conn, "MATCH (c:Customer) RETURN sum(c.visits)", &none),
    ]
}

fn run(scale: Scale) {
    let event_count = scale.pick(4_000, 150_000);
    let customers = scale.pick(2_800, 90_000);
    let products = scale.pick(600, 3_000);
    let mut rng = Rng::new(0x7570_7365);
    let events = generate(event_count, customers, products, &mut rng);
    let mut conn = connection();
    conn.execute("CREATE CONSTRAINT customer_email FOR (c:Customer) REQUIRE c.email IS UNIQUE")
        .expect("constraint");
    conn.execute("CREATE CONSTRAINT product_sku FOR (p:Product) REQUIRE p.sku IS UNIQUE")
        .expect("constraint");

    batch(&mut conn, UPSERT, &as_rows(&events, 0));
    assert_crosses_bands(&mut conn, scale);

    let Reference { visits, views } = reference(&events);
    let expected_visits: Vec<(String, Visits)> = visits
        .into_iter()
        .map(|(email, visits)| (email.to_owned(), visits))
        .collect();
    assert_eq!(stored_visits(&mut conn), expected_visits);
    let expected_views: Vec<(String, i64, i64)> = views
        .into_iter()
        .map(|((email, sku), count)| (email.to_owned(), sku, count))
        .collect();
    assert_eq!(stored_views(&mut conn), expected_views);

    let before = totals(&mut conn);
    let replay = &events[..events.len().min(1_000)];
    batch(&mut conn, ENSURE, &as_rows(replay, 0));
    assert_eq!(
        totals(&mut conn),
        before,
        "replaying known keys changed the graph"
    );

    let duplicate = Params::new().with("email", events[0].email.as_str());
    let err = conn
        .query("CREATE (:Customer {email: $email})", &duplicate)
        .expect_err("duplicate email");
    assert_eq!(err.code(), ErrorCode::Constraint);
    assert_eq!(
        totals(&mut conn),
        before,
        "a rejected CREATE left changes behind"
    );
}

#[test]
fn upsert_small() {
    run(Scale::Small);
}

#[test]
#[ignore = "large scale; run with --release -- --ignored"]
fn upsert_large() {
    run(Scale::Large);
}
