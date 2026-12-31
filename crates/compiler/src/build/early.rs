//! Groups the rows of the last table of a join before they are looked up in the others:
//!
//! ```text
//! SELECT p.name, sum(l.quantity) FROM lineitem AS l JOIN part AS p ON l.part = p.id GROUP BY p.name
//!
//! usual: every row of l  →  its part  →  the group for the name
//! early: every row of l  →  the group for the part  →  every group: its part  →  the group for the name
//! ```
//!
//! The first groups are by all columns that anything after them needs, so all of their rows would go the same way. If they are full, or at the end, they become
//! rows of a table, which goes through the same lookups. In place of the values that are added up, it has the numbers that groups keep. So a thread can
//! choose between both ways at any time, and the final groups look the same. Whether it's faster depends on how many rows share a group before there are
//! too many for the cache.

use super::{Parts, Table, groups::{self, EarlyGroups}};
use crate::{Bounds, ColumnSource, Expr, Facts, Finished, GroupTable, Grouping, Joins, LastStage, LinkKind, OverTable, Pipeline, Plan, Scan, Stage, Ways, optimizer::joins::{ByRow, ColumnOf, find, plan_over}};
use std::collections::BTreeSet;

#[derive(Debug)]
pub struct EarlyStage {
    /// Reads the table, with its own filters, and only with lookups that decide which rows are needed. It starts with all columns of the usual way, so a
    /// scan for this one is right for both.
    pub scan: Scan,
    /// The most groups that there can be, going by what's known about the keys.
    pub most_groups: usize,
    /// Adds the rows to groups.
    pub ways: Ways<OverTable>,
    pub grouping: Grouping,
    /// Makes rows of a table from the groups.
    pub rows: Pipeline,
    pub table: GroupTable<()>,
    /// The last stage over that table.
    pub last: LastStage,
}

/// If a smaller share of the rows has a match in a table, they are looked up there before they are grouped as well.
/// If half of 10 million rows had one, that took 0.8 to 0.9 times as long with 100,000 keys or more, and 1.1 to 1.2 times with only 1,000 of them or if they
/// were sorted.
const MANY_LEFT: f64 = 0.5;

/// With more columns than this, hardly any rows would share a group.
const MOST_KEYS: usize = 8;

