//! Filters tables before their rows are combined with those of others in many ways:
//!
//! ```text
//! SELECT ... FROM a JOIN b ON a.k = b.k JOIN c ON a.x < c.x WHERE a.s || b.s LIKE '%some text%'
//!
//! before: a, b and c joined  →  the texts of all of these rows  →  the filter
//! after:  a joined with b  →  their texts  →  the filter  →  the join with c
//! ```
//!
//! Text from several tables is only put together after the last join, because there are usually the fewest rows then. But if nothing has to be the same in
//! another table, each row can have a match in most of its rows. So it's better to know before which ones are needed at all. The tables can also come from a
//! subquery, whose joins are a part of the tree then.
//!
//! The same goes for conditions that don't connect their tables by something that has to be the same, so that all pairs of rows have to be compared:
//!
//! ```text
//! nation LEFT JOIN customer ON c_name LIKE '%' || n_name || '%' LEFT JOIN orders ON o_custkey % 25 = n_nationkey
//!
//! before: for each order, its nation is compared with all customers
//! after:  each nation is compared with all customers once, and that's stored
//! ```
//!
//! That only pays off if other tables have several matches for the same pair, so it's [estimated](Sizes) from the number of rows. It can still turn out that too many
//! pairs match. So storing them is an attempt, and if there are too many, everything runs together as before.

use super::{ComparingPairs, Connections, Planner, duplicates::Groups, group_first::KeyCount, joins::{JoinKey, LinkKind, equal_sides, flat}, outer_first::{PART, STORED_ROW}};
use crate::{Comparison, Expr, ExprKind, JoinInput, JoinKind, JoinTree, Origin, Plan, plan::{Numbering, conditions_of}};
use std::collections::{BTreeMap, BTreeSet};

/// About how many nanoseconds of a thread it takes to compare a pair, with functions of text and without.
const TEXT_PAIR: f64 = 5.0;
const PAIR: f64 = 1.0;

/// It has to save this many times as much as it probably costs, because the number of rows is only an estimate.
const FAR_BETTER: f64 = 2.0;

/// A condition of another table that isn't among the compared ones may leave so few rows of these that hardly any pairs have to be compared, which nobody knows before. The same
/// goes for a `LIMIT`. Then comparing all of them may only take this many nanoseconds of a thread.
const MOST_IN_VAIN: f64 = 100_000_000.0;

/// Which share of the rows is left if there's a condition. That's only a guess.
const FILTERED: f64 = 0.1;

impl Planner<'_> {
    pub(super) fn filter_before_pairs(&mut self, number: usize) -> bool {
        let plan = &self.program.queries[number].plan;
        let Plan::Join { inputs, tree } = plan.source() else { return false };
        let Some((tree, tables)) = tree.with_filtered_part(&Numbering::new(inputs)) else { return false };
        let plan = plan.over_tables(Plan::Join { inputs: inputs.clone(), tree }, &Expr::clone);
        let Some(plan) = plan.with_own_table(&tables, &mut |part| self.add_separate(part)) else { return false };
        self.set_plan(number, plan);
        true
    }

    /// Compares all pairs of some tables in a query of their own, if they would be compared many times otherwise.
    pub(super) fn compare_pairs_first(&mut self, number: usize) -> bool {
        let (plan, state) = (&self.program.queries[number].plan, &self.states[number]);
        let (Plan::Join { inputs, tree }, Some(connections)) = (plan.source(), &state.connections) else { return false };
        // How many rows there are is only known once all subqueries have run.
        let is_possible = |input: &JoinInput| match input {
            JoinInput::Table { origin, keeps_order, .. } => !keeps_order && !matches!(origin, Origin::Query(_) | Origin::Recursion(_) | Origin::LastRound(_)),
            _ => true,
        };
        if state.compares_together || !inputs.iter().all(is_possible) {
            return false;
        }
        let numbering = Numbering::new(inputs);
        let sizes = Sizes::new(plan, connections, tree);
        let is_slow = |input: &usize| matches!(&inputs[*input], JoinInput::Table { origin: Origin::Table(source), .. } if self.sources[*source].is_slow);
        let ends_early = plan.ends_early();
        let always = if let ComparingPairs::UpTo(most) = self.options.pairs { Some(most) } else { None };
        let mut best: Option<(f64, usize, Compared)> = None;
        for compared in tree.compared(&numbering) {
            let Compared { tables, last, has_text, .. } = &compared;
            // Without any others, nothing would be left to do after it.
            if tree.tables().iter().all(|table| tables.contains(table)) {
                continue;
            }
            let each = if *has_text { TEXT_PAIR } else { PAIR };
            let pairs = sizes.rows(tables) * each;
            let together = if last.is_some_and(|last| sizes.comes_last(last)) { pairs } else { sizes.rows(&sizes.copied) * each };
            let saved = together - pairs - FAR_BETTER * PART as f64;
            // Rows of the left side stay without a match.
            let most = (saved / FAR_BETTER / STORED_ROW as f64) as usize;
            let is_enough = most as f64 > sizes.rows(&compared.kept);
            let is_risky = ends_early || sizes.can_be_reduced(tables);
            // They'd be read again if there are too many pairs.
            let is_certain = || most as f64 >= sizes.rows(tables) || !tables.iter().any(is_slow);
            if always.is_some() || is_enough && !(is_risky && pairs > MOST_IN_VAIN) && is_certain() {
                let most = always.unwrap_or(most);
                if best.as_ref().is_none_or(|(other, ..)| saved > *other) {
                    best = Some((saved, most, compared));
                }
            }
        }
        let Some((_, most, Compared { tree, tables, .. })) = best else { return false };
        let plan = plan.over_tables(Plan::Join { inputs: inputs.clone(), tree }, &Expr::clone);
        let before = self.program.queries.len();
        let mut added = None;
        let new = plan.with_own_table(&tables, &mut |part| *added.insert(self.add_separate(part)));
        // Another query may have the same tables, but it needs all of the rows.
        let (Some(plan), Some(part)) = (new, added.filter(|part| *part >= before)) else {
            self.states[number].compares_together = true;
            return false;
        };
        (self.states[part].most, self.states[part].compares_pairs) = (Some(most), true);
        self.set_plan(number, plan);
        true
    }
}

