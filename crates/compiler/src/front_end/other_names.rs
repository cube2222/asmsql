//! Functions of other databases, such as Oracle, SQL Server, MySQL, Snowflake, BigQuery and Spark. They're written in terms of ours before anything else happens:
//!
//! ```text
//! SELECT nvl(x, 0), dateadd(month, 3, day) FROM t      →  SELECT coalesce(x, 0) AS "nvl(x, 0)", day + 3 * INTERVAL '1 month' AS "dateadd(month, 3, day)" FROM t
//! ```
//!
//! One is only here if it means the same in all databases that have it, or if one meaning is far better known than the others. These are in `docs/sql-semantics.md`.

use super::{expression::constant_text, statement::parsed_expr, walk::{walk, walk_mut}};
use sqlparser::ast::{self, CaseWhen, Expr, Function, FunctionArg, FunctionArgExpr, FunctionArgumentClause, FunctionArguments, Ident, SelectItem, Value, Visitor, VisitorMut, WindowType};
use std::{collections::{HashMap, HashSet}, ops::ControlFlow, sync::{LazyLock, OnceLock}};

/// How to write each of them, where `unit` is a word such as `month`, with or without quotes.
const NAMES: &[(&str, &str)] = &[
    // Null
    ("nvl(a, b)", "coalesce(a, b)"),
    ("nvl2(a, b, c)", "CASE WHEN a IS NOT NULL THEN b ELSE c END"),
    ("isnull(a, b)", "coalesce(a, b)"),
    ("isnull(a)", "a IS NULL"),
    ("isnotnull(a)", "a IS NOT NULL"),
    ("zeroifnull(a)", "coalesce(a, 0)"),
    ("nullifzero(a)", "nullif(a, 0)"),
    ("iif(a, b, c)", "CASE WHEN a THEN b ELSE c END"),
    // Texts
    ("charindex(a, b)", "strpos(b, a)"),
    ("locate(a, b)", "strpos(b, a)"),
    ("replicate(a, b)", "repeat(a, b)"),
    ("space(a)", "repeat(' ', a)"),
    ("mid(a, b)", "substr(a, b)"),
    ("mid(a, b, c)", "substr(a, b, c)"),
    ("char(a)", "chr(a)"),
    ("startswith(a, b)", "starts_with(a, b)"),
    ("endswith(a, b)", "ends_with(a, b)"),
    ("split(a, b)", "CASE WHEN a = '' THEN [''] ELSE string_to_array(a, b) END"),
    ("str_split(a, b)", "CASE WHEN a = '' THEN [''] ELSE string_to_array(a, b) END"),
    ("string_split(a, b)", "CASE WHEN a = '' THEN [''] ELSE string_to_array(a, b) END"),
    ("regexp_contains(a, b)", "regexp_matches(a, b)"),
    ("to_char(a)", "a::VARCHAR"),
    ("to_varchar(a)", "a::VARCHAR"),
    ("to_varchar(a, b)", "to_char(a, b)"),
    // Numbers
    ("truncate(a)", "trunc(a)"),
    ("truncate(a, b)", "trunc(a, b)"),
    ("square(a)", "power(a, 2)"),
    ("rand()", "random()"),
    ("safe_divide(a, b)", "a / nullif(b, 0)"),
    ("try_divide(a, b)", "a / nullif(b, 0)"),
    ("div0(a, b)", "CASE WHEN b = 0 AND a IS NOT NULL THEN 0 ELSE a / b END"),
    // Dates
    ("getdate()", "localtimestamp"),
    ("curdate()", "current_date"),
    ("to_date(a)", "a::DATE"),
    ("dateadd(unit, a, b)", "b + a * INTERVAL '1 unit'"),
    ("date_add(unit, a, b)", "b + a * INTERVAL '1 unit'"),
    ("timestampadd(unit, a, b)", "b + a * INTERVAL '1 unit'"),
    ("date_sub(a, b)", "a - b"),
    ("add_months(a, b)", "CASE WHEN a = last_day(a) THEN last_day(a + b * INTERVAL '1 month') ELSE a + b * INTERVAL '1 month' END"),
    ("eomonth(a)", "last_day(a)"),
    ("eomonth(a, b)", "last_day(a + b * INTERVAL '1 month')"),
    ("date_diff(unit, a, b)", "date_diff('unit', a, b)"),
    ("datediff(unit, a, b)", "date_diff('unit', a, b)"),
    ("datediff(a, b)", "date_diff('day', b, a)"),
    ("date_part(unit, a)", "date_part('unit', a)"),
    ("datepart(unit, a)", "date_part('unit', a)"),
    ("date_trunc(unit, a)", "date_trunc('unit', a)"),
    ("datetrunc(unit, a)", "date_trunc('unit', a)"),
    ("date_from_parts(a, b, c)", "make_date(a, b, c)"),
    ("datefromparts(a, b, c)", "make_date(a, b, c)"),
    ("parse_date(a, b)", "strptime(b, a)::DATE"),
    ("format_date(a, b)", "strftime(b, a)"),
    ("unix_timestamp(a)", "floor(extract(epoch FROM a::TIMESTAMPTZ))::BIGINT"),
    ("from_unixtime(a)", "to_timestamp(a)::TIMESTAMP"),
    // Lists
    ("array_union(a, b)", "CASE WHEN a IS NOT NULL AND b IS NOT NULL THEN list_concat(list_distinct(list_concat(a, b)), CASE WHEN list_count(a) + list_count(b) < len(a) + len(b) THEN [a[0]] END) END"),
    ("array_except(a, b)", "CASE WHEN b IS NOT NULL THEN list_concat(list_filter(list_distinct(a), lambda x: NOT list_contains(b, x)), CASE WHEN list_count(a) < len(a) AND list_count(b) = len(b) THEN [a[0]] END) END"),
    ("list_where(a, b)", "list_filter(a, lambda x, i: b[i])"),
    ("array_where(a, b)", "list_filter(a, lambda x, i: b[i])"),
    // Floats
    ("isnan(a)", "a = 'nan'::DOUBLE"),
    // Aggregates
    ("max(a, b)", "array_agg(a ORDER BY a DESC LIMIT b) FILTER (WHERE a IS NOT NULL)"),
    ("min(a, b)", "array_agg(a ORDER BY a LIMIT b) FILTER (WHERE a IS NOT NULL)"),
    ("arg_max(a, b, c)", "array_agg(a ORDER BY b DESC LIMIT c) FILTER (WHERE a IS NOT NULL AND b IS NOT NULL)"),
    ("arg_min(a, b, c)", "array_agg(a ORDER BY b LIMIT c) FILTER (WHERE a IS NOT NULL AND b IS NOT NULL)"),
    ("max_by(a, b, c)", "array_agg(a ORDER BY b DESC LIMIT c) FILTER (WHERE a IS NOT NULL AND b IS NOT NULL)"),
    ("min_by(a, b, c)", "array_agg(a ORDER BY b LIMIT c) FILTER (WHERE a IS NOT NULL AND b IS NOT NULL)"),
    ("listagg(a)", "string_agg(a, '')"),
    ("listagg(a, b)", "string_agg(a, b)"),
    ("group_concat(a)", "string_agg(a, ',')"),
    ("group_concat(a, b)", "string_agg(a, b)"),
    ("logical_and(a)", "bool_and(a)"),
    ("logical_or(a)", "bool_or(a)"),
    ("booland_agg(a)", "bool_and(a)"),
    ("boolor_agg(a)", "bool_or(a)"),
    ("stdev(a)", "stddev_samp(a)"),
    ("stdevp(a)", "stddev_pop(a)"),
    ("var(a)", "var_samp(a)"),
    ("varp(a)", "var_pop(a)"),
    ("percentile(a, b)", "quantile_cont(a, b)"),
    ("percentile_approx(a, b)", "approx_quantile(a, b)"),
    ("favg(a)", "avg(a::DOUBLE)"),
    ("fsum(a)", "sum(a::DOUBLE)"),
    // Without the brackets, a filter would be one for `exp`.
    ("geomean(a)", "(exp(avg(ln(a::DOUBLE))))"),
    ("geometric_mean(a)", "(exp(avg(ln(a::DOUBLE))))"),
    ("skewness(a)", SKEWNESS),
    ("kurtosis(a)", KURTOSIS),
    ("kurtosis_pop(a)", KURTOSIS_POP),
    // JSON
    ("json_extract_scalar(a, b)", "json_value(a, b)"),
    ("get_json_object(a, b)", "json_extract_string(a, b)"),
    ("parse_json(a)", "a::JSON"),
    ("to_json_string(a)", "to_json(a)::VARCHAR"),
    // Identifiers
    ("newid()", "gen_random_uuid()"),
    ("generate_uuid()", "gen_random_uuid()"),
    ("uuid_generate_v4()", "gen_random_uuid()"),
    ("uuid_string()", "gen_random_uuid()"),
];

