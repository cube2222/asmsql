//! Splits the tree and the conditions of a query with joins: into what single tables have to pass, what has to be the same in several
//! of them, and what's left.

use super::{
    BestOfTable, ColumnOf, Connections, Finished, JoinKey, JoinTable, Joins, Link, LinkKind,
    equal::{as_key, equal_sides, null_safe, true_or_failing, with_more_bits},
    implied::{for_some_tables, for_the_same, is_same_number, without_common},
    tree::{Known, Simplified, simplified},
};
use crate::{Bounds, Column, Comparison, Error, Expr, ExprKind, Facts, JoinInput, JoinKind, JoinTree, Origin, Pipelines, Plan, Result, Type, plan::{Numbering, conditions_of}, Hashing, plan::rows_of_all};
use std::collections::{BTreeMap, BTreeSet};

/// Expressions that have to be the same, each with its table.
type Same = Vec<(usize, Expr)>;

/// The number of the link that some tables are on the right side of, or `None` for the rows that the query starts with.
type Side = Option<usize>;

impl Joins {
    /// `None` if there's only one table. For the mask, see [`Pipelines::new`], and for the last one, see [`Joins::filters_early`].
    pub fn new(plan: &Plan, hashing: Hashing, filters_early: bool) -> Result<Option<Joins>> {
        let Plan::Join { inputs, tree } = plan.source() else { return Ok(None) };
        let (mut split, tree) = Split::new(inputs, tree);
        split.filters_early = filters_early;
        match split.run(&tree) {
            Ok(keys) => split.finish(keys, plan.clone(), hashing).map(Some),
            Err(Stop::Failed(error)) => Err(error),
            Err(Stop::Separate(_)) => Err(Error::Unsupported("this combination of joins".into())),
        }
    }

    /// The table that a column is from, given its number among those of all inputs.
    pub fn owner(&self, column: usize) -> usize {
        if let ColumnOf::Table(table) = self.columns[column] { table } else { unreachable!("it's not from a table") }
    }

    /// An expression with columns of just this table, for the columns of all tables.
    pub(crate) fn among_all(&self, table: usize, expr: &Expr) -> Expr {
        expr.map_columns(&|column| column + self.tables[table].first)
    }

    /// The columns of all inputs, as far as they are known without the other tables. If `is_joined` is set, that's after the joins, where
    /// some rows may not have one of each table.
    pub(crate) fn facts(&self, is_joined: bool) -> Facts {
        let missing = |table: usize| is_joined && self.can_be_missing(table);
        facts(&self.tables, &self.columns, &missing)
    }

    /// Whether a condition can fail for some rows of the tables.
    pub(crate) fn can_fail(&self, condition: &Expr) -> bool {
        condition.is_fallible() && condition.can_fail(&|column| known(&self.tables, &self.columns, column))
    }

    /// Whether all tables that one of them is connected with stay connected without it. A constant doesn't count, because all pairs of rows
    /// share it.
    pub(super) fn are_connected_without(&self, table: usize, others: &[usize]) -> bool {
        let keys = self.keys.iter().filter(|key| !key.is_constant);
        let around: Vec<usize> = reached(keys.clone(), table, others).into_iter().filter(|other| *other != table).collect();
        are_connected(keys, &around)
    }

    /// The links that a side is on the right of, from the inside out.
    pub(crate) fn links_around(&self, side: Side) -> impl Iterator<Item = usize> {
        links_around(&self.links, side)
    }
}

fn links_around(links: &[Link], side: Side) -> impl Iterator<Item = usize> {
    std::iter::successors(side, |link| links[*link].outer)
}

/// Whether there can be rows without one of a table on this side.
fn can_be_missing(links: &[Link], side: Side) -> bool {
    let is_optional = |kind: LinkKind| kind.adds_right() && !kind.needs_match();
    links.iter().any(|link| link.kind.keeps_right()) || links_around(links, side).any(|link| is_optional(links[link].kind))
}

/// Whether rows of a table that have no match in another one, by a key that both have, are never needed.
fn can_filter(links: &[Link], by: Side, other: Side) -> bool {
    let [by, other] = [by, other].map(|side| links_around(links, side).collect::<Vec<_>>());
    // Everything that one of them is on the right of, but the other one isn't.
    let mut only_by = by.iter().filter(|link| !other.contains(link));
    let mut only_other = other.iter().filter(|link| !by.contains(link));
    only_by.all(|link| links[*link].kind.needs_match()) && only_other.all(|link| !links[*link].kind.keeps_right())
}

/// The same if a table is looked up from another one by this key. Then it makes no difference that the other one may be missing itself: in `a LEFT JOIN b ON ... LEFT JOIN c ON c.k = b.k`,
/// a row without one of `b` has none of `c` either.
fn is_looked_up_from(links: &[Link], by: usize, other: usize, key: usize) -> bool {
    links.iter().any(|link| link.right == other && link.left.contains(&by) && link.keys.contains(&key) && !link.kind.keeps_right())
}

impl Connections {
    /// Of a plan with a join, all of which is possible.
    #[cfg(test)]
    pub fn of(plan: &Plan) -> Connections {
        let Plan::Join { inputs, tree } = plan.source() else { panic!("it has no join") };
        let (mut split, tree) = Split::new(inputs, tree);
        let Ok(keys) = split.run(&tree) else { panic!("not all of it is possible") };
        split.connections(keys)
    }

