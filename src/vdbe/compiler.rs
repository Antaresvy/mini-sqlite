use std::collections::BTreeMap;

use crate::catalog::{SortOrder, TableMeta};
use crate::planner::physical::{IndexRangeBound, PhysicalPlan};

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
        let mut cur = plan;
        let mut limit_cfg = None;
        if let PhysicalPlan::Limit {
            input,
            limit,
            offset,
        } = cur
        {
            limit_cfg = Some((*limit, *offset));
            cur = input;
        }
        let (src_plan, projection) = match cur {
            PhysicalPlan::Project { input, projection } => (input.as_ref(), projection.as_slice()),
            PhysicalPlan::Sort { .. }
            | PhysicalPlan::Distinct { .. }
            | PhysicalPlan::SortGroupAggregate { .. } => {
                self.emit(Opcode::ChapterUnavailable);
                return;
            }
            other => (other, &[][..]),
        };
        self.columns = projection.iter().map(|(n, _)| n.clone()).collect();
        // LIMIT 0 keeps projection metadata without evaluating rows.
        if matches!(limit_cfg, Some((Some(0), _))) {
            return;
        }
        let out_count = projection.len();
        let out_start = self.alloc_regs(out_count.max(1));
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
            let mut pending = None;
            if let (Some((lim, off)), Some(reg)) = (limit_cfg, limit_counter) {
                let addr = this.emit(Opcode::LimitCheck {
                    counter_reg: reg,
                    offset: off.unwrap_or(0),
                    limit: lim,
                    jump_skip: 0,
                    jump_halt: 0,
                });
                pending = Some((addr, reg, off.unwrap_or(0), lim));
            }
            let snapshot = this.scope_cursors.clone();
            for (i, (_, expr)) in projection.iter().enumerate() {
                this.emit(Opcode::EvalExpr {
                    expr: expr.clone(),
                    scope_cursors: snapshot.clone(),
                    dest_reg: out_start + i,
                });
            }
            this.emit(Opcode::ResultRow {
                start_reg: out_start,
                count: out_count,
            });
            let after = this.ops.len();
            if let Some((addr, reg, off, lim)) = pending {
                this.limit_halt_patches.push((addr, reg, off, lim, after));
            }
        });
        let done = self.ops.len();
        for (addr, reg, off, lim, skip) in std::mem::take(&mut self.limit_halt_patches) {
            self.ops[addr] = Opcode::LimitCheck {
                counter_reg: reg,
                offset: off,
                limit: lim,
                jump_skip: skip,
                jump_halt: done,
            };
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
            PhysicalPlan::NestedLoopJoin { .. } | PhysicalPlan::IndexNestedLoopJoin { .. } => {
                self.emit(Opcode::ChapterUnavailable);
            }
            _ => {}
        }
    }
}
