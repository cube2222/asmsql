//! Turns expressions in SQL into typed ones.

use super::{Output, unsupported};
use crate::{Aggregate, ColumnType, Comparison, Error, Expr, ExprKind, Result, Schema, Type};
use sqlparser::ast::{self, BinaryOperator, FunctionArg, FunctionArgExpr, FunctionArguments, Ident, UnaryOperator};

/// What expressions in some part of a query are made of.
pub trait Scope {
    /// The column of the input that has the value of this expression. `None` if it has to be calculated.
    fn column(&mut self, expr: &ast::Expr) -> Result<Option<Expr>>;

    /// What `*` stands for.
    fn all(&self) -> Result<Vec<Output>> {
        unsupported("`*` without a table")
    }
}

/// The columns of the table.
pub struct TableScope<'a> {
    pub schema: &'a Schema,
}

impl Scope for TableScope<'_> {
    fn column(&mut self, expr: &ast::Expr) -> Result<Option<Expr>> {
        let ast::Expr::Identifier(name) = expr else { return Ok(None) };
        self.named(name).map(Some)
    }

    fn all(&self) -> Result<Vec<Output>> {
        // Leaving them out would be a wrong result.
        if let Some(column) = self.schema.unsupported.first() {
            return unsupported(format!("column `{}`, {}", column.name, column.reason));
        }
        let columns = self.schema.columns.iter().enumerate();
        Ok(columns.map(|(i, c)| Output { expr: Expr::column(i, c.ty), name: c.name.clone(), has_alias: false }).collect())
    }
}

impl TableScope<'_> {
    pub fn named(&self, name: &Ident) -> Result<Expr> {
        let is_named = |column: &str| column.eq_ignore_ascii_case(&name.value);
        if let Some(column) = self.schema.unsupported.iter().find(|c| is_named(&c.name)) {
            return unsupported(format!("column `{name}`, {}", column.reason));
        }
        let number = self.schema.columns.iter().position(|c| is_named(&c.name));
        let number = number.ok_or_else(|| Error::UnknownColumn(name.value.clone()))?;
        Ok(Expr::column(number, self.schema.columns[number].ty))
    }
}

/// The keys and aggregates of each group, which are the columns of `Plan::Aggregate`. Collects the
/// aggregates that are needed.
pub struct GroupScope<'a> {
    pub table: TableScope<'a>,
    pub keys: Vec<Expr>,
    pub aggregates: Vec<Aggregate>,
}

impl Scope for GroupScope<'_> {
    fn column(&mut self, expr: &ast::Expr) -> Result<Option<Expr>> {
        if let ast::Expr::Function(function) = expr {
            let aggregate = aggregate(expr, function, &mut self.table)?;
            let ty = aggregate.ty();
            let known = self.aggregates.iter().position(|a| *a == aggregate);
            let number = known.unwrap_or_else(|| {
                self.aggregates.push(aggregate);
                self.aggregates.len() - 1
            });
            return Ok(Some(Expr::column(self.keys.len() + number, ty)));
        }
        let key = |value| self.keys.iter().position(|key| *key == value);
        let key = match expr {
            ast::Expr::Identifier(name) => Some(key(self.table.named(name)?).ok_or_else(|| Error::NotGrouped(name.value.clone()))?),
            // Contains aggregates if this fails.
            _ => expression(expr, &mut self.table).ok().and_then(key),
        };
        Ok(key.map(|number| Expr::column(number, self.keys[number].ty)))
    }

    fn all(&self) -> Result<Vec<Output>> {
        let key = |output: Output| {
            let number = self.keys.iter().position(|key| *key == output.expr).ok_or_else(|| Error::NotGrouped(output.name.clone()))?;
            Ok(Output { expr: Expr::column(number, output.expr.ty), ..output })
        };
        self.table.all()?.into_iter().map(key).collect()
    }
}

/// Names can also be aliases from the `SELECT`.
pub struct AliasScope<'a> {
    pub input: &'a mut dyn Scope,
    pub outputs: &'a [Output],
    /// Whether an alias is meant if the input has a column with the same name. That's the case in `ORDER BY`, which
    /// is about the result. DuckDB and DataFusion agree if the name is all there is. In larger expressions, only
    /// DataFusion does the same, but the name shouldn't suddenly mean something else there.
    pub alias_first: bool,
}

impl Scope for AliasScope<'_> {
    fn column(&mut self, expr: &ast::Expr) -> Result<Option<Expr>> {
        let ast::Expr::Identifier(name) = expr else { return self.input.column(expr) };
        let is_named = |output: &&Output| output.has_alias && output.name.eq_ignore_ascii_case(&name.value);
        let alias = self.outputs.iter().find(is_named).map(|output| output.expr.clone());
        match alias {
            Some(alias) if self.alias_first => Ok(Some(alias)),
            Some(alias) => match self.input.column(expr) {
                Err(Error::UnknownColumn(_)) => Ok(Some(alias)),
                column => column,
            },
            None => self.input.column(expr),
        }
    }
}

