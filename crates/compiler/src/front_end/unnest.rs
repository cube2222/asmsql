//! `unnest`, which makes a row for each value of a list. In `FROM`, it can use the tables before it. In `SELECT`, it comes last, after grouping and window functions,
//! and several of them take turns: the first row has the first value of each, and so on.
//!
//! ```text
//! SELECT id, unnest(a) FROM t            the rows of t, one for each value of a, with a column for the value
//! SELECT t.id, u.x FROM t, unnest(t.a) AS u (x)
//! ```

use super::{
    arrays,
    Clauses, Columns,
    expression::{Scope, exact, expression, unnamed_arguments},
    json,
    level::Level,
    list_functions,
    lists,
    outside::names,
    random, rows_in_select,
    series::{self, Series},
    statement::parsed,
    structs,
    subqueries::Context,
    tables::Inputs,
    types, unsupported,
    walk::walk,
};
use crate::{Added, Column, Constants, Expr, ExprKind, Facts, JoinTree, JsonFunction, Origin, Result, Schema, Type, json_values::{Form, Shape, Step}, lists::List};
use sqlparser::{
    ast::{self, FunctionArg, FunctionArgExpr, FunctionArguments, JoinConstraint, JoinOperator, TableAlias, TableFactor, Visitor},
    tokenizer::Location,
};
use std::{ops::ControlFlow, sync::Arc};

/// Gives all ways to write it in `FROM` the same form. `generate_series` and `range` are such as well: `FROM range(5)` becomes `FROM unnest(range(5))`, and a name that
/// nothing else has says what its column is called.
pub fn in_one_form(table: &mut TableFactor) {
    let is_it = |name: &ast::ObjectName| ["unnest", "generate_series", "range"].iter().any(|other| name.to_string().eq_ignore_ascii_case(other)) || PartsOfJson::named(&name.to_string()).is_some() || rows_in_select::list_of(&name.to_string()).is_some();
    let (name, args, alias, with_ordinality) = match table {
        TableFactor::Table { name, alias, args: Some(ast::TableFunctionArgs { args, settings: None }), with_ordinality, .. } if is_it(name) => (name, args, alias, with_ordinality),
        TableFactor::Function { name, args, alias, with_ordinality, .. } if is_it(name) => (name, args, alias, with_ordinality),
        _ => return,
    };
    let argument = |arg: &FunctionArg| if let FunctionArg::Unnamed(FunctionArgExpr::Expr(expr)) = arg { Some(expr.clone()) } else { None };
    let Some(mut array_exprs) = args.iter().map(argument).collect::<Option<Vec<ast::Expr>>>().filter(|args| !args.is_empty()) else { return };
    let mut own_name = None;
    if !name.to_string().eq_ignore_ascii_case("unnest") {
        let list = ast::FunctionArgumentList { duplicate_treatment: None, args: std::mem::take(args), clauses: vec![] };
        let args = FunctionArguments::List(list);
        own_name = Some(ast::Ident::new(name.to_string().to_lowercase()));
        let name = rows_in_select::list_of(&name.to_string()).map_or_else(|| name.clone(), |list| vec![ast::Ident::new(list)].into());
        let function = ast::Function { name, uses_odbc_syntax: false, parameters: FunctionArguments::None, args, within_group: vec![], filter: None, null_treatment: None, over: None };
        array_exprs = vec![ast::Expr::Function(function)];
    }
    *table = TableFactor::UNNEST { alias: alias.take(), array_exprs, with_offset: false, with_offset_alias: own_name, with_ordinality: *with_ordinality };
}

