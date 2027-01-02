//! Parses SQL and resolves names and types.

pub(crate) mod dates;
mod array_of;
mod arrays;
mod as_of;
mod attached;
mod best_rows;
mod blobs;
mod changing_json;
mod copy;
mod counts;
mod days;
mod depth;
mod expression;
mod file_names;
mod file_options;
mod files;
mod formats;
mod grouping;
mod integers;
mod intervals;
mod json;
mod json_table;
mod kept_order;
mod level;
mod lambda;
mod list_functions;
mod lists;
mod making_json;
mod maps;
mod math;
mod names;
mod number_formats;
mod numbers;
mod other_names;
mod outside;
mod over_list;
mod pairs;
mod patterns;
mod pivots;
mod positional;
mod printed;
mod quantiles;
mod random;
mod recursion;
mod rows_in_select;
mod samples;
mod running_texts;
mod script;
mod series;
mod sets;
mod star;
mod statement;
mod structs;
mod subqueries;
mod summary;
mod tables;
mod template;
mod texts;
mod ties;
mod tries;
pub(crate) mod types;
pub mod typing;
mod unnest;
mod unsigned;
mod uuids;
mod values;
mod walk;
mod windows;
mod zones;

use crate::{Comparison, Error, Expr, ExprKind, FirstOfEach, FirstOfKeys, JoinTree, Origin, Plan, Query, Result, SortKey, Type, UnsupportedColumn, WindowFunction, WindowValue};
use expression::{AliasScope, GroupScope, NoColumns, Scope, exact, expression, integer, passes, with_results};
use sqlparser::ast::{self, SelectItem, SetExpr, Visit, Visitor};
pub use copy::{Compression, CopyFormat, CopyTo, CsvOptions, ParquetOptions, PartitionBy, different_names};
pub use depth::{DEEPEST, with_levels};
pub use attached::{Attach, InSource};
pub use extension::without_query;
pub use file_options::{FileOptions, FileSource, Formats, moment_format, type_named, value_read_as};
pub use script::{Command, Entry, Init, Names, ScriptOptions, View, ViewCheck, as_written, commands, commands_of_init, one_by_one};
pub use statement::Statement;
use std::ops::ControlFlow;
use grouping::{GroupBy, Keys, number_of_name};
use level::Level;
use recursion::Named;
use sets::Body;
use star::Star;
use std::{
    collections::{BTreeSet, HashMap},
};
use subqueries::{Around, Carried, Context, EarlyFilter, FromValues, Outer, Part};
use tables::{Found, FromClause, Inputs, TableScope, Tables};
use walk::walk;
use windows::has_window;

fn unsupported<T>(what: impl std::fmt::Display) -> Result<T> {
    Err(Error::Unsupported(outside::without_marks(what.to_string())))
}

/// The parts of a query that are supported.
struct Clauses<'a> {
    select: &'a ast::Select,
    from: FromClause<'a>,
    group_by: GroupBy<'a>,
    /// The subqueries from `WITH` that it can use.
    named: Vec<Named<'a>>,
    order_by: Option<&'a ast::OrderByKind>,
    limit: Option<&'a ast::Expr>,
    offset: Option<&'a ast::Expr>,
}

/// A column of the result.
#[derive(Clone)]
struct Output {
    expr: Expr,
    name: String,
}

/// The columns of a table or a subquery. Some may not be supported, which only matters if they are used.
#[derive(Clone, Default)]
struct Columns {
    supported: Vec<Output>,
    unsupported: Vec<UnsupportedColumn>,
    /// Those that can only be used by their names, and aren't a part of `*`. Any other column with the same name comes first.
    hidden: Vec<Output>,
    /// A number that no other row has, if something needs it, see [`random`].
    row: Option<Expr>,
}

