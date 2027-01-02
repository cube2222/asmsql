//! What the planner decided, for the record of a statement. Nothing of this happens unless somebody wants to see it. `Display` has the texts for people.

use super::{For, Planner, Then, narrow::{Attempt, Place}};
use crate::{Added, Error, InSource, JoinKind, JoinTree, Origin, Plan, Rounds, Side};
use extension::{Asked, grouped, without_query};
use std::fmt;

#[derive(Clone, Debug)]
pub enum Decision {
    /// A rule has changed a query, which does this now.
    Changed { rule: String, query: String, plan: String },
    /// The result of an earlier part has everything for a query.
    Reused { result: String, query: String },
    /// A recursion in a query never ends, but there's something that the query doesn't need it for.
    WithoutEndless { query: String, why: &'static str },
    /// Decimals of a query can be too large for 64 bits, but there's no other way for it.
    NoLargeDecimals { query: String },
    /// A part was in vain.
    GaveUp { why: GaveUp, now: Option<&'static str> },
}

/// Why a part was in vain.
#[derive(Clone, Debug)]
pub enum GaveUp {
    /// So many rows of a recursion weren't enough for its result.
    TooFewRows(usize),
    ManyPairs,
    /// A filter took longer than what it has saved.
    SlowFilter,
    RoundsAtOnce,
    TooManyGroups,
    TooManyRows,
    /// Tables were grouped before a join too often.
    GroupedTooOften,
    Memory,
    Failed(Error),
}

/// What a part does.
#[derive(Clone, Debug)]
pub struct Description {
    /// What its result is, such as `main query`.
    pub title: String,
    /// All of it in one line.
    pub plan: String,
    /// What happens with the rows while the last table is read, and after that.
    pub while_reading: Vec<String>,
    pub afterwards: Vec<String>,
    /// Which of these makes groups.
    pub groups: Option<usize>,
}

impl fmt::Display for Decision {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            Decision::Changed { rule, query, plan } if query == MAIN => write!(f, "{rule}: {plan}"),
            Decision::Changed { rule, query, plan } => write!(f, "{rule} in {query}: {plan}"),
            Decision::Reused { result, query } if result == query => write!(f, "reuse {result}"),
            Decision::Reused { result, query } => write!(f, "reuse {result} for {query}"),
            Decision::WithoutEndless { query, why } => write!(f, "endless recursion not needed in {query}: {why}"),
            Decision::NoLargeDecimals { query } => write!(f, "no 128-bit decimals for {query}"),
            Decision::GaveUp { why, now: None } => why.fmt(f),
            // An error can have several sentences.
            Decision::GaveUp { why: GaveUp::Failed(error), now: Some(now) } => write!(f, "failed, {now}: {error}"),
            Decision::GaveUp { why, now: Some(now) } => write!(f, "{why}, {now}"),
        }
    }
}

impl fmt::Display for GaveUp {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            GaveUp::TooFewRows(rows) => write!(f, "{} recursive rows not enough", grouped(*rows)),
            GaveUp::ManyPairs => f.write_str("stopped: too many join pairs"),
            GaveUp::SlowFilter => f.write_str("stopped: filter too slow"),
            GaveUp::RoundsAtOnce => f.write_str("rounds can't run together"),
            GaveUp::TooManyGroups => f.write_str("too many groups"),
            GaveUp::TooManyRows => f.write_str("too many rows for a filter"),
            GaveUp::GroupedTooOften => f.write_str("grouped before joins too often"),
            GaveUp::Memory => f.write_str("out of memory"),
            GaveUp::Failed(error) => write!(f, "failed: {error}"),
        }
    }
}

const MAIN: &str = "main query";

/// Keys with a longer text are only counted.
const LONGEST_KEYS: usize = 40;

