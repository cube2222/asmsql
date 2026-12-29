//! What's special about joins that aren't inner ones: which rows a lookup keeps, what's known about the matches of rows that are stored,
//! and conditions about a row and its match. See [`Link`](crate::Link).

use super::Table;
use crate::{Arithmetic, Best, Bounds, Column, ColumnSource, Comparison, Expr, ExprKind, Facts, Finished, Joins, Keeps, LinkKind, PairFilter, RangeEnd, RangeFilter, RowFilter, SecondEnd, SortKey, Stage, TextFunction, TextNumbers, Type, optimizer::joins::{ColumnOf, JoinTable, Link, find}};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

/// How the matches in a table are copied, if it's not just all of them.
#[derive(Debug)]
pub struct CopiedLink {
    /// The table that is looked up. For outer joins, that's usually the one on the right.
    pub table: usize,
    /// What else a row and one with the same key have to pass, so that they match. If the filter in there is missing, it can also be that
    /// something checks it later.
    pub condition: Option<PairFilter>,
    /// Whether rows without a match stay, without a row of this table.
    pub keeps_all: bool,
    /// Whether several matches are an error.
    pub is_single: bool,
}

/// What the rows of a stored table that have the same key are sorted by.
#[derive(Clone, Debug)]
pub struct StoredOrder {
    /// A number of the table.
    pub by: Expr,
    /// What rows have in place of null, if they are needed as well. It's larger than all of the numbers. Other joins with the same key still
    /// have to find these rows, but they are never in a range.
    pub null: Option<i64>,
    /// Whether several rows with the same key can have the same number. That's only known once they are sorted.
    pub has_ties: bool,
    /// Whether all inequalities want it to be smaller than something, or all of them want it to be larger. `None` if there are both, or if it can't be a [`StoredEnd`].
    pub is_smaller: Option<bool>,
    /// If it's text, the rows are sorted by these numbers of it. They are only there once all rows are.
    pub numbers: Option<Arc<TextNumbers>>,
}

/// A second number of a stored table that inequalities are about, such as when a period ends, while the rows are sorted by when it starts. Then the rows in a range that also
/// pass the second one are found without looking at all of them.
#[derive(Clone, Debug)]
pub struct StoredEnd {
    /// A number of the table.
    pub by: Expr,
    /// Whether it has to be smaller than something. Otherwise, it has to be larger.
    pub is_smaller: bool,
    /// Whether some rows have null there, and never pass.
    pub is_nullable: bool,
    /// How far each row is at least from all before it with the same key: the number that it's sorted by, minus the largest of their ends. If periods never overlap, that's 0 or more.
    /// `None` if the numbers don't have to be like that.
    pub distance: Option<i128>,
    /// See [`StoredOrder::numbers`]. They are the same for both.
    pub numbers: Option<Arc<TextNumbers>>,
}

impl StoredOrder {
    /// `None` if there's no number left for null.
    pub(super) fn new(by: Expr, is_smaller: Option<bool>, keeps_nulls: bool, known: &[Bounds]) -> Option<Self> {
        let bounds = by.bounds(&|column| known[column]);
        if by.ty.is_text() && keeps_nulls && bounds.nullable {
            return None;
        }
        let null = if keeps_nulls && bounds.nullable { Some(bounds.max.checked_add(1)?) } else { None };
        // As an end, null becomes the smallest number of all.
        let can_be_end = null.is_none() || bounds.min > i64::MIN;
        Some(StoredOrder { by, null, has_ties: true, is_smaller: is_smaller.filter(|_| can_be_end), numbers: None })
    }

    pub(super) fn number(&self) -> Expr {
        let Some(null) = self.null else { return self.by.clone() };
        // Its own type may not have the number for null.
        let number = Expr { ty: Type::Int64, kind: ExprKind::Cast(Box::new(self.by.clone())) };
        Expr::case(self.by.clone().is_null(), Expr::constant(null, Type::Int64), number)
    }
}

/// A condition about one end of a range: what a stored table is sorted by, plus the offset, compared with a value from other tables.
pub(crate) struct End {
    condition: Expr,
    /// For the columns of the stored table.
    pub order: Expr,
    pub offset: i64,
    pub op: Comparison,
    /// For the columns of all inputs.
    pub value: Expr,
}