/// The third power of the distance from the average, compared with the variance. A bit larger, as for a sample. Null if all values are the same, as in the others.
const SKEWNESS: &str = "CASE WHEN count(a) > 2 AND var_pop(a) > 0 THEN
    sqrt(count(a)::DOUBLE * (count(a) - 1)) / (count(a) - 2) * (avg(power(a::DOUBLE, 3)) - 3 * avg(a::DOUBLE) * avg(power(a::DOUBLE, 2)) + 2 * power(avg(a::DOUBLE), 3)) / power(var_pop(a), 1.5) END";

/// The same with the fourth power, minus the 3 that a normal distribution has.
const KURTOSIS_POP: &str = "CASE WHEN count(a) > 1 AND var_pop(a) > 0 THEN
    (avg(power(a::DOUBLE, 4)) - 4 * avg(power(a::DOUBLE, 3)) * avg(a::DOUBLE) + 6 * avg(power(a::DOUBLE, 2)) * power(avg(a::DOUBLE), 2) - 3 * power(avg(a::DOUBLE), 4)) / power(var_pop(a), 2) - 3 END";

const KURTOSIS: &str = "CASE WHEN count(a) > 3 AND var_pop(a) > 0 THEN
    (count(a) - 1) / (count(a) - 2)::DOUBLE / (count(a) - 3) * ((count(a) + 1)
    * (avg(power(a::DOUBLE, 4)) - 4 * avg(power(a::DOUBLE, 3)) * avg(a::DOUBLE) + 6 * avg(power(a::DOUBLE, 2)) * power(avg(a::DOUBLE), 2) - 3 * power(avg(a::DOUBLE), 4)) / power(var_pop(a), 2)
    - 3 * (count(a) - 1)) END";

