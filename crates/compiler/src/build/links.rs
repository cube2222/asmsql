//! What's special about joins that aren't inner ones: which rows a lookup keeps, what's known about the matches of rows that are stored,
//! and conditions about a row and its match. See [`Link`](crate::Link).

use super::Table;
use crate::{Column, ColumnSource, Expr, Finished, Joins, Keeps, LinkKind, PairFilter, Stage, Type, joins::find};

/// How the matches in a table are copied that an outer join adds, if it's not just all of them.
#[derive(Debug)]
pub struct CopiedLink {
    /// The table that is looked up. Usually, that's the one on the right.
    pub table: usize,
    /// What else a row and one with the same key have to pass, so that they match.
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
        let condition = link.filter(|link| !link.kind.adds_right()).and_then(|link| self.pair_filter(&link.rest, own, table, finished));
        self.add_lookup(table, own, stored, keeps, condition);
    }

    /// Conditions about rows of a table that is scanned, and of others that are stored.
    pub(super) fn pair_filter(&self, conditions: &[Expr], own: usize, table: &mut Table, finished: &[Finished]) -> Option<PairFilter> {
        let condition = conditions.iter().cloned().reduce(Expr::and)?;
        let mut schema = self.schema(true);
        for other in finished {
            for (number, bounds) in &other.columns {
                let column = &mut schema.columns[self.tables[other.stage.table].first + number];
                *column = Column { min: bounds.min, max: bounds.max, ..column.clone() };
            }
        }
        let scan = Table::new(&schema, Some(&condition)).scan();
        let sources = self.sources(&scan.columns, own, table, finished, &[]);
        Some(PairFilter { scan, sources })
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

    /// All outer joins of the query, for its last stage.
    pub(super) fn copied_links(&self, last: usize, table: &mut Table, finished: &[Finished]) -> Vec<CopiedLink> {
        let mut copied = vec![];
        for link in self.links.iter().filter(|link| link.kind.adds_right()) {
            let is_right_last = link.right == last;
            let stored = if is_right_last { *link.left.iter().find(|left| finished.iter().any(|finished| finished.stage.table == **left)).expect("it's stored") } else { link.right };
            copied.push(CopiedLink {
                table: stored,
                condition: self.pair_filter(&link.rest, last, table, finished),
                keeps_all: !is_right_last || link.kind == LinkKind::Full,
                is_single: link.kind == LinkKind::Single,
            });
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
