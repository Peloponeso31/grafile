//! Code generator: logical [`Plan`] to a VDBE [`Program`].
//!
//! Compilation is continuation-passing: `compile(plan, ctx, out)` emits code
//! that produces rows, invoking `out` for every row. Loops (scans and
//! expansions) are emitted around the continuation, so pattern matching
//! becomes nested cursor loops; pipelines with `Sort`, `Aggregate`,
//! `Distinct` and `Skip`/`Limit` collect rows into row cursors and iterate
//! the processed result.

use hashbrown::HashMap;
use recursive::recursive;

use crate::cypher::{Expr, QuantifierKind, SetItem};
use crate::error::{Error, Result};
use crate::planner::Prepared;
use crate::planner::plan::{CreateItem, Plan, SubqueryResult};
use crate::record::{Value, last_value_per_key};
use crate::vdbe::{AggSpec, BuildPathPart, Op, Program, binary_code, func, unary_code};

/// Register/variable context for the row currently being compiled.
#[derive(Clone)]
struct Ctx {
    vars: HashMap<String, u32>,
    window_start: u32,
    window_len: u32,
}

/// Code generator state.
struct Codegen {
    ops: Vec<Op>,
    constants: Vec<Value>,
    next_reg: u32,
    next_cursor: u32,
    /// `(skip register, limit register)` set by a `LIMIT` whose input is a
    /// sort (directly or under `SKIP`), consumed by that sort.
    sort_bound: Option<(Option<u32>, u32)>,
    /// Address of the root plan when the query returns no columns: an
    /// updating clause there is terminal, as nothing reads its rows.
    terminal_root: Option<usize>,
}

/// Compile a prepared query into a VDBE program.
#[recursive]
pub fn compile(prepared: &Prepared) -> Result<Program> {
    let mut cg = Codegen {
        ops: Vec::new(),
        constants: Vec::new(),
        next_reg: 0,
        next_cursor: 0,
        sort_bound: None,
        // Only compared with other addresses, never dereferenced.
        terminal_root: prepared
            .columns
            .is_empty()
            .then_some(&prepared.plan as *const Plan as usize),
    };
    let mut ctx = Ctx {
        vars: HashMap::new(),
        window_start: 0,
        window_len: 0,
    };
    let columns = prepared.columns.clone();
    cg.compile(&prepared.plan, &mut ctx, &mut |cg, ctx| {
        if !columns.is_empty() {
            cg.emit(Op::ResultRow {
                start: ctx.window_start,
                count: ctx.window_len,
            });
        }
        Ok(())
    })?;
    cg.emit(Op::Halt);
    Ok(Program {
        ops: cg.ops,
        constants: cg.constants,
        cursor_count: cg.next_cursor as usize,
        register_count: cg.next_reg as usize,
        columns: prepared.columns.clone(),
        mutating: prepared.mutating,
        batch_transactions: prepared.batch_transactions,
    })
}

impl Codegen {
    fn emit(&mut self, op: Op) -> u32 {
        self.ops.push(op);
        (self.ops.len() - 1) as u32
    }

    fn patch(&mut self, at: u32, target: u32) -> Result<()> {
        match &mut self.ops[at as usize] {
            Op::Rewind { target: t, .. }
            | Op::Next { target: t, .. }
            | Op::IfNot { target: t, .. }
            | Op::Goto { target: t }
            | Op::Gosub { target: t, .. }
            | Op::CtxRewind { target: t, .. }
            | Op::CtxNext { target: t, .. }
            | Op::UnwindNext { target: t, .. }
            | Op::VarExpandNext { target: t, .. } => *t = target,
            other => {
                return Err(Error::internal(format!(
                    "attempted to patch a non-jump instruction: {other:?}"
                )));
            }
        }
        Ok(())
    }

    fn alloc_reg(&mut self) -> u32 {
        let reg = self.next_reg;
        self.next_reg += 1;
        reg
    }

    fn alloc_cursor(&mut self) -> u32 {
        let cursor = self.next_cursor;
        self.next_cursor += 1;
        cursor
    }

    fn const_index(&mut self, value: Value) -> u32 {
        let index = self.constants.len() as u32;
        self.constants.push(value);
        index
    }

    /// Compile an edge type filter: constant pool indices for the names and
    /// whether the pattern accepted any type (`None`).
    fn edge_types(&mut self, types: &Option<Vec<String>>) -> (Vec<u32>, bool) {
        let regs = types
            .as_deref()
            .unwrap_or_default()
            .iter()
            .map(|name| self.const_index(Value::from(name.as_str())))
            .collect();
        (regs, types.is_none())
    }

    fn const_reg(&mut self, value: Value) -> u32 {
        let index = self.constants.len() as u32;
        self.constants.push(value);
        let reg = self.alloc_reg();
        self.emit(Op::Constant {
            dest: reg,
            value: index,
        });
        reg
    }

    fn null_reg(&mut self) -> u32 {
        let reg = self.alloc_reg();
        self.emit(Op::Null { dest: reg });
        reg
    }

