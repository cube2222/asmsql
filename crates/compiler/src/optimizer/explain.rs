//! `EXPLAIN`: says in words how a statement runs, for people who don't know anything about this code.
//!
//! ```text
//! first 5 rows by s DESC
//!   group by n_name: sum(o_totalprice)
//!     join on c_custkey = o_custkey AND n_nationkey = c_nationkey
//!       read orders.parquet: 1,500,000 rows, 3 of 9 columns
//!         where o_orderdate >= '1998-01-01'
//!       ...
//! ```
//!
//! That's the plan before anything runs, but after all rules. Plans change while they run, so `EXPLAIN ANALYZE` shows each part of the statement as it really was, together
//! with what was decided meanwhile.

use super::{For, FrontEnd, OptimizerOptions, Planner, Source, Then};
use crate::{Added, Aggregate, Constants, CopyTo, Error, Estimate, Expr, ExprKind, Facts, JoinInput, JoinKind, JoinTree, Origin, Plan, Query, Rounds, Side, plan::all_to_sql};
use extension::grouped;
use std::{cell::RefCell, collections::HashMap, rc::Rc};

/// The lines of the plan. The tables have to know what their columns are called.
pub fn explain(front_end: &FrontEnd, to: Option<&CopyTo>, sources: Vec<Source>, options: &OptimizerOptions) -> Result<Vec<String>, Error> {
    let mut planner = Planner::new(front_end, sources, options)?;
    planner.optimize();
    // That's only certain where nothing else has to run before.
    for number in planner.order() {
        if planner.program.queries[number].plan.queries().is_empty() {
            planner.enlarge_decimals(number);
        }
    }
    Ok(planner.explained(to))
}

/// What's known about names, so that a query that others use many times is only looked at once.
#[derive(Default)]
struct Names {
    of_queries: RefCell<HashMap<usize, Rc<Vec<String>>>>,
}

/// Text for one of the tables of a plan.
struct Lines(Vec<String>);

impl Lines {
    fn add(&mut self, depth: usize, text: impl AsRef<str>) {
        /// Nobody reads more than that, and the order of a list of structs takes many functions.
        const LONGEST: usize = 2000;
        let text = text.as_ref();
        let end = text.char_indices().nth(LONGEST).map(|(end, _)| end);
        self.0.push(format!("{}{}{}", "  ".repeat(depth), &text[..end.unwrap_or(text.len())], if end.is_some() { " ..." } else { "" }));
    }
}

