//! Runs a statement, one part after the other. What comes next is up to the [`Planner`], which plans the rest again after each of them. Results that
//! others need are stored in columns, as tables in memory.

use crate::{
    Cancel, Engine, MemoryColumn, MemoryTable, Options, Result, Rows, Table, Type,
    broken::catch,
    chosen::ChosenTable,
    copy::{Copy, Target},
    helping::MadeTables,
    limit::{MustFit, QueryMemory, Reservation},
    made::{Making, OnDisk},
    progression::ProgressionTable,
    record::{Detail, Scanning},
    recursion::Queue,
    spill::{Spill, SpillOptions, Store},
    union::UnionTable,
    unnest::UnnestTable,
};
use compiler::{
    Constants, Expr, ExprKind, Facts, FirstOfEach, FrontEnd, Joins, Known, OptimizerOptions, Origin, Outcome, OutputColumn, Part, Pipelines, Plan, Planner, Schema,
    Side, Source, Statement, Stored, Then, Wanted, Hashing, seed_for_file, short_names,
};
use std::{any::Any, cell::Cell, collections::HashMap, sync::Arc};

/// One in so many bytes of the memory limit is for the chunks of a stored result that all threads fill at the same time, if these can go to disk.
const CHUNKS_SHARE: usize = 32;

/// A statement while it runs.
pub struct Execution<'a> {
    engine: &'a Engine,
    /// The tables of the statement.
    tables: &'a [Arc<Table>],
    /// More tables, which some of them have made. Their numbers come after those.
    made: MadeTables,
    memory: &'a QueryMemory,
    /// For `EXPLAIN ANALYZE`: how wide the plan can be.
    explains: Option<usize>,
    /// The results that something still needs, by the numbers of their parts.
    stored: HashMap<usize, (Arc<Table>, Reservation<'a>)>,
    /// Where results go that don't fit into memory.
    on_disk: Option<Arc<Store>>,
    /// If the rows of the statement go to a file. Then its result says how many there are.
    copy: Option<&'a Copy<'a>>,
    /// Whether the rows of the statement become a table, as stored results do. Then they can go to disk.
    makes_table: bool,
    /// How much memory was taken before the statement, such as by temporary tables. These stay, so they count as stored results.
    before: usize,
    /// For the [hashes](Hashing::of_part).
    seed: u32,
}

impl<'a> Execution<'a> {
    pub fn new(engine: &'a Engine, tables: &'a [Arc<Table>], memory: &'a QueryMemory) -> Self {
        Execution { engine, tables, made: MadeTables::default(), memory, explains: None, stored: HashMap::new(), on_disk: None, copy: None, makes_table: false, before: memory.used(), seed: 0 }
    }

    pub fn copying(self, copy: Option<&'a Copy<'a>>) -> Self {
        let seed = if copy.is_some() { seed_for_file(self.tables.iter().flat_map(|table| table.versions())) } else { 0 };
        Execution { copy, seed, ..self }
    }

    pub fn making_table(self, makes_table: bool) -> Self {
        Execution { makes_table, ..self }
    }

    pub fn explaining(self, explains: Option<usize>) -> Self {
        Execution { explains, ..self }
    }

    /// Returns the rows of the statement, and the names of their columns.
    pub fn run(self, statement: &'a Statement, cancel: &Cancel) -> Result<(Rows, Vec<String>)> {
        let names = short_names(statement.tables());
        let schemas: Vec<Schema> = self.tables.iter().map(|table| table.schema()).collect();
        let Some(copy) = self.copy else { return self.run_program(&|known| statement.program(&schemas, known), &names, cancel) };
        let rows = |known: &Known| {
            let program = statement.program(&schemas, known)?;
            if program.is_only_first() {
                return Ok(program);
            }
            let (program, start) = copy.to.rows(program)?;
            copy.set_start(start);
            Ok(program)
        };
        let (rows, _) = self.run_program(&rows, &names, cancel)?;
        Ok((rows, vec!["count".into()]))
    }

