//! Pipelines for queries with groups.
//!
//! A plan can group the groups of another grouping again, which takes one stage for each of them. Aggregates of distinct values
//! take one more:
//!
//! ```text
//! SELECT k, count(DISTINCT x), count(DISTINCT y), sum(z) FROM t GROUP BY k
//!
//!        ┌─→ by k and x, with sum(z) ─┐
//! table ─┤                            ├─→ by k: values of x, values of y, sum(z) ─→ result
//!        └─→ by k and y ──────────────┘
//! ```
//!
//! So in the first stage, each group is a part of a group of the query, with one value. In the second one, these parts are
//! merged, and each of them is a single row for the aggregates of that value.

use super::{Ending, Query, Table, facts::Facts, numbers, output::{self, Groups}, states::{Extreme, Kept, Key, State, Stored, states}, steps::Steps};
use crate::{Aggregate, Arithmetic, Bounds, ColumnType, Expr, Grouped, Grouping, Input, Loop, Merge, Next, OverTable, Pipeline, Result, Step, TextFunction, Type, Value, Ways};
use std::ops::Range;

/// Takes the groupings of the plan, starting with the one that reads the table.
pub fn build(queries: Vec<Query>, ending: &Ending, table: &mut Table, hash_mask: u32) -> Result<Grouped> {
    let mut stages: Vec<Vec<Level>> = vec![];
    let mut facts = table.facts();
    for query in queries {
        let (parts, whole) = Level::of(query, facts)?;
        facts = output::facts(&whole.query, &whole.facts);
        stages.extend([parts, vec![whole]].into_iter().filter(|stage| !stage.is_empty()));
    }
    let scan: Vec<Ways<OverTable>> = stages[0].iter().map(|level| level.over_table(table, hash_mask)).collect();
    let last = &stages.last().expect("there is at least one grouping")[0];
    let (rows, group_table, output) = output::of_groups(&last.query, ending, &last.facts, &last.stored);
    // Not if there's something to count or to filter, or if a row could fail that isn't looked at then.
    let any_is_right = stages.len() == 1 && last.stored.states.is_empty() && last.query.having.is_none() && ending.sort.is_empty();
    let can_fail = output.can_fail || scan[0].aggregate.all.can_fail() || table.can_fail();
    let enough = ending.limit.filter(|_| any_is_right && !can_fail).map(|limit| limit.saturating_add(ending.offset));
    let stages = stages.iter().enumerate().map(|(number, stage)| {
        let next: Vec<&Level> = stages.get(number + 1).into_iter().flatten().collect();
        stage.iter().map(|level| level.grouping(&next, hash_mask)).collect()
    });
    Ok(Grouped { scan, stages: stages.collect(), enough, rows, table: group_table, output })
}

/// A grouping, before its pipelines are made.
struct Level {
    query: Query,
    /// About its input.
    facts: Facts,
    stored: Stored,
    /// If its groups are only parts of those in the next stage, what its keys are called there. The last one is the value, which
    /// is a column that nothing else has. Otherwise, the columns of the next stage are the keys and aggregates of this one.
    parts_of: Option<Vec<Expr>>,
}