/// An outer join only keeps the rows without any value, so its condition has to be decided before that:
///
/// ```text
/// t LEFT JOIN unnest(t.a) AS u (x) ON u.x > 5
/// t LEFT JOIN LATERAL (SELECT * FROM unnest(t.a) AS u (x) WHERE u.x > 5) AS u ON true
/// ```
///
/// Not if a function like `json_each` has no names for its columns, because the name of the table can stand for one as well. A list that's the same for all rows is like any table.
pub fn with_condition_inside(join: &mut ast::Join, place: Location) {
    let (JoinOperator::Left(JoinConstraint::On(condition)) | JoinOperator::LeftOuter(JoinConstraint::On(condition))) = &mut join.join_operator else { return };
    let (function, alias, lists) = match &join.relation {
        TableFactor::Table { name, alias, args: Some(ast::TableFunctionArgs { args, settings: None }), .. } | TableFactor::Function { name, args, alias, .. } => (name.to_string().to_lowercase(), alias, args.clone()),
        TableFactor::UNNEST { alias, array_exprs, .. } => ("unnest".into(), alias, array_exprs.iter().map(|list| FunctionArg::Unnamed(FunctionArgExpr::Expr(list.clone()))).collect()),
        _ => return,
    };
    let has_names = ["unnest", "generate_series", "range"].contains(&&function[..]) || rows_in_select::list_of(&function).is_some() || PartsOfJson::named(&function).is_some() && alias.as_ref().is_some_and(|alias| !alias.columns.is_empty());
    let depends_on_rows = lists.iter().any(|list| if let FunctionArg::Unnamed(FunctionArgExpr::Expr(list)) = list { !names(list).is_empty() } else { false });
    if !has_names || !depends_on_rows || condition.to_string().eq_ignore_ascii_case("true") {
        return;
    }
    let alias = TableAlias { explicit: true, name: alias.as_ref().map_or_else(|| ast::Ident::new(function), |alias| alias.name.clone()), columns: vec![], at: None };
    let mut subquery = parsed("SELECT * FROM t WHERE true");
    let ast::SetExpr::Select(select) = &mut *subquery.body else { unreachable!("it's a `SELECT`") };
    select.select_token.0.span.start = place;
    let everything = select.selection.replace(condition.clone()).expect("it has a condition");
    *condition = everything;
    std::mem::swap(&mut select.from[0].relation, &mut join.relation);
    join.relation = TableFactor::Derived { lateral: true, subquery, alias: Some(alias), sample: None };
}

/// Also for JSON, where it has other names.
pub fn is_unnest(expr: &ast::Expr) -> bool {
    matches!(expr, ast::Expr::Function(function) if function.over.is_none() && (function.name.to_string().eq_ignore_ascii_case("unnest") || PartsOfJson::named(&function.name.to_string()).is_some()))
}

/// The functions of JSON that make rows, as in PostgreSQL.
#[derive(Clone, Copy, PartialEq)]
enum PartsOfJson {
    /// `json_array_elements`, with this type.
    Values(Type),
    /// `json_object_keys`
    Keys,
    /// `json_path_query`: all values that a path leads to.
    AtPath,
    /// `json_each`: the keys, and the values with this type. As in DuckDB, it can also be an array. Then the keys are the places.
    Both(Type),
}

impl PartsOfJson {
    fn named(name: &str) -> Option<PartsOfJson> {
        let name = name.to_lowercase();
        Some(match name.strip_prefix("json_")? {
            "array_elements" => PartsOfJson::Values(Type::Json),
            "array_elements_text" => PartsOfJson::Values(Type::Text),
            "object_keys" => PartsOfJson::Keys,
            "path_query" => PartsOfJson::AtPath,
            "each" => PartsOfJson::Both(Type::Json),
            "each_text" => PartsOfJson::Both(Type::Text),
            _ => return None,
        })
    }

    /// If it's a call of one of them.
    fn of(expr: &ast::Expr) -> Option<PartsOfJson> {
        if let ast::Expr::Function(function) = expr { PartsOfJson::named(&function.name.to_string()) } else { None }
    }

