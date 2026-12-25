use std::collections::BTreeMap;

use crate::catalog::{SortOrder, TableMeta};
use crate::planner::physical::{IndexRangeBound, PhysicalPlan};
use crate::sql::ast::JoinKind;
use crate::sql::binder::BoundExpr;
use crate::types::{PageId, Value};
use crate::vdbe::opcode::Opcode;

/// Compiled VDBE program ready for `Vm::step()` / `Vm::run()` AND `EXPLAIN`.
#[derive(Debug, Clone)]
pub struct CompiledProgram {
    pub columns: Vec<String>,
    pub ops: Vec<Opcode>,
    pub num_registers: usize,
    /// Snapshot schema for each table root opened by this program, so physical
    /// short records can be interpreted safely without consulting another epoch.
    pub table_schemas: BTreeMap<PageId, TableMeta>,
}

/// Compile a `PhysicalPlan` into an executable linear VDBE bytecode program (`Vec<Opcode>`).
pub fn compile_plan_to_bytecode(plan: &PhysicalPlan, scope_count: usize) -> CompiledProgram {
    let mut c = Compiler {
        ops: Vec::new(),
        table_schemas: BTreeMap::new(),
        next_reg: 1,
        next_cursor: 0,
        next_sorter: 0,
        next_distinct: 0,
        next_agg_buf: 0,
        columns: Vec::new(),
        scope_cursors: vec![None; scope_count],
        limit_halt_patches: Vec::new(),
    };

    c.emit(Opcode::Init { jump_to: 1 });
    c.emit(Opcode::Transaction { write: false });
    c.compile_root(plan);
    c.emit(Opcode::Halt);

    CompiledProgram {
        columns: c.columns,
        ops: c.ops,
        num_registers: c.next_reg,
        table_schemas: c.table_schemas,
    }
}

struct Compiler {
    ops: Vec<Opcode>,
    table_schemas: BTreeMap<PageId, TableMeta>,
    next_reg: usize,
    next_cursor: usize,
    next_sorter: usize,
    next_distinct: usize,
    next_agg_buf: usize,
    columns: Vec<String>,
    scope_cursors: Vec<Option<usize>>,
    limit_halt_patches: Vec<(usize, usize, i64, Option<i64>, usize)>,
}

impl Compiler {
    fn emit(&mut self, op: Opcode) -> usize {
        let addr = self.ops.len();
        self.ops.push(op);
        addr
    }

    fn emit_open_read_table(&mut self, cursor: usize, table: &TableMeta) {
        self.table_schemas.insert(table.root_page, table.clone());
        self.emit(Opcode::OpenReadTable {
            cursor,
            root_page: table.root_page,
        });
    }

    fn alloc_reg(&mut self) -> usize {
        let r = self.next_reg;
        self.next_reg += 1;
        r
    }

    fn alloc_regs(&mut self, count: usize) -> usize {
        let start = self.next_reg;
        self.next_reg += count;
        start
    }

    fn alloc_cursor(&mut self) -> usize {
        let cur = self.next_cursor;
        self.next_cursor += 1;
        cur
    }

