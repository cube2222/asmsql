//! `EXPLAIN`: the plan of a statement as a tree, where each line gets its rows from those below it:
//!
//! ```text
//! top 5 by s DESC
//! └─ group by n_name: sum(o_totalprice)
//!    └─ join (order picked at runtime) on c_custkey = o_custkey AND n_nationkey = c_nationkey
//!       ├─ scan orders     1,500,000 rows, 3/9 columns
//!       │    where o_orderdate >= '1998-01-01'
//!       ...
//! ```
//!
//! That's the plan before anything runs, but after all rules. Plans change while they run, so `EXPLAIN ANALYZE` also has the steps that really ran, which come from the record of the statement.

use super::{FrontEnd, OptimizerOptions, Planner, Source, For, record::says_something};
use crate::{Added, Constants, CopyTo, Error, Estimate, Expr, ExprKind, Facts, JoinInput, JoinKind, JoinTree, Origin, Plan, Query, Rounds, Side, plan::{aggregates_to_sql, all_to_sql}};
use extension::{Share, counted, grouped, width_of, wrapped};
use std::{cell::RefCell, collections::HashMap, rc::Rc};

/// The lines of the plan, which are at most so wide. The tables have to know what their columns are called.
pub fn explain(front_end: &FrontEnd, to: Option<&CopyTo>, sources: Vec<Source>, options: &OptimizerOptions, width: usize) -> Result<Vec<String>, Error> {
    let mut planner = Planner::new(front_end, sources, options)?;
    planner.optimize();
    // That's only certain where nothing else has to run before.
    for number in planner.order() {
        if planner.program.queries[number].plan.queries().is_empty() {
            planner.enlarge_decimals(number);
        }
    }
    Ok(planner.explained(to, width))
}

/// What's known about names, so that a query that others use many times is only looked at once.
#[derive(Default)]
pub(super) struct Names {
    of_queries: RefCell<HashMap<usize, Rc<Vec<String>>>>,
}

/// A line of the tree, and everything that it gets its rows from.
struct Node {
    text: String,
    /// How large a table is. That's in a column of its own.
    size: Option<String>,
    details: Vec<String>,
    below: Vec<Node>,
}

impl Node {
    fn new(text: impl Into<String>, below: Vec<Node>) -> Node {
        Node { text: text.into(), size: None, details: vec![], below }
    }

    /// With a filter that runs before anything else.
    fn filtered(self, filter: Option<String>) -> Node {
        match filter {
            Some(filter) => Node::new(format!("filter {filter}"), vec![self]),
            None => self,
        }
    }

    /// `first` is what's in front of its first line, and `rest` of all others. `name` is how much room its text has, if its size is next to those of others.
    fn print(&self, (first, rest): (&str, &str), name: usize, width: usize, lines: &mut Vec<String>) {
        /// Nobody reads more than that, and the order of a list of structs takes many functions.
        const LONGEST: usize = 2000;
        let cut = |text: &str| text.char_indices().nth(LONGEST).map_or(text.to_string(), |(end, _)| format!("{} ...", &text[..end]));
        let size = self.size.as_ref().map_or(String::new(), |size| format!("{}   {size}", " ".repeat(name.saturating_sub(width_of(&self.text)))));
        // What comes after the first line is within the line to what's below.
        let within = format!("{rest}{}", if self.below.is_empty() { "  " } else { "│    " });
        let mut add = |first: &str, rest: &str, text: &str| {
            let room = width.saturating_sub(width_of(rest));
            lines.extend(wrapped(&cut(text), room).into_iter().enumerate().map(|(number, line)| format!("{}{line}", if number == 0 { first } else { rest })));
        };
        add(first, &format!("{within}  "), &(self.text.clone() + &size));
        self.details.iter().for_each(|detail| add(&within, &format!("{within}  "), detail));
        let name = self.below.iter().filter(|node| node.size.is_some()).map(|node| width_of(&node.text)).max().unwrap_or(0);
        for (number, node) in self.below.iter().enumerate() {
            let (branch, line) = if number + 1 == self.below.len() { ("└─ ", "   ") } else { ("├─ ", "│  ") };
            node.print((&format!("{rest}{branch}"), &format!("{rest}{line}")), name, width, lines);
        }
    }
}

/// What everything in the tree needs to know.
struct Explaining<'a> {
    /// Queries that are read several times have a tree of their own.
    is_shared: &'a dyn Fn(usize) -> bool,
    names: Names,
}

