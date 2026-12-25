//! Runs the queries of a statement. Subqueries that become a constant come first, and then the statement is planned again. The
//! results of the others are stored in columns, as tables in memory that later queries read.

use crate::{
    Cancel, Engine, MemoryColumn, MemoryTable, Result, Rows, Table, Type,
    limit::{QueryMemory, Reservation},
};
use compiler::{Constants, Expr, ExprKind, First, FirstOfEach, Joins, Known, Origin, Pipelines, Plan, Program, Query, Schema, Statement, SubqueryId, Wanted};
use std::{
    cell::{Cell, RefCell},
    collections::{HashMap, hash_map::Entry},
    sync::Arc,
};

/// A statement while it runs.
pub struct Execution<'a> {
    engine: &'a Engine,
    /// The tables of the statement.
    tables: &'a [Arc<Table>],
    memory: &'a QueryMemory,
    cancel: &'a Cancel,
    /// Results that can be needed by a later program.
    shared: RefCell<HashMap<SubqueryId, Stored<'a>>>,
    /// Those that several queries of this program read, by the number of the query, with how many of these haven't run yet.
    several: RefCell<HashMap<usize, (Stored<'a>, usize)>>,
    /// A subquery that failed, but maybe for no reason.
    failed: Cell<Option<SubqueryId>>,
}

/// The result of a query as a table.
#[derive(Clone)]
struct Stored<'a> {
    table: Arc<Table>,
    _reservation: Arc<Reservation<'a>>,
}

impl<'a> Execution<'a> {
    /// Returns the rows of the statement, and the names of their columns.
    pub fn run(engine: &'a Engine, statement: &Statement, tables: &'a [Arc<Table>], memory: &'a QueryMemory, cancel: &'a Cancel) -> Result<(Rows, Vec<String>)> {
        let execution = Execution { engine, tables, memory, cancel, shared: RefCell::default(), several: RefCell::default(), failed: Cell::default() };
        let schemas: Vec<Schema> = tables.iter().map(|table| table.schema()).collect();
        let mut known = Known::default();
        loop {
            let result = execution.run_program(statement, &schemas, &mut known);
            match (result, execution.failed.take()) {
                (Ok(Some(result)), _) => return Ok(result),
                (Ok(None), _) => {}
                // Then it only runs for what the query around it needs.
                (Err(_), Some(subquery)) => _ = known.failed.insert(subquery),
                (Err(error), None) => return Err(error),
            }
        }
    }

    /// Plans the statement with what's known, and runs what's possible then. Returns the result once that was everything.
    fn run_program(&self, statement: &Statement, schemas: &[Schema], known: &mut Known) -> Result<Option<(Rows, Vec<String>)>> {
        self.several.borrow_mut().clear();
        let mut program = statement.program(schemas, known)?;
        let ready: Vec<First> = program.first.extract_if(.., |first| first.is_ready).collect();
        if ready.is_empty() {
            let rows = self.rows(&program, &program.queries[program.root].plan)?;
            return Ok(Some((rows, program.queries.swap_remove(program.root).names)));
        }
        for First { query, subquery, wanted, .. } in ready {
            let rows = self.rows(&program, &program.queries[query].plan)?;
            known.values.insert(subquery, value(&rows, wanted, program.queries[query].types()[0])?);
        }
        known.results = self.shared.borrow().iter().map(|(id, stored)| (*id, stored.table.schema())).collect();
        Ok(None)
    }

    /// Runs a plan, which can read the results of others in the program. These run first.
    pub fn rows(&self, program: &Program, plan: &Plan) -> Result<Rows> {
        let (engine, mut plan, hash_mask) = (self.engine, plan.clone().with_separate_joins(), self.engine.options.groups.hash_mask);
        let mut stored = vec![];
        // What a join needs of its tables is known before they are.
        let has_results = plan.tables().iter().any(|(origin, _)| matches!(origin, Origin::Query(_) | Origin::Plan(_)));
        let joins = if has_results { Joins::new(&plan, hash_mask)? } else { None };
        for (number, (origin, schema)) in plan.tables_mut().into_iter().enumerate() {
            let conditions = joins.as_ref().map_or(&[][..], |joins| &joins.tables[number].filter);
            stored.push(self.table(program, origin, schema, conditions)?);
            if !matches!(origin, Origin::Table(_)) {
                // Now, everything is known about it.
                *schema = stored.last().expect("it was just added").table.schema();
            }
        }
        let tables: Vec<Arc<Table>> = stored.iter().map(|stored| stored.table.clone()).collect();
        let rows = match Joins::new(&plan, hash_mask)? {
            Some(joins) => engine.run_joins(&tables, &joins, self.memory, self.cancel)?,
            None => engine.run_table(&tables[0], &Pipelines::new(&plan, hash_mask)?, self.memory, self.cancel)?,
        };
        Ok(rows.with_constants(plan.constant_texts()))
    }

