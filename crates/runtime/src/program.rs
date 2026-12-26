//! Runs the queries of a statement. Subqueries that become a constant come first, and then the statement is planned again. The
//! results of the others are stored in columns, as tables in memory that later queries read.

use crate::{
    Cancel, Engine, MemoryColumn, MemoryTable, Result, Rows, Table, Type,
    limit::{QueryMemory, Reservation},
    union::UnionTable,
};
use compiler::{Compared, Constants, Expr, ExprKind, Facts, First, FirstOfEach, Joins, Known, Narrowing, Origin, Pipelines, Plan, Program, Query, Schema, Side, Statement, SubqueryId, Wanted};
use std::{
    cell::{Cell, RefCell},
    collections::{HashMap, HashSet, hash_map::Entry},
    iter::repeat_with,
    sync::Arc,
};

/// How subqueries run that depend on the query around them. Anything but the default is only for tests.
#[derive(Clone, Copy, Debug, Default)]
pub struct SubqueryOptions {
    pub filters: SubqueryFilters,
    /// Whether they always run for just the values that the outer rows have, instead of all of their own keys.
    pub only_outer_values: bool,
}

/// Whether tables of the outer query filter a subquery that has the same key, and one side of `INTERSECT` or `EXCEPT` the other one.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum SubqueryFilters {
    Never,
    /// If a table has a condition that leaves few of its rows, and isn't larger than the tables of the subquery. For the others, if one side has
    /// far fewer rows.
    #[default]
    Adaptive,
    Always,
}

/// A table filters a subquery if at most one in this many of its rows are left. If more of the keys are needed, reading them again
/// costs more than it saves.
const FEW: usize = 3;

/// For `INTERSECT` and `EXCEPT`: how many times fewer rows one side has to have than the other one, so that it filters that one.
const FAR_FEWER: usize = 8;

/// A statement while it runs.
pub struct Execution<'a> {
    engine: &'a Engine,
    /// The tables of the statement.
    tables: &'a [Arc<Table>],
    memory: &'a QueryMemory,
    /// For the current program, which ends as soon as something in it fails.
    cancel: RefCell<Cancel>,
    /// Results that can be needed by a later program.
    shared: RefCell<HashMap<SubqueryId, Stored<'a>>>,
    /// The names of their columns.
    names: RefCell<HashMap<SubqueryId, Vec<String>>>,
    /// Those that several queries of this program read, by the number of the query, with how many of these haven't run yet.
    several: RefCell<HashMap<usize, (Stored<'a>, usize)>>,
    /// A subquery that failed, but maybe for no reason.
    failed: Cell<Option<SubqueryId>>,
    /// How many queries are running that others wait for. Tells the tables apart that filter them.
    depth: Cell<usize>,
}

/// What's needed of a table.
#[derive(Clone, Copy)]
struct Needed<'n, 'a> {
    /// Only rows for which these are true.
    conditions: &'n [Expr],
    /// If it's the result of a subquery, only what has a match in these.
    matches: Option<&'n Vec<Match<'a>>>,
}

/// Something that has to be the same in another table.
struct Match<'a> {
    table: Stored<'a>,
    /// First about that table, and then about the one that needs the match.
    keys: Vec<(Expr, Expr)>,
    is_null_same: bool,
}

/// The result of a query as a table.
#[derive(Clone)]
struct Stored<'a> {
    table: Arc<Table>,
    _reservations: Vec<Arc<Reservation<'a>>>,
}

impl<'a> Execution<'a> {
    fn new(engine: &'a Engine, tables: &'a [Arc<Table>], memory: &'a QueryMemory, cancel: &Cancel) -> Self {
        Execution { engine, tables, memory, cancel: cancel.inner().into(), shared: RefCell::default(), names: RefCell::default(), several: RefCell::default(), failed: Cell::default(), depth: Cell::default() }
    }