/// With more numbers than this, a stored table would take too much memory until it's known which ones are used.
const MOST_ORDERS: usize = 4;

/// Whether no value can be in the periods of several rows, given both conditions about them, and how far each row is from those before it. See [`StoredEnd::distance`].
fn never_overlap(start: &End, end: &End, distance: Option<i128>) -> bool {
    // The first value that is in a period, counted from its start, and the first one after it, counted from its end.
    let (first, after) = (start.offset as i128 + (start.op == Comparison::Lt) as i128, end.offset as i128 + (end.op == Comparison::Ge) as i128);
    // With an [open end](crate::optimizer::joins::open), it's compared as a number without its type.
    let number = |value: &Expr| match &value.kind {
        ExprKind::Cast(inner) if value.ty == Type::Int64 && matches!(inner.ty, Type::Int32 | Type::Date | Type::Timestamp | Type::TimestampNs | Type::TimestampTz(_) | Type::TimestampTzNs(_)) => (**inner).clone(),
        _ => value.clone(),
    };
    number(&start.value) == number(&end.value) && distance.is_some_and(|distance| distance + first - after >= 0)
}

/// A number as another one plus a constant. Rows that are sorted by one of them are also sorted by the other.
pub(crate) fn without_offset(expr: &Expr) -> (&Expr, i64) {
    let ExprKind::Arithmetic { op, left, right } = &expr.kind else {
        return if let ExprKind::Cast(value) = &expr.kind { without_offset(value) } else { (expr, 0) };
    };
    let with = |value, change: i64| {
        let (order, offset) = without_offset(value);
        (order, offset + change)
    };
    match (op, &left.kind, &right.kind) {
        (Arithmetic::Add, _, ExprKind::Constant(added)) => with(left, *added),
        (Arithmetic::Add, ExprKind::Constant(added), _) => with(right, *added),
        (Arithmetic::Subtract, _, ExprKind::Constant(removed)) => with(left, -removed),
        _ => (expr, 0),
    }
}

/// Whether a table has to come before another one, given pairs for which that's so.
fn is_before(pairs: &[(usize, usize)], table: usize, other: usize) -> bool {
    table == other || pairs.iter().any(|(before, after)| *before == table && is_before(pairs, *after, other))
}

impl Joins {
    /// The tables that rows of a stage have been looked up in, also by earlier stages of the same table.
    pub(super) fn children(&self, stage: &Stage, finished: &[Finished]) -> Vec<usize> {
        let before = finished.iter().map(|finished| &finished.stage).filter(|other| other.table == stage.table && *other != stage);
        // Those that have found the best matches for its rows.
        let found = finished.iter().filter(|other| other.is_stored && other.stage.marks == Some(stage.table)).map(|other| other.stage.table);
        before.chain([stage]).flat_map(|stage| stage.lookups.iter().copied()).chain(found).collect()
    }

    /// The links that something knows about whether a row of a stored table has a match. First what was stored with it, and then what
    /// others have marked since.
    pub(super) fn marks_of(&self, table: usize, finished: &[Finished]) -> Vec<usize> {
        let at = finished.iter().rposition(|finished| finished.stage.table == table && finished.is_stored).expect("it was stored before");
        let marking = finished[at + 1..].iter().map(|finished| &finished.stage).filter(|stage| stage.marks == Some(table));
        let marked = marking.map(|stage| self.link_between(stage.table, table).expect("there's a link between them"));
        finished[at].marks.iter().copied().chain(marked).collect()
    }

    /// Which rows of a stored table are left, given what has marked them.
    pub(super) fn conditions_of_marks(&self, table: usize, finished: &[Finished]) -> Vec<Expr> {
        let first = self.tables[table].facts.columns.len() + find(table, finished).matches.len();
        let condition = |(number, link): (usize, usize)| {
            let is_marked = Expr::column(first + number, Type::Boolean);
            match self.links[link].kind {
                kind if kind.needs_match() => Some(is_marked),
                LinkKind::Anti => Some(is_marked.negated()),
                _ => None,
            }
        };
        self.marks_of(table, finished).into_iter().enumerate().filter_map(condition).collect()
    }