    /// What has a row for each value.
    fn lists(self, json: Expr) -> Result<Vec<Expr>> {
        let part = |shape: Shape, path: &[Step], form: Form| lists::parts_of_json(json.clone(), shape, JsonFunction { path: path.into(), form }, false);
        Ok(match self {
            PartsOfJson::Values(ty) => vec![lists::of_json(json, ty, false)?],
            PartsOfJson::AtPath => unreachable!("it has a path"),
            PartsOfJson::Keys => vec![part(Shape::Object, &[], Form::Keys(Shape::Object))],
            PartsOfJson::Both(ty) => {
                let form = if ty == Type::Text { Form::Text } else { Form::Json };
                vec![part(Shape::Either, &[], Form::Keys(Shape::Either)), part(Shape::Either, &[Step::Values(Shape::Either)], form)]
            }
        })
    }
}

/// What the rows are made from, given an argument of `unnest`, or a call of a function of JSON.
fn lists_of(expr: &ast::Expr, scope: &mut dyn Scope) -> Result<Vec<Expr>> {
    let (Some(parts), ast::Expr::Function(function)) = (PartsOfJson::of(expr), expr) else { return Ok(vec![checked(expr, exact(expr, scope)?)?]) };
    match (parts, &unnamed_arguments(expr, function)?[..]) {
        (PartsOfJson::AtPath, [value, path]) => Ok(vec![json::found(expr, value, path, scope)?]),
        (PartsOfJson::AtPath, _) => unsupported(expr),
        (_, [value]) => parts.lists(types::cast(expression(value, scope)?, Type::Json)?),
        // As in DuckDB.
        (PartsOfJson::Both(_), [value, path]) => parts.lists(json::access(expr, value, path, Form::Json, scope)?),
        _ => unsupported(expr),
    }
}

/// Whether there's one anywhere in a query, also in its subqueries.
pub fn is_in(query: &ast::Query) -> bool {
    struct Find;
    impl Visitor for Find {
        type Break = ();

        fn pre_visit_table_factor(&mut self, table: &TableFactor) -> ControlFlow<()> {
            if matches!(table, TableFactor::UNNEST { .. }) { ControlFlow::Break(()) } else { ControlFlow::Continue(()) }
        }

        fn pre_visit_expr(&mut self, expr: &ast::Expr) -> ControlFlow<()> {
            if is_unnest(expr) { ControlFlow::Break(()) } else { ControlFlow::Continue(()) }
        }
    }
    walk(query, &mut Find).is_break()
}

/// What `unnest(x)` in `SELECT` takes apart, and how many levels of it. By default, that's only the outermost one, and with `recursive := true`, it's all of them.
fn levels_of(call: &ast::Expr) -> Result<(&ast::Expr, usize)> {
    let ast::Expr::Function(ast::Function { name, args: FunctionArguments::List(list), .. }) = call else { return unsupported(call) };
    let (value, option) = match &list.args[..] {
        [FunctionArg::Unnamed(FunctionArgExpr::Expr(value))] => (value, None),
        [FunctionArg::Unnamed(FunctionArgExpr::Expr(value)), option] => (value, Some(option)),
        _ => return unsupported(call),
    };
    let written = option.map_or(format!("{name}({value})"), |option| format!("{name}({value}, {option})"));
    let levels = match option.map(|option| option.to_string().to_lowercase()) {
        _ if call.to_string() != written => None,
        None => Some(1),
        Some(option) => match option.split_once(" := ") {
            Some(("recursive", "true")) => Some(usize::MAX),
            Some(("recursive", "false")) => Some(1),
            Some(("max_depth", levels)) => levels.parse().ok().filter(|levels| *levels > 0),
            _ => None,
        },
    };
    levels.map_or_else(|| unsupported(call), |levels| Ok((value, levels)))
}

/// The columns of one that's an item of `SELECT`, if it takes structs apart. Then these are the fields. `None` if it's anything else.
pub fn columns(item: &ast::Expr, scope: &mut dyn Scope) -> Result<Option<Columns>> {
    if !is_unnest(item) || PartsOfJson::of(item).is_some() {
        return Ok(None);
    }
    let (value, levels) = levels_of(item)?;
    if series::name_of(value).is_some() {
        return Ok(None);
    }
    let lists = std::iter::successors(Some(expression(value, scope)?.ty), |ty| lists::values_of(*ty)).count() - 1;
    let value = self::value(item, scope)?;
    Ok((levels > lists && structs::fields_of(value.ty).is_some()).then(|| structs::all_columns(value, levels - lists)))
}