impl Planner<'_> {
    /// Everything that was decided since the last time.
    pub fn take_decisions(&mut self) -> Vec<Decision> {
        std::mem::take(&mut self.decisions)
    }

    /// The part is done, and this was its last step in the record. Others may have its result by that name.
    pub fn was_step(&mut self, part: usize, step: usize) {
        self.steps.insert(part, step);
    }

    pub(super) fn decided(&mut self, decision: impl FnOnce(&Self) -> Decision) {
        if self.options.takes_notes {
            let decision = decision(self);
            self.decisions.push(decision);
        }
    }

    /// For a rule, or something like that, which has just changed a query.
    pub(super) fn changed(&mut self, rule: impl fmt::Display, number: usize) {
        self.decided(|planner| Decision::Changed { rule: rule.to_string(), query: planner.name_of_query(number), plan: planner.describe(&planner.program.queries[number].plan) });
    }

    pub(super) fn gave_up(&mut self, why: GaveUp, now: impl Into<Option<&'static str>>) {
        self.decided(|_| Decision::GaveUp { why, now: now.into() });
    }

    pub(super) fn description(&self, plan: &Plan, of: &For, then: &Then) -> Description {
        let is_value = matches!(of, For::Constant(_));
        let mut while_reading = self.steps_of(plan, is_value, true);
        let mut operators = plan.operators();
        operators.retain(|operator| says_something(operator, is_value));
        let after = operators.iter().position(|operator| matches!(operator, Plan::Window { .. } | Plan::Sort { .. }));
        let afterwards = after.map_or(vec![], |after| while_reading.split_off(after));
        let groups = operators.iter().position(|operator| matches!(operator, Plan::Aggregate { .. }));
        Description { title: self.title(of, then), plan: self.describe(plan), while_reading, afterwards, groups }
    }

    /// Keeps what the result of a part is called, for those that read it.
    pub(super) fn remember_label(&mut self, part: usize, of: &For) {
        if let For::Query(query) = of {
            let named = self.recursion_from(*query).unwrap_or(*query);
            self.labels.extend(self.program.queries[named].label.clone().map(|label| (part, label)));
        }
    }

    /// The recursion that has this query as its first part. Its result becomes the one of all rounds.
    pub(super) fn recursion_from(&self, first: usize) -> Option<usize> {
        (0..self.program.queries.len()).find(|number| self.recursion(*number).is_some_and(|recursion| matches!(recursion.rounds, Rounds::First(query) if query == first)))
    }

    /// What a part is for.
    fn title(&self, of: &For, then: &Then) -> String {
        let at_most = |then: &Then| if let Then::Store { unless: Some(most), .. } = then { format!(", at most {} rows", grouped(most - 1)) } else { String::new() };
        match of {
            For::Result => MAIN.into(),
            For::Constant(_) => "scalar subquery".into(),
            For::Query(query) => match self.recursion_from(*query) {
                Some(recursion) => format!("{} (first part)", self.name_of_query(recursion)),
                None => self.name_of_query(*query) + &at_most(then),
            },
            For::Attempt(Attempt { reader, place, .. }) => {
                let what = match place {
                    Place::Keys(_) => "keys of ranges",
                    Place::Length => "length of ranges",
                    _ => "filter",
                };
                format!("{what} for {}{}", self.name_of_query(*reader), at_most(then))
            }
            For::Rounds(recursion) => format!("recursion of {}", self.name_of_query(*recursion)),
            For::Check => "check for endless recursion".into(),
        }
    }

    pub(super) fn describe(&self, plan: &Plan) -> String {
        let tables = self.names_of_tables(plan);
        let source = match plan.source() {
            Plan::Join { tree, .. } => {
                let numbers = plan.numbers_of_tables();
                describe_tree(tree, &|input| tables[numbers.iter().position(|number| *number == input).expect("it's a table")].clone())
            }
            _ => tables[0].clone(),
        };
        [source].into_iter().chain(self.steps_of(plan, false, false)).collect::<Vec<_>>().join(" → ")
    }

    /// What happens with the rows of its tables, one after the other. The names of keys are only known for a part.
    fn steps_of(&self, plan: &Plan, is_value: bool, with_keys: bool) -> Vec<String> {
        let keys_of = |input: &Plan, keys: &[crate::Expr]| {
            let names = if with_keys { self.names_of(input, &Default::default()) } else { vec![] };
            let text = if names.is_empty() { String::new() } else { keys.iter().map(|key| key.to_sql(&|column| names[column].clone())).collect::<Vec<_>>().join(", ") };
            if text.is_empty() || text.chars().count() > LONGEST_KEYS { extension::counted(keys.len(), "column") } else { text }
        };
        let step = |operator: &Plan| match operator {
            Plan::Filter { .. } => "filter".to_string(),
            Plan::Aggregate { keys, sets, .. } if keys.is_empty() && sets.is_empty() => "aggregate".into(),
            Plan::Aggregate { input, keys, sets, aggregates } if sets.is_empty() => format!("{} {}", if aggregates.is_empty() { "distinct" } else { "group by" }, keys_of(input, keys)),
            Plan::Aggregate { sets, .. } => format!("group by {} grouping sets", sets.len()),
            Plan::Window { functions, .. } => if functions.len() == 1 { "window".into() } else { format!("{} windows", functions.len()) },
            Plan::Sort { .. } => "sort".into(),
            Plan::Limit { offset, rows, .. } => {
                let limit = rows.map(|rows| format!("limit {rows}"));
                limit.into_iter().chain((*offset > 0).then(|| format!("offset {offset}"))).collect::<Vec<_>>().join(" ")
            }
            _ => unreachable!("the others don't say anything"),
        };
        plan.operators().into_iter().filter(|operator| says_something(operator, is_value)).map(step).collect()
    }

    /// What the tables of a plan are called. If one is there several times, these have numbers.
    pub(super) fn names_of_tables(&self, plan: &Plan) -> Vec<String> {
        let mut names: Vec<String> = plan.tables().into_iter().map(|(origin, _)| self.name_of(origin)).collect();
        for number in 1..names.len() {
            let before = names[..number].iter().filter(|name| **name == names[number]).count();
            if before > 0 {
                names[number] += &format!(" #{}", before + 1);
            }
        }
        names
    }

    /// A subquery is called as in the statement, if it has a name there.
    pub(super) fn name_of_query(&self, number: usize) -> String {
        match &self.program.queries[number].label {
            Some(label) => label.clone(),
            None if number == self.program.root => MAIN.into(),
            None => format!("subquery {number}"),
        }
    }

    pub(super) fn name_of(&self, origin: &Origin) -> String {
        match origin {
            Origin::Table(number) => self.sources[*number].name.clone(),
            Origin::Query(number) => self.name_of_query(*number),
            Origin::Stored(part) => match (self.labels.get(part), self.steps.get(part)) {
                // Otherwise, a table of the statement and a subquery could look the same.
                (Some(label), Some(step)) if self.sources.iter().any(|source| source.name == *label) => format!("{label} (step {step})"),
                (Some(label), _) => label.clone(),
                (None, Some(step)) => format!("step {step}"),
                (None, None) => "a subquery".into(),
            },
            Origin::Union { sides, .. } => format!("({})", self.names_of_sides(sides).join(" ∪ ")),
            Origin::Unnested(of) if of.added == Added::Lists => format!("unnest({})", self.name_of(&of.side.origin)),
            Origin::Unnested(of) => format!("generate_series({})", self.name_of(&of.side.origin)),
            Origin::Chosen(chosen) => format!("{} at rows of {}", self.name_of(&chosen.of), self.name_of(&chosen.by)),
            Origin::Constants(_) => "values".into(),
            Origin::Progression(of) => format!("generate_series ({} rows)", grouped(of.rows)),
            Origin::Joined => "joined rows".into(),
            Origin::Recursion(_) => "recursion".into(),
            Origin::LastRound(_) => "last round".into(),
        }
    }

    fn names_of_sides(&self, sides: &[Side]) -> Vec<String> {
        sides.iter().map(|side| self.name_of(&side.origin)).collect()
    }

    /// For each table of a plan, what its sides are called if it's made of several.
    pub(super) fn sides_of_tables(&self, plan: &Plan) -> Vec<Vec<String>> {
        plan.tables().into_iter().map(|(origin, _)| if let Origin::Union { sides, .. } = origin { self.names_of_sides(sides) } else { vec![] }).collect()
    }
}