    /// Adds a lookup that a stage does for one of the joins.
    pub(super) fn look_up(&self, table: &mut Table, own: usize, other: usize, finished: &[Finished]) {
        let stored = find(other, finished);
        let link = self.link_between(own, other).filter(|_| self.tables[own].side != self.tables[other].side).map(|link| &self.links[link]);
        let keeps = match link.map(|link| (link.kind, link.right == own)) {
            None | Some((LinkKind::Semi | LinkKind::Best { keeps_left: false, .. }, _)) => Keeps::Matched,
            // What's on the right only matters if it matches.
            Some((LinkKind::Left, true)) => Keeps::Matched,
            Some((LinkKind::Anti, _)) => Keeps::Unmatched,
            Some((LinkKind::Mark, _)) => Keeps::Marked,
            Some((LinkKind::Left | LinkKind::Full | LinkKind::Single | LinkKind::Best { .. }, _)) => Keeps::All,
        };
        // Outer joins check the rest later, when the matches are copied.
        let condition = link.filter(|link| !link.kind.adds_all()).and_then(|link| self.pair_filter(&link.rest, other, own, table, finished));
        let best = link.filter(|link| link.right == other).and_then(|_| self.best_of(other)).map(|(_, best)| best);
        self.add_lookup(table, own, stored, keeps, condition, best);
    }

    /// If a row only gets the best match in a table, by what its rows are sorted for that, and which one it is then.
    pub(crate) fn best_of(&self, table: usize) -> Option<(Expr, Best)> {
        let best = self.links.iter().find(|link| link.right == table)?.best.as_ref()?;
        Some((without_offset(&best.by).0.clone(), if best.is_largest { Best::Last } else { Best::First }))
    }

    /// The same for a stage, if it stores the table for that. It can also be stored by another key before, to see which of its rows have a match somewhere else.
    pub(super) fn best_of_stage(&self, stage: &Stage) -> Option<(Expr, Best)> {
        let is_for_that = self.links.iter().any(|link| link.right == stage.table && link.keys == stage.keys);
        self.best_of(stage.table).filter(|_| is_for_that)
    }

    /// If several rows have the same number there, the numbers that say which one is the best. It's the first one if these grow, and none of them is ever null.
    pub(super) fn numbers_of_equal(&self, table: usize) -> Vec<Expr> {
        let Some(best) = self.links.iter().find(|link| link.right == table).and_then(|link| link.best.as_ref()) else { return vec![] };
        let numbers = |key: &SortKey| {
            let number = key.expr.clone().ordered().cast(Type::Int64);
            // That's never too large.
            let number = if key.descending { Expr::arithmetic(Arithmetic::Subtract, Expr::constant(-1, Type::Int64), number, Type::Int64) } else { number };
            let [null, other] = [!key.nulls_first, key.nulls_first].map(|is_last| Expr::constant(is_last as i64, Type::Int64));
            [Expr::case(key.expr.clone().is_null(), null, other), Expr::case(key.expr.clone().is_null(), Expr::constant(0, Type::Int64), number)]
        };
        best.then.iter().flat_map(numbers).collect()
    }

    /// The columns that a link needs of its sides after a stage, apart from its keys. If the stage sorts the right side for it, the order says enough about the condition for
    /// that. But if its rows are read again, a later one still has to sort them.
    pub(super) fn needed_by(&self, link: &Link, stage: &Stage, is_read_again: bool) -> BTreeSet<usize> {
        let table = stage.table;
        let order = self.best_of_stage(stage).filter(|_| link.right == table && !is_read_again).map(|(order, _)| order);
        let then = link.best.iter().filter(|_| link.right == table && order.is_none()).flat_map(|best| &best.then).flat_map(|key| key.expr.column_numbers());
        let then: Vec<usize> = then.map(|column| self.tables[table].first + column).collect();
        let is_covered = |condition: &&Expr| order.as_ref().is_some_and(|order| self.ends(&link.rest, table, order).iter().flatten().any(|end| end.condition == **condition && !end.value.inputs().iter().any(|input| input.compares_texts())));
        link.rest.iter().filter(|condition| !is_covered(condition)).flat_map(|condition| condition.column_numbers()).chain(then).collect()
    }

