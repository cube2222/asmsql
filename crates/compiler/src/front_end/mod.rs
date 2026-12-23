//! Parses SQL and resolves names and types.

mod expression;

use crate::{Error, Expr, ExprKind, Plan, Result, Schema, SortKey, Type};
use expression::{AliasScope, GroupScope, NoColumns, Scope, TableScope, expression, integer, predicate};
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
    let query = Clauses::new(statements)?;
    let schema = schema_of(&table(&query.select)?)?;
    Ok(query.resolve(schema)?)
}

/// The parts of a query that are supported.
struct Clauses {
    select: ast::Select,
    order_by: Option<ast::OrderByKind>,
    limit: Option<ast::Expr>,
    offset: Option<ast::Expr>,
}

/// A column of the result.
struct Output {
    expr: Expr,
    name: String,
    /// Whether the query chose the name.
    has_alias: bool,
}

impl Clauses {
    /// Checks that the query has no other parts.
    fn new(mut statements: Vec<Statement>) -> Result<Clauses> {
        let (Some(Statement::Query(query)), true) = (statements.pop(), statements.is_empty()) else {
            return unsupported("anything but a single query");
        };
        let text = query.to_string();
        let ast::Query { body, order_by, limit_clause, .. } = *query;
        let SetExpr::Select(select) = *body else { return unsupported(text) };
        let order_by = order_by.map(|order_by| order_by.kind);
        let (limit, offset) = match limit_clause {
            Some(ast::LimitClause::LimitOffset { limit, offset, .. }) => (limit, offset.map(|offset| offset.value)),
            _ => (None, None),
        };

        // A query can have dozens of other clauses. Rebuilding it from the parts we look at finds all of
        // them, including future ones.
        let list = |items: Vec<String>| items.join(", ");
        let items = list(select.projection.iter().map(|i| i.to_string()).collect());
        let from = list(select.from.iter().map(|f| f.to_string()).collect());
        let filter = select.selection.as_ref().map_or(String::new(), |s| format!(" WHERE {s}"));
        let keys = list(keys(&select)?.iter().map(|k| k.to_string()).collect());
        let group_by = if keys.is_empty() { keys } else { format!(" GROUP BY {keys}") };
        let having = select.having.as_ref().map_or(String::new(), |h| format!(" HAVING {h}"));
        let order = match &order_by {
            Some(ast::OrderByKind::Expressions(keys)) => {
                format!(" ORDER BY {}", list(keys.iter().map(|key| format!("{}{}", key.expr, key.options)).collect()))
            }
            Some(ast::OrderByKind::All(options)) => format!(" ORDER BY ALL{options}"),
            None => String::new(),
        };
        let first = limit.as_ref().map_or(String::new(), |limit| format!(" LIMIT {limit}"));
        let skip = offset.as_ref().map_or(String::new(), |offset| format!(" OFFSET {offset}"));
        if text != format!("SELECT {items} FROM {from}{filter}{group_by}{having}{order}{first}{skip}") {
            return unsupported(format!("a clause in `{text}`"));
        }
        Ok(Clauses { select: *select, order_by, limit, offset })
    }

    fn resolve(&self, schema: Schema) -> Result<Query> {
        let mut table = TableScope { schema: &schema };
        let filter = self.select.selection.as_ref().map(|filter| predicate(filter, &mut table)).transpose()?;
        let mut grouped = vec![];
        for key in keys(&self.select)? {
            let key = self.grouped_by(key, &table)?;
            let ast::Expr::Identifier(_) = key else { return unsupported(format!("grouping by `{key}`")) };
            let key = expression(key, &mut table)?;
            if !grouped.contains(&key) {
                grouped.push(key);
            }
        }

        let mut groups = GroupScope { table: TableScope { schema: &schema }, keys: grouped, aggregates: vec![] };
        // Without any aggregates, a query is about rows, unless it has other parts that only make sense for groups.
        let is_grouped = !groups.keys.is_empty() || self.select.having.is_some();
        let of_rows = if is_grouped { None } else { Some(self.outputs(&mut table)) };
        let (input, (outputs, sort)) = match of_rows {
            Some(Ok(result)) => (filtered(Plan::Scan { schema }, filter), result),
            other => {
                let result = match (self.outputs(&mut groups), other) {
                    // It has no groups after all, so there was something else that failed before.
                    (Err(Error::NotGrouped(_)), Some(Err(error))) if groups.aggregates.is_empty() => return Err(error),
                    (result, _) => result?,
                };
                let mut scope = AliasScope { input: &mut groups, outputs: &result.0, alias_first: false };
                let having = self.select.having.as_ref().map(|having| predicate(having, &mut scope)).transpose()?;
                let GroupScope { keys, aggregates, .. } = groups;
                let input = Box::new(filtered(Plan::Scan { schema }, filter));
                (filtered(Plan::Aggregate { input, keys, aggregates }, having), result)
            }
        };
        let input = if sort.is_empty() { input } else { Plan::Sort { input: Box::new(input), keys: sort } };
        let input = self.limited(input)?;
        let (columns, names) = outputs.into_iter().map(|output| (output.expr, output.name)).unzip();
        Ok(Query { plan: Plan::Project { input: Box::new(input), columns }, names })
    }