/// How many rows there are, as far as that's known before the joins. All tables are called by the numbers of their inputs.
pub(super) struct Sizes<'a> {
    /// About how many rows of each table are left after its own conditions, and how many there are.
    pub(super) rows: BTreeMap<usize, f64>,
    pub(super) all_rows: BTreeMap<usize, f64>,
    /// For each key, about how many different values it has in each table, and how many of these can have a match in the others.
    values: Vec<BTreeMap<usize, f64>>,
    keys: Vec<BTreeMap<usize, f64>>,
    /// The tables that others need a match in, but nothing else.
    matched: BTreeSet<usize>,
    /// The tables whose rows become a part of the result. Others only say whether there's a match.
    pub(super) copied: BTreeSet<usize>,
    /// Those with a condition of their own, where rows of others without a match are left out.
    reducing: BTreeSet<usize>,
    /// Those that are the right side of an outer join, all of whose rows are needed.
    whole: BTreeSet<usize>,
    /// The input of each table, and what its keys are.
    inputs: Vec<usize>,
    of_keys: &'a [JoinKey],
}

impl<'a> Sizes<'a> {
    pub(super) fn new(plan: &Plan, connections: &'a Connections, tree: &JoinTree) -> Sizes<'a> {
        let Connections { tables, keys, links } = connections;
        let inputs = plan.numbers_of_tables();
        let all = |table: usize| tables[table].facts.estimated_rows.0.max(1) as f64;
        // A stored result has passed its filter already, as far as that's possible.
        let is_stored = |table: usize| matches!(plan.tables()[table].0, Origin::Stored(_));
        let rows = |table: usize| if tables[table].is_filtered() && !is_stored(table) { (all(table) * FILTERED).max(1.0) } else { all(table) };
        let different = |(table, value): (&usize, &Expr)| {
            let bounds = value.bounds(&|column| tables[*table].facts.of(column));
            (inputs[*table], (bounds.max as f64 - bounds.min as f64 + 1.0).clamp(1.0, all(*table)))
        };
        let only_matched = tree.only_matched();
        let values: Vec<BTreeMap<usize, f64>> = keys.iter().map(|key| key.of.iter().map(different).collect()).collect();
        let adds = |side: Option<usize>| std::iter::successors(side, |link| links[*link].outer).any(|link| links[link].kind.adds_right() || links[link].kind == LinkKind::Mark);
        let of = |is_wanted: &dyn Fn(usize) -> bool| (0..tables.len()).filter(|table| is_wanted(*table)).map(|table| inputs[table]).collect::<BTreeSet<_>>();
        Sizes {
            rows: (0..tables.len()).map(|table| (inputs[table], rows(table))).collect(),
            all_rows: (0..tables.len()).map(|table| (inputs[table], all(table))).collect(),
            keys: values.clone(),
            values,
            matched: of(&|table| links.iter().any(|link| link.right == table && link.outer.is_none() && link.kind == LinkKind::Semi)),
            copied: tree.tables().into_iter().filter(|input| !only_matched.contains(input)).collect(),
            reducing: of(&|table| tables[table].is_filtered() && !adds(tables[table].side)),
            whole: of(&|table| !tables[table].is_filtered() && links.iter().any(|link| link.right == table && link.outer.is_none() && link.kind == LinkKind::Left)),
            inputs,
            of_keys: keys,
        }
    }

    /// Takes over what turned out to be the case for tables that were stored.
    pub(super) fn counted(mut self, counted: &[KeyCount]) -> Self {
        for KeyCount { table, keys, rows, different, .. } in counted {
            let input = self.inputs[*table];
            self.rows.insert(input, (*rows).max(1) as f64);
            let mut left = (*different).max(1) as f64;
            for key in keys {
                let values = self.values[*key].get(&input).copied().unwrap_or(left).min(left);
                left = (left / values).max(1.0);
                self.values[*key].insert(input, values);
                // Whatever else the others have there has no match.
                self.keys[*key].values_mut().for_each(|other| *other = other.min(values));
            }
        }
        self
    }

    /// About how many different values a column of the inputs has, if it's a key.
    pub(super) fn values_of(&self, column: usize, numbering: &Numbering) -> Option<f64> {
        let input = numbering.owner(column);
        let table = self.inputs.iter().position(|other| *other == input)?;
        let own = ExprKind::Column(column - numbering.columns_of(input).start);
        let of_key = self.of_keys.iter().zip(&self.values).filter(|(key, _)| key.of.get(&table).is_some_and(|value| value.kind == own));
        of_key.filter_map(|(_, values)| values.get(&input).copied()).min_by(f64::total_cmp)
    }

    /// About how many rows all joins return, without conditions that aren't keys.
    pub(super) fn pairs(&self) -> f64 {
        self.joined(&self.copied, &self.rows, &self.matched)
    }

    /// The same as [`Self::rows`], also if several keys of a table belong together: then there are at most as many of them as rows. `rows` says how many each table has. Only rows
    /// count that also have a match in all tables of `matched`.
    pub(super) fn joined(&self, tables: &BTreeSet<usize>, rows: &BTreeMap<usize, f64>, matched: &BTreeSet<usize>) -> f64 {
        let mut left = tables.clone();
        let Some(first) = tables.iter().copied().max_by(|a, b| rows[a].total_cmp(&rows[b])) else { return 1.0 };
        left.remove(&first);
        let mut all = rows[&first];
        let keys_of = |table: usize| self.keys.iter().enumerate().filter_map(move |(key, of)| Some((key, *of.get(&table)?)));
        let mut known: BTreeMap<usize, f64> = keys_of(first).collect();
        // Whether a table has no key in common with those before it, and how many different ones there are in both.
        let shared = |table: usize, known: &BTreeMap<usize, f64>, all: f64| {
            let shared: Vec<(f64, f64)> = keys_of(table).filter_map(|(key, values)| Some((values, *known.get(&key)?))).collect();
            let own = shared.iter().map(|(own, _)| own).product::<f64>().min(rows[&table]);
            (shared.is_empty(), own, shared.iter().map(|(_, other)| other).product::<f64>().min(all.max(1.0)))
        };
        while !left.is_empty() {
            let matches = |table: usize| {
                let (is_alone, own, others) = shared(table, &known, all);
                (is_alone, rows[&table] / own.max(others))
            };
            let next = left.iter().map(|table| (matches(*table), *table)).min_by(|((a, few), _), ((b, more), _)| a.cmp(b).then(few.total_cmp(more)));
            let ((_, matches), next) = next.expect("there are some left");
            all *= matches;
            for (key, values) in keys_of(next) {
                known.entry(key).and_modify(|known| *known = known.min(values)).or_insert(values);
            }
            left.remove(&next);
        }
        for table in matched {
            let (_, own, others) = shared(*table, &known, all);
            all *= (own / others).min(1.0);
        }
        all.max(1.0)
    }

    /// About how many rows these tables have once they are joined, without all conditions that aren't keys. If a key has more different values in one table than in
    /// another one, that's how many of them have a match.
    pub(super) fn rows(&self, tables: &BTreeSet<usize>) -> f64 {
        let all = tables.iter().map(|table| self.rows[table]).product::<f64>();
        let of_key = |key: &BTreeMap<usize, f64>| {
            let values: Vec<f64> = key.iter().filter(|(table, _)| tables.contains(table)).map(|(_, values)| *values).collect();
            values.iter().copied().fold(1.0, f64::max).powi(values.len().saturating_sub(1) as i32)
        };
        (all / self.keys.iter().map(of_key).product::<f64>()).max(1.0)
    }

    /// Whether a table certainly comes last. Then each of its rows is only compared once with all of its matches.
    fn comes_last(&self, table: usize) -> bool {
        self.whole.contains(&table) && self.copied.iter().all(|other| self.all_rows[other] <= self.all_rows[&table])
    }

    /// Whether other tables could leave only a few rows of these.
    fn can_be_reduced(&self, tables: &BTreeSet<usize>) -> bool {
        !self.reducing.is_subset(tables)
    }
}

/// Tables that are compared with each other.
struct Compared {
    /// The whole tree, where they are a part of their own.
    tree: JoinTree,
    tables: BTreeSet<usize>,
    /// Those whose rows are all needed, whether they have a match or not.
    kept: BTreeSet<usize>,
    /// If it's an outer join with a single table on the right, that one.
    last: Option<usize>,
    /// Whether the condition is about functions of text.
    has_text: bool,
}

impl JoinTree {
    /// All conditions that aren't just about something that has to be the same, each with the tables that it needs.
    fn compared(&self, numbering: &Numbering) -> Vec<Compared> {
        let within = |part: &JoinTree, around: &dyn Fn(JoinTree) -> JoinTree| -> Vec<Compared> {
            part.compared(numbering).into_iter().map(|compared| Compared { tree: around(compared.tree), ..compared }).collect()
        };
        match self {
            JoinTree::Table(_) => vec![],
            JoinTree::Inner { parts, on } if parts.len() > 1 && parts.iter().any(|part| matches!(part, JoinTree::Inner { .. })) => flat(parts.clone(), conditions_of(on)).compared(numbering),
            JoinTree::Inner { parts, on } => {
                let mut all: Vec<Compared> = parts.iter().enumerate().flat_map(|(number, part)| {
                    within(part, &|part| {
                        let mut parts = parts.clone();
                        parts[number] = part;
                        JoinTree::Inner { parts, on: on.clone() }
                    })
                }).collect();
                let columns = JoinTree::columns_of_parts(parts, numbering);
                let parts_of = |expr: &Expr| -> BTreeSet<usize> { (0..parts.len()).filter(|part| !columns[*part].is_disjoint(&expr.column_numbers())).collect() };
                let conditions = conditions_of(on);
                let mut connected = Groups::new(parts.len());
                let mut directly = vec![];
                for [a, b] in conditions.iter().filter(|condition| !condition.is_fallible()).flat_map(equal_sides) {
                    let (a, b) = (parts_of(&a), parts_of(&b));
                    if a.len() == 1 && b.len() == 1 && a != b {
                        let both: BTreeSet<usize> = a.into_iter().chain(b).collect();
                        connected.connect(both.iter().copied());
                        directly.push(both);
                    }
                }
                for condition in conditions.iter().filter(|condition| !is_range(condition, numbering)) {
                    let of = parts_of(condition);
                    let groups: BTreeSet<usize> = of.iter().map(|part| connected.of(*part)).collect();
                    if groups.len() < 2 {
                        continue;
                    }
                    // Of what has to be the same in several of these, only the tables of the condition are needed if they are connected without any others.
                    let mut own = Groups::new(parts.len());
                    directly.iter().filter(|both| both.is_subset(&of)).for_each(|both| own.connect(both.iter().copied()));
                    let is_whole = |group: usize| of.iter().filter(|part| connected.of(**part) == group).map(|part| own.of(*part)).collect::<BTreeSet<_>>().len() == 1;
                    let is_first = |part: usize| of.contains(&part) || groups.contains(&connected.of(part)) && !is_whole(connected.of(part));
                    let (tree, tables) = JoinTree::with_pairs_first(parts, on, numbering, condition, &is_first);
                    all.push(Compared { tree, tables, kept: BTreeSet::new(), last: None, has_text: condition.needs_table() || condition.compares_texts() });
                }
                all
            }
            JoinTree::Other { kind, left, right, on } => {
                let mut all = within(left, &|left| JoinTree::Other { kind: kind.clone(), left: Box::new(left), right: right.clone(), on: on.clone() });
                // For all others, a match is looked for before anything is combined.
                if !matches!(kind, JoinKind::Left | JoinKind::Single) {
                    return all;
                }
                all.extend(within(right, &|right| JoinTree::Other { kind: kind.clone(), left: left.clone(), right: Box::new(right), on: on.clone() }));
                let (of_left, of_right) = (left.columns(numbering), right.columns(numbering));
                let is_about = |expr: &Expr, side: &BTreeSet<usize>| !side.is_disjoint(&expr.column_numbers());
                let is_key = |condition: &Expr| {
                    let owner = |side: &Expr| side.column_numbers().into_iter().map(|column| numbering.owner(column)).collect::<BTreeSet<_>>().len() == 1;
                    equal_sides(condition).iter().any(|[a, b]| owner(a) && owner(b) && is_about(a, &of_left) != is_about(b, &of_left))
                };
                let conditions = conditions_of(on);
                let mut rest = conditions.iter().filter(|condition| is_about(condition, &of_left) && is_about(condition, &of_right) && !is_key(condition) && !is_range(condition, numbering)).peekable();
                if rest.peek().is_none() {
                    return all;
                }
                let has_text = rest.any(|condition| condition.needs_table() || condition.compares_texts());
                let needed: BTreeSet<usize> = conditions.iter().flat_map(|condition| condition.column_numbers()).filter(|column| !of_right.contains(column)).collect();
                let join = |left: JoinTree| JoinTree::Other { kind: kind.clone(), left: Box::new(left), right: right.clone(), on: on.clone() };
                let (tree, tables) = (**left).clone().joined_early(&needed, &join, numbering);
                let last = if let (JoinKind::Left, JoinTree::Table(table)) = (kind, &**right) { Some(*table) } else { None };
                let own: BTreeSet<usize> = right.tables().into_iter().collect();
                all.push(Compared { tree, kept: &tables - &own, tables, last, has_text });
                all
            }
        }
    }