    #[allow(clippy::type_complexity)]
    #[recursive]
    fn compile(
        &mut self,
        plan: &Plan,
        ctx: &mut Ctx,
        out: &mut dyn FnMut(&mut Codegen, &mut Ctx) -> Result<()>,
    ) -> Result<()> {
        match plan {
            Plan::Empty => out(self, ctx),
            Plan::EmptyResult => Ok(()),
            Plan::NodeScan {
                input,
                var,
                labels,
                seek,
                props,
            } => {
                self.compile(input, ctx, &mut |cg, ctx| {
                    let cursor = cg.alloc_cursor();
                    let label_names: Vec<u32> = labels
                        .iter()
                        .map(|name| cg.const_index(Value::from(name.as_str())))
                        .collect();
                    match seek {
                        Some(seek) => {
                            let value_reg = cg.compile_expr(&seek.value, ctx)?;
                            cg.emit(Op::OpenIndexScan {
                                cursor,
                                index: seek.index_id,
                                value: value_reg,
                            });
                        }
                        None => {
                            cg.emit(Op::OpenNodeScan {
                                cursor,
                                labels: label_names.clone(),
                            });
                        }
                    }
                    let rewind = cg.emit(Op::Rewind { cursor, target: 0 });
                    let loop_start = cg.ops.len() as u32;
                    let dest = cg.alloc_reg();
                    cg.emit(Op::Bind { cursor, dest });
                    ctx.vars.insert(var.clone(), dest);
                    ctx.window_len = cg.next_reg - ctx.window_start;
                    let mut skip_jumps = Vec::new();
                    // Index scans must re-check the labels.
                    if seek.is_some() {
                        for label in label_names {
                            let check = cg.alloc_reg();
                            cg.emit(Op::HasLabel {
                                node: dest,
                                label,
                                dest: check,
                            });
                            skip_jumps.push(cg.emit(Op::IfNot {
                                reg: check,
                                target: 0,
                            }));
                        }
                    }
                    cg.emit_property_filters(dest, props, &mut skip_jumps)?;
                    out(cg, ctx)?;
                    let skip_target = cg.ops.len() as u32;
                    for jump in skip_jumps {
                        cg.patch(jump, skip_target)?;
                    }
                    let next = cg.emit(Op::Next { cursor, target: 0 });
                    cg.emit(Op::Goto { target: loop_start });
                    let end = cg.ops.len() as u32;
                    cg.patch(rewind, end)?;
                    cg.patch(next, end)?;
                    Ok(())
                })
            }
            Plan::AllNodesScan { input, var } => {
                let rewritten = Plan::NodeScan {
                    input: input.clone(),
                    var: var.clone(),
                    labels: Vec::new(),
                    seek: None,
                    props: Vec::new(),
                };
                self.compile(&rewritten, ctx, out)
            }
            Plan::EdgeScan {
                input,
                var,
                edge_type,
            } => self.compile(input, ctx, &mut |cg, ctx| {
                let cursor = cg.alloc_cursor();
                cg.emit(Op::OpenEdgeScan {
                    cursor,
                    edge_type: *edge_type,
                });
                let rewind = cg.emit(Op::Rewind { cursor, target: 0 });
                let loop_start = cg.ops.len() as u32;
                let dest = cg.alloc_reg();
                cg.emit(Op::Bind { cursor, dest });
                ctx.vars.insert(var.clone(), dest);
                ctx.window_len = cg.next_reg - ctx.window_start;
                out(cg, ctx)?;
                let next = cg.emit(Op::Next { cursor, target: 0 });
                cg.emit(Op::Goto { target: loop_start });
                let end = cg.ops.len() as u32;
                cg.patch(rewind, end)?;
                cg.patch(next, end)?;
                Ok(())
            }),
            Plan::VarExpand {
                input,
                src,
                edge,
                dst,
                direction,
                types,
                props,
                min,
                max,
                reverse,
                nodes,
            } => self.compile(input, ctx, &mut |cg, ctx| {
                let src_reg = *ctx.vars.get(src).ok_or_else(|| undefined(src))?;
                let cursor = cg.alloc_cursor();
                let direction_code = match direction {
                    crate::cypher::RelDirection::Outgoing => 0u8,
                    crate::cypher::RelDirection::Incoming => 1u8,
                    crate::cypher::RelDirection::Undirected => 2u8,
                };
                let (type_regs, any_type) = cg.edge_types(types);
                cg.emit(Op::VarExpandOpen {
                    cursor,
                    src: src_reg,
                    direction: direction_code,
                    types: type_regs,
                    any_type,
                    props: props.clone(),
                    min: *min,
                    max: *max,
                });
                let loop_start = cg.ops.len() as u32;
                let edge_reg = cg.alloc_reg();
                let nodes_reg = cg.alloc_reg();
                let node_reg = cg.alloc_reg();
                let jump = cg.emit(Op::VarExpandNext {
                    cursor,
                    edges: edge_reg,
                    nodes: nodes_reg,
                    node: node_reg,
                    reverse: *reverse,
                    target: 0,
                });
                if let Some(edge_var) = edge {
                    ctx.vars.insert(edge_var.clone(), edge_reg);
                }
                if let Some(nodes_var) = nodes {
                    ctx.vars.insert(nodes_var.clone(), nodes_reg);
                }
                ctx.vars.insert(dst.clone(), node_reg);
                ctx.window_len = cg.next_reg - ctx.window_start;
                out(cg, ctx)?;
                cg.emit(Op::Goto { target: loop_start });
                let end = cg.ops.len() as u32;
                cg.patch(jump, end)?;
                Ok(())
            }),
            Plan::Expand {
                input,
                src,
                edge,
                dst,
                direction,
                types,
                props,
            } => self.compile(input, ctx, &mut |cg, ctx| {
                let src_reg = *ctx.vars.get(src).ok_or_else(|| undefined(src))?;
                let cursor = cg.alloc_cursor();
                let direction_code = match direction {
                    crate::cypher::RelDirection::Outgoing => 0u8,
                    crate::cypher::RelDirection::Incoming => 1u8,
                    crate::cypher::RelDirection::Undirected => 2u8,
                };
                let (type_regs, any_type) = cg.edge_types(types);
                cg.emit(Op::OpenExpand {
                    cursor,
                    src: src_reg,
                    direction: direction_code,
                    types: type_regs,
                    any_type,
                });
                let rewind = cg.emit(Op::Rewind { cursor, target: 0 });
                let loop_start = cg.ops.len() as u32;
                let edge_reg = cg.alloc_reg();
                let node_reg = cg.alloc_reg();
                cg.emit(Op::BindExpand {
                    cursor,
                    edge: edge_reg,
                    node: node_reg,
                });
                if let Some(edge_var) = edge {
                    ctx.vars.insert(edge_var.clone(), edge_reg);
                }
                ctx.vars.insert(dst.clone(), node_reg);
                ctx.window_len = cg.next_reg - ctx.window_start;
                let mut skip_jumps = Vec::new();
                cg.emit_property_filters(edge_reg, props, &mut skip_jumps)?;
                out(cg, ctx)?;
                let skip_target = cg.ops.len() as u32;
                for jump in skip_jumps {
                    cg.patch(jump, skip_target)?;
                }
                let next = cg.emit(Op::Next { cursor, target: 0 });
                cg.emit(Op::Goto { target: loop_start });
                let end = cg.ops.len() as u32;
                cg.patch(rewind, end)?;
                cg.patch(next, end)?;
                Ok(())
            }),
            Plan::Union { parts, all: _ } => {
                // Each part produces the same output columns; concatenating
                // their rows is just compiling them in sequence.
                for part in parts {
                    self.compile(part, ctx, out)?;
                }
                Ok(())
            }
            Plan::Filter { input, predicate } => self.compile(input, ctx, &mut |cg, ctx| {
                let condition = cg.compile_expr(predicate, ctx)?;
                let jump = cg.emit(Op::IfNot {
                    reg: condition,
                    target: 0,
                });
                out(cg, ctx)?;
                let end = cg.ops.len() as u32;
                cg.patch(jump, end)?;
                Ok(())
            }),
            Plan::BindPath {
                input,
                var,
                elements,
            } => self.compile(input, ctx, &mut |cg, ctx| {
                let mut regs = Vec::with_capacity(elements.len());
                for element in elements {
                    regs.push(match element {
                        crate::planner::plan::PathElement::Value(name) => BuildPathPart::Value(
                            *ctx.vars.get(name).ok_or_else(|| undefined(name))?,
                        ),
                        crate::planner::plan::PathElement::Segment { edges, nodes } => {
                            BuildPathPart::Segment {
                                edges: *ctx.vars.get(edges).ok_or_else(|| undefined(edges))?,
                                nodes: *ctx.vars.get(nodes).ok_or_else(|| undefined(nodes))?,
                            }
                        }
                    });
                }
                let dest = cg.alloc_reg();
                cg.emit(Op::BuildPath {
                    dest,
                    elements: regs,
                });
                ctx.vars.insert(var.clone(), dest);
                ctx.window_len = cg.next_reg - ctx.window_start;
                out(cg, ctx)
            }),
            Plan::Foreach {
                input,
                var,
                list,
                plan,
            } => self.compile(input, ctx, &mut |cg, ctx| {
                let list_reg = cg.compile_expr(list, ctx)?;
                let cursor = cg.alloc_cursor();
                cg.emit(Op::UnwindInit {
                    cursor,
                    list: list_reg,
                });
                let loop_start = cg.ops.len() as u32;
                let element = cg.alloc_reg();
                let jump = cg.emit(Op::UnwindNext {
                    cursor,
                    dest: element,
                    target: 0,
                });
                let mut inner_ctx = ctx.clone();
                inner_ctx.vars.insert(var.clone(), element);
                // The body's rows are discarded; the input row passes through.
                cg.compile(plan, &mut inner_ctx, &mut |_cg, _ctx| Ok(()))?;
                cg.emit(Op::Goto { target: loop_start });
                let end = cg.ops.len() as u32;
                cg.patch(jump, end)?;
                out(cg, ctx)
            }),
            Plan::ProcedureCall {
                input,
                procedure,
                args,
                columns,
                yields,
            } => self.compile(input, ctx, &mut |cg, ctx| {
                let cursor = cg.alloc_cursor();
                let name = cg.const_index(Value::from(procedure.as_str()));
                let arg_regs: Vec<u32> = args
                    .iter()
                    .map(|arg| cg.compile_expr(arg, ctx))
                    .collect::<Result<_>>()?;
                cg.emit(Op::ProcedureCallOpen {
                    cursor,
                    name,
                    args: arg_regs,
                });
                // A unit call (no output columns) passes the input row through.
                if columns.is_empty() {
                    return out(cg, ctx);
                }
                let base = cg.next_reg;
                for _ in columns {
                    cg.alloc_reg();
                }
                let mut inner_ctx = ctx.clone();
                for (column, alias) in yields {
                    let Some(index) = columns.iter().position(|name| name == column) else {
                        return Err(Error::internal("procedure yield column is missing"));
                    };
                    inner_ctx.vars.insert(alias.clone(), base + index as u32);
                }
                inner_ctx.window_start = base;
                inner_ctx.window_len = columns.len() as u32;
                let empty = cg.emit(Op::CtxRewind { cursor, target: 0 });
                let loop_start = cg.ops.len() as u32;
                cg.emit(Op::CtxData {
                    cursor,
                    start: base,
                    count: columns.len() as u32,
                });
                out(cg, &mut inner_ctx)?;
                let next = cg.emit(Op::CtxNext { cursor, target: 0 });
                cg.emit(Op::Goto { target: loop_start });
                let end = cg.ops.len() as u32;
                cg.patch(empty, end)?;
                cg.patch(next, end)?;
                Ok(())
            }),
            Plan::CallSubquery {
                input,
                inner,
                columns,
                returns,
                transactions,
            } => self.compile(input, ctx, &mut |cg, outer_ctx| {
                if !returns {
                    // A unit subquery runs its inner plan once per input row;
                    // the outer row passes through unchanged.
                    cg.compile(inner, outer_ctx, &mut |_cg, _inner_ctx| Ok(()))?;
                    if let Some(rows) = transactions {
                        cg.emit(Op::BatchCommit { rows: *rows });
                    }
                    return out(cg, outer_ctx);
                }
                let cursor = cg.alloc_cursor();
                cg.emit(Op::CollectOpen { cursor });
                cg.compile(inner, outer_ctx, &mut |cg, inner_ctx| {
                    cg.emit(Op::CollectRow {
                        cursor,
                        start: inner_ctx.window_start,
                        count: inner_ctx.window_len,
                    });
                    Ok(())
                })?;
                let base = cg.next_reg;
                for _ in columns {
                    cg.alloc_reg();
                }
                let mut inner_ctx = outer_ctx.clone();
                for (index, name) in columns.iter().enumerate() {
                    inner_ctx.vars.insert(name.clone(), base + index as u32);
                }
                inner_ctx.window_start = base;
                inner_ctx.window_len = columns.len() as u32;
                let empty = cg.emit(Op::CtxRewind { cursor, target: 0 });
                let loop_start = cg.ops.len() as u32;
                cg.emit(Op::CtxData {
                    cursor,
                    start: base,
                    count: columns.len() as u32,
                });
                out(cg, &mut inner_ctx)?;
                let next = cg.emit(Op::CtxNext { cursor, target: 0 });
                cg.emit(Op::Goto { target: loop_start });
                let end = cg.ops.len() as u32;
                cg.patch(empty, end)?;
                cg.patch(next, end)?;
                Ok(())
            }),
            Plan::ShortestPath {
                input,
                src,
                dst,
                edge,
                direction,
                types,
                props,
                min,
                max,
                all,
                nodes,
            } => self.compile(input, ctx, &mut |cg, ctx| {
                let src_reg = *ctx.vars.get(src).ok_or_else(|| undefined(src))?;
                // An unbound target searches for the shortest path to every
                // reachable node; the search binds the variable below.
                let dst_reg = ctx.vars.get(dst).copied();
                let cursor = cg.alloc_cursor();
                let direction_code = match direction {
                    crate::cypher::RelDirection::Outgoing => 0u8,
                    crate::cypher::RelDirection::Incoming => 1u8,
                    crate::cypher::RelDirection::Undirected => 2u8,
                };
                let (type_regs, any_type) = cg.edge_types(types);
                cg.emit(Op::ShortestOpen {
                    cursor,
                    src: src_reg,
                    dst: dst_reg,
                    direction: direction_code,
                    types: type_regs,
                    any_type,
                    props: props.clone(),
                    min: *min,
                    max: *max,
                    all: *all,
                });
                let loop_start = cg.ops.len() as u32;
                let edge_reg = cg.alloc_reg();
                let nodes_reg = cg.alloc_reg();
                let node_reg = cg.alloc_reg();
                let jump = cg.emit(Op::VarExpandNext {
                    cursor,
                    edges: edge_reg,
                    nodes: nodes_reg,
                    node: node_reg,
                    reverse: false,
                    target: 0,
                });
                if let Some(edge_var) = edge {
                    ctx.vars.insert(edge_var.clone(), edge_reg);
                }
                if let Some(nodes_var) = nodes {
                    ctx.vars.insert(nodes_var.clone(), nodes_reg);
                }
                // A bound target keeps its register; only an unbound target
                // is bound by the search.
                if dst_reg.is_none() {
                    ctx.vars.insert(dst.clone(), node_reg);
                }
                ctx.window_len = cg.next_reg - ctx.window_start;
                out(cg, ctx)?;
                cg.emit(Op::Goto { target: loop_start });
                let end = cg.ops.len() as u32;
                cg.patch(jump, end)?;
                Ok(())
            }),
            Plan::PatternPredicate {
                input,
                inner,
                var,
                result,
            } => self.compile(input, ctx, &mut |cg, outer_ctx| {
                let cursor = cg.alloc_cursor();
                cg.emit(Op::CollectOpen { cursor });
                cg.compile(inner, outer_ctx, &mut |cg, inner_ctx| {
                    cg.emit(Op::CollectRow {
                        cursor,
                        start: inner_ctx.window_start,
                        count: inner_ctx.window_len,
                    });
                    Ok(())
                })?;
                let dest = cg.alloc_reg();
                cg.emit(match result {
                    SubqueryResult::Exists => Op::CtxHasRows { cursor, dest },
                    SubqueryResult::Count => Op::CtxRowCount { cursor, dest },
                });
                let mut out_ctx = outer_ctx.clone();
                out_ctx.vars.insert(var.clone(), dest);
                out(cg, &mut out_ctx)
            }),
            Plan::PatternComprehension {
                input,
                inner,
                project,
                var,
            } => self.compile(input, ctx, &mut |cg, outer_ctx| {
                let cursor = cg.alloc_cursor();
                cg.emit(Op::CollectOpen { cursor });
                let mut slot = 0;
                cg.compile(inner, outer_ctx, &mut |cg, inner_ctx| {
                    let value = cg.compile_expr(project, inner_ctx)?;
                    slot = cg.alloc_reg();
                    cg.emit(Op::Copy {
                        dest: slot,
                        src: value,
                    });
                    cg.emit(Op::CollectRow {
                        cursor,
                        start: slot,
                        count: 1,
                    });
                    Ok(())
                })?;
                let dest = cg.alloc_reg();
                cg.emit(Op::CtxToList { cursor, dest });
                let mut out_ctx = outer_ctx.clone();
                out_ctx.vars.insert(var.clone(), dest);
                out(cg, &mut out_ctx)
            }),
            Plan::OptionalMatch { input, inner, vars } => {
                self.compile(input, ctx, &mut |cg, outer_ctx| {
                    // Stream the inner matches into one copy of the downstream
                    // code, called as a subroutine; when nothing matched, call
                    // it once more with the new variables nulled.
                    let matched = cg.alloc_reg();
                    let ret = cg.alloc_reg();
                    let no = cg.const_index(Value::Bool(false));
                    let yes = cg.const_index(Value::Bool(true));
                    cg.emit(Op::Constant {
                        dest: matched,
                        value: no,
                    });
                    let mut produced: Option<Ctx> = None;
                    let mut calls = Vec::new();
                    cg.compile(inner, outer_ctx, &mut |cg, ctx| {
                        produced = Some(ctx.clone());
                        cg.emit(Op::Constant {
                            dest: matched,
                            value: yes,
                        });
                        calls.push(cg.emit(Op::Gosub { ret, target: 0 }));
                        Ok(())
                    })?;
                    let Some(inner_ctx) = produced else {
                        // The inner plan can never produce rows: only the
                        // null-extended path exists.
                        let mut null_ctx = outer_ctx.clone();
                        for var in vars {
                            let reg = cg.null_reg();
                            null_ctx.vars.insert(var.clone(), reg);
                        }
                        null_ctx.window_len = cg.next_reg - null_ctx.window_start;
                        return out(cg, &mut null_ctx);
                    };
                    let missed = cg.emit(Op::IfNot {
                        reg: matched,
                        target: 0,
                    });
                    let mut done_jumps = vec![cg.emit(Op::Goto { target: 0 })];
                    let null_start = cg.ops.len() as u32;
                    cg.patch(missed, null_start)?;
                    for var in vars {
                        let Some(reg) = inner_ctx.vars.get(var).copied() else {
                            return Err(Error::internal("optional variable is not bound"));
                        };
                        cg.emit(Op::Null { dest: reg });
                    }
                    calls.push(cg.emit(Op::Gosub { ret, target: 0 }));
                    done_jumps.push(cg.emit(Op::Goto { target: 0 }));
                    let body = cg.ops.len() as u32;
                    for call in calls {
                        cg.patch(call, body)?;
                    }
                    out(cg, &mut inner_ctx.clone())?;
                    cg.emit(Op::Return { ret });
                    let done = cg.ops.len() as u32;
                    for jump in done_jumps {
                        cg.patch(jump, done)?;
                    }
                    Ok(())
                })
            }
            Plan::Project { input, items } => {
                self.compile(input, ctx, &mut |cg, in_ctx| {
                    // Evaluate into scratch registers first so the output
                    // window is contiguous.
                    let mut values = Vec::with_capacity(items.len());
                    for (expr, _) in items {
                        values.push(cg.compile_expr(expr, in_ctx)?);
                    }
                    let base = cg.next_reg;
                    let mut new_ctx = Ctx {
                        vars: HashMap::new(),
                        window_start: base,
                        window_len: items.len() as u32,
                    };
                    for ((_, name), value) in items.iter().zip(values) {
                        let slot = cg.alloc_reg();
                        cg.emit(Op::Copy {
                            dest: slot,
                            src: value,
                        });
                        new_ctx.vars.insert(name.clone(), slot);
                    }
                    out(cg, &mut new_ctx)
                })
            }
            Plan::Aggregate {
                input,
                groups,
                aggs,
            } => {
                let cursor = self.alloc_cursor();
                self.emit(Op::AggregateOpen { cursor });
                let specs: Vec<AggSpec> = aggs
                    .iter()
                    .map(|item| AggSpec {
                        func: item.func,
                        args: item.arguments.len() as u8,
                        star: false,
                        distinct: item.distinct,
                    })
                    .collect();
                let mut group_base: Option<u32> = None;
                self.compile(input, ctx, &mut |cg, in_ctx| {
                    let inputs: Vec<&Expr> = groups
                        .iter()
                        .map(|(expr, _)| expr)
                        .chain(aggs.iter().flat_map(|item| &item.arguments))
                        .collect();
                    // Evaluate straight into one contiguous window that the
                    // step reads in place.
                    let base = cg.next_reg;
                    for _ in &inputs {
                        cg.alloc_reg();
                    }
                    for (offset, expr) in inputs.into_iter().enumerate() {
                        cg.compile_expr_into(expr, in_ctx, base + offset as u32)?;
                    }
                    cg.emit(Op::AggregateStep {
                        cursor,
                        start: base,
                        groups: groups.len() as u32,
                        aggs: specs.clone(),
                    });
                    group_base = Some(base);
                    Ok(())
                })?;
                let group_base =
                    group_base.ok_or_else(|| Error::internal("empty aggregate input"))?;
                self.emit(Op::AggregateFinish {
                    cursor,
                    groups: groups.len() as u32,
                    aggs: specs,
                });
                let rewind = self.emit(Op::CtxRewind { cursor, target: 0 });
                let loop_start = self.ops.len() as u32;
                let output_count = (groups.len() + aggs.len()) as u32;
                self.emit(Op::CtxData {
                    cursor,
                    start: group_base,
                    count: output_count,
                });
                let mut new_ctx = Ctx {
                    vars: HashMap::new(),
                    window_start: group_base,
                    window_len: output_count,
                };
                for (idx, (_, name)) in groups.iter().enumerate() {
                    new_ctx.vars.insert(name.clone(), group_base + idx as u32);
                }
                for (idx, item) in aggs.iter().enumerate() {
                    new_ctx.vars.insert(
                        item.name.clone(),
                        group_base + groups.len() as u32 + idx as u32,
                    );
                }
                out(self, &mut new_ctx)?;
                let next = self.emit(Op::CtxNext { cursor, target: 0 });
                self.emit(Op::Goto { target: loop_start });
                let end = self.ops.len() as u32;
                self.patch(rewind, end)?;
                self.patch(next, end)?;
                Ok(())
            }
            Plan::Distinct { input } => {
                let cursor = self.alloc_cursor();
                self.emit(Op::SorterOpen {
                    cursor,
                    dedup: true,
                });
                let mut produced: Option<Ctx> = None;
                self.compile(input, ctx, &mut |cg, in_ctx| {
                    produced = Some(in_ctx.clone());
                    cg.emit(Op::SorterRow {
                        cursor,
                        start: in_ctx.window_start,
                        count: in_ctx.window_len,
                        prefix: 0,
                        ascending: vec![true; in_ctx.window_len as usize],
                    });
                    Ok(())
                })?;
                let mut row_ctx =
                    produced.ok_or_else(|| Error::internal("empty distinct input"))?;
                self.emit(Op::DedupRows {
                    cursor,
                    prefix: 0,
                    keys: row_ctx.window_len,
                });
                let rewind = self.emit(Op::CtxRewind { cursor, target: 0 });
                let loop_start = self.ops.len() as u32;
                self.emit(Op::CtxData {
                    cursor,
                    start: row_ctx.window_start,
                    count: row_ctx.window_len,
                });
                out(self, &mut row_ctx)?;
                let next = self.emit(Op::CtxNext { cursor, target: 0 });
                self.emit(Op::Goto { target: loop_start });
                let end = self.ops.len() as u32;
                self.patch(rewind, end)?;
                self.patch(next, end)?;
                Ok(())
            }
            Plan::Sort { input, keys } => {
                let cursor = self.alloc_cursor();
                let bound = self.sort_bound.take();
                let ascending: Vec<bool> = keys.iter().map(|(_, ascending)| *ascending).collect();
                match bound {
                    Some((skip, limit)) => self.emit(Op::TopKOpen {
                        cursor,
                        skip,
                        limit,
                    }),
                    None => self.emit(Op::SorterOpen {
                        cursor,
                        dedup: false,
                    }),
                };
                let mut produced: Option<(Ctx, u32)> = None;
                self.compile(input, ctx, &mut |cg, in_ctx| {
                    let mut key_values = Vec::with_capacity(keys.len());
                    for (expr, _) in keys {
                        key_values.push(cg.compile_expr(expr, in_ctx)?);
                    }
                    let prefix = cg.next_reg - in_ctx.window_start;
                    for value in key_values {
                        let slot = cg.alloc_reg();
                        cg.emit(Op::Copy {
                            dest: slot,
                            src: value,
                        });
                    }
                    produced = Some((in_ctx.clone(), prefix));
                    let start = in_ctx.window_start;
                    let count = prefix + keys.len() as u32;
                    match bound {
                        Some(_) => cg.emit(Op::TopKRow {
                            cursor,
                            start,
                            count,
                            prefix,
                            ascending: ascending.clone(),
                        }),
                        None => cg.emit(Op::SorterRow {
                            cursor,
                            start,
                            count,
                            prefix,
                            ascending: ascending.clone(),
                        }),
                    };
                    Ok(())
                })?;
                let (mut row_ctx, prefix) =
                    produced.ok_or_else(|| Error::internal("empty sort input"))?;
                self.emit(Op::SortRows {
                    cursor,
                    prefix,
                    keys: keys.len() as u32,
                    ascending,
                });
                let rewind = self.emit(Op::CtxRewind { cursor, target: 0 });
                let loop_start = self.ops.len() as u32;
                self.emit(Op::CtxData {
                    cursor,
                    start: row_ctx.window_start,
                    count: row_ctx.window_len,
                });
                out(self, &mut row_ctx)?;
                let next = self.emit(Op::CtxNext { cursor, target: 0 });
                self.emit(Op::Goto { target: loop_start });
                let end = self.ops.len() as u32;
                self.patch(rewind, end)?;
                self.patch(next, end)?;
                Ok(())
            }
            Plan::Skip { input, count } => {
                let count_reg = self.compile_expr(count, ctx)?;
                if let Some((skip, _)) = &mut self.sort_bound {
                    *skip = Some(count_reg);
                }
                self.compile_truncated(input, ctx, out, Some(count_reg), None)
            }
            Plan::Limit { input, count } => {
                let count_reg = self.compile_expr(count, ctx)?;
                let sorted = match input.as_ref() {
                    Plan::Sort { .. } => true,
                    Plan::Skip { input, .. } => matches!(input.as_ref(), Plan::Sort { .. }),
                    _ => false,
                };
                if sorted {
                    self.sort_bound = Some((None, count_reg));
                }
                self.compile_truncated(input, ctx, out, None, Some(count_reg))
            }
            Plan::Unwind { input, expr, alias } => self.compile(input, ctx, &mut |cg, ctx| {
                let cursor = cg.alloc_cursor();
                match range_call(expr) {
                    // Generated one integer at a time: a million-row
                    // `UNWIND range(...)` never holds a million values.
                    Some(range_args) => {
                        let args = range_args
                            .iter()
                            .map(|arg| cg.compile_expr(arg, ctx))
                            .collect::<Result<Vec<u32>>>()?;
                        cg.emit(Op::UnwindRange { cursor, args });
                    }
                    None => {
                        let list = cg.compile_expr(expr, ctx)?;
                        cg.emit(Op::UnwindInit { cursor, list });
                    }
                }
                let alias_reg = cg.alloc_reg();
                let loop_start = cg.ops.len() as u32;
                let jump = cg.emit(Op::UnwindNext {
                    cursor,
                    dest: alias_reg,
                    target: 0,
                });
                ctx.vars.insert(alias.clone(), alias_reg);
                ctx.window_len = cg.next_reg - ctx.window_start;
                out(cg, ctx)?;
                cg.emit(Op::Goto { target: loop_start });
                let end = cg.ops.len() as u32;
                cg.patch(jump, end)?;
                Ok(())
            }),
            Plan::LoadCsv {
                input,
                source,
                alias,
                with_headers,
                field_terminator,
            } => self.compile(input, ctx, &mut |cg, ctx| {
                let source_reg = cg.compile_expr(source, ctx)?;
                let cursor = cg.alloc_cursor();
                cg.emit(Op::LoadCsvOpen {
                    cursor,
                    source: source_reg,
                    with_headers: *with_headers,
                    terminator: field_terminator.unwrap_or(',') as u8,
                });
                let base = cg.next_reg;
                cg.alloc_reg();
                let mut inner_ctx = ctx.clone();
                inner_ctx.vars.insert(alias.clone(), base);
                inner_ctx.window_start = base;
                inner_ctx.window_len = 1;
                let empty = cg.emit(Op::CtxRewind { cursor, target: 0 });
                let loop_start = cg.ops.len() as u32;
                cg.emit(Op::CtxData {
                    cursor,
                    start: base,
                    count: 1,
                });
                out(cg, &mut inner_ctx)?;
                let next = cg.emit(Op::CtxNext { cursor, target: 0 });
                cg.emit(Op::Goto { target: loop_start });
                let end = cg.ops.len() as u32;
                cg.patch(empty, end)?;
                cg.patch(next, end)?;
                Ok(())
            }),
            Plan::Create { input, items } => {
                let mut apply = |cg: &mut Codegen, ctx: &mut Ctx| -> Result<()> {
                    for item in items {
                        cg.compile_create_item(item, ctx, None)?;
                    }
                    Ok(())
                };
                self.compile_updating(plan, input, ctx, &mut apply, out)
            }
            Plan::Merge {
                input,
                match_plan,
                items,
                path,
                path_vars,
                on_create,
                on_match,
            } => self.compile(input, ctx, &mut |cg, outer_ctx| {
                let columns = path_vars.len() as u32 + 1;
                // Property maps are compiled up front so MERGE can reject
                // null values before matching, as Neo4j does.
                let mut item_props = Vec::with_capacity(items.len());
                for item in items {
                    let props = cg.compile_item_props(item, outer_ctx)?;
                    cg.emit(Op::CheckMergeProps { props });
                    item_props.push(props);
                }
                let cursor = cg.alloc_cursor();
                cg.emit(Op::CollectOpen { cursor });
                // Match phase: one row per existing match.
                let mut match_base: Option<u32> = None;
                cg.compile(match_plan, outer_ctx, &mut |cg, match_ctx| {
                    let base = cg.reorder_window(match_ctx, path_vars)?;
                    match_base = Some(base);
                    cg.const_reg(Value::Bool(false));
                    cg.emit(Op::CollectRow {
                        cursor,
                        start: base,
                        count: columns,
                    });
                    Ok(())
                })?;
                // Create phase: the pattern did not match, so create the
                // unbound elements and collect the created row.
                let empty_jump = cg.emit(Op::CtxRewind { cursor, target: 0 });
                let skip_create = cg.emit(Op::Goto { target: 0 });
                let create_start = cg.ops.len() as u32;
                for (item, props) in items.iter().zip(&item_props) {
                    cg.compile_create_item(item, outer_ctx, Some(*props))?;
                }
                if let Some((var, elements)) = path {
                    let mut regs = Vec::with_capacity(elements.len());
                    for (name, splice) in elements {
                        let reg = cg.var_reg(outer_ctx, name)?;
                        if *splice {
                            return Err(crate::error::Error::internal(
                                "MERGE paths cannot splice variable-length segments",
                            ));
                        }
                        regs.push(BuildPathPart::Value(reg));
                    }
                    let dest = cg.alloc_reg();
                    cg.emit(Op::BuildPath {
                        dest,
                        elements: regs,
                    });
                    outer_ctx.vars.insert(var.clone(), dest);
                    outer_ctx.window_len = cg.next_reg - outer_ctx.window_start;
                }
                let base = cg.reorder_window(outer_ctx, path_vars)?;
                cg.const_reg(Value::Bool(true));
                cg.emit(Op::CollectRow {
                    cursor,
                    start: base,
                    count: columns,
                });
                let replay_start = cg.ops.len() as u32;
                cg.patch(empty_jump, create_start)?;
                cg.patch(skip_create, replay_start)?;
                // Replay: ON CREATE for created rows, ON MATCH otherwise.
                let replay_base = match_base.unwrap_or(base);
                // Keep the outer variables; the merge variables come from
                // the collected row.
                let mut replay_ctx = outer_ctx.clone();
                replay_ctx.window_start = replay_base;
                replay_ctx.window_len = path_vars.len() as u32;
                for (index, var) in path_vars.iter().enumerate() {
                    replay_ctx
                        .vars
                        .insert(var.clone(), replay_base + index as u32);
                }
                let loop_start = cg.ops.len() as u32;
                cg.emit(Op::CtxData {
                    cursor,
                    start: replay_base,
                    count: columns,
                });
                let created_flag = replay_base + path_vars.len() as u32;
                let not_created = cg.emit(Op::IfNot {
                    reg: created_flag,
                    target: 0,
                });
                for set_item in on_create {
                    cg.compile_set_item(set_item, &replay_ctx)?;
                }
                let after_create = cg.emit(Op::Goto { target: 0 });
                let match_start = cg.ops.len() as u32;
                cg.patch(not_created, match_start)?;
                for set_item in on_match {
                    cg.compile_set_item(set_item, &replay_ctx)?;
                }
                let after_match = cg.ops.len() as u32;
                cg.patch(after_create, after_match)?;
                out(cg, &mut replay_ctx)?;
                let next = cg.emit(Op::CtxNext { cursor, target: 0 });
                cg.emit(Op::Goto { target: loop_start });
                let end = cg.ops.len() as u32;
                cg.patch(next, end)?;
                Ok(())
            }),
            Plan::SetItems { input, items } => {
                let mut apply = |cg: &mut Codegen, ctx: &mut Ctx| -> Result<()> {
                    for item in items {
                        cg.compile_set_item(item, ctx)?;
                    }
                    Ok(())
                };
                self.compile_updating(plan, input, ctx, &mut apply, out)
            }
            Plan::RemoveItems { input, items } => {
                let mut apply = |cg: &mut Codegen, ctx: &mut Ctx| -> Result<()> {
                    for item in items {
                        match item {
                            SetItem::Property { variable, key, .. } => {
                                let target = cg.var_reg(ctx, variable)?;
                                let key_reg = cg.const_reg(Value::from(key.as_str()));
                                let null = cg.null_reg();
                                cg.emit(Op::SetProperty {
                                    target,
                                    key: key_reg,
                                    value: null,
                                });
                            }
                            SetItem::Label { variable, labels } => {
                                let target = cg.var_reg(ctx, variable)?;
                                let labels_reg = cg.label_list_reg(labels);
                                cg.emit(Op::SetLabels {
                                    target,
                                    labels: labels_reg,
                                    add: false,
                                });
                            }
                            SetItem::Replace { .. } | SetItem::Append { .. } => {
                                return Err(Error::internal(
                                    "the parser only builds property and label REMOVE items",
                                ));
                            }
                        }
                    }
                    Ok(())
                };
                self.compile_updating(plan, input, ctx, &mut apply, out)
            }
            Plan::Delete {
                input,
                exprs,
                detach,
            } => {
                let mut apply = |cg: &mut Codegen, ctx: &mut Ctx| -> Result<()> {
                    // All targets of one DELETE are removed together, so a
                    // path list can share endpoints (relationships first).
                    let mut targets = Vec::with_capacity(exprs.len());
                    for expr in exprs {
                        targets.push(cg.compile_expr(expr, ctx)?);
                    }
                    let target = cg.alloc_reg();
                    cg.emit(Op::BuildList {
                        dest: target,
                        items: targets,
                    });
                    cg.emit(Op::DeleteAny {
                        target,
                        detach: *detach,
                    });
                    Ok(())
                };
                self.compile_updating(plan, input, ctx, &mut apply, out)
            }
        }
    }

