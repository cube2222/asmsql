//! `VALUES`, whose rows are a part of the statement.

use super::{Columns, Output, expression::{Scope, alternatives, is_null}, subqueries::is_constant, tables::Inputs, unsupported};
use crate::{Column, Comparison, Constants, Expr, Facts, JoinTree, Origin, Result, Schema, Type};
use sqlparser::ast;
use std::sync::Arc;

pub struct Rows<'a>(Vec<&'a [ast::Expr]>);

impl<'a> Rows<'a> {
    pub fn new(values: &'a ast::Values) -> Result<Self> {
        let rows: Vec<&[ast::Expr]> = values.rows.iter().map(|row| &row.content[..]).collect();
        if values.explicit_row || values.value_keyword || rows.iter().any(|row| row.is_empty() || row.len() != rows[0].len()) {
            return unsupported(values);
        }
        Ok(Rows(rows))
    }

    /// Adds the rows as a table, and returns its columns. With the tables before it in the scope, each of their rows gets rows of its own.
    pub fn resolve(&self, inputs: &mut Inputs, scope: &mut dyn Scope) -> Result<(Columns, JoinTree)> {
        let Rows(rows) = self;
        let mut column = |number: usize| {
            let values: Vec<Option<&ast::Expr>> = rows.iter().map(|row| Some(&row[number])).collect();
            if values.iter().flatten().all(|value| is_null(value)) {
                return Ok(vec![Expr::null(Type::Int32); rows.len()]);
            }
            alternatives(&values, scope)
        };
        let columns = (0..rows[0].len()).map(&mut column).collect::<Result<Vec<Vec<Expr>>>>()?;
        // As in DuckDB.
        let name = |number: usize| format!("col{number}");
        if columns.iter().flatten().all(is_constant) {
            let schema = Schema::unknown(columns.iter().enumerate().map(|(number, values)| (name(number), values[0].ty)));
            // A struct has several columns.
            let parts = |values: Vec<Expr>| {
                let mut parts = vec![vec![]; values[0].ty.stored_types().len()];
                values.into_iter().for_each(|value| parts.iter_mut().zip(value.stored()).for_each(|(part, value)| part.push(value)));
                parts
            };
            let columns: Vec<Vec<Expr>> = columns.into_iter().flat_map(parts).collect();
            let schema = Schema { facts: Facts::exact(rows.len(), schema.facts.columns.iter().map(|column| Column::any(column.ty, true)).collect()), ..schema };
            return Ok(inputs.add_table(Origin::Constants(Arc::new(Constants { rows: rows.len(), columns })), schema));
        }
        // The rows only have their number, which decides about the value that has to be calculated.
        let numbers = (0..rows.len() as i64).map(|row| Expr::constant(row, Type::Int32)).collect();
        let constants = Constants { rows: rows.len(), columns: vec![numbers] };
        let (numbers, tree) = inputs.add_table(Origin::Constants(Arc::new(constants)), Schema::new(["row"], Facts::exact(rows.len(), vec![Column::any(Type::Int32, false)])));
        let is_row = |row: usize| Expr::compare(Comparison::Eq, numbers.supported[0].expr.clone(), Expr::constant(row as i64, Type::Int32));
        let picked = |(number, values): (usize, Vec<Expr>)| {
            let mut values = values.into_iter().enumerate().rev();
            let (_, last) = values.next().expect("there is a row");
            Output { expr: values.fold(last, |others, (row, value)| Expr::case(is_row(row), value, others)), name: name(number) }
        };
        Ok((Columns { supported: columns.into_iter().enumerate().map(picked).collect(), ..Columns::default() }, tree))
    }
}