    /// Whether the rows of a table can filter another one, by a key that both have.
    pub(in crate::optimizer) fn can_filter(&self, by: usize, other: usize, key: usize) -> bool {
        can_filter(&self.links, self.tables[by].side, self.tables[other].side) || is_looked_up_from(&self.links, by, other, key)
    }
}

impl Joins {
    /// Whether the rows of a table can filter another one, by a key that both have.
    pub(crate) fn can_filter(&self, by: usize, other: usize, key: usize) -> bool {
        can_filter(&self.links, self.tables[by].side, self.tables[other].side) || is_looked_up_from(&self.links, by, other, key)
    }

    /// Whether there can be rows without one of a table, because it has no match.
    pub fn can_be_missing(&self, table: usize) -> bool {
        can_be_missing(&self.links, self.tables[table].side)
    }

    /// Whether a row of a table can have none of another one, because that's on another side of an outer join.
    pub(crate) fn is_optional(&self, own: usize, other: usize) -> bool {
        self.tables[own].side != self.tables[other].side && self.can_be_missing(other)
    }

    /// Whether the rows of a table become a part of the result, and not only whether there are some that match.
    pub(crate) fn is_copied(&self, table: usize) -> bool {
        self.links_around(self.tables[table].side).all(|link| self.links[link].kind.adds_right())
    }

    /// The same for a table that's stored already. If nothing is needed of its rows anymore, and it makes no difference how often a row comes, it's enough
    /// that there's a match.
    pub fn is_copied_from(&self, Finished { stage, columns, matches, marks, .. }: &Finished) -> bool {
        self.is_copied(stage.table) && !(self.is_only_there(stage.table) && columns.is_empty() && matches.is_empty() && marks.is_empty())
    }

    /// Whether it makes no difference how many matches there are in a table, as long as nothing needs its rows.
    pub(crate) fn is_only_there(&self, table: usize) -> bool {
        // Rows on the left of an outer join are also there without a match.
        let is_left = self.links.iter().any(|link| link.kind.adds_right() && link.left.contains(&table));
        !self.counts_rows && self.running.is_none() && self.tables[table].side.is_none() && !is_left && !self.needs_presence(table)
    }
}

/// What's known about a column of a table, whether there's a row of it or not.
fn known(tables: &[JoinTable], columns: &[ColumnOf], column: usize) -> Bounds {
    if let ColumnOf::Table(table) = columns[column] { tables[table].facts.of(column - tables[table].first) } else { Bounds::ANY }
}

fn facts(tables: &[JoinTable], columns: &[ColumnOf], is_missing: &dyn Fn(usize) -> bool) -> Facts {
    let boolean = |min: bool, max: bool| Column::new(Type::Boolean, Bounds::new(min as i64, max as i64));
    let column = |(number, of): (usize, &ColumnOf)| match *of {
        ColumnOf::Table(table) => {
            let column = &tables[table].facts.columns[number - tables[table].first];
            Column::new(column.ty, Bounds { nullable: column.bounds.nullable || is_missing(table), ..column.bounds })
        }
        ColumnOf::Present(table) => boolean(!is_missing(table), true),
        ColumnOf::Mark(_) | ColumnOf::Pair => boolean(false, true),
        ColumnOf::Sign => Column::new(Type::Int32, Bounds::new(-1, 1)),
        ColumnOf::Row(_) => Column::new(Type::Int32, Bounds::new(0, i32::MAX as i64)),
        ColumnOf::Nothing => boolean(false, false),
    };
    let (most_rows, estimated_rows) = rows_of_all(tables.iter().map(|table| &table.facts), usize::max);
    Facts { most_rows, estimated_rows, columns: columns.iter().enumerate().map(column).collect() }
}

/// What comes after the joins, as a query over a single table with these columns. Its rows still have to pass some conditions.
pub fn plan_over(rest: &Plan, facts: Facts, conditions: impl Iterator<Item = Expr>) -> Plan {
    let mut plan = rest.clone();
    *plan.source_mut() = Plan::Scan { origin: Origin::Joined, facts }.filtered(conditions.reduce(Expr::and));
    plan
}

/// The tables that one of them can reach, going from table to table by the keys that they share.
fn reached<'k>(keys: impl Iterator<Item = &'k JoinKey> + Clone, from: usize, tables: &[usize]) -> BTreeSet<usize> {
    let mut reached = BTreeSet::from([from]);
    loop {
        let before = reached.len();
        for key in keys.clone() {
            if reached.iter().any(|table| key.of.contains_key(table)) {
                reached.extend(tables.iter().filter(|table| key.of.contains_key(table)));
            }
        }
        if reached.len() == before {
            return reached;
        }
    }
}

fn are_connected<'k>(keys: impl Iterator<Item = &'k JoinKey> + Clone, tables: &[usize]) -> bool {
    tables.first().is_none_or(|first| reached(keys, *first, tables).len() == tables.len())
}

/// Whether all of these joins can run together.
pub(in crate::optimizer) fn is_possible(inputs: &[JoinInput], tree: &JoinTree) -> bool {
    let (mut split, tree) = Split::new(inputs, tree);
    split.run(&tree).is_ok()
}

/// Why a tree can't be split.
pub(super) enum Stop {
    Failed(Error),
    /// The joins of these inputs have to run first.
    Separate(BTreeSet<usize>),
}

impl From<Error> for Stop {
    fn from(error: Error) -> Self {
        Stop::Failed(error)
    }
}

type Splitting<T> = std::result::Result<T, Stop>;

