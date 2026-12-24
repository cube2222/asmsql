//! Pipelines for queries with groups.

use super::{Ending, Query, Table, numbers, output, states::{Extreme, Kept, Key, State, Stored}, steps::Steps};
use crate::{Arithmetic, Bounds, ColumnType, Expr, Grouping, Input, Loop, Merge, Pipeline, Result, Step, TextFunction, Type, Value};

pub fn build(query: &Query, ending: &Ending, table: &mut Table, hash_mask: u32) -> Result<Grouping> {
    let stored = Stored::grouped(query, table)?;
    let (rows, output) = output::of_groups(query, ending, table, &stored);
    let mut over_rows = |steps: fn(&mut Builder) -> Steps| {
        table.over_table(&stored.layout, |table| {
            let input = Input::Buffer { filtered: table.is_filtered() };
            let mut builder = Builder { table, stored: &stored, hash_mask };
            let mut loops = vec![builder.hashes(), steps(&mut builder).build(input)];
            loops.extend((!stored.layout.texts.is_empty()).then(copy_texts));
            loops
        })
    };
    let aggregate = over_rows(|builder| builder.aggregate(false));
    let aggregate_new = over_rows(|builder| builder.aggregate(true));
    let partition_rows = over_rows(|builder| builder.partition_rows());
    let builder = Builder { table, stored: &stored, hash_mask };
    let over_groups = |steps: Steps| Pipeline { layout: stored.layout.clone(), loops: vec![steps.build(Input::Groups)], ..Pipeline::default() };
    let (partition_groups, merge) = (over_groups(builder.partition_groups()), over_groups(builder.merge()));
    Ok(Grouping { aggregate, aggregate_new, partition_rows, partition_groups, merge, rows, output })
}

/// The loop that copies the texts of new groups, before the batch goes away.
fn copy_texts() -> Loop {
    let mut steps = Steps::default();
    steps.push(Step::CopyText);
    steps.build(Input::NewTexts)
}

struct Builder<'a, 'b> {
    table: &'a mut Table<'b>,
    stored: &'a Stored,
    hash_mask: u32,
}

impl Builder<'_, '_> {

    /// The loop that filters the table and calculates hashes.
    fn hashes(&mut self) -> Loop {
        let mut steps = Steps::default();
        self.table.filter(&mut steps);
        let mut hashed = |key: &Key| {
            // Text has a hash of its own.
            let expr = if key.expr.ty == Type::Text { &Expr::of_text(TextFunction::Hash, key.expr.clone()) } else { &key.expr };
            (self.table.expression(&mut steps, expr), self.table.stored(expr))
        };
        let of = self.stored.keys.iter().map(&mut hashed).collect();
        let hash = self.hash(&mut steps, of);
        steps.push(Step::Buffer { hash: Some(hash) });
        steps.build(Input::Batch)
    }

    fn hash(&self, steps: &mut Steps, of: Vec<(Value, ColumnType)>) -> Value {
        steps.add(|out| Step::Hash { out, of, mask: self.hash_mask })
    }

    /// The hash of the current group, given its key fields.
    fn hash_of_group(&self, steps: &mut Steps, key: &[Value]) -> Value {
        if let Some(field) = self.stored.hash {
            return key[field];
        }
        let of = self.stored.keys.iter().map(|Key { expr, field }| (key[*field], self.table.stored(expr))).collect();
        self.hash(steps, of)
    }

    /// Finds the group of a buffered row, and adds the row to it.
    fn aggregate(&mut self, often_new: bool) -> Steps {
        let mut steps = Steps::default();
        let hash = steps.add(Step::BufferedHash);
        let keys = self.key_of_row(&mut steps, hash);
        steps.push(Step::FindGroup { hash, keys, often_new });
        for kept in &self.stored.states {
            let values = self.state_of_row(&mut steps, &kept.state);
            self.merge_state(&mut steps, kept, values);
        }
        steps
    }

    /// Merges the numbers of a state into those of the group that was found.
    fn merge_state(&self, steps: &mut Steps, kept: &Kept, values: Vec<Value>) {
        if let Merge::Text { largest } = self.stored.layout.fields[kept.fields.start].merge {
            let value = values.try_into().expect("they have three fields");
            return steps.push(Step::RaiseText { field: kept.fields.start, value, largest });
        }
        for (field, value) in kept.fields.clone().zip(values) {
            steps.push(match self.stored.layout.fields[field].merge {
                Merge::Same | Merge::Text { .. } | Merge::Rest => unreachable!("keys aren't merged, and text is handled above"),
                Merge::Add => Step::Add { field, value },
                Merge::Max => Step::Raise { field, value },
                Merge::AddFloats => Step::AddFloat { field, value },
            });
        }
    }

    fn partition_rows(&mut self) -> Steps {
        let mut steps = Steps::default();
        let hash = steps.add(Step::BufferedHash);
        let mut fields = self.key_of_row(&mut steps, hash);
        for kept in &self.stored.states {
            fields.extend(self.state_of_row(&mut steps, &kept.state));
        }
        steps.push(Step::Push { hash, fields });
        steps
    }

