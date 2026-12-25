//! Splits the tree and the conditions of a query with joins: into what single tables have to pass, what has to be the same in several
//! of them, and what's left.

use super::{ColumnOf, JoinKey, JoinTable, Joins, Link, LinkKind, implied::{for_some_tables, for_the_same, is_same_number, without_common}, tree::{Simplified, conjuncts, simplified}};
use crate::{Bounds, Column, Comparison, Error, Expr, ExprKind, JoinInput, JoinKind, JoinTree, Origin, Pipelines, Plan, Result, Schema, Type};
use std::collections::{BTreeMap, BTreeSet};

/// Expressions that have to be the same, each with its table.
type Same = Vec<(usize, Expr)>;

/// The number of the link that some tables are on the right side of, or `None` for the rows that the query starts with.
type Side = Option<usize>;

impl Joins {
    /// `None` if there's only one table. For the mask, see [`Pipelines::new`].
    pub fn new(plan: &Plan, hash_mask: u32) -> Result<Option<Joins>> {
        let Plan::Join { inputs, tree } = plan.source() else { return Ok(None) };
        let (mut split, tree) = Split::new(inputs, tree);
        match split.run(&tree) {
            Ok(keys) => split.finish(keys, plan.clone(), hash_mask).map(Some),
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
    pub(crate) fn schema(&self, is_joined: bool) -> Schema {
        let missing = |table: usize| is_joined && self.can_be_missing(table);
        schema(&self.tables, &self.columns, &missing)
    }

    /// The query after all joins, where the rows still have to pass some conditions.
    pub(crate) fn plan_over(&self, schema: Schema, conditions: Vec<Expr>) -> Plan {
        plan_over(&self.rest, schema, conditions.into_iter())
    }

    /// Whether some tables belong together without any others.
    pub(super) fn are_connected(&self, tables: &[usize]) -> bool {
        are_connected(&self.keys, tables)
    }

    /// The links that a side is on the right of, from the inside out.
    pub(super) fn links_around(&self, side: Side) -> Vec<usize> {
        links_around(&self.links, side)
    }
}

fn links_around(links: &[Link], side: Side) -> Vec<usize> {
    std::iter::successors(side, |link| links[*link].outer).collect()
}

/// Whether there can be rows without one of a table on this side.
fn can_be_missing(links: &[Link], side: Side) -> bool {
    links.iter().any(|link| link.kind == LinkKind::Full) || links_around(links, side).iter().any(|link| links[*link].kind.adds_right())
}

/// Whether rows of a table that have no match in another one, by a key that both have, are never needed.
fn can_filter(links: &[Link], by: Side, other: Side) -> bool {
    let (by, other) = (links_around(links, by), links_around(links, other));
    // Everything that one of them is on the right of, but the other one isn't.
    let mut only_by = by.iter().filter(|link| !other.contains(link));
    let mut only_other = other.iter().filter(|link| !by.contains(link));
    only_by.all(|link| links[*link].kind == LinkKind::Semi) && only_other.all(|link| links[*link].kind != LinkKind::Full)
}

impl Joins {
    /// Whether a stored table can filter another one that has all of its keys.
    pub(crate) fn can_filter(&self, by: usize, other: usize) -> bool {
        can_filter(&self.links, self.tables[by].side, self.tables[other].side)
    }

    /// Whether there can be rows without one of a table, because it has no match.
    pub fn can_be_missing(&self, table: usize) -> bool {
        can_be_missing(&self.links, self.tables[table].side)
    }

    /// Whether the rows of a table become a part of the result, and not only whether there are some that match.
    pub(crate) fn is_copied(&self, table: usize) -> bool {
        self.links_around(self.tables[table].side).iter().all(|link| self.links[*link].kind.adds_right())
    }
}

fn schema(tables: &[JoinTable], columns: &[ColumnOf], is_missing: &dyn Fn(usize) -> bool) -> Schema {
    let most = |rows: fn(&Schema) -> usize| tables.iter().map(|table| rows(&table.schema)).max().expect("there are tables");
    let boolean = |min: bool, max: bool| Column { min: min as i64, max: max as i64, ..Column::new("", Type::Boolean, false) };
    let column = |(number, of): (usize, &ColumnOf)| match *of {
        ColumnOf::Table(table) => {
            let column = &tables[table].schema.columns[number - tables[table].first];
            Column { nullable: column.nullable || is_missing(table), ..column.clone() }
        }
        ColumnOf::Present(table) => boolean(!is_missing(table), true),
        ColumnOf::Mark(_) => boolean(false, true),
        ColumnOf::Known(value) => boolean(value, value),
    };
    let columns = columns.iter().enumerate().map(column).collect();
    Schema { most_rows: most(|schema| schema.most_rows), estimated_rows: most(|schema| schema.estimated_rows), columns, unsupported: vec![] }
}

fn plan_over(rest: &Plan, schema: Schema, conditions: impl Iterator<Item = Expr>) -> Plan {
    let mut plan = rest.clone();
    *plan.source_mut() = Plan::Scan { origin: Origin::Joined, schema }.filtered(conditions.reduce(Expr::and));
    plan
}

/// Going from table to table by the keys that they share.
fn are_connected(keys: &[JoinKey], tables: &[usize]) -> bool {
    let mut reached = BTreeSet::from_iter(tables.first().copied());
    loop {
        let before = reached.len();
        for key in keys.iter().filter(|key| reached.iter().any(|table| key.of.contains_key(table))).collect::<Vec<_>>() {
            reached.extend(tables.iter().filter(|table| key.of.contains_key(table)));
        }
        if reached.len() == before {
            return before == tables.len();
        }
    }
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
    /// For each input that's a table, its number among these.
    numbers: BTreeMap<usize, usize>,
    /// The first column of each input.
    first: Vec<usize>,
    /// What rows of each side have to pass.
    conditions: Vec<(Side, Expr)>,
    /// Each of these becomes a key.
    same: Vec<Same>,
    others: Vec<Expr>,
    late: Vec<Expr>,
    links: Vec<Link>,
    /// The conditions of each link, as long as they aren't split.
    on: Vec<Vec<Expr>>,
    /// The inputs on both sides of each link.
    sides: Vec<[BTreeSet<usize>; 2]>,
    /// The parts of the first inner join.
    parts: Vec<BTreeSet<usize>>,
}

impl Split {
    /// Also returns a simpler tree.
    pub fn new(inputs: &[JoinInput], tree: &JoinTree) -> (Self, JoinTree) {
        let mut numbers = BTreeMap::new();
        for (input, _) in inputs.iter().enumerate().filter(|(_, input)| matches!(input, JoinInput::Table { .. })) {
            numbers.insert(input, numbers.len());
        }
        let (mut tables, mut columns, mut first) = (vec![], vec![], vec![]);
        for input in inputs {
            first.push(columns.len());
            match input {
                JoinInput::Table { schema, .. } => {
                    columns.extend((0..input.width()).map(|_| ColumnOf::Table(tables.len())));
                    tables.push(JoinTable { schema: schema.clone(), first: first[first.len() - 1], filter: vec![], side: None });
                }
                JoinInput::Present(table) => columns.push(ColumnOf::Present(numbers[table])),
                // The tree says of which join it is, unless it isn't needed.
                JoinInput::Match => columns.push(ColumnOf::Known(false)),
                JoinInput::Known(value) => columns.push(ColumnOf::Known(*value)),
            }
        }
        let Simplified { tree, known } = simplified(tree, inputs);
        for (column, is_true) in known {
            columns[column] = ColumnOf::Known(is_true);
        }
        let split = Split {
            tables,
            columns,
            numbers,
            first,
            conditions: vec![],
            same: vec![],
            others: vec![],
            late: vec![],
            links: vec![],
            on: vec![],
            sides: vec![],
            parts: vec![],
        };
        (split, tree)
    }

    /// The inputs, where columns are replaced by what conditions say about them.
    pub fn known_inputs(&self, inputs: &[JoinInput]) -> Vec<JoinInput> {
        let known = |(input, first): (&JoinInput, &usize)| match (input, self.columns.get(*first)) {
            (JoinInput::Match, Some(ColumnOf::Known(value))) => JoinInput::Known(*value),
            _ => input.clone(),
        };
        inputs.iter().zip(&self.first).map(known).collect()
    }

    /// Finds out what has to be the same in which tables.
    pub fn run(&mut self, tree: &JoinTree) -> Splitting<Vec<JoinKey>> {
        if let JoinTree::Inner { parts, .. } = tree {
            self.parts = parts.iter().map(|part| part.tables().into_iter().collect()).collect();
        }
        self.add(tree, None)?;
        let conditions = std::mem::take(&mut self.conditions);
        conditions.iter().try_for_each(|(side, condition)| self.split(*side, condition))?;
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
                    Some(first) => self.tables[table].filter.push(Expr::compare(Comparison::Eq, first.clone(), expr)),
                    None => _ = of.insert(table, expr),
                }
            }
            keys.push(JoinKey { of });
        }
        self.share_filters(&keys);
        for side in [None].into_iter().chain((0..self.links.len()).map(Some)) {
            self.check_side(side, &keys, &conditions)?;
        }
        Ok(keys)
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
                if let [full @ JoinTree::Other { kind: JoinKind::Full, .. }] = &parts[..]
                    && side.is_none()
                {
                    self.late.extend(conjuncts(on));
                    return self.add(full, side);
                }
                parts.iter().try_for_each(|part| self.add(part, side))?;
                self.conditions.extend(conjuncts(on).iter().flat_map(without_common).map(|condition| (side, condition)));
            }
            JoinTree::Other { kind, left, right, on } => {
                let kind = match kind {
                    JoinKind::Left => LinkKind::Left,
                    JoinKind::Full => LinkKind::Full,
                    JoinKind::Single => LinkKind::Single,
                    JoinKind::Semi => LinkKind::Semi,
                    JoinKind::Anti => LinkKind::Anti,
                    JoinKind::Mark(input) => {
                        self.columns[self.first[*input]] = ColumnOf::Mark(self.links.len());
                        LinkKind::Mark
                    }
                    JoinKind::In(..) => return Err(Error::Unsupported("`IN` with a subquery as a value that can be null".into()).into()),
                };
                // The rows that a full join adds don't have a row of each side, so nothing else can be joined at the same time.
                if kind == LinkKind::Full && (side.is_some() || !self.links.is_empty() || self.parts.len() > 1) {
                    return self.separate(&tree.tables().into_iter().collect());
                }
                // A right side has the number of its link, so this has to come before what's in there.
                let number = self.links.len();
                self.links.push(Link { kind, outer: side, left: vec![], right: 0, keys: BTreeSet::new(), rest: vec![] });
                self.on.push(vec![]);
                self.sides.push([left, right].map(|side| side.tables().into_iter().collect()));
                self.add(left, side)?;
                self.add(right, Some(number))?;
                let of_right: BTreeSet<usize> = right.tables().iter().map(|input| self.numbers[input]).collect();
                for condition in conjuncts(on).iter().flat_map(without_common) {
                    let tables = self.tables_of(&condition);
                    let is_own = !condition.is_fallible() && kind != LinkKind::Full && self.is_of_tables(&condition);
                    if is_own && tables.iter().all(|table| of_right.contains(table)) {
                        self.conditions.push((Some(number), condition));
                    } else if is_own && kind == LinkKind::Semi && tables.iter().all(|table| !of_right.contains(table)) {
                        self.conditions.push((side, condition));
                    } else {
                        self.on[number].push(condition);
                    }
                }
            }
        }
        Ok(())
    }

    /// The tables that an expression is about.
    fn tables_of(&self, expr: &Expr) -> Vec<usize> {
        let tables: BTreeSet<usize> = expr.column_numbers().into_iter().filter_map(|column| match self.columns[column] {
            ColumnOf::Table(table) | ColumnOf::Present(table) => Some(table),
            ColumnOf::Mark(_) | ColumnOf::Known(_) => None,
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
        if condition.is_fallible() || !is_own {
            return match side {
                // Only rows that have a match everywhere may cause an error.
                None => {
                    self.late.push(condition.clone());
                    if self.is_of_tables(condition) && !condition.is_fallible() {
                        self.imply(side, condition, &tables);
                    }
                    Ok(())
                }
                Some(link) if self.is_of_tables(condition) && self.links[link].kind != LinkKind::Full => {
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
                if let Some(same) = null_safe(condition, &|column| self.is_nullable(column)) {
                    return same.iter().try_for_each(|condition| self.split(side, condition));
                }
                match self.equality(condition) {
                    Some(sides) => merge(&mut self.same, sides),
                    None => {
                        self.imply(side, condition, &tables);
                        match side {
                            None => self.others.push(condition.clone()),
                            Some(link) => return self.separate(&self.sides[link][1]),
                        }
                    }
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
                let implied = self.within(table, &implied);
                self.tables[table].filter.push(implied);
            }
        }
    }

    fn is_nullable(&self, column: usize) -> bool {
        match self.columns[column] {
            ColumnOf::Table(table) => {
                let is_missing = links_around(&self.links, self.tables[table].side).iter().any(|link| self.links[*link].kind.adds_right());
                is_missing || self.tables[table].schema.columns[column - self.tables[table].first].nullable
            }
            _ => false,
        }
    }

    /// The two sides, if each of them is about another table.
    fn equality(&self, condition: &Expr) -> Option<[(usize, Expr); 2]> {
        let ExprKind::Compare { op: Comparison::Eq, left, right } = &condition.kind else { return None };
        if condition.is_fallible() || !self.is_of_tables(condition) {
            return None;
        }
        let side = |side: &Expr| if let [table] = self.tables_of(side)[..] { Some((table, self.within(table, side))) } else { None };
        let (left, right) = (side(left)?, side(right)?);
        (left.0 != right.0).then_some([left, right])
    }

    fn finish(self, keys: Vec<JoinKey>, rest: Plan, hash_mask: u32) -> Result<Joins> {
        let Split { tables, columns, others, late, links, .. } = self;
        let schema = schema(&tables, &columns, &|table| can_be_missing(&links, tables[table].side));
        let pipelines = |conditions: &[Expr]| Pipelines::new(&plan_over(&rest, schema.clone(), conditions.iter().cloned()), hash_mask);
        let without_rows = pipelines(&[&others[..], &late].concat())?;
        // Knowing more about the columns later can only mean that fewer of them are needed. Conditions may be checked before the end.
        let needed = pipelines(&late)?.scan.columns.iter().map(|column| column.number).collect();
        Ok(Joins { tables, keys, links, columns, others, late, rest, without_rows, needed })
    }

    /// Finds the keys of a link, and the tables that have them.
    fn connect(&mut self, number: usize) -> Splitting<()> {
        let (kind, outer) = (self.links[number].kind, self.links[number].outer);
        let is_right = |split: &Split, table: usize| links_around(&split.links, split.tables[table].side).contains(&number);
        let mut conditions = vec![];
        for condition in std::mem::take(&mut self.on[number]) {
            match null_safe(&condition, &|column| self.is_nullable(column)) {
                Some(same) if self.tables_of(&condition).len() == 2 => conditions.extend(same),
                _ => conditions.push(condition),
            }
        }
        // The side that needs more than its tables first.
        for column in conditions.iter().flat_map(|condition| condition.column_numbers()) {
            let is_on_right = match self.columns[column] {
                ColumnOf::Table(_) => continue,
                ColumnOf::Present(table) => is_right(self, table),
                ColumnOf::Mark(link) => links_around(&self.links, self.links[link].outer).contains(&number),
                ColumnOf::Known(_) => false,
            };
            return self.separate(&self.sides[number][is_on_right as usize]);
        }
        // Pairs of an expression on the left and one on the right.
        let pair = |split: &Split, condition: &Expr| {
            let [a, b] = split.equality(condition)?;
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
        let pairs: Vec<Option<[Same; 2]>> = conditions.iter().map(|condition| pair(self, condition).map(|[a, b]| [same(self, &a), same(self, &b)])).collect();
        let of_rest = |split: &Split, tables: [usize; 2], is_wanted_right: bool| -> BTreeSet<usize> {
            let is_rest = |same: &Option<[Same; 2]>| same.as_ref().is_none_or(|[a, b]| has(a, tables[0]).is_none() || has(b, tables[1]).is_none());
            let rest = conditions.iter().zip(&pairs).filter(|(_, same)| is_rest(same));
            rest.flat_map(|(condition, _)| split.tables_of(condition)).filter(|table| is_right(split, *table) == is_wanted_right).collect()
        };
        // The tables that could be looked up, and those that could do that. The more keys the better.
        let mut best: Option<(usize, [usize; 2])> = None;
        let own = self.of_side(Some(number));
        for right in own {
            for left in (0..self.tables.len()).filter(|table| !is_right(self, *table)) {
                // Other sides are only possible if they are below this one, and if rows without a match stay.
                let around = links_around(&self.links, self.tables[left].side);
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
            if pairs.iter().flatten().next().is_none() {
                return Err(self.not_connected(&conditions).into());
            }
            // The one with several tables, first on the right.
            let [left, right] = &self.sides[number];
            return self.separate(if right.len() > 1 { right } else { left });
        };
        let (mut of_keys, mut rest): (Vec<[Expr; 2]>, Vec<Expr>) = (vec![], vec![]);
        for (condition, same) in conditions.into_iter().zip(pairs) {
            let of = same.and_then(|[a, b]| Some([has(&a, left)?, has(&b, right)?]));
            match of {
                Some([a, b]) if !of_keys.iter().any(|[known_a, known_b]| is_same_number(known_a, &a) && is_same_number(known_b, &b)) => of_keys.push([a, b]),
                Some(_) => {}
                None => rest.push(condition),
            }
        }
        // The other tables that have all keys, if the rest of the condition doesn't need this one.
        let mut lefts = vec![left];
        if self.tables[left].side == outer && !rest.iter().any(|condition| self.tables_of(condition).contains(&left)) {
            let has_all = |other: &usize| of_keys.iter().all(|[a, _]| has(&same(self, &(left, a.clone())), *other).is_some());
            lefts.extend(self.of_side(outer).into_iter().filter(|other| *other != left && has_all(other)));
        }
        for [a, b] in of_keys {
            let key = self.linked(number, (left, a), (right, b));
            self.links[number].keys.insert(key);
        }
        let link = &mut self.links[number];
        (link.left, link.right, link.rest) = (lefts, right, rest);
        Ok(())
    }

    /// Finds or makes the key for two expressions that are the same if a link has a match. Returns its number.
    fn linked(&mut self, link: usize, a: (usize, Expr), b: (usize, Expr)) -> usize {
        let find = |same: &[Same], (table, expr): &(usize, Expr)| same.iter().position(|same| same.iter().any(|(other, value)| other == table && is_same_number(value, expr)));
        let known = |same: &Same, table: usize| same.iter().any(|(other, _)| *other == table);
        let (of_a, of_b) = (find(&self.same, &a), find(&self.same, &b));
        // Tables on different sides can filter each other if they have the same key.
        match (of_a, of_b) {
            _ if self.links[link].kind == LinkKind::Full => self.same.push(vec![a, b]),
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
            _ => self.same.push(vec![a, b]),
        }
        self.same.len() - 1
    }

    /// If a key has to be in some range or list in one table, it does in the others as well.
    fn share_filters(&mut self, keys: &[JoinKey]) {
        let known: Vec<Vec<Expr>> = self.tables.iter().map(|table| table.filter.clone()).collect();
        for JoinKey { of } in keys {
            for (from, value) in of {
                for (to, other) in of.iter().filter(|(to, _)| *to != from) {
                    if !can_filter(&self.links, self.tables[*from].side, self.tables[*to].side) {
                        continue;
                    }
                    let shared = known[*from].iter().filter_map(|condition| for_the_same(condition, value, other));
                    for condition in shared.collect::<Vec<_>>() {
                        if !self.tables[*to].filter.contains(&condition) {
                            self.tables[*to].filter.push(condition);
                        }
                    }
                }
            }
        }
    }

    /// The tables of a side need keys that connect them. If it's the right side of a link, nothing may be left to compare later, so the
    /// joins mustn't form a cycle.
    fn check_side(&self, side: Side, keys: &[JoinKey], conditions: &[(Side, Expr)]) -> Splitting<()> {
        let mut left = self.of_side(side);
        if !are_connected(keys, &left) {
            let own: Vec<Expr> = conditions.iter().filter(|(other, _)| *other == side).map(|(_, condition)| condition.clone()).collect();
            // Tables of other sides may connect them, but only once these are joined.
            let is_of_others = |tables: &&BTreeSet<usize>| {
                let own: Vec<usize> = tables.iter().map(|input| self.numbers[input]).collect();
                let is_about = |condition: &Expr| self.tables_of(condition).iter().any(|table| own.contains(table) && self.tables[*table].side.is_some());
                own.len() > 1 && self.late.iter().any(is_about)
            };
            return match self.parts.iter().filter(|_| side.is_none() && self.parts.len() > 1).find(is_of_others) {
                Some(part) => self.separate(part),
                None => Err(self.not_connected(&own).into()),
            };
        }
        let Some(link) = side else { return Ok(()) };
        let keys_of = |table: usize| (0..keys.len()).filter(|key| keys[*key].of.contains_key(&table)).collect::<BTreeSet<_>>();
        while left.len() > 1 {
            let can_go = |table: &usize| {
                let others: Vec<usize> = left.iter().copied().filter(|other| other != table).collect();
                let of_others: BTreeSet<usize> = others.iter().flat_map(|other| keys_of(*other)).collect();
                let shared = &keys_of(*table) & &of_others;
                *table != self.links[link].right && others.iter().any(|other| shared.is_subset(&keys_of(*other)))
            };
            match left.iter().position(can_go) {
                Some(at) => _ = left.remove(at),
                None => return self.separate(&self.sides[link][1]),
            }
        }
        Ok(())
    }

    fn not_connected(&self, conditions: &[Expr]) -> Error {
        // For example, a large number may not have room for more digits after the point, and `a.x + 1` may not fit.
        let types = |condition: &Expr| {
            let ExprKind::Compare { op: Comparison::Eq, left, right } = &condition.kind else { return None };
            let [left, right] = [left, right].map(|side| side.columns().first().map(|column| column.ty));
            (self.tables_of(condition).len() == 2 && condition.is_fallible()).then_some((left?, right?))
        };
        Error::Unsupported(match conditions.iter().chain(&self.late).find_map(types) {
            Some((left, right)) => format!("joining {left} with {right}, where a calculation or a conversion can fail"),
            None => "joining tables without a condition that something in one of them equals something in another one".into(),
        })
    }
}

/// If this says that two things are the same, or both null: conditions that say it without any null.
fn null_safe(condition: &Expr, is_nullable: &dyn Fn(usize) -> bool) -> Option<Vec<Expr>> {
    let ExprKind::Or(first, second) = &condition.kind else { return None };
    let sides = |equality: &Expr, nulls: &Expr| {
        let ExprKind::Compare { op: Comparison::Eq, left, right } = &equality.kind else { return None };
        let ExprKind::And(a, b) = &nulls.kind else { return None };
        let (ExprKind::IsNull(a), ExprKind::IsNull(b)) = (&a.kind, &b.kind) else { return None };
        let are = |a: &Expr, b: &Expr| value_of(a) == value_of(left) && value_of(b) == value_of(right);
        (are(a, b) || are(b, a)).then(|| [(**left).clone(), (**right).clone()])
    };
    let sides = sides(first, second).or_else(|| sides(second, first))?;
    let known = |column: usize| Bounds { nullable: is_nullable(column), ..Bounds::ANY };
    if !sides.iter().any(|side| side.bounds(&known).nullable) {
        return Some(vec![Expr::compare(Comparison::Eq, sides[0].clone(), sides[1].clone())]);
    }
    let same = |change: &dyn Fn(Expr) -> Expr| Expr::compare(Comparison::Eq, change(sides[0].clone()), change(sides[1].clone()));
    let empty = if sides[0].ty == Type::Text { Expr::text(b"") } else { Expr::constant(0, sides[0].ty) };
    Some(vec![same(&Expr::is_null), same(&|side| Expr::case(side.clone().is_present(), side, empty.clone()))])
}

/// What it's calculated from, if that's null at the same time.
fn value_of(expr: &Expr) -> &Expr {
    match &expr.kind {
        ExprKind::Cast(value) | ExprKind::FloatOrder(value) | ExprKind::Convert(value) => value_of(value),
        _ => expr,
    }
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