/// What was found so far.
pub(super) struct Split {
    tables: Vec<JoinTable>,
    columns: Vec<ColumnOf>,
    /// What conditions have decided about columns, for everything after the joins.
    known: BTreeMap<usize, Known>,
    /// For each input that's a table, its number among these.
    numbers: BTreeMap<usize, usize>,
    /// Of the columns of all inputs.
    numbering: Numbering,
    /// What rows of each side have to pass.
    conditions: Vec<(Side, Expr)>,
    /// Each of these becomes a key.
    same: Vec<Same>,
    others: Vec<Expr>,
    outer: Vec<Expr>,
    late: Vec<Expr>,
    links: Vec<Link>,
    /// The conditions of each link, as long as they aren't split.
    on: Vec<Vec<Expr>>,
    /// The inputs on both sides of each link.
    sides: Vec<[BTreeSet<usize>; 2]>,
    /// The parts of the first inner join.
    parts: Vec<BTreeSet<usize>>,
    /// See [`Joins::filters_early`]. Which joins have to run on their own never depends on it.
    filters_early: bool,
}

impl Split {
    /// Also returns a simpler tree.
    pub fn new(inputs: &[JoinInput], tree: &JoinTree) -> (Self, JoinTree) {
        let mut numbers = BTreeMap::new();
        for (input, _) in inputs.iter().enumerate().filter(|(_, input)| matches!(input, JoinInput::Table { .. })) {
            numbers.insert(input, numbers.len());
        }
        let numbering = Numbering::new(inputs);
        let (mut tables, mut columns) = (vec![], vec![]);
        for input in inputs {
            match input {
                JoinInput::Table { facts, keeps_order, .. } => {
                    let first = columns.len();
                    columns.extend((0..input.width()).map(|_| ColumnOf::Table(tables.len())));
                    tables.push(JoinTable { facts: facts.clone(), first, filter: vec![], then: vec![], side: None, keeps_order: *keeps_order });
                }
                JoinInput::Present(table) => columns.push(ColumnOf::Present(numbers[table])),
                // The tree says of which join it is, unless a condition has decided about it.
                JoinInput::Match => columns.push(ColumnOf::Nothing),
            }
        }
        let Simplified { tree, known } = simplified(tree, inputs);
        let split = Split {
            tables,
            columns,
            known,
            numbers,
            numbering,
            conditions: vec![],
            same: vec![],
            others: vec![],
            outer: vec![],
            late: vec![],
            links: vec![],
            on: vec![],
            sides: vec![],
            parts: vec![],
            filters_early: false,
        };
        (split, tree)
    }

    /// A column, or what conditions say about it.
    pub fn column(&self, number: usize) -> Expr {
        match self.known.get(&number) {
            Some(Known::Match(value)) => Expr::constant(*value as i64, Type::Boolean),
            Some(Known::Null) => Expr::null(self.numbering.type_of(number)),
            None => Expr::column(number, self.numbering.type_of(number)),
        }
    }

    /// Finds out what has to be the same in which tables.
    pub fn run(&mut self, tree: &JoinTree) -> Splitting<Vec<JoinKey>> {
        if let JoinTree::Inner { parts, .. } = tree {
            self.parts = parts.iter().map(|part| part.tables().into_iter().collect()).collect();
        }
        self.add(tree, None)?;
        std::mem::take(&mut self.conditions).iter().try_for_each(|(side, condition)| self.split(*side, condition))?;
        for number in 0..self.links.len() {
            self.connect(number)?;
        }
        let same = std::mem::take(&mut self.same);
        let mut keys = vec![];
        for all in same {
            let mut of = BTreeMap::<usize, Expr>::new();
            for (table, expr) in all {
                match of.get(&table) {
                    // One of them is enough for the key, but they have to be the same as well.
                    Some(first) => self.add_filter(table, Expr::compare(Comparison::Eq, first.clone(), expr)),
                    None => _ = of.insert(table, expr),
                }
            }
            let is_constant = !of.is_empty() && of.values().all(|value| matches!(value.kind, ExprKind::Constant(_)));
            keys.push(JoinKey { of, is_constant });
        }
        self.share_filters(&keys);
        for side in [None].into_iter().chain((0..self.links.len()).map(Some)) {
            self.check_side(side, &mut keys)?;
        }
        Ok(keys)
    }

    /// Adds a condition that rows of a table have to pass, for its own columns. If it can fail, see [`Joins::filters_early`].
    fn add_filter(&mut self, table: usize, condition: Expr) {
        let JoinTable { filter, then, .. } = &mut self.tables[table];
        if !condition.is_fallible() {
            filter.push(condition);
        } else if self.filters_early {
            then.push(condition);
        } else {
            filter.extend(true_or_failing(&condition));
        }
    }

    fn separate<T>(&self, inputs: &BTreeSet<usize>) -> Splitting<T> {
        Err(Stop::Separate(inputs.clone()))
    }

