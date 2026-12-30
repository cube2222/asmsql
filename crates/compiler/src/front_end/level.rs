//! A query while its expressions are resolved: where its rows come from, and the subqueries that were joined with them.
//!
//! ```text
//! SELECT x, (SELECT max(y) FROM b WHERE b.k = a.k) FROM a WHERE EXISTS (SELECT * FROM c WHERE c.m = a.m)
//!
//! a  →  a Mark c on c.m = a.m  →  only the rows with a mark  →  ... Left (b, grouped by k) on b.k = a.k
//! ```
//!
//! A subquery adds columns to the rows, such as its value, or whether it has a match. The columns before that keep their numbers, so
//! what was resolved already stays right.

use super::{intervals::grouped, numbers::Number, subqueries::{Context, Outer, Values}, tables::{Inputs, inner}, types, unnest::Repeated};
use crate::{Aggregate, Expr, Facts, JoinInput, JoinKind, JoinTree, Origin, Plan, Query, Schema, Side, SortKey, Type, Unnested, WindowFunction, plan::Numbering};
use sqlparser::ast;
use std::cell::{Cell, RefCell};

pub struct Level {
    inputs: RefCell<Inputs>,
    tree: RefCell<JoinTree>,
    /// If the rows are groups, the plan that makes them. Then they are the first input.
    groups: RefCell<Option<Plan>>,
    /// The expressions with subqueries that were joined already, and what they stand for.
    joined: RefCell<Vec<(ast::Expr, Expr)>>,
    /// Whether no others can be joined anymore, because the rows were grouped.
    is_closed: Cell<bool>,
    /// Columns that stand for others.
    numbers: RefCell<Vec<Number>>,
    /// If the rows are groups for the values of an outer query, the columns of these, once they were needed.
    fetched: RefCell<Option<Vec<Expr>>>,
    /// If each row was repeated for the values of a list, and somebody needs to know which one it's for, the column that says so.
    place: RefCell<Option<Expr>>,
    /// How many of the first columns are from a query that has stored them.
    stored: Cell<Option<(usize, usize)>>,
    /// Whether there are more inputs than those in the tree, so that these rows can't be replaced by stored ones.
    is_part: bool,
}

impl Level {
    pub fn new(inputs: Inputs, tree: JoinTree) -> Self {
        Level { inputs: inputs.into(), tree: tree.into(), groups: RefCell::default(), joined: RefCell::default(), numbers: RefCell::default(), fetched: RefCell::default(), place: RefCell::default(), is_closed: Cell::new(false), stored: Cell::new(None), is_part: false }
    }

    /// For rows that are only a part of what a query reads.
    pub fn of_part(inputs: &Inputs, tree: JoinTree) -> Self {
        Level { is_part: true, ..Level::new(inputs.clone(), tree) }
    }

    /// If the values that outer rows have are one of the tables, some of them can have numbers.
    pub fn with_numbers_of(self, outer: Option<&dyn Outer>) -> Self {
        if let Some(outer) = outer
            && let Some((values, columns)) = outer.values()
            && outer.table().is_some_and(|table| self.tree.borrow().tables().contains(&table))
        {
            self.remember_numbers(values.numbers_in(columns));
        }
        self
    }

    /// Without rows. It only knows what some expressions stand for.
    pub fn of_known(joined: Vec<(ast::Expr, Expr)>) -> Self {
        Level { joined: joined.into(), is_closed: Cell::new(true), ..Level::new(Inputs::default(), JoinTree::default()) }
    }

    /// For groups, given the plan that makes them, and the types of their columns.
    pub fn of_groups(plan: Plan, types: impl Iterator<Item = Type>) -> Self {
        let mut inputs = Inputs::default();
        // It gets an origin if it's joined with something.
        let (_, tree) = inputs.add_table(Origin::Joined, unknown_rows(types));
        Level { groups: RefCell::new(Some(plan)), ..Level::new(inputs, tree) }
    }
}

