//! Filters a subquery by a table of the query around it.
//!
//! ```text
//! SELECT ... FROM part, lineitem WHERE p_brand = 'Brand#23' AND l_quantity < (SELECT avg(l_quantity) FROM lineitem WHERE l_partkey = p_partkey)
//!
//! part with the condition  →  its keys filter `lineitem`  →  the averages for these parts  →  the join with the other tables
//! ```
//!
//! That's only worth it if few rows of the table are left. To find out, they are collected before anything else runs, but only up to the number
//! where it's not worth it anymore. If the first ones show that there will be too many, it stops even earlier, because then the table has to be read again. The same
//! goes for `INTERSECT` and `EXCEPT`, where one side can filter the other one.

use super::{Optimization, Planner, SubqueryFilters, combined::Combined, joins::{Connections, JoinKey, without_failing}};
use crate::{Compared, Comparison, Expr, Facts, JoinInput, JoinKind, JoinTree, Origin, Plan, Query, Side, Type, plan::Numbering, plan::become_exact};
use std::collections::HashSet;

/// A table filters a subquery if at most one in this many of its rows are left. If more of the keys are needed, reading them again
/// costs more than it saves.
pub const FEW: usize = 3;

/// For `INTERSECT` and `EXCEPT`: how many times fewer rows one side has to have than the other one, so that it filters that one.
const FAR_FEWER: usize = 8;

/// What should run before the queries that another one reads.
pub enum First {
    Attempt(Attempt),
    /// One of these queries.
    Query(usize),
}

/// Some rows that filter others if there turn out to be few of them.
pub struct Attempt {
    /// The query that reads all of them.
    pub reader: usize,
    pub(super) place: Place,
    pub plan: Plan,
    /// Its columns are these ones of the table, whose types are known for all.
    pub columns: Vec<usize>,
    pub types: Vec<Type>,
    /// If there are as many as this, that's too many.
    pub most: Option<usize>,
}

/// Which rows of the reader these are.
#[derive(Clone, Copy)]
pub(super) enum Place {
    /// Those of a table that pass its filter. By the position among the tables of the plan.
    Table(usize),
    /// Those of one side of `INTERSECT` or `EXCEPT`.
    Side(usize),
    /// The different [keys of periods](super::combined).
    Keys(Combined),
    /// Before that, how long some of these periods are.
    Length,
}

/// A table of a join that can filter another one, which is the result of a subquery. Both are numbered as in [`Connections::tables`].
#[derive(Clone, Debug)]
pub struct Narrowing {
    pub table: usize,
    pub subquery: usize,
    /// What has to be the same in both, first about the table.
    pub keys: Vec<(Expr, Expr)>,
}

impl Connections {
    /// Whether a table filters another one by a key that both have.
    pub(super) fn can_narrow(&self, table: usize, other: usize) -> bool {
        let can_filter = |(number, key): (usize, &JoinKey)| key.of.contains_key(&table) && key.of.get(&other).is_some_and(|other| !other.is_fallible()) && self.can_filter(table, other, number);
        self.keys.iter().enumerate().any(can_filter)
    }

    /// All of them, given which tables are the results of subqueries.
    pub(super) fn narrowings(&self, is_subquery: &dyn Fn(usize) -> bool) -> Vec<Narrowing> {
        let (subqueries, tables): (Vec<usize>, Vec<usize>) = (0..self.tables.len()).partition(|table| is_subquery(*table));
        let pairs = subqueries.iter().flat_map(|subquery| tables.iter().map(move |table| (*subquery, *table)));
        let narrowing = |(subquery, table): (usize, usize)| {
            let keys = self.keys.iter().enumerate().filter(|(number, _)| self.can_filter(table, subquery, *number));
            let keys = keys.filter_map(|(_, key)| Some((key.of.get(&table)?.clone(), key.of.get(&subquery)?.clone())));
            // The subquery itself may rule out the rows for which one fails.
            let keys: Vec<(Expr, Expr)> = keys.filter(|(_, of_subquery)| !of_subquery.is_fallible()).collect();
            (!keys.is_empty()).then_some(Narrowing { table, subquery, keys })
        };
        pairs.filter_map(narrowing).collect()
    }
}