    /// Returns the rows of the statement, and the names of their columns.
    pub fn run(engine: &'a Engine, statement: &Statement, tables: &'a [Arc<Table>], memory: &'a QueryMemory, cancel: &'a Cancel) -> Result<(Rows, Vec<String>)> {
        let execution = Execution::new(engine, tables, memory, cancel);
        let schemas: Vec<Schema> = tables.iter().map(|table| table.schema()).collect();
        let is_slow = |table: &Table| table.is_remote() || matches!(table, Table::Lines(_));
        let slow_tables = tables.iter().enumerate().filter(|(_, table)| is_slow(table)).map(|(number, _)| number).collect();
        let mut known = Known { all_failed: engine.options.subqueries.only_outer_values, slow_tables, ..Known::default() };
        loop {
            let result = execution.run_program(statement, &schemas, &mut known);
            match (result, execution.failed.take()) {
                (Ok(Some(result)), _) => return Ok(result),
                (Ok(None), _) => {}
                // Then it only runs for what the query around it needs.
                (Err(_), Some(subquery)) => {
                    known.failed.insert(subquery);
                    execution.cancel.replace(cancel.inner());
                }
                (Err(error), None) => return Err(error),
            }
        }
    }

    /// Plans the statement with what's known, and runs what's possible then. Returns the result once that was everything.
    fn run_program(&self, statement: &Statement, schemas: &[Schema], known: &mut Known) -> Result<Option<(Rows, Vec<String>)>> {
        self.several.borrow_mut().clear();
        let mut program = statement.program(schemas, known)?.optimized();
        let ready: Vec<First> = program.first.extract_if(.., |first| first.is_ready).collect();
        if ready.is_empty() {
            let rows = self.rows(&program, &program.queries[program.root].plan)?;
            return Ok(Some((rows, program.queries.swap_remove(program.root).names)));
        }
        for First { query, subquery, wanted, .. } in ready {
            let rows = self.rows(&program, &program.queries[query].plan)?;
            known.values.insert(subquery, value(&rows, wanted, program.queries[query].types()[0])?);
        }
        known.results = self.shared.borrow().iter().map(|(id, stored)| (*id, Schema::new(&self.names.borrow()[id], stored.table.facts()))).collect();
        Ok(None)
    }