    /// What a key in `GROUP BY` stands for, which can also be an alias or the position of a column in the result.
    fn grouped_by<'a>(&'a self, key: &'a ast::Expr, table: &TableScope) -> Result<&'a ast::Expr> {
        let items = &self.select.projection;
        let item = match key {
            ast::Expr::Identifier(name) if matches!(table.named(name), Err(Error::UnknownColumn(_))) => {
                items.iter().find(|item| matches!(item, SelectItem::ExprWithAlias { alias, .. } if alias.value.eq_ignore_ascii_case(&name.value)))
            }
            _ => match integer(key) {
                Ok(position) => Some(at(position, items)?),
                Err(_) => None,
            },
        };
        match item {
            Some(SelectItem::UnnamedExpr(expr) | SelectItem::ExprWithAlias { expr, .. }) => Ok(expr),
            Some(item) => unsupported(format!("grouping by `{item}`")),
            None => Ok(key),
        }
    }

    /// The columns of the result, and what it's sorted by.
    fn outputs(&self, scope: &mut dyn Scope) -> Result<(Vec<Output>, Vec<SortKey>)> {
        // Looks at all of them before failing, so that the scope knows about all aggregates.
        let (mut outputs, mut error) = (vec![], None);
        for item in &self.select.projection {
            match output(item, scope) {
                Ok(all) => outputs.extend(all),
                Err(first) => error = error.or(Some(first)),
            }
        }
        let sort: Result<Vec<SortKey>> = match &self.order_by {
            Some(ast::OrderByKind::Expressions(keys)) => {
                let mut scope = AliasScope { input: scope, outputs: &outputs, alias_first: true };
                keys.iter().map(|key| sort_key(sorted_by(&key.expr, &mut scope)?, &key.options)).collect()
            }
            Some(ast::OrderByKind::All(options)) => outputs.iter().map(|output| sort_key(output.expr.clone(), options)).collect(),
            None => Ok(vec![]),
        };
        error.map_or(Ok(()), Err)?;
        Ok((outputs, sort?))
    }

    fn limited(&self, input: Plan) -> Result<Plan> {
        if self.limit.is_none() && self.offset.is_none() {
            return Ok(input);
        }
        let rows = |expr: &Option<ast::Expr>| expr.as_ref().map_or(Ok(None), number_of_rows);
        Ok(Plan::Limit { input: Box::new(input), offset: rows(&self.offset)?.unwrap_or(0), rows: rows(&self.limit)? })
    }
}

/// The value of an expression in `LIMIT` or `OFFSET`. Null means that there's no limit.
fn number_of_rows(expr: &ast::Expr) -> Result<Option<usize>> {
    if let ast::Expr::Value(ast::ValueWithSpan { value: ast::Value::Null, .. }) = expr {
        return Ok(None);
    }
    let value = expression(expr, &mut NoColumns)?;
    match value.kind {
        ExprKind::Constant(rows @ 0..) if matches!(value.ty, Type::Int32 | Type::Int64) => Ok(Some(rows as usize)),
        _ => unsupported(format!("`{expr}` as a number of rows")),
    }
}

/// An item by its position in the result, which starts at 1.
fn at<T>(position: i128, items: &[T]) -> Result<&T> {
    let item = usize::try_from(position - 1).ok().and_then(|number| items.get(number));
    item.map_or_else(|| unsupported(format!("column {position} of the result, which has {}", items.len())), Ok)
}

/// The expression for a key in `ORDER BY`, which can also be the position of a column in the result.
fn sorted_by(key: &ast::Expr, scope: &mut AliasScope) -> Result<Expr> {
    match integer(key) {
        Ok(position) => Ok(at(position, scope.outputs)?.expr.clone()),
        Err(_) => expression(key, scope),
    }
}

