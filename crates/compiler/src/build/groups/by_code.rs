//! Groups rows by the codes of their keys, see [`ByCode`]:
//!
//! ```text
//! SELECT flag, sum(quantity) FROM lineitem GROUP BY flag
//!
//! usual:    every row → hash of its flag → a group in a table with the same flag → sum
//! by code:  every row → the place with the number of its code → sum       every place with rows: its flag and sum → the usual way
//! ```
//!
//! The places are the rows of another table, whose columns are the entries of the dictionaries, and the numbers that a group keeps. So anything can be a key that's calculated from
//! columns with codes.

use super::{Builder, EarlyState, EarlyStates, Level, Rows, State, Stored, Table, or_zero};
use crate::{
    Arithmetic, Bounds, ByCode, Column, ColumnType, Comparison, Expr, ExprKind, Facts, FieldType, Input, KeyWithCodes, MOST_CODES, PipelineColumn, Step, Type,
    build::steps::Steps,
};
use std::collections::BTreeSet;

/// For the rows of a table that go to a level. `None` if that isn't possible.
pub fn by_code(level: &Level, table: &mut Table) -> Option<ByCode> {
    let facts = table.facts();
    let numbers: BTreeSet<usize> = level.stored.keys.iter().flat_map(|key| key.expr.column_numbers()).collect();
    let mut states: Vec<State> = level.stored.states.iter().map(|kept| kept.state.clone()).collect();
    if numbers.is_empty() || numbers.len() > MOST_CODES || table.of_query.is_some() {
        return None;
    }
    // Their texts can't move from one group to another, or they're about a row.
    let is_about_row = |expr: &&Expr| !expr.find(|part| part.kind == ExprKind::Place).is_empty();
    if states.iter().any(|state| matches!(state, State::ExtremeText { .. } | State::Texts { .. } | State::Best(_)) || state.exprs().iter().any(is_about_row)) {
        return None;
    }
    // Numbers can't be read again once somebody has their codes.
    let others: BTreeSet<usize> = states.iter().flat_map(State::columns).chain(table.filter.iter().flat_map(Expr::column_numbers)).collect();
    if numbers.iter().any(|number| !facts.columns[*number].ty.is_text() && others.contains(number)) {
        return None;
    }
    let keys: Vec<KeyWithCodes> = numbers.iter().map(|number| table.with_codes(*number)).collect::<Option<_>>()?;

    if !states.contains(&State::Rows) {
        states.push(State::Rows);
    }
    let stored = Stored::at_places(states, &level.facts);
    let count = stored.fields(&State::Rows).expect("it was just added").start;
    let rows = table.over_table(&stored.layout, |table| {
        let (mut loops, mut steps, filtered) = (vec![], Steps::default(), table.is_filtered());
        if filtered {
            table.filter(&mut steps);
            steps.push(Step::Buffer { hash: None });
            loops.push(std::mem::take(&mut steps).build(Input::Batch));
        }
        let numbers = keys.iter().map(|KeyWithCodes { codes, nullable, .. }| {
            let last = i32::MAX as i64;
            let code = steps.add_bounded(Bounds { min: 0, max: last, nullable: *nullable }, |out| Step::Column { out, column: *codes, rest: false });
            if !nullable {
                return code;
            }
            let one = steps.constant(1, Type::Int64);
            let place = steps.add_bounded(Bounds { min: 1, max: last + 1, nullable: true }, |out| Step::Arithmetic { out, op: Arithmetic::Add, left: code, right: one, check: None });
            or_zero(&mut steps, place, true)
        });
        let numbers = numbers.collect();
        steps.push(Step::GroupAt { numbers });
        Builder { source: &mut Rows { table, parts: None, early: None }, facts: &level.facts, stored: &stored, hashing: level.hashing }.add_to_group(&mut steps);
        loops.push(steps.build(Input::Buffer { filtered }));
        loops
    });

    let (first, mut columns, mut of_places) = (facts.columns.len(), vec![], vec![]);
    let of_states = stored.states.iter().map(|kept| {
        let numbers = kept.fields.clone().map(|field| {
            // All others are numbers without a sign, so that they don't look negative.
            columns.push(Column { ty: Type::Int64, bounds: if field == count { Bounds::new(0, facts.most_rows as i64) } else { Bounds::new(i64::MIN, i64::MAX) } });
            of_places.push((first + field, stored.layout.fields[field]));
            debug_assert!(stored.layout.fields[field].ty != FieldType::Int32);
            Expr::column(first + field, Type::Int64)
        });
        (kept.state.clone(), EarlyState::Numbers(numbers.collect()))
    });
    let early = EarlyStates { states: of_states.collect() };
    let all = Facts { columns: facts.columns.iter().chain(&columns).copied().collect(), ..facts };
    let has_rows = Expr::compare(Comparison::Gt, Expr::column(first + count, Type::Int64), Expr::constant(0, Type::Int64));
    let mut places = Table::new(&all, Some(&has_rows));
    let ways = level.over(&mut places, None, Some(&early));
    Some(ByCode { keys, rows, states: of_places, scan: places.scan(), places: ways })
}

impl Table<'_> {
    /// The positions of a column and its codes. `None` if nothing else reads the column itself, because reading it could take longer than what's needed of it. For a UUID, of which the keys are
    /// [both halves](crate::optimizer), it's never much more.
    fn with_codes(&mut self, number: usize) -> Option<KeyWithCodes> {
        let own = Expr::column(number, self.all.columns[number].ty);
        let nullable = self.all.columns[number].bounds.nullable;
        let plain = PipelineColumn { number, ..PipelineColumn::plain(own.ty.stored(), nullable) };
        let column = self.columns.iter().position(|column| *column == plain).or_else(|| (own.ty == Type::Uuid).then(|| self.find_or_add(plain.clone())))?;
        let codes = self.find_or_add(PipelineColumn { codes_of: Some(column), ty: ColumnType::Int32, ..plain });
        Some(KeyWithCodes { number, ty: own.ty.stored(), column, codes, nullable })
    }
}