    /// Adds a part of the tree to a side.
    fn add(&mut self, tree: &JoinTree, side: Side) -> Splitting<()> {
        match tree {
            JoinTree::Table(input) => self.tables[self.numbers[input]].side = side,
            JoinTree::Inner { parts, on } => {
                // Then the conditions are about rows that may only have one side.
                if let [full @ JoinTree::Other { kind, .. }] = &parts[..]
                    && kind.keeps_right()
                    && side.is_none()
                {
                    self.late.extend(conditions_of(on));
                    return self.add(full, side);
                }
                parts.iter().try_for_each(|part| self.add(part, side))?;
                let conditions = self.parts_of(on).into_iter().map(|condition| (side, condition));
                self.conditions.extend(conditions);
            }
            JoinTree::Other { kind, left, right, on } => {
                let best = if let JoinKind::Best(best) = kind { Some(&**best) } else { None };
                let kind = match kind {
                    JoinKind::Left => LinkKind::Left,
                    JoinKind::Full => LinkKind::Full,
                    JoinKind::Single => LinkKind::Single,
                    JoinKind::Semi => LinkKind::Semi,
                    JoinKind::Anti => LinkKind::Anti,
                    JoinKind::Mark(input) => {
                        self.columns[self.numbering.columns_of(*input).start] = ColumnOf::Mark(self.links.len());
                        LinkKind::Mark
                    }
                    JoinKind::Best(best) => LinkKind::Best { keeps_left: best.keeps_left, keeps_right: best.keeps_right },
                    JoinKind::In(..) => unreachable!("only marks are left"),
                };
                // A match is a single row of a table, whatever that is joined with.
                if best.is_some() && right.tables().len() > 1 {
                    return self.separate(&right.tables().into_iter().collect());
                }
                // The rows that a full join adds don't have a row of each side, so nothing else can be joined at the same time.
                if kind.keeps_right() && (side.is_some() || !self.links.is_empty() || self.parts.len() > 1) {
                    return self.separate(&tree.tables().into_iter().collect());
                }
                // A right side has the number of its link, so this has to come before what's in there.
                let number = self.links.len();
                self.links.push(Link { kind, outer: side, left: vec![], right: 0, keys: BTreeSet::new(), rest: vec![], best: None, finds_best: false });
                self.on.push(vec![]);
                self.sides.push([left, right].map(|side| side.tables().into_iter().collect()));
                self.add(left, side)?;
                self.add(right, Some(number))?;
                let of_right: BTreeSet<usize> = right.tables().iter().map(|input| self.numbers[input]).collect();
                self.links[number].best = best.map(|best| {
                    let within = |expr: &Expr| self.within(*of_right.first().expect("it has a table"), expr);
                    BestOfTable { by: within(&best.by), is_largest: best.is_largest, then: best.then.iter().map(|key| key.map(within)).collect() }
                });
                for condition in self.parts_of(on) {
                    let tables = self.tables_of(&condition);
                    // The side whose rows it rules out.
                    let ruled_out = match kind {
                        _ if kind.keeps_right() || !self.is_of_tables(&condition) => None,
                        _ if tables.iter().all(|table| of_right.contains(table)) => Some(Some(number)),
                        _ if kind.needs_match() && tables.iter().all(|table| !of_right.contains(table)) => Some(side),
                        _ => None,
                    };
                    match ruled_out {
                        Some(side) if !condition.is_fallible() || self.filters_early && tables.len() == 1 => self.conditions.push((side, condition)),
                        Some(side) if tables.len() == 1 => {
                            self.conditions.extend(true_or_failing(&condition).map(|quiet| (side, quiet)));
                            self.on[number].push(condition);
                        }
                        _ => self.on[number].push(condition),
                    }
                }
            }
        }
        Ok(())
    }

    /// Conditions that all have to be true for this one to be true.
    fn parts_of(&self, on: &Option<Expr>) -> Vec<Expr> {
        let all = conditions_of(on);
        let parts = all.iter().map(|condition| self.as_equality(condition, &all)).collect::<Vec<Expr>>();
        let parts = parts.iter().flat_map(without_common).collect::<Vec<_>>().into_iter();
        parts.map(|part| if self.tables_of(&part).len() > 1 { with_more_bits(&part) } else { part }).collect()
    }

    /// Text that can fail repeats the conditions before it, so that it's only made where these are true: with `a.k = b.k AND 'key ' || (a.x + 1) = c.name`, the text is
    /// null where `a.k = b.k` isn't true. Then it needs two tables, so it couldn't be a key. But rows have to pass that condition as well, and
    /// [a key may fail for any row](equal), so this leaves out what's about other tables. `all` are the conditions that have to be true.
    fn as_equality(&self, condition: &Expr, all: &[Expr]) -> Expr {
        if !condition.repeats_conditions() || self.equality(condition).is_some() {
            return condition.clone();
        }
        let simpler = condition.replaced(&|expr| self.without_known(expr, all));
        if self.equality(&simpler).is_some() { simpler } else { condition.clone() }
    }

    /// The same for a value that's null where other conditions aren't true. `None` if that isn't what it is.
    fn without_known(&self, value: &Expr, all: &[Expr]) -> Option<Expr> {
        let ExprKind::Case { condition, then, otherwise } = &value.kind else { return None };
        let ExprKind::Not(known) = &condition.kind else { return None };
        let own = self.tables_of(otherwise);
        if then.kind != ExprKind::Null || !known.conjuncts().iter().all(|known| all.contains(known)) {
            return None;
        }
        let otherwise = otherwise.replaced(&|expr| self.without_known(expr, all));
        // What's about the same table still says for which rows it doesn't have to be there.
        let left = known.conjuncts().into_iter().filter(|known| self.tables_of(known).iter().all(|table| own.contains(table))).cloned().reduce(Expr::and);
        Some(match left {
            Some(left) => Expr::case(left.negated(), Expr::null(otherwise.ty), otherwise),
            None => otherwise,
        })
    }