impl Planner<'_> {
    fn explained(&self, to: Option<&CopyTo>) -> Vec<String> {
        let (names, mut lines) = (Names::default(), Lines(vec![]));
        lines.add(0, "Each line gets its rows from the lines below it that are further to the right.");
        lines.add(0, "");
        let mut uses: HashMap<usize, usize> = HashMap::new();
        let order = self.order();
        order.iter().flat_map(|number| self.program.queries[*number].plan.queries()).for_each(|inner| *uses.entry(inner).or_default() += 1);
        let is_shared = |number: usize| uses.get(&number).is_some_and(|uses| *uses > 1);
        if let Some(to) = to {
            lines.add(0, to.describe());
        }
        self.explain_query(self.program.root, &is_shared, &names, to.is_some() as usize, &mut lines);
        for first in &self.program.first {
            lines.add(0, "");
            lines.add(0, "Before that, a subquery whose value is needed:");
            self.explain_plan(&self.program.queries[first.query].plan, true, &is_shared, &names, 1, &mut lines);
        }
        for number in order.iter().copied().filter(|number| is_shared(*number)) {
            lines.add(0, "");
            lines.add(0, format!("Subquery {number}, which is only calculated once for {} uses:", uses[&number]));
            self.explain_query(number, &is_shared, &names, 1, &mut lines);
        }
        if order.iter().any(|number| self.program.queries[*number].plan.tables().len() > 2) {
            lines.add(0, "");
            lines.add(0, "The order of the joins is chosen while the query runs, from how many rows are really left. EXPLAIN ANALYZE shows it.");
        }
        lines.0
    }

    /// A part of the statement as it runs, with everything that's below it.
    pub(super) fn explain_part(&self, number: usize, plan: &Plan, of: &For, then: &Then) -> String {
        let (names, mut lines) = (Names::default(), Lines(vec![]));
        lines.add(0, format!("part {number}, {}:", self.purpose(of, then)));
        self.explain_plan(plan, matches!(of, For::Constant(_)), &|_| true, &names, 1, &mut lines);
        lines.0.join("\n")
    }

    fn explain_query(&self, number: usize, is_shared: &dyn Fn(usize) -> bool, names: &Names, depth: usize, lines: &mut Lines) {
        self.explain_plan(&self.program.queries[number].plan, false, is_shared, names, depth, lines);
    }

    /// If it's the plan of a `value`, it ends after two rows, because these are an error. That doesn't have to be explained.
    fn explain_plan(&self, plan: &Plan, is_value: bool, is_shared: &dyn Fn(usize) -> bool, names: &Names, mut depth: usize, lines: &mut Lines) {
        let mut operators = plan.operators();
        let mut limit = None;
        while let Some(operator) = operators.pop() {
            let Some(input) = operator.input() else { continue };
            // A filter of a table is a part of reading it.
            if matches!(operator, Plan::Project { .. }) || matches!(operator, Plan::Filter { .. }) && matches!(input, Plan::Scan { .. }) {
                continue;
            }
            let of = self.names_of(input, names);
            let column = |number: usize| of[number].clone();
            let list = |exprs: &mut dyn Iterator<Item = String>| exprs.collect::<Vec<_>>().join(", ");
            let text = match operator {
                Plan::Limit { offset: 0, rows: Some(2), .. } if is_value => continue,
                Plan::Limit { offset, rows, .. } => {
                    let text = match (offset, rows) {
                        (0, Some(count)) => format!("first {}", count_of(*count)),
                        (offset, Some(count)) => format!("{} after the first {}", count_of(*count), grouped(*offset)),
                        (offset, None) => format!("all rows after the first {}", grouped(*offset)),
                    };
                    if let Plan::Sort { .. } = input {
                        limit = Some(text);
                        continue;
                    }
                    text
                }
                Plan::Sort { keys, .. } => format!("{} by {}", limit.take().unwrap_or_else(|| "sort".into()), list(&mut keys.iter().map(|key| key.to_sql(&column)))),
                Plan::Filter { predicate, .. } => format!("only where {}", predicate.to_sql(&column)),
                Plan::Aggregate { keys, sets, aggregates, .. } => {
                    let of_groups = list(&mut aggregates.iter().map(|aggregate: &Aggregate| aggregate.to_sql(&column)));
                    let keys = list(&mut keys.iter().map(|key| key.to_sql(&column)));
                    match (keys.is_empty(), of_groups.is_empty(), sets.len()) {
                        (true, _, 0) => format!("total: {of_groups}"),
                        (false, true, 0) => format!("different values of {keys}"),
                        (_, _, 0) => format!("group by {keys}: {of_groups}"),
                        (_, _, sets) => format!("group by {sets} different sets of {keys}: {of_groups}"),
                    }
                }
                Plan::Window { keys, functions, .. } => format!("for each row: {}", list(&mut functions.iter().map(|function| function.to_sql(keys, &column)))),
                Plan::Scan { .. } | Plan::Join { .. } | Plan::Project { .. } => continue,
            };
            lines.add(depth, text);
            depth += 1;
        }
        let of = self.names_of(plan.source(), names);
        let column = |number: usize| of[number].clone();
        match plan.source() {
            Plan::Join { inputs, tree } => {
                let starts: Vec<usize> = (0..inputs.len()).map(|input| inputs[..input].iter().map(JoinInput::width).sum()).collect();
                let join = Join { inputs, starts, column: &column };
                self.explain_tree(tree, vec![], &join, plan, is_shared, names, depth, lines);
            }
            Plan::Scan { origin, facts } => {
                let filter = plan.table_filter().map(|filter| filter.to_sql(&column));
                self.explain_origin(origin, facts, plan, filter, is_shared, names, depth, lines);
            }
            _ => unreachable!("it starts with tables"),
        }
    }

    /// `filter` is what the rows of this part of the tree have to pass.
    fn explain_tree(&self, tree: &JoinTree, filter: Vec<&Expr>, join: &Join, plan: &Plan, is_shared: &dyn Fn(usize) -> bool, names: &Names, depth: usize, lines: &mut Lines) {
        let to_sql = |conditions: &[&Expr]| all_to_sql(conditions.iter().copied(), join.column);
        match tree {
            JoinTree::Table(input) => {
                let JoinInput::Table { origin, facts, .. } = &join.inputs[*input] else { unreachable!("only tables are in the tree") };
                let filter = (!filter.is_empty()).then(|| to_sql(&filter));
                self.explain_origin(origin, facts, plan, filter, is_shared, names, depth, lines);
            }
            JoinTree::Inner { parts, on } => {
                let conditions: Vec<&Expr> = filter.into_iter().chain(on.iter().flat_map(|on| on.conjuncts())).collect();
                if let [only] = &parts[..] {
                    return self.explain_tree(only, conditions, join, plan, is_shared, names, depth, lines);
                }
                // Those about a single table are next to it.
                let part_of = |condition: &&Expr| {
                    let tables: Vec<usize> = condition.column_numbers().into_iter().map(|column| join.input_of(column)).collect();
                    parts.iter().position(|part| matches!(part, JoinTree::Table(input) if !tables.is_empty() && tables.iter().all(|table| table == input)))
                };
                let (own, others): (Vec<&Expr>, Vec<&Expr>) = conditions.iter().copied().partition(|condition| part_of(condition).is_none());
                lines.add(depth, if own.is_empty() { "join, with every combination of rows".into() } else { format!("join on {}", to_sql(&own)) });
                for (number, part) in parts.iter().enumerate() {
                    let filter = others.iter().copied().filter(|condition| part_of(condition) == Some(number)).collect();
                    self.explain_tree(part, filter, join, plan, is_shared, names, depth + 1, lines);
                }
            }
            JoinTree::Other { kind, left, right, on } => {
                if !filter.is_empty() {
                    lines.add(depth, format!("only where {}", to_sql(&filter)));
                }
                let depth = depth + !filter.is_empty() as usize;
                let on = on.as_ref().map_or(String::new(), |on| format!(" on {}", on.to_sql(join.column)));
                lines.add(depth, match kind {
                    JoinKind::Left => format!("left join{on}"),
                    JoinKind::Full => format!("full join{on}"),
                    JoinKind::Single => format!("the only match{on}. Several are an error"),
                    JoinKind::Semi => format!("only rows with a match{on}"),
                    JoinKind::Anti => format!("only rows without a match{on}"),
                    JoinKind::Mark(_) => format!("whether there's a match{on}"),
                    JoinKind::In(_, value) => format!("whether there's a match for {}{on}", value.to_sql(join.column)),
                    JoinKind::Best(best) => format!("only the match with the {} {}{on}", if best.is_largest { "largest" } else { "smallest" }, best.by.to_sql(join.column)),
                });
                for side in [left, right] {
                    self.explain_tree(side, vec![], join, plan, is_shared, names, depth + 1, lines);
                }
            }
        }
    }

    /// `filter` is what's done with its rows right away.
    fn explain_origin(&self, origin: &Origin, facts: &Facts, plan: &Plan, filter: Option<String>, is_shared: &dyn Fn(usize) -> bool, names: &Names, depth: usize, lines: &mut Lines) {
        let rows = || if facts.estimated_rows == Estimate(facts.most_rows) { count_of(facts.most_rows) } else { format!("about {}", count_of(facts.estimated_rows.0)) };
        // These come with rows of their own.
        if let Origin::Query(number) = origin && !is_shared(*number) {
            if let Some(filter) = &filter {
                lines.add(depth, format!("only where {filter}"));
            }
            return self.explain_query(*number, is_shared, names, depth + filter.is_some() as usize, lines);
        }
        lines.add(depth, match origin {
            Origin::Table(number) => {
                let needs = plan.needs_of_tables(vec![vec![]; plan.tables().len()]);
                let source = &self.sources[*number];
                // The others aren't in the files.
                let own = facts.columns.len() - source.hidden;
                let needed = needs.iter().find(|needs| std::ptr::eq(needs.origin, origin)).map_or(0, |needs| needs.columns.iter().filter(|column| **column < own).count());
                format!("read {}: {}, {needed} of {own} columns", source.name, rows())
            }
            Origin::Query(number) => format!("the result of subquery {number}"),
            Origin::Stored(part) => format!("the result of part {part}: {}", rows()),
            Origin::Union { sides, compared } => format!("{} of {} sides, one after the other", if compared.is_some() { "the rows that make a difference" } else { "all rows" }, sides.len()),
            Origin::Unnested(of) => match of.added {
                Added::Lists => {
                    let of_side = self.names_of_origin(&of.side.origin, &of.side.facts, names);
                    format!("a row for each value of {}", of.lists.iter().filter(|list| list.kind != ExprKind::Null).map(|list| list.to_sql(&|number| of_side[number].clone())).collect::<Vec<_>>().join(" and "))
                }
                Added::Series(_) | Added::Months(..) => "a row for each value of a series".into(),
            },
            Origin::Chosen(_) => format!("only the needed rows of a table, by their places: {}", rows()),
            Origin::Constants(constants) => match &**constants {
                Constants { rows: 1, columns } if columns.is_empty() => "a single row".into(),
                Constants { rows: count, .. } => format!("{} from the statement itself", count_of(*count)),
            },
            Origin::Progression(of) => format!("a series with {} values, which are calculated when they're needed", grouped(of.rows)),
            Origin::Recursion(recursion) => format!("repeat until there are no {}rows", if recursion.is_distinct { "new " } else { "more " }),
            Origin::LastRound(_) => "the rows of the round before".into(),
            Origin::Joined => "the joined rows".into(),
        });
        if let Some(filter) = filter {
            lines.add(depth + 1, format!("where {filter}"));
        }
        let depth = depth + 1;
        let mut explain_side = |side: &Side| {
            let of_side = self.names_of_origin(&side.origin, &side.facts, names);
            let filter = side.filter.as_ref().map(|filter| filter.to_sql(&|number| of_side[number].clone()));
            // What's needed of a table depends on the side, so it's looked up in a plan of its own.
            let plan = Plan::Project { input: Box::new(Plan::Scan { origin: side.origin.clone(), facts: side.facts.clone() }.filtered(side.filter.clone())), columns: side.columns.clone() };
            let Plan::Scan { origin, facts } = plan.source() else { unreachable!("it's a table") };
            self.explain_origin(origin, facts, &plan, filter, is_shared, names, depth, lines);
        };
        match origin {
            Origin::Union { sides, .. } => sides.iter().for_each(explain_side),
            Origin::Unnested(of) => explain_side(&of.below()),
            Origin::Chosen(chosen) => {
                let (of, places) = (Side::whole(chosen.of.clone(), facts.clone()), Side::whole(chosen.by.clone(), chosen.places.clone()));
                [of, places].iter().for_each(explain_side);
            }
            Origin::Recursion(recursion) => {
                if let Rounds::First(first) = recursion.rounds {
                    lines.add(depth, "first:");
                    self.explain_query(first, is_shared, names, depth + 1, lines);
                }
                lines.add(depth, "then, in each round:");
                self.explain_query(recursion.next, is_shared, names, depth + 1, lines);
            }
            _ => {}
        }
    }

    // ---- Names ----

    /// What the columns are called that come out of an operator.
    fn names_of(&self, plan: &Plan, names: &Names) -> Vec<String> {
        match plan {
            Plan::Scan { origin, facts } => self.names_of_origin(origin, facts, names),
            Plan::Join { inputs, .. } => {
                let of_input = |input: &JoinInput| match input {
                    JoinInput::Table { origin, facts, .. } => (self.name_of_table(origin), self.names_of_origin(origin, facts, names)),
                    JoinInput::Present(_) | JoinInput::Match => (String::new(), vec!["(whether there's a match)".into()]),
                };
                let all: Vec<(String, Vec<String>)> = inputs.iter().map(of_input).collect();
                let mut count: HashMap<&String, usize> = HashMap::new();
                all.iter().flat_map(|(_, columns)| columns).for_each(|column| *count.entry(column).or_default() += 1);
                // With the name of the table if several have it.
                let full = |table: &String, column: &String| if count[column] > 1 && !table.is_empty() && !column.starts_with('(') { format!("{table}.{column}") } else { column.clone() };
                all.iter().flat_map(|(table, columns)| columns.iter().map(move |column| full(table, column))).collect()
            }
            Plan::Filter { input, .. } | Plan::Sort { input, .. } | Plan::Limit { input, .. } => self.names_of(input, names),
            Plan::Aggregate { input, keys, sets, aggregates } => {
                let of = self.names_of(input, names);
                let column = |number: usize| of[number].clone();
                let set = (!sets.is_empty()).then(|| "(which keys it has)".to_string());
                keys.iter().map(|key| key.to_sql(&column)).chain(set).chain(aggregates.iter().map(|aggregate| aggregate.to_sql(&column))).collect()
            }
            Plan::Window { input, kept, keys, functions } => {
                let of = self.names_of(input, names);
                let column = |number: usize| of[number].clone();
                kept.iter().map(|kept| kept.to_sql(&column)).chain(functions.iter().map(|function| function.to_sql(keys, &column))).collect()
            }
            Plan::Project { input, columns } => {
                let of = self.names_of(input, names);
                columns.iter().map(|expr| expr.to_sql(&|number| of[number].clone())).collect()
            }
        }
    }

    fn names_of_origin(&self, origin: &Origin, facts: &Facts, names: &Names) -> Vec<String> {
        let mut found = match origin {
            Origin::Table(number) => self.sources[*number].columns.clone(),
            Origin::Query(number) => self.names_of_query(*number, names).to_vec(),
            Origin::Stored(part) => self.names_of_parts.get(part).cloned().unwrap_or_default(),
            Origin::Union { sides, .. } => {
                let mut found = sides.first().map_or(vec![], |side| self.names_of_side(side, names));
                // For `EXCEPT` and the like, one column says which side a row is from.
                let is_side = |column: usize| sides.len() > 1 && sides.iter().all(|side| matches!(side.columns[column].kind, ExprKind::Constant(_)));
                found.iter_mut().enumerate().filter(|(column, _)| is_side(*column)).for_each(|(_, name)| *name = "(which side it's from)".into());
                found
            }
            Origin::Unnested(of) => {
                let of_side = self.names_of_origin(&of.side.origin, &of.side.facts, names);
                let of_lists = of.lists.iter().map(|list| format!("(a value of {})", list.to_sql(&|number| of_side[number].clone())));
                let values = if of.added == Added::Lists { of_lists.collect() } else { vec!["(a value of the series)".into()] };
                [self.names_of_side(&of.side, names), values, vec!["ordinality".into()]].concat()
            }
            Origin::Chosen(chosen) => self.names_of_origin(&chosen.of, facts, names),
            Origin::Progression(_) => vec!["(a value of the series)".into(), "ordinality".into()],
            Origin::Recursion(recursion) => match recursion.rounds {
                Rounds::First(first) => self.names_of_query(first, names).to_vec(),
                Rounds::SoFar { .. } => vec![],
            },
            // The query that reads all rounds knows their names.
            Origin::LastRound(id) => {
                let reads_it = |query: &&Query| query.plan.tables().iter().any(|(origin, _)| matches!(origin, Origin::Recursion(recursion) if recursion.id == *id));
                self.program.queries.iter().find(reads_it).map_or(vec![], |query| query.names.clone())
            }
            Origin::Constants(_) | Origin::Joined => vec![],
        };
        found.truncate(facts.columns.len());
        found.extend((found.len()..facts.columns.len()).map(|number| format!("column {}", number + 1)).collect::<Vec<_>>());
        found
    }

    fn names_of_side(&self, side: &Side, names: &Names) -> Vec<String> {
        let of = self.names_of_origin(&side.origin, &side.facts, names);
        side.columns.iter().map(|expr| expr.to_sql(&|number| of[number].clone())).collect()
    }

    /// Those that the statement has for them, or if it's a query that a rule or the front end has added, what they are calculated from.
    fn names_of_query(&self, number: usize, names: &Names) -> Rc<Vec<String>> {
        if let Some(found) = names.of_queries.borrow().get(&number) {
            return found.clone();
        }
        let query = &self.program.queries[number];
        let calculated = self.names_of(&query.plan, names);
        let is_made_up = |name: &String| name.is_empty() || name.parse::<usize>().is_ok();
        let name = |(column, name): (usize, &String)| match query.outputs.binary_search(&column) {
            Ok(position) if is_made_up(name) => calculated[position].clone(),
            _ => name.clone(),
        };
        let found = Rc::new(query.names.iter().enumerate().map(name).collect::<Vec<_>>());
        names.of_queries.borrow_mut().insert(number, found.clone());
        found
    }

    /// For telling apart columns with the same name.
    fn name_of_table(&self, origin: &Origin) -> String {
        match origin {
            Origin::Table(number) => {
                let name = &self.sources[*number].name;
                let file = name.rsplit('/').next().expect("there's always a part");
                file.split('.').next().expect("there's always a part").to_string()
            }
            Origin::Query(number) => format!("subquery {number}"),
            Origin::Stored(part) => format!("part {part}"),
            _ => String::new(),
        }
    }

    /// For later parts that read the result of this one.
    pub(super) fn remember_names(&mut self, part: usize, of: &For) {
        if let Some(query) = self.query_of(of) {
            let found = self.names_of_query(query, &Names::default()).to_vec();
            self.names_of_parts.insert(part, found);
        }
    }
}

/// What the conditions of a join are about.
struct Join<'a> {
    inputs: &'a [JoinInput],
    /// The number of the first column of each input.
    starts: Vec<usize>,
    column: &'a dyn Fn(usize) -> String,
}

impl Join<'_> {
    fn input_of(&self, column: usize) -> usize {
        self.starts.partition_point(|start| *start <= column) - 1
    }
}

/// Such as `1 row` or `1,500 rows`.
fn count_of(number: usize) -> String {
    format!("{} row{}", grouped(number), if number == 1 { "" } else { "s" })
}