impl Level {
    /// The grouping of a query, and the ones for its distinct values that come before it.
    fn of(query: Query, facts: Facts) -> Result<(Vec<Level>, Level)> {
        let mut values: Vec<Expr> = vec![];
        for aggregate in &query.aggregates {
            if let Some(value) = aggregate.distinct_value().filter(|value| !values.contains(value)) {
                values.push(value.clone());
            }
        }
        // The values are more columns of the input. Even if none of them is null, rows for another one don't have it.
        let mut all = facts.clone();
        all.bounds.extend(values.iter().map(|value| Bounds { nullable: true, ..facts.bounds(&value.clone().ordered()) }));
        let column = |value: &Expr| {
            let number = values.iter().position(|other| other == value).expect("it's one of the values");
            Expr::column(facts.bounds.len() + number, value.ty)
        };
        let aggregates = query.aggregates.iter().map(|aggregate| aggregate.of_column(&column)).collect();
        let query = Query { aggregates, ..query };
        let states = states(&query, &all);

        let is_plain = |state: &&State| state.columns().iter().all(|number| *number < facts.bounds.len());
        let plain: Vec<State> = states.iter().filter(is_plain).cloned().collect();
        let part = |(number, value): (usize, &Expr)| {
            let keys = [&query.keys[..], &[value.clone()]].concat();
            // Everything else only has to be calculated once.
            let states = if number == 0 { plain.clone() } else { vec![] };
            let stored = Stored::grouped(&keys, states, &facts, &[State::Rows])?;
            let parts_of = Some([&query.keys[..], &[column(value)]].concat());
            Ok(Level { query: Query { keys, aggregates: vec![], having: None }, facts: facts.clone(), stored, parts_of })
        };
        let parts = values.iter().enumerate().map(part).collect::<Result<_>>()?;
        let never_zero = match &values[..] {
            // It exists even without any rows.
            _ if query.keys.is_empty() => vec![],
            [value] if !facts.bounds(value).nullable => vec![State::Rows, State::Values(vec![column(value)])],
            [] | [_] => vec![State::Rows],
            // Some groups may start with a value that nothing else is counted with.
            _ => vec![],
        };
        let stored = Stored::grouped(&query.keys, states, &all, &never_zero)?;
        Ok((parts, Level { query, facts: all, stored, parts_of: None }))
    }

    /// Adds the rows of a table.
    fn over_table(&self, table: &mut Table, hash_mask: u32) -> Ways<OverTable> {
        self.ways(|way| {
            table.over_table(&self.stored.layout, |table| {
                let input = Input::Buffer { filtered: table.is_filtered() };
                let mut builder = Builder { source: table, facts: &self.facts, stored: &self.stored, hash_mask };
                let mut loops = vec![builder.hashes()];
                let mut steps = Steps::default();
                let hash = steps.add(Step::BufferedHash);
                builder.row(&mut steps, hash, way);
                loops.push(steps.build(input));
                loops.extend((!self.stored.layout.texts.is_empty()).then(copy_texts));
                loops
            })
        })
    }

    /// Whether that can only be done with a table.
    fn needs_table(&self) -> bool {
        let keys = self.stored.keys.iter().map(|key| &key.expr);
        keys.chain(self.stored.states.iter().flat_map(|kept| kept.state.values())).any(|expr| expr.needs_table())
    }

    fn ways<P>(&self, mut pipeline: impl FnMut(Way) -> P) -> Ways<P> {
        Ways { aggregate: pipeline(Way::Aggregate), aggregate_new: pipeline(Way::AggregateNew), partition_rows: pipeline(Way::Partition) }
    }

    /// For a state in the next stage.
    fn origin(&self, state: &State) -> Origin {
        let Some(names) = &self.parts_of else { return Origin::Values };
        let value = names.last().expect("the value is always there").column_number();
        match self.stored.fields(state) {
            Some(fields) => Origin::Fields(fields),
            None if state.columns().contains(&value) => Origin::Values,
            None => Origin::None,
        }
    }

    /// The field that counts the values, if the next grouping has a single group that doesn't need anything else of them.
    fn only_counted(&self, next: &Level) -> Option<usize> {
        let (value, name) = (self.query.keys.last()?, self.parts_of.as_ref()?.last()?);
        let mut needed = next.stored.states.iter().filter(|kept| !matches!(self.origin(&kept.state), Origin::None));
        let (Some(kept), None) = (needed.next(), needed.next()) else { return None };
        let is_count = kept.state == State::Values(vec![name.clone()]) && !self.facts.bounds(value).nullable;
        (next.query.keys.is_empty() && is_count).then_some(kept.fields.start)
    }

