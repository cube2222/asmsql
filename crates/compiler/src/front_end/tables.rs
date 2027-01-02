//! The tables in `FROM`, and how columns are found by their names.
//!
//! Subqueries that only choose, calculate and filter rows become a part of the query around them. Their columns are then
//! expressions over the tables, which go wherever the names are used:
//!
//! ```text
//! SELECT a, sum(b) FROM (SELECT x AS a, y * 2 AS b FROM t WHERE z > 5) WHERE b < 10 GROUP BY a
//! SELECT x, sum(y * 2) FROM t WHERE z > 5 AND y * 2 < 10 GROUP BY x
//! ```
//!
//! So nothing after the front end knows about them. What isn't used is never calculated, and can't fail. All others become a query
//! of their own, whose result is a table for the query around it.

use super::{
    Body, Columns, Output, conjuncts, has_subquery,
    expression::{NoColumns, Results, Scope, aliased, is_aggregate, is_grouping, passes},
    kept_order,
    lambda::Items,
    level::Level,
    numbers::{Unnests, values_of},
    outside::{self, is_name, names, seen_from_outside},
    positional, random,
    recursion::{self, Named, NamedRows, RoundOf},
    star::{Listed, Star},
    subqueries::{self, Around, Context, EarlyFilter, FromValues, Further, Outer, Part, Values},
    structs, types, unnest::{self, Repeated, Unnest}, unsupported, walk::{walk, walk_mut},
    as_of, values::Rows,
};
use crate::{Added, BestMatch, Column, Comparison, Constants, Error, Expr, ExprKind, Facts, JoinInput, JoinKind, JoinTree, Origin, Plan, Result, Schema, Type, plan::{Copied, Kept, Numbering, conditions_of}};
use sqlparser::ast::{self, Ident, JoinConstraint, JoinOperator, ObjectNamePart, SetExpr, TableFactor, Visitor, VisitorMut};
use std::{
    collections::{BTreeMap, BTreeSet},
    ops::{ControlFlow, Range},
    rc::Rc,
    sync::Arc,
};

/// A subquery that uses the tables before it, and these tables, whose rows can have been stored for it.
struct Lateral {
    left: Tables,
    right: Tables,
    /// What has to be true for two rows to match.
    on: Option<Expr>,
    /// If only the best match counts, which one that is.
    best: Option<BestMatch>,
}

impl Lateral {
    /// The rows of the left side with their matches. If only the best one counts, the others can stay without one.
    fn joined(self, keeps_left: bool, inputs: &mut Inputs) -> Tables {
        let Lateral { left, mut right, on, best } = self;
        let Some(best) = best else { return left.with(right).filtered(on) };
        if keeps_left {
            right.can_be_missing(inputs);
        }
        let kind = JoinKind::Best(Box::new(BestMatch { keeps_left, ..best }));
        let tree = JoinTree::Other { kind, left: Box::new(left.tree.clone()), right: Box::new(right.tree.clone()), on };
        Tables { tree, ..left.with(right) }
    }
}

/// What `FROM` says, before anything is known about the tables.
pub struct FromClause<'a> {
    /// What's separated by commas.
    parts: Vec<Joined<'a>>,
    /// See [`Body::last_rounds`]. Names can lead to the same subquery in many ways, so nobody should go through all of them.
    last_rounds: Vec<RoundOf<'a>>,
}

/// A table with others that are joined with it, one after the other.
struct Joined<'a> {
    parsed: &'a ast::TableWithJoins,
    first: Source<'a>,
    joins: Vec<Join<'a>>,
}

struct Join<'a> {
    /// `None` for inner ones.
    kind: Option<JoinKind>,
    /// Whether that's about the table on the right, as in `RIGHT JOIN`.
    is_swapped: bool,
    table: Source<'a>,
    condition: &'a JoinConstraint,
    as_of: Option<AsOf<'a>>,
}

/// What's special about an `ASOF JOIN`. Its kind can still be [`JoinKind::Semi`] or [`JoinKind::Anti`], because it makes no difference then which match is the best one.
struct AsOf<'a> {
    match_condition: Option<&'a ast::Expr>,
}

/// A table, a subquery, or other joins in brackets.
struct Source<'a> {
    of: SourceKind<'a>,
    name: TableName,
    /// Other names for its first columns.
    columns: Vec<String>,
}

enum SourceKind<'a> {
    Table(&'a str),
    Subquery {
        query: &'a ast::Query,
        body: Rc<Body<'a>>,
        /// What it's called in the statement.
        label: Option<&'a str>,
        /// Whether it's one from `WITH`.
        is_named: bool,
        /// See [`Named::further`].
        further: usize,
    },
    /// Within a recursion.
    LastRound(RoundOf<'a>),
    Rows(Rows<'a>),
    Unnest(Unnest<'a>),
    Joined(Box<Joined<'a>>),
}

impl<'a> FromClause<'a> {
    /// `named` are the subqueries that can be used by their names.
    pub fn new(from: &'a [ast::TableWithJoins], named: &[Named<'a>]) -> Result<Self> {
        let parts = from.iter().map(|part| Joined::new(part, named)).collect::<Result<Vec<Joined>>>()?;
        let mut last_rounds: Vec<RoundOf> = vec![];
        for round in parts.iter().flat_map(Joined::last_rounds) {
            if last_rounds.iter().all(|other| other.id() != round.id()) {
                last_rounds.push(round);
            }
        }
        Ok(FromClause { parts, last_rounds })
    }

    /// Adds the tables to the inputs. `before` are others that these are combined with.
    pub fn resolve(&self, before: Option<Tables>, inputs: &mut Inputs, around: Around) -> Result<Tables> {
        let mut all = before;
        let is_inner = self.parts.iter().all(|part| part.is_inner());
        for part in &self.parts {
            all = Some(part.resolve(all, inputs, around, is_inner)?);
        }
        // Without any, there's a single row without columns.
        Ok(all.unwrap_or(Tables::unnamed(inner([], None))))
    }

    /// Its table, if there's only one.
    fn only_source(&self) -> Option<&Source<'a>> {
        if let [Joined { first, joins, .. }] = &self.parts[..] && joins.is_empty() { Some(first) } else { None }
    }

    /// If its only table has the values of a single list of the query around it, that list, and the table. Its columns stand for a value and its place.
    pub fn values_of_list(&self, around: Around) -> Result<Option<(Items, Tables)>> {
        let Some(source @ Source { of: SourceKind::Unnest(unnest), .. }) = self.only_source() else { return Ok(None) };
        let Repeated { added: Added::Lists, lists, .. } = unnest.repeated(&mut NoColumns(around))? else { return Ok(None) };
        let [list] = &lists[..] else { return Ok(None) };
        if !unnest::depends_on_rows(list) {
            return Ok(None);
        }
        let items = Items::of(list.clone());
        let columns = [items.value()].into_iter().chain(unnest.has_place.then(|| items.place())).collect();
        let table = source.named(columns_with(source.names_of(unnest), columns), JoinTree::default())?;
        Ok(Some((items, table)))
    }

    /// Whether one of its tables has this name.
    pub fn has_table(&self, name: &str) -> bool {
        self.parts.iter().any(|part| part.has_table(name))
    }

    /// Whether it reads several tables. Those of subqueries with a name count as one, because they have a query of their own.
    pub fn has_joins(&self) -> bool {
        let of = |source: &Source| match &source.of {
            SourceKind::Joined(_) => true,
            SourceKind::Subquery { body, is_named: false, .. } => body.about_rows().is_some_and(|clauses| clauses.has_joins()),
            _ => false,
        };
        self.parts.len() > 1 || self.parts.iter().any(|part| !part.joins.is_empty() || of(&part.first))
    }

    /// Whether all it has are the values of lists.
    pub fn has_only_lists(&self) -> bool {
        self.parts.iter().all(|part| part.joins.is_empty() && matches!(part.first.of, SourceKind::Unnest(_)))
    }

    /// See [`Body::last_rounds`].
    pub fn last_rounds(&self) -> &[RoundOf<'a>] {
        &self.last_rounds
    }

    /// Whether nothing in it keeps rows without a match.
    pub fn is_inner(&self) -> bool {
        self.parts.iter().all(|part| part.is_inner())
    }

    /// Whether a subquery in there uses the tables before it, and also some of these names from outside.
    fn uses_tables_and(&self, outside: &[ast::Expr], context: &Context) -> bool {
        self.parts.iter().any(|part| part.uses_tables_and(outside, context))
    }
}

impl<'a> Joined<'a> {
    fn new(parsed: &'a ast::TableWithJoins, named: &[Named<'a>]) -> Result<Self> {
        let ast::TableWithJoins { relation, joins } = parsed;
        let joins = joins.iter().map(|join| Join::new(join, named)).collect::<Result<_>>()?;
        let joined = Joined { parsed, first: Source::new(relation, named)?, joins };
        for (number, join) in joined.joins.iter().enumerate() {
            let right = join.table.last_rounds();
            let left = || joined.first.last_rounds().into_iter().chain(joined.joins[..number].iter().flat_map(|join| join.table.last_rounds()));
            // The side where no row can come from alone.
            let inner: Vec<RoundOf> = match join.kind {
                None => vec![],
                _ if join.keeps_right() => left().chain(right).collect(),
                _ if join.is_swapped => left().collect(),
                _ => right,
            };
            if let Some(round) = inner.first() {
                return round.unsupported(if join.as_of.is_some() { "an `ASOF JOIN` that looks for a match in" } else { "an outer join that also keeps rows without a match in" });
            }
        }
        Ok(joined)
    }

    fn last_rounds(&self) -> impl Iterator<Item = RoundOf<'a>> {
        self.first.last_rounds().into_iter().chain(self.joins.iter().flat_map(|join| join.table.last_rounds()))
    }

    fn has_table(&self, name: &str) -> bool {
        let is_it = |source: &Source| source.name.is(name) || matches!(&source.of, SourceKind::Joined(joined) if joined.has_table(name));
        is_it(&self.first) || self.joins.iter().any(|join| is_it(&join.table))
    }

    fn is_inner(&self) -> bool {
        let of = |source: &Source| if let SourceKind::Joined(joined) = &source.of { joined.is_inner() } else { true };
        of(&self.first) && self.joins.iter().all(|join| join.kind.is_none() && of(&join.table))
    }

    fn uses_tables_and(&self, outside: &[ast::Expr], context: &Context) -> bool {
        let of = |source: &Source| match &source.of {
            SourceKind::Subquery { query, is_named: false, .. } => context.is_about_both(query, outside),
            SourceKind::Joined(joined) => joined.uses_tables_and(outside, context),
            _ => false,
        };
        of(&self.first) || self.joins.iter().any(|join| of(&join.table))
    }

    /// `before` are those before it in `FROM`, which are combined with these. `is_inner` says whether all joins in `FROM` are.
    fn resolve(&self, before: Option<Tables>, inputs: &mut Inputs, around: Around, is_inner: bool) -> Result<Tables> {
        self.resolve_first(self.joins.len(), before, inputs, around, is_inner)
    }

    /// The same for just the first ones of the joins.
    fn resolve_first(&self, count: usize, mut before: Option<Tables>, inputs: &mut Inputs, around: Around, is_inner: bool) -> Result<Tables> {
        // The rows that such a join keeps from its right side are combined with each row of the tables before these. So those can't be on its left side.
        let last_right = self.joins[..count].iter().rposition(|join| join.is_swapped || join.keeps_right());
        let mut all = match (last_right, &before) {
            (Some(number), _) => self.on_their_own(number, inputs, around, is_inner).map_err(|error| match error {
                Error::UnknownColumn(_) if before.is_some() => Error::Unsupported("`RIGHT JOIN` or `FULL JOIN` after something that uses the tables before it".into()),
                error => error,
            })?,
            (None, Some(left)) if let Some(lateral) = self.first.calculated(left, false, inputs, around)? => {
                before = None;
                lateral.joined(false, inputs)
            }
            (None, Some(left)) if let Some(lateral) = self.first.lateral(left, &[], inputs, around, [is_inner, true])? => {
                before = None;
                lateral.joined(false, inputs)
            }
            _ => self.first.resolve(inputs, around, is_inner)?,
        };
        if last_right.is_none()
            && !all.open.is_empty()
            && let Some(first) = before.take_if(|before| before.has_values(around))
        {
            all = first.with(all).closed();
        }
        for join in &self.joins[last_right.unwrap_or(0)..count] {
            all = join.with_tables(&mut before, all, inputs, around, is_inner)?;
        }
        Ok(match before {
            Some(before) => before.with(all),
            None => all,
        })
    }

    /// The first ones of the joins as the left side of one that keeps the rows of its right side. If this is in a subquery, and they use the values of the outer rows, they
    /// get them as a table of their own:
    ///
    /// ```text
    /// (SELECT count(*) FROM b JOIN c ON b.k = c.k AND a.x > 5 RIGHT JOIN d ON d.k = c.k)
    /// (d, values AS v) LEFT JOIN (values AS w, b JOIN c ON b.k = c.k AND w.x > 5) ON d.k = c.k AND v.x = w.x
    /// ```
    fn on_their_own(&self, count: usize, inputs: &mut Inputs, around: Around, is_inner: bool) -> Result<Tables> {
        let around = Around { filters: &[], ..around };
        match around.outer {
            Some(outer) if outer.values().is_some_and(|(values, _)| self.uses_any(count, &values.names)) => {
                with_own_values(outer, inputs, around, |_, copy, inputs, around| self.resolve_first(count, Some(copy), inputs, around, is_inner))
            }
            _ => self.resolve_first(count, None, inputs, around, is_inner),
        }
    }

    /// Whether the first ones of the joins could use any of these names from outside. If a column of their own has the same name, that only takes more time.
    fn uses_any(&self, count: usize, names: &[(ast::Expr, Expr)]) -> bool {
        let ast::TableWithJoins { relation, joins } = self.parsed;
        uses_any(relation, names) || joins[..count].iter().any(|join| uses_any(join, names))
    }
}