    /// If this is one of both sides of a full join, all of its tables. Then nothing can wait until everything is joined, because rows without
    /// a match only have the columns of the other side.
    fn side_of_full(&self, side: Side) -> Option<&BTreeSet<usize>> {
        let is_full = self.links.first().is_some_and(|link| link.kind.keeps_right());
        match side {
            None if is_full => Some(&self.sides[0][0]),
            Some(0) if is_full => Some(&self.sides[0][1]),
            _ => None,
        }
    }

    /// The tables that an expression is about.
    fn tables_of(&self, expr: &Expr) -> Vec<usize> {
        let tables: BTreeSet<usize> = expr.column_numbers().into_iter().filter_map(|column| match self.columns[column] {
            ColumnOf::Table(table) | ColumnOf::Present(table) => Some(table),
            _ => None,
        }).collect();
        tables.into_iter().collect()
    }

    /// Whether it only needs what's in the tables, and not whether there's a match.
    fn is_of_tables(&self, expr: &Expr) -> bool {
        expr.column_numbers().into_iter().all(|column| matches!(self.columns[column], ColumnOf::Table(_)))
    }

    /// The same expression, for the columns of just this table.
    fn within(&self, table: usize, expr: &Expr) -> Expr {
        expr.map_columns(&|column| column - self.tables[table].first)
    }

    /// The tables of a side.
    fn of_side(&self, side: Side) -> Vec<usize> {
        (0..self.tables.len()).filter(|table| self.tables[*table].side == side).collect()
    }

    /// Decides what a condition means for a side.
    fn split(&mut self, side: Side, condition: &Expr) -> Splitting<()> {
        let tables = self.tables_of(condition);
        let is_own = self.is_of_tables(condition) && tables.iter().all(|table| self.tables[*table].side == side);
        if is_own && let Some(sides) = self.equality(condition) {
            merge(&mut self.same, sides);
            return Ok(());
        }
        let same = null_safe(condition, &|column| self.is_nullable(column)).filter(|_| is_own);
        if let Some(sides) = same.and_then(|same| same.iter().map(|same| self.equality(same)).collect::<Option<Vec<_>>>()) {
            sides.into_iter().for_each(|sides| merge(&mut self.same, sides));
            return Ok(());
        }
        // If the statistics rule out that it fails, no order of the joins makes it fail.
        let can_fail = condition.is_fallible() && condition.can_fail(&|column| known(&self.tables, &self.columns, column));
        let of_full = self.side_of_full(side).cloned();
        // Every row of a full join is needed, so any of them may cause an error.
        let is_alone = is_own && of_full.as_ref().is_some_and(|tables| tables.len() == 1);
        if let [table] = tables[..]
            && can_fail
            && is_own
            && of_full.is_none()
        {
            self.add_filter(table, self.within(table, condition));
            if self.filters_early {
                return Ok(());
            }
        }
        if (can_fail || !is_own) && !is_alone {
            return match side {
                _ if let Some(tables) = &of_full => self.separate(tables),
                None if self.is_of_tables(condition) && !can_fail => {
                    self.imply(side, condition, &tables);
                    self.outer.push(condition.clone());
                    Ok(())
                }
                // Only rows that have a match everywhere may cause an error.
                None => {
                    self.late.push(condition.clone());
                    Ok(())
                }
                Some(link) if self.is_of_tables(condition) => {
                    self.on[link].push(condition.clone());
                    Ok(())
                }
                Some(link) => self.separate(&self.sides[link][1]),
            };
        }
        match tables[..] {
            // It's the same for all rows.
            [] => {
                for table in self.of_side(side) {
                    self.tables[table].filter.push(condition.clone());
                }
            }
            [table] => {
                let condition = self.within(table, condition);
                self.tables[table].filter.push(condition);
            }
            _ => {
                if let Some(tables) = &of_full {
                    return self.separate(tables);
                }
                self.imply(side, condition, &tables);
                match side {
                    None => self.others.push(condition.clone()),
                    Some(link) => return self.separate(&self.sides[link][1]),
                }
            }
        }
        Ok(())
    }

    /// Adds what follows from a condition about several tables for each of them.
    fn imply(&mut self, side: Side, condition: &Expr, tables: &[usize]) {
        for &table in tables {
            if self.tables[table].side == side
                && let Some(implied) = for_some_tables(condition, &|part| self.tables_of(part) == [table])
            {
                self.add_filter(table, self.within(table, &implied));
            }
        }
    }

    fn is_nullable(&self, column: usize) -> bool {
        match self.columns[column] {
            ColumnOf::Table(table) => {
                let is_missing = links_around(&self.links, self.tables[table].side).any(|link| self.links[link].kind.adds_right());
                is_missing || self.tables[table].facts.of(column - self.tables[table].first).nullable
            }
            _ => false,
        }
    }

    /// The two sides, if each of them is about another table.
    fn equality(&self, condition: &Expr) -> Option<[(usize, Expr); 2]> {
        if !self.is_of_tables(condition) {
            return None;
        }
        let side = |side: &Expr| if let [table] = self.tables_of(side)[..] { Some((table, as_key(&self.within(table, side)))) } else { None };
        let sides = |[left, right]: [Expr; 2]| Some([side(&left)?, side(&right)?]).filter(|[left, right]| left.0 != right.0);
        equal_sides(condition).into_iter().find_map(sides)
    }

    /// Without anything that only matters when it runs.
    pub fn connections(self, keys: Vec<JoinKey>) -> Connections {
        Connections { tables: self.tables, keys, links: self.links }
    }