impl Planner<'_> {
    pub(super) fn can_narrow(&self) -> bool {
        self.options.filters != SubqueryFilters::Never && !self.options.without.contains(&Optimization::Narrowing)
    }

    /// What should run before anything that a query reads.
    pub(super) fn attempt(&self, number: usize) -> Option<First> {
        if let Some(table) = self.states[number].reads_first {
            return self.some_rows_of(number, table, None).map(First::Attempt);
        }
        if !self.can_narrow() {
            return None;
        }
        match self.program.queries[number].plan.source() {
            Plan::Join { .. } => self.small_table(number).or_else(|| self.keys_of_periods(number)).map(First::Attempt),
            Plan::Scan { origin: Origin::Union { sides, compared: Some(compared) }, .. } => self.small_side(number, [&sides[0], &sides[1]], *compared),
            _ => None,
        }
    }

    /// A filtered table of a join that has a key in common with a subquery.
    fn small_table(&self, number: usize) -> Option<Attempt> {
        let (plan, connections) = (&self.program.queries[number].plan, self.states[number].connections.as_ref()?);
        let tables = plan.tables();
        for Narrowing { table, subquery, .. } in connections.narrowings(&self.are_subqueries(plan)) {
            let ((Origin::Table(_), facts), (Origin::Query(query), of_subquery)) = (tables[table], tables[subquery]) else { continue };
            // Nothing can be filtered before a single group.
            if of_subquery.most_rows <= 1 {
                continue;
            }
            let (rows, conditions, work) = (facts.estimated_rows.0, &connections.tables[table].filter, self.work_of(*query));
            let is_adaptive = self.options.filters == SubqueryFilters::Adaptive;
            let is_worth_it = !conditions.is_empty() && rows <= work.rows;
            if is_adaptive && !is_worth_it {
                continue;
            }
            let most = is_adaptive.then_some((rows / FEW).min(work.most_filtering) + 1);
            if let Some(attempt) = self.some_rows_of(number, table, most).filter(|attempt| !self.is_large(&attempt.plan)) {
                return Some(attempt);
            }
        }
        None
    }

    /// The rows of a table that pass its own conditions, if there are fewer than `most`.
    fn some_rows_of(&self, number: usize, table: usize, most: Option<usize>) -> Option<Attempt> {
        let (plan, connections) = (&self.program.queries[number].plan, self.states[number].connections.as_ref()?);
        let (origin, facts) = plan.tables()[table];
        let range = plan.columns_of_tables().swap_remove(table);
        let columns: Vec<usize> = plan.needed_columns().range(range.clone()).map(|column| column - range.start).collect();
        let some_rows = Plan::some_rows(origin.clone(), facts.clone(), &connections.tables[table].filter, &columns, most);
        let types = facts.columns.iter().map(|column| column.ty).collect();
        Some(Attempt { reader: number, place: Place::Table(table), plan: some_rows, columns, types, most })
    }

    /// Which tables of a plan are the results of queries that only have to return the rows that are needed there.
    pub(super) fn are_subqueries(&self, plan: &Plan) -> impl Fn(usize) -> bool {
        let is_subquery = |(origin, _): &(&Origin, &Facts)| matches!(origin, Origin::Query(query) if self.uses(*query) == 1 && !self.is_fixed(*query));
        let all: Vec<bool> = plan.tables().iter().map(is_subquery).collect();
        move |table| all[table]
    }

    /// One side of `INTERSECT` or `EXCEPT` that may have far fewer rows than the other one.
    fn small_side(&self, number: usize, sides: [&Side; 2], compared: Compared) -> Option<First> {
        let read = sides.map(|side| self.rows_of(&side.origin, &side.facts));
        for number_of_side in if read[0] <= read[1] { [0, 1] } else { [1, 0] } {
            let (side, most) = (sides[number_of_side], self.most_of_side(read[1 - number_of_side]));
            if number_of_side == 1 && compared == Compared::WithFirst || most == 0 {
                continue;
            }
            let side = match side.origin {
                Origin::Query(query) => match self.as_side(query) {
                    Some(own) => side.over(&own),
                    // It has to be stored in any case.
                    None => return Some(First::Query(query)),
                },
                _ => side.clone(),
            };
            match side.origin {
                // That was used already.
                Origin::Stored(_) if side.is_whole() => {}
                _ if read[number_of_side] <= most || side.filter.is_some() => {
                    let most = most.saturating_add(1);
                    let plan = side.plan().with_at_most(most);
                    if !self.is_large(&plan) {
                        if let Some(query) = plan.queries().first() {
                            return Some(First::Query(*query));
                        }
                        // All of its columns are compared.
                        let (columns, types) = (0..side.columns.len(), side.columns.iter().map(|column| column.ty).collect());
                        return Some(First::Attempt(Attempt { reader: number, place: Place::Side(number_of_side), plan, columns: columns.collect(), types, most: Some(most) }));
                    }
                }
                _ => {}
            }
        }
        None
    }

    /// How many rows a side may have so that it filters the other one, which reads this many.
    fn most_of_side(&self, read: usize) -> usize {
        match self.options.filters {
            SubqueryFilters::Never => 0,
            SubqueryFilters::Adaptive => read / FAR_FEWER,
            SubqueryFilters::Always => usize::MAX - 1,
        }
    }

    /// Uses the rows of an attempt, which are stored now.
    pub(super) fn succeeded(&mut self, Attempt { reader, place, .. }: Attempt, part: usize) {
        let (facts, columns) = (self.results[&part].stored.facts.clone(), self.results[&part].columns.clone());
        match place {
            Place::Keys(combined) => return self.combine(reader, combined, part),
            Place::Length => return self.know_length(reader, part),
            Place::Table(_) | Place::Side(_) => {}
        }
        if let Place::Table(table) = place {
            let plan = &self.program.queries[reader].plan;
            let connections = self.states[reader].connections.as_ref().expect("nothing has changed since then");
            let origins: Vec<Origin> = plan.tables().into_iter().map(|(origin, _)| origin.clone()).collect();
            let narrowings = connections.narrowings(&self.are_subqueries(plan));
            for Narrowing { subquery, keys, .. } in narrowings.into_iter().filter(|narrowing| narrowing.table == table) {
                let Origin::Query(query) = origins[subquery] else { unreachable!("it's a subquery") };
                self.narrow(query, part, &keys, false);
            }
        }
        let query = &mut self.program.queries[reader];
        let mut tables = query.plan.tables_mut();
        match place {
            Place::Table(table) => {
                *tables[table].0 = Origin::Stored(part);
                become_exact(&mut tables[table].1, &facts, &columns);
            }
            Place::Side(number) => {
                let (Origin::Union { sides, .. }, known) = &mut tables[0] else { unreachable!("it has sides") };
                let mut known = known.clone();
                become_exact(&mut known, &facts, &columns);
                sides[number] = Side::whole(Origin::Stored(part), known);
            }
            Place::Keys(_) | Place::Length => unreachable!("that's done already"),
        }
        (self.states[reader].connections, self.states[reader].reads_first) = (None, None);
    }

    /// If one side of `INTERSECT` or `EXCEPT` is stored, and has few rows, only those of the other side matter that are also there. If neither of them can have
    /// few rows, they are like those of a `UNION ALL` from then on.
    pub(super) fn narrow_side(&mut self, number: usize) -> bool {
        let Plan::Scan { origin: Origin::Union { sides, compared: Some(compared) }, .. } = self.program.queries[number].plan.source() else { return false };
        let (sides, compared) = (sides.clone(), *compared);
        // Without any rows on one of them, there's nothing to compare.
        let is_over = sides.iter().any(|side| side.facts.most_rows == 0);
        for number_of_side in [0, 1].into_iter().filter(|_| !is_over) {
            let (side, other) = (&sides[number_of_side], &sides[1 - number_of_side]);
            let Origin::Stored(part) = side.origin else { continue };
            let is_possible = side.is_whole() && !(number_of_side == 1 && compared == Compared::WithFirst);
            let is_done = other.is_whole() && matches!(other.origin, Origin::Stored(_));
            if !is_possible || is_done || side.facts.most_rows > self.most_of_side(self.rows_of(&other.origin, &other.facts)) {
                continue;
            }
            let columns = side.columns.iter().enumerate().skip(1).map(|(number, column)| Expr::column(number, column.ty));
            let keys: Vec<(Expr, Expr)> = columns.map(|column| (column.clone(), column)).collect();
            if let Origin::Query(query) = other.origin.clone()
                && other.is_whole()
            {
                assert_eq!(self.uses(query), 1, "each side has a query of its own, so nobody else needs the other rows");
                let is_new = !self.states[query].narrowed_by.contains(&part);
                if is_new && self.narrow(query, part, &keys, true) {
                    return true;
                }
                continue;
            }
            // It gets a query of its own.
            let Some(plan) = other.plan().with_matches(Origin::Stored(part), side.facts.clone(), &keys, true) else { continue };
            let query = Query::new(plan, (0..other.columns.len()).map(|number| number.to_string()).collect());
            let facts = Facts::unknown(query.types());
            let query = self.add(query);
            self.states[query].narrowed_by.push(part);
            let Plan::Scan { origin: Origin::Union { sides, .. }, .. } = self.program.queries[number].plan.source_mut() else { unreachable!("it has sides") };
            sides[1 - number_of_side] = Side::whole(Origin::Query(query), facts);
            return true;
        }
        if !is_over && self.small_side(number, [&sides[0], &sides[1]], compared).is_some() {
            return false;
        }
        let Plan::Scan { origin: Origin::Union { compared, .. }, .. } = self.program.queries[number].plan.source_mut() else { unreachable!("it has sides") };
        *compared = None;
        true
    }

    /// Only keeps the rows of a query that have a match in a result. Nothing changes if that isn't possible.
    pub(super) fn narrow(&mut self, number: usize, part: usize, keys: &[(Expr, Expr)], is_null_same: bool) -> bool {
        let query = &self.program.queries[number];
        // If only the first rows count for each value that it carries, all others have to stay until then.
        let carried = query.first_of_each.map_or(0, |first| query.names.len() - first.columns);
        let keys = keys.iter().filter(|(_, own)| own.column_numbers().iter().all(|column| *column >= carried));
        // Its plan only has some of the columns.
        let position = |column: usize| query.outputs.binary_search(&column).expect("it's needed");
        // That result can have rows that the query around it rules out. Nothing may fail for these, so they just don't have a match. For all others, the same key is calculated there again.
        let keys: Vec<(Expr, Expr)> = keys.filter_map(|(outer, own)| Some((without_failing(outer)?, own.map_columns(&position)))).collect();
        let Some(plan) = query.plan.with_matches(Origin::Stored(part), self.results[&part].stored.facts.clone(), &keys, is_null_same) else { return false };
        let before = std::mem::replace(&mut self.program.queries[number].plan, plan);
        self.states[number].connections = None;
        self.states[number].narrowed_by.push(part);
        if !is_null_same {
            self.remember_filter(number, part, &before);
        }
        true
    }

    /// Whether an attempt with these rows has shown already that there are too many of them.
    pub(super) fn is_large(&self, plan: &Plan) -> bool {
        plan.rows_and_limit().is_some_and(|(rows, limit)| self.large.iter().any(|(other, more)| *more >= limit && other == rows))
    }

    /// How many rows the largest table has that a plan reads.
    pub(super) fn rows_read(&self, plan: &Plan) -> usize {
        plan.tables().into_iter().map(|(origin, facts)| self.rows_of(origin, facts)).max().unwrap_or(0)
    }

    pub(super) fn rows_of(&self, origin: &Origin, facts: &Facts) -> usize {
        self.rows_of_others(origin, facts, &mut HashSet::new())
    }

    /// The same without the queries that were seen already. Many can read the same one, and going through it for each of them would take far too long if that happens on
    /// several levels.
    fn rows_of_others(&self, origin: &Origin, facts: &Facts, seen: &mut HashSet<usize>) -> usize {
        match origin {
            Origin::Query(number) if !seen.insert(*number) => 0,
            Origin::Query(number) => self.program.queries[*number].plan.tables().into_iter().map(|(origin, facts)| self.rows_of_others(origin, facts, seen)).max().unwrap_or(0),
            Origin::Union { sides, .. } => sides.iter().map(|side| self.rows_of_others(&side.origin, &side.facts, seen)).max().unwrap_or(0),
            _ => facts.estimated_rows.0,
        }
    }
}

