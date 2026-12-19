//! Model-based tests: random write sequences mirrored in an in-memory
//! reference graph. After every step the engine's expansions, scans, index
//! seeks and `edge_exists` must match the model and the integrity checker
//! must report nothing.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Arc;

use proptest::prelude::*;
use rust_decimal::Decimal;

use super::Database;
use crate::error::Result;
use crate::matrix::Direction;
use crate::record::{Value, decimal_to_int};
use crate::vfs::OpenMode;
use crate::vfs::mem::{FaultConfig, MemVfs, new_store};

const LABELS: u32 = 3;
const TYPES: u32 = 3;
/// Property values are drawn from a small range so index seeks hit.
const VALUES: i64 = 4;
/// Numeric types a property value is stored as; equal values of every type
/// must be found by the same index seek.
const REPRESENTATIONS: u8 = 3;

/// `value` stored as an integer, a float or a decimal with a trailing zero.
fn number(value: i64, representation: u8) -> Value {
    match representation {
        0 => Value::Int(value),
        1 => Value::Float(value as f64),
        _ => Value::Decimal(Decimal::new(value * 10, 1)),
    }
}

/// The integer a stored numeric property equals.
fn integer_of(value: &Value) -> Option<i64> {
    match value {
        Value::Int(value) => Some(*value),
        Value::Float(value) => Some(*value as i64),
        Value::Decimal(value) => decimal_to_int(*value),
        _ => None,
    }
}

/// First ids biased toward incidence (256) and label/type (65536) bands.
const START_IDS: [u64; 6] = [1, 254, 511, 65_534, 131_070, 16_777_214];