    fn partition_groups(&self) -> Steps {
        let mut steps = Steps::default();
        let fields = fields(&mut steps, 0..self.stored.layout.fields.len());
        let hash = self.hash_of_group(&mut steps, &fields);
        steps.push(Step::Push { hash, fields });
        steps
    }

    fn merge(&self) -> Steps {
        let mut steps = Steps::default();
        let key = fields(&mut steps, 0..self.stored.layout.keys);
        let hash = self.hash_of_group(&mut steps, &key);
        steps.push(Step::KeepPartition { hash });
        steps.push(Step::FindGroup { hash, keys: key, often_new: false });
        for kept in &self.stored.states {
            let values = fields(&mut steps, kept.fields.clone());
            self.merge_state(&mut steps, kept, values);
        }
        steps
    }

    /// The key fields of the group that a row of the table belongs to.
    fn key_of_row(&mut self, steps: &mut Steps, hash: Value) -> Vec<Value> {
        let keys: Vec<Vec<Value>> = self.stored.keys.iter().map(|key| self.numbers_of_row(steps, &key.expr)).collect();
        let nullable: Vec<bool> = self.stored.keys.iter().map(|key| self.table.bounds(&key.expr).nullable).collect();
        let mut fields = vec![];
        fields.extend(self.stored.hash.map(|_| hash));
        if self.stored.tag.is_some() {
            let of = keys.iter().zip(&nullable).filter(|(_, nullable)| **nullable).map(|(key, _)| key[0]).collect();
            fields.push(steps.add(|out| Step::Tag { out, of }));
        }
        for (values, nullable) in keys.into_iter().zip(nullable) {
            fields.extend(values.into_iter().map(|value| or_zero(steps, value, nullable)));
        }
        fields
    }

    /// The number of an expression in the current row, or both of them if it's text.
    fn numbers_of_row(&mut self, steps: &mut Steps, expr: &Expr) -> Vec<Value> {
        numbers(expr.clone()).iter().map(|number| self.table.expression(steps, number)).collect()
    }

    /// The state of a group that only has the current row of the table.
    fn state_of_row(&mut self, steps: &mut Steps, state: &State) -> Vec<Value> {
        let value = match state {
            State::Rows => steps.constant(1, Type::Int64),
            State::Values(exprs) => {
                let mut present = vec![];
                for expr in exprs {
                    let value = self.table.expression(steps, expr);
                    present.push(steps.add_bounded(Type::Boolean.limits(), |out| Step::Present { out, value }));
                }
                let all = present.into_iter().reduce(|left, right| steps.add_bounded(Type::Boolean.limits(), |out| Step::And { out, left, right }));
                all.expect("something can be null")
            }
            State::Sum(expr) | State::FloatSum(expr) => self.value_or_zero(steps, expr),
            State::Halves(expr) => {
                let value = self.value_or_zero(steps, expr);
                return vec![steps.add(|out| Step::Low { out, value }), steps.add(|out| Step::High { out, value })];
            }
            State::Extreme { value: expr, largest } => {
                let bounds = self.table.bounds(expr);
                let value = self.table.expression(steps, expr);
                let start = steps.constant(Extreme::new(bounds, *largest).start, Type::Int64);
                let (left, right) = if *largest { (value, start) } else { (start, value) };
                let distance = steps.add_bounded(Bounds { nullable: bounds.nullable, ..Bounds::ANY }, |out| Step::Arithmetic {
                    out,
                    op: Arithmetic::Subtract,
                    left,
                    right,
                    check: None,
                });
                or_zero(steps, distance, bounds.nullable)
            }
            State::ExtremeText { value: expr, .. } => return self.table.text_and_present(steps, expr).to_vec(),
        };
        vec![value]
    }

    fn value_or_zero(&mut self, steps: &mut Steps, expr: &Expr) -> Value {
        let value = self.table.expression(steps, expr);
        or_zero(steps, value, self.table.bounds(expr).nullable)
    }
}

impl Table<'_> {
    /// The two numbers of a text in the current row, and 1. All of them are 0 if it's null.
    pub fn text_and_present(&mut self, steps: &mut Steps, expr: &Expr) -> [Value; 3] {
        let nullable = self.bounds(expr).nullable;
        let first = self.expression(steps, expr);
        let rest = self.expression(steps, &expr.clone().rest());
        let present = steps.add_bounded(Type::Boolean.limits(), |out| Step::Present { out, value: first });
        [or_zero(steps, first, nullable), or_zero(steps, rest, nullable), present]
    }
}

fn or_zero(steps: &mut Steps, value: Value, nullable: bool) -> Value {
    if nullable { steps.add(|out| Step::OrZero { out, value }) } else { value }
}

/// Reads fields of the current group.
fn fields(steps: &mut Steps, fields: std::ops::Range<usize>) -> Vec<Value> {
    fields.map(|field| steps.add(|out| Step::Field { out, field })).collect()
}