/// Nulls come last by default, in both directions. In DataFusion, they come first if the order is descending, but
/// `ORDER BY x DESC LIMIT 10` should return the largest values, and not nulls.
fn sort_key(expr: Expr, options: &ast::OrderByOptions) -> Result<SortKey> {
    let descending = match options.sort {
        None | Some(ast::OrderBySort::Asc) => false,
        Some(ast::OrderBySort::Desc) => true,
        Some(ast::OrderBySort::Using(_)) => return unsupported(format!("`ORDER BY ...{options}`")),
    };
    Ok(SortKey { expr, descending, nulls_first: options.nulls_first.unwrap_or(false) })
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

fn output(item: &SelectItem, scope: &mut dyn Scope) -> Result<Vec<Output>> {
    let (expr, name, has_alias) = match item {
        SelectItem::UnnamedExpr(expr) => (expr, expr.to_string(), false),
        SelectItem::ExprWithAlias { expr, alias } => (expr, alias.value.clone(), true),
        SelectItem::Wildcard(_) if item.to_string() == "*" => return scope.all(),
        _ => return unsupported(item),
    };
    Ok(vec![Output { expr: expression(expr, scope)?, name, has_alias }])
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
    use crate::{Aggregate, Column, Comparison, UnsupportedColumn};

    fn plan(sql: &str) -> Result<Query> {
        plan_with(sql, vec![UnsupportedColumn { name: "url".into(), reason: "which is text".into() }])
    }

    fn plan_with(sql: &str, unsupported: Vec<UnsupportedColumn>) -> Result<Query> {
        let columns = vec![Column::new("a", Type::Int32, false), Column::new("v", Type::Int64, false)];
        parse(sql, |table| {
            assert_eq!(table, "ints");
            Ok(Schema { rows: 10, columns, unsupported })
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
        assert!(matches!(plan("select a from ints having a > 1"), Err(Error::NotGrouped(_))));
        assert!(matches!(plan("select a from ints order by count(*)"), Err(Error::NotGrouped(_))));
        assert!(matches!(plan("select count(*) from ints order by a"), Err(Error::NotGrouped(_))));
    }

    /// What the query sorts by, with whether it's descending and nulls come first, and the plan below that.
    fn sorted(sql: &str) -> (Vec<(Expr, bool, bool)>, Plan) {
        let Plan::Project { input, .. } = plan(sql).unwrap().plan else { panic!("{sql}") };
        let Plan::Sort { input, keys } = *input else { panic!("{sql}") };
        (keys.into_iter().map(|key| (key.expr, key.descending, key.nulls_first)).collect(), *input)
    }

    #[test]
    fn rows() {
        let Query { plan, names } = plan("select V, a as x, v from ints where a < 5 limit 10 offset 3").unwrap();
        assert_eq!(names, ["V", "x", "v"]);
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
        // An alias is meant before a column of the table. In DuckDB, that's only the case in the first query.
        let less = |expr: Expr| up(compare(Comparison::Lt, expr, 5).unwrap());
        assert_eq!(keys("select a as v from ints order by v"), [up(int(0))]);
        assert_eq!(keys("select a as v from ints order by v < 5"), [less(int(0))]);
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
            let Parts { keys, having, .. } = parts(sql);
            (keys, having)
        };
        assert_eq!(query("select a as x, count(*) as n from ints group by X having n > 5").0, [int(0)]);
        assert_eq!(query("select a as x, count(*) as n from ints group by 1 having n > 5").1, compare(Comparison::Gt, long(1), 5));
        assert_eq!(query("select a as v, count(*) from ints group by v, a having v > 5"), (vec![long(1), int(0)], compare(Comparison::Gt, long(0), 5)));
        let all = |sql| plan_with(sql, vec![]).map(|query| query.plan);
        let Ok(Plan::Project { columns, .. }) = all("select * from ints group by v, a") else { panic!() };
        assert_eq!(columns, [int(1), long(0)]);
        assert!(matches!(all("select * from ints group by v"), Err(Error::NotGrouped(name)) if name == "a"));
        let Ok(Plan::Project { columns, .. }) = all("select *, a from ints") else { panic!() };
        assert_eq!(columns, [int(0), long(1), int(0)]);
        assert!(matches!(plan("select a, count(*) as v from ints group by a having v > 5"), Err(Error::NotGrouped(_))));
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
            "select 1",
            "select * from ints",
            "select *, a from ints",
            "select * exclude (url) from ints",
            "select ints.* from ints",
            "select distinct sum(a) from ints",
            "select sum(distinct a) from ints",
            "select sum(a) filter (where a > 1) from ints",
            "select sum(a) over () from ints",
            "select sum(a + 1) from ints",
            "select count(a) from ints",
            "select a from ints limit -1",
            "select a from ints limit 1.5",
            "select a from ints limit '1'",
            "select a from ints limit 99999999999999999999",
            "select a from ints offset -1",
            "select a from ints fetch first 5 rows only",
            "select a from ints order by 2",
            "select a from ints order by 0",
            "select a from ints order by -1",
            "select a from ints order by url",
            "select sum(a) from ints group by 1",
            "select a from ints group by 2",
            "select a from ints group by 0",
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