    /// Runs a plan, which can read the results of others in the program. These run first.
    pub fn rows(&self, program: &Program, plan: &Plan) -> Result<Rows> {
        let cancel = &self.cancel.borrow().clone();
        if let Plan::Scan { origin: Origin::Union { queries, compared }, facts } = plan.source() {
            let (tables, sides): (Vec<Stored>, Vec<Side>) = self.sides(program, queries, *compared, facts, plan.table_filter(), true)?.into_iter().unzip();
            let tables: Vec<Arc<Table>> = tables.iter().map(|stored| stored.table.clone()).collect();
            let rows = self.engine.run_tables(&tables, &Pipelines::over_sides(plan, &sides, self.engine.options.groups.hash_mask)?, self.memory, cancel)?;
            // Constants from the sides are copied like all other values of their columns.
            return Ok(rows.with_constants(plan.constant_texts()));
        }
        let (engine, mut plan, hash_mask) = (self.engine, plan.clone().with_separate_joins(), self.engine.options.groups.hash_mask);
        // What a join needs of its tables is known before they are.
        let has_results = plan.tables().iter().any(|(origin, _)| matches!(origin, Origin::Query(_) | Origin::Union { .. } | Origin::Plan(_)));
        let joins = if has_results { Joins::new(&plan, hash_mask, self.engine.options.joins.filters_early)? } else { None };
        let (mut filters, needed) = match &joins {
            Some(joins) => self.filters(program, &plan, joins)?,
            None => (HashMap::new(), HashMap::new()),
        };
        // A result that comes several times is only calculated once. So it has to have the rows that any of them needs.
        let origins: Vec<Origin> = plan.tables().into_iter().map(|(origin, _)| origin.clone()).collect();
        let mut stored: Vec<Stored> = vec![];
        for (number, (origin, facts)) in plan.tables_mut().into_iter().enumerate() {
            if let Some(table) = filters.remove(&number) {
                *facts = table.table.facts();
                stored.push(table);
                continue;
            }
            let is_same = |other: &usize| !matches!(origin, Origin::Table(_)) && origins[*other] == *origin;
            let table = match (0..number).find(is_same) {
                Some(before) => stored[before].clone(),
                None => {
                    let is_only = !(number + 1..origins.len()).any(|other| is_same(&other));
                    let conditions = joins.as_ref().filter(|_| is_only).map_or(&[][..], |joins| &joins.tables[number].filter);
                    self.table(program, origin, facts, Needed { conditions, matches: needed.get(&number).filter(|_| is_only) })?
                }
            };
            if !matches!(origin, Origin::Table(_)) {
                // Now, everything is known about it.
                *facts = table.table.facts();
            }
            stored.push(table);
        }
        let inputs = plan.numbers_of_tables();
        let only_row = |input: usize| match &*stored[inputs.binary_search(&input).ok()?].table {
            Table::Memory(table) => table.only_row(),
            _ => None,
        };
        let (plan, left) = plan.without_single_rows(&only_row);
        let tables: Vec<Arc<Table>> = inputs.iter().zip(&stored).filter(|(input, _)| left.contains(input)).map(|(_, stored)| stored.table.clone()).collect();
        let joins = |filters_early: bool| Joins::new(&plan, hash_mask, filters_early);
        let rows = match joins(engine.options.joins.filters_early)? {
            Some(first) if first.filters_early && first.tables.iter().any(|table| !table.then.is_empty()) => {
                // Its error must not stop the second try, which decides whether the row with it matters.
                match engine.run_joins(&tables, &first, self.memory, &cancel.inner()) {
                    Err(crate::Error::Compiler(error)) if error.is_about_row() => {
                        let again = joins(false)?.expect("it's still a join");
                        engine.run_joins(&tables, &again, self.memory, cancel)?
                    }
                    rows => rows?,
                }
            }
            Some(joins) => engine.run_joins(&tables, &joins, self.memory, cancel)?,
            None => match engine.run_over_extremes(&tables[0], &plan, hash_mask, self.memory, cancel)? {
                Some(rows) => rows,
                None => engine.run_table(&tables[0], &Pipelines::new(&plan, hash_mask)?, self.memory, cancel)?,
            },
        };
        Ok(rows.with_constants(plan.constant_texts()))
    }

    /// Reads the tables of a join that filter its subqueries, and returns them, together with what each subquery is filtered by. Both
    /// have the number of their table.
    fn filters(&self, program: &Program, plan: &Plan, joins: &Joins) -> Result<(HashMap<usize, Stored<'a>>, HashMap<usize, Vec<Match<'a>>>)> {
        let mode = self.engine.options.subqueries.filters;
        let tables = plan.tables();
        let is_subquery = |number: usize| match tables[number].0 {
            Origin::Query(query) => program.queries[*query].uses == 1 && program.queries[*query].shared.is_none() && !is_view(program, *query),
            _ => false,
        };
        let (mut filters, mut needed): (HashMap<usize, Stored>, HashMap<usize, Vec<Match>>) = (HashMap::new(), HashMap::new());
        let mut tried = HashSet::new();
        for Narrowing { table, subquery, keys } in joins.narrowings(&is_subquery) {
            let (Origin::Table(_), Origin::Query(query)) = (tables[table].0, tables[subquery].0) else { continue };
            let (origin, facts) = (tables[table].0, tables[table].1);
            let (rows, conditions) = (facts.estimated_rows.0, &joins.tables[table].filter);
            let is_worth_it = !conditions.is_empty() && rows <= rows_read(program, &program.queries[*query].plan);
            if mode == SubqueryFilters::Never || mode == SubqueryFilters::Adaptive && !is_worth_it {
                continue;
            }
            if tried.insert(table) {
                let first = joins.tables[table].first;
                let columns: Vec<usize> = plan.needed_columns().range(first..first + facts.columns.len()).map(|column| column - first).collect();
                let most = (mode == SubqueryFilters::Adaptive).then_some(rows / FEW + 1);
                let rows = self.rows(program, &Plan::some_rows(origin.clone(), facts.clone(), conditions, &columns, most))?;
                if most.is_none_or(|most| rows.len() < most) {
                    filters.insert(table, self.as_table(rows, &columns, facts)?);
                }
            }
            if let Some(filter) = filters.get(&table) {
                needed.entry(subquery).or_default().push(Match { table: filter.clone(), keys, is_null_same: false });
            }
        }
        Ok((filters, needed))
    }