    /// An inner join where some of the parts are joined first, because a condition is about these. If one of them has joins of its own, only the tables in there that
    /// the condition needs.
    fn with_pairs_first(parts: &[JoinTree], on: &Option<Expr>, numbering: &Numbering, condition: &Expr, is_first: &dyn Fn(usize) -> bool) -> (JoinTree, BTreeSet<usize>) {
        let (mut others, mut rest) = (vec![], None);
        let mut first = JoinTree::Inner { parts: parts.to_vec(), on: on.clone() };
        if !(0..parts.len()).all(is_first) {
            let without = conditions_of(on).into_iter().filter(|other| other != condition).reduce(Expr::and);
            let JoinTree::Inner { mut parts, on } = JoinTree::with_some_first(parts, &without, numbering, is_first).0 else { unreachable!("it's an inner join") };
            // If it fails, that may be for a row that the others would have removed. Then all of this was in vain.
            first = parts.remove(0).filtered(condition.clone());
            (others, rest) = (parts, on);
        }
        let JoinTree::Inner { parts: mut own, on } = first else { unreachable!("it's an inner join of these") };
        let mut conditions = conditions_of(&on);
        let (mut first, mut tables) = (None, own.iter().flat_map(JoinTree::tables).collect());
        if let Some(composite) = own.iter().position(|part| matches!(part, JoinTree::Other { .. })) {
            let part = own.remove(composite);
            let columns = part.columns(numbering);
            let needed: BTreeSet<usize> = condition.column_numbers().intersection(&columns).copied().collect();
            let of_own: BTreeSet<usize> = own.iter().flat_map(|part| part.columns(numbering)).collect();
            let is_possible = |other: &Expr, left: &BTreeSet<usize>| other.column_numbers().iter().all(|column| left.contains(column) || of_own.contains(column)) && (!other.is_fallible() || other == condition);
            let join = |left: JoinTree| {
                let left_columns = left.columns(numbering);
                let on = conditions.iter().filter(|condition| is_possible(condition, &left_columns)).cloned().reduce(Expr::and);
                JoinTree::Inner { parts: [vec![left], own.clone()].concat(), on }
            };
            let (tree, early) = part.joined_early(&needed, &join, numbering);
            let columns = early.iter().flat_map(|input| numbering.columns_of(*input)).collect();
            conditions.retain(|condition| !is_possible(condition, &columns));
            (first, tables) = (Some(tree), early);
            rest = rest.into_iter().chain(conditions.drain(..)).reduce(Expr::and);
        }
        let first = first.unwrap_or_else(|| JoinTree::Inner { parts: own, on: conditions.into_iter().reduce(Expr::and) });
        let tree = if others.is_empty() && rest.is_none() { first } else { JoinTree::Inner { parts: [vec![first], others].concat(), on: rest } };
        (tree, tables)
    }