#[derive(Debug, Default, Clone, PartialEq)]
struct ModelNode {
    labels: BTreeSet<u32>,
    value: Option<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct ModelEdge {
    edge_type: u32,
    src: u64,
    dst: u64,
}

#[derive(Debug, Default, Clone, PartialEq)]
struct Model {
    nodes: BTreeMap<u64, ModelNode>,
    edges: BTreeMap<u64, ModelEdge>,
}

/// Entities are picked by index into the live set, so every operation
/// targets something that exists (when anything does).
#[derive(Debug, Clone)]
enum Op {
    CreateNode {
        labels: Vec<u32>,
    },
    CreateEdge {
        src: usize,
        dst: usize,
        edge_type: u32,
    },
    DeleteEdge {
        edge: usize,
    },
    DeleteNode {
        node: usize,
        detach: bool,
    },
    AddLabel {
        node: usize,
        label: u32,
    },
    RemoveLabel {
        node: usize,
        label: u32,
    },
    SetValue {
        node: usize,
        value: i64,
        representation: u8,
    },
    RemoveValue {
        node: usize,
    },
}

fn op_strategy() -> impl Strategy<Value = Op> {
    let label = 1..=LABELS;
    prop_oneof![
        3 => proptest::collection::vec(label.clone(), 0..3)
            .prop_map(|labels| Op::CreateNode { labels }),
        4 => (any::<usize>(), any::<usize>(), 1..=TYPES)
            .prop_map(|(src, dst, edge_type)| Op::CreateEdge { src, dst, edge_type }),
        1 => any::<usize>().prop_map(|edge| Op::DeleteEdge { edge }),
        1 => (any::<usize>(), any::<bool>())
            .prop_map(|(node, detach)| Op::DeleteNode { node, detach }),
        1 => (any::<usize>(), label.clone()).prop_map(|(node, label)| Op::AddLabel { node, label }),
        1 => (any::<usize>(), label).prop_map(|(node, label)| Op::RemoveLabel { node, label }),
        2 => (any::<usize>(), 0..VALUES, 0..REPRESENTATIONS).prop_map(
            |(node, value, representation)| Op::SetValue { node, value, representation }
        ),
        1 => any::<usize>().prop_map(|node| Op::RemoveValue { node }),
    ]
}

/// Initial nodes, so operations act on a populated graph from the start
/// and ids cross the start band early.
fn seed_strategy() -> impl Strategy<Value = Vec<Op>> {
    proptest::collection::vec(
        proptest::collection::vec(1..=LABELS, 0..3).prop_map(|labels| Op::CreateNode { labels }),
        4..16,
    )
}

fn pick<K: Copy, V>(map: &BTreeMap<K, V>, index: usize) -> Option<K> {
    (!map.is_empty()).then(|| *map.keys().nth(index % map.len()).expect("index in range"))
}

/// Ids of the schema objects every model database starts with.
#[derive(Debug, Clone, Copy)]
struct Schema {
    key: u32,
    index: u32,
}

fn create_db(vfs: Arc<MemVfs>, path: &str, start: u64) -> (Database, Schema) {
    let mut db = Database::create(vfs, Path::new(path), 4096).expect("create");
    let schema = db
        .write(|db| {
            for label in 1..=LABELS {
                db.ensure_label(&format!("L{label}"))?;
            }
            for edge_type in 1..=TYPES {
                db.ensure_edge_type(&format!("T{edge_type}"))?;
            }
            let key = db.ensure_property_key("v")?;
            let index = db.create_node_index("v", Some("L1"), false)?;
            db.pager.update_header(|header| {
                header.next_node_id = start;
                header.next_edge_id = start;
            });
            Ok(Schema { key, index })
        })
        .expect("schema");
    (db, schema)
}

/// Apply `op` to the engine, mirroring the expected effect in `model`.
/// Operations the engine must reject leave the model unchanged.
fn apply(db: &mut Database, schema: Schema, model: &mut Model, op: &Op) -> Result<()> {
    match op {
        Op::CreateNode { labels } => {
            let id = db.create_node(labels, vec![])?;
            let node = ModelNode {
                labels: labels.iter().copied().collect(),
                value: None,
            };
            model.nodes.insert(id, node);
        }
        Op::CreateEdge {
            src,
            dst,
            edge_type,
        } => {
            let (Some(src), Some(dst)) = (pick(&model.nodes, *src), pick(&model.nodes, *dst))
            else {
                return Ok(());
            };
            let id = db.create_edge(*edge_type, src, dst, vec![])?;
            let edge = ModelEdge {
                edge_type: *edge_type,
                src,
                dst,
            };
            model.edges.insert(id, edge);
        }
        Op::DeleteEdge { edge } => {
            if let Some(id) = pick(&model.edges, *edge) {
                assert!(db.delete_edge(id)?);
                model.edges.remove(&id);
            }
        }
        Op::DeleteNode { node, detach } => {
            let Some(id) = pick(&model.nodes, *node) else {
                return Ok(());
            };
            let attached = model
                .edges
                .values()
                .any(|edge| edge.src == id || edge.dst == id);
            if attached && !detach {
                assert!(db.delete_node(id, false).is_err(), "node {id} has edges");
                return Ok(());
            }
            assert!(db.delete_node(id, *detach)?);
            model.nodes.remove(&id);
            model
                .edges
                .retain(|_, edge| edge.src != id && edge.dst != id);
        }
        Op::AddLabel { node, label } => {
            if let Some(id) = pick(&model.nodes, *node) {
                db.add_node_labels(id, &[*label])?;
                model
                    .nodes
                    .get_mut(&id)
                    .expect("live")
                    .labels
                    .insert(*label);
            }
        }
        Op::RemoveLabel { node, label } => {
            if let Some(id) = pick(&model.nodes, *node) {
                db.remove_node_labels(id, &[*label])?;
                model.nodes.get_mut(&id).expect("live").labels.remove(label);
            }
        }
        Op::SetValue {
            node,
            value,
            representation,
        } => {
            if let Some(id) = pick(&model.nodes, *node) {
                db.set_node_property(id, schema.key, number(*value, *representation))?;
                model.nodes.get_mut(&id).expect("live").value = Some(*value);
            }
        }
        Op::RemoveValue { node } => {
            if let Some(id) = pick(&model.nodes, *node) {
                db.set_node_property(id, schema.key, Value::Null)?;
                model.nodes.get_mut(&id).expect("live").value = None;
            }
        }
    }
    Ok(())
}

fn sorted<T: Ord>(mut items: Vec<T>) -> Vec<T> {
    items.sort_unstable();
    items
}

/// Every read path must agree with the model, and the checker must be clean.
fn verify(db: &mut Database, schema: Schema, model: &Model) {
    let node_ids: Vec<u64> = model.nodes.keys().copied().collect();
    assert_eq!(db.all_node_ids().expect("nodes"), node_ids);
    let edge_ids: Vec<u64> = model.edges.keys().copied().collect();
    assert_eq!(db.all_edge_ids().expect("edges"), edge_ids);
    for (id, node) in &model.nodes {
        for direction in [Direction::Out, Direction::In] {
            for edge_type in 0..=TYPES {
                let types: &[u32] = if edge_type == 0 { &[] } else { &[edge_type] };
                let expected: Vec<(u64, u64)> = model
                    .edges
                    .iter()
                    .filter(|(_, edge)| edge_type == 0 || edge.edge_type == edge_type)
                    .filter_map(|(edge_id, edge)| match direction {
                        Direction::Out => (edge.src == *id).then_some((*edge_id, edge.dst)),
                        Direction::In => (edge.dst == *id).then_some((*edge_id, edge.src)),
                    })
                    .collect();
                let actual = sorted(db.expand(*id, direction, types).expect("expand"));
                assert_eq!(
                    actual, expected,
                    "{direction:?} type {edge_type} of node {id}"
                );
            }
        }
        let record = db.get_node(*id).expect("get").expect("live node");
        let labels: Vec<u32> = node.labels.iter().copied().collect();
        assert_eq!(record.labels, labels, "labels of node {id}");
        assert_eq!(record.get(schema.key).and_then(integer_of), node.value);
    }
    for label in 1..=LABELS {
        let expected: Vec<u64> = model
            .nodes
            .iter()
            .filter(|(_, node)| node.labels.contains(&label))
            .map(|(id, _)| *id)
            .collect();
        assert_eq!(
            db.label_nodes(label).expect("scan"),
            expected,
            "label {label}"
        );
    }
    for labels in [&[1, 2][..], &[1, 3], &[2, 3], &[1, 2, 3]] {
        let expected: Vec<u64> = model
            .nodes
            .iter()
            .filter(|(_, node)| labels.iter().all(|label| node.labels.contains(label)))
            .map(|(id, _)| *id)
            .collect();
        assert_eq!(
            db.nodes_with_labels(labels).expect("intersection"),
            expected,
            "labels {labels:?}"
        );
    }
    for edge_type in 1..=TYPES {
        let expected: Vec<u64> = model
            .edges
            .iter()
            .filter(|(_, edge)| edge.edge_type == edge_type)
            .map(|(id, _)| *id)
            .collect();
        assert_eq!(db.edges_of_type(edge_type).expect("scan"), expected);
        // Every ordered pair is checked, exercising both hits and misses.
        for src in &node_ids {
            for dst in &node_ids {
                let expected = model.edges.values().any(|edge| {
                    edge.edge_type == edge_type && edge.src == *src && edge.dst == *dst
                });
                assert_eq!(
                    db.edge_exists(edge_type, *src, *dst).expect("exists"),
                    expected,
                    "edge_exists({edge_type}, {src}, {dst})"
                );
            }
        }
    }
    for value in 0..VALUES {
        let expected: Vec<u64> = model
            .nodes
            .iter()
            .filter(|(_, node)| node.labels.contains(&1) && node.value == Some(value))
            .map(|(id, _)| *id)
            .collect();
        for representation in 0..REPRESENTATIONS {
            let probe = number(value, representation);
            let actual = db.index_lookup(schema.index, &probe).expect("seek");
            assert_eq!(actual, expected, "index seek for {probe:?}");
        }
    }
    let report = db.check_integrity().expect("check");
    assert!(report.is_clean(), "{report}");
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(48))]

    /// Each operation commits on its own or, when `rollback` is drawn, is
    /// rolled back; the model only advances on commit.
    #[test]
    fn writes_match_the_reference_model(
        start in proptest::sample::select(&START_IDS[..]),
        seed in seed_strategy(),
        steps in proptest::collection::vec((op_strategy(), proptest::bool::weighted(0.2)), 1..60),
    ) {
        let (mut db, schema) = create_db(Arc::new(MemVfs::new()), "model.db", start);
        let mut model = Model::default();
        db.write(|db| seed.iter().try_for_each(|op| apply(db, schema, &mut model, op)))
            .expect("seed");
        for (op, rollback) in &steps {
            if *rollback {
                let mut scratch = model.clone();
                db.begin_write().expect("begin");
                apply(&mut db, schema, &mut scratch, op).expect("apply");
                db.rollback().expect("rollback");
            } else {
                db.write(|db| apply(db, schema, &mut model, op)).expect("apply");
            }
            verify(&mut db, schema, &model);
        }
    }

    /// A commit interrupted at a random I/O operation recovers, on reopen,
    /// to either the old or the new state, and the checker is clean.
    #[test]
    fn interrupted_commits_recover_to_a_clean_state(
        start in proptest::sample::select(&START_IDS[..]),
        seed in seed_strategy(),
        before in proptest::collection::vec(op_strategy(), 1..20),
        during in proptest::collection::vec(op_strategy(), 1..20),
        fail_after in 0u64..60,
        torn in any::<bool>(),
    ) {
        let store = new_store();
        let mut model = Model::default();
        let mut next_model = Model::default();
        let schema = {
            let vfs = Arc::new(MemVfs::from_store(store.clone()));
            let (mut db, schema) = create_db(vfs.clone(), "crash.db", start);
            for op in seed.iter().chain(&before) {
                db.write(|db| apply(db, schema, &mut model, op)).expect("apply");
            }
            next_model.clone_from(&model);
            db.begin_write().expect("begin");
            for op in &during {
                apply(&mut db, schema, &mut next_model, op).expect("apply");
            }
            vfs.inject_fault(FaultConfig { fail_after_ops: Some(fail_after), torn_write: torn });
            let committed = db.commit().is_ok();
            if committed {
                model.clone_from(&next_model);
            }
            schema
        };
        let vfs = Arc::new(MemVfs::from_store(store));
        let mut db = Database::open(vfs, Path::new("crash.db"), OpenMode::ReadWrite)
            .expect("reopen recovers");
        let recovered = snapshot(&mut db, schema);
        prop_assert!(
            recovered == model || recovered == next_model,
            "recovered a mixed state"
        );
        verify(&mut db, schema, &recovered);
    }

    /// Power cut at a random I/O operation of a commit, with unsynced
    /// writes lost, reordered or torn and unflushed directory changes
    /// undone, recovers to the old or the new state; a commit that returned
    /// success is never lost.
    #[test]
    fn power_loss_during_commit_recovers_to_a_clean_state(
        start in proptest::sample::select(&START_IDS[..]),
        seed in seed_strategy(),
        before in proptest::collection::vec(op_strategy(), 1..20),
        during in proptest::collection::vec(op_strategy(), 1..20),
        fail_after in 0u64..80,
        torn in any::<bool>(),
        outage in any::<u64>(),
    ) {
        let case = PowerLossCase { start, seed, before, during, fail_after, torn, outage };
        power_loss_case(&case, false)?;
    }

    /// The same with a tiny page cache and spill threshold, so the
    /// transaction writes pages to the database file long before it
    /// commits, and power may fail during any statement.
    #[test]
    fn power_loss_while_spilling_recovers_to_a_clean_state(
        start in proptest::sample::select(&START_IDS[..]),
        seed in seed_strategy(),
        before in proptest::collection::vec(op_strategy(), 1..20),
        during in proptest::collection::vec(op_strategy(), 20..80),
        fail_after in 0u64..200,
        torn in any::<bool>(),
        outage in any::<u64>(),
    ) {
        let case = PowerLossCase { start, seed, before, during, fail_after, torn, outage };
        power_loss_case(&case, true)?;
    }

    /// Commits and rollbacks with a tiny page cache and spill threshold
    /// match the reference model, so spilled pages are read back, changed
    /// again and undone correctly.
    #[test]
    fn spilling_writes_match_the_reference_model(
        start in proptest::sample::select(&START_IDS[..]),
        seed in seed_strategy(),
        steps in proptest::collection::vec(
            (proptest::collection::vec(op_strategy(), 1..40), proptest::bool::weighted(0.3)),
            1..12,
        ),
    ) {
        let (mut db, schema) = create_db(Arc::new(MemVfs::new()), "spill.db", start);
        shrink_page_memory(&mut db);
        let mut model = Model::default();
        db.write(|db| seed.iter().try_for_each(|op| apply(db, schema, &mut model, op)))
            .expect("seed");
        for (ops, rollback) in &steps {
            let mut scratch = model.clone();
            db.begin_write().expect("begin");
            for op in ops {
                apply(&mut db, schema, &mut scratch, op).expect("apply");
            }
            if *rollback {
                db.rollback().expect("rollback");
            } else {
                db.commit().expect("commit");
                model = scratch;
            }
            verify(&mut db, schema, &model);
        }
    }
}