/// Columns without names, about which nothing else is known.
fn unknown_rows(types: impl Iterator<Item = Type>) -> Schema {
    Schema::unknown(types.enumerate().map(|(number, ty)| (number.to_string(), ty)))
}

impl Level {
    /// Only the rows for which this is true.
    pub fn filter(&self, condition: Expr) {
        let tree = self.tree.take();
        self.tree.replace(inner([tree], Some(condition)));
    }

    pub fn close(&self) {
        self.is_closed.set(true);
    }

    pub fn is_closed(&self) -> bool {
        self.is_closed.get()
    }

    /// What an expression with a subquery stands for, if it was joined already. It can come several times, as in `SELECT` and `GROUP BY`.
    pub fn known(&self, expr: &ast::Expr) -> Option<Expr> {
        self.joined.borrow().iter().find(|(other, _)| other == expr).map(|(_, value)| value.clone())
    }

    pub fn remember(&self, expr: &ast::Expr, value: &Expr) {
        self.joined.borrow_mut().push((expr.clone(), value.clone()));
    }

    pub fn remember_place(&self, place: Option<&Expr>) {
        self.place.replace(place.cloned());
    }

    /// The number of the value that each row was repeated for, if that's the case.
    pub fn place(&self) -> Option<Expr> {
        self.place.borrow().clone()
    }

    /// Of all columns.
    pub fn types(&self) -> Vec<Type> {
        self.inputs.borrow().types()
    }

    /// For the tables of a subquery, so that their columns get the numbers after these.
    pub fn next_inputs(&self) -> Inputs {
        self.inputs.borrow().after()
    }

    /// Joins the rows with those of a subquery, which got its inputs from [`Self::next_inputs`].
    pub fn join(&self, kind: JoinKind, inputs: Inputs, right: JoinTree, on: Option<Expr>) {
        self.inputs.borrow_mut().append(inputs);
        let left = Box::new(self.tree.take());
        self.tree.replace(JoinTree::Other { kind, left, right: Box::new(right), on });
    }

    /// The same if at most one row matches. Returns something that is calculated from that row, or null without a match.
    pub fn joined_value(&self, kind: JoinKind, inputs: Inputs, right: JoinTree, on: Option<Expr>, value: Expr) -> Expr {
        let own = inputs.columns_of(&right.tables());
        self.join(kind, inputs, right.clone(), on);
        if value.is_null_without(&|column| own.contains(&column)) {
            return value;
        }
        let ty = value.ty;
        Expr::case_if_needed(self.presence(&right), value, Expr::null(ty))
    }

    /// Whether reading the rows again is faster than storing them.
    pub fn is_cheap(&self, context: &Context) -> bool {
        self.groups.borrow().is_none() && self.inputs.borrow().only_origin().is_some_and(|origin| context.is_cheap(origin))
    }

    /// Sorts the rows by these keys, and stores them together with some window functions. Returns the columns that these are. All others keep
    /// their numbers.
    pub fn sort_for(&self, context: &Context, keys: Vec<SortKey>, functions: Vec<WindowFunction>) -> Vec<Expr> {
        let (first, types) = (self.inputs.borrow().first(), self.inputs.borrow().types());
        let own = |expr: &Expr| expr.map_columns(&|column| column - first.1);
        let of_functions: Vec<Type> = functions.iter().map(WindowFunction::ty).collect();
        let input = self.plan(context);
        let plan = Plan::Window {
            kept: input.columns(&types),
            input: Box::new(input),
            keys: keys.iter().map(|key| key.map(own)).collect(),
            functions: functions.iter().map(|function| function.map(&own)).collect(),
        };
        let all = [types.clone(), of_functions.clone()].concat();
        self.replace_with(context, Query::of_all(plan, &all), first, &all);
        of_functions.into_iter().zip(first.1 + types.len()..).map(|(ty, number)| Expr::column(number, ty)).collect()
    }

