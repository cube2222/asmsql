//! What follows if it makes no difference how often a row comes, or if none can come twice.
//!
//! ```text
//! SELECT DISTINCT a.x FROM a JOIN b ON a.k = b.k          every row of a with all of its matches in b
//! SELECT DISTINCT a.x FROM a SEMI JOIN b ON a.k = b.k     every row of a that has a match
//! ```
//!
//! That's the case below `DISTINCT`, `min` and `max`, and for everything where only the existence of a match matters. Then a table that isn't needed for
//! anything else doesn't have to return its rows, and an outer join with it does nothing at all.
//!
//! But a semi join also decides about the order: its right side can't come last. So if the plan itself shows that duplicates don't matter, inner joins that only
//! compare keys stay as they are, and [`Joins::is_copied_from`](crate::Joins::is_copied_from) leaves out the rows that nobody needs, in any order.

use super::{Planner, joins::{equal_sides, is_possible, same_or_null_sides}};
use crate::{Aggregate, Comparison, Expr, Facts, JoinInput, JoinKind, JoinTree, Origin, Plan, plan::{Kept, Numbering, conditions_of}};
use std::collections::BTreeSet;

/// Columns that can't have the same values in two rows of a result. Null counts as the same as null. If it's empty, there's at most one row.
pub type Unique = BTreeSet<usize>;

