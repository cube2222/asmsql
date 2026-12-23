//! Parses SQL and resolves names and types.

use crate::{Aggregate, Column, ColumnType, Comparison, Error, Expr, Plan, Result, Schema};
use sqlparser::{
    ast::{self, BinaryOperator, FunctionArg, FunctionArgExpr, FunctionArguments, Ident, SelectItem, SetExpr, Statement, UnaryOperator},
    dialect::DuckDbDialect,
    parser::Parser,
};

#[derive(Debug, PartialEq)]
pub struct Query {
    pub plan: Plan,
    /// The names of the result's columns.
    pub names: Vec<String>,
}

fn unsupported<T>(what: impl std::fmt::Display) -> Result<T> {
    Err(Error::Unsupported(what.to_string()))
}

/// `schema_of` looks up a table by name.
pub fn parse<E: From<Error>>(sql: &str, schema_of: impl FnOnce(&str) -> std::result::Result<Schema, E>) -> std::result::Result<Query, E> {
    let statements = Parser::parse_sql(&DuckDbDialect {}, sql).map_err(Error::from)?;
    let select = select(statements)?;
    let schema = schema_of(&table(&select)?)?;
    Ok(resolve(&select, schema)?)
}

/// Checks that the query only consists of the parts that are supported.
fn select(mut statements: Vec<Statement>) -> Result<ast::Select> {
    let (Some(Statement::Query(query)), true) = (statements.pop(), statements.is_empty()) else {
        return unsupported("anything but a single query");
    };
    let text = query.to_string();
    let SetExpr::Select(select) = *query.body else { return unsupported(text) };

    // A query can have dozens of other clauses. Rebuilding it from the parts we look at finds all of
    // them, including future ones.
    let list = |items: Vec<String>| items.join(", ");
    let items = list(select.projection.iter().map(|i| i.to_string()).collect());
    let from = list(select.from.iter().map(|f| f.to_string()).collect());
    let filter = select.selection.as_ref().map_or(String::new(), |s| format!(" WHERE {s}"));
    if text != format!("SELECT {items} FROM {from}{filter}") {
        return unsupported(format!("a clause in `{text}`"));
    }
    Ok(*select)
}

fn table(select: &ast::Select) -> Result<String> {
    let [from] = &select.from[..] else { return unsupported("more than one table") };
    match &from.relation {
        ast::TableFactor::Table { name, .. } if name.to_string() == from.to_string() => match &name.0[..] {
            [ast::ObjectNamePart::Identifier(name)] => Ok(name.value.clone()),
            _ => unsupported(name),
        },
        _ => unsupported(from),
    }
}

fn resolve(select: &ast::Select, schema: Schema) -> Result<Query> {
    let mut names = vec![];
    let mut aggregates = vec![];
    for item in &select.projection {
        let (expr, name) = match item {
            SelectItem::UnnamedExpr(expr) => (expr, expr.to_string()),
            SelectItem::ExprWithAlias { expr, alias } => (expr, alias.value.clone()),
            _ => return unsupported(item),
        };
        aggregates.push(aggregate(expr, &schema)?);
        names.push(name);
    }
    let predicate = select.selection.as_ref().map(|s| comparison(s, &schema)).transpose()?;

    let mut plan = Plan::Scan { schema };
    if let Some(predicate) = predicate {
        plan = Plan::Filter { input: Box::new(plan), predicate };
    }
    Ok(Query { plan: Plan::Aggregate { input: Box::new(plan), aggregates }, names })
}

fn column<'a>(name: &Ident, schema: &'a Schema) -> Result<(usize, &'a Column)> {
    if schema.unsupported.iter().any(|c| c.eq_ignore_ascii_case(&name.value)) {
        return unsupported(format!("column `{name}`, whose type is unknown or differs between files"));
    }
    let found = schema.columns.iter().enumerate().find(|(_, c)| c.name.eq_ignore_ascii_case(&name.value));
    found.ok_or_else(|| Error::UnknownColumn(name.value.clone()))
}

fn aggregate(expr: &ast::Expr, schema: &Schema) -> Result<Aggregate> {
    let ast::Expr::Function(function) = expr else { return unsupported(expr) };
    let FunctionArguments::List(list) = &function.args else { return unsupported(expr) };
    let [FunctionArg::Unnamed(argument)] = &list.args[..] else { return unsupported(expr) };
    let name = function.name.to_string();
    // This also rules out `DISTINCT`, `FILTER`, `OVER` and so on.
    if expr.to_string() != format!("{name}({argument})") {
        return unsupported(expr);
    }
    match (name.to_lowercase().as_str(), argument) {
        ("count", FunctionArgExpr::Wildcard) => Ok(Aggregate::CountRows),
        ("sum", FunctionArgExpr::Expr(ast::Expr::Identifier(name))) => Ok(Aggregate::Sum(column(name, schema)?.0)),
        _ => unsupported(expr),
    }
}