    /// `names` are those of its tables.
    pub fn run_program(mut self, front_end: &FrontEnd, names: &[String], cancel: &Cancel) -> Result<(Rows, Vec<String>)> {
        let options = OptimizerOptions { takes_notes: cancel.recorder().is_some(), ..self.engine.options.optimizer.clone() };
        let source = |(number, table): (usize, &Arc<Table>)| {
            let name = names[number].clone();
            let helper = self.made.of(table, &name, self.tables.len(), options.takes_notes);
            let later = if let Table::Files(table) = &**table { table.late_columns(self.engine.options.late_from) } else { None };
            let source = Source { helper, later, ..table.source(name) };
            if options.takes_notes { source.with_columns(&table.schema()) } else { source }
        };
        let sources = self.tables.iter().enumerate().map(source).collect();
        let growing = match self.tables {
            [table] if let Table::Growing(table) = &**table => Some(table),
            _ => None,
        };
        let mut planner = Planner::new(front_end, sources, &options)?;
        if let (Some(width), Some(recorder)) = (self.explains, cancel.recorder()) {
            recorder.set_tree(planner.tree(width));
        }
        let mut was_read = false;
        loop {
            // Without knowing how large the values are, it can be impossible to plan something.
            let error = |error: compiler::Error| if growing.is_some() && !was_read { crate::Error::NeedsAllFiles } else { error.into() };
            let part = planner.next().map_err(error)?.expect("nothing else is running");
            if let Some(table) = growing.filter(|_| part.plan.count_reads(0) > 0) {
                // The files can only be read once like that.
                let is_only = !std::mem::replace(&mut was_read, true) && planner.count_reads(0) == 1;
                if !is_only || !table.is_enough_for(&part, Hashing::of_part(part.number, self.seed, self.engine.options.groups.hash_mask)) {
                    return Err(crate::Error::NeedsAllFiles);
                }
            }
            if let Some(result) = self.run_part(part, &mut planner, cancel)? {
                return Ok(result);
            }
        }
    }

    /// Returns the result of the statement if that's what this part makes.
    pub fn run_part(&mut self, mut part: Part, planner: &mut Planner, cancel: &Cancel) -> Result<Option<(Rows, Vec<String>)>> {
        let (Some(recorder), Some(mut description)) = (cancel.recorder(), part.description.take()) else { return self.run_planned(part, planner, cancel) };
        if self.copy.is_some() && matches!(part.then, Then::Return(_)) {
            let last = if description.afterwards.is_empty() { &mut description.while_reading } else { &mut description.afterwards };
            last.push("write".into());
        }
        recorder.start_part(description, planner.take_decisions());
        let number = part.number;
        let result = self.run_planned(part, planner, cancel);
        planner.was_step(number, recorder.finish_part(None));
        // What the planner makes of it belongs there as well.
        planner.take_decisions().into_iter().for_each(|decision| recorder.note(decision.into()));
        result
    }