#[test]
fn model_transactions_spill_with_shrunken_page_memory() {
    let (mut db, schema) = create_db(Arc::new(MemVfs::new()), "spills.db", 1);
    shrink_page_memory(&mut db);
    let mut model = Model::default();
    db.begin_write().expect("begin");
    for index in 0..20 {
        let op = match index % 2 {
            0 => Op::CreateNode { labels: vec![1, 2] },
            _ => Op::CreateEdge {
                src: index,
                dst: index / 2,
                edge_type: 1,
            },
        };
        apply(&mut db, schema, &mut model, &op).expect("apply");
    }

    assert!(
        db.pager.spilled(),
        "a 20-operation transaction did not spill"
    );
    db.commit().expect("commit");
    verify(&mut db, schema, &model);
}

/// Inputs of a power-loss property case.
struct PowerLossCase {
    start: u64,
    seed: Vec<Op>,
    before: Vec<Op>,
    during: Vec<Op>,
    fail_after: u64,
    torn: bool,
    outage: u64,
}

/// Cache, spill and fragment limits small enough that every transaction
/// writing more than two pages spills.
fn shrink_page_memory(db: &mut Database) {
    db.pager.set_cache_capacity(8);
    db.pager.set_spill_threshold(2);
    db.fragments.set_cache_capacity(1);
}