impl Planner<'_> {
    /// The plan before anything runs, for [`explain`] of a statement that runs as well.
    pub fn tree(&mut self, width: usize) -> Vec<String> {
        self.optimize();
        self.explained(None, width)
    }

    fn explained(&self, to: Option<&CopyTo>, width: usize) -> Vec<String> {
        let mut uses: HashMap<usize, usize> = HashMap::new();
        let order = self.order();
        order.iter().flat_map(|number| self.program.queries[*number].plan.queries()).for_each(|inner| *uses.entry(inner).or_default() += 1);
        let is_shared = |number: usize| uses.get(&number).is_some_and(|uses| *uses > 1);
        let explaining = Explaining { is_shared: &is_shared, names: Names::default() };
        let root = self.explain_query(self.program.root, &explaining);
        let root = if let Some(to) = to { Node::new(to.describe(), vec![root]) } else { root };
        let values = self.program.first.iter().map(|first| Node::new("scalar subquery", vec![self.explain_plan(&self.program.queries[first.query].plan, true, &explaining)]));
        let shared = order.iter().filter(|number| is_shared(**number)).map(|number| Node::new(format!("{} (used {} times)", self.name_of_query(*number), uses[number]), vec![self.explain_query(*number, &explaining)]));
        let mut lines = vec![];
        for (number, tree) in [root].into_iter().chain(values).chain(shared).enumerate() {
            lines.extend((number > 0).then(String::new));
            tree.print(("", ""), 0, width, &mut lines);
        }
        lines
    }

    fn explain_query(&self, number: usize, explaining: &Explaining) -> Node {
        self.explain_plan(&self.program.queries[number].plan, false, explaining)
    }

    fn explain_plan(&self, plan: &Plan, is_value: bool, explaining: &Explaining) -> Node {
        let names = &explaining.names;
        let of = self.names_of(plan.source(), names);
        let column = |number: usize| of[number].clone();
        let mut node = match plan.source() {
            Plan::Join { inputs, tree } => {
                let starts: Vec<usize> = (0..inputs.len()).map(|input| inputs[..input].iter().map(JoinInput::width).sum()).collect();
                let join = Join { inputs, starts, column: &column, plan, names: self.names_of_tables(plan) };
                let order = if plan.tables().len() > 2 { " (order picked at runtime)" } else { "" };
                self.explain_tree(tree, vec![], order, &join, explaining)
            }
            Plan::Scan { origin, facts } => {
                let filter = plan.table_filter().map(|filter| filter.to_sql(&column));
                self.explain_origin((origin, &self.name_of(origin)), facts, plan, filter, explaining)
            }
            _ => unreachable!("it starts with tables"),
        };
        let mut order = None;
        for operator in plan.operators() {
            let Some(input) = operator.input() else { continue };
            // A filter of a table is a part of reading it.
            if !says_something(operator, is_value) || matches!(operator, Plan::Filter { .. }) && matches!(input, Plan::Scan { .. }) {
                continue;
            }
            let of = self.names_of(input, names);
            let column = |number: usize| of[number].clone();
            let list = |exprs: &mut dyn Iterator<Item = String>| exprs.collect::<Vec<_>>().join(", ");
            let text = match operator {
                Plan::Limit { offset, rows, .. } => {
                    let sorted = order.take();
                    let offset = if *offset > 0 { format!("offset {}", grouped(*offset)) } else { String::new() };
                    match (rows, sorted) {
                        // The sort only keeps the first ones.
                        (Some(rows), Some(keys)) => {
                            node = node.below.pop().expect("it's what the sort reads");
                            format!("top {} by {keys}{}{offset}", grouped(*rows), if offset.is_empty() { "" } else { ", " })
                        }
                        (Some(rows), None) => format!("limit {}{}{offset}", grouped(*rows), if offset.is_empty() { "" } else { " " }),
                        (None, _) => offset,
                    }
                }
                Plan::Sort { keys, .. } => {
                    let keys = list(&mut keys.iter().map(|key| key.to_sql(&column)));
                    format!("sort by {}", order.insert(keys))
                }
                Plan::Filter { predicate, .. } => format!("filter {}", predicate.to_sql(&column)),
                Plan::Aggregate { keys, sets, aggregates, .. } => {
                    let of_groups = aggregates_to_sql(aggregates, &column);
                    let keys = list(&mut keys.iter().map(|key| key.to_sql(&column)));
                    match (keys.is_empty(), of_groups.is_empty(), sets.len()) {
                        (true, _, 0) => format!("aggregate: {of_groups}"),
                        (false, true, 0) => format!("distinct {keys}"),
                        (_, _, 0) => format!("group by {keys}: {of_groups}"),
                        (_, _, sets) => format!("group by {sets} grouping sets of {keys}: {of_groups}"),
                    }
                }
                Plan::Window { keys, functions, .. } => format!("window: {}", list(&mut functions.iter().map(|function| function.to_sql(keys, &column)))),
                Plan::Scan { .. } | Plan::Join { .. } | Plan::Project { .. } => unreachable!("they don't say anything"),
            };
            node = Node::new(text, vec![node]);
        }
        node
    }

    /// `filter` is what the rows of this part of the tree have to pass, and `order` comes after the kind of the join.
    fn explain_tree(&self, tree: &JoinTree, filter: Vec<&Expr>, order: &str, join: &Join, explaining: &Explaining) -> Node {
        let to_sql = |conditions: &[&Expr]| all_to_sql(conditions.iter().copied(), join.column);
        match tree {
            JoinTree::Table(input) => {
                let JoinInput::Table { origin, facts, .. } = &join.inputs[*input] else { unreachable!("only tables are in the tree") };
                let filter = (!filter.is_empty()).then(|| to_sql(&filter));
                let number = join.plan.numbers_of_tables().iter().position(|number| number == input).expect("it's a table");
                self.explain_origin((origin, &join.names[number]), facts, join.plan, filter, explaining)
            }
            JoinTree::Inner { parts, on } => {
                let conditions: Vec<&Expr> = filter.into_iter().chain(on.iter().flat_map(|on| on.conjuncts())).collect();
                if let [only] = &parts[..] {
                    return self.explain_tree(only, conditions, order, join, explaining);
                }
                // Those about a single table are next to it.
                let part_of = |condition: &&Expr| {
                    let tables: Vec<usize> = condition.column_numbers().into_iter().map(|column| join.input_of(column)).collect();
                    parts.iter().position(|part| matches!(part, JoinTree::Table(input) if !tables.is_empty() && tables.iter().all(|table| table == input)))
                };
                let (own, others): (Vec<&Expr>, Vec<&Expr>) = conditions.iter().copied().partition(|condition| part_of(condition).is_none());
                let below = parts.iter().enumerate().map(|(number, part)| {
                    let filter = others.iter().copied().filter(|condition| part_of(condition) == Some(number)).collect();
                    self.explain_tree(part, filter, "", join, explaining)
                });
                Node::new(if own.is_empty() { format!("cross join{order}") } else { format!("join{order} on {}", to_sql(&own)) }, below.collect())
            }
            JoinTree::Other { kind, left, right, on } => {
                let on = on.as_ref().map_or(String::new(), |on| format!(" on {}", on.to_sql(join.column)));
                let word = super::record::word_for(kind);
                let text = match kind {
                    JoinKind::In(_, value) => format!("{word} join{order} for {}{on}", value.to_sql(join.column)),
                    JoinKind::Best(best) => format!("{word} join{order} to {} {}{on}", if best.is_largest { "largest" } else { "smallest" }, best.by.to_sql(join.column)),
                    _ => format!("{word} join{order}{on}"),
                };
                let below = [left, right].map(|side| self.explain_tree(side, vec![], "", join, explaining));
                Node::new(text, below.into()).filtered((!filter.is_empty()).then(|| to_sql(&filter)))
            }
        }
    }

    /// `filter` is what's done with its rows right away.
    fn explain_origin(&self, (origin, name): (&Origin, &str), facts: &Facts, plan: &Plan, filter: Option<String>, explaining: &Explaining) -> Node {
        // These come with rows of their own.
        if let Origin::Query(number) = origin && !(explaining.is_shared)(*number) {
            return self.explain_query(*number, explaining).filtered(filter);
        }
        let about = if facts.estimated_rows == Estimate(facts.most_rows) { "" } else { "~" };
        let rows = || Some(format!("{about}{}", counted(facts.estimated_rows.0, "row")));
        let explain_side = |side: &Side| {
            let of_side = self.names_of_origin(&side.origin, &side.facts, &explaining.names);
            let filter = side.filter.as_ref().map(|filter| filter.to_sql(&|number| of_side[number].clone()));
            // What's needed of a table depends on the side, so it's looked up in a plan of its own.
            let plan = Plan::Project { input: Box::new(Plan::Scan { origin: side.origin.clone(), facts: side.facts.clone() }.filtered(side.filter.clone())), columns: side.columns.clone() };
            let Plan::Scan { origin, facts } = plan.source() else { unreachable!("it's a table") };
            self.explain_origin((origin, &self.name_of(origin)), facts, &plan, filter, explaining)
        };
        let scan = format!("scan {name}");
        let (text, size, below) = match origin {
            Origin::Table(number) => {
                let needs = plan.needs_of_tables(vec![vec![]; plan.tables().len()]);
                // The others aren't in the files.
                let own = facts.columns.len() - self.sources[*number].hidden;
                let needed = needs.iter().find(|needs| std::ptr::eq(needs.origin, origin)).map_or(0, |needs| needs.columns.iter().filter(|column| **column < own).count());
                (scan, rows().map(|rows| format!("{rows}, {} columns", Share::new(needed, own))), vec![])
            }
            Origin::Stored(_) => (scan, rows(), vec![]),
            Origin::Constants(constants) => match &**constants {
                Constants { rows, .. } => ("values".into(), Some(counted(*rows, "row")), vec![]),
            },
            Origin::Progression(of) => ("generate_series".into(), Some(counted(of.rows, "row")), vec![]),
            Origin::Query(_) | Origin::LastRound(_) | Origin::Joined => (scan, None, vec![]),
            Origin::Union { sides, compared } => (if compared.is_some() { "union of different rows".into() } else { "union all".into() }, None, sides.iter().map(explain_side).collect()),
            Origin::Unnested(of) => {
                let of_side = self.names_of_origin(&of.side.origin, &of.side.facts, &explaining.names);
                let lists = of.lists.iter().filter(|list| list.kind != ExprKind::Null).map(|list| list.to_sql(&|number| of_side[number].clone()));
                let text = if of.added == Added::Lists { format!("unnest {}", lists.collect::<Vec<_>>().join(", ")) } else { "generate_series for each row".into() };
                (text, None, vec![explain_side(&of.below())])
            }
            Origin::Chosen(chosen) => {
                let (of, places) = (Side::whole(chosen.of.clone(), facts.clone()), Side::whole(chosen.by.clone(), chosen.places.clone()));
                ("read rows by number".into(), rows(), [of, places].iter().map(explain_side).collect())
            }
            Origin::Recursion(recursion) => {
                let first = if let Rounds::First(first) = recursion.rounds { Some(Node::new("first part", vec![self.explain_query(first, explaining)])) } else { None };
                let each = Node::new("each round", vec![self.explain_query(recursion.next, explaining)]);
                (format!("recursive union{}", if recursion.is_distinct { "" } else { " all" }), None, first.into_iter().chain([each]).collect())
            }
        };
        Node { text, size, details: filter.map(|filter| format!("where {filter}")).into_iter().collect(), below }
    }

    // ---- Names ----

    /// What the columns are called that come out of an operator.
    pub(super) fn names_of(&self, plan: &Plan, names: &Names) -> Vec<String> {
        match plan {
            Plan::Scan { origin, facts } => self.names_of_origin(origin, facts, names),
            Plan::Join { inputs, .. } => {
                let mut tables = self.names_of_tables(plan).into_iter();
                let of_input = |input: &JoinInput| match input {
                    JoinInput::Table { origin, facts, .. } => (tables.next().expect("there's one for each of them"), self.names_of_origin(origin, facts, names)),
                    JoinInput::Present(_) | JoinInput::Match => (String::new(), vec!["(match)".into()]),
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
                let set = (!sets.is_empty()).then(|| "(grouping set)".to_string());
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
                let is_side = |column: usize| sides.len() > 1 && sides.iter().all(|side| matches!(side.columns[column].kind, ExprKind::Constant(_) | ExprKind::Text(_)));
                found.iter_mut().enumerate().filter(|(column, _)| is_side(*column)).for_each(|(_, name)| *name = "(side)".into());
                found
            }
            Origin::Unnested(of) => {
                let of_side = self.names_of_origin(&of.side.origin, &of.side.facts, names);
                let of_lists = of.lists.iter().map(|list| format!("unnest({})", list.to_sql(&|number| of_side[number].clone())));
                let values = if of.added == Added::Lists { of_lists.collect() } else { vec!["generate_series".into()] };
                [self.names_of_side(&of.side, names), values, vec!["ordinality".into()]].concat()
            }
            Origin::Chosen(chosen) => self.names_of_origin(&chosen.of, facts, names),
            Origin::Progression(_) => vec!["generate_series".into(), "ordinality".into()],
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

    /// For later parts that read the result of this one.
    pub(super) fn remember_names(&mut self, part: usize, of: &For) {
        if let Some(query) = self.query_of(of).map(|query| self.recursion_from(query).unwrap_or(query)) {
            let found = self.names_of_query(query, &Names::default()).to_vec();
            self.names_of_parts.insert(part, found);
        }
    }
}

/// What the conditions of a join are about.
struct Join<'a> {
    plan: &'a Plan,
    /// What its tables are called, in the order of [`Plan::tables`].
    names: Vec<String>,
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