    fn run_planned(&mut self, part: Part, planner: &mut Planner, cancel: &Cancel) -> Result<Option<(Rows, Vec<String>)>> {
        self.stored.retain(|part, _| planner.is_needed(*part));
        // A part that fails also stops everything else that has the same one.
        let own_cancel = cancel.inner();
        if let Then::Repeat { .. } = part.then {
            return self.memory.needs(MustFit::Recursion, || self.repeat(&part, planner, &own_cancel));
        }
        for (number, table) in self.tables.iter().enumerate() {
            let reads = part.plan.count_reads(number);
            if reads > 0 {
                table.will_be_read_again(planner.count_reads(number) > reads);
            }
        }
        // Without this one, others may get by with less memory.
        let is_attempt = matches!(part.then, Then::Store { unless: Some(_), .. });
        let needs_less = planner.can_need_less_memory(part.number, self.engine.options.spill.to.is_some());
        let is_large = Cell::new(false);
        // Threads make the table right away if nothing else happens with all of its rows before.
        let of_result = |columns: &[(String, Type)]| columns.iter().flat_map(|(_, ty)| ty.stored_types()).collect::<Vec<Type>>();
        let columns = match &part.then {
            _ if part.first_of_each.is_some() || part.is_repeated || part.enough.is_some() => None,
            // What a recursion adds rows to has even chunks, and so it's made once all rows are there.
            Then::Store { types, columns, unless: None, adds_to: None, grows: false } => Some((columns.clone(), types.clone(), part.large.as_ref().map(|large| large.types.clone()))),
            Then::Return(columns) if self.makes_table => {
                let types = of_result(columns);
                Some(((0..types.len()).collect(), types, part.large.as_ref().map(|large| of_result(&large.result))))
            }
            _ => None,
        };
        let making = columns.map(|(columns, types, large)| Making::new(columns, (types, large), self.memory, self.engine.options.results, self.results_on_disk(&part, &own_cancel)));
        let is_recursive = matches!(part.then, Then::Store { adds_to: Some(_), .. } | Then::Store { grows: true, .. });
        let making_rows = || self.memory.needs(is_recursive.then_some(MustFit::Recursion), || self.rows_of(&part, &is_large, making.as_ref().map(|making| making as &dyn Target), &own_cancel));
        // If it may fail, somebody else can need too much memory later.
        let before = self.memory.must_fit();
        let rows = match if is_attempt || needs_less { catch(making_rows) } else { making_rows() } {
            Ok(rows) => rows,
            Err(error) if matches!(error, crate::Error::TooMany) || is_attempt && matches!(error, crate::Error::QueryMemory(_)) => {
                self.memory.set_must_fit(before);
                planner.finished(part.number, Outcome::TooMany);
                return Ok(None);
            }
            Err(crate::Error::InVain) => {
                planner.finished(part.number, Outcome::InVain);
                return Ok(None);
            }
            Err(crate::Error::ManyPairs(pairs)) => {
                planner.finished(part.number, Outcome::ManyPairs(pairs));
                return Ok(None);
            }
            Err(crate::Error::QueryMemory(_)) if needs_less => {
                self.memory.set_must_fit(before);
                planner.needs_less_memory(part.number);
                return Ok(None);
            }
            Err(crate::Error::Compiler(error)) => return planner.failed(part.number, error).map(|()| None).map_err(Into::into),
            Err(error) => return Err(error),
        };
        let making = making.filter(|making| making.len() > 0);
        let count = making.as_ref().map_or(rows.len(), Making::len);
        cancel.recorder().inspect(|recorder| {
            let is_written = self.copy.is_some() && matches!(part.then, Then::Return(_));
            recorder.finish_part(Some(if is_written { rows.number() as usize } else { count }));
        });
        // With too many rows, it becomes a part of another query again, as it was before.
        let has_too_many = matches!(part.then, Then::Store { unless: Some(many), .. } if rows.len() >= many);
        let then = if is_large.get() && !has_too_many { planner.has_large_decimals(part.number, &part.then) } else { part.then };
        let outcome = match then {
            _ if part.enough.is_some_and(|enough| rows.len() < enough) => Outcome::TooFew,
            Then::Return(columns) => {
                let (names, types) = columns.into_iter().unzip();
                let rows = match making {
                    Some(making) => making.rows(cancel)?,
                    None => rows,
                };
                // For `COPY`, it's only how many rows there were.
                return Ok(Some((if self.copy.is_some() { rows } else { rows.with_types(types) }, names)));
            }
            // A recursion may still be running, so the planner has to know if this fails.
            Then::Constant(wanted, ty) => match value(&rows, wanted, ty) {
                Ok(value) => {
                    cancel.note(|| Detail::Value(value.to_sql(&|_| unreachable!("it's a constant"))));
                    Outcome::Constant(value)
                }
                Err(error) => return planner.failed(part.number, error).map(|()| None).map_err(Into::into),
            },
            _ if has_too_many => Outcome::TooMany,
            Then::Store { .. } if let Some(making) = making => Outcome::Stored(self.stored(part.number, making.table(cancel)?, part.numbered)),
            Then::Store { types, columns, adds_to, .. } => match self.store(part.number, rows, &columns, &types, adds_to, part.numbered) {
                Err(crate::Error::QueryMemory(_)) if is_attempt => Outcome::TooMany,
                stored => Outcome::Stored(stored?),
            },
            Then::Repeat { .. } => unreachable!("it runs in another way"),
        };
        planner.finished(part.number, outcome);
        Ok(None)
    }