    fn finish(self, keys: Vec<JoinKey>, rest: Plan, hashing: Hashing) -> Result<Joins> {
        let source = rest.source().clone();
        let rest = rest.over_tables(source, &|expr| expr.with_columns(&|column| self.column(column)));
        let Split { tables, columns, others, outer, late, links, filters_early, .. } = self;
        let facts = facts(&tables, &columns, &|table| can_be_missing(&links, tables[table].side));
        let pipelines = |conditions: &[Expr]| Pipelines::new(&plan_over(&rest, facts.clone(), conditions.iter().cloned()), hashing);
        let without_rows = pipelines(&[&others[..], &outer, &late].concat())?;
        // Usually, knowing more about the columns later means that fewer of them are needed. If not, the last stage goes by these facts again. Conditions may be
        // checked before the end.
        let needed = pipelines(&late)?.scan.reads();
        let counts_rows = rest.counts_rows() != Some(false);
        Joins { tables, keys, links, columns, others, outer, late, rest, without_rows, needed, counts_rows, filter: None, running: None, filters_early, counts_pairs: false, hashing }.with_open_ends().with_rows().with_best().with_running()
    }

    /// Finds the keys of a link, and the tables that have them.
    fn connect(&mut self, number: usize) -> Splitting<()> {
        let (kind, outer) = (self.links[number].kind, self.links[number].outer);
        let is_right = |split: &Split, table: usize| links_around(&split.links, split.tables[table].side).any(|link| link == number);
        // Each one with what it says about two things that are the same.
        let mut conditions: Vec<(Expr, Option<[(usize, Expr); 2]>)> = vec![];
        for condition in std::mem::take(&mut self.on[number]) {
            match null_safe(&condition, &|column| self.is_nullable(column)) {
                Some(same) => conditions.extend(same.iter().map(|same| (condition.clone(), self.equality(same)))),
                None => conditions.push((condition.clone(), self.equality(&condition))),
            }
        }
        // The side that needs more than its tables first.
        for column in conditions.iter().flat_map(|(condition, _)| condition.column_numbers()) {
            let is_on_right = match self.columns[column] {
                ColumnOf::Table(_) => continue,
                ColumnOf::Present(table) => is_right(self, table),
                ColumnOf::Mark(link) => links_around(&self.links, self.links[link].outer).any(|link| link == number),
                _ => false,
            };
            return self.separate(&self.sides[number][is_on_right as usize]);
        }
        // Pairs of an expression on the left and one on the right.
        let pair = |split: &Split, sides: &Option<[(usize, Expr); 2]>| {
            let [a, b] = sides.clone()?;
            match [is_right(split, a.0), is_right(split, b.0)] {
                [false, true] => Some([a, b]),
                [true, false] => Some([b, a]),
                _ => None,
            }
        };
        // Everything that's the same as one side within its own side.
        let same = |split: &Split, (table, expr): &(usize, Expr)| -> Same {
            let is_in = |same: &&Same| same.iter().any(|(other, value)| other == table && is_same_number(value, expr));
            let side = split.tables[*table].side;
            let mut all: Same = split.same.iter().filter(is_in).flatten().filter(|(other, _)| split.tables[*other].side == side).cloned().collect();
            all.push((*table, expr.clone()));
            all
        };
        let has = |same: &Same, table: usize| same.iter().find(|(other, _)| *other == table).map(|(_, expr)| expr.clone());
        let pairs: Vec<Option<[Same; 2]>> = conditions.iter().map(|(_, sides)| pair(self, sides).map(|[a, b]| [same(self, &a), same(self, &b)])).collect();
        let of_rest = |split: &Split, tables: [usize; 2], is_wanted_right: bool| -> BTreeSet<usize> {
            let is_rest = |same: &Option<[Same; 2]>| same.as_ref().is_none_or(|[a, b]| has(a, tables[0]).is_none() || has(b, tables[1]).is_none());
            let rest = conditions.iter().zip(&pairs).filter(|(_, same)| is_rest(same));
            rest.flat_map(|((condition, _), _)| split.tables_of(condition)).filter(|table| is_right(split, *table) == is_wanted_right).collect()
        };
        // The tables that could be looked up, and those that could do that. The more keys the better.
        let mut best: Option<(usize, [usize; 2])> = None;
        let own = self.of_side(Some(number));
        for right in own {
            for left in (0..self.tables.len()).filter(|table| !is_right(self, *table)) {
                // Other sides are only possible if they are below this one, and if rows without a match stay.
                let around: Vec<usize> = links_around(&self.links, self.tables[left].side).collect();
                let is_below = around.iter().take_while(|link| Some(**link) != outer).all(|link| self.links[*link].kind.adds_right());
                let is_possible = self.tables[left].side == outer || matches!(kind, LinkKind::Left | LinkKind::Single) && is_below && (outer.is_none() || around.contains(&outer.unwrap()));
                // Without a row there, nothing is looked up, so that must never be a match.
                let is_strict = |same: &Same| has(same, left).is_none_or(|expr| expr.is_null_without(&|_| true));
                let is_possible = is_possible && (self.tables[left].side == outer || pairs.iter().flatten().all(|[a, _]| is_strict(a)));
                let count = pairs.iter().flatten().filter(|[a, b]| has(a, left).is_some() && has(b, right).is_some()).count();
                if !is_possible || count == 0 || !of_rest(self, [left, right], true).is_subset(&BTreeSet::from([right])) {
                    continue;
                }
                // Only what's added to rows can wait until everything else is there.
                if !matches!(kind, LinkKind::Left | LinkKind::Single) && !of_rest(self, [left, right], false).is_subset(&BTreeSet::from([left])) {
                    continue;
                }
                if best.is_none_or(|(most, _)| count > most) {
                    best = Some((count, [left, right]));
                }
            }
        }
        let Some((_, [left, right])) = best else {
            // The one with several tables, first on the right.
            let [left, right] = &self.sides[number];
            let separate = if right.len() > 1 { right } else { left };
            if pairs.iter().flatten().next().is_some() {
                return self.separate(separate);
            }
            let of = |is_wanted_right: bool| -> BTreeSet<usize> {
                let tables = conditions.iter().flat_map(|(condition, _)| self.tables_of(condition));
                tables.filter(|table| is_right(self, *table) == is_wanted_right).collect()
            };
            let (of_left, of_right) = (of(false), of(true));
            let is_own = |table: &usize| self.tables[*table].side == Some(number);
            if of_right.len() > 1 || !of_right.iter().all(is_own) {
                return self.separate(right);
            }
            let is_outer = |table: &usize| self.tables[*table].side == outer;
            if !matches!(kind, LinkKind::Left | LinkKind::Single) && (of_left.len() > 1 || !of_left.iter().all(is_outer)) {
                return self.separate(left);
            }
            let right = of_right.first().copied().unwrap_or(self.of_side(Some(number))[0]);
            let mut rest: Vec<Expr> = vec![];
            for (condition, _) in conditions {
                if !rest.contains(&condition) {
                    rest.push(condition);
                }
            }
            // Conditions that are only about the left side become a part of the key, so they have to be about a single table.
            let only_left: BTreeSet<usize> = rest.iter().map(|condition| self.tables_of(condition)).filter(|tables| !tables.iter().any(|table| is_right(self, *table))).flatten().collect();
            if only_left.len() > 1 || !only_left.iter().all(is_outer) {
                return self.separate(left);
            }
            let lefts = match only_left.first().copied().or_else(|| of_left.iter().copied().find(is_outer)) {
                Some(table) => vec![table],
                None => self.of_side(outer),
            };
            let mut of_keys = vec![[constant(), constant()]];
            if let [left] = lefts[..] {
                self.add_conditions(kind, [left, right], &mut of_keys, &mut rest, &|_, _| false);
            }
            let [a, b] = of_keys.pop().expect("there's one");
            self.same.push(lefts.iter().map(|table| (*table, a.clone())).chain([(right, b)]).collect());
            let link = &mut self.links[number];
            (link.left, link.right, link.rest) = (lefts, right, rest);
            link.keys.insert(self.same.len() - 1);
            return Ok(());
        };
        let (mut of_keys, mut rest): (Vec<[Expr; 2]>, Vec<Expr>) = (vec![], vec![]);
        for ((condition, _), same) in conditions.into_iter().zip(pairs) {
            let of = same.and_then(|[a, b]| Some([has(&a, left)?, has(&b, right)?]));
            match of {
                Some([a, b]) if !of_keys.iter().any(|[known_a, known_b]| is_same_number(known_a, &a) && is_same_number(known_b, &b)) => of_keys.push([a, b]),
                Some(_) => {}
                // Two of them can be from the same condition.
                None if !rest.contains(&condition) => rest.push(condition),
                None => {}
            }
        }
        // The other tables that have all keys, if the rest of the condition doesn't need this one.
        let mut lefts = vec![left];
        if self.tables[left].side == outer && !rest.iter().any(|condition| self.tables_of(condition).contains(&left)) {
            let has_all = |other: &usize| of_keys.iter().all(|[a, _]| has(&same(self, &(left, a.clone())), *other).is_some());
            lefts.extend(self.of_side(outer).into_iter().filter(|other| *other != left && has_all(other)));
        }
        let is_shared = |table: usize, key: &Expr| same(self, &(table, key.clone())).iter().any(|(other, _)| *other != table);
        let known = of_keys.len();
        self.add_conditions(kind, [left, right], &mut of_keys, &mut rest, &is_shared);
        // The other tables don't have a key that's only there for conditions.
        if of_keys.len() > known {
            lefts.truncate(1);
        }
        for [a, b] in of_keys {
            let of_left = same(self, &(left, a.clone()));
            let others = lefts.iter().filter(|other| **other != left).filter_map(|other| Some((*other, has(&of_left, *other)?)));
            let key = self.linked(number, [(left, a)].into_iter().chain(others).collect(), (right, b));
            self.links[number].keys.insert(key);
        }
        let link = &mut self.links[number];
        (link.left, link.right, link.rest) = (lefts, right, rest);
        Ok(())
    }