    /// From now on, the rows are the stored ones of a query, whose columns have these types. Returns the number of the query.
    fn replace_with(&self, context: &Context, query: Query, first: (usize, usize), types: &[Type]) -> usize {
        let query = context.add(query);
        let mut inputs = Inputs::starting_at(first);
        let (_, tree) = inputs.add_table(Origin::Query(query), unknown_rows(types.iter().copied()));
        self.inputs.replace(inputs);
        self.tree.replace(tree);
        self.stored.set(Some((query, first.1 + types.len())));
        query
    }

    /// Replaces the rows by one for each value of some lists, or of a series. Returns the columns with the values, and one with their places if that's wanted. All others
    /// keep their numbers. With `keeps_rows`, those without any values stay.
    pub fn unnest(&self, context: &Context, repeated: &Repeated, keeps_rows: bool, has_place: bool) -> Vec<Expr> {
        let (first, types) = (self.inputs.borrow().first(), self.inputs.borrow().types());
        let query = context.add(Query::of_all(self.plan(context), &types));
        let of = Unnested {
            side: Side::whole(Origin::Query(query), Facts::unknown(types.iter().copied())),
            added: repeated.added,
            lists: repeated.lists.iter().flat_map(|list| list.clone().stored()).map(|list| list.map_columns(&|column| column - first.1)).collect(),
            together: repeated.lists.iter().map(|list| list.ty.stored_types().len()).collect(),
            keeps_rows,
            has_place,
        };
        let mut inputs = Inputs::starting_at(first);
        let (columns, tree) = inputs.add_table(Origin::Unnested(of.clone().into()), unknown_rows(of.types().into_iter()));
        self.inputs.replace(inputs);
        self.tree.replace(tree);
        self.stored.set(None);
        let mut stored = columns.supported.into_iter().skip(types.len()).map(|column| column.expr);
        let mut columns: Vec<Expr> = repeated.types(has_place).into_iter().map(|ty| Expr::each_stored(ty, &mut |_| stored.next().expect("there's one for each part"))).collect();
        columns[0] = repeated.finished(columns[0].clone());
        columns
    }

    /// Adds the aggregates of each group to its rows, where null is the same as null. Returns the columns that these are. The rows only certainly
    /// stay in the same order if `keeps_order` is set.
    pub fn join_groups(&self, context: &Context, keys: &[Expr], aggregates: &[Aggregate], keeps_order: bool) -> Vec<Expr> {
        if !self.is_cheap(context) {
            let needed = keys.iter().chain(aggregates.iter().flat_map(Aggregate::exprs)).flat_map(|expr| expr.column_numbers()).max().unwrap_or(0);
            self.store(context, needed);
        }
        let (rows, kept) = self.inputs.borrow().only(&self.tree.borrow());
        if keeps_order {
            self.inputs.borrow_mut().keep_order();
        }
        let own = |expr: &Expr| expr.map_columns(&|column| kept.column(column).expect("it's a column of these rows"));
        let types: Vec<Type> = keys.iter().map(|key| key.ty).chain(aggregates.iter().map(|aggregate| aggregate.ty())).collect();
        let groups = grouped(context, rows, keys.iter().map(own).collect(), vec![], aggregates.iter().map(|aggregate| aggregate.map(&own)).collect());
        let query = context.add(Query::of_all(groups, &types));
        let mut inputs = self.next_inputs();
        let (columns, groups) = inputs.add_table(Origin::Query(query), context.schema_of(query));
        self.inputs.borrow_mut().append(inputs);
        let mut columns: Vec<Expr> = columns.supported.into_iter().map(|column| column.expr).collect();
        let values = columns.split_off(keys.len());
        let on = keys.iter().zip(columns).map(|(key, column)| types::same_or_null(key.clone(), column)).reduce(types::and);
        self.tree.replace(inner([self.tree.take(), groups], on));
        values
    }

