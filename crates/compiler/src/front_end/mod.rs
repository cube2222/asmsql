//! Parses SQL and resolves names and types.

mod expression;

use crate::{Error, Expr, Plan, Result, Schema};
use expression::{GroupScope, TableScope, expression, predicate};
use sqlparser::{
    ast::{self, SelectItem, SetExpr, Statement},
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
    let mut table = TableScope { schema: &schema };
    let filter = select.selection.as_ref().map(|filter| predicate(filter, &mut table)).transpose()?;
    let mut grouped = vec![];
    for key in keys(select)? {
        let ast::Expr::Identifier(_) = key else { return unsupported(format!("grouping by `{key}`")) };
        let key = expression(key, &mut table)?;
        if !grouped.contains(&key) {
            grouped.push(key);
        }
    }
    let items: Vec<(&ast::Expr, String)> = select.projection.iter().map(output).collect::<Result<_>>()?;
    if grouped.is_empty() && items.iter().all(|(expr, _)| expression(expr, &mut table).is_ok()) {
        return unsupported("queries without aggregates");
    }

    let mut groups = GroupScope { table, keys: grouped, aggregates: vec![] };
    let columns = items.iter().map(|(expr, _)| expression(expr, &mut groups)).collect::<Result<_>>()?;
    let having = select.having.as_ref().map(|having| predicate(having, &mut groups)).transpose()?;
    let GroupScope { keys, aggregates, .. } = groups;
    let names = items.into_iter().map(|(_, name)| name).collect();

    let input = Box::new(filtered(Plan::Scan { schema }, filter));
    let input = Box::new(filtered(Plan::Aggregate { input, keys, aggregates }, having));
    Ok(Query { plan: Plan::Project { input, columns }, names })
}

/// A column of the result, with its name.
fn output(item: &SelectItem) -> Result<(&ast::Expr, String)> {
    match item {
        SelectItem::UnnamedExpr(expr) => Ok((expr, expr.to_string())),
        SelectItem::ExprWithAlias { expr, alias } => Ok((expr, alias.value.clone())),
        _ => unsupported(item),
    }
}

fn filtered(input: Plan, predicate: Option<Expr>) -> Plan {
    match predicate {
        Some(predicate) => Plan::Filter { input: Box::new(input), predicate },
        None => input,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Aggregate, Column, Comparison, ExprKind, Type, UnsupportedColumn};

    fn plan(sql: &str) -> Result<Query> {
        let columns = vec![Column::new("a", Type::Int32, false), Column::new("v", Type::Int64, false)];
        parse(sql, |table| {
            assert_eq!(table, "ints");
            let url = UnsupportedColumn { name: "url".into(), reason: "which is text".into() };
            Ok(Schema { rows: 10, columns, unsupported: vec![url] })
        })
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
        let (Plan::Aggregate { input, keys, aggregates }, having) = filter(*input) else { panic!("{sql}") };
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
        let having = parts("select v from ints group by a, v having 3000000000 > a").having;
        assert_eq!(having, compare(Comparison::Le, int(0), i32::MAX as i64));
        assert!(matches!(plan("select a, count(*) from ints group by v"), Err(Error::NotGrouped(_))));
        assert!(matches!(plan("select a, count(*) from ints"), Err(Error::NotGrouped(_))));
        assert!(matches!(plan("select v from ints group by v having a = 1"), Err(Error::NotGrouped(_))));
        assert!(matches!(plan("select count(*) from ints group by b"), Err(Error::UnknownColumn(_))));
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