/// Commit `case.before` durably, then run `case.during` in one transaction
/// with I/O failing after `case.fail_after` operations, cut power, and
/// check that recovery yields the old or the new state (the new one if the
/// commit succeeded) with a clean checker.
fn power_loss_case(case: &PowerLossCase, spill: bool) -> std::result::Result<(), TestCaseError> {
    let mut model = Model::default();
    let mut next_model = Model::default();
    let vfs = Arc::new(MemVfs::new());
    let (committed, schema) = {
        let (mut db, schema) = create_db(vfs.clone(), "power.db", case.start);
        if spill {
            shrink_page_memory(&mut db);
        }
        for op in case.seed.iter().chain(&case.before) {
            db.write(|db| apply(db, schema, &mut model, op))
                .expect("apply");
        }
        vfs.track_power_loss();
        next_model.clone_from(&model);
        db.begin_write().expect("begin");
        let fault = FaultConfig {
            fail_after_ops: Some(case.fail_after),
            torn_write: case.torn,
        };
        if spill {
            vfs.inject_fault(fault);
        }
        let applied = case
            .during
            .iter()
            .try_for_each(|op| apply(&mut db, schema, &mut next_model, op));
        if !spill {
            vfs.inject_fault(fault);
        }
        if applied.is_err() {
            next_model.clone_from(&model);
        }
        (applied.is_ok() && db.commit().is_ok(), schema)
    };
    let disk = Arc::new(MemVfs::from_store(vfs.power_loss(case.outage)));
    let mut db =
        Database::open(disk, Path::new("power.db"), OpenMode::ReadWrite).expect("reopen recovers");
    let recovered = snapshot(&mut db, schema);
    prop_assert!(
        recovered == model || recovered == next_model,
        "recovered a mixed state"
    );
    prop_assert!(
        !committed || recovered == next_model,
        "lost a successful commit"
    );
    verify(&mut db, schema, &recovered);
    Ok(())
}

/// The model a database's records describe.
fn snapshot(db: &mut Database, schema: Schema) -> Model {
    let mut model = Model::default();
    for id in db.all_node_ids().expect("nodes") {
        let record = db.get_node(id).expect("get").expect("listed node");
        let value = record.get(schema.key).and_then(integer_of);
        let labels = record.labels.iter().copied().collect();
        model.nodes.insert(id, ModelNode { labels, value });
    }
    for id in db.all_edge_ids().expect("edges") {
        let record = db.get_edge(id).expect("get").expect("listed edge");
        let edge = ModelEdge {
            edge_type: record.edge_type,
            src: record.src,
            dst: record.dst,
        };
        model.edges.insert(id, edge);
    }
    model
}

/// Create nodes and edges whose ids straddle `boundary`, then delete every
/// other one, verifying against the model throughout.
fn sweep(boundary: u64) {
    let start = boundary - 3;
    let (mut db, schema) = create_db(Arc::new(MemVfs::new()), "sweep.db", start);
    let mut model = Model::default();
    let mut ops: Vec<Op> = (0..7)
        .map(|index| Op::CreateNode {
            labels: vec![1 + index as u32 % LABELS],
        })
        .collect();
    // A star, a chain and a self-loop, so rows on both sides of the band
    // boundary carry edges.
    ops.extend((0..7).flat_map(|index| {
        [
            Op::CreateEdge {
                src: 0,
                dst: index,
                edge_type: 1,
            },
            Op::CreateEdge {
                src: index,
                dst: index + 1,
                edge_type: 2,
            },
        ]
    }));
    ops.push(Op::CreateEdge {
        src: 3,
        dst: 3,
        edge_type: 3,
    });
    ops.extend((0..4).map(|index| Op::SetValue {
        node: index * 2,
        value: index as i64 % VALUES,
        representation: index as u8 % REPRESENTATIONS,
    }));
    for op in &ops {
        db.write(|db| apply(db, schema, &mut model, op))
            .expect("apply");
    }
    verify(&mut db, schema, &model);
    for index in [6, 4, 2] {
        let op = Op::DeleteNode {
            node: index,
            detach: true,
        };
        db.write(|db| apply(db, schema, &mut model, &op))
            .expect("delete");
        verify(&mut db, schema, &model);
    }
}

#[test]
fn incidence_band_boundaries() {
    for boundary in [256, 512, 65_536 + 256] {
        sweep(boundary);
    }
}

#[test]
fn label_and_type_band_boundaries() {
    for boundary in [65_536, 131_072, 1 << 24] {
        sweep(boundary);
    }
}

/// Label and edge-type fragments cross `SPARSE_MAX` (4095 bits) into the
/// dense representation and back.
#[test]
fn fragments_cross_the_sparse_dense_threshold() {
    let (mut db, schema) = create_db(Arc::new(MemVfs::new()), "dense.db", 1);
    let mut model = Model::default();
    db.write(|db| {
        for _ in 0..4200 {
            apply(db, schema, &mut model, &Op::CreateNode { labels: vec![1] })?;
        }
        // Each node keeps a self-loop, so the T1 bitmap also turns dense.
        for index in 0..4200 {
            let op = Op::CreateEdge {
                src: index,
                dst: index,
                edge_type: 1,
            };
            apply(db, schema, &mut model, &op)?;
        }
        Ok(())
    })
    .expect("populate");
    let report = db.check_integrity().expect("check");
    assert!(report.is_clean(), "{report}");
    assert_eq!(db.label_nodes(1).expect("scan").len(), 4200);
    // Back below the threshold; dense fragments stay dense but shrink.
    db.write(|db| {
        for _ in 0..300 {
            apply(
                db,
                schema,
                &mut model,
                &Op::DeleteNode {
                    node: 0,
                    detach: true,
                },
            )?;
        }
        Ok(())
    })
    .expect("delete");
    assert_eq!(db.edges_of_type(1).expect("scan").len(), 3900);
    let report = db.check_integrity().expect("check");
    assert!(report.is_clean(), "{report}");
}

