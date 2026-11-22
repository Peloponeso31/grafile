//! Shop: order bursts in explicit transactions, some committed, some rolled
//! back and some failing on a unique key, then batched `IN TRANSACTIONS`
//! loading and cancellations. The fixture is shared with the reports.

use std::collections::BTreeMap;

use grafile::ErrorCode;
use grafile::api::{Connection, Params};
use grafile::record::Value;

use crate::common::{
    Rng, Scale, assert_crosses_bands, batch, i, int, int_column, int_list, int_rows, map, scalar,
    text,
};
use crate::support::connection;

pub const DEPARTMENTS: [&str; 6] = ["books", "garden", "kitchen", "music", "sports", "toys"];
pub const SUBCATEGORIES_PER_DEPARTMENT: usize = 5;
/// Share of order lines for product 0, making its node wider than a band.
const POPULAR_PERCENT: usize = 20;
/// Customers at or past this share of the id range never order.
const ORDERING_CUSTOMERS_PERCENT: usize = 90;
/// Seconds between consecutive orders.
pub const ORDER_SPACING: usize = 300;
/// Share of orders placed in explicit-transaction bursts; the rest load
/// through `CALL { } IN TRANSACTIONS`.
const BURST_PERCENT: usize = 80;

#[derive(Debug, Clone)]
pub struct Product {
    pub price: usize,
    /// Subcategory index; its department is `subcategory / 5`.
    pub subcategory: usize,
}

#[derive(Debug, Clone)]
pub struct Line {
    pub product: usize,
    pub qty: usize,
    pub cents: usize,
}

#[derive(Debug, Clone)]
pub struct Order {
    pub customer: usize,
    pub ts: usize,
    pub lines: Vec<Line>,
}

/// What the database must hold after [`build_shop`].
pub struct Shop {
    pub customers: usize,
    pub products: Vec<Product>,
    /// Committed orders that survived cancellation, by id.
    pub orders: BTreeMap<usize, Order>,
    /// Ids that were rolled back, rejected or deleted.
    pub gone: Vec<usize>,
}

impl Shop {
    pub fn line_count(&self) -> usize {
        self.orders.values().map(|order| order.lines.len()).sum()
    }
}

pub fn email(customer: usize) -> String {
    format!("c{customer:06}@shop.test")
}

fn generate_orders(count: usize, customers: usize, products: usize, rng: &mut Rng) -> Vec<Order> {
    let ordering = customers * ORDERING_CUSTOMERS_PERCENT / 100;
    (0..count)
        .map(|id| {
            let lines = (0..1 + rng.below(4))
                .map(|_| {
                    let product = if rng.chance(POPULAR_PERCENT) {
                        0
                    } else {
                        rng.below(products)
                    };
                    Line {
                        product,
                        qty: 1 + rng.below(5),
                        cents: 0,
                    }
                })
                .collect();
            Order {
                customer: rng.below(ordering),
                ts: id * ORDER_SPACING,
                lines,
            }
        })
        .collect()
}

fn order_rows(orders: &[(usize, Order)]) -> (Vec<Value>, Vec<Value>) {
    let heads = orders
        .iter()
        .map(|(id, order)| {
            map(&[
                ("id", int(*id)),
                ("customer", int(order.customer)),
                ("ts", int(order.ts)),
            ])
        })
        .collect();
    let lines = orders
        .iter()
        .flat_map(|(id, order)| {
            order.lines.iter().map(move |line| {
                map(&[
                    ("order", int(*id)),
                    ("product", int(line.product)),
                    ("qty", int(line.qty)),
                    ("cents", int(line.cents)),
                ])
            })
        })
        .collect();
    (heads, lines)
}

const CREATE_ORDERS: &str = "UNWIND $rows AS o MATCH (c:Customer {id: o.customer}) \
    CREATE (c)-[:PLACED]->(:Order {id: o.id, ts: o.ts})";
const CREATE_LINES: &str = "UNWIND $rows AS l \
    MATCH (o:Order {id: l.order}), (p:Product {id: l.product}) \
    CREATE (o)-[:CONTAINS {qty: l.qty, cents: l.cents}]->(p)";