    /// The tables that a query over the results of several others reads. If one of these only filters a table and calculates something, that's the
    /// table itself, and its result isn't stored. `all` has their columns, and only rows that pass the filter are needed. `can_fail` says whether
    /// calculating the columns of such a table may fail. If not, that has to happen before.
    fn sides(&self, program: &Program, queries: &[usize], compared: Option<Compared>, all: &Facts, needed: Option<&Expr>, can_fail: bool) -> Result<Vec<(Stored<'a>, Side)>> {
        let mut sides = vec![];
        let stored = |table: Stored<'a>| {
            let columns = all.columns.iter().enumerate().map(|(number, column)| Expr::column(number, column.ty)).collect();
            let facts = table.table.facts();
            (table, Side { facts, filter: None, columns })
        };
        let known = compared.map_or(Ok([None, None]), |compared| self.compare(program, [queries[0], queries[1]], compared, all))?;
        for (query, known) in queries.iter().map(|number| &program.queries[*number]).zip(known.into_iter().chain(repeat_with(|| None))) {
            if let Some(table) = known {
                sides.push(stored(table));
                continue;
            }
            let (filter, source) = match &query.plan {
                Plan::Project { input, .. } => match &**input {
                    Plan::Filter { input, predicate } => (Some(predicate), &**input),
                    input => (None, input),
                },
                _ => unreachable!("the front end picks columns at the end"),
            };
            // Its plan only has some of the columns.
            let own = |number: usize| query.outputs.binary_search(&number).map_or(Expr::null(Type::Int32), |position| query.columns()[position].clone());
            let columns: Vec<Expr> = (0..query.names.len()).map(own).collect();
            let whole = || {
                let conditions: Vec<Expr> = needed.map_or(vec![], |filter| filter.conjuncts().into_iter().filter(|part| !part.is_fallible()).cloned().collect());
                Ok::<_, crate::Error>(stored(self.query(program, query, &with_conditions(query, &conditions), all)?))
            };
            match source {
                Plan::Scan { origin: Origin::Union { queries, compared }, facts } if can_fail || !columns.iter().any(Expr::is_fallible) => {
                    for (table, side) in self.sides(program, queries, *compared, facts, filter, can_fail)? {
                        let of_side = |expr: &Expr| expr.with_columns(&|number| side.columns[number].clone());
                        let filter = side.filter.iter().cloned().chain(filter.map(of_side)).reduce(Expr::and);
                        sides.push((table, Side { filter, columns: columns.iter().map(of_side).collect(), ..side }));
                    }
                }
                Plan::Scan { origin, facts } if !matches!(origin, Origin::Union { .. }) && query.first_of_each.is_none() && !query.is_repeated => {
                    let table = self.table(program, origin, facts, Needed { conditions: &[], matches: None })?;
                    let side = Side { facts: table.table.facts(), filter: filter.cloned(), columns };
                    if !can_fail && side.can_fail() { sides.push(whole()?) } else { sides.push((table, side)) }
                }
                _ => sides.push(whole()?),
            }
        }
        Ok(sides)
    }

    /// For `INTERSECT` and `EXCEPT`: if one side turns out to have far fewer rows than the other one, that one only has to return those that are
    /// also on this side. Returns the results of the sides that had to run for that.
    fn compare(&self, program: &Program, numbers: [usize; 2], compared: Compared, all: &Facts) -> Result<[Option<Stored<'a>>; 2]> {
        let queries = numbers.map(|number| &program.queries[number]);
        let read = queries.map(|query| rows_read(program, &query.plan));
        let mut results = [None, None];
        let mode = self.engine.options.subqueries.filters;
        for side in if read[0] <= read[1] { [0, 1] } else { [1, 0] } {
            let (query, other) = (queries[side], 1 - side);
            let most = match mode {
                SubqueryFilters::Never => 0,
                SubqueryFilters::Adaptive => read[other] / FAR_FEWER,
                SubqueryFilters::Always => usize::MAX - 1,
            };
            if side == 1 && compared == Compared::WithFirst || most == 0 {
                continue;
            }
            let result = if !query.plan.is_about_table() {
                // It has to be stored in any case.
                self.query(program, query, &query.plan, all)?
            } else if read[side] <= most || query.plan.table_filter().is_some() {
                let rows = self.rows_of(program, query, &query.plan.clone().with_at_most(most + 1))?;
                if rows.len() > most {
                    continue;
                }
                self.as_table(rows, &query.outputs, all)?
            } else {
                continue;
            };
            results[side] = Some(result.clone());
            if result.table.facts().most_rows <= most && results[other].is_none() {
                let columns = all.columns.iter().enumerate().skip(1).map(|(number, column)| Expr::column(number, column.ty));
                let keys = columns.map(|column| (column.clone(), column)).collect();
                let matches = [Match { table: result, keys, is_null_same: true }];
                results[other] = Some(self.query_with_matches(program, queries[other], all, &[], &matches)?);
                break;
            }
        }
        Ok(results)
    }

    fn table(&self, program: &Program, origin: &Origin, facts: &Facts, needed: Needed<'_, 'a>) -> Result<Stored<'a>> {
        let Needed { conditions, matches } = needed;
        let from = |table: Arc<Table>| Ok(Stored { table, _reservations: vec![] });
        match origin {
            Origin::Table(number) => from(self.tables[*number].clone()),
            Origin::Constants(constants) => from(Arc::new(constant_table(constants, facts).into())),
            Origin::Known(id) => Ok(self.shared.borrow()[id].clone()),
            Origin::Plan(plan) => self.stored(program, &plan.with_conditions(conditions), &(0..facts.columns.len()).collect::<Vec<_>>(), facts),
            Origin::Query(number) if is_view(program, *number) => self.union(program, &[*number], None, facts, conditions),
            Origin::Query(number) => {
                let query = &program.queries[*number];
                if let Some(stored) = query.shared.and_then(|id| self.shared.borrow().get(&id).cloned()) {
                    return Ok(stored);
                }
                if let Entry::Occupied(mut entry) = self.several.borrow_mut().entry(*number) {
                    entry.get_mut().1 -= 1;
                    return Ok(if entry.get().1 == 0 { entry.remove().0 } else { entry.get().0.clone() });
                }
                if query.shared.is_none() && query.uses == 1 {
                    return self.query_with_matches(program, query, facts, conditions, matches.map_or(&[], |matches| matches));
                }
                let stored = self.query(program, query, &query.plan, facts)?;
                match query.shared {
                    Some(id) => {
                        self.names.borrow_mut().insert(id, query.names.clone());
                        self.shared.borrow_mut().insert(id, stored.clone());
                    }
                    None if query.uses > 1 => _ = self.several.borrow_mut().insert(*number, (stored.clone(), query.uses - 1)),
                    None => {}
                }
                Ok(stored)
            }
            Origin::Union { queries, compared } => self.union(program, queries, *compared, facts, conditions),
            Origin::Joined => unreachable!("a join reads its own tables"),
        }
    }

    /// The rows of several queries as a table that isn't stored, as far as that's possible.
    fn union(&self, program: &Program, queries: &[usize], compared: Option<Compared>, facts: &Facts, conditions: &[Expr]) -> Result<Stored<'a>> {
        let needed = conditions.iter().cloned().reduce(Expr::and);
        let sides = self.sides(program, queries, compared, facts, needed.as_ref(), false)?;
        let _reservations = sides.iter().flat_map(|(table, _)| table._reservations.clone()).collect();
        let union = UnionTable::new(sides.into_iter().map(|(stored, side)| (stored.table, side)).collect(), facts);
        Ok(Stored { table: Arc::new(union.into()), _reservations })
    }

    /// Runs a query that nothing else needs, so that it only has to return some rows.
    fn query_with_matches(&self, program: &Program, query: &Query, facts: &Facts, conditions: &[Expr], matches: &[Match<'a>]) -> Result<Stored<'a>> {
        // Its plan only has some of the columns.
        let position = |column: usize| query.outputs.binary_search(&column).expect("it's needed");
        let mut plan = with_conditions(query, conditions);
        let carried = query.first_of_each.map_or(0, |FirstOfEach { columns, .. }| query.names.len() - columns);
        let depth = self.depth.get();
        let id = |number: usize| (usize::MAX - depth, number);
        for (number, Match { table, keys, is_null_same }) in matches.iter().enumerate() {
            let keys = keys.iter().filter(|(_, own)| own.column_numbers().iter().all(|column| *column >= carried));
            let keys: Vec<(Expr, Expr)> = keys.map(|(outer, own)| (outer.clone(), own.map_columns(&position))).collect();
            if let Some(filtered) = plan.with_matches(Origin::Known(id(number)), table.table.facts(), &keys, *is_null_same) {
                plan = filtered;
                self.shared.borrow_mut().insert(id(number), table.clone());
            }
        }
        self.depth.set(depth + 1);
        let result = self.query(program, query, &plan, facts);
        self.depth.set(depth);
        (0..matches.len()).for_each(|number| _ = self.shared.borrow_mut().remove(&id(number)));
        result
    }

    /// The result of a query as a table, given its plan, which can have more conditions.
    fn query(&self, program: &Program, query: &Query, plan: &Plan, facts: &Facts) -> Result<Stored<'a>> {
        self.as_table(self.rows_of(program, query, plan)?, &query.outputs, facts)
    }

    fn rows_of(&self, program: &Program, query: &Query, plan: &Plan) -> Result<Rows> {
        use compiler::Error::{DivisionByZero, NoResult, NotConverted, OutOfRange, SeveralRows, SumOverflow};
        let result = self.rows(program, plan).map(|rows| match query.first_of_each {
            Some(FirstOfEach { columns, offset, rows: most }) => rows.first_of_each(columns, offset, most),
            None if query.is_repeated => rows.repeated(),
            None => rows,
        });
        if let Err(crate::Error::Compiler(DivisionByZero | NoResult(_) | NotConverted(_) | OutOfRange | SeveralRows | SumOverflow)) = &result
            && self.failed.get().is_none()
        {
            // If there's one within this one, that one failed first.
            self.failed.set(query.can_fail_without_reason);
        }
        result
    }

    /// The result of a plan as a table. The facts are about all columns that it could have, and the plan has these.
    fn stored(&self, program: &Program, plan: &Plan, outputs: &[usize], facts: &Facts) -> Result<Stored<'a>> {
        self.as_table(self.rows(program, plan)?, outputs, facts)
    }

    /// A result as a table. The facts are about all columns that it could have, and it has these.
    fn as_table(&self, rows: Rows, outputs: &[usize], facts: &Facts) -> Result<Stored<'a>> {
        let columns = outputs.iter().map(|number| facts.columns[*number].ty.stored().width() + 1).sum::<usize>();
        let reservation = self.memory.reserve(rows.len() * columns)?;
        let table = MemoryTable::of_result(rows, outputs, &facts.columns.iter().map(|column| column.ty).collect::<Vec<_>>(), self.engine.options.threads);
        Ok(Stored { table: Arc::new(table.into()), _reservations: vec![Arc::new(reservation)] })
    }
}