impl<'a> Clauses<'a> {
    /// Checks that the query has no other parts. `named` are the subqueries from `WITH` that it can use, as they're called in there. For a query within another one, that's up to [`Body::new`].
    fn new(query: &'a ast::Query, named: &[Named<'a>]) -> Result<Clauses<'a>> {
        let text = query.to_string();
        let ast::Query { with, body, order_by, limit_clause, fetch, .. } = query;
        let SetExpr::Select(select) = &**body else { return unsupported(text) };
        let order_by = order_by.as_ref().map(|order_by| &order_by.kind);
        let (limit, offset) = match limit_clause {
            Some(ast::LimitClause::LimitOffset { limit, offset, .. }) => (limit.as_ref(), offset.as_ref().map(|offset| &offset.value)),
            _ => (None, None),
        };
        // All others were turned into a limit.
        if let Some(fetch) = fetch {
            let reason = if fetch.with_ties || fetch.percent { "only a number of rows is" } else { "there's a `LIMIT` as well, and only one of them is" };
            return unsupported(format!("`{fetch}`, because {reason} possible"));
        }
        let own: Vec<&ast::Cte> = with.iter().flat_map(|with| &with.cte_tables).collect();

        // A query can have dozens of other clauses. Rebuilding it from the parts we look at finds all of
        // them, including future ones.
        let list = |items: Vec<String>| items.join(", ");
        let items = list(select.projection.iter().map(|i| i.to_string()).collect());
        let from = list(select.from.iter().map(|f| f.to_string()).collect());
        let filter = select.selection.as_ref().map_or(String::new(), |s| format!(" WHERE {s}"));
        let with = list(own.iter().map(|query| format!("{} AS ({})", query.alias, query.query)).collect());
        let is_recursive = query.with.as_ref().is_some_and(|with| with.recursive);
        let with = if own.is_empty() { with } else { format!("WITH {}{with} ", if is_recursive { "RECURSIVE " } else { "" }) };
        let group_by = GroupBy::new(select)?;
        let keys = if group_by.is_there { format!(" {}", select.group_by) } else { String::new() };
        let having = select.having.as_ref().map_or(String::new(), |h| format!(" HAVING {h}"));
        let qualify = select.qualify.as_ref().map_or(String::new(), |q| format!(" QUALIFY {q}"));
        let order = match order_by {
            Some(ast::OrderByKind::Expressions(keys)) => {
                format!(" ORDER BY {}", list(keys.iter().map(|key| format!("{}{}", key.expr, key.options)).collect()))
            }
            Some(ast::OrderByKind::All(options)) => format!(" ORDER BY ALL{options}"),
            None => String::new(),
        };
        let distinct = match &select.distinct {
            Some(ast::Distinct::Distinct) => "DISTINCT ".to_string(),
            Some(ast::Distinct::On(keys)) => format!("DISTINCT ON ({}) ", list(keys.iter().map(|key| key.to_string()).collect())),
            // The same as nothing.
            Some(ast::Distinct::All) => "ALL ".to_string(),
            None => String::new(),
        };
        let first = limit.as_ref().map_or(String::new(), |limit| format!(" LIMIT {limit}"));
        let skip = offset.as_ref().map_or(String::new(), |offset| format!(" OFFSET {offset}"));
        let from = if from.is_empty() { from } else { format!(" FROM {from}") };
        if text != format!("{with}SELECT {distinct}{items}{from}{filter}{keys}{having}{qualify}{order}{first}{skip}") {
            return unsupported(format!("a clause in `{text}`"));
        }
        let name = |query: &ast::Cte| query.alias.name.value.to_lowercase();
        if let Some(twice) = own.iter().enumerate().find(|(i, query)| own[..*i].iter().any(|other| name(other) == name(query))) {
            return unsupported(format!("two subqueries with the name `{}`", twice.1.alias.name));
        }
        let mut named = named.to_vec();
        for subquery in own {
            let own = Named::new(subquery, is_recursive, &named);
            named.push(own);
        }
        let clauses = Clauses { select, from: FromClause::new(&select.from, &named)?, group_by, named, order_by, limit, offset };
        // With an aggregate, there can always be a next round. And it's rarely what somebody wants, because all rounds before the last one are missing.
        if let Some(round) = clauses.from.last_rounds().first()
            && clauses.is_grouped()
            && (clauses.group_by.has_total() || !clauses.aggregates().is_empty())
        {
            return round.unsupported("an aggregate over");
        }
        Ok(clauses)
    }

    /// Whether it can be merged into the query around it, because it only chooses, calculates and filters rows. Everything else needs
    /// a query of its own.
    fn is_only_about_rows(&self) -> bool {
        !self.is_grouped() && !self.has_windows() && !self.has_unnests() && self.select.distinct.is_none() && self.order_by.is_none() && self.limit.is_none() && self.offset.is_none()
    }

    /// Whether there's a subquery in `SELECT` or `WHERE`. To join it, the rows here may have to be stored. That isn't possible anymore if
    /// this was merged into the query around it, and also needs values from there.
    fn has_subqueries(&self) -> bool {
        has_subquery(&self.select.projection) || has_subquery(&self.select.selection)
    }

    fn has_joins(&self) -> bool {
        self.from.has_joins() || self.has_subqueries()
    }

    /// Whether it's about groups, or about all rows as a single one.
    fn is_grouped(&self) -> bool {
        self.group_by.is_there || self.select.having.is_some() || !self.aggregates().is_empty()
    }

    /// Whether there's always a single group, also without any rows.
    fn has_only_total(&self) -> bool {
        self.is_grouped() && self.group_by.is_total()
    }

    /// The aggregates in `SELECT`, `HAVING`, `QUALIFY` and `ORDER BY`, each of them once.
    fn aggregates(&self) -> Vec<ast::Expr> {
        let mut aggregates = outside::FindAggregates::default();
        _ = walk(&self.select.projection, &mut aggregates);
        _ = walk(&self.select.having, &mut aggregates);
        _ = walk(&self.select.qualify, &mut aggregates);
        _ = self.order_by.map(|keys| walk(keys, &mut aggregates));
        aggregates.found
    }

    /// The conditions in `WHERE`, all of which have to be true.
    fn conditions(&self) -> Vec<&'a ast::Expr> {
        self.select.selection.iter().flat_map(conjuncts).collect()
    }

    /// The conditions that joins can already use for the tables that they have so far. Those on the left of a `RIGHT` or `FULL JOIN` don't get them, because rows can also
    /// come without these tables.
    fn early_filters(&self) -> Vec<EarlyFilter<'a>> {
        // A name without a table could also be a column of a table that comes later.
        let is_outer = |name: &ast::Expr| match name {
            ast::Expr::Identifier(_) => false,
            ast::Expr::CompoundIdentifier(names) => !self.from.has_table(&names[0].value),
            _ => true,
        };
        let filter = |condition: &'a ast::Expr| EarlyFilter { condition, outer: outside::names(condition).into_iter().filter(is_outer).collect() };
        self.conditions().into_iter().filter(|condition| !has_subquery(*condition)).map(filter).collect()
    }

    /// Keeps the rows that pass all conditions but these. The ones without a subquery come first, so that there are fewer rows for the
    /// others.
    fn filter(&self, tables: &Tables, around: Around, left_out: &BTreeSet<usize>) -> Result<()> {
        around.outer.inspect(|outer| outer.start(Part::Conditions));
        let level = around.level.expect("the tables are known");
        let conditions = self.conditions().into_iter().enumerate().filter(|(number, _)| !left_out.contains(number)).map(|(_, condition)| condition);
        let (others, first): (Vec<&ast::Expr>, Vec<&ast::Expr>) = conditions.partition(|condition| has_subquery(*condition));
        keep(level, &[first, others].concat(), &mut self.scope(tables, around))
    }

    /// The tables in `FROM`. If there's a `COLUMNS` in this query, it's replaced now that they are known, and then the statement is resolved again.
    fn tables(&self, before: Option<Tables>, inputs: &mut Inputs, around: Around) -> Result<Tables> {
        let tables = self.from.resolve(before, inputs, around)?;
        if around.context.has_columns {
            let mut scope = tables.scope(around);
            let expanded = match self.summary(&mut scope)? {
                Some(summary) => Some(summary),
                None => self.pivoted(&scope, around)?,
            };
            if let Some(expanded) = expanded.map_or_else(|| self.expanded(&scope), |expanded| Ok(Some(expanded)))? {
                return Err(around.context.expand(expanded));
            }
        }
        Ok(tables)
    }

    /// Once all tables are known, expressions can use their columns, and the names of what's in `SELECT`.
    fn scope<'t>(&'t self, tables: &'t Tables, around: Around<'t>) -> TableScope<'t> {
        tables.scope(around).with_results(&self.select.projection)
    }

    /// What a subquery that is only about rows is for the query around it.
    fn columns_of_rows(&self, inputs: &mut Inputs, context: &Context, outer: Option<&dyn Outer>) -> Result<Found> {
        let around = Around { context, named: &self.named, outer, level: None, filters: &self.early_filters() };
        let mut own = inputs.after();
        let tables = self.tables(None, &mut own, around)?;
        let level = Level::new(own, tables.tree.clone());
        let around = Around { level: Some(&level), ..around };
        self.filter(&tables, around, &BTreeSet::new())?;
        let columns = self.columns(&mut self.scope(&tables, around))?;
        let (own, tree) = level.into_parts();
        inputs.append(own);
        Ok((columns, tree, tables.open))
    }

    /// The query that returns its columns, and after them the ones that it carries.
    fn resolve(&self, context: &Context, outer: Option<&dyn Outer>, carried: &Carried) -> Result<Query> {
        let mut inputs = Inputs::default();
        let values = carried.outer.as_ref().map(|values| {
            let (columns, tree) = inputs.add_table(Origin::Query(values.query), values.schema());
            let JoinTree::Table(table) = tree else { unreachable!("it's one table") };
            FromValues { values, columns: columns.supported.into_iter().map(|column| column.expr).collect(), table }
        });
        let outer = values.as_ref().map(|values| values as &dyn Outer).or(outer);
        let start = |part| outer.inspect(|outer| outer.start(part));
        let around = Around { context, named: &self.named, outer, level: None, filters: &self.early_filters() };
        start(Part::Tables);
        let before = values.as_ref().map(|values| Tables::unnamed(JoinTree::Table(values.table)));
        let tables = self.tables(before, &mut inputs, around)?.closed();
        let level = Level::new(inputs, tables.tree.clone()).with_numbers_of(outer);
        let around = Around { level: Some(&level), ..around };
        self.filter(&tables, around, &carried.left_out)?;

        let mut table = self.scope(&tables, around);
        // What has to be the same as in the outer rows.
        let own: Vec<Expr> = match &values {
            Some(values) => values.keys().to_vec(),
            None => carried.own.iter().map(|own| expression(own, &mut table)).collect::<Result<_>>()?,
        };
        // With `LIMIT 1`, only the first one of all rows with the same of these is needed. Finding that takes less time than sorting them.
        let has_one_row = !own.is_empty() && !self.is_grouped() && self.select.distinct.is_none() && self.offset.is_none() && self.limit.is_some() && self.numbers_of_rows(around)? == (0, Some(1));
        let (input, mut outputs, sort, own) = if self.is_grouped() {
            start(Part::Groups);
            let mut stars = vec![];
            for star in &self.group_by.stars {
                stars.extend(star.keys(&mut table)?);
            }
            let mut keys = Keys::new(&self.group_by, stars, |key| {
                let key = if self.group_by.is_all { key } else { self.grouped_by(key, &table)? };
                Ok((table.with_places(key), exact(key, &mut table)?))
            })?;
            let own: Vec<Expr> = own.into_iter().map(|key| keys.carry(key)).collect();
            let mut groups = GroupScope { table, keys, aggregates: vec![], known: HashMap::new(), level: None };
            let aggregates = self.aggregates().iter().map(|aggregate| expression(aggregate, &mut groups)).collect::<Result<Vec<Expr>>>()?;
            // From here on, subqueries are joined with the groups.
            level.close();
            let types = groups.types();
            let count = types.len();
            let row_types = level.types();
            let plan = groups.keys.groups(level.plan(context), &row_types, &groups.aggregates, carried.outer.as_ref(), context);
            let of_groups = Level::of_groups(plan, types.into_iter());
            groups.level = Some(&of_groups);
            start(Part::Results);
            let (outputs, sort) = if carried.only_aggregates {
                (aggregates.into_iter().enumerate().map(|(number, expr)| Output { expr, name: number.to_string() }).collect(), vec![])
            } else {
                self.results_of_groups(&mut groups, &of_groups, &own)?
            };
            assert_eq!(groups.types().len(), count, "all aggregates were found before");
            (of_groups.plan(context), outputs, sort, own)
        } else {
            start(Part::Results);
            self.add_windows(&mut table, &level, &own)?;
            self.add_unnests(&mut table, &level)?;
            let (outputs, sort) = self.outputs(&mut table)?;
            self.qualify(&mut table, &level, &outputs)?;
            self.keep_first_rows(&mut table, &level, &outputs, &sort, &own, has_one_row)?;
            (level.plan(context), outputs, sort, own)
        };
        let count = own.len();
        outputs.extend(own.into_iter().map(|expr| Output { expr, name: String::new() }));
        let has_limit = !carried.only_aggregates && !has_one_row && (self.limit.is_some() || self.offset.is_some());
        let sort = match (count, has_limit) {
            (0, _) => sort,
            // The order of a table that others join with makes no difference.
            (_, false) => vec![],
            // The first rows are needed for all values that it carries, so these come after each other.
            (_, true) => {
                let same = outputs[outputs.len() - count..].iter().map(|output| SortKey { expr: output.expr.clone(), descending: false, nulls_first: false });
                same.chain(sort).collect()
            }
        };
        let is_distinct = matches!(self.select.distinct, Some(ast::Distinct::Distinct)) && !carried.only_aggregates;
        let (input, outputs, sort) = if is_distinct { distinct(around.context, input, outputs, sort)? } else { (input, outputs, sort) };
        let (offset, rows) = if has_limit { self.numbers_of_rows(around)? } else { (0, None) };
        let first_rows = rows.filter(|_| count > 0).map(|rows| FirstOfKeys { keys: count, rows: rows.saturating_add(offset) });
        let input = if sort.is_empty() { input } else { Plan::Sort { input: Box::new(input), keys: sort, first_of_each: first_rows } };
        let input = if has_limit && count == 0 { Plan::Limit { input: Box::new(input), offset, rows } } else { input };
        let first_of_each = (has_limit && count > 0).then_some(FirstOfEach { columns: count, offset, rows });
        Ok(Query { first_of_each, ..Query::returning(input, outputs) })
    }

    /// The columns of the result, and what it's sorted by, for the groups that pass `HAVING`.
    fn results_of_groups(&self, groups: &mut GroupScope, level: &Level, own: &[Expr]) -> Result<(Vec<Output>, Vec<SortKey>)> {
        // As for `WHERE`, but a name can also be one of the result, and those aren't known yet.
        let mut others = vec![];
        let conditions = self.select.having.as_ref().map_or(vec![], |having| conjuncts_of_groups(having, groups));
        for condition in conditions {
            if has_subquery(condition) {
                others.push(condition);
                continue;
            }
            match passes(condition, groups) {
                Err(Error::UnknownColumn(_)) => others.push(condition),
                passes => level.filter(passes?),
            }
        }
        if !others.is_empty() {
            // Window functions only see the groups that are left, so their values aren't known yet. Neither are those of others that use them by their names.
            let mut outputs = vec![];
            for (number, item) in self.select.projection.iter().enumerate().filter(|(_, item)| !has_window(*item)) {
                outputs.extend(with_results(groups, number, |groups| output(item, groups)).map_or(vec![], |columns| columns.supported));
            }
            keep(level, &others, &mut AliasScope { input: groups, outputs: &outputs, alias_first: false })?;
        }
        self.add_windows(groups, level, own)?;
        self.add_unnests(groups, level)?;
        let (outputs, sort) = self.outputs(groups)?;
        self.qualify(groups, level, &outputs)?;
        self.keep_first_rows(groups, level, &outputs, &sort, own, false)?;
        Ok((outputs, sort))
    }

    /// `DISTINCT ON (a, b)`: only keeps the first row by `ORDER BY` for all that have the same values of these, or the first one in the table. That's the same as with
    /// `QUALIFY row_number() OVER (PARTITION BY a, b ORDER BY ...) = 1`. As in DuckDB, `ORDER BY` can also start with something else. For `own`, see
    /// [`Self::add_windows`].
    ///
    /// With `has_one_row`, that's only the first one for all that have the same of `own`.
    fn keep_first_rows(&self, scope: &mut dyn Scope, level: &Level, outputs: &[Output], sort: &[SortKey], own: &[Expr], has_one_row: bool) -> Result<()> {
        let keys = match &self.select.distinct {
            Some(ast::Distinct::On(keys)) if keys.is_empty() => return unsupported("`DISTINCT ON ()` without any key"),
            Some(ast::Distinct::On(keys)) => &keys[..],
            _ if has_one_row => &[],
            _ => return Ok(()),
        };
        let context = scope.around().context;
        let mut partition = own.to_vec();
        for key in keys {
            // These can be names and positions as well.
            let key = sorted_by(key, &mut AliasScope { input: scope, outputs, alias_first: is_only_a_name(key) })?;
            for key in key_columns(key)? {
                let key = intervals::sortable(key);
                if !key.columns().is_empty() && !partition.contains(&key) {
                    partition.push(key);
                }
            }
        }
        let count = partition.len();
        let order = sort.iter().filter(|key| !partition.contains(&key.expr)).cloned();
        let keys: Vec<SortKey> = partition.iter().map(|expr| SortKey { expr: expr.clone(), descending: false, nulls_first: false }).chain(order).collect();
        let number = WindowFunction { partition: count, order: keys.len(), value: WindowValue::RowNumber };
        for number in level.sort_for(context, keys, vec![number]) {
            level.filter(Expr::compare(Comparison::Eq, number, Expr::constant(1, Type::Int64)));
        }
        Ok(())
    }

    /// Only keeps the rows that pass `QUALIFY`, which is a filter on window functions.
    fn qualify(&self, scope: &mut dyn Scope, level: &Level, outputs: &[Output]) -> Result<()> {
        let conditions: Vec<&ast::Expr> = self.select.qualify.iter().flat_map(conjuncts).collect();
        keep(level, &conditions, &mut AliasScope { input: scope, outputs, alias_first: false })
    }

    /// What a key in `GROUP BY` stands for, which can also be an alias or the position of a column in the result.
    fn grouped_by(&self, key: &'a ast::Expr, table: &TableScope) -> Result<&'a ast::Expr> {
        let items = &self.select.projection;
        let item = match key {
            ast::Expr::Identifier(name) if matches!(table.named(name), Err(Error::UnknownColumn(_))) => {
                items.iter().rfind(|item| matches!(item, SelectItem::ExprWithAlias { alias, .. } if alias.value.eq_ignore_ascii_case(&name.value)))
            }
            _ => match integer(key) {
                Some(position) => Some(at(position, items)?),
                None if matches!(key, ast::Expr::Value(_)) => return unsupported(format!("grouping by `{key}`")),
                None => None,
            },
        };
        match item {
            Some(SelectItem::UnnamedExpr(expr) | SelectItem::ExprWithAlias { expr, .. }) => Ok(expr),
            Some(item) => unsupported(format!("grouping by `{item}`")),
            None => Ok(key),
        }
    }

    /// The columns of the result.
    fn columns(&self, scope: &mut dyn Scope) -> Result<Columns> {
        self.columns_of(&mut |number, item| with_results(scope, number, |scope| output(item, scope)))
    }

    /// The same where `*` only stands for the columns of some tables, and expressions can use all of them.
    fn columns_over(&self, stars: &Tables, all: &Tables, around: Around) -> Result<Columns> {
        self.columns_of(&mut |number, item| {
            let tables = if Star::of(item)?.is_some() { stars } else { all };
            with_results(&mut self.scope(tables, around), number, |scope| output(item, scope))
        })
    }

    fn columns_of(&self, of_item: &mut dyn FnMut(usize, &'a ast::SelectItem) -> Result<Columns>) -> Result<Columns> {
        let mut columns = Columns::default();
        for (number, item) in self.select.projection.iter().enumerate() {
            let more = of_item(number, item)?;
            columns.supported.extend(more.supported);
            columns.unsupported.extend(more.unsupported);
        }
        if columns.supported.is_empty() && columns.unsupported.is_empty() { unsupported("a result without any columns") } else { Ok(columns) }
    }

    /// The columns of the result, and what it's sorted by.
    fn outputs(&self, scope: &mut dyn Scope) -> Result<(Vec<Output>, Vec<SortKey>)> {
        let Columns { supported: outputs, unsupported: others, .. } = self.columns(scope)?;
        let sort: Vec<SortKey> = match self.order_by {
            Some(ast::OrderByKind::Expressions(keys)) => {
                let mut scope = AliasScope { input: scope, outputs: &outputs, alias_first: true };
                let mut resolve = |key: &ast::OrderByExpr| {
                    scope.alias_first = is_only_a_name(&key.expr);
                    sort_keys(sorted_by(&key.expr, &mut scope)?, &key.options)
                };
                keys.iter().map(&mut resolve).collect::<Result<Vec<_>>>()?.concat()
            }
            Some(ast::OrderByKind::All(options)) => outputs.iter().map(|output| sort_keys(output.expr.clone(), options)).collect::<Result<Vec<_>>>()?.concat(),
            None => vec![],
        };
        // Leaving them out would be a wrong result.
        if let Some(column) = others.first() {
            return unsupported(format!("column `{}`, {}", column.name, column.reason));
        }
        Ok((outputs, sort))
    }

    /// How many rows to skip, and how many of the others to return at most.
    fn numbers_of_rows(&self, around: Around) -> Result<(usize, Option<usize>)> {
        let rows = |expr: Option<&ast::Expr>| expr.map_or(Ok(None), |expr| number_of_rows(expr, around));
        Ok((rows(self.offset)?.unwrap_or(0), rows(self.limit)?))
    }
}

/// Splits a condition at every `AND` that isn't inside of something else.
fn conjuncts(condition: &ast::Expr) -> Vec<&ast::Expr> {
    match condition {
        ast::Expr::BinaryOp { left, op: ast::BinaryOperator::And, right } => [conjuncts(left), conjuncts(right)].concat(),
        ast::Expr::Nested(inner) => conjuncts(inner),
        _ => vec![condition],
    }
}

/// The same for `HAVING`. A key can be several conditions with `AND` in between, and then nothing is known about each of them alone.
fn conjuncts_of_groups<'a>(condition: &'a ast::Expr, groups: &mut GroupScope) -> Vec<&'a ast::Expr> {
    if !groups.keys.exprs.iter().any(|key| matches!(key.kind, ExprKind::And(_))) {
        return conjuncts(condition);
    }
    match condition {
        ast::Expr::Nested(inner) => conjuncts_of_groups(inner, groups),
        ast::Expr::BinaryOp { left, op: ast::BinaryOperator::And, right } if !matches!(groups.column(condition), Ok(Some(_))) => [left, right].map(|side| conjuncts_of_groups(side, groups)).concat(),
        _ => vec![condition],
    }
}