fn uses_any(part: &impl ast::Visit, names: &[(ast::Expr, Expr)]) -> bool {
    struct Uses<'n>(&'n [(ast::Expr, Expr)]);
    impl Visitor for Uses<'_> {
        type Break = ();

        fn pre_visit_expr(&mut self, expr: &ast::Expr) -> ControlFlow<()> {
            let is_it = |name: &ast::Expr| name == expr || seen_from_outside(expr) == *name;
            if self.0.iter().any(|(name, _)| is_it(name)) { ControlFlow::Break(()) } else { ControlFlow::Continue(()) }
        }
    }
    walk(part, &mut Uses(names)).is_break()
}

/// Resolves tables together with a copy of the outer values, which is one of them. The result is joined with these values later.
fn with_own_values(outer: &dyn Outer, inputs: &mut Inputs, around: Around, resolve: impl FnOnce(&OwnValues, Tables, &mut Inputs, Around) -> Result<Tables>) -> Result<Tables> {
    let (values, columns) = outer.values().expect("there's a table");
    let (copy, tree) = inputs.add_table(Origin::Query(values.query), values.schema());
    let JoinTree::Table(table) = tree else { unreachable!("it's one table") };
    let own = FromValues { values, columns: copy.supported.into_iter().map(|column| column.expr).collect(), table };
    let copied = OwnValues { outer, columns, own };
    let tables = resolve(&copied, Tables::unnamed(tree), inputs, Around { outer: Some(&copied), ..around })?.closed();
    let open = columns.iter().zip(copied.own.keys()).enumerate().map(|(number, (column, copy))| values.is_same(number, column.clone(), copy.clone()));
    Ok(Tables { open: open.collect(), ..tables })
}

/// The outer values for tables that have a copy of them.
struct OwnValues<'a> {
    outer: &'a dyn Outer,
    /// The columns that others use.
    columns: &'a [Expr],
    own: FromValues<'a>,
}

impl OwnValues<'_> {
    /// The same expression about the copy.
    fn exchanged(&self, expr: &Expr) -> Expr {
        exchanged(expr, self.columns, &self.own.columns)
    }

    /// Whatever these tables need of the outer values comes from the copy then.
    fn exchange(&self, tables: &mut Tables) {
        tables.open.iter_mut().for_each(|expr| *expr = self.exchanged(expr));
        tables.exprs_mut().for_each(|expr| *expr = self.exchanged(expr));
    }

    /// Tables with the copy as one of them.
    fn joined(&self, copy: Tables, mut tables: Tables) -> Tables {
        self.exchange(&mut tables);
        copy.with(tables).closed()
    }
}

impl Outer for OwnValues<'_> {
    fn column(&self, name: &ast::Expr) -> Result<Expr> {
        Ok(self.exchanged(&self.outer.column(name)?))
    }

    fn start(&self, part: Part) {
        self.outer.start(part);
    }

    fn nest(&self, starts: bool) {
        self.outer.nest(starts);
    }

    fn table(&self) -> Option<usize> {
        self.own.table()
    }

    fn values(&self) -> Option<(&Values, &[Expr])> {
        self.own.values()
    }

    fn some_values(&self, context: &Context, names: Vec<(ast::Expr, Expr)>, unnests: Unnests, inputs: &mut Inputs) -> (Values, Vec<Expr>, Option<(JoinTree, Vec<Expr>)>) {
        self.own.some_values(context, names, unnests, inputs)
    }
}