/// Enough records to split every tree several levels deep, then deletes
/// that leave stale dividers and empty leaves behind.
#[test]
fn deep_trees_with_holes_stay_consistent() {
    let (mut db, schema) = create_db(Arc::new(MemVfs::new()), "deep.db", 250);
    let mut model = Model::default();
    db.write(|db| {
        for index in 0..3000usize {
            apply(
                db,
                schema,
                &mut model,
                &Op::CreateNode { labels: vec![1, 2] },
            )?;
            let op = Op::SetValue {
                node: index,
                value: (index % 4) as i64,
                representation: (index % 3) as u8,
            };
            apply(db, schema, &mut model, &op)?;
        }
        for index in 0..3000usize {
            let op = Op::CreateEdge {
                src: index,
                dst: index * 7,
                edge_type: 1 + (index % 3) as u32,
            };
            apply(db, schema, &mut model, &op)?;
        }
        Ok(())
    })
    .expect("populate");
    db.write(|db| {
        for index in (0..2000usize).rev().step_by(2) {
            let op = Op::DeleteNode {
                node: index,
                detach: true,
            };
            apply(db, schema, &mut model, &op)?;
        }
        Ok(())
    })
    .expect("delete");
    let report = db.check_integrity().expect("check");
    assert!(report.is_clean(), "{report}");
    assert!(report.stats().free_pages > 0 || report.stats().pages > 100);
    let nodes: Vec<u64> = model.nodes.keys().copied().collect();
    assert_eq!(db.all_node_ids().expect("nodes"), nodes);
    assert_eq!(
        db.index_lookup(schema.index, &Value::Int(2))
            .expect("seek")
            .len(),
        model
            .nodes
            .values()
            .filter(|node| node.value == Some(2))
            .count()
    );
}

/// Text sizes on both sides of what a 4 KiB page stores inline, so records
/// grow into overflow chains and shrink back out of them.
const TEXT_SIZES: [usize; 5] = [0, 9, 400, 1800, 7000];
/// Unique values come from a small range so constraints collide.
const UNIQUE_VALUES: i64 = 5;

/// A text value: `(size, fill)` picks its length and its repeated letter,
/// so two texts of one size differ only in content (a same-size rewrite).
type Text = (usize, u8);

fn text((size, fill): Text) -> Value {
    let letter = char::from(b'a' + fill % 26);
    Value::Text(std::iter::repeat_n(letter, size).collect::<String>().into())
}

/// Property-heavy operations; entities are picked by index as in [`Op`].
#[derive(Debug, Clone)]
enum PropOp {
    CreateNode {
        labels: Vec<u32>,
        text: Option<Text>,
        unique: Option<i64>,
    },
    CreateEdge {
        src: usize,
        dst: usize,
        edge_type: u32,
        text: Option<Text>,
        key: Option<i64>,
    },
    SetText {
        node: usize,
        text: Text,
    },
    SetEdgeText {
        edge: usize,
        text: Text,
    },
    RemoveText {
        node: usize,
    },
    SetUnique {
        node: usize,
        value: i64,
    },
    SetEdgeKey {
        edge: usize,
        value: i64,
    },
    Label {
        node: usize,
        label: u32,
        add: bool,
    },
    DeleteNode {
        node: usize,
        detach: bool,
    },
    DeleteEdge {
        edge: usize,
    },
}

fn text_strategy() -> impl Strategy<Value = Text> {
    (proptest::sample::select(&TEXT_SIZES[..]), 0u8..26)
}

fn create_node_strategy() -> impl Strategy<Value = PropOp> {
    (
        proptest::collection::vec(1..=2u32, 0..3),
        proptest::option::of(text_strategy()),
        proptest::option::of(0..UNIQUE_VALUES),
    )
        .prop_map(|(labels, text, unique)| PropOp::CreateNode {
            labels,
            text,
            unique,
        })
}

fn create_edge_strategy() -> impl Strategy<Value = PropOp> {
    (
        any::<usize>(),
        any::<usize>(),
        1..=2u32,
        proptest::option::of(text_strategy()),
        proptest::option::of(0..UNIQUE_VALUES),
    )
        .prop_map(|(src, dst, edge_type, text, key)| PropOp::CreateEdge {
            src,
            dst,
            edge_type,
            text,
            key,
        })
}

/// Enough entities that the node and edge trees span several leaves
/// before the operations under test start.
fn prop_seed_strategy() -> impl Strategy<Value = Vec<PropOp>> {
    proptest::collection::vec(
        prop_oneof![3 => create_node_strategy(), 2 => create_edge_strategy()],
        10..40,
    )
}

fn prop_op_strategy() -> impl Strategy<Value = PropOp> {
    let label = 1..=2u32;
    let unique = 0..UNIQUE_VALUES;
    prop_oneof![
        3 => create_node_strategy(),
        2 => create_edge_strategy(),
        4 => (any::<usize>(), text_strategy()).prop_map(|(node, text)| PropOp::SetText { node, text }),
        2 => (any::<usize>(), text_strategy())
            .prop_map(|(edge, text)| PropOp::SetEdgeText { edge, text }),
        1 => any::<usize>().prop_map(|node| PropOp::RemoveText { node }),
        2 => (any::<usize>(), unique.clone())
            .prop_map(|(node, value)| PropOp::SetUnique { node, value }),
        1 => (any::<usize>(), unique).prop_map(|(edge, value)| PropOp::SetEdgeKey { edge, value }),
        2 => (any::<usize>(), label, any::<bool>())
            .prop_map(|(node, label, add)| PropOp::Label { node, label, add }),
        1 => (any::<usize>(), any::<bool>())
            .prop_map(|(node, detach)| PropOp::DeleteNode { node, detach }),
        1 => any::<usize>().prop_map(|edge| PropOp::DeleteEdge { edge }),
    ]
}

#[derive(Debug, Default, Clone, PartialEq)]
struct PropNode {
    labels: BTreeSet<u32>,
    props: BTreeMap<u32, Value>,
}

#[derive(Debug, Clone, PartialEq)]
struct PropEdge {
    edge_type: u32,
    src: u64,
    dst: u64,
    props: BTreeMap<u32, Value>,
}

#[derive(Debug, Default, Clone, PartialEq)]
struct PropModel {
    nodes: BTreeMap<u64, PropNode>,
    edges: BTreeMap<u64, PropEdge>,
}

/// Property keys and indexes of a property model database. `u` is unique
/// among `L1` nodes and plainly indexed among `L2` nodes; `k` is unique
/// among `T1` relationships.
#[derive(Debug, Clone, Copy)]
struct PropSchema {
    text: u32,
    unique: u32,
    key: u32,
    unique_index: u32,
    plain_index: u32,
}