    fn grouping(&self, next: &[&Level], hash_mask: u32) -> Grouping {
        let pipeline = |steps: Steps, input| Pipeline { layout: self.stored.layout.clone(), loops: vec![steps.build(input)], ..Pipeline::default() };
        let to_next = |next: &&Level| {
            if let Some(field) = self.only_counted(next) {
                return Next::Count { field };
            }
            // Parts of groups have everything already.
            if self.parts_of.is_none() && (self.query.having.iter().any(|having| having.needs_table()) || next.needs_table()) {
                let schema = output::as_table(&self.query, &self.facts);
                let mut table = Table::new(&schema, self.query.having.as_ref());
                let ways = next.over_table(&mut table, hash_mask);
                let (rows, table) = output::group_table(&self.query, &self.facts, &self.stored, table, ways);
                return Next::Table(rows, Box::new(table));
            }
            Next::Rows(next.ways(|way| {
                let mut steps = Steps::default();
                let source = &mut CompleteGroups { level: self, groups: Groups::passing(&mut steps, &self.query, &self.facts, &self.stored) };
                let mut builder = Builder { source, facts: &next.facts, stored: &next.stored, hash_mask };
                let hash = builder.hash_of_row(&mut steps);
                builder.row(&mut steps, hash, way);
                Pipeline { next: Some(next.stored.layout.clone()), ..pipeline(steps, Input::Slots) }
            }))
        };
        Grouping {
            partition_groups: pipeline(self.stored.partition_groups(&self.facts, hash_mask), Input::Groups),
            merge: pipeline(self.stored.merge(&self.facts, hash_mask), Input::Groups),
            next: next.iter().map(to_next).collect(),
            is_total: self.query.keys.is_empty(),
        }
    }
}

impl Aggregate {
    /// The same if its input only has different values, in this column.
    fn of_column(&self, column: &dyn Fn(&Expr) -> Expr) -> Aggregate {
        let Aggregate::Distinct(of) = self else { return self.clone() };
        match &**of {
            Aggregate::Count(value) => Aggregate::Count(column(value)),
            Aggregate::Sum(value) => Aggregate::Sum(column(value)),
            Aggregate::Average(value) => Aggregate::Average(column(value)),
            Aggregate::Spread { of, kind } => Aggregate::Spread { of: column(of), kind: *kind },
            _ => unreachable!("it makes no difference for the others"),
        }
    }
}

/// The loop that copies the texts of new groups, before the batch goes away.
fn copy_texts() -> Loop {
    let mut steps = Steps::default();
    steps.push(Step::CopyText);
    steps.build(Input::NewTexts)
}

/// See [`Ways`].
#[derive(Clone, Copy, PartialEq)]
enum Way {
    Aggregate,
    AggregateNew,
    Partition,
}

/// Where the rows come from that are grouped.
trait Source {
    /// An expression of the grouping, in terms of the columns that this has.
    fn own(&self, expr: &Expr) -> Expr;

    /// Adds the steps for one that is.
    fn expression(&mut self, steps: &mut Steps, expr: &Expr) -> Value;

    /// Where a state for a single row comes from.
    fn origin(&self, _state: &State) -> Origin {
        Origin::Values
    }
}

enum Origin {
    /// It's calculated from the values of the row.
    Values,
    /// The row is a part of a group, which already has it in these fields.
    Fields(Range<usize>),
    /// The row makes no difference for it.
    None,
}

impl Source for Table<'_> {
    fn own(&self, expr: &Expr) -> Expr {
        expr.clone()
    }

    fn expression(&mut self, steps: &mut Steps, expr: &Expr) -> Value {
        Table::expression(self, steps, expr)
    }
}

/// Those of the grouping before.
struct CompleteGroups<'a> {
    level: &'a Level,
    groups: Groups<'a>,
}

impl Source for CompleteGroups<'_> {
    fn own(&self, expr: &Expr) -> Expr {
        let Some(names) = &self.level.parts_of else { return expr.clone() };
        expr.in_terms_of(names).expect("only keys and the value are needed")
    }

    fn expression(&mut self, steps: &mut Steps, expr: &Expr) -> Value {
        self.groups.expression(steps, expr)
    }

    fn origin(&self, state: &State) -> Origin {
        self.level.origin(state)
    }
}

/// Makes the steps that add the rows of a source to a grouping.
struct Builder<'a, S> {
    source: &'a mut S,
    facts: &'a Facts,
    stored: &'a Stored,
    hash_mask: u32,
}

impl Builder<'_, Table<'_>> {
    /// The loop that filters the table and calculates hashes.
    fn hashes(&mut self) -> Loop {
        let mut steps = Steps::default();
        self.source.filter(&mut steps);
        let hash = self.hash_of_row(&mut steps);
        steps.push(Step::Buffer { hash: Some(hash) });
        steps.build(Input::Batch)
    }
}