/// For expressions that don't depend on any rows.
pub struct NoColumns;

impl Scope for NoColumns {
    fn column(&mut self, expr: &ast::Expr) -> Result<Option<Expr>> {
        if let ast::Expr::Identifier(name) = expr { Err(Error::UnknownColumn(name.value.clone())) } else { Ok(None) }
    }
}

pub fn expression(expr: &ast::Expr, scope: &mut dyn Scope) -> Result<Expr> {
    if let Some(column) = scope.column(expr)? {
        return Ok(column);
    }
    match expr {
        ast::Expr::Nested(inner) => expression(inner, scope),
        ast::Expr::BinaryOp { left, op, right } => {
            let op = match op {
                BinaryOperator::Eq => Comparison::Eq,
                BinaryOperator::NotEq => Comparison::Ne,
                BinaryOperator::Lt => Comparison::Lt,
                BinaryOperator::LtEq => Comparison::Le,
                BinaryOperator::Gt => Comparison::Gt,
                BinaryOperator::GtEq => Comparison::Ge,
                _ => return unsupported(expr),
            };
            match (integer(left), integer(right)) {
                (Err(_), Ok(constant)) => compare(op, expression(left, scope)?, constant),
                (Ok(constant), Err(_)) => compare(op.swapped(), expression(right, scope)?, constant),
                _ => unsupported(expr),
            }
        }
        _ => {
            let value = integer(expr)?;
            let ty = if i32::try_from(value).is_ok() { Type::Int32 } else { Type::Int64 };
            let value = value.try_into().or_else(|_| unsupported(format!("`{expr}` as a 64-bit integer")))?;
            Ok(Expr::constant(value, ty))
        }
    }
}

/// An expression that is true or false.
pub fn predicate(expr: &ast::Expr, scope: &mut dyn Scope) -> Result<Expr> {
    let predicate = expression(expr, scope)?;
    if predicate.ty == Type::Boolean { Ok(predicate) } else { unsupported(format!("`{expr}` as a condition")) }
}

fn compare(op: Comparison, left: Expr, constant: i128) -> Result<Expr> {
    if !matches!(left, Expr { ty: Type::Int32 | Type::Int64, kind: ExprKind::Column(_) }) {
        return unsupported("comparing anything but a column or an aggregate");
    }
    let (op, constant) = fit(op, constant, left.ty.stored());
    let right = Expr::constant(constant, left.ty);
    Ok(Expr::compare(op, left, right))
}

fn aggregate(expr: &ast::Expr, function: &ast::Function, table: &mut TableScope) -> Result<Aggregate> {
    let FunctionArguments::List(list) = &function.args else { return unsupported(expr) };
    let [FunctionArg::Unnamed(argument)] = &list.args[..] else { return unsupported(expr) };
    let name = function.name.to_string();
    // This also rules out `DISTINCT`, `FILTER`, `OVER` and so on.
    if expr.to_string() != format!("{name}({argument})") {
        return unsupported(expr);
    }
    match (name.to_lowercase().as_str(), argument) {
        ("count", FunctionArgExpr::Wildcard) => Ok(Aggregate::CountRows),
        ("sum", FunctionArgExpr::Expr(ast::Expr::Identifier(name))) => Ok(Aggregate::Sum(table.named(name)?)),
        _ => unsupported(expr),
    }
}

/// Integers of any size, because a constant doesn't have to fit in the column's type.
pub fn integer(expr: &ast::Expr) -> Result<i128> {
    match expr {
        ast::Expr::UnaryOp { op: UnaryOperator::Minus, expr } => Ok(-integer(expr)?),
        ast::Expr::Nested(inner) => integer(inner),
        ast::Expr::Value(ast::ValueWithSpan { value: ast::Value::Number(digits, _), .. }) => {
            digits.parse().or_else(|_| unsupported(format!("`{expr}` as an integer")))
        }
        _ => unsupported(expr),
    }
}

/// If the constant is out of range, the comparison has the same result for all values. This turns it
/// into one that fits.
fn fit(op: Comparison, constant: i128, ty: ColumnType) -> (Comparison, i64) {
    if constant < ty.min() as i128 {
        match op {
            Comparison::Ne | Comparison::Gt | Comparison::Ge => (Comparison::Ge, ty.min()),
            _ => (Comparison::Lt, ty.min()),
        }
    } else if constant > ty.max() as i128 {
        match op {
            Comparison::Ne | Comparison::Lt | Comparison::Le => (Comparison::Le, ty.max()),
            _ => (Comparison::Gt, ty.max()),
        }
    } else {
        (op, constant as i64)
    }
}