    /// Compile an updating clause eagerly: materialize every input row,
    /// apply `apply` to all of them, then hand the same rows to `out`. A
    /// clause observes its entire input before the next clause can see its
    /// writes.
    ///
    /// When `update` is the last clause of a query without results, nothing
    /// reads its rows afterwards, so they are neither stored back nor
    /// replayed. If its input also never reads the graph, no row could
    /// observe another row's writes, and each row is applied as it is
    /// produced without materializing the input at all: a bulk
    /// `UNWIND $rows AS r CREATE ...` then runs in constant memory.
    fn compile_updating(
        &mut self,
        update: &Plan,
        input: &Plan,
        ctx: &mut Ctx,
        apply: &mut dyn FnMut(&mut Codegen, &mut Ctx) -> Result<()>,
        out: &mut dyn FnMut(&mut Codegen, &mut Ctx) -> Result<()>,
    ) -> Result<()> {
        let terminal = self.terminal_root == Some(update as *const Plan as usize);
        if terminal && graph_free(input) {
            return self.compile(input, ctx, apply);
        }
        let frame_start = ctx.window_start;
        let cursor = self.alloc_cursor();
        self.emit(Op::CollectOpen { cursor });
        let mut produced: Option<Ctx> = None;
        let mut collect_len = 0;
        self.compile(input, ctx, &mut |cg, in_ctx| {
            // Collect from the enclosing frame so outer variables (an
            // UNWIND binding, say) survive into the apply and output loops.
            collect_len = cg.next_reg - frame_start;
            produced = Some(in_ctx.clone());
            cg.emit(Op::CollectRow {
                cursor,
                start: frame_start,
                count: collect_len,
            });
            Ok(())
        })?;
        let mut row_ctx = produced.ok_or_else(|| Error::internal("empty updating input"))?;
        row_ctx.window_start = frame_start;
        row_ctx.window_len = collect_len;
        if terminal {
            return self.emit_ctx_loop(cursor, &mut row_ctx, apply);
        }
        let mut apply_wrapper = |cg: &mut Codegen, ctx: &mut Ctx| -> Result<()> {
            apply(cg, ctx)?;
            // The apply step may bind new variables (CREATE does); store the
            // widened window back into the row so `out` sees the values.
            let count = cg.next_reg - ctx.window_start;
            cg.emit(Op::CtxStore {
                cursor,
                start: ctx.window_start,
                count,
            });
            ctx.window_len = count;
            Ok(())
        };
        self.emit_ctx_loop(cursor, &mut row_ctx, &mut apply_wrapper)?;
        self.emit_ctx_loop(cursor, &mut row_ctx, out)?;
        Ok(())
    }