impl Plan {
    /// The same rows, but only those that have a match in another table. Each key is something about that table, and what has to be the
    /// same in the result of this plan. `is_null_same` says whether null has a match in null. Returns `None` if this can't be known before the
    /// rows are grouped or counted.
    fn with_matches(&self, origin: Origin, facts: Facts, keys: &[(Expr, Expr)], is_null_same: bool) -> Option<Plan> {
        let own = |own: &Expr| self.before_grouping(own.clone()).filter(|own| !own.columns().is_empty());
        let keys: Vec<(&Expr, Expr)> = keys.iter().filter_map(|(outer, key)| Some((outer, own(key)?))).collect();
        if keys.is_empty() {
            return None;
        }
        let mut plan = self.clone();
        let condition = plan.take_filter();
        let (mut inputs, tree) = match plan.source().clone() {
            Plan::Scan { origin, facts } => (vec![JoinInput::Table { origin, facts, keeps_order: false }], JoinTree::Table(0)),
            Plan::Join { inputs, tree } => (inputs, tree),
            _ => unreachable!("it starts with tables"),
        };
        let (_, first) = Numbering::new(&inputs).end();
        let same = |(outer, own): (&Expr, Expr)| {
            let [own, outer] = [own, outer.map_columns(&|column| column + first)].map(Expr::ordered);
            let are_null = own.clone().is_null().and(outer.clone().is_null());
            let same = if own.ty.is_text() { Expr::compare_texts(Comparison::Eq, own, outer) } else { Expr::compare(Comparison::Eq, own, outer) };
            if is_null_same { same.or(are_null) } else { same }
        };
        let on = keys.into_iter().map(same).reduce(Expr::and);
        inputs.push(JoinInput::Table { origin, facts, keeps_order: false });
        let left = match condition {
            Some(condition) => tree.filtered(condition),
            None => tree,
        };
        let tree = JoinTree::Other { kind: JoinKind::Semi, left: Box::new(left), right: Box::new(JoinTree::Table(inputs.len() - 1)), on };
        *plan.source_mut() = Plan::Join { inputs, tree };
        Some(plan)
    }