/// Whether an operator is a step of its own. If it's the plan of a `value`, it ends after two rows, because these are an error.
pub(super) fn says_something(operator: &Plan, is_value: bool) -> bool {
    match operator {
        Plan::Limit { offset: 0, rows: Some(2), .. } => !is_value,
        Plan::Limit { offset: 0, rows: None, .. } => false,
        Plan::Filter { .. } | Plan::Aggregate { .. } | Plan::Window { .. } | Plan::Sort { .. } | Plan::Limit { .. } => true,
        Plan::Scan { .. } | Plan::Join { .. } | Plan::Project { .. } => false,
    }
}

fn describe_tree(tree: &JoinTree, name: &dyn Fn(usize) -> String) -> String {
    match tree {
        JoinTree::Table(input) => name(*input),
        JoinTree::Inner { parts, .. } => match &parts.iter().map(|part| describe_tree(part, name)).collect::<Vec<_>>()[..] {
            [only] => only.clone(),
            all => format!("({})", all.join(" ⋈ ")),
        },
        JoinTree::Other { kind, left, right, .. } => format!("({} {} {})", describe_tree(left, name), word_for(kind), describe_tree(right, name)),
    }
}

pub(super) fn word_for(kind: &JoinKind) -> &'static str {
    match kind {
        JoinKind::Left => "left",
        JoinKind::Full => "full",
        JoinKind::Single => "single",
        JoinKind::Semi => "semi",
        JoinKind::Anti => "anti",
        JoinKind::Mark(_) | JoinKind::In(..) => "mark",
        JoinKind::Best(_) => "asof",
    }
}