impl Planner<'_> {
    /// Whether it matters for the result of a query how often a row of its tables comes.
    pub(super) fn has_duplicates(&self, number: usize) -> bool {
        let query = &self.program.queries[number];
        query.first_of_each.is_some() || query.plan.counts_rows().unwrap_or(query.numbered.is_some() || self.states[number].needs.duplicates)
    }

    /// Joins that only look for the first match, because nobody needs the others.
    pub(super) fn find_first_matches(&mut self, number: usize) -> bool {
        self.change_tree(number, |planner, join| {
            let plan = &planner.program.queries[number].plan;
            // The last round of a recursion has to come last, so that its rows can be looked up in tables that stay.
            let has_last_round = plan.tables().iter().any(|(origin, _)| matches!(origin, Origin::LastRound(_)));
            let is_known = plan.counts_rows().is_some() || has_last_round;
            if planner.has_duplicates(number) { None } else { join.tree.first_matches(join, &join.used, !is_known) }
        })
    }

    /// Removes outer joins if nothing is needed of what they add.
    pub(super) fn drop_joins(&mut self, number: usize) -> bool {
        self.change_tree(number, |planner, join| {
            let has_duplicates = planner.has_duplicates(number);
            let is_single = |right: &JoinTree, on: &[Expr]| !has_duplicates || planner.has_one_match(join, right, on);
            join.tree.without_unused(join, &join.used, &is_single)
        })
    }

    /// Changes the joins of a query, unless they get too complicated.
    pub(super) fn change_tree(&mut self, number: usize, change: impl Fn(&Planner, &Join) -> Option<JoinTree>) -> bool {
        let plan = &self.program.queries[number].plan;
        // Nothing has changed since the last time.
        let (Plan::Join { inputs, tree }, None) = (plan.source(), &self.states[number].connections) else { return false };
        let above = plan.operators();
        let first = above.iter().position(|operator| operator.has_own_columns()).map_or(above.len(), |first| first + 1);
        let used = above[..first].iter().flat_map(|operator| operator.own_exprs()).flat_map(|expr| expr.column_numbers()).collect();
        let join = Join { inputs, tree, numbering: Numbering::new(inputs), used };
        let Some(new) = change(self, &join) else { return false };
        if is_possible(inputs, tree) && !is_possible(inputs, &new) {
            return false;
        }
        // Some of the inputs may be gone.
        let left = new.needed(inputs, &join.numbering);
        let kept = Kept::new(inputs, join.numbering.clone(), |input| left.contains(&input));
        let column = |number: usize| kept.column(number).expect("nobody needs the others");
        let tables = Plan::joined(kept.inputs.clone(), new.renumbered(&|input| kept.input(input).expect("it's in the tree"), &column));
        let plan = plan.over_tables(tables, &|expr| expr.map_columns(&column));
        self.set_plan(number, plan);
        true
    }

    /// Whether every row has at most one match on the right side.
    pub(super) fn has_one_match(&self, join: &Join, right: &JoinTree, on: &[Expr]) -> bool {
        let JoinTree::Table(input) = right else { return false };
        let JoinInput::Table { origin, facts, .. } = &join.inputs[*input] else { return false };
        let own = join.numbering.columns_of(*input);
        let is_same = |column: usize| {
            let of_right = Expr::column(own.start + column, join.numbering.type_of(own.start + column));
            let is_about_right = |side: &Expr| side.column_numbers().iter().any(|column| own.contains(column));
            on.iter().flat_map(|on| equal_sides(on).into_iter().chain(same_or_null_sides(on))).any(|[left, right]| left == of_right && !is_about_right(&right) || right == of_right && !is_about_right(&left))
        };
        self.unique_of(origin, facts).iter().any(|unique| unique.iter().all(|column| is_same(*column)))
    }

    pub(super) fn unique_of(&self, origin: &Origin, facts: &Facts) -> Vec<Unique> {
        match origin {
            _ if facts.most_rows <= 1 => vec![Unique::new()],
            Origin::Query(query) => self.unique_columns(*query),
            Origin::Stored(part) => self.results[part].unique.clone(),
            Origin::Recursion(recursion) if recursion.is_distinct => vec![(0..facts.columns.len()).collect()],
            _ => vec![],
        }
    }

    /// Of the result of a query, going by how it's made.
    pub(super) fn unique_columns(&self, number: usize) -> Vec<Unique> {
        let query = &self.program.queries[number];
        if query.first_of_each.is_some() || query.is_repeated {
            return vec![];
        }
        let columns = query.all_columns();
        let of_result = |unique: Unique| unique.into_iter().map(|own| columns.iter().position(|column| column.kind == crate::ExprKind::Column(own))).collect::<Option<Unique>>();
        query.plan.input().map_or(vec![], |input| self.unique_in(input)).into_iter().filter_map(of_result).chain(query.numbered.map(|number| Unique::from([number]))).collect()
    }

    /// The same for the rows of a part of a plan.
    fn unique_in(&self, plan: &Plan) -> Vec<Unique> {
        match plan {
            Plan::Aggregate { keys, sets, .. } if sets.is_empty() => vec![(0..keys.len()).collect()],
            Plan::Filter { input, .. } | Plan::Sort { input, .. } | Plan::Limit { input, .. } => self.unique_in(input),
            Plan::Window { input, kept, .. } => {
                let of_window = |unique: Unique| unique.into_iter().map(|own| kept.iter().position(|expr| expr.kind == crate::ExprKind::Column(own))).collect::<Option<Unique>>();
                self.unique_in(input).into_iter().filter_map(of_window).collect()
            }
            Plan::Scan { origin, facts } => self.unique_of(origin, facts),
            _ => vec![],
        }
    }

    /// Removes a `DISTINCT` over rows that are different already.
    pub(super) fn drop_distinct(&mut self, number: usize) -> bool {
        let plan = &self.program.queries[number].plan;
        let above = plan.operators();
        let is_over_different = |operator: &&Plan| {
            let Plan::Aggregate { input, keys, sets, aggregates } = operator else { return false };
            let is_distinct = sets.is_empty() && aggregates.is_empty() && !keys.is_empty() && keys.iter().all(|key| matches!(key.kind, crate::ExprKind::Column(_)));
            is_distinct && self.unique_in(input).iter().any(|unique| unique.iter().all(|column| keys.iter().any(|key| key.column_number() == *column)))
        };
        let Some(position) = above.iter().position(is_over_different) else { return false };
        let Plan::Aggregate { input, keys, .. } = above[position] else { unreachable!("it's one of these") };
        let plan = (**input).clone().then(&above[position + 1..], &|expr| expr.with_columns(&|number| keys[number].clone()));
        self.set_plan(number, plan);
        true
    }
}

