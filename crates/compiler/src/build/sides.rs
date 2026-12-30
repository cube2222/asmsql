//! Pipelines for a query over the rows of several tables, one after the other, see [`Origin::Union`](crate::Origin::Union).
//!
//! Each table has its own scan, filters, and loops over its batches. Everything after that is only there once, so all tables have to make
//! rows and groups with the same layout. That's why the query has columns of its own, about which only that is known what's true for all
//! tables. In each table, they stand for something about its columns:
//!
//! ```text
//! SELECT k, sum(v) FROM (SELECT k, v FROM a UNION ALL SELECT x, y * 2 FROM b) GROUP BY k
//!
//! query: by column 7, sum(column 8)
//! a: column 7 = k, column 8 = v
//! b: column 7 = x, column 8 = y * 2
//! ```

use super::{Parts, Table, filter};
use crate::{Bounds, Column, Expr, ExprKind, Facts, Kind, Pipelines, Plan, Result, Side, Type, Hashing, plan::rows_of_all};

/// What the columns of a query are in one of its tables. Their numbers come after those of any table.
pub struct OfQuery<'a> {
    first: usize,
    columns: &'a [Expr],
    /// About the rows of all tables that pass the filter, by the number of the column.
    pub facts: Facts,
    /// Whether any of the tables has a filter, and whether one of these can fail.
    pub has_filter: bool,
    pub filter_can_fail: bool,
}

impl OfQuery<'_> {
    /// An expression of the query in terms of the columns that the table has.
    pub fn own(&self, expr: &Expr) -> Expr {
        in_side(self.first, self.columns, expr)
    }
}

fn in_side(first: usize, columns: &[Expr], expr: &Expr) -> Expr {
    expr.with_columns(&|number| columns[number - first].clone())
}

impl Pipelines {
    /// One for each table. They only differ in what they do with its batches, and for everything else, each of them can be used.
    pub fn over_sides(plan: &Plan, sides: &[Side], hashing: Hashing) -> Result<Vec<Pipelines>> {
        let first = sides.iter().map(|side| side.facts.columns.len()).max().expect("there are some tables");
        let plan = &plan.moved(first);
        let query = Parts::of(plan)?;
        let own_filter = |side: &Side, more: Option<&Expr>| {
            let of_query = query.filter.into_iter().chain(more).map(|filter| in_side(first, &side.columns, filter));
            side.filter.iter().cloned().chain(of_query).reduce(Expr::and)
        };
        let can_fail = |side: &Side| own_filter(side, None).is_some_and(|filter| filter.can_fail(&|number| side.facts.of(number)));
        let filter_can_fail = sides.iter().any(can_fail);
        let present = query.present(filter_can_fail);
        let mut tables: Vec<Table> = sides.iter().map(|side| Table::new(&side.facts, own_filter(side, present.as_ref()).as_ref())).collect();

        let Plan::Scan { facts: known, .. } = plan.source() else { unreachable!("it's about the rows of all tables") };
        let facts = facts(first, known, sides, &tables, query.filter);
        let has_filter = tables.iter().any(|table| !table.filter.is_empty());
        for (table, side) in tables.iter_mut().zip(sides) {
            table.of_query = Some(OfQuery { first, columns: &side.columns, facts: facts.clone(), has_filter, filter_can_fail });
        }
        let mut all = tables.into_iter().map(|table| Parts::of(plan)?.build(table, hashing, None, None)).collect::<Result<Vec<Pipelines>>>()?;
        share(&mut all);
        for (pipelines, side) in all.iter_mut().zip(sides) {
            // Row groups can only be compared if they have the key itself.
            pipelines.scan.best_first = pipelines.kind.best_first().and_then(|best| best.with_columns(|column| filter::column(&side.columns[column - first])));
        }
        Ok(all)
    }
}

/// What's true for the rows of all tables, whose columns have the types in `known`. They get the numbers from `first` on.
pub(super) fn facts(first: usize, known: &Facts, sides: &[Side], tables: &[Table], filter: Option<&Expr>) -> Facts {
    let of_column = |number: usize| {
        let known = sides.iter().zip(tables).filter(|(side, _)| side.facts.most_rows > 0).map(|(side, table)| {
            let value = side.columns[number].clone().ordered();
            let bounds = table.own_bounds(&value);
            (value, bounds)
        });
        let known: Vec<(Expr, Bounds)> = known.collect();
        // Those that are always null have no values.
        let values = known.iter().filter(|(value, _)| value.kind != ExprKind::Null).map(|(_, bounds)| *bounds);
        let all = values.reduce(|a, b| Bounds::new(a.min.min(b.min), a.max.max(b.max))).unwrap_or(Bounds::NULL);
        Bounds { nullable: known.iter().any(|(_, bounds)| bounds.nullable), ..all }
    };
    let own = known.columns.iter().enumerate().map(|(number, column)| Column { ty: column.ty, bounds: of_column(number) });
    // Nothing has the first numbers.
    let mut columns: Vec<Column> = std::iter::repeat_n(Column::any(Type::Int64, false), first).chain(own).collect();
    let filter = filter.map_or(vec![], |filter| filter::conjuncts(filter, &|number| columns[number].bounds).concat());
    let passing = filter::narrow(&filter, columns.iter().map(|column| column.bounds).collect());
    columns.iter_mut().zip(passing).for_each(|(column, bounds)| column.bounds = bounds);
    let (most_rows, estimated_rows) = rows_of_all(sides.iter().map(|side| &side.facts), usize::saturating_add);
    Facts { most_rows, estimated_rows, columns }
}

/// Makes sure that what's shared is right for all tables: if one of them can fail, then the query can.
fn share(all: &mut [Pipelines]) {
    let can_fail = all.iter().any(|pipelines| pipelines.kind.output().can_fail);
    let of_sorted = |pipelines: &Pipelines| if let Kind::Groups(grouped) = &pipelines.kind { grouped.sorted.iter().map(|sorted| sorted.output.can_fail).collect() } else { vec![] };
    let sorted: Vec<Vec<bool>> = all.iter().map(of_sorted).collect();
    let is_enough = |pipelines: &Pipelines| if let Kind::Groups(grouped) = &pipelines.kind { grouped.enough.is_some() } else { true };
    let are_enough = all.iter().all(is_enough);
    // If the values of one table can fail, all rows of the others count as well.
    let are_extremes = all.iter().all(|pipelines| matches!(&pipelines.kind, Kind::Totals(totals) if !totals.extremes.is_empty()));
    for pipelines in all {
        match &mut pipelines.kind {
            Kind::Rows(select) => select.output.can_fail = can_fail,
            Kind::Totals(totals) => {
                totals.output.can_fail = can_fail;
                if !are_extremes {
                    totals.extremes.clear();
                }
            }
            Kind::Groups(grouped) => {
                grouped.output.can_fail = can_fail;
                grouped.enough = grouped.enough.filter(|_| are_enough);
                grouped.sorted.iter_mut().enumerate().for_each(|(number, own)| own.output.can_fail = sorted.iter().any(|can_fail| can_fail[number]));
            }
        }
        pipelines.scan.can_end_early = pipelines.kind.can_end_early();
    }
}
