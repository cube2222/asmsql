//! Runs a statement, one part after the other. What comes next is up to the [`Planner`], which plans the rest again after each of them. Results that
//! others need are stored in columns, as tables in memory.

use crate::{
    Cancel, Engine, MemoryColumn, MemoryTable, Result, Rows, Table, Type,
    limit::{QueryMemory, Reservation},
    union::UnionTable,
    unnest::UnnestTable,
};
use compiler::{Constants, Expr, ExprKind, Facts, FirstOfEach, FrontEnd, Joins, OptimizerOptions, Origin, Outcome, Part, Pipelines, Plan, Planner, Schema, Side, Source, Statement, Stored, Then, Wanted};
use std::{collections::HashMap, sync::Arc};

/// A statement while it runs.
pub struct Execution<'a> {
    engine: &'a Engine,
    /// The tables of the statement, and what they are called there.
    tables: &'a [Arc<Table>],
    names: &'a [String],
    memory: &'a QueryMemory,
    /// The results that something still needs, by the numbers of their parts.
    stored: HashMap<usize, (Arc<Table>, Reservation<'a>)>,
}

impl<'a> Execution<'a> {
    pub fn new(engine: &'a Engine, tables: &'a [Arc<Table>], memory: &'a QueryMemory) -> Self {
        Execution { engine, tables, names: &[], memory, stored: HashMap::new() }
    }

    /// Returns the rows of the statement, and the names of their columns.
    pub fn run(mut self, statement: &'a Statement, cancel: &Cancel) -> Result<(Rows, Vec<String>)> {
        self.names = statement.tables();
        let schemas: Vec<Schema> = self.tables.iter().map(|table| table.schema()).collect();
        self.run_program(&|known| statement.program(&schemas, known), cancel)
    }

    pub fn run_program(mut self, front_end: &FrontEnd, cancel: &Cancel) -> Result<(Rows, Vec<String>)> {
        let options = OptimizerOptions { takes_notes: self.engine.options.record, ..self.engine.options.optimizer.clone() };
        let sources = self.tables.iter().enumerate().map(|(number, table)| table.source(self.names.get(number).cloned().unwrap_or_default())).collect();
        let mut planner = Planner::new(front_end, sources, &options)?;
        // A part that fails also stops everything else that has the same one.
        let mut own_cancel = cancel.inner();
        loop {
            let part = planner.next()?.expect("nothing else is running");
            planner.take_notes().into_iter().for_each(|note| cancel.note(|| note));
            self.stored.retain(|part, _| planner.is_needed(*part));
            let rows = match self.rows_of(&part, &own_cancel) {
                Ok(rows) => rows,
                Err(crate::Error::Compiler(error)) => {
                    planner.failed(part.number, error)?;
                    own_cancel = cancel.inner();
                    continue;
                }
                Err(error) => return Err(error),
            };
            cancel.note(|| format!("part {} has {} rows", part.number, rows.len()));
            let outcome = match part.then {
                _ if part.enough.is_some_and(|enough| rows.len() < enough) => Outcome::TooFew,
                Then::Return(names) => return Ok((rows, names)),
                Then::Constant(wanted, ty) => Outcome::Constant(value(&rows, wanted, ty)?),
                Then::Store { unless: Some(many), .. } if rows.len() >= many => Outcome::TooMany,
                Then::Store { types, columns, adds_to, .. } => {
                    let mut stored = self.store(part.number, rows, &columns, &types)?;
                    stored.all = adds_to.map(|all| self.add(part.number, all)).transpose()?;
                    Outcome::Stored(stored)
                }
            };
            planner.finished(part.number, outcome);
        }
    }

    fn rows_of(&self, Part { plan, first_of_each, is_repeated, .. }: &Part, cancel: &Cancel) -> Result<Rows> {
        let rows = self.rows(plan, cancel)?;
        Ok(match *first_of_each {
            Some(FirstOfEach { columns, offset, rows: most }) => rows.first_of_each(columns, offset, most),
            None if *is_repeated => rows.repeated(),
            None => rows,
        })
    }

    /// Runs a plan that only reads tables and stored results.
    pub fn rows(&self, plan: &Plan, cancel: &Cancel) -> Result<Rows> {
        let (engine, memory, hash_mask) = (self.engine, self.memory, self.engine.options.groups.hash_mask);
        let rows = match plan.source() {
            Plan::Scan { origin: Origin::Union { sides, .. }, .. } => {
                let tables: Vec<Arc<Table>> = sides.iter().map(|side| self.table(&side.origin, &side.facts)).collect();
                engine.run_tables(&tables, &Pipelines::over_sides(plan, sides, hash_mask)?, memory, cancel)?
            }
            Plan::Scan { origin: origin @ Origin::Unnested(_), facts } => {
                let table = self.table(origin, facts);
                let mut plan = plan.clone();
                plan.tables_mut().into_iter().for_each(|(_, facts)| *facts = table.facts());
                engine.run_table(&table, &Pipelines::new(&plan, hash_mask)?, memory, cancel)?
            }
            Plan::Scan { origin, facts } => {
                let table = self.table(origin, facts);
                match engine.run_over_extremes(&table, plan, hash_mask, memory, cancel)? {
                    Some(rows) => rows,
                    None => engine.run_table(&table, &Pipelines::new(plan, hash_mask)?, memory, cancel)?,
                }
            }
            _ => self.joined_rows(plan, cancel)?,
        };
        // Constants are copied like all other values of their columns.
        Ok(rows.with_constants(plan.constant_texts()))
    }

