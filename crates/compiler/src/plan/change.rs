//! The tools for changing plans. Expressions refer to columns by their position in the operator's input. So whoever puts something else below
//! an operator has to change all of them, up to the first operator that has columns of its own.

use super::{Aggregate, Expr, JoinInput, Plan, Type, WindowFunction};
use std::ops::Range;

impl Plan {
    /// What's below an operator, unless it's one with tables.
    pub fn input(&self) -> Option<&Plan> {
        match self {
            Plan::Scan { .. } | Plan::Join { .. } => None,
            Plan::Filter { input, .. } | Plan::Aggregate { input, .. } | Plan::Window { input, .. } | Plan::Sort { input, .. } | Plan::Limit { input, .. } | Plan::Project { input, .. } => Some(input),
        }
    }

    pub fn into_input(self) -> Option<Plan> {
        match self {
            Plan::Scan { .. } | Plan::Join { .. } => None,
            Plan::Filter { input, .. } | Plan::Aggregate { input, .. } | Plan::Window { input, .. } | Plan::Sort { input, .. } | Plan::Limit { input, .. } | Plan::Project { input, .. } => Some(*input),
        }
    }

    /// All operators but the tables, starting with the one next to them.
    pub fn operators(&self) -> Vec<&Plan> {
        let mut all: Vec<&Plan> = std::iter::successors(Some(self), |plan| plan.input()).collect();
        all.pop();
        all.reverse();
        all
    }

    /// Puts some operators on top of this one. `change` is for all of their expressions that are about its columns.
    pub fn then(self, operators: &[&Plan], change: &dyn Fn(&Expr) -> Expr) -> Plan {
        let (mut plan, mut is_changed) = (self, true);
        for operator in operators {
            plan = if is_changed { operator.again(plan, change) } else { operator.again(plan, &Expr::clone) };
            is_changed &= !operator.has_own_columns();
        }
        plan
    }

    /// The same query over other tables. `change` is for all expressions that are about them.
    pub fn over_tables(&self, tables: Plan, change: &dyn Fn(&Expr) -> Expr) -> Plan {
        tables.then(&self.operators(), change)
    }

    /// The same where the columns of the table have numbers that are larger by this.
    pub fn moved(&self, by: usize) -> Plan {
        self.over_tables(self.source().clone(), &|expr| expr.map_columns(&|number| number + by))
    }

    /// The same with a limit, if all that matters is how many rows there are, up to this many.
    pub fn with_at_most(self, most: usize) -> Plan {
        let Plan::Project { input, columns } = self else { unreachable!("the front end picks columns at the end") };
        let input = match *input {
            Plan::Limit { input, offset, rows } => Plan::Limit { input, offset, rows: Some(rows.map_or(most, |rows| rows.min(most))) },
            // The order makes no difference.
            Plan::Sort { input, .. } => Plan::Limit { input, offset: 0, rows: Some(most) },
            input => Plan::Limit { input: Box::new(input), offset: 0, rows: Some(most) },
        };
        Plan::Project { input: Box::new(input), columns }
    }

    /// The same operator over another input, and with other expressions.
    fn again(&self, input: Plan, change: &dyn Fn(&Expr) -> Expr) -> Plan {
        let input = Box::new(input);
        let all = |exprs: &[Expr]| exprs.iter().map(change).collect();
        match self {
            Plan::Scan { .. } | Plan::Join { .. } => unreachable!("they don't have an input"),
            Plan::Filter { predicate, .. } => Plan::Filter { input, predicate: change(predicate) },
            Plan::Aggregate { keys, sets, aggregates, .. } => {
                Plan::Aggregate { input, keys: all(keys), sets: sets.clone(), aggregates: aggregates.iter().map(|aggregate: &Aggregate| aggregate.map(change)).collect() }
            }
            Plan::Window { kept, keys, functions, .. } => {
                let functions = functions.iter().map(|function: &WindowFunction| function.map(change)).collect();
                Plan::Window { input, kept: all(kept), keys: keys.iter().map(|key| key.map(change)).collect(), functions }
            }
            Plan::Sort { keys, first_of_each, .. } => Plan::Sort { input, keys: keys.iter().map(|key| key.map(change)).collect(), first_of_each: *first_of_each },
            Plan::Limit { offset, rows, .. } => Plan::Limit { input, offset: *offset, rows: *rows },
            Plan::Project { columns, .. } => Plan::Project { input, columns: all(columns) },
        }
    }
}