    /// If a condition is only about one side, no row for which it isn't true has a match. So these get null in place of a key, and nobody looks at the rows
    /// that otherwise have the same one, of which there can be many. For the right side, that's only needed for full joins. All others filter its rows.
    ///
    /// If other tables have the same key as well, it stays as it is, because they filter each other by it. Then it's one more key.
    fn add_conditions(&self, kind: LinkKind, tables: [usize; 2], of_keys: &mut Vec<[Expr; 2]>, rest: &mut Vec<Expr>, is_shared: &dyn Fn(usize, &Expr) -> bool) {
        for (side, table) in tables.into_iter().enumerate().take(if kind.keeps_right() { 2 } else { 1 }) {
            let is_own = |condition: &Expr| self.tables_of(condition) == [table];
            let Some(own) = rest.iter().filter(|condition| is_own(condition)).filter_map(true_or_failing).reduce(Expr::and) else { continue };
            // If it can fail, that still only matters if there's a match.
            rest.retain(|condition| condition.is_fallible() || !is_own(condition));
            let at = of_keys.iter().position(|key| !is_shared(table, &key[side])).unwrap_or_else(|| {
                of_keys.push([constant(), constant()]);
                of_keys.len() - 1
            });
            let key = &mut of_keys[at][side];
            *key = Expr::case(self.within(table, &own), key.clone(), Expr::null(key.ty));
        }
    }