    fn joined_rows(&self, plan: &Plan, cancel: &Cancel) -> Result<Rows> {
        let (engine, memory) = (self.engine, self.memory);
        let mut plan = plan.clone();
        let (mut tables, mut names) = (vec![], vec![]);
        for (origin, facts) in plan.tables_mut() {
            names.push(self.name(origin));
            let table = self.table(origin, facts);
            if let Table::Union(_) | Table::Unnest(_) = &*table {
                *facts = table.facts();
            }
            tables.push(table);
        }
        let joins = |filters_early: bool| Joins::new(&plan, engine.options.groups.hash_mask, filters_early).map(|joins| joins.expect("it has a join"));
        let first = joins(engine.options.joins.filters_early)?;
        if !first.filters_early || first.tables.iter().all(|table| table.then.is_empty()) {
            return engine.run_joins(&tables, &names, &first, memory, cancel);
        }
        // Its error must not stop the second try, which decides whether the row with it matters.
        match engine.run_joins(&tables, &names, &first, memory, &cancel.inner()) {
            Err(crate::Error::Compiler(error)) if error.is_about_row() => engine.run_joins(&tables, &names, &joins(false)?, memory, cancel),
            rows => rows,
        }
    }

    /// For the record.
    fn name(&self, origin: &Origin) -> String {
        match origin {
            Origin::Table(number) => self.names.get(*number).cloned().unwrap_or_default(),
            Origin::Stored(part) => format!("part {part}"),
            Origin::Union { sides, .. } => sides.iter().map(|side| self.name(&side.origin)).collect::<Vec<_>>().join(" ∪ "),
            Origin::Unnested(of) => format!("values of lists in {}", self.name(&of.side.origin)),
            _ => "constants".into(),
        }
    }

    fn table(&self, origin: &Origin, facts: &Facts) -> Arc<Table> {
        match origin {
            Origin::Table(number) => self.tables[*number].clone(),
            Origin::Stored(part) => self.stored[part].0.clone(),
            Origin::Constants(constants) => Arc::new(constant_table(constants, facts).into()),
            Origin::Union { sides, .. } => {
                let sides: Vec<(Arc<Table>, Side)> = sides.iter().map(|side| (self.table(&side.origin, &side.facts), side.clone())).collect();
                Arc::new(UnionTable::new(sides, facts).into())
            }
            Origin::Unnested(of) => {
                let below = of.below();
                let types = Facts::unknown(below.columns.iter().map(|column| column.ty));
                let below = UnionTable::new(vec![(self.table(&below.origin, &below.facts), below)], &types);
                let facts = of.facts(&below.facts());
                Arc::new(UnnestTable::new(below, (**of).clone(), facts).into())
            }
            Origin::Query(_) | Origin::Joined | Origin::Recursion(_) | Origin::LastRound(_) => unreachable!("a part only reads what's there"),
        }
    }

    /// Stores a result as a table. It has some of the columns with these types.
    fn store(&mut self, part: usize, rows: Rows, columns: &[usize], types: &[Type]) -> Result<Stored> {
        let reservation = self.memory.reserve(rows.len() * MemoryTable::width_of(columns, types))?;
        let table = MemoryTable::of_result(rows, columns, types, self.engine.options.threads);
        let stored = Stored { facts: table.facts(), row: table.only_row(), all: None };
        self.stored.insert(part, (Arc::new(table.into()), reservation));
        Ok(stored)
    }

    /// Adds the rows of a result at the end of another one, which has the same columns. Returns what's known about all of them.
    fn add(&mut self, part: usize, to: usize) -> Result<Facts> {
        let more = self.stored[&part].0.clone();
        let (all, reservation) = self.stored.get_mut(&to).expect("it's still needed");
        let (Some(Table::Memory(all)), Table::Memory(more)) = (Arc::get_mut(all), &*more) else { unreachable!("results are in memory, and nothing reads them right now") };
        reservation.add(more.size())?;
        all.append(more);
        Ok(all.facts())
    }
}

impl Table {
    /// What the planner has to know about a table of a statement.
    fn source(&self, name: String) -> Source {
        let is_slow = self.is_remote() || matches!(self, Table::Lines(_));
        match self {
            Table::Memory(table) => Source { name, is_slow, is_repeatable: true, row: table.only_row() },
            Table::Parquet(table) => Source { name, is_slow, is_repeatable: table.is_repeatable(), row: None },
            Table::Lines(table) => Source { name, is_slow, is_repeatable: table.is_repeatable(), row: None },
            Table::Union(_) | Table::Unnest(_) => unreachable!("only queries have these"),
        }
    }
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