impl Joins {
    /// The same as the last stage, which is `direct`, but with groups first. `None` if that's not possible.
    pub fn early_stage(&self, stage: &Stage, finished: &[Finished], by_row: Option<&ByRow>, direct: &LastStage) -> Option<EarlyStage> {
        let plan = by_row.map_or(&self.rest, |by_row| &by_row.groups);
        if stage.again || direct.once || direct.running.is_some() || direct.rest_of.is_some() || !matches!(plan.operators().first(), Some(Plan::Aggregate { .. })) {
            return None;
        }
        let own_facts = &self.tables[stage.table].facts;
        let mut rows = self.filtered(own_facts, stage.table, vec![]);
        if !direct.scan.columns.starts_with(&rows.columns) {
            return None;
        }
        rows.columns.clone_from(&direct.scan.columns);
        let columns = own_facts.columns.len();
        let is_own = |expr: &Expr| expr.column_numbers().iter().all(|column| self.columns[*column] == ColumnOf::Table(stage.table));
        let own = |expr: &Expr| expr.map_columns(&|column| column - self.tables[stage.table].first);

        // What has to be kept is up to the final groups, and to what's known about the joined rows.
        let most_rows = direct.most_rows.unwrap_or_else(|| self.most_rows(stage, finished));
        let mut usual = self.filtered(own_facts, stage.table, vec![]);
        self.add_lookups(&mut usual, stage, finished);
        let (_, covered) = self.copied_links(stage, &mut usual, finished);
        let conditions = self.left_for_the_end(stage, finished, &covered);
        let joined = self.joined_facts(stage, finished, &usual, most_rows, true);
        let parts_over = |facts: Facts| plan_over(plan, facts, conditions.iter().cloned());
        let states = {
            let plan = parts_over(joined.clone());
            let Plan::Scan { facts, .. } = plan.source() else { unreachable!("joined rows are a table") };
            let parts = Parts::of(&plan).ok()?;
            // That's so little work for each row that groups can't make it faster.
            if parts.is_total() {
                return None;
            }
            groups::needed_states(&parts.queries, &parts.table(facts).facts())?
        };
        // Rows without a match have groups of their own, which disappear. But nothing may fail because of them.
        let is_safe = |expr: &Expr| is_own(expr) && !own(expr).can_fail(&|number| rows.bounds[number]);
        if !states.iter().flat_map(|state| state.exprs()).all(is_safe) {
            return None;
        }
        let facts = Facts { most_rows, ..rows.facts() };

        // The table with the groups has the same columns, and then those with their states. So do the joined rows.
        let (of_joined, more) = groups::early_states(&states, joined.columns.len(), &own, &facts);
        let all = Facts { columns: facts.columns.iter().chain(&more).copied().collect(), ..facts };
        let plan = parts_over(Facts { columns: joined.columns.iter().chain(&more).copied().collect(), ..joined });
        let Plan::Scan { facts: joined_facts, .. } = plan.source() else { unreachable!("joined rows are a table") };
        let after = |stage: &Stage| -> Option<LastStage> {
            let mut table = Table::new(&all, None);
            self.add_lookups(&mut table, stage, finished);
            let (matches, marks) = self.matches(&mut table, stage, finished);
            let (links, _) = self.copied_links(stage, &mut table, finished);
            let parts = Parts::of(&plan).ok()?;
            let joined_table = parts.table(joined_facts);
            let pipelines = parts.build(joined_table, self.hashing, None, Some(&of_joined)).ok()?;
            let sources = self.sources(&pipelines.scan.columns, stage.table, &mut table, finished, &marks);
            let checked = self.joined_facts(stage, finished, &table, 1, false);
            self.go_across(&mut table, stage, finished, &checked, None);
            Some(LastStage { scan: table.scan(), pipelines, sources, matches, links, rest_of: None, running: None, once: false, most_rows: direct.most_rows })
        };
        // Some tables only say which rows are needed. They do that before the rows are grouped, so that the groups don't have to be by their keys as well.
        let last = after(&Stage { filters: vec![], ..stage.clone() })?;
        let only_filters = self.only_filters(stage, finished, &last);
        let left = |table: &&usize| !only_filters.contains(table);
        let last = if only_filters.is_empty() { last } else { after(&Stage { lookups: stage.lookups.iter().filter(left).copied().collect(), filters: vec![], ..stage.clone() })? };
        // If hardly any rows have a match in another one, it's also better to know that before.
        let is_possible = |table: usize| !self.is_after_others(stage.table, find(table, finished));
        let is_selective = |table: &&usize| only_filters.contains(table) || is_possible(**table) && self.needs_match(stage.table, **table) == Some(true) && self.share_with_match(stage, **table, finished) < MANY_LEFT;
        for table in stage.lookups.iter().filter(is_selective) {
            self.look_up(&mut rows, stage.table, *table, finished);
        }
        self.add_lookups(&mut rows, &Stage { lookups: vec![], ..stage.clone() }, finished);

        // Whatever it reads of the rows is what they are grouped by.
        let keys: Vec<usize> = last.scan.reads().into_iter().filter(|number| *number < columns).collect();
        if keys.is_empty() || keys.len() > MOST_KEYS || keys.iter().any(|key| facts.columns[*key].ty.is_text()) {
            return None;
        }
        let values = keys.iter().map(|key| facts.columns[*key].bounds).map(|Bounds { min, max, nullable }| usize::try_from(max as i128 - min as i128 + 1 + nullable as i128).unwrap_or(usize::MAX));
        let most_groups = values.fold(1, usize::saturating_mul);
        let EarlyGroups { ways, grouping, rows: of_rows, columns, width } = groups::early(&mut rows, &facts, &keys, &states, &own, columns, self.hashing.of_groups_before()).ok()?;
        // Rows without a match can be skipped in both ways.
        let Scan { conditions, text_conditions, about_texts, key_conditions, text_key_conditions, null_conditions, .. } = &direct.scan;
        let scan = Scan { conditions: conditions.clone(), text_conditions: text_conditions.clone(), about_texts: about_texts.clone(), key_conditions: key_conditions.clone(), null_conditions: null_conditions.clone(), text_key_conditions: text_key_conditions.clone(), ..rows.scan() };
        let mut plain = Table::new(&all, None);
        plain.columns.clone_from(&last.scan.columns);
        Some(EarlyStage { scan, most_groups, ways, grouping, rows: of_rows, table: GroupTable { scan: plain.scan(), columns, width, then: () }, last })
    }

    /// The tables that a stage looks up only to find out which of its rows are needed: nothing is needed of them, and no row has several matches there. `last` is
    /// what comes after that.
    fn only_filters(&self, stage: &Stage, finished: &[Finished], last: &LastStage) -> BTreeSet<usize> {
        let of_source = |source: &ColumnSource| match *source {
            ColumnSource::Stored { table, .. } | ColumnSource::Present(table) | ColumnSource::Row(table) | ColumnSource::Mark { table, .. } => Some(table),
            _ => None,
        };
        // Keys that a table isn't stored by are compared by this stage.
        let checks = self.checks(stage, finished);
        let late = stage.lookups.iter().map(|table| find(*table, finished)).filter(|stored| self.is_after_others(stage.table, stored));
        let keys: Vec<Expr> = late.flat_map(|stored| self.keys_to_look_up(stored, stage, finished)).collect();
        let conditions = self.others.iter().chain(&self.outer).chain(&checks).chain(&keys).chain(self.links.iter().filter(|link| link.kind.adds_all()).flat_map(|link| &link.rest));
        let mut needed: BTreeSet<usize> = last.sources.iter().filter_map(of_source).chain(conditions.flat_map(|condition| self.tables_of(condition))).collect();
        // Their rows are found by those of the tables that have looked them up, which come later.
        for table in finished {
            if table.matches.iter().any(|other| needed.contains(other) || find(*other, finished).most_matches > 1) {
                needed.insert(table.stage.table);
            }
        }
        let is_filter = |table: &usize| {
            if self.is_after_others(stage.table, find(*table, finished)) {
                return false;
            }
            let is_checked = matches!(self.needs_match(stage.table, *table), Some(true)) || !self.is_copied_from(find(*table, finished)) && self.link_between(stage.table, *table).is_some_and(|link| self.links[link].kind == LinkKind::Anti);
            is_checked && (!self.is_copied_from(find(*table, finished)) || !needed.contains(table) && find(*table, finished).most_matches <= 1)
        };
        stage.lookups.iter().copied().filter(is_filter).collect()
    }
}