    /// Finds or makes the key for expressions that are the same if a link has a match: those on the left side, and the one on the right.
    /// Returns its number.
    fn linked(&mut self, link: usize, a: Same, b: (usize, Expr)) -> usize {
        let find = |same: &[Same], (table, expr): &(usize, Expr)| same.iter().position(|same| same.iter().any(|(other, value)| other == table && is_same_number(value, expr)));
        let known = |same: &Same, table: usize| same.iter().any(|(other, _)| *other == table);
        let (of_a, of_b) = (find(&self.same, &a[0]), find(&self.same, &b));
        let both = [&a[..], std::slice::from_ref(&b)].concat();
        // Tables on different sides can filter each other if they have the same key.
        match (of_a, of_b) {
            _ if self.links[link].kind.keeps_right() => self.same.push(both),
            (Some(first), Some(second)) if first == second => return first,
            (Some(first), Some(second)) if !self.same[second].iter().any(|(table, _)| known(&self.same[first], *table)) => {
                // The numbers of keys mustn't change.
                let mut other = std::mem::take(&mut self.same[second]);
                self.same[first].append(&mut other);
                self.same[second] = vec![];
                for link in &mut self.links {
                    if link.keys.remove(&second) {
                        link.keys.insert(first);
                    }
                }
                return first;
            }
            (Some(first), _) if !known(&self.same[first], b.0) => {
                self.same[first].push(b);
                return first;
            }
            _ => self.same.push(both),
        }
        self.same.len() - 1
    }

    /// If a key has to be in some range or list in one table, it does in the others as well.
    fn share_filters(&mut self, keys: &[JoinKey]) {
        let known: Vec<Vec<Expr>> = self.tables.iter().map(|table| table.filter.clone()).collect();
        for (key, JoinKey { of, .. }) in keys.iter().enumerate() {
            for (from, value) in of {
                for (to, other) in of.iter().filter(|(to, _)| *to != from) {
                    if !can_filter(&self.links, self.tables[*from].side, self.tables[*to].side) && !is_looked_up_from(&self.links, *from, *to, key) {
                        continue;
                    }
                    let shared = known[*from].iter().filter_map(|condition| for_the_same(condition, value, other));
                    for condition in shared.collect::<Vec<_>>() {
                        let JoinTable { filter, then, .. } = &self.tables[*to];
                        if !filter.contains(&condition) && !then.contains(&condition) {
                            self.add_filter(*to, condition);
                        }
                    }
                }
            }
        }
    }

    /// The tables of a side need keys that connect them. If it's the right side of a link, nothing may be left to compare later, so the
    /// joins mustn't form a cycle.
    fn check_side(&self, side: Side, keys: &mut Vec<JoinKey>) -> Splitting<()> {
        let mut left = self.of_side(side);
        if !are_connected(keys.iter(), &left) {
            // Tables of other sides may connect them, but only once these are joined.
            let is_of_others = |tables: &&BTreeSet<usize>| {
                let own: Vec<usize> = tables.iter().map(|input| self.numbers[input]).collect();
                let is_about = |condition: &Expr| self.tables_of(condition).iter().any(|table| own.contains(table) && self.tables[*table].side.is_some());
                own.len() > 1 && self.outer.iter().chain(&self.late).any(is_about)
            };
            if let Some(part) = self.parts.iter().filter(|_| side.is_none() && self.parts.len() > 1).find(is_of_others) {
                return self.separate(part);
            }
            keys.push(JoinKey { of: left.iter().map(|table| (*table, constant())).collect(), is_constant: true });
        }
        let Some((all, right)) = (match side {
            None => self.side_of_full(None).map(|all| (all, None)),
            Some(link) => Some((&self.sides[link][1], Some(self.links[link].right))),
        }) else { return Ok(()) };
        // Each table needs all keys that it has in common with the others for just one of them. Otherwise, a key can only be compared at the
        // end.
        let keys_of = |table: usize| (0..keys.len()).filter(|key| keys[*key].of.contains_key(&table)).collect::<BTreeSet<_>>();
        while left.len() > 1 {
            let can_go = |table: &usize| {
                let others: Vec<usize> = left.iter().copied().filter(|other| other != table).collect();
                let of_others: BTreeSet<usize> = others.iter().flat_map(|other| keys_of(*other)).collect();
                let shared = &keys_of(*table) & &of_others;
                Some(*table) != right && others.iter().any(|other| shared.is_subset(&keys_of(*other)))
            };
            match left.iter().position(can_go) {
                Some(at) => _ = left.remove(at),
                None => return self.separate(all),
            }
        }
        Ok(())
    }
}

/// A key that all rows have.
fn constant() -> Expr {
    Expr::constant(0, Type::Int32)
}

/// Adds two expressions that have to be the same, together with everything that has to be the same as one of them.
fn merge(all: &mut Vec<Same>, sides: [(usize, Expr); 2]) {
    let mut merged: Same = all.extract_if(.., |same| sides.iter().any(|side| same.contains(side))).flatten().collect();
    for side in sides {
        if !merged.contains(&side) {
            merged.push(side);
        }
    }
    all.push(merged);
}
