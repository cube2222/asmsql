//! What's special about joins that aren't inner ones: which rows a lookup keeps, what's known about the matches of rows that are stored,
//! and conditions about a row and its match. See [`Link`](crate::Link).

use super::Table;
use crate::{Column, ColumnSource, Comparison, Expr, ExprKind, Finished, Joins, Keeps, Link, LinkKind, PairFilter, RangeFilter, RowFilter, Schema, Stage, Type, joins::{ColumnOf, find}};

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

impl Joins {
    /// The tables that rows of a stage have been looked up in, also by earlier stages of the same table.
    pub(super) fn children(&self, stage: &Stage, finished: &[Finished]) -> Vec<usize> {
        let before = finished.iter().map(|finished| &finished.stage).filter(|other| other.table == stage.table && *other != stage);
        before.chain([stage]).flat_map(|stage| stage.lookups.iter().copied()).collect()
    }

    /// The links that something knows about whether a row of a stored table has a match. First what was stored with it, and then what
    /// others have marked since.
    pub(super) fn marks_of(&self, table: usize, finished: &[Finished]) -> Vec<usize> {
        let at = finished.iter().rposition(|finished| finished.stage.table == table && !finished.stage.keys.is_empty()).expect("it was stored before");
        let marking = finished[at + 1..].iter().map(|finished| &finished.stage).filter(|stage| stage.marks == Some(table));
        let marked = marking.map(|stage| self.link_between(stage.table, table).expect("there's a link between them"));
        finished[at].marks.iter().copied().chain(marked).collect()
    }

