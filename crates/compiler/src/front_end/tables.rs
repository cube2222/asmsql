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

use super::{Clauses, Columns, Output, expression::{Scope, predicate}, subqueries::Around, types, unsupported, values::Rows};
use crate::{Comparison, Constants, Error, Expr, Plan, Result, Schema, Source};
use sqlparser::ast::{self, Ident, JoinConstraint, JoinOperator, ObjectNamePart, SetExpr, TableFactor};
use std::{collections::BTreeSet, sync::Arc};

/// What `FROM` says, before anything is known about the tables.
pub struct FromClause<'a> {
    parts: Vec<Part<'a>>,
    /// The conditions of joins, each with the number of the part on its right side.
    conditions: Vec<(usize, &'a JoinConstraint)>,
}

/// A table or a subquery.
struct Part<'a> {
    of: PartKind<'a>,
    name: TableName,
    /// Other names for its first columns.
    columns: Vec<String>,
}

enum PartKind<'a> {
    Table(&'a str),
    Subquery {
        query: &'a ast::Query,
        clauses: Clauses<'a>,
        /// Whether it's one from `WITH`.
        is_named: bool,
    },
    Rows(Rows<'a>),
}

impl<'a> FromClause<'a> {
    /// `named` are the subqueries that can be used by their names.
    pub fn new(from: &'a [ast::TableWithJoins], named: &[&'a ast::Cte]) -> Result<Self> {
        let (mut parts, mut conditions) = (vec![], vec![]);
        for ast::TableWithJoins { relation, joins } in from {
            parts.push(Part::new(relation, named)?);
            for join in joins {
                parts.push(Part::new(&join.relation, named)?);
                match &join.join_operator {
                    JoinOperator::Join(on) | JoinOperator::Inner(on) | JoinOperator::CrossJoin(on) if !join.global => match on {
                        JoinConstraint::On(_) | JoinConstraint::Using(_) => conditions.push((parts.len() - 1, on)),
                        JoinConstraint::None => {}
                        JoinConstraint::Natural | JoinConstraint::UsingAlias(..) => return unsupported(join),
                    },
                    _ => return unsupported(join),
                }
            }
        }
        Ok(FromClause { parts, conditions })
    }

    /// Adds the tables and the conditions of joins to the input.
    pub fn resolve(&self, input: &mut QueryInput, around: Around) -> Result<Tables> {
        let mut tables = self.parts.iter().map(|part| part.resolve(input, around)).collect::<Result<Vec<Table>>>()?;
        for (number, condition) in &self.conditions {
            let number = *number;
            match condition {
                JoinConstraint::On(condition) => input.filter(predicate(condition, &mut TableScope { tables: &tables[..=number], around })?),
                JoinConstraint::Using(columns) => {
                    for column in columns {
                        let [ObjectNamePart::Identifier(name)] = &column.0[..] else { return unsupported(column) };
                        let [left, right] = [0..number, number..number + 1].map(|range| TableScope { tables: &tables[range], around }.named(name));
                        let column = tables[number].column(name);
                        // The same name can come twice.
                        if column.is_some_and(|column| tables[number].merged.contains(&column)) {
                            continue;
                        }
                        input.filter(types::compare(Comparison::Eq, left?, right?)?);
                        tables[number].merged.extend(column);
                    }
                }
                _ => unreachable!("the others have no condition"),
            }
        }
        Ok(Tables(tables))
    }
}