    /// Adds a join as early as possible. This tree becomes its left side, but tables that its condition doesn't need are joined after it. `needed` has the
    /// columns that it does. Also returns the tables of the join.
    ///
    /// ```text
    /// (a JOIN b) LEFT JOIN c ON a.s || c.s = ''  →  (a LEFT JOIN c ON a.s || c.s = '') JOIN b
    /// ```
    fn joined_early(self, needed: &BTreeSet<usize>, join: &dyn Fn(JoinTree) -> JoinTree, numbering: &Numbering) -> (JoinTree, BTreeSet<usize>) {
        match self {
            JoinTree::Inner { parts, on } if parts.len() > 1 => {
                let columns = JoinTree::columns_of_parts(&parts, numbering);
                let is_first = |part: usize| !columns[part].is_disjoint(needed);
                let count = (0..parts.len()).filter(|part| is_first(*part)).count();
                if count > 0 && count < parts.len() && needed.is_subset(&columns.iter().flatten().copied().collect()) {
                    let (tree, _) = JoinTree::with_some_first(&parts, &on, numbering, &is_first);
                    let JoinTree::Inner { mut parts, on } = tree else { unreachable!("it's still an inner join") };
                    let first = match parts.remove(0) {
                        JoinTree::Inner { mut parts, on: None } if parts.len() == 1 => parts.remove(0),
                        first => first,
                    };
                    let (first, tables) = first.joined_early(needed, join, numbering);
                    parts.insert(0, first);
                    return (JoinTree::Inner { parts, on }, tables);
                }
                (JoinTree::Inner { parts, on }).with_join(join)
            }
            JoinTree::Other { kind, left, right, on } if !kind.keeps_right() && needed.is_subset(&left.columns(numbering)) => {
                let all = left.tables();
                let (early, tables) = (*left).clone().joined_early(needed, join, numbering);
                // Rows that it removes don't have to be compared at all.
                let removes = matches!(kind, JoinKind::Semi | JoinKind::Anti);
                if removes && all.iter().all(|table| tables.contains(table)) {
                    return JoinTree::Other { kind, left, right, on }.with_join(join);
                }
                (JoinTree::Other { kind, left: Box::new(early), right, on }, tables)
            }
            tree => tree.with_join(join),
        }
    }