    /// When the result of a part goes to disk, if it can.
    fn results_on_disk(&mut self, part: &Part, cancel: &Cancel) -> Option<OnDisk<'a>> {
        let Options { spill: SpillOptions { to, from, zstd, .. }, joins, results, threads, .. } = &self.engine.options;
        // Whoever looks for rows by their places needs all of these at once.
        let is_chosen = *from > 0 || joins.on_disk.is_none_or(|number| number.wrapping_mul(0x9e37_79b9_7f4a_7c15).rotate_left(part.number as u32 + 32) >> 63 == 0);
        let to = to.as_ref().filter(|_| !part.plan.finds_places() && is_chosen)?;
        let store = self.on_disk.get_or_insert_with(|| Store::new(to.clone(), *zstd, self.engine.io.handle(), self.memory));
        let limit = self.memory.limit();
        let stored: usize = self.stored.values().map(|(_, reservation)| reservation.bytes()).sum();
        let most = (limit / 100 * results.most_stored).saturating_sub(stored + self.before);
        Some(OnDisk { spill: Spill::of(store, self.memory, cancel), from: *from, most, largest: limit / CHUNKS_SHARE / threads })
    }

    /// Runs all rounds that are left of a recursion, see [`Queue`].
    fn repeat(&mut self, part: &Part, planner: &mut Planner, cancel: &Cancel) -> Result<Option<(Rows, Vec<String>)>> {
        let Then::Repeat { all, done, is_distinct, look_at, endless_after } = part.then else { unreachable!("it's a recursion") };
        let mut queue = Queue { execution: self, planner, cancel, part: part.number, all, done, is_distinct, look_at, endless_after, new_rows: 0, has_started: false, is_unneeded: false, result: None };
        let ran = catch(|| queue.run_plan(&part.plan, &part.names));
        let rows = queue.execution.result(all).map(MemoryTable::len);
        cancel.recorder().inspect(|recorder| _ = recorder.finish_part(rows.filter(|_| ran.is_ok())));
        let outcome = match ran {
            Ok(is_possible) => {
                if queue.result.is_some() {
                    return Ok(queue.result);
                }
                match queue.tell() {
                    Some(_) if !is_possible => Outcome::NotAtOnce,
                    Some(_) if !queue.is_unneeded => Outcome::Repeated,
                    _ => Outcome::Unneeded,
                }
            }
            // Storing all of the other tables can need more memory than joining each round with them.
            Err(crate::Error::QueryMemory(_)) if !queue.has_started => Outcome::NotAtOnce,
            Err(crate::Error::Compiler(error)) => {
                queue.tell();
                return planner.failed(part.number, error).map(|()| None).map_err(Into::into);
            }
            Err(error) => return Err(error),
        };
        planner.finished(part.number, outcome);
        Ok(None)
    }

    pub fn engine(&self) -> &'a Engine {
        self.engine
    }

    pub fn memory(&self) -> &'a QueryMemory {
        self.memory
    }

    /// The result of a part, if something still needs it.
    pub fn result(&self, part: usize) -> Option<&MemoryTable> {
        self.stored.get(&part).map(|(table, _)| if let Table::Memory(table) = &**table { table } else { unreachable!("results are in memory") })
    }

    /// Adds rows at the end of a result. See [`MemoryTable::add_rows`].
    pub fn add_rows(&mut self, to: usize, pieces: &[&[i64]], width: usize, places: &[OutputColumn]) -> Result<()> {
        let options = &self.engine.options;
        let Some((all, reservation)) = self.stored.get_mut(&to) else { return Ok(()) };
        let Some(Table::Memory(all)) = Arc::get_mut(all) else { unreachable!("results are in memory, and nothing reads them right now") };
        all.add_rows(pieces, width, places, options.rounds.few, options.threads);
        reservation.grow_to(all.bytes())
    }

    /// Keeps the strings of rows that were added to a result. They take this many bytes.
    pub fn keep_texts(&mut self, of: usize, texts: Arc<dyn Any + Send + Sync>, size: usize) -> Result<()> {
        let Some((all, reservation)) = self.stored.get_mut(&of) else { return Ok(()) };
        let Some(Table::Memory(all)) = Arc::get_mut(all) else { unreachable!("results are in memory, and nothing reads them right now") };
        all.keep(texts, size);
        reservation.grow_to(all.bytes())
    }

    /// Sets `is_large` if it ran with its [large plan](Part::large). If the result is stored, its rows can go to `making`, and then there are none here.
    fn rows_of(&self, part: &Part, is_large: &Cell<bool>, making: Option<&dyn Target>, cancel: &Cancel) -> Result<Rows> {
        let (Some(copy), Then::Return(columns)) = (self.copy, &part.then) else { return self.collected(part, is_large, making, cancel) };
        // If the part fails, it may run again in another way.
        let can_fail = || part.plan.operators().iter().any(|operator| matches!(operator, Plan::Aggregate { .. })) || part.plan.exprs().iter().any(|expr| expr.is_fallible());
        let (to, rows) = match &part.large {
            // The types of its columns aren't known before.
            Some(large) => {
                let rows = self.collected(part, is_large, None, cancel)?;
                (copy.start(if is_large.get() { &large.result } else { columns })?, rows)
            }
            None => {
                let to = copy.start(columns)?;
                let goes_on = copy.can_start_again() || !can_fail();
                let rows = self.collected(part, is_large, Some(&*to).filter(|_| goes_on), cancel)?;
                (to, rows)
            }
        };
        copy.add_rows(&*to, &rows, cancel)?;
        let count = to.finish(cancel)?;
        Ok(Rows::of_number(count as i64))
    }

    /// With `to`, there are none if they can go to the file while the part runs.
    fn collected(&self, part: &Part, is_large: &Cell<bool>, to: Option<&dyn Target>, cancel: &Cancel) -> Result<Rows> {
        let Part { number, plan, first_of_each, is_repeated, .. } = part;
        let hashing = Hashing::of_part(*number, self.seed, self.engine.options.groups.hash_mask);
        let to = to.filter(|_| first_of_each.is_none() && !is_repeated);
        let rows = match plan.source() {
            Plan::Join { .. } => self.joined_rows(part, hashing, is_large, to, cancel)?,
            _ => self.rows(part, hashing, to, cancel)?,
        };
        Ok(match *first_of_each {
            Some(FirstOfEach { columns, offset, rows: most }) => rows.first_of_each(columns, offset, most),
            None if *is_repeated => rows.repeated(),
            None => rows,
        })
    }

    /// Runs a plan that only reads a single table or a stored result. If nobody needs its rows once there are as many as its limit allows, and that's clear before, this returns
    /// [`Error::TooMany`](crate::Error::TooMany).
    fn rows(&self, Part { plan, then, names, sides: names_of_sides, .. }: &Part, hashing: Hashing, to: Option<&dyn Target>, cancel: &Cancel) -> Result<Rows> {
        let (engine, memory) = (self.engine, self.memory);
        cancel.start(|| Scanning { table: names_of_sides[0].first().unwrap_or(&names[0]).clone(), then: vec![], is_last: true, groups: None });
        Ok(match plan.source() {
            Plan::Scan { origin: Origin::Union { sides, .. }, .. } => {
                let tables: Vec<Arc<Table>> = sides.iter().map(|side| self.table(&side.origin, &side.facts)).collect();
                engine.run_tables((&tables, names_of_sides.first().map_or(&[], |names| names)), &Pipelines::over_sides(plan, sides, hashing)?, to, memory, cancel)?
            }
            Plan::Scan { origin: origin @ Origin::Unnested(_), facts } => {
                let table = self.table(origin, facts);
                let mut plan = plan.clone();
                plan.tables_mut().into_iter().for_each(|(_, facts)| *facts = table.facts());
                engine.run_table(&table, &Pipelines::new(&plan, hashing)?, to, memory, cancel)?
            }
            Plan::Scan { origin, facts } => {
                let table = self.table(origin, facts);
                match engine.run_over_extremes(&table, plan, hashing, memory, cancel)? {
                    Some(rows) => rows,
                    None => {
                        let mut pipelines = Pipelines::of_table(plan, hashing)?;
                        pipelines.scan.only_if_few = matches!(then, Then::Store { unless: Some(_), .. });
                        engine.run_table(&table, &pipelines, to, memory, cancel)?
                    }
                }
            }
            _ => unreachable!("joins run in another way"),
        })
    }

    /// The tables of a join. Sets what's known about several ones that are read as a single one. `names` are those of their [sides](Part::sides).
    pub fn tables_of(&self, plan: &mut Plan, names: &[Vec<String>]) -> Vec<Arc<Table>> {
        let table = |(number, (origin, facts)): (usize, (&mut Origin, &mut Facts))| {
            let table = match &*origin {
                Origin::Union { sides, .. } => Arc::new(self.union(sides, facts).with_names(names.get(number).map_or(&[], |names| names)).into()),
                origin => self.table(origin, facts),
            };
            if let Table::Union(_) | Table::Unnest(_) = &*table {
                *facts = table.facts();
            }
            table
        };
        plan.tables_mut().into_iter().enumerate().map(table).collect()
    }

    fn joined_rows(&self, Part { plan, names, sides, counts_pairs, filter, large, .. }: &Part, hashing: Hashing, is_large: &Cell<bool>, to: Option<&dyn Target>, cancel: &Cancel) -> Result<Rows> {
        let engine = self.engine;
        let mut known = plan.clone();
        let tables = self.tables_of(&mut known, sides);
        let joins = |plan: &Plan, filters_early: bool| Joins::new(plan, hashing, filters_early).map(|joins| joins.expect("it has a join").counting(*counts_pairs).with_filter(*filter));
        let run = |joined: &Joins, cancel: &Cancel| {
            let with_large = |rows: usize| -> Result<Option<Joins>> {
                let Some(large) = large.as_ref().filter(|large| large.is_needed(plan, rows)) else { return Ok(None) };
                cancel.note(|| Detail::LargeDecimals { rows });
                is_large.set(true);
                to.inspect(|to| to.set_large(true));
                let mut known = large.plan.clone();
                self.tables_of(&mut known, &[]);
                Ok(Some(joins(&known, joined.filters_early)?))
            };
            engine.run_joins(&tables, names, joined, &with_large, to, self.memory, cancel)
        };
        let first = joins(&known, engine.options.joins.filters_early)?;
        if !first.filters_early || first.tables.iter().all(|table| table.then.is_empty()) {
            return run(&first, cancel);
        }
        // Its error must not stop the second try, which decides whether the row with it matters.
        match run(&first, &cancel.inner()) {
            Err(crate::Error::Compiler(error)) if error.is_about_row() => {
                cancel.note(|| Detail::Retry("failed in a filter, run again with filters after joins"));
                to.map_or(Ok(()), |to| to.start_again())?;
                is_large.set(false);
                to.inspect(|to| to.set_large(false));
                run(&joins(&known, false)?, cancel)
            }
            rows => rows,
        }
    }

    fn union(&self, sides: &[Side], facts: &Facts) -> UnionTable {
        UnionTable::new(sides.iter().map(|side| (self.table(&side.origin, &side.facts), side.clone())).collect(), facts)
    }

    fn table(&self, origin: &Origin, facts: &Facts) -> Arc<Table> {
        match origin {
            Origin::Table(number) if let Some(made) = number.checked_sub(self.tables.len()) => self.made.table(made),
            Origin::Table(number) => self.tables[*number].clone(),
            Origin::Stored(part) => self.stored[part].0.clone(),
            Origin::Constants(constants) => Arc::new(constant_table(constants, facts).into()),
            Origin::Progression(of) => Arc::new(Table::Progression(ProgressionTable::new(of.clone(), facts.clone()))),
            Origin::Union { sides, .. } => Arc::new(self.union(sides, facts).into()),
            Origin::Unnested(of) => {
                let below = of.to_read();
                let types = Facts::unknown(below.columns.iter().map(|column| column.ty));
                let below = UnionTable::new(vec![(self.table(&below.origin, &below.facts), below)], &types);
                let facts = of.facts(&below.facts());
                Arc::new(UnnestTable::new(below, (**of).clone(), facts).into())
            }
            Origin::Chosen(chosen) => {
                let Table::Memory(places) = &*self.table(&chosen.by, &chosen.places) else { unreachable!("results are in memory") };
                Arc::new(Table::Chosen(ChosenTable::new(self.table(&chosen.of, facts), &places.whole_numbers(0), self.engine.options.threads)))
            }
            // Its rows come from somewhere else, so it only has columns.
            Origin::LastRound(_) => Arc::new(MemoryTable::without_rows(&[], &facts.columns.iter().map(|column| column.ty).collect::<Vec<_>>()).into()),
            Origin::Query(_) | Origin::Joined | Origin::Recursion(_) => unreachable!("a part only reads what's there"),
        }
    }

    /// Stores a result as a table. It has some of the columns with these types. With `adds_to`, its rows are also added to another one. See
    /// [`Query::numbered`](compiler::Query::numbered).
    fn store(&mut self, part: usize, rows: Rows, columns: &[usize], types: &[Type], adds_to: Option<usize>, numbered: Option<usize>) -> Result<Stored> {
        // Strings that are also added to another one are counted there.
        let size = rows.size_of_texts();
        let own = if adds_to.is_some() { 0 } else { size };
        let reservation = self.memory.reserve(rows.len() * MemoryTable::width_of(columns, types) + own)?;
        if let Some(all) = adds_to {
            self.add_rows(all, &rows.pieces().collect::<Vec<_>>(), rows.width(), rows.columns())?;
        }
        // With `LIMIT 0`, a query doesn't even run, so it has no columns.
        let mut table = MemoryTable::without_rows(if rows.columns().is_empty() { &[] } else { columns }, types);
        table.add_rows(&rows.pieces().collect::<Vec<_>>(), rows.width(), rows.columns(), self.engine.options.rounds.few, self.engine.options.threads);
        numbered.into_iter().for_each(|column| table.set_numbers(column));
        let texts = rows.into_texts();
        table.keep(texts.clone(), own);
        let mut all = None;
        if let Some(number) = adds_to {
            self.keep_texts(number, texts, size)?;
            all = self.result(number).map(MemoryTable::facts);
        }
        let stored = Stored { all, ..self.stored(part, (table, reservation), None) };
        Ok(stored)
    }

    /// The same for a table that's there already.
    fn stored(&mut self, part: usize, (mut table, reservation): (MemoryTable, Reservation<'a>), numbered: Option<usize>) -> Stored {
        numbered.into_iter().for_each(|column| table.set_numbers(column));
        let stored = Stored { facts: table.facts(), row: table.only_row(), all: None };
        self.stored.insert(part, (Arc::new(table.into()), reservation));
        stored
    }
}

