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

use super::{Parts, Table, facts::Facts, filter};
use crate::{Bounds, Expr, ExprKind, Kind, Pipelines, Plan, Result, Schema};

/// One of the tables.
#[derive(Clone, Debug)]
pub struct Side {
    pub schema: Schema,
    /// Which of its rows are read.
    pub filter: Option<Expr>,
    /// What the columns of the query are.
    pub columns: Vec<Expr>,
}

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
    pub fn over_sides(plan: &Plan, sides: &[Side], hash_mask: u32) -> Result<Vec<Pipelines>> {
        let first = sides.iter().map(|side| side.schema.columns.len()).max().expect("there are some tables");
        let plan = &plan.moved(first);
        let query = Parts::of(plan)?;
        let own_filter = |side: &Side, more: Option<&Expr>| {
            let of_query = query.filter.into_iter().chain(more).map(|filter| in_side(first, &side.columns, filter));
            side.filter.iter().cloned().chain(of_query).reduce(Expr::and)
        };
        let can_fail = |side: &Side| own_filter(side, None).is_some_and(|filter| filter.can_fail(&|number| side.schema.columns[number].bounds()));
        let filter_can_fail = sides.iter().any(can_fail);
        let present = query.present(filter_can_fail);
        let mut tables: Vec<Table> = sides.iter().map(|side| Table::new(&side.schema, own_filter(side, present.as_ref()).as_ref())).collect();

        let facts = facts(first, sides, &tables, query.filter);
        let has_filter = tables.iter().any(|table| !table.filter.is_empty());
        for (table, side) in tables.iter_mut().zip(sides) {
            table.of_query = Some(OfQuery { first, columns: &side.columns, facts: facts.clone(), has_filter, filter_can_fail });
        }
        let mut all = tables.into_iter().map(|table| Parts::of(plan)?.build(table, hash_mask, None)).collect::<Result<Vec<Pipelines>>>()?;
        share(&mut all);
        for (pipelines, side) in all.iter_mut().zip(sides) {
            // Row groups can only be compared if they have the key itself.
            pipelines.scan.best_first = pipelines.kind.best_first().and_then(|(mut key, needed)| {
                key.column = filter::column(&side.columns[key.column - first])?;
                Some((key, needed))
            });
        }
        Ok(all)
    }
}

/// What's true for the rows of all tables.
pub(super) fn facts(first: usize, sides: &[Side], tables: &[Table], filter: Option<&Expr>) -> Facts {
    let of_column = |number: usize| {
        let known = sides.iter().zip(tables).filter(|(side, _)| side.schema.most_rows > 0).map(|(side, table)| {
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
    // Nothing has the first numbers.
    let bounds: Vec<Bounds> = std::iter::repeat_n(Bounds::ANY, first).chain((0..sides[0].columns.len()).map(of_column)).collect();
    let filter = filter.map_or(vec![], |filter| filter::conjuncts(filter, &|number| bounds[number]).concat());
    let rows = |of: fn(&Schema) -> usize| sides.iter().map(|side| of(&side.schema)).fold(0, usize::saturating_add);
    Facts { bounds: filter::narrow(&filter, bounds), most_rows: rows(|schema| schema.most_rows), estimated_rows: rows(|schema| schema.estimated_rows) }
}

/// Makes sure that what's shared is right for all tables: if one of them can fail, then the query can.
fn share(all: &mut [Pipelines]) {
    let can_fail = all.iter().any(|pipelines| pipelines.kind.output().can_fail);
    let of_middles = |pipelines: &Pipelines| if let Kind::Groups(grouped) = &pipelines.kind { grouped.middles.iter().map(|middle| middle.select.output.can_fail).collect() } else { vec![] };
    let middles: Vec<Vec<bool>> = all.iter().map(of_middles).collect();
    let is_enough = |pipelines: &Pipelines| if let Kind::Groups(grouped) = &pipelines.kind { grouped.enough.is_some() } else { true };
    let are_enough = all.iter().all(is_enough);
    for pipelines in all {
        match &mut pipelines.kind {
            Kind::Rows(select) => select.output.can_fail = can_fail,
            Kind::Totals(totals) => totals.output.can_fail = can_fail,
            Kind::Groups(grouped) => {
                grouped.output.can_fail = can_fail;
                grouped.enough = grouped.enough.filter(|_| are_enough);
                grouped.middles.iter_mut().enumerate().for_each(|(number, middle)| middle.select.output.can_fail = middles.iter().any(|can_fail| can_fail[number]));
            }
        }
        pipelines.scan.can_end_early = pipelines.kind.can_end_early();
    }
}