impl Plan {
    /// Whether it makes a difference for what comes out of a plan how often the rows of its tables come. `None` if they come out as they are.
    pub(crate) fn counts_rows(&self) -> Option<bool> {
        self.operators().into_iter().find_map(|operator| match operator {
            Plan::Aggregate { aggregates, .. } => Some(aggregates.iter().any(Aggregate::counts_rows)),
            Plan::Limit { .. } | Plan::Window { .. } | Plan::Sort { first_of_each: Some(_), .. } => Some(true),
            _ => None,
        })
    }
}

impl Aggregate {
    pub(super) fn counts_rows(&self) -> bool {
        match self {
            Aggregate::Min(_) | Aggregate::Max(_) | Aggregate::Bits { is_xor: false, .. } | Aggregate::ApproximateCount { .. } | Aggregate::Distinct(_) => false,
            Aggregate::Concat(texts) => !texts.is_distinct,
            _ => true,
        }
    }
}

/// The joins of a query, while they change.
pub(super) struct Join<'a> {
    pub(super) inputs: &'a [JoinInput],
    pub(super) tree: &'a JoinTree,
    pub(super) numbering: Numbering,
    /// The columns that are needed after the joins.
    pub(super) used: BTreeSet<usize>,
}

impl Join<'_> {
    /// All columns of a part of the tree, including those that say whether there are rows or matches.
    pub(super) fn columns_of(&self, tree: &JoinTree) -> BTreeSet<usize> {
        tree.needed(self.inputs, &self.numbering).into_iter().flat_map(|input| self.numbering.columns_of(input)).collect()
    }
}

pub(super) fn columns_in<'a>(exprs: impl IntoIterator<Item = &'a Expr>) -> BTreeSet<usize> {
    exprs.into_iter().flat_map(|expr| expr.column_numbers()).collect()
}

/// A condition for two expressions that have to be the same.
fn same([a, b]: [&Expr; 2]) -> Expr {
    let compare = if a.ty.is_text() { Expr::compare_texts } else { Expr::compare };
    compare(Comparison::Eq, a.clone(), b.clone())
}

pub(super) fn all(conditions: Vec<Expr>) -> Option<Expr> {
    conditions.into_iter().reduce(Expr::and)
}

impl JoinTree {
    /// The same rows, but not as often. `used` are the columns that something further out needs. See [`only_there`] for `of_all`. It's not about
    /// the right sides of other joins, where that's always the case. `None` if nothing changes.
    fn first_matches(&self, join: &Join, used: &BTreeSet<usize>, of_all: bool) -> Option<JoinTree> {
        match self {
            JoinTree::Table(_) => None,
            JoinTree::Inner { parts, on } => {
                let used_here = used | &columns_in(on);
                let new: Vec<Option<JoinTree>> = parts.iter().map(|part| part.first_matches(join, &used_here, of_all)).collect();
                let is_changed = new.iter().any(Option::is_some);
                let parts: Vec<JoinTree> = new.into_iter().zip(parts).map(|(new, part)| new.unwrap_or_else(|| part.clone())).collect();
                let split = only_there(join, &parts, &conditions_of(on), used, of_all);
                split.or_else(|| is_changed.then(|| JoinTree::Inner { parts, on: on.clone() }))
            }
            JoinTree::Other { kind, left, right, on } => {
                let of_condition = columns_in(on.iter().chain(kind.values()));
                let used_here = used | &of_condition;
                let new_left = left.first_matches(join, &used_here, of_all);
                let new_right = match kind {
                    // Several rows are an error.
                    JoinKind::Single => None,
                    // For the best match, it makes no difference how often it comes, unless rows of the right side stay without one.
                    JoinKind::Left | JoinKind::Full | JoinKind::Best(_) => right.first_matches(join, &used_here, true),
                    _ => right.first_matches(join, &of_condition, true),
                };
                if new_left.is_none() && new_right.is_none() {
                    return None;
                }
                let [left, right] = [(new_left, left), (new_right, right)].map(|(new, old)| Box::new(new.unwrap_or_else(|| (**old).clone())));
                Some(JoinTree::Other { kind: kind.clone(), left, right, on: on.clone() })
            }
        }
    }