/// The value of one in `SELECT`, which is a column of the rows by now.
pub fn value(expr: &ast::Expr, scope: &dyn Scope) -> Result<Expr> {
    let known = scope.around().level.and_then(|level| level.known(expr));
    known.map_or_else(|| unsupported(format!("`{expr}` here, because `unnest` can only be in `SELECT`, `ORDER BY` and `FROM`, and not within each other")), Ok)
}

/// Those of a query, each of them once, but not those in its subqueries.
#[derive(Default)]
struct FindUnnests {
    /// How many subqueries and others of these it's in.
    within: usize,
    found: Vec<ast::Expr>,
}

impl Visitor for FindUnnests {
    type Break = ();

    fn pre_visit_query(&mut self, _: &ast::Query) -> ControlFlow<()> {
        self.within += 1;
        ControlFlow::Continue(())
    }

    fn post_visit_query(&mut self, _: &ast::Query) -> ControlFlow<()> {
        self.within -= 1;
        ControlFlow::Continue(())
    }

    fn pre_visit_expr(&mut self, expr: &ast::Expr) -> ControlFlow<()> {
        if is_unnest(expr) {
            if self.within == 0 && !self.found.contains(expr) {
                self.found.push(expr.clone());
            }
            self.within += 1;
        }
        ControlFlow::Continue(())
    }

    fn post_visit_expr(&mut self, expr: &ast::Expr) -> ControlFlow<()> {
        self.within -= is_unnest(expr) as usize;
        ControlFlow::Continue(())
    }
}

impl Clauses<'_> {
    fn unnests(&self) -> Vec<ast::Expr> {
        let mut unnests = FindUnnests::default();
        _ = walk(&self.select.projection, &mut unnests);
        _ = self.order_by.map(|keys| walk(keys, &mut unnests));
        unnests.found
    }

    fn has_random_numbers(&self) -> bool {
        random::needs_rows(self.select) || self.order_by.is_some_and(random::needs_rows)
    }

    pub(super) fn has_unnests(&self) -> bool {
        !self.unnests().is_empty()
    }

    /// Replaces the rows by one for each value of the lists in `SELECT`.
    pub(super) fn add_unnests(&self, scope: &mut dyn Scope, level: &Level) -> Result<()> {
        let calls = self.unnests();
        if calls.is_empty() {
            return Ok(());
        }
        let context = scope.around().context;
        if let [call] = &calls[..] && let ast::Expr::Function(function) = call && let [value] = unnamed_arguments(call, function)?[..] && series::name_of(value).is_some() {
            let columns = level.unnest(context, &Repeated::series(Series::new(value, scope)?)?, false, self.has_random_numbers());
            level.remember(call, &columns[0]);
            level.remember_place(columns.get(1));
            return Ok(());
        }
        let mut lists = vec![];
        for call in calls {
            let list = self.unnested_list(&call, scope)?;
            if structs::fields_of(list.ty).is_some() {
                // It has more columns, but not more rows.
                level.remember(&call, &list);
            } else {
                lists.push((call, list));
            }
        }
        if lists.is_empty() {
            return Ok(());
        }
        let (calls, lists): (Vec<ast::Expr>, Vec<Expr>) = lists.into_iter().unzip();
        let columns = level.unnest(context, &Repeated::lists(lists), false, self.has_random_numbers());
        level.remember_place(columns.get(calls.len()));
        calls.iter().zip(columns).for_each(|(call, column)| level.remember(call, &column));
        Ok(())
    }

    /// What a call has a row for each value of, or a struct.
    fn unnested_list(&self, call: &ast::Expr, scope: &mut dyn Scope) -> Result<Expr> {
        match call {
            _ if let Some(parts) = PartsOfJson::of(call) => match <[Expr; 1]>::try_from(lists_of(call, scope)?) {
                Ok([list]) => Ok(list),
                Err(_) => unsupported(format!("`{call}` in `SELECT`, because it has {} columns", if let PartsOfJson::Both(_) = parts { 2 } else { 1 })),
            },
            _ => {
                let (value, levels) = levels_of(call)?;
                let list = arrays::as_list(exact(value, scope)?);
                if structs::fields_of(list.ty).is_some() {
                    return Ok(list);
                }
                let mut list = checked(value, list)?;
                // Lists in lists become a single one first.
                for _ in 1..levels {
                    if let Some(Type::Array(_)) = lists::values_of(list.ty) {
                        list = list.without_small();
                    }
                    if lists::values_of(list.ty).and_then(lists::values_of).is_none() {
                        break;
                    }
                    list = list_functions::flat(call, list)?;
                }
                Ok(list)
            }
        }
    }
}