/// The aggregates in templates that have several of them. Each one gets the `OVER` and the filter of the call.
const AGGREGATES: [&str; 3] = ["avg", "count", "var_pop"];

/// Other names for units in SQL Server and Snowflake.
const UNITS: [(&str, &str); 9] = [("yy", "year"), ("yyyy", "year"), ("qq", "quarter"), ("mm", "month"), ("wk", "week"), ("dd", "day"), ("hh", "hour"), ("mi", "minute"), ("ss", "second")];

/// The formats of `date_format` in MySQL that mean something else in ours, or that we don't have.
const OF_MYSQL: [(char, &str); 11] =
    [('i', "%M"), ('s', "%S"), ('h', "%I"), ('M', "%B"), ('W', "%A"), ('c', "%-m"), ('e', "%-d"), ('k', "%-H"), ('l', "%-I"), ('r', "%I:%M:%S %p"), ('T', "%H:%M:%S")];

struct Template {
    parameters: Vec<&'static str>,
    sql: &'static str,
    /// The first statement that needs it parses it. Doing that for all of them takes longer than many statements.
    parsed: OnceLock<Parsed>,
}

struct Parsed {
    result: Expr,
    /// Whether one of the parameters is in there several times.
    repeats: bool,
}

/// By name and number of arguments.
static TEMPLATES: LazyLock<HashMap<(&str, usize), Template>> = LazyLock::new(|| {
    NAMES.iter().map(|(call, sql)| {
        let (name, parameters) = call.trim_end_matches(')').split_once('(').expect("it's a call");
        let parameters: Vec<&str> = parameters.split(", ").filter(|parameter| !parameter.is_empty()).collect();
        ((name, parameters.len()), Template { parameters, sql, parsed: OnceLock::new() })
    }).collect()
});