    /// Emit a loop over a collected cursor: copy every row into the context
    /// window and run `body` for it.
    fn emit_ctx_loop(
        &mut self,
        cursor: u32,
        row_ctx: &mut Ctx,
        body: &mut dyn FnMut(&mut Codegen, &mut Ctx) -> Result<()>,
    ) -> Result<()> {
        let rewind = self.emit(Op::CtxRewind { cursor, target: 0 });
        let loop_start = self.ops.len() as u32;
        self.emit(Op::CtxData {
            cursor,
            start: row_ctx.window_start,
            count: row_ctx.window_len,
        });
        body(self, row_ctx)?;
        let next = self.emit(Op::CtxNext { cursor, target: 0 });
        self.emit(Op::Goto { target: loop_start });
        let end = self.ops.len() as u32;
        self.patch(rewind, end)?;
        self.patch(next, end)?;
        Ok(())
    }

    /// Compile `input`, truncate collected rows, then iterate the result.
    fn compile_truncated(
        &mut self,
        input: &Plan,
        ctx: &mut Ctx,
        out: &mut dyn FnMut(&mut Codegen, &mut Ctx) -> Result<()>,
        skip: Option<u32>,
        limit: Option<u32>,
    ) -> Result<()> {
        let cursor = self.alloc_cursor();
        self.emit(Op::CollectOpen { cursor });
        let mut produced: Option<Ctx> = None;
        self.compile(input, ctx, &mut |cg, in_ctx| {
            produced = Some(in_ctx.clone());
            cg.emit(Op::CollectRow {
                cursor,
                start: in_ctx.window_start,
                count: in_ctx.window_len,
            });
            Ok(())
        })?;
        let mut row_ctx = produced.ok_or_else(|| Error::internal("empty truncation input"))?;
        let skip_reg = match skip {
            Some(reg) => reg,
            None => self.null_reg(),
        };
        let limit_reg = match limit {
            Some(reg) => reg,
            None => self.null_reg(),
        };
        self.emit(Op::TruncateRows {
            cursor,
            skip: skip_reg,
            limit: limit_reg,
        });
        let rewind = self.emit(Op::CtxRewind { cursor, target: 0 });
        let loop_start = self.ops.len() as u32;
        self.emit(Op::CtxData {
            cursor,
            start: row_ctx.window_start,
            count: row_ctx.window_len,
        });
        out(self, &mut row_ctx)?;
        let next = self.emit(Op::CtxNext { cursor, target: 0 });
        self.emit(Op::Goto { target: loop_start });
        let end = self.ops.len() as u32;
        self.patch(rewind, end)?;
        self.patch(next, end)?;
        Ok(())
    }