impl<'a> Join<'a> {
    fn new(join: &'a ast::Join, named: &[Named<'a>]) -> Result<Self> {
        let (kind, is_swapped, condition) = match &join.join_operator {
            JoinOperator::Join(on) | JoinOperator::Inner(on) | JoinOperator::CrossJoin(on) => (None, false, on),
            JoinOperator::Left(on) | JoinOperator::LeftOuter(on) => (Some(JoinKind::Left), false, on),
            JoinOperator::Right(on) | JoinOperator::RightOuter(on) => (Some(JoinKind::Left), true, on),
            JoinOperator::FullOuter(on) => (Some(JoinKind::Full), false, on),
            JoinOperator::Semi(on) | JoinOperator::LeftSemi(on) => (Some(JoinKind::Semi), false, on),
            JoinOperator::RightSemi(on) => (Some(JoinKind::Semi), true, on),
            JoinOperator::Anti(on) | JoinOperator::LeftAnti(on) => (Some(JoinKind::Anti), false, on),
            JoinOperator::RightAnti(on) => (Some(JoinKind::Anti), true, on),
            JoinOperator::AsOf { constraint, .. } => (Some(as_of::kind(true, false)), false, constraint),
            _ => return unsupported(join),
        };
        // Before anything else, this stands for `ASOF`.
        let (kind, is_swapped, as_of) = match (&join.join_operator, kind) {
            (JoinOperator::AsOf { match_condition, .. }, kind) => (kind, false, Some(AsOf { match_condition: Some(match_condition) })),
            (_, kind) if !join.global => (kind, is_swapped, None),
            (_, Some(JoinKind::Semi | JoinKind::Anti)) if is_swapped => return unsupported("`ASOF RIGHT SEMI JOIN` and `ASOF RIGHT ANTI JOIN`"),
            (_, kind @ Some(JoinKind::Semi | JoinKind::Anti)) => (kind, false, Some(AsOf { match_condition: None })),
            (_, kind) => {
                let is_full = kind == Some(JoinKind::Full);
                let kind = as_of::kind(is_full || kind.is_some() && !is_swapped, is_full || is_swapped);
                (Some(kind), false, Some(AsOf { match_condition: None }))
            }
        };
        let is_known = match condition {
            JoinConstraint::Natural if as_of.is_some() => false,
            JoinConstraint::On(_) | JoinConstraint::Using(_) | JoinConstraint::Natural => true,
            JoinConstraint::None => kind.is_none() || as_of.as_ref().is_some_and(|as_of| as_of.match_condition.is_some()),
            JoinConstraint::UsingAlias(..) => false,
        };
        if !is_known {
            return if as_of.is_some() { unsupported("an `ASOF JOIN` without a condition") } else { unsupported(join) };
        }
        Ok(Join { kind, is_swapped, table: Source::new(&join.relation, named)?, condition, as_of })
    }

    /// Whether rows of both sides stay without a match, or those of the right side of an `ASOF JOIN`.
    fn keeps_right(&self) -> bool {
        self.kind.as_ref().is_some_and(JoinKind::keeps_right)
    }

    /// Whether all rows of the left side stay, and all pairs are matches.
    fn keeps_rows(&self) -> bool {
        self.kind == Some(JoinKind::Left) && !self.is_swapped && matches!(self.condition, JoinConstraint::On(on) if on.to_string() == "true")
    }

    /// Joins its table with those before it. `before` are the ones before these in `FROM`, which it can take as well.
    fn with_tables(&self, before: &mut Option<Tables>, all: Tables, inputs: &mut Inputs, around: Around, is_inner: bool) -> Result<Tables> {
        let left = before.iter().cloned().chain([all.clone()]).reduce(Tables::with).expect("there's at least one");
        if self.keeps_rows() {
            let found = match self.table.unnested(&left, true, inputs, around)? {
                Some(found) => Some(found),
                None => self.table.calculated(&left, true, inputs, around)?,
            };
            if let Some(Lateral { left, right, .. }) = found {
                *before = None;
                return Ok(left.with(right));
            }
        }
        if self.kind.is_none() && let Some(Lateral { left, right, on, .. }) = self.table.calculated(&left, false, inputs, around)? {
            *before = None;
            return self.resolve(before, left, right, on, inputs, around);
        }
        // The rows of an inner join have to pass its own condition as well.
        let filters = if let (None, JoinConstraint::On(on)) = (&self.kind, self.condition) { conjuncts(on) } else { vec![] };
        let has_own_filter = matches!(self.condition, JoinConstraint::On(on) if self.kind.is_none() && subqueries::within(on).is_empty());
        let can_be_best = self.keeps_rows() || has_own_filter || self.kind.is_none() && matches!(self.condition, JoinConstraint::None);
        match self.table.lateral(&left, &filters, inputs, around, [is_inner, can_be_best])? {
            Some(_) if self.is_swapped || self.keeps_right() => unsupported("`RIGHT JOIN` or `FULL JOIN` with a subquery that uses the tables before it"),
            Some(_) if self.kind.is_some() && matches!(self.table.of, SourceKind::Unnest(_)) => unsupported("outer joins with `unnest` of the tables before it, unless the condition is `true`"),
            Some(lateral @ Lateral { best: Some(_), .. }) => {
                *before = None;
                let all = lateral.joined(self.keeps_rows(), inputs);
                // Its own condition is about the row that was found.
                let on = if let (true, JoinConstraint::On(on)) = (has_own_filter, self.condition) { Some(passes(on, &mut all.scope(around))?) } else { None };
                Ok(all.filtered(on))
            }
            Some(Lateral { left, right, on, .. }) => {
                *before = None;
                self.resolve(before, left, right, on, inputs, around)
            }
            None => {
                let right = self.table.resolve(inputs, around, is_inner)?;
                self.resolve(before, all, right, None, inputs, around)
            }
        }
    }

    /// Whether a subquery in the condition uses values of the outer rows that none of these tables have. That's possible in a subquery in `FROM`.
    fn misses_values(&self, outer: &dyn Outer, tables: [Option<&Tables>; 3], around: Around) -> bool {
        let (Some(table), Some((values, _)), JoinConstraint::On(condition)) = (outer.table(), outer.values(), self.condition) else { return false };
        let is_there = tables.into_iter().flatten().any(|tables| tables.tree.tables().contains(&table));
        !is_there && !self.keeps_right() && !around.context.is_looking() && subqueries::within(condition).iter().any(|subquery| uses_any(subquery, &values.names))
    }

    /// `links` is a condition that comes in addition to the join's own.
    fn resolve(&self, before: &mut Option<Tables>, mut left: Tables, mut right: Tables, links: Option<Expr>, inputs: &mut Inputs, around: Around) -> Result<Tables> {
        if let Some(outer) = around.outer.filter(|outer| self.misses_values(*outer, [before.as_ref(), Some(&left), Some(&right)], around)) {
            return with_own_values(outer, inputs, around, |copied, copy, inputs, around| {
                let (side, other) = if self.is_swapped { (&mut right, &mut left) } else { (&mut left, &mut right) };
                copied.exchange(other);
                *side = copied.joined(copy, before.take().into_iter().chain([side.clone()]).reduce(Tables::with).expect("there's at least one"));
                let links = links.map(|links| copied.exchanged(&links));
                self.resolve(&mut None, left, right, links, inputs, around)
            });
        }
        if self.kind.is_some() {
            for side in [&mut left, &mut right] {
                side.with_input(inputs);
            }
        }
        if let JoinConstraint::On(condition) = self.condition
            && self.keeps_right()
            && !around.context.is_looking()
            && self.has_subquery_about_both(condition, [&left, &right], around)?
        {
            if self.as_of.is_some() {
                return unsupported("a subquery about both sides of an `ASOF JOIN` that keeps the rows of the right side");
            }
            return self.full_with_subqueries(condition, [left, right], inputs, around);
        }
        // The pairs of columns that `USING` merges.
        let mut merged: Vec<[(usize, usize); 2]> = vec![];
        let mut on = None;
        match self.condition {
            JoinConstraint::On(condition) if !around.context.is_looking() && !subqueries::within(condition).is_empty() => {
                on = self.on_with_subqueries(condition, before, [&mut left, &mut right], inputs, around)?;
            }
            JoinConstraint::On(condition) => {
                let resolve = |left: &Tables, right: &Tables| passes(condition, &mut left.clone().with(right.clone()).scope(around));
                on = Some(match resolve(&left, &right) {
                    // It's also possible to use the tables before that, as in DuckDB. This makes no difference for the rows, unless
                    // all of the right side stay.
                    Err(Error::UnknownColumn(_)) if before.is_some() && !self.is_swapped && !self.keeps_right() => {
                        left = before.take().expect("it was there just now").with(left);
                        resolve(&left, &right)?
                    }
                    condition => condition?,
                });
            }
            JoinConstraint::Using(columns) => {
                for column in columns {
                    let [ObjectNamePart::Identifier(name)] = &column.0[..] else { return unsupported(column) };
                    let pair = [left.find(name, around)?, right.find(name, around)?];
                    // The same name can come twice.
                    if !merged.contains(&pair) {
                        merged.push(pair);
                    }
                }
            }
            JoinConstraint::Natural => {
                let names: Vec<Ident> = right.scope(around).all(&Star::default())?.supported.into_iter().map(|column| Ident::new(column.name)).collect();
                for name in names {
                    let known = left.find(&name, around);
                    if !matches!(known, Err(Error::UnknownColumn(_))) {
                        merged.push([known?, right.find(&name, around)?]);
                    }
                }
                if merged.is_empty() {
                    return unsupported("`NATURAL JOIN` of tables without a column that has the same name in both");
                }
            }
            _ => {}
        }
        // The last one is the inequality.
        let last = if let Some(AsOf { match_condition: None }) = self.as_of { merged.last() } else { None };
        let mut of_last = None;
        for pair @ [of_left, of_right] in &merged {
            let op = if Some(pair) == last { Comparison::Ge } else { Comparison::Eq };
            let condition = types::compare(op, left.shown(*of_left), right.shown(*of_right))?;
            of_last = (Some(pair) == last).then(|| condition.clone());
            on = Some(on.map_or(condition.clone(), |on| types::and(on, condition)));
        }
        if let Some(AsOf { match_condition: Some(condition) }) = self.as_of {
            on = on.into_iter().chain([passes(condition, &mut left.clone().with(right.clone()).scope(around))?]).reduce(types::and);
        }
        on = on.into_iter().chain(links).reduce(types::and);
        let open;
        (on, open) = self.with_values(before, [&mut left, &mut right], on, inputs, around)?;
        let mut kind = self.kind.clone();
        let is_never_true = on.iter().flat_map(Expr::conjuncts).any(|condition| matches!(condition.kind, ExprKind::Null | ExprKind::Constant(0)));
        // While it's only looked at, nothing is known about values from outside.
        if self.as_of.is_some() && !around.context.is_looking() && is_never_true && !self.keeps_right() {
            // Without any match, there's no best one either. A value from a subquery can turn out to be null, for example.
            kind = kind.filter(JoinKind::can_miss_right).map(|_| JoinKind::Left);
        } else if self.as_of.is_some() && !around.context.is_looking() {
            let columns = [&left, &right].map(|side| inputs.columns_in(&side.tree));
            let written = if let JoinConstraint::On(condition) = self.condition { Some(condition) } else { None };
            let written = written.into_iter().chain(self.as_of.as_ref().and_then(|as_of| as_of.match_condition)).flat_map(as_of::between_names);
            let mut between_names = written.map(|condition| passes(condition, &mut left.clone().with(right.clone()).scope(around))).collect::<Result<Vec<Expr>>>()?;
            between_names.extend(of_last);
            let (by, is_largest) = as_of::best_by(on.as_ref(), [&columns[0], &columns[1]], &between_names)?;
            if let Some(JoinKind::Best(best)) = &mut kind {
                (best.by, best.is_largest) = (by, is_largest);
            }
        }
        let has_both = !matches!(self.kind, Some(JoinKind::Semi | JoinKind::Anti));
        // Which sides some rows of the result may not have.
        let can_miss = kind.as_ref().is_some_and(JoinKind::can_miss_right);
        let can_miss = [self.keeps_right() || can_miss && self.is_swapped, can_miss && !self.is_swapped];
        for (side, _) in [&mut left, &mut right].into_iter().zip(can_miss).filter(|(_, can_miss)| *can_miss) {
            side.can_be_missing(inputs);
        }
        for [of_left, of_right] in merged {
            let (own, other) = (left.shown(of_left), right.shown(of_right));
            if can_miss == [true, true] {
                left.tables[of_left.0].shown.insert(of_left.1, types::first_present(types::alternatives(vec![Some(own), Some(other)])?));
            } else if can_miss == [true, false] {
                left.tables[of_left.0].shown.insert(of_left.1, other);
            }
            if has_both {
                right.tables[of_right.0].merged.insert(of_right.1);
            }
        }
        let Some(kind) = kind else { return Ok(Tables { open, ..left.with(right).filtered(on) }) };
        let tree = |left: &Tables, right: &Tables| JoinTree::Other { kind, left: Box::new(left.tree.clone()), right: Box::new(right.tree.clone()), on };
        let tree = if self.is_swapped { tree(&right, &left) } else { tree(&left, &right) };
        Ok(match (has_both, self.is_swapped) {
            (true, _) => Tables { tree, open, ..left.with(right) },
            (false, false) => Tables { tree, open, ..left },
            (false, true) => Tables { tree, open, ..right },
        })
    }
}

