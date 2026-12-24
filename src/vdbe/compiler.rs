use crate::planner::physical::PhysicalPlan;
use crate::vdbe::opcode::Opcode;

/// Compile a `PhysicalPlan` into a linear register-based VDBE bytecode program for `EXPLAIN`.
pub fn compile_plan_to_bytecode(plan: &PhysicalPlan) -> Vec<Opcode> {
    let mut compiler = Compiler {
        ops: Vec::new(),
        next_reg: 1,
        next_cursor: 0,
        next_sorter: 0,
        next_agg: 0,
    };
    let init_addr = compiler.emit(Opcode::Init { jump_to: 0 });
    compiler.emit(Opcode::Transaction { write: false });
    compiler.compile_node(plan);
    let halt_addr = compiler.emit(Opcode::Halt);
    compiler.ops[init_addr] = Opcode::Init {
        jump_to: halt_addr,
    };
    compiler.ops
}

struct Compiler {
    ops: Vec<Opcode>,
    next_reg: usize,
    next_cursor: usize,
    next_sorter: usize,
    next_agg: usize,
}

impl Compiler {
    fn emit(&mut self, op: Opcode) -> usize {
        let addr = self.ops.len();
        self.ops.push(op);
        addr
    }

    fn alloc_reg(&mut self) -> usize {
        let r = self.next_reg;
        self.next_reg += 1;
        r
    }

    fn compile_node(&mut self, plan: &PhysicalPlan) {
        match plan {
            PhysicalPlan::EmptyRow => {
                let r = self.alloc_reg();
                self.emit(Opcode::ResultRow {
                    start_reg: r,
                    count: 0,
                });
            }
            PhysicalPlan::TableScan { table, .. } => {
                let cur = self.next_cursor;
                self.next_cursor += 1;
                self.emit(Opcode::OpenRead {
                    cursor: cur,
                    root_page: table.root_page,
                });
                let rewind_addr = self.emit(Opcode::Rewind {
                    cursor: cur,
                    jump_if_empty: 0,
                });
                let r = self.alloc_reg();
                self.emit(Opcode::Rowid {
                    cursor: cur,
                    dest_reg: r,
                });
                self.emit(Opcode::Next {
                    cursor: cur,
                    jump_to: rewind_addr + 1,
                });
                let end = self.emit(Opcode::Close { cursor: cur });
                self.ops[rewind_addr] = Opcode::Rewind {
                    cursor: cur,
                    jump_if_empty: end,
                };
            }
            PhysicalPlan::RowidSeek {
                table,
                target_rowid,
                ..
            } => {
                let cur = self.next_cursor;
                self.next_cursor += 1;
                let rk = self.alloc_reg();
                self.emit(Opcode::OpenRead {
                    cursor: cur,
                    root_page: table.root_page,
                });
                self.emit(Opcode::LoadConst {
                    dest_reg: rk,
                    value: target_rowid.clone(),
                });
                let seek_addr = self.emit(Opcode::SeekRowid {
                    cursor: cur,
                    rowid_reg: rk,
                    jump_if_missing: 0,
                });
                let r = self.alloc_reg();
                self.emit(Opcode::Column {
                    cursor: cur,
                    col_idx: 0,
                    dest_reg: r,
                });
                let end = self.emit(Opcode::Close { cursor: cur });
                self.ops[seek_addr] = Opcode::SeekRowid {
                    cursor: cur,
                    rowid_reg: rk,
                    jump_if_missing: end,
                };
            }
            PhysicalPlan::IndexScan {
                table, index, ..
            } => {
                let idx_cur = self.next_cursor;
                let tbl_cur = self.next_cursor + 1;
                self.next_cursor += 2;
                let rk = self.alloc_reg();
                let rid_reg = self.alloc_reg();
                self.emit(Opcode::OpenRead {
                    cursor: idx_cur,
                    root_page: index.root_page,
                });
                self.emit(Opcode::OpenRead {
                    cursor: tbl_cur,
                    root_page: table.root_page,
                });
                let seek_addr = self.emit(Opcode::IdxSeek {
                    cursor: idx_cur,
                    key_reg: rk,
                    jump_if_missing: 0,
                });
                self.emit(Opcode::IdxRowid {
                    cursor: idx_cur,
                    dest_reg: rid_reg,
                });
                self.emit(Opcode::SeekRowid {
                    cursor: tbl_cur,
                    rowid_reg: rid_reg,
                    jump_if_missing: 0,
                });
                let end = self.emit(Opcode::Close { cursor: idx_cur });
                self.emit(Opcode::Close { cursor: tbl_cur });
                self.ops[seek_addr] = Opcode::IdxSeek {
                    cursor: idx_cur,
                    key_reg: rk,
                    jump_if_missing: end,
                };
            }
            PhysicalPlan::Filter { input, .. } => self.compile_node(input),
            PhysicalPlan::NestedLoopJoin { left, right, .. } => {
                self.compile_node(left);
                self.compile_node(right);
            }
            PhysicalPlan::SortGroupAggregate { input, .. } => {
                let sorter = self.next_sorter;
                self.next_sorter += 1;
                let agg = self.next_agg;
                self.next_agg += 1;
                self.emit(Opcode::SorterOpen {
                    sorter,
                    key_count: 1,
                });
                self.compile_node(input);
                let r = self.alloc_reg();
                self.emit(Opcode::AggStep { agg, arg_reg: r });
                self.emit(Opcode::AggFinal { agg, dest_reg: r });
            }
            PhysicalPlan::Project {
                input, projection, ..
            } => {
                self.compile_node(input);
                let start = self.alloc_reg();
                self.emit(Opcode::ResultRow {
                    start_reg: start,
                    count: projection.len(),
                });
            }
            PhysicalPlan::Distinct { input } => self.compile_node(input),
            PhysicalPlan::Sort { input, order_by } => {
                let sorter = self.next_sorter;
                self.next_sorter += 1;
                self.emit(Opcode::SorterOpen {
                    sorter,
                    key_count: order_by.len(),
                });
                self.compile_node(input);
                let j = self.emit(Opcode::SorterSort {
                    sorter,
                    jump_if_empty: 0,
                });
                self.emit(Opcode::SorterNext {
                    sorter,
                    jump_to: j + 1,
                });
            }
            PhysicalPlan::Limit { input, .. } => self.compile_node(input),
        }
    }
}