    fn emit_property_filters(
        &mut self,
        entity_reg: u32,
        props: &[(String, Value)],
        skip_jumps: &mut Vec<u32>,
    ) -> Result<()> {
        for (key, value) in props {
            let column = self.alloc_reg();
            let name = self.const_index(Value::from(key.as_str()));
            self.emit(Op::Property {
                target: entity_reg,
                name,
                dest: column,
            });
            let constant = self.const_reg(value.clone());
            let equal = self.alloc_reg();
            self.emit(Op::Binary {
                op: binary_code::EQ,
                left: column,
                right: constant,
                dest: equal,
            });
            skip_jumps.push(self.emit(Op::IfNot {
                reg: equal,
                target: 0,
            }));
        }
        Ok(())
    }

    /// Copy the given variables into a fresh contiguous window in that order
    /// and return its base, so both MERGE paths collect rows alike.
    fn reorder_window(&mut self, ctx: &Ctx, vars: &[String]) -> Result<u32> {
        let mut sources = Vec::with_capacity(vars.len());
        for var in vars {
            sources.push(*ctx.vars.get(var).ok_or_else(|| undefined(var))?);
        }
        let base = self.next_reg;
        for src in sources {
            let dest = self.alloc_reg();
            self.emit(Op::Copy { dest, src });
        }
        Ok(base)
    }

    /// Compile the property map of a create item.
    fn compile_item_props(&mut self, item: &CreateItem, ctx: &Ctx) -> Result<u32> {
        match item {
            CreateItem::Node {
                props, prop_exprs, ..
            }
            | CreateItem::Edge {
                props, prop_exprs, ..
            } => self.compile_map(props, prop_exprs, ctx),
        }
    }

    fn compile_create_item(
        &mut self,
        item: &CreateItem,
        ctx: &mut Ctx,
        prebuilt_props: Option<u32>,
    ) -> Result<()> {
        match item {
            CreateItem::Node {
                var,
                labels,
                props,
                prop_exprs,
            } => {
                let labels_reg = self.label_list_reg(labels);
                let props_reg = match prebuilt_props {
                    Some(reg) => reg,
                    None => self.compile_map(props, prop_exprs, ctx)?,
                };
                let dest = self.alloc_reg();
                self.emit(Op::CreateNode {
                    labels: labels_reg,
                    props: props_reg,
                    dest,
                });
                ctx.vars.insert(var.clone(), dest);
                Ok(())
            }
            CreateItem::Edge {
                var,
                edge_type,
                src,
                dst,
                props,
                prop_exprs,
            } => {
                let src_reg = self.var_reg(ctx, src)?;
                let dst_reg = self.var_reg(ctx, dst)?;
                let type_reg = self.const_reg(Value::from(edge_type.as_str()));
                let props_reg = match prebuilt_props {
                    Some(reg) => reg,
                    None => self.compile_map(props, prop_exprs, ctx)?,
                };
                let dest = self.alloc_reg();
                self.emit(Op::CreateEdge {
                    edge_type: type_reg,
                    src: src_reg,
                    dst: dst_reg,
                    props: props_reg,
                    dest,
                });
                ctx.vars.insert(var.clone(), dest);
                Ok(())
            }
        }
    }

    fn compile_set_item(&mut self, item: &SetItem, ctx: &Ctx) -> Result<()> {
        match item {
            SetItem::Property {
                variable,
                key,
                value,
            } => {
                let target = self.var_reg(ctx, variable)?;
                let key_reg = self.const_reg(Value::from(key.as_str()));
                let value_reg = self.compile_expr(value, ctx)?;
                self.emit(Op::SetProperty {
                    target,
                    key: key_reg,
                    value: value_reg,
                });
                Ok(())
            }
            SetItem::Replace { variable, value } => {
                let target = self.var_reg(ctx, variable)?;
                let props_reg = self.compile_expr(value, ctx)?;
                self.emit(Op::ReplaceProperties {
                    target,
                    props: props_reg,
                });
                Ok(())
            }
            SetItem::Append { variable, value } => {
                let target = self.var_reg(ctx, variable)?;
                let props_reg = self.compile_expr(value, ctx)?;
                self.emit(Op::MergeProperties {
                    target,
                    props: props_reg,
                });
                Ok(())
            }
            SetItem::Label { variable, labels } => {
                let target = self.var_reg(ctx, variable)?;
                let labels_reg = self.label_list_reg(labels);
                self.emit(Op::SetLabels {
                    target,
                    labels: labels_reg,
                    add: true,
                });
                Ok(())
            }
        }
    }

    fn label_list_reg(&mut self, labels: &[String]) -> u32 {
        let items: Vec<Value> = labels
            .iter()
            .map(|label| Value::from(label.as_str()))
            .collect();
        self.const_reg(Value::List(items.into()))
    }

    fn compile_map(
        &mut self,
        props: &[(String, Value)],
        prop_exprs: &[(String, Expr)],
        ctx: &Ctx,
    ) -> Result<u32> {
        if props.is_empty() && prop_exprs.is_empty() {
            return Ok(self.const_reg(Value::Map(Vec::new().into())));
        }
        let mut pairs = Vec::with_capacity(props.len() + prop_exprs.len());
        for (key, value) in props {
            let reg = self.const_reg(value.clone());
            pairs.push((key.clone(), reg));
        }
        for (key, expr) in prop_exprs {
            let reg = self.compile_expr(expr, ctx)?;
            pairs.push((key.clone(), reg));
        }
        let dest = self.alloc_reg();
        self.emit(Op::BuildMap { dest, pairs });
        Ok(dest)
    }

    fn var_reg(&self, ctx: &Ctx, name: &str) -> Result<u32> {
        ctx.vars.get(name).copied().ok_or_else(|| undefined(name))
    }