impl<S: Source> Builder<'_, S> {
    fn hash_of_row(&mut self, steps: &mut Steps) -> Value {
        let mut hashed = |key: &Key| {
            let expr = self.source.own(&key.expr);
            if expr.ty != Type::Text {
                return (self.source.expression(steps, &expr), self.facts.stored(&key.expr));
            }
            // Text has a hash of its own.
            (self.source.expression(steps, &Expr::of_text(TextFunction::Hash, expr)), TextFunction::Hash.stored())
        };
        let of = self.stored.keys.iter().map(&mut hashed).collect();
        hash(steps, of, self.hash_mask)
    }

    /// Adds a row with this hash.
    fn row(&mut self, steps: &mut Steps, hash: Value, way: Way) {
        let mut keys = self.key_of_row(steps, hash);
        if way == Way::Partition {
            for kept in &self.stored.states {
                let state = self.state_of_row(steps, &kept.state);
                keys.extend(state.unwrap_or_else(|| kept.fields.clone().map(|_| steps.constant(0, Type::Int64)).collect()));
            }
            return steps.push(Step::Push { hash, fields: keys });
        }
        steps.push(Step::FindGroup { hash, keys, often_new: way == Way::AggregateNew });
        for kept in &self.stored.states {
            if let Some(values) = self.state_of_row(steps, &kept.state) {
                self.stored.merge_state(steps, kept, values);
            }
        }
    }

    /// The key fields of the group that a row belongs to.
    fn key_of_row(&mut self, steps: &mut Steps, hash: Value) -> Vec<Value> {
        let keys: Vec<Vec<Value>> = self.stored.keys.iter().map(|key| self.numbers_of_row(steps, &key.expr)).collect();
        let nullable: Vec<bool> = self.stored.keys.iter().map(|key| self.facts.bounds(&key.expr).nullable).collect();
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
        numbers(self.source.own(expr)).iter().map(|number| self.source.expression(steps, number)).collect()
    }

    /// The state of a group that only has the current row. `None` if it's the one without any rows.
    fn state_of_row(&mut self, steps: &mut Steps, state: &State) -> Option<Vec<Value>> {
        match self.source.origin(state) {
            Origin::Values => {}
            Origin::Fields(range) => return Some(fields(steps, range)),
            Origin::None => return None,
        }
        let value = match state {
            State::Rows => steps.constant(1, Type::Int64),
            State::Values(exprs) => {
                let mut present = vec![];
                for expr in exprs {
                    let value = self.value(steps, expr);
                    present.push(steps.add_bounded(Type::Boolean.limits(), |out| Step::Present { out, value }));
                }
                let all = present.into_iter().reduce(|left, right| steps.add_bounded(Type::Boolean.limits(), |out| Step::And { out, left, right }));
                all.expect("something can be null")
            }
            State::Sum(expr) | State::FloatSum(expr) => self.value_or_zero(steps, expr),
            State::Spread(expr) => {
                let value = self.value(steps, expr);
                let nullable = self.facts.bounds(expr).nullable;
                let count = if nullable { steps.add_bounded(Type::Boolean.limits(), |out| Step::Present { out, value }) } else { steps.constant(1, Type::Int64) };
                let zero = steps.constant(0, Type::Int64);
                return Some(vec![count, or_zero(steps, value, nullable), zero, zero]);
            }
            State::Halves(expr) => {
                let value = self.value_or_zero(steps, expr);
                return Some(vec![steps.add(|out| Step::Low { out, value }), steps.add(|out| Step::High { out, value })]);
            }
            State::Extreme { value: expr, largest } => {
                let bounds = self.facts.bounds(expr);
                let value = self.value(steps, expr);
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
            State::ExtremeText { value: expr, .. } => {
                let nullable = self.facts.bounds(expr).nullable;
                let text = self.numbers_of_row(steps, expr).try_into().expect("text has two numbers");
                return Some(text_and_present(steps, text, nullable).to_vec());
            }
        };
        Some(vec![value])
    }

    /// If it's text, this is only the first of its numbers.
    fn value(&mut self, steps: &mut Steps, expr: &Expr) -> Value {
        let expr = self.source.own(expr);
        self.source.expression(steps, &expr)
    }

    fn value_or_zero(&mut self, steps: &mut Steps, expr: &Expr) -> Value {
        let value = self.value(steps, expr);
        or_zero(steps, value, self.facts.bounds(expr).nullable)
    }
}