/// Only the rows for which all of these are true.
fn keep(level: &Level, conditions: &[&ast::Expr], scope: &mut dyn Scope) -> Result<()> {
    conditions.iter().try_for_each(|condition| {
        level.filter(passes(condition, scope)?);
        Ok(())
    })
}

/// The values of the result's columns, all of which have to be supported.
fn outputs_of(clauses: &Clauses, scope: &mut dyn Scope) -> Result<Vec<Expr>> {
    let Columns { supported, unsupported: others, .. } = clauses.columns(scope)?;
    match others.first() {
        Some(column) => unsupported(format!("column `{}`, {}", column.name, column.reason)),
        None => Ok(supported.into_iter().map(|output| output.expr).collect()),
    }
}

fn has_subquery(part: &impl Visit) -> bool {
    struct FindSubquery;
    impl Visitor for FindSubquery {
        type Break = ();

        fn pre_visit_query(&mut self, _: &ast::Query) -> ControlFlow<()> {
            ControlFlow::Break(())
        }
    }
    walk(part, &mut FindSubquery).is_break()
}

/// Only keeps different rows of the result, which are the groups if all of its columns are keys.
fn distinct(context: &Context, input: Plan, outputs: Vec<Output>, sort: Vec<SortKey>) -> Result<(Plan, Vec<Output>, Vec<SortKey>)> {
    let mut keys: Vec<Expr> = vec![];
    for output in &outputs {
        for key in key_columns(output.expr.clone())? {
            let key = number_of_name(&key).unwrap_or(key);
            if !keys.contains(&key) {
                keys.push(key);
            }
        }
    }
    // A list or an interval is sorted by something else than itself, which can be a part of each `CASE` in it.
    let is_order_of = |expr: &Expr, key: &Expr| lists::has_other_order(key.ty) && lists::in_order(key.clone()) == *expr;
    let of_list = |expr: &Expr| keys.iter().position(|key| is_order_of(expr, key)).map(|number| lists::in_order(Expr::column(number, keys[number].ty)));
    let of_keys = |expr: Expr| expr.in_terms_of(&keys).or_else(|| of_list(&expr));
    let sort = sort.into_iter().map(|key| match of_keys(key.expr) {
        Some(expr) => Ok(SortKey { expr, ..key }),
        // Several rows with other values can become the same one.
        None => unsupported("`SELECT DISTINCT` that is sorted by something that isn't in the result"),
    });
    let sort = sort.collect::<Result<_>>()?;
    let is_single_row = |plan: &Plan| matches!(plan, Plan::Aggregate { keys, sets, .. } if keys.is_empty() && sets.is_empty());
    if is_single_row(&input) || matches!(&input, Plan::Filter { input, .. } if is_single_row(input)) {
        return Ok((input, outputs, vec![]));
    }
    let outputs = outputs.into_iter().map(|output| Output { expr: of_keys(output.expr).expect("it's one of the keys"), ..output }).collect();
    Ok((intervals::grouped(context, input, keys, vec![], vec![]), outputs, sort))
}

/// The value of an expression in `LIMIT` or `OFFSET`, which is rounded. Null means that there's no limit, and so does a subquery that hasn't run yet.
fn number_of_rows(expr: &ast::Expr, around: Around) -> Result<Option<usize>> {
    let value = expression(expr, &mut NoColumns(around))?;
    if !value.find(|part| part.kind == ExprKind::Unknown).is_empty() {
        return Ok(None);
    }
    // As in PostgreSQL and DuckDB, it can be in quotes.
    let quoted = if let ExprKind::Text(text) = &value.kind { std::str::from_utf8(text.bytes()).ok().and_then(|text| text.trim().parse().ok()) } else { None };
    let value = quoted.map_or(value, |rows: i64| Expr::constant(rows, Type::Int64));
    let mut value = types::cast(value, Type::Int64)?;
    // The null of a subquery still has its type around it.
    while let ExprKind::Cast(inner) = value.kind {
        value = *inner;
    }
    match value.kind {
        ExprKind::Null => Ok(None),
        ExprKind::Constant(rows @ 0..) => Ok(Some(rows as usize)),
        _ => unsupported(format!("`{expr}` as a number of rows")),
    }
}

/// An item by its position in the result, which starts at 1.
fn at<T>(position: i128, items: &[T]) -> Result<&T> {
    let item = usize::try_from(position - 1).ok().and_then(|number| items.get(number));
    item.map_or_else(|| unsupported(format!("column {position} of the result, which has {}", items.len())), Ok)
}

fn is_only_a_name(expr: &ast::Expr) -> bool {
    match expr {
        ast::Expr::Nested(inner) => is_only_a_name(inner),
        _ => matches!(expr, ast::Expr::Identifier(_)),
    }
}

fn is_literal(expr: &ast::Expr) -> bool {
    if let ast::Expr::Nested(inner) = expr { is_literal(inner) } else { matches!(expr, ast::Expr::Value(_)) }
}

/// The expression for a key in `ORDER BY`, which can also be the position of a column in the result.
fn sorted_by(key: &ast::Expr, scope: &mut AliasScope) -> Result<Expr> {
    match integer(key) {
        Some(position) => Ok(at(position, scope.outputs)?.expr.clone()),
        // Whoever writes `ORDER BY 'name'` means something else.
        None if is_literal(key) => unsupported(format!("sorting by the constant `{key}`, which makes no difference")),
        None => expression(key, scope),
    }
}

/// Nulls come last by default, in both directions. In DataFusion, they come first if the order is descending, but
/// `ORDER BY x DESC LIMIT 10` should return the largest values, and not nulls.
///
/// There's one key for each part of a struct.
fn sort_keys(expr: Expr, options: &ast::OrderByOptions) -> Result<Vec<SortKey>> {
    let descending = match options.sort {
        None | Some(ast::OrderBySort::Asc) => false,
        Some(ast::OrderBySort::Desc) => true,
        Some(ast::OrderBySort::Using(_)) => return unsupported(format!("`ORDER BY ...{options}`")),
    };
    structs::sort_keys(expr, descending, options.nulls_first.unwrap_or(false))
}

/// The same where only a single value is possible.
fn sort_key(expr: Expr, options: &ast::OrderByOptions) -> Result<SortKey> {
    let expr = expr.without_small();
    if expr.is_composite() {
        return unsupported(format!("sorting by {} here", expr.ty));
    }
    Ok(sort_keys(expr, options)?.remove(0))
}

/// The columns that a value is grouped by. Whether a struct is there is one of them, unless it always is.
fn key_columns(key: Expr) -> Result<Vec<Expr>> {
    structs::check(key.ty)?;
    intervals::check_key(key.ty)?;
    if !key.is_composite() {
        return Ok(vec![key]);
    }
    let (columns, constants): (Vec<Expr>, Vec<Expr>) = key.stored().into_iter().partition(|column| types::constant(column).is_none() && !types::is_null(column));
    columns.iter().try_for_each(|column| intervals::check_key(column.ty))?;
    // Without any other, it's still a key.
    Ok(if columns.is_empty() { constants } else { columns })
}

/// The columns of a table with these names and types.
fn columns_of(result: impl IntoIterator<Item = (String, Type)>) -> Vec<Output> {
    let mut count = 0;
    let mut next = |ty: Type| {
        count += 1;
        Expr::column(count - 1, ty)
    };
    result.into_iter().map(|(name, ty)| Output { expr: Expr::each_stored(ty, &mut next), name }).collect()
}

/// What a column in the result is called if it's only a name, also in brackets.
fn name_of(expr: &ast::Expr, scope: &dyn Scope) -> Option<String> {
    let written = match expr {
        ast::Expr::Nested(inner) => return name_of(inner, scope),
        ast::Expr::Identifier(name) => name,
        ast::Expr::CompoundIdentifier(names) => names.last()?,
        _ => return None,
    };
    Some(scope.name_of(expr).unwrap_or_else(|| written.value.clone()))
}

