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
    let keys = list(keys(&select)?.iter().map(|k| k.to_string()).collect());
    let group_by = if keys.is_empty() { keys } else { format!(" GROUP BY {keys}") };
    let having = select.having.as_ref().map_or(String::new(), |h| format!(" HAVING {h}"));
    if text != format!("SELECT {items} FROM {from}{filter}{group_by}{having}") {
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

fn keys(select: &ast::Select) -> Result<&[ast::Expr]> {
    match &select.group_by {
        ast::GroupByExpr::Expressions(keys, modifiers) if modifiers.is_empty() => Ok(keys),
        other => unsupported(other),
    }
}

fn resolve(select: &ast::Select, schema: Schema) -> Result<Query> {
    let mut groups = Groups { schema: &schema, keys: vec![], aggregates: vec![] };
    for key in keys(select)? {
        let ast::Expr::Identifier(name) = key else { return unsupported(format!("grouping by `{key}`")) };
        let (key, _) = column(name, &schema)?;
        if !groups.keys.contains(&key) {
            groups.keys.push(key);
        }
    }
    let (mut names, mut columns) = (vec![], vec![]);
    for item in &select.projection {
        let (expr, name) = match item {
            SelectItem::UnnamedExpr(expr) => (expr, expr.to_string()),
            SelectItem::ExprWithAlias { expr, alias } => (expr, alias.value.clone()),
            _ => return unsupported(item),
        };
        columns.push(groups.output(expr)?.0);
        names.push(name);
    }
    let having = match &select.having {
        Some(having) if groups.keys.is_empty() => return unsupported(format!("`HAVING {having}` without `GROUP BY`")),
        having => having.as_ref().map(|h| comparison(h, &mut |side| groups.output(side))).transpose()?,
    };
    let filter = |side: &ast::Expr| match side {
        ast::Expr::Identifier(name) => column(name, &schema).map(|(number, column)| (number, column.ty)),
        _ => unsupported(side),
    };
    let predicate = select.selection.as_ref().map(|s| comparison(s, &mut { filter })).transpose()?;

    let Groups { keys, aggregates, .. } = groups;
    let filtered = |input, predicate| match predicate {
        Some(predicate) => Plan::Filter { input: Box::new(input), predicate },
        None => input,
    };
    let input = Box::new(filtered(Plan::Scan { schema }, predicate));
    let input = Box::new(filtered(Plan::Aggregate { input, keys, aggregates }, having));
    Ok(Query { plan: Plan::Project { input, columns }, names })
}

/// Collects what the query needs to know about each group.
struct Groups<'a> {
    schema: &'a Schema,
    keys: Vec<usize>,
    aggregates: Vec<Aggregate>,
}

impl Groups<'_> {
    /// The number and type of the column that `Plan::Aggregate` has for an expression.
    fn output(&mut self, expr: &ast::Expr) -> Result<(usize, ColumnType)> {
        if let ast::Expr::Identifier(name) = expr
            && !self.keys.is_empty()
        {
            let (number, column) = column(name, self.schema)?;
            let key = self.keys.iter().position(|k| *k == number);
            return key.map(|key| (key, column.ty)).ok_or_else(|| Error::NotGrouped(name.value.clone()));
        }
        let aggregate = aggregate(expr, self.schema)?;
        let known = self.aggregates.iter().position(|a| *a == aggregate);
        let number = known.unwrap_or_else(|| {
            self.aggregates.push(aggregate);
            self.aggregates.len() - 1
        });
        Ok((self.keys.len() + number, ColumnType::Int64))
    }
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