    fn with_join(self, join: &dyn Fn(JoinTree) -> JoinTree) -> (JoinTree, BTreeSet<usize>) {
        let tree = join(self);
        let tables = tree.tables().into_iter().collect();
        (tree, tables)
    }
}

impl JoinTree {
    /// The same tree, where the tables that such a filter is about are joined first. Also returns which ones these are.
    fn with_filtered_part(&self, numbering: &Numbering) -> Option<(JoinTree, BTreeSet<usize>)> {
        match self {
            JoinTree::Table(_) => None,
            JoinTree::Inner { parts, on } => {
                if let [JoinTree::Other { kind, left, right, on: own }] = &parts[..] {
                    // What's only about the left side can be checked before the join.
                    let columns = left.columns(numbering);
                    let is_before = |condition: &Expr| !kind.keeps_right() && is_filter(condition, numbering) && condition.column_numbers().is_subset(&columns);
                    let (before, after): (Vec<Expr>, Vec<Expr>) = conditions_of(on).into_iter().partition(is_before);
                    let left = before.into_iter().fold((**left).clone(), JoinTree::filtered);
                    let (left, tables) = left.with_filtered_part(numbering)?;
                    let only = JoinTree::Other { kind: kind.clone(), left: Box::new(left), right: right.clone(), on: own.clone() };
                    return Some((JoinTree::Inner { parts: vec![only], on: after.into_iter().reduce(Expr::and) }, tables));
                }
                // Inner joins within others are like a single one.
                if parts.iter().any(|part| matches!(part, JoinTree::Inner { .. })) {
                    return flat(parts.clone(), conditions_of(on)).with_filtered_part(numbering);
                }
                let (conditions, columns) = (conditions_of(on), JoinTree::columns_of_parts(parts, numbering));
                let parts_of = |expr: &Expr| -> BTreeSet<usize> { (0..parts.len()).filter(|part| !columns[*part].is_disjoint(&expr.column_numbers())).collect() };
                // Everything that's connected by something that has to be the same.
                let mut connected = Groups::new(parts.len());
                for [a, b] in conditions.iter().filter(|condition| !condition.is_fallible()).flat_map(equal_sides) {
                    let (a, b) = (parts_of(&a), parts_of(&b));
                    if a.len() == 1 && b.len() == 1 {
                        connected.connect(a.into_iter().chain(b));
                    }
                }
                let filters = conditions.iter().filter(|condition| is_filter(condition, numbering)).map(parts_of);
                let of_filters = filters.map(|of| of.into_iter().map(|part| connected.of(part)).collect::<BTreeSet<_>>());
                let group = of_filters.filter(|groups| groups.len() == 1).flatten().next()?;
                let is_own = |part: usize| connected.of(part) == group;
                (0..parts.len()).any(|part| !is_own(part)).then(|| JoinTree::with_some_first(parts, on, numbering, &is_own))
            }
            JoinTree::Other { kind, left, right, on } => {
                let (left, tables) = left.with_filtered_part(numbering)?;
                Some((JoinTree::Other { kind: kind.clone(), left: Box::new(left), right: right.clone(), on: on.clone() }, tables))
            }
        }
    }