    /// Only the rows are needed for which some conditions are true.
    fn table(&self, program: &Program, origin: &Origin, schema: &Schema, conditions: &[Expr]) -> Result<Stored<'a>> {
        let from = |table: Arc<Table>| -> Result<Stored<'a>> { Ok(Stored { table, _reservation: Arc::new(self.memory.reserve(0)?) }) };
        match origin {
            Origin::Table(number) => from(self.tables[*number].clone()),
            Origin::Constants(constants) => from(Arc::new(constant_table(constants, schema).into())),
            Origin::Known(id) => Ok(self.shared.borrow()[id].clone()),
            Origin::Plan(plan) => self.stored(program, &plan.with_conditions(conditions), &(0..schema.columns.len()).collect::<Vec<_>>(), schema),
            Origin::Query(number) => {
                let query = &program.queries[*number];
                if let Some(stored) = query.shared.and_then(|id| self.shared.borrow().get(&id).cloned()) {
                    return Ok(stored);
                }
                if let Entry::Occupied(mut entry) = self.several.borrow_mut().entry(*number) {
                    entry.get_mut().1 -= 1;
                    return Ok(if entry.get().1 == 0 { entry.remove().0 } else { entry.get().0.clone() });
                }
                if query.shared.is_none() && query.uses == 1 && query.first_of_each.is_none() {
                    // Its plan only has some of the columns.
                    let position = |column: usize| query.outputs.binary_search(&column).expect("it's needed");
                    let conditions: Vec<Expr> = conditions.iter().map(|condition| condition.map_columns(&position)).collect();
                    return self.query(program, query, &query.plan.with_conditions(&conditions), schema);
                }
                let stored = self.query(program, query, &query.plan, schema)?;
                match query.shared {
                    Some(id) => _ = self.shared.borrow_mut().insert(id, stored.clone()),
                    None if query.uses > 1 => _ = self.several.borrow_mut().insert(*number, (stored.clone(), query.uses - 1)),
                    None => {}
                }
                Ok(stored)
            }
            Origin::Joined => unreachable!("a join reads its own tables"),
        }
    }

    /// The result of a query as a table, given its plan, which can have more conditions.
    fn query(&self, program: &Program, query: &Query, plan: &Plan, schema: &Schema) -> Result<Stored<'a>> {
        use compiler::Error::{DivisionByZero, OutOfRange, SeveralRows, SumOverflow};
        let result = self.rows(program, plan).and_then(|rows| {
            let rows = match query.first_of_each {
                Some(FirstOfEach { columns, offset, rows: most }) => rows.first_of_each(columns, offset, most),
                None => rows,
            };
            self.as_table(rows, &query.outputs, schema)
        });
        if let Err(crate::Error::Compiler(DivisionByZero | OutOfRange | SeveralRows | SumOverflow)) = &result
            && self.failed.get().is_none()
        {
            // If there's one within this one, that one failed first.
            self.failed.set(query.can_fail_without_reason);
        }
        result
    }

    /// The result of a plan as a table. The plan has some of the columns of the schema, which have these numbers there.
    fn stored(&self, program: &Program, plan: &Plan, outputs: &[usize], schema: &Schema) -> Result<Stored<'a>> {
        self.as_table(self.rows(program, plan)?, outputs, schema)
    }

    fn as_table(&self, rows: Rows, outputs: &[usize], schema: &Schema) -> Result<Stored<'a>> {
        let columns = outputs.iter().map(|number| schema.columns[*number].ty.stored().width() + 1).sum::<usize>();
        let reservation = self.memory.reserve(rows.len() * columns)?;
        let table = MemoryTable::of_result(rows, outputs, &schema.columns, self.engine.options.threads);
        Ok(Stored { table: Arc::new(table.into()), _reservation: Arc::new(reservation) })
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

fn constant_table(Constants { rows, columns }: &Constants, schema: &Schema) -> MemoryTable {
    let column = |(values, column): (&Vec<Expr>, &compiler::Column)| {
        let number = |value: &Expr| if let ExprKind::Constant(number) = value.kind { Some(number) } else { None };
        let text = |value: &Expr| if let ExprKind::Text(text) = &value.kind { Some(text.bytes().to_vec()) } else { None };
        let values = match column.ty {
            Type::Text => MemoryColumn::text(&values.iter().map(text).collect::<Vec<_>>()),
            ty => MemoryColumn::nullable(ty, &values.iter().map(number).collect::<Vec<_>>()),
        };
        (column.name.clone(), values)
    };
    MemoryTable::with_rows(*rows, columns.iter().zip(&schema.columns).map(column).collect())
}