    /// What the rows of a stage with the same key have to be sorted by, so that another table can find the best match for each of them.
    pub(super) fn order_to_find_best(&self, stage: &Stage, finished: &[Finished]) -> Option<Expr> {
        let is_for_that = |link: &Link| link.finds_best && link.left.contains(&stage.table) && link.keys == stage.keys;
        let link = self.pending(stage, finished).map(|link| &self.links[link]).find(|link| is_for_that(link))?;
        Some(self.times(link)?.left)
    }

    /// The numbers by which it can be worth sorting the rows of a stage that have the same key, because others are going to look for a range of them. Also returns whether they have to
    /// be smaller than something, or larger, if all conditions agree about that. If a number has both a smallest and a largest value, that's better than anything else.
    pub(super) fn useful_orders(&self, stage: &Stage, finished: &[Finished]) -> Vec<(Expr, Option<bool>)> {
        let mut conditions: Vec<&Expr> = vec![];
        let pending: Vec<usize> = self.pending(stage, finished).collect();
        for link in pending.iter().map(|link| &self.links[*link]) {
            if link.right == stage.table || link.left.contains(&stage.table) && link.keys == stage.keys {
                conditions.extend(&link.rest);
            }
        }
        if self.tables[stage.table].side.is_none() {
            conditions.extend(self.others.iter().filter(|condition| !self.is_checked(condition, stage, finished)));
        }
        let mut orders: Vec<(Expr, Vec<bool>)> = vec![];
        for End { order, op, .. } in conditions.into_iter().filter_map(|condition| self.end(condition, stage.table)) {
            let is_smaller = matches!(op, Comparison::Lt | Comparison::Le);
            match orders.iter_mut().find(|(other, _)| *other == order) {
                Some((_, of_order)) => of_order.push(is_smaller),
                None => orders.push((order, vec![is_smaller])),
            }
        }
        let has_both = |(_, of_order): &&(Expr, Vec<bool>)| of_order.contains(&true) && of_order.contains(&false);
        match orders.iter().rev().filter(has_both).max_by_key(|(_, of_order)| of_order.len()) {
            Some((order, _)) => vec![(order.clone(), None)],
            None => orders.into_iter().take(MOST_ORDERS).map(|(order, of_order)| (order, Some(of_order[0]))).collect(),
        }
    }

    /// If a condition says that a number of a table is larger or smaller than something else, what it says.
    pub(crate) fn end(&self, condition: &Expr, table: usize) -> Option<End> {
        let ExprKind::Compare { op, left, right } = &condition.kind else { return None };
        // JSON, lists and large decimals have an order of their own.
        let has_numbers = |side: &Expr| !side.ty.is_text() || side.ty == Type::Text;
        if matches!(op, Comparison::Eq | Comparison::Ne) || !has_numbers(left) || !has_numbers(right) || self.can_fail(condition) || condition.has_made() {
            return None;
        }
        let is_own = |expr: &Expr| expr.column_numbers().into_iter().map(|column| self.columns[column] == ColumnOf::Table(table)).collect::<Vec<_>>();
        let (own_left, own_right) = (is_own(left), is_own(right));
        let is_only = |own: &[bool]| !own.is_empty() && own.iter().all(|own| *own);
        let end = |own: &Expr, op: Comparison, value: &Expr| {
            let (order, offset) = without_offset(own);
            End { condition: condition.clone(), order: order.map_columns(&|column| column - self.tables[table].first), offset, op, value: value.clone() }
        };
        if is_only(&own_left) && !own_right.contains(&true) {
            return Some(end(left, *op, right));
        }
        (is_only(&own_right) && !own_left.contains(&true)).then(|| end(right, op.swapped(), left))
    }