    /// An expression about the columns of the result, in terms of the tables. `None` if it's about aggregates or window functions, or if there's a
    /// limit.
    pub(super) fn before_grouping(&self, expr: Expr) -> Option<Expr> {
        match self {
            Plan::Scan { .. } | Plan::Join { .. } => Some(expr),
            Plan::Limit { .. } => None,
            Plan::Filter { input, .. } | Plan::Sort { input, .. } => input.before_grouping(expr),
            Plan::Project { input, columns } => input.before_grouping(expr.with_columns(&|number| columns[number].clone())),
            Plan::Aggregate { input, keys, sets, .. } => {
                let is_about_keys = expr.column_numbers().iter().all(|number| *number < keys.len() && sets.iter().all(|set| set.contains(number)));
                is_about_keys.then(|| expr.with_columns(&|number| keys[number].clone())).and_then(|expr| input.before_grouping(expr))
            }
            Plan::Window { input, .. } => self.about_partitions(&expr).and_then(|expr| input.before_grouping(expr)),
        }
    }

    /// Removes the filter right after a table.
    fn take_filter(&mut self) -> Option<Expr> {
        match self {
            Plan::Filter { input, predicate } if matches!(**input, Plan::Scan { .. }) => {
                let predicate = predicate.clone();
                *self = (**input).clone();
                Some(predicate)
            }
            Plan::Scan { .. } | Plan::Join { .. } => None,
            Plan::Filter { input, .. } | Plan::Aggregate { input, .. } | Plan::Window { input, .. } | Plan::Sort { input, .. } | Plan::Limit { input, .. } | Plan::Project { input, .. } => input.take_filter(),
        }
    }