fn load_catalog(conn: &mut Connection, customers: usize, products: &[Product]) {
    for (label, key) in [
        ("Customer", "id"),
        ("Product", "id"),
        ("Order", "id"),
        ("Category", "id"),
    ] {
        conn.execute(&format!(
            "CREATE CONSTRAINT {}_{key} FOR (n:{label}) REQUIRE n.{key} IS UNIQUE",
            label.to_lowercase()
        ))
        .expect("constraint");
    }
    let departments: Vec<_> = DEPARTMENTS
        .iter()
        .enumerate()
        .map(|(id, name)| map(&[("id", int(id)), ("name", text(name))]))
        .collect();
    batch(
        conn,
        "UNWIND $rows AS r CREATE (:Category {id: r.id, name: r.name, level: 0})",
        &departments,
    );
    let subcategories: Vec<_> = (0..DEPARTMENTS.len() * SUBCATEGORIES_PER_DEPARTMENT)
        .map(|sub| {
            map(&[
                ("id", int(DEPARTMENTS.len() + sub)),
                ("parent", int(sub / SUBCATEGORIES_PER_DEPARTMENT)),
            ])
        })
        .collect();
    batch(
        conn,
        "UNWIND $rows AS r MATCH (d:Category {id: r.parent}) \
         CREATE (:Category {id: r.id, level: 1})-[:CHILD_OF]->(d)",
        &subcategories,
    );
    let customer_rows: Vec<_> = (0..customers)
        .map(|id| map(&[("id", int(id)), ("email", text(&email(id)))]))
        .collect();
    batch(
        conn,
        "UNWIND $rows AS r CREATE (:Customer {id: r.id, email: r.email})",
        &customer_rows,
    );
    let product_rows: Vec<_> = products
        .iter()
        .enumerate()
        .map(|(id, product)| {
            map(&[
                ("id", int(id)),
                ("price", int(product.price)),
                ("category", int(DEPARTMENTS.len() + product.subcategory)),
            ])
        })
        .collect();
    batch(
        conn,
        "UNWIND $rows AS r MATCH (c:Category {id: r.category}) \
         CREATE (:Product {id: r.id, price: r.price})-[:IN_CATEGORY]->(c)",
        &product_rows,
    );
}

/// How a burst ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Outcome {
    Commit,
    Rollback,
    /// A duplicate `Order.id` fails mid-burst and the burst rolls back.
    Rejected,
}

fn outcome(burst: usize) -> Outcome {
    match (burst % 5, burst % 7) {
        (4, _) => Outcome::Rollback,
        (_, 3) => Outcome::Rejected,
        _ => Outcome::Commit,
    }
}

/// Run one burst; returns whether it committed.
fn run_burst(conn: &mut Connection, burst: usize, orders: &[(usize, Order)], shop: &Shop) -> bool {
    let (heads, lines) = order_rows(orders);
    conn.begin().expect("begin");
    batch(conn, CREATE_ORDERS, &heads);
    batch(conn, CREATE_LINES, &lines);
    match outcome(burst) {
        Outcome::Commit => {
            conn.commit().expect("commit");
            true
        }
        Outcome::Rollback => {
            conn.rollback().expect("rollback");
            false
        }
        Outcome::Rejected => {
            let taken = *shop
                .orders
                .keys()
                .next()
                .expect("an earlier burst committed");
            let err = conn
                .query(
                    "CREATE (:Order {id: $id, ts: 0})",
                    &Params::new().with("id", i(taken)),
                )
                .expect_err("duplicate order id");
            assert_eq!(err.code(), ErrorCode::Constraint);
            conn.rollback().expect("rollback after the failure");
            false
        }
    }
}

/// Totals the database must agree with after every phase.
fn assert_totals(conn: &mut Connection, shop: &Shop, phase: &str) {
    let none = Params::new();
    assert_eq!(
        scalar(conn, "MATCH (o:Order) RETURN count(o)", &none),
        i(shop.orders.len()),
        "orders after {phase}"
    );
    assert_eq!(
        scalar(
            conn,
            "MATCH (:Customer)-[r:PLACED]->(:Order) RETURN count(r)",
            &none
        ),
        i(shop.orders.len()),
        "placements after {phase}"
    );
    assert_eq!(
        scalar(
            conn,
            "MATCH (:Order)-[l:CONTAINS]->(:Product) RETURN count(l)",
            &none
        ),
        i(shop.line_count()),
        "order lines after {phase}"
    );
}