/// The names of columns in an expression.
#[derive(Default)]
struct Names {
    all: Vec<String>,
}

impl Visitor for Names {
    type Break = ();

    fn pre_visit_expr(&mut self, expr: &Expr) -> ControlFlow<()> {
        self.all.extend(if let Expr::Identifier(name) = expr { Some(name.value.clone()) } else { None });
        ControlFlow::Continue(())
    }
}

/// The arguments of a function, if all of them are values.
fn arguments(function: &Function) -> Option<Vec<&Expr>> {
    let FunctionArguments::List(list) = &function.args else { return None };
    list.args.iter().map(|argument| if let FunctionArg::Unnamed(FunctionArgExpr::Expr(expr)) = argument { Some(expr) } else { None }).collect()
}

/// `month`, `'month'` or `mm`.
fn unit(expr: &Expr) -> Option<String> {
    let name = match expr {
        Expr::Identifier(name) if name.quote_style.is_none() => name.value.to_lowercase(),
        expr => constant_text(expr)?.to_lowercase(),
    };
    let is_word = !name.is_empty() && name.bytes().all(|byte| byte.is_ascii_lowercase() || byte == b'_');
    is_word.then(|| UNITS.iter().find(|(other, _)| *other == name).map_or(name, |(_, unit)| unit.to_string()))
}

/// Whether a template is enough for it.
fn is_simple(expr: &Expr) -> bool {
    matches!(expr, Expr::Identifier(_) | Expr::CompoundIdentifier(_) | Expr::Value(_) | Expr::Function(_) | Expr::Nested(_) | Expr::Subquery(_) | Expr::Cast { .. } | Expr::Case { .. } | Expr::TypedString(_))
}

/// Puts arguments into a template.
struct Put<'a> {
    parameters: &'a [&'a str],
    arguments: Vec<Expr>,
    unit: Option<String>,
}

impl VisitorMut for Put<'_> {
    type Break = ();

    fn post_visit_expr(&mut self, expr: &mut Expr) -> ControlFlow<()> {
        match expr {
            Expr::Identifier(name) if let Some(number) = self.parameters.iter().position(|parameter| *parameter == name.value) => *expr = self.arguments[number].clone(),
            Expr::Value(ast::ValueWithSpan { value: Value::SingleQuotedString(text), .. }) if let Some(unit) = &self.unit => *text = text.replace("unit", unit),
            _ => {}
        }
        ControlFlow::Continue(())
    }
}

/// Stands for the window of a call, while its arguments are put into a template. Nothing else can have this name.
const EACH: &str = "\0";

/// Does something with each function.
struct OfEach<'a>(&'a mut dyn FnMut(&mut Function));

impl VisitorMut for OfEach<'_> {
    type Break = ();

    fn pre_visit_expr(&mut self, expr: &mut Expr) -> ControlFlow<()> {
        if let Expr::Function(function) = expr {
            self.0(function);
        }
        ControlFlow::Continue(())
    }
}

/// Whether it has more than arguments, which only an aggregate or a window function can have.
fn has_more(call: &Function) -> bool {
    let has_clauses = matches!(&call.args, FunctionArguments::List(list) if list.duplicate_treatment.is_some() || !list.clauses.is_empty());
    call.over.is_some() || call.filter.is_some() || !call.within_group.is_empty() || call.null_treatment.is_some() || has_clauses
}

impl Template {
    fn parsed(&self) -> &Parsed {
        self.parsed.get_or_init(|| {
            let mut names = Names::default();
            let result = parsed_expr(self.sql);
            _ = walk(&result, &mut names);
            let repeats = names.all.iter().collect::<HashSet<_>>().len() < names.all.len();
            Parsed { result, repeats }
        })
    }