    /// The same if all that matters is whether there's a match. `kind` gets the number of the input for the column that says so.
    pub fn mark(&self, kind: impl FnOnce(usize) -> JoinKind, inputs: Inputs, right: JoinTree, on: Option<Expr>) -> Expr {
        self.inputs.borrow_mut().append(inputs);
        let (input, columns) = self.inputs.borrow_mut().add(JoinInput::Match);
        let left = Box::new(self.tree.take());
        self.tree.replace(JoinTree::Other { kind: kind(input), left, right: Box::new(right), on });
        Expr::column(columns.start, Type::Boolean)
    }

    /// Whether nothing has been joined with a table.
    pub fn is_only_table(&self) -> bool {
        self.tree.borrow().tables().len() == 1
    }

    /// A column that says whether there's a row of a table that was joined.
    pub fn presence(&self, tree: &JoinTree) -> Expr {
        self.inputs.borrow_mut().presence(tree)
    }

    pub fn into_parts(self) -> (Inputs, JoinTree) {
        (self.inputs.into_inner(), self.tree.into_inner())
    }

    /// The plan for the rows. Nothing is left here after that.
    pub fn plan(&self, context: &Context) -> Plan {
        let (mut inputs, tree) = (self.inputs.take(), self.tree.take());
        if let Some(groups) = self.groups.take() {
            if inputs.len() == 1 {
                // Nothing was joined with them.
                let condition = if let JoinTree::Inner { on, .. } = tree { on } else { None };
                return groups.filtered(condition);
            }
            inputs.set_origin(|types| Origin::Query(context.add(Query::of_all(groups, types))));
        }
        inputs.into_plan(tree)
    }

    /// All columns of the values that groups belong to. `keys` are the columns that say which ones these are.
    pub fn fetch(&self, context: &Context, values: &Values, keys: &[Expr]) -> Vec<Expr> {
        if let Some(columns) = &*self.fetched.borrow() {
            return columns.clone();
        }
        let same = |columns: &[Expr]| {
            let all = keys.iter().zip(columns).enumerate().map(|(number, (key, column))| values.is_same(number, key.clone(), column.clone()));
            all.reduce(types::and).expect("something tells them apart")
        };
        let columns = self.add(context, values.query, &same);
        self.remember_numbers(values.numbers_in(&columns));
        self.fetched.borrow_mut().insert(columns).clone()
    }

    /// A query that returns something for each row. Nothing is left here after that.
    pub fn returning(&self, context: &Context, columns: Vec<Expr>) -> Query {
        let names = (0..columns.len()).map(|number| number.to_string()).collect();
        Query::new(Plan::Project { input: Box::new(self.plan(context)), columns }, names)
    }

    /// Makes sure that the rows are stored, so that several queries can read them. Returns the number of the query for them, and how many
    /// columns it has. These keep their numbers.
    fn store(&self, context: &Context, needed: usize) -> (usize, usize) {
        if let Some((query, columns)) = self.stored.get().filter(|(_, columns)| needed < *columns) {
            return (query, columns);
        }
        let (first, types, only) = {
            let inputs = self.inputs.borrow();
            (inputs.first(), inputs.types(), inputs.only_query().filter(|_| matches!(*self.tree.borrow(), JoinTree::Table(_))))
        };
        if let Some(query) = only.filter(|_| self.groups.borrow().is_none()) {
            // That's the case already.
            self.stored.set(Some((query, first.1 + types.len())));
            return (query, first.1 + types.len());
        }
        let plan = self.plan(context);
        (self.replace_with(context, Query::of_all(plan, &types), first, &types), first.1 + types.len())
    }
}

/// For the values that subqueries use, see [`values_of`](super::numbers::values_of).
impl Level {
    /// The numbers that the rows have already. If one is needed for another one, it comes first.
    pub fn numbers(&self) -> Vec<Number> {
        self.numbers.borrow().clone()
    }

    /// For whoever reads the rows without them.
    pub fn forget_numbers(&self) {
        self.numbers.take();
    }