/// An operation with its targets resolved against the model.
#[derive(Debug, Clone)]
enum Action {
    CreateNode(Vec<u32>, Vec<(u32, Value)>),
    CreateEdge(u32, u64, u64, Vec<(u32, Value)>),
    SetNode(u64, u32, Value),
    SetEdge(u64, u32, Value),
    Label(u64, u32, bool),
    DeleteNode(u64, bool),
    DeleteEdge(u64),
}

fn create_prop_db(vfs: Arc<MemVfs>, path: &str) -> (Database, PropSchema) {
    let mut db = Database::create(vfs, Path::new(path), 4096).expect("create");
    let schema = db
        .write(|db| {
            for label in ["L1", "L2"] {
                db.ensure_label(label)?;
            }
            for edge_type in ["T1", "T2"] {
                db.ensure_edge_type(edge_type)?;
            }
            let schema = PropSchema {
                text: db.ensure_property_key("t")?,
                unique: db.ensure_property_key("u")?,
                key: db.ensure_property_key("k")?,
                unique_index: db.create_node_index("u", Some("L1"), true)?,
                plain_index: db.create_node_index("u", Some("L2"), false)?,
            };
            db.create_edge_index("k", Some("T1"), true)?;
            Ok(schema)
        })
        .expect("schema");
    assert_eq!((db.label_id("L1"), db.label_id("L2")), (Some(1), Some(2)));
    (db, schema)
}

fn optional_props(pairs: [(u32, Option<Value>); 2]) -> Vec<(u32, Value)> {
    pairs
        .into_iter()
        .filter_map(|(key, value)| value.map(|value| (key, value)))
        .collect()
}

fn resolve(model: &PropModel, schema: PropSchema, op: &PropOp) -> Option<Action> {
    Some(match op {
        PropOp::CreateNode {
            labels,
            text: body,
            unique,
        } => Action::CreateNode(
            labels.clone(),
            optional_props([
                (schema.text, body.map(text)),
                (schema.unique, unique.map(Value::Int)),
            ]),
        ),
        PropOp::CreateEdge {
            src,
            dst,
            edge_type,
            text: body,
            key,
        } => Action::CreateEdge(
            *edge_type,
            pick(&model.nodes, *src)?,
            pick(&model.nodes, *dst)?,
            optional_props([
                (schema.text, body.map(text)),
                (schema.key, key.map(Value::Int)),
            ]),
        ),
        PropOp::SetText { node, text: body } => {
            Action::SetNode(pick(&model.nodes, *node)?, schema.text, text(*body))
        }
        PropOp::SetEdgeText { edge, text: body } => {
            Action::SetEdge(pick(&model.edges, *edge)?, schema.text, text(*body))
        }
        PropOp::RemoveText { node } => {
            Action::SetNode(pick(&model.nodes, *node)?, schema.text, Value::Null)
        }
        PropOp::SetUnique { node, value } => Action::SetNode(
            pick(&model.nodes, *node)?,
            schema.unique,
            Value::Int(*value),
        ),
        PropOp::SetEdgeKey { edge, value } => {
            Action::SetEdge(pick(&model.edges, *edge)?, schema.key, Value::Int(*value))
        }
        PropOp::Label { node, label, add } => {
            Action::Label(pick(&model.nodes, *node)?, *label, *add)
        }
        PropOp::DeleteNode { node, detach } => {
            Action::DeleteNode(pick(&model.nodes, *node)?, *detach)
        }
        PropOp::DeleteEdge { edge } => Action::DeleteEdge(pick(&model.edges, *edge)?),
    })
}

/// Whether an `L1` node other than `except` holds `value` under `u`.
fn unique_taken(model: &PropModel, schema: PropSchema, except: u64, value: &Value) -> bool {
    model.nodes.iter().any(|(id, node)| {
        *id != except && node.labels.contains(&1) && node.props.get(&schema.unique) == Some(value)
    })
}

/// Whether a `T1` relationship other than `except` holds `value` under `k`.
fn edge_key_taken(model: &PropModel, schema: PropSchema, except: u64, value: &Value) -> bool {
    model.edges.iter().any(|(id, edge)| {
        *id != except && edge.edge_type == 1 && edge.props.get(&schema.key) == Some(value)
    })
}

/// Whether the engine must refuse `action`.
fn rejected(model: &PropModel, schema: PropSchema, action: &Action) -> bool {
    let prop = |props: &[(u32, Value)], key: u32| {
        props
            .iter()
            .find(|(candidate, _)| *candidate == key)
            .map(|(_, value)| value.clone())
    };
    match action {
        Action::CreateNode(labels, props) => {
            labels.contains(&1)
                && prop(props, schema.unique)
                    .is_some_and(|value| unique_taken(model, schema, u64::MAX, &value))
        }
        Action::CreateEdge(edge_type, _, _, props) => {
            *edge_type == 1
                && prop(props, schema.key)
                    .is_some_and(|value| edge_key_taken(model, schema, u64::MAX, &value))
        }
        Action::SetNode(id, key, value) => {
            *key == schema.unique
                && !value.is_null()
                && model.nodes[id].labels.contains(&1)
                && unique_taken(model, schema, *id, value)
        }
        Action::SetEdge(id, key, value) => {
            *key == schema.key
                && !value.is_null()
                && model.edges[id].edge_type == 1
                && edge_key_taken(model, schema, *id, value)
        }
        Action::Label(id, label, add) => {
            let node = &model.nodes[id];
            *add && *label == 1
                && !node.labels.contains(&1)
                && node
                    .props
                    .get(&schema.unique)
                    .is_some_and(|value| unique_taken(model, schema, *id, value))
        }
        Action::DeleteNode(id, detach) => {
            !detach
                && model
                    .edges
                    .values()
                    .any(|edge| edge.src == *id || edge.dst == *id)
        }
        Action::DeleteEdge(_) => false,
    }
}

/// Run `action`, returning the id of a created entity.
fn run(db: &mut Database, action: &Action) -> Result<Option<u64>> {
    Ok(match action {
        Action::CreateNode(labels, props) => Some(db.create_node(labels, props.clone())?),
        Action::CreateEdge(edge_type, src, dst, props) => {
            Some(db.create_edge(*edge_type, *src, *dst, props.clone())?)
        }
        Action::SetNode(id, key, value) => {
            db.set_node_property(*id, *key, value.clone())?;
            None
        }
        Action::SetEdge(id, key, value) => {
            db.set_edge_property(*id, *key, value.clone())?;
            None
        }
        Action::Label(id, label, true) => {
            db.add_node_labels(*id, &[*label])?;
            None
        }
        Action::Label(id, label, false) => {
            db.remove_node_labels(*id, &[*label])?;
            None
        }
        Action::DeleteNode(id, detach) => {
            assert!(db.delete_node(*id, *detach)?);
            None
        }
        Action::DeleteEdge(id) => {
            assert!(db.delete_edge(*id)?);
            None
        }
    })
}

