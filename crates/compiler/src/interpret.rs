//! A slow interpreter for pipelines, to test the generated code against.

use crate::{Pipeline, Step};
use std::collections::HashMap;

impl Pipeline {
    /// Adds a batch of rows to the state. `columns` are in the order of `Pipeline::columns`.
    pub fn interpret(&self, columns: &[&[Option<i64>]], rows: usize, state: &mut [i64]) {
        for l in &self.loops {
            (0..rows).for_each(|row| run(&l.steps, |column| columns[column][row], state));
        }
    }
}

fn run(steps: &[Step], column: impl Fn(usize) -> Option<i64>, state: &mut [i64]) {
    let mut values = HashMap::new();
    for step in steps {
        match *step {
            Step::Column { out, column: number } => {
                values.insert(out, column(number));
            }
            Step::Constant { out, value, .. } => {
                values.insert(out, Some(value));
            }
            Step::Compare { out, op, left, right } => {
                let result = values[&left].zip(values[&right]).map(|(left, right)| op.holds(left, right) as i64);
                values.insert(out, result);
            }
            Step::Keep(value) => {
                if values[&value] != Some(1) {
                    return;
                }
            }
            Step::CountRows { slot } => state[slot] += 1,
            Step::CountValues { value, slot } => state[slot] += values[&value].is_some() as i64,
            Step::Sum { value, low, high } => {
                let value = values[&value].unwrap_or(0);
                match high {
                    None => state[low] += value,
                    Some(high) => {
                        state[low] += value as u32 as i64;
                        state[high] += value >> 32;
                    }
                }
            }
        }
    }
}