    /// The same without outer joins and marks that nobody needs. `is_single` says whether it makes no difference that rows can have several matches.
    fn without_unused(&self, join: &Join, used: &BTreeSet<usize>, is_single: &dyn Fn(&JoinTree, &[Expr]) -> bool) -> Option<JoinTree> {
        match self {
            JoinTree::Table(_) => None,
            JoinTree::Inner { parts, on } => {
                let used = used | &columns_in(on);
                let new: Vec<Option<JoinTree>> = parts.iter().map(|part| part.without_unused(join, &used, is_single)).collect();
                let is_changed = new.iter().any(Option::is_some);
                is_changed.then(|| JoinTree::Inner { parts: new.into_iter().zip(parts).map(|(new, part)| new.unwrap_or_else(|| part.clone())).collect(), on: on.clone() })
            }
            JoinTree::Other { kind, left, right, on } => {
                let is_used = |tree: &JoinTree| !used.is_disjoint(&join.columns_of(tree));
                let is_unused = match kind {
                    JoinKind::Left => !is_used(right) && is_single(right, &conditions_of(on)),
                    JoinKind::Single => !is_used(right),
                    JoinKind::Best(best) => best.keeps_left && !best.keeps_right && !is_used(right),
                    JoinKind::Mark(mark) | JoinKind::In(mark, _) => !used.contains(&join.numbering.columns_of(*mark).start),
                    _ => false,
                };
                if is_unused {
                    return Some(left.without_unused(join, used, is_single).unwrap_or_else(|| (**left).clone()));
                }
                let used = used | &columns_in(on.iter().chain(kind.values()));
                let [new_left, new_right] = [left, right].map(|side| side.without_unused(join, &used, is_single));
                if new_left.is_none() && new_right.is_none() {
                    return None;
                }
                let [left, right] = [(new_left, left), (new_right, right)].map(|(new, old)| Box::new(new.unwrap_or_else(|| (**old).clone())));
                Some(JoinTree::Other { kind: kind.clone(), left, right, on: on.clone() })
            }
        }
    }
}