    /// What comes before the limit of an attempt, and how many rows that allows. `None` if it doesn't have one.
    pub(super) fn rows_and_limit(&self) -> Option<(&Plan, usize)> {
        let Some(Plan::Limit { input, rows: Some(rows), .. }) = self.input() else { return None };
        Some((input, *rows))
    }

    /// The rows of a table that pass some conditions, or some of these if there are more than `most`. Only with these of its columns.
    fn some_rows(origin: Origin, facts: Facts, conditions: &[Expr], columns: &[usize], most: Option<usize>) -> Plan {
        let mut columns: Vec<Expr> = columns.iter().map(|number| Expr::column(*number, facts.columns[*number].ty)).collect();
        if columns.is_empty() {
            // Then only the number of rows matters, but a row can't be empty.
            columns.push(Expr::constant(1, Type::Int32));
        }
        let rows = Plan::Scan { origin, facts }.filtered(conditions.iter().cloned().reduce(Expr::and));
        let input = if most.is_some() { Plan::Limit { input: Box::new(rows), offset: 0, rows: most } } else { rows };
        Plan::Project { input: Box::new(input), columns }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Statement, Zone, optimizer::tests::program};

    #[test]
    fn tables_that_can_filter_a_subquery() {
        let found = |rest: &str| {
            let sql = format!("SELECT a.x, (SELECT max(x) FROM b WHERE b.k = a.k) {rest}");
            let (program, names) = (program(&sql), Statement::new(&sql, Zone::utc(), &[]).unwrap().tables().to_vec());
            let plan = &program.queries[program.root].plan;
            let tables = plan.tables();
            let narrowings = Connections::of(plan).narrowings(&|table| matches!(tables[table].0, Origin::Query(_)));
            let mut found: Vec<&str> = narrowings.iter().map(|narrowing| if let Origin::Table(number) = tables[narrowing.table].0 { &names[*number][..] } else { panic!("{narrowing:?}") }).collect();
            found.sort();
            found.join(" ")
        };
        assert_eq!(found("FROM a"), "a");
        assert_eq!(found("FROM a JOIN c ON a.k = c.k"), "a c");
        assert_eq!(found("FROM a JOIN c ON a.x = c.x"), "a");
        assert_eq!(found("FROM a WHERE EXISTS (SELECT * FROM c WHERE c.k = a.k)"), "a c");
        // Rows of `a` without a match in these still need the subquery.
        assert_eq!(found("FROM a LEFT JOIN c ON a.k = c.k"), "a");
        assert_eq!(found("FROM a WHERE NOT EXISTS (SELECT * FROM c WHERE c.k = a.k)"), "a");
        assert_eq!(found(", EXISTS (SELECT * FROM c WHERE c.k = a.k) FROM a"), "a");
    }