impl Join<'_> {
    /// Resolves the condition if there are subqueries in it. What they stand for becomes a part of the side that they are about:
    ///
    /// ```text
    /// a LEFT JOIN b ON a.k = b.k AND b.x = (SELECT max(x) FROM c WHERE c.k = a.k)
    /// (a Left (c, grouped by k) on c.k = a.k) Left b on a.k = b.k and b.x = max
    /// ```
    ///
    /// If one is about both, its condition is checked for all of their pairs, and the side whose rows don't all stay is joined with the different values that those have
    /// that pass:
    ///
    /// ```text
    /// a LEFT JOIN b ON a.k = b.k AND EXISTS (SELECT * FROM c WHERE c.x = a.x AND c.y > b.y)
    /// passing = SELECT DISTINCT a.x, b.y FROM a JOIN b ON a.k = b.k WHERE EXISTS (SELECT * FROM c WHERE c.x = a.x AND c.y > b.y)
    /// a Left (b Inner passing on b.y = passing.y) on a.k = b.k and a.x = passing.x
    /// ```
    fn on_with_subqueries(&self, condition: &ast::Expr, before: &mut Option<Tables>, [left, right]: [&mut Tables; 2], inputs: &mut Inputs, around: Around) -> Result<Option<Expr>> {
        let context = around.context;
        if let Some(first) = before.take_if(|_| !self.keeps_right()) {
            // The condition can use these as well.
            let side = if self.is_swapped { &mut *right } else { &mut *left };
            *side = first.with(side.clone());
        }
        // The rows of an outer join without a match only have the left side.
        for side in [&mut *left, &mut *right].into_iter().take(1 + self.kind.is_none() as usize) {
            *side = side.clone().filtered(side.early_filter(&[], around)?);
        }
        if self.kind.is_none() {
            let both = left.clone().with(right.clone());
            let level = Level::of_part(inputs, both.tree.clone()).with_numbers_of(around.outer);
            let on = passes(condition, &mut both.scope(Around { level: Some(&level), ..around }))?;
            (*inputs, left.tree) = level.into_parts();
            right.tree = JoinTree::default();
            return Ok(Some(on));
        }
        let conditions = conjuncts(condition);
        let mut known: Vec<(ast::Expr, Expr)> = vec![];
        for subquery in conditions.iter().flat_map(|condition| subqueries::within(condition)) {
            let names = context.names_in(&subquery, &mut left.clone().with(right.clone()).scope(around))?;
            let [is_left, is_right] = [&*left, &*right].map(|side| names.iter().any(|name| side.scope(around).has(name)));
            if !(is_left && is_right) {
                // Without any of these names, it's only about values of the query around this one, or about none at all.
                let is_right = is_right || !is_left && self.is_swapped;
                let side = if is_right { &mut *right } else { &mut *left };
                // Only the side whose rows all stay has the outer values.
                let value = match around.outer {
                    Some(outer) if is_right != self.is_swapped && outer.values().is_some_and(|(values, _)| uses_any(&subquery, &values.names)) => {
                        let mut value = None;
                        *side = with_own_values(outer, inputs, around, |copied, copy, inputs, around| {
                            let mut side = copied.joined(copy, side.clone());
                            value = Some(side.value(&subquery, inputs, around)?);
                            Ok(side)
                        })?;
                        value.expect("it was resolved just now")
                    }
                    _ => side.value(&subquery, inputs, around)?,
                };
                known.push((subquery, value));
            }
        }
        let is_known = |condition: &&&ast::Expr| subqueries::within(condition).iter().all(|subquery| known.iter().any(|(other, _)| other == subquery));
        let (known_conditions, others): (Vec<&ast::Expr>, Vec<&ast::Expr>) = conditions.iter().partition(is_known);
        let both = left.clone().with(right.clone());
        let level = Level::of_known(known);
        let mut on = known_conditions.into_iter().map(|condition| passes(condition, &mut both.scope(Around { level: Some(&level), ..around }))).collect::<Result<Vec<Expr>>>()?;
        if others.is_empty() {
            return Ok(on.into_iter().reduce(types::and));
        }
        let mut names: Vec<(ast::Expr, Expr)> = vec![];
        for name in others.iter().map(|condition| context.names_in(condition, &mut both.scope(around))).collect::<Result<Vec<_>>>()?.concat() {
            let expr = both.scope(around).column(&name)?.expect("it's a name");
            names.push((name, expr));
        }
        let pairs = Level::of_part(inputs, inner([both.tree.clone()], on.iter().cloned().reduce(types::and))).with_numbers_of(around.outer);
        for condition in &others {
            // Before looking for the different ones, so that not all pairs have to be made if a subquery is all that connects both sides.
            pairs.filter(passes(condition, &mut both.scope(Around { level: Some(&pairs), ..around }))?);
        }
        // A subquery may have numbered lists for this, but only the pairs have these numbers, and not the rows that the values are joined with.
        pairs.forget_numbers();
        let (values, exprs) = values_of(&pairs, context, names, Unnests::Never);
        let (columns, tree) = inputs.add_table(Origin::Query(values.query), values.schema());
        let side = if self.is_swapped { left } else { right };
        let is_about_side = |number: usize| values.names.iter().any(|(name, value)| value.column_numbers().contains(&number) && side.scope(around).has(name));
        let mut own = vec![];
        for (number, (expr, column)) in exprs.into_iter().zip(columns.supported).enumerate() {
            if is_about_side(number) { &mut own } else { &mut on }.push(types::same_or_null(expr, column.expr));
        }
        side.tree = inner([side.tree.clone(), tree], own.into_iter().reduce(types::and));
        Ok(on.into_iter().reduce(types::and))
    }

    fn has_subquery_about_both(&self, condition: &ast::Expr, sides: [&Tables; 2], around: Around) -> Result<bool> {
        for subquery in subqueries::within(condition) {
            let both = sides[0].clone().with(sides[1].clone());
            let names = around.context.names_in(&subquery, &mut both.scope(around))?;
            if sides.iter().all(|side| names.iter().any(|name| side.scope(around).has(name))) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// A `FULL JOIN` with such a condition has the rows of a `LEFT JOIN`, and those of the right side without a match. A table with two
    /// rows puts them together:
    ///
    /// ```text
    /// (1), (2) AS part
    ///   LEFT JOIN (a LEFT JOIN b ON ...) ON part = 1
    ///   LEFT JOIN (b AS c ANTI JOIN a AS d ON ...) ON part = 2
    /// WHERE part = 1 AND there's a row of a OR part = 2 AND there's a row of c
    /// ```
    fn full_with_subqueries(&self, condition: &ast::Expr, [left, right]: [Tables; 2], inputs: &mut Inputs, around: Around) -> Result<Tables> {
        if around.outer.and_then(|outer| outer.table()).is_some() {
            return unsupported(format!("a subquery about both sides of a `FULL JOIN`, in a subquery that depends on others: `{}`", self.condition_text()));
        }
        let (mut other_left, mut other_right) = (left.clone(), right.clone());
        for side in [&mut other_left, &mut other_right] {
            let (tree, copied) = inputs.copy(&side.tree);
            side.tree = tree;
            side.exprs_mut().for_each(|expr| *expr = expr.map_columns(&|column| copied.column(column)));
        }
        let part = |kind: JoinKind, mut left: Tables, mut right: Tables, inputs: &mut Inputs| -> Result<Tables> {
            let join = Join { kind: Some(kind.clone()), is_swapped: false, table: Source { of: SourceKind::Table(""), name: TableName::None, columns: vec![] }, condition: self.condition, as_of: None };
            let on = join.on_with_subqueries(condition, &mut None, [&mut left, &mut right], inputs, around)?;
            Ok(Tables { tree: JoinTree::Other { kind, left: Box::new(left.tree.clone()), right: Box::new(right.tree), on }, ..left })
        };
        let mut first = part(JoinKind::Left, left.clone(), right.clone(), inputs)?;
        let second = part(JoinKind::Anti, other_right.clone(), other_left, inputs)?;
        let (parts, tree) = inputs.add_table(
            Origin::Constants(Arc::new(Constants { rows: 2, columns: vec![[1, 2].map(|number| Expr::constant(number, Type::Int32)).to_vec()] })),
            Schema::new(["part"], Facts::exact(2, vec![Column::any(Type::Int32, false)])),
        );
        let is_part = |number: i64| Expr::compare(Comparison::Eq, parts.supported[0].expr.clone(), Expr::constant(number, Type::Int32));
        // A row of the left join has no row of the right side if there's no match, and none of both in the other part.
        let mut own_right = right.clone();
        own_right.can_be_missing(inputs);
        let (has_left, has_right) = (inputs.presence(&left.tree), inputs.presence(&other_right.tree));
        first.can_be_missing(inputs);
        for (expr, other) in own_right.exprs_mut().zip(other_right.exprs_mut()) {
            *expr = Expr::case_if_needed(is_part(2), other.clone(), expr.clone());
        }
        let join = |tree: JoinTree, right: JoinTree, number: i64| JoinTree::Other { kind: JoinKind::Left, left: Box::new(tree), right: Box::new(right), on: Some(is_part(number)) };
        let tree = join(join(tree, first.tree, 1), second.tree, 2);
        let is_there = is_part(1).and(has_left).or(is_part(2).and(has_right));
        first.tables.extend(own_right.tables);
        Ok(Tables { tree: inner([tree], Some(is_there)), ..first })
    }

    /// If this is in a subquery that uses values of the outer rows, these are a table before all others. The condition of a join may
    /// need them, and so do subqueries on its right side that use them as well. Then they have to be on the side whose rows all stay. Returns the condition, and the
    /// [open ones](Tables::open) of the result.
    fn with_values(&self, before: &mut Option<Tables>, [left, right]: [&mut Tables; 2], on: Option<Expr>, inputs: &mut Inputs, around: Around) -> Result<(Option<Expr>, Vec<Expr>)> {
        let Some((outer, table)) = around.outer.and_then(|outer| Some((outer, outer.table()?))) else { return Ok((on, vec![])) };
        let columns = inputs.columns_of(&[table]);
        let (needs_values, others): (Vec<Expr>, Vec<Expr>) = conditions_of(&on).into_iter().partition(|on| !on.column_numbers().is_disjoint(&columns));
        if [&needs_values, &left.open, &right.open].iter().all(|conditions| conditions.is_empty()) {
            return Ok((on, vec![]));
        }
        let is_full = self.keeps_right();
        let (side, other) = if self.is_swapped { (&mut *right, &mut *left) } else { (&mut *left, &mut *right) };
        if !is_full
            && !side.has_values(around)
            && let Some(first) = before.take_if(|before| before.has_values(around))
        {
            *side = first.with(side.clone());
        }
        let all = |conditions: Vec<Expr>| conditions.into_iter().reduce(types::and);
        match (side.has_values(around), &self.kind) {
            // They are joined later.
            (false, None) => Ok((all(others), [needs_values, std::mem::take(&mut left.open), std::mem::take(&mut right.open)].concat())),
            (true, _) if is_full => unsupported(format!("`{}` in a subquery, together with names of the query around it", self.condition_text())),
            (false, _) => Ok(self.with_copied_values(outer, [left, right], on, inputs)),
            (true, _) => {
                *side = side.clone().closed();
                // What the rows of the other side need only decides about matches.
                Ok((all(on.into_iter().chain(std::mem::take(&mut other.open)).collect()), vec![]))
            }
        }
    }

    /// The same if that table can't come before this join, because it's within brackets, or because rows of both sides stay. The sides
    /// whose rows stay then get the values as a table of their own, and the result is joined with the others later:
    ///
    /// ```text
    /// b FULL JOIN c ON b.m = c.m AND c.k = outer.k
    /// (b, values AS v) FULL JOIN (c, values AS w) ON b.m = c.m AND c.k = v.k AND v.k = w.k
    /// ```
    fn with_copied_values(&self, outer: &dyn Outer, sides: [&mut Tables; 2], on: Option<Expr>, inputs: &mut Inputs) -> (Option<Expr>, Vec<Expr>) {
        let (values, columns) = outer.values().expect("there's a table");
        let is_full = self.keeps_right();
        // The rows of the other side can only be matched, so what they need is a part of the condition.
        let mut on = conditions_of(&on);
        let mut copies: Vec<Vec<Expr>> = vec![];
        let mut presence = None;
        for (number, side) in sides.into_iter().enumerate() {
            let open = std::mem::take(&mut side.open);
            if !is_full && (number == 1) != self.is_swapped {
                on.extend(open);
                continue;
            }
            presence = presence.or_else(|| is_full.then(|| inputs.presence(&side.tree)));
            let (copy, tree) = inputs.add_table(Origin::Query(values.query), values.schema());
            let copy: Vec<Expr> = copy.supported.into_iter().map(|column| column.expr).collect();
            let open = open.iter().map(|condition| exchanged(condition, columns, &copy)).reduce(types::and);
            side.tree = inner([side.tree.clone(), tree], open);
            copies.push(copy);
        }
        let mut on: Vec<Expr> = on.iter().map(|on| exchanged(on, columns, &copies[0])).collect();
        let mut open = vec![];
        for (number, column) in columns[..values.keys].iter().enumerate() {
            let mut own = copies[0][number].clone();
            if let (Some(other), Some(presence)) = (copies.get(1), &presence) {
                on.push(values.is_same(number, own.clone(), other[number].clone()));
                own = Expr::case_if_needed(presence.clone(), own, other[number].clone());
            }
            open.push(values.is_same(number, column.clone(), own));
        }
        (on.into_iter().reduce(types::and), open)
    }

    fn condition_text(&self) -> String {
        match self.condition {
            JoinConstraint::On(on) => format!("ON {on}"),
            _ => "USING".into(),
        }
    }
}

/// The same with other columns in place of some.
fn exchanged(expr: &Expr, columns: &[Expr], others: &[Expr]) -> Expr {
    let other = |number: usize| columns.iter().position(|column| column.column_number() == number).map_or(number, |position| others[position].column_number());
    expr.map_columns(&other)
}

impl<'a> Source<'a> {
    fn new(table: &'a TableFactor, named: &[Named<'a>]) -> Result<Source<'a>> {
        let (text, alias) = match table {
            TableFactor::Table { name, alias, .. } => (name.to_string(), alias),
            // It can use the tables before it in any case.
            TableFactor::Derived { lateral, subquery, alias, .. } => (format!("{}({subquery})", if *lateral { "LATERAL " } else { "" }), alias),
            TableFactor::NestedJoin { table_with_joins, alias } => (format!("({table_with_joins})"), alias),
            // These are all of its parts.
            TableFactor::UNNEST { alias, array_exprs: _, with_ordinality: _, with_offset: _, with_offset_alias: _ } => (String::new(), alias),
            _ => return unsupported(table),
        };
        // There can be many other parts, which would be in the text.
        if !text.is_empty() && table.to_string() != alias.as_ref().map_or(text.clone(), |alias| format!("{text} {alias}")) {
            return unsupported(table);
        }
        let mut columns = alias.as_ref().map_or(Ok(vec![]), column_names)?;
        let (of, name) = match table {
            TableFactor::Derived { subquery, alias, .. } => {
                let label = alias.as_ref().map(|alias| &alias.name.value[..]);
                let of = match &*subquery.body {
                    SetExpr::Values(values) if subquery.to_string() == values.to_string() => SourceKind::Rows(Rows::new(values)?),
                    _ => SourceKind::Subquery { query: subquery, body: Rc::new(Body::new(subquery, named)?), label, is_named: false, further: 0 },
                };
                (of, TableName::None)
            }
            TableFactor::NestedJoin { table_with_joins, .. } => (SourceKind::Joined(Box::new(Joined::new(table_with_joins, named)?)), TableName::None),
            TableFactor::Table { name, .. } => {
                let [ObjectNamePart::Identifier(own)] = &name.0[..] else { return unsupported(name) };
                match named.iter().rfind(|named| named.is(&own.value)) {
                    Some(Named { subquery, rows, further }) => {
                        let ast::Cte { alias, query, .. } = subquery;
                        columns.extend(column_names(alias)?.into_iter().skip(columns.len()));
                        let of = match rows {
                            NamedRows::All(body) => SourceKind::Subquery { query, body: body.clone()?, label: Some(&alias.name.value), is_named: true, further: *further },
                            NamedRows::OfLastRound => SourceKind::LastRound(RoundOf(subquery)),
                        };
                        (of, TableName::Alias(alias.name.value.clone()))
                    }
                    None => (SourceKind::Table(&own.value), TableName::Table(own.value.clone())),
                }
            }
            TableFactor::UNNEST { array_exprs, with_ordinality, with_offset, with_offset_alias: function, .. } => {
                let function = function.as_ref().map(|name| &name.value[..]);
                (SourceKind::Unnest(Unnest::new(array_exprs, function, *with_ordinality, *with_offset)), TableName::Alias(function.unwrap_or("unnest").into()))
            }
            _ => unreachable!("the others aren't supported"),
        };
        let name = alias.as_ref().map_or(name, |alias| TableName::Alias(alias.name.value.clone()));
        Ok(Source { of, name, columns })
    }

    /// See [`Body::last_rounds`].
    fn last_rounds(&self) -> Vec<RoundOf<'a>> {
        match &self.of {
            // Lists can only use tables that are somewhere else.
            SourceKind::Table(_) | SourceKind::Rows(_) | SourceKind::Unnest(_) => vec![],
            SourceKind::Subquery { body, .. } => body.last_rounds(),
            SourceKind::LastRound(round) => vec![*round],
            SourceKind::Joined(joined) => joined.last_rounds().collect(),
        }
    }

    fn resolve(&self, inputs: &mut Inputs, around: Around, is_inner: bool) -> Result<Tables> {
        let where_written;
        let around = match &self.of {
            SourceKind::Subquery { query, body, further: further @ 1.., .. } => {
                where_written = around.context.where_written(query, body, around, *further)?;
                Around { outer: where_written.as_ref().map(|outer| outer as &dyn Outer), ..around }
            }
            _ => around,
        };
        let Around { context, outer, .. } = around;
        let further = outer.map(|outer| Further { outer, context });
        let outer = further.as_ref().map(|outer| outer as &dyn Outer);
        // What a subquery uses isn't used by the query that it's in.
        let nested = |resolve: &mut dyn FnMut() -> Result<Found>| {
            outer.inspect(|outer| outer.nest(true));
            let result = resolve();
            outer.inspect(|outer| outer.nest(false));
            result
        };
        let without_open = |(columns, tree): (Columns, JoinTree)| (columns, tree, vec![]);
        let (columns, tree, open) = match &self.of {
            SourceKind::Table(name) => {
                let (origin, schema) = context.table(name);
                without_open(inputs.add_table(origin, schema))
            }
            SourceKind::Subquery { query, body, .. } if context.depends(query, body, around)? && !(is_inner && can_merge_dependent(query, body, around)?) => {
                context.dependent_table(query, body, inputs, around)?
            }
            // Whether a join runs for each use of a name depends on what these uses need.
            SourceKind::Subquery { query, body, is_named, .. } if let Some(clauses) = body.about_rows() && (!*is_named || !clauses.has_joins() || context.depends(query, body, around)?) => nested(&mut || clauses.columns_of_rows(inputs, context, outer))?,
            SourceKind::Subquery { query, body, label, .. } => nested(&mut || {
                if context.is_looking() {
                    return Ok(without_open(inputs.add_table(Origin::Joined, context.schema_from(query, body, around)?)));
                }
                // It doesn't use any of the outer values, or it would depend on them.
                let outer = outer.filter(|outer| outer.table().is_none());
                let (origin, schema) = context.table_of(query, body, *label, outer)?;
                Ok(without_open(inputs.add_table(origin, schema)))
            })?,
            SourceKind::LastRound(round) => recursion::last_round(*round, context, inputs, outer)?,
            SourceKind::Rows(rows) => without_open(rows.resolve(inputs, &mut NoColumns(around))?),
            SourceKind::Unnest(unnest) if let Some(series) = unnest.series(&mut NoColumns(around))? && let Some((origin, facts)) = series.table(unnest.has_place)? => {
                let (mut columns, tree) = inputs.add_table(origin, Schema::new(self.names_of(unnest), facts));
                let value = &mut columns.supported[0].expr;
                *value = series.finished(value.clone());
                (columns, tree, vec![])
            }
            SourceKind::Unnest(unnest) => {
                let repeated = unnest.repeated(&mut NoColumns(around))?;
                let (types, names) = (unnest.types(&repeated), self.names_of(unnest));
                if context.is_looking() {
                    // Only the types matter then.
                    let (columns, tree) = inputs.add_table(Origin::Joined, Schema::unknown(names.into_iter().zip(types)));
                    return self.named(columns, tree);
                }
                let (columns, tree) = unnest.resolve(&repeated, names.clone(), inputs, context)?;
                (columns_with(names, columns), tree, vec![])
            }
            SourceKind::Joined(joined) => {
                // An outer join around the brackets can add rows without these tables.
                let tables = joined.resolve(None, inputs, Around { filters: &[], ..around }, is_inner)?;
                if let TableName::None = self.name {
                    return Ok(tables);
                }
                // With a name for all of them, those that they had aren't there anymore.
                let row = random::row(&mut tables.scope(around)).ok();
                (Columns { row, ..tables.scope(around).all(&Star::default())? }, tables.tree, tables.open)
            }
        };
        Ok(Tables { open, ..self.named(columns, tree)? })
    }

    /// A subquery can use the tables before it, which are these. Then it's joined with them right here. Otherwise, nothing happens.
    /// `filters` are conditions that rows have to pass, in addition to those of the whole query. See [`Context::lateral`](subqueries::Context::lateral) for the others.
    fn lateral(&self, left: &Tables, filters: &[&ast::Expr], inputs: &mut Inputs, around: Around, [can_merge, can_be_best]: [bool; 2]) -> Result<Option<Lateral>> {
        if let SourceKind::Unnest(_) = self.of {
            return self.unnested(left, false, inputs, around);
        }
        // Such as `t, LATERAL (VALUES ('a', t.a), ('b', t.b)) AS v (name, value)`, which turns columns into rows.
        if let SourceKind::Rows(rows) = &self.of {
            let is_independent = !matches!(rows.resolve(&mut inputs.clone(), &mut NoColumns(around)), Err(Error::UnknownColumn(_)));
            if is_independent {
                return Ok(None);
            }
            let (columns, tree) = rows.resolve(inputs, &mut left.scope(around))?;
            return Ok(Some(Lateral { left: left.clone(), right: self.named(columns, tree)?, on: None, best: None }));
        }
        let SourceKind::Subquery { query, body, is_named: false, .. } = &self.of else { return Ok(None) };
        let context = around.context;
        around.outer.inspect(|outer| outer.nest(true));
        let names = context.names_from(query, body, &mut left.scope(around));
        around.outer.inspect(|outer| outer.nest(false));
        let names = names?;
        if !names.iter().any(|name| left.scope(around).has(name)) {
            return Ok(None);
        }
        // Within brackets, there can be other tables before these.
        let is_part = left.tree.tables().len() < inputs.count_tables();
        if is_part && around.outer.is_some_and(|outer| outer.table().is_some()) && !names.iter().all(|name| left.scope(around).has(name)) {
            return unsupported("a subquery within brackets in `FROM` that uses the tables before it, and also the query around it");
        }
        let level = if is_part { Level::of_part(inputs, left.tree.clone()) } else { Level::new(std::mem::take(inputs), left.tree.clone()) }.with_numbers_of(around.outer);
        let can_be_best = can_be_best && names.iter().all(|name| left.scope(around).has(name) || random::is_row(name));
        let (more, columns, tree, on, best) = context.lateral(query, body, [can_merge, can_be_best], &level, left.early_filter(filters, around)?, &mut left.scope(around))?;
        let (own, left_tree) = level.into_parts();
        *inputs = own;
        inputs.append(more);
        Ok(Some(Lateral { left: Tables { tree: left_tree, ..left.clone() }, right: self.named(columns, tree)?, on, best }))
    }

    /// The same for `unnest`, which replaces the rows of these tables.
    fn unnested(&self, left: &Tables, keeps_rows: bool, inputs: &mut Inputs, around: Around) -> Result<Option<Lateral>> {
        let (SourceKind::Unnest(unnest), context) = (&self.of, around.context) else { return Ok(None) };
        // One that's the same for all rows is a table of its own.
        if unnest.series(&mut left.scope(around))?.is_some_and(|series| !series.depends_on_rows()) {
            return Ok(None);
        }
        let repeated = unnest.repeated(&mut left.scope(around))?;
        let is_same = !repeated.lists.iter().any(unnest::depends_on_rows) && !keeps_rows;
        if is_same && unnest.repeated(&mut NoColumns(around)).is_ok() {
            return Ok(None);
        }
        let names = self.names_of(unnest);
        if context.is_looking() {
            let (columns, _) = inputs.add_table(Origin::Joined, Schema::unknown(names.into_iter().zip(unnest.types(&repeated))));
            return Ok(Some(Lateral { left: left.clone(), right: self.named(columns, JoinTree::default())?, on: None, best: None }));
        }
        if is_same {
            // It has a name, but it's still a table of its own.
            let (columns, tree) = unnest.resolve(&repeated, names.clone(), inputs, context)?;
            return Ok(Some(Lateral { left: left.clone(), right: self.named(columns_with(names, columns), tree)?, on: None, best: None }));
        }
        if left.tree.tables().len() < inputs.count_tables() {
            return unsupported(format!("`{}` of the tables before it within brackets in `FROM`", unnest.function.unwrap_or("unnest")));
        }
        let level = Level::new(std::mem::take(inputs), left.tree.clone());
        let columns = level.unnest(context, &repeated, keeps_rows, unnest.has_place);
        let (own, tree) = level.into_parts();
        *inputs = own;
        Ok(Some(Lateral { left: Tables { tree, ..left.clone() }, right: self.named(columns_with(names, columns), JoinTree::default())?, on: None, best: None }))
    }

    /// A subquery that only calculates something for each value of a list of these tables, or leaves some of them out:
    ///
    /// ```text
    /// FROM t, LATERAL (SELECT i->>'sku' AS sku FROM unnest(t.items) AS u (i) WHERE i->>'n' <> '0') AS x
    /// ```
    ///
    /// That's `unnest` itself with other columns. Joining the rows with the subquery's would take several times as long. `None` if it's anything else, and also if a name isn't
    /// clear without knowing where the subquery starts.
    fn calculated(&self, left: &Tables, keeps_rows: bool, inputs: &mut Inputs, around: Around) -> Result<Option<Lateral>> {
        if let Some(lateral) = self.total_of_list(left, keeps_rows, around)? {
            return Ok(Some(lateral));
        }
        let SourceKind::Subquery { body, is_named: false, .. } = &self.of else { return Ok(None) };
        let Some(clauses) = body.about_rows().filter(|clauses| !clauses.has_subqueries()) else { return Ok(None) };
        let Some(source @ Source { of: SourceKind::Unnest(_), name: TableName::Alias(name), .. }) = clauses.from.only_source() else { return Ok(None) };
        let conditions = clauses.conditions();
        let is_same_level = left.tree.tables().len() == inputs.count_tables() && !left.tables.iter().any(|table| table.name.is(name));
        if around.context.is_looking() || around.context.has_columns || !is_same_level || keeps_rows && !conditions.is_empty() {
            return Ok(None);
        }
        let mut own = inputs.clone();
        let Ok(Some(Lateral { left, right: values, .. })) = source.unnested(left, keeps_rows, &mut own, around) else { return Ok(None) };
        let both = left.clone().with(values.clone());
        let Ok(on) = conditions.iter().map(|condition| passes(condition, &mut clauses.scope(&both, around))).collect::<Result<Vec<Expr>>>() else { return Ok(None) };
        let Ok(columns) = clauses.columns_over(&values, &both, around) else { return Ok(None) };
        // Without a value, there's no row of the subquery, so all of its columns have to be null.
        let of_values: BTreeSet<usize> = values.tables.iter().flat_map(|table| &table.columns.supported).flat_map(|column| column.expr.column_numbers()).collect();
        if keeps_rows && columns.supported.iter().any(|column| column.expr.strict_columns().is_disjoint(&of_values)) {
            return Ok(None);
        }
        *inputs = own;
        Ok(Some(Lateral { left, right: self.named(columns, JoinTree::default())?, on: on.into_iter().reduce(types::and), best: None }))
    }

    /// The same for one that returns aggregates of a list, such as `LATERAL (SELECT min(x), max(x) FROM unnest(t.a) AS u (x)) AS r`. They are columns of the same row, see
    /// [`over_list`](super::over_list).
    fn total_of_list(&self, left: &Tables, keeps_rows: bool, around: Around) -> Result<Option<Lateral>> {
        let SourceKind::Subquery { query, body, is_named: false, .. } = &self.of else { return Ok(None) };
        let Body::Select(clauses) = &**body else { return Ok(None) };
        if around.context.is_looking() || !clauses.has_only_total() {
            return Ok(None);
        }
        let Some((columns, exists)) = around.context.total_of_list(query, body, clauses, &mut left.scope(around))? else { return Ok(None) };
        // Without that row, all of its columns would have to be null.
        if keeps_rows && exists.is_some() {
            return Ok(None);
        }
        let columns = Columns { supported: columns, ..Columns::default() };
        Ok(Some(Lateral { left: left.clone(), right: self.named(columns, JoinTree::default())?, on: exists, best: None }))
    }

    fn names_of(&self, unnest: &Unnest) -> Vec<String> {
        unnest.names(if let (TableName::Alias(name), true) = (&self.name, self.columns.is_empty()) { Some(name) } else { None })
    }

    /// Gives the columns their names in the query.
    fn named(&self, mut columns: Columns, tree: JoinTree) -> Result<Tables> {
        let (keys, supported) = columns.supported.into_iter().partition(|column| column.name.starts_with(kept_order::KEY));
        columns.supported = supported;
        columns.hidden.extend(keys);
        if let Some(number) = columns.supported.iter().position(|column| column.name == random::ROW) {
            columns.row = Some(columns.supported.remove(number).expr);
        }
        if let (SourceKind::Unnest(unnest), TableName::Alias(name)) = (&self.of, &self.name) && let Some(first) = columns.supported.first() {
            let others = unnest.other_names(name).into_iter().filter(|name| *name != first.name).map(|name| Output { name: name.into(), ..first.clone() });
            columns.hidden.extend(others);
        }
        if let (Some(name), Some(column)) = (self.columns.first(), columns.unsupported.first()) {
            return unsupported(format!("`{name}` and so on as names for columns, because of `{}`, {}", column.name, column.reason));
        }
        if self.columns.len() > columns.supported.len() {
            return unsupported(format!("{} names for {} columns", self.columns.len(), columns.supported.len()));
        }
        columns.supported.iter_mut().zip(&self.columns).for_each(|(column, name)| column.name = name.clone());
        Ok(Tables { tables: vec![Table { name: self.name.clone(), is_stored: matches!(self.of, SourceKind::Table(_)), columns, merged: BTreeSet::new(), shown: BTreeMap::new() }], ..Tables::unnamed(tree) })
    }
}