    /// Compile `all|any|none|single(var IN list WHERE predicate)` with
    /// three-valued logic: a predicate that is null never decides the result
    /// on its own, but makes it null when the outcome is otherwise undecided.
    fn compile_quantifier(
        &mut self,
        kind: QuantifierKind,
        var: &str,
        list: &Expr,
        predicate: &Expr,
        ctx: &Ctx,
        dest: u32,
    ) -> Result<()> {
        use QuantifierKind::*;
        let list_reg = self.compile_expr(list, ctx)?;
        let cursor = self.alloc_cursor();
        self.emit(Op::UnwindInit {
            cursor,
            list: list_reg,
        });
        let result = self.alloc_reg();
        let saw_null = self.alloc_reg();
        let false_reg = self.const_reg(Value::Bool(false));
        let true_reg = self.const_reg(Value::Bool(true));
        let null_reg = self.null_reg();
        // `all` and `none` start true, `any` false; `single` counts matches.
        let start = match kind {
            All | None => true_reg,
            Any => false_reg,
            Single => self.const_reg(Value::Int(0)),
        };
        self.emit(Op::Copy {
            dest: result,
            src: start,
        });
        self.emit(Op::Copy {
            dest: saw_null,
            src: false_reg,
        });
        let element = self.alloc_reg();
        let loop_start = self.ops.len() as u32;
        let jump_end = self.emit(Op::UnwindNext {
            cursor,
            dest: element,
            target: 0,
        });
        let mut inner = ctx.clone();
        inner.vars.insert(var.to_owned(), element);
        let condition = self.compile_expr(predicate, &inner)?;
        let is_null = self.alloc_reg();
        self.emit(Op::IsNull {
            src: condition,
            dest: is_null,
        });
        let not_null = self.emit(Op::IfNot {
            reg: is_null,
            target: 0,
        });
        // Null predicate: remember it and move on.
        self.emit(Op::Copy {
            dest: saw_null,
            src: true_reg,
        });
        self.emit(Op::Goto { target: loop_start });
        let decided = self.ops.len() as u32;
        self.patch(not_null, decided)?;
        let not_true = self.emit(Op::IfNot {
            reg: condition,
            target: 0,
        });
        // Predicate is true.
        let mut break_jump: Option<u32> = Option::None;
        match kind {
            All => {
                // One satisfied element does not decide `all`.
                self.emit(Op::Goto { target: loop_start });
            }
            None => {
                self.emit(Op::Copy {
                    dest: result,
                    src: false_reg,
                });
                break_jump = Some(self.emit(Op::Goto { target: 0 }));
            }
            Any => {
                self.emit(Op::Copy {
                    dest: result,
                    src: true_reg,
                });
                break_jump = Some(self.emit(Op::Goto { target: 0 }));
            }
            Single => {
                let one = self.const_reg(Value::Int(1));
                let next = self.alloc_reg();
                self.emit(Op::Binary {
                    op: binary_code::ADD,
                    left: result,
                    right: one,
                    dest: next,
                });
                self.emit(Op::Copy {
                    dest: result,
                    src: next,
                });
                self.emit(Op::Goto { target: loop_start });
            }
        }
        // Predicate is false.
        let false_branch = self.ops.len() as u32;
        self.patch(not_true, false_branch)?;
        match kind {
            All => {
                // One unsatisfied element decides `all`.
                self.emit(Op::Copy {
                    dest: result,
                    src: false_reg,
                });
                break_jump = Some(self.emit(Op::Goto { target: 0 }));
            }
            None | Any | Single => {
                self.emit(Op::Goto { target: loop_start });
            }
        }
        let end = self.ops.len() as u32;
        self.patch(jump_end, end)?;
        if let Some(break_jump) = break_jump {
            self.patch(break_jump, end)?;
        }
        match kind {
            All | None => {
                // A false result stands; otherwise a seen null makes it null.
                let no_null = self.emit(Op::IfNot {
                    reg: saw_null,
                    target: 0,
                });
                let settled = self.emit(Op::IfNot {
                    reg: result,
                    target: 0,
                });
                self.emit(Op::Copy {
                    dest: result,
                    src: null_reg,
                });
                let done = self.ops.len() as u32;
                self.patch(no_null, done)?;
                self.patch(settled, done)?;
            }
            Any => {
                // A true result stands; otherwise a seen null makes it null.
                let no_null = self.emit(Op::IfNot {
                    reg: saw_null,
                    target: 0,
                });
                let inverted = self.alloc_reg();
                self.emit(Op::Unary {
                    op: unary_code::NOT,
                    src: result,
                    dest: inverted,
                });
                let settled = self.emit(Op::IfNot {
                    reg: inverted,
                    target: 0,
                });
                self.emit(Op::Copy {
                    dest: result,
                    src: null_reg,
                });
                let done = self.ops.len() as u32;
                self.patch(no_null, done)?;
                self.patch(settled, done)?;
            }
            Single => {
                // `result` counts matches: >1 false, 1 true, 0 false, with
                // any seen null turning the undecided outcomes null.
                let one = self.const_reg(Value::Int(1));
                let more = self.alloc_reg();
                self.emit(Op::Binary {
                    op: binary_code::GT,
                    left: result,
                    right: one,
                    dest: more,
                });
                let at_most_one = self.emit(Op::IfNot {
                    reg: more,
                    target: 0,
                });
                self.emit(Op::Copy {
                    dest: result,
                    src: false_reg,
                });
                let done = self.emit(Op::Goto { target: 0 });
                let check_one = self.ops.len() as u32;
                self.patch(at_most_one, check_one)?;
                let exactly_one = self.alloc_reg();
                self.emit(Op::Binary {
                    op: binary_code::EQ,
                    left: result,
                    right: one,
                    dest: exactly_one,
                });
                let none_matched = self.emit(Op::IfNot {
                    reg: exactly_one,
                    target: 0,
                });
                let no_null = self.emit(Op::IfNot {
                    reg: saw_null,
                    target: 0,
                });
                self.emit(Op::Copy {
                    dest: result,
                    src: null_reg,
                });
                let matched_done = self.emit(Op::Goto { target: 0 });
                let matched = self.ops.len() as u32;
                self.patch(no_null, matched)?;
                self.emit(Op::Copy {
                    dest: result,
                    src: true_reg,
                });
                let matched_true_done = self.emit(Op::Goto { target: 0 });
                let zero = self.ops.len() as u32;
                self.patch(none_matched, zero)?;
                let no_null_zero = self.emit(Op::IfNot {
                    reg: saw_null,
                    target: 0,
                });
                self.emit(Op::Copy {
                    dest: result,
                    src: null_reg,
                });
                let zero_done = self.emit(Op::Goto { target: 0 });
                let zero_false = self.ops.len() as u32;
                self.patch(no_null_zero, zero_false)?;
                self.emit(Op::Copy {
                    dest: result,
                    src: false_reg,
                });
                let single_done = self.ops.len() as u32;
                self.patch(done, single_done)?;
                self.patch(matched_done, single_done)?;
                self.patch(matched_true_done, single_done)?;
                self.patch(zero_done, single_done)?;
            }
        }
        self.emit(Op::Copy { dest, src: result });
        Ok(())
    }

    fn compile_expr(&mut self, expr: &Expr, ctx: &Ctx) -> Result<u32> {
        let reg = self.alloc_reg();
        self.compile_expr_into(expr, ctx, reg)?;
        Ok(reg)
    }