/// Build the shop, checking totals after each phase.
pub fn build_shop(conn: &mut Connection, scale: Scale) -> Shop {
    let customers = scale.pick(800, 20_000);
    let product_count = scale.pick(300, 5_000);
    let order_count = scale.pick(3_000, 60_000);
    let burst_size = scale.pick(25, 100);
    let mut rng = Rng::new(0x6f72_6465);
    let products: Vec<Product> = (0..product_count)
        .map(|_| Product {
            price: 100 + rng.below(9_900),
            subcategory: rng.below(DEPARTMENTS.len() * SUBCATEGORIES_PER_DEPARTMENT),
        })
        .collect();
    let mut planned = generate_orders(order_count, customers, product_count, &mut rng);
    for line in planned.iter_mut().flat_map(|order| order.lines.iter_mut()) {
        line.cents = line.qty * products[line.product].price;
    }
    let planned: Vec<(usize, Order)> = planned.into_iter().enumerate().collect();
    load_catalog(conn, customers, &products);
    let mut shop = Shop {
        customers,
        products,
        orders: BTreeMap::new(),
        gone: Vec::new(),
    };

    let burst_end = order_count * BURST_PERCENT / 100;
    for (burst, orders) in planned[..burst_end].chunks(burst_size).enumerate() {
        if run_burst(conn, burst, orders, &shop) {
            shop.orders.extend(orders.iter().cloned());
        } else {
            shop.gone.extend(orders.iter().map(|(id, _)| *id));
        }
    }
    assert_totals(conn, &shop, "bursts");

    let rest = &planned[burst_end..];
    let (heads, lines) = order_rows(rest);
    batch(
        conn,
        "UNWIND $rows AS o CALL { WITH o MATCH (c:Customer {id: o.customer}) \
         CREATE (c)-[:PLACED]->(:Order {id: o.id, ts: o.ts}) } IN TRANSACTIONS OF 500 ROWS",
        &heads,
    );
    batch(
        conn,
        "UNWIND $rows AS l CALL { WITH l \
         MATCH (o:Order {id: l.order}), (p:Product {id: l.product}) \
         CREATE (o)-[:CONTAINS {qty: l.qty, cents: l.cents}]->(p) } IN TRANSACTIONS OF 500 ROWS",
        &lines,
    );
    shop.orders.extend(rest.iter().cloned());
    assert_totals(conn, &shop, "batched loading");

    let mut cancelled: Vec<usize> = [255, 256, 257, 511, 512, 513, 65_535, 65_536, 65_537]
        .into_iter()
        .chain(shop.orders.keys().copied().step_by(13))
        .filter(|id| shop.orders.contains_key(id))
        .collect();
    cancelled.sort_unstable();
    cancelled.dedup();
    conn.query(
        "UNWIND $ids AS id MATCH (o:Order {id: id}) DETACH DELETE o",
        &Params::new().with("ids", int_list(cancelled.iter().copied())),
    )
    .expect("cancel orders");
    for id in &cancelled {
        shop.orders.remove(id);
    }
    shop.gone.extend(cancelled);
    assert_totals(conn, &shop, "cancellations");
    shop
}

fn run(scale: Scale) {
    let mut conn = connection();
    let shop = build_shop(&mut conn, scale);
    assert_crosses_bands(&mut conn, scale);
    let mut rng = Rng::new(0x6368_6563);

    let mut by_customer: BTreeMap<usize, Vec<i64>> = BTreeMap::new();
    for (id, order) in &shop.orders {
        by_customer.entry(order.customer).or_default().push(i(*id));
    }
    let sampled = (0..20)
        .map(|_| rng.below(shop.customers))
        .chain([0, shop.customers - 1]);
    for customer in sampled {
        assert_eq!(
            int_column(
                &mut conn,
                "MATCH (:Customer {id: $id})-[:PLACED]->(o:Order) RETURN o.id ORDER BY o.id",
                &Params::new().with("id", i(customer)),
            ),
            by_customer.get(&customer).cloned().unwrap_or_default(),
            "orders of customer {customer}"
        );
    }

    let surviving: Vec<usize> = shop.orders.keys().copied().collect();
    for _ in 0..20 {
        let id = surviving[rng.below(surviving.len())];
        let mut expected: Vec<Vec<i64>> = shop.orders[&id]
            .lines
            .iter()
            .map(|line| vec![i(line.product), i(line.qty), i(line.cents)])
            .collect();
        expected.sort_unstable();
        assert_eq!(
            int_rows(
                &mut conn,
                "MATCH (:Order {id: $id})-[l:CONTAINS]->(p:Product) \
                 RETURN p.id, l.qty, l.cents ORDER BY p.id, l.qty, l.cents",
                &Params::new().with("id", i(id)),
            ),
            expected,
            "lines of order {id}"
        );
    }

    // Gone ids must be absent through the unique index and through a scan.
    for &id in shop.gone.iter().step_by(shop.gone.len().div_ceil(200)) {
        assert_eq!(
            scalar(
                &mut conn,
                "MATCH (o:Order {id: $id}) RETURN count(o)",
                &Params::new().with("id", i(id)),
            ),
            0,
            "order {id} should be gone"
        );
    }
    assert_eq!(
        scalar(
            &mut conn,
            "MATCH (o:Order) WHERE o.id + 0 IN $ids RETURN count(o)",
            &Params::new().with("ids", int_list(shop.gone.iter().copied())),
        ),
        0,
        "rolled-back, rejected or cancelled orders found by a scan"
    );
}

#[test]
fn orders_small() {
    run(Scale::Small);
}

#[test]
#[ignore = "large scale; run with --release -- --ignored"]
fn orders_large() {
    run(Scale::Large);
}
