pub mod aggregate;
pub mod compiler;
pub mod dml;
pub mod expr_eval;
pub mod opcode;
pub mod registers;
pub mod sorter;
pub mod vm;

pub use aggregate::Accumulator;
pub use compiler::{CompiledProgram, compile_plan_to_bytecode};
pub use dml::{DmlOpcode, DmlProgram, DmlStep, DmlVm, compile_dml};
pub use expr_eval::{ScopeRows, eval_expr, eval_predicate, to_truth};
pub use opcode::{Opcode, format_bytecode};
pub use registers::RegisterFile;
pub use sorter::EphemeralSorter;
pub use vm::{QueryResult, StepResult, Vm, execute_physical_plan};

pub mod register_vm;
pub mod row_program;