    fn compile_root(&mut self, plan: &PhysicalPlan) {
        // Unwrap outer Limit / Offset, Sort, Distinct modifiers so we emit clean linear bytecode.
        let mut cur = plan;
        let mut limit_cfg: Option<(Option<i64>, Option<i64>)> = None;
        let mut sort_cfg: Option<Vec<(BoundExpr, SortOrder)>> = None;
        let mut distinct = false;

        loop {
            match cur {
                PhysicalPlan::Limit {
                    input,
                    limit,
                    offset,
                } => {
                    limit_cfg = Some((*limit, *offset));
                    cur = input;
                }
                PhysicalPlan::Sort { input, order_by } => {
                    sort_cfg = Some(order_by.clone());
                    cur = input;
                }
                PhysicalPlan::Distinct { input } => {
                    distinct = true;
                    cur = input;
                }
                _ => break,
            }
        }

        // Binding has already validated all expressions and resolved the output
        // columns. A zero LIMIT is an empty query, even when the planned input
        // would read pages or evaluate an overflowing aggregate. Emit metadata
        // only; the enclosing compiler emits Halt without opening any cursors.
        if matches!(limit_cfg, Some((Some(0), _))) {
            if let PhysicalPlan::SortGroupAggregate { projection, .. }
            | PhysicalPlan::Project { projection, .. } = cur
            {
                self.columns = projection.iter().map(|(n, _)| n.clone()).collect();
            }
            return;
        }

        // Case A: Aggregate query (`SortGroupAggregate` optionally wrapped by Sort / Distinct / Limit)
        if let PhysicalPlan::SortGroupAggregate {
            input,
            group_by,
            having,
            projection,
        } = cur
        {
            self.columns = projection.iter().map(|(n, _)| n.clone()).collect();
            let buf_id = self.next_agg_buf;
            self.next_agg_buf += 1;
            self.emit(Opcode::AggBufOpen { buf_id });

            self.compile_row_producer(input, &|this| {
                let snap_cursors = this.scope_cursors.clone();
                this.emit(Opcode::AggBufPush {
                    buf_id,
                    scope_cursors: snap_cursors,
                });
            });

            let proj_exprs: Vec<BoundExpr> = projection.iter().map(|(_, e)| e.clone()).collect();
            let (order_exprs, orders): (Vec<BoundExpr>, Vec<SortOrder>) = match sort_cfg {
                Some(ref ob) => (
                    ob.iter().map(|(e, _)| e.clone()).collect(),
                    ob.iter().map(|(_, o)| *o).collect(),
                ),
                None => (Vec::new(), Vec::new()),
            };
            self.emit(Opcode::AggBufEval {
                buf_id,
                group_by: group_by.clone(),
                having: having.clone(),
                projection: proj_exprs,
                order_by: order_exprs,
                orders,
            });

            let out_count = projection.len();
            let out_start = self.alloc_regs(out_count.max(1));
            let distinct_id = if distinct {
                let id = self.next_distinct;
                self.next_distinct += 1;
                self.emit(Opcode::DistinctOpen { set_id: id });
                Some(id)
            } else {
                None
            };
            let limit_counter = limit_cfg.map(|_| {
                let r = self.alloc_reg();
                self.emit(Opcode::LoadConst {
                    dest_reg: r,
                    value: Value::Integer(0),
                });
                r
            });

            let loop_start = self.ops.len();
            let next_addr = self.emit(Opcode::AggBufNext {
                buf_id,
                out_start,
                count: out_count,
                jump_if_done: 0,
            });
            if let Some(did) = distinct_id {
                self.emit(Opcode::DistinctSkipIfSeen {
                    set_id: did,
                    start_reg: out_start,
                    count: out_count,
                    jump_if_dup: loop_start,
                });
            }
            let mut limit_patch = None;
            if let (Some((lim, off)), Some(creg)) = (limit_cfg, limit_counter) {
                let laddr = self.emit(Opcode::LimitCheck {
                    counter_reg: creg,
                    offset: off.unwrap_or(0),
                    limit: lim,
                    jump_skip: loop_start,
                    jump_halt: 0,
                });
                limit_patch = Some((laddr, creg, off.unwrap_or(0), lim));
            }
            self.emit(Opcode::ResultRow {
                start_reg: out_start,
                count: out_count,
            });
            self.emit(Opcode::Goto { target: loop_start });
            let done_addr = self.ops.len();
            self.ops[next_addr] = Opcode::AggBufNext {
                buf_id,
                out_start,
                count: out_count,
                jump_if_done: done_addr,
            };
            if let Some((laddr, creg, off, lim)) = limit_patch {
                self.ops[laddr] = Opcode::LimitCheck {
                    counter_reg: creg,
                    offset: off,
                    limit: lim,
                    jump_skip: loop_start,
                    jump_halt: done_addr,
                };
            }
            return;
        }

        // Case B: Regular Project (with optional Sort, Distinct, Limit)
        let (src_plan, projection) = match cur {
            PhysicalPlan::Project { input, projection } => (input.as_ref(), projection.as_slice()),
            other => (other, &[][..]),
        };
        self.columns = projection.iter().map(|(n, _)| n.clone()).collect();
        let out_count = projection.len();
        let out_start = self.alloc_regs(out_count.max(1));

        let distinct_id = if distinct {
            let id = self.next_distinct;
            self.next_distinct += 1;
            self.emit(Opcode::DistinctOpen { set_id: id });
            Some(id)
        } else {
            None
        };

        if let Some(ref ob) = sort_cfg {
            // Materialize `(sort_keys, projected_row)` into `EphemeralSorter`, then sort & emit!
            let sorter = self.next_sorter;
            self.next_sorter += 1;
            let orders: Vec<SortOrder> = ob.iter().map(|(_, o)| *o).collect();
            let key_count = ob.len();
            let key_start = self.alloc_regs(key_count.max(1));
            self.emit(Opcode::SorterOpen { sorter, orders });

            self.compile_row_producer(src_plan, &|this| {
                let snap_cursors = this.scope_cursors.clone();
                for (i, (_, expr)) in projection.iter().enumerate() {
                    this.emit(Opcode::EvalExpr {
                        expr: expr.clone(),
                        scope_cursors: snap_cursors.clone(),
                        dest_reg: out_start + i,
                    });
                }
                let mut skip_patch = None;
                if let Some(did) = distinct_id {
                    let addr = this.emit(Opcode::DistinctSkipIfSeen {
                        set_id: did,
                        start_reg: out_start,
                        count: out_count,
                        jump_if_dup: 0,
                    });
                    skip_patch = Some((addr, did));
                }
                for (i, (expr, _)) in ob.iter().enumerate() {
                    this.emit(Opcode::EvalExpr {
                        expr: expr.clone(),
                        scope_cursors: snap_cursors.clone(),
                        dest_reg: key_start + i,
                    });
                }
                this.emit(Opcode::SorterInsert {
                    sorter,
                    key_start,
                    key_count,
                    val_start: out_start,
                    val_count: out_count,
                });
                if let Some((addr, did)) = skip_patch {
                    let after = this.ops.len();
                    this.ops[addr] = Opcode::DistinctSkipIfSeen {
                        set_id: did,
                        start_reg: out_start,
                        count: out_count,
                        jump_if_dup: after,
                    };
                }
            });

            let limit_counter = limit_cfg.map(|_| {
                let r = self.alloc_reg();
                self.emit(Opcode::LoadConst {
                    dest_reg: r,
                    value: Value::Integer(0),
                });
                r
            });

            let sort_addr = self.emit(Opcode::SorterSort {
                sorter,
                jump_if_empty: 0,
            });
            let emit_loop = self.ops.len();
            self.emit(Opcode::SorterData {
                sorter,
                val_start: out_start,
                val_count: out_count,
            });
            let mut limit_patch = None;
            if let (Some((lim, off)), Some(creg)) = (limit_cfg, limit_counter) {
                let laddr = self.emit(Opcode::LimitCheck {
                    counter_reg: creg,
                    offset: off.unwrap_or(0),
                    limit: lim,
                    jump_skip: 0,
                    jump_halt: 0,
                });
                limit_patch = Some((laddr, creg, off.unwrap_or(0), lim));
            }
            self.emit(Opcode::ResultRow {
                start_reg: out_start,
                count: out_count,
            });
            let next_addr = self.emit(Opcode::SorterNext {
                sorter,
                jump_to: emit_loop,
            });
            let done_addr = self.ops.len();
            self.ops[sort_addr] = Opcode::SorterSort {
                sorter,
                jump_if_empty: done_addr,
            };
            if let Some((laddr, creg, off, lim)) = limit_patch {
                self.ops[laddr] = Opcode::LimitCheck {
                    counter_reg: creg,
                    offset: off,
                    limit: lim,
                    jump_skip: next_addr,
                    jump_halt: done_addr,
                };
            }
        } else {
            // Streaming execution directly from cursors -> ResultRow (zero intermediate buffering!).
            let limit_counter = limit_cfg.map(|_| {
                let r = self.alloc_reg();
                self.emit(Opcode::LoadConst {
                    dest_reg: r,
                    value: Value::Integer(0),
                });
                r
            });
            self.limit_halt_patches.clear();
            self.compile_row_producer(src_plan, &|this| {
                // For a plain stream, OFFSET skips candidate rows without
                // evaluating their result expressions. DISTINCT, however,
                // must see the projection before counting unique rows.
                let mut lim_idx = None;
                if distinct_id.is_none()
                    && let (Some((lim, off)), Some(creg)) = (limit_cfg, limit_counter)
                {
                    let laddr = this.emit(Opcode::LimitCheck {
                        counter_reg: creg,
                        offset: off.unwrap_or(0),
                        limit: lim,
                        jump_skip: 0,
                        jump_halt: 0,
                    });
                    lim_idx = Some((laddr, creg, off.unwrap_or(0), lim));
                }
                let snap_cursors = this.scope_cursors.clone();
                for (i, (_, expr)) in projection.iter().enumerate() {
                    this.emit(Opcode::EvalExpr {
                        expr: expr.clone(),
                        scope_cursors: snap_cursors.clone(),
                        dest_reg: out_start + i,
                    });
                }
                let mut skip_patch = None;
                if let Some(did) = distinct_id {
                    let addr = this.emit(Opcode::DistinctSkipIfSeen {
                        set_id: did,
                        start_reg: out_start,
                        count: out_count,
                        jump_if_dup: 0,
                    });
                    skip_patch = Some((addr, did));
                }
                if distinct_id.is_some()
                    && let (Some((lim, off)), Some(creg)) = (limit_cfg, limit_counter)
                {
                    let laddr = this.emit(Opcode::LimitCheck {
                        counter_reg: creg,
                        offset: off.unwrap_or(0),
                        limit: lim,
                        jump_skip: 0,
                        jump_halt: 0,
                    });
                    lim_idx = Some((laddr, creg, off.unwrap_or(0), lim));
                }
                this.emit(Opcode::ResultRow {
                    start_reg: out_start,
                    count: out_count,
                });
                let after = this.ops.len();
                if let Some((addr, did)) = skip_patch {
                    this.ops[addr] = Opcode::DistinctSkipIfSeen {
                        set_id: did,
                        start_reg: out_start,
                        count: out_count,
                        jump_if_dup: after,
                    };
                }
                if let Some((laddr, creg, off, lim)) = lim_idx {
                    this.limit_halt_patches.push((laddr, creg, off, lim, after));
                }
            });
            let done_addr = self.ops.len();
            let patches = std::mem::take(&mut self.limit_halt_patches);
            for (laddr, creg, off, lim, skip_to) in patches {
                self.ops[laddr] = Opcode::LimitCheck {
                    counter_reg: creg,
                    offset: off,
                    limit: lim,
                    jump_skip: skip_to,
                    jump_halt: done_addr,
                };
            }
        }
    }