/// Which columns belong to which input of a join. They are numbered one input after the other.
#[derive(Clone, Debug)]
pub struct Numbering {
    /// The number of the first input. It isn't 0 if others come before these.
    input: usize,
    /// The first column of each of them, and then the one after all.
    columns: Vec<usize>,
    types: Vec<Type>,
}

impl Numbering {
    pub fn new(inputs: &[JoinInput]) -> Self {
        Numbering::starting_at((0, 0), inputs)
    }

    /// The first input and the first column have these numbers.
    pub fn starting_at((input, column): (usize, usize), inputs: &[JoinInput]) -> Self {
        let mut next = column;
        let widths = inputs.iter().map(|input| {
            next += input.width();
            next
        });
        Numbering { input, columns: [column].into_iter().chain(widths).collect(), types: inputs.iter().flat_map(JoinInput::types).collect() }
    }

    /// The numbers of all inputs.
    pub fn inputs(&self) -> Range<usize> {
        self.input..self.input + self.columns.len() - 1
    }

    /// Those of the input and the column that would come next.
    pub fn end(&self) -> (usize, usize) {
        (self.inputs().end, *self.columns.last().expect("there's always the end"))
    }

    pub fn columns_of(&self, input: usize) -> Range<usize> {
        let position = input - self.input;
        self.columns[position]..self.columns[position + 1]
    }

    pub fn type_of(&self, column: usize) -> Type {
        self.types[column - self.columns[0]]
    }

    /// Of all columns.
    pub fn types(&self) -> &[Type] {
        &self.types
    }

    /// The input that a column belongs to.
    pub fn owner(&self, column: usize) -> usize {
        self.input + self.columns.partition_point(|first| *first <= column) - 1
    }
}

/// Only some inputs of a join.
pub struct Kept {
    pub inputs: Vec<JoinInput>,
    /// The numbers that these had before.
    pub numbers: Vec<usize>,
    before: Numbering,
    now: Numbering,
}

impl Kept {
    /// `before` is about all of these inputs. A column that says whether there's a row of a table can only be kept together with it.
    pub fn new(inputs: &[JoinInput], before: Numbering, is_kept: impl Fn(usize) -> bool) -> Self {
        let numbers: Vec<usize> = before.inputs().filter(|input| is_kept(*input)).collect();
        let mut kept = Kept { inputs: vec![], numbers, before, now: Numbering::new(&[]) };
        let input = |number: &usize| inputs[number - kept.before.input].with_table(|table| kept.input(table).expect("its table is kept as well"));
        kept.inputs = kept.numbers.iter().map(input).collect();
        kept.now = Numbering::new(&kept.inputs);
        kept
    }

    /// Of all columns.
    pub fn types(&self) -> &[Type] {
        self.now.types()
    }

    /// The new number of an input, if it's one of these.
    pub fn input(&self, before: usize) -> Option<usize> {
        self.numbers.binary_search(&before).ok()
    }

    /// The same for a column.
    pub fn column(&self, before: usize) -> Option<usize> {
        let owner = self.before.owner(before);
        Some(self.now.columns_of(self.input(owner)?).start + before - self.before.columns_of(owner).start)
    }
}

/// Some inputs of a join that are there once more, after all others.
pub struct Copied {
    /// The numbers of the original ones, in order, and of their first copy.
    numbers: Vec<usize>,
    first: usize,
    now: Numbering,
}

impl Copied {
    /// Adds the copies. The first input and the first column have the numbers in `first`.
    pub fn new(inputs: &mut Vec<JoinInput>, first: (usize, usize), numbers: Vec<usize>) -> Self {
        let mut copied = Copied { numbers, first: first.0 + inputs.len(), now: Numbering::starting_at(first, inputs) };
        let copy = |number: &usize| inputs[number - first.0].with_table(|table| copied.input(table));
        let copies: Vec<JoinInput> = copied.numbers.iter().map(copy).collect();
        inputs.extend(copies);
        copied.now = Numbering::starting_at(first, inputs);
        copied
    }

    /// The copy of an input, or its own number if there's none.
    pub fn input(&self, number: usize) -> usize {
        self.numbers.binary_search(&number).map_or(number, |position| self.first + position)
    }

    pub fn has_column(&self, column: usize) -> bool {
        self.numbers.binary_search(&self.now.owner(column)).is_ok()
    }

    /// The same for a column.
    pub fn column(&self, column: usize) -> usize {
        let owner = self.now.owner(column);
        self.now.columns_of(self.input(owner)).start + column - self.now.columns_of(owner).start
    }
}