fn set_prop(props: &mut BTreeMap<u32, Value>, key: u32, value: &Value) {
    if value.is_null() {
        props.remove(&key);
    } else {
        props.insert(key, value.clone());
    }
}

/// The model after `action` succeeded, creating `created` if it creates.
fn advance(model: &mut PropModel, action: &Action, created: Option<u64>) {
    match action {
        Action::CreateNode(labels, props) => {
            let node = PropNode {
                labels: labels.iter().copied().collect(),
                props: props.iter().cloned().collect(),
            };
            model.nodes.insert(created.expect("node id"), node);
        }
        Action::CreateEdge(edge_type, src, dst, props) => {
            let edge = PropEdge {
                edge_type: *edge_type,
                src: *src,
                dst: *dst,
                props: props.iter().cloned().collect(),
            };
            model.edges.insert(created.expect("edge id"), edge);
        }
        Action::SetNode(id, key, value) => {
            set_prop(
                &mut model.nodes.get_mut(id).expect("live").props,
                *key,
                value,
            );
        }
        Action::SetEdge(id, key, value) => {
            set_prop(
                &mut model.edges.get_mut(id).expect("live").props,
                *key,
                value,
            );
        }
        Action::Label(id, label, add) => {
            let labels = &mut model.nodes.get_mut(id).expect("live").labels;
            if *add {
                labels.insert(*label);
            } else {
                labels.remove(label);
            }
        }
        Action::DeleteNode(id, _) => {
            model.nodes.remove(id);
            model
                .edges
                .retain(|_, edge| edge.src != *id && edge.dst != *id);
        }
        Action::DeleteEdge(id) => {
            model.edges.remove(id);
        }
    }
}

/// Commit `op` on its own: a refused operation must fail and change
/// nothing, an accepted one must succeed and advance the model.
fn commit_one(db: &mut Database, schema: PropSchema, model: &mut PropModel, op: &PropOp) {
    let Some(action) = resolve(model, schema, op) else {
        return;
    };
    if rejected(model, schema, &action) {
        assert!(
            db.write(|db| run(db, &action)).is_err(),
            "{action:?} must be refused"
        );
        return;
    }
    let created = db.write(|db| run(db, &action)).expect("accepted action");
    advance(model, &action, created);
    verify_near(db, model, focus(&action, created));
}

/// The entity an action touched: whether it is a relationship, and its id.
type Focus = (bool, u64);

fn focus(action: &Action, created: Option<u64>) -> Focus {
    match action {
        Action::CreateNode(..) => (false, created.expect("node id")),
        Action::CreateEdge(..) => (true, created.expect("edge id")),
        Action::SetNode(id, ..) | Action::Label(id, ..) | Action::DeleteNode(id, _) => (false, *id),
        Action::SetEdge(id, ..) | Action::DeleteEdge(id) => (true, *id),
    }
}

/// Apply the accepted operations of `ops` inside the open transaction,
/// checking every read path against `model` after each. Returns the
/// entity the last of them touched.
fn apply_in_txn(
    db: &mut Database,
    schema: PropSchema,
    model: &mut PropModel,
    ops: &[PropOp],
) -> Option<Focus> {
    let mut last = None;
    for op in ops {
        let Some(action) = resolve(model, schema, op) else {
            continue;
        };
        if rejected(model, schema, &action) {
            continue;
        }
        let created = run(db, &action).expect("accepted action");
        advance(model, &action, created);
        let touched = focus(&action, created);
        verify_near(db, model, touched);
        verify_reads(db, schema, model);
        last = Some(touched);
    }
    last
}

/// Read the touched entity and its nearest neighbours before anything else.
/// Right after a write (or the end of a transaction) these are the reads a
/// remembered leaf that went stale would answer wrongly: the write may have
/// split that leaf, or a rollback may have taken its pages back.
fn verify_near(db: &mut Database, model: &PropModel, (edge, id): Focus) {
    fn around<V>(map: &BTreeMap<u64, V>, id: u64) -> Vec<u64> {
        let below = map.range(..id).rev().take(2).map(|(key, _)| *key);
        let above = map.range(id + 1..).take(2).map(|(key, _)| *key);
        std::iter::once(id).chain(below).chain(above).collect()
    }
    if edge {
        for id in around(&model.edges, id) {
            let read = db.get_edge(id).expect("get");
            let expected = model.edges.get(&id);
            assert_eq!(read.is_some(), expected.is_some(), "edge {id} presence");
            if let (Some(record), Some(edge)) = (read, expected) {
                let props: Vec<(u32, Value)> = edge.props.clone().into_iter().collect();
                assert_eq!(record.props, props, "properties of edge {id}");
            }
        }
        return;
    }
    for id in around(&model.nodes, id) {
        let read = db.get_node(id).expect("get");
        let expected = model.nodes.get(&id);
        assert_eq!(read.is_some(), expected.is_some(), "node {id} presence");
        if let (Some(record), Some(node)) = (read, expected) {
            let props: Vec<(u32, Value)> = node.props.clone().into_iter().collect();
            assert_eq!(record.props, props, "properties of node {id}");
        }
    }
}