    /// What follows for a table from conditions that compare it with others, going by what's known about these: with `a.time >= b.time`, no row of `b` matches that is later than all
    /// of `a`.
    pub(super) fn limits_by_others(&self, table: usize) -> Vec<Expr> {
        let is_about = |link: &&Link| if link.right == table { !link.kind.keeps_right() } else { link.left.contains(&table) && link.kind.needs_match() };
        let of_links = self.links.iter().filter(is_about).flat_map(|link| &link.rest);
        let has_all = self.tables[table].side.is_none() && !self.links.iter().any(|link| link.kind.keeps_right());
        let conditions = of_links.chain(self.others.iter().filter(|_| has_all));
        let mut known: BTreeMap<usize, Vec<Bounds>> = BTreeMap::new();
        let mut limit = |End { order, offset, op, value, .. }: End| {
            let tables = self.tables_of(&value);
            // Some files don't mention NaN in their statistics.
            if tables.is_empty() || order.ty.is_text() || [&order, &value].iter().any(|expr| !expr.find(|expr| matches!(expr.kind, ExprKind::FloatOrder(_))).is_empty()) {
                return None;
            }
            for table in tables {
                let JoinTable { facts, filter, .. } = &self.tables[table];
                known.entry(table).or_insert_with(|| Table::known(facts, filter.iter().cloned().reduce(Expr::and).as_ref()).0.bounds);
            }
            let bounds = value.bounds(&|column| {
                let table = self.owner(column);
                known[&table][column - self.tables[table].first]
            });
            let limit = if matches!(op, Comparison::Lt | Comparison::Le) { bounds.max } else { bounds.min };
            Some(Expr::compare(op, order.clone(), Expr::constant(limit.checked_sub(offset)?, order.ty)))
        };
        conditions.filter_map(|condition| self.end(condition, table)).filter_map(&mut limit).collect()
    }

    /// The first conditions about each end of a range in an order.
    fn ends(&self, conditions: &[Expr], table: usize, order: &Expr) -> [Option<End>; 2] {
        let find = |ops: [Comparison; 2]| conditions.iter().filter_map(|condition| self.end(condition, table)).find(|end| end.order == *order && ops.contains(&end.op));
        [find([Comparison::Gt, Comparison::Ge]), find([Comparison::Lt, Comparison::Le])]
    }

    /// The columns of all inputs, with what's known about those of stored tables.
    fn facts_of_pairs(&self, finished: &[Finished]) -> Facts {
        let mut facts = self.facts(true);
        for other in finished {
            for (number, bounds) in &other.columns {
                let column = &mut facts.columns[self.tables[other.stage.table].first + number];
                *column = Column::new(column.ty, Bounds { nullable: column.bounds.nullable, ..*bounds });
            }
        }
        facts
    }

    /// Conditions about rows of a table that is scanned, and of others that are stored. One of the latter is looked up.
    pub(super) fn pair_filter(&self, conditions: &[Expr], stored: usize, own: usize, table: &mut Table, finished: &[Finished]) -> Option<PairFilter> {
        let (range, covered) = self.range_filter(conditions, stored, own, table, finished).unzip();
        let others = conditions.iter().filter(|condition| !covered.iter().flatten().any(|covered| covered == *condition));
        let filter = others.cloned().reduce(Expr::and).map(|condition| {
            let facts = self.facts_of_pairs(finished);
            let scan = Table::new(&facts, Some(&condition)).scan();
            let sources = self.sources(&scan.columns, own, table, finished, &[]);
            RowFilter { scan, sources }
        });
        (range.is_some() || filter.is_some()).then_some(PairFilter { range, filter })
    }