/// Short names for the tables of a statement: a file without its folder and ending, and a table without its database. If two are the same, they have as much of the rest as it takes to
/// tell them apart.
pub fn short_names(names: &[String]) -> Vec<String> {
    let parts: Vec<(Vec<String>, &str)> = names.iter().map(|name| parts_of(name)).collect();
    // A pattern such as `*.parquet` only says something together with its folder.
    let says_something = |part: &String| part.split('.').next().is_some_and(|name| name.chars().any(char::is_alphanumeric));
    let least = |parts: &[String]| parts.iter().rev().position(says_something).map_or(parts.len(), |last| last + 1);
    let short = |(parts, between): &(Vec<String>, &str), count: usize| parts[parts.len() - count..].join(between);
    let of_name = |of: &(Vec<String>, &str)| {
        let is_enough = |count: &usize| parts.iter().all(|other| other.0 == of.0 || other.0.len() < *count || short(other, *count) != short(of, *count));
        short(of, (least(&of.0)..=of.0.len()).find(is_enough).unwrap_or(of.0.len()))
    };
    parts.iter().map(of_name).collect()
}

/// The parts of a name, and what's between them.
fn parts_of(name: &str) -> (Vec<String>, &'static str) {
    /// Of files that are tables.
    const ENDINGS: [&str; 9] = ["parquet", "csv", "tsv", "json", "jsonl", "ndjson", "vortex", "gz", "zst"];
    match InSource::of(name) {
        Some(InSource { source, asked: Asked::Table(parts), .. }) => return ([source].into_iter().chain(parts).collect(), "."),
        Some(InSource { source, function, number, .. }) => return (vec![source, format!("{function} {number}")], "."),
        None => {}
    }
    // Such as `read_csv('logs/*.txt', delim = ';')`.
    let given = name.split_once('(').filter(|(function, _)| function.chars().all(|character| character.is_alphanumeric() || character == '_'));
    let path = without_query(given.and_then(|(_, arguments)| arguments.split('\'').nth(1)).unwrap_or(name));
    let mut parts: Vec<String> = path.split('/').map(String::from).collect();
    let file = parts.last_mut().expect("there's always a part");
    while let Some((rest, ending)) = file.rsplit_once('.')
        && !rest.is_empty()
        && ENDINGS.contains(&&ending.to_lowercase()[..])
    {
        *file = rest.into();
    }
    (parts, "/")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_short() {
        for (names, expected) in [
            (&["data/orders.parquet", "s3://bucket/2024/customer.csv.gz", "few"][..], &["orders", "customer", "few"][..]),
            (&["a/2024/x.parquet", "b/2024/x.parquet", "x/y.json"], &["a/2024/x", "b/2024/x", "y"]),
            (&["x.parquet", "b/x.parquet"], &["x", "b/x"]),
            (&["events/*/*.parquet", "hits_*.parquet", "*.csv"], &["events/*/*", "hits_*", "*"]),
            (&["https://example.com/v1.2/hits.parquet?key=a/b.c"], &["hits"]),
            (&["\"shop\".public.orders", "\"shop\".old.orders", "\"shop\".public.\"a.b\""], &["public.orders", "old.orders", "a.b"]),
            (&["read_csv('logs/*.txt', delim = ';')", "read_json(['a/x.json', 'a/y.json'])"], &["logs/*.txt", "x"]),
            (&["\"shop\"(postgres_query 1) SELECT a/b FROM c"], &["postgres_query 1"]),
        ] {
            let names: Vec<String> = names.iter().map(|name| name.to_string()).collect();
            assert_eq!(short_names(&names), expected, "{names:?}");
        }
    }
}