impl<'a> Part<'a> {
    fn new(table: &'a TableFactor, named: &[&'a ast::Cte]) -> Result<Part<'a>> {
        let (text, alias) = match table {
            TableFactor::Table { name, alias, .. } => (name.to_string(), alias),
            TableFactor::Derived { lateral: false, subquery, alias, .. } => (format!("({subquery})"), alias),
            _ => return unsupported(table),
        };
        // There can be many other parts, which would be in the text.
        if table.to_string() != alias.as_ref().map_or(text.clone(), |alias| format!("{text} {alias}")) {
            return unsupported(table);
        }
        let mut columns = alias.as_ref().map_or(Ok(vec![]), column_names)?;
        let (of, name) = match table {
            TableFactor::Derived { subquery, .. } => {
                let of = match &*subquery.body {
                    SetExpr::Values(values) if subquery.to_string() == values.to_string() => PartKind::Rows(Rows::new(values)?),
                    _ => PartKind::Subquery { query: subquery, clauses: Clauses::new(subquery, named)?, is_named: false },
                };
                (of, TableName::None)
            }
            TableFactor::Table { name, .. } => {
                let [ObjectNamePart::Identifier(own)] = &name.0[..] else { return unsupported(name) };
                match named.iter().rposition(|query| query.alias.name.value.eq_ignore_ascii_case(&own.value)) {
                    Some(number) => {
                        let ast::Cte { alias, query, .. } = named[number];
                        columns.extend(column_names(alias)?.into_iter().skip(columns.len()));
                        // It can use the ones before it, but not itself.
                        let clauses = Clauses::new(query, &named[..number])?;
                        (PartKind::Subquery { query, clauses, is_named: true }, TableName::Alias(alias.name.value.clone()))
                    }
                    None => (PartKind::Table(&own.value), TableName::Table(own.value.clone())),
                }
            }
            _ => unreachable!("the others aren't supported"),
        };
        let name = alias.as_ref().map_or(name, |alias| TableName::Alias(alias.name.value.clone()));
        Ok(Part { of, name, columns })
    }

    fn resolve(&self, input: &mut QueryInput, around: Around) -> Result<Table> {
        let Around { context, outer, .. } = around;
        let mut columns = match &self.of {
            PartKind::Table(name) => {
                let (source, schema) = context.table(name);
                input.add(source, schema.clone())
            }
            PartKind::Subquery { clauses, .. } if clauses.is_only_about_rows()? => clauses.columns_of_rows(input, context, outer)?,
            PartKind::Subquery { query, clauses, is_named } => {
                let (source, schema) = context.table_of(query, clauses, *is_named, outer)?;
                input.add(source, schema)
            }
            PartKind::Rows(rows) => rows.resolve(input, around)?,
        };
        if let (Some(name), Some(column)) = (self.columns.first(), columns.unsupported.first()) {
            return unsupported(format!("`{name}` and so on as names for columns, because of `{}`, {}", column.name, column.reason));
        }
        if self.columns.len() > columns.supported.len() {
            return unsupported(format!("{} names for {} columns", self.columns.len(), columns.supported.len()));
        }
        columns.supported.iter_mut().zip(&self.columns).for_each(|(column, name)| column.name = name.clone());
        Ok(Table { name: self.name.clone(), columns, merged: BTreeSet::new() })
    }
}

/// The names in `AS t (a, b)`.
fn column_names(alias: &ast::TableAlias) -> Result<Vec<String>> {
    if alias.at.is_some() || alias.columns.iter().any(|column| column.data_type.is_some()) {
        return unsupported(alias);
    }
    Ok(alias.columns.iter().map(|column| column.name.value.clone()).collect())
}

/// What a query gets its rows from: all of its tables, and what the rows have to pass before the query sees them. Both can come from
/// subqueries.
#[derive(Default)]
pub struct QueryInput {
    tables: Vec<(Source, Schema)>,
    filter: Option<Expr>,
}

impl QueryInput {
    /// Adds a table, and returns its columns.
    pub fn add(&mut self, source: Source, schema: Schema) -> Columns {
        let first = self.tables.iter().map(|(_, table)| table.columns.len()).sum::<usize>();
        let column = |(number, column): (usize, &crate::Column)| Output { expr: Expr::column(first + number, column.ty), name: column.name.clone() };
        let columns = Columns { supported: schema.columns.iter().enumerate().map(column).collect(), unsupported: schema.unsupported.clone() };
        self.tables.push((source, schema));
        columns
    }

    /// Adds a condition to those before.
    pub fn filter(&mut self, condition: Expr) {
        self.filter = Some(match self.filter.take() {
            Some(before) => types::and(before, condition),
            None => condition,
        });
    }

    /// The start of a plan, and where the rows of its tables come from.
    pub fn into_plan(mut self) -> (Plan, Vec<Source>) {
        if self.tables.is_empty() {
            let schema = Schema { most_rows: 1, estimated_rows: 1, columns: vec![], unsupported: vec![] };
            self.add(Source::Constants(Arc::new(Constants { rows: 1, columns: vec![] })), schema);
        }
        let (sources, mut schemas): (Vec<Source>, Vec<Schema>) = self.tables.into_iter().unzip();
        let plan = if schemas.len() > 1 { Plan::Join { tables: schemas } } else { Plan::Scan { schema: schemas.remove(0) } };
        (plan.filtered(self.filter), sources)
    }
}