    #[recursive]
    fn compile_expr_into(&mut self, expr: &Expr, ctx: &Ctx, dest: u32) -> Result<()> {
        match expr {
            Expr::ExistsSubquery(_) | Expr::CountSubquery(_) => {
                return Err(Error::internal(
                    "EXISTS and COUNT subqueries are planned before code generation",
                ));
            }
            Expr::Literal(value) => {
                let index = self.constants.len() as u32;
                self.constants.push(value.clone());
                self.emit(Op::Constant { dest, value: index });
            }
            Expr::Parameter(name) => {
                return Err(Error::internal(format!(
                    "unsubstituted parameter `${name}`"
                )));
            }
            Expr::Variable(name) => {
                let src = self.var_reg(ctx, name)?;
                self.emit(Op::Copy { dest, src });
            }
            Expr::Property { base, key } => {
                let base_reg = self.compile_expr(base, ctx)?;
                // Resolve the key at runtime: it may be created by this very
                // statement (`CREATE (n {num: 1}) RETURN n.num`).
                let name = self.const_index(Value::from(key.as_str()));
                self.emit(Op::Property {
                    target: base_reg,
                    name,
                    dest,
                });
            }
            Expr::Subscript { base, index } => {
                let base_reg = self.compile_expr(base, ctx)?;
                let index_reg = self.compile_expr(index, ctx)?;
                self.emit(Op::Subscript {
                    base: base_reg,
                    index: index_reg,
                    dest,
                });
            }
            Expr::ListComprehension {
                var,
                list,
                predicate,
                projection,
            } => {
                let list_reg = self.compile_expr(list, ctx)?;
                let cursor = self.alloc_cursor();
                self.emit(Op::UnwindInit {
                    cursor,
                    list: list_reg,
                });
                let collected = self.alloc_cursor();
                let element = self.alloc_reg();
                let loop_start = self.ops.len() as u32;
                let jump = self.emit(Op::UnwindNext {
                    cursor,
                    dest: element,
                    target: 0,
                });
                let mut inner = ctx.clone();
                inner.vars.insert(var.clone(), element);
                let mut skip = None;
                if let Some(predicate) = predicate {
                    let condition = self.compile_expr(predicate, &inner)?;
                    skip = Some(self.emit(Op::IfNot {
                        reg: condition,
                        target: 0,
                    }));
                }
                let value = match projection {
                    Some(projection) => self.compile_expr(projection, &inner)?,
                    None => element,
                };
                self.emit(Op::ListPush {
                    cursor: collected,
                    value,
                });
                if let Some(skip) = skip {
                    let target = self.ops.len() as u32;
                    self.patch(skip, target)?;
                }
                self.emit(Op::Goto { target: loop_start });
                let end = self.ops.len() as u32;
                self.patch(jump, end)?;
                self.emit(Op::ListFinish {
                    cursor: collected,
                    dest,
                });
            }
            Expr::Quantifier {
                kind,
                var,
                list,
                predicate,
            } => {
                self.compile_quantifier(*kind, var, list, predicate, ctx, dest)?;
            }
            Expr::Reduce {
                accumulator,
                init,
                var,
                list,
                expression,
            } => {
                let acc = self.compile_expr(init, ctx)?;
                let list_reg = self.compile_expr(list, ctx)?;
                let cursor = self.alloc_cursor();
                self.emit(Op::UnwindInit {
                    cursor,
                    list: list_reg,
                });
                let element = self.alloc_reg();
                let loop_start = self.ops.len() as u32;
                let jump = self.emit(Op::UnwindNext {
                    cursor,
                    dest: element,
                    target: 0,
                });
                let mut inner = ctx.clone();
                inner.vars.insert(var.clone(), element);
                inner.vars.insert(accumulator.clone(), acc);
                let value = self.compile_expr(expression, &inner)?;
                self.emit(Op::Copy {
                    dest: acc,
                    src: value,
                });
                self.emit(Op::Goto { target: loop_start });
                let end = self.ops.len() as u32;
                self.patch(jump, end)?;
                self.emit(Op::Copy { dest, src: acc });
            }
            Expr::Slice { base, lower, upper } => {
                let base_reg = self.compile_expr(base, ctx)?;
                let lower_reg = match lower {
                    Some(lower) => self.compile_expr(lower, ctx)?,
                    None => self.null_reg(),
                };
                let upper_reg = match upper {
                    Some(upper) => self.compile_expr(upper, ctx)?,
                    None => self.null_reg(),
                };
                self.emit(Op::Slice {
                    base: base_reg,
                    lower: lower_reg,
                    upper: upper_reg,
                    open_lower: lower.is_none(),
                    open_upper: upper.is_none(),
                    dest,
                });
            }
            Expr::Unary { op, expr } => {
                let src = self.compile_expr(expr, ctx)?;
                self.emit(Op::Unary {
                    op: unary_code(*op),
                    src,
                    dest,
                });
            }
            Expr::Binary { op, left, right } => {
                let left_reg = self.compile_expr(left, ctx)?;
                let right_reg = self.compile_expr(right, ctx)?;
                self.emit(Op::Binary {
                    op: binary_code::encode(*op),
                    left: left_reg,
                    right: right_reg,
                    dest,
                });
            }
            Expr::Function {
                name,
                distinct,
                star,
                args,
            } => {
                if *distinct || *star {
                    return Err(Error::unsupported(
                        "DISTINCT/* function arguments are only valid in aggregations",
                    ));
                }
                let func_code = scalar_function(name)?;
                check_arity(name, func_code, args.len())?;
                let arg_regs: Vec<u32> = args
                    .iter()
                    .map(|arg| self.compile_expr(arg, ctx))
                    .collect::<Result<_>>()?;
                self.emit(Op::Function {
                    func: func_code,
                    args: arg_regs,
                    dest,
                });
            }
            Expr::List(_) | Expr::Map(_) if let Some(value) = constant_value(expr) => {
                // Literal collections become one constant: no per-item
                // registers, which would otherwise widen every row window
                // that follows (an `UNWIND` of a 500-item literal list
                // copied 500 registers per row).
                let index = self.const_index(value);
                self.emit(Op::Constant { dest, value: index });
            }
            Expr::List(items) => {
                let item_regs: Vec<u32> = items
                    .iter()
                    .map(|item| self.compile_expr(item, ctx))
                    .collect::<Result<_>>()?;
                self.emit(Op::BuildList {
                    dest,
                    items: item_regs,
                });
            }
            Expr::Map(entries) => {
                let mut pairs = Vec::with_capacity(entries.len());
                for (key, value) in entries {
                    let reg = self.compile_expr(value, ctx)?;
                    pairs.push((key.clone(), reg));
                }
                // Every value is still evaluated; a repeated key keeps the last.
                let pairs = last_value_per_key(pairs);
                self.emit(Op::BuildMap { dest, pairs });
            }
            Expr::MapProjection {
                base,
                all_properties,
                entries,
            } => {
                let base = self.compile_expr(base, ctx)?;
                let mut pairs = Vec::with_capacity(entries.len());
                for (key, value) in entries {
                    let reg = self.compile_expr(value, ctx)?;
                    pairs.push((key.clone(), reg));
                }
                self.emit(Op::MapProjection {
                    base,
                    all_properties: *all_properties,
                    pairs,
                    dest,
                });
            }
            Expr::Case {
                subject,
                alternatives,
                default,
            } => {
                let subject_reg = match subject {
                    Some(subject) => Some(self.compile_expr(subject, ctx)?),
                    None => None,
                };
                let mut end_jumps = Vec::new();
                for (when, then) in alternatives {
                    let when_reg = self.compile_expr(when, ctx)?;
                    let condition = if let Some(subject_reg) = subject_reg {
                        let reg = self.alloc_reg();
                        self.emit(Op::Binary {
                            op: binary_code::EQ,
                            left: subject_reg,
                            right: when_reg,
                            dest: reg,
                        });
                        reg
                    } else {
                        when_reg
                    };
                    let skip = self.emit(Op::IfNot {
                        reg: condition,
                        target: 0,
                    });
                    self.compile_expr_into(then, ctx, dest)?;
                    end_jumps.push(self.emit(Op::Goto { target: 0 }));
                    let next = self.ops.len() as u32;
                    self.patch(skip, next)?;
                }
                match default {
                    Some(default) => self.compile_expr_into(default, ctx, dest)?,
                    None => {
                        self.emit(Op::Null { dest });
                    }
                }
                let end = self.ops.len() as u32;
                for jump in end_jumps {
                    self.patch(jump, end)?;
                }
            }
            Expr::TypeCheck { expr, negated, ty } => {
                let src = self.compile_expr(expr, ctx)?;
                self.emit(Op::TypeCheck {
                    src,
                    dest,
                    negated: *negated,
                    ty: ty.clone(),
                });
            }
            Expr::IsNull { expr, negated } => {
                let src = self.compile_expr(expr, ctx)?;
                let test = self.alloc_reg();
                self.emit(Op::IsNull { src, dest: test });
                if *negated {
                    self.emit(Op::Unary {
                        op: unary_code::NOT,
                        src: test,
                        dest,
                    });
                } else {
                    self.emit(Op::Copy { dest, src: test });
                }
            }
            Expr::Pattern(_) | Expr::PatternComprehension { .. } => {
                return Err(Error::syntax(
                    "pattern expressions are only allowed in predicates",
                ));
            }
            Expr::LabelCheck { expr, labels } => {
                let node_reg = self.compile_expr(expr, ctx)?;
                let mut checks = Vec::new();
                for label in labels {
                    let label_reg = self.const_index(Value::from(label.as_str()));
                    let check = self.alloc_reg();
                    self.emit(Op::HasLabel {
                        node: node_reg,
                        label: label_reg,
                        dest: check,
                    });
                    checks.push(check);
                }
                let mut current = checks[0];
                for check in &checks[1..] {
                    let combined = self.alloc_reg();
                    self.emit(Op::Binary {
                        op: binary_code::AND,
                        left: current,
                        right: *check,
                        dest: combined,
                    });
                    current = combined;
                }
                self.emit(Op::Copy { dest, src: current });
            }
        }
        Ok(())
    }
}

fn undefined(name: &str) -> Error {
    Error::new(
        crate::error::ErrorCode::NotFound,
        format!("variable `{name}` is not defined"),
    )
}

fn scalar_function(name: &str) -> Result<u8> {
    func::lookup(name).ok_or_else(|| {
        Error::syntax(format!(
            "UnknownFunction: `{}` is not a known function{}",
            name.to_ascii_lowercase(),
            crate::error::did_you_mean(name, func::FUNCTIONS.iter().map(|(name, _)| *name)),
        ))
    })
}

/// Reject a call to `name` with an argument count it does not accept.
fn check_arity(name: &str, func_code: u8, count: usize) -> Result<()> {
    let (minimum, maximum) = func::arity(func_code);
    if count < minimum {
        return Err(Error::syntax(format!(
            "Insufficient parameters for function '{name}'"
        )));
    }
    if maximum.is_some_and(|maximum| count > maximum) {
        return Err(Error::syntax(format!(
            "Too many parameters for function '{name}'"
        )));
    }
    Ok(())
}

/// The value of a literal, or of a list or map built only from literals,
/// exactly as `BuildList`/`BuildMap` would build it at runtime.
#[recursive]
/// The arguments of `expr` when it is a plain `range()` call with a valid
/// argument count.
fn range_call(expr: &Expr) -> Option<&[Expr]> {
    match expr {
        Expr::Function {
            name,
            distinct: false,
            star: false,
            args,
        } if (2..=3).contains(&args.len()) && func::lookup(name) == Some(func::RANGE) => Some(args),
        _ => None,
    }
}

/// Whether `plan` computes its rows without reading the graph: it only
/// unwinds, projects, filters and reads CSV over expressions that touch no
/// pattern, subquery or stored entity.
fn graph_free(plan: &Plan) -> bool {
    match plan {
        Plan::Empty | Plan::EmptyResult => true,
        Plan::Unwind { input, expr, .. } => graph_free(input) && pure_expr(expr),
        Plan::Project { input, items } => {
            graph_free(input) && items.iter().all(|(expr, _)| pure_expr(expr))
        }
        Plan::Filter { input, predicate } => graph_free(input) && pure_expr(predicate),
        Plan::LoadCsv { input, source, .. } => graph_free(input) && pure_expr(source),
        _ => false,
    }
}

/// Whether evaluating `expr` cannot read the graph. Without a stored entity
/// in scope (parameters arrive substituted as literals), property access
/// and functions only ever see plain values.
fn pure_expr(expr: &Expr) -> bool {
    match expr {
        Expr::Pattern(_)
        | Expr::PatternComprehension { .. }
        | Expr::ExistsSubquery(_)
        | Expr::CountSubquery(_)
        | Expr::Parameter(_) => false,
        Expr::Literal(value) => !holds_entity(value),
        _ => {
            let mut pure = true;
            crate::planner::for_each_child(expr, &mut |child| pure &= pure_expr(child));
            pure
        }
    }
}

/// Whether `value` is or contains a node or relationship.
fn holds_entity(value: &Value) -> bool {
    match value {
        Value::Node(_) | Value::Edge(_) => true,
        Value::List(items) => items.iter().any(holds_entity),
        Value::Map(entries) => entries.iter().any(|(_, value)| holds_entity(value)),
        _ => false,
    }
}

