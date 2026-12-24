use std::cmp::Ordering;

use crate::catalog::SortOrder;
use crate::sql::collation::Collation;
use crate::sql::comparison::compare_storage_values;
use crate::types::Value;

/// In-memory ephemeral sorter backing VDBE `SorterOpen / SorterInsert / SorterSort / SorterNext`.
pub struct EphemeralSorter {
    orders: Vec<SortOrder>,
    rows: Vec<(Vec<Value>, Vec<Value>)>, // (sort_keys, payload_row)
    cursor: usize,
}

impl EphemeralSorter {
    pub fn new(orders: Vec<SortOrder>) -> Self {
        Self {
            orders,
            rows: Vec::new(),
            cursor: 0,
        }
    }

    pub fn insert(&mut self, keys: Vec<Value>, payload: Vec<Value>) {
        self.rows.push((keys, payload));
    }

    pub fn sort(&mut self) {
        let orders = &self.orders;
        self.rows.sort_by(|(ka, _), (kb, _)| {
            for (i, (a, b)) in ka.iter().zip(kb.iter()).enumerate() {
                let mut ord = compare_storage_values(a, b, Collation::Binary);
                if orders.get(i) == Some(&SortOrder::Desc) {
                    ord = ord.reverse();
                }
                if ord != Ordering::Equal {
                    return ord;
                }
            }
            Ordering::Equal
        });
        self.cursor = 0;
    }

    pub fn next_row(&mut self) -> Option<(&[Value], &[Value])> {
        if self.cursor >= self.rows.len() {
            return None;
        }
        let idx = self.cursor;
        self.cursor += 1;
        Some((&self.rows[idx].0, &self.rows[idx].1))
    }

    pub fn has_more(&self) -> bool {
        self.cursor < self.rows.len()
    }
}