/// An inner join of these parts, where those that nothing else needs only have to have a match. Unless this is about all of them, it's only about those that
/// have to pass a condition for each pair of rows, and not just the same key. `None` if there are none.
fn only_there(join: &Join, parts: &[JoinTree], conditions: &[Expr], used: &BTreeSet<usize>, of_all: bool) -> Option<JoinTree> {
    let columns: Vec<BTreeSet<usize>> = parts.iter().map(|part| join.columns_of(part)).collect();
    let mut is_kept: Vec<bool> = columns.iter().map(|columns| !used.is_disjoint(columns)).collect();
    if !is_kept.contains(&true) {
        return None;
    }
    let parts_of = |expr: &Expr| -> BTreeSet<usize> { expr.column_numbers().iter().filter_map(|column| columns.iter().position(|part| part.contains(column))).collect() };

    // What has to be the same in several of them. If `a.k = b.k` and `b.k = c.k`, then `a` and `c` stay connected without `b`.
    let mut classes: Vec<Vec<(usize, Expr)>> = vec![];
    let mut others: Vec<(BTreeSet<usize>, &Expr)> = vec![];
    for condition in conditions {
        let sides = match &equal_sides(condition)[..] {
            // `x = x` only says that it isn't null, and with nothing else to compare it with, that would get lost.
            [[a, b]] if a != b && !condition.is_fallible() => [a, b].map(|side| Some((*parts_of(side).first()?, side.clone())).filter(|_| parts_of(side).len() == 1)),
            _ => [None, None],
        };
        let [Some(a), Some(b)] = sides else {
            others.push((parts_of(condition), condition));
            continue;
        };
        let (with, mut without): (Vec<_>, Vec<_>) = classes.into_iter().partition(|class| class.contains(&a) || class.contains(&b));
        let mut class: Vec<(usize, Expr)> = vec![];
        for member in with.into_iter().flatten().chain([a, b]) {
            if !class.contains(&member) {
                class.push(member);
            }
        }
        without.push(class);
        classes = without;
    }
    let of_class = |class: &[(usize, Expr)]| -> BTreeSet<usize> { class.iter().map(|(part, _)| *part).collect() };

    // The parts that aren't needed belong together if something connects them that isn't also about a needed one.
    let mut owners = loop {
        let mut connected = Groups::new(parts.len());
        others.iter().for_each(|(of, _)| connected.connect(of.iter().copied().filter(|part| !is_kept[*part])));
        classes.iter().map(|class| of_class(class)).filter(|class| !class.iter().any(|part| is_kept[*part])).for_each(|class| connected.connect(class));
        // Without some of these, the needed ones might only be connected by nothing, and all of their rows would be combined.
        let mut needed = Groups::new(parts.len());
        classes.iter().for_each(|class| needed.connect(of_class(class).into_iter().filter(|part| is_kept[*part])));
        let around = |group: usize| -> BTreeSet<usize> {
            let all = others.iter().map(|(of, _)| of.clone()).chain(classes.iter().map(|class| of_class(class)));
            let touched = all.filter(|of| of.iter().any(|part| !is_kept[*part] && connected.of(*part) == group));
            touched.flatten().filter(|part| is_kept[*part]).map(|part| needed.of(part)).collect()
        };
        let bridges: BTreeSet<usize> = (0..parts.len()).filter(|part| !is_kept[*part] && around(connected.of(*part)).len() > 1).collect();
        if bridges.is_empty() {
            break (0..parts.len()).map(|part| if is_kept[part] { NEEDED } else { connected.of(part) }).collect::<Vec<usize>>();
        }
        bridges.into_iter().for_each(|part| is_kept[part] = true);
    };
    let with_pairs: BTreeSet<usize> = others.iter().map(|(of, _)| of.iter().map(|part| owners[*part]).collect::<BTreeSet<_>>()).filter(|of| of.len() > 1).flatten().collect();
    owners.iter_mut().filter(|of| !of_all && !with_pairs.contains(of)).for_each(|of| *of = NEEDED);
    let groups: BTreeSet<usize> = owners.iter().copied().filter(|of| *of != NEEDED).collect();
    if groups.is_empty() {
        return None;
    }

    // Every condition belongs to the needed parts, to a group, or it says what's a match in one.
    let mut own: Vec<(usize, Expr)> = vec![];
    let mut links: Vec<(usize, Expr)> = vec![];
    for (of, condition) in others {
        let of: BTreeSet<usize> = of.into_iter().map(|part| owners[part]).collect();
        match of.first() {
            None => own.push((NEEDED, condition.clone())),
            Some(first) if of.len() == 1 => own.push((*first, condition.clone())),
            Some(first) => links.push((*first, condition.clone())),
        }
    }
    for class in &classes {
        for of in class.iter().map(|(part, _)| owners[*part]).collect::<BTreeSet<_>>() {
            let members: Vec<&Expr> = class.iter().filter(|(part, _)| owners[*part] == of).map(|(_, member)| member).collect();
            own.extend(members.windows(2).map(|pair| (of, same([pair[0], pair[1]]))));
            let needed = class.iter().find(|(part, _)| owners[*part] == NEEDED);
            if let Some((_, needed)) = needed.filter(|_| of != NEEDED) {
                links.push((of, same([needed, members[0]])));
            }
        }
    }
    let conditions_for = |all: &[(usize, Expr)], wanted: usize| all.iter().filter(|(of, _)| *of == wanted).map(|(_, condition)| condition.clone()).collect::<Vec<_>>();
    let joined = |wanted: usize| {
        let own_parts: Vec<JoinTree> = (0..parts.len()).filter(|part| owners[*part] == wanted).map(|part| parts[part].clone()).collect();
        match (&own_parts[..], all(conditions_for(&own, wanted))) {
            ([only], None) => only.clone(),
            (_, on) => JoinTree::Inner { parts: own_parts, on },
        }
    };
    let tree = groups.into_iter().fold(joined(NEEDED), |tree, of| {
        JoinTree::Other { kind: JoinKind::Semi, left: Box::new(tree), right: Box::new(joined(of)), on: all(conditions_for(&links, of)) }
    });
    Some(tree)
}

/// Stands for the parts of a join that something else needs. It's larger than the number of any group.
const NEEDED: usize = usize::MAX;

/// Things that belong together if something connects them, directly or not. Each group has the number of one of them.
pub(super) struct Groups(Vec<usize>);