/// Whether a subquery that depends on the query around it can become a part of the one that it's in. That's not possible if something keeps rows without a match. And
/// if it has a subquery of its own that needs the values of the outer rows for each row of a table, they have to be there before that table.
fn can_merge_dependent(query: &ast::Query, body: &Body, around: Around) -> Result<bool> {
    let Some(clauses) = body.about_rows().filter(|clauses| clauses.from.is_inner() && !clauses.has_subqueries()) else { return Ok(false) };
    Ok(!clauses.from.uses_tables_and(&around.context.outer_names(query, body, around)?, around.context))
}

fn columns_with(names: Vec<String>, columns: Vec<Expr>) -> Columns {
    Columns { supported: names.into_iter().zip(columns).map(|(name, expr)| Output { expr, name }).collect(), ..Columns::default() }
}

/// The names in `AS t (a, b)`.
fn column_names(alias: &ast::TableAlias) -> Result<Vec<String>> {
    if alias.at.is_some() || alias.columns.iter().any(|column| column.data_type.is_some()) {
        return unsupported(alias);
    }
    Ok(alias.columns.iter().map(|column| column.name.value.clone()).collect())
}

/// All tables that a query reads, also those of its subqueries. This gives numbers to their columns.
#[derive(Clone, Default)]
pub struct Inputs {
    inputs: Vec<JoinInput>,
    /// The numbers of the first input and of its first column. They aren't 0 if these come after others.
    first: (usize, usize),
}

