use crate::types::Value;

/// Register bank for SQLite-style register-based VDBE execution.
#[derive(Debug, Clone)]
pub struct RegisterFile {
    regs: Vec<Value>,
}

impl RegisterFile {
    pub fn new(count: usize) -> Self {
        Self {
            regs: vec![Value::Null; count.max(8)],
        }
    }

    #[inline]
    pub fn get(&self, idx: usize) -> &Value {
        &self.regs[idx]
    }

    #[inline]
    pub fn set(&mut self, idx: usize, val: Value) {
        if idx >= self.regs.len() {
            self.regs.resize(idx + 1, Value::Null);
        }
        self.regs[idx] = val;
    }

    pub fn slice(&self, start: usize, len: usize) -> Vec<Value> {
        self.regs[start..start + len].to_vec()
    }
}