    /// If a stored table is sorted, the part of its rows that can pass the conditions, and those that all of these do.
    fn range_filter(&self, conditions: &[Expr], stored: usize, own: usize, table: &mut Table, finished: &[Finished]) -> Option<(RangeFilter, Vec<Expr>)> {
        let Finished { order: Some(order), end: of_second, .. } = find(stored, finished) else { return None };
        let [from, to] = self.ends(conditions, stored, &order.by);
        if from.is_none() && to.is_none() {
            return None;
        }
        let second = of_second.as_ref().and_then(|end| {
            let [larger, smaller] = self.ends(conditions, stored, &end.by);
            Some((end, if end.is_smaller { smaller } else { larger }?))
        });
        let facts = self.facts_of_pairs(finished);
        let known: Vec<_> = facts.all_bounds();
        // `None` for something like the result of comparing two strings. Only filters can do that for pairs.
        let value = |end: &End| match order.numbers.as_ref().or_else(|| of_second.as_ref()?.numbers.as_ref()) {
            Some(numbers) if end.value.ty.is_text() => Expr::of_text(TextFunction::Number(numbers.clone()), end.value.clone()),
            _ => end.value.clone(),
        };
        let numbers = |ends: &[&End]| {
            let mut pairs = Table::new(&facts, None);
            let values: Vec<Expr> = ends.iter().copied().map(value).collect();
            let numbers = pairs.key_rows(&values.iter().collect::<Vec<_>>(), &known);
            (!pairs.columns.iter().any(|column| column.is_calculated(&pairs.columns))).then_some((numbers, pairs.columns))
        };
        let mut all: Vec<&End> = from.iter().chain(&to).collect();
        let with_second = second.as_ref().and_then(|(end, second)| Some((*end, second, numbers(&[&all[..], &[second]].concat())?)));
        let (second, (ends, columns)) = match with_second {
            Some((end, second, numbers)) => {
                all.push(second);
                (Some((end, second)), numbers)
            }
            None => (None, numbers(&all)?),
        };
        let sources = self.sources(&columns, own, table, finished, &[]);
        let range_end = |end: &End| RangeEnd { is_included: matches!(end.op, Comparison::Ge | Comparison::Le), offset: end.offset };
        let second = second.map(|(end, second)| SecondEnd {
            end: range_end(second),
            is_smaller: end.is_smaller,
            is_nullable: end.is_nullable,
            is_only_last: from.is_none() && to.as_ref().is_some_and(|start| never_overlap(start, second, end.distance)),
        });
        let covered = all.iter().map(|end| end.condition.clone()).collect();
        Some((RangeFilter { ends, sources, from: from.as_ref().map(range_end), to: to.as_ref().map(range_end), null: order.null, second }, covered))
    }

    /// Where a scan has the matches in other tables, and what's known about links. All of the scan's own lookups have to be there already.
    pub(super) fn matches(&self, table: &mut Table, stage: &Stage, finished: &[Finished]) -> (Vec<(usize, ColumnSource)>, Vec<(usize, ColumnSource)>) {
        let (mut matches, mut marks) = (vec![], vec![]);
        if stage.again {
            let first = self.tables[stage.table].facts.columns.len();
            let stored = &find(stage.table, finished).matches;
            for (number, other) in stored.iter().enumerate() {
                matches.push((*other, ColumnSource::Scan(table.column(&Expr::column(first + number, Type::Int32)))));
            }
            for (number, link) in self.marks_of(stage.table, finished).into_iter().enumerate().filter(|(_, link)| self.links[*link].kind == LinkKind::Mark) {
                marks.push((link, ColumnSource::Scan(table.column(&Expr::column(first + stored.len() + number, Type::Boolean)))));
            }
        }
        for (number, other) in stage.lookups.iter().enumerate() {
            match table.lookups[number].keeps {
                Keeps::Marked => marks.push((self.link_between(stage.table, *other).expect("there's a link between them"), ColumnSource::Lookup(number))),
                _ if self.is_copied_from(find(*other, finished)) => matches.push((*other, ColumnSource::Lookup(number))),
                _ => {}
            }
        }
        (matches, marks)
    }