impl Inputs {
    /// Returns its columns, and a tree with nothing else.
    pub fn add_table(&mut self, origin: Origin, schema: Schema) -> (Columns, JoinTree) {
        let Schema { facts, names, composite, mut unsupported, folders, hidden, numbers_rows, read_as } = schema;
        let types: Vec<Type> = facts.columns.iter().map(|column| column.ty).collect();
        let (input, columns) = self.add(JoinInput::Table { origin, facts, keeps_order: false });
        let (count, from_folders) = (names.len(), folders.len());
        let mut columns = columns.zip(types).map(|(number, ty)| Expr::column(number, ty));
        let mut next = || columns.next().expect("there's one for each name, and each part of a struct");
        let column = |(number, name): (usize, String)| {
            let expr = if let Some(ty) = composite.get(&number) { Expr::each_stored(*ty, &mut |_| next()) } else { next() };
            let expr = read_as.get(&number).map_or(expr.clone(), |read_as| super::value_read_as(read_as, expr).expect("this was checked"));
            Output { expr, name }
        };
        let mut supported: Vec<Output> = names.into_iter().chain(folders).chain(hidden).enumerate().map(column).collect();
        let row = numbers_rows.then(next);
        let hidden = supported.split_off(count + from_folders);
        for folder in supported.split_off(count) {
            let is_same = |name: &str| name.eq_ignore_ascii_case(&folder.name);
            unsupported.retain(|column| !is_same(&column.name));
            match supported.iter_mut().find(|column| is_same(&column.name)) {
                Some(column) => column.expr = folder.expr,
                None => supported.push(folder),
            }
        }
        (Columns { supported, unsupported, hidden, row }, JoinTree::Table(input))
    }

    /// A single row without columns.
    fn add_row(&mut self) -> JoinTree {
        let (origin, facts) = Constants::row();
        JoinTree::Table(self.add(JoinInput::Table { origin, facts, keeps_order: false }).0)
    }

    /// Without any yet.
    pub fn starting_at(first: (usize, usize)) -> Self {
        Inputs { inputs: vec![], first }
    }

    pub fn first(&self) -> (usize, usize) {
        self.first
    }

    pub fn len(&self) -> usize {
        self.inputs.len()
    }

    fn count_tables(&self) -> usize {
        self.inputs.iter().filter(|input| matches!(input, JoinInput::Table { .. })).count()
    }

    /// Of its columns.
    fn numbering(&self) -> Numbering {
        Numbering::starting_at(self.first, &self.inputs)
    }

    fn next(&self) -> (usize, usize) {
        self.numbering().end()
    }

    /// For more of them, whose columns get the numbers after these.
    pub fn after(&self) -> Self {
        Inputs::starting_at(self.next())
    }

    /// Adds the ones that come after these.
    pub fn append(&mut self, more: Inputs) {
        assert_eq!(more.first, self.next(), "nothing was added in between");
        self.inputs.extend(more.inputs);
    }

    /// Of all columns.
    pub fn types(&self) -> Vec<Type> {
        self.inputs.iter().flat_map(JoinInput::types).collect()
    }

    /// The query whose result this is, if there's nothing else.
    pub fn only_query(&self) -> Option<usize> {
        if let [JoinInput::Table { origin: Origin::Query(query), .. }] = self.inputs[..] { Some(query) } else { None }
    }

    /// If there's nothing else, where the rows of the table come from.
    pub fn only_origin(&self) -> Option<&Origin> {
        if let [JoinInput::Table { origin, .. }] = &self.inputs[..] { Some(origin) } else { None }
    }

    /// Of the first table, where its rows come from. Returns the types of its columns.
    pub fn set_origin(&mut self, new: impl FnOnce(&[Type]) -> Origin) {
        let Some(JoinInput::Table { origin, facts, .. }) = self.inputs.first_mut() else { unreachable!("it starts with a table") };
        *origin = new(&facts.columns.iter().map(|column| column.ty).collect::<Vec<_>>());
    }

    /// Something after the join goes by the order of the rows in the first table.
    pub fn keep_order(&mut self) {
        let Some(JoinInput::Table { keeps_order, .. }) = self.inputs.first_mut() else { unreachable!("it starts with a table") };
        *keeps_order = true;
    }

    /// Returns the number of the input, and those of its columns.
    pub fn add(&mut self, input: JoinInput) -> (usize, Range<usize>) {
        let (number, first) = self.next();
        let columns = first..first + input.width();
        self.inputs.push(input);
        (number, columns)
    }

    /// The numbers of all columns that belong to some tables.
    pub fn columns_of(&self, tables: &[usize]) -> BTreeSet<usize> {
        let numbering = self.numbering();
        numbering.inputs().filter(|input| tables.contains(input)).flat_map(|input| numbering.columns_of(input)).collect()
    }

    /// All columns that belong to a tree, also those that say whether there's a row of a table, or a match.
    pub fn columns_in(&self, tree: &JoinTree) -> BTreeSet<usize> {
        let numbering = self.numbering();
        tree.needed(&self.inputs, &numbering).into_iter().flat_map(|input| numbering.columns_of(input)).collect()
    }

    /// The condition that a join of these has a row, although an outer join around it may not have found one.
    pub fn presence(&mut self, tree: &JoinTree) -> Expr {
        match tree {
            JoinTree::Table(input) => Expr::column(self.add(JoinInput::Present(*input)).1.start, Type::Boolean),
            JoinTree::Inner { parts, .. } => self.presence(&parts[0]),
            JoinTree::Other { kind, left, right, .. } if kind.keeps_right() => self.presence(left).or(self.presence(right)),
            JoinTree::Other { left, .. } => self.presence(left),
        }
    }

    /// The start of a plan with only what a tree needs. Also returns the numbers that the columns have there.
    pub fn only(&self, tree: &JoinTree) -> (Plan, Kept) {
        let numbering = self.numbering();
        let needed = tree.needed(&self.inputs, &numbering);
        let kept = Kept::new(&self.inputs, numbering, |input| needed.contains(&input));
        let tree = tree.renumbered(&|input| kept.input(input).expect("it's needed"), &|column| kept.column(column).expect("it's needed"));
        (Inputs { inputs: kept.inputs.clone(), first: (0, 0) }.into_plan(tree), kept)
    }

    /// Adds what a tree reads once more. Also returns which columns are which ones there.
    fn copy(&mut self, tree: &JoinTree) -> (JoinTree, Copied) {
        let needed = tree.needed(&self.inputs, &self.numbering());
        let copied = Copied::new(&mut self.inputs, self.first, needed);
        (tree.renumbered(&|input| copied.input(input), &|column| copied.column(column)), copied)
    }