    /// Which rows of a stored table are left, given what has marked them.
    pub(super) fn conditions_of_marks(&self, table: usize, finished: &[Finished]) -> Vec<Expr> {
        let first = self.tables[table].schema.columns.len() + find(table, finished).matches.len();
        let condition = |(number, link): (usize, usize)| {
            let is_marked = Expr::column(first + number, Type::Boolean);
            match self.links[link].kind {
                LinkKind::Semi => Some(is_marked),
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
            None | Some((LinkKind::Semi, _)) => Keeps::Matched,
            // What's on the right only matters if it matches.
            Some((LinkKind::Left, true)) => Keeps::Matched,
            Some((LinkKind::Anti, _)) => Keeps::Unmatched,
            Some((LinkKind::Mark, _)) => Keeps::Marked,
            Some((LinkKind::Left | LinkKind::Full | LinkKind::Single, _)) => Keeps::All,
        };
        // Outer joins check the rest later, when the matches are copied.
        let condition = link.filter(|link| !link.kind.adds_right()).and_then(|link| self.pair_filter(&link.rest, other, own, table, finished));
        self.add_lookup(table, own, stored, keeps, condition);
    }

    /// The number by which it's worth sorting the rows of a stage that have the same key, because others are going to look for a range of
    /// it. If there are several, the one with the most conditions.
    pub(super) fn useful_order(&self, stage: &Stage, finished: &[Finished]) -> Option<Expr> {
        let mut conditions: Vec<&Expr> = vec![];
        let pending: Vec<&Link> = self.pending(stage, finished).map(|link| &self.links[link]).collect();
        // Rows without that number can't be found by their key. If they stay without a match, nothing else may look for them.
        let columns = &self.tables[stage.table].schema.columns;
        let is_never_null = |condition: &&Expr| self.end(condition, stage.table).is_some_and(|(order, ..)| !order.bounds(&|column| columns[column].bounds()).nullable);
        let others_on_side = self.tables.iter().filter(|table| table.side == self.tables[stage.table].side).count() - 1;
        let is_only_one = others_on_side + pending.iter().filter(|link| link.left.contains(&stage.table)).count() == 1;
        for link in &pending {
            if link.right == stage.table {
                conditions.extend(&link.rest);
            } else if link.left.contains(&stage.table) && link.keys == stage.keys {
                conditions.extend(link.rest.iter().filter(|condition| is_only_one || link.kind == LinkKind::Semi || is_never_null(condition)));
            }
        }
        if self.tables[stage.table].side.is_none() {
            conditions.extend(self.others.iter().filter(|condition| !self.is_checked(condition, stage, finished)));
        }
        let orders: Vec<Expr> = conditions.into_iter().filter_map(|condition| self.end(condition, stage.table)).map(|(order, ..)| order).collect();
        let count = |order: &Expr| orders.iter().filter(|other| *other == order).count();
        orders.iter().rev().max_by_key(|order| count(order)).cloned()
    }

    /// If a condition says that a number of a table is larger or smaller than something else, these two, and how they compare. The latter
    /// is for the columns of all inputs.
    fn end(&self, condition: &Expr, table: usize) -> Option<(Expr, Comparison, Expr)> {
        let ExprKind::Compare { op, left, right } = &condition.kind else { return None };
        if matches!(op, Comparison::Eq | Comparison::Ne) || left.ty == Type::Text || condition.is_fallible() || condition.has_concat() {
            return None;
        }
        let is_own = |expr: &Expr| expr.column_numbers().into_iter().map(|column| self.columns[column] == ColumnOf::Table(table)).collect::<Vec<_>>();
        let (own_left, own_right) = (is_own(left), is_own(right));
        let is_only = |own: &[bool]| !own.is_empty() && own.iter().all(|own| *own);
        let within = |expr: &Expr| expr.map_columns(&|column| column - self.tables[table].first);
        if is_only(&own_left) && !own_right.contains(&true) {
            return Some((within(left), *op, (**right).clone()));
        }
        (is_only(&own_right) && !own_left.contains(&true)).then(|| (within(right), op.swapped(), (**left).clone()))
    }

    /// The columns of all inputs, with what's known about those of stored tables.
    fn schema_of_pairs(&self, finished: &[Finished]) -> Schema {
        let mut schema = self.schema(true);
        for other in finished {
            for (number, bounds) in &other.columns {
                let column = &mut schema.columns[self.tables[other.stage.table].first + number];
                *column = Column { min: bounds.min, max: bounds.max, ..column.clone() };
            }
        }
        schema
    }

    /// Conditions about rows of a table that is scanned, and of others that are stored. One of the latter is looked up.
    pub(super) fn pair_filter(&self, conditions: &[Expr], stored: usize, own: usize, table: &mut Table, finished: &[Finished]) -> Option<PairFilter> {
        let (range, covered) = self.range_filter(conditions, stored, own, table, finished).unzip();
        let others = conditions.iter().filter(|condition| !covered.iter().flatten().any(|covered| covered == *condition));
        let filter = others.cloned().reduce(Expr::and).map(|condition| {
            let schema = self.schema_of_pairs(finished);
            let scan = Table::new(&schema, Some(&condition)).scan();
            let sources = self.sources(&scan.columns, own, table, finished, &[]);
            RowFilter { scan, sources }
        });
        (range.is_some() || filter.is_some()).then_some(PairFilter { range, filter })
    }

    /// If a stored table is sorted, the part of its rows that can pass the conditions, and those that all of these do.
    fn range_filter(&self, conditions: &[Expr], stored: usize, own: usize, table: &mut Table, finished: &[Finished]) -> Option<(RangeFilter, Vec<Expr>)> {
        let order = find(stored, finished).order.as_ref()?;
        let ends: Vec<(&Expr, Comparison, Expr)> = conditions.iter().filter_map(|condition| self.end(condition, stored).filter(|(of, ..)| of == order).map(|(_, op, end)| (condition, op, end))).collect();
        let from = ends.iter().find(|(_, op, _)| matches!(op, Comparison::Gt | Comparison::Ge));
        let to = ends.iter().find(|(_, op, _)| matches!(op, Comparison::Lt | Comparison::Le));
        let both: Vec<&(&Expr, Comparison, Expr)> = from.into_iter().chain(to).collect();
        if both.is_empty() {
            return None;
        }
        let schema = self.schema_of_pairs(finished);
        let known: Vec<_> = schema.columns.iter().map(|column| column.bounds()).collect();
        let mut pairs = Table::new(&schema, None);
        let ends = pairs.key_rows(&both.iter().map(|(_, _, end)| end).collect::<Vec<_>>(), &known);
        let sources = self.sources(&pairs.columns, own, table, finished, &[]);
        let is_included = |(_, op, _): &(&Expr, Comparison, Expr)| matches!(op, Comparison::Ge | Comparison::Le);
        let covered = both.iter().map(|(condition, ..)| (*condition).clone()).collect();
        Some((RangeFilter { ends, sources, from: from.map(is_included), to: to.map(is_included) }, covered))
    }

    /// Where a scan has the matches in other tables, and what's known about links. All of the scan's own lookups have to be there already.
    pub(super) fn matches(&self, table: &mut Table, stage: &Stage, finished: &[Finished]) -> (Vec<(usize, ColumnSource)>, Vec<(usize, ColumnSource)>) {
        let (mut matches, mut marks) = (vec![], vec![]);
        if stage.again {
            let first = self.tables[stage.table].schema.columns.len();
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
                _ if self.is_copied(*other) => matches.push((*other, ColumnSource::Lookup(number))),
                _ => {}
            }
        }
        (matches, marks)
    }

    /// All outer joins of the query, for its last stage. And tables that are sorted, as far as conditions of inner joins are about them.
    pub(super) fn copied_links(&self, stage: &Stage, table: &mut Table, finished: &[Finished]) -> Vec<CopiedLink> {
        let (last, mut copied) = (stage.table, vec![]);
        for link in self.links.iter().filter(|link| link.kind.adds_right()) {
            let is_right_last = link.right == last;
            let stored = if is_right_last { *link.left.iter().find(|left| finished.iter().any(|finished| finished.stage.table == **left)).expect("it's stored") } else { link.right };
            copied.push(CopiedLink {
                table: stored,
                condition: self.pair_filter(&link.rest, stored, last, table, finished),
                keeps_all: !is_right_last || link.kind == LinkKind::Full,
                is_single: link.kind == LinkKind::Single,
            });
        }
        let others: Vec<Expr> = self.others.iter().filter(|condition| !self.is_checked_before_the_end(condition, stage, finished)).cloned().collect();
        for stored in (0..self.tables.len()).filter(|stored| self.tables[*stored].side.is_none() && *stored != last) {
            // The conditions are checked again at the end.
            if !copied.iter().any(|link| link.table == stored)
                && let Some((range, _)) = self.range_filter(&others, stored, last, table, finished)
            {
                copied.push(CopiedLink { table: stored, condition: Some(PairFilter { range: Some(range), filter: None }), keeps_all: false, is_single: false });
            }
        }
        copied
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