    fn applied(&self, call: &Function, arguments: Vec<&Expr>) -> Option<Expr> {
        let has_unit = self.parameters.first() == Some(&"unit");
        let unit = if has_unit { Some(unit(arguments[0])?) } else { None };
        let arguments = arguments.into_iter().map(|argument| if is_simple(argument) { argument.clone() } else { Expr::Nested(Box::new(argument.clone())) }).collect();
        let mut result = self.parsed().result.clone();
        let is_aggregate = !matches!(result, Expr::Function(_)) && (call.over.is_some() || call.filter.is_some());
        if is_aggregate {
            // Before there are any arguments, because these can have aggregates of their own.
            _ = walk_mut(&mut result, &mut OfEach(&mut |function| {
                if AGGREGATES.contains(&&function.name.to_string()[..]) {
                    function.over = Some(WindowType::NamedWindow(Ident::new(EACH)));
                }
            }));
        }
        _ = walk_mut(&mut result, &mut Put { parameters: &self.parameters, arguments, unit });
        if is_aggregate {
            let mut has_any = false;
            _ = walk_mut(&mut result, &mut OfEach(&mut |function| {
                if matches!(&function.over, Some(WindowType::NamedWindow(name)) if name.value == EACH) {
                    (function.over, function.filter, has_any) = (call.over.clone(), call.filter.clone(), true);
                }
            }));
            let call = Function { over: None, filter: None, ..call.clone() };
            return (has_any && !has_more(&call)).then_some(result);
        }
        if has_more(call) {
            // `DISTINCT`, an order and so on stay for an aggregate, and make no sense for anything else.
            let Expr::Function(new) = &mut result else { return None };
            let (FunctionArguments::List(from), FunctionArguments::List(to)) = (&call.args, &mut new.args) else { return None };
            if !to.clauses.is_empty() && !from.clauses.is_empty() {
                return None;
            }
            to.duplicate_treatment = from.duplicate_treatment;
            to.clauses.extend_from_slice(&from.clauses);
            let own = new.filter.take();
            new.filter = match (own, call.filter.clone()) {
                (Some(own), Some(filter)) => Some(Box::new(Expr::BinaryOp { left: Box::new(Expr::Nested(own)), op: ast::BinaryOperator::And, right: Box::new(Expr::Nested(filter)) })),
                (own, filter) => own.or(filter),
            };
            (new.over, new.within_group, new.null_treatment) = (call.over.clone(), call.within_group.clone(), call.null_treatment);
        }
        Some(result)
    }
}

/// `decode(a, 1, 'x', 2, 'y', 'z')` is `CASE a WHEN 1 THEN 'x' WHEN 2 THEN 'y' ELSE 'z' END`, but null is the same as null.
fn decoded(arguments: &[&Expr]) -> Expr {
    let (value, rest) = (arguments[0], &arguments[1..]);
    let is_constant = |expr: &Expr| matches!(expr, Expr::Value(value) if value.value != Value::Null);
    let has_constants = rest.chunks_exact(2).all(|pair| is_constant(pair[0]));
    let boxed = |expr: &Expr| Box::new(if is_simple(expr) { expr.clone() } else { Expr::Nested(Box::new(expr.clone())) });
    let condition = |key: &Expr| if has_constants { key.clone() } else { Expr::IsNotDistinctFrom(boxed(value), boxed(key)) };
    let mut result = parsed_expr("CASE a WHEN b THEN c END");
    let Expr::Case { operand, conditions, else_result, .. } = &mut result else { unreachable!("it's a `CASE`") };
    *operand = has_constants.then(|| Box::new(value.clone()));
    *conditions = rest.chunks_exact(2).map(|pair| CaseWhen { condition: condition(pair[0]), result: pair[1].clone() }).collect();
    *else_result = rest.chunks_exact(2).remainder().first().map(|otherwise| Box::new((*otherwise).clone()));
    result
}