    /// The start of a plan.
    pub fn into_plan(mut self, mut tree: JoinTree) -> Plan {
        if self.inputs.is_empty() {
            let row = self.add_row();
            tree = inner([row, tree], None);
        }
        if self.first != (0, 0) {
            let (input, column) = self.first;
            tree = tree.renumbered(&|number| number - input, &|number| number - column);
            self.inputs.iter_mut().for_each(|other| *other = other.with_table(|number| number - input));
        }
        match (tree, &mut self.inputs[..]) {
            (JoinTree::Table(_), [JoinInput::Table { origin, facts, .. }]) => Plan::Scan { origin: origin.clone(), facts: facts.clone() },
            (JoinTree::Inner { on, .. }, [JoinInput::Table { origin, facts, .. }]) => Plan::Scan { origin: origin.clone(), facts: facts.clone() }.filtered(on),
            (tree, _) => Plan::Join { inputs: self.inputs, tree },
        }
    }
}

/// Combines rows in any way that the condition allows. The parts can be the same, and then become parts of this one.
pub fn inner(parts: impl IntoIterator<Item = JoinTree>, on: Option<Expr>) -> JoinTree {
    let (mut all, mut conditions) = (vec![], vec![]);
    for part in parts {
        match part {
            JoinTree::Inner { parts, on } => {
                all.extend(parts);
                conditions.extend(on);
            }
            part => all.push(part),
        }
    }
    conditions.extend(on);
    JoinTree::Inner { parts: all, on: conditions.into_iter().reduce(types::and) }
}

/// What the columns of a table can be found by, apart from their own names.
#[derive(Clone)]
pub enum TableName {
    Alias(String),
    /// Of the table itself.
    Table(String),
    None,
}

impl TableName {
    /// Without an alias, a file can also be called by its name without folders and the part after the first point, as in DuckDB.
    pub fn is(&self, name: &str) -> bool {
        match self {
            TableName::Alias(alias) => alias.eq_ignore_ascii_case(name),
            TableName::Table(own) => {
                let file = own.rsplit('/').next().and_then(|file| file.split('.').next());
                own.eq_ignore_ascii_case(name) || file.is_some_and(|file| file.eq_ignore_ascii_case(name))
            }
            TableName::None => false,
        }
    }
}

/// Some tables, and how their rows are joined.
#[derive(Clone)]
pub struct Tables {
    tables: Vec<Table>,
    pub tree: JoinTree,
    /// Conditions that all of their rows have to pass, but that also need the values of the outer rows, which aren't one of these tables. Whoever joins them with these
    /// values makes them a part of the tree.
    pub open: Vec<Expr>,
}

/// The columns of something in `FROM`, where its rows come from, and its [open conditions](Tables::open).
pub type Found = (Columns, JoinTree, Vec<Expr>);

#[derive(Clone)]
struct Table {
    name: TableName,
    /// Whether it's a table of its own, and not a subquery.
    is_stored: bool,
    columns: Columns,
    /// The columns that `USING` has merged with the ones of tables before this one.
    merged: BTreeSet<usize>,
    /// What a name without a table stands for, if it's not only the column of this one, because rows can also come from the table that it
    /// was merged with.
    shown: BTreeMap<usize, Expr>,
}

impl Table {
    /// The first one with this name. If a subquery has several, [nobody can use it](Self::named).
    fn column(&self, name: &Ident) -> Option<usize> {
        self.columns.supported.iter().position(|column| column.name.eq_ignore_ascii_case(&name.value))
    }

    /// `None` if there's no such column.
    fn named(&self, name: &Ident) -> Option<Result<Expr>> {
        if let Some(column) = self.columns.unsupported.iter().find(|column| column.name.eq_ignore_ascii_case(&name.value)) {
            return Some(unsupported(format!("column `{name}`, {}", column.reason)));
        }
        let number = self.column(name)?;
        let is_same = |other: &Output| other.name.eq_ignore_ascii_case(&name.value);
        // In a table, that can only be names such as `id` and `ID`, from JSON or PostgreSQL, and whoever reads it couldn't change these.
        if !self.is_stored && self.columns.supported[number + 1..].iter().any(is_same) {
            let of = if let TableName::Alias(alias) = &self.name { format!("`{alias}`") } else { "the subquery".into() };
            return Some(Err(Error::SameNames { name: name.value.clone(), of }));
        }
        Some(Ok(self.columns.supported[number].expr.clone()))
    }

    /// The same for one that isn't a part of `*`.
    fn hidden(&self, name: &Ident) -> Option<Result<Expr>> {
        self.columns.hidden.iter().find(|column| column.name.eq_ignore_ascii_case(&name.value)).map(|column| Ok(column.expr.clone()))
    }

    fn shown(&self, column: usize) -> &Expr {
        self.shown.get(&column).unwrap_or(&self.columns.supported[column].expr)
    }

    /// Those that `*` has if nothing is left out, with what they stand for there.
    fn shown_columns(&self, star: &Star) -> impl Iterator<Item = (&Output, &Expr)> {
        let is_only_one = star.table.is_some();
        let columns = self.columns.supported.iter().enumerate().filter(move |(number, column)| (is_only_one || !self.merged.contains(number)) && column.name != positional::POSITION);
        columns.map(move |(number, column)| (column, if is_only_one { &column.expr } else { self.shown(number) }))
    }
}

impl Tables {
    /// Without anything that has a name.
    pub fn unnamed(tree: JoinTree) -> Self {
        Tables { tables: vec![], tree, open: vec![] }
    }

    /// Whether the values of the outer rows are one of these.
    fn has_values(&self, around: Around) -> bool {
        around.outer.and_then(|outer| outer.table()).is_some_and(|table| self.tree.tables().contains(&table))
    }

    /// The same if they are, so that no condition has to stay open.
    pub fn closed(mut self) -> Tables {
        let open = std::mem::take(&mut self.open);
        self.filtered(open.into_iter().reduce(types::and))
    }

    pub fn scope<'a>(&'a self, around: Around<'a>) -> TableScope<'a> {
        TableScope { tables: &self.tables, around, results: Results::default() }
    }

    /// Makes sure that there's at least one input.
    pub fn with_input(&mut self, inputs: &mut Inputs) {
        if self.tree.tables().is_empty() {
            let row = inputs.add_row();
            self.tree = inner([row, self.tree.clone()], None);
        }
    }

    /// Every combination with the rows of others.
    pub fn with(mut self, others: Tables) -> Tables {
        self.tables.extend(others.tables);
        self.open.extend(others.open);
        Tables { tree: inner([self.tree, others.tree], None), ..self }
    }

    /// What an expression with a subquery about these stands for. The tables of the subquery become a part of them.
    fn value(&mut self, subquery: &ast::Expr, inputs: &mut Inputs, around: Around) -> Result<Expr> {
        let level = Level::of_part(inputs, self.tree.clone()).with_numbers_of(around.outer);
        let value = subqueries::value(subquery, &mut self.scope(Around { level: Some(&level), ..around }))?;
        (*inputs, self.tree) = level.into_parts();
        Ok(value)
    }

    /// Only the rows for which this is true.
    pub fn filtered(self, condition: Option<Expr>) -> Tables {
        if condition.is_none() { self } else { Tables { tree: inner([self.tree], condition), ..self } }
    }

    /// The conditions among these, and those of the whole query, that are only about these tables and can't fail. If the values of the outer
    /// rows are one of them, that can also be names from there.
    fn early_filter(&self, filters: &[&ast::Expr], around: Around) -> Result<Option<Expr>> {
        let has_values = self.has_values(around);
        let is_own = |condition: &ast::Expr, outer: &[ast::Expr]| {
            let names = names(condition);
            !names.is_empty() && !has_subquery(condition) && names.iter().all(|name| self.scope(around).has(name) || has_values && outer.contains(name))
        };
        let of_query = around.filters.iter().filter(|EarlyFilter { condition, outer }| is_own(condition, outer)).map(|filter| filter.condition);
        let own = of_query.chain(filters.iter().copied().filter(|condition| is_own(condition, &[])));
        let own = own.map(|condition| passes(condition, &mut self.scope(around)));
        Ok(own.collect::<Result<Vec<Expr>>>()?.into_iter().filter(|condition| !condition.is_fallible()).reduce(types::and))
    }

    /// The number of the table and of its column that this name stands for.
    fn find(&self, name: &Ident, around: Around) -> Result<(usize, usize)> {
        self.scope(around).named(name)?;
        let found = self.tables.iter().enumerate().filter_map(|(number, table)| Some((number, table.column(name)?)));
        let mut found = found.filter(|(number, column)| !self.tables[*number].merged.contains(column));
        // One that isn't a part of `*` can't be merged with another one.
        found.next().ok_or_else(|| Error::UnknownColumn(name.value.clone()))
    }

    fn shown(&self, (table, column): (usize, usize)) -> Expr {
        self.tables[table].shown(column).clone()
    }

    /// What the names of all columns stand for.
    fn exprs_mut(&mut self) -> impl Iterator<Item = &mut Expr> {
        self.tables.iter_mut().flat_map(|table| table.columns.supported.iter_mut().chain(&mut table.columns.hidden).map(|column| &mut column.expr).chain(&mut table.columns.row).chain(table.shown.values_mut()))
    }

    /// An outer join may not find a match for these. Then all of their columns are null, whatever they're calculated from.
    fn can_be_missing(&mut self, inputs: &mut Inputs) {
        let own = inputs.columns_of(&self.tree.tables());
        let mut presence = None;
        let tree = self.tree.clone();
        for expr in self.exprs_mut().filter(|expr| !expr.is_null_without(&|column| own.contains(&column))) {
            let presence = presence.get_or_insert_with(|| inputs.presence(&tree)).clone();
            let without = |column: &Expr| if column.is_null_without(&|column| own.contains(&column)) { column.clone() } else { Expr::case(presence.clone(), column.clone(), Expr::null(column.ty)) };
            *expr = if expr.is_composite() { expr.map_parts(without) } else { without(expr) };
        }
    }
}

/// The columns of the tables.
#[derive(Clone, Copy)]
pub struct TableScope<'a> {
    tables: &'a [Table],
    around: Around<'a>,
    results: Results<'a>,
}