/// Runs a plan over tables, which are numbered as in there.
#[cfg(test)]
pub fn run_plan(engine: &Engine, plan: &Plan, tables: &[Arc<Table>], memory: &QueryMemory, cancel: &Cancel) -> Result<Rows> {
    Execution::new(engine, tables, memory, cancel).rows(&Program { queries: vec![], root: 0, first: vec![] }, plan)
}

/// The plan of a query with more conditions, which are about its columns.
fn with_conditions(query: &Query, conditions: &[Expr]) -> Plan {
    // If only the first rows count for each value that it carries, all others have to stay until then.
    if query.first_of_each.is_some() {
        return query.plan.clone();
    }
    // Its plan only has some of the columns.
    let position = |column: usize| query.outputs.binary_search(&column).expect("it's needed");
    query.plan.with_conditions(&conditions.iter().map(|condition| condition.map_columns(&position)).collect::<Vec<_>>())
}

/// Whether a query only reads the rows of a `UNION ALL`, filters them and calculates something, and nothing else needs its result. Then the join
/// can do that, and looking up rows in its other tables rules out the same ones as filtering the query by them.
fn is_view(program: &Program, number: usize) -> bool {
    let Query { plan, uses, shared, first_of_each, is_repeated, .. } = &program.queries[number];
    let is_union = matches!(plan.source(), Plan::Scan { origin: Origin::Union { compared: None, .. }, .. });
    is_union && plan.is_about_table() && *uses == 1 && shared.is_none() && first_of_each.is_none() && !is_repeated
}