    pub(super) fn columns_of_parts(parts: &[JoinTree], numbering: &Numbering) -> Vec<BTreeSet<usize>> {
        parts.iter().map(|part| part.columns(numbering)).collect()
    }

    /// The columns of its tables.
    fn columns(&self, numbering: &Numbering) -> BTreeSet<usize> {
        self.tables().into_iter().flat_map(|input| numbering.columns_of(input)).collect()
    }

    /// An inner join where some of the parts are joined first, with all conditions that are only about them and can't fail. The others stay, because the query
    /// may never get to a row for which one fails. Also returns the tables of these parts.
    pub(super) fn with_some_first(parts: &[JoinTree], on: &Option<Expr>, numbering: &Numbering, is_first: &dyn Fn(usize) -> bool) -> (JoinTree, BTreeSet<usize>) {
        let columns: BTreeSet<usize> = JoinTree::columns_of_parts(parts, numbering).into_iter().enumerate().filter(|(part, _)| is_first(*part)).flat_map(|(_, columns)| columns).collect();
        let is_own = |condition: &Expr| !condition.is_fallible() && !condition.columns().is_empty() && condition.column_numbers().is_subset(&columns);
        let (own, rest): (Vec<Expr>, Vec<Expr>) = conditions_of(on).into_iter().partition(is_own);
        let all = |conditions: Vec<Expr>| conditions.into_iter().reduce(Expr::and);
        let (first, others): (Vec<_>, Vec<_>) = parts.iter().cloned().enumerate().partition(|(part, _)| is_first(*part));
        let first = JoinTree::Inner { parts: first.into_iter().map(|(_, part)| part).collect(), on: all(own) };
        let tables = first.tables().into_iter().collect();
        (JoinTree::Inner { parts: [first].into_iter().chain(others.into_iter().map(|(_, part)| part)).collect(), on: all(rest) }, tables)
    }
}

/// Whether a condition is about text from several tables, and never fails.
fn is_filter(condition: &Expr, numbering: &Numbering) -> bool {
    let tables = || condition.column_numbers().into_iter().map(|column| numbering.owner(column)).collect::<BTreeSet<_>>();
    condition.has_made() && !condition.is_fallible() && tables().len() > 1
}

/// Whether a condition only says that a number of one table is smaller or larger than something in others. If there are many matches, these are sorted by it, so that not
/// all of them have to be compared.
fn is_range(condition: &Expr, numbering: &Numbering) -> bool {
    let ExprKind::Compare { op, left, right } = &condition.kind else { return false };
    let tables = |expr: &Expr| expr.column_numbers().into_iter().map(|column| numbering.owner(column)).collect::<BTreeSet<_>>();
    let (a, b) = (tables(left), tables(right));
    !matches!(op, Comparison::Eq | Comparison::Ne) && !left.ty.is_text() && !condition.is_fallible() && !condition.has_made() && a.is_disjoint(&b) && (a.len() == 1 || b.len() == 1)
}

impl Plan {
    /// Whether the first rows are enough, whichever they are.
    fn ends_early(&self) -> bool {
        matches!(self.operators().first(), Some(Plan::Limit { rows: Some(_), .. }))
    }
}

#[cfg(test)]
mod tests {
    use crate::{Bounds, Column, Facts, Schema, Type, optimizer::tests::{optimized, program}};