impl<'a> Scope<'a> for TableScope<'a> {
    fn around(&self) -> Around<'a> {
        self.around
    }

    fn has(&self, name: &ast::Expr) -> bool {
        self.has(name)
    }

    fn column(&mut self, expr: &ast::Expr) -> Result<Option<Expr>> {
        if random::is_row(expr) {
            return random::any_row(self).map(Some);
        }
        let own = match expr {
            ast::Expr::Identifier(name) => self.named(name),
            ast::Expr::CompoundIdentifier(names) => match self.with_fields(names)? {
                Some((column, count)) if count == names.len() => Ok(column),
                _ => Err(Error::UnknownColumn(expr.to_string())),
            },
            ast::Expr::Function(function) if is_aggregate(function) || is_grouping(function) => {
                self.check_place(function)?;
                return Ok(None);
            }
            _ if is_name(expr) => Err(Error::UnknownColumn(expr.to_string())),
            _ => return Ok(None),
        };
        let context = self.around.context;
        let is_result = !context.is_about_columns() && self.results.find(expr).is_some();
        let known = match (own, self.around.outer) {
            (Err(Error::UnknownColumn(_)), Some(outer)) if is_result => context.only_columns(|| outer.column(expr)),
            (Err(Error::UnknownColumn(_)), Some(outer)) => outer.column(expr),
            (own, _) => own,
        };
        match known {
            Err(Error::UnknownColumn(_)) if is_result => aliased(expr, self).map(Some),
            known => known.map(Some),
        }
    }

    fn all(&self, star: &Star) -> Result<Columns> {
        if let Some(value) = self.struct_of(star)? {
            let Columns { mut supported, mut unsupported, .. } = structs::as_columns(value);
            let names: Vec<(&TableName, &str)> = supported.iter().map(|column| &column.name).chain(unsupported.iter().map(|column| &column.name)).map(|name| (&TableName::None, &name[..])).collect();
            star.check(&names)?;
            supported.retain(|column| star.has(&TableName::None, &column.name));
            unsupported.retain(|column| star.has(&TableName::None, &column.name));
            return Ok(Columns { supported, unsupported, ..Columns::default() });
        }
        let tables = self.tables_of(star)?;
        if tables.is_empty() && self.around.outer.is_none_or(|outer| outer.table().is_none()) {
            return unsupported("`*` without a table");
        }
        if star.table.is_none() && let Some(name) = self.name_of_two() {
            return Err(Error::AmbiguousName(name.into()));
        }
        let has = |of: &Table, name: &str| star.has(&of.name, name);
        let supported = tables.iter().flat_map(|of| of.shown_columns(star).map(|(column, expr)| Output { expr: expr.clone(), name: column.name.clone() }).filter(|column| has(of, &column.name)));
        let unsupported = tables.iter().flat_map(|of| of.columns.unsupported.iter().filter(|column| has(of, &column.name)).cloned());
        Ok(Columns { supported: supported.collect(), unsupported: unsupported.collect(), ..Columns::default() })
    }

    fn row(&self, name: &Ident) -> Option<Columns> {
        if let Err(Error::UnknownColumn(_)) = self.named(name) { self.all(&Star::of_table(name)).ok() } else { None }
    }

    fn name_of(&self, column: &ast::Expr) -> Option<String> {
        let of = |table: &Table, name: &Ident| table.column(name).map(|number| table.columns.supported[number].name.clone());
        match column {
            ast::Expr::Identifier(name) => self.tables.iter().find_map(|table| of(table, name)),
            ast::Expr::CompoundIdentifier(names) if let [table, name] = &names[..] => of(self.table(table).ok()??, name),
            _ => None,
        }
    }

    fn results(&mut self) -> Option<&mut Results<'a>> {
        Some(&mut self.results)
    }

    fn rows(&mut self) -> Result<Vec<Expr>> {
        let of_table = |Table { columns, .. }: &Table| match &columns.row {
            Some(row) => Ok(vec![row.clone()]),
            None => random::number_for(columns.supported.iter().map(|column| column.expr.clone()).collect()),
        };
        Ok(self.tables.iter().map(of_table).collect::<Result<Vec<_>>>()?.concat())
    }
}

impl<'a> TableScope<'a> {
    /// Whether the query joins several tables. Those that only the optimizer needs don't count.
    pub fn has_joins(&self) -> bool {
        self.tables.len() > 1
    }

    /// The same for a query whose `SELECT` has these items, so that their names can be used as well.
    pub fn with_results(self, items: &'a [ast::SelectItem]) -> Self {
        TableScope { results: Results { items, count: items.len() }, ..self }
    }

    /// `s.*` can also be about a column with a struct, if no table has that name.
    fn struct_of(&self, star: &Star) -> Result<Option<Expr>> {
        let Some(name) = star.table.filter(|name| matches!(self.table(name), Ok(None))) else { return Ok(None) };
        match self.named(name) {
            Err(Error::UnknownColumn(_)) => Ok(None),
            column => column.map(|column| Some(column).filter(|column| structs::fields_of(column.ty).is_some())),
        }
    }

    /// A name that several tables have, so that nobody could say which one is meant.
    fn name_of_two(&self) -> Option<&'a str> {
        let name = |table: &'a Table| if let TableName::Alias(name) | TableName::Table(name) = &table.name { Some(&name[..]) } else { None };
        let mut names = self.tables.iter().enumerate().filter_map(|(number, table)| Some((number, name(table)?)));
        names.find(|(number, own)| self.tables[..*number].iter().filter_map(name).any(|other| other.eq_ignore_ascii_case(own))).map(|(_, name)| name)
    }

    /// The tables that `*` is about, which have all columns that are named after it.
    fn tables_of(&self, star: &Star) -> Result<&'a [Table]> {
        let tables = match star.table {
            Some(name) => std::slice::from_ref(self.table(name)?.ok_or_else(|| Error::UnknownColumn(format!("{name}.*")))?),
            None => self.tables,
        };
        let names = tables.iter().flat_map(|of| of.shown_columns(star).map(|(column, _)| &column.name).chain(of.columns.unsupported.iter().map(|column| &column.name)).map(|name| (&of.name, &name[..])));
        star.check(&names.collect::<Vec<_>>())?;
        Ok(tables)
    }

    /// The columns that `*` stands for, as they are called in an expression.
    pub fn listed(&self, star: &Star) -> Result<Vec<Listed>> {
        let mut listed = vec![];
        for of in self.tables_of(star)? {
            let supported = of.shown_columns(star).map(|(column, expr)| (&column.name, Some(expr)));
            for (name, expr) in supported.chain(of.columns.unsupported.iter().map(|column| (&column.name, None))).filter(|(name, _)| star.has(&of.name, name)) {
                if let Some(new) = star.replacement(name) {
                    listed.push(Listed { expr: ast::Expr::Nested(Box::new(new.expr.clone())), name: new.column_name.value.clone() });
                    continue;
                }
                let is_simple = name.chars().all(|char| char.is_alphanumeric() || char == '_') && !name.starts_with(|char: char| char.is_numeric());
                let column = if is_simple { Ident::new(name) } else { Ident::with_quote('"', name) };
                // Those of several tables can have the same name.
                let is_it = |found: Result<Expr>| found.map_or_else(|error| expr.is_none() && matches!(error, Error::Unsupported(_)), |found| Some(&found) == expr);
                let table = match &of.name {
                    TableName::Alias(table) | TableName::Table(table) => Some(Ident::with_quote('"', table)),
                    TableName::None => None,
                };
                let expr = if is_it(self.named(&column)) {
                    ast::Expr::Identifier(column)
                } else if let Some(table) = table && self.table(&table)?.and_then(|of| of.named(&column)).is_some_and(is_it) {
                    ast::Expr::CompoundIdentifier(vec![table, column])
                } else {
                    return unsupported(format!("`COLUMNS` of tables or subqueries where several columns are called `{name}`"));
                };
                listed.push(Listed { expr, name: star.new_name(name).map_or(name.clone(), |new| new.value.clone()) });
            }
        }
        Ok(listed)
    }

    /// An aggregate that is only about the query around this one belongs there, as in standard SQL. If there's a subquery in it, that one
    /// mustn't need anything from here either.
    pub fn check_place(&self, aggregate: &ast::Function) -> Result<()> {
        let whole = ast::Expr::Function(aggregate.clone());
        // Such as `json_agg(t)`.
        let is_row = |name: &ast::Expr| matches!(name, ast::Expr::Identifier(name) if self.row(name).is_some());
        let are_outer = |names: &[ast::Expr]| !names.is_empty() && names.iter().all(|name| self.is_outer(name) && !is_row(name));
        if !are_outer(&names(&whole)) {
            return Ok(());
        }
        let context = self.around.context;
        for subquery in subqueries::within(&whole) {
            if context.names_in(&subquery, &mut self.clone())?.iter().any(|name| !self.is_outer(name)) {
                return Ok(());
            }
        }
        Err(outside::found(aggregate, context))
    }

    /// The same expression without brackets, and where each of these tables' columns only has one name. So two of them can be compared.
    pub fn with_places(&self, expr: &ast::Expr) -> ast::Expr {
        struct Places<'s, 'a>(&'s TableScope<'a>);
        impl VisitorMut for Places<'_, '_> {
            type Break = ();

            fn pre_visit_expr(&mut self, expr: &mut ast::Expr) -> ControlFlow<()> {
                while let ast::Expr::Nested(inner) = expr {
                    *expr = (**inner).clone();
                }
                if let Some((table, column, fields)) = self.0.place(expr) {
                    let place = Ident::new(format!("{table}.{column}"));
                    *expr = if fields.is_empty() { ast::Expr::Identifier(place) } else { ast::Expr::CompoundIdentifier([place].into_iter().chain(fields).collect()) };
                }
                ControlFlow::Continue(())
            }
        }
        let mut expr = expr.clone();
        _ = walk_mut(&mut expr, &mut Places(self));
        expr
    }

    /// The number of the table that has a column with this name, and the one of the column there. The names after that are fields of it.
    fn place(&self, name: &ast::Expr) -> Option<(usize, usize, Vec<Ident>)> {
        let find = |table: Option<&Ident>, name: &Ident, fields: &[Ident]| {
            self.tables.iter().enumerate().find_map(|(number, of)| {
                let column = of.column(name)?;
                let is_it = table.map_or(!of.merged.contains(&column), |table| of.name.is(&table.value));
                let field = |name: &Ident| Ident::new(name.value.to_lowercase());
                is_it.then(|| (number, column, fields.iter().map(field).collect()))
            })
        };
        match name {
            ast::Expr::Identifier(name) => find(None, name, &[]),
            ast::Expr::CompoundIdentifier(names) => find(Some(&names[0]), &names[1], &names[2..]).or_else(|| find(None, &names[0], &names[1..])),
            _ => None,
        }
    }

    /// Whether a name isn't one of these tables' columns, but could be one of the query around this one.
    pub fn is_outer(&self, name: &ast::Expr) -> bool {
        let Some(outer) = self.around.outer else { return false };
        !self.has(name) && (self.results.find(name).is_none() || self.around.context.only_columns(|| outer.column(name)).is_ok())
    }

    /// Whether a name is about one of these tables.
    pub fn has(&self, name: &ast::Expr) -> bool {
        match name {
            ast::Expr::Identifier(name) => !matches!(self.named(name), Err(Error::UnknownColumn(_))),
            // `n.x` can also be a field of a column with a struct or JSON.
            ast::Expr::CompoundIdentifier(names) => !matches!(self.table(&names[0]), Ok(None)) || self.named(&names[0]).is_ok_and(|column| matches!(column.ty, Type::Struct(_) | Type::Json)),
            name => !is_name(name),
        }
    }

    /// The column that the first names stand for, and as many fields of it as possible. Also returns how many names that is. The first one can be a table or a column, and if
    /// both fit, it's the table, as in DuckDB. `None` if there's no such column.
    fn with_fields(&self, names: &[Ident]) -> Result<Option<(Expr, usize)>> {
        let of_table = self.table(&names[0])?.and_then(|table| table.named(&names[1]).or_else(|| table.hidden(&names[1])));
        let (column, count) = match of_table {
            Some(column) => (column?, 2),
            None => match self.named(&names[0]) {
                Err(Error::UnknownColumn(_)) => return Ok(None),
                column => (column?, 1),
            },
        };
        structs::fields_after(column, &names[count..]).map(|(value, fields)| Some((value, count + fields)))
    }

    pub fn named(&self, name: &Ident) -> Result<Expr> {
        let is_merged = |table: &Table| table.column(name).is_some_and(|column| table.merged.contains(&column));
        let shown = |table: &Table| Some(table.named(name)?.map(|expr| table.column(name).map_or(expr, |column| table.shown(column).clone())));
        let mut found = self.tables.iter().filter(|table| !is_merged(table)).filter_map(shown).peekable();
        let mut hidden = self.tables.iter().filter_map(|table| table.hidden(name));
        let found: &mut dyn Iterator<Item = Result<Expr>> = if found.peek().is_some() { &mut found } else { &mut hidden };
        let column = found.next().unwrap_or_else(|| Err(Error::UnknownColumn(name.value.clone())));
        if found.next().is_some() { Err(Error::AmbiguousName(name.value.clone())) } else { column }
    }

    fn table(&self, name: &Ident) -> Result<Option<&'a Table>> {
        let mut found = self.tables.iter().filter(|table| table.name.is(&name.value));
        let table = found.next();
        if found.next().is_some() { Err(Error::AmbiguousName(name.value.clone())) } else { Ok(table) }
    }
}