    fn compile_row_producer(&mut self, plan: &PhysicalPlan, on_row: &dyn Fn(&mut Self)) {
        match plan {
            PhysicalPlan::EmptyRow => {
                on_row(self);
            }
            PhysicalPlan::TableScan {
                scope_idx, table, ..
            } => {
                let cur = self.alloc_cursor();
                self.scope_cursors[*scope_idx] = Some(cur);
                self.emit_open_read_table(cur, table);
                let rewind_addr = self.emit(Opcode::Rewind {
                    cursor: cur,
                    jump_if_empty: 0,
                });
                let body_start = self.ops.len();
                on_row(self);
                self.emit(Opcode::Next {
                    cursor: cur,
                    jump_to: body_start,
                });
                let close_addr = self.emit(Opcode::Close { cursor: cur });
                self.ops[rewind_addr] = Opcode::Rewind {
                    cursor: cur,
                    jump_if_empty: close_addr,
                };
            }
            PhysicalPlan::RowidSeek {
                scope_idx,
                table,
                target_rowid,
                ..
            } => {
                let cur = self.alloc_cursor();
                self.scope_cursors[*scope_idx] = Some(cur);
                let r_key = self.alloc_reg();
                self.emit_open_read_table(cur, table);
                self.emit(Opcode::LoadConst {
                    dest_reg: r_key,
                    value: target_rowid.clone(),
                });
                let seek_addr = self.emit(Opcode::SeekRowid {
                    cursor: cur,
                    rowid_reg: r_key,
                    jump_if_missing: 0,
                });
                on_row(self);
                let close_addr = self.emit(Opcode::Close { cursor: cur });
                self.ops[seek_addr] = Opcode::SeekRowid {
                    cursor: cur,
                    rowid_reg: r_key,
                    jump_if_missing: close_addr,
                };
            }
            PhysicalPlan::IndexScan {
                scope_idx,
                table,
                index,
                bound,
                ..
            } => {
                let idx_cur = self.alloc_cursor();
                let tbl_cur = self.alloc_cursor();
                self.scope_cursors[*scope_idx] = Some(tbl_cur);
                let orders: Vec<SortOrder> = index.columns.iter().map(|c| c.order).collect();
                self.emit(Opcode::OpenReadIndex {
                    cursor: idx_cur,
                    root_page: index.root_page,
                    orders,
                });
                self.emit_open_read_table(tbl_cur, table);

                let key_reg = self.alloc_reg();
                let cur_col_reg = self.alloc_reg();
                let rid_reg = self.alloc_reg();

                let seek_addr = match bound {
                    IndexRangeBound::Eq(v) => {
                        self.emit(Opcode::LoadConst {
                            dest_reg: key_reg,
                            value: v.clone(),
                        });
                        self.emit(Opcode::IdxSeek {
                            cursor: idx_cur,
                            key_reg,
                            inclusive: true,
                            jump_if_missing: 0,
                        })
                    }
                    IndexRangeBound::Range {
                        low: Some((v, inc)),
                        ..
                    } => {
                        self.emit(Opcode::LoadConst {
                            dest_reg: key_reg,
                            value: v.clone(),
                        });
                        self.emit(Opcode::IdxSeek {
                            cursor: idx_cur,
                            key_reg,
                            inclusive: *inc,
                            jump_if_missing: 0,
                        })
                    }
                    IndexRangeBound::Range { low: None, .. } => self.emit(Opcode::IdxRewind {
                        cursor: idx_cur,
                        jump_if_empty: 0,
                    }),
                };

                let loop_start = self.ops.len();
                self.emit(Opcode::IdxKeyCol {
                    cursor: idx_cur,
                    col_idx: 0,
                    dest_reg: cur_col_reg,
                });
                let upper_check = match bound {
                    IndexRangeBound::Eq(v) => Some(self.emit(Opcode::IfKeyPastUpper {
                        reg: cur_col_reg,
                        upper: v.clone(),
                        inclusive: true,
                        target: 0,
                    })),
                    IndexRangeBound::Range {
                        high: Some((v, inc)),
                        ..
                    } => Some(self.emit(Opcode::IfKeyPastUpper {
                        reg: cur_col_reg,
                        upper: v.clone(),
                        inclusive: *inc,
                        target: 0,
                    })),
                    IndexRangeBound::Range { high: None, .. } => None,
                };
                self.emit(Opcode::IdxRowid {
                    cursor: idx_cur,
                    dest_reg: rid_reg,
                });
                let tbl_seek = self.emit(Opcode::SeekRowid {
                    cursor: tbl_cur,
                    rowid_reg: rid_reg,
                    jump_if_missing: 0,
                });
                on_row(self);
                let next_addr = self.emit(Opcode::IdxNext {
                    cursor: idx_cur,
                    jump_to: loop_start,
                });
                let close_addr = self.emit(Opcode::Close { cursor: idx_cur });
                self.emit(Opcode::Close { cursor: tbl_cur });

                // Patch jumps
                match &mut self.ops[seek_addr] {
                    Opcode::IdxSeek {
                        jump_if_missing, ..
                    } => *jump_if_missing = close_addr,
                    Opcode::IdxRewind { jump_if_empty, .. } => *jump_if_empty = close_addr,
                    _ => {}
                }
                if let Some(uaddr) = upper_check
                    && let Opcode::IfKeyPastUpper { target, .. } = &mut self.ops[uaddr]
                {
                    *target = close_addr;
                }
                self.ops[tbl_seek] = Opcode::SeekRowid {
                    cursor: tbl_cur,
                    rowid_reg: rid_reg,
                    jump_if_missing: next_addr,
                };
            }
            PhysicalPlan::Filter { input, predicate } => {
                let pred_reg = self.alloc_reg();
                self.compile_row_producer(input, &|this| {
                    let snap = this.scope_cursors.clone();
                    this.emit(Opcode::EvalExpr {
                        expr: predicate.clone(),
                        scope_cursors: snap,
                        dest_reg: pred_reg,
                    });
                    let skip_addr = this.emit(Opcode::IfZero {
                        reg: pred_reg,
                        target: 0,
                    });
                    on_row(this);
                    let after = this.ops.len();
                    this.ops[skip_addr] = Opcode::IfZero {
                        reg: pred_reg,
                        target: after,
                    };
                });
            }
            PhysicalPlan::NestedLoopJoin {
                kind,
                left,
                right,
                on,
            } => {
                let matched_reg = self.alloc_reg();
                let on_reg = self.alloc_reg();
                self.compile_row_producer(left, &|this| {
                    this.emit(Opcode::LoadConst {
                        dest_reg: matched_reg,
                        value: Value::Integer(0),
                    });
                    this.compile_row_producer(right, &|inner| {
                        let snap = inner.scope_cursors.clone();
                        inner.emit(Opcode::EvalExpr {
                            expr: on.clone(),
                            scope_cursors: snap,
                            dest_reg: on_reg,
                        });
                        let skip_addr = inner.emit(Opcode::IfZero {
                            reg: on_reg,
                            target: 0,
                        });
                        inner.emit(Opcode::LoadConst {
                            dest_reg: matched_reg,
                            value: Value::Integer(1),
                        });
                        on_row(inner);
                        let after = inner.ops.len();
                        inner.ops[skip_addr] = Opcode::IfZero {
                            reg: on_reg,
                            target: after,
                        };
                    });
                    if *kind == JoinKind::Left {
                        let skip_null = this.emit(Opcode::IfNotZero {
                            reg: matched_reg,
                            target: 0,
                        });
                        // Mark right-side cursor as NULL row and emit!
                        if let Some(rcur) = right_cursor_of(right, &this.scope_cursors) {
                            this.emit(Opcode::NullRow { cursor: rcur });
                        }
                        on_row(this);
                        let after = this.ops.len();
                        this.ops[skip_null] = Opcode::IfNotZero {
                            reg: matched_reg,
                            target: after,
                        };
                    }
                });
            }
            PhysicalPlan::IndexNestedLoopJoin {
                kind,
                left,
                right_scope,
                right_table,
                right_index,
                left_key_expr,
                on,
            } => {
                let idx_cur = self.alloc_cursor();
                let tbl_cur = self.alloc_cursor();
                self.scope_cursors[*right_scope] = Some(tbl_cur);
                let orders: Vec<SortOrder> = right_index.columns.iter().map(|c| c.order).collect();
                let lead_aff = right_table.columns[right_index.columns[0].table_col_idx].affinity;

                self.emit(Opcode::OpenReadIndex {
                    cursor: idx_cur,
                    root_page: right_index.root_page,
                    orders,
                });
                self.emit_open_read_table(tbl_cur, right_table);

                let matched_reg = self.alloc_reg();
                let key_reg = self.alloc_reg();
                let cur_col_reg = self.alloc_reg();
                let rid_reg = self.alloc_reg();
                let on_reg = self.alloc_reg();

                self.compile_row_producer(left, &|this| {
                    this.emit(Opcode::LoadConst {
                        dest_reg: matched_reg,
                        value: Value::Integer(0),
                    });
                    let snap_left = this.scope_cursors.clone();
                    this.emit(Opcode::EvalExpr {
                        expr: left_key_expr.clone(),
                        scope_cursors: snap_left,
                        dest_reg: key_reg,
                    });
                    this.emit(Opcode::ApplyAffinity {
                        reg: key_reg,
                        affinity: lead_aff,
                    });
                    let seek_addr = this.emit(Opcode::IdxSeek {
                        cursor: idx_cur,
                        key_reg,
                        inclusive: true,
                        jump_if_missing: 0,
                    });
                    let inner_loop = this.ops.len();
                    this.emit(Opcode::IdxKeyCol {
                        cursor: idx_cur,
                        col_idx: 0,
                        dest_reg: cur_col_reg,
                    });
                    let not_eq_addr = this.emit(Opcode::IfKeyNotEq {
                        reg: cur_col_reg,
                        key_reg,
                        target: 0,
                    });
                    this.emit(Opcode::IdxRowid {
                        cursor: idx_cur,
                        dest_reg: rid_reg,
                    });
                    let tbl_seek = this.emit(Opcode::SeekRowid {
                        cursor: tbl_cur,
                        rowid_reg: rid_reg,
                        jump_if_missing: 0,
                    });
                    let snap_both = this.scope_cursors.clone();
                    this.emit(Opcode::EvalExpr {
                        expr: on.clone(),
                        scope_cursors: snap_both,
                        dest_reg: on_reg,
                    });
                    let skip_on = this.emit(Opcode::IfZero {
                        reg: on_reg,
                        target: 0,
                    });
                    this.emit(Opcode::LoadConst {
                        dest_reg: matched_reg,
                        value: Value::Integer(1),
                    });
                    on_row(this);
                    let next_addr = this.emit(Opcode::IdxNext {
                        cursor: idx_cur,
                        jump_to: inner_loop,
                    });
                    let after_inner = this.ops.len();
                    this.ops[seek_addr] = Opcode::IdxSeek {
                        cursor: idx_cur,
                        key_reg,
                        inclusive: true,
                        jump_if_missing: after_inner,
                    };
                    this.ops[not_eq_addr] = Opcode::IfKeyNotEq {
                        reg: cur_col_reg,
                        key_reg,
                        target: after_inner,
                    };
                    this.ops[tbl_seek] = Opcode::SeekRowid {
                        cursor: tbl_cur,
                        rowid_reg: rid_reg,
                        jump_if_missing: next_addr,
                    };
                    this.ops[skip_on] = Opcode::IfZero {
                        reg: on_reg,
                        target: next_addr,
                    };

                    if *kind == JoinKind::Left {
                        let skip_null = this.emit(Opcode::IfNotZero {
                            reg: matched_reg,
                            target: 0,
                        });
                        this.emit(Opcode::NullRow { cursor: tbl_cur });
                        on_row(this);
                        let after_null = this.ops.len();
                        this.ops[skip_null] = Opcode::IfNotZero {
                            reg: matched_reg,
                            target: after_null,
                        };
                    }
                });

                self.emit(Opcode::Close { cursor: idx_cur });
                self.emit(Opcode::Close { cursor: tbl_cur });
            }
            _ => {}
        }
    }
}

fn right_cursor_of(plan: &PhysicalPlan, scope_cursors: &[Option<usize>]) -> Option<usize> {
    match plan {
        PhysicalPlan::TableScan { scope_idx, .. }
        | PhysicalPlan::RowidSeek { scope_idx, .. }
        | PhysicalPlan::IndexScan { scope_idx, .. } => {
            scope_cursors.get(*scope_idx).copied().flatten()
        }
        PhysicalPlan::Filter { input, .. } => right_cursor_of(input, scope_cursors),
        _ => None,
    }
}