fn comparison(expr: &ast::Expr, schema: &Schema) -> Result<Expr> {
    let (left, op, right) = match expr {
        ast::Expr::Nested(inner) => return comparison(inner, schema),
        ast::Expr::BinaryOp { left, op, right } => (left, op, right),
        _ => return unsupported(expr),
    };
    let op = match op {
        BinaryOperator::Eq => Comparison::Eq,
        BinaryOperator::NotEq => Comparison::Ne,
        BinaryOperator::Lt => Comparison::Lt,
        BinaryOperator::LtEq => Comparison::Le,
        BinaryOperator::Gt => Comparison::Gt,
        BinaryOperator::GtEq => Comparison::Ge,
        _ => return unsupported(expr),
    };
    let (name, op, constant) = match (&**left, &**right) {
        (ast::Expr::Identifier(name), other) => (name, op, other),
        (other, ast::Expr::Identifier(name)) => (name, op.swapped(), other),
        _ => return unsupported(expr),
    };
    let (number, column) = column(name, schema)?;
    let (op, constant) = fit(op, integer(constant)?, column.ty);
    Ok(Expr::Compare { op, left: Box::new(Expr::Column(number)), right: Box::new(Expr::Constant(constant)) })
}

/// Integers of any size, because a constant doesn't have to fit in the column's type.
fn integer(expr: &ast::Expr) -> Result<i128> {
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

#[cfg(test)]
mod tests {
    use super::*;

    fn plan(sql: &str) -> Result<Query> {
        let column = |name: &str, ty| Column { name: name.into(), ty, nullable: false };
        let columns = vec![column("a", ColumnType::Int32), column("v", ColumnType::Int64)];
        parse(sql, |table| {
            assert_eq!(table, "ints");
            Ok(Schema { columns, unsupported: vec!["url".into()] })
        })
    }

    fn predicate(sql: &str) -> (Comparison, i64) {
        let Ok(Query { plan: Plan::Aggregate { input, .. }, .. }) = plan(&format!("SELECT count(*) FROM ints WHERE {sql}")) else {
            panic!("{sql}")
        };
        let Plan::Filter { predicate: Expr::Compare { op, right, .. }, .. } = *input else { panic!("{sql}") };
        let Expr::Constant(constant) = *right else { panic!("{sql}") };
        (op, constant)
    }

    #[test]
    fn names_and_aggregates() {
        let query = plan("select SUM(V), count(*) as n, sum(a) from ints").unwrap();
        assert_eq!(query.names, ["SUM(V)", "n", "sum(a)"]);
        let Plan::Aggregate { aggregates, .. } = query.plan else { panic!() };
        assert_eq!(aggregates, [Aggregate::Sum(1), Aggregate::CountRows, Aggregate::Sum(0)]);
    }

    #[test]
    fn constants_out_of_range() {
        assert_eq!(predicate("a < 5"), (Comparison::Lt, 5));
        assert_eq!(predicate("(-5 < a)"), (Comparison::Gt, -5));
        assert_eq!(predicate("a < 3000000000"), (Comparison::Le, i32::MAX as i64));
        assert_eq!(predicate("a = 3000000000"), (Comparison::Gt, i32::MAX as i64));
        assert_eq!(predicate("a <> -3000000000"), (Comparison::Ge, i32::MIN as i64));
        assert_eq!(predicate("v >= -9223372036854775808"), (Comparison::Ge, i64::MIN));
        assert_eq!(predicate("v > 9223372036854775808"), (Comparison::Gt, i64::MAX));
    }

    /// Nothing may be ignored silently, because that would give wrong results.
    #[test]
    fn unsupported_queries_fail() {
        for sql in [
            "select a from ints",
            "select * from ints",
            "select 1",
            "select distinct sum(a) from ints",
            "select sum(distinct a) from ints",
            "select sum(a) filter (where a > 1) from ints",
            "select sum(a) over () from ints",
            "select sum(a + 1) from ints",
            "select count(a) from ints",
            "select sum(a) from ints limit 1",
            "select sum(a) from ints order by 1",
            "select sum(a) from ints group by v",
            "select sum(a) from ints having sum(a) > 1",
            "select sum(a) from ints, ints",
            "select sum(a) from ints join ints on true",
            "select sum(a) from ints as t",
            "select sum(a) from main.ints",
            "select sum(a) from (select * from ints)",
            "with t as (select 1) select sum(a) from ints",
            "select sum(a) from ints union all select sum(a) from ints",
            "select sum(a) from ints where a",
            "select sum(a) from ints where a < 1 and a > 0",
            "select sum(a) from ints where a < v",
            "select sum(a) from ints where a < 1.5",
            "select sum(a) from ints where a < null",
            "select sum(a) from ints where a is null",
            "select sum(a) from ints; select sum(a) from ints",
            "select sum(url) from ints",
        ] {
            assert!(matches!(plan(sql), Err(Error::Unsupported(_))), "{sql}: {:?}", plan(sql));
        }
        assert!(matches!(plan("select sum(b) from ints"), Err(Error::UnknownColumn(_))));
        assert!(matches!(plan("select sum(a from ints"), Err(Error::Syntax(_))));
    }
}
