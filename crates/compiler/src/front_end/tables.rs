//! The tables in `FROM`, and how columns are found by their names.

use super::{Output, expression::{Scope, predicate}, types, unsupported};
use crate::{Comparison, Error, Expr, Plan, Result, Schema};
use sqlparser::ast::{self, Ident, JoinConstraint, JoinOperator, ObjectNamePart, TableFactor};
use std::collections::BTreeSet;

/// What `FROM` says, before anything is known about the tables.
pub struct FromClause<'a> {
    pub tables: Vec<TableName>,
    /// The conditions of joins, each with the number of the table on its right side.
    conditions: Vec<(usize, &'a JoinConstraint)>,
}

pub struct TableName {
    /// The name of the table itself.
    pub name: String,
    alias: Option<String>,
}

impl<'a> FromClause<'a> {
    pub fn new(from: &'a [ast::TableWithJoins]) -> Result<Self> {
        let (mut tables, mut conditions) = (vec![], vec![]);
        for ast::TableWithJoins { relation, joins } in from {
            tables.push(table_name(relation)?);
            for join in joins {
                tables.push(table_name(&join.relation)?);
                match &join.join_operator {
                    JoinOperator::Join(on) | JoinOperator::Inner(on) | JoinOperator::CrossJoin(on) if !join.global => match on {
                        JoinConstraint::On(_) | JoinConstraint::Using(_) => conditions.push((tables.len() - 1, on)),
                        JoinConstraint::None => {}
                        JoinConstraint::Natural | JoinConstraint::UsingAlias(..) => return unsupported(join),
                    },
                    _ => return unsupported(join),
                }
            }
        }
        if tables.is_empty() {
            return unsupported("a query without a table");
        }
        Ok(FromClause { tables, conditions })
    }

    /// Combines them with what the tables look like. Also returns all conditions of the joins.
    pub fn resolve(self, schemas: Vec<Schema>) -> Result<(Tables, Option<Expr>)> {
        let mut first = 0;
        let table = |(name, schema): (TableName, Schema)| {
            let table = Table { name, first, merged: BTreeSet::new(), schema };
            first += table.schema.columns.len();
            table
        };
        let mut tables: Vec<Table> = self.tables.into_iter().zip(schemas).map(table).collect();
        let mut all: Option<Expr> = None;
        let mut add = |condition: Expr| all = Some(match all.take() {
            Some(before) => types::and(before, condition),
            None => condition,
        });
        for (number, condition) in self.conditions {
            match condition {
                JoinConstraint::On(condition) => add(predicate(condition, &mut TableScope { tables: &tables[..=number] })?),
                JoinConstraint::Using(columns) => {
                    for column in columns {
                        let [ObjectNamePart::Identifier(name)] = &column.0[..] else { return unsupported(column) };
                        let [left, right] = [0..number, number..number + 1].map(|range| TableScope { tables: &tables[range] }.named(name));
                        // The same name can come twice.
                        if tables[number].column(name).is_some_and(|column| tables[number].merged.contains(&column)) {
                            continue;
                        }
                        let (left, right) = (left?, right?);
                        let column = right.column_number() - tables[number].first;
                        add(types::compare(Comparison::Eq, left, right)?);
                        tables[number].merged.insert(column);
                    }
                }
                _ => unreachable!("the others have no condition"),
            }
        }
        Ok((Tables(tables), all))
    }
}

fn table_name(table: &TableFactor) -> Result<TableName> {
    let TableFactor::Table { name, alias, .. } = table else { return unsupported(table) };
    let [ObjectNamePart::Identifier(own)] = &name.0[..] else { return unsupported(name) };
    // There can be many other parts, which would be in the text.
    let expected = alias.as_ref().map_or(name.to_string(), |alias| format!("{name} {}{}", if alias.explicit { "AS " } else { "" }, alias.name));
    if table.to_string() != expected {
        return unsupported(table);
    }
    Ok(TableName { name: own.value.clone(), alias: alias.as_ref().map(|alias| alias.name.value.clone()) })
}

impl TableName {
    /// Without an alias, a file can also be called by its name without folders and the part after the first point, as in DuckDB.
    fn is(&self, name: &str) -> bool {
        match &self.alias {
            Some(alias) => alias.eq_ignore_ascii_case(name),
            None => {
                let file = self.name.rsplit('/').next().and_then(|file| file.split('.').next());
                self.name.eq_ignore_ascii_case(name) || file.is_some_and(|file| file.eq_ignore_ascii_case(name))
            }
        }
    }
}

pub struct Tables(Vec<Table>);

struct Table {
    name: TableName,
    schema: Schema,
    /// The number of its first column among those of all tables.
    first: usize,
    /// The columns that `USING` has merged with the ones of tables before this one.
    merged: BTreeSet<usize>,
}

impl Table {
    fn column(&self, name: &Ident) -> Option<usize> {
        self.schema.columns.iter().position(|column| column.name.eq_ignore_ascii_case(&name.value))
    }

    /// `None` if there's no such column.
    fn named(&self, name: &Ident) -> Option<Result<Expr>> {
        if let Some(column) = self.schema.unsupported.iter().find(|column| column.name.eq_ignore_ascii_case(&name.value)) {
            return Some(unsupported(format!("column `{name}`, {}", column.reason)));
        }
        self.column(name).map(|number| Ok(Expr::column(self.first + number, self.schema.columns[number].ty)))
    }
}

impl Tables {
    pub fn scope(&self) -> TableScope<'_> {
        TableScope { tables: &self.0 }
    }

    /// The start of a plan.
    pub fn into_plan(self) -> Plan {
        let mut schemas: Vec<Schema> = self.0.into_iter().map(|table| table.schema).collect();
        if schemas.len() > 1 { Plan::Join { tables: schemas } } else { Plan::Scan { schema: schemas.remove(0) } }
    }
}

/// The columns of the tables.
#[derive(Clone, Copy)]
pub struct TableScope<'a> {
    tables: &'a [Table],
}

impl Scope for TableScope<'_> {
    fn column(&mut self, expr: &ast::Expr) -> Result<Option<Expr>> {
        match expr {
            ast::Expr::Identifier(name) => self.named(name).map(Some),
            ast::Expr::CompoundIdentifier(names) => {
                let [table, name] = &names[..] else { return unsupported(expr) };
                let column = self.table(table)?.and_then(|table| table.named(name));
                column.unwrap_or_else(|| Err(Error::UnknownColumn(expr.to_string()))).map(Some)
            }
            _ => Ok(None),
        }
    }

    fn all(&self, table: Option<&Ident>) -> Result<Vec<Output>> {
        let tables = match table {
            Some(name) => std::slice::from_ref(self.table(name)?.ok_or_else(|| Error::UnknownColumn(format!("{name}.*")))?),
            None => self.tables,
        };
        // Leaving them out would be a wrong result.
        if let Some(column) = tables.iter().flat_map(|table| &table.schema.unsupported).next() {
            return unsupported(format!("column `{}`, {}", column.name, column.reason));
        }
        let mut outputs = vec![];
        for Table { schema, first, merged, .. } in tables {
            let columns = schema.columns.iter().enumerate().filter(|(number, _)| table.is_some() || !merged.contains(number));
            outputs.extend(columns.map(|(number, column)| Output { expr: Expr::column(first + number, column.ty), name: column.name.clone() }));
        }
        Ok(outputs)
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
