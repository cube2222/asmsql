//! Pipelines for queries with groups.

use super::{Ending, Query, Table, output, states::{State, Stored}, steps::Steps};
use crate::{ColumnType, Expr, Grouping, Input, Loop, Pipeline, Result, Step, Value};

pub fn build(query: &Query, ending: &Ending, table: &mut Table, hash_mask: u32) -> Result<Grouping> {
    let stored = Stored::grouped(query, table)?;
    let output = output::of_groups(query, ending, table, &stored);
    Ok(Builder { query, table, stored, hash_mask }.build(output))
}

struct Builder<'a, 'b> {
    query: &'a Query<'a>,
    table: &'a mut Table<'b>,
    stored: Stored,
    hash_mask: u32,
}

impl Builder<'_, '_> {
    fn build(mut self, output: crate::Output) -> Grouping {
        let rows = Input::Buffer { filtered: self.table.filter.is_some() };
        let aggregate = self.aggregate(false);
        let aggregate_new = self.aggregate(true);
        let partition_rows = self.partition_rows();
        let (hashes, partition_groups, merge) = (self.hashes(), self.partition_groups(), self.merge());
        let pipeline = |loops| Pipeline { columns: self.table.columns.clone(), layout: self.stored.layout.clone(), loops };
        let over_rows = |steps: Steps| pipeline(vec![hashes.clone(), steps.build(rows)]);
        let over_groups = |steps: Steps| pipeline(vec![steps.build(Input::Groups)]);
        Grouping {
            aggregate: over_rows(aggregate),
            aggregate_new: over_rows(aggregate_new),
            partition_rows: over_rows(partition_rows),
            partition_groups: over_groups(partition_groups),
            merge: over_groups(merge),
            output,
        }
    }

    /// The loop that filters the table and calculates hashes.
    fn hashes(&mut self) -> Loop {
        let mut steps = Steps::default();
        self.table.filter(&mut steps);
        let keys: Vec<Value> = self.query.keys.iter().map(|key| self.table.expression(&mut steps, key)).collect();
        let hash = self.hash(&mut steps, &keys);
        steps.push(Step::Buffer { hash: Some(hash) });
        steps.build(Input::Batch)
    }

    fn hash(&self, steps: &mut Steps, keys: &[Value]) -> Value {
        let types = self.query.keys.iter().map(|key| key.ty.stored());
        let of = keys.iter().copied().zip(types).collect();
        steps.add(|out| Step::Hash { out, of, mask: self.hash_mask })
    }

    /// Finds the group of a buffered row, and adds the row to it.
    fn aggregate(&mut self, often_new: bool) -> Steps {
        let mut steps = Steps::default();
        let hash = steps.add(Step::BufferedHash);
        let keys = self.key_of_row(&mut steps);
        steps.push(Step::FindGroup { hash, keys, often_new });
        for (i, state) in self.stored.states.clone().iter().enumerate() {
            let value = self.state_of_row(&mut steps, state);
            steps.push(Step::Add { field: self.stored.layout.keys + i, value });
        }
        steps
    }

    fn partition_rows(&mut self) -> Steps {
        let mut steps = Steps::default();
        let hash = steps.add(Step::BufferedHash);
        let mut fields = self.key_of_row(&mut steps);
        for state in &self.stored.states.clone() {
            fields.push(self.state_of_row(&mut steps, state));
        }
        steps.push(Step::Push { hash, fields });
        steps
    }

    fn partition_groups(&self) -> Steps {
        let mut steps = Steps::default();
        let fields = fields(&mut steps, 0..self.stored.layout.fields.len());
        let hash = self.hash(&mut steps, &fields[self.stored.tagged as usize..self.stored.layout.keys]);
        steps.push(Step::Push { hash, fields });
        steps
    }

    fn merge(&self) -> Steps {
        let (keys, all) = (self.stored.layout.keys, self.stored.layout.fields.len());
        let mut steps = Steps::default();
        let key = fields(&mut steps, 0..keys);
        let hash = self.hash(&mut steps, &key[self.stored.tagged as usize..]);
        steps.push(Step::KeepPartition { hash });
        steps.push(Step::FindGroup { hash, keys: key, often_new: false });
        for field in keys..all {
            let value = steps.add(|out| Step::Field { out, field });
            steps.push(Step::Add { field, value });
        }
        steps
    }

    /// The key fields of the group that a row of the table belongs to.
    fn key_of_row(&mut self, steps: &mut Steps) -> Vec<Value> {
        let keys: Vec<Value> = self.query.keys.iter().map(|key| self.table.expression(steps, key)).collect();
        let nullable: Vec<bool> = self.query.keys.iter().map(|key| self.table.bounds(key).nullable).collect();
        let mut fields = vec![];
        if self.stored.tagged {
            let of = keys.iter().zip(&nullable).filter(|(_, nullable)| **nullable).map(|(key, _)| *key).collect();
            fields.push(steps.add(|out| Step::Tag { out, of }));
        }
        for (value, nullable) in keys.into_iter().zip(nullable) {
            fields.push(if nullable { steps.add(|out| Step::OrZero { out, value }) } else { value });
        }
        fields
    }

    /// The state of a group that only has the current row of the table.
    fn state_of_row(&mut self, steps: &mut Steps, state: &State) -> Value {
        let (State::Values(expr) | State::Sum(expr) | State::Low(expr) | State::High(expr)) = state else {
            return steps.add(|out| Step::Constant { out, value: 1, ty: ColumnType::Int64 });
        };
        if let State::Values(_) = state {
            let value = self.table.expression(steps, expr);
            return steps.add(|out| Step::Present { out, value });
        }
        let value = self.or_zero(steps, expr);
        match state {
            State::Low(_) => steps.add(|out| Step::Low { out, value }),
            State::High(_) => steps.add(|out| Step::High { out, value }),
            _ => value,
        }
    }

    fn or_zero(&mut self, steps: &mut Steps, expr: &Expr) -> Value {
        let value = self.table.expression(steps, expr);
        if self.table.bounds(expr).nullable { steps.add(|out| Step::OrZero { out, value }) } else { value }
    }
}

/// Reads fields of the current group.
fn fields(steps: &mut Steps, fields: std::ops::Range<usize>) -> Vec<Value> {
    fields.map(|field| steps.add(|out| Step::Field { out, field })).collect()
}