    #[test]
    fn where_matches_are_looked_up() {
        let facts = Facts::unknown([Type::Int64]);
        let filtered = |sql: &str, column: usize| {
            let mut program = program(sql);
            let key = Expr::column(0, Type::Int64);
            program.queries.swap_remove(program.root).plan.with_matches(Origin::Stored(0), facts.clone(), &[(key, Expr::column(column, Type::Int64))], false)
        };
        let plan = filtered("SELECT k, max(x) FROM b WHERE x > 5 GROUP BY k", 0).unwrap();
        let Plan::Join { inputs, tree: JoinTree::Other { kind: JoinKind::Semi, left, right, on: Some(on) } } = plan.source() else { panic!("{plan:?}") };
        assert_eq!((inputs.len(), &**right), (2, &JoinTree::Table(1)));
        assert_eq!(*on, Expr::compare(Comparison::Eq, Expr::column(0, Type::Int64), Expr::column(2, Type::Int64)));
        let condition = Expr::compare(Comparison::Gt, Expr::column(1, Type::Int64), Expr::constant(5, Type::Int64));
        assert_eq!(**left, JoinTree::Table(0).filtered(condition));
        // The filter isn't there a second time.
        assert!(matches!(&plan, Plan::Project { input, .. } if matches!(&**input, Plan::Aggregate { input, .. } if matches!(**input, Plan::Join { .. }))), "{plan:?}");

        assert!(filtered("SELECT x + 1, k FROM b", 1).is_some());
        // Which rows count for these has to be decided first.
        assert_eq!(filtered("SELECT k, max(x) FROM b GROUP BY k", 1), None);
        assert_eq!(filtered("SELECT k FROM b ORDER BY x LIMIT 5", 0), None);
        // Only if all sets have the key. Otherwise, some groups are also about rows without a match.
        assert!(filtered("SELECT k, x, count(*) FROM b GROUP BY GROUPING SETS ((k, x), (k))", 0).is_some());
        assert_eq!(filtered("SELECT k, x, count(*) FROM b GROUP BY GROUPING SETS ((k, x), (k))", 1), None);
        assert_eq!(filtered("SELECT k, count(*) FROM b GROUP BY ROLLUP (k)", 0), None);
    }
}