    /// How many tables the result is made from, and how many queries there are.
    fn tables_of(sql: &str) -> (usize, usize) {
        let program = program(sql);
        let plan = &program.queries[program.root].plan;
        (plan.tables().len(), 1 + plan.queries().len())
    }

    fn tables(condition: &str) -> (usize, usize) {
        tables_of(&format!("SELECT a.x FROM a JOIN b ON a.k = b.k JOIN c ON {condition}"))
    }

    #[test]
    fn text_of_several_tables_is_filtered_before_all_pairs() {
        assert_eq!(tables("a.x < c.x AND a.x || '-' || b.x LIKE '%1-2%'"), (2, 2));
        // Here, each row only has a few matches.
        assert_eq!(tables("a.x = c.x AND a.x || '-' || b.x LIKE '%1-2%'"), (3, 1));
        // This isn't known before.
        assert_eq!(tables("a.x < c.x AND a.x || '-' || c.k LIKE '%1-2%'"), (3, 1));
        assert_eq!(tables("a.x < c.x AND a.x + b.x > 5"), (3, 1));
    }

    #[test]
    fn tables_of_subqueries_are_filtered_as_well() {
        let first = "SELECT a.k, a.x, a.x || '-' || b.x AS s FROM a JOIN b ON a.k = b.k";
        assert_eq!(tables_of(&format!("WITH t AS ({first}) SELECT t.k FROM t JOIN c ON t.x < c.x WHERE t.s LIKE '%1-2%'")), (2, 2));
        assert_eq!(tables_of(&format!("WITH t AS ({first}) SELECT t.k FROM t JOIN c ON t.x = c.x WHERE t.s LIKE '%1-2%'")), (3, 1));
        // Both sides are subqueries, and only one of them has a filter.
        let second = "SELECT c.x, c.x || d.k AS s FROM c JOIN d ON c.k = d.k";
        assert_eq!(tables_of(&format!("SELECT t.k, u.s FROM ({first}) AS t, ({second}) AS u WHERE t.x < u.x AND trim(t.s) LIKE '%1-2%'")), (3, 2));
        assert_eq!(tables_of(&format!("SELECT t.k, u.s FROM ({first}) AS t, ({second}) AS u WHERE t.x < u.x")), (4, 1));
        // The pairs can also be made within the subquery.
        assert_eq!(tables_of(&format!("SELECT d.x FROM ({first} JOIN c ON a.x < c.x) AS t JOIN d ON d.k = t.k WHERE t.s LIKE '%1-2%'")), (2, 2));
        // An outer join in between, and one around all of it.
        let outer = first.replace("JOIN", "LEFT JOIN");
        assert_eq!(tables_of(&format!("SELECT t.k FROM ({outer}) AS t JOIN c ON t.x < c.x WHERE coalesce(t.s, '-') LIKE '%-%'")), (2, 2));
        assert_eq!(tables_of(&format!("SELECT t.k FROM ({first}) AS t JOIN c ON t.x < c.x LEFT JOIN d ON d.k = c.k WHERE t.s LIKE '%1-2%'")), (3, 2));
    }