/// Only lists and JSON can be. Null is a list without values, and in JSON, everything else that isn't an array is an error.
fn checked(expr: &ast::Expr, value: Expr) -> Result<Expr> {
    match lists::values_of(value.ty) {
        Some(_) => Ok(value),
        None if value.ty == Type::Json => lists::of_json(value, Type::Json, false),
        None if value.kind == ExprKind::Null => Ok(Expr::list(value.ty, &[])),
        None => unsupported(format!("`unnest({expr})`, because `{expr}` is {} and not a list", value.ty)),
    }
}

/// What each row is repeated for.
pub struct Repeated {
    pub added: Added,
    /// See [`Unnested::lists`](crate::Unnested::lists).
    pub lists: Vec<Expr>,
    series: Option<Series>,
}

impl Repeated {
    pub fn lists(lists: Vec<Expr>) -> Repeated {
        Repeated { added: Added::Lists, lists, series: None }
    }

    pub fn series(series: Series) -> Result<Repeated> {
        let (added, lists) = series.of_rows()?;
        Ok(Repeated { added, lists, series: Some(series) })
    }

    /// The value, given the column that has it, or what it's calculated from.
    pub fn finished(&self, column: Expr) -> Expr {
        if let Some(series) = &self.series { series.finished(column) } else { column }
    }

    pub fn types(&self, has_place: bool) -> Vec<Type> {
        match &self.series {
            Some(series) => [series.finished_type()].into_iter().chain(has_place.then_some(Type::Int64)).collect(),
            None => types(&self.lists, has_place),
        }
    }
}

/// `unnest` in `FROM`.
pub struct Unnest<'a> {
    pub lists: &'a [ast::Expr],
    /// If it's another function that makes the rows, what that's called.
    pub function: Option<&'a str>,
    /// Whether there's a column at the end with the number of each value, counted from 1.
    pub has_place: bool,
    /// Whether that's only there to tell the rows apart, see [`random`].
    hides_place: bool,
}

impl<'a> Unnest<'a> {
    /// `with_offset` is what random numbers use.
    pub fn new(lists: &'a [ast::Expr], function: Option<&'a str>, with_ordinality: bool, with_offset: bool) -> Self {
        Unnest { lists, function, has_place: with_ordinality || with_offset, hides_place: with_offset }
    }
}