/// A comparison between a constant and something that `resolve` knows the number and type of.
fn comparison(expr: &ast::Expr, resolve: &mut impl FnMut(&ast::Expr) -> Result<(usize, ColumnType)>) -> Result<Expr> {
    let (left, op, right) = match expr {
        ast::Expr::Nested(inner) => return comparison(inner, resolve),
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
    let (side, op, constant) = match (integer(left), integer(right)) {
        (_, Ok(constant)) => (left, op, constant),
        (Ok(constant), _) => (right, op.swapped(), constant),
        _ => return unsupported(expr),
    };
    let (number, ty) = resolve(side)?;
    let (op, constant) = fit(op, constant, ty);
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
        let columns = vec![Column::new("a", ColumnType::Int32, false), Column::new("v", ColumnType::Int64, false)];
        parse(sql, |table| {
            assert_eq!(table, "ints");
            Ok(Schema { rows: 10, columns, unsupported: vec!["url".into()] })
        })
    }

    /// What the query does with the table and with the groups, and which columns it picks at the end.
    struct Parts {
        filter: Option<(Comparison, i64)>,
        keys: Vec<usize>,
        aggregates: Vec<Aggregate>,
        /// Starts with the number of the column.
        having: Option<(usize, Comparison, i64)>,
        columns: Vec<usize>,
    }

    fn parts(sql: &str) -> Parts {
        let filter = |plan: Plan| match plan {
            Plan::Filter { input, predicate: Expr::Compare { op, left, right } } => {
                let (Expr::Column(column), Expr::Constant(constant)) = (*left, *right) else { panic!("{sql}") };
                (*input, Some((column, op, constant)))
            }
            plan => (plan, None),
        };
        let Plan::Project { input, columns } = plan(sql).unwrap().plan else { panic!("{sql}") };
        let (Plan::Aggregate { input, keys, aggregates }, having) = filter(*input) else { panic!("{sql}") };
        let filter = filter(*input).1.map(|(_, op, constant)| (op, constant));
        Parts { filter, keys, aggregates, having, columns }
    }

    fn predicate(sql: &str) -> (Comparison, i64) {
        parts(&format!("SELECT count(*) FROM ints WHERE {sql}")).filter.unwrap()
    }

    #[test]
    fn names_and_aggregates() {
        let sql = "select SUM(V), count(*) as n, sum(a), sum(v) from ints";
        assert_eq!(plan(sql).unwrap().names, ["SUM(V)", "n", "sum(a)", "sum(v)"]);
        let parts = parts(sql);
        assert_eq!(parts.aggregates, [Aggregate::Sum(1), Aggregate::CountRows, Aggregate::Sum(0)]);
        assert_eq!(parts.columns, [0, 1, 2, 0]);
    }

    #[test]
    fn groups() {
        let all = parts("select count(*), A, sum(v) from ints where v > 5 group by v, a, V having sum(a) < 3000000000");
        assert_eq!(all.filter, Some((Comparison::Gt, 5)));
        assert_eq!(all.keys, [1, 0]);
        assert_eq!(all.aggregates, [Aggregate::CountRows, Aggregate::Sum(1), Aggregate::Sum(0)]);
        assert_eq!(all.having, Some((4, Comparison::Lt, 3_000_000_000)));
        assert_eq!(all.columns, [2, 1, 3]);
        // Keys keep their own type.
        assert_eq!(parts("select v from ints group by a, v having 3000000000 > a").having, Some((0, Comparison::Le, i32::MAX as i64)));
        assert!(matches!(plan("select a, count(*) from ints group by v"), Err(Error::NotGrouped(_))));
        assert!(matches!(plan("select v from ints group by v having a = 1"), Err(Error::NotGrouped(_))));
        assert!(matches!(plan("select count(*) from ints group by b"), Err(Error::UnknownColumn(_))));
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
            "select sum(a) from ints having sum(a) > 1",
            "select a from ints having a > 1",
            "select sum(a) from ints group by 1",
            "select sum(a) from ints group by a + 1",
            "select sum(a) from ints group by url",
            "select sum(a) from ints group by all",
            "select sum(a) from ints group by ()",
            "select sum(a) from ints group by rollup (a)",
            "select sum(a) from ints group by grouping sets ((a), ())",
            "select v + 1 from ints group by v",
            "select v from ints group by v having sum(a) > 1 and v > 2",
            "select v from ints group by v having sum(a) > v",
            "select v from ints group by v having min(a) > 1",
            "select v from ints group by v order by v",
            "select v from ints group by v limit 1",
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