/// How many rows the largest table has that a plan reads.
fn rows_read(program: &Program, plan: &Plan) -> usize {
    let rows = |(origin, facts): (&Origin, &Facts)| match origin {
        Origin::Query(_) | Origin::Union { .. } => origin.queries().iter().map(|number| rows_read(program, &program.queries[*number].plan)).max().unwrap_or(0),
        Origin::Plan(plan) => rows_read(program, plan),
        _ => facts.estimated_rows.0,
    };
    plan.tables().into_iter().map(rows).max().unwrap_or(0)
}

/// What a subquery stands for, given its first rows.
fn value(rows: &Rows, wanted: Wanted, ty: Type) -> Result<Expr> {
    match wanted {
        Wanted::Exists => Ok(Expr::constant(!rows.is_empty() as i64, Type::Boolean)),
        Wanted::Value if rows.len() > 1 => Err(compiler::Error::SeveralRows.into()),
        Wanted::Value => Ok(rows.first_value().unwrap_or(Expr::null(ty))),
    }
}

fn constant_table(Constants { rows, columns }: &Constants, facts: &Facts) -> MemoryTable {
    let column = |(values, column): (&Vec<Expr>, &compiler::Column)| {
        let number = |value: &Expr| if let ExprKind::Constant(number) = value.kind { Some(number) } else { None };
        let text = |value: &Expr| if let ExprKind::Text(text) = &value.kind { Some(text.bytes().to_vec()) } else { None };
        let values = match column.ty {
            ty if ty.is_text() => MemoryColumn::text_as(ty, &values.iter().map(text).collect::<Vec<_>>()),
            ty => MemoryColumn::nullable(ty, &values.iter().map(number).collect::<Vec<_>>()),
        };
        (String::new(), values)
    };
    MemoryTable::with_rows(*rows, columns.iter().zip(&facts.columns).map(column).collect())
}