fn constant_value(expr: &Expr) -> Option<Value> {
    match expr {
        Expr::Literal(value) => Some(value.clone()),
        Expr::List(items) => items
            .iter()
            .map(constant_value)
            .collect::<Option<Vec<Value>>>()
            .map(|values| Value::List(values.into())),
        Expr::Map(entries) => entries
            .iter()
            .map(|(key, value)| {
                Some((
                    std::sync::Arc::<str>::from(key.as_str()),
                    constant_value(value)?,
                ))
            })
            .collect::<Option<Vec<_>>>()
            .map(|entries| Value::Map(last_value_per_key(entries).into())),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::sync::Arc;

    use super::*;
    use crate::engine::Database;
    use crate::planner::plan::AggFn;
    use crate::planner::plan_query;
    use crate::vfs::mem::MemVfs;

    fn test_db() -> Database {
        Database::create(Arc::new(MemVfs::new()), Path::new("codegen.db"), 4096).expect("create db")
    }

    fn compile_source(db: &mut Database, source: &str) -> Program {
        let query = crate::cypher::parse(source).expect("parse");
        let prepared = plan_query(db, &query, &std::collections::HashMap::new()).expect("plan");
        compile(&prepared).expect("compile")
    }

    fn has_op(program: &Program, pred: impl Fn(&Op) -> bool) -> bool {
        program.ops.iter().any(pred)
    }

    #[test]
    fn scan_projects_binds_rows_and_halts() {
        let mut db = test_db();
        let program = compile_source(&mut db, "MATCH (n) RETURN n");
        assert!(has_op(&program, |op| matches!(
            op,
            Op::OpenNodeScan { labels, .. } if labels.is_empty()
        )));
        assert!(has_op(&program, |op| matches!(op, Op::Rewind { .. })));
        assert!(has_op(&program, |op| matches!(op, Op::Next { .. })));
        assert!(has_op(&program, |op| matches!(op, Op::Bind { .. })));
        assert!(has_op(&program, |op| matches!(op, Op::ResultRow { .. })));
        assert_eq!(program.ops.last(), Some(&Op::Halt));
        assert_eq!(program.columns, vec!["n".to_owned()]);
        assert!(!program.mutating);
    }

    #[test]
    fn return_literals_compile_to_constants() {
        let mut db = test_db();
        let program = compile_source(&mut db, "RETURN 1 AS x");
        assert_eq!(
            program.ops,
            vec![
                Op::Constant { dest: 0, value: 0 },
                Op::Copy { dest: 1, src: 0 },
                Op::ResultRow { start: 1, count: 1 },
                Op::Halt,
            ]
        );
        assert_eq!(program.constants, vec![Value::Int(1)]);
        assert_eq!(program.columns, vec!["x".to_owned()]);
    }

    #[test]
    fn label_scan_carries_the_label_name_constant() {
        let mut db = test_db();
        db.write(|db| db.ensure_label("Person")).expect("label");
        let program = compile_source(&mut db, "MATCH (n:Person) RETURN n");
        let label = program
            .ops
            .iter()
            .find_map(|op| match op {
                Op::OpenNodeScan { labels, .. } => labels
                    .first()
                    .map(|reg| program.constants[*reg as usize].clone()),
                _ => None,
            })
            .expect("labeled scan");
        assert_eq!(label, Value::from("Person"));
    }

    #[test]
    fn literal_index_lookup_compiles_to_index_scan() {
        let mut db = test_db();
        let index = db
            .write(|db| db.create_node_index("name", Some("Person"), false))
            .expect("index");
        let program = compile_source(&mut db, "MATCH (n:Person {name: 'alice'}) RETURN n");
        assert!(has_op(&program, |op| matches!(
            op,
            Op::OpenIndexScan { index: id, .. } if *id == index
        )));
        assert!(!has_op(&program, |op| matches!(
            op,
            Op::OpenNodeScan { .. }
        )));
        assert!(program.constants.contains(&Value::from("alice")));
    }

    #[test]
    fn expansion_compiles_to_open_and_bind_expand() {
        let mut db = test_db();
        let edge_type = db
            .write(|db| {
                db.ensure_label("A")?;
                db.ensure_edge_type("T")
            })
            .expect("schema");
        let program = compile_source(&mut db, "MATCH (a:A)-[r:T]->(b) RETURN r");
        assert!(has_op(&program, |op| matches!(
            op,
            Op::OpenExpand { types, .. } if types == &[edge_type]
        )));
        assert!(has_op(&program, |op| matches!(op, Op::BindExpand { .. })));
    }

    #[test]
    fn variable_length_expansion_compiles_to_cursor_ops() {
        let mut db = test_db();
        db.write(|db| db.ensure_label("A")).expect("label");
        let program = compile_source(&mut db, "MATCH (a:A)-[r*1..2]->(b) RETURN r");
        assert!(has_op(&program, |op| matches!(
            op,
            Op::VarExpandOpen { .. }
        )));
        assert!(has_op(&program, |op| matches!(
            op,
            Op::VarExpandNext { .. }
        )));
    }

    #[test]
    fn sorting_and_limits_compile_to_row_cursors() {
        let mut db = test_db();
        let program = compile_source(&mut db, "MATCH (n) RETURN n ORDER BY n SKIP 1 LIMIT 2");
        assert!(has_op(&program, |op| matches!(op, Op::SortRows { .. })));
        assert!(has_op(&program, |op| matches!(op, Op::TruncateRows { .. })));
    }

    #[test]
    fn aggregations_carry_their_function_specs() {
        let mut db = test_db();
        let program = compile_source(&mut db, "MATCH (n) RETURN count(*) AS c, sum(n.age) AS s");
        let aggregate = program
            .ops
            .iter()
            .find_map(|op| match op {
                Op::AggregateStep { aggs, .. } => Some(aggs),
                _ => None,
            })
            .expect("AggregateStep");
        assert_eq!(aggregate.len(), 2);
        assert_eq!(aggregate[0].func, AggFn::Count);
        assert_eq!(aggregate[1].func, AggFn::Sum);
    }

    #[test]
    fn literal_collections_compile_to_one_constant() {
        let mut db = test_db();
        let program = compile_source(&mut db, "UNWIND [1, [2, 'x'], {a: 3}] AS v RETURN v");
        assert!(!has_op(&program, |op| matches!(op, Op::BuildList { .. })));
        assert!(!has_op(&program, |op| matches!(op, Op::BuildMap { .. })));
        let dynamic = compile_source(&mut db, "UNWIND [1, 2] AS v RETURN [v, 1] AS l");
        assert!(has_op(&dynamic, |op| matches!(op, Op::BuildList { .. })));
    }

    #[test]
    fn optional_match_streams_through_one_subroutine() {
        let mut db = test_db();
        db.write(|db| db.ensure_edge_type("K")).expect("schema");
        let program = compile_source(
            &mut db,
            "MATCH (n) OPTIONAL MATCH (n)-[:K]->(m) RETURN n, m",
        );
        assert!(!has_op(&program, |op| matches!(op, Op::CollectOpen { .. })));
        let calls = program
            .ops
            .iter()
            .filter(|op| matches!(op, Op::Gosub { .. }))
            .count();
        assert_eq!(calls, 2, "a matched call and a null-extended call");
        let results = program
            .ops
            .iter()
            .filter(|op| matches!(op, Op::ResultRow { .. }))
            .count();
        assert_eq!(results, 1, "the downstream code is emitted once");
    }

    #[test]
    fn order_by_with_limit_compiles_to_a_bounded_sort() {
        let mut db = test_db();
        let bounded = compile_source(&mut db, "MATCH (n) RETURN n ORDER BY id(n) SKIP 2 LIMIT 3");
        assert!(has_op(&bounded, |op| matches!(
            op,
            Op::TopKOpen { skip: Some(_), .. }
        )));
        assert!(has_op(&bounded, |op| matches!(op, Op::TopKRow { .. })));
        let unbounded = compile_source(&mut db, "MATCH (n) RETURN n ORDER BY id(n)");
        assert!(!has_op(&unbounded, |op| matches!(op, Op::TopKOpen { .. })));
    }

    #[test]
    fn distinct_compiles_to_dedup_rows() {
        let mut db = test_db();
        let program = compile_source(&mut db, "MATCH (n) RETURN DISTINCT n");
        assert!(has_op(&program, |op| matches!(op, Op::DedupRows { .. })));
    }

    #[test]
    fn pattern_comprehension_uses_a_collect_cursor() {
        let mut db = test_db();
        db.write(|db| {
            db.ensure_label("Person")?;
            db.ensure_edge_type("K")
        })
        .expect("schema");
        let program = compile_source(&mut db, "MATCH (n:Person) RETURN [(n)-[:K]->(m) | m] AS ms");
        assert!(has_op(&program, |op| matches!(op, Op::CollectOpen { .. })));
        assert!(has_op(&program, |op| matches!(op, Op::CollectRow { .. })));
    }

    #[test]
    fn terminal_writes_over_graph_free_input_stream_without_collecting() {
        let mut db = test_db();
        for source in [
            "UNWIND [1, 2] AS i CREATE (:A {i: i})",
            "UNWIND range(1, 3) AS i WITH i * 2 AS j WHERE j > 2 CREATE (:A {j: j})",
            "UNWIND [{name: 'x'}] AS row CREATE (:A {name: row.name})",
        ] {
            let program = compile_source(&mut db, source);
            assert!(
                !has_op(&program, |op| matches!(op, Op::CollectOpen { .. })),
                "{source}"
            );
        }
        let lazy = compile_source(&mut db, "UNWIND range(1, 3) AS i CREATE (:A)");
        assert!(has_op(&lazy, |op| matches!(op, Op::UnwindRange { .. })));
        assert!(!has_op(&lazy, |op| matches!(op, Op::UnwindInit { .. })));
    }

    #[test]
    fn writes_that_could_observe_each_other_stay_eager() {
        let mut db = test_db();
        db.write(|db| db.ensure_label("A")).expect("schema");
        let terminal_match = compile_source(&mut db, "MATCH (n:A) CREATE (:A)");
        assert!(has_op(&terminal_match, |op| matches!(
            op,
            Op::CollectOpen { .. }
        )));
        assert!(
            !has_op(&terminal_match, |op| matches!(op, Op::CtxStore { .. })),
            "a terminal write does not store rows back"
        );
        for source in [
            "UNWIND [1, 2] AS i CREATE (n:A) RETURN n",
            "UNWIND [1, 2] AS i CREATE (:A) WITH i MATCH (m:A) RETURN i, count(m)",
            "UNWIND [1, 2] AS i WITH i, exists { MATCH (:A) } AS seen CREATE (:A {seen: seen})",
        ] {
            let program = compile_source(&mut db, source);
            assert!(
                has_op(&program, |op| matches!(op, Op::CollectOpen { .. })),
                "{source}"
            );
        }
        let unwound_node = Plan::Unwind {
            input: Box::new(Plan::Empty),
            expr: Expr::Literal(Value::List(vec![Value::Node(1)].into())),
            alias: "n".to_owned(),
        };
        assert!(!graph_free(&unwound_node), "a literal node can be read");
    }

    #[test]
    fn create_compiles_to_mutation_ops() {
        let mut db = test_db();
        let program = compile_source(&mut db, "CREATE (:A {name: 'x'})");
        assert!(has_op(&program, |op| matches!(op, Op::CreateNode { .. })));
        assert!(program.mutating);
    }

    #[test]
    fn merge_compiles_match_and_create_branches() {
        let mut db = test_db();
        let program = compile_source(&mut db, "MERGE (n:Person {name: 'x'})");
        assert!(has_op(&program, |op| matches!(
            op,
            Op::CheckMergeProps { .. }
        )));
        assert!(has_op(&program, |op| matches!(op, Op::CreateNode { .. })));
        assert!(program.mutating);
    }

    #[test]
    fn delete_compiles_to_delete_any() {
        let mut db = test_db();
        let program = compile_source(&mut db, "MATCH (n) DELETE n");
        assert!(has_op(&program, |op| matches!(op, Op::DeleteAny { .. })));
    }
}