impl Unnest<'_> {
    /// If its values are a series, that one.
    pub fn series(&self, scope: &mut dyn Scope) -> Result<Option<Series>> {
        let [list] = self.lists else { return Ok(None) };
        if series::name_of(list).is_some() { Series::new(list, scope).map(Some) } else { Ok(None) }
    }

    pub fn repeated(&self, scope: &mut dyn Scope) -> Result<Repeated> {
        match self.series(scope)? {
            Some(series) => Repeated::series(series),
            None => self.lists.iter().map(|list| lists_of(list, scope)).collect::<Result<Vec<_>>>().map(|lists| Repeated::lists(lists.concat())),
        }
    }

    fn parts_of_json(&self) -> Option<PartsOfJson> {
        self.function.and_then(PartsOfJson::named)
    }

    /// The names of its columns. The first one has the name of the table, if there is one, as in PostgreSQL.
    pub fn names(&self, table: Option<&str>) -> Vec<String> {
        let mut names = match self.parts_of_json() {
            Some(PartsOfJson::Values(_)) => vec!["value".into()],
            Some(PartsOfJson::Both(_)) => vec!["key".into(), "value".into()],
            _ => {
                let mut names = vec![self.function.unwrap_or("unnest").to_string(); self.lists.len()];
                if let Some(table) = table {
                    names[0] = table.into();
                }
                names
            }
        };
        names.extend(self.has_place.then(|| if self.hides_place { random::ROW } else { "ordinality" }.into()));
        names
    }

    /// Other names for the only column, which aren't a part of `*`. As in DuckDB, `range` is a column of `range(5) AS t` as well, and as in PostgreSQL, `value` and `t` are
    /// both one of `json_array_elements(x) AS t`.
    pub fn other_names<'n>(&'n self, table: &'n str) -> Vec<&'n str> {
        match self.parts_of_json() {
            Some(PartsOfJson::Both(_)) => vec![],
            Some(PartsOfJson::Values(_)) => self.function.into_iter().chain([table]).collect(),
            _ => self.function.into_iter().collect(),
        }
    }

    pub fn types(&self, of: &Repeated) -> Vec<Type> {
        of.types(self.has_place)
    }

    /// Without any table before it.
    pub fn resolve(&self, of: &Repeated, names: Vec<String>, inputs: &mut Inputs, context: &Context) -> Result<(Vec<Expr>, JoinTree)> {
        if of.added == Added::Lists && let Some((origin, facts)) = constants(&of.lists, self.has_place) {
            let (columns, tree) = inputs.add_table(origin, Schema::with_types(names, &types(&of.lists, self.has_place), facts));
            return Ok((columns.supported.into_iter().map(|column| column.expr).collect(), tree));
        }
        if of.lists.iter().any(depends_on_a_column) {
            return unsupported(format!("`{}` in `FROM` of a subquery that uses the query around it here", self.function.unwrap_or("unnest")));
        }
        let row = Level::new(inputs.after(), JoinTree::default());
        let columns = row.unnest(context, of, false, self.has_place);
        let (own, tree) = row.into_parts();
        inputs.append(own);
        Ok((columns, tree))
    }
}

/// Of the columns that lists become.
pub fn types(lists: &[Expr], has_place: bool) -> Vec<Type> {
    lists.iter().map(|list| lists::values_of(list.ty).expect("it's a list")).chain(has_place.then_some(Type::Int64)).collect()
}

/// The values of constant lists, as a table.
fn constants(lists: &[Expr], has_place: bool) -> Option<(Origin, Facts)> {
    let known = |list: &Expr| {
        let (ExprKind::Text(bytes), Type::List(of)) = (&list.kind, list.ty) else { return None };
        Some((*of, List::new(*of, bytes.bytes()).iter().map(|item| lists::constant_of(item, *of)).collect::<Vec<Expr>>()))
    };
    let mut columns = lists.iter().flat_map(|list| list.clone().stored()).map(|list| known(&list)).collect::<Option<Vec<(Type, Vec<Expr>)>>>()?;
    let rows = columns.iter().map(|(_, values)| values.len()).max().unwrap_or(0);
    columns.iter_mut().for_each(|(ty, values)| values.resize(rows, Expr::null(*ty)));
    columns.extend(has_place.then(|| (Type::Int64, (1..=rows as i64).map(|place| Expr::constant(place, Type::Int64)).collect())));
    let facts = Facts::exact(rows, columns.iter().map(|(ty, _)| Column::any(*ty, true)).collect());
    Some((Origin::Constants(Arc::new(Constants { rows, columns: columns.into_iter().map(|(_, values)| values).collect() })), facts))
}

fn depends_on_a_column(list: &Expr) -> bool {
    !list.columns().is_empty()
}

/// Whether it's about some row, so that it isn't the same everywhere.
pub fn depends_on_rows(list: &Expr) -> bool {
    !list.find(|part| matches!(part.kind, ExprKind::Column(_) | ExprKind::Unknown)).is_empty()
}

