//! Category tree: recursive variable-length expansion over a hierarchy with
//! one hub parent wider than an incidence band.

use grafile::api::{Connection, Params};

use crate::common::{Rng, Scale, assert_crosses_bands, batch, i, int, int_column, map, scalar};
use crate::support::connection;

/// Children of category 1; more than one 256-edge band.
const HUB_CHILDREN: usize = 300;

/// Plain-Rust copy of the tree the database holds.
struct Tree {
    parent: Vec<Option<usize>>,
    children: Vec<Vec<usize>>,
    depth: Vec<usize>,
    /// Products attached directly to each category.
    products: Vec<usize>,
}

impl Tree {
    /// Category 0 is the root and category 1 the hub; the rest pick a
    /// uniformly random earlier parent, which keeps depth near `ln(size)`.
    fn generate(size: usize, product_count: usize, rng: &mut Rng) -> Self {
        let mut parent = vec![None; size];
        let mut children = vec![Vec::new(); size];
        let mut depth = vec![0; size];
        for child in 1..size {
            let chosen = match child {
                1 => 0,
                hub_child if hub_child <= HUB_CHILDREN + 1 => 1,
                _ => rng.below(child),
            };
            parent[child] = Some(chosen);
            children[chosen].push(child);
            depth[child] = depth[chosen] + 1;
        }
        let leaves: Vec<usize> = (0..size).filter(|&id| children[id].is_empty()).collect();
        let mut products = vec![0; size];
        for _ in 0..product_count {
            products[leaves[rng.below(leaves.len())]] += 1;
        }
        Self {
            parent,
            children,
            depth,
            products,
        }
    }

    /// Ids at distance `1..=max_depth` below `root`, sorted.
    fn descendants(&self, root: usize, max_depth: usize) -> Vec<i64> {
        let mut found = Vec::new();
        let mut stack = vec![(root, 0)];
        while let Some((id, distance)) = stack.pop() {
            if distance > 0 {
                found.push(i(id));
            }
            if distance < max_depth {
                stack.extend(self.children[id].iter().map(|&child| (child, distance + 1)));
            }
        }
        found.sort_unstable();
        found
    }

    fn products_under(&self, root: usize) -> usize {
        let mut total = 0;
        let mut stack = vec![root];
        while let Some(id) = stack.pop() {
            total += self.products[id];
            stack.extend(&self.children[id]);
        }
        total
    }

    /// Edges on the path between two categories.
    fn distance(&self, mut a: usize, mut b: usize) -> usize {
        let mut hops = 0;
        while a != b {
            if self.depth[a] >= self.depth[b] {
                a = self.parent[a].expect("only the root has no parent");
            } else {
                b = self.parent[b].expect("only the root has no parent");
            }
            hops += 1;
        }
        hops
    }
}

fn load(conn: &mut Connection, tree: &Tree) {
    conn.execute("CREATE CONSTRAINT category_id FOR (c:Category) REQUIRE c.id IS UNIQUE")
        .expect("constraint");
    let categories: Vec<_> = (0..tree.parent.len())
        .map(|id| map(&[("id", int(id))]))
        .collect();
    batch(
        conn,
        "UNWIND $rows AS r CREATE (:Category {id: r.id})",
        &categories,
    );
    let links: Vec<_> = tree
        .parent
        .iter()
        .enumerate()
        .filter_map(|(child, parent)| {
            parent.map(|parent| map(&[("child", int(child)), ("parent", int(parent))]))
        })
        .collect();
    batch(
        conn,
        "UNWIND $rows AS r \
         MATCH (c:Category {id: r.child}), (p:Category {id: r.parent}) \
         CREATE (c)-[:CHILD_OF]->(p)",
        &links,
    );
    let mut sku = 0;
    let mut products = Vec::new();
    for (category, &count) in tree.products.iter().enumerate() {
        for _ in 0..count {
            products.push(map(&[("sku", int(sku)), ("category", int(category))]));
            sku += 1;
        }
    }
    batch(
        conn,
        "UNWIND $rows AS r MATCH (c:Category {id: r.category}) \
         CREATE (:Product {sku: r.sku})-[:IN_CATEGORY]->(c)",
        &products,
    );
}

/// The root, the hub, ids on either side of each band boundary that exists
/// at this size, and a few random categories.
fn sample(size: usize, rng: &mut Rng) -> Vec<usize> {
    let mut ids = vec![0, 1, 2, HUB_CHILDREN + 1, HUB_CHILDREN + 2];
    for boundary in [256, 512, 65_536] {
        ids.extend([boundary - 1, boundary, boundary + 1]);
    }
    ids.extend((0..6).map(|_| rng.below(size)));
    ids.retain(|&id| id < size);
    ids
}

fn run(scale: Scale) {
    let size = scale.pick(3_000, 70_000);
    let product_count = scale.pick(1_500, 20_000);
    let mut rng = Rng::new(0x6869_6572);
    let tree = Tree::generate(size, product_count, &mut rng);
    let mut conn = connection();
    load(&mut conn, &tree);
    assert_crosses_bands(&mut conn, scale);

    assert_eq!(
        scalar(
            &mut conn,
            "MATCH (:Category)-[r:CHILD_OF]->() RETURN count(r)",
            &Params::new()
        ),
        i(size - 1)
    );
    for id in sample(size, &mut rng) {
        let params = Params::new().with("id", i(id));
        assert_eq!(
            scalar(
                &mut conn,
                "MATCH (:Category {id: $id})<-[:CHILD_OF*]-(d) RETURN count(d)",
                &params,
            ),
            i(tree.descendants(id, usize::MAX).len()),
            "descendants of {id}"
        );
        assert_eq!(
            int_column(
                &mut conn,
                "MATCH (:Category {id: $id})<-[:CHILD_OF*1..3]-(d) RETURN d.id ORDER BY d.id",
                &params,
            ),
            tree.descendants(id, 3),
            "descendants of {id} within three levels"
        );
        assert_eq!(
            scalar(
                &mut conn,
                "MATCH p = (:Category {id: $id})-[:CHILD_OF*0..]->(root) \
                 WHERE NOT (root)-[:CHILD_OF]->() RETURN length(p)",
                &params,
            ),
            i(tree.depth[id]),
            "depth of {id}"
        );
        assert_eq!(
            scalar(
                &mut conn,
                "MATCH (:Category {id: $id})<-[:CHILD_OF*0..]-(:Category)\
                 <-[:IN_CATEGORY]-(p:Product) RETURN count(p)",
                &params,
            ),
            i(tree.products_under(id)),
            "products under {id}"
        );
    }
    let leaves: Vec<usize> = (0..size)
        .filter(|&id| tree.children[id].is_empty())
        .collect();
    let mut pairs = vec![(2, HUB_CHILDREN + 1)];
    pairs.extend((0..6).map(|_| {
        (
            leaves[rng.below(leaves.len())],
            leaves[rng.below(leaves.len())],
        )
    }));
    for (a, b) in pairs {
        let params = Params::new().with("a", i(a)).with("b", i(b));
        assert_eq!(
            scalar(
                &mut conn,
                "MATCH (a:Category {id: $a}), (b:Category {id: $b}), \
                 p = shortestPath((a)-[:CHILD_OF*0..]-(b)) RETURN length(p)",
                &params,
            ),
            i(tree.distance(a, b)),
            "distance between {a} and {b}"
        );
    }
}

#[test]
fn hierarchy_small() {
    run(Scale::Small);
}

#[test]
#[ignore = "large scale; run with --release -- --ignored"]
fn hierarchy_large() {
    run(Scale::Large);
}