fn output(item: &SelectItem, scope: &mut dyn Scope) -> Result<Columns> {
    let (expr, name) = match item {
        SelectItem::UnnamedExpr(expr) if let Some(name) = name_of(expr, scope) => (expr, name),
        SelectItem::UnnamedExpr(expr) => (expr, outside::without_marks(expr.to_string())),
        SelectItem::ExprWithAlias { expr, alias } => (expr, alias.value.clone()),
        item => return if let Some(star) = Star::of(item)? { star.columns(scope) } else { unsupported(item) },
    };
    if let Some(columns) = unnest::columns(expr, scope)? {
        return Ok(columns);
    }
    Ok(Columns { supported: vec![Output { expr: exact(expr, scope)?, name }], ..Columns::default() })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Aggregate, Arithmetic, Column, ColumnType, Comparison, DAY, ExprKind, Facts, Known, Schema, TextFunction, Type, UnsupportedColumn, Zone, float_order, parse};

    fn plan(sql: &str) -> Result<Query> {
        plan_with(sql, vec![UnsupportedColumn { name: "url".into(), reason: "which is text".into() }])
    }

    fn plan_with(sql: &str, unsupported: Vec<UnsupportedColumn>) -> Result<Query> {
        let columns = [
            ("a", Type::Int32), ("v", Type::Int64), ("d", Type::Date), ("price", decimal(9, 2)), ("tax", decimal(18, 4)), ("small", Type::Float32),
            ("large", Type::Float64), ("t", Type::Timestamp), ("name", Type::Text),
        ];
        let (names, columns): (Vec<&str>, Vec<Column>) = columns.map(|(name, ty)| (name, Column::any(ty, false))).into_iter().unzip();
        parse(sql, |table| {
            assert_eq!(table, "ints");
            Ok(Schema { unsupported: unsupported.clone(), ..Schema::new(names.clone(), Facts::exact(10, columns.clone())) })
        })
    }

    fn decimal(digits: u8, scale: u8) -> Type {
        Type::Decimal { digits, scale }
    }

    /// What the query does with the table and with the groups, and which columns it picks at the end.
    struct Parts {
        filter: Option<Expr>,
        keys: Vec<Expr>,
        aggregates: Vec<Aggregate>,
        having: Option<Expr>,
        columns: Vec<Expr>,
    }

    fn parts(sql: &str) -> Parts {
        let filter = |plan: Plan| match plan {
            Plan::Filter { input, predicate } => (*input, Some(predicate)),
            plan => (plan, None),
        };
        let Plan::Project { input, columns } = plan(sql).unwrap().plan else { panic!("{sql}") };
        let (Plan::Aggregate { input, keys, aggregates, .. }, having) = filter(*input) else { panic!("{sql}") };
        Parts { filter: filter(*input).1, keys, aggregates, having, columns }
    }

    fn int(number: usize) -> Expr {
        Expr::column(number, Type::Int32)
    }

    fn long(number: usize) -> Expr {
        Expr::column(number, Type::Int64)
    }

    fn compare(op: Comparison, left: Expr, constant: i64) -> Option<Expr> {
        let right = Expr::constant(constant, left.ty);
        Some(Expr::compare(op, left, right))
    }

    fn comparison(sql: &str) -> (Comparison, i64) {
        let filter = parts(&format!("SELECT count(*) FROM ints WHERE {sql}")).filter.unwrap();
        let ExprKind::Compare { op, right, .. } = filter.kind else { panic!("{sql}") };
        let ExprKind::Constant(constant) = right.kind else { panic!("{sql}") };
        (op, constant)
    }

    #[test]
    fn names_and_aggregates() {
        let sql = "select SUM(V), count(*) as n, sum(a), sum(v) from ints";
        assert_eq!(plan(sql).unwrap().names, ["SUM(V)", "n", "sum(a)", "sum(v)"]);
        let parts = parts(sql);
        assert_eq!(parts.aggregates, [Aggregate::Sum(long(1)), Aggregate::CountRows, Aggregate::Sum(int(0))]);
        assert_eq!(parts.columns, [long(0), long(1), long(2), long(0)]);
    }

    #[test]
    fn groups() {
        let all = parts("select count(*), A, sum(v) from ints where v > 5 group by v, a, V having sum(a) < 3000000000");
        assert_eq!(all.filter, compare(Comparison::Gt, long(1), 5));
        assert_eq!(all.keys, [long(1), int(0)]);
        assert_eq!(all.aggregates, [Aggregate::CountRows, Aggregate::Sum(long(1)), Aggregate::Sum(int(0))]);
        assert_eq!(all.having, compare(Comparison::Lt, long(4), 3_000_000_000));
        assert_eq!(all.columns, [long(2), int(1), long(3)]);
        // Keys keep their own type.
        let filter = parts("select v from ints group by a, v having 3000000000 > a").filter;
        assert_eq!(filter, compare(Comparison::Le, int(0), i32::MAX as i64));
        assert!(matches!(plan("select a, count(*) from ints group by v"), Err(Error::NotGrouped(_))));
        assert!(matches!(plan("select a, count(*) from ints"), Err(Error::NotGrouped(_))));
        assert!(matches!(plan("select v from ints group by v having a = 1"), Err(Error::NotGrouped(_))));
        assert!(matches!(plan("select count(*) from ints group by b"), Err(Error::UnknownColumn(_))));
        assert!(matches!(plan("select a from ints having a > 1"), Err(Error::NotGrouped(_))));
        assert!(matches!(plan("select a from ints order by count(*)"), Err(Error::NotGrouped(_))));
        assert!(matches!(plan("select count(*) from ints order by a"), Err(Error::NotGrouped(_))));
    }

    /// What the query sorts by, with whether it's descending and nulls come first, and the plan below that.
    fn sorted(sql: &str) -> (Vec<(Expr, bool, bool)>, Plan) {
        let Plan::Project { input, .. } = plan(sql).unwrap().plan else { panic!("{sql}") };
        let Plan::Sort { input, keys, .. } = *input else { panic!("{sql}") };
        (keys.into_iter().map(|key| (key.expr, key.descending, key.nulls_first)).collect(), *input)
    }

    #[test]
    fn rows() {
        let Query { plan, names, .. } = plan("select V, a as x, v from ints where a < 5 limit 10 offset 3").unwrap();
        assert_eq!(names, ["v", "x", "v"]);
        let Plan::Project { input, columns } = plan else { panic!() };
        assert_eq!(columns, [long(1), int(0), long(1)]);
        let Plan::Limit { input, offset: 3, rows: Some(10) } = *input else { panic!("{input:?}") };
        let Plan::Filter { input, .. } = *input else { panic!("{input:?}") };
        assert!(matches!(*input, Plan::Scan { .. }));
    }

    #[test]
    fn sorting() {
        let keys = |sql| sorted(sql).0;
        let up = |expr| (expr, false, false);
        assert_eq!(keys("select a from ints order by a, v desc, 1 desc nulls first"), [up(int(0)), (long(1), true, false), (int(0), true, true)]);
        assert_eq!(keys("select v, a from ints order by all desc"), [(long(1), true, false), (int(0), true, false)]);
        // If a name is all there is, an alias is meant before a column of the table.
        let less = |expr: Expr| up(compare(Comparison::Lt, expr, 5).unwrap());
        assert_eq!(keys("select a as v from ints order by v"), [up(int(0))]);
        assert_eq!(keys("select a as v from ints order by ((v))"), [up(int(0))]);
        // In larger expressions, it's the column. As in PostgreSQL and DuckDB, unless there's only an alias.
        assert_eq!(keys("select a as v from ints order by v < 5"), [less(long(1))]);
        assert_eq!(keys("select a as x from ints order by x < 5"), [less(int(0))]);
        assert!(matches!(plan("select sum(v) as v from ints group by a order by v + 1"), Err(Error::NotGrouped(_))));
        assert_eq!(keys("select a as x from ints order by X, v"), [up(int(0)), up(long(1))]);
        assert!(matches!(plan("select a as x from ints order by y"), Err(Error::UnknownColumn(_))));

        // Aggregates don't have to be part of the result.
        let (keys, input) = sorted("select a, count(*) as n from ints group by a order by n desc, sum(v), a");
        assert_eq!(keys, [(long(1), true, false), up(long(2)), up(int(0))]);
        let Plan::Aggregate { aggregates, .. } = input else { panic!("{input:?}") };
        assert_eq!(aggregates, [Aggregate::CountRows, Aggregate::Sum(long(1))]);
    }

    /// Before the result exists, a name means a column of the table first.
    #[test]
    fn aliases_and_positions_of_groups() {
        let query = |sql| {
            let Parts { keys, having, filter, .. } = parts(sql);
            (keys, having.or(filter))
        };
        assert_eq!(query("select a as x, count(*) as n from ints group by X having n > 5").0, [int(0)]);
        assert_eq!(query("select a as x, count(*) as n from ints group by 1 having n > 5").1, compare(Comparison::Gt, long(1), 5));
        assert_eq!(query("select a as v, count(*) from ints group by v, a having v > 5"), (vec![long(1), int(0)], compare(Comparison::Gt, long(1), 5)));
        let all = |sql| plan_with(sql, vec![]).map(|query| query.plan);
        let Ok(Plan::Project { columns, .. }) = all("select * from ints group by v, a, tax, d, price, small, large, t, name") else { panic!() };
        assert_eq!(columns, [int(1), long(0), Expr::column(3, Type::Date), Expr::column(4, decimal(9, 2)), Expr::column(2, decimal(18, 4)), Expr::column(5, Type::Float32), Expr::column(6, Type::Float64), Expr::column(7, Type::Timestamp), Expr::column(8, Type::Text)]);
        assert!(matches!(all("select * from ints group by v"), Err(Error::NotGrouped(name)) if name == "a"));
        let Ok(Plan::Project { columns, .. }) = all("select *, a from ints") else { panic!() };
        assert_eq!(columns, [int(0), long(1), Expr::column(2, Type::Date), Expr::column(3, decimal(9, 2)), Expr::column(4, decimal(18, 4)), Expr::column(5, Type::Float32), Expr::column(6, Type::Float64), Expr::column(7, Type::Timestamp), Expr::column(8, Type::Text), int(0)]);
        assert!(matches!(plan("select a, count(*) as v from ints group by a having v > 5"), Err(Error::NotGrouped(_))));

        let sum = Expr::arithmetic(Arithmetic::Add, int(0), Expr::constant(1, Type::Int32), Type::Int32);
        for sql in ["group by a + 1 having a + 1 > 5", "group by x having x > 5", "group by 1 having X > 5", "group by (a + 1) having x > 5"] {
            let Parts { keys, filter, .. } = parts(&format!("select a + 1 as x, count(*) from ints {sql}"));
            assert_eq!((keys, filter), (vec![sum.clone()], compare(Comparison::Gt, sum.clone(), 5)), "{sql}");
        }
        // Other positions are only possible for constants.
        assert_eq!(query("select 7, count(*) from ints group by 1 having count(*) > 5").0, [Expr::constant(7, Type::Int32)]);
    }

    #[test]
    fn distinct_values() {
        let distinct = |aggregate| Aggregate::Distinct(Box::new(aggregate));
        let query = "select count(DISTINCT a), sum(distinct a), count(a), avg(distinct v), count(distinct a), min(distinct a), max(a) from ints";
        assert_eq!(plan(query).unwrap().names[0], "count(DISTINCT a)");
        let expected = [
            distinct(Aggregate::Count(int(0))), distinct(Aggregate::Sum(int(0))), Aggregate::Count(int(0)), distinct(Aggregate::Average(long(1))),
            Aggregate::Min(int(0)), Aggregate::Max(int(0)),
        ];
        let all = parts(query);
        assert_eq!(all.aggregates, expected);
        assert_eq!(all.columns[4], long(0));

        // The rows of the result are groups.
        let all = parts("select distinct v, a + 1 as x, v from ints where a < 5");
        let sum = Expr::arithmetic(Arithmetic::Add, int(0), Expr::constant(1, Type::Int32), Type::Int32);
        assert_eq!((all.keys, all.aggregates, all.having), (vec![long(1), sum], vec![], None));
        assert_eq!((all.filter, all.columns), (compare(Comparison::Lt, int(0), 5), vec![long(0), int(1), long(0)]));
        // They can be sorted by whatever follows from the result.
        let (keys, _) = sorted("select distinct a + 1 as x, name from ints order by x * 2 desc, a + 1, length(name)");
        let keys: Vec<Expr> = keys.into_iter().map(|key| key.0).collect();
        let name = Expr::column(1, Type::Text);
        assert_eq!(keys, [Expr::arithmetic(Arithmetic::Multiply, int(0), Expr::constant(2, Type::Int32), Type::Int32), int(0), Expr::of_text(TextFunction::Characters, name)]);

        // Groups can be grouped again, but a single row is always different.
        let all = plan("select distinct count(*) from ints group by a having count(*) > 1 limit 5").unwrap().plan;
        let Plan::Project { input, columns } = all else { panic!() };
        assert_eq!(columns, [long(0)]);
        let Plan::Limit { input, .. } = *input else { panic!("{input:?}") };
        let Plan::Aggregate { input, keys, .. } = *input else { panic!("{input:?}") };
        assert_eq!(keys, [long(1)]);
        assert!(matches!(*input, Plan::Filter { input, .. } if matches!(&*input, Plan::Aggregate { keys, .. } if *keys == [int(0)])));
        let once = |sql: &str| plan(sql).unwrap().plan;
        assert_eq!(once("select distinct count(*) as n, sum(a) from ints having count(*) > 1 order by n"), once("select count(*) as n, sum(a) from ints having count(*) > 1"));
    }

    #[test]
    fn limits() {
        let limit = |sql: &str| {
            let Plan::Project { input, .. } = plan(&format!("select a from ints {sql}")).unwrap().plan else { panic!("{sql}") };
            let Plan::Limit { offset, rows, .. } = *input else { panic!("{sql}") };
            (offset, rows)
        };
        assert_eq!(limit("limit 0"), (0, Some(0)));
        assert_eq!(limit("offset 7"), (7, None));
        assert_eq!(limit("limit null offset null"), (0, None));
        assert_eq!(limit("limit (5000000000) offset 1"), (1, Some(5_000_000_000)));
        assert_eq!(limit("limit 1 + 2 * 3 offset 5 - 5"), (0, Some(7)));
        assert_eq!(limit("fetch first 5 rows only"), (0, Some(5)));
        assert_eq!(limit("offset 1 row fetch next row only"), (1, Some(1)));
        assert_eq!(limit("fetch first 0 rows only offset 2 rows"), (2, Some(0)));
    }

    #[test]
    fn constants_out_of_range() {
        assert_eq!(comparison("a < 5"), (Comparison::Lt, 5));
        assert_eq!(comparison("(-5 < a)"), (Comparison::Gt, -5));
        assert_eq!(comparison("a < 3000000000"), (Comparison::Le, i32::MAX as i64));
        assert_eq!(comparison("a = 3000000000"), (Comparison::Gt, i32::MAX as i64));
        assert_eq!(comparison("a <> -3000000000"), (Comparison::Ge, i32::MIN as i64));
        assert_eq!(comparison("v >= -9223372036854775808"), (Comparison::Ge, i64::MIN));
        assert_eq!(comparison("v > 9223372036854775808"), (Comparison::Gt, i64::MAX));
    }

    /// In a filter, some conditions are the same as simpler ones, whose statistics can tell that no row passes.
    #[test]
    fn conditions_that_are_never_null() {
        assert_eq!(comparison("a is not distinct from 5"), (Comparison::Eq, 5));
        assert_eq!(comparison("(5 is not distinct from a) is true"), (Comparison::Eq, 5));
        assert_eq!(comparison("((a < 5) is true) is true"), (Comparison::Lt, 5));
        let filter = |sql: &str| parts(&format!("SELECT count(*) FROM ints WHERE {sql}")).filter.unwrap();
        assert_eq!(filter("a is distinct from 5"), Expr::compare(Comparison::Ne, int(0), Expr::constant(5, Type::Int32)).or(int(0).is_null()));
        assert_eq!(filter("a is not distinct from null"), int(0).is_null());
        assert_eq!(filter("null is distinct from a"), int(0).is_present());
    }

    /// The type of an expression over the table's columns.
    fn type_of(sql: &str) -> Type {
        let Aggregate::Max(value) = &parts(&format!("SELECT max({sql}) FROM ints")).aggregates[0] else { panic!("{sql}") };
        // How many bits it has is up to the planner, and nobody sees that.
        if let Type::LargeDecimal { digits, scale } = value.ty { decimal(digits, scale) } else { value.ty }
    }

    /// Mostly as in DuckDB. `typeof` says what its types are.
    #[test]
    fn types_of_results() {
        for (sql, ty) in [
            ("a + 1", Type::Int32),
            ("a * a", Type::Int32),
            ("a + 3000000000", Type::Int64),
            ("a - v", Type::Int64),
            ("-a", Type::Int32),
            ("a + -2147483648", Type::Int64),
            ("price + price", decimal(10, 2)),
            ("price + a", decimal(13, 2)),
            ("price + v", decimal(22, 2)),
            ("price + tax", decimal(19, 4)),
            ("price * price", decimal(18, 4)),
            ("price * 0.5", decimal(11, 3)),
            ("price * a", decimal(19, 2)),
            ("price * v", decimal(28, 2)),
            ("tax * tax * tax * tax", decimal(38, 16)),
            ("tax * tax * tax * tax * tax", decimal(38, 20)),
            ("1 - price", decimal(13, 2)),
            ("a + 1.5", decimal(12, 1)),
            ("-price", decimal(9, 2)),
            ("d + 1", Type::Date),
            ("v + d", Type::Date),
            ("d - 1", Type::Date),
            ("d - d", Type::Int64),
            ("d + interval '1' day", Type::Date),
            ("cast(a as date)", Type::Date),
            ("cast(d as bigint)", Type::Int64),
            ("cast(a as decimal)", decimal(18, 3)),
            ("price::decimal(18, 4)", decimal(18, 4)),
            ("a > 1", Type::Boolean),
            ("a is null", Type::Boolean),
            ("a // 2", Type::Int32),
            ("a // v", Type::Int64),
            ("a % v", Type::Int64),
            ("price % 2", decimal(12, 2)),
            ("price % price", decimal(9, 2)),
            ("price % 0.001", decimal(10, 3)),
            ("a / 2", Type::Float64),
            ("price / price", Type::Float64),
            ("1e3", Type::Float64),
            ("small + 1.5", Type::Float32),
            ("small * a", Type::Float32),
            ("price - small", Type::Float32),
            ("small / v", Type::Float32),
            ("small % small", Type::Float32),
            ("-small", Type::Float32),
            ("small + 1e3", Type::Float64),
            ("small + large", Type::Float64),
            ("a / large", Type::Float64),
            ("large::real", Type::Float32),
            ("cast(a > 1 as double)", Type::Float64),
            ("cast('nan' as float)", Type::Float32),
            ("price::int", Type::Int32),
            ("case when a > 1 then a else 1.5 end", decimal(11, 1)),
            ("case when a > 1 then price else a end", decimal(12, 2)),
            ("case when a > 1 then v else tax end", decimal(23, 4)),
            ("case a when 1 then small when 2 then a end", Type::Float32),
            ("case when a > 1 then small else large end", Type::Float64),
            ("case when a > 1 then d else t end", Type::Timestamp),
            ("case when a > 1 then '1994-01-01' else d end", Type::Date),
            ("case when a > 1 then 'x' else null end", Type::Text),
            ("coalesce(a, null, v)", Type::Int64),
            ("nullif(a, 1.5)", Type::Int32),
            ("substring('text' from 2)", Type::Text),
            ("t + interval '1' day", Type::Timestamp),
            ("d - interval '1' month", Type::Date),
            // In DuckDB, both of these are timestamps.
            ("d + interval '1' hour", Type::Timestamp),
            ("t::date", Type::Date),
            ("d::timestamp", Type::Timestamp),
            ("epoch_ms(a)", Type::Timestamp),
            ("make_timestamp(v)", Type::Timestamp),
            ("extract(minute from t)", Type::Int64),
            ("date_part('week', d)", Type::Int64),
            ("date_trunc('month', d)", Type::Timestamp),
            ("date_trunc('hour', t)", Type::Timestamp),
        ] {
            assert_eq!(type_of(sql), ty, "{sql}");
        }
        let all = parts("select sum(price), avg(price), sum(a), min(d), count(d), sum(a < 1), sum(small), avg(small), min(small) from ints");
        let types: Vec<Type> = all.aggregates.iter().map(|aggregate| aggregate.ty()).collect();
        assert_eq!(types, [decimal(38, 2), Type::Float64, Type::Int64, Type::Date, Type::Int64, Type::Int64, Type::Float64, Type::Float64, Type::Float32]);
    }

    #[test]
    fn constants_are_calculated() {
        let constant = |sql: &str| match parts(&format!("SELECT min({sql}) FROM ints")).aggregates.swap_remove(0) {
            Aggregate::Min(value) => value,
            _ => panic!("{sql}"),
        };
        assert_eq!(constant("(0.06 - 0.01)"), Expr::constant(5, decimal(4, 2)));
        assert_eq!(constant("(date '1994-01-01' + interval '1' year)"), Expr::constant(9131, Type::Date));
        assert_eq!(constant("(interval '1 month' + (date '2020-01-31' - 0))"), Expr::constant(18_321, Type::Date));
        let timestamp = |number| Expr::constant(number, Type::Timestamp);
        assert_eq!(constant("(timestamp '1970-02-28 10:00' + interval '1 month -2 days 90 minutes')"), timestamp(84 * DAY + DAY / 48 * 23));
        assert_eq!(constant("('1970-01-02T00:00:01.5'::timestamp - interval 1 second)"), timestamp(DAY + 500_000));
        // After the months, it's out of range for nanoseconds, or on another day.
        let nanos = |text: &str| Expr::constant(dates::timestamp_ns(text).unwrap(), Type::TimestampNs);
        for (sql, expected) in [
            ("'2261-05-20' + interval '1 year -40 days 5 hours'", "2262-04-10 05:00:00"),
            ("'1678-09-20 23:00:00' - interval '1 year -5 hours'", "1677-09-21 04:00:00"),
            ("'1970-01-31 23:00:00' + interval '1 month 5 hours'", "1970-03-01 04:00:00"),
            ("'1970-01-31 01:00:00' + interval '1 month -5 hours'", "1970-02-27 20:00:00"),
        ] {
            assert_eq!(constant(&format!("(timestamp_ns {sql})")), nanos(expected), "{sql}");
        }
        assert_eq!(constant("(date '1970-01-02' + interval '1' hour)"), timestamp(DAY + DAY / 24));
        assert_eq!(constant("make_timestamp(-1)::date"), Expr::constant(-1, Type::Date));
        assert_eq!(constant("epoch_ms(-1)"), timestamp(-1000));
        assert_eq!(constant("date_trunc('week', timestamp '1970-01-01 10:00')"), timestamp(-3 * DAY));
        for (sql, expected) in [
            ("year", 1969), ("QUARTER", 4), ("months", 12), ("week", 1), ("day", 31), ("dow", 3), ("isodow", 3), ("doy", 365), ("hour", 23), ("minutes", 58), ("second", 57),
        ] {
            assert_eq!(constant(&format!("date_part('{sql}', timestamp '1969-12-31 23:58:57.9')")), Expr::constant(expected, Type::Int64), "{sql}");
        }
        assert_eq!(constant("substring('text', 2, 2)"), Expr::text(b"ex"));
        assert_eq!(constant("length('täxt')"), Expr::constant(4, Type::Int64));
        assert_eq!(constant("(-(2) * 3 + 1)"), Expr::constant(-5, Type::Int32));
        assert_eq!(constant("1::decimal(5, 2)"), Expr::constant(100, decimal(5, 2)));
        assert_eq!(constant("0::decimal(38, 20)"), Expr::constant(0, decimal(38, 20)));
        assert_eq!(constant("1::decimal(38, 20)").ty, Type::LargeDecimal { digits: 38, scale: 20 });
        // These fail, but only if there are rows.
        assert!(matches!(constant("(2147483647 + 1)").kind, ExprKind::Arithmetic { op: Arithmetic::Add, .. }));
        assert!(matches!(constant("(1 % 0)").kind, ExprKind::Arithmetic { op: Arithmetic::Remainder, .. }));
        assert!(matches!(constant("cast(1e300 as float)").kind, ExprKind::Convert(_)));
        for (sql, expected) in [
            ("(5 / 2)", 2.5),
            ("(1 / 0)", f64::INFINITY),
            ("(0.3 / 0.1)", 3.0),
            ("(1.5 / 100)", 0.015),
            ("(1e3 - 1)", 999.0),
            ("(-7.5e0 % 2)", -1.5),
            ("cast(' -Infinity' as double)", f64::NEG_INFINITY),
            ("(2.5::real * 2)::double", 5.0),
        ] {
            assert_eq!(constant(sql), Expr::constant(expected.to_bits() as i64, Type::Float64), "{sql}");
        }
        let numbers = [
            ("2.5e0", "int", 2), ("3.5e0", "bigint", 4), ("2.5", "int", 3), ("-2.5", "int", -3), ("2.4999", "int", 2), ("(-7 // 2)", "int", -3), ("(-7 % 3)", "int", -1),
            ("(0.125e0 * 100)", "decimal(3, 0)", 13), ("2.5e0", "decimal(3, 0)", 3), ("1.25", "decimal(3, 1)", 13),
        ];
        for (sql, ty, expected) in numbers {
            let ExprKind::Constant(actual) = constant(&format!("cast({sql} as {ty})")).kind else { panic!("{sql}") };
            assert_eq!(actual, expected, "{sql} as {ty}");
        }
    }

    /// Constants move to the other side of a comparison. Then they are given the scale of the column.
    /// What's known about local times becomes conditions about the moments themselves. Only close to where clocks change, there can be several stretches.
    #[test]
    fn comparisons_with_moments() {
        use Comparison::*;
        let ty = Type::TimestampTz(Zone::named("Europe/Warsaw").unwrap());
        let schema = Schema::new(["m", "t"], Facts::exact(10, vec![Column::any(ty, false), Column::any(Type::Timestamp, false)]));
        // The times are in UTC.
        let is = |column: usize, op: Comparison, time: &str| compare(op, Expr::column(column, [ty, Type::Timestamp][column]), dates::timestamp(time).unwrap()).unwrap();
        let day = |start: &str, end: &str| is(0, Ge, start).and(is(0, Lt, end));
        for (sql, expected) in [
            ("m >= '2024-07-01'", is(0, Ge, "2024-06-30 22:00")),
            ("m < timestamp '2024-01-01 12:00'", is(0, Lt, "2024-01-01 11:00")),
            ("m::timestamp > '2024-01-01 12:00'", is(0, Ge, "2024-01-01 11:00:00.000001")),
            ("m::date = '2024-07-01'", day("2024-06-30 22:00", "2024-07-01 22:00")),
            // 25 and 23 hours.
            ("m::date = '2024-10-27'", day("2024-10-26 22:00", "2024-10-27 23:00")),
            ("date_trunc('day', m) = '2024-03-31'", day("2024-03-30 23:00", "2024-03-31 22:00")),
            ("date_trunc('month', m) = '2024-03-01'", day("2024-02-29 23:00", "2024-03-31 22:00")),
            ("date_trunc('hour', m) = '2024-07-01 12:00'", day("2024-07-01 10:00", "2024-07-01 11:00")),
            ("extract(year from m) < 2024", is(0, Lt, "2023-12-31 23:00")),
            ("m + interval '1 day' >= '2024-10-27 12:00'", is(0, Ge, "2024-10-26 10:00")),
            ("m at time zone 'America/New_York' < '2024-07-01 12:00'", is(0, Lt, "2024-07-01 16:00")),
            ("t at time zone 'Europe/Warsaw' <= timestamptz '2024-07-01 12:00+00'", is(1, Lt, "2024-07-01 14:00:00.000001")),
            // It's skipped, so it's the same as three o'clock.
            ("m::timestamp >= '2024-03-31 02:30'", is(0, Ge, "2024-03-31 01:00")),
            // It comes twice.
            ("m::timestamp >= '2024-10-27 02:30'", is(0, Ge, "2024-10-27 00:30").and(is(0, Lt, "2024-10-27 01:00").or(is(0, Ge, "2024-10-27 01:30")))),
            ("m::timestamp < '2024-10-27 02:30'", is(0, Lt, "2024-10-27 00:30").or(is(0, Ge, "2024-10-27 01:00").and(is(0, Lt, "2024-10-27 01:30")))),
        ] {
            let query = parse(&format!("SELECT count(*) FROM ints WHERE {sql}"), |_| Ok::<_, Error>(schema.clone())).unwrap();
            let Plan::Project { input, .. } = query.plan else { panic!("{sql}") };
            let Plan::Aggregate { input, .. } = *input else { panic!("{sql}") };
            let Plan::Filter { predicate, .. } = *input else { panic!("{sql}") };
            assert_eq!(predicate, expected, "{sql}");
        }
    }

    #[test]
    fn comparisons_with_constants() {
        use Comparison::*;
        for (sql, expected) in [
            ("a + 1 < 5", (Lt, 4)),
            ("5 > 1 + a", (Lt, 4)),
            ("a - 7 >= 5", (Ge, 12)),
            ("1 - a < 5", (Gt, -4)),
            ("a * 2 = 10", (Eq, 5)),
            ("a * -2 < 10", (Gt, -5)),
            ("a * 2 + 1 <= 11", (Le, 5)),
            ("a // 10 >= 2", (Ge, 20)),
            ("a // 10 > -2", (Ge, -19)),
            ("a // 10 <= 0", (Lt, 10)),
            // It's the same for all values, or the constant isn't moved.
            ("a * 2 = 11", (Lt, i32::MIN as i64)),
            ("a * 2 <> 11", (Ge, i32::MIN as i64)),
            // If there's no such whole number, it's rounded down.
            ("a * 2 < 11", (Le, 5)),
            ("a * 2 >= 11", (Gt, 5)),
            ("a * 2 > -11", (Gt, -6)),
            ("a * -2 <= 11", (Gt, -6)),
            ("a * -2 > 11", (Le, -6)),
            ("7 - a * 2 < 0", (Gt, 3)),
            ("a * 0 = 0", (Eq, 0)),
            ("a - 1 < 2147483647", (Le, i32::MAX as i64)),
            ("a < 1.5", (Le, 1)),
            ("a >= -1.5", (Gt, -2)),
            ("a = 1.5", (Lt, i32::MIN as i64)),
            ("a = 2.0", (Eq, 2)),
            ("price > 5", (Gt, 500)),
            ("price <= 1.005", (Le, 100)),
            ("price <> 1.005", (Ge, i32::MIN as i64)),
            ("d >= '1994-01-01'", (Ge, 8766)),
            ("'1994-01-01' < d", (Gt, 8766)),
            ("d < date '1994-01-01' + interval '1' year", (Lt, 9131)),
            ("d + interval '1' day > '1994-01-02'", (Gt, 8766)),
            ("d - interval '1' month >= '1993-12-01'", (Ge, 8766)),
            ("date '1994-01-11' - d < 10", (Gt, 8766)),
            ("date_diff('day', d, '1994-01-11') < 10", (Ge, 8767)),
            ("date_diff('month', '1994-01-20', d) >= 0", (Ge, 8766)),
            ("date_trunc('week', d) >= '1994-01-03'", (Ge, 8768)),
            ("date_trunc('decade', d) < '1990-01-01'", (Lt, 7305)),
            ("last_day(d) < '1994-01-31'", (Lt, 8766)),
            ("extract(epoch from t) < 86400", (Lt, DAY)),
            ("extract(epoch from d) >= 757382400", (Ge, 8766)),
            ("a / 10 > 5", (Ge, 51)),
            ("price / 2 <= 2.5", (Lt, 501)),
            ("a::bigint < 7", (Lt, 7)),
            ("t - timestamp '1970-01-02' <= interval '1 hour'", (Le, DAY + DAY / 24)),
            ("t - interval '1 hour' < '1970-01-02'", (Lt, DAY + DAY / 24)),
            ("timestamp '1970-01-02' - t < interval '1 day'", (Gt, 0)),
            ("time_bucket(interval '15 minutes', t) >= '1970-01-01 00:10'", (Ge, DAY / 96)),
            ("time_bucket(interval '1 day', t, interval '1 hour') > '1970-01-01'", (Ge, DAY / 24)),
            ("t >= '1970-01-02'", (Ge, DAY)),
            ("date '1970-01-02' > t", (Lt, DAY)),
            // Neither the units nor what's cut off makes a difference.
            ("d < timestamp '1970-01-03 10:00'", (Le, 2)),
            ("d > timestamp '1970-01-03 10:00'", (Gt, 2)),
            ("d <= timestamp '1970-01-03'", (Le, 2)),
            ("d = timestamp '1970-01-03'", (Eq, 2)),
            ("t::date <= '1970-01-03'", (Lt, 3 * DAY)),
            ("epoch_ms(v * 1000) >= '1970-01-03'", (Ge, 2 * 86_400)),
            ("date_trunc('hour', t) > '1970-01-01 02:30'", (Ge, 3 * DAY / 24)),
            ("extract(year from d) >= 1971", (Ge, 365)),
            ("date_trunc('month', d) < '1970-02-02'", (Lt, 59)),
            // The same goes for floats, so that statistics can be used.
            ("a < 1e3", (Lt, 1000)),
            ("a <= 1.5e0", (Lt, 2)),
            ("1.5e0 < a + 1", (Ge, 1)),
            ("a = 7e0", (Eq, 7)),
            ("a <> 7e0", (Ne, 7)),
            ("a > 1e300", (Gt, i32::MAX as i64)),
            ("a < 'nan'::double", (Le, i32::MAX as i64)),
            ("a >= '-inf'::double", (Ge, i32::MIN as i64)),
            // There's no float that is exactly 0.1, but the closest one is the same for both sides.
            ("price = 1e-1", (Eq, 10)),
            ("price < 1e-1", (Lt, 10)),
        ] {
            assert_eq!(comparison(sql), expected, "{sql}");
        }
        assert_eq!(parts("SELECT count(*) FROM ints WHERE year(d) = 1970").filter, parts("SELECT count(*) FROM ints WHERE d >= '1970-01-01' AND d < '1971-01-01'").filter);
        // Several numbers become the same float.
        let filter = |sql: &str| parts(&format!("SELECT count(*) FROM ints WHERE {sql}")).filter.unwrap();
        assert_eq!(filter("v = 9007199254740992e0"), filter("v >= 9007199254740992 AND v < 9007199254740994"));
        assert_eq!(filter("a <> 1.5e0"), filter("a < 2 OR a >= 2"));
        let order = |float: f32| float_order(float.to_bits() as i32 as i64, ColumnType::Int32);
        assert_eq!(comparison("small = 0.1"), (Eq, order(0.1)));
        assert_eq!(comparison("small < 0"), (Lt, 0));
        // 0.1 with 64 bits is between two floats with 32.
        assert_eq!(comparison("small > 1e-1"), (Ge, order(0.1)));
        assert_eq!(comparison("small <= 1e-1"), (Lt, order(0.1)));
        assert_eq!(comparison("small >= 'NaN'"), (Ge, order(f32::INFINITY) + 1));
        assert_eq!(comparison("small < 1e300"), (Lt, order(f32::INFINITY)));
        assert_eq!(comparison("large = 0.1"), (Eq, 0.1f64.to_bits() as i64));
    }

    #[test]
    fn conditions() {
        let filter = |sql: &str| parts(&format!("SELECT count(*) FROM ints WHERE {sql}")).filter.unwrap();
        assert_eq!(filter("a BETWEEN 1 AND 5"), filter("a >= 1 AND a <= 5"));
        assert_eq!(filter("a NOT BETWEEN 1 AND 5"), filter("a >= 1 AND a <= 5").negated());
        assert_eq!(filter("NOT a < 5"), filter("a >= 5"));
        assert_eq!(filter("NOT (NOT (a < 5 OR a > 7))"), filter("a < 5 OR a > 7"));
        assert_eq!(filter("a = 7 OR 3 = a OR a IN (5, 7)"), filter("a IN (3, 5, 7)"));
        let list = |sql: &str| {
            let ExprKind::In { list, .. } = filter(sql).kind else { panic!("{sql}") };
            list
        };
        assert_eq!(*list("a IN (6, -1, 6, 1.5, 2.0, 99999999999999999999999)"), [-1, 2, 6]);
        assert_eq!(*list("price IN (1, 0.5, 0.005)"), [50, 100]);
        assert_eq!(*list("d IN ('1970-01-02', date '1970-01-01')"), [0, 1]);
        assert_eq!(*list("t IN ('1970-01-02', date '1970-01-01')"), [0, DAY]);
    }

    #[test]
    fn conditions_on_text() {
        let schema = Schema::unknown([("s", Type::Text), ("t", Type::Text), ("a", Type::Int32)].map(|(name, ty)| (name.to_string(), ty)));
        let filter = |sql: &str| {
            let plan = parse(&format!("SELECT a FROM x WHERE {sql}"), |_| Ok::<_, Error>(schema.clone()))?.plan;
            let Plan::Project { input, .. } = plan else { panic!("{sql}") };
            let Plan::Filter { predicate, .. } = *input else { panic!("{sql}") };
            Ok::<_, Error>(predicate)
        };
        let same = |a: &str, b: &str| assert_eq!(filter(a).unwrap(), filter(b).unwrap(), "{a} and {b}");
        same("s BETWEEN 'a' AND 'c'", "s >= 'a' AND 'c' >= s");
        same("s >= 'a' AND s > 'a' AND s < 'd' AND s < 'c'", "s > 'a' AND s < 'c'");
        same("s LIKE 'a\\%'", "s = 'a%'");
        same("s NOT LIKE 'a!_' ESCAPE '!'", "s <> 'a_'");
        same("s LIKE 'a%%_'", "s ~~ 'a%_'");
        same("s ILIKE 'ab%'", "s ~~* 'Ab%'");
        same("s LIKE 'a%' = (a > 1)", "(s LIKE 'a%') = (a > 1)");
        same("s ~ 'a' || '+'", "regexp_matches(s, 'a+')");
        same("s !~* 'a+'", "NOT regexp_matches(s, 'a+', 'i')");
        same("s ~ '^a%'", "s LIKE 'a\\%%'");
        same("s !~ 'a_$'", "s NOT LIKE '%a\\_'");
        same("s ~ '^a$'", "s = 'a'");
        // A pattern that turns out to be a constant is one.
        same("s ~ lower('A+')", "regexp_matches(s, 'a+')");
        same("s ~* t", "regexp_matches(s, t, 'i')");
        same("regexp_extract(s, lower('A(B)'), 1) = 'b'", "regexp_extract(s, 'a(b)', 1) = 'b'");
        same("starts_with(s, 'a_')", "s LIKE 'a\\_%'");
        same("suffix(s, 'a%')", "s LIKE '%a\\%'");
        same("contains(s, t || 'a')", "contains(s, t || upper('') || 'a')");
        // Numbers have no wildcards, so nothing has to be checked.
        same("s LIKE '%\\_' || a || '%'", "contains(s, '_' || a)");
        same("s LIKE a || '%'", "starts_with(s, a || '')");
        same("s ILIKE '%A' || a", "ends_with(lower(s), 'a' || a)");
        same("s LIKE a || ''", "s LIKE '' || a || '' ESCAPE '$'");
        same("s LIKE NULL", "NULL LIKE s");
        same("s IN ('b', 'a', 'b')", "s IN ('a', 'b')");
        same("s IN ('a')", "s = 'a'");
        same("NOT s < t", "s >= t");
        same("len(s) = 1", "Character_Length(s) = 1");
        // Functions of a `CASE` are about each of its values.
        same("CASE WHEN a > 1 THEN s ELSE 'b' END = 'a'", "CASE WHEN a > 1 THEN s = 'a' ELSE false END");
        same("length(coalesce(s, t)) = 1", "CASE WHEN s IS NOT NULL THEN length(s) ELSE length(t) END = 1");
        same("CASE WHEN a > 1 THEN s ELSE 'b' END < t", "CASE WHEN a > 1 THEN s < t ELSE t > 'b' END");
        same("CASE a WHEN 1 THEN true WHEN 2 THEN false END", "CASE WHEN a = 1 THEN true ELSE CASE WHEN a = 2 THEN false END END");
        same("substr(s, 2, 3) = 'a'", "substring(s FROM 2 FOR 3) = 'a'");
        // Text that's put together from constants is one as well.
        same("s = 'a' || upper('b') || 1.50 || true", "s = 'aB1.50true'");
        same("s || ('' || t) || 'a' || 1 = t", "(s || t || 'a1') = t");
        for sql in [
            "a LIKE '1%'", "s LIKE a", "s LIKE t ESCAPE t", "s LIKE 'a' ESCAPE 'bc'", "s ~ a", "s ~ '('", "regexp_replace(s, 'a', '\\1') = 'b'", "regexp_matches(s, t, t)", "s < 5", "s < a", "s IN (1)",
            "length(a) = 1", "length(s, t) = 1", "length(DISTINCT s) = 1", "upper(a) = 'A'", "s + 1 = 2",
        ] {
            assert!(matches!(filter(sql), Err(Error::Unsupported(_))), "{sql}: {:?}", filter(sql));
        }
        for sql in ["s LIKE 'ab' ESCAPE 'b'", "s LIKE t || 'b' ESCAPE 'b' AND s LIKE 'bbb' ESCAPE 'b'"] {
            assert!(matches!(filter(sql), Err(Error::NoResult(_))), "{sql}: {:?}", filter(sql));
        }
    }

    /// The columns of the result by their numbers in all tables together, with their names, and how the tables are joined.
    fn joined(sql: &str) -> Result<(Vec<(usize, String)>, JoinTree)> {
        let (columns, names, tree) = joined_values(sql)?;
        Ok((columns.iter().map(Expr::column_number).zip(names).collect(), tree))
    }

    /// The same for any expressions as the result. The tables are `a` with `k` and `x`, `b` with `k`, `x` and `y`, and `dir/c.parquet` with
    /// `k` and `z`.
    fn joined_values(sql: &str) -> Result<(Vec<Expr>, Vec<String>, JoinTree)> {
        let statement = Statement::new(sql, Zone::utc(), &[])?;
        let schema = |table: &String| {
            let columns: &[&str] = match &table[..] {
                "a" => &["k", "x"],
                "b" => &["k", "x", "y"],
                _ => &["k", "z"],
            };
            Schema::new(columns.iter().copied(), Facts::exact(10, vec![Column::any(Type::Int32, false); columns.len()]))
        };
        let schemas: Vec<Schema> = statement.tables().iter().map(schema).collect();
        let mut program = statement.program(&schemas, &Known::default())?;
        // Before anything makes the joins better.
        let Query { plan, names, .. } = program.queries.swap_remove(program.root);
        let Plan::Join { tree, .. } = plan.source() else { panic!("{sql}") };
        let tree = tree.clone();
        let Plan::Project { columns, .. } = plan else { panic!("{sql}") };
        Ok((columns, names, tree))
    }

    /// The numbers of all inputs, those that are joined in brackets, and the columns in the condition of each join.
    fn shape(tree: &JoinTree) -> String {
        let on = |on: &Option<Expr>| on.as_ref().map_or(String::new(), |on| format!(" on {:?}", on.column_numbers().into_iter().collect::<Vec<_>>()));
        match tree {
            JoinTree::Table(input) => input.to_string(),
            JoinTree::Inner { parts, on: condition } => format!("({}{})", parts.iter().map(shape).collect::<Vec<_>>().join(" "), on(condition)),
            JoinTree::Other { kind, left, right, on: condition } => format!("({} {kind:?} {}{})", shape(left), shape(right), on(condition)),
        }
    }

    #[test]
    fn kinds_of_joins() {
        let check = |from: &str, columns: &str, tree: &str| {
            let (values, names, joined) = joined_values(&format!("select * from {from}")).unwrap();
            let numbers = |value: &Expr| value.column_numbers().into_iter().map(|number| number.to_string()).collect::<Vec<_>>().join("+");
            let printed: Vec<String> = values.iter().zip(names).map(|(value, name)| format!("{name}{}", numbers(value))).collect();
            assert_eq!((&printed.join(" ")[..], &shape(&joined)[..]), (columns, tree), "{from}");
        };
        check("a left join b on a.k = b.k", "k0 x1 k2 x3 y4", "(0 Left 1 on [0, 2])");
        check("a right join b on a.k = b.k", "k0 x1 k2 x3 y4", "(1 Left 0 on [0, 2])");
        check("a left join b using (k)", "k0 x1 x3 y4", "(0 Left 1 on [0, 2])");
        // The value is always from the side whose rows stay.
        check("a right join b using (k)", "k2 x1 x3 y4", "(1 Left 0 on [0, 2])");
        check("a full join b using (k)", "k0+2 x1 x3 y4", "(0 Full 1 on [0, 2])");
        check("a full join b using (k) full join c using (k)", "k0+2+5 x1 x3 y4 z6", "((0 Full 1 on [0, 2]) Full 2 on [0, 2, 5])");
        check("a natural join b", "k0 x1 y4", "(0 1 on [0, 1, 2, 3])");
        check("a natural left join c", "k0 x1 z3", "(0 Left 1 on [0, 2])");
        check("a semi join b using (k)", "k0 x1", "(0 Semi 1 on [0, 2])");
        check("a anti join b on a.k = b.k and y > 5 join c on a.k = c.k", "k0 x1 k5 z6", "((0 Anti 1 on [0, 2, 4]) 2 on [0, 5])");
        check("a right semi join b using (k)", "k2 x3 y4", "(1 Semi 0 on [0, 2])");
        check("a left join (b join c using (k)) on a.k = b.k", "k0 x1 k2 x3 y4 z6", "(0 Left (1 2 on [2, 5]) on [0, 2])");
        check("a left join (b join c using (k)) as t on a.k = t.k", "k0 x1 k2 x3 y4 z6", "(0 Left (1 2 on [2, 5]) on [0, 2])");
        // Only those with an `ON` that needs them are joined with the tables before the comma.
        check("a, b left join c on b.k = c.k", "k0 x1 k2 x3 y4 k5 z6", "(0 (1 Left 2 on [2, 5]))");
        check("a, b left join c on a.k = c.k", "k0 x1 k2 x3 y4 k5 z6", "((0 1) Left 2 on [0, 5])");
        assert!(matches!(joined("select a.k from a, b right join c on a.k = c.k"), Err(Error::UnknownColumn(_))));
        // The filter of a subquery only rules out matches.
        check("a left join (select k, y from b where y > 5) as s using (k) where x > 7", "k0 x1 y4", "((0 Left (1 on [4]) on [0, 2]) on [1])");
        // Whatever isn't null without a match depends on whether there is one.
        check("a left join (select k, 1 as one, coalesce(y, 0) as y, x + 1 as z from b) as s using (k)", "k0 x1 one5 y4+5 z3", "(0 Left 1 on [0, 2])");
        check("(select 1 as one, k from a) as s full join (select 2 as two, k from b) as t on s.k = t.k", "one5 k0 two6 k2", "(0 Full 1 on [0, 2])");
        for sql in ["select a.k from a left join b", "select a.k from b natural join (select z from c)", "select b.k from a semi join b using (k)"] {
            assert!(joined(sql).is_err(), "{sql}");
        }
    }

    #[test]
    fn names_in_several_tables() {
        let columns = |sql: &str| joined(sql).unwrap().0.into_iter().map(|(number, name)| format!("{name}{number}")).collect::<Vec<_>>().join(" ");
        assert_eq!(columns("select * from a, b"), "k0 x1 k2 x3 y4");
        assert_eq!(columns("select b.*, a.x, Y, b.X as z from a cross join b"), "k2 x3 y4 x1 y4 z3");
        assert_eq!(columns("select * from a join b using (k)"), "k0 x1 x3 y4");
        assert_eq!(columns("select k, b.k, b.* from a join b using (k)"), "k0 k2 k2 x3 y4");
        assert_eq!(columns("select * from a join b using (k, x, k) join 'dir/c.parquet' using (k)"), "k0 x1 y4 z6");
        assert_eq!(columns("select c.z, \"dir/c.parquet\".k from 'dir/c.parquet', a"), "z1 k0");
        assert_eq!(columns("select t.x, u.x from a t, a as u"), "x1 x3");
        assert_eq!(columns("select a.x, b.y from a, b order by x"), "x1 y4");
        for sql in [
            "select x from a, b", "select a.k from a, a", "select a.x, b.x from a, b order by x", "select x from a, b order by y", "select a.k from a join b on a.k = x",
            "select a.x from a join b on a.k = b.k join c using (k)",
        ] {
            assert!(matches!(joined(sql), Err(Error::AmbiguousName(_))), "{sql}: {:?}", joined(sql));
        }
        // Without its own name if there's another one, and not in a join before it.
        for sql in ["select a.y from a, b", "select d.x from a, b", "select a.x from a as t, b", "select a.k from a join b on z = 1 join c on true", "select 1 from a join b using (y)", "select d.* from a, b"] {
            assert!(matches!(joined(sql), Err(Error::UnknownColumn(_))), "{sql}: {:?}", joined(sql));
        }
    }

    #[test]
    fn conditions_of_joins() {
        let filter = |from: &str| if let JoinTree::Inner { on, .. } = joined(&format!("select a.k from {from}")).unwrap().1 { on } else { panic!("{from}") };
        let expected = filter("a, b where a.k = b.k and a.x < b.y");
        assert_eq!(filter("a join b on a.k = b.k where a.x < b.y"), expected);
        assert_eq!(filter("a inner join b on a.k = b.k and a.x < b.y"), expected);
        assert_eq!(filter("a join b using (k) where a.x < y"), expected);
        assert_eq!(filter("a, b"), None);
        assert_eq!(filter("a join b using (k) join c using (k)"), filter("a, b, c where a.k = b.k and a.k = c.k"));
    }

    /// The parser could take the first word for the name of an argument.
    #[test]
    fn equality_as_an_argument() {
        for (sql, with_parentheses) in [
            ("count(a = 1)", "count((a = 1))"),
            ("count(a = 1 and v = 2 or a = v)", "count((a = 1 and v = 2 or a = v))"),
            ("count(distinct a = v)", "count(distinct (a = v))"),
            ("max(coalesce(a = v, a = 5))", "max(coalesce((a = v), (a = 5)))"),
        ] {
            let [ours, expected] = [sql, with_parentheses].map(|sql| plan(&format!("select {sql} from ints")).unwrap().plan);
            assert_eq!(ours, expected, "{sql}");
        }
    }

    #[test]
    fn subqueries() {
        let same = |sql: &str, merged: &str| assert_eq!(plan(sql).unwrap(), plan(merged).unwrap(), "{sql}");
        same("select x, sum(y) from (select a as x, v * 2 as y from ints where a > 5) as s where y < 10 group by x", "select a as x, sum(v * 2) as \"sum(y)\" from ints where a > 5 and v * 2 < 10 group by a");
        same("select s.a, S.V as v from (select * from ints) as s", "select a, v from ints");
        same("select s.* from (select v, a from ints) s", "select v, a from ints");
        same("select * from (select * from (select a + 1 as a from ints where a > 1) where a > 2) where a > 3", "select a + 1 as a from ints where a > 1 and a + 1 > 2 and a + 1 > 3");
        same("select x, v from (select a, v, d from ints) as s (x)", "select a as x, v from ints");
        same("select x, y from (select v, a from ints) as s (x, y)", "select v as x, a as y from ints");
        same("select a from (select a, v, a > 5 as big from ints) where big order by v limit 5", "select a from ints where a > 5 order by v limit 5");
        same("select distinct x from (select a % 5 as x from ints)", "select distinct a % 5 as x from ints");
        same("select \"a + 1\" from (select a + 1 from ints)", "select a + 1 from ints");
        // Several columns can have the same name, as long as nobody uses it.
        same("select y from (select a as x, v as x, a as y from ints)", "select a as y from ints");
        same("select * from (select a as x, v as x from ints)", "select a as x, v as x from ints");
        same("select x from (select a as x, v as x from ints) as s (y)", "select v as x from ints");
        for sql in ["select x from (select a as x, v as x from ints)", "select s.x from (select a as x, a as X from ints) as s", "select 1 from (select a as x, v as x from ints) where x > 5"] {
            assert!(matches!(plan(sql), Err(Error::SameNames { .. })), "{sql}: {:?}", plan(sql));
        }
        // Whether something is a key is about what it's calculated from.
        assert!(matches!(plan("select x from (select a + 1 as x, a as y from ints) group by y"), Err(Error::NotGrouped(_))));
        for sql in ["select ints.a from (select a from ints)", "select ints.a from (select a from ints) as s", "select a from (select a as x from ints)", "select v from (select a from ints)", "select a from (select a, v from ints) as s (x)"] {
            assert!(matches!(plan(sql), Err(Error::UnknownColumn(_))), "{sql}: {:?}", plan(sql));
        }

        // With names.
        same("with s as (select a from ints where a > 5) select sum(a) from S", "select sum(a) from ints where a > 5");
        same("with s (x) as (select a, v from ints) select t.x, t.v from s as t", "select a as x, v from ints");
        same("with s (x, y) as (select a, v from ints) select z, y from s as t (z)", "select a as z, v as y from ints");
        same("with s as (select a + 1 as a from ints), t as (select a * 2 as a from s) select a from t", "select (a + 1) * 2 as a from ints");
        // One with the name of a table hides it, but not from itself.
        same("with ints as (select a + 1 as a from ints) select a from ints", "select a + 1 as a from ints");
        same("with s as (select a + 1 as a from ints) select a from (with s as (select a * 2 as a from s) select a from s)", "select (a + 1) * 2 as a from ints");
        // Nothing has to be known about those that aren't used.
        same("with s as (select nothing from nowhere) select a from ints", "select a from ints");
        assert!(matches!(plan("with s as (select a from ints) select ints.a from s"), Err(Error::UnknownColumn(_))));
        assert!(matches!(plan("select sum(a) from (select a from ints having a > 1)"), Err(Error::NotGrouped(_))));
    }

    #[test]
    fn subqueries_and_joins() {
        let same = |sql: &str, merged: &str| assert_eq!(joined(sql).unwrap(), joined(merged).unwrap(), "{sql}");
        same("select s.k, y from (select * from a where x > 1) as s join b on s.k = b.k", "select a.k, y from a, b where a.x > 1 and a.k = b.k");
        same("select z, y from c, (select a.k, y from a join b using (k)) as s where s.k = c.k", "select z, y from c, a, b where a.k = b.k and a.k = c.k");
        same("select * from a join (select k, y from b) as s using (k)", "select a.k, a.x, y from a, b where a.k = b.k");
        same("select * from (select y, k from b) as s join a using (k) join c using (k)", "select b.y, b.k, a.x, z from b, a, c where b.k = a.k and b.k = c.k");
        same("select s.*, t.x from (select x, k from a) as s, (select x, k from a) as t where s.k = t.k", "select s.x, s.k, t.x from a as s, a as t where s.k = t.k");
        same("with s as (select x, k from a) select p.x, q.k from s as p join s as q using (k)", "select p.x, q.k from a as p, a as q where p.k = q.k");
        same("select y from (select * from a, b where a.k = b.k)", "select y from a, b where a.k = b.k");
        assert!(matches!(joined("select k from (select * from a, b where a.k = b.k)"), Err(Error::SameNames { .. })));
        assert!(matches!(joined("select k from (select k from a) as s, (select k from b) as t"), Err(Error::AmbiguousName(_))));
        // A subquery can use the tables before it, but not the ones after it.
        assert_eq!(joined("select a.k from a, (select b.k from b where a.k = b.k) as s").unwrap(), joined("select a.k from a, b where a.k = b.k").unwrap());
        assert!(matches!(joined("select a.k from (select b.k from b where a.k = b.k) as s, a"), Err(Error::UnknownColumn(_))));
    }

    #[test]
    fn regular_expressions_of_a_word_are_patterns() {
        let filter = |sql: &str| format!("{:?}", plan(sql).unwrap());
        for (regex, like) in [("'google'", "'%google%'"), ("'a_b'", "'%a\\_b%' escape '\\'"), ("'^http'", "'http%'")] {
            assert_eq!(filter(&format!("select count(*) from ints where regexp_matches(name, {regex})")), filter(&format!("select count(*) from ints where name like {like}")));
        }
    }

    /// Nothing may be ignored silently, because that would give wrong results.
    #[test]
    fn unsupported_queries_fail() {
        let queries = [
            "select * from ints",
            "select *, a from ints",
            "select ints.* from ints",
            "select distinct on () a from ints",
            "select distinct a from ints order by v",
            "select distinct a + 1 from ints order by a",
            "select distinct count(*) from ints order by sum(a)",
            "select distinct count(*) from ints group by a order by a",
            "select count(distinct *) from ints",
            "select count(distinct a, v) from ints",
            "select sum(distinct d) from ints",
            "select length(distinct name) from ints",
            "select sum(a) filter (where a) from ints",
            "select sum(a) within group (order by a) from ints",
            "select sum(a, v) from ints",
            "select sum(sum(a)) from ints",
            "select median(a, 2) from ints",
            "select median(*) from ints",
            "select sum(d) from ints",
            "select avg(d) from ints",
            "select avg(a > 1) from ints",
            "select a from ints limit -1",
            "select a from ints limit 1 - 2",
            "select a from ints limit 2147483647 + 1",
            "select a from ints limit 'one'",
            "select a from ints limit 99999999999999999999",
            "select a from ints offset -1",
            "select a from ints fetch first 5 rows with ties",
            "select a from ints fetch first 5 percent rows only",
            "select a from ints limit 5 fetch first 5 rows only",
            "select a from ints order by 2",
            "select a from ints order by 0",
            "select a from ints order by -1",
            "select a from ints order by url",
            "select sum(a) from ints group by 1",
            "select a from ints group by 2",
            "select a from ints group by 0",
            "select sum(a) from ints group by 1.5",
            "select sum(a) from ints group by url",
            "select sum(a) from ints group by cube (a, v, d, t, a + 1, a + 2, a + 3), cube (a, v, d, t, a + 1, a + 2)",
            "select grouping(a) from ints",
            "select grouping() from ints group by a",
            "select sum(grouping(a)) from ints group by rollup (a)",
            "select a from ints where grouping(a) = 0 group by rollup (a)",
            "select sum(ints.a) from ints left join ints as b",
            "select sum(a) from ints as t (x, y)",
            "select * from (select * from ints)",
            "select sum(x) from (select * from ints) as t (x)",
            "select sum(url) from (select * from ints)",
            "select sum(a) from (select a, url from ints)",
            "select sum(a) from (select a from ints) as t (a, v)",
            "with recursive t as (select a from ints union all select a + 1 from t) select sum(a) from t",
            "with t as (select a from ints), T as (select a from ints) select sum(a) from t",
            "select count(a := 1) from ints",
            "select count(a => 1) from ints",
            "select sum(a) from ints union all select sum(a) from ints",
            "select sum(a) from ints where a",
            "select sum(a) from ints where a and a > 1",
            "select sum(a) from ints where d < 5",
            "select sum(a) from ints where d < date '1994-01-01' + interval '1-2' year to month",
            "select sum(a) from ints where a + interval '1' month > 5",
            "select max(d + interval '9999999999999999999' month) from ints",
            "select max(t + t) from ints",
            "select max(t + 1) from ints",
            "select sum(t) from ints",
            "select max(cast(a as timestamp)) from ints",
            "select max(cast(t as bigint)) from ints",
            "select max(cast(t as timestamp(3) with time zone)) from ints",
            "select sum(a) from ints where t < 5",
            "select max(extract(timezone from d)) from ints",
            "select max(extract(year from a)) from ints",
            "select max(date_part(a, d)) from ints",
            "select max(date_trunc('dow', d)) from ints",
            "select max(epoch_ms(price)) from ints",
            "select max(epoch_ms(price)) from ints",
            "select sum(a) from ints where (a > 1) = 1",
            "select sum(a) from ints where a is true",
            "select sum(price // 2) from ints",
            "select sum(large // 2) from ints",
            "select sum(a // 0.5) from ints",
            "select max(d / 2) from ints",
            "select max(d % 2) from ints",
            "select max(date '1994-01-01' % interval '1' day) from ints",
            "select max(date '1994-01-01' * interval '1' day) from ints",
            "select max(d + 1e0) from ints",
            "select max((a > 1) + large) from ints",
            "select max(cast(d as double)) from ints",
            "select max(cast(large as date)) from ints",
            "select sum(a) from ints where d > 1e0",
            "select sum(a) from ints where (a > 1) = 1e0",
            "select sum(a + (a > 1)) from ints",
            "select max(d + d) from ints",
            "select max(a - d) from ints",
            "select max(-d) from ints",
            "select max(cast(a as bit(3))) from ints",
            "select max(cast(a as decimal(39, 0))) from ints",
            "select max(try_cast(d as double)) from ints",
            "select max(case when a > 1 then a > 2 else 1 end) from ints",
            "select max(case when a then 1 end) from ints",
            "select max(coalesce(a, d)) from ints",
            "select max(nullif(a)) from ints",
            "select max(substring(a, 1, 2)) from ints",
            "select max(substring('text', price)) from ints",
            "select count(regexp_extract(name, 'a', a)) from ints",
            "select count(regexp_extract(name, 'a', 1)) from ints",
            "select count(regexp_extract(name, 'a', a)) from ints",
            "select count(regexp_extract(name, 'a', 0, 'g')) from ints",
            "select count(regexp_extract(a, 'a')) from ints",
            "select count(regexp_replace(name, 'a')) from ints",
            "select count(regexp_replace(name, 'a', '\\1')) from ints",
            "select count(regexp_replace(name, '(a)\\1', '')) from ints",
            "select count(*) from ints where regexp_matches(name, '(a')",
            "select count(*) from ints where regexp_matches(name, '(?=a)')",
            "select count(*) from ints where regexp_matches(name, 'a{1001}')",
            "select count(*) from ints where regexp_matches(name, '(((a{100}){100}){100})')",
            "select count(*) from ints where regexp_matches(name, 'a', 'x')",
            "select count(*) from ints where regexp_matches(name)",
            "select count(*) from ints where regexp_matches(name, 'a', name)",
            "select sum(a) from ints; select sum(a) from ints",
            "select sum(url) from ints",
        ];
        let others = queries.into_iter().map(|sql| (sql, plan(sql).map(|_| ()))).filter(|(_, result)| !matches!(result, Err(Error::Unsupported(_))));
        assert!(others.clone().next().is_none(), "{:#?}", others.collect::<Vec<_>>());
        for sql in [
            "select sum(a) from ints where d < 'yesterday'", "select sum(a) from ints where d < '1994-02-30'", "select sum(a) from ints where t = timestamp '1994-01-01 25:00'", "select sum(a) from ints where t < '1994-01-01 10'",
            "select cast('12a' as int) from ints", "select sum(a) from ints where a = '3000000000'::int",
            "select sum(a) from ints where large < 'five'",
            "select max(case when a > 1 then d else 'yesterday' end) from ints",
        ] {
            assert!(matches!(plan(sql), Err(Error::NotConverted(_))), "{sql}: {:?}", plan(sql));
        }
        assert!(matches!(plan("select sum(b) from ints"), Err(Error::UnknownColumn(_))));
        // This could also be a field of a column with JSON.
        assert!(matches!(plan("select sum(main.ints.a) from ints"), Err(Error::UnknownColumn(_))));
        assert!(matches!(plan("select sum(a from ints"), Err(Error::Syntax(_))));
        assert!(matches!(plan("select a + v from ints group by a"), Err(Error::NotGrouped(_))));
    }
}