    pub fn remember_numbers(&self, numbers: impl IntoIterator<Item = Number>) {
        self.numbers.borrow_mut().extend(numbers);
    }

    /// A query that returns at least these columns of the rows, and where a column is in its result.
    pub fn stored(&self, context: &Context, columns: &[Expr]) -> (usize, Box<dyn Fn(usize) -> usize>) {
        if self.is_part {
            // This reads them once more.
            let (plan, kept) = self.inputs.borrow().only(&self.tree.borrow());
            let query = context.add(Query::of_all(plan, kept.types()));
            return (query, Box::new(move |column| kept.column(column).expect("it's a column of these rows")));
        }
        let needed = columns.iter().flat_map(|expr| expr.column_numbers()).max().unwrap_or(0);
        let first = self.inputs.borrow().first().1;
        let (query, _) = self.store(context, needed);
        (query, Box::new(move |column| column - first))
    }

    /// Stores the rows together with the number of each one, and returns its column. All others keep their numbers. That's not possible for a part of what a query reads.
    pub fn number_rows(&self, context: &Context) -> Option<Expr> {
        if self.is_part {
            return None;
        }
        let (first, mut types) = (self.inputs.borrow().first(), self.inputs.borrow().types());
        let query = Query::of_all(self.plan(context), &types).with_number(types.len());
        types.push(Type::Int64);
        self.replace_with(context, query, first, &types);
        Some(Expr::column(first.1 + types.len() - 1, Type::Int64))
    }

    /// Adds the columns of a query, which has at most one row that fits to each of these. `on` says which one that is, given its columns.
    pub fn add(&self, context: &Context, query: usize, on: &dyn Fn(&[Expr]) -> Expr) -> Vec<Expr> {
        let mut inputs = self.next_inputs();
        let (columns, tree) = inputs.add_table(Origin::Query(query), context.schema_of(query));
        let columns: Vec<Expr> = columns.supported.into_iter().map(|column| column.expr).collect();
        // If nothing uses these columns in the end, such a join is left out.
        self.join(JoinKind::Left, inputs, tree, Some(on(&columns)));
        columns
    }
}

impl Query {
    /// The same with one more column in this place, which has the number of each row.
    pub fn with_number(mut self, place: usize) -> Query {
        let mut columns = self.columns().to_vec();
        columns.insert(place, Expr::constant(0, Type::Int64));
        let names = (0..columns.len()).map(|number| number.to_string()).collect();
        self.set_columns(columns, names);
        Query { numbered: Some(place), ..self }
    }

    /// All columns of a plan that doesn't choose them yet.
    pub fn of_all(input: Plan, types: &[Type]) -> Query {
        let mut columns = input.columns(types);
        if columns.is_empty() {
            // Then only the number of rows matters, but a row can't be empty.
            columns.push(Expr::constant(1, Type::Int32));
        }
        let names = (0..types.len()).map(|number| number.to_string()).collect();
        Query::new(Plan::Project { input: Box::new(input), columns }, names)
    }
}

impl Plan {
    /// The first columns that it returns, which have these types. Those that only the conditions of joins can use are null, so that all others keep their
    /// numbers.
    fn columns(&self, types: &[Type]) -> Vec<Expr> {
        let mut columns: Vec<Expr> = types.iter().enumerate().map(|(number, ty)| Expr::column(number, *ty)).collect();
        if let Plan::Join { inputs, tree } = self {
            let (hidden, numbering) = (tree.only_matched(), Numbering::new(inputs));
            let of_hidden = |number: &usize| matches!(inputs[*number], JoinInput::Present(table) if hidden.contains(&table)) || hidden.contains(number);
            let hidden = numbering.inputs().filter(of_hidden).flat_map(|number| numbering.columns_of(number));
            hidden.filter(|column| *column < types.len()).for_each(|column| columns[column] = Expr::null(types[column]));
        }
        columns
    }
}
