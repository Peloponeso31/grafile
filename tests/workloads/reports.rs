//! Summary reports over the shop: grouped sums, top-N, roll-ups through the
//! category hierarchy, distinct counts, anti-joins and collected lists.

use std::collections::{BTreeMap, BTreeSet};

use grafile::api::Params;
use grafile::record::Value;

use crate::common::{Scale, as_int, as_text, assert_crosses_bands, i, int_column, int_rows, rows};
use crate::orders::{
    DEPARTMENTS, ORDER_SPACING, SUBCATEGORIES_PER_DEPARTMENT, Shop, build_shop, email,
};
use crate::support::connection;

const SECONDS_PER_DAY: usize = 86_400;
const TOP: usize = 20;

/// Revenue per customer, top first, ties broken by email.
fn top_customers(shop: &Shop) -> Vec<(String, i64)> {
    let mut revenue: BTreeMap<usize, usize> = BTreeMap::new();
    for order in shop.orders.values() {
        *revenue.entry(order.customer).or_default() +=
            order.lines.iter().map(|line| line.cents).sum::<usize>();
    }
    let mut ranked: Vec<(String, i64)> = revenue
        .into_iter()
        .map(|(customer, cents)| (email(customer), i(cents)))
        .collect();
    ranked.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    ranked.truncate(TOP);
    ranked
}

/// Units and revenue per department, by department name.
fn departments(shop: &Shop) -> Vec<(String, i64, i64)> {
    let mut totals = vec![(0, 0); DEPARTMENTS.len()];
    for line in shop.orders.values().flat_map(|order| &order.lines) {
        let department = shop.products[line.product].subcategory / SUBCATEGORIES_PER_DEPARTMENT;
        totals[department].0 += line.qty;
        totals[department].1 += line.cents;
    }
    let mut named: Vec<(String, i64, i64)> = DEPARTMENTS
        .iter()
        .zip(totals)
        .filter(|(_, (units, _))| *units > 0)
        .map(|(name, (units, cents))| ((*name).to_owned(), i(units), i(cents)))
        .collect();
    named.sort();
    named
}

/// Distinct products bought per customer, for customers with orders.
fn distinct_products(shop: &Shop) -> Vec<Vec<i64>> {
    let mut bought: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
    for order in shop.orders.values() {
        bought
            .entry(order.customer)
            .or_default()
            .extend(order.lines.iter().map(|line| line.product));
    }
    bought
        .into_iter()
        .map(|(customer, mut products)| {
            products.sort_unstable();
            products.dedup();
            vec![i(customer), i(products.len())]
        })
        .collect()
}

fn run(scale: Scale) {
    let mut conn = connection();
    let shop = build_shop(&mut conn, scale);
    assert_crosses_bands(&mut conn, scale);
    let none = Params::new();

    let top: Vec<(String, i64)> = rows(
        &mut conn,
        &format!(
            "MATCH (c:Customer)-[:PLACED]->(:Order)-[l:CONTAINS]->() \
             RETURN c.email AS email, sum(l.cents) AS revenue \
             ORDER BY revenue DESC, email LIMIT {TOP}"
        ),
        &none,
    )
    .iter()
    .map(|row| (as_text(&row[0]).to_owned(), as_int(&row[1])))
    .collect();
    assert_eq!(top, top_customers(&shop), "top customers by revenue");

    let by_department: Vec<(String, i64, i64)> = rows(
        &mut conn,
        "MATCH (d:Category {level: 0})<-[:CHILD_OF*0..]-(:Category)\
         <-[:IN_CATEGORY]-(:Product)<-[l:CONTAINS]-(:Order) \
         RETURN d.name AS name, sum(l.qty), sum(l.cents) ORDER BY name",
        &none,
    )
    .iter()
    .map(|row| {
        (
            as_text(&row[0]).to_owned(),
            as_int(&row[1]),
            as_int(&row[2]),
        )
    })
    .collect();
    assert_eq!(by_department, departments(&shop), "department roll-up");

    assert_eq!(
        int_rows(
            &mut conn,
            "MATCH (c:Customer)-[:PLACED]->(:Order)-[:CONTAINS]->(p:Product) \
             RETURN c.id AS id, count(DISTINCT p) ORDER BY id",
            &none,
        ),
        distinct_products(&shop),
        "distinct products per customer"
    );

    let values: Vec<usize> = shop
        .orders
        .values()
        .map(|order| order.lines.iter().map(|line| line.cents).sum())
        .collect();
    let stats = rows(
        &mut conn,
        "MATCH (o:Order)-[l:CONTAINS]->() WITH o, sum(l.cents) AS value \
         RETURN min(value), max(value), avg(value), count(*)",
        &none,
    );
    let row = &stats[0];
    assert_eq!(as_int(&row[0]), i(*values.iter().min().expect("orders")));
    assert_eq!(as_int(&row[1]), i(*values.iter().max().expect("orders")));
    assert_eq!(as_int(&row[3]), i(values.len()));
    let expected_avg = values.iter().sum::<usize>() as f64 / values.len() as f64;
    let Value::Float(avg) = row[2] else {
        panic!("avg should be a float, got {:?}", row[2]);
    };
    assert!(
        ((avg - expected_avg) / expected_avg).abs() < 1e-12,
        "avg {avg} != {expected_avg}"
    );

    let ordering: BTreeSet<usize> = shop.orders.values().map(|order| order.customer).collect();
    let idle: Vec<i64> = (0..shop.customers)
        .filter(|customer| !ordering.contains(customer))
        .map(i)
        .collect();
    assert_eq!(
        int_column(
            &mut conn,
            "MATCH (c:Customer) OPTIONAL MATCH (c)-[:PLACED]->(o:Order) \
             WITH c, o WHERE o IS NULL RETURN c.id AS id ORDER BY id",
            &none,
        ),
        idle,
        "customers without orders"
    );

    let mut days: BTreeMap<i64, Vec<i64>> = BTreeMap::new();
    for id in shop.orders.keys() {
        days.entry(i(id * ORDER_SPACING / SECONDS_PER_DAY))
            .or_default()
            .push(i(*id));
    }
    let stored: BTreeMap<i64, Vec<i64>> = rows(
        &mut conn,
        &format!(
            "MATCH (o:Order) WITH o.ts / {SECONDS_PER_DAY} AS day, o.id AS id ORDER BY id \
             RETURN day, collect(id) ORDER BY day"
        ),
        &none,
    )
    .iter()
    .map(|row| {
        let Value::List(ids) = &row[1] else {
            panic!("collect should return a list, got {:?}", row[1]);
        };
        (as_int(&row[0]), ids.iter().map(as_int).collect())
    })
    .collect();
    assert_eq!(stored, days, "orders collected per day");
}

#[test]
fn reports_small() {
    run(Scale::Small);
}

#[test]
#[ignore = "large scale; run with --release -- --ignored"]
fn reports_large() {
    run(Scale::Large);
}