impl Groups {
    pub(super) fn new(count: usize) -> Self {
        Groups((0..count).collect())
    }

    pub(super) fn of(&self, one: usize) -> usize {
        self.0[one]
    }

    pub(super) fn connect(&mut self, all: impl IntoIterator<Item = usize>) {
        let mut all = all.into_iter();
        let Some(to) = all.next().map(|first| self.0[first]) else { return };
        for from in all.map(|other| self.0[other]).collect::<Vec<_>>() {
            self.0.iter_mut().filter(|group| **group == from).for_each(|group| *group = to);
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::{JoinKind, JoinTree, Plan, optimizer::tests::program};

    /// How the tables of a statement are joined, by their numbers.
    fn joined(sql: &str) -> String {
        fn shape(tree: &JoinTree) -> String {
            match tree {
                JoinTree::Table(number) => number.to_string(),
                JoinTree::Inner { parts, .. } if parts.len() == 1 => shape(&parts[0]),
                JoinTree::Inner { parts, .. } => format!("({})", parts.iter().map(shape).collect::<Vec<_>>().join(" ")),
                JoinTree::Other { kind, left, right, .. } => format!("({} {} {})", shape(left), if *kind == JoinKind::Semi { "semi" } else { "other" }, shape(right)),
            }
        }
        let program = program(sql);
        if let Plan::Join { tree, .. } = program.queries[program.root].plan.source() { shape(tree) } else { "no join".into() }
    }

    #[test]
    fn joins_that_only_look_for_a_match() {
        // Each pair has to be checked, so one that passes is enough.
        assert_eq!(joined("SELECT DISTINCT a.x FROM a JOIN b ON a.k = b.k AND a.x < b.x"), "(0 semi 1)");
        assert_eq!(joined("SELECT max(b.x) FROM a JOIN b ON a.k = b.k AND a.x < b.x"), "(1 semi 0)");
        assert_eq!(joined("SELECT count(a.x) FROM a JOIN b ON a.k = b.k AND a.x < b.x"), "(0 1)");
        // If it's just about keys, the joins find that out while they run, and any of the tables can still come last.
        assert_eq!(joined("SELECT DISTINCT a.x FROM a JOIN b ON a.k = b.k"), "(0 1)");
        assert_eq!(joined("SELECT DISTINCT a.x FROM a JOIN b ON a.k = b.k AND a.x < b.x JOIN c ON a.x = c.x"), "((0 2) semi 1)");
        // Tables that are only connected with each other belong together. The others are looked for one by one.
        assert_eq!(joined("SELECT DISTINCT a.x FROM a JOIN b ON a.k = b.k AND a.x < b.x JOIN c ON b.x = c.x"), "(0 semi (1 2))");
        assert_eq!(joined("SELECT DISTINCT a.x FROM a JOIN b ON a.k = b.k AND a.x < b.x JOIN c ON a.x = c.x AND a.k < c.k"), "((0 semi 1) semi 2)");
        // With the same key everywhere, `a` and `c` are still connected without `b`. Otherwise, all of their rows would be combined.
        assert_eq!(joined("SELECT DISTINCT a.x, c.x FROM a JOIN b ON a.k = b.k AND a.x < b.x JOIN c ON b.k = c.k"), "((0 2) semi 1)");
        assert_eq!(joined("SELECT DISTINCT a.x, c.x FROM a JOIN b ON a.k = b.k AND a.x < b.x JOIN c ON b.x = c.k"), "(0 1 2)");
    }

    #[test]
    fn joins_that_nobody_needs() {
        assert_eq!(joined("SELECT DISTINCT a.x FROM a LEFT JOIN b ON a.k = b.k"), "no join");
        assert_eq!(joined("SELECT a.x FROM a LEFT JOIN b ON a.k = b.k"), "(0 other 1)");
        assert_eq!(joined("SELECT a.x FROM a LEFT JOIN (SELECT k, max(x) AS x FROM b GROUP BY k) AS t ON a.k = t.k"), "no join");
        assert_eq!(joined("SELECT a.x FROM a LEFT JOIN (SELECT k, x FROM b GROUP BY k, x) AS t ON a.k = t.k"), "(0 other 1)");
    }
}