    /// Which tables are compared in a query of their own, for `few` with 25 rows, `many` with 150,000, `more` with 1.5 million and 25 different keys, and `each` with a
    /// row for each key of `few`.
    fn compared(from: &str) -> Vec<Vec<usize>> {
        let schema = |name: &str| {
            let (rows, keys) = match name {
                "few" | "each" => (25, 25),
                "many" => (150_000, 150_000),
                _ => (1_500_000, 25),
            };
            let key = Column::new(Type::Int32, Bounds::new(0, keys - 1));
            Schema::new(["k", "x"], Facts::exact(rows, vec![key, Column::any(Type::Int64, true)]))
        };
        let program = optimized(&format!("SELECT count(*) FROM {from}"), schema);
        let plan = &program.queries[program.root].plan;
        let sizes = |query: usize| program.queries[query].plan.tables().iter().map(|(_, facts)| facts.most_rows).collect();
        plan.queries().into_iter().map(sizes).collect()
    }

    #[test]
    fn pairs_are_compared_once() {
        let on = "few.x || many.x LIKE '%1-2%'";
        let first = vec![vec![25, 150_000]];
        // The other table can come before or after it, or be what all of it is joined with.
        for kind in ["JOIN", "LEFT JOIN"] {
            assert_eq!(compared(&format!("few {kind} many ON {on} JOIN more ON more.k = few.k")), first, "{kind}");
            assert_eq!(compared(&format!("few {kind} many ON {on} LEFT JOIN more ON more.k = few.k")), first, "{kind}");
            assert_eq!(compared(&format!("few {kind} many ON {on} LEFT JOIN more ON more.x > 5")), first, "{kind}");
            assert_eq!(compared(&format!("few JOIN more ON more.k = few.k {kind} many ON {on}")), first, "{kind}");
            assert_eq!(compared(&format!("few LEFT JOIN more ON more.k = few.k {kind} many ON {on}")), first, "{kind}");
            assert_eq!(compared(&format!("more LEFT JOIN (few {kind} many ON {on}) ON more.k = few.k")), first, "{kind}");
            assert_eq!(compared(&format!("few {kind} many ON (few.x + many.x) % 7 = 3 JOIN more ON more.k = few.k")), first, "{kind}");
        }
        assert_eq!(compared(&format!("few, more, many WHERE {on} AND more.k = few.k")), first);
        // Another table that belongs to one of them only comes along if it's needed to connect them.
        assert_eq!(compared(&format!("few JOIN each ON each.k = few.k JOIN more ON more.k = each.k JOIN many ON {on}")), first);
        assert_eq!(compared("few JOIN each ON each.k = few.k JOIN more ON more.k = each.k JOIN many ON few.x || each.x || many.x LIKE '%1-2%'"), [[25, 25, 150_000]]);
    }

    #[test]
    fn pairs_are_not_compared_first_if_that_gains_nothing() {
        let none: Vec<Vec<usize>> = vec![];
        let on = "few.x || many.x LIKE '%1-2%'";
        // Nothing else is there, or it only has a single match.
        assert_eq!(compared(&format!("few LEFT JOIN many ON {on}")), none);
        assert_eq!(compared(&format!("few LEFT JOIN many ON {on} JOIN each ON each.k = few.k")), none);
        // The right side comes last, so each of its rows is only compared once.
        assert_eq!(compared("few LEFT JOIN more ON few.x || more.x LIKE '%1-2%' LEFT JOIN many ON many.k = few.k"), none);
        // Matches are looked for before anything is combined, and only in a range if the rows are sorted.
        assert_eq!(compared(&format!("few SEMI JOIN many ON {on} JOIN more ON more.k = few.k")), none);
        assert_eq!(compared("few LEFT JOIN many ON many.x < few.x JOIN more ON more.k = few.k"), none);
        // Another table could leave hardly any of the rows, and then comparing all of them would take far too long.
        assert_eq!(compared("many LEFT JOIN many AS other ON many.x || other.x LIKE '%1-2%' JOIN more ON more.x = many.x AND more.k = 3"), none);
    }
}