/// Steps for groups that are stored already.
impl Stored {
    /// Merges the numbers of a state into those of the group that was found.
    fn merge_state(&self, steps: &mut Steps, kept: &Kept, values: Vec<Value>) {
        if let Merge::Text { largest } = self.layout.fields[kept.fields.start].merge {
            let value = values.try_into().expect("they have three fields");
            return steps.push(Step::RaiseText { field: kept.fields.start, value, largest });
        }
        if let Merge::Spread = self.layout.fields[kept.fields.start].merge {
            let [count, start, sum, squares] = values.try_into().expect("they have four fields");
            // Those of a single row have no distance from where they start.
            let is_row = [sum, squares].iter().all(|value| steps.bounds(*value) == Bounds::constant(0));
            return steps.push(Step::MergeSpread { field: kept.fields.start, count, start, sums: (!is_row).then_some([sum, squares]) });
        }
        for (field, value) in kept.fields.clone().zip(values) {
            steps.push(match self.layout.fields[field].merge {
                Merge::Same | Merge::Text { .. } | Merge::Rest | Merge::Spread | Merge::OfSpread => unreachable!("keys aren't merged, and the others are handled above"),
                Merge::Add => Step::Add { field, value },
                Merge::Max => Step::Raise { field, value },
                Merge::AddFloats => Step::AddFloat { field, value },
            });
        }
    }

    fn partition_groups(&self, facts: &Facts, hash_mask: u32) -> Steps {
        let mut steps = Steps::default();
        let fields = fields(&mut steps, 0..self.layout.fields.len());
        let hash = self.hash_of_group(&mut steps, &fields, facts, hash_mask);
        steps.push(Step::Push { hash, fields });
        steps
    }

    fn merge(&self, facts: &Facts, hash_mask: u32) -> Steps {
        let mut steps = Steps::default();
        let keys = fields(&mut steps, 0..self.layout.keys);
        let hash = self.hash_of_group(&mut steps, &keys, facts, hash_mask);
        steps.push(Step::KeepPartition { hash });
        steps.push(Step::FindGroup { hash, keys, often_new: false });
        for kept in &self.states {
            let values = fields(&mut steps, kept.fields.clone());
            self.merge_state(&mut steps, kept, values);
        }
        steps
    }

    /// The hash of the current group, given its key fields.
    fn hash_of_group(&self, steps: &mut Steps, key: &[Value], facts: &Facts, hash_mask: u32) -> Value {
        if let Some(field) = self.hash {
            return key[field];
        }
        let of = self.keys.iter().map(|Key { expr, field }| (key[*field], facts.stored(expr))).collect();
        hash(steps, of, hash_mask)
    }
}

/// Without any keys, there's only one group, and any hash is right.
fn hash(steps: &mut Steps, of: Vec<(Value, ColumnType)>, mask: u32) -> Value {
    if of.is_empty() { steps.constant(0, Type::Int32) } else { steps.add(|out| Step::Hash { out, of, mask }) }
}

/// The two numbers of a text, and 1. All of them are 0 if it's null.
pub fn text_and_present(steps: &mut Steps, [first, rest]: [Value; 2], nullable: bool) -> [Value; 3] {
    let present = steps.add_bounded(Type::Boolean.limits(), |out| Step::Present { out, value: first });
    [or_zero(steps, first, nullable), or_zero(steps, rest, nullable), present]
}

fn or_zero(steps: &mut Steps, value: Value, nullable: bool) -> Value {
    if nullable { steps.add(|out| Step::OrZero { out, value }) } else { value }
}

/// Reads fields of the current group.
fn fields(steps: &mut Steps, fields: Range<usize>) -> Vec<Value> {
    fields.map(|field| steps.add(|out| Step::Field { out, field })).collect()
}