/// What the columns of a table can be found by, apart from their own names.
#[derive(Clone)]
enum TableName {
    Alias(String),
    /// Of the table itself.
    Table(String),
    None,
}

impl TableName {
    /// Without an alias, a file can also be called by its name without folders and the part after the first point, as in DuckDB.
    fn is(&self, name: &str) -> bool {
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

pub struct Tables(Vec<Table>);

struct Table {
    name: TableName,
    columns: Columns,
    /// The columns that `USING` has merged with the ones of tables before this one.
    merged: BTreeSet<usize>,
}

impl Table {
    /// The first one with this name. In a subquery, several can have the same one, and DuckDB and DataFusion then also take the first.
    fn column(&self, name: &Ident) -> Option<usize> {
        self.columns.supported.iter().position(|column| column.name.eq_ignore_ascii_case(&name.value))
    }

    /// `None` if there's no such column.
    fn named(&self, name: &Ident) -> Option<Result<Expr>> {
        if let Some(column) = self.columns.unsupported.iter().find(|column| column.name.eq_ignore_ascii_case(&name.value)) {
            return Some(unsupported(format!("column `{name}`, {}", column.reason)));
        }
        self.column(name).map(|number| Ok(self.columns.supported[number].expr.clone()))
    }
}

impl Tables {
    pub fn scope<'a>(&'a self, around: Around<'a>) -> TableScope<'a> {
        TableScope { tables: &self.0, around }
    }
}

/// The columns of the tables.
#[derive(Clone, Copy)]
pub struct TableScope<'a> {
    tables: &'a [Table],
    around: Around<'a>,
}

impl<'a> Scope<'a> for TableScope<'a> {
    fn around(&self) -> Around<'a> {
        self.around
    }

    fn column(&mut self, expr: &ast::Expr) -> Result<Option<Expr>> {
        let own = match expr {
            ast::Expr::Identifier(name) => self.named(name),
            ast::Expr::CompoundIdentifier(names) => {
                let [table, name] = &names[..] else { return unsupported(expr) };
                let column = self.table(table)?.and_then(|table| table.named(name));
                column.unwrap_or_else(|| Err(Error::UnknownColumn(expr.to_string())))
            }
            _ => return Ok(None),
        };
        match (own, self.around.outer) {
            (Err(Error::UnknownColumn(_)), Some(outer)) => outer.column(expr).map(Some),
            (own, _) => own.map(Some),
        }
    }

    fn all(&self, table: Option<&Ident>) -> Result<Columns> {
        let tables = match table {
            Some(name) => std::slice::from_ref(self.table(name)?.ok_or_else(|| Error::UnknownColumn(format!("{name}.*")))?),
            None => self.tables,
        };
        let mut all = Columns::default();
        for Table { columns, merged, .. } in tables {
            let supported = columns.supported.iter().enumerate().filter(|(number, _)| table.is_some() || !merged.contains(number));
            all.supported.extend(supported.map(|(_, column)| column.clone()));
            all.unsupported.extend(columns.unsupported.iter().cloned());
        }
        Ok(all)
    }
}

impl<'a> TableScope<'a> {
    pub fn named(&self, name: &Ident) -> Result<Expr> {
        let is_merged = |table: &Table| table.column(name).is_some_and(|column| table.merged.contains(&column));
        let mut found = self.tables.iter().filter(|table| !is_merged(table)).filter_map(|table| table.named(name));
        let column = found.next().unwrap_or_else(|| Err(Error::UnknownColumn(name.value.clone())));
        if found.next().is_some() { Err(Error::AmbiguousName(name.value.clone())) } else { column }
    }

    fn table(&self, name: &Ident) -> Result<Option<&'a Table>> {
        let mut found = self.tables.iter().filter(|table| table.name.is(&name.value));
        let table = found.next();
        if found.next().is_some() { Err(Error::AmbiguousName(name.value.clone())) } else { Ok(table) }
    }
}