impl Table {
    /// What a table is called, or if it's made of several, the one that's read first. Only if there's a record.
    pub(crate) fn first_name<'n>(&'n self, name: &'n str) -> &'n str {
        if let Table::Union(union) = self { union.first_name().map_or(name, |first| first) } else { name }
    }

    /// What the planner has to know about a table of a statement.
    pub(crate) fn source(&self, name: String) -> Source {
        let source = Source { name, is_slow: self.is_remote(), ..Source::default() };
        match self {
            Table::Memory(table) => Source { row: table.only_row(), ..source },
            Table::Files(table) => Source { is_slow: source.is_slow || table.is_text(), is_repeatable: table.is_repeatable(), has_large_decimals: true, ..source },
            Table::Growing(table) => table.first.source(source.name),
            Table::Union(_) | Table::Unnest(_) | Table::Chosen(_) | Table::Progression(_) => unreachable!("only queries have these"),
        }
    }

    /// The [versions](crate::Storage::version) of its files.
    fn versions(&self) -> Vec<Vec<u8>> {
        match self {
            Table::Files(table) => table.files().iter().map(|file| file.version()).collect(),
            _ => vec![],
        }
    }
}

/// What a subquery stands for, given its first rows.
fn value(rows: &Rows, wanted: Wanted, ty: Type) -> compiler::Result<Expr> {
    match wanted {
        Wanted::Exists => Ok(Expr::constant(!rows.is_empty() as i64, Type::Boolean)),
        Wanted::Value if rows.len() > 1 => Err(compiler::Error::SeveralRows),
        Wanted::Value => Ok(rows.first_value(ty).unwrap_or(Expr::null(ty))),
    }
}

fn constant_table(Constants { rows, columns }: &Constants, facts: &Facts) -> MemoryTable {
    let column = |(values, column): (&Vec<Expr>, &compiler::Column)| {
        let number = |value: &Expr| match value.kind {
            ExprKind::Constant(number) => Some(number),
            ExprKind::Null => None,
            _ => unreachable!("they are constants, and not {value:?}"),
        };
        let text = |value: &Expr| match &value.kind {
            ExprKind::Text(text) => Some(text.bytes().to_vec()),
            ExprKind::Null => None,
            _ => unreachable!("they are constants, and not {value:?}"),
        };
        let values = match column.ty {
            ty if ty.is_text() => MemoryColumn::text_as(ty, &values.iter().map(text).collect::<Vec<_>>()),
            ty => MemoryColumn::nullable(ty, &values.iter().map(number).collect::<Vec<_>>()),
        };
        (String::new(), values)
    };
    MemoryTable::with_rows(*rows, columns.iter().zip(&facts.columns).map(column).collect())
}
