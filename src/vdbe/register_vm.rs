//! A small executable subset of the VDBE using the final register file and opcodes.
use crate::{
    Error, Result,
    types::Value,
    vdbe::{Opcode, RegisterFile},
};
pub fn run_register_program(
    program: &[Opcode],
    nr: usize,
) -> Result<(Vec<Vec<Value>>, Vec<usize>)> {
    let mut regs = RegisterFile::new(nr);
    let mut result = Vec::new();
    let mut trace = Vec::new();
    let mut pc = 0;
    // Tutorial guard also rejects malformed loops, bounds and unsupported opcodes.
    for _ in 0..10000 {
        let op = program
            .get(pc)
            .ok_or_else(|| Error::Execution("program counter out of range".into()))?;
        trace.push(pc);
        pc += 1;
        match op {
            Opcode::Halt => return Ok((result, trace)),
            Opcode::Init { jump_to } | Opcode::Goto { target: jump_to } => pc = *jump_to,
            Opcode::LoadConst { dest_reg, value } if *dest_reg < nr => {
                regs.set(*dest_reg, value.clone())
            }
            Opcode::Copy { src_reg, dest_reg } if *src_reg < nr && *dest_reg < nr => {
                regs.set(*dest_reg, regs.get(*src_reg).clone())
            }
            Opcode::ResultRow { start_reg, count }
                if start_reg.checked_add(*count).is_some_and(|n| n <= nr) =>
            {
                result.push(regs.slice(*start_reg, *count))
            }
            _ => {
                return Err(Error::UnsupportedFeature(
                    "register VM opcode or register range".into(),
                ));
            }
        }
    }
    Err(Error::Execution("instruction budget exhausted".into()))
}