/// Every way of reading a record agrees with the model: whole records,
/// single properties and labels, walked in both directions so remembered
/// leaves are reused and abandoned.
fn verify_reads(db: &mut Database, schema: PropSchema, model: &PropModel) {
    let keys = [schema.text, schema.unique, schema.key, 99];
    for (id, node) in model.nodes.iter().rev() {
        let record = db.get_node(*id).expect("get").expect("live node");
        let labels: Vec<u32> = node.labels.iter().copied().collect();
        assert_eq!(record.labels, labels, "labels of node {id}");
        let props: Vec<(u32, Value)> = node.props.clone().into_iter().collect();
        assert_eq!(record.props, props, "properties of node {id}");
        for key in keys {
            let read = db.node_property(*id, key).expect("property");
            assert_eq!(read.as_ref(), node.props.get(&key), "node {id} key {key}");
        }
        for label in 1..=3 {
            let has = db.node_has_label(*id, label).expect("label");
            assert_eq!(has, node.labels.contains(&label), "node {id} label {label}");
        }
    }
    for (id, edge) in &model.edges {
        let record = db.get_edge(*id).expect("get").expect("live edge");
        assert_eq!(
            (record.edge_type, record.src, record.dst),
            (edge.edge_type, edge.src, edge.dst),
            "endpoints of edge {id}"
        );
        let props: Vec<(u32, Value)> = edge.props.clone().into_iter().collect();
        assert_eq!(record.props, props, "properties of edge {id}");
        for key in keys {
            let read = db.edge_property(*id, key).expect("property");
            assert_eq!(read.as_ref(), edge.props.get(&key), "edge {id} key {key}");
        }
    }
    let past = model.nodes.keys().next_back().map_or(1, |id| id + 1);
    assert_eq!(db.node_property(past, schema.text).expect("missing"), None);
    assert!(!db.node_has_label(past, 1).expect("missing"));
    assert!(db.get_node(past).expect("missing").is_none());
}

/// [`verify_reads`], plus scans, index seeks and the integrity checker.
fn verify_props(db: &mut Database, schema: PropSchema, model: &PropModel) {
    let node_ids: Vec<u64> = model.nodes.keys().copied().collect();
    assert_eq!(db.all_node_ids().expect("nodes"), node_ids);
    let edge_ids: Vec<u64> = model.edges.keys().copied().collect();
    assert_eq!(db.all_edge_ids().expect("edges"), edge_ids);
    verify_reads(db, schema, model);
    for value in 0..UNIQUE_VALUES {
        let probe = Value::Int(value);
        for (index, label) in [(schema.unique_index, 1), (schema.plain_index, 2)] {
            let expected: Vec<u64> = model
                .nodes
                .iter()
                .filter(|(_, node)| {
                    node.labels.contains(&label) && node.props.get(&schema.unique) == Some(&probe)
                })
                .map(|(id, _)| *id)
                .collect();
            let actual = db.index_lookup(index, &probe).expect("seek");
            assert_eq!(actual, expected, "index {index} seek for {value}");
        }
    }
    let report = db.check_integrity().expect("check");
    assert!(report.is_clean(), "{report}");
}

/// The property model a database's records describe.
fn prop_snapshot(db: &mut Database) -> PropModel {
    let mut model = PropModel::default();
    for id in db.all_node_ids().expect("nodes") {
        let record = db.get_node(id).expect("get").expect("listed node");
        let node = PropNode {
            labels: record.labels.into_iter().collect(),
            props: record.props.into_iter().collect(),
        };
        model.nodes.insert(id, node);
    }
    for id in db.all_edge_ids().expect("edges") {
        let record = db.get_edge(id).expect("get").expect("listed edge");
        let edge = PropEdge {
            edge_type: record.edge_type,
            src: record.src,
            dst: record.dst,
            props: record.props.into_iter().collect(),
        };
        model.edges.insert(id, edge);
    }
    model
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(40))]

    /// Groups of property writes commit or roll back together; a lone write
    /// a constraint must refuse is refused without a trace. Every read path
    /// matches the model inside and after each transaction, and after the
    /// file is reopened.
    #[test]
    fn property_writes_match_the_reference_model(
        seed in prop_seed_strategy(),
        steps in proptest::collection::vec(
            (proptest::collection::vec(prop_op_strategy(), 1..4), proptest::bool::weighted(0.25)),
            1..30,
        ),
    ) {
        let store = new_store();
        let vfs = Arc::new(MemVfs::from_store(store.clone()));
        let (mut db, schema) = create_prop_db(vfs, "props.db");
        let mut model = PropModel::default();
        for op in &seed {
            commit_one(&mut db, schema, &mut model, op);
        }
        for (ops, rollback) in &steps {
            if let [op] = &ops[..] && !rollback {
                commit_one(&mut db, schema, &mut model, op);
            } else {
                let mut next = model.clone();
                db.begin_write().expect("begin");
                let touched = apply_in_txn(&mut db, schema, &mut next, ops);
                if *rollback {
                    db.rollback().expect("rollback");
                } else {
                    db.commit().expect("commit");
                    model = next;
                }
                if let Some(touched) = touched {
                    verify_near(&mut db, &model, touched);
                }
            }
            verify_props(&mut db, schema, &model);
        }
        drop(db);
        let vfs = Arc::new(MemVfs::from_store(store));
        let mut db = Database::open(vfs, Path::new("props.db"), OpenMode::ReadWrite)
            .expect("reopen");
        verify_props(&mut db, schema, &model);
    }

    /// A commit of property writes interrupted at a random I/O operation
    /// recovers, on reopen, to the old or the new state, never a mix.
    #[test]
    fn interrupted_property_commits_recover_to_a_clean_state(
        seed in prop_seed_strategy(),
        during in proptest::collection::vec(prop_op_strategy(), 1..16),
        fail_after in 0u64..80,
        torn in any::<bool>(),
    ) {
        let store = new_store();
        let mut model = PropModel::default();
        let mut next = PropModel::default();
        let schema = {
            let vfs = Arc::new(MemVfs::from_store(store.clone()));
            let (mut db, schema) = create_prop_db(vfs.clone(), "crash-props.db");
            for op in &seed {
                commit_one(&mut db, schema, &mut model, op);
            }
            next.clone_from(&model);
            db.begin_write().expect("begin");
            let _ = apply_in_txn(&mut db, schema, &mut next, &during);
            vfs.inject_fault(FaultConfig { fail_after_ops: Some(fail_after), torn_write: torn });
            if db.commit().is_ok() {
                model.clone_from(&next);
            }
            schema
        };
        let vfs = Arc::new(MemVfs::from_store(store));
        let mut db = Database::open(vfs, Path::new("crash-props.db"), OpenMode::ReadWrite)
            .expect("reopen recovers");
        let recovered = prop_snapshot(&mut db);
        prop_assert!(recovered == model || recovered == next, "recovered a mixed state");
        verify_props(&mut db, schema, &recovered);
    }
}