/// `date_format(day, '%i')` in MySQL is `strftime(day, '%M')`. `None` for formats of anybody else, such as `yyyy-MM`.
fn in_format(arguments: &[&Expr]) -> Option<Expr> {
    let format = constant_text(arguments[1]).filter(|format| format.contains('%'))?;
    let (mut new, mut chars) = (String::new(), format.chars());
    while let Some(char) = chars.next() {
        match char {
            '%' => match chars.next()? {
                char if let Some((_, other)) = OF_MYSQL.iter().find(|(own, _)| *own == char) => new += other,
                char @ ('Y' | 'y' | 'm' | 'd' | 'H' | 'I' | 'S' | 'f' | 'p' | 'j' | 'a' | 'b' | '%') => new.extend(['%', char]),
                _ => return None,
            },
            char => new.push(char),
        }
    }
    let mut call = parsed_expr("strftime(a, b)");
    let format = Expr::value(Value::SingleQuotedString(new));
    _ = walk_mut(&mut call, &mut Put { parameters: &["a", "b"], arguments: vec![arguments[0].clone(), format], unit: None });
    Some(call)
}

/// What takes the place of a call. With `copies`, it's one for which some arguments are needed several times, and otherwise one of the others.
fn other(expr: &Expr, copies: bool) -> Option<Expr> {
    let Expr::Function(function) = expr else { return None };
    if let [ast::ObjectNamePart::Identifier(name)] = &function.name.0[..] && name.quote_style.is_none() {
        let name = name.value.to_lowercase();
        let arguments = arguments(function)?;
        match (&name[..], arguments.len()) {
            ("decode", 3..) => return copies.then(|| decoded(&arguments)),
            ("date_format", 2) => return if copies { None } else { in_format(&arguments) },
            // An order can also come after the brackets.
            ("string_agg", 1..) if !function.within_group.is_empty() => {
                let mut function = function.clone();
                let keys = std::mem::take(&mut function.within_group);
                let FunctionArguments::List(list) = &mut function.args else { return None };
                list.clauses.push(FunctionArgumentClause::OrderBy(keys));
                return Some(Expr::Function(function));
            }
            (_, count) => {
                let new = TEMPLATES.get(&(&name[..], count)).filter(|template| template.parsed().repeats == copies)?.applied(function, arguments)?;
                return Some(new).filter(|new| new != expr);
            }
        }
    }
    None
}

/// Changes all of them in a query. Those that need copies of an argument come later, when calls of `random` have their numbers, so that all copies are the same.
pub fn replace(query: &mut ast::Query, copies: bool) {
    struct Find(bool);
    impl Visitor for Find {
        type Break = ();

        fn pre_visit_expr(&mut self, expr: &Expr) -> ControlFlow<()> {
            if other(expr, self.0).is_some() { ControlFlow::Break(()) } else { ControlFlow::Continue(()) }
        }
    }
    if walk(query, &mut Find(copies)).is_break() {
        _ = walk_mut(query, &mut Replace(copies));
    }
}

struct Replace(bool);

impl VisitorMut for Replace {
    type Break = ();

    /// Columns are still called as they were written.
    fn pre_visit_select(&mut self, select: &mut ast::Select) -> ControlFlow<()> {
        for item in &mut select.projection {
            if let SelectItem::UnnamedExpr(expr) = item {
                let before = expr.clone();
                _ = walk_mut(expr, self);
                if *expr != before {
                    *item = SelectItem::ExprWithAlias { alias: Ident::with_quote('"', before.to_string()), expr: expr.clone() };
                }
            }
        }
        ControlFlow::Continue(())
    }

    fn post_visit_expr(&mut self, expr: &mut Expr) -> ControlFlow<()> {
        if let Some(new) = other(expr, self.0) {
            *expr = new;
        }
        ControlFlow::Continue(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Whoever adds one that can't be parsed should find out right away, and not only once a statement uses it.
    #[test]
    fn all_of_them_can_be_parsed() {
        assert_eq!(TEMPLATES.len(), NAMES.len());
        for ((name, _), template) in &*TEMPLATES {
            let mut names = Names::default();
            _ = walk(&template.parsed().result, &mut names);
            assert!(template.parameters.iter().all(|parameter| *parameter == "unit" || names.all.iter().any(|name| name == parameter)), "{name}");
        }
    }
}