    /// All outer joins of the query, for its last stage. And tables that are sorted, as far as conditions of inner joins are about them.
    /// Also returns those of the latter conditions that every copy passes because of that.
    pub(super) fn copied_links(&self, stage: &Stage, table: &mut Table, finished: &[Finished]) -> (Vec<CopiedLink>, Vec<Expr>) {
        let (last, mut copied, mut covered) = (stage.table, vec![], vec![]);
        for link in self.links.iter().filter(|link| link.kind.adds_all()) {
            let is_right_last = link.right == last;
            // Other tables on the left can have the same key, but only one of them is looked up.
            let stored = if is_right_last { *stage.lookups.iter().find(|table| link.left.contains(table)).expect("it ends with that") } else { link.right };
            copied.push(CopiedLink {
                table: stored,
                condition: self.pair_filter(&link.rest, stored, last, table, finished),
                keeps_all: !is_right_last || link.kind == LinkKind::Full,
                is_single: self.has_single_row(self.tables[link.right].side),
            });
        }
        // If the right side of such a link has several tables, each of them can be the one with several matches.
        for table in (0..self.tables.len()).filter(|table| *table != last && self.has_single_row(self.tables[*table].side)) {
            if !copied.iter().any(|link| link.table == table) {
                copied.push(CopiedLink { table, condition: None, keeps_all: false, is_single: true });
            }
        }
        // Rows of a table are copied after those of the one that looks it up, and of all others that its range depends on.
        let parents = finished.iter().filter(|finished| finished.stage.table != last).flat_map(|finished| finished.matches.iter().map(|table| (finished.stage.table, *table)));
        let mut before: Vec<(usize, usize)> = parents.collect();
        let others: Vec<&Expr> = self.others.iter().filter(|condition| !self.is_checked_before_the_end(condition, stage, finished)).collect();
        for stored in (0..self.tables.len()).filter(|stored| self.tables[*stored].side.is_none() && *stored != last) {
            if copied.iter().any(|link| link.table == stored) {
                continue;
            }
            let needs = |condition: &Expr| self.tables_of(condition).into_iter().filter(|table| ![stored, last].contains(table)).collect::<Vec<_>>();
            let possible = |condition: &&Expr| !needs(condition).into_iter().any(|other| is_before(&before, stored, other));
            let possible: Vec<Expr> = others.iter().copied().filter(possible).cloned().collect();
            if let Some((range, passed)) = self.range_filter(&possible, stored, last, table, finished) {
                before.extend(passed.iter().flat_map(needs).map(|other| (other, stored)));
                covered.extend(passed);
                copied.push(CopiedLink { table: stored, condition: Some(PairFilter { range: Some(range), filter: None }), keeps_all: false, is_single: false });
            }
        }
        (copied, covered)
    }

    /// Whether it's an error if a row has several matches on a side.
    fn has_single_row(&self, side: Option<usize>) -> bool {
        self.links_around(side).any(|link| self.links[link].kind == LinkKind::Single)
    }

    /// The stored table whose rows without a match have to be added after the last stage.
    pub(super) fn rest_of(&self, last: &Stage) -> Option<usize> {
        let is_added = |other: &usize| self.link_between(last.table, *other).is_some_and(|link| self.has_rest_of_rows(link, last.table));
        last.lookups.iter().copied().find(is_added)
    }

    /// Whether all rows of a stage are needed, also those without a key.
    pub(super) fn keeps_all(&self, stage: &Stage, finished: &[Finished]) -> bool {
        self.pending(stage, finished).any(|link| match self.links[link].kind {
            LinkKind::Semi => false,
            LinkKind::Best { keeps_left, keeps_right } => keeps_right && self.links[link].right == stage.table || keeps_left && self.links[link].left.contains(&stage.table),
            LinkKind::Full => self.links[link].right == stage.table || self.links[link].left.contains(&stage.table),
            _ => self.links[link].left.contains(&stage.table),
        })
    }

    /// The links that nothing has done yet, also not this stage.
    pub(super) fn pending(&self, stage: &Stage, finished: &[Finished]) -> impl Iterator<Item = usize> {
        let stages: Vec<&Stage> = finished.iter().map(|finished| &finished.stage).chain([stage]).collect();
        let is_done = move |link: &usize| {
            stages.iter().any(|stage| {
                let others = stage.lookups.iter().chain(&stage.marks);
                others.into_iter().any(|other| self.tables[*other].side != self.tables[stage.table].side && self.link_between(stage.table, *other) == Some(*link))
            })
        };
        let pending: Vec<usize> = (0..self.links.len()).filter(|link| !is_done(link)).collect();
        pending.into_iter()
    }
}
